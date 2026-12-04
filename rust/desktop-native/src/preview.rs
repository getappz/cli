use base64::{Engine, engine::general_purpose::STANDARD};
use craft_ui_shell::{
    buttons::Button,
    contract::{Props as _, Show as _},
};
use eframe::egui::{self, Color32, Key, Pos2, Rect, Vec2};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

const MAX_JPEG: usize = 3 * 1024 * 1024;
const FRAME_INTERVAL: Duration = Duration::from_millis(84);

#[derive(Default)]
pub struct Preview {
    view: Option<View>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tab {
    tab_id: String,
    can_go_back: bool,
    can_go_forward: bool,
    nav_status: Nav,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Nav {
    url: Option<String>,
    title: Option<String>,
    description: Option<String>,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Dialog {
    #[serde(rename = "type")]
    kind: String,
    message: String,
    default_value: String,
    auth_challenge_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Control {
    can_operate: bool,
    controller: String,
    generation: u64,
    dialog: Option<Dialog>,
}

#[derive(Deserialize)]
struct PageMenu {
    id: String,
    options: Vec<PageOption>,
}
#[derive(Deserialize)]
struct PageOption {
    label: String,
    disabled: bool,
}

struct View {
    thread: String,
    id: String,
    tabs: Vec<Tab>,
    can_operate: bool,
    busy: bool,
    address: String,
    reported_address: String,
    error: Option<String>,
    stream: Option<Stream>,
}

struct Stream {
    id: u64,
    tab: String,
    connected: bool,
    control: Option<Control>,
    status: Option<String>,
    viewport: Option<Vec2>,
    menu: Option<PageMenu>,
    texture: Option<egui::TextureHandle>,
    decoding: Option<Receiver<Option<egui::ColorImage>>>,
    last_poll: Option<Instant>,
    frame_pending: bool,
    pressed: u8,
    pointer: Option<Pos2>,
    dialog_answer: String,
    dialog_user: String,
    dialog_password: String,
    dialog_sent: bool,
}

fn command(thread: &str, id: &str, action: &str, extra: Value) -> Value {
    let mut value =
        json!({"type": "preview", "threadId": thread, "value": {"viewId": id, "action": action}});
    if let (Some(target), Some(extra)) = (value["value"].as_object_mut(), extra.as_object()) {
        target.extend(extra.clone());
    }
    value
}

impl Preview {
    pub fn visible(&self) -> bool {
        self.view.is_some()
    }

    pub fn toggle(&mut self, thread: &str) -> Value {
        if let Some(view) = self.view.take() {
            return command(&view.thread, &view.id, "hide", Value::Null);
        }
        let id = crate::new_thread::request_id();
        let open = command(thread, &id, "view", Value::Null);
        self.view = Some(View {
            thread: thread.into(),
            id,
            tabs: Vec::new(),
            can_operate: false,
            busy: false,
            address: String::new(),
            reported_address: String::new(),
            error: None,
            stream: None,
        });
        open
    }

    pub fn clear(&mut self) {
        self.view = None;
    }

    pub fn receive(
        &mut self,
        ctx: &egui::Context,
        kind: &str,
        thread: Option<&str>,
        value: &Value,
    ) {
        let Some(view) = &mut self.view else {
            return;
        };
        if thread != Some(view.thread.as_str()) || value["viewId"].as_str() != Some(&view.id) {
            return;
        }
        match kind {
            "previewTabs" => {
                if let Ok(tabs) = Vec::<Tab>::deserialize(&value["tabs"]) {
                    view.tabs = tabs;
                }
                view.can_operate = value["canOperate"] == true;
                view.busy = value["busy"] == true;
                view.update_address();
            }
            "previewError" => view.error = value["message"].as_str().map(str::to_owned),
            "previewActive" => {
                view.error = None;
                view.stream = value["streamId"]
                    .as_u64()
                    .zip(value["tabId"].as_str())
                    .map(|(id, tab)| Stream::new(id, tab.to_owned()));
                view.reported_address.clear();
                view.update_address();
            }
            _ => {
                let Some(stream) = &mut view.stream else {
                    return;
                };
                if value["streamId"].as_u64() == Some(stream.id) {
                    stream.receive(ctx, kind, value);
                }
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Vec<Value> {
        let Some(view) = &mut self.view else {
            return Vec::new();
        };
        view.show(ui)
    }
}

fn button(ui: &mut egui::Ui, title: &'static str, enabled: bool) -> bool {
    Button::new(title).enabled(enabled).show(ui).clicked()
}

impl View {
    fn update_address(&mut self) {
        let Some(tab) = self
            .stream
            .as_ref()
            .and_then(|stream| self.tabs.iter().find(|item| item.tab_id == stream.tab))
        else {
            return;
        };
        let Some(url) = &tab.nav_status.url else {
            return;
        };
        if self.address == self.reported_address || self.reported_address.is_empty() {
            self.address.clone_from(url);
        }
        self.reported_address.clone_from(url);
    }

    fn show(&mut self, ui: &mut egui::Ui) -> Vec<Value> {
        let mut commands = Vec::new();
        let send = |action, extra| command(&self.thread, &self.id, action, extra);
        let active = self.stream.as_ref();
        ui.horizontal_wrapped(|ui| {
            for (index, tab) in self.tabs.iter().enumerate() {
                let label = tab
                    .nav_status
                    .title
                    .as_deref()
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Tab {}", index + 1));
                if ui
                    .selectable_label(active.is_some_and(|stream| stream.tab == tab.tab_id), label)
                    .clicked()
                {
                    commands.push(send("attach", json!({"tabId": tab.tab_id})));
                }
            }
            if button(ui, "Refresh previews", !self.busy) {
                commands.push(send("list", Value::Null));
            }
            if let Some(stream) = active
                && button(ui, "Close preview tab", self.can_operate && !self.busy)
            {
                commands.push(send("closeTab", json!({"tabId": stream.tab})));
            }
        });
        let may_input = active.is_some_and(Stream::has_control);
        let mut go = false;
        ui.horizontal_wrapped(|ui| {
            let address = ui.add(
                egui::TextEdit::singleline(&mut self.address)
                    .hint_text("http://localhost:3000")
                    .char_limit(2048)
                    .desired_width((ui.available_width() - 145.0).max(160.0)),
            );
            let has_url = !self.address.trim().is_empty();
            let enter =
                has_url && address.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
            go = button(ui, "Go", has_url && may_input) || enter;
            let can_open = has_url && self.can_operate && !self.busy;
            let open = button(ui, "Open preview tab", can_open);
            if open || (enter && active.is_none() && can_open) {
                commands.push(send("open", json!({"url": self.address.trim()})));
            }
        });
        if self.busy {
            ui.spinner();
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let Some(stream) = &mut self.stream else {
            if self.tabs.is_empty() {
                ui.weak("Open a page on the connected server to start a preview.");
            }
            return commands;
        };
        let tab = self.tabs.iter().find(|tab| tab.tab_id == stream.tab);
        if let Some(description) = tab.and_then(|tab| tab.nav_status.description.as_deref()) {
            ui.colored_label(ui.visuals().error_fg_color, description);
        }
        let mut inputs = Vec::new();
        if go && may_input {
            inputs.push(json!({"type":"navigate", "url":self.address.trim()}));
        }
        ui.horizontal_wrapped(|ui| {
            let control = stream.control.as_ref();
            let status = control.map_or("Connecting…", |control| {
                if !control.can_operate {
                    return "Read-only";
                }
                match control.controller.as_str() {
                    "you" => "You have control",
                    "agent" => "Agent has control",
                    "another-viewer" => "Another viewer has control",
                    _ => "Watching",
                }
            });
            ui.label(stream.status.as_deref().unwrap_or(status));
            if button(
                ui,
                "Take control",
                stream.connected && control.is_some_and(|c| c.can_operate) && !may_input,
            ) {
                inputs.push(json!({"type":"takeControl"}));
            }
            if button(ui, "Release control", may_input) {
                inputs.push(json!({"type":"releaseControl"}));
            }
            if button(
                ui,
                "Back",
                may_input && tab.is_some_and(|tab| tab.can_go_back),
            ) {
                inputs.push(json!({"type":"history","delta":-1}));
            }
            if button(
                ui,
                "Forward",
                may_input && tab.is_some_and(|tab| tab.can_go_forward),
            ) {
                inputs.push(json!({"type":"history","delta":1}));
            }
            if button(ui, "Reload", may_input) {
                inputs.push(json!({"type":"reload"}));
            }
            if button(ui, "Stop loading", may_input) {
                inputs.push(json!({"type":"stopLoading"}));
            }
        });
        stream.show_special(ui, &mut inputs);
        stream.display(ui, &mut inputs);
        if let Some(control) = &stream.control {
            for input in inputs {
                commands.push(send(
                    "input",
                    json!({"streamId":stream.id,"generation":control.generation,"input":input}),
                ));
            }
        }
        if stream.poll_frame(ui.ctx()) {
            commands.push(send("frame", json!({"streamId":stream.id})));
        }
        commands
    }
}

impl Stream {
    fn new(id: u64, tab: String) -> Self {
        Self {
            id,
            tab,
            connected: false,
            control: None,
            status: None,
            viewport: None,
            menu: None,
            texture: None,
            decoding: None,
            last_poll: None,
            frame_pending: false,
            pressed: 0,
            pointer: None,
            dialog_answer: String::new(),
            dialog_user: String::new(),
            dialog_password: String::new(),
            dialog_sent: false,
        }
    }

    fn has_control(&self) -> bool {
        self.connected
            && self
                .control
                .as_ref()
                .is_some_and(|control| control.can_operate && control.controller == "you")
    }

    fn receive(&mut self, ctx: &egui::Context, kind: &str, value: &Value) {
        match kind {
            "previewStatus" => {
                self.connected = value["connected"] == true;
                self.status = value["message"].as_str().map(str::to_owned);
                if !self.connected {
                    self.control = None;
                    self.menu = None;
                    self.texture = None;
                    self.decoding = None;
                    self.frame_pending = false;
                    self.dialog_user.clear();
                    self.dialog_password.clear();
                    self.pressed = 0;
                }
            }
            "previewControl" => {
                let Ok(control) = Control::deserialize(value) else {
                    return;
                };
                let previous = self.control.as_ref();
                if previous.map(|before| before.generation) != Some(control.generation) {
                    self.pressed = 0;
                }
                if previous.and_then(|before| before.dialog.as_ref()) != control.dialog.as_ref() {
                    self.dialog_answer = control
                        .dialog
                        .as_ref()
                        .map_or_else(String::new, |dialog| dialog.default_value.clone());
                    self.dialog_user.clear();
                    self.dialog_password.clear();
                    self.dialog_sent = false;
                }
                self.control = Some(control);
            }
            "previewViewport" => {
                let dimensions = value["width"].as_u64().zip(value["height"].as_u64());
                self.viewport = dimensions
                    .filter(|&(w, h)| (1..=7680).contains(&w) && (1..=4320).contains(&h))
                    .map(|(width, height)| egui::vec2(width as f32, height as f32));
            }
            "previewMenu" => self.menu = PageMenu::deserialize(&value["menu"]).ok(),
            "previewClipboard" if self.has_control() => {
                if let Some(text) = value["text"].as_str() {
                    ctx.copy_text(text.to_owned());
                }
            }
            "previewFrame" if self.connected && self.frame_pending => {
                self.frame_pending = false;
                let Some(jpeg) = value["jpeg"]
                    .as_str()
                    .filter(|jpeg| jpeg.len() <= MAX_JPEG.div_ceil(3) * 4)
                else {
                    return;
                };
                let data = jpeg.to_owned();
                let ctx = ctx.clone();
                let (send, receive) = mpsc::channel();
                self.decoding = Some(receive);
                std::thread::spawn(move || {
                    let frame = STANDARD
                        .decode(data)
                        .ok()
                        .and_then(|bytes| decode_jpeg(&bytes));
                    let _ = send.send(frame);
                    ctx.request_repaint();
                });
            }
            _ => {}
        }
    }

    fn poll_frame(&mut self, ctx: &egui::Context) -> bool {
        if let Some(decoding) = &self.decoding {
            match decoding.try_recv() {
                Ok(frame) => {
                    self.decoding = None;
                    if let Some(frame) = frame {
                        if let Some(texture) = &mut self.texture {
                            texture.set(frame, egui::TextureOptions::LINEAR);
                        } else {
                            self.texture = Some(ctx.load_texture(
                                "Browser preview",
                                frame,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => self.decoding = None,
            }
        }
        if !self.connected || self.frame_pending {
            return false;
        }
        if let Some(remaining) = self
            .last_poll
            .and_then(|last| FRAME_INTERVAL.checked_sub(last.elapsed()))
        {
            ctx.request_repaint_after(remaining);
            return false;
        }
        self.frame_pending = true;
        self.last_poll = Some(Instant::now());
        true
    }

    fn show_special(&mut self, ui: &mut egui::Ui, inputs: &mut Vec<Value>) {
        if !self.has_control() {
            return;
        }
        if let Some(dialog) = self.control.as_ref().and_then(|c| c.dialog.as_ref()) {
            ui.group(|ui| {
                ui.label(&dialog.message);
                if dialog.auth_challenge_id.is_some() {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.dialog_user)
                            .hint_text("Username")
                            .char_limit(2048),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.dialog_password)
                            .hint_text("Password")
                            .password(true)
                            .char_limit(2048),
                    );
                } else if dialog.kind == "prompt" {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.dialog_answer)
                            .hint_text("Response")
                            .char_limit(4096),
                    );
                }
                ui.horizontal(|ui| {
                    let accept = button(ui, "Accept dialog", !self.dialog_sent);
                    let dismiss = button(ui, "Dismiss dialog", !self.dialog_sent);
                    if accept || dismiss {
                        let mut input = json!({"type":"dialog","accept":accept});
                        if let Some(challenge) = &dialog.auth_challenge_id {
                            input["authChallengeId"] = json!(challenge);
                            if accept {
                                input["username"] = json!(&self.dialog_user);
                                input["password"] = json!(&self.dialog_password);
                            }
                        } else if accept && dialog.kind == "prompt" {
                            input["promptText"] = json!(&self.dialog_answer);
                        }
                        self.dialog_user.clear();
                        self.dialog_password.clear();
                        self.dialog_sent = true;
                        inputs.push(input);
                    }
                });
            });
        } else if let Some(menu) = &self.menu {
            ui.menu_button("Page options", |ui| {
                for (index, option) in menu.options.iter().enumerate() {
                    if ui
                        .add_enabled(!option.disabled, egui::Button::new(&option.label))
                        .clicked()
                    {
                        inputs.push(json!({"type":"selectMenu","id":menu.id,"index":index}));
                        ui.close();
                    }
                }
            });
        }
    }

    fn display(&mut self, ui: &mut egui::Ui, inputs: &mut Vec<Value>) {
        let Some(texture) = &self.texture else {
            ui.weak("Waiting for a browser frame…");
            return;
        };
        let interactive =
            self.has_control() && self.control.as_ref().is_some_and(|c| c.dialog.is_none());
        let viewport = self.viewport.unwrap_or_else(|| texture.size_vec2());
        let size = ui.available_size().max(egui::vec2(1.0, 1.0));
        let fitted = viewport * (size.x / viewport.x).min(size.y / viewport.y);
        let (outer, response) = ui.allocate_exact_size(
            size,
            if interactive {
                egui::Sense::click_and_drag()
            } else {
                egui::Sense::hover()
            },
        );
        let fitted = Rect::from_center_size(outer.center(), fitted);
        ui.painter().rect_filled(outer, 0.0, Color32::BLACK);
        ui.painter().image(
            texture.id(),
            fitted,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        if interactive {
            self.page_input(ui, &response, fitted, viewport, inputs);
        }
    }

    fn page_input(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        fitted: Rect,
        viewport: Vec2,
        output: &mut Vec<Value>,
    ) {
        let (events, modifiers) = ui.input(|input| (input.events.clone(), input.modifiers));
        for event in events {
            let input = match event {
                egui::Event::PointerMoved(pos) => {
                    self.pointer = Some(pos);
                    if (fitted.contains(pos) && response.contains_pointer()) || self.pressed != 0 {
                        mouse(
                            "move",
                            "none",
                            self.pressed,
                            0,
                            modifiers,
                            page_position(fitted, viewport, pos),
                        )
                    } else {
                        continue;
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    self.pointer = Some(pos);
                    let (button, bit) = match button {
                        egui::PointerButton::Primary => ("left", 1),
                        egui::PointerButton::Secondary => ("right", 2),
                        egui::PointerButton::Middle => ("middle", 4),
                        _ => continue,
                    };
                    if pressed && fitted.contains(pos) && response.contains_pointer() {
                        response.request_focus();
                        self.pressed |= bit;
                    } else if !pressed && self.pressed & bit != 0 {
                        self.pressed &= !bit;
                    } else {
                        continue;
                    }
                    let count = if response.double_clicked() { 2 } else { 1 };
                    mouse(
                        if pressed { "down" } else { "up" },
                        button,
                        self.pressed,
                        count,
                        modifiers,
                        page_position(fitted, viewport, pos),
                    )
                }
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } => {
                    let Some(pos) = self.pointer.filter(|pos| fitted.contains(*pos)) else {
                        continue;
                    };
                    let (x, y) = page_position(fitted, viewport, pos);
                    let scale = match unit {
                        egui::MouseWheelUnit::Point => 1.0,
                        egui::MouseWheelUnit::Line => 32.0,
                        egui::MouseWheelUnit::Page => viewport.y,
                    };
                    json!({"type":"wheel","x":x,"y":y,"deltaX":-delta.x*scale,"deltaY":-delta.y*scale,"modifiers":modifier_bits(modifiers)})
                }
                egui::Event::Text(text) | egui::Event::Paste(text)
                    if response.has_focus() && !text.is_empty() =>
                {
                    json!({"type":"text","text":text})
                }
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } if response.has_focus() => {
                    let Some((key, code, key_code)) = browser_key(key, physical_key, modifiers)
                    else {
                        continue;
                    };
                    json!({"type":"key","action":if pressed {"down"} else {"up"},"key":key,"code":code,"keyCode":key_code,"modifiers":modifier_bits(modifiers)})
                }
                _ => continue,
            };
            output.push(input);
        }
    }
}

fn decode_jpeg(bytes: &[u8]) -> Option<egui::ColorImage> {
    if !bytes.starts_with(&[255, 216]) || bytes.len() > MAX_JPEG {
        return None;
    }
    let reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg);
    let (width, height) = reader.into_dimensions().ok()?;
    if width > 1600 || height > 1200 {
        return None;
    }
    crate::image_preview::thumbnail(bytes, 1600)
}

fn page_position(rect: Rect, viewport: Vec2, pos: Pos2) -> (f32, f32) {
    let relative = (pos - rect.min) / rect.size();
    (
        (relative.x.clamp(0.0, 1.0) * viewport.x).min(viewport.x - 1.0),
        (relative.y.clamp(0.0, 1.0) * viewport.y).min(viewport.y - 1.0),
    )
}

fn modifier_bits(m: egui::Modifiers) -> u8 {
    u8::from(m.alt)
        | (u8::from(m.ctrl) << 1)
        | (u8::from(m.mac_cmd) << 2)
        | (u8::from(m.shift) << 3)
}

fn mouse(
    action: &str,
    button: &str,
    buttons: u8,
    click_count: u8,
    mods: egui::Modifiers,
    (x, y): (f32, f32),
) -> Value {
    json!({"type":"mouse","action":action,"x":x,"y":y,"button":button,"buttons":buttons,"clickCount":click_count,"modifiers":modifier_bits(mods)})
}

fn browser_key(
    key: Key,
    physical: Option<Key>,
    mods: egui::Modifiers,
) -> Option<(String, String, u8)> {
    let (named, code) = match key {
        Key::Backspace => ("Backspace", 8),
        Key::Tab => ("Tab", 9),
        Key::Enter => ("Enter", 13),
        Key::Escape => ("Escape", 27),
        Key::PageUp => ("PageUp", 33),
        Key::PageDown => ("PageDown", 34),
        Key::End => ("End", 35),
        Key::Home => ("Home", 36),
        Key::ArrowLeft => ("ArrowLeft", 37),
        Key::ArrowUp => ("ArrowUp", 38),
        Key::ArrowRight => ("ArrowRight", 39),
        Key::ArrowDown => ("ArrowDown", 40),
        Key::Delete => ("Delete", 46),
        Key::Space => return Some((" ".into(), "Space".into(), 32)),
        _ => {
            let logical = key.name();
            let physical = physical.unwrap_or(key).name();
            let code = *physical.as_bytes().first()?;
            if logical.len() != 1 || physical.len() != 1 || !code.is_ascii_alphanumeric() {
                return None;
            }
            let scan = if code.is_ascii_digit() {
                format!("Digit{physical}")
            } else {
                format!("Key{physical}")
            };
            // Text insertion arrives separately as an egui text or paste event.
            let logical = if mods.shift {
                logical.to_ascii_uppercase()
            } else {
                logical.to_ascii_lowercase()
            };
            return Some((logical, scan, code.to_ascii_uppercase()));
        }
    };
    Some((named.into(), named.into(), code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_navigation_and_frames_are_scoped_to_the_current_view_and_stream() {
        let mut preview = Preview::default();
        let ctx = egui::Context::default();
        let first = preview.toggle("thread");
        let first_id = first["value"]["viewId"].as_str().unwrap();
        let emit = |preview: &mut Preview, kind, value| {
            preview.receive(&ctx, kind, Some("thread"), &value)
        };
        emit(
            &mut preview,
            "previewActive",
            json!({"viewId":first_id,"streamId":1,"tabId":"one"}),
        );
        preview.clear();
        let second = preview.toggle("thread");
        let second_id = second["value"]["viewId"].as_str().unwrap();
        emit(
            &mut preview,
            "previewActive",
            json!({"viewId":first_id,"streamId":1,"tabId":"one"}),
        );
        assert!(preview.view.as_ref().unwrap().stream.is_none());
        emit(
            &mut preview,
            "previewActive",
            json!({"viewId":second_id,"streamId":2,"tabId":"two"}),
        );
        emit(
            &mut preview,
            "previewStatus",
            json!({"viewId":second_id,"streamId":1,"connected":true}),
        );
        let stream = preview.view.as_ref().unwrap().stream.as_ref().unwrap();
        assert_eq!(stream.tab, "two");
        assert!(!stream.connected);
    }

    #[test]
    fn keyboard_uses_the_logical_value_and_physical_scan_code() {
        assert_eq!(
            browser_key(Key::A, Some(Key::Q), egui::Modifiers::SHIFT),
            Some(("A".into(), "KeyQ".into(), 81))
        );
        assert_eq!(
            browser_key(Key::Enter, None, egui::Modifiers::NONE),
            Some(("Enter".into(), "Enter".into(), 13))
        );
    }

    #[test]
    fn letterbox_coordinates_use_the_server_css_viewport_and_clip_drags() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), egui::vec2(200.0, 100.0));
        let page = egui::vec2(1200.0, 600.0);
        assert_eq!(
            page_position(rect, page, Pos2::new(110.0, 70.0)),
            (600.0, 300.0)
        );
        assert_eq!(
            page_position(rect, page, Pos2::new(-2.0, 250.0)),
            (0.0, 599.0)
        );
        assert!(decode_jpeg(b"not a JPEG").is_none());
    }
}
