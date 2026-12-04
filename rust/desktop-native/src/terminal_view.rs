use eframe::egui::{self, Color32, Event, Key};
use vt100::{Color, Screen};

fn color(value: Color, default: Color32) -> Color32 {
    const ANSI: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 49, 49],
        [13, 188, 121],
        [229, 229, 16],
        [36, 114, 200],
        [188, 63, 188],
        [17, 168, 205],
        [229, 229, 229],
        [102, 102, 102],
        [241, 76, 76],
        [35, 209, 139],
        [245, 245, 67],
        [59, 142, 234],
        [214, 112, 214],
        [41, 184, 219],
        [255, 255, 255],
    ];
    let [r, g, b] = match value {
        Color::Default => return default,
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Idx(i @ 0..=15) => ANSI[usize::from(i)],
        Color::Idx(i @ 16..=231) => {
            let n = i - 16;
            let level = |v| [0, 95, 135, 175, 215, 255][usize::from(v)];
            [level(n / 36), level(n / 6 % 6), level(n % 6)]
        }
        Color::Idx(i) => [8 + (i - 232) * 10; 3],
    };
    Color32::from_rgb(r, g, b)
}

fn key_input(key: Key, mods: egui::Modifiers, application_cursor: bool) -> Option<String> {
    let suffix = match key {
        Key::ArrowUp => 'A',
        Key::ArrowDown => 'B',
        Key::ArrowRight => 'C',
        Key::ArrowLeft => 'D',
        Key::Home => 'H',
        Key::End => 'F',
        _ => '\0',
    };
    let modifier = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    if suffix != '\0' {
        if modifier > 1 {
            return Some(format!("\x1b[1;{modifier}{suffix}"));
        }
        let prefix = if application_cursor { "\x1bO" } else { "\x1b[" };
        return Some(format!("{prefix}{suffix}"));
    }
    if mods.ctrl && !mods.alt && !mods.mac_cmd {
        let name = key.name().as_bytes();
        if let [c @ b'A'..=b'Z'] = name {
            return Some(char::from(c - b'A' + 1).to_string());
        }
    }
    let sequence = match key {
        Key::Enter => "\r",
        Key::Escape => "\x1b",
        Key::Tab if mods.shift => "\x1b[Z",
        Key::Tab => "\t",
        Key::Backspace => "\x7f",
        Key::Delete => "\x1b[3~",
        Key::Insert => "\x1b[2~",
        Key::PageUp => "\x1b[5~",
        Key::PageDown => "\x1b[6~",
        _ => return None,
    };
    Some(sequence.into())
}

// Match the Ghostty clipboard encoder used by the web client. Control keys typed
// at the terminal still pass through key_input.
fn encode_paste(text: &str, bracketed: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(text.len() + if bracketed { 12 } else { 0 });
    if bracketed {
        out.push_str("\x1b[200~");
    }
    for ch in text.chars() {
        out.push(match ch {
            '\0'
            | '\x03'..='\x05'
            | '\x08'
            | '\x0f'
            | '\x11'..='\x13'
            | '\x15'..='\x17'
            | '\x1a'..='\x1c'
            | '\x7f' => ' ',
            '\n' if !bracketed => '\r',
            other => other,
        });
    }
    if bracketed {
        out.push_str("\x1b[201~");
    }
    out
}

