use super::*;

fn three_boards() -> (Workspace, Vec<mpsc::Receiver<GuiEvent>>) {
    let (mut ws, mut rx) = boards();
    let (mut hub, events) = GuiHub::new();
    hub.id = ws.next_id;
    ws.next_id += 1;
    let mut app = SimulatorApp::new(hub, n67_core::firmware::N67.reference());
    app.in_session = true;
    ws.tabs.push(Tab { project: test_project(), import: Default::default(), app, panel: Default::default(), worker: None, failure: None });
    rx.push(events);
    (ws, rx)
}

fn active_id(ws: &Workspace) -> u64 { ws.tabs[ws.active].app.hub.id }

#[test]
fn closing_either_neighbor_keeps_the_middle_device_active() {
    let (mut ws, _rx) = three_boards();
    let ctx = context();
    ws.apply(Action::Select(1), &ctx);
    ws.apply(Action::Close(2), &ctx);
    render(&mut ws, &ctx, vec![]);
    assert_eq!((ws.tabs.len(), ws.active, active_id(&ws)), (2, 1, 2));
    ws.apply(Action::Close(0), &ctx);
    render(&mut ws, &ctx, vec![]);
    assert_eq!((ws.tabs.len(), ws.active, active_id(&ws)), (1, 0, 2));
}

#[test]
fn moving_active_and_background_tabs_preserves_identity() {
    let (mut ws, _rx) = three_boards();
    let ctx = context();
    ws.apply(Action::Move(0, 2), &ctx);
    assert_eq!((ws.active, active_id(&ws)), (2, 1));
    ws.apply(Action::Move(1, 2), &ctx);
    assert_eq!((ws.active, active_id(&ws)), (1, 1));
    assert_eq!(ws.tabs[2].app.hub.id, 3);
}

#[test]
fn close_right_follows_queued_ids_after_reordering() {
    let (mut ws, rx) = three_boards();
    let ctx = context();
    for tab in &mut ws.tabs { tab.app.save_name = Some(tab.label()); }
    ws.apply(Action::CloseRight(0), &ctx);
    assert_eq!(rx[1].try_recv(), Ok(GuiEvent::SaveAndClose));
    assert!(rx[2].try_recv().is_err());
    ws.apply(Action::Move(2, 0), &ctx); // [3, 1, 2] while 2 is saving.
    ws.tabs[2].app.hub.request_close();
    render(&mut ws, &ctx, vec![]);
    assert_eq!(rx[2].try_recv(), Ok(GuiEvent::SaveAndClose));
    ws.tabs[0].app.hub.request_close();
    render(&mut ws, &ctx, vec![]);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (1, 1));
    assert!(ws.close_queue.is_empty() && rx[0].try_recv().is_err());
}

#[test]
fn close_others_pauses_on_the_failed_background_save() {
    let (mut ws, rx) = three_boards();
    let ctx = context();
    for tab in &mut ws.tabs { tab.app.save_name = Some(tab.label()); }
    ws.apply(Action::Select(1), &ctx);
    ws.apply(Action::CloseOthers(1), &ctx);
    assert_eq!(rx[0].try_recv(), Ok(GuiEvent::SaveAndClose));
    assert_eq!(active_id(&ws), 2);
    ws.tabs[0].app.hub.close_failed("只读".into());
    render(&mut ws, &ctx, vec![]);
    render(&mut ws, &ctx, vec![]);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (3, 1));
    assert_eq!(ws.close_queue, [3]);
    assert!(rx.iter().all(|r| r.try_recv().is_err()));
}

#[test]
fn raw_input_consumes_reverse_tab_and_wraps_to_last() {
    let (mut ws, _rx) = three_boards();
    let mut raw = RawInput::default();
    raw.events.push(Event::Key {
        key: Key::Tab, physical_key: None, pressed: true, repeat: false,
        modifiers: egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
    });
    ws.raw_input_hook(&context(), &mut raw);
    assert_eq!(active_id(&ws), 3);
    assert!(raw.events.is_empty());
}

