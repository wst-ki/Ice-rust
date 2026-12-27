use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFilterMask, CGEventFlags, CGEventSource, CGEventSourceStateID,
    CGEventSuppressionState, CGEventTapLocation, CGEventType, CGMouseButton, CGWindowID,
};

use crate::cgs::{self, RawWindowInfo};
use crate::menu_bar::MenuBarItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickButton {
    Left,
    Right,
}

/// Private CGEventField holding target CGWindowID (matches upstream Ice `0x33`).
const CG_EVENT_FIELD_WINDOW_ID: CGEventField = CGEventField(0x33);

pub fn current_mouse_location_cg() -> Option<CGPoint> {
    let ev = CGEvent::new(None)?;
    Some(CGEvent::location(Some(&ev)))
}

fn permit_all_local_events() {
    if let Some(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) {
        let all = CGEventFilterMask::PermitLocalMouseEvents
            | CGEventFilterMask::PermitLocalKeyboardEvents
            | CGEventFilterMask::PermitSystemDefinedEvents;
        CGEventSource::set_local_events_filter_during_suppression_state(
            Some(&src),
            all,
            CGEventSuppressionState::EventSuppressionStateRemoteMouseDrag,
        );
        CGEventSource::set_local_events_filter_during_suppression_state(
            Some(&src),
            all,
            CGEventSuppressionState::EventSuppressionStateSuppressionInterval,
        );
        CGEventSource::set_local_events_suppression_interval(Some(&src), 0.0);
    }
}

fn make_item_mouse_event(
    source: &CGEventSource,
    event_type: CGEventType,
    location: CGPoint,
    button: CGMouseButton,
    flags: CGEventFlags,
    target_wid: CGWindowID,
    target_pid: i32,
    is_click: bool,
) -> Option<objc2_core_foundation::CFRetained<CGEvent>> {
    let ev = CGEvent::new_mouse_event(Some(source), event_type, location, button)?;
    CGEvent::set_flags(Some(&ev), flags);
    let wid = target_wid as i64;
    CGEvent::set_integer_value_field(
        Some(&ev),
        CGEventField::EventTargetUnixProcessID,
        target_pid as i64,
    );
    CGEvent::set_integer_value_field(
        Some(&ev),
        CGEventField::MouseEventWindowUnderMousePointer,
        wid,
    );
    CGEvent::set_integer_value_field(
        Some(&ev),
        CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
        wid,
    );
    CGEvent::set_integer_value_field(Some(&ev), CG_EVENT_FIELD_WINDOW_ID, wid);
    if is_click {
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventClickState, 1);
    }
    Some(ev)
}

fn rects_almost_eq(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() < 1.0 && (a.origin.y - b.origin.y).abs() < 1.0
}

fn wait_for_frame_change(wid: CGWindowID, initial: CGRect, timeout_ms: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        if let Some(cur) = cgs::window_frame(wid) {
            if !rects_almost_eq(cur, initial) {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(8));
    }
    false
}

/// Posts a synthetic left or right click directly at the menu bar item's current frame center,
/// hiding and restoring the cursor around the click so the pointer does not visibly jump.
pub fn click_item_at_current_frame(item: &MenuBarItem, button: ClickButton) -> Result<(), String> {
    let frame = cgs::window_frame(item.window_id)
        .ok_or_else(|| format!("cannot query live frame for wid={}", item.window_id))?;
    let click_pt = CGPoint::new(
        frame.origin.x + frame.size.width / 2.0,
        frame.origin.y + frame.size.height / 2.0,
    );
    let saved_cursor = current_mouse_location_cg();

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok_or_else(|| "failed to create CGEventSource".to_string())?;
    permit_all_local_events();

    let (down_ty, up_ty, cg_btn) = match button {
        ClickButton::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
        ),
        ClickButton::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGMouseButton::Right,
        ),
    };

    let down = make_item_mouse_event(
        &source,
        down_ty,
        click_pt,
        cg_btn,
        CGEventFlags::empty(),
        item.window_id,
        item.owner_pid,
        true,
    )
    .ok_or_else(|| "failed to create mouseDown CGEvent".to_string())?;

    let up = make_item_mouse_event(
        &source,
        up_ty,
        click_pt,
        cg_btn,
        CGEventFlags::empty(),
        item.window_id,
        item.owner_pid,
        true,
    )
    .ok_or_else(|| "failed to create mouseUp CGEvent".to_string())?;

    cgs::hide_cursor();
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&down));
    thread::sleep(Duration::from_millis(18));
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&up));
    thread::sleep(Duration::from_millis(12));
    if let Some(prev) = saved_cursor {
        cgs::warp_mouse(prev);
    }
    cgs::show_cursor();
    Ok(())
}

