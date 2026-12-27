use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::{OnceLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFArray, CFRetained, CFString, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreateImage, CGBitmapContextGetData, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGMainDisplayID, CGWindowID, CGWindowImageOption,
    CGWindowListOption, kCGNullWindowID,
};
use objc2_foundation::{NSArray, NSString};

use crate::capture::CapturedItem;
use crate::cgs;
use crate::config::MacOS27Config;
use crate::menu_bar::{HorizontalSpan, MenuBarItem};

const MENU_BAR_AGENT_BUNDLE_ID: &str = "com.apple.MenuBarAgent";
const SELF_DEFAULT_BUNDLE_ID: &str = "dev.wstki.IceRust";
const CACHE_MAGIC: &[u8; 8] = b"ICER27_5";

const AX_ERROR_SUCCESS: i32 = 0;
const AX_VALUE_TYPE_CG_POINT: u32 = 1;
const AX_VALUE_TYPE_CG_SIZE: u32 = 2;

const AX_MSG_TIMEOUT_SECS: f32 = 0.12;
const AX_UNRESPONSIVE_BACKOFF_SECS: u64 = 10;

// ---------------------------------------------------------------------------
// OS version detection
// ---------------------------------------------------------------------------

#[link(name = "c")]
unsafe extern "C" {
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;
}

pub fn macos_major_version() -> u32 {
    static MAJOR: OnceLock<u32> = OnceLock::new();
    *MAJOR.get_or_init(|| {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        let name = c"kern.osproductversion";
        let rc = unsafe {
            sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast::<c_void>(),
                &mut len,
                ptr::null(),
                0,
            )
        };
        if rc == 0 && len > 0 {
            let end = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                if let Some(major) = s.trim().split('.').next().and_then(|p| p.parse::<u32>().ok()) {
                    return major;
                }
            }
        }
        0
    })
}

pub fn is_macos_27_or_later() -> bool {
    macos_major_version() >= 27
}

// ---------------------------------------------------------------------------
// CoreFoundation / ApplicationServices thin FFI helpers
// ---------------------------------------------------------------------------

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: &CFString,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, timeout_in_seconds: f32) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: &CFString) -> i32;
    fn AXValueGetValue(value: *const c_void, the_type: u32, value_ptr: *mut c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: Option<&CGColorSpace>,
        bitmap_info: u32,
    ) -> *mut CGContext;
    fn CGDisplayCreateImageForRect(display: u32, rect: CGRect) -> *mut CGImage;
}

struct CfRef(*const c_void);

impl CfRef {
    fn new_owned(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }

    fn as_ptr(&self) -> *const c_void {
        self.0
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn ax_copy_attr(el: *const c_void, attr_name: &str) -> Result<CfRef, i32> {
    let key = CFString::from_str(attr_name);
    let mut out: *const c_void = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, &key, &mut out) };
    if err != AX_ERROR_SUCCESS {
        if !out.is_null() {
            unsafe { CFRelease(out) };
        }
        return Err(err);
    }
    CfRef::new_owned(out).ok_or(-25212)
}

fn ax_get_string(el: *const c_void, attr_name: &str) -> Option<String> {
    let val = ax_copy_attr(el, attr_name).ok()?;
    let tid = unsafe { CFGetTypeID(val.as_ptr()) };
    if tid != unsafe { CFStringGetTypeID() } {
        return None;
    }
    let cf_str = unsafe { &*(val.as_ptr().cast::<CFString>()) };
    let s = cf_str.to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn ax_get_point(el: *const c_void, attr_name: &str) -> Option<CGPoint> {
    let val = ax_copy_attr(el, attr_name).ok()?;
    let mut pt = CGPoint::ZERO;
    let ok = unsafe {
        AXValueGetValue(
            val.as_ptr(),
            AX_VALUE_TYPE_CG_POINT,
            (&mut pt as *mut CGPoint).cast::<c_void>(),
        )
    };
    ok.then_some(pt)
}

fn ax_get_size(el: *const c_void, attr_name: &str) -> Option<CGSize> {
    let val = ax_copy_attr(el, attr_name).ok()?;
    let mut sz = CGSize::ZERO;
    let ok = unsafe {
        AXValueGetValue(
            val.as_ptr(),
            AX_VALUE_TYPE_CG_SIZE,
            (&mut sz as *mut CGSize).cast::<c_void>(),
        )
    };
    ok.then_some(sz)
}

fn ax_get_children(el: *const c_void) -> Result<Vec<CfRef>, i32> {
    let val = ax_copy_attr(el, "AXChildren")?;
    let tid = unsafe { CFGetTypeID(val.as_ptr()) };
    if tid != unsafe { CFArrayGetTypeID() } {
        return Ok(Vec::new());
    }
    let arr = unsafe { &*(val.as_ptr().cast::<CFArray>()) };
    let count = arr.count();
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let raw = unsafe { arr.value_at_index(idx) };
        if !raw.is_null() {
            unsafe { CFRetain(raw) };
            out.push(CfRef(raw));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// MenuBarClientCore dynamic wrapper (MBAssessmentModeConfiguration / Assertion)
// ---------------------------------------------------------------------------

fn ensure_menu_bar_client_core_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        unsafe extern "C" {
            fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        }
        const RTLD_LAZY: c_int = 0x1;
        const PATH: &CStr =
            c"/System/Library/PrivateFrameworks/MenuBarClientCore.framework/MenuBarClientCore";
        let handle = unsafe { dlopen(PATH.as_ptr(), RTLD_LAZY) };
        if handle.is_null() {
            cgs::log_line("macos27: dlopen MenuBarClientCore failed");
            return false;
        }
        AnyClass::get(c"MBAssessmentModeConfiguration").is_some()
            && AnyClass::get(c"MBAssessmentModeAssertion").is_some()
    })
}

fn make_ns_number_array(values: &[i64]) -> Retained<NSArray> {
    if values.is_empty() {
        return NSArray::new();
    }
    let Some(num_cls) = AnyClass::get(c"NSNumber") else {
        return NSArray::new();
    };
    let mut objs: Vec<Retained<AnyObject>> = Vec::with_capacity(values.len());
    for &v in values {
        let num: *mut AnyObject = unsafe { msg_send![num_cls, numberWithInteger: v as isize] };
        if let Some(retained) = unsafe { Retained::retain(num) } {
            objs.push(retained);
        }
    }
    let mut ptrs: Vec<NonNull<AnyObject>> = objs
        .iter()
        .map(|r| unsafe { NonNull::new_unchecked(Retained::as_ptr(r) as *mut AnyObject) })
        .collect();
    let Some(arr_ptr) = NonNull::new(ptrs.as_mut_ptr()) else {
        return NSArray::new();
    };
    unsafe { NSArray::arrayWithObjects_count(arr_ptr, ptrs.len()) }
}

fn make_ns_string_array(values: &[String]) -> Retained<NSArray> {
    if values.is_empty() {
        return NSArray::new();
    }
    let strs: Vec<Retained<NSString>> = values.iter().map(|s| NSString::from_str(s)).collect();
    let mut ptrs: Vec<NonNull<AnyObject>> = strs
        .iter()
        .map(|s| unsafe { NonNull::new_unchecked(Retained::as_ptr(s) as *mut AnyObject) })
        .collect();
    let Some(arr_ptr) = NonNull::new(ptrs.as_mut_ptr()) else {
        return NSArray::new();
    };
    unsafe { NSArray::arrayWithObjects_count(arr_ptr, ptrs.len()) }
}

/// Manages a live `MBAssessmentModeAssertion` held against `MenuBarAgent`.
/// Dropping this struct (or quitting the process) always invalidates the assertion and restores
/// the full menu bar immediately.
pub struct AssessmentAssertion {
    active: Option<Retained<AnyObject>>,
    /// Replaced assertions kept alive briefly (~120 ms) while the new assertion finishes taking
    /// effect so transitions never flicker and never need a nested `CFRunLoopRunInMode` pump.
    retiring: Vec<Retained<AnyObject>>,
    last_key: Option<(Vec<i64>, Vec<String>)>,
}

impl Default for AssessmentAssertion {
    fn default() -> Self {
        Self::new()
    }
}

impl AssessmentAssertion {
    pub fn new() -> Self {
        Self {
            active: None,
            retiring: Vec::new(),
            last_key: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Invalidates and drops superseded assertions after the overlap window.
    pub fn retire_pending(&mut self) {
        for old in self.retiring.drain(..) {
            let _: () = unsafe { msg_send![&*old, invalidate] };
        }
    }

    /// Drops dead assertion tokens (e.g. after `MenuBarAgent` restarted) without invalidating.
    pub fn reset_after_agent_restart(&mut self) {
        self.active = None;
        self.retiring.clear();
        self.last_key = None;
    }

    /// Releases the active assertion (and any retiring ones) so all menu bar items reappear immediately.
    pub fn clear(&mut self) {
        self.retire_pending();
        if let Some(old) = self.active.take() {
            let _: () = unsafe { msg_send![&*old, invalidate] };
            cgs::log_line("macos27: assertion invalidated");
        }
        self.last_key = None;
    }

    /// Applies an allowlist assertion non-blockingly (no nested run loop).
    /// Returns `Ok(true)` if an old assertion was queued for delayed invalidation (`retire_pending`).
    pub fn apply(
        &mut self,
        allowed_system_items: &[i64],
        allowed_bundles: &[String],
    ) -> Result<bool, String> {
        if !ensure_menu_bar_client_core_loaded() {
            return Err("MenuBarClientCore unavailable".to_string());
        }

        let mut norm_sys: Vec<i64> = allowed_system_items
            .iter()
            .copied()
            .filter(|&v| (0..=8).contains(&v))
            .collect();
        norm_sys.sort_unstable();
        norm_sys.dedup();

        let mut norm_bids: Vec<String> = allowed_bundles
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        norm_bids.sort();
        norm_bids.dedup();

        let key = (norm_sys.clone(), norm_bids.clone());
        if self.active.is_some() && self.last_key.as_ref() == Some(&key) {
            return Ok(false);
        }

        let cfg_cls = AnyClass::get(c"MBAssessmentModeConfiguration")
            .ok_or_else(|| "missing MBAssessmentModeConfiguration".to_string())?;
        let asr_cls = AnyClass::get(c"MBAssessmentModeAssertion")
            .ok_or_else(|| "missing MBAssessmentModeAssertion".to_string())?;

        let sys_arr = make_ns_number_array(&norm_sys);
        let bid_arr = make_ns_string_array(&norm_bids);

        let cfg_alloc: *mut AnyObject = unsafe { msg_send![cfg_cls, alloc] };
        let cfg_raw: *mut AnyObject = unsafe {
            msg_send![
                cfg_alloc,
                initWithAllowedSystemItems: &*sys_arr,
                allowedBundleIdentifiers: &*bid_arr
            ]
        };
        let cfg = unsafe { Retained::from_raw(cfg_raw) }
            .ok_or_else(|| "failed to init MBAssessmentModeConfiguration".to_string())?;

        let asr_alloc: *mut AnyObject = unsafe { msg_send![asr_cls, alloc] };
        let asr_raw: *mut AnyObject = unsafe { msg_send![asr_alloc, init] };
        let new_asr = unsafe { Retained::from_raw(asr_raw) }
            .ok_or_else(|| "failed to init MBAssessmentModeAssertion".to_string())?;

        let block = RcBlock::new(move |err: *mut AnyObject| {
            if !err.is_null() {
                let desc: *mut NSString = unsafe { msg_send![err, localizedDescription] };
                let msg = if desc.is_null() {
                    "unknown assessment error".to_string()
                } else {
                    unsafe { (*desc).to_string() }
                };
                cgs::log_line(&format!("macos27: assertion async error: {msg}"));
            }
        });

        let _: () = unsafe {
            msg_send![
                &*new_asr,
                activateWithConfiguration: &*cfg,
                completionHandler: &*block
            ]
        };

        let mut queued_old = false;
        if let Some(old) = self.active.replace(new_asr) {
            self.retiring.push(old);
            queued_old = true;
        }
        self.last_key = Some(key);
        cgs::log_line(&format!(
            "macos27: assertion submitted (sys={} bids={} queued_old={queued_old})",
            norm_sys.len(),
            norm_bids.len(),
        ));
        Ok(queued_old)
    }

    /// Applies an allowlist assertion and IMMEDIATELY invalidates any previous `active` /
    /// `retiring` assertions. Required for isolated batch captures because macOS 27 combines
    /// live assertions as a union of allowlists.
    pub fn apply_immediate(
        &mut self,
        allowed_system_items: &[i64],
        allowed_bundles: &[String],
    ) -> Result<(), String> {
        if !ensure_menu_bar_client_core_loaded() {
            return Err("MenuBarClientCore unavailable".to_string());
        }

        let mut norm_sys: Vec<i64> = allowed_system_items
            .iter()
            .copied()
            .filter(|&v| (0..=8).contains(&v))
            .collect();
        norm_sys.sort_unstable();
        norm_sys.dedup();

        let mut norm_bids: Vec<String> = allowed_bundles
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        norm_bids.sort();
        norm_bids.dedup();

        let key = (norm_sys.clone(), norm_bids.clone());
        let cfg_cls = AnyClass::get(c"MBAssessmentModeConfiguration")
            .ok_or_else(|| "missing MBAssessmentModeConfiguration".to_string())?;
        let asr_cls = AnyClass::get(c"MBAssessmentModeAssertion")
            .ok_or_else(|| "missing MBAssessmentModeAssertion".to_string())?;

        let sys_arr = make_ns_number_array(&norm_sys);
        let bid_arr = make_ns_string_array(&norm_bids);

        let cfg_alloc: *mut AnyObject = unsafe { msg_send![cfg_cls, alloc] };
        let cfg_raw: *mut AnyObject = unsafe {
            msg_send![
                cfg_alloc,
                initWithAllowedSystemItems: &*sys_arr,
                allowedBundleIdentifiers: &*bid_arr
            ]
        };
        let cfg = unsafe { Retained::from_raw(cfg_raw) }
            .ok_or_else(|| "failed to init MBAssessmentModeConfiguration".to_string())?;

        let asr_alloc: *mut AnyObject = unsafe { msg_send![asr_cls, alloc] };
        let asr_raw: *mut AnyObject = unsafe { msg_send![asr_alloc, init] };
        let new_asr = unsafe { Retained::from_raw(asr_raw) }
            .ok_or_else(|| "failed to init MBAssessmentModeAssertion".to_string())?;

        let block = RcBlock::new(move |err: *mut AnyObject| {
            if !err.is_null() {
                let desc: *mut NSString = unsafe { msg_send![err, localizedDescription] };
                let msg = if desc.is_null() {
                    "unknown assessment error".to_string()
                } else {
                    unsafe { (*desc).to_string() }
                };
                cgs::log_line(&format!("macos27: batch assertion async error: {msg}"));
            }
        });

        let _: () = unsafe {
            msg_send![
                &*new_asr,
                activateWithConfiguration: &*cfg,
                completionHandler: &*block
            ]
        };

        self.retire_pending();
        if let Some(old) = self.active.replace(new_asr) {
            let _: () = unsafe { msg_send![&*old, invalidate] };
        }
        self.last_key = Some(key);
        cgs::log_line(&format!(
            "macos27: batch assertion immediate (sys={} bids={})",
            norm_sys.len(),
            norm_bids.len(),
        ));
        Ok(())
    }
}

impl Drop for AssessmentAssertion {
    fn drop(&mut self) {
        self.clear();
    }
}

// ---------------------------------------------------------------------------
// MenuBarAgent PID & AXExtrasMenuBar discovery
// ---------------------------------------------------------------------------

pub fn menu_bar_agent_pid() -> i32 {
    let apps = NSWorkspace::sharedWorkspace().runningApplications();
    for app in apps {
        if app
            .bundleIdentifier()
            .is_some_and(|b| b.to_string() == MENU_BAR_AGENT_BUNDLE_ID)
        {
            return app.processIdentifier();
        }
    }
    0
}

/// Reads `MenuBarAgent`'s current `AXExtrasMenuBar` item frames and reports whether the native
/// overflow indicator (`menu-bar-overflow-indicator`) is currently shown.
pub fn menu_bar_agent_rects() -> (Vec<CGRect>, bool) {
    let pid = menu_bar_agent_pid();
    if pid <= 0 {
        return (Vec::new(), false);
    }
    let Some(app_el) = CfRef::new_owned(unsafe { AXUIElementCreateApplication(pid) }) else {
        return (Vec::new(), false);
    };
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), AX_MSG_TIMEOUT_SECS) };
    let Ok(bar) = ax_copy_attr(app_el.as_ptr(), "AXExtrasMenuBar") else {
        return (Vec::new(), false);
    };
    let Ok(children) = ax_get_children(bar.as_ptr()) else {
        return (Vec::new(), false);
    };
    let mut rects = Vec::with_capacity(children.len());
    let mut has_overflow = false;
    for child in children {
        if ax_get_string(child.as_ptr(), "AXIdentifier").as_deref()
            == Some("menu-bar-overflow-indicator")
        {
            has_overflow = true;
        }
        let (Some(pt), Some(sz)) = (
            ax_get_point(child.as_ptr(), "AXPosition"),
            ax_get_size(child.as_ptr(), "AXSize"),
        ) else {
            continue;
        };
        if sz.width > 0.0 && sz.height > 0.0 {
            rects.push(CGRect::new(pt, sz));
        }
    }
    (rects, has_overflow)
}

