use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::CGRect;
use objc2_core_graphics::CGWindowID;

use crate::cgs::{self, RawWindowInfo};

#[derive(Debug, Clone)]
pub struct MenuBarItem {
    pub window_id: CGWindowID,
    pub frame: CGRect,
    pub title: Option<String>,
    pub owner_pid: i32,
    #[allow(dead_code)]
    pub owner_name: Option<String>,
    pub bundle_id: Option<String>,
    pub display_name: String,
    pub is_on_screen: bool,
    /// Per-process `AXExtrasMenuBar` child index on macOS 27+ (where `window_id` is synthetic).
    pub ax_item_index: Option<usize>,
    /// True on macOS 27+ for processes without a bundle ID (concealed whenever any assertion is live).
    pub ax_no_bundle_id: bool,
}

impl MenuBarItem {
    pub fn can_be_hidden(&self) -> bool {
        if let (Some(bid), Some(title)) = (self.bundle_id.as_deref(), self.title.as_deref()) {
            if bid == "com.apple.controlcenter"
                && matches!(title, "AudioVideoModule" | "FaceTime" | "MusicRecognition")
            {
                return false;
            }
        }
        true
    }

    pub fn is_movable(&self) -> bool {
        if self.ax_no_bundle_id {
            return false;
        }
        if let (Some(bid), Some(title)) = (self.bundle_id.as_deref(), self.title.as_deref()) {
            if bid == "com.apple.controlcenter"
                && (title == "Clock" || title == "BentoBox" || title.starts_with("BentoBox-"))
            {
                return false;
            }
            if bid == "com.apple.systemuiserver" && title == "Siri" {
                return false;
            }
        }
        true
    }

    pub fn from_raw(raw: RawWindowInfo) -> Option<Self> {
        if raw.layer != cgs::status_window_level() {
            return None;
        }
        // Prefer live CGS frame over cached window list bounds.
        let frame = cgs::window_frame(raw.window_id).unwrap_or(raw.frame);
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(raw.owner_pid);
        let bundle_id = app
            .as_ref()
            .and_then(|a| a.bundleIdentifier())
            .map(|s| s.to_string());
        let localized = app
            .as_ref()
            .and_then(|a| a.localizedName())
            .map(|s| s.to_string());

        let display_name = resolve_display_name(
            bundle_id.as_deref(),
            localized.as_deref(),
            raw.owner_name.as_deref(),
            raw.title.as_deref(),
        );

        Some(Self {
            window_id: raw.window_id,
            frame,
            title: raw.title,
            owner_pid: raw.owner_pid,
            owner_name: raw.owner_name,
            bundle_id,
            display_name,
            is_on_screen: raw.is_on_screen,
            ax_item_index: None,
            ax_no_bundle_id: false,
        })
    }
}

fn resolve_display_name(
    bundle_id: Option<&str>,
    localized: Option<&str>,
    owner_name: Option<&str>,
    title: Option<&str>,
) -> String {
    let best = localized
        .or(owner_name)
        .or(bundle_id)
        .unwrap_or("Unknown");
    if let (Some(bid), Some(t)) = (bundle_id, title) {
        if bid == "com.apple.controlcenter" {
            return match t {
                "AccessibilityShortcuts" => "Accessibility Shortcuts".to_string(),
                t if t == "BentoBox" || t.starts_with("BentoBox-") => "控制中心".to_string(),
                "Clock" => "时钟".to_string(),
                "FocusModes" => "Focus".to_string(),
                "KeyboardBrightness" => "Keyboard Brightness".to_string(),
                "MusicRecognition" => "Music Recognition".to_string(),
                "NowPlaying" => "Now Playing".to_string(),
                "ScreenMirroring" => "Screen Mirroring".to_string(),
                "StageManager" => "Stage Manager".to_string(),
                "UserSwitcher" => "Fast User Switching".to_string(),
                "WiFi" => "Wi-Fi".to_string(),
                other if other.starts_with("Item-") => "菜单栏应用".to_string(),
                _ => t.to_string(),
            };
        }
        if bid == "com.apple.systemuiserver" && t.contains("TimeMachine") {
            return "Time Machine".to_string();
        }
        if bid == "com.apple.Passwords.MenuBarExtra" {
            return "Passwords".to_string();
        }
    }
    best.to_string()
}

pub fn list_menu_bar_items(on_screen_only: bool, active_space_only: bool) -> Vec<MenuBarItem> {
    let wids = cgs::menu_bar_window_ids(on_screen_only, active_space_only);
    let mut items: Vec<MenuBarItem> = cgs::describe_windows(&wids)
        .into_iter()
        .filter_map(MenuBarItem::from_raw)
        .filter(|item| {
            // Exclude empty-title placeholder windows when querying active space (mirrors upstream Ice)
            if active_space_only {
                if let Some(t) = item.title.as_deref() {
                    if t.is_empty() {
                        return false;
                    }
                }
            }
            item.frame.size.width > 0.0 && item.frame.size.height > 0.0
        })
        .collect();

    items.sort_by(|a, b| {
        a.frame
            .origin
            .x
            .total_cmp(&b.frame.origin.x)
            .then_with(|| a.window_id.cmp(&b.window_id))
    });
    items
}

