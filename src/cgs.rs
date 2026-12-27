use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{self, NonNull};
use std::thread;
use std::time::Duration;

use block2::RcBlock;
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFNumberType, CFRetained, CFString, CFType, CGPoint, CGRect,
    kCFAllocatorDefault, kCFTypeArrayCallBacks,
};
#[allow(deprecated)]
use objc2_core_graphics::{
    CGDisplayBounds, CGError, CGImage, CGMainDisplayID, CGPreflightScreenCaptureAccess,
    CGRequestScreenCaptureAccess, CGWindowID, CGWindowImageOption, CGWindowLevelForKey,
    CGWindowLevelKey, CGWindowListCreateDescriptionFromArray, CGWindowListCreateImageFromArray,
};

pub type CgsConnectionId = i32;
pub type CgsSpaceId = usize;

const CGS_SPACE_INCLUDES_CURRENT: u32 = 1 << 0;
const CGS_SPACE_INCLUDES_OTHERS: u32 = 1 << 1;
const CGS_SPACE_INCLUDES_USER: u32 = 1 << 2;
const CGS_SPACE_ALL: u32 =
    CGS_SPACE_INCLUDES_CURRENT | CGS_SPACE_INCLUDES_OTHERS | CGS_SPACE_INCLUDES_USER;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSMainConnectionID() -> CgsConnectionId;
    fn CGSGetWindowCount(cid: CgsConnectionId, target_cid: CgsConnectionId, out_count: *mut i32) -> i32;
    fn CGSGetOnScreenWindowCount(
        cid: CgsConnectionId,
        target_cid: CgsConnectionId,
        out_count: *mut i32,
    ) -> i32;
    fn CGSGetOnScreenWindowList(
        cid: CgsConnectionId,
        target_cid: CgsConnectionId,
        count: i32,
        list: *mut CGWindowID,
        out_count: *mut i32,
    ) -> i32;
    fn CGSGetProcessMenuBarWindowList(
        cid: CgsConnectionId,
        target_cid: CgsConnectionId,
        count: i32,
        list: *mut CGWindowID,
        out_count: *mut i32,
    ) -> i32;
    fn CGSGetScreenRectForWindow(
        cid: CgsConnectionId,
        wid: CGWindowID,
        out_rect: *mut CGRect,
    ) -> i32;
    fn CGSGetActiveSpace(cid: CgsConnectionId) -> CgsSpaceId;
    fn CGSSpaceGetType(cid: CgsConnectionId, sid: CgsSpaceId) -> u32;
    fn CGSCopySpacesForWindows(
        cid: CgsConnectionId,
        mask: u32,
        window_ids: &CFArray,
    ) -> *mut CFArray;
    fn CGRectMakeWithDictionaryRepresentation(
        dict: &CFDictionary,
        rect: *mut CGRect,
    ) -> bool;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;

    static kCGWindowNumber: &'static CFString;
    static kCGWindowBounds: &'static CFString;
    static kCGWindowLayer: &'static CFString;
    static kCGWindowAlpha: &'static CFString;
    static kCGWindowOwnerPID: &'static CFString;
    static kCGWindowOwnerName: &'static CFString;
    static kCGWindowName: &'static CFString;
    static kCGWindowIsOnscreen: &'static CFString;
    static CGRectNull: CGRect;
}

pub fn cg_rect_null() -> CGRect {
    unsafe { CGRectNull }
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: Option<&CFDictionary>) -> bool;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(
        allocator: Option<&objc2_core_foundation::CFAllocator>,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *mut CFDictionary;
}

#[derive(Debug, Clone)]
pub struct RawWindowInfo {
    pub window_id: CGWindowID,
    pub frame: CGRect,
    pub title: Option<String>,
    pub layer: i32,
    #[allow(dead_code)]
    pub alpha: f64,
    pub owner_pid: i32,
    pub owner_name: Option<String>,
    pub is_on_screen: bool,
}

pub fn main_connection_id() -> CgsConnectionId {
    unsafe { CGSMainConnectionID() }
}

pub fn active_space_id() -> CgsSpaceId {
    unsafe { CGSGetActiveSpace(main_connection_id()) }
}

/// Returns true when the currently active macOS Space is a fullscreen app Space (`CGSSpaceType == 4`),
/// where macOS hides the menu bar and stops rendering status item backing surfaces while hidden.
pub fn is_active_space_fullscreen() -> bool {
    let cid = main_connection_id();
    let sid = unsafe { CGSGetActiveSpace(cid) };
    unsafe { CGSSpaceGetType(cid, sid) == 4 }
}

