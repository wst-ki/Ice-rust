use std::thread;
use std::time::Duration;

use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGWindowID,
};

use crate::cgs;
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
    CGEvent::set_integer_value_field(Some(&ev), CGEventField::EventTargetUnixProcessID, target_pid as i64);
    CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventWindowUnderMousePointer, wid);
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

/// Attempts a Command-drag move of `item` to the left edge of `target_item` (or right edge when `right_of == true`).
pub fn move_item_relative(
    item: &MenuBarItem,
    target_wid: CGWindowID,
    right_of: bool,
) -> Result<(), String> {
    if !item.is_movable() {
        return Err(format!("item '{}' is not movable", item.display_name));
    }
    let target_frame = cgs::window_frame(target_wid)
        .ok_or_else(|| format!("target window {} frame unavailable", target_wid))?;
    let end_pt = CGPoint::new(
        if right_of {
            target_frame.origin.x + target_frame.size.width
        } else {
            target_frame.origin.x
        },
        target_frame.origin.y + target_frame.size.height / 2.0,
    );
    let start_pt = CGPoint::new(20_000.0, 20_000.0);
    let saved_cursor = current_mouse_location_cg();

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok_or_else(|| "failed to create CGEventSource".to_string())?;

    let down = make_item_mouse_event(
        &source,
        CGEventType::LeftMouseDown,
        start_pt,
        CGMouseButton::Left,
        CGEventFlags::MaskCommand,
        item.window_id,
        item.owner_pid,
        false,
    )
    .ok_or_else(|| "failed to create move mouseDown".to_string())?;

    let up = make_item_mouse_event(
        &source,
        CGEventType::LeftMouseUp,
        end_pt,
        CGMouseButton::Left,
        CGEventFlags::empty(),
        target_wid,
        item.owner_pid,
        false,
    )
    .ok_or_else(|| "failed to create move mouseUp".to_string())?;

    cgs::hide_cursor();
    CGEvent::post_to_pid(item.owner_pid, Some(&down));
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&down));
    thread::sleep(Duration::from_millis(30));
    CGEvent::post_to_pid(item.owner_pid, Some(&up));
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&up));
    thread::sleep(Duration::from_millis(35));
    if let Some(prev) = saved_cursor {
        cgs::warp_mouse(prev);
    }
    cgs::show_cursor();
    Ok(())
}

/// Checks whether a target process currently has a popup/menu window visible on screen
/// that was not present in `baseline_window_ids`.
pub fn has_new_popup_window(pid: i32, baseline_window_ids: &[CGWindowID]) -> bool {
    let status_level = cgs::status_window_level();
    cgs::on_screen_windows_for_pid(pid).into_iter().any(|w| {
        !baseline_window_ids.contains(&w.window_id)
            && w.layer >= status_level
            && w.frame.size.width > 10.0
            && w.frame.size.height > 10.0
    })
}