/// Posts a synthetic left or right click at an explicit screen-space point (used on macOS 27+
/// where status items are positioned via `AXExtrasMenuBar` rather than individual CGWindowIDs).
pub fn click_at_point(
    click_pt: CGPoint,
    target_pid: Option<i32>,
    button: ClickButton,
) -> Result<(), String> {
    let saved_cursor = current_mouse_location_cg();
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok_or_else(|| "failed to create CGEventSource".to_string())?;
    permit_all_local_events();

    let (down_ty, up_ty, cg_btn) = match button {
        ClickButton::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
        ),
        ClickButton::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGMouseButton::Right,
        ),
    };

    let down = CGEvent::new_mouse_event(Some(&source), down_ty, click_pt, cg_btn)
        .ok_or_else(|| "failed to create mouseDown CGEvent".to_string())?;
    let up = CGEvent::new_mouse_event(Some(&source), up_ty, click_pt, cg_btn)
        .ok_or_else(|| "failed to create mouseUp CGEvent".to_string())?;
    CGEvent::set_integer_value_field(Some(&down), CGEventField::MouseEventClickState, 1);
    CGEvent::set_integer_value_field(Some(&up), CGEventField::MouseEventClickState, 1);
    if let Some(pid) = target_pid {
        CGEvent::set_integer_value_field(
            Some(&down),
            CGEventField::EventTargetUnixProcessID,
            pid as i64,
        );
        CGEvent::set_integer_value_field(
            Some(&up),
            CGEventField::EventTargetUnixProcessID,
            pid as i64,
        );
    }

    cgs::hide_cursor();
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&down));
    thread::sleep(Duration::from_millis(18));
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&up));
    thread::sleep(Duration::from_millis(12));
    if let Some(prev) = saved_cursor {
        cgs::warp_mouse(prev);
    }
    cgs::show_cursor();
    Ok(())
}

/// Moves `item` to the left edge (`right_of == false`) or right edge (`right_of == true`)
/// of `target_wid` via synthetic Command-drag events, verifying frame movement with retries.
pub fn move_item_relative(
    item: &MenuBarItem,
    target_wid: CGWindowID,
    right_of: bool,
) -> Result<(), String> {
    if !item.is_movable() {
        return Err(format!("item '{}' is not movable", item.display_name));
    }
    if item.window_id == target_wid {
        return Ok(());
    }
    let initial_frame = cgs::window_frame(item.window_id)
        .ok_or_else(|| format!("item window {} frame unavailable", item.window_id))?;
    let target_frame = cgs::window_frame(target_wid)
        .ok_or_else(|| format!("target window {} frame unavailable", target_wid))?;

    // Already in desired position?
    let already_ok = if right_of {
        (initial_frame.origin.x - (target_frame.origin.x + target_frame.size.width)).abs() <= 2.0
    } else {
        ((initial_frame.origin.x + initial_frame.size.width) - target_frame.origin.x).abs() <= 2.0
    };
    if already_ok {
        return Ok(());
    }

    let saved_cursor = current_mouse_location_cg();
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok_or_else(|| "failed to create CGEventSource".to_string())?;
    permit_all_local_events();

    cgs::hide_cursor();
    let mut moved = false;

    for attempt in 1..=3 {
        let cur_item_frame = cgs::window_frame(item.window_id).unwrap_or(initial_frame);
        let cur_target_frame = cgs::window_frame(target_wid).unwrap_or(target_frame);

        let end_pt = CGPoint::new(
            if right_of {
                cur_target_frame.origin.x + cur_target_frame.size.width - 1.0
            } else {
                cur_target_frame.origin.x + 1.0
            },
            cur_target_frame.origin.y + cur_target_frame.size.height / 2.0,
        );
        // Attempt 1 uses upstream offscreen start point; retry attempts use live center when onscreen.
        let start_pt = if attempt == 1 || cur_item_frame.origin.x < 0.0 {
            CGPoint::new(20_000.0, 20_000.0)
        } else {
            CGPoint::new(
                cur_item_frame.origin.x + cur_item_frame.size.width / 2.0,
                cur_item_frame.origin.y + cur_item_frame.size.height / 2.0,
            )
        };
        let fallback_pt = CGPoint::new(
            cur_item_frame.origin.x + cur_item_frame.size.width / 2.0,
            cur_item_frame.origin.y + cur_item_frame.size.height / 2.0,
        );

        let Some(down) = make_item_mouse_event(
            &source,
            CGEventType::LeftMouseDown,
            start_pt,
            CGMouseButton::Left,
            CGEventFlags::MaskCommand,
            item.window_id,
            item.owner_pid,
            false,
        ) else {
            break;
        };
        let Some(up) = make_item_mouse_event(
            &source,
            CGEventType::LeftMouseUp,
            end_pt,
            CGMouseButton::Left,
            CGEventFlags::empty(),
            target_wid,
            item.owner_pid,
            false,
        ) else {
            break;
        };

        CGEvent::post_to_pid(item.owner_pid, Some(&down));
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&down));
        let _ = wait_for_frame_change(item.window_id, cur_item_frame, 65);

        let mid_frame = cgs::window_frame(item.window_id).unwrap_or(cur_item_frame);
        CGEvent::post_to_pid(item.owner_pid, Some(&up));
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&up));
        let changed_after_up = wait_for_frame_change(item.window_id, mid_frame, 90);

        let final_frame = cgs::window_frame(item.window_id).unwrap_or(cur_item_frame);
        if changed_after_up || !rects_almost_eq(final_frame, initial_frame) {
            moved = true;
            cgs::log_line(&format!(
                "move ok (attempt {}): wid={} x {:.0} -> {:.0} (target wid={} right_of={})",
                attempt,
                item.window_id,
                initial_frame.origin.x,
                final_frame.origin.x,
                target_wid,
                right_of
            ));
            break;
        }

        // Release any stuck drag state before retrying.
        if let Some(fb) = make_item_mouse_event(
            &source,
            CGEventType::LeftMouseUp,
            fallback_pt,
            CGMouseButton::Left,
            CGEventFlags::empty(),
            item.window_id,
            item.owner_pid,
            false,
        ) {
            CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&fb));
        }
        thread::sleep(Duration::from_millis(40));
    }

    if let Some(prev) = saved_cursor {
        cgs::warp_mouse(prev);
    }
    cgs::show_cursor();

    if moved {
        Ok(())
    } else {
        Err(format!(
            "move did not reposition wid={} (check Accessibility permission)",
            item.window_id
        ))
    }
}

