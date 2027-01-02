//! Local phone controls; changes are delivered to the simulated band by GuiEvent.
use crate::gui::{action, section, TimeSetting};
use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, RichText, Ui};
use n67_core::engine::{snapshot::DeviceState, CompanionLink as Link};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn install_font(ctx: &egui::Context, bytes: &'static [u8]) {
    let mut fonts = FontDefinitions::empty();
    fonts
        .font_data
        .insert("MiSans".into(), FontData::from_static(bytes).into());
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.insert(family, vec!["MiSans".into()]);
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
pub fn install_test_font(ctx: &egui::Context) {
    // Use egui's built-in test fonts on a clean checkout.
    let path = "../../guest/system/font/MiSans-Medium.ttf";
    if std::path::Path::new(path).is_file() {
        install_font(ctx, n67_core::engine::static_font(std::path::Path::new(path)).unwrap());
    }
}

const BEIJING_OFFSET: i64 = 8 * 3600;

pub struct Companion {
    link: Link,
    band_steps: u32,
    band_goal: u32,
    phone_steps: u32,
    phone_goal: u32,
    finding: bool,
    sync_requested: bool,
    confirm_unpair: bool,
    confirm_unpair_frame: Option<u64>,
}

impl Default for Companion {
    fn default() -> Self {
        Self {
            link: Link::Unpaired,
            band_steps: 0,
            band_goal: 0,
            phone_steps: 0,
            phone_goal: 0,
            finding: false,
            sync_requested: false,
            confirm_unpair: false,
            confirm_unpair_frame: None,
        }
    }
}

// Time and battery belong to the simulated device, independent of phone pairing.
pub struct DeviceSettings {
    time_bridge: bool,
    custom_time_text: String,
    custom_time_epoch: i64,
    time_anchor: Instant,
    pending_time: Option<(Instant, TimeSetting)>,
    applied_until: Option<Instant>,
    cached_time: Option<(i64, String, String)>,
    battery_bridge: bool,
    custom_battery: u8,
    battery_charging: bool,
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self::from_device(&DeviceState::default())
    }
}

impl DeviceSettings {
    fn from_device(device: &DeviceState) -> Self {
        let epoch = device.time.unwrap_or_else(current_unix_seconds);
        Self {
            time_bridge: device.time.is_none(),
            custom_time_text: format_utc_time(epoch.saturating_add(BEIJING_OFFSET)),
            custom_time_epoch: epoch,
            time_anchor: Instant::now(),
            pending_time: None,
            applied_until: None,
            cached_time: None,
            battery_bridge: device.battery.is_none(),
            custom_battery: device.battery.unwrap_or(80),
            battery_charging: device.charging
                && device.battery.is_some_and(|percent| percent < 100),
        }
    }

    pub(crate) fn restore(&mut self, device: &DeviceState) {
        *self = Self::from_device(device);
    }

    fn current_time(&self) -> i64 {
        if self.time_bridge {
            current_unix_seconds()
        } else {
            self.custom_time_epoch.saturating_add(self.time_anchor.elapsed().as_secs() as i64)
        }
    }

    fn follow_host(&mut self, follow: bool) {
        self.time_bridge = follow;
        let now = current_unix_seconds();
        self.custom_time_text = format_utc_time(now.saturating_add(BEIJING_OFFSET));
        self.custom_time_epoch = now;
        self.time_anchor = Instant::now();
        self.applied_until = None;
        let setting = if follow { TimeSetting::Host } else { TimeSetting::Custom(now) };
        self.pending_time = Some((Instant::now(), setting));
    }

    fn edit_time(&mut self, parsed: Option<i64>, submit: bool) {
        // A valid HH:MM can still be the start of HH:MM:SS. Do not send a
        // partial edit (or switch to the host clock) while the user types.
        self.applied_until = None;
        let delay = if submit { Duration::ZERO } else { Duration::from_millis(500) };
        self.pending_time = parsed.map(|t| (Instant::now() + delay, TimeSetting::Custom(t)));
    }

    pub fn take_time_update(&mut self, leaving_panel: bool) -> Option<TimeSetting> {
        let (due, setting) = self.pending_time?;
        if !leaving_panel && Instant::now() < due {
            return None;
        }
        self.pending_time = None;
        if let TimeSetting::Custom(epoch) = setting {
            let now = Instant::now();
            self.custom_time_epoch = epoch;
            self.time_anchor = now;
            self.applied_until = Some(now + Duration::from_secs(2));
        } else {
            self.applied_until = None;
        }
        Some(setting)
    }

