use crate::image_preview::{MAX_FILE_BYTES, thumbnail, tile};
use base64::{Engine, engine::general_purpose::STANDARD};
use craft_dialogs::{Answer, Dialogs, FileDialog, Wake};
use craft_platform::clipboard::{Clipboard, ClipboardLimits, SystemClipboard};
use eframe::egui;
use serde_json::{Value, json};
use std::{collections::HashMap, fs::File, io::Read, path::PathBuf, sync::mpsc};

const IMAGE_BYTES: usize = MAX_FILE_BYTES;
const TOTAL_BYTES: usize = 80 * 1024 * 1024;
const COUNT: usize = 100;

struct Image {
    name: String,
    data: String,
    size: usize,
    thumbnail: Option<egui::ColorImage>,
    texture: Option<egui::TextureHandle>,
}

impl Image {
    fn new(name: &str, bytes: Vec<u8>) -> Result<Self, &'static str> {
        let name = name.trim();
        if name.is_empty() || name.encode_utf16().count() > 255 {
            return Err("Image filenames must have 1 to 255 characters.");
        }
        if bytes.len() > IMAGE_BYTES {
            return Err("Each image must be at most 10 MiB.");
        }
        if !matches!(
            bytes.as_slice(),
            [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..]
                | [0xff, 0xd8, 0xff, ..]
                | [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..]
                | [
                    b'R',
                    b'I',
                    b'F',
                    b'F',
                    _,
                    _,
                    _,
                    _,
                    b'W',
                    b'E',
                    b'B',
                    b'P',
                    ..
                ]
        ) {
            return Err("Choose a PNG, JPEG, GIF, or WebP image.");
        }
        Ok(Self {
            name: name.into(),
            size: bytes.len(),
            data: STANDARD.encode(&bytes),
            thumbnail: thumbnail(&bytes, 112),
            texture: None,
        })
    }
}

fn load_files(paths: Vec<PathBuf>) -> Result<Vec<Image>, &'static str> {
    if paths.len() > COUNT {
        return Err("A message can have at most 100 images.");
    }
    let mut images = Vec::new();
    let mut size = 0;
    for path in paths {
        let file = File::open(&path).map_err(|_| "Could not open the selected image.")?;
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err("Choose a regular image file.");
        }
        let mut bytes = Vec::new();
        file.take(IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Could not read the selected image.")?;
        let name = path
            .file_name()
            .ok_or("The selected image has no filename.")?;
        let image = Image::new(&name.to_string_lossy(), bytes)?;
        size += image.size;
        if size > TOTAL_BYTES {
            return Err("Images in a message can total at most 80 MiB.");
        }
        images.push(image);
    }
    Ok(images)
}

fn paste_image() -> Result<Vec<Image>, &'static str> {
    let mut clipboard = Clipboard::new(SystemClipboard::new()).limits(ClipboardLimits {
        image_bytes: TOTAL_BYTES as u64,
        ..ClipboardLimits::DEFAULT
    });
    let image = clipboard
        .read_image()
        .map_err(|_| "Could not read an image from the clipboard.")?
        .ok_or("The clipboard has no image.")?;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&image.rgba))
        .map_err(|_| "Could not encode the clipboard image.")?;
    Ok(vec![Image::new("Pasted image.png", bytes)?])
}

#[derive(Default)]
struct Draft {
    images: Vec<Image>,
    pending: Option<String>,
    retry: Option<(String, String)>,
    error: Option<String>,
    revision: Option<String>,
}

impl Draft {
    fn add(&mut self, batch: Vec<Image>) -> Result<(), &'static str> {
        if self.images.len() + batch.len() > COUNT {
            return Err("A message can have at most 100 images.");
        }
        if self
            .images
            .iter()
            .chain(&batch)
            .map(|image| image.size)
            .sum::<usize>()
            > TOTAL_BYTES
        {
            return Err("Images in a message can total at most 80 MiB.");
        }
        self.images.extend(batch);
        self.revision = Some(crate::new_thread::request_id());
        self.retry = None;
        Ok(())
    }

    fn payload(&mut self, text: &str, request: &str) -> Value {
        let text = text.trim();
        if self
            .retry
            .as_ref()
            .is_none_or(|(previous, _)| previous != text)
        {
            self.retry = Some((text.to_owned(), crate::new_thread::request_id()));
        }
        self.pending = Some(request.to_owned());
        json!({"text":text, "draftId":self.retry.as_ref().map(|(_, id)| id), "images":self.wire_images()})
    }

    fn wire_images(&self) -> Vec<Value> {
        self.images
            .iter()
            .map(|image| json!({"name": image.name, "data": image.data}))
            .collect()
    }
}

type ReadResult = mpsc::Receiver<Result<Vec<Image>, &'static str>>;

#[derive(Default)]
pub struct Images {
    drafts: HashMap<String, Draft>,
    dialogs: Option<Dialogs<String>>,
    reading: Option<(String, ReadResult)>,
    picking: Option<String>,
    pub can_upload: bool,
}

impl Images {
    pub fn revision(&self, key: &str) -> Option<&str> {
        self.drafts.get(key)?.revision.as_deref()
    }

    pub fn wire_images(&self, key: &str) -> Option<Vec<Value>> {
        let draft = self.drafts.get(key)?;
        (!draft.images.is_empty()).then(|| draft.wire_images())
    }

    pub fn discard(&mut self, key: &str) {
        self.drafts.remove(key);
    }

    pub fn has_images(&self, thread: &str) -> bool {
        self.drafts
            .get(thread)
            .is_some_and(|draft| !draft.images.is_empty())
    }

