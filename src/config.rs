use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::format::{Item, StrftimeItems};
use serde::Deserialize;

use crate::color::Color;

pub const DEFAULT_TIME_FORMAT: &str = "%H:%M";
pub const DEFAULT_DATE_FORMAT: &str = "%a, %b %d";

#[derive(Debug, Clone)]
pub struct Config {
    pub time_format: String,
    pub date_format: String,
    pub clock_update_interval: u32,
    pub idle_hide: bool,
    pub idle_timeout: u32,
    pub start_hidden: bool,
    pub lock_command: Option<String>,
    pub unlock_command: Option<String>,
    pub pam_service: Option<String>,
    pub prompt: String,
    pub prompt_style: PromptStyle,
    pub theme: Theme,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStyle {
    /// Dimmed text inside the empty field.
    Placeholder,
    /// Text to the left of the field.
    Label,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub font: String,
    pub background: Color,
    pub foreground: Color,
    pub clock_size: f32,
    pub date_size: f32,
    pub status_size: f32,
    pub caret: Color,
    pub underline: Color,
    pub error: Color,
    pub prompt: Color,
    pub input_width: Option<f32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            time_format: DEFAULT_TIME_FORMAT.into(),
            date_format: DEFAULT_DATE_FORMAT.into(),
            clock_update_interval: 1000,
            idle_hide: false,
            idle_timeout: 15,
            start_hidden: false,
            lock_command: None,
            unlock_command: None,
            pam_service: None,
            prompt: "\u{F033E}".into(),
            prompt_style: PromptStyle::Label,
            theme: Theme::default(),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            font: "JetBrainsMono Nerd Font".into(),
            background: Color::rgb(0, 0, 0),
            foreground: Color::rgb(255, 255, 255),
            clock_size: 48.0,
            date_size: 16.0,
            status_size: 14.0,
            caret: Color::rgb(255, 255, 255),
            underline: Color::rgba(255, 255, 255, 77),
            error: Color::rgb(255, 0, 0),
            prompt: Color::rgba(255, 255, 255, 128),
            input_width: None,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct RawConfig {
    time_format: Option<String>,
    date_format: Option<String>,
    clock_update_interval: Option<i64>,
    idle_hide: Option<bool>,
    idle_timeout: Option<i64>,
    start_hidden: Option<bool>,
    lock_command: Option<String>,
    unlock_command: Option<String>,
    pam_service: Option<String>,
    prompt: Option<String>,
    prompt_style: Option<String>,
    theme: Option<RawTheme>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct RawTheme {
    font: Option<String>,
    background: Option<String>,
    foreground: Option<String>,
    clock_size: Option<f32>,
    date_size: Option<f32>,
    status_size: Option<f32>,
    caret: Option<String>,
    underline: Option<String>,
    error: Option<String>,
    prompt: Option<String>,
    input_width: Option<f32>,
}

const TOP_KEYS: &[&str] = &[
    "time-format",
    "date-format",
    "clock-update-interval",
    "idle-hide",
    "idle-timeout",
    "start-hidden",
    "lock-command",
    "unlock-command",
    "pam-service",
    "prompt",
    "prompt-style",
    "theme",
];

const THEME_KEYS: &[&str] = &[
    "font",
    "background",
    "foreground",
    "clock-size",
    "date-size",
    "status-size",
    "caret",
    "underline",
    "error",
    "prompt",
    "input-width",
];

pub fn default_path() -> Option<PathBuf> {
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let mut candidates: Vec<PathBuf> = user.into_iter().collect();
    let system = std::env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".into());
    candidates.extend(
        system
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
    );
    candidates
        .into_iter()
        .map(|dir| dir.join("screenlock").join("config.toml"))
        .find(|p| p.is_file())
}

// A broken config must never stop the screen from locking, so every problem
// is reported and replaced by its default.
pub fn load(path: Option<&Path>) -> Config {
    let mut config = Config::default();
    let Some(path) = path else { return config };

    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            warn!("cannot read {}: {err}", path.display());
            return config;
        }
    };

    let table: toml::Table = match text.parse() {
        Ok(table) => table,
        Err(err) => {
            warn!("cannot parse {}: {err}", path.display());
            return config;
        }
    };
    for key in table.keys().filter(|k| !TOP_KEYS.contains(&k.as_str())) {
        warn!("{}: unknown key `{key}`", path.display());
    }
    if let Some(toml::Value::Table(theme)) = table.get("theme") {
        for key in theme.keys().filter(|k| !THEME_KEYS.contains(&k.as_str())) {
            warn!("{}: unknown key `theme.{key}`", path.display());
        }
    }

    let raw: RawConfig = match RawConfig::deserialize(table) {
        Ok(raw) => raw,
        Err(err) => {
            warn!("invalid config {}: {err}", path.display());
            return config;
        }
    };

    if let Some(fmt) = raw.time_format {
        match check_format(&fmt) {
            Ok(()) => config.time_format = fmt,
            Err(err) => warn!("time-format: {err}"),
        }
    }
    if let Some(fmt) = raw.date_format {
        match check_format(&fmt) {
            Ok(()) => config.date_format = fmt,
            Err(err) => warn!("date-format: {err}"),
        }
    }
    if let Some(ms) = raw.clock_update_interval {
        if ms < 1 {
            warn!("invalid clock-update-interval {ms}, using 1");
        }
        config.clock_update_interval = ms.clamp(1, 3_600_000) as u32;
    }
    if let Some(secs) = raw.idle_timeout {
        if secs < 1 {
            warn!("invalid idle-timeout {secs}, using 1");
        }
        config.idle_timeout = secs.clamp(1, 86_400) as u32;
    }
    config.idle_hide = raw.idle_hide.unwrap_or(config.idle_hide);
    config.start_hidden = raw.start_hidden.unwrap_or(config.start_hidden);
    config.lock_command = raw.lock_command.filter(|c| !c.trim().is_empty());
    config.unlock_command = raw.unlock_command.filter(|c| !c.trim().is_empty());
    config.pam_service = raw.pam_service.filter(|s| !s.trim().is_empty());
    if let Some(prompt) = raw.prompt {
        config.prompt = prompt;
    }
    match raw.prompt_style.as_deref() {
        Some("placeholder") => config.prompt_style = PromptStyle::Placeholder,
        Some("label") => config.prompt_style = PromptStyle::Label,
        Some(other) => warn!("prompt-style: expected `placeholder` or `label`, got `{other}`"),
        None => {}
    }

    if let Some(t) = raw.theme {
        let theme = &mut config.theme;
        if let Some(font) = t.font.filter(|f| !f.trim().is_empty()) {
            theme.font = font;
        }
        set_color(&mut theme.background, t.background, "background");
        set_color(&mut theme.foreground, t.foreground, "foreground");
        set_color(&mut theme.caret, t.caret, "caret");
        set_color(&mut theme.underline, t.underline, "underline");
        set_color(&mut theme.error, t.error, "error");
        set_color(&mut theme.prompt, t.prompt, "prompt");
        set_size(&mut theme.clock_size, t.clock_size, "clock-size");
        set_size(&mut theme.date_size, t.date_size, "date-size");
        set_size(&mut theme.status_size, t.status_size, "status-size");
        match t.input_width {
            Some(w) if w.is_finite() && w > 0.0 => theme.input_width = Some(w),
            Some(w) => warn!("theme.input-width: invalid value {w}"),
            None => {}
        }
    }

    config
}

fn set_color(slot: &mut Color, value: Option<String>, name: &str) {
    if let Some(value) = value {
        match Color::parse(&value) {
            Some(color) => *slot = color,
            None => warn!("theme.{name}: cannot parse color `{value}`"),
        }
    }
}

fn set_size(slot: &mut f32, value: Option<f32>, name: &str) {
    match value {
        Some(v) if v.is_finite() && v > 0.0 && v <= 2000.0 => *slot = v,
        Some(v) => warn!("theme.{name}: invalid size {v}"),
        None => {}
    }
}

// chrono panics when formatting with an invalid specifier, so reject those up front.
fn check_format(fmt: &str) -> Result<(), String> {
    if StrftimeItems::new(fmt).any(|item| matches!(item, Item::Error)) {
        return Err(format!("invalid format string `{fmt}`"));
    }
    let mut out = String::new();
    write!(out, "{}", chrono::Local::now().format(fmt))
        .map_err(|_| format!("cannot format with `{fmt}`"))
}