    pub fn battery_setting(&self) -> crate::gui::BatterySetting {
        if self.battery_bridge {
            crate::gui::BatterySetting::Host
        } else if self.battery_charging && self.custom_battery < 100 {
            crate::gui::BatterySetting::Charging(self.custom_battery)
        } else {
            crate::gui::BatterySetting::Custom(self.custom_battery)
        }
    }

    pub fn sync_battery(&mut self, percent: u8, charging: bool) {
        if self.battery_bridge {
            return;
        }
        self.custom_battery = percent.min(100);
        self.battery_charging = charging && self.custom_battery < 100;
    }

    pub fn show_time(&mut self, ui: &mut Ui) {
        section(ui, "手环时间", |ui| {
            let mut follow = self.time_bridge;
            if ui.checkbox(&mut follow, "跟随本机时间").changed() {
                self.follow_host(follow);
            }
            if !self.time_bridge {
                ui.label("北京时间（UTC+8）· 可只填时分秒");
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.custom_time_text)
                        .desired_width(ui.available_width())
                        .hint_text("YYYY-MM-DD HH:MM:SS"),
                );
                let parsed = parse_input_time(&self.custom_time_text, self.current_time());
                let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let apply = ui.add_enabled_ui(parsed.is_some(), |ui| action(ui, "应用时间")).inner;
                if response.changed() || enter || apply {
                    self.edit_time(parsed, enter || apply);
                }
                if parsed.is_none() {
                    self.applied_until = None;
                    ui.colored_label(Color32::from_rgb(255, 145, 145), "时间无效，保留原设置");
                } else if let Some(until) = self.applied_until {
                    let now = Instant::now();
                    if now < until {
                        ui.colored_label(Color32::LIGHT_GREEN, "✓ 已应用");
                        ui.ctx().request_repaint_after(until.saturating_duration_since(now));
                    } else {
                        self.applied_until = None;
                        ui.weak("YYYY-MM-DD HH:MM:SS 或 HH:MM[:SS]");
                    }
                } else {
                    ui.weak("YYYY-MM-DD HH:MM:SS 或 HH:MM[:SS]");
                }
            }
            let now_utc = self.current_time();
            let cache = match &self.cached_time {
                Some((sec, _, _)) if *sec == now_utc => self.cached_time.as_ref().unwrap(),
                _ => {
                    let beijing = format_utc_time(now_utc.saturating_add(BEIJING_OFFSET));
                    let utc = format_utc_time(now_utc);
                    self.cached_time.insert((
                        now_utc,
                        format!("当前手环时间（UTC+8）\n{beijing}"),
                        format!("UTC: {utc}"),
                    ))
                }
            };
            ui.label(cache.1.as_str());
            ui.weak(cache.2.as_str());
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            if let Some((due, _)) = self.pending_time {
                ui.ctx().request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        });
        ui.weak("存档会保留时间设置。");
    }

    pub fn show_battery(&mut self, ui: &mut Ui) {
        section(ui, "手环电量", |ui| {
            if ui.checkbox(&mut self.battery_bridge, "跟随系统电量").changed()
                && self.battery_bridge
            {
                self.battery_charging = false;
            }
            if !self.battery_bridge {
                ui.spacing_mut().slider_width = ui.available_width() - 64.;
                ui.add(egui::Slider::new(&mut self.custom_battery, 0..=100).suffix("%"));
                if self.custom_battery >= 100 {
                    self.battery_charging = false;
                }
                ui.add_enabled(
                    self.custom_battery < 100,
                    egui::Checkbox::new(&mut self.battery_charging, "模拟充电"),
                );
                if self.battery_charging {
                    ui.weak("每 5 秒增加 1%，到 100% 后自动停止。");
                }
            }
        });
        ui.weak("存档会保留电量和模拟充电设置。");
    }
}

impl Companion {
    const INITIAL_GOAL: u32 = 8000;
    const MAX_STEPS: u32 = 999_999;

    fn cancel_unpair(&mut self) {
        self.confirm_unpair = false;
        self.confirm_unpair_frame = None;
    }

    pub(crate) fn restore(&mut self, device: &DeviceState) {
        *self = Self::default();
        if device.link == Link::Unpaired {
            return;
        }
        // Only the band is saved. Seed the phone without requesting a sync,
        // including when the saved pairing is offline.
        self.link = device.link;
        self.band_steps = device.steps.unwrap_or_default().min(Self::MAX_STEPS);
        self.band_goal = device.goal.map(u32::from).unwrap_or(Self::INITIAL_GOAL);
        self.phone_steps = self.band_steps;
        self.phone_goal = self.band_goal;
    }

    pub fn state(&self) -> (Link, u32, u32, bool) {
        (self.link, self.band_steps, self.band_goal, self.finding)
    }