pub fn main_menu_window_level() -> i32 {
    CGWindowLevelForKey(CGWindowLevelKey::MainMenuWindowLevelKey)
}

pub fn status_window_level() -> i32 {
    CGWindowLevelForKey(CGWindowLevelKey::StatusWindowLevelKey)
}

pub fn main_display_bounds() -> CGRect {
    CGDisplayBounds(CGMainDisplayID())
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Prompts macOS Accessibility TCC dialog and opens System Settings → Privacy → Accessibility.
pub fn request_accessibility_permission() {
    unsafe {
        let keys: [*const c_void; 1] = [(kAXTrustedCheckOptionPrompt as *const CFString).cast()];
        let vals: [*const c_void; 1] = [kCFBooleanTrue];
        let raw_dict = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        if let Some(nn) = NonNull::new(raw_dict) {
            let dict = CFRetained::from_raw(nn);
            let _ = AXIsProcessTrustedWithOptions(Some(&dict));
        }
    }
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

pub fn warp_mouse(point: CGPoint) {
    unsafe {
        let _ = CGWarpMouseCursorPosition(point);
    }
}

pub fn hide_cursor() {
    unsafe {
        let _ = CGDisplayHideCursor(CGMainDisplayID());
    }
}

pub fn show_cursor() {
    unsafe {
        let _ = CGDisplayShowCursor(CGMainDisplayID());
    }
}

pub fn window_frame(window_id: CGWindowID) -> Option<CGRect> {
    let mut rect = CGRect::ZERO;
    let err = unsafe { CGSGetScreenRectForWindow(main_connection_id(), window_id, &mut rect) };
    if err == CGError::Success.0 {
        Some(rect)
    } else {
        None
    }
}

fn get_window_count() -> usize {
    let mut count: i32 = 0;
    let err = unsafe { CGSGetWindowCount(main_connection_id(), 0, &mut count) };
    if err == CGError::Success.0 && count > 0 {
        count as usize
    } else {
        0
    }
}

fn get_on_screen_window_list() -> Vec<CGWindowID> {
    let mut count: i32 = 0;
    let err = unsafe { CGSGetOnScreenWindowCount(main_connection_id(), 0, &mut count) };
    if err != CGError::Success.0 || count <= 0 {
        return Vec::new();
    }
    let mut list = vec![0u32; count as usize];
    let mut real_count: i32 = 0;
    let err = unsafe {
        CGSGetOnScreenWindowList(
            main_connection_id(),
            0,
            count,
            list.as_mut_ptr(),
            &mut real_count,
        )
    };
    if err != CGError::Success.0 || real_count <= 0 {
        return Vec::new();
    }
    list.truncate(real_count as usize);
    list
}

fn get_process_menu_bar_window_list() -> Vec<CGWindowID> {
    let count = get_window_count();
    if count == 0 {
        return Vec::new();
    }
    let mut list = vec![0u32; count];
    let mut real_count: i32 = 0;
    let err = unsafe {
        CGSGetProcessMenuBarWindowList(
            main_connection_id(),
            0,
            count as i32,
            list.as_mut_ptr(),
            &mut real_count,
        )
    };
    if err != CGError::Success.0 || real_count <= 0 {
        return Vec::new();
    }
    list.truncate(real_count as usize);
    list
}

pub fn is_window_on_active_space(window_id: CGWindowID) -> bool {
    let active = active_space_id();
    let num_val = window_id as i64;
    let Some(cf_num) = (unsafe {
        CFNumber::new(
            kCFAllocatorDefault,
            CFNumberType::SInt64Type,
            (&num_val as *const i64).cast::<c_void>(),
        )
    }) else {
        return false;
    };
    let mut ptrs: [*const c_void; 1] = [CFRetained::as_ptr(&cf_num).as_ptr().cast::<c_void>()];
    let Some(arr) = (unsafe {
        CFArray::new(
            kCFAllocatorDefault,
            ptrs.as_mut_ptr(),
            1,
            &kCFTypeArrayCallBacks,
        )
    }) else {
        return false;
    };

    let raw_spaces = unsafe { CGSCopySpacesForWindows(main_connection_id(), CGS_SPACE_ALL, &arr) };
    let Some(nn_spaces) = NonNull::new(raw_spaces) else {
        return false;
    };
    let spaces = unsafe { CFRetained::from_raw(nn_spaces) };
    let len = spaces.count();
    for idx in 0..len {
        let val_ptr = unsafe { spaces.value_at_index(idx) };
        if val_ptr.is_null() {
            continue;
        }
        let num_ref = unsafe { &*(val_ptr.cast::<CFNumber>()) };
        let mut space_id: i64 = 0;
        let ok = unsafe {
            num_ref.value(
                CFNumberType::SInt64Type,
                (&mut space_id as *mut i64).cast::<c_void>(),
            )
        };
        if ok && space_id >= 0 && (space_id as usize) == active {
            return true;
        }
    }
    false
}

pub fn menu_bar_window_ids(on_screen_only: bool, active_space_only: bool) -> Vec<CGWindowID> {
    let mut list = get_process_menu_bar_window_list();
    if on_screen_only {
        let on_screen: HashSet<CGWindowID> = get_on_screen_window_list().into_iter().collect();
        list.retain(|wid| on_screen.contains(wid));
    }
    if active_space_only {
        list.retain(|wid| is_window_on_active_space(*wid));
    }
    list
}

fn create_raw_window_id_array(window_ids: &[CGWindowID]) -> Option<CFRetained<CFArray>> {
    let mut raw_ptrs: Vec<*const c_void> = window_ids
        .iter()
        .map(|&wid| wid as usize as *const c_void)
        .collect();
    unsafe {
        CFArray::new(
            kCFAllocatorDefault,
            raw_ptrs.as_mut_ptr(),
            raw_ptrs.len() as isize,
            ptr::null(),
        )
    }
}

fn dict_get_i64(dict: &CFDictionary, key: &CFString) -> Option<i64> {
    let raw = unsafe { dict.value((key as *const CFString).cast::<c_void>()) };
    if raw.is_null() {
        return None;
    }
    let num = unsafe { &*(raw.cast::<CFNumber>()) };
    let mut out: i64 = 0;
    let ok = unsafe {
        num.value(
            CFNumberType::SInt64Type,
            (&mut out as *mut i64).cast::<c_void>(),
        )
    };
    ok.then_some(out)
}

fn dict_get_f64(dict: &CFDictionary, key: &CFString) -> Option<f64> {
    let raw = unsafe { dict.value((key as *const CFString).cast::<c_void>()) };
    if raw.is_null() {
        return None;
    }
    let num = unsafe { &*(raw.cast::<CFNumber>()) };
    let mut out: f64 = 0.0;
    let ok = unsafe {
        num.value(
            CFNumberType::Float64Type,
            (&mut out as *mut f64).cast::<c_void>(),
        )
    };
    ok.then_some(out)
}

fn dict_get_bool(dict: &CFDictionary, key: &CFString) -> bool {
    let raw = unsafe { dict.value((key as *const CFString).cast::<c_void>()) };
    if raw.is_null() {
        return false;
    }
    // CFBoolean / CFNumber both evaluate cleanly via CFBooleanGetValue or numeric fallback.
    unsafe extern "C" {
        fn CFBooleanGetTypeID() -> usize;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFBooleanGetValue(b: *const c_void) -> bool;
    }
    unsafe {
        if CFGetTypeID(raw) == CFBooleanGetTypeID() {
            return CFBooleanGetValue(raw);
        }
    }
    dict_get_i64(dict, key).map(|v| v != 0).unwrap_or(false)
}

fn dict_get_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
    let raw = unsafe { dict.value((key as *const CFString).cast::<c_void>()) };
    if raw.is_null() {
        return None;
    }
    let cf_str = unsafe { &*(raw.cast::<CFString>()) };
    Some(cf_str.to_string())
}

fn dict_get_rect(dict: &CFDictionary, key: &CFString) -> Option<CGRect> {
    let raw = unsafe { dict.value((key as *const CFString).cast::<c_void>()) };
    if raw.is_null() {
        return None;
    }
    let bounds_dict = unsafe { &*(raw.cast::<CFDictionary>()) };
    let mut rect = CGRect::ZERO;
    let ok = unsafe { CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect) };
    ok.then_some(rect)
}

