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

pub struct Companion {
    link: Link,
    band_steps: u32,
    band_goal: u32,
    phone_steps: u32,
    phone_goal: u32,
    finding: bool,
    sync_requested: bool,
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
            custom_time_text: format_utc_time(epoch),
            custom_time_epoch: epoch,
            time_anchor: Instant::now(),
            pending_time: None,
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
        self.custom_time_text = format_utc_time(now);
        let setting = if follow { TimeSetting::Host } else { TimeSetting::Custom(now) };
        self.pending_time = Some((Instant::now(), setting));
    }

    fn edit_time(&mut self, parsed: Option<i64>, submit: bool) {
        // A valid HH:MM can still be the start of HH:MM:SS. Do not send a
        // partial edit (or switch to the host clock) while the user types.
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
            self.custom_time_epoch = epoch;
            self.time_anchor = Instant::now();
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
                ui.label("UTC 时间 · 可只填时分秒");
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.custom_time_text)
                        .desired_width(ui.available_width())
                        .hint_text("YYYY-MM-DD HH:MM:SS"),
                );
                let parsed = parse_utc_time(&self.custom_time_text, self.current_time());
                let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let apply = ui.add_enabled_ui(parsed.is_some(), |ui| action(ui, "应用时间")).inner;
                if response.changed() || enter || apply {
                    self.edit_time(parsed, enter || apply);
                }
                if action(ui, "恢复跟随本机时间") {
                    self.follow_host(true);
                } else if parsed.is_none() {
                    ui.colored_label(Color32::from_rgb(255, 145, 145), "时间无效，保留原设置");
                } else {
                    ui.weak("YYYY-MM-DD HH:MM:SS 或 HH:MM[:SS]");
                }
            }
            let beijing = format_utc_time(self.current_time().saturating_add(8 * 3600));
            ui.weak(format!("北京时间（UTC+8）\n{beijing}"));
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
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
            }
        });
        ui.weak("存档会保留电量和模拟充电设置。");
    }
}

impl Companion {
    const INITIAL_GOAL: u32 = 8000;

    pub(crate) fn restore(&mut self, device: &DeviceState) {
        *self = Self::default();
        if device.link == Link::Unpaired {
            return;
        }
        // Only the band is saved. Seed the phone without requesting a sync,
        // including when the saved pairing is offline.
        self.link = device.link;
        self.band_steps = device.steps.unwrap_or_default();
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
        }
    }

    pub fn show_connection(&mut self, ui: &mut Ui, name: &str, pending: bool) {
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
                    if action(ui, "重新连接并同步") {
                        self.connect();
                    }
                    if action(ui, "解除配对并清除示例数据") {
                        *self = Self::default();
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
                self.band_steps = self.band_steps.saturating_add(100);
            }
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

fn parse_utc_time(value: &str, current_utc: i64) -> Option<i64> {
    let value = value.trim();
    let value = value.strip_suffix('Z').unwrap_or(value);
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
    let mut date_parts = date.split('-');
    let year = i64::from(date_parts.next()?.parse::<u16>().ok()?);
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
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
        assert_eq!(settings.custom_time_text, "1970-01-01 00:00:00");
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
}