/// Waits until `items`' live `AXExtrasMenuBar` frames settle (two consecutive polls matching
/// within 0.5pt on `(x, width)` with valid on-bar `y <= 60.0`), followed by a short 150ms
/// animation settle so CoreAnimation finishes sliding before screenshots or clicks.
pub fn wait_for_live_frames_settled(
    items: &[MenuBarItem],
    min_wait_ms: u64,
    max_wait_ms: u64,
) -> Vec<(MenuBarItem, CGRect)> {
    if items.is_empty() {
        return Vec::new();
    }
    if min_wait_ms > 0 {
        std::thread::sleep(Duration::from_millis(min_wait_ms));
    }
    let start = Instant::now();
    let max_dur = Duration::from_millis(max_wait_ms.max(min_wait_ms));
    let mut prev: Vec<Option<CGRect>> = vec![None; items.len()];
    let mut stable_streak = 0u32;
    let mut latest: Vec<Option<CGRect>> = vec![None; items.len()];

    loop {
        let mut any_valid = false;
        let mut all_stable = true;

        for (idx, item) in items.iter().enumerate() {
            let cur = live_ax_frame_for_item(item)
                .filter(|f| f.origin.x >= 0.0 && f.origin.y >= 0.0 && f.origin.y <= 60.0 && f.size.width > 0.0);
            if cur.is_some() {
                any_valid = true;
            }
            match (prev[idx], cur) {
                (Some(p), Some(c)) => {
                    if (p.origin.x - c.origin.x).abs() > 0.5
                        || (p.size.width - c.size.width).abs() > 0.5
                    {
                        all_stable = false;
                    }
                }
                (None, None) => {}
                _ => {
                    all_stable = false;
                }
            }
            latest[idx] = cur;
        }

        let own_span = own_main_item_span();
        let (mba_rects, _) = menu_bar_agent_rects();
        let mut all_non_overlapping = true;
        for i in 0..latest.len() {
            let Some(a) = latest[i] else {
                continue;
            };
            let a_min = a.origin.x;
            let a_max = a.origin.x + a.size.width;
            for j in (i + 1)..latest.len() {
                if let Some(b) = latest[j] {
                    if span_overlap(a_min, a_max, b.origin.x, b.origin.x + b.size.width) > 4.0 {
                        all_non_overlapping = false;
                        break;
                    }
                }
            }
            if !all_non_overlapping {
                break;
            }
            if let Some(own) = own_span {
                if span_overlap(a_min, a_max, own.min_x, own.min_x + own.width) > 4.0 {
                    all_non_overlapping = false;
                    break;
                }
            }
            if mba_rects
                .iter()
                .any(|r| span_overlap(a_min, a_max, r.origin.x, r.origin.x + r.size.width) > 4.0)
            {
                all_non_overlapping = false;
                break;
            }
        }

        prev = latest.clone();
        if any_valid && all_stable && all_non_overlapping {
            stable_streak += 1;
            if stable_streak >= 2 {
                break;
            }
        } else {
            stable_streak = 0;
        }

        if start.elapsed() >= max_dur {
            break;
        }
        std::thread::sleep(Duration::from_millis(45));
    }

    // Extra settle time for CoreAnimation sliding after AX reports final coordinates.
    std::thread::sleep(Duration::from_millis(150));

    let mut settled = Vec::with_capacity(items.len());
    for item in items {
        if let Some(frame) = live_ax_frame_for_item(item)
            .filter(|f| f.origin.x >= 0.0 && f.origin.y >= 0.0 && f.origin.y <= 60.0 && f.size.width > 0.0)
        {
            let mut fresh = item.clone();
            fresh.frame = frame;
            settled.push((fresh, frame));
        }
    }
    settled
}

fn synthetic_window_id(pid: i32, bundle_id: Option<&str>, index: usize) -> CGWindowID {
    // Deterministic non-zero 32-bit ID (MSB set so it never collides with real low window IDs).
    let mut hash: u64 = 0xcbf29ce484222325;
    let key = format!("{}:{}:{}", pid, bundle_id.unwrap_or("nil"), index);
    for b in key.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    ((hash as u32) & 0x7fff_ffff) | 0x8000_0000
}

fn icon_cache_key(item: &MenuBarItem) -> String {
    let idx = item.ax_item_index.unwrap_or(0);
    if let Some(ref bid) = item.bundle_id {
        format!("{bid}#{idx}")
    } else {
        format!("nobid:{}#{idx}", item.display_name)
    }
}

/// Returns the live AX horizontal span of our own main status icon (`filter` / IceRustMain).
pub fn own_main_item_span() -> Option<HorizontalSpan> {
    let own_pid = std::process::id() as i32;
    let app_el = CfRef::new_owned(unsafe { AXUIElementCreateApplication(own_pid) })?;
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), AX_MSG_TIMEOUT_SECS) };
    let bar = ax_copy_attr(app_el.as_ptr(), "AXExtrasMenuBar").ok()?;
    let children = ax_get_children(bar.as_ptr()).ok()?;
    let mut best: Option<HorizontalSpan> = None;
    for child in children {
        let Some(pt) = ax_get_point(child.as_ptr(), "AXPosition") else {
            continue;
        };
        let Some(sz) = ax_get_size(child.as_ptr(), "AXSize") else {
            continue;
        };
        if sz.width > 0.0 && sz.width < 200.0 && pt.y < 100.0 {
            best = Some(HorizontalSpan {
                min_x: pt.x,
                width: sz.width,
            });
            break;
        }
    }
    best
}

pub fn live_ax_frame_for_item(item: &MenuBarItem) -> Option<CGRect> {
    let target_idx = item.ax_item_index.unwrap_or(0);
    let app_el = CfRef::new_owned(unsafe { AXUIElementCreateApplication(item.owner_pid) })?;
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), AX_MSG_TIMEOUT_SECS) };
    let bar = ax_copy_attr(app_el.as_ptr(), "AXExtrasMenuBar").ok()?;
    let children = ax_get_children(bar.as_ptr()).ok()?;
    let child = children.get(target_idx).or_else(|| children.first())?;
    let pt = ax_get_point(child.as_ptr(), "AXPosition")?;
    let sz = ax_get_size(child.as_ptr(), "AXSize")?;
    (sz.width > 0.0 && sz.height > 0.0).then_some(CGRect::new(pt, sz))
}

/// Triggers the native `AXPress` action on a status item (avoids cursor warp for left clicks).
pub fn press_ax_item(item: &MenuBarItem) -> Result<(), String> {
    let target_idx = item.ax_item_index.unwrap_or(0);
    let app_el = CfRef::new_owned(unsafe { AXUIElementCreateApplication(item.owner_pid) })
        .ok_or_else(|| "failed to create AXUIElement".to_string())?;
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.25) };
    let bar = ax_copy_attr(app_el.as_ptr(), "AXExtrasMenuBar")
        .map_err(|e| format!("AXExtrasMenuBar err={e}"))?;
    let children = ax_get_children(bar.as_ptr())
        .map_err(|e| format!("AXChildren err={e}"))?;
    let child = children
        .get(target_idx)
        .or_else(|| children.first())
        .ok_or_else(|| "no AX menu bar child".to_string())?;
    let action = CFString::from_str("AXPress");
    let err = unsafe { AXUIElementPerformAction(child.as_ptr(), &action) };
    if err == AX_ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("AXPress err={err}"))
    }
}

// ---------------------------------------------------------------------------
// Desktop-space item cache + lightweight CPU icon snapshot (`icons27.bin`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CachedRgba27 {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    point_size: CGSize,
}

fn disk_cache_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/dev.wstki.IceRust/icons27.bin"))
}

fn load_disk_cache() -> HashMap<String, CachedRgba27> {
    let mut map = HashMap::new();
    let Some(path) = disk_cache_path() else {
        return map;
    };
    let Ok(bytes) = fs::read(path) else {
        return map;
    };
    if bytes.len() < 12 || &bytes[0..8] != CACHE_MAGIC {
        return map;
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap_or([0; 4])) as usize;
    let mut off = 12usize;
    for _ in 0..count.min(96) {
        if off + 28 > bytes.len() {
            break;
        }
        let key_len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        let w = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
        let h = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()) as usize;
        let pt_w = f64::from_le_bytes(bytes[off + 12..off + 20].try_into().unwrap());
        let pt_h = f64::from_le_bytes(bytes[off + 20..off + 28].try_into().unwrap());
        off += 28;
        let px_len = w.saturating_mul(h).saturating_mul(4);
        if key_len == 0
            || key_len > 256
            || w == 0
            || h == 0
            || px_len > 2_000_000
            || off + key_len + px_len > bytes.len()
        {
            break;
        }
        let Ok(key) = std::str::from_utf8(&bytes[off..off + key_len]) else {
            break;
        };
        off += key_len;
        let pixels = bytes[off..off + px_len].to_vec();
        off += px_len;
        map.insert(
            key.to_string(),
            CachedRgba27 {
                width: w,
                height: h,
                pixels,
                point_size: CGSize::new(pt_w, pt_h),
            },
        );
    }
    map
}

fn save_disk_cache(map: &HashMap<String, CachedRgba27>) {
    let Some(path) = disk_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut out = Vec::with_capacity(12 + map.len() * 16_000);
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&(map.len() as u32).to_le_bytes());
    for (key, entry) in map {
        let kb = key.as_bytes();
        if kb.is_empty() || kb.len() > 256 {
            continue;
        }
        out.extend_from_slice(&(kb.len() as u32).to_le_bytes());
        out.extend_from_slice(&(entry.width as u32).to_le_bytes());
        out.extend_from_slice(&(entry.height as u32).to_le_bytes());
        out.extend_from_slice(&entry.point_size.width.to_le_bytes());
        out.extend_from_slice(&entry.point_size.height.to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&entry.pixels);
    }
    let _ = fs::write(path, out);
}

pub struct StatusBarCache {
    /// Persistent map of discovered items across concealed/fullscreen scans, keyed by `icon_cache_key`.
    known_items: HashMap<String, MenuBarItem>,
    backoff_pids: HashMap<i32, Instant>,
    icons: HashMap<String, CachedRgba27>,
}

impl Default for StatusBarCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StatusBarCache {
    pub fn new() -> Self {
        Self {
            known_items: HashMap::new(),
            backoff_pids: HashMap::new(),
            icons: load_disk_cache(),
        }
    }

