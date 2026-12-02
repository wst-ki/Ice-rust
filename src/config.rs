use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub use_ice_bar: bool,
    pub show_divider_when_expanded: bool,
    pub start_hidden: bool,
    pub bar_location: BarLocation,
    pub click_strategy: ClickStrategy,
    pub temp_show_rehide_secs: f64,
    pub appearance: BarAppearance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarLocation {
    IceIcon,
    MousePointer,
    ScreenRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickStrategy {
    /// Temporarily Command-drag the hidden item to the visible section, click it, then return it.
    TempMove,
    /// Temporarily shrink the hidden divider to variableLength, click the item in place, then re-hide.
    ExpandClick,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BarAppearance {
    /// RGBA in 0.0..=1.0 (default: deep glossy dark pill matching Ice Bar)
    pub background_rgba: [f64; 4],
    pub border_rgba: [f64; 4],
    pub border_width: f64,
    pub hover_rgba: [f64; 4],
    /// Automatically invert dark monochrome template icons (from light menu bars) to crisp white
    /// while preserving colored app icons and light badges.
    pub auto_invert_dark_icons: bool,
    pub pill_shape: bool,
    pub corner_radius: f64,
    pub horizontal_padding: f64,
    pub vertical_padding: f64,
    pub item_spacing: f64,
    pub min_height: f64,
    pub top_offset: f64,
}

impl Default for BarAppearance {
    fn default() -> Self {
        Self {
            background_rgba: [0.035, 0.035, 0.045, 0.985],
            border_rgba: [1.0, 1.0, 1.0, 0.14],
            border_width: 0.75,
            hover_rgba: [1.0, 1.0, 1.0, 0.16],
            auto_invert_dark_icons: true,
            pill_shape: true,
            corner_radius: 14.0,
            horizontal_padding: 10.0,
            vertical_padding: 3.0,
            item_spacing: 2.0,
            min_height: 36.0,
            top_offset: 4.0,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            use_ice_bar: true,
            show_divider_when_expanded: true,
            start_hidden: true,
            bar_location: BarLocation::IceIcon,
            click_strategy: ClickStrategy::ExpandClick,
            temp_show_rehide_secs: 8.0,
            appearance: BarAppearance::default(),
        }
    }
}

impl Config {
    pub fn config_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(".config/ice-rust/config.toml"))
    }

    pub fn load_or_default() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("[ice-rust] invalid config {}: {e}; using defaults", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn ensure_default_file() -> Option<PathBuf> {
        let path = Self::config_path()?;
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(text) = toml::to_string_pretty(&Self::default()) {
                let _ = fs::write(&path, text);
            }
        }
        Some(path)
    }
}