pub fn show(ui: &mut egui::Ui, screen: &Screen, (rows, cols): (u16, u16)) -> Vec<String> {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let fg = ui.visuals().text_color();
    let bg = ui.visuals().extreme_bg_color;
    let cell = ui
        .painter()
        .layout_no_wrap("M".into(), font.clone(), fg)
        .size();
    let (rect, response) =
        ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
    type Selection = ((u16, u16), (u16, u16));
    let selection_id = response.id.with("terminal-selection");
    let mut selection = ui.data(|d| d.get_temp::<Selection>(selection_id));
    let at = |pos: egui::Pos2| {
        let offset = pos - rect.min;
        (
            (offset.y / cell.y).floor().clamp(0., f32::from(rows - 1)) as u16,
            (offset.x / cell.x).floor().clamp(0., f32::from(cols - 1)) as u16,
        )
    };
    if response.dragged_by(egui::PointerButton::Primary)
        && let (Some(anchor), Some(end)) = (
            ui.input(|i| i.pointer.press_origin()),
            response.interact_pointer_pos(),
        )
    {
        response.request_focus();
        let (a, b) = (at(anchor), at(end));
        let range = (a.min(b), a.max(b));
        selection = Some(range);
        ui.data_mut(|d| d.insert_temp(selection_id, range));
    }
    if response.clicked() {
        selection = None;
        ui.data_mut(|d| d.remove::<Selection>(selection_id));
        response.request_focus();
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0., bg);
    for row in 0..rows {
        let mut col = 0;
        while col < cols {
            let Some(first) = screen.cell(row, col) else {
                break;
            };
            let start = col;
            let mut text = String::new();
            while col < cols {
                let Some(c) = screen.cell(row, col) else {
                    break;
                };
                // Start a new text run around wide glyphs so font fallback cannot shift the next cell.
                if col > start && (c.is_wide() || first.is_wide() && !c.is_wide_continuation()) {
                    break;
                }
                if (c.fgcolor(), c.bgcolor(), c.inverse(), c.underline())
                    != (
                        first.fgcolor(),
                        first.bgcolor(),
                        first.inverse(),
                        first.underline(),
                    )
                {
                    break;
                }
                if !c.is_wide_continuation() {
                    if c.has_contents() {
                        text.push_str(c.contents());
                    } else {
                        text.push(' ');
                    }
                }
                col += 1;
            }
            let mut ink = color(first.fgcolor(), fg);
            let mut paper = color(first.bgcolor(), bg);
            if first.inverse() {
                std::mem::swap(&mut ink, &mut paper);
            }
            let pos = rect.min + egui::vec2(f32::from(start) * cell.x, f32::from(row) * cell.y);
            let r =
                egui::Rect::from_min_size(pos, egui::vec2(f32::from(col - start) * cell.x, cell.y));
            if paper != bg {
                painter.rect_filled(r, 0., paper);
            }
            let visible = text.trim_end_matches(' ');
            if !visible.is_empty() {
                painter.text(pos, egui::Align2::LEFT_TOP, visible, font.clone(), ink);
            }
            if first.underline() {
                painter.line_segment([r.left_bottom(), r.right_bottom()], (1., ink));
            }
        }
    }
    if let Some(((first, x), (last, y))) = selection {
        for row in first..=last.min(rows - 1) {
            let left = if row == first { x.min(cols) } else { 0 };
            let right = if row == last {
                y.saturating_add(1).min(cols)
            } else {
                cols
            };
            let start = rect.min + egui::vec2(f32::from(left) * cell.x, f32::from(row) * cell.y);
            let size = egui::vec2(f32::from(right.saturating_sub(left)) * cell.x, cell.y);
            painter.rect_filled(
                egui::Rect::from_min_size(start, size),
                0.,
                ui.visuals().selection.bg_fill.gamma_multiply(0.45),
            );
        }
        if response.has_focus()
            && ui.input(|i| {
                i.events.iter().any(|e| matches!(e,Event::Copy) ||
            matches!(e,Event::Key{key:Key::C,pressed:true,modifiers,..} if modifiers.command))
            })
        {
            ui.ctx()
                .copy_text(screen.contents_between(first, x, last, y.saturating_add(1)));
        }
    }
    if !response.has_focus() {
        return Vec::new();
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            },
        )
    });
    if !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        let pos =
            rect.min + egui::vec2(f32::from(col) * cell.x, (f32::from(row) + 1.) * cell.y - 2.);
        painter.line_segment([pos, pos + egui::vec2(cell.x, 0.)], (2., fg));
    }
    ui.input(|input| {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Text(s) if !s.is_empty() => Some(s.clone()),
                Event::Paste(s) if !s.is_empty() => Some(encode_paste(s, screen.bracketed_paste())),
                Event::Copy if selection.is_none() && !cfg!(target_os = "macos") => {
                    Some("\x03".into())
                }
                Event::Key {
                    key: Key::C,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.command
                    && (selection.is_some() || input.events.contains(&Event::Copy)) =>
                {
                    None
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => key_input(*key, *modifiers, screen.application_cursor()),
                _ => None,
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paste_matches_ghostty_for_controls_and_preserves_unicode() {
        // Recorded from the web client's bundled ghostty_paste_encode for every C0 character.
        let controls: String = (0u8..32).map(char::from).collect();
        let expected =
            " \x01\x02   \x06\x07 \t\n\x0b\x0c\r\x0e \x10   \x14   \x18\x19   \x1d\x1e\x1f";
        assert_eq!(encode_paste(&controls, false), expected.replace('\n', "\r"));
        assert_eq!(
            encode_paste(&controls, true),
            format!("\x1b[200~{expected}\x1b[201~")
        );
        assert_eq!(encode_paste("\u{feff}😀\r\n\x7f", false), "\u{feff}😀\r\r ");
        assert_eq!(encode_paste("\x1b[201~", true), "\x1b[200~ [201~\x1b[201~");
        assert_eq!(encode_paste("", true), "");
    }

    #[test]
    fn application_cursor_and_modified_arrows() {
        let mut vt = vt100::Parser::new(2, 8, 0);
        vt.process(b"\x1b[?1h");
        assert_eq!(
            key_input(
                Key::ArrowUp,
                egui::Modifiers::NONE,
                vt.screen().application_cursor()
            )
            .as_deref(),
            Some("\x1bOA")
        );
        assert_eq!(
            key_input(Key::ArrowLeft, egui::Modifiers::CTRL, true).as_deref(),
            Some("\x1b[1;5D")
        );
        assert_eq!(
            key_input(Key::D, egui::Modifiers::CTRL, false).as_deref(),
            Some("\x04")
        );
    }
    #[test]
    fn indexed_cube_gray_and_truecolor() {
        let d = Color32::WHITE;
        assert_eq!(color(Color::Idx(196), d), Color32::RED);
        assert_eq!(color(Color::Idx(255), d), Color32::from_gray(238));
        assert_eq!(color(Color::Rgb(2, 3, 4), d), Color32::from_rgb(2, 3, 4));
    }

    #[test]
    fn dragging_then_copying_uses_the_terminal_selection_without_sending_interrupt() {
        let ctx = egui::Context::default();
        let mut vt = vt100::Parser::new(3, 12, 0);
        vt.process(b"native");
        let mut origin = egui::Pos2::ZERO;
        let mut cell = egui::Vec2::ZERO;
        let mut first = ctx.run_ui(Default::default(), |ui| {
            origin = ui.next_widget_position();
            cell = ui
                .painter()
                .layout_no_wrap(
                    "M".into(),
                    egui::TextStyle::Monospace.resolve(ui.style()),
                    Color32::WHITE,
                )
                .size();
            show(ui, vt.screen(), (3, 12));
        });
        first.textures_delta.clear();
        let start = origin + egui::vec2(cell.x * 0.25, cell.y * 0.5);
        let end = origin + egui::vec2(cell.x * 3.5, cell.y * 0.5);
        let frame = |events| {
            let mut writes = Vec::new();
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    writes = show(ui, vt.screen(), (3, 12));
                },
            );
            out.textures_delta.clear();
            (out.platform_output.commands, writes)
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![Event::PointerMoved(start), button(start, true)]);
        frame(vec![Event::PointerMoved(end)]);
        frame(vec![button(end, false)]);
        let (commands, writes) = frame(vec![Event::Copy]);
        assert!(
            commands
                .iter()
                .any(|c| matches!(c,egui::OutputCommand::CopyText(text) if text=="nati"))
        );
        assert!(writes.is_empty());
    }
}