    pub fn has_cached_icon(&self, item: &MenuBarItem) -> bool {
        self.icons.contains_key(&icon_cache_key(item))
    }

    pub fn missing_icon_count(&self, items: &[MenuBarItem]) -> usize {
        items.iter().filter(|i| !self.has_cached_icon(i)).count()
    }

    /// Scans running apps' `AXExtrasMenuBar` items (excluding `MenuBarAgent` and ourselves) and
    /// merges results into `known_items`. When `assertion_active` is true (or on a fullscreen Space
    /// where macOS 27 hides concealed/slid-away items from AX), previously discovered still-running
    /// apps are preserved so hidden items NEVER disappear from the Ice Bar or Settings.
    pub fn scan_items(&mut self, assertion_active: bool) -> Vec<MenuBarItem> {
        let own_pid = std::process::id() as i32;
        let is_fs = cgs::is_active_space_fullscreen();
        let now = Instant::now();
        let apps = NSWorkspace::sharedWorkspace().runningApplications();
        let mut live_pids = HashSet::new();
        let mut pid_by_bundle: HashMap<String, (i32, Option<String>)> = HashMap::new();
        let mut timed_out_pids = HashSet::new();
        let mut found: Vec<MenuBarItem> = Vec::new();
        let mut responded_pids = HashSet::new();

        for app in apps {
            let pid = app.processIdentifier();
            if pid <= 0 || pid == own_pid {
                continue;
            }
            let bundle_id = app.bundleIdentifier().map(|s| s.to_string());
            if bundle_id.as_deref() == Some(MENU_BAR_AGENT_BUNDLE_ID) {
                continue;
            }
            let localized = app.localizedName().map(|s| s.to_string());
            live_pids.insert(pid);
            if let Some(ref bid) = bundle_id {
                pid_by_bundle.insert(bid.clone(), (pid, localized.clone()));
            }

            let had_items_before = self.known_items.values().any(|prev| {
                prev.owner_pid == pid
                    || (bundle_id.is_some() && prev.bundle_id == bundle_id)
            });
            if !had_items_before {
                if let Some(&until) = self.backoff_pids.get(&pid) {
                    if now < until {
                        timed_out_pids.insert(pid);
                        continue;
                    }
                }
            }

            let Some(app_el) = CfRef::new_owned(unsafe { AXUIElementCreateApplication(pid) })
            else {
                continue;
            };
            unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), AX_MSG_TIMEOUT_SECS) };

            let bar = match ax_copy_attr(app_el.as_ptr(), "AXExtrasMenuBar") {
                Ok(b) => b,
                Err(-25204) | Err(-25205) => {
                    timed_out_pids.insert(pid);
                    self.backoff_pids
                        .insert(pid, now + Duration::from_secs(AX_UNRESPONSIVE_BACKOFF_SECS));
                    continue;
                }
                Err(_) => continue,
            };
            let children = match ax_get_children(bar.as_ptr()) {
                Ok(c) => c,
                Err(-25204) | Err(-25205) => {
                    timed_out_pids.insert(pid);
                    self.backoff_pids
                        .insert(pid, now + Duration::from_secs(AX_UNRESPONSIVE_BACKOFF_SECS));
                    continue;
                }
                Err(_) => continue,
            };
            self.backoff_pids.remove(&pid);
            responded_pids.insert(pid);

            let base_name = localized
                .clone()
                .or_else(|| bundle_id.clone())
                .unwrap_or_else(|| format!("PID {pid}"));

            for (idx, child) in children.into_iter().enumerate() {
                let Some(pt) = ax_get_point(child.as_ptr(), "AXPosition") else {
                    continue;
                };
                let Some(sz) = ax_get_size(child.as_ptr(), "AXSize") else {
                    continue;
                };
                if sz.width <= 0.0 || sz.height <= 0.0 || sz.width >= 500.0 || pt.y > 120.0 {
                    continue;
                }
                let title = ax_get_string(child.as_ptr(), "AXTitle");
                let desc = ax_get_string(child.as_ptr(), "AXDescription");
                let display_name = desc
                    .clone()
                    .or_else(|| title.clone())
                    .map(|label| {
                        if label.eq_ignore_ascii_case(&base_name) {
                            base_name.clone()
                        } else {
                            format!("{base_name} · {label}")
                        }
                    })
                    .unwrap_or_else(|| base_name.clone());

                let ax_no_bundle_id = bundle_id.is_none();
                found.push(MenuBarItem {
                    window_id: synthetic_window_id(pid, bundle_id.as_deref(), idx),
                    frame: CGRect::new(pt, sz),
                    title: title.or(desc),
                    owner_pid: pid,
                    owner_name: localized.clone(),
                    bundle_id: bundle_id.clone(),
                    display_name,
                    is_on_screen: pt.x >= 0.0 && pt.y >= 0.0 && pt.y < 100.0,
                    ax_item_index: Some(idx),
                    ax_no_bundle_id,
                });
            }
        }

        self.backoff_pids.retain(|pid, _| live_pids.contains(pid));

        // Build set of keys returned by this live scan.
        let found_keys: HashSet<String> = found.iter().map(icon_cache_key).collect();

        // Update known_items with live observations.
        for item in &found {
            self.known_items.insert(icon_cache_key(item), item.clone());
        }

        // Prune terminated processes (refreshing PIDs for restarted apps with the same bundle ID).
        self.known_items.retain(|_, item| {
            if let Some(ref bid) = item.bundle_id {
                if let Some(&(new_pid, ref new_name)) = pid_by_bundle.get(bid) {
                    let _ = (new_pid, new_name);
                    return true;
                }
                return false;
            }
            live_pids.contains(&item.owner_pid)
        });
        for item in self.known_items.values_mut() {
            if let Some(ref bid) = item.bundle_id {
                if let Some(&(new_pid, ref new_name)) = pid_by_bundle.get(bid) {
                    if item.owner_pid != new_pid {
                        item.owner_pid = new_pid;
                        item.owner_name = new_name.clone();
                        item.window_id = synthetic_window_id(
                            new_pid,
                            Some(bid.as_str()),
                            item.ax_item_index.unwrap_or(0),
                        );
                    }
                }
            }
        }

        // Only remove a still-running item from known_items if we performed a clean, un-concealed
        // desktop scan and that specific app answered AX with no item (and didn't time out).
        if !assertion_active && !is_fs && !found.is_empty() {
            self.known_items.retain(|k, item| {
                found_keys.contains(k)
                    || timed_out_pids.contains(&item.owner_pid)
                    || !responded_pids.contains(&item.owner_pid)
            });
        }

        let mut merged: Vec<MenuBarItem> = self.known_items.values().cloned().collect();
        merged.sort_by(|a, b| {
            a.frame
                .origin
                .x
                .total_cmp(&b.frame.origin.x)
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
        merged
    }

    /// Ensures every running app listed in `cfg.hidden_bundles` has at least a metadata placeholder
    /// in the returned list (handles cold starts while on a fullscreen Space or before first un-concealed scan).
    pub fn with_running_hidden_placeholders(
        &self,
        mut items: Vec<MenuBarItem>,
        cfg: &MacOS27Config,
    ) -> Vec<MenuBarItem> {
        let present_bids: HashSet<String> = items
            .iter()
            .filter_map(|i| i.bundle_id.clone())
            .collect();
        let apps = NSWorkspace::sharedWorkspace().runningApplications();
        for bid in &cfg.hidden_bundles {
            if present_bids.contains(bid) {
                continue;
            }
            if let Some(app) = apps
                .iter()
                .find(|a| a.bundleIdentifier().is_some_and(|b| b.to_string() == *bid))
            {
                let pid = app.processIdentifier();
                let name = app
                    .localizedName()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| bid.clone());
                items.push(MenuBarItem {
                    window_id: synthetic_window_id(pid, Some(bid.as_str()), 0),
                    frame: CGRect::new(CGPoint::new(0.0, 4.5), CGSize::new(28.0, 24.0)),
                    title: Some(name.clone()),
                    owner_pid: pid,
                    owner_name: Some(name.clone()),
                    bundle_id: Some(bid.clone()),
                    display_name: name,
                    is_on_screen: false,
                    ax_item_index: Some(0),
                    ax_no_bundle_id: false,
                });
            }
        }
        items
    }

    /// Captures a single frame of the top menu bar strip, validates live AX coordinates before and
    /// after capture, guards against fullscreen/space switches and backdrop mismatch, rejects items
    /// overlapping neighbors/obstacles (notch, MenuBarAgent, IceRust) or under mouse hover, strips
    /// wallpaper via analytical un-blending, validates against solid/corrupt crops, trims excess
    /// horizontal padding, and updates `icons27.bin`.
    pub fn capture_and_cache_from_bar(
        &mut self,
        items: &[MenuBarItem],
        scale: f64,
        menu_bar_h: f64,
        only_missing: bool,
        bare_ref: Option<&BareBarStrip>,
    ) -> usize {
        self.capture_and_cache_from_bar_tracking(items, scale, menu_bar_h, only_missing, bare_ref)
            .len()
    }

    /// Same as [`Self::capture_and_cache_from_bar`] but returns the `icon_cache_key` values that
    /// were successfully updated so batch callers can run a single-item retry pass for missed apps.
    pub fn capture_and_cache_from_bar_tracking(
        &mut self,
        items: &[MenuBarItem],
        scale: f64,
        menu_bar_h: f64,
        only_missing: bool,
        bare_ref: Option<&BareBarStrip>,
    ) -> Vec<String> {
        if items.is_empty() {
            return Vec::new();
        }
        let display = cgs::main_display_bounds();
        let bar_h = menu_bar_h.clamp(24.0, 48.0);
        let bar_rect = CGRect::new(
            CGPoint::new(display.origin.x, display.origin.y),
            CGSize::new(display.size.width, bar_h),
        );

        // Read fresh live AX frames for every candidate item (never rely on stale known_items coords).
        let mut before_frames: Vec<(MenuBarItem, CGRect)> = Vec::with_capacity(items.len());
        for item in items {
            let key = icon_cache_key(item);
            if only_missing && self.icons.contains_key(&key) {
                continue;
            }
            let Some(f) = live_ax_frame_for_item(item) else {
                continue;
            };
            if f.origin.x < display.origin.x - 1.0
                || f.origin.x + f.size.width > display.origin.x + display.size.width + 2.0
                || f.origin.y < 0.0
                || f.origin.y > bar_h
                || f.size.width <= 0.0
                || f.size.height <= 0.0
            {
                continue;
            }
            let mut fresh = item.clone();
            fresh.frame = f;
            before_frames.push((fresh, f));
        }
        if before_frames.is_empty() {
            return Vec::new();
        }

        // Build obstacle horizontal spans: IceRust's own icon, MenuBarAgent items, and center notch.
        let mut obstacles: Vec<(f64, f64)> = Vec::new();
        if let Some(own) = own_main_item_span() {
            obstacles.push((own.min_x, own.min_x + own.width));
        }
        let (mba_rects, has_overflow) = menu_bar_agent_rects();
        for r in mba_rects {
            obstacles.push((r.origin.x, r.origin.x + r.size.width));
        }
        if bar_h >= 30.0 {
            let mid_x = display.origin.x + display.size.width * 0.5;
            obstacles.push((mid_x - 105.0, mid_x + 105.0));
        }

        let Some((strip, native_alpha)) = capture_bar_strip_ex(bar_rect) else {
            cgs::log_line("macos27: bar strip capture returned None");
            return Vec::new();
        };

        let strip_w = CGImage::width(Some(&strip)) as f64;
        let strip_h = CGImage::height(Some(&strip)) as f64;
        let eff_scale = if display.size.width > 0.0 {
            (strip_w / display.size.width).max(1.0)
        } else {
            scale.max(1.0)
        };

        let strip_buf = rasterize_strip_rgba8(&strip);
        if !native_alpha {
            if let Some(sb) = strip_buf.as_ref() {
                let probe_spans = bar_visibility_probe_spans();
                if !probe_spans.is_empty()
                    && !any_span_has_rendered_pixels(sb, &probe_spans, display.origin.x, eff_scale)
                {
                    cgs::log_line(
                        "macos27: menu bar appears hidden (no rendered pixels in probe spans); skipping batch",
                    );
                    drop(strip);
                    return Vec::new();
                }
            }
            if let (Some(sb), Some(b)) = (strip_buf.as_ref(), bare_ref) {
                let mut excluded_spans = obstacles.clone();
                for (_, f) in &before_frames {
                    excluded_spans.push((f.origin.x, f.origin.x + f.size.width));
                }
                if !control_strip_matches(
                    sb,
                    &b.buf,
                    &excluded_spans,
                    display.origin.x,
                    display.size.width,
                    eff_scale,
                ) {
                    cgs::log_line(
                        "macos27: control-strip mismatch against bare_ref (backdrop/space changed); skipping batch",
                    );
                    drop(strip);
                    return Vec::new();
                }
            }
        }

        // Convert AppKit mouse location (bottom-left origin) to CG display coords (top-left origin).
        let ns_mouse = objc2_app_kit::NSEvent::mouseLocation();
        let mouse_cg_x = ns_mouse.x;
        let mouse_cg_y = display.origin.y + display.size.height - ns_mouse.y;
        let mouse_in_bar = mouse_cg_y <= bar_h + 2.0;

        let candidates = before_frames.len();
        let mut updated_keys: Vec<String> = Vec::new();
        let mut skipped_overlap = 0usize;
        let mut skipped_moved = 0usize;
        let mut skipped_corrupt = 0usize;
        let mut skipped_hover = 0usize;

        for (idx, (item, f)) in before_frames.iter().enumerate() {
            let a_min = f.origin.x;
            let a_max = f.origin.x + f.size.width;
            let key = icon_cache_key(item);

            // Never bake a mouse-hover pill highlight over an already-cached icon.
            if mouse_in_bar
                && mouse_cg_x >= a_min - 4.0
                && mouse_cg_x <= a_max + 4.0
                && self.icons.contains_key(&key)
            {
                skipped_hover += 1;
                continue;
            }

            // Reject if overlapping any other live candidate item by > 4pt.
            let overlaps_peer = before_frames.iter().enumerate().any(|(j, (_, other))| {
                if j == idx {
                    return false;
                }
                span_overlap(a_min, a_max, other.origin.x, other.origin.x + other.size.width) > 4.0
            });
            // Reject if overlapping any obstacle (own icon, MenuBarAgent, center notch) by > 4pt.
            let overlaps_obstacle = obstacles
                .iter()
                .any(|&(o_min, o_max)| span_overlap(a_min, a_max, o_min, o_max) > 4.0);
            if overlaps_peer || overlaps_obstacle {
                skipped_overlap += 1;
                continue;
            }

            // Re-verify live AX coordinate immediately after capture to reject mid-animation smears.
            let Some(after) = live_ax_frame_for_item(item) else {
                skipped_moved += 1;
                continue;
            };
            if (after.origin.x - f.origin.x).abs() > 1.0
                || (after.size.width - f.size.width).abs() > 1.0
            {
                skipped_moved += 1;
                continue;
            }

            // Inset crop by 1pt per side so ~2pt adjacent AX hit-box overlaps never bleed neighbors.
            let inset_x = if f.size.width >= 20.0 { 1.0 } else { 0.0 };
            let cx = ((f.origin.x - display.origin.x + inset_x).max(0.0) * eff_scale).ceil();
            let cw = ((f.size.width - inset_x * 2.0).max(4.0) * eff_scale)
                .floor()
                .min(strip_w - cx);
            if cw < 4.0 || strip_h < 4.0 {
                continue;
            }
            let Some(mut buf) = strip_buf
                .as_ref()
                .and_then(|sb| crop_rgba_buffer(sb, cx as usize, cw as usize, strip_h as usize))
                .or_else(|| {
                    let crop_rect = CGRect::new(CGPoint::new(cx, 0.0), CGSize::new(cw, strip_h));
                    let cropped = CGImage::with_image_in_rect(Some(&strip), crop_rect)?;
                    rasterize_rgba8(&cropped)
                })
            else {
                continue;
            };

            if !native_alpha {
                let ref_crop = bare_ref.and_then(|b| {
                    if (b.eff_scale - eff_scale).abs() <= 0.05
                        && (b.display_origin_x - display.origin.x).abs() <= 1.0
                    {
                        b.crop(cx as usize, cw as usize, strip_h as usize)
                    } else {
                        None
                    }
                });
                strip_bar_background(&mut buf, ref_crop.as_ref());
            }

            if let Err(stats) = validate_icon_crop(&buf) {
                skipped_corrupt += 1;
                cgs::log_line(&format!(
                    "macos27: rejected corrupt crop for '{}' (non_empty={}/{} border={}/{} lum=[{},{}])",
                    item.display_name,
                    stats.non_empty_px,
                    stats.total_px,
                    stats.border_nz,
                    stats.border_total,
                    stats.min_lum,
                    stats.max_lum
                ));
                continue;
            }

            trim_horizontal_transparent_padding(&mut buf, eff_scale);

            let pt = CGSize::new(
                (buf.width as f64 / eff_scale).clamp(16.0, 120.0),
                (buf.height as f64 / eff_scale).clamp(18.0, 36.0),
            );
            self.known_items.insert(key.clone(), item.clone());
            self.icons.insert(
                key.clone(),
                CachedRgba27 {
                    width: buf.width,
                    height: buf.height,
                    pixels: buf.pixels,
                    point_size: pt,
                },
            );
            updated_keys.push(key);
        }
        // `strip` drops here immediately!
        drop(strip);
        drop(strip_buf);

        let updated = updated_keys.len();
        if updated > 0 {
            let known_keys: HashSet<String> = self.known_items.keys().cloned().collect();
            self.icons
                .retain(|k, _| !k.starts_with("nobid:") || known_keys.contains(k));
            if self.icons.len() > 80 {
                let valid_keys: HashSet<String> = items.iter().map(icon_cache_key).collect();
                self.icons
                    .retain(|k, _| known_keys.contains(k) || valid_keys.contains(k));
            }
            save_disk_cache(&self.icons);
        }
        cgs::log_line(&format!(
            "macos27: bar strip {}x{} (eff_scale={:.2} overflow={has_overflow} native_alpha={native_alpha} bare_ref={}), updated {updated}/{candidates} (skipped_overlap={skipped_overlap} skipped_moved={skipped_moved} skipped_corrupt={skipped_corrupt} skipped_hover={skipped_hover} cache={})",
            strip_w as usize,
            strip_h as usize,
            eff_scale,
            bare_ref.is_some(),
            self.icons.len()
        ));
        updated_keys
    }

    pub fn build_captured_items(&self, items: &[MenuBarItem], default_h: f64) -> Vec<CapturedItem> {
        items
            .iter()
            .cloned()
            .map(|item| {
                let key = icon_cache_key(&item);
                if let Some(cached) = self.icons.get(&key) {
                    let img = image_from_rgba8(&RgbaBuffer {
                        width: cached.width,
                        height: cached.height,
                        pixels: cached.pixels.clone(),
                    });
                    CapturedItem {
                        item,
                        image: img,
                        point_size: cached.point_size,
                    }
                } else {
                    CapturedItem {
                        point_size: CGSize::new(
                            item.frame.size.width.clamp(22.0, 64.0),
                            default_h.clamp(22.0, 32.0),
                        ),
                        item,
                        image: None,
                    }
                }
            })
            .collect()
    }
}