    pub fn loading(&self, thread: &str) -> bool {
        self.picking.as_deref() == Some(thread)
            || self.reading.as_ref().is_some_and(|(id, _)| id == thread)
    }

    pub fn payload(&mut self, thread: &str, text: &str, request: &str) -> Option<Value> {
        let draft = self.drafts.get_mut(thread)?;
        (!draft.images.is_empty()).then(|| draft.payload(text, request))
    }

    pub fn settle(&mut self, thread: &str, request: &str, ok: bool) {
        if let Some(draft) = self.drafts.get_mut(thread)
            && draft.pending.as_deref() == Some(request)
        {
            if ok {
                self.drafts.remove(thread);
            } else {
                draft.pending = None;
            }
        }
    }

    pub fn interrupt(&mut self) {
        for draft in self.drafts.values_mut() {
            draft.pending = None;
        }
    }

    fn read(
        &mut self,
        ctx: &egui::Context,
        thread: String,
        work: impl FnOnce() -> Result<Vec<Image>, &'static str> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
        self.reading = Some((thread, rx));
    }

    pub fn pump(&mut self, ctx: &egui::Context) {
        let answers = self
            .dialogs
            .as_mut()
            .map(Dialogs::take_answers)
            .unwrap_or_default();
        for (thread, answer) in answers {
            self.picking = None;
            match answer {
                Answer::Paths(paths) => self.read(ctx, thread, move || load_files(paths)),
                Answer::Unavailable(message) => {
                    self.drafts.entry(thread).or_default().error = Some(message)
                }
                _ => {}
            }
        }
        if let Some((thread, read)) = &self.reading {
            let result = match read.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("Could not load the image.")),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                let draft = self.drafts.entry(thread.clone()).or_default();
                draft.error = result
                    .and_then(|batch| draft.add(batch))
                    .err()
                    .map(str::to_owned);
                self.reading = None;
            }
        }
        if let Some(dialogs) = &mut self.dialogs {
            // Craft Shell gives the app an egui Ui. Open panels support no explicit parent.
            dialogs.show_pending::<eframe::Frame>(None);
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, thread: &str, can_edit: bool) {
        let busy = self.picking.is_some() || self.reading.is_some();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(can_edit && self.can_upload && !busy, |ui| {
                if ui.button("Attach images").clicked() {
                    let ctx = ui.ctx().clone();
                    self.dialogs
                        .get_or_insert_with(|| {
                            Dialogs::new(Wake::new(move || ctx.request_repaint()))
                        })
                        .ask(
                            FileDialog::open_many()
                                .title("Attach images")
                                .filter("Images", &["png", "jpg", "jpeg", "gif", "webp"]),
                            thread.to_owned(),
                        );
                    self.picking = Some(thread.to_owned());
                    ui.ctx().request_repaint();
                }
                if ui.button("Paste image").clicked() {
                    self.read(ui.ctx(), thread.to_owned(), paste_image);
                }
            });
        });
        let Some(draft) = self.drafts.get_mut(thread) else {
            return;
        };
        let mut remove = None;
        if !draft.images.is_empty() {
            egui::ScrollArea::vertical()
                .max_height(90.0)
                .id_salt("composer-images")
                .show(ui, |ui| {
                    for (index, image) in draft.images.iter_mut().enumerate() {
                        ui.push_id(egui::IdSalt::new(index), |ui| {
                            ui.horizontal(|ui| {
                                if let Some(thumbnail) = image.thumbnail.take() {
                                    image.texture = Some(ui.ctx().load_texture(
                                        "Draft image",
                                        thumbnail,
                                        egui::TextureOptions::LINEAR,
                                    ));
                                }
                                if let Some(texture) = &image.texture {
                                    ui.add(tile(texture, &image.name, false));
                                }
                                ui.label(&image.name);
                                if ui
                                    .add_enabled(can_edit, egui::Button::new("Remove"))
                                    .clicked()
                                {
                                    remove = Some(index);
                                }
                            });
                        });
                    }
                });
        }
        if let Some(index) = remove {
            draft.images.remove(index);
            draft.revision = (!draft.images.is_empty()).then(crate::new_thread::request_id);
            draft.retry = None;
            draft.error = None;
        }
        if let Some(error) = &draft.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    #[test]
    fn rejects_other_types_and_oversized_images() {
        assert!(Image::new("fake.png", b"text".to_vec()).is_err());
        assert!(Image::new("large.png", vec![0; IMAGE_BYTES + 1]).is_err());
        assert!(Image::new("png.png", PNG.to_vec()).is_ok());
        assert!(Image::new("photo", b"\xff\xd8\xff".to_vec()).is_ok());
        assert!(Image::new("gif", b"GIF89a".to_vec()).is_ok());
        assert!(Image::new("webp", b"RIFF\0\0\0\0WEBP".to_vec()).is_ok());
    }

    #[test]
    fn confirmation_is_scoped_to_matching_send_and_retry_keeps_the_id() {
        let mut images = Images::default();
        images
            .drafts
            .entry("a".into())
            .or_default()
            .add(vec![Image::new("image.png", PNG.to_vec()).unwrap()])
            .unwrap();
        let first = images.payload("a", "prompt", "1").unwrap();
        images.settle("b", "1", true);
        images.settle("a", "wrong", true);
        assert!(images.has_images("a"));
        images.settle("a", "1", false);
        assert_eq!(
            images.payload("a", "prompt", "2").unwrap()["draftId"],
            first["draftId"]
        );
        assert_ne!(
            images.payload("a", "new prompt", "3").unwrap()["draftId"],
            first["draftId"]
        );
        images.settle("a", "3", true);
        assert!(!images.has_images("a"));
    }
}