#[test]
fn bar_and_popup_right_clicks_do_not_toggle_device_tools() {
    let (mut ws, _rx) = boards();
    let ctx = context();
    ws.tabs[0].app.active_tool = None;
    let right_click = |y| RawInput {
        events: vec![Event::PointerButton {
            pos: Pos2::new(80., y), button: PointerButton::Secondary,
            pressed: true, modifiers: Default::default(),
        }],
        ..Default::default()
    };
    ws.raw_input_hook(&ctx, &mut right_click(BAR / 2.));
    assert_eq!(ws.tabs[0].app.active_tool, None);
    egui::Popup::open_id(&ctx, egui::Id::unique("tab_menu"));
    ws.raw_input_hook(&ctx, &mut right_click(BAR + 50.));
    assert_eq!(ws.tabs[0].app.active_tool, None);
    egui::Popup::close_all(&ctx);
    ws.raw_input_hook(&ctx, &mut right_click(BAR + 50.));
    assert_eq!(ws.tabs[0].app.active_tool, None);

    // Shortcuts and toolbar buttons still open panels, and device-area right-clicks never close them.
    let mut shortcut = RawInput {
        events: vec![Event::Key {
            key: Key::F6, physical_key: None, pressed: true, repeat: false,
            modifiers: Default::default(),
        }],
        ..Default::default()
    };
    ws.raw_input_hook(&ctx, &mut shortcut);
    assert_eq!(ws.tabs[0].app.active_tool, Some(Tool::Connection));
    ws.raw_input_hook(&ctx, &mut right_click(BAR + 50.));
    assert_eq!(ws.tabs[0].app.active_tool, Some(Tool::Connection));

    ws.tabs[0].app.active_tool = None;
    render(&mut ws, &ctx, vec![]);
    let power_btn = label_below_bar(&mut ws, &ctx, "电源");
    render(&mut ws, &ctx, vec![Event::PointerMoved(power_btn), primary(power_btn, true)]);
    render(&mut ws, &ctx, vec![primary(power_btn, false)]);
    assert_eq!(ws.tabs[0].app.active_tool, Some(Tool::Power));
    ws.raw_input_hook(&ctx, &mut right_click(BAR + 50.));
    assert_eq!(ws.tabs[0].app.active_tool, Some(Tool::Power));
}

fn click(ws: &mut Workspace, ctx: &Context, x: f32, button: PointerButton) {
    let pos = Pos2::new(x, 23.);
    render(ws, ctx, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        render(ws, ctx, vec![Event::PointerButton { pos, button, pressed, modifiers: Default::default() }]);
    }
    render(ws, ctx, vec![]);
}

#[test]
fn overflow_scrolls_without_switching_and_selects_the_visible_device() {
    let (mut ws, _rx) = three_boards();
    let ctx = context();
    for _ in 0..3 { ws.apply(Action::Add, &ctx); }
    render(&mut ws, &ctx, vec![]);
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line, delta: vec2(0., 1.), phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown, modifiers: Default::default(),
    };
    render(&mut ws, &ctx, vec![Event::PointerMoved(Pos2::new(64., 23.)), wheel]);
    assert_eq!(active_id(&ws), 6);
    click(&mut ws, &ctx, 64., PointerButton::Primary);
    assert_eq!(active_id(&ws), 2);
    click(&mut ws, &ctx, 19., PointerButton::Primary);
    click(&mut ws, &ctx, 64., PointerButton::Primary);
    assert_eq!(active_id(&ws), 1);
    click(&mut ws, &ctx, 538., PointerButton::Primary);
    assert_eq!(active_id(&ws), 1);
    click(&mut ws, &ctx, 64., PointerButton::Primary);
    assert_eq!(active_id(&ws), 2);
}

#[test]
fn background_close_targets_never_activate_the_device() {
    let (mut ws, _rx) = three_boards();
    let ctx = context();
    render(&mut ws, &ctx, vec![]);
    click(&mut ws, &ctx, 232., PointerButton::Middle);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (2, 1));
    click(&mut ws, &ctx, 354., PointerButton::Primary);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (1, 1));
    click(&mut ws, &ctx, 172., PointerButton::Primary);
    assert!(ws.tabs.is_empty());
}