/// Transient CPU copy of a bare menu bar strip (zero third-party icons) used for exact
/// wallpaper subtraction + Porter-Duff fringe de-matting when native alpha capture is unavailable.
pub struct BareBarStrip {
    buf: RgbaBuffer,
    eff_scale: f64,
    display_origin_x: f64,
}

impl BareBarStrip {
    fn crop(&self, cx: usize, cw: usize, ch: usize) -> Option<RgbaBuffer> {
        crop_rgba_buffer(&self.buf, cx, cw, ch)
    }
}

fn crop_rgba_buffer(src: &RgbaBuffer, cx: usize, cw: usize, ch: usize) -> Option<RgbaBuffer> {
    if cw == 0 || ch == 0 || cx + cw > src.width || ch > src.height {
        return None;
    }
    let mut pixels = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src_off = (y * src.width + cx) * 4;
        let dst_off = y * cw * 4;
        pixels[dst_off..dst_off + cw * 4]
            .copy_from_slice(&src.pixels[src_off..src_off + cw * 4]);
    }
    Some(RgbaBuffer {
        width: cw,
        height: ch,
        pixels,
    })
}

fn find_onscreen_menubar_agent_window_id(bar_h: f64) -> Option<(CGWindowID, i32)> {
    let mba_pid = menu_bar_agent_pid();
    if mba_pid <= 0 {
        return None;
    }
    let main_menu_level = cgs::main_menu_window_level();
    let status_level = cgs::status_window_level();
    let max_h = bar_h.max(36.0).min(48.0);
    let matches = |w: &cgs::RawWindowInfo| {
        w.owner_pid == mba_pid
            && (w.layer == main_menu_level || w.layer == status_level)
            && w.frame.origin.y <= 2.0
            && w.frame.size.width >= 300.0
            && w.frame.size.height >= 20.0
            && w.frame.size.height <= max_h
    };
    if let Some(w) = cgs::all_on_screen_windows().into_iter().find(matches) {
        return Some((w.window_id, w.layer));
    }
    let space_wids = cgs::menu_bar_window_ids(false, true);
    cgs::describe_windows(&space_wids)
        .into_iter()
        .find(matches)
        .map(|w| (w.window_id, w.layer))
}

fn strip_has_native_alpha(img: &CGImage, display_origin_x: f64, display_width: f64) -> bool {
    let Some(buf) = rasterize_strip_rgba8(img) else {
        return false;
    };
    let total = buf.width.saturating_mul(buf.height);
    if total == 0 {
        return false;
    }
    let mut transparent = 0usize;
    let mut opaque = 0usize;
    for px in buf.pixels.chunks_exact(4) {
        let a = px[3];
        if a <= 8 {
            transparent += 1;
        } else if a >= 32 {
            opaque += 1;
        }
    }
    if transparent * 5 < total || opaque < 100 {
        return false;
    }
    // Verify that third-party items (specifically IceRust's own status icon) actually render in
    // this MenuBarAgent window before trusting it as a native-alpha source.
    let Some(own) = own_main_item_span() else {
        return false;
    };
    if display_width <= 0.0 {
        return false;
    }
    let eff_scale = (buf.width as f64 / display_width).max(1.0);
    let x0 = ((own.min_x - display_origin_x).max(0.0) * eff_scale).floor() as usize;
    let x1 = (((own.min_x - display_origin_x + own.width).max(0.0) * eff_scale).ceil() as usize)
        .min(buf.width);
    if x1 <= x0 {
        return false;
    }
    let mut own_opaque = 0usize;
    for y in 0..buf.height {
        for x in x0..x1 {
            if buf.pixels[(y * buf.width + x) * 4 + 3] >= 32 {
                own_opaque += 1;
            }
        }
    }
    own_opaque >= 20
}

/// Probes whether `MenuBarAgent`'s layer-24/25 status bar window can be captured with a real
/// alpha channel (zero wallpaper) containing third-party status icons, avoiding any bare-bar diff.
pub fn can_capture_native_alpha_bar(menu_bar_h: f64) -> bool {
    let display = cgs::main_display_bounds();
    let bar_h = menu_bar_h.clamp(24.0, 48.0);
    let bar_rect = CGRect::new(
        CGPoint::new(display.origin.x, display.origin.y),
        CGSize::new(display.size.width, bar_h),
    );
    let Some((wid, layer)) = find_onscreen_menubar_agent_window_id(bar_h) else {
        cgs::log_line("macos27: native-alpha probe found no MenuBarAgent layer-24/25 window");
        return false;
    };
    let opt = CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution;
    let Some(img) = cgs::capture_windows_image(&[wid], bar_rect, opt) else {
        cgs::log_line(&format!(
            "macos27: native-alpha probe wid={wid} layer={layer} returned None"
        ));
        return false;
    };
    let ok = strip_has_native_alpha(&img, display.origin.x, display.size.width);
    cgs::log_line(&format!(
        "macos27: native-alpha probe wid={wid} layer={layer} -> {ok}"
    ));
    ok
}

/// Captures the top menu bar strip: prefers `MenuBarAgent`'s layer-24/25 window when it provides
/// native alpha containing third-party icons, otherwise falls back to composite screen capture.
fn capture_bar_strip_ex(bar_rect: CGRect) -> Option<(CFRetained<CGImage>, bool)> {
    if let Some((wid, layer)) = find_onscreen_menubar_agent_window_id(bar_rect.size.height) {
        let opt = CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution;
        if let Some(img) = cgs::capture_windows_image(&[wid], bar_rect, opt) {
            if strip_has_native_alpha(&img, bar_rect.origin.x, bar_rect.size.width) {
                cgs::log_line(&format!(
                    "macos27: captured native-alpha MenuBarAgent strip (wid={wid} layer={layer})"
                ));
                return Some((img, true));
            }
        }
    }
    capture_bar_strip(bar_rect).map(|img| (img, false))
}

/// Captures a bare composite menu bar strip (with all third-party items concealed) for exact
/// background subtraction when native-alpha layer-25 capture is unavailable.
pub fn capture_bare_bar_rgba(menu_bar_h: f64) -> Option<BareBarStrip> {
    let display = cgs::main_display_bounds();
    let bar_h = menu_bar_h.clamp(24.0, 48.0);
    let bar_rect = CGRect::new(
        CGPoint::new(display.origin.x, display.origin.y),
        CGSize::new(display.size.width, bar_h),
    );
    let img = capture_bar_strip(bar_rect)?;
    let buf = rasterize_strip_rgba8(&img)?;
    let eff_scale = if display.size.width > 0.0 {
        (buf.width as f64 / display.size.width).max(1.0)
    } else {
        2.0
    };
    Some(BareBarStrip {
        buf,
        eff_scale,
        display_origin_x: display.origin.x,
    })
}

