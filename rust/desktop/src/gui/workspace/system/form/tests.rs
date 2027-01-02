use super::super::super::tests::context;
use super::{Command, Draft, Preview};
use eframe::egui::{vec2, Event, Key, Pos2, RawInput, Rect};
use n67_core::firmware::N67;

fn previewed(duplicate: bool) -> Draft {
    let preview = Preview::for_test(duplicate);
    Draft {
        source: Some(preview.source.clone()),
        preview: Some(preview),
        ..Default::default()
    }
}

fn press(draft: &mut Draft, key: Key, checking: bool, saving: bool) -> Command {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(720., 646.))),
        events: vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }],
        ..Default::default()
    };
    let mut command = Command::None;
    let _ = context().run_ui(raw, |ui| {
        let action = draft.show(ui, checking, saving, None);
        if !matches!(action, Command::None) {
            command = action;
        }
    });
    command
}

#[test]
fn enter_creates_with_the_previewed_or_custom_name() {
    let mut draft = previewed(false);
    let fw = N67.reference();
    let expected = format!("{} ({})", fw.profile.name, fw.version);
    assert!(
        matches!(press(&mut draft, Key::Enter, false, false), Command::Create(name) if name == expected)
    );
    draft.name = "  测试手环  ".into();
    assert!(
        matches!(press(&mut draft, Key::Enter, false, false), Command::Create(name) if name == "测试手环")
    );
}

#[test]
fn enter_rejects_invalid_names_and_duplicate_firmware() {
    let mut draft = previewed(false);
    draft.name = "非法/名称".into();
    assert!(matches!(
        press(&mut draft, Key::Enter, false, false),
        Command::None
    ));
    assert_eq!(draft.name, "非法/名称");
    let mut duplicate = previewed(true);
    duplicate.name = "不同名称".into();
    assert!(matches!(
        press(&mut duplicate, Key::Enter, false, false),
        Command::None
    ));
}

#[test]
fn empty_and_checking_forms_allow_cancel_but_not_creation() {
    let mut draft = Draft::default();
    for checking in [false, true] {
        assert!(matches!(
            press(&mut draft, Key::Enter, checking, false),
            Command::None
        ));
        assert!(matches!(
            press(&mut draft, Key::Escape, checking, false),
            Command::Cancel
        ));
    }
}

#[test]
fn saving_blocks_resubmission_and_cancel() {
    let mut draft = previewed(false);
    for key in [Key::Enter, Key::Escape] {
        assert!(matches!(press(&mut draft, key, false, true), Command::None));
    }
}