    pub fn set_finding(&mut self, active: bool) {
        self.finding = active && self.link == Link::Connected;
    }

    pub fn take_sync_request(&mut self) -> bool {
        std::mem::take(&mut self.sync_requested)
    }
    fn connect(&mut self) {
        self.cancel_unpair();
        match self.link {
            Link::Unpaired => {
                self.band_steps = 3280;
                self.phone_goal = Self::INITIAL_GOAL;
            }
            Link::Offline => (),
            Link::Connected => return,
        }
        self.link = Link::Connected;
        self.sync();
    }

    fn sync(&mut self) {
        if self.link == Link::Connected {
            self.phone_steps = self.band_steps;
            self.band_goal = self.phone_goal;
            self.sync_requested = true;
        }
    }

    fn disconnect(&mut self) {
        if self.link == Link::Connected {
            self.link = Link::Offline;
            self.finding = false;
            self.cancel_unpair();
        }
    }

    pub fn show_connection(&mut self, ui: &mut Ui, name: &str, pending: bool) {
        let frame_nr = ui.ctx().cumulative_frame_nr();
        if self.link != Link::Offline
            || self
                .confirm_unpair_frame
                .is_some_and(|last| !(last..=last.saturating_add(1)).contains(&frame_nr))
        {
            self.cancel_unpair();
        }
        section(ui, "小米运动健康", |ui| {
            let (status, color) = match self.link {
                _ if pending => ("等待手环响应…", Color32::LIGHT_BLUE),
                Link::Unpaired => ("未配对", Color32::LIGHT_GRAY),
                Link::Offline => ("已断开 · 保留配对", Color32::LIGHT_GRAY),
                Link::Connected if self.finding => ("正在查找 · 模拟振动", Color32::LIGHT_GREEN),
                Link::Connected => ("已模拟连接", Color32::LIGHT_GREEN),
            };
            ui.horizontal(|ui| {
                ui.label(name);
                ui.colored_label(color, status);
            });
            match self.link {
                Link::Unpaired => {
                    ui.label("在手环上选择语言，进入“连接设备”页后发起配对。");
                    if action(ui, "发起模拟配对") {
                        self.connect();
                    }
                }
                Link::Connected => {
                    if action(ui, if self.finding { "停止查找" } else { "查找手环" }) {
                        self.finding = !self.finding;
                    }
                    if action(ui, "断开连接") {
                        self.disconnect();
                    }
                }
                Link::Offline => {
                    const DANGER: Color32 = Color32::from_rgb(255, 154, 151);
                    if action(ui, "重新连接并同步") {
                        self.connect();
                    }
                    if !self.confirm_unpair {
                        if ui
                            .add_sized(
                                [ui.available_width(), 36.],
                                egui::Button::new(
                                    RichText::new("解除配对并清除示例数据").size(14.).color(DANGER),
                                ),
                            )
                            .clicked()
                        {
                            self.confirm_unpair = true;
                            self.confirm_unpair_frame = Some(frame_nr);
                        }
                    } else {
                        self.confirm_unpair_frame = Some(frame_nr);
                        ui.colored_label(DANGER, "将清除当前模拟配对与示例步数，确认继续？");
                        ui.horizontal(|ui| {
                            let gap = ui.spacing().item_spacing.x;
                            let avail = (ui.available_width() - gap).max(2.);
                            let confirm_w = avail * 0.62;
                            let cancel_w = avail - confirm_w;
                            if ui
                                .add_sized(
                                    [confirm_w, 36.],
                                    egui::Button::new(
                                        RichText::new("确认解除配对").size(14.).color(DANGER),
                                    ),
                                )
                                .clicked()
                            {
                                *self = Self::default();
                            }
                            if ui
                                .add_sized(
                                    [cancel_w, 36.],
                                    egui::Button::new(RichText::new("取消").size(14.)),
                                )
                                .clicked()
                            {
                                self.cancel_unpair();
                            }
                        });
                    }
                }
            }
        });
        ui.weak("仅在本机模拟连接，不会绑定真实手机。");
    }