/// Captures the top menu bar strip once on demand using zero persistent streams.
/// Prefers whichever capture source (`OptionOnScreenOnly`, `CGDisplayCreateImageForRect`,
/// `OptionAll`) actually renders pixels inside `own_main_item_span()`.
#[allow(deprecated)]
fn capture_bar_strip_candidates(bar_rect: CGRect) -> [(&'static str, Option<CFRetained<CGImage>>); 3] {
    use objc2_core_graphics::CGWindowListCreateImage;
    let opt = CGWindowImageOption::BestResolution;
    let onscreen = CGWindowListCreateImage(
        bar_rect,
        CGWindowListOption::OptionOnScreenOnly,
        kCGNullWindowID,
        opt,
    )
    .filter(|img| CGImage::width(Some(img)) > 0 && CGImage::height(Some(img)) > 0);
    let raw = unsafe { CGDisplayCreateImageForRect(CGMainDisplayID(), bar_rect) };
    let display = unsafe { NonNull::new(raw).map(|nn| CFRetained::from_raw(nn)) }
        .filter(|img| CGImage::width(Some(img)) > 0 && CGImage::height(Some(img)) > 0);
    let all = CGWindowListCreateImage(
        bar_rect,
        CGWindowListOption::OptionAll,
        kCGNullWindowID,
        opt,
    )
    .filter(|img| CGImage::width(Some(img)) > 0 && CGImage::height(Some(img)) > 0);
    [("onscreen", onscreen), ("display", display), ("all", all)]
}

fn capture_bar_strip(bar_rect: CGRect) -> Option<CFRetained<CGImage>> {
    let probe_spans = bar_visibility_probe_spans();
    let candidates = capture_bar_strip_candidates(bar_rect);
    let mut fallback: Option<CFRetained<CGImage>> = None;
    for (_, maybe_img) in candidates {
        let Some(img) = maybe_img else {
            continue;
        };
        if !probe_spans.is_empty() {
            if let Some(buf) = rasterize_strip_rgba8(&img) {
                let eff_scale = if bar_rect.size.width > 0.0 {
                    (buf.width as f64 / bar_rect.size.width).max(1.0)
                } else {
                    2.0
                };
                if any_span_has_rendered_pixels(&buf, &probe_spans, bar_rect.origin.x, eff_scale) {
                    return Some(img);
                }
            }
        } else {
            return Some(img);
        }
        if fallback.is_none() {
            fallback = Some(img);
        }
    }
    fallback
}

// ---------------------------------------------------------------------------
// Partitioning & allowlist calculation
// ---------------------------------------------------------------------------

pub struct Partition27 {
    pub visible: Vec<MenuBarItem>,
    pub hidden: Vec<MenuBarItem>,
    /// Allowed bundle IDs to pass into `MBAssessmentModeConfiguration` (always includes self).
    pub allowed_bundles: Vec<String>,
}

pub fn partition_items_macos27(
    all_items: &[MenuBarItem],
    cfg: &MacOS27Config,
    self_bundle_id: &str,
    extra_reveal_bundle: Option<&str>,
) -> Partition27 {
    let hidden_set: HashSet<&str> = cfg.hidden_bundles.iter().map(String::as_str).collect();
    let assertion_will_run = !cfg.hidden_bundles.is_empty();
    let mut visible = Vec::new();
    let mut hidden = Vec::new();

    for item in all_items {
        if item.bundle_id.as_deref() == Some(self_bundle_id) {
            continue;
        }
        match item.bundle_id.as_deref() {
            Some(bid) if hidden_set.contains(bid) => hidden.push(item.clone()),
            None if assertion_will_run => hidden.push(item.clone()),
            _ => visible.push(item.clone()),
        }
    }

    // Order hidden items by `hidden_bundles` sequence so user order is preserved in the Ice Bar.
    hidden.sort_by_key(|item| {
        let pos = item
            .bundle_id
            .as_deref()
            .and_then(|b| cfg.hidden_bundles.iter().position(|h| h == b))
            .unwrap_or(usize::MAX);
        (pos, item.ax_item_index.unwrap_or(0), item.display_name.clone())
    });

    // Always allow self + every running non-hidden app (except MenuBarAgent and widget extensions)
    // so apps temporarily overflowed behind macOS 27's `«` button or slow to answer AX are NEVER
    // accidentally concealed when hiding is active.
    let mut allowed: HashSet<String> = HashSet::new();
    allowed.insert(if self_bundle_id.is_empty() {
        SELF_DEFAULT_BUNDLE_ID.to_string()
    } else {
        self_bundle_id.to_string()
    });
    for b in &cfg.visible_bundles {
        if !hidden_set.contains(b.as_str()) {
            allowed.insert(b.clone());
        }
    }
    for item in &visible {
        if let Some(ref b) = item.bundle_id {
            allowed.insert(b.clone());
        }
    }
    for app in NSWorkspace::sharedWorkspace().runningApplications() {
        let Some(bid_ns) = app.bundleIdentifier() else {
            continue;
        };
        let bid = bid_ns.to_string();
        if bid.is_empty() || bid == MENU_BAR_AGENT_BUNDLE_ID || hidden_set.contains(bid.as_str()) {
            continue;
        }
        let lower = bid.to_ascii_lowercase();
        if lower.contains("widget") || lower.ends_with("extension") {
            continue;
        }
        allowed.insert(bid);
    }
    if let Some(extra) = extra_reveal_bundle {
        if !extra.is_empty() {
            allowed.insert(extra.to_string());
        }
    }

    let mut allowed_bundles: Vec<String> = allowed.into_iter().collect();
    allowed_bundles.sort();

    Partition27 {
        visible,
        hidden,
        allowed_bundles,
    }
}

// ---------------------------------------------------------------------------
// RGBA helpers & border-connected backdrop removal
// ---------------------------------------------------------------------------

struct RgbaBuffer {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

fn rasterize_rgba8_limited(img: &CGImage, max_w: usize, max_h: usize) -> Option<RgbaBuffer> {
    let w = CGImage::width(Some(img));
    let h = CGImage::height(Some(img));
    if w == 0 || h == 0 || w > max_w || h > max_h {
        return None;
    }
    let bytes_per_row = w * 4;
    let mut pixels = vec![0u8; bytes_per_row * h];
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let raw_ctx = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast::<c_void>(),
            w,
            h,
            8,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    };
    let ctx = unsafe { CFRetained::from_raw(NonNull::new(raw_ctx)?) };
    CGContext::draw_image(
        Some(&ctx),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)),
        Some(img),
    );
    drop(ctx);
    Some(RgbaBuffer {
        width: w,
        height: h,
        pixels,
    })
}

fn rasterize_rgba8(img: &CGImage) -> Option<RgbaBuffer> {
    rasterize_rgba8_limited(img, 1024, 512)
}

fn rasterize_strip_rgba8(img: &CGImage) -> Option<RgbaBuffer> {
    rasterize_rgba8_limited(img, 8192, 256)
}

fn image_from_rgba8(buf: &RgbaBuffer) -> Option<CFRetained<CGImage>> {
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let bytes_per_row = buf.width * 4;
    let raw_ctx = unsafe {
        CGBitmapContextCreate(
            ptr::null_mut(),
            buf.width,
            buf.height,
            8,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    };
    let ctx = unsafe { CFRetained::from_raw(NonNull::new(raw_ctx)?) };
    let dst = CGBitmapContextGetData(Some(&ctx)).cast::<u8>();
    if dst.is_null() {
        return None;
    }
    unsafe {
        ptr::copy_nonoverlapping(buf.pixels.as_ptr(), dst, buf.pixels.len());
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

fn span_overlap(a_min: f64, a_max: f64, b_min: f64, b_max: f64) -> f64 {
    (a_max.min(b_max) - a_min.max(b_min)).max(0.0)
}

fn color_dist(r: u8, g: u8, b: u8, br: u8, bg: u8, bb: u8) -> f64 {
    let dr = r as f64 - br as f64;
    let dg = g as f64 - bg as f64;
    let db = b as f64 - bb as f64;
    (dr * dr + dg * dg + db * db).sqrt()
}

/// Checks whether `span` has visibly contrasting pixels against the top bar backdrop (`y = 2`)
/// inside `strip_buf`. Returns `false` on auto-hidden all-black fullscreen bezels.
fn span_has_rendered_pixels(
    strip_buf: &RgbaBuffer,
    span: HorizontalSpan,
    display_origin_x: f64,
    eff_scale: f64,
) -> bool {
    if strip_buf.height < 12 || strip_buf.width == 0 || eff_scale <= 0.0 {
        return false;
    }
    let x0 = ((span.min_x - display_origin_x).max(0.0) * eff_scale).floor() as usize;
    let x1 = (((span.min_x - display_origin_x + span.width).max(0.0) * eff_scale).ceil() as usize)
        .min(strip_buf.width);
    if x1 <= x0 {
        return false;
    }
    let mut diff_px = 0usize;
    for x in x0..x1 {
        let ref_i = (2 * strip_buf.width + x) * 4;
        let rr = strip_buf.pixels[ref_i];
        let rg = strip_buf.pixels[ref_i + 1];
        let rb = strip_buf.pixels[ref_i + 2];
        for y in 4..(strip_buf.height - 4) {
            let i = (y * strip_buf.width + x) * 4;
            if color_dist(
                strip_buf.pixels[i],
                strip_buf.pixels[i + 1],
                strip_buf.pixels[i + 2],
                rr,
                rg,
                rb,
            ) > 28.0
            {
                diff_px += 1;
                if diff_px >= 18 {
                    return true;
                }
            }
        }
    }
    false
}

fn span_pixel_stats(
    strip_buf: &RgbaBuffer,
    span: HorizontalSpan,
    display_origin_x: f64,
    eff_scale: f64,
) -> (usize, usize, u8) {
    if strip_buf.height < 12 || strip_buf.width == 0 || eff_scale <= 0.0 {
        return (0, 0, 0);
    }
    let x0 = ((span.min_x - display_origin_x).max(0.0) * eff_scale).floor() as usize;
    let x1 = (((span.min_x - display_origin_x + span.width).max(0.0) * eff_scale).ceil() as usize)
        .min(strip_buf.width);
    if x1 <= x0 {
        return (0, 0, 0);
    }
    let mut diff_px = 0usize;
    let mut nonblack_px = 0usize;
    let mut max_luma = 0u8;
    for x in x0..x1 {
        let ref_i = (2 * strip_buf.width + x) * 4;
        let rr = strip_buf.pixels[ref_i];
        let rg = strip_buf.pixels[ref_i + 1];
        let rb = strip_buf.pixels[ref_i + 2];
        for y in 4..(strip_buf.height - 4) {
            let i = (y * strip_buf.width + x) * 4;
            let r = strip_buf.pixels[i];
            let g = strip_buf.pixels[i + 1];
            let b = strip_buf.pixels[i + 2];
            if r > 12 || g > 12 || b > 12 {
                nonblack_px += 1;
            }
            let lum = (0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64).round() as u8;
            if lum > max_luma {
                max_luma = lum;
            }
            if color_dist(r, g, b, rr, rg, rb) > 28.0 {
                diff_px += 1;
            }
        }
    }
    (diff_px, nonblack_px, max_luma)
}

fn bar_visibility_probe_spans() -> Vec<HorizontalSpan> {
    let mut spans = Vec::new();
    let (mba_rects, _) = menu_bar_agent_rects();
    for r in mba_rects {
        if r.origin.x >= 0.0 && r.size.width >= 10.0 && r.origin.y <= 60.0 {
            spans.push(HorizontalSpan {
                min_x: r.origin.x,
                width: r.size.width,
            });
        }
    }
    if let Some(own) = own_main_item_span() {
        spans.push(own);
    }
    spans
}

fn any_span_has_rendered_pixels(
    strip_buf: &RgbaBuffer,
    spans: &[HorizontalSpan],
    display_origin_x: f64,
    eff_scale: f64,
) -> bool {
    spans
        .iter()
        .any(|&span| span_has_rendered_pixels(strip_buf, span, display_origin_x, eff_scale))
}

/// Returns `true` when the top menu bar is genuinely rendered on screen right now (works on
/// notched MacBook fullscreen Spaces with permanently visible black menu bars, while returning
/// `false` on truly auto-hidden fullscreen bezels).
pub fn is_menu_bar_visually_rendered(menu_bar_h: f64) -> bool {
    let is_fs = cgs::is_active_space_fullscreen();
    let spans = bar_visibility_probe_spans();
    if spans.is_empty() {
        cgs::log_line(&format!(
            "macos27: bar visibility probe fs={is_fs} spans=0 -> {}",
            !is_fs
        ));
        return !is_fs;
    }
    let display = cgs::main_display_bounds();
    let bar_h = menu_bar_h.clamp(24.0, 48.0);
    let bar_rect = CGRect::new(
        CGPoint::new(display.origin.x, display.origin.y),
        CGSize::new(display.size.width, bar_h),
    );
    let candidates = capture_bar_strip_candidates(bar_rect);
    let mut parts: Vec<String> = Vec::with_capacity(3);
    let mut any_rendered = false;
    for (name, maybe_img) in candidates {
        let Some(img) = maybe_img else {
            parts.push(format!("{name}=None"));
            continue;
        };
        let Some(buf) = rasterize_strip_rgba8(&img) else {
            parts.push(format!("{name}=raster_err"));
            continue;
        };
        let eff_scale = if display.size.width > 0.0 {
            (buf.width as f64 / display.size.width).max(1.0)
        } else {
            2.0
        };
        let mut max_diff = 0usize;
        let mut max_nb = 0usize;
        let mut max_ml = 0u8;
        for &span in &spans {
            let (diff, nb, ml) = span_pixel_stats(&buf, span, display.origin.x, eff_scale);
            max_diff = max_diff.max(diff);
            max_nb = max_nb.max(nb);
            max_ml = max_ml.max(ml);
        }
        let ok = any_span_has_rendered_pixels(&buf, &spans, display.origin.x, eff_scale);
        if ok {
            any_rendered = true;
        }
        parts.push(format!(
            "{name}={}x{}(diff={max_diff},nb={max_nb},ml={max_ml},ok={ok})",
            buf.width, buf.height
        ));
    }
    cgs::log_line(&format!(
        "macos27: bar visibility probe fs={is_fs} spans={} {} -> {any_rendered}",
        spans.len(),
        parts.join(" ")
    ));
    any_rendered
}

/// Verifies that unoccupied menu-bar backdrop pixels in `strip_buf` still match `bare_ref` so
/// Space switches or dynamic wallpaper shifts never corrupt `strip_with_bare_ref`.
fn control_strip_matches(
    strip_buf: &RgbaBuffer,
    bare_ref: &RgbaBuffer,
    excluded_spans: &[(f64, f64)],
    display_origin_x: f64,
    display_w: f64,
    eff_scale: f64,
) -> bool {
    if strip_buf.width != bare_ref.width
        || strip_buf.height != bare_ref.height
        || strip_buf.width == 0
        || strip_buf.height < 4
        || display_w <= 0.0
        || eff_scale <= 0.0
    {
        return false;
    }
    let x_start_pt = display_origin_x + display_w * 0.5 + 115.0;
    let x_end_pt = display_origin_x + display_w - 150.0;
    if x_end_pt <= x_start_pt {
        return false;
    }
    let y_rows = [2usize, strip_buf.height.saturating_sub(6)];
    let mut sampled = 0usize;
    let mut matched = 0usize;
    let mut x_pt = x_start_pt;
    while x_pt <= x_end_pt {
        let excluded = excluded_spans
            .iter()
            .any(|&(s_min, s_max)| x_pt >= s_min - 4.0 && x_pt <= s_max + 4.0);
        if !excluded {
            let x_px = ((x_pt - display_origin_x) * eff_scale).round() as isize;
            if x_px >= 0 && (x_px as usize) < strip_buf.width {
                let ux = x_px as usize;
                for &uy in &y_rows {
                    let i = (uy * strip_buf.width + ux) * 4;
                    sampled += 1;
                    if color_dist(
                        strip_buf.pixels[i],
                        strip_buf.pixels[i + 1],
                        strip_buf.pixels[i + 2],
                        bare_ref.pixels[i],
                        bare_ref.pixels[i + 1],
                        bare_ref.pixels[i + 2],
                    ) <= 14.0
                    {
                        matched += 1;
                    }
                }
            }
        }
        x_pt += 8.0;
    }
    sampled >= 16 && matched * 10 >= sampled * 9
}

struct CropRejectStats {
    non_empty_px: usize,
    total_px: usize,
    border_nz: usize,
    border_total: usize,
    min_lum: u8,
    max_lum: u8,
}

fn validate_icon_crop(buf: &RgbaBuffer) -> Result<(), CropRejectStats> {
    let w = buf.width;
    let h = buf.height;
    let total_px = w.saturating_mul(h);
    if w < 4 || h < 4 || total_px == 0 {
        return Err(CropRejectStats {
            non_empty_px: 0,
            total_px,
            border_nz: 0,
            border_total: 0,
            min_lum: 0,
            max_lum: 0,
        });
    }
    let border_total = w * 2 + h * 2 - 4;
    let mut non_empty_px = 0usize;
    let mut border_nz = 0usize;
    let mut min_lum = 255u8;
    let mut max_lum = 0u8;
    let mut max_chroma = 0u8;

    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let a = buf.pixels[i + 3];
            if a >= 24 {
                non_empty_px += 1;
                if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                    border_nz += 1;
                }
                let r = buf.pixels[i];
                let g = buf.pixels[i + 1];
                let b = buf.pixels[i + 2];
                let lum = (0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64).round() as u8;
                let ch = r.max(g).max(b) - r.min(g).min(b);
                min_lum = min_lum.min(lum);
                max_lum = max_lum.max(lum);
                max_chroma = max_chroma.max(ch);
            }
        }
    }

    if non_empty_px < 12 {
        return Err(CropRejectStats {
            non_empty_px,
            total_px,
            border_nz,
            border_total,
            min_lum: if non_empty_px > 0 { min_lum } else { 0 },
            max_lum,
        });
    }
    if border_nz * 4 > border_total * 3 {
        return Err(CropRejectStats {
            non_empty_px,
            total_px,
            border_nz,
            border_total,
            min_lum,
            max_lum,
        });
    }
    if non_empty_px * 100 > total_px * 85 && max_lum.saturating_sub(min_lum) < 12 && max_chroma < 15
    {
        return Err(CropRejectStats {
            non_empty_px,
            total_px,
            border_nz,
            border_total,
            min_lum,
            max_lum,
        });
    }
    Ok(())
}

