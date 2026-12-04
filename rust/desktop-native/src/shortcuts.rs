use eframe::egui::{Event, Key, Modifiers};

/// The desktop Settings accelerator is Command+, on macOS and Control+, elsewhere.
pub fn take_settings(events: &mut Vec<Event>) -> bool {
    let mut pressed = false;
    events.retain(|event| {
        if let Event::Key {
            key: Key::Comma,
            modifiers,
            pressed: true,
            repeat,
            ..
        } = event
            && modifiers.matches_exact(Modifiers::COMMAND)
            && !(modifiers.mac_cmd && modifiers.ctrl)
        {
            pressed |= !repeat;
            false
        } else {
            true
        }
    });
    pressed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comma(modifiers: Modifiers, pressed: bool, repeat: bool) -> Event {
        Event::Key {
            key: Key::Comma,
            physical_key: Some(Key::Comma),
            modifiers,
            pressed,
            repeat,
        }
    }

    #[test]
    fn settings_uses_the_platform_command_modifier() {
        for modifier in [Modifiers::CTRL, Modifiers::MAC_CMD] {
            let mut events = vec![comma(Modifiers::COMMAND | modifier, true, false)];
            assert!(take_settings(&mut events));
            assert!(events.is_empty());
        }
    }

    #[test]
    fn settings_preserves_unrelated_input_and_consumes_repeats() {
        let mut events = vec![
            comma(Modifiers::NONE, true, false),
            comma(Modifiers::COMMAND | Modifiers::SHIFT, true, false),
            comma(Modifiers::COMMAND | Modifiers::ALT, true, false),
            comma(
                Modifiers::COMMAND | Modifiers::CTRL | Modifiers::MAC_CMD,
                true,
                false,
            ),
            comma(Modifiers::COMMAND, false, false),
            Event::Text(",".into()),
        ];
        let unrelated = events.clone();
        events.push(comma(Modifiers::COMMAND, true, true));
        assert!(!take_settings(&mut events));
        assert_eq!(events, unrelated);
    }
}
