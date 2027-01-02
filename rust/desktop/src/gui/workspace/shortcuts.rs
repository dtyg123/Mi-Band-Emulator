use super::Action;
use eframe::egui;

pub(super) fn shortcut(event: &egui::Event, active: usize, count: usize) -> Option<Action> {
    use egui::Key::*;

    let egui::Event::Key {
        key,
        pressed: true,
        repeat,
        modifiers,
        ..
    } = *event
    else {
        return None;
    };
    if active >= count {
        return None;
    }
    if key == F11 {
        return (modifiers.is_none() && !repeat).then_some(Action::Logs);
    }

    // On Windows and Linux, egui also sets `command` when Ctrl is held.
    if !modifiers.ctrl || modifiers.alt || modifiers.mac_cmd {
        return None;
    }

    let last = count - 1;
    match (key, modifiers.shift) {
        (T, false) if !repeat => Some(Action::Add),
        (O, false) if !repeat => Some(Action::AddFirmware),
        (W, false) if !repeat => Some(Action::Close(active)),
        (Tab | PageDown, false) => Some(Action::Select((active + 1) % count)),
        (Tab, true) | (PageUp, false) => {
            Some(Action::Select(active.checked_sub(1).unwrap_or(last)))
        }
        (PageUp, true) if active > 0 => Some(Action::Move(active, active - 1)),
        (PageDown, true) if active < last => Some(Action::Move(active, active + 1)),
        (Num9, false) => Some(Action::Select(last)),
        (_, false) => [Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8]
            .iter()
            .take(count)
            .position(|&digit| digit == key)
            .map(Action::Select),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{shortcut, Action};
    use eframe::egui::{Event, Key, Modifiers as M};

    fn press(key: Key, modifiers: M) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn add_close_and_logs_only_fire_on_initial_press() {
        for (key, modifiers, expected) in [
            (Key::T, M::CTRL, Action::Add),
            (Key::O, M::CTRL, Action::AddFirmware),
            (Key::W, M::CTRL | M::COMMAND, Action::Close(2)),
            (Key::F11, M::NONE, Action::Logs),
        ] {
            let mut event = press(key, modifiers);
            assert_eq!(shortcut(&event, 2, 4), Some(expected));
            if let Event::Key { repeat, .. } = &mut event {
                *repeat = true;
            }
            assert_eq!(shortcut(&event, 2, 4), None);
        }
    }

    #[test]
    fn tab_and_page_navigation_wrap_in_both_directions() {
        for (key, modifiers, from, to) in [
            (Key::Tab, M::CTRL, 2, 0),
            (Key::Tab, M::CTRL | M::SHIFT, 0, 2),
            (Key::PageDown, M::CTRL, 2, 0),
            (Key::PageUp, M::CTRL, 0, 2),
            (Key::PageDown, M::CTRL, 1, 2),
            (Key::PageUp, M::CTRL, 1, 0),
        ] {
            assert_eq!(
                shortcut(&press(key, modifiers), from, 3),
                Some(Action::Select(to))
            );
        }
    }

    #[test]
    fn reordering_uses_final_indices_and_stops_at_edges() {
        let left = press(Key::PageUp, M::CTRL | M::SHIFT);
        let right = press(Key::PageDown, M::CTRL | M::SHIFT);
        assert_eq!(shortcut(&left, 1, 3), Some(Action::Move(1, 0)));
        assert_eq!(shortcut(&right, 1, 3), Some(Action::Move(1, 2)));
        assert_eq!(shortcut(&left, 0, 3), None);
        assert_eq!(shortcut(&right, 2, 3), None);
        assert_eq!(shortcut(&left, 0, 1), None);
        assert_eq!(shortcut(&right, 0, 1), None);
    }

    #[test]
    fn digits_select_existing_tabs_and_nine_selects_the_last() {
        use Key::{Num0, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9};
        let digits = [Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8];
        for (index, key) in digits.into_iter().enumerate() {
            assert_eq!(
                shortcut(&press(key, M::CTRL), 9, 10),
                Some(Action::Select(index))
            );
        }
        assert_eq!(shortcut(&press(Num0, M::CTRL), 1, 10), None);
        assert_eq!(shortcut(&press(Num8, M::CTRL), 1, 7), None);
        assert_eq!(
            shortcut(&press(Num9, M::CTRL), 0, 3),
            Some(Action::Select(2))
        );
        assert_eq!(
            shortcut(&press(Num9, M::CTRL), 0, 12),
            Some(Action::Select(11))
        );
    }

    #[test]
    fn unrelated_modifier_combinations_are_ignored() {
        for key in [Key::T, Key::O, Key::W, Key::Num1, Key::Num9] {
            assert_eq!(shortcut(&press(key, M::CTRL | M::SHIFT), 1, 3), None);
        }
        for key in [
            Key::T,
            Key::O,
            Key::W,
            Key::Tab,
            Key::PageUp,
            Key::PageDown,
            Key::Num1,
        ] {
            for modifiers in [M::NONE, M::COMMAND, M::CTRL | M::ALT, M::CTRL | M::MAC_CMD] {
                assert_eq!(shortcut(&press(key, modifiers), 1, 3), None);
            }
        }
        for modifiers in [M::CTRL, M::SHIFT, M::ALT, M::COMMAND] {
            assert_eq!(shortcut(&press(Key::F11, modifiers), 1, 3), None);
        }
    }

    #[test]
    fn releases_and_device_input_do_not_trigger_shortcuts() {
        let mut event = press(Key::Tab, M::CTRL);
        if let Event::Key { pressed, .. } = &mut event {
            *pressed = false;
        }
        assert_eq!(shortcut(&event, 1, 3), None);
        assert_eq!(shortcut(&Event::PointerGone, 1, 3), None);
        assert_eq!(shortcut(&press(Key::F7, M::NONE), 1, 3), None);
    }

    #[test]
    fn invalid_workspace_state_is_ignored() {
        for event in [
            press(Key::F11, M::NONE),
            press(Key::T, M::CTRL),
            press(Key::W, M::CTRL),
            press(Key::Tab, M::CTRL),
            press(Key::Num9, M::CTRL),
            press(Key::PageDown, M::CTRL | M::SHIFT),
        ] {
            for (active, count) in [(0, 0), (3, 3), (usize::MAX, 2)] {
                assert_eq!(shortcut(&event, active, count), None);
            }
        }
    }
}