    pub fn show_activity(&mut self, ui: &mut Ui, pending: bool) {
        section(ui, "手环步数", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} 步", self.band_steps)).size(24.));
                ui.weak(format!("目标 {} 步", self.band_goal));
            });
            ui.add(egui::ProgressBar::new(self.band_steps as f32 / self.band_goal.max(1) as f32)
                .desired_height(6.)
                .fill(Color32::from_rgb(95, 211, 173)));
            if action(ui, "模拟行走 100 步") {
                self.band_steps = self.band_steps.saturating_add(100).min(Self::MAX_STEPS);
            }
            ui.horizontal(|ui| {
                let gap = ui.spacing().item_spacing.x;
                let half = ((ui.available_width() - gap) * 0.5).max(1.);
                if ui
                    .add_sized([half, 32.], egui::Button::new(RichText::new("+1000 步").size(14.)))
                    .clicked()
                {
                    self.band_steps = self.band_steps.saturating_add(1000).min(Self::MAX_STEPS);
                }
                if ui
                    .add_sized([half, 32.], egui::Button::new(RichText::new("设为达标").size(14.)))
                    .clicked()
                {
                    self.band_steps = self.band_goal.clamp(1, Self::MAX_STEPS);
                }
            });
            ui.horizontal(|ui| {
                ui.label("直接设置步数");
                ui.add(
                    egui::DragValue::new(&mut self.band_steps)
                        .range(0..=Self::MAX_STEPS)
                        .speed(50)
                        .update_while_editing(false),
                );
            });
        });
        section(ui, "虚拟手机", |ui| {
            ui.label(format!("已同步 {} 步", self.phone_steps));
            ui.label("目标步数");
            ui.spacing_mut().slider_width = ui.available_width() - 72.;
            ui.add(egui::Slider::new(&mut self.phone_goal, 1000..=20000).step_by(500.));
            if self.link == Link::Connected {
                if action(ui, "同步步数和目标") {
                    self.sync();
                }
            } else {
                ui.weak("已离线，仍可模拟行走。重新连接后自动同步步数和目标。");
            }
        });
        if pending {
            ui.weak("等待手环响应…");
        }
    }
}

fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_input_time(value: &str, current_utc: i64) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.ends_with(['Z', 'z']) {
        return parse_utc_time(trimmed, current_utc);
    }
    let beijing_now = current_utc.checked_add(BEIJING_OFFSET)?;
    parse_utc_time(trimmed, beijing_now)?.checked_sub(BEIJING_OFFSET)
}