/// Returns true if `w` looks like a menu bar item's opened menu, popover, or compact tray panel.
/// Works on macOS 26 where status items report `owner_pid == ControlCenter` while their opened
/// menus/popovers belong to the real app's PID.
fn is_candidate_popup(w: &RawWindowInfo, own_pid: i32, status_level: i32) -> bool {
    if w.owner_pid == own_pid || w.alpha <= 0.01 || w.layer < 0 {
        return false;
    }
    if w.frame.size.width < 36.0 || w.frame.size.height < 24.0 {
        return false;
    }
    // Exclude layer-25 status bar strip icons along the top menu bar.
    if w.layer == status_level && w.frame.origin.y <= 4.0 && w.frame.size.height <= 46.0 {
        return false;
    }
    if w.layer > 0 {
        // NSMenu (layer 101), NSPopover/MenuBarExtra (layer 25, height > 46), floating/modal panels.
        return true;
    }
    // Layer-0 compact dropdowns anchored directly beneath the menu bar (some Electron/custom trays),
    // while ignoring large normal application windows so they don't hold the icon indefinitely.
    w.frame.origin.y <= 55.0 && w.frame.size.width <= 600.0 && w.frame.size.height <= 750.0
}

/// Tracks popup/menu/popover windows opened after clicking a menu bar item across all processes.
pub struct PopupTracker {
    own_pid: i32,
    status_level: i32,
    baseline_wids: HashSet<CGWindowID>,
    tracked_wids: HashSet<CGWindowID>,
    tracked_pids: HashSet<i32>,
    saw_popup: bool,
}

impl PopupTracker {
    pub fn capture_baseline(own_pid: i32) -> Self {
        let baseline_wids: HashSet<CGWindowID> =
            cgs::on_screen_window_ids().into_iter().collect();
        Self {
            own_pid,
            status_level: cgs::status_window_level(),
            baseline_wids,
            tracked_wids: HashSet::new(),
            tracked_pids: HashSet::new(),
            saw_popup: false,
        }
    }

    pub fn saw_popup(&self) -> bool {
        self.saw_popup
    }

    /// Scans currently on-screen windows and returns `true` while any detected popup/menu/submenu
    /// remains visible.
    pub fn is_popup_open(&mut self) -> bool {
        let on_screen = cgs::all_on_screen_windows();
        let mut any_open = false;

        for w in &on_screen {
            if self.tracked_wids.contains(&w.window_id) {
                any_open = true;
                continue;
            }
            if !self.baseline_wids.contains(&w.window_id)
                && is_candidate_popup(w, self.own_pid, self.status_level)
            {
                if !self.saw_popup || self.tracked_pids.contains(&w.owner_pid) {
                    self.saw_popup = true;
                    self.tracked_wids.insert(w.window_id);
                    self.tracked_pids.insert(w.owner_pid);
                    any_open = true;
                }
            }
        }
        any_open
    }
}
