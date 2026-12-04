use base64::{Engine, engine::general_purpose::STANDARD};
use eframe::egui;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::VecDeque, io::Cursor, sync::mpsc};

pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_VIEW_EDGE: u32 = 1024;
const IMAGE_CACHE_SIZE: usize = 24;
const TILE: f32 = 56.;

pub fn thumbnail(bytes: &[u8], max_edge: u32) -> Option<egui::ColorImage> {
    if bytes.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP)
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_EDGE
        || height > MAX_EDGE
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return None;
    }
    let image = DynamicImage::from_decoder(decoder).ok()?;
    let image = if width > max_edge || height > max_edge {
        image.thumbnail(max_edge, max_edge)
    } else {
        image
    };
    let pixels = image.into_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    ))
}

pub fn tile(texture: &egui::TextureHandle, name: &str, interactive: bool) -> egui::Image<'static> {
    let size = texture.size_vec2();
    egui::Image::new((texture.id(), size))
        .fit_to_exact_size(size * (TILE / size.x.max(size.y)))
        .alt_text(name.to_owned())
        .sense(if interactive {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        })
}

#[derive(Clone, Deserialize, PartialEq)]
pub struct Attachment {
    pub id: String,
    pub name: String,
}

#[derive(Default)]
enum Status {
    #[default]
    Empty,
    Pending {
        id: String,
        request: String,
    },
    Decoding {
        id: String,
        output: mpsc::Receiver<Option<egui::ColorImage>>,
    },
}

type CachedImage = (String, Option<egui::TextureHandle>);

#[derive(Default)]
pub struct TranscriptImages {
    status: Status,
    cache: VecDeque<CachedImage>,
    open: Option<(String, egui::TextureHandle)>,
}

impl TranscriptImages {
    fn remember(&mut self, id: String, image: Option<egui::TextureHandle>) {
        if self.cache.len() >= IMAGE_CACHE_SIZE {
            self.cache.pop_front();
        }
        self.cache.push_back((id, image));
    }

    pub fn receive(&mut self, ctx: &egui::Context, value: &Value) {
        let Status::Pending { id, request } = &self.status else {
            return;
        };
        if value["requestId"].as_str() != Some(request)
            || value["attachmentId"].as_str() != Some(id)
        {
            return;
        }
        let id = id.clone();
        let Some(data) = value["data"]
            .as_str()
            .filter(|data| data.len() <= MAX_FILE_BYTES.div_ceil(3) * 4)
        else {
            self.status = Status::Empty;
            self.remember(id, None);
            return;
        };
        let (tx, output) = mpsc::channel();
        let data = data.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let image = STANDARD
                .decode(&data)
                .ok()
                .and_then(|bytes| thumbnail(&bytes, MAX_VIEW_EDGE));
            let _ = tx.send(image);
            ctx.request_repaint();
        });
        self.status = Status::Decoding { id, output };
    }

    pub fn pump(&mut self, ctx: &egui::Context) {
        let Status::Decoding { id, output } = &self.status else {
            return;
        };
        let decoded = match output.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let id = id.clone();
        self.status = Status::Empty;
        let image = decoded
            .map(|image| ctx.load_texture("Transcript image", image, egui::TextureOptions::LINEAR));
        self.remember(id, image);
    }

    pub fn cancel_request(&mut self) {
        self.status = Status::Empty;
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        thread: &str,
        message: &str,
        item: &Attachment,
    ) -> Option<Value> {
        let position = self.cache.iter().position(|(id, _)| id == &item.id);
        if let Some(index) = position {
            let entry = self
                .cache
                .remove(index)
                .expect("image cache position exists");
            if let Some(texture) = &entry.1 {
                ui.horizontal(|ui| {
                    if ui.add(tile(texture, &item.name, true)).clicked() {
                        self.open = Some((item.name.clone(), texture.clone()));
                    }
                    ui.label(&item.name);
                });
                self.cache.push_back(entry);
                return None;
            }
            self.cache.push_back(entry);
        }
        let retry = ui.horizontal(|ui| {
            ui.label(&item.name);
            if position.is_some() {
                ui.weak("Preview unavailable");
                ui.button("Retry preview").clicked()
            } else {
                ui.allocate_space(egui::vec2(0., TILE));
                false
            }
        });
        if !ui.is_enabled()
            || !matches!(self.status, Status::Empty)
            || (!retry.inner && (position.is_some() || !ui.is_rect_visible(retry.response.rect)))
        {
            return None;
        }
        self.cache.retain(|(id, _)| id != &item.id);
        let id = item.id.clone();
        let request = crate::new_thread::request_id();
        let command = json!({
            "type":"readImage",
            "threadId":thread,
            "requestId":request,
            "value":{"messageId":message,"attachmentId":id},
        });
        self.status = Status::Pending { id, request };
        Some(command)
    }

    pub fn show_viewer(&mut self, ctx: &egui::Context) {
        if let Some((name, texture)) = &self.open {
            let mut visible = true;
            let available = ctx.content_rect().size() * 0.8;
            egui::Window::new(name)
                .id(egui::Id::unique("transcript-image-viewer"))
                .open(&mut visible)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.add(
                        egui::Image::new((texture.id(), texture.size_vec2()))
                            .max_size(available)
                            .alt_text(name.clone()),
                    );
                });
            if !visible {
                self.open = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_decodes_only_bounded_supported_images() {
        let source = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGO44CAAAAMEASF+OJWwAAAAAElFTkSuQmCC").unwrap();
        assert_eq!(thumbnail(&source, 8).unwrap().size, [1, 1]);
        assert!(thumbnail(b"<svg/>", 8).is_none());
        let mut huge = source;
        huge[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(thumbnail(&huge, 8).is_none());
    }

    #[test]
    fn stale_preview_reply_cannot_populate_the_current_cache() {
        let mut preview = TranscriptImages {
            status: Status::Pending {
                id: "current".into(),
                request: "new".into(),
            },
            ..Default::default()
        };
        let ctx = egui::Context::default();
        preview.receive(&ctx, &json!({"attachmentId":"current","requestId":"old"}));
        assert!(matches!(preview.status, Status::Pending { .. }));
        preview.receive(&ctx, &json!({"attachmentId":"current","requestId":"new"}));
        assert!(matches!(preview.status, Status::Empty));
        assert_eq!(preview.cache.len(), 1);
    }
}