/// Trims excessive transparent horizontal margins around an icon while preserving full bar height
/// so every icon shares the exact same vertical baseline and consistent Ice Bar pill spacing.
fn trim_horizontal_transparent_padding(buf: &mut RgbaBuffer, eff_scale: f64) {
    let w = buf.width;
    let h = buf.height;
    if w == 0 || h == 0 {
        return;
    }
    let mut min_x = w;
    let mut max_x = 0usize;
    for y in 0..h {
        for x in 0..w {
            if buf.pixels[(y * w + x) * 4 + 3] >= 16 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }
    if min_x > max_x {
        return;
    }
    let pad_px = (3.0 * eff_scale).round() as usize;
    let min_w = (16.0 * eff_scale).round() as usize;
    let content_w = max_x - min_x + 1;
    let target_w = (content_w + pad_px * 2).max(min_w).min(w);
    if target_w >= w {
        return;
    }
    let center = (min_x + max_x + 1) / 2;
    let crop_x = center.saturating_sub(target_w / 2).min(w - target_w);
    if let Some(trimmed) = crop_rgba_buffer(buf, crop_x, target_w, h) {
        *buf = trimmed;
    }
}

fn project_onto_ink(i_rgb: (f64, f64, f64), b_rgb: (f64, f64, f64), f_rgb: (f64, f64, f64)) -> Option<(f64, f64)> {
    let vx = f_rgb.0 - b_rgb.0;
    let vy = f_rgb.1 - b_rgb.1;
    let vz = f_rgb.2 - b_rgb.2;
    let v2 = vx * vx + vy * vy + vz * vz;
    if v2 < 900.0 {
        return None;
    }
    let dx = i_rgb.0 - b_rgb.0;
    let dy = i_rgb.1 - b_rgb.1;
    let dz = i_rgb.2 - b_rgb.2;
    let t_raw = (dx * vx + dy * vy + dz * vz) / v2;
    let t = t_raw.clamp(0.0, 1.0);
    let rx = dx - t * vx;
    let ry = dy - t * vy;
    let rz = dz - t * vz;
    let perp = (rx * rx + ry * ry + rz * rz).sqrt();
    Some((t_raw, perp))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IconKind {
    LightTemplate,
    DarkTemplate,
    FullColor,
}

/// Removes menu bar wallpaper/tint pixels around and inside cropped icons. When `bare_ref` is
/// supplied, performs exterior flood-fill, enclosed cutout removal, and analytical ink-projection
/// un-blending so semi-transparent template glyphs (e.g. Tailscale) and anti-aliased edges stay
/// completely free of wallpaper color tint; otherwise uses gradient-tolerant border flood-fill.
fn strip_bar_background(buf: &mut RgbaBuffer, bare_ref: Option<&RgbaBuffer>) {
    if let Some(bg) = bare_ref {
        if bg.width == buf.width && bg.height == buf.height {
            strip_with_bare_ref(buf, bg);
            return;
        }
    }
    strip_gradient_border_flood(buf);
}

fn clear_bar_edge_rows(buf: &mut RgbaBuffer) -> (usize, usize) {
    let w = buf.width;
    let h = buf.height;
    if h < 24 {
        return (0, h);
    }
    let y_top = 2usize;
    let y_bot = h - 4;
    for y in (0..y_top).chain(y_bot..h) {
        let row = y * w * 4;
        buf.pixels[row..row + w * 4].fill(0);
    }
    (y_top, y_bot)
}

/// Removes a uniform translucent `NSStatusBarButton` highlight/selection capsule behind a
/// monochrome template glyph (e.g. an active/hovered pill with ~35-65% coverage at alpha 18..85).
fn strip_status_highlight_pill(buf: &mut RgbaBuffer, out_val: f64) {
    let w = buf.width;
    let h = buf.height;
    if w < 8 || h < 24 {
        return;
    }
    let y_top = 2usize;
    let y_bot = h - 4;
    let body_total = w * (y_bot - y_top);
    let mut low_alphas: Vec<u8> = Vec::new();
    let mut high_a_cnt = 0usize;

    for y in y_top..y_bot {
        for x in 0..w {
            let a = buf.pixels[(y * w + x) * 4 + 3];
            if (18..=85).contains(&a) {
                low_alphas.push(a);
            } else if a >= 150 {
                high_a_cnt += 1;
            }
        }
    }

    if body_total == 0 || low_alphas.len() * 100 < body_total * 32 || high_a_cnt < 60 {
        return;
    }

    low_alphas.sort_unstable();
    let pill_a = low_alphas[low_alphas.len() / 2];
    let lo = pill_a.saturating_sub(20);
    let hi = pill_a.saturating_add(20);
    let cluster_cnt = low_alphas.iter().filter(|&&a| a >= lo && a <= hi).count();
    if cluster_cnt * 4 < low_alphas.len() * 3 {
        return;
    }

    let denom = (255u8.saturating_sub(pill_a)).max(1) as f64;
    for px in buf.pixels.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 || a <= hi {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 0;
            continue;
        }
        let new_alpha = ((a as f64 - pill_a as f64) / denom).clamp(0.0, 1.0);
        let na = (new_alpha * 255.0).round() as u8;
        if px[0] == px[1] && px[1] == px[2] {
            let c = ((out_val * new_alpha).round() as u32).min(na as u32) as u8;
            px[0] = c;
            px[1] = c;
            px[2] = c;
            px[3] = na;
        } else {
            let ratio = na as f64 / a as f64;
            let max_pm = na as u32;
            px[0] = ((px[0] as f64 * ratio).round() as u32).min(max_pm) as u8;
            px[1] = ((px[1] as f64 * ratio).round() as u32).min(max_pm) as u8;
            px[2] = ((px[2] as f64 * ratio).round() as u32).min(max_pm) as u8;
            px[3] = na;
        }
    }
}

fn strip_with_bare_ref(buf: &mut RgbaBuffer, bg: &RgbaBuffer) {
    const F_LIGHT: (f64, f64, f64) = (244.0, 244.0, 244.0);
    const F_DARK: (f64, f64, f64) = (22.0, 22.0, 22.0);

    let w = buf.width;
    let h = buf.height;
    if w < 4 || h < 4 {
        return;
    }
    let total = w * h;
    let (y_top, y_bot) = clear_bar_edge_rows(buf);
    let mut bg_mask = vec![false; total];
    for y in (0..y_top).chain(y_bot..h) {
        bg_mask[y * w..(y + 1) * w].fill(true);
    }
    let mut queue = VecDeque::with_capacity(w * 2 + h * 2);

    // Phase A: Exterior 4-neighbor BFS flood-fill from active bar borders.
    let try_seed = |x: usize, y: usize, bg_mask: &mut [bool], queue: &mut VecDeque<(usize, usize)>| {
        let idx = y * w + x;
        if bg_mask[idx] {
            return;
        }
        let i = idx * 4;
        if buf.pixels[i + 3] < 16
            || color_dist(
                buf.pixels[i],
                buf.pixels[i + 1],
                buf.pixels[i + 2],
                bg.pixels[i],
                bg.pixels[i + 1],
                bg.pixels[i + 2],
            ) <= 18.0
        {
            bg_mask[idx] = true;
            queue.push_back((x, y));
        }
    };

    if y_bot > y_top {
        for x in 0..w {
            try_seed(x, y_top, &mut bg_mask, &mut queue);
            try_seed(x, y_bot - 1, &mut bg_mask, &mut queue);
        }
        for y in (y_top + 1)..(y_bot - 1) {
            try_seed(0, y, &mut bg_mask, &mut queue);
            try_seed(w - 1, y, &mut bg_mask, &mut queue);
        }
    }

    while let Some((x, y)) = queue.pop_front() {
        if x > 0 {
            try_seed(x - 1, y, &mut bg_mask, &mut queue);
        }
        if x + 1 < w {
            try_seed(x + 1, y, &mut bg_mask, &mut queue);
        }
        if y > 0 {
            try_seed(x, y - 1, &mut bg_mask, &mut queue);
        }
        if y + 1 < h {
            try_seed(x, y + 1, &mut bg_mask, &mut queue);
        }
    }

    // Phase B: Remove enclosed interior cutout components matching bare_ref (size >= 4 px).
    let mut hole_visited = vec![false; total];
    let mut comp: Vec<usize> = Vec::new();
    for start_y in 0..h {
        for start_x in 0..w {
            let s_idx = start_y * w + start_x;
            if bg_mask[s_idx] || hole_visited[s_idx] {
                continue;
            }
            let si = s_idx * 4;
            let matches_bg = buf.pixels[si + 3] < 16
                || color_dist(
                    buf.pixels[si],
                    buf.pixels[si + 1],
                    buf.pixels[si + 2],
                    bg.pixels[si],
                    bg.pixels[si + 1],
                    bg.pixels[si + 2],
                ) <= 12.0;
            if !matches_bg {
                continue;
            }
            comp.clear();
            queue.clear();
            hole_visited[s_idx] = true;
            queue.push_back((start_x, start_y));
            comp.push(s_idx);
            while let Some((x, y)) = queue.pop_front() {
                let nbs = [
                    (x > 0).then(|| (x - 1, y)),
                    (x + 1 < w).then(|| (x + 1, y)),
                    (y > 0).then(|| (x, y - 1)),
                    (y + 1 < h).then(|| (x, y + 1)),
                ];
                for (nx, ny) in nbs.into_iter().flatten() {
                    let n_idx = ny * w + nx;
                    if bg_mask[n_idx] || hole_visited[n_idx] {
                        continue;
                    }
                    let ni = n_idx * 4;
                    let nm = buf.pixels[ni + 3] < 16
                        || color_dist(
                            buf.pixels[ni],
                            buf.pixels[ni + 1],
                            buf.pixels[ni + 2],
                            bg.pixels[ni],
                            bg.pixels[ni + 1],
                            bg.pixels[ni + 2],
                        ) <= 12.0;
                    if nm {
                        hole_visited[n_idx] = true;
                        queue.push_back((nx, ny));
                        comp.push(n_idx);
                    }
                }
            }
            if comp.len() >= 4 {
                for &idx in &comp {
                    bg_mask[idx] = true;
                }
            }
        }
    }

    // Phase C: Classify icon as LightTemplate, DarkTemplate, or FullColor.
    let mut eval_l = 0usize;
    let mut fit_l = 0usize;
    let mut vivid_l = 0usize;
    let mut eval_d = 0usize;
    let mut fit_d = 0usize;
    let mut vivid_d = 0usize;
    for idx in 0..total {
        if bg_mask[idx] {
            continue;
        }
        let i = idx * 4;
        let i_rgb = (buf.pixels[i] as f64, buf.pixels[i + 1] as f64, buf.pixels[i + 2] as f64);
        let b_rgb = (bg.pixels[i] as f64, bg.pixels[i + 1] as f64, bg.pixels[i + 2] as f64);
        if let Some((t_raw, perp)) = project_onto_ink(i_rgb, b_rgb, F_LIGHT) {
            eval_l += 1;
            if (0.04..=1.12).contains(&t_raw) && perp <= 18.0 {
                fit_l += 1;
            }
            if perp > 35.0 {
                vivid_l += 1;
            }
        }
        if let Some((t_raw, perp)) = project_onto_ink(i_rgb, b_rgb, F_DARK) {
            eval_d += 1;
            if (0.04..=1.12).contains(&t_raw) && perp <= 18.0 {
                fit_d += 1;
            }
            if perp > 35.0 {
                vivid_d += 1;
            }
        }
    }
    let light_ok = eval_l >= 16
        && (fit_l as f64 / eval_l as f64) >= 0.88
        && (vivid_l as f64 / eval_l as f64) < 0.04;
    let dark_ok = eval_d >= 16
        && (fit_d as f64 / eval_d as f64) >= 0.88
        && (vivid_d as f64 / eval_d as f64) < 0.04;
    let kind = if light_ok && fit_l >= fit_d {
        IconKind::LightTemplate
    } else if dark_ok {
        IconKind::DarkTemplate
    } else {
        IconKind::FullColor
    };

    // Phase D: Reconstruct clean premultiplied RGBA pixels.
    match kind {
        IconKind::LightTemplate | IconKind::DarkTemplate => {
            let (f_rgb, out_val) = if kind == IconKind::LightTemplate {
                (F_LIGHT, 248.0)
            } else {
                (F_DARK, 22.0)
            };
            for idx in 0..total {
                let i = idx * 4;
                if bg_mask[idx] {
                    buf.pixels[i] = 0;
                    buf.pixels[i + 1] = 0;
                    buf.pixels[i + 2] = 0;
                    buf.pixels[i + 3] = 0;
                    continue;
                }
                let ir = buf.pixels[i] as f64;
                let ig = buf.pixels[i + 1] as f64;
                let ib = buf.pixels[i + 2] as f64;
                let b_rgb = (bg.pixels[i] as f64, bg.pixels[i + 1] as f64, bg.pixels[i + 2] as f64);
                match project_onto_ink((ir, ig, ib), b_rgb, f_rgb) {
                    Some((t_raw, perp)) if perp <= 24.0 => {
                        if t_raw <= 0.03 {
                            buf.pixels[i] = 0;
                            buf.pixels[i + 1] = 0;
                            buf.pixels[i + 2] = 0;
                            buf.pixels[i + 3] = 0;
                        } else {
                            let alpha = (t_raw / 0.94).clamp(0.0, 1.0);
                            let na = (alpha * 255.0).round() as u8;
                            let c = ((out_val * alpha).round() as u32).min(na as u32) as u8;
                            buf.pixels[i] = c;
                            buf.pixels[i + 1] = c;
                            buf.pixels[i + 2] = c;
                            buf.pixels[i + 3] = na;
                        }
                    }
                    None => {
                        let luma = 0.299 * ir + 0.587 * ig + 0.114 * ib;
                        if (kind == IconKind::LightTemplate && luma >= 200.0)
                            || (kind == IconKind::DarkTemplate && luma <= 55.0)
                        {
                            let c = out_val.round() as u8;
                            buf.pixels[i] = c;
                            buf.pixels[i + 1] = c;
                            buf.pixels[i + 2] = c;
                            buf.pixels[i + 3] = 255;
                        }
                    }
                    // Vivid outlier (e.g. colored notification dot): leave original pixel untouched.
                    _ => {}
                }
            }
            strip_status_highlight_pill(buf, out_val);
        }
        IconKind::FullColor => {
            let mut fringe = vec![false; total];
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    if bg_mask[idx] {
                        continue;
                    }
                    let min_y = y.saturating_sub(2);
                    let max_y = (y + 2).min(h - 1);
                    let min_x = x.saturating_sub(2);
                    let max_x = (x + 2).min(w - 1);
                    'outer: for ny in min_y..=max_y {
                        for nx in min_x..=max_x {
                            if bg_mask[ny * w + nx] {
                                fringe[idx] = true;
                                break 'outer;
                            }
                        }
                    }
                }
            }

            // Copy original pixels before editing so nearest-interior lookups stay clean.
            let orig = buf.pixels.clone();
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    let i = idx * 4;
                    if bg_mask[idx] {
                        buf.pixels[i] = 0;
                        buf.pixels[i + 1] = 0;
                        buf.pixels[i + 2] = 0;
                        buf.pixels[i + 3] = 0;
                        continue;
                    }
                    if !fringe[idx] {
                        continue;
                    }
                    let cr = orig[i];
                    let cg = orig[i + 1];
                    let cb = orig[i + 2];
                    let br = bg.pixels[i];
                    let bg_g = bg.pixels[i + 1];
                    let bb = bg.pixels[i + 2];
                    let i_rgb = (cr as f64, cg as f64, cb as f64);
                    let b_rgb = (br as f64, bg_g as f64, bb as f64);

                    // Find closest solid interior pixel within radius 3.
                    let mut best_dist2 = i32::MAX;
                    let mut nearest_fg: Option<(f64, f64, f64)> = None;
                    let sy0 = y.saturating_sub(3);
                    let sy1 = (y + 3).min(h - 1);
                    let sx0 = x.saturating_sub(3);
                    let sx1 = (x + 3).min(w - 1);
                    for ny in sy0..=sy1 {
                        for nx in sx0..=sx1 {
                            let n_idx = ny * w + nx;
                            if bg_mask[n_idx] || fringe[n_idx] {
                                continue;
                            }
                            let dx = nx as i32 - x as i32;
                            let dy = ny as i32 - y as i32;
                            let d2 = dx * dx + dy * dy;
                            if d2 < best_dist2 {
                                best_dist2 = d2;
                                let ni = n_idx * 4;
                                nearest_fg = Some((
                                    orig[ni] as f64,
                                    orig[ni + 1] as f64,
                                    orig[ni + 2] as f64,
                                ));
                            }
                        }
                    }

                    let mut handled = false;
                    if let Some(fg) = nearest_fg {
                        let fg_chroma = fg.0.max(fg.1).max(fg.2) - fg.0.min(fg.1).min(fg.2);
                        let fg_luma = 0.299 * fg.0 + 0.587 * fg.1 + 0.114 * fg.2;
                        if fg_chroma <= 35.0 && fg_luma >= 180.0 {
                            if let Some((t_raw, perp)) = project_onto_ink(i_rgb, b_rgb, F_LIGHT) {
                                if perp <= 16.0 && (0.0..=1.08).contains(&t_raw) {
                                    let alpha = (t_raw / 0.94).clamp(0.0, 1.0);
                                    let na = (alpha * 255.0).round() as u8;
                                    let c = ((248.0 * alpha).round() as u32).min(na as u32) as u8;
                                    buf.pixels[i] = c;
                                    buf.pixels[i + 1] = c;
                                    buf.pixels[i + 2] = c;
                                    buf.pixels[i + 3] = na;
                                    handled = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some((t_raw, perp)) = project_onto_ink(i_rgb, b_rgb, fg) {
                                if perp <= 36.0 && (0.0..=1.08).contains(&t_raw) {
                                    let alpha = t_raw.clamp(0.0, 1.0);
                                    let na = (alpha * 255.0).round() as u8;
                                    let max_pm = na as u32;
                                    buf.pixels[i] = ((fg.0 * alpha).round() as u32).min(max_pm) as u8;
                                    buf.pixels[i + 1] =
                                        ((fg.1 * alpha).round() as u32).min(max_pm) as u8;
                                    buf.pixels[i + 2] =
                                        ((fg.2 * alpha).round() as u32).min(max_pm) as u8;
                                    buf.pixels[i + 3] = na;
                                    handled = true;
                                }
                            }
                        }
                    }

                    if !handled {
                        let d = color_dist(cr, cg, cb, br, bg_g, bb);
                        if d < 44.0 {
                            let t = ((d - 10.0) / 34.0).clamp(0.0, 1.0);
                            let na = (255.0 * t).round() as u8;
                            let max_pm = na as f64;
                            let inv_t = 1.0 - t;
                            buf.pixels[i] =
                                ((cr as f64 - inv_t * br as f64).clamp(0.0, max_pm)).round() as u8;
                            buf.pixels[i + 1] =
                                ((cg as f64 - inv_t * bg_g as f64).clamp(0.0, max_pm)).round()
                                    as u8;
                            buf.pixels[i + 2] =
                                ((cb as f64 - inv_t * bb as f64).clamp(0.0, max_pm)).round() as u8;
                            buf.pixels[i + 3] = na;
                        }
                    }
                }
            }
        }
    }
}

