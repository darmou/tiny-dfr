use anyhow::{anyhow, Result};
use cairo::{Antialias, Context, Format, ImageSurface, Surface};
use chrono::{
    format::{Item as ChronoItem, StrftimeItems},
    Local, Locale, Timelike,
};
use drm::control::ClipRect;
use freedesktop_icons::lookup;
use input::{
    event::{
        device::DeviceEvent,
        keyboard::{KeyState, KeyboardEvent, KeyboardEventTrait},
        touch::{TouchEvent, TouchEventPosition, TouchEventSlot},
        Event, EventTrait,
    },
    Device as InputDevice, Libinput, LibinputInterface,
};
use input_linux::{uinput::UInputHandle, EventKind, Key, SynchronizeKind};
use input_linux_sys::{input_event, input_id, timeval, uinput_setup};
use libc::{c_char, O_ACCMODE, O_RDONLY, O_RDWR, O_WRONLY};
use librsvg_rebind::{prelude::HandleExt, Handle, Rectangle};
use nix::{
    errno::Errno,
    sys::{
        epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags},
        signal::{SigSet, Signal},
    },
};
// use privdrop::PrivDrop; // local fork: daemon stays root so wpctl can reach the user's PipeWire session
use std::{
    cmp::min,
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{fs::OpenOptionsExt, io::OwnedFd},
    },
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use udev::MonitorBuilder;

mod backlight;
mod config;
mod display;
mod fonts;
mod pixel_shift;

use crate::config::ConfigManager;
use backlight::BacklightManager;
use config::{ButtonConfig, Config};
use display::DrmBackend;
use pixel_shift::{PixelShiftManager, PIXEL_SHIFT_WIDTH_PX};

const BUTTON_SPACING_PX: i32 = 16;
const BUTTON_COLOR_INACTIVE: f64 = 0.200;
const BUTTON_COLOR_ACTIVE: f64 = 0.400;
const DEFAULT_ICON_SIZE: i32 = 48;
const TIMEOUT_MS: i32 = 10 * 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatteryState {
    NotCharging,
    Charging,
    Low,
}

struct BatteryImages {
    plain: Vec<Handle>,
    charging: Vec<Handle>,
    bolt: Handle,
}

#[derive(Eq, PartialEq, Copy, Clone)]
enum BatteryIconMode {
    Percentage,
    Icon,
    Both,
}

impl BatteryIconMode {
    fn should_draw_icon(self) -> bool {
        self != BatteryIconMode::Percentage
    }
    fn should_draw_text(self) -> bool {
        self != BatteryIconMode::Icon
    }
}