fn parse_utc_time(value: &str, current_utc: i64) -> Option<i64> {
    let value = value.trim();
    let value = value.strip_suffix(['Z', 'z']).unwrap_or(value);
    let (days, time) = match value.split_once(['T', ' ']) {
        Some((date, time)) => (parse_date(date)?, time),
        None => (current_utc.div_euclid(86_400), value),
    };
    let mut parts = time.split(':');
    let pair = |s: &str| -> Option<i64> {
        if s.len() != 2 || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let hour = pair(parts.next()?)?;
    let minute = pair(parts.next()?)?;
    let second = pair(parts.next().unwrap_or("00"))?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    days.checked_mul(86_400)?.checked_add(hour * 3_600 + minute * 60 + second)
}

fn parse_date(date: &str) -> Option<i64> {
    fn digits(s: &str) -> Option<&str> {
        (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())).then_some(s)
    }
    let mut date_parts = date.split('-');
    let year = i64::from(digits(date_parts.next()?)?.parse::<u16>().ok()?);
    let month: u32 = digits(date_parts.next()?)?.parse().ok()?;
    let day: u32 = digits(date_parts.next()?)?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > days_in_month[(month - 1) as usize] {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

pub(crate) fn format_utc_time(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        day_seconds / 3_600,
        day_seconds / 60 % 60,
        day_seconds % 60
    )
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 {
        year / 400
    } else {
        (year - 399) / 400
    };
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 {
        days / 146_097
    } else {
        (days - 146_096) / 146_097
    };
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = month_part + if month_part < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_clears_find_and_sync_without_replaying_pairing() {
        let mut c = Companion::default();
        c.connect();
        c.set_finding(true);
        c.restore(&DeviceState {
            link: Link::Connected,
            steps: Some(0),
            goal: Some(9250),
            ..Default::default()
        });
        assert_eq!(c.state(), (Link::Connected, 0, 9250, false));
        assert_eq!((c.phone_steps, c.phone_goal), (0, 9250));
        assert!(!c.take_sync_request());

        c.restore(&DeviceState::default());
        assert_eq!(c.state(), (Link::Unpaired, 0, 0, false));
        assert_eq!((c.phone_steps, c.phone_goal), (0, 0));
        assert!(!c.take_sync_request());
        c.connect();
        assert_eq!(c.state(), (Link::Connected, 3280, 8000, false));
        assert!(c.take_sync_request());
    }

    #[test]
    fn restored_offline_pairing_waits_for_reconnect() {
        let mut c = Companion::default();
        c.restore(&DeviceState {
            link: Link::Offline,
            steps: Some(5432),
            goal: Some(12000),
            ..Default::default()
        });
        assert_eq!(c.state(), (Link::Offline, 5432, 12000, false));
        assert_eq!((c.phone_steps, c.phone_goal), (5432, 12000));
        assert!(!c.take_sync_request());
        c.band_steps += 100;
        c.connect();
        assert_eq!(c.state(), (Link::Connected, 5532, 12000, false));
        assert_eq!(c.phone_steps, 5532);
        assert!(c.take_sync_request());
    }

    #[test]
    fn restore_replaces_pending_time_and_switches_back_to_host() {
        use crate::gui::BatterySetting;
        let mut settings = DeviceSettings::default();
        settings.follow_host(false);
        settings.edit_time(Some(123), false);
        settings.restore(&DeviceState {
            time: Some(0),
            battery: Some(0),
            ..Default::default()
        });
        assert_eq!(settings.take_time_update(true), None);
        assert!(!settings.time_bridge);
        assert_eq!(settings.custom_time_epoch, 0);
        assert_eq!(settings.custom_time_text, "1970-01-01 08:00:00");
        assert_eq!(settings.battery_setting(), BatterySetting::Custom(0));
        settings.restore(&DeviceState::default());
        assert!(settings.time_bridge);
        assert_eq!(settings.battery_setting(), BatterySetting::Host);
    }

    #[test]
    fn panel_clicks_pair_and_sync() {
        let ctx = egui::Context::default();
        install_test_font(&ctx);
        let mut c = Companion::default();
        for label in ["发起模拟配对", "模拟行走 100 步", "同步步数和目标"] {
            let mut frame = |events| {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(420., 600.),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| match label {
                        "发起模拟配对" => c.show_connection(ui, "小米手环 10 Pro", false),
                        _ => c.show_activity(ui, false),
                    },
                )
            };
            let _ = frame(vec![]);
            let out = frame(vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                let _ = frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        }
        assert_eq!((c.link, c.phone_steps), (Link::Connected, 3380));
    }
    #[test]
    fn pairing_starts_immediately_and_syncs_both_directions() {
        let mut c = Companion::default();
        c.connect();
        assert_eq!((c.phone_steps, c.band_goal), (3280, 8000));
        c.band_steps += 100;
        c.phone_goal = 9500;
        c.sync();
        assert_eq!((c.phone_steps, c.band_goal), (3380, 9500));
    }
    #[test]
    fn offline_changes_wait_for_reconnect() {
        let mut c = Companion::default();
        c.connect();
        c.disconnect();
        c.band_steps += 100;
        c.phone_goal = 5000;
        c.sync();
        assert_eq!((c.phone_steps, c.band_goal), (3280, 8000));
        c.connect();
        assert_eq!((c.phone_steps, c.band_goal), (3380, 5000));
    }

    #[test]
    fn custom_time_round_trips_as_utc() {
        let seconds = parse_utc_time("2026-12-27 12:34:56", 0).unwrap();
        assert_eq!(format_utc_time(seconds), "2026-12-27 12:34:56");
        assert_eq!(parse_utc_time("2026-12-27T12:34:56Z", 0), Some(seconds));
        assert!(parse_utc_time("2026-02-29 12:00:00", 0).is_none());
        assert!(parse_utc_time("2028-02-29 12:00:00", 0).is_some());
    }

    #[test]
    fn clock_only_uses_current_device_date_in_utc() {
        let utc = parse_utc_time("2024-02-29 23:59:59", 0).unwrap();
        let clock = parse_utc_time("04:05:06", utc).unwrap();
        assert_eq!(format_utc_time(clock), "2024-02-29 04:05:06");
        assert_eq!(format_utc_time(clock + 8 * 3600), "2024-02-29 12:05:06");
        assert_eq!(format_utc_time(parse_utc_time("12:34", utc + 1).unwrap()), "2024-03-01 12:34:00");
        assert_eq!(parse_utc_time("23:59:59", -100), Some(-1));
    }

    #[test]
    fn incomplete_time_cancels_the_draft_without_changing_the_running_clock() {
        let mut settings = DeviceSettings::from_device(&DeviceState {
            time: Some(123),
            ..Default::default()
        });
        for text in ["", "04:", "04:05:", "04:05:6", "24:00", "00:60", "00:00:60",
                     "-1:00", "12:-1", "12:34:-1", "2024-02-30 00:00", "9223372036854775807-01-01 00:00"] {
            settings.edit_time(Some(456), false);
            settings.edit_time(parse_utc_time(text, 123), false);
            assert_eq!(settings.take_time_update(true), None, "{text}");
            assert!(!settings.time_bridge);
            assert_eq!(settings.custom_time_epoch, 123);
        }
    }

    #[test]
    fn clock_edits_commit_once_and_allow_reapplying_the_same_time() {
        let mut settings = DeviceSettings::default();
        settings.follow_host(false);
        settings.edit_time(Some(60), false);
        settings.edit_time(Some(61), false);
        assert_eq!(settings.take_time_update(true), Some(TimeSetting::Custom(61)));
        assert_eq!(settings.take_time_update(true), None);
        settings.edit_time(Some(61), true);
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Custom(61)));
        settings.edit_time(Some(62), false);
        settings.follow_host(true);
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Host));
        assert_eq!(settings.take_time_update(true), None);
    }

    #[test]
    fn bridge_settings_default_to_host_and_allow_custom_values() {
        let mut c = DeviceSettings::default();
        assert!(c.time_bridge);
        assert_eq!(c.battery_setting(), crate::gui::BatterySetting::Host);
        c.follow_host(false);
        c.edit_time(Some(123), true);
        c.battery_bridge = false;
        c.custom_battery = 42;
        c.battery_charging = true;
        assert_eq!(c.take_time_update(false), Some(TimeSetting::Custom(123)));
        assert_eq!(c.battery_setting(), crate::gui::BatterySetting::Charging(42));
    }

    #[test]
    fn input_time_defaults_to_beijing_and_supports_explicit_utc() {
        let utc = parse_utc_time("2026-12-27 12:34:56", 0).unwrap();
        assert_eq!(parse_input_time("2026-12-27 20:34:56", 0), Some(utc));
        assert_eq!(parse_input_time("1970-01-01 08:00:00", 0), Some(0));
        assert_eq!(parse_input_time("2026-12-27T12:34:56Z", 0), Some(utc));
        assert_eq!(parse_input_time("2026-12-27T12:34:56z", 0), Some(utc));

        // 2024-02-29 20:00:00 UTC is already 2024-03-01 04:00:00 in Beijing (UTC+8).
        let late_utc = parse_utc_time("2024-02-29 20:00:00", 0).unwrap();
        let bj_clock = parse_input_time("09:30:00", late_utc).unwrap();
        assert_eq!(format_utc_time(bj_clock), "2024-03-01 01:30:00");
        assert_eq!(format_utc_time(bj_clock + BEIJING_OFFSET), "2024-03-01 09:30:00");
        assert_eq!(parse_input_time("09:30", late_utc), Some(bj_clock));
        assert_eq!(
            format_utc_time(parse_input_time("04:05:06Z", late_utc).unwrap()),
            "2024-02-29 04:05:06"
        );
        assert!(parse_input_time("", late_utc).is_none());
        assert!(parse_input_time("Z", late_utc).is_none());

        let mut settings = DeviceSettings::default();
        settings.follow_host(false);
        settings.edit_time(Some(utc), true);
        assert!(settings.applied_until.is_none());
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Custom(utc)));
        assert!(settings.applied_until.is_some());
        settings.follow_host(true);
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Host));
        assert!(settings.applied_until.is_none());
    }

    #[test]
    fn unpair_requires_two_step_confirmation_and_supports_cancel() {
        let ctx = egui::Context::default();
        install_test_font(&ctx);
        let mut c = Companion::default();
        c.connect();
        c.disconnect();

        let click = |c: &mut Companion, label: &str| {
            let mut frame = |events| {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(300., 600.),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| c.show_connection(ui, "小米手环 10 Pro", false),
                )
            };
            let _ = frame(vec![]);
            let out = frame(vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                let _ = frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        };

        // First click arms confirmation without clearing pairing or steps.
        click(&mut c, "解除配对并清除示例数据");
        assert_eq!(c.link, Link::Offline);
        assert_eq!(c.band_steps, 3280);
        assert!(c.confirm_unpair);

        // Cancel returns to the initial offline state.
        click(&mut c, "取消");
        assert_eq!(c.link, Link::Offline);
        assert_eq!(c.band_steps, 3280);
        assert!(!c.confirm_unpair);

        // Reconnecting while armed resets the confirmation flag.
        click(&mut c, "解除配对并清除示例数据");
        assert!(c.confirm_unpair);
        click(&mut c, "重新连接并同步");
        assert_eq!(c.link, Link::Connected);
        assert!(!c.confirm_unpair);

        // Second step confirms unpair and resets state.
        c.disconnect();
        click(&mut c, "解除配对并清除示例数据");
        click(&mut c, "确认解除配对");
        assert_eq!(c.state(), (Link::Unpaired, 0, 0, false));
        assert!(!c.confirm_unpair);
    }

    #[test]
    fn beijing_clock_only_handles_midnight_crossing_and_utc_z_suffix() {
        // 2024-02-29 17:00:00 UTC == 2024-03-01 01:00:00 Beijing (UTC+8).
        let leap_midnight = parse_utc_time("2024-02-29 17:00:00", 0).unwrap();
        let bj_hhmm = parse_input_time("02:30", leap_midnight).unwrap();
        assert_eq!(format_utc_time(bj_hhmm + BEIJING_OFFSET), "2024-03-01 02:30:00");
        assert_eq!(format_utc_time(bj_hhmm), "2024-02-29 18:30:00");
        let bj_hhmmss = parse_input_time("02:30:45", leap_midnight).unwrap();
        assert_eq!(format_utc_time(bj_hhmmss + BEIJING_OFFSET), "2024-03-01 02:30:45");
        assert_eq!(format_utc_time(bj_hhmmss), "2024-02-29 18:30:45");

        // Explicit Z/z suffix uses the UTC date (still 2024-02-29).
        let utc_upper = parse_input_time("02:30Z", leap_midnight).unwrap();
        let utc_lower = parse_input_time("02:30z", leap_midnight).unwrap();
        assert_eq!(utc_upper, utc_lower);
        assert_eq!(format_utc_time(utc_upper), "2024-02-29 02:30:00");

        // Year rollover: 2026-12-31 16:00:00 UTC == 2027-01-01 00:00:00 Beijing.
        let new_year = parse_utc_time("2026-12-31 16:00:00", 0).unwrap();
        let bj_new_year = parse_input_time("02:30", new_year).unwrap();
        assert_eq!(format_utc_time(bj_new_year + BEIJING_OFFSET), "2027-01-01 02:30:00");
        assert_eq!(format_utc_time(bj_new_year), "2026-12-31 18:30:00");
        assert_eq!(
            format_utc_time(parse_input_time("02:30Z", new_year).unwrap()),
            "2026-12-31 02:30:00"
        );

        // Reject signed date components and duplicated Z suffixes.
        assert!(parse_input_time("+2026-01-01 12:00:00", new_year).is_none());
        assert!(parse_input_time("2026-+1-01 12:00:00", new_year).is_none());
        assert!(parse_input_time("02:30ZZ", new_year).is_none());
    }

    #[test]
    fn applied_feedback_requests_repaint_and_clears_on_expiry_error_host_or_restore() {
        let ctx = egui::Context::default();
        install_test_font(&ctx);
        let run_time = |settings: &mut DeviceSettings| {
            let out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(300., 600.),
                    )),
                    ..Default::default()
                },
                |ui| settings.show_time(ui),
            );
            let texts: Vec<String> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            (texts, delay)
        };

        // Switching from an old custom epoch -> host -> custom must not flash the old epoch.
        let mut settings = DeviceSettings::from_device(&DeviceState {
            time: Some(1_000),
            ..Default::default()
        });
        settings.follow_host(true);
        settings.follow_host(false);
        assert!(settings.current_time() > 1_000_000);
        let _ = settings.take_time_update(false);

        // Active applied feedback shows "✓ 已应用" and schedules repaint within the remaining window.
        let target = parse_utc_time("2026-12-27 12:00:00", 0).unwrap();
        settings.custom_time_text = "2026-12-27 20:00:00".into();
        settings.edit_time(Some(target), true);
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Custom(target)));
        settings.applied_until = Some(Instant::now() + Duration::from_millis(200));
        let (texts, delay) = run_time(&mut settings);
        assert!(texts.iter().any(|t| t == "✓ 已应用"));
        assert!(!texts.iter().any(|t| t.contains("恢复跟随本机时间")));
        assert!(texts.iter().any(|t| t.contains("当前手环时间（UTC+8）")));
        assert!(texts.iter().any(|t| t.starts_with("UTC: ")));
        assert!(delay <= Duration::from_millis(250), "repaint delay was {delay:?}");

        // Once expired, the feedback disappears automatically without pointer movement.
        settings.applied_until = Some(Instant::now() - Duration::from_millis(1));
        let (texts, _) = run_time(&mut settings);
        assert!(settings.applied_until.is_none());
        assert!(!texts.iter().any(|t| t == "✓ 已应用"));

        // Invalid input clears applied_until.
        settings.applied_until = Some(Instant::now() + Duration::from_secs(2));
        settings.custom_time_text = "bad-time".into();
        let (texts, _) = run_time(&mut settings);
        assert!(settings.applied_until.is_none());
        assert!(texts.iter().any(|t| t == "时间无效，保留原设置"));

        // Switching back to host time or restoring a session clears applied_until.
        settings.applied_until = Some(Instant::now() + Duration::from_secs(2));
        settings.follow_host(true);
        assert!(settings.applied_until.is_none());
        assert_eq!(settings.take_time_update(false), Some(TimeSetting::Host));
        assert!(settings.applied_until.is_none());

        settings.applied_until = Some(Instant::now() + Duration::from_secs(2));
        settings.restore(&DeviceState::default());
        assert!(settings.applied_until.is_none());
    }

    #[test]
    fn unpair_confirmation_resets_when_leaving_panel_or_restoring() {
        let ctx = egui::Context::default();
        install_test_font(&ctx);
        let mut c = Companion::default();
        c.connect();
        c.disconnect();

        let render_connection = |c: &mut Companion, events: Vec<egui::Event>| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(300., 600.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| c.show_connection(ui, "小米手环 10 Pro", false),
            )
        };
        let label_pos = |out: &egui::FullOutput, label: &str| {
            out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
        };

        let _ = render_connection(&mut c, vec![]);
        let out = render_connection(&mut c, vec![]);
        let pos = label_pos(&out, "解除配对并清除示例数据").unwrap();
        for pressed in [true, false] {
            let _ = render_connection(
                &mut c,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        assert!(c.confirm_unpair);

        // Staying on the same panel across consecutive frames keeps confirmation armed.
        let out = render_connection(&mut c, vec![]);
        assert!(c.confirm_unpair);
        assert!(label_pos(&out, "确认解除配对").is_some());

        // Leaving the panel for at least one frame (e.g. switching to F8 or collapsing sidebar) resets it.
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| c.show_activity(ui, false));
        let out = render_connection(&mut c, vec![]);
        assert!(!c.confirm_unpair);
        assert!(label_pos(&out, "解除配对并清除示例数据").is_some());
        assert!(label_pos(&out, "确认解除配对").is_none());

        // Restoring a session also clears confirmation.
        c.confirm_unpair = true;
        c.restore(&DeviceState {
            link: Link::Offline,
            steps: Some(1200),
            goal: Some(8000),
            ..Default::default()
        });
        assert!(!c.confirm_unpair);
    }

    #[test]
    fn activity_steps_clamp_boundaries_and_avoid_spurious_changes() {
        let ctx = egui::Context::default();
        install_test_font(&ctx);
        let mut c = Companion::default();
        c.connect();
        let _ = c.take_sync_request();

        let render_activity = |c: &mut Companion, events: Vec<egui::Event>| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(300., 600.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| c.show_activity(ui, false),
            )
        };
        let click_label = |c: &mut Companion, label: &str| {
            let _ = render_activity(c, vec![]);
            let out = render_activity(c, vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                let _ = render_activity(
                    c,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
        };

        // Idle redraws must not mutate steps or trigger syncs.
        let before = c.state();
        let _ = render_activity(&mut c, vec![]);
        let _ = render_activity(&mut c, vec![]);
        assert_eq!(c.state(), before);
        assert!(!c.take_sync_request());

        // +1000 and +100 clamp cleanly at MAX_STEPS (999_999) and stay stable once capped.
        c.band_steps = Companion::MAX_STEPS - 500;
        click_label(&mut c, "+1000 步");
        assert_eq!(c.band_steps, Companion::MAX_STEPS);
        click_label(&mut c, "+1000 步");
        assert_eq!(c.band_steps, Companion::MAX_STEPS);
        click_label(&mut c, "模拟行走 100 步");
        assert_eq!(c.band_steps, Companion::MAX_STEPS);

        // "设为达标" sets exact goal whether currently above, below, or equal to goal.
        c.band_goal = 8000;
        c.band_steps = 12_000;
        click_label(&mut c, "设为达标");
        assert_eq!(c.band_steps, 8000);
        click_label(&mut c, "设为达标");
        assert_eq!(c.band_steps, 8000);
        c.band_steps = 0;
        click_label(&mut c, "设为达标");
        assert_eq!(c.band_steps, 8000);
        c.band_goal = 0;
        click_label(&mut c, "设为达标");
        assert_eq!(c.band_steps, 1);

        // DragValue keyboard input commits only on Enter (not per keystroke) and clamps to MAX_STEPS.
        c.band_steps = 3456;
        let _ = render_activity(&mut c, vec![]);
        let out = render_activity(&mut c, vec![]);
        let drag_pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "3456" => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("missing DragValue text");
        for pressed in [true, false] {
            let _ = render_activity(
                &mut c,
                vec![
                    egui::Event::PointerMoved(drag_pos),
                    egui::Event::PointerButton {
                        pos: drag_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        // Typing partial digits must not update band_steps before Enter.
        let _ = render_activity(&mut c, vec![egui::Event::Text("2000000".into())]);
        assert_eq!(c.band_steps, 3456);
        let _ = render_activity(
            &mut c,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert_eq!(c.band_steps, Companion::MAX_STEPS);
    }
}