pub fn describe_windows(window_ids: &[CGWindowID]) -> Vec<RawWindowInfo> {
    if window_ids.is_empty() {
        return Vec::new();
    }
    let Some(id_array) = create_raw_window_id_array(window_ids) else {
        return Vec::new();
    };
    let Some(desc_array) = (unsafe { CGWindowListCreateDescriptionFromArray(Some(&id_array)) })
    else {
        return Vec::new();
    };
    let count = desc_array.count();
    let mut result = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let raw_dict = unsafe { desc_array.value_at_index(idx) };
        if raw_dict.is_null() {
            continue;
        }
        let dict = unsafe { &*(raw_dict.cast::<CFDictionary>()) };
        let Some(wid) = dict_get_i64(dict, unsafe { kCGWindowNumber }) else {
            continue;
        };
        let Some(frame) = dict_get_rect(dict, unsafe { kCGWindowBounds }) else {
            continue;
        };
        let Some(layer) = dict_get_i64(dict, unsafe { kCGWindowLayer }) else {
            continue;
        };
        let Some(owner_pid) = dict_get_i64(dict, unsafe { kCGWindowOwnerPID }) else {
            continue;
        };
        let alpha = dict_get_f64(dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0);
        let title = dict_get_string(dict, unsafe { kCGWindowName });
        let owner_name = dict_get_string(dict, unsafe { kCGWindowOwnerName });
        let is_on_screen = dict_get_bool(dict, unsafe { kCGWindowIsOnscreen });

        result.push(RawWindowInfo {
            window_id: wid as CGWindowID,
            frame,
            title,
            layer: layer as i32,
            alpha,
            owner_pid: owner_pid as i32,
            owner_name,
            is_on_screen,
        });
    }
    result
}