#[test]
fn plus_and_device_buttons_have_independent_click_targets() {
    let (mut ws, _rx) = boards();
    let ctx = context();
    render(&mut ws, &ctx, vec![]);
    click(&mut ws, &ctx, 392., PointerButton::Primary);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (3, 3));
    click(&mut ws, &ctx, 224., PointerButton::Primary);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (3, 2));
}

fn primary(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() }
}

fn ctrl(key: Key) -> Event {
    Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL }
}

fn label_below_bar(ws: &mut Workspace, ctx: &Context, label: &str) -> Pos2 {
    let out = ctx.run_ui(RawInput::default(), |ui| ws.ui(ui, &mut eframe::Frame::_new_kittest()));
    out.shapes.iter().find_map(|shape| {
        let egui::Shape::Text(text) = &shape.shape else { return None };
        let center = text.pos + text.galley.size() * 0.5;
        (center.y > BAR && text.galley.text() == label && shape.clip_rect.contains(center)).then_some(center)
    }).unwrap_or_else(|| panic!("missing visible control: {label}"))
}

#[test]
fn cancelling_failed_close_releases_the_device_touch() {
    let (mut ws, rx) = boards();
    let ctx = context();
    ws.tabs[0].app.save_name = Some("A".into());
    render(&mut ws, &ctx, vec![]);
    let screen = ws.tabs[0].app.current_screen_rect.center();
    render(&mut ws, &ctx, vec![primary(screen, true)]);
    assert!(matches!(rx[0].try_recv(), Ok(GuiEvent::Touch { event: EV_DOWN, .. })));
    render(&mut ws, &ctx, vec![ctrl(Key::W)]);
    render(&mut ws, &ctx, vec![primary(screen, false)]);
    ws.tabs[0].app.hub.close_failed("只读".into());
    let back = label_below_bar(&mut ws, &ctx, "返回模拟器");
    render(&mut ws, &ctx, vec![Event::PointerMoved(back), primary(back, true)]);
    render(&mut ws, &ctx, vec![primary(back, false)]);
    assert!(!ws.tabs[0].app.closing);
    let events: Vec<_> = rx[0].try_iter().collect();
    assert!(events.contains(&GuiEvent::SaveAndClose));
    assert!(events.iter().any(|e| matches!(e, GuiEvent::Touch { event: EV_UP, .. })));
}

#[test]
fn space_before_logs_is_blank_or_used_for_more_tabs() {
    let (mut ws, _rx) = boards();
    let ctx = context();
    render(&mut ws, &ctx, vec![]);
    click(&mut ws, &ctx, 572., PointerButton::Primary);
    assert!(!egui::Popup::is_any_open(&ctx));
    assert_eq!((ws.tabs.len(), active_id(&ws)), (2, 1));

    for _ in 0..3 { ws.apply(Action::Add, &ctx); }
    ws.apply(Action::Select(0), &ctx);
    render(&mut ws, &ctx, vec![]);
    click(&mut ws, &ctx, 465., PointerButton::Primary);
    assert_eq!(active_id(&ws), 5);
    click(&mut ws, &ctx, 572., PointerButton::Primary);
    assert_eq!((ws.tabs.len(), active_id(&ws)), (6, 6));
}

#[test]
fn popup_blocks_same_frame_touch_even_when_a_shortcut_closes_it() {
    let (mut ws, rx) = boards();
    let ctx = context();
    render(&mut ws, &ctx, vec![]);
    let rect = ws.tabs[0].app.current_screen_rect;
    assert!(pointer_to_firmware(rect.center(), rect).is_some());
    egui::Popup::open_id(&ctx, egui::Id::unique("tab_menu"));
    render(&mut ws, &ctx, vec![primary(rect.center(), true), ctrl(Key::Num1)]);
    assert!(!egui::Popup::is_any_open(&ctx));
    assert!(rx[0].try_recv().is_err());
}
