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
    pub macos27: MacOS27Config,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MacOS27Config {
    /// Application bundle identifiers hidden when concealing is active (also drives Ice Bar order).
    pub hidden_bundles: Vec<String>,
    /// Application bundle identifiers explicitly kept visible in the menu bar.
    pub visible_bundles: Vec<String>,
    /// System item indices allowed while concealing (macOS 27.3 supports 0..=8; 2=Clock, 8=Control Center).
    pub allowed_system_items: Vec<i64>,
}

impl Default for MacOS27Config {
    fn default() -> Self {
        Self {
            hidden_bundles: Vec::new(),
            visible_bundles: Vec::new(),
            allowed_system_items: (0..=8).collect(),
        }
    }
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
            click_strategy: ClickStrategy::TempMove,
            temp_show_rehide_secs: 8.0,
            appearance: BarAppearance::default(),
            macos27: MacOS27Config::default(),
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

    pub fn save(&self) -> Result<PathBuf, String> {
        let path = Self::config_path().ok_or_else(|| "HOME not set".to_string())?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create config dir failed: {e}"))?;
        }
        let text =
            toml::to_string_pretty(self).map_err(|e| format!("serialize config failed: {e}"))?;
        fs::write(&path, text).map_err(|e| format!("write config failed: {e}"))?;
        Ok(path)
    }

    pub fn ensure_default_file() -> Option<PathBuf> {
        let path = Self::config_path()?;
        if !path.exists() {
            let _ = Self::default().save();
        }
        Some(path)
    }
}

pub fn launch_agent_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/LaunchAgents/dev.wstki.IceRust.plist"))
}

pub fn is_launch_at_login_enabled() -> bool {
    launch_agent_path().is_some_and(|p| p.exists())
}

pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    let path = launch_agent_path().ok_or_else(|| "HOME not set".to_string())?;
    if !enabled {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("remove LaunchAgent failed: {e}"))?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create LaunchAgents dir failed: {e}"))?;
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.wstki.IceRust</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_str}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>
"#
    );
    fs::write(&path, plist).map_err(|e| format!("write LaunchAgent failed: {e}"))?;
    Ok(())
}