#[allow(dead_code)]
pub fn describe_window(window_id: CGWindowID) -> Option<RawWindowInfo> {
    describe_windows(&[window_id]).into_iter().next()
}

#[allow(deprecated)]
pub fn capture_windows_image(
    window_ids: &[CGWindowID],
    screen_bounds: CGRect,
    option: CGWindowImageOption,
) -> Option<CFRetained<CGImage>> {
    if window_ids.is_empty() {
        return None;
    }
    let id_array = create_raw_window_id_array(window_ids)?;
    unsafe { CGWindowListCreateImageFromArray(screen_bounds, &id_array, option) }
}

pub fn has_screen_capture_permission() -> bool {
    if CGPreflightScreenCaptureAccess() {
        return true;
    }
    let my_pid = std::process::id() as i32;
    let status_level = status_window_level();
    let wids = menu_bar_window_ids(false, true);
    for info in describe_windows(&wids) {
        if info.owner_pid == my_pid || info.layer != status_level {
            continue;
        }
        if info.title.is_some() {
            return true;
        }
    }
    false
}

pub fn log_line(msg: &str) {
    eprintln!("[ice-rust] {msg}");
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home).join("Library/Logs/IceRust.log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[pid={}] {msg}", std::process::id());
        }
    }
}

/// Runs inside a short-lived helper subprocess (`--request-screen-perm`) so the long-lived
/// menu bar agent never loads ScreenCaptureKit/AVFoundation/CoreMedia/MPS (~70 MB) into RAM.
pub fn run_screen_capture_permission_helper() {
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    }
    const RTLD_LAZY: c_int = 0x1;
    const PATH: &CStr =
        c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit";
    let handle = unsafe { dlopen(PATH.as_ptr(), RTLD_LAZY) };
    if !handle.is_null() {
        if let Some(cls) = AnyClass::get(c"SCShareableContent") {
            let block = RcBlock::new(|_content: *mut AnyObject, _err: *mut AnyObject| {});
            let _: () = unsafe {
                msg_send![cls, getShareableContentWithCompletionHandler: &*block]
            };
        }
    }
    let _ = CGRequestScreenCaptureAccess();
    thread::sleep(Duration::from_millis(600));
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn();
}

/// Spawns a short-lived copy of ourselves to trigger the macOS Screen Recording TCC prompt
/// and open System Settings without loading heavy media frameworks into the main process.
pub fn request_screen_capture_permission() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).arg("--request-screen-perm").spawn();
    } else {
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
            .spawn();
    }
}

pub fn all_on_screen_windows() -> Vec<RawWindowInfo> {
    let wids = get_on_screen_window_list();
    describe_windows(&wids)
}

pub fn on_screen_window_ids() -> Vec<CGWindowID> {
    get_on_screen_window_list()
}

pub fn any_mouse_button_down() -> bool {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID, CGMouseButton};
    CGEventSource::button_state(
        CGEventSourceStateID::CombinedSessionState,
        CGMouseButton::Left,
    ) || CGEventSource::button_state(
        CGEventSourceStateID::CombinedSessionState,
        CGMouseButton::Right,
    )
}

#[allow(dead_code)]
pub fn on_screen_windows_for_pid(pid: i32) -> Vec<RawWindowInfo> {
    let wids = get_on_screen_window_list();
    describe_windows(&wids)
        .into_iter()
        .filter(|w| w.owner_pid == pid)
        .collect()
}

#[allow(dead_code)]
fn _assert_cftype_sync() {
    let _: Option<CFRetained<CFType>> = None;
}