fn strip_gradient_border_flood(buf: &mut RgbaBuffer) {
    let w = buf.width;
    let h = buf.height;
    if w < 6 || h < 6 {
        return;
    }
    let total = w * h;
    let (y_top, y_bot) = clear_bar_edge_rows(buf);
    let mut bg_mask = vec![false; total];
    for y in (0..y_top).chain(y_bot..h) {
        bg_mask[y * w..(y + 1) * w].fill(true);
    }
    let mut origin_rgb: Vec<(u8, u8, u8)> = vec![(0, 0, 0); total];
    let mut queue = VecDeque::with_capacity(w * 2 + h * 2);

    // Seed all 4 active bar border pixels as exterior background references.
    let mut seed_border = |x: usize, y: usize| {
        let idx = y * w + x;
        if bg_mask[idx] {
            return;
        }
        let i = idx * 4;
        bg_mask[idx] = true;
        origin_rgb[idx] = (buf.pixels[i], buf.pixels[i + 1], buf.pixels[i + 2]);
        queue.push_back((x, y));
    };
    if y_bot > y_top {
        for x in 0..w {
            seed_border(x, y_top);
            seed_border(x, y_bot - 1);
        }
        for y in (y_top + 1)..(y_bot - 1) {
            seed_border(0, y);
            seed_border(w - 1, y);
        }
    }

    while let Some((x, y)) = queue.pop_front() {
        let p_idx = y * w + x;
        let pi = p_idx * 4;
        let (pr, pg, pb) = (buf.pixels[pi], buf.pixels[pi + 1], buf.pixels[pi + 2]);
        let (or, og, ob) = origin_rgb[p_idx];

        let neighbors = [
            (x > 0).then(|| (x - 1, y)),
            (x + 1 < w).then(|| (x + 1, y)),
            (y > 0).then(|| (x, y - 1)),
            (y + 1 < h).then(|| (x, y + 1)),
        ];
        for nb in neighbors.into_iter().flatten() {
            let (nx, ny) = nb;
            let n_idx = ny * w + nx;
            if bg_mask[n_idx] {
                continue;
            }
            let ni = n_idx * 4;
            let (nr, ng, nbl, na) = (
                buf.pixels[ni],
                buf.pixels[ni + 1],
                buf.pixels[ni + 2],
                buf.pixels[ni + 3],
            );
            if na < 16
                || (color_dist(nr, ng, nbl, pr, pg, pb) <= 16.0
                    && color_dist(nr, ng, nbl, or, og, ob) <= 30.0)
            {
                bg_mask[n_idx] = true;
                origin_rgb[n_idx] = (or, og, ob);
                queue.push_back((nx, ny));
            }
        }
    }

    // Clear confirmed exterior background and gently feather 1px fringe against adjacent bg pixel.
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let i = idx * 4;
            if bg_mask[idx] {
                buf.pixels[i] = 0;
                buf.pixels[i + 1] = 0;
                buf.pixels[i + 2] = 0;
                buf.pixels[i + 3] = 0;
                continue;
            }
            let bg_nb = [
                (x > 0 && bg_mask[idx - 1]).then(|| origin_rgb[idx - 1]),
                (x + 1 < w && bg_mask[idx + 1]).then(|| origin_rgb[idx + 1]),
                (y > 0 && bg_mask[idx - w]).then(|| origin_rgb[idx - w]),
                (y + 1 < h && bg_mask[idx + w]).then(|| origin_rgb[idx + w]),
            ]
            .into_iter()
            .flatten()
            .next();
            if let Some((br, bg_g, bb)) = bg_nb {
                let d = color_dist(buf.pixels[i], buf.pixels[i + 1], buf.pixels[i + 2], br, bg_g, bb);
                if d < 54.0 {
                    let t = ((d - 16.0) / 38.0).clamp(0.0, 1.0);
                    let na = ((buf.pixels[i + 3] as f64) * t).round() as u8;
                    let ratio = if buf.pixels[i + 3] > 0 {
                        na as f64 / buf.pixels[i + 3] as f64
                    } else {
                        0.0
                    };
                    buf.pixels[i] = (buf.pixels[i] as f64 * ratio).round() as u8;
                    buf.pixels[i + 1] = (buf.pixels[i + 1] as f64 * ratio).round() as u8;
                    buf.pixels[i + 2] = (buf.pixels[i + 2] as f64 * ratio).round() as u8;
                    buf.pixels[i + 3] = na;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_orange_blue_gradient(w: usize, h: usize) -> RgbaBuffer {
        let mut pixels = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let t = x as f64 / (w.saturating_sub(1).max(1)) as f64;
                let r = (235.0 * (1.0 - t) + 55.0 * t).round() as u8;
                let g = (110.0 * (1.0 - t) + 75.0 * t).round() as u8;
                let b = (20.0 * (1.0 - t) + 155.0 * t).round() as u8;
                let i = (y * w + x) * 4;
                pixels[i] = r;
                pixels[i + 1] = g;
                pixels[i + 2] = b;
                pixels[i + 3] = 255;
            }
        }
        RgbaBuffer { width: w, height: h, pixels }
    }

    fn composite_over(bg: &mut RgbaBuffer, x: usize, y: usize, fg: (u8, u8, u8), alpha: f64) {
        let i = (y * bg.width + x) * 4;
        bg.pixels[i] = (fg.0 as f64 * alpha + bg.pixels[i] as f64 * (1.0 - alpha)).round() as u8;
        bg.pixels[i + 1] =
            (fg.1 as f64 * alpha + bg.pixels[i + 1] as f64 * (1.0 - alpha)).round() as u8;
        bg.pixels[i + 2] =
            (fg.2 as f64 * alpha + bg.pixels[i + 2] as f64 * (1.0 - alpha)).round() as u8;
        bg.pixels[i + 3] = 255;
    }

    #[test]
    fn strip_with_bare_ref_cleans_template_dots_and_enclosed_hole() {
        let w = 48;
        let h = 66;
        let bg = make_orange_blue_gradient(w, h);
        let mut fg = RgbaBuffer {
            width: w,
            height: h,
            pixels: bg.pixels.clone(),
        };

        // Solid white ring (with an enclosed 8x8 wallpaper cutout like "P").
        for y in 16..36 {
            for x in 14..34 {
                let in_hole = (20..28).contains(&x) && (22..30).contains(&y);
                if !in_hole {
                    composite_over(&mut fg, x, y, (244, 244, 244), 1.0);
                }
            }
        }
        // Semi-transparent white dot row (alpha=0.42, like inactive Tailscale dots).
        for y in 42..50 {
            for x in 10..18 {
                composite_over(&mut fg, x, y, (244, 244, 244), 0.42);
            }
            for x in 30..38 {
                composite_over(&mut fg, x, y, (244, 244, 244), 1.0);
            }
        }

        strip_with_bare_ref(&mut fg, &bg);

        // Premultiplied alpha invariant holds for every pixel.
        for px in fg.pixels.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }
        // Exterior & enclosed cutout are fully transparent.
        assert_eq!(fg.pixels[(2 * w + 2) * 4 + 3], 0);
        assert_eq!(fg.pixels[(25 * w + 24) * 4 + 3], 0);

        // Active white dot is neutral and near-opaque.
        let act = (45 * w + 34) * 4;
        let act_ch = fg.pixels[act]
            .max(fg.pixels[act + 1])
            .max(fg.pixels[act + 2])
            - fg.pixels[act]
                .min(fg.pixels[act + 1])
                .min(fg.pixels[act + 2]);
        assert!(act_ch <= 2, "active chroma={act_ch}");
        assert!(fg.pixels[act + 3] >= 245, "active alpha={}", fg.pixels[act + 3]);

        // Inactive dot is neutral white/grey (zero orange/blue tint) with alpha ~ 0.42.
        let inact = (45 * w + 14) * 4;
        let inact_ch = fg.pixels[inact]
            .max(fg.pixels[inact + 1])
            .max(fg.pixels[inact + 2])
            - fg.pixels[inact]
                .min(fg.pixels[inact + 1])
                .min(fg.pixels[inact + 2]);
        let inact_a = fg.pixels[inact + 3];
        assert!(inact_ch <= 2, "inactive chroma={inact_ch}");
        assert!(
            (95..=125).contains(&inact_a),
            "inactive alpha={inact_a} expected ~107"
        );
    }

    #[test]
    fn strip_with_bare_ref_preserves_full_color_icon_and_clears_fringe() {
        let w = 48;
        let h = 66;
        let bg = make_orange_blue_gradient(w, h);
        let mut fg = RgbaBuffer {
            width: w,
            height: h,
            pixels: bg.pixels.clone(),
        };

        // White rounded card interior + bright green badge + red/blue bars.
        for y in 16..50 {
            for x in 10..38 {
                let corner = (x == 10 || x == 37) && (y == 16 || y == 49);
                if corner {
                    composite_over(&mut fg, x, y, (244, 244, 244), 0.5);
                } else {
                    composite_over(&mut fg, x, y, (248, 248, 248), 1.0);
                }
            }
        }
        for y in 22..32 {
            for x in 16..24 {
                composite_over(&mut fg, x, y, (40, 190, 70), 1.0);
            }
            for x in 25..33 {
                composite_over(&mut fg, x, y, (230, 50, 50), 1.0);
            }
        }
        for y in 35..44 {
            for x in 16..33 {
                composite_over(&mut fg, x, y, (40, 120, 240), 1.0);
            }
        }

        strip_with_bare_ref(&mut fg, &bg);

        assert_eq!(fg.pixels[(2 * w + 2) * 4 + 3], 0);
        // Green, red, blue pixels stay vivid.
        for (x, y) in [(20, 26), (29, 26), (24, 39)] {
            let i = (y * w + x) * 4;
            let ch = fg.pixels[i]
                .max(fg.pixels[i + 1])
                .max(fg.pixels[i + 2])
                - fg.pixels[i]
                    .min(fg.pixels[i + 1])
                    .min(fg.pixels[i + 2]);
            assert!(ch > 80, "color at ({x},{y}) chroma={ch}");
            assert_eq!(fg.pixels[i + 3], 255);
        }
        // White card corner is low-chroma neutral white.
        let corner_i = (16 * w + 10) * 4;
        let c_ch = fg.pixels[corner_i]
            .max(fg.pixels[corner_i + 1])
            .max(fg.pixels[corner_i + 2])
            - fg.pixels[corner_i]
                .min(fg.pixels[corner_i + 1])
                .min(fg.pixels[corner_i + 2]);
        assert!(c_ch <= 10, "white corner chroma={c_ch}");
        for px in fg.pixels.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }
    }

    #[test]
    fn validate_icon_crop_rejects_solid_black_and_accepts_centered_icon() {
        let black = RgbaBuffer {
            width: 68,
            height: 66,
            pixels: [0u8, 0, 0, 255].repeat(68 * 66),
        };
        assert!(validate_icon_crop(&black).is_err());

        let mut good = RgbaBuffer {
            width: 68,
            height: 66,
            pixels: vec![0u8; 68 * 66 * 4],
        };
        for y in 20..46 {
            for x in 20..48 {
                let i = (y * 68 + x) * 4;
                good.pixels[i] = 245;
                good.pixels[i + 1] = 245;
                good.pixels[i + 2] = 245;
                good.pixels[i + 3] = 255;
            }
        }
        assert!(validate_icon_crop(&good).is_ok());
    }

    #[test]
    fn trim_horizontal_transparent_padding_trims_to_content_plus_pad() {
        let mut buf = RgbaBuffer {
            width: 88,
            height: 66,
            pixels: vec![0u8; 88 * 66 * 4],
        };
        // 32px-wide glyph centered inside 88x66 (@2x): x in [28..60).
        for y in 18..48 {
            for x in 28..60 {
                let i = (y * 88 + x) * 4;
                buf.pixels[i] = 255;
                buf.pixels[i + 1] = 255;
                buf.pixels[i + 2] = 255;
                buf.pixels[i + 3] = 255;
            }
        }
        let orig_nz = buf.pixels.chunks_exact(4).filter(|p| p[3] >= 16).count();
        trim_horizontal_transparent_padding(&mut buf, 2.0);
        assert_eq!(buf.width, 44);
        assert_eq!(buf.height, 66);
        let new_nz = buf.pixels.chunks_exact(4).filter(|p| p[3] >= 16).count();
        assert_eq!(new_nz, orig_nz);
    }

    #[test]
    fn control_strip_matches_detects_backdrop_change() {
        let w = 2940;
        let h = 66;
        let bare = make_orange_blue_gradient(w, h);
        let mut same_with_icon = RgbaBuffer {
            width: w,
            height: h,
            pixels: bare.pixels.clone(),
        };
        // Paint an icon inside an excluded span [900..940pt].
        for y in 0..h {
            for x in 1800..1880 {
                let i = (y * w + x) * 4;
                same_with_icon.pixels[i] = 255;
                same_with_icon.pixels[i + 1] = 255;
                same_with_icon.pixels[i + 2] = 255;
                same_with_icon.pixels[i + 3] = 255;
            }
        }
        assert!(control_strip_matches(
            &same_with_icon,
            &bare,
            &[(900.0, 940.0)],
            0.0,
            1470.0,
            2.0
        ));

        let black = RgbaBuffer {
            width: w,
            height: h,
            pixels: [0u8, 0, 0, 255].repeat(w * h),
        };
        assert!(!control_strip_matches(
            &black,
            &bare,
            &[(900.0, 940.0)],
            0.0,
            1470.0,
            2.0
        ));
    }

    #[test]
    fn strip_with_bare_ref_removes_bottom_bar_hairline() {
        let w = 88;
        let h = 66;
        let bg = make_orange_blue_gradient(w, h);
        let mut fg = RgbaBuffer {
            width: w,
            height: h,
            pixels: bg.pixels.clone(),
        };
        // Centered white P-like glyph (x in [28..60), y in [18..48)).
        for y in 18..48 {
            for x in 28..60 {
                let in_hole = (38..50).contains(&x) && (24..34).contains(&y);
                if !in_hole {
                    composite_over(&mut fg, x, y, (244, 244, 244), 1.0);
                }
            }
        }
        // Bright blue separator hairline across bottom 2 rows (y=64..66).
        for y in 64..66 {
            for x in 0..w {
                let i = (y * w + x) * 4;
                fg.pixels[i] = 30;
                fg.pixels[i + 1] = 110;
                fg.pixels[i + 2] = 250;
                fg.pixels[i + 3] = 255;
            }
        }

        strip_with_bare_ref(&mut fg, &bg);
        trim_horizontal_transparent_padding(&mut fg, 2.0);

        for y in 62..66 {
            for x in 0..fg.width {
                assert_eq!(fg.pixels[(y * fg.width + x) * 4 + 3], 0);
            }
        }
        for px in fg.pixels.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
            if px[3] >= 16 {
                let ch = px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]);
                assert!(ch <= 5, "unexpected saturated pixel chroma={ch}");
            }
        }
        assert!(fg.width < 60, "expected trimmed width < 60, got {}", fg.width);
    }

    #[test]
    fn strip_with_bare_ref_strips_status_highlight_pill_but_keeps_tailscale_dots() {
        // Case A: AntigravityHans-like 64x48 alpha=0.18 highlight capsule + solid white glyph.
        let w = 68;
        let h = 66;
        let mut bg = RgbaBuffer {
            width: w,
            height: h,
            pixels: vec![0u8; w * h * 4],
        };
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                bg.pixels[i] = 10;
                bg.pixels[i + 1] = 24;
                bg.pixels[i + 2] = 44;
                bg.pixels[i + 3] = 255;
            }
        }
        let mut hans = RgbaBuffer {
            width: w,
            height: h,
            pixels: bg.pixels.clone(),
        };
        for y in 9..57 {
            for x in 2..66 {
                composite_over(&mut hans, x, y, (244, 244, 244), 0.18);
            }
        }
        for y in 22..44 {
            for x in 24..44 {
                composite_over(&mut hans, x, y, (244, 244, 244), 1.0);
            }
        }

        strip_with_bare_ref(&mut hans, &bg);
        trim_horizontal_transparent_padding(&mut hans, 2.0);

        for px in hans.pixels.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }
        assert_eq!(hans.pixels[(14 * hans.width + 2) * 4 + 3], 0);
        let center_i = (33 * hans.width + hans.width / 2) * 4;
        assert!(hans.pixels[center_i + 3] >= 245);
        let ch = hans.pixels[center_i]
            .max(hans.pixels[center_i + 1])
            .max(hans.pixels[center_i + 2])
            - hans.pixels[center_i]
                .min(hans.pixels[center_i + 1])
                .min(hans.pixels[center_i + 2]);
        assert!(ch <= 2, "center glyph chroma={ch}");
        assert!(
            hans.width < 48,
            "expected trimmed Hans width < 48, got {}",
            hans.width
        );

        // Case B: Tailscale-like 3x3 dot grid (5 inactive alpha=0.42 + 4 active alpha=1.0).
        let tw = 44;
        let th = 66;
        let tbg = make_orange_blue_gradient(tw, th);
        let mut ts = RgbaBuffer {
            width: tw,
            height: th,
            pixels: tbg.pixels.clone(),
        };
        let dots = [
            (10, 18, 0.42),
            (20, 18, 0.42),
            (30, 18, 0.42),
            (10, 30, 1.0),
            (20, 30, 1.0),
            (30, 30, 1.0),
            (10, 42, 0.42),
            (20, 42, 1.0),
            (30, 42, 0.42),
        ];
        for (dx, dy, a) in dots {
            for y in dy..(dy + 6) {
                for x in dx..(dx + 6) {
                    composite_over(&mut ts, x, y, (244, 244, 244), a);
                }
            }
        }
        strip_with_bare_ref(&mut ts, &tbg);
        let inact_a = ts.pixels[(21 * tw + 13) * 4 + 3];
        assert!(
            (95..=125).contains(&inact_a),
            "inactive Tailscale dot stripped: alpha={inact_a}"
        );
    }

    #[test]
    fn span_has_rendered_pixels_distinguishes_visible_bar_from_hidden_bezel() {
        let w = 2940;
        let h = 66;
        let span = HorizontalSpan {
            min_x: 1119.0,
            width: 34.5,
        };
        let black_bezel = RgbaBuffer {
            width: w,
            height: h,
            pixels: [0u8, 0, 0, 255].repeat(w * h),
        };
        assert!(!span_has_rendered_pixels(&black_bezel, span, 0.0, 2.0));

        let mut visible_bar = black_bezel;
        for row_y in [22usize, 32, 42] {
            for x in 2255..2285 {
                for dy in 0..3 {
                    let i = ((row_y + dy) * w + x) * 4;
                    visible_bar.pixels[i] = 240;
                    visible_bar.pixels[i + 1] = 240;
                    visible_bar.pixels[i + 2] = 240;
                    visible_bar.pixels[i + 3] = 255;
                }
            }
        }
        assert!(span_has_rendered_pixels(&visible_bar, span, 0.0, 2.0));
    }
}