#[derive(Debug, Clone, Default)]
pub struct PartitionedItems {
    pub hidden: Vec<MenuBarItem>,
    pub visible: Vec<MenuBarItem>,
}

#[derive(Debug, Clone, Copy)]
pub struct HorizontalSpan {
    pub min_x: f64,
    pub width: f64,
}

impl HorizontalSpan {
    pub fn max_x(self) -> f64 {
        self.min_x + self.width
    }

    pub fn mid_x(self) -> f64 {
        self.min_x + self.width / 2.0
    }

    pub fn matches_rect(self, rect: CGRect) -> bool {
        (rect.origin.x - self.min_x).abs() <= 3.0 && (rect.size.width - self.width).abs() <= 6.0
    }
}

/// Finds the real WindowServer CGWindowID matching a control item's AppKit HorizontalSpan
/// or title (essential on macOS 26 where NSStatusItem's local windowNumber is a 64-bit proxy).
pub fn find_control_window_id(
    all_items: &[MenuBarItem],
    explicit_wid: Option<CGWindowID>,
    span: Option<HorizontalSpan>,
    autosave_title: &str,
) -> Option<CGWindowID> {
    if let Some(wid) = explicit_wid {
        if cgs::window_frame(wid).is_some() {
            return Some(wid);
        }
    }
    if let Some(s) = span {
        if let Some(found) = all_items.iter().find(|i| s.matches_rect(i.frame)) {
            return Some(found.window_id);
        }
    }
    all_items
        .iter()
        .find(|i| i.title.as_deref() == Some(autosave_title))
        .map(|i| i.window_id)
}

/// Partition menu bar items into hidden (left of hidden divider) and visible (right of it).
/// Uses AppKit horizontal frame spans (works identically on macOS 15 and macOS 26 where
/// `statusItem.button.window.windowNumber` is a 64-bit proxy ID `0x1_0000_0000` and
/// `CGWindowList` attributes all status windows to ControlCenter's PID).
pub fn partition_items(
    all_items: &[MenuBarItem],
    own_pid: i32,
    main_control_wid: Option<CGWindowID>,
    hidden_control_wid: Option<CGWindowID>,
    main_span: Option<HorizontalSpan>,
    hidden_span: Option<HorizontalSpan>,
) -> PartitionedItems {
    let is_own = |item: &MenuBarItem| {
        item.owner_pid == own_pid
            || main_control_wid == Some(item.window_id)
            || hidden_control_wid == Some(item.window_id)
            || main_span.is_some_and(|s| s.matches_rect(item.frame))
            || hidden_span.is_some_and(|s| s.matches_rect(item.frame))
            || matches!(
                item.title.as_deref(),
                Some("IceRustMain") | Some("IceRustHidden")
            )
    };

    // Resolve the hidden divider's horizontal bounds:
    // 1. Live AppKit span (always accurate on macOS 26 even without Screen Recording permission),
    // 2. CGS window frame for explicit CGWindowID (macOS 15),
    // 3. Matching title `"IceRustHidden"` (when Screen Recording permission is granted).
    let resolved_hidden = hidden_span
        .filter(|s| s.width > 0.0)
        .or_else(|| {
            hidden_control_wid
                .and_then(cgs::window_frame)
                .map(|r| HorizontalSpan {
                    min_x: r.origin.x,
                    width: r.size.width,
                })
        })
        .or_else(|| {
            all_items
                .iter()
                .find(|i| i.title.as_deref() == Some("IceRustHidden"))
                .map(|i| HorizontalSpan {
                    min_x: i.frame.origin.x,
                    width: i.frame.size.width,
                })
        });

    let Some(hf) = resolved_hidden else {
        return PartitionedItems {
            hidden: Vec::new(),
            visible: all_items
                .iter()
                .filter(|i| !is_own(i) && i.frame.size.width < 1000.0)
                .cloned()
                .collect(),
        };
    };

    let h_min_x = hf.min_x;
    let h_max_x = hf.max_x();

    let mut hidden = Vec::new();
    let mut visible = Vec::new();

    for item in all_items {
        if is_own(item) || !item.can_be_hidden() {
            continue;
        }
        // Skip ultra-wide divider windows owned by any menu bar manager (e.g., 1600-5016pt).
        if item.frame.size.width >= 1000.0 {
            continue;
        }
        let item_max_x = item.frame.origin.x + item.frame.size.width;
        if item_max_x <= h_min_x + 2.0 {
            hidden.push(item.clone());
        } else if item.frame.origin.x >= h_max_x - 2.0 {
            visible.push(item.clone());
        }
    }

    PartitionedItems { hidden, visible }
}