enum ButtonImage {
    Text(String),
    Svg(Handle),
    Bitmap(ImageSurface),
    Time(Vec<ChronoItem<'static>>, Locale),
    Battery(String, BatteryIconMode, BatteryImages),
    /// macOS-style volume slider: fill level 0..=1 and mute state.
    VolumeSlider { level: f64, muted: bool, collapsed: bool, icon: Option<Handle> },
    /// Brightness slider: fill level 0..=1, same interaction as volume.
    BrightnessSlider { level: f64, collapsed: bool },
    Spacer,
}

struct Button {
    image: ButtonImage,
    changed: bool,
    active: bool,
    action: Vec<Key>,
    icon_width: f64,
    icon_height: f64,
}

fn try_load_svg(path: &str) -> Result<ButtonImage> {
    Ok(ButtonImage::Svg(
        Handle::from_file(path).map_err(|_| anyhow!("failed to load image"))?,
    ))
}

fn try_load_png(path: impl AsRef<Path>, icon_width: i32, icon_height: i32) -> Result<ButtonImage> {
    let mut file = File::open(path)?;
    let surf = ImageSurface::create_from_png(&mut file)?;
    if surf.height() == icon_height && surf.width() == icon_width {
        return Ok(ButtonImage::Bitmap(surf));
    }
    let resized = ImageSurface::create(Format::ARgb32, icon_width, icon_height).unwrap();
    let c = Context::new(&resized).unwrap();
    c.scale(
        icon_width as f64 / surf.width() as f64,
        icon_height as f64 / surf.height() as f64,
    );
    c.set_source_surface(surf, 0.0, 0.0).unwrap();
    c.set_antialias(Antialias::Best);
    c.paint().unwrap();
    Ok(ButtonImage::Bitmap(resized))
}

fn try_load_image(
    name: impl AsRef<str>,
    theme: Option<impl AsRef<str>>,
    icon_width: i32,
    icon_height: i32,
) -> Result<ButtonImage> {
    let name = name.as_ref();
    let locations;

    // Load list of candidate locations
    if let Some(theme) = theme {
        // Freedesktop icons
        let theme = theme.as_ref();
        let candidates = vec![
            lookup(name)
                .with_cache()
                .with_theme(theme)
                .with_size(icon_height as u16)
                .force_svg()
                .find(),
            lookup(name)
                .with_cache()
                .with_theme(theme)
                .force_svg()
                .find(),
        ];

        // .flatten() removes `None` and unwraps `Some` values
        locations = candidates.into_iter().flatten().collect();
    } else {
        // Standard file icons
        locations = vec![
            PathBuf::from(format!("/etc/tiny-dfr/{name}.svg")),
            PathBuf::from(format!("/etc/tiny-dfr/{name}.png")),
            PathBuf::from(format!("/usr/share/tiny-dfr/{name}.svg")),
            PathBuf::from(format!("/usr/share/tiny-dfr/{name}.png")),
        ];
    };

    // Try to load each candidate
    let mut last_err = anyhow!("no suitable icon path was found"); // in case locations is empty

    for location in locations {
        let result = match location.extension().and_then(|s| s.to_str()) {
            Some("png") => try_load_png(&location, icon_width, icon_height),
            Some("svg") => try_load_svg(
                location
                    .to_str()
                    .ok_or(anyhow!("image path is not unicode"))?,
            ),
            _ => Err(anyhow!("invalid file extension")),
        };

        match result {
            Ok(image) => return Ok(image),
            Err(err) => {
                last_err = err.context(format!("while loading path {}", location.display()));
            }
        };
    }

    // if function hasn't returned by now, all sources have been exhausted
    Err(last_err.context(format!("failed loading all possible paths for icon {name}")))
}

fn find_battery_device() -> Option<String> {
    let power_supply_path = "/sys/class/power_supply";
    if let Ok(entries) = fs::read_dir(power_supply_path) {
        for entry in entries.flatten() {
            let dev_path = entry.path();
            let type_path = dev_path.join("type");
            if let Ok(typ) = fs::read_to_string(&type_path) {
                if typ.trim() == "Battery" {
                    if let Some(name) = dev_path.file_name().and_then(|n| n.to_str()) {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    None
}

fn get_battery_state(battery: &str) -> (u32, BatteryState) {
    let status_path = format!("/sys/class/power_supply/{}/status", battery);
    let status = fs::read_to_string(&status_path).unwrap_or_else(|_| "Unknown".to_string());

    let capacity = {
        if Path::new("/sys/class/power_supply/BAT0").exists() {
            let charge_now_path = format!("/sys/class/power_supply/{}/charge_now", battery);
            let charge_full_path = format!("/sys/class/power_supply/{}/charge_full", battery);
            let charge_now = fs::read_to_string(&charge_now_path)
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok());
            let charge_full = fs::read_to_string(&charge_full_path)
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok());
            match (charge_now, charge_full) {
                (Some(now), Some(full)) if full > 0.0 => ((now / full) * 100.0).round() as u32,
                _ => 100,
            }
        } else {
            let capacity_path = format!("/sys/class/power_supply/{}/capacity", battery);
            fs::read_to_string(&capacity_path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(100)
        }
    };

    let status = match status.trim() {
        "Charging" | "Full" => BatteryState::Charging,
        "Discharging" if capacity < 10 => BatteryState::Low,
        _ => BatteryState::NotCharging,
    };
    (capacity, status)
}

impl Button {
    fn with_config(cfg: ButtonConfig) -> Button {
        if let Some(slider) = cfg.slider {
            match slider.as_str() {
                "volume" => Button::new_volume_slider(),
                "brightness" => Button::new_brightness_slider(),
                other => panic!("invalid slider, accepted: volume, brightness (got {other})"),
            }
        } else if let Some(text) = cfg.text {
            Button::new_text(text, cfg.action)
        } else if let Some(icon) = cfg.icon {
            Button::new_icon(
                &icon,
                cfg.theme,
                cfg.action,
                cfg.icon_width.unwrap_or(DEFAULT_ICON_SIZE),
                cfg.icon_height.unwrap_or(DEFAULT_ICON_SIZE),
            )
        } else if let Some(time) = cfg.time {
            Button::new_time(cfg.action, &time, cfg.locale.as_deref())
        } else if let Some(battery_mode) = cfg.battery {
            if let Some(battery) = find_battery_device() {
                Button::new_battery(cfg.action, battery, battery_mode, cfg.theme)
            } else {
                Button::new_text("Battery N/A".to_string(), cfg.action)
            }
        } else {
            Button::new_spacer()
        }
    }
    fn new_spacer() -> Button {
        Button {
            action: vec![],
            active: false,
            changed: false,
            image: ButtonImage::Spacer,
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }
    fn new_brightness_slider() -> Button {
        Button {
            action: vec![],
            active: false,
            changed: false,
            image: ButtonImage::BrightnessSlider {
                level: 0.0,
                collapsed: true,
            },
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }
    fn new_volume_slider() -> Button {
        Button {
            action: vec![],
            active: false,
            changed: false,
            image: ButtonImage::VolumeSlider {
                level: 0.0,
                muted: false,
                // starts compact: just the speaker icon; tapping reveals the slider
                collapsed: true,
                // the stock volume_up SVG when available, cairo glyph otherwise
                icon: match try_load_image("volume_up", None::<&str>, 48, 48) {
                    Ok(ButtonImage::Svg(h)) => Some(h),
                    _ => None,
                },
            },
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }
    fn new_text(text: String, action: Vec<Key>) -> Button {
        Button {
            action,
            active: false,
            changed: false,
            image: ButtonImage::Text(text),
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }
    fn new_icon(
        path: impl AsRef<str>,
        theme: Option<impl AsRef<str>>,
        action: Vec<Key>,
        icon_width: i32,
        icon_height: i32,
    ) -> Button {
        let image =
            try_load_image(path, theme, icon_width, icon_height).expect("failed to load icon");
        Button {
            action,
            image,
            icon_width: icon_width as f64,
            icon_height: icon_height as f64,
            active: false,
            changed: false,
        }
    }
    fn load_battery_image(icon: &str, theme: Option<impl AsRef<str>>) -> Handle {
        if let ButtonImage::Svg(svg) =
            try_load_image(icon, theme, DEFAULT_ICON_SIZE, DEFAULT_ICON_SIZE).unwrap()
        {
            return svg;
        }
        panic!("failed to load icon");
    }
    fn new_battery(
        action: Vec<Key>,
        battery: String,
        battery_mode: String,
        theme: Option<impl AsRef<str>>,
    ) -> Button {
        let bolt = Self::load_battery_image("bolt", theme.as_ref());
        let mut plain = Vec::new();
        let mut charging = Vec::new();
        for icon in [
            "battery_0_bar", "battery_1_bar", "battery_2_bar", "battery_3_bar",
            "battery_4_bar", "battery_5_bar", "battery_6_bar", "battery_full",
        ] {
            plain.push(Self::load_battery_image(icon, theme.as_ref()));
        }
        for icon in [
            "battery_charging_20", "battery_charging_30", "battery_charging_50",
            "battery_charging_60", "battery_charging_80",
            "battery_charging_90", "battery_charging_full",
        ] {
            charging.push(Self::load_battery_image(icon, theme.as_ref()));
        }
        let battery_mode = match battery_mode.as_str() {
            "icon" => BatteryIconMode::Icon,
            "percentage" => BatteryIconMode::Percentage,
            "both" => BatteryIconMode::Both,
            _ => panic!("invalid battery mode, accepted modes: icon, percentage, both"),
        };
        Button {
            action,
            active: false,
            changed: false,
            image: ButtonImage::Battery(
                battery,
                battery_mode,
                BatteryImages {
                    plain,
                    bolt,
                    charging,
                },
            ),
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }

    fn new_time(action: Vec<Key>, format: &str, locale_str: Option<&str>) -> Button {
        let format_str = if format == "24hr" {
            "%H:%M    %a %-e %b"
        } else if format == "12hr" {
            "%-l:%M %p    %a %-e %b"
        } else {
            format
        };

        let format_items = match StrftimeItems::new(format_str).parse_to_owned() {
            Ok(s) => s,
            Err(e) => panic!("Invalid time format, consult the configuration file for examples of correct ones: {e:?}"),
        };

        let locale = locale_str
            .and_then(|l| Locale::try_from(l).ok())
            .unwrap_or(Locale::POSIX);
        Button {
            action,
            active: false,
            changed: false,
            image: ButtonImage::Time(format_items, locale),
            icon_width: 0.0,
            icon_height: 0.0,
        }
    }
    /// True for the volume and brightness slider widgets.
    fn is_slider(&self) -> bool {
        matches!(
            self.image,
            ButtonImage::VolumeSlider { .. } | ButtonImage::BrightnessSlider { .. }
        )
    }
    fn is_brightness(&self) -> bool {
        matches!(self.image, ButtonImage::BrightnessSlider { .. })
    }
    fn slider_collapsed(&self) -> bool {
        match &self.image {
            ButtonImage::VolumeSlider { collapsed, .. }
            | ButtonImage::BrightnessSlider { collapsed, .. } => *collapsed,
            _ => false,
        }
    }
    fn toggle_slider_collapse(&mut self) {
        match &mut self.image {
            ButtonImage::VolumeSlider { collapsed, .. }
            | ButtonImage::BrightnessSlider { collapsed, .. } => *collapsed = !*collapsed,
            _ => {}
        }
    }
    fn set_slider_level(&mut self, frac: f64) {
        match &mut self.image {
            ButtonImage::VolumeSlider { level, .. }
            | ButtonImage::BrightnessSlider { level, .. } => *level = frac,
            _ => {}
        }
    }
    fn slider_muted(&self) -> bool {
        matches!(&self.image, ButtonImage::VolumeSlider { muted, .. } if *muted)
    }
    fn set_slider_muted(&mut self, m: bool) {
        if let ButtonImage::VolumeSlider { muted, .. } = &mut self.image {
            *muted = m;
        }
    }
    fn needs_faster_refresh(&self) -> bool {
        match &self.image {
            ButtonImage::Time(items, _) => items.iter().any(|item| {
                use chrono::format::{Item, Numeric};
                match item {
                    Item::Numeric(Numeric::Second, _)
                    | Item::Numeric(Numeric::Nanosecond, _)
                    | Item::Numeric(Numeric::Timestamp, _) => true,
                    _ => false,
                }
            }),
            _ => false,
        }
    }
    fn render(
        &self,
        c: &Context,
        height: i32,
        button_left_edge: f64,
        button_width: u64,
        y_shift: f64,
    ) {
        match &self.image {
            ButtonImage::Text(text) => {
                let extents = c.text_extents(text).unwrap();
                c.move_to(
                    button_left_edge + (button_width as f64 / 2.0 - extents.width() / 2.0).round(),
                    y_shift + (height as f64 / 2.0 + extents.height() / 2.0).round(),
                );
                c.show_text(text).unwrap();
            }
            ButtonImage::Svg(svg) => {
                let x =
                    button_left_edge + (button_width as f64 / 2.0 - self.icon_width / 2.0).round();
                let y = y_shift + ((height as f64 - self.icon_height) / 2.0).round();

                svg.render_document(c, &Rectangle::new(x, y, self.icon_width, self.icon_height))
                    .unwrap();
            }
            ButtonImage::Bitmap(surf) => {
                let x =
                    button_left_edge + (button_width as f64 / 2.0 - self.icon_width / 2.0).round();
                let y = y_shift + ((height as f64 - self.icon_height) / 2.0).round();
                c.set_source_surface(surf, x, y).unwrap();
                c.rectangle(x, y, self.icon_width, self.icon_height);
                c.fill().unwrap();
            }
            ButtonImage::Time(format, locale) => {
                let current_time = Local::now();
                let formatted_time = current_time
                    .format_localized_with_items(format.iter(), *locale)
                    .to_string();
                let time_extents = c.text_extents(&formatted_time).unwrap();
                c.move_to(
                    button_left_edge
                        + (button_width as f64 / 2.0 - time_extents.width() / 2.0).round(),
                    y_shift + (height as f64 / 2.0 + time_extents.height() / 2.0).round(),
                );
                c.show_text(&formatted_time).unwrap();
            }
            ButtonImage::Battery(battery, battery_mode, icons) => {
                let (capacity, state) = get_battery_state(battery);
                let icon = if battery_mode.should_draw_icon() {
                    Some(match state {
                        BatteryState::Charging => match capacity {
                            0..=20 => &icons.charging[0],
                            21..=30 => &icons.charging[1],
                            31..=50 => &icons.charging[2],
                            51..=60 => &icons.charging[3],
                            61..=80 => &icons.charging[4],
                            81..=99 => &icons.charging[5],
                            _ => &icons.charging[6],
                        },
                        _ => match capacity {
                            0 => &icons.plain[0],
                            1..=20 => &icons.plain[1],
                            21..=30 => &icons.plain[2],
                            31..=50 => &icons.plain[3],
                            51..=60 => &icons.plain[4],
                            61..=80 => &icons.plain[5],
                            81..=99 => &icons.plain[6],
                            _ => &icons.plain[7],
                        },
                    })
                } else if state == BatteryState::Charging {
                    Some(&icons.bolt)
                } else {
                    None
                };
                let percent_str = format!("{:.0}%", capacity);
                let extents = c.text_extents(&percent_str).unwrap();
                let mut width = extents.width();
                let mut text_offset = 0;
                if let Some(svg) = icon {
                    if !battery_mode.should_draw_text() {
                        width = DEFAULT_ICON_SIZE as f64;
                    } else {
                        width += DEFAULT_ICON_SIZE as f64;
                    }
                    text_offset = DEFAULT_ICON_SIZE;
                    let x = button_left_edge + (button_width as f64 / 2.0 - width / 2.0).round();
                    let y = y_shift + ((height as f64 - DEFAULT_ICON_SIZE as f64) / 2.0).round();

                    svg.render_document(
                        c,
                        &Rectangle::new(x, y, DEFAULT_ICON_SIZE as f64, DEFAULT_ICON_SIZE as f64),
                    )
                    .unwrap();
                }
                if battery_mode.should_draw_text() {
                    c.move_to(
                        button_left_edge
                            + (button_width as f64 / 2.0 - width / 2.0 + text_offset as f64)
                                .round(),
                        y_shift + (height as f64 / 2.0 + extents.height() / 2.0).round(),
                    );
                    c.show_text(&percent_str).unwrap();
                }
            }
            ButtonImage::VolumeSlider { level, muted, collapsed, icon } => {
                let bw = button_width as f64;
                let cy = y_shift + height as f64 / 2.0;
                let track_h = (height as f64 * 0.16).max(8.0);
                c.set_source_rgb(1.0, 1.0, 1.0);
                if *collapsed {
                    // compact button: the stock speaker SVG at icon size,
                    // cairo glyph only as fallback
                    let s = 48.0f64;
                    let x0 = button_left_edge + (bw - s) / 2.0;
                    let y0 = cy - s / 2.0;
                    if let Some(handle) = icon {
                        handle.render_document(c, &Rectangle::new(x0, y0, s, s)).unwrap();
                    } else {
                        draw_speaker(c, x0 + 6.0, cy, 36.0, 0);
                    }
                    if *muted {
                        c.set_source_rgb(1.0, 1.0, 1.0);
                        c.set_line_width(2.0);
                        c.move_to(x0 + 4.0, cy - 12.0);
                        c.line_to(x0 + 44.0, cy + 12.0);
                        c.stroke();
                    }
                } else {
                    // small speaker left, full speaker right, close glyph far right
                    draw_speaker(c, button_left_edge + 10.0, cy, track_h * 1.3, 0);
                    draw_speaker(c, button_left_edge + bw - 82.0, cy, track_h * 1.6, 2);
                    draw_close_button(c, button_left_edge + bw - 18.0, cy);
                    if *muted {
                        // diagonal slash over the left speaker, like the collapsed icon
                        let sx = button_left_edge + 10.0;
                        c.set_source_rgb(1.0, 1.0, 1.0);
                        c.set_line_width(2.0);
                        c.move_to(sx - 4.0, cy - track_h);
                        c.line_to(sx + track_h * 1.3 + 4.0, cy + track_h);
                        c.stroke();
                    }
                    // track between the flanks
                    let x0 = button_left_edge + 42.0;
                    let x1 = button_left_edge + bw - 88.0;
                    c.set_source_rgb(0.35, 0.35, 0.35);
                    slider_round_rect(c, x0, cy - track_h / 2.0, x1 - x0, track_h);
                    // muted renders as zero: knob parked at the left edge
                    let frac = if *muted { 0.0 } else { level.clamp(0.0, 1.0) };
                    let fill_w = (x1 - x0) * frac;
                    if fill_w > 0.5 {
                        c.set_source_rgb(1.0, 1.0, 1.0);
                        slider_round_rect(c, x0, cy - track_h / 2.0, fill_w, track_h);
                    }
                    // knob at the fill edge
                    c.set_source_rgb(1.0, 1.0, 1.0);
                    c.arc(
                        x0 + fill_w,
                        cy,
                        track_h * 0.85,
                        0.0,
                        std::f64::consts::PI * 2.0,
                    );
                    c.fill().unwrap();
                }
            }
            ButtonImage::BrightnessSlider { level, collapsed } => {
                let bw = button_width as f64;
                let cy = y_shift + height as f64 / 2.0;
                let track_h = (height as f64 * 0.16).max(8.0);
                c.set_source_rgb(1.0, 1.0, 1.0);
                if *collapsed {
                    // compact button: sun glyph matched to the media icons'
                    // visual weight (~36px total incl. rays)
                    let cx = button_left_edge + bw / 2.0;
                    draw_sun(c, cx, cy, 9.0, 6);
                } else {
                    // few-ray sun left, full-ray sun right, close button far right
                    draw_sun(
                        c,
                        button_left_edge + 10.0 + track_h * 0.65,
                        cy,
                        track_h * 0.65,
                        3,
                    );
                    draw_sun(
                        c,
                        button_left_edge + bw - 82.0 + track_h * 0.8,
                        cy,
                        track_h * 0.8,
                        8,
                    );
                    draw_close_button(c, button_left_edge + bw - 18.0, cy);
                    // track between the flanks
                    let x0 = button_left_edge + 42.0;
                    let x1 = button_left_edge + bw - 88.0;
                    c.set_source_rgb(0.35, 0.35, 0.35);
                    slider_round_rect(c, x0, cy - track_h / 2.0, x1 - x0, track_h);
                    let frac = level.clamp(0.0, 1.0);
                    let fill_w = (x1 - x0) * frac;
                    if fill_w > 0.5 {
                        c.set_source_rgb(1.0, 1.0, 1.0);
                        slider_round_rect(c, x0, cy - track_h / 2.0, fill_w, track_h);
                    }
                    c.set_source_rgb(1.0, 1.0, 1.0);
                    c.arc(
                        x0 + fill_w,
                        cy,
                        track_h * 0.85,
                        0.0,
                        std::f64::consts::PI * 2.0,
                    );
                    c.fill().unwrap();
                }
            }
            ButtonImage::Spacer => (),
        }
    }
    fn set_active<F>(&mut self, uinput: &mut UInputHandle<F>, active: bool)
    where
        F: AsRawFd,
    {
        if self.active != active {
            self.active = active;
            self.changed = true;

            toggle_keys(uinput, &self.action, active as i32);
        }
    }
    fn set_background_color(&self, c: &Context, color: f64) {
        if let ButtonImage::Battery(battery, _, _) = &self.image {
            let (_, state) = get_battery_state(battery);
            match state {
                BatteryState::NotCharging => c.set_source_rgb(color, color, color),
                BatteryState::Charging => c.set_source_rgb(0.0, color, 0.0),
                BatteryState::Low => c.set_source_rgb(color, 0.0, 0.0),
            }
        } else {
            c.set_source_rgb(color, color, color);
        }
    }
}

#[derive(Default)]
pub struct FunctionLayer {
    displays_time: bool,
    displays_battery: bool,
    buttons: Vec<(f64, Button)>,
    virtual_button_count: f64,
    faster_refresh: bool,
    has_slider: bool,
    has_brightness: bool,
    /// Configured stretch of the slider button when expanded.
    slider_stretch: f64,
    /// Configured stretch of every button, aligned with `buttons`.
    base_stretches: Vec<f64>,
}

impl FunctionLayer {
    fn with_config(cfg: Vec<ButtonConfig>) -> FunctionLayer {
        if cfg.is_empty() {
            panic!("Invalid configuration, layer has 0 buttons");
        }

        let displays_time = cfg.iter().any(|cfg| cfg.time.is_some());
        let displays_battery = cfg.iter().any(|cfg| cfg.battery.is_some());
        let has_slider = cfg.iter().any(|cfg| cfg.slider.is_some());
        let has_brightness = cfg
            .iter()
            .any(|cfg| cfg.slider.as_deref() == Some("brightness"));
        let slider_stretch = cfg
            .iter()
            .find(|cfg| cfg.slider.is_some())
            .and_then(|cfg| cfg.stretch)
            .unwrap_or(1.0)
            .max(1.0);
        let mut buttons = Vec::new();
        let mut base_stretches = Vec::new();
        let mut virtual_button_count = 0.0f64;
        for cfg in cfg {
            let mut stretch = cfg.stretch.unwrap_or(1.0);
            if stretch < 1.0 {
                println!("Stretch value must be at least 1, setting to 1.");
                stretch = 1.0;
            }
            base_stretches.push(stretch);
            buttons.push((virtual_button_count, Button::with_config(cfg)));
            virtual_button_count += stretch;
        }
        let faster_refresh = buttons.iter().any(|(_, b)| b.needs_faster_refresh());
        let mut layer = FunctionLayer {
            displays_time,
            displays_battery,
            buttons,
            virtual_button_count,
            faster_refresh,
            has_slider,
            has_brightness,
            slider_stretch,
            base_stretches,
        };
        // A collapsed slider occupies one slot; lay the buttons out accordingly.
        layer.recompute();
        layer
    }

    /// Re-assign button start indices and the virtual count for the slider's
    /// current collapsed/expanded state.
    fn recompute(&mut self) {
        let mut start = 0.0f64;
        let mut count = 0.0f64;
        for i in 0..self.buttons.len() {
            let stretch = match &self.buttons[i].1.image {
                ButtonImage::VolumeSlider { collapsed, .. }
                | ButtonImage::BrightnessSlider { collapsed, .. } => {
                    if *collapsed {
                        1.0
                    } else {
                        self.slider_stretch
                    }
                }
                _ => self.base_stretches[i],
            };
            self.buttons[i].0 = start;
            start += stretch;
            count += stretch;
        }
        self.virtual_button_count = count;
    }
    fn draw(
        &mut self,
        config: &Config,
        width: i32,
        height: i32,
        surface: &Surface,
        pixel_shift: (f64, f64),
        complete_redraw: bool,
    ) -> Vec<ClipRect> {
        let c = Context::new(surface).unwrap();
        let mut modified_regions = if complete_redraw {
            vec![ClipRect::new(0, 0, height as u16, width as u16)]
        } else {
            Vec::new()
        };
        c.translate(height as f64, 0.0);
        c.rotate((90.0f64).to_radians());
        let pixel_shift_width = if config.enable_pixel_shift {
            PIXEL_SHIFT_WIDTH_PX
        } else {
            0
        };
        let virtual_button_width = ((width - pixel_shift_width as i32) as f64
            - (BUTTON_SPACING_PX as f64 * (self.virtual_button_count - 1.0)))
            / self.virtual_button_count;
        let radius = 8.0f64;
        let bot = (height as f64) * 0.15;
        let top = (height as f64) * 0.85;
        let (pixel_shift_x, pixel_shift_y) = pixel_shift;

        if complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.paint().unwrap();
        }
        c.set_font_face(&config.font_face);
        c.set_font_size(32.0);

        for i in 0..self.buttons.len() {
            let end = if i + 1 < self.buttons.len() {
                self.buttons[i + 1].0
            } else {
                self.virtual_button_count
            };
            let (start, button) = &mut self.buttons[i];
            let start = *start;

            if !button.changed && !complete_redraw {
                continue;
            };

            let left_edge = (start as f64 * (virtual_button_width + BUTTON_SPACING_PX as f64))
                .floor()
                + pixel_shift_x
                + (pixel_shift_width / 2) as f64;

            let button_width = virtual_button_width
                + ((end - start - 1.0) as f64 * (virtual_button_width + BUTTON_SPACING_PX as f64))
                    .floor();

            let color = if button.active {
                BUTTON_COLOR_ACTIVE
            } else if config.show_button_outlines {
                BUTTON_COLOR_INACTIVE
            } else {
                0.0
            };
            if !complete_redraw {
                c.set_source_rgb(0.0, 0.0, 0.0);
                c.rectangle(
                    left_edge,
                    bot - radius,
                    button_width,
                    top - bot + radius * 2.0,
                );
                c.fill().unwrap();
            }
            if !matches!(button.image, ButtonImage::Spacer) {
                button.set_background_color(&c, color);
                // draw box with rounded corners
                c.new_sub_path();
                let left = left_edge + radius;
                let right = (left_edge + button_width.ceil()) - radius;
                c.arc(
                    right,
                    bot,
                    radius,
                    (-90.0f64).to_radians(),
                    (0.0f64).to_radians(),
                );
                c.arc(
                    right,
                    top,
                    radius,
                    (0.0f64).to_radians(),
                    (90.0f64).to_radians(),
                );
                c.arc(
                    left,
                    top,
                    radius,
                    (90.0f64).to_radians(),
                    (180.0f64).to_radians(),
                );
                c.arc(
                    left,
                    bot,
                    radius,
                    (180.0f64).to_radians(),
                    (270.0f64).to_radians(),
                );
                c.close_path();
                c.fill().unwrap();
            }
            c.set_source_rgb(1.0, 1.0, 1.0);
            button.render(
                &c,
                height,
                left_edge,
                button_width.ceil() as u64,
                pixel_shift_y,
            );

            button.changed = false;

            if !complete_redraw {
                modified_regions.push(ClipRect::new(
                    height as u16 - top as u16 - radius as u16,
                    left_edge as u16,
                    height as u16 - bot as u16 + radius as u16,
                    left_edge as u16 + button_width as u16,
                ));
            }
        }

        modified_regions
    }

    fn hit(&self, width: u16, height: u16, x: f64, y: f64, i: Option<usize>) -> Option<usize> {
        let virtual_button_width =
            (width as f64 - (BUTTON_SPACING_PX as f64 * (self.virtual_button_count - 1.0)))
                / self.virtual_button_count;

        let i = i.unwrap_or_else(|| {
            let virtual_i = (x / (width as f64 / self.virtual_button_count)) as usize;
            self.buttons
                .iter()
                .position(|(start, _)| *start > virtual_i as f64)
                .unwrap_or(self.buttons.len())
                - 1
        });
        if i >= self.buttons.len() {
            return None;
        }

        let start = self.buttons[i].0;
        let end = if i + 1 < self.buttons.len() {
            self.buttons[i + 1].0
        } else {
            self.virtual_button_count
        };

        let left_edge = (start as f64 * (virtual_button_width + BUTTON_SPACING_PX as f64)).floor();

        let button_width = virtual_button_width
            + ((end - start - 1.0) as f64 * (virtual_button_width + BUTTON_SPACING_PX as f64))
                .floor();

        if x < left_edge
            || x > (left_edge + button_width)
            || y < 0.1 * height as f64
            || y > 0.9 * height as f64
        {
            return None;
        }

        Some(i)
    }

    /// (left_edge, width) of button i, same coordinate space as hit().
    fn button_geom(&self, width: u16, i: usize) -> Option<(f64, f64)> {
        if i >= self.buttons.len() {
            return None;
        }
        let virtual_button_width =
            (width as f64 - (BUTTON_SPACING_PX as f64 * (self.virtual_button_count - 1.0)))
                / self.virtual_button_count;
        let start = self.buttons[i].0;
        let end = if i + 1 < self.buttons.len() {
            self.buttons[i + 1].0 as f64
        } else {
            self.virtual_button_count as f64
        };
        let left_edge = (start * (virtual_button_width + BUTTON_SPACING_PX as f64)).floor();
        let button_width = virtual_button_width
            + ((end - start - 1.0) * (virtual_button_width + BUTTON_SPACING_PX as f64)).floor();
        Some((left_edge, button_width))
    }

    /// Zone of a slider button at touch x: 0 track, 1 left icon, 2 right icon, 3 close.
    fn slider_zone(&self, width: u16, i: usize, x: f64) -> Option<u8> {
        let (left_edge, bw) = self.button_geom(width, i)?;
        let rel = x - left_edge;
        if rel <= 36.0 {
            Some(1)
        } else if rel >= bw - 30.0 {
            Some(3)
        } else if rel >= bw - 82.0 {
            Some(2)
        } else {
            Some(0)
        }
    }
}

struct Interface;

impl LibinputInterface for Interface {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        let mode = flags & O_ACCMODE;

        OpenOptions::new()
            .custom_flags(flags)
            .read(mode == O_RDONLY || mode == O_RDWR)
            .write(mode == O_WRONLY || mode == O_RDWR)
            .open(path)
            .map(|file| file.into())
            .map_err(|err| err.raw_os_error().unwrap())
    }
    fn close_restricted(&mut self, fd: OwnedFd) {
        _ = File::from(fd);
    }
}

/// Rounded-rect fill helper for the volume slider track and fill.
fn slider_round_rect(c: &Context, x: f64, y: f64, w: f64, h: f64) {
    let r = (h / 2.0).min(w / 2.0);
    c.new_sub_path();
    c.arc(x + w - r, y + r, r, (-90.0f64).to_radians(), 0.0f64.to_radians());
    c.arc(x + w - r, y + h - r, r, 0.0f64.to_radians(), 90.0f64.to_radians());
    c.arc(x + r, y + h - r, r, 90.0f64.to_radians(), 180.0f64.to_radians());
    c.arc(x + r, y + r, r, 180.0f64.to_radians(), 270.0f64.to_radians());
    c.close_path();
    c.fill().unwrap();
}

/// Pressable close button: filled circle with an x inside, centered at (cx, cy).
fn draw_close_button(c: &Context, cx: f64, cy: f64) {
    let cr = 11.0;
    c.set_source_rgb(0.25, 0.25, 0.25);
    c.new_sub_path();
    c.arc(cx, cy, cr, 0.0, std::f64::consts::PI * 2.0);
    c.fill().unwrap();
    c.set_source_rgb(1.0, 1.0, 1.0);
    c.set_line_width(2.0);
    c.new_sub_path();
    c.arc(cx, cy, cr, 0.0, std::f64::consts::PI * 2.0);
    c.stroke().unwrap();
    let gr = 4.0;
    c.move_to(cx - gr, cy - gr);
    c.line_to(cx + gr, cy + gr);
    c.move_to(cx + gr, cy - gr);
    c.line_to(cx - gr, cy + gr);
    c.stroke();
}

/// Sun glyph: filled disc with `rays` spokes around it, centered at (cx, cy).
fn draw_sun(c: &Context, cx: f64, cy: f64, r: f64, rays: usize) {
    c.set_source_rgb(1.0, 1.0, 1.0);
    c.new_sub_path();
    c.arc(cx, cy, r, 0.0, std::f64::consts::PI * 2.0);
    c.fill().unwrap();
    c.set_line_width(2.0);
    for i in 0..rays {
        let a = (i as f64) * std::f64::consts::PI * 2.0 / (rays as f64);
        c.new_sub_path();
        c.move_to(cx + a.cos() * r * 1.35, cy + a.sin() * r * 1.35);
        c.line_to(cx + a.cos() * r * 2.0, cy + a.sin() * r * 2.0);
        c.stroke();
    }
}

/// Speaker glyph: box + cone, with `waves` sound arcs to the right.
fn draw_speaker(c: &Context, x: f64, cy: f64, h: f64, waves: usize) {
    let s = h;
    c.rectangle(x, cy - s / 4.0, s / 2.0, s / 2.0);
    c.fill().unwrap();
    c.new_sub_path();
    c.move_to(x + s / 2.0, cy - s / 4.0);
    c.line_to(x + s, cy - s * 0.7);
    c.line_to(x + s, cy + s * 0.7);
    c.close_path();
    c.fill().unwrap();
    if waves > 0 {
        c.set_line_width(2.0);
        for i in 0..waves {
            let r = s * (0.55 + 0.4 * i as f64);
            c.new_sub_path();
            c.arc(x + s, cy, r, (-40.0f64).to_radians(), 40.0f64.to_radians());
            c.stroke().unwrap();
        }
    }
}

/// The user's runtime dir, needed for wpctl to find the PipeWire session.
fn runtime_dir() -> String {
    std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".to_string())
}

fn wpctl(args: &[&str]) -> Option<std::process::Output> {
    Command::new("wpctl")
        .args(args)
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .output()
        .ok()
}

/// (volume 0.0..=1.0+, muted) of the default sink, or None if unavailable.
fn get_volume() -> Option<(f64, bool)> {
    let out = wpctl(&["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let muted = text.contains("[MUTED]");
    let vol = text.split_whitespace().nth(1)?.parse::<f64>().ok()?;
    Some((vol, muted))
}

fn set_volume_pct(pct: f64) {
    let clamped = pct.clamp(0.0, 100.0);
    let _ = wpctl(&[
        "set-volume",
        "-l",
        "1.0",
        "@DEFAULT_AUDIO_SINK@",
        &format!("{clamped}%"),
    ]);
}

fn toggle_mute() {
    let _ = wpctl(&["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]);
}

fn unmute() {
    let _ = wpctl(&["set-mute", "@DEFAULT_AUDIO_SINK@", "0"]);
}

fn mute() {
    let _ = wpctl(&["set-mute", "@DEFAULT_AUDIO_SINK@", "1"]);
}

fn emit<F>(uinput: &mut UInputHandle<F>, ty: EventKind, code: u16, value: i32)
where
    F: AsRawFd,
{
    uinput
        .write(&[input_event {
            value,
            type_: ty as u16,
            code,
            time: timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
        }])
        .unwrap();
}

fn toggle_keys<F>(uinput: &mut UInputHandle<F>, codes: &Vec<Key>, value: i32)
where
    F: AsRawFd,
{
    if codes.is_empty() {
        return;
    }
    for kc in codes {
        emit(uinput, EventKind::Key, *kc as u16, value);
    }
    emit(
        uinput,
        EventKind::Synchronize,
        SynchronizeKind::Report as u16,
        0,
    );
}

fn main() {
    let mut drm = DrmBackend::open_card().unwrap();
    let (height, width) = drm.mode().size();
    let _ = panic::catch_unwind(AssertUnwindSafe(|| real_main(&mut drm)));
    let crash_bitmap = include_bytes!("crash_bitmap.raw");
    let mut map = drm.map().unwrap();
    let data = map.as_mut();
    let mut wptr = 0;
    for byte in crash_bitmap {
        for i in 0..8 {
            let bit = ((byte >> i) & 0x1) == 0;
            let color = if bit { 0xFF } else { 0x0 };
            data[wptr] = color;
            data[wptr + 1] = color;
            data[wptr + 2] = color;
            data[wptr + 3] = color;
            wptr += 4;
        }
    }
    drop(map);
    drm.dirty(&[ClipRect::new(0, 0, height, width)]).unwrap();
    let mut sigset = SigSet::empty();
    sigset.add(Signal::SIGTERM);
    sigset.wait().unwrap();
}

fn real_main(drm: &mut DrmBackend) {
    let (height, width) = drm.mode().size();
    let (db_width, db_height) = drm.fb_info().unwrap().size();
    let mut uinput = UInputHandle::new(OpenOptions::new().write(true).open("/dev/uinput").unwrap());
    let mut backlight = BacklightManager::new();
    let mut cfg_mgr = ConfigManager::new();
    let (mut cfg, mut layers) = cfg_mgr.load_config(width);
    let mut pixel_shift = PixelShiftManager::new();
    let mut last = Instant::now();

    // NOTE (local fork): upstream drops privileges here to nobody with the
    // input/video groups. This fork keeps running as root because reading and
    // writing the session volume (wpctl -> PipeWire in /run/user/1000) needs
    // access that nobody does not have (tested 2026-12-14). Restore the block
    // below to re-harden, at the cost of a non-functional volume slider.
    // let groups = ["input", "video"];
    // PrivDrop::default()
    //     .user("nobody")
    //     .group_list(&groups)
    //     .apply()
    //     .unwrap_or_else(|e| panic!("Failed to drop privileges: {}", e));

    let mut surface =
        ImageSurface::create(Format::ARgb32, db_width as i32, db_height as i32).unwrap();
    let mut active_layer = 0;
    let mut needs_complete_redraw = true;

    let mut input_tb = Libinput::new_with_udev(Interface);
    let mut input_main = Libinput::new_with_udev(Interface);
    input_tb.udev_assign_seat("seat-touchbar").unwrap();
    input_main.udev_assign_seat("seat0").unwrap();
    let udev_monitor = MonitorBuilder::new()
        .unwrap()
        .match_subsystem("power_supply")
        .unwrap()
        .listen()
        .unwrap();
    let epoll = Epoll::new(EpollCreateFlags::empty()).unwrap();
    epoll
        .add(input_main.as_fd(), EpollEvent::new(EpollFlags::EPOLLIN, 0))
        .unwrap();
    epoll
        .add(input_tb.as_fd(), EpollEvent::new(EpollFlags::EPOLLIN, 1))
        .unwrap();
    epoll
        .add(cfg_mgr.fd(), EpollEvent::new(EpollFlags::EPOLLIN, 2))
        .unwrap();
    epoll
        .add(&udev_monitor, EpollEvent::new(EpollFlags::EPOLLIN, 3))
        .unwrap();
    uinput.set_evbit(EventKind::Key).unwrap();
    for k in Key::iter() {
        uinput.set_keybit(k).unwrap();
    }
    let mut dev_name_c = [0 as c_char; 80];
    let dev_name = "Dynamic Function Row Virtual Input Device".as_bytes();
    for i in 0..dev_name.len() {
        dev_name_c[i] = dev_name[i] as c_char;
    }
    uinput
        .dev_setup(&uinput_setup {
            id: input_id {
                bustype: 0x19,
                vendor: 0x1209,
                product: 0x316E,
                version: 1,
            },
            ff_effects_max: 0,
            name: dev_name_c,
        })
        .unwrap();
    uinput.dev_create().unwrap();

    let mut digitizer: Option<InputDevice> = None;
    let mut touches = HashMap::<u32, (usize, usize)>::new();
    // volume slider drag state: seat slot -> (button index, moved)
    // seat slot -> (button index, moved, zone): 0 track, 1 left icon, 2 right icon, 3 close
    let mut slider_drag: HashMap<u32, (usize, bool, u8, f64)> = HashMap::new();
    let mut last_vol_set = Instant::now() - Duration::from_secs(10);
    let mut last_volume: Option<(f64, bool)> = None;
    let mut last_brightness: Option<f64> = None;
    let mut last_redraw_ts = if layers[active_layer].faster_refresh {
        Local::now().second()
    } else {
        Local::now().minute()
    };
    loop {
        if cfg_mgr.update_config(&mut cfg, &mut layers, width) {
            touches = HashMap::<u32, (usize, usize)>::new();
            slider_drag.clear();
            active_layer = 0;
            needs_complete_redraw = true;
        }

        let now = Local::now();
        let ms_left = if layers[active_layer].faster_refresh {
            (1000 - now.timestamp_subsec_millis() % 1000) as i32
        } else {
            ((60 - now.second()) * 1000) as i32
        };
        let mut next_timeout_ms = min(ms_left, TIMEOUT_MS);

        // Volume slider: keep the fill in sync with the session volume and
        // wake often enough to feel live while the volume changes elsewhere.
        if layers[active_layer].has_slider || layers[active_layer].has_brightness {
            if layers[active_layer].has_slider {
                if let Some((vol, muted)) = get_volume() {
                    if last_volume != Some((vol, muted)) {
                        last_volume = Some((vol, muted));
                        for (_, button) in &mut layers[active_layer].buttons {
                            if let ButtonImage::VolumeSlider { level, muted: m, .. } =
                                &mut button.image
                            {
                                *level = vol;
                                *m = muted;
                            }
                            button.changed = true;
                        }
                    }
                }
            }
            if layers[active_layer].has_brightness {
                if let Some(lvl) = backlight::display_brightness() {
                    if last_brightness != Some(lvl) {
                        last_brightness = Some(lvl);
                        for (_, button) in &mut layers[active_layer].buttons {
                            if let ButtonImage::BrightnessSlider { level, .. } = &mut button.image {
                                *level = lvl;
                            }
                            button.changed = true;
                        }
                    }
                }
            }
            next_timeout_ms = min(next_timeout_ms, 700);
        }

        if cfg.enable_pixel_shift {
            let (pixel_shift_needs_redraw, pixel_shift_next_timeout_ms) = pixel_shift.update();
            if pixel_shift_needs_redraw {
                needs_complete_redraw = true;
            }
            next_timeout_ms = min(next_timeout_ms, pixel_shift_next_timeout_ms);
        }

        let current_ts = if layers[active_layer].faster_refresh {
            Local::now().second()
        } else {
            Local::now().minute()
        };
        if layers[active_layer].displays_time && (current_ts != last_redraw_ts) {
            needs_complete_redraw = true;
            last_redraw_ts = current_ts;
        }
        if layers[active_layer].displays_battery {
            for button in &mut layers[active_layer].buttons {
                if let ButtonImage::Battery(_, _, _) = button.1.image {
                    button.1.changed = true;
                }
            }
        }

        if needs_complete_redraw || layers[active_layer].buttons.iter().any(|b| b.1.changed) {
            let shift = if cfg.enable_pixel_shift {
                pixel_shift.get()
            } else {
                (0.0, 0.0)
            };
            let clips = layers[active_layer].draw(
                &cfg,
                width as i32,
                height as i32,
                &surface,
                shift,
                needs_complete_redraw,
            );
            let data = surface.data().unwrap();
            drm.map().unwrap().as_mut()[..data.len()].copy_from_slice(&data);
            drm.dirty(&clips).unwrap();
            needs_complete_redraw = false;
        }

        match epoll.wait(
            &mut [EpollEvent::new(EpollFlags::EPOLLIN, 0)],
            next_timeout_ms as u16,
        ) {
            Err(Errno::EINTR) | Ok(_) => 0,
            e => e.unwrap(),
        };

        _ = udev_monitor.iter().last();

        input_tb.dispatch().unwrap();
        input_main.dispatch().unwrap();
        for event in &mut input_tb.clone().chain(input_main.clone()) {
            backlight.process_event(&event);
            match event {
                Event::Device(DeviceEvent::Added(evt)) => {
                    let dev = evt.device();
                    if dev.name().contains(" Touch Bar") {
                        digitizer = Some(dev);
                    }
                }
                Event::Keyboard(KeyboardEvent::Key(key)) => {
                    if key.key() == Key::Fn as u32 {
                        if cfg.double_press_switch_layers > 0 && key.key_state() == KeyState::Pressed {
                            if last.elapsed() < Duration::from_millis(cfg.double_press_switch_layers.into()) {
                                layers.swap(0, 1);
                            }
                            last = Instant::now();
                        }
                        let new_layer = match key.key_state() {
                            KeyState::Pressed => 1,
                            KeyState::Released => 0,
                        };
                        if active_layer != new_layer {
                            active_layer = new_layer;
                            needs_complete_redraw = true;
                        }
                    }
                }
                Event::Touch(te) => {
                    if Some(te.device()) != digitizer || backlight.current_bl() == 0 {
                        continue;
                    }
                    match te {
                        TouchEvent::Down(dn) => {
                            let x = dn.x_transformed(width as u32);
                            let y = dn.y_transformed(height as u32);
                            if let Some(btn) = layers[active_layer].hit(width, height, x, y, None) {
                                touches.insert(dn.seat_slot(), (active_layer, btn));
                                if layers[active_layer].buttons[btn].1.is_slider() {
                                    let mut zone = layers[active_layer]
                                        .slider_zone(width, btn, x)
                                        .unwrap_or(0);
                                    if layers[active_layer].buttons[btn].1.slider_collapsed() {
                                        // collapsed: any tap toggles, no side effects
                                        zone = 4;
                                    }
                                    slider_drag.insert(dn.seat_slot(), (btn, false, zone, x as f64));
                                } else {
                                    layers[active_layer].buttons[btn]
                                        .1
                                        .set_active(&mut uinput, true);
                                }
                            }
                        }
                        TouchEvent::Motion(mtn) => {
                            if let Some(entry) = slider_drag.get_mut(&mtn.seat_slot()) {
                                let x = mtn.x_transformed(width as u32) as f64;
                                if let Some((left_edge, bw)) =
                                    layers[active_layer].button_geom(width, entry.0)
                                {
                                    entry.3 = x;
                                    if entry.2 == 0 {
                                        // only track movement counts as a drag;
                                        // jitter on icons/close must not swallow taps
                                        entry.1 = true;
                                        let frac = ((x - left_edge - 42.0) / (bw - 130.0))
                                            .clamp(0.0, 1.0);
                                        let button = &mut layers[active_layer].buttons[entry.0].1;
                                        let throttled =
                                            last_vol_set.elapsed() >= Duration::from_millis(40);
                                        if throttled {
                                            last_vol_set = Instant::now();
                                            if button.is_brightness() {
                                                backlight::set_display_brightness(frac);
                                            } else if frac <= 0.0 {
                                                // sliding to zero mutes
                                                mute();
                                                button.set_slider_muted(true);
                                                set_volume_pct(0.0);
                                            } else {
                                                // dragging up from mute unmutes
                                                if button.slider_muted() {
                                                    unmute();
                                                    button.set_slider_muted(false);
                                                }
                                                set_volume_pct(frac * 100.0);
                                            }
                                        }
                                        button.set_slider_level(frac);
                                        button.changed = true;
                                    }
                                }
                                continue;
                            }
                            if !touches.contains_key(&mtn.seat_slot()) {
                                continue;
                            }

                            let x = mtn.x_transformed(width as u32);
                            let y = mtn.y_transformed(height as u32);
                            let (layer, btn) = *touches.get(&mtn.seat_slot()).unwrap();
                            let hit = layers[active_layer]
                                .hit(width, height, x, y, Some(btn))
                                .is_some();
                            layers[layer].buttons[btn].1.set_active(&mut uinput, hit);
                        }
                        TouchEvent::Up(up) => {
                            if let Some((btn, moved, zone, down_x)) =
                                slider_drag.remove(&up.seat_slot())
                            {
                                let button = &mut layers[active_layer].buttons[btn].1;
                                if button.slider_collapsed() {
                                    // tapping the compact button expands the slider
                                    button.toggle_slider_collapse();
                                    button.changed = true;
                                    layers[active_layer].recompute();
                                    needs_complete_redraw = true;
                                } else {
                                    match zone {
                                        3 => {
                                            button.toggle_slider_collapse();
                                            button.changed = true;
                                            layers[active_layer].recompute();
                                            needs_complete_redraw = true;
                                        }
                                        1 | 2 => {
                                            if !button.is_brightness() {
                                                toggle_mute();
                                            }
                                        }
                                        0 => {
                                            if !moved {
                                                let is_bright = button.is_brightness();
                                                let was_muted = button.slider_muted();
                                                let frac = layers[active_layer]
                                                    .button_geom(width, btn)
                                                    .map(|(le, bw)| {
                                                        ((down_x - le - 42.0) / (bw - 130.0))
                                                            .clamp(0.0, 1.0)
                                                    });
                                                if let Some(frac) = frac {
                                                    if is_bright {
                                                        backlight::set_display_brightness(frac);
                                                    } else if frac <= 0.0 {
                                                        // tapping the far left mutes
                                                        mute();
                                                        layers[active_layer].buttons[btn]
                                                            .1
                                                            .set_slider_muted(true);
                                                        set_volume_pct(0.0);
                                                    } else {
                                                        if was_muted {
                                                            unmute();
                                                            layers[active_layer].buttons[btn]
                                                                .1
                                                                .set_slider_muted(false);
                                                        }
                                                        set_volume_pct(frac * 100.0);
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                continue;
                            }
                            if !touches.contains_key(&up.seat_slot()) {
                                continue;
                            }
                            let (layer, btn) = *touches.get(&up.seat_slot()).unwrap();
                            layers[layer].buttons[btn].1.set_active(&mut uinput, false);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        backlight.update_backlight(&cfg);
    }
}
