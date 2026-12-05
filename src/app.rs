use std::cell::{Cell, RefCell};
use std::process::Command;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSEventModifierFlags,
    NSEventType, NSImage, NSMenu, NSMenuItem, NSRunningApplication, NSScreen, NSStatusBar,
    NSStatusItem, NSVariableStatusItemLength, NSWorkspace,
};
use objc2_foundation::{
    NSBundle, NSNotification, NSObject, NSObjectProtocol, NSString, NSTimer, NSUserDefaults,
};

use crate::capture;
use crate::cgs;
use crate::click::{self, ClickButton, PopupTracker};
use crate::config::{ClickStrategy, Config};
use crate::ice_bar::IceBarPanel;
use crate::menu_bar::{self, HorizontalSpan, MenuBarItem};
use crate::settings::{self, LayoutSection, LayoutSnapshot, SettingsCallbacks, SettingsController};

const MAIN_AUTOSAVE: &str = "IceRustMain";
const HIDDEN_AUTOSAVE: &str = "IceRustHidden";

struct TempShownState {
    item: MenuBarItem,
    /// Prioritized `(target_wid, right_of)` return anchors to restore `item` to its exact
    /// original hidden slot without expanding the hidden divider.
    return_anchors: Vec<(u32, bool)>,
}

/// Returns a minimal divider length wide enough to push all left items offscreen on every display
/// without allocating a giant 10,000pt Retina backing texture (~100 MB peak on macOS 26).
fn adaptive_hidden_length(mtm: MainThreadMarker) -> f64 {
    let screens = NSScreen::screens(mtm);
    let mut max_w = 1470.0_f64;
    for screen in screens {
        max_w = max_w.max(screen.frame().size.width);
    }
    (max_w + 320.0).clamp(1600.0, 4200.0)
}

pub struct AppController {
    mtm: MainThreadMarker,
    config: RefCell<Config>,
    main_item: Retained<NSStatusItem>,
    hidden_item: Retained<NSStatusItem>,
    ice_bar: RefCell<IceBarPanel>,
    /// Created on demand when Settings / Menu Bar Layout is opened; dropped immediately on close.
    settings_window: RefCell<Option<Retained<SettingsController>>>,
    /// True when `hidden_item` is expanded to hide items to its left.
    hiding_active: Cell<bool>,
    /// True while user manually expanded the menu bar to Cmd-drag icons.
    layout_edit_mode: Cell<bool>,
    /// Currently temporarily shown hidden item awaiting popup dismissal to return to its slot.
    temp_shown: RefCell<Option<TempShownState>>,
    /// One-shot timer deferring synthetic click by ~25ms after mouseUp/panel close.
    pending_click_timer: RefCell<Option<Retained<NSTimer>>>,
    /// Temporary timer waiting for a clicked hidden item's popup menu to dismiss before rehiding.
    rehide_timer: RefCell<Option<Retained<NSTimer>>>,
}

impl AppController {
    pub fn new(mtm: MainThreadMarker, config: Config) -> Rc<Self> {
        // Seed preferred positions on first launch so IceRustHidden starts directly left of IceRustMain.
        let defaults = NSUserDefaults::standardUserDefaults();
        let main_pos_key = NSString::from_str(&format!("NSStatusItem Preferred Position {MAIN_AUTOSAVE}"));
        let hidden_pos_key = NSString::from_str(&format!("NSStatusItem Preferred Position {HIDDEN_AUTOSAVE}"));
        if defaults.objectForKey(&main_pos_key).is_none() {
            defaults.setDouble_forKey(0.0, &main_pos_key);
        }
        if defaults.objectForKey(&hidden_pos_key).is_none() {
            defaults.setDouble_forKey(1.0, &hidden_pos_key);
        }

        let bar = NSStatusBar::systemStatusBar();
        let main_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        main_item.setAutosaveName(Some(&NSString::from_str(MAIN_AUTOSAVE)));

        let hidden_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        hidden_item.setAutosaveName(Some(&NSString::from_str(HIDDEN_AUTOSAVE)));

        let start_hidden = config.start_hidden;
        let controller = Rc::new(Self {
            mtm,
            config: RefCell::new(config),
            main_item,
            hidden_item,
            ice_bar: RefCell::new(IceBarPanel::new(mtm)),
            settings_window: RefCell::new(None),
            hiding_active: Cell::new(start_hidden),
            layout_edit_mode: Cell::new(false),
            temp_shown: RefCell::new(None),
            pending_click_timer: RefCell::new(None),
            rehide_timer: RefCell::new(None),
        });

        controller.configure_main_button();
        controller.apply_hidden_divider_state();
        controller
    }

    fn configure_main_button(&self) {
        if let Some(btn) = self.main_item.button(self.mtm) {
            let sym_name = NSString::from_str("line.3.horizontal.decrease");
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym_name, None) {
                img.setTemplate(true);
                btn.setImage(Some(&img));
            } else {
                btn.setTitle(&NSString::from_str("◈"));
            }
            btn.setToolTip(Some(&NSString::from_str(
                "IceRust — Left click: Ice Bar · Right click: Menu",
            )));
            let mask = objc2_app_kit::NSEventMask::LeftMouseDown
                | objc2_app_kit::NSEventMask::RightMouseUp;
            let _ = btn.sendActionOn(mask);
        }
    }

    pub fn bind_actions(&self, target: &AppDelegate) {
        if let Some(btn) = self.main_item.button(self.mtm) {
            unsafe {
                btn.setTarget(Some(target));
                btn.setAction(Some(sel!(onMainItemClicked:)));
            }
        }
        if let Some(btn) = self.hidden_item.button(self.mtm) {
            unsafe {
                btn.setTarget(Some(target));
                btn.setAction(Some(sel!(onHiddenItemClicked:)));
            }
        }
    }

    fn main_window_id(&self) -> Option<u32> {
        let btn = self.main_item.button(self.mtm)?;
        let win = btn.window()?;
        let num = win.windowNumber();
        // On macOS 26+, remote status bar windows return a 64-bit proxy ID (e.g. 0x1_0000_0000).
        (num > 0 && num <= u32::MAX as isize).then_some(num as u32)
    }

    fn hidden_window_id(&self) -> Option<u32> {
        let btn = self.hidden_item.button(self.mtm)?;
        let win = btn.window()?;
        let num = win.windowNumber();
        (num > 0 && num <= u32::MAX as isize).then_some(num as u32)
    }

    fn main_span(&self) -> Option<HorizontalSpan> {
        let btn = self.main_item.button(self.mtm)?;
        let frame = btn.window()?.frame();
        (frame.size.width > 0.0).then_some(HorizontalSpan {
            min_x: frame.origin.x,
            width: frame.size.width,
        })
    }

    fn hidden_span(&self) -> Option<HorizontalSpan> {
        let btn = self.hidden_item.button(self.mtm)?;
        let frame = btn.window()?.frame();
        (frame.size.width > 0.0).then_some(HorizontalSpan {
            min_x: frame.origin.x,
            width: frame.size.width,
        })
    }

    fn apply_hidden_divider_state(&self) {
        let hiding = self.hiding_active.get() && !self.layout_edit_mode.get();
        if hiding {
            self.hidden_item.setLength(adaptive_hidden_length(self.mtm));
            if let Some(btn) = self.hidden_item.button(self.mtm) {
                if let Some(cell) = btn.cell() {
                    cell.setEnabled(false);
                }
                btn.highlight(false);
                btn.setImage(None);
                btn.setTitle(&NSString::from_str(""));
            }
        } else {
            self.hidden_item.setLength(NSVariableStatusItemLength);
            if let Some(btn) = self.hidden_item.button(self.mtm) {
                if let Some(cell) = btn.cell() {
                    cell.setEnabled(true);
                }
                let show_div = self.config.borrow().show_divider_when_expanded
                    || self.layout_edit_mode.get();
                if show_div {
                    let sym = NSString::from_str("chevron.left");
                    if let Some(img) =
                        NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym, None)
                    {
                        img.setTemplate(true);
                        btn.setImage(Some(&img));
                    } else {
                        btn.setTitle(&NSString::from_str("‹"));
                    }
                } else {
                    btn.setImage(None);
                    btn.setTitle(&NSString::from_str(""));
                }
            }
        }
    }

    pub fn close_ice_bar(&self) {
        self.ice_bar.borrow_mut().close();
    }

    pub fn toggle_ice_bar(self: &Rc<Self>) {
        if self.ice_bar.borrow().is_open() {
            self.close_ice_bar();
            return;
        }
        self.show_ice_bar(false);
    }

    pub fn show_ice_bar(self: &Rc<Self>, preview_all_if_empty: bool) {
        let cfg = self.config.borrow().clone();
        if !cfg.use_ice_bar {
            let next = !self.hiding_active.get();
            self.hiding_active.set(next);
            self.apply_hidden_divider_state();
            return;
        }

        // If a previously clicked hidden item is still temporarily shown in the visible bar,
        // return it cleanly to its original slot first so the Ice Bar shows the complete hidden row.
        if self.temp_shown.borrow().is_some() {
            self.return_temp_shown_now();
            thread::sleep(Duration::from_millis(35));
        }

        let own_pid = std::process::id() as i32;
        let all_items = menu_bar::list_menu_bar_items(false, true);
        let main_span = self.main_span();
        let hidden_span = self.hidden_span();
        let partitioned = menu_bar::partition_items(
            &all_items,
            own_pid,
            self.main_window_id(),
            self.hidden_window_id(),
            main_span,
            hidden_span,
        );
        let screen_perm = cgs::has_screen_capture_permission();
        cgs::log_line(&format!(
            "bar open: main_span={:?} hidden_span={:?} hidden={} visible={} screen_perm={} ax_perm={}",
            main_span,
            hidden_span,
            partitioned.hidden.len(),
            partitioned.visible.len(),
            screen_perm,
            cgs::is_accessibility_trusted()
        ));

        let mut target_items = partitioned.hidden;
        let mut status_msg: Option<&str> = None;
        let mut on_message_click: Option<crate::ice_bar::ActionCallback> = None;

        if !screen_perm {
            target_items.clear();
            status_msg = Some("需要录屏权限才能显示图标 · 点击此处打开系统设置（勾选后请重启）");
            let weak_for_perm = Rc::downgrade(self);
            on_message_click = Some(Rc::new(move || {
                if let Some(ctrl) = weak_for_perm.upgrade() {
                    ctrl.close_ice_bar();
                }
                cgs::request_screen_capture_permission();
            }));
        } else if target_items.is_empty() && preview_all_if_empty {
            // Demo/preview mode: show up to 8 non-self items so user can inspect pill visuals immediately.
            let main_wid = self.main_window_id();
            let hidden_wid = self.hidden_window_id();
            target_items = all_items
                .into_iter()
                .filter(|i| {
                    i.owner_pid != own_pid
                        && main_wid != Some(i.window_id)
                        && hidden_wid != Some(i.window_id)
                        && !main_span.is_some_and(|s| s.matches_rect(i.frame))
                        && !hidden_span.is_some_and(|s| s.matches_rect(i.frame))
                        && i.frame.size.width < 1000.0
                        && i.can_be_hidden()
                })
                .take(8)
                .collect();
        } else if target_items.is_empty() {
            status_msg = Some("No hidden items · Right-click → Expand Menu Bar");
        }

        let scale = NSScreen::mainScreen(self.mtm)
            .map(|s| s.backingScaleFactor())
            .unwrap_or(2.0);
        let thickness = NSStatusBar::systemStatusBar().thickness();

        let captured = if target_items.is_empty() {
            Vec::new()
        } else {
            let mut items_cap = capture::capture_items_once(&target_items, scale, thickness);
            let mut ok_cnt = items_cap.iter().filter(|c| c.image.is_some()).count();
            let mut non_empty = capture::count_non_empty(&items_cap);

            // macOS 26 may drop backing pixels for offscreen (x < 0) menu bar windows right after
            // a Space/wallpaper switch. If every captured image came back blank transparent, briefly
            // wake the menu bar items onscreen (~45ms), re-capture a single frame, and immediately re-hide.
            if ok_cnt > 0 && non_empty == 0 && self.hiding_active.get() && !self.layout_edit_mode.get() {
                cgs::log_line(
                    "capture returned 0 non-empty offscreen items; briefly waking menu bar to re-capture",
                );
                self.hiding_active.set(false);
                self.apply_hidden_divider_state();
                thread::sleep(Duration::from_millis(50));
                items_cap = capture::capture_items_once(&target_items, scale, thickness);
                ok_cnt = items_cap.iter().filter(|c| c.image.is_some()).count();
                non_empty = capture::count_non_empty(&items_cap);
                self.hiding_active.set(true);
                self.apply_hidden_divider_state();
                cgs::log_line(&format!(
                    "re-capture after wake: ok={ok_cnt}/{} non_empty={non_empty}",
                    items_cap.len()
                ));
            }

            if ok_cnt == 0 {
                status_msg = Some("抓图返回为空 · 请在「录屏与系统录音」重新勾选 IceRust 后重启");
                let weak_for_perm = Rc::downgrade(self);
                on_message_click = Some(Rc::new(move || {
                    if let Some(ctrl) = weak_for_perm.upgrade() {
                        ctrl.close_ice_bar();
                    }
                    cgs::request_screen_capture_permission();
                }));
                Vec::new()
            } else {
                if cfg.appearance.auto_invert_dark_icons {
                    capture::adapt_dark_icons_for_dark_pill(&mut items_cap);
                }
                items_cap
            }
        };

        let weak_self = Rc::downgrade(self);
        let on_item_click: crate::ice_bar::ItemClickCallback = Rc::new(move |item, button| {
            if let Some(ctrl) = weak_self.upgrade() {
                ctrl.handle_ice_bar_item_click(item, button);
            }
        });

        let weak_dismiss = Rc::downgrade(self);
        let on_dismiss: crate::ice_bar::DismissCallback = Rc::new(move || {
            if let Some(ctrl) = weak_dismiss.upgrade() {
                ctrl.close_ice_bar();
            }
        });

        let anchor_mid_x = main_span.map(HorizontalSpan::mid_x).or_else(|| {
            self.main_window_id()
                .and_then(cgs::window_frame)
                .map(|r| r.origin.x + r.size.width / 2.0)
        });

        self.ice_bar.borrow_mut().show(
            self.mtm,
            captured,
            &cfg,
            anchor_mid_x,
            status_msg,
            on_message_click,
            on_item_click,
            on_dismiss,
        );
    }

    pub fn return_temp_shown_now(&self) {
        if let Some(old) = self.rehide_timer.borrow_mut().take() {
            old.invalidate();
        }
        let Some(state) = self.temp_shown.borrow_mut().take() else {
            return;
        };

        let is_hidden_now = |wid: u32| {
            let cur_hidden_min_x = self.hidden_span().map(|s| s.min_x).unwrap_or(0.0);
            cgs::window_frame(wid)
                .map(|f| f.origin.x + f.size.width <= cur_hidden_min_x + 2.0 || f.origin.x < 0.0)
                .unwrap_or(true)
        };

        if is_hidden_now(state.item.window_id) {
            return;
        }

        for &(anchor_wid, right_of) in &state.return_anchors {
            if cgs::window_frame(anchor_wid).is_none() {
                continue;
            }
            if click::move_item_relative(&state.item, anchor_wid, right_of).is_ok()
                && is_hidden_now(state.item.window_id)
            {
                cgs::log_line(&format!(
                    "temp_move return ok: wid={} via anchor={} right_of={}",
                    state.item.window_id, anchor_wid, right_of
                ));
                return;
            }
        }

        // Last-resort lookup of the live IceRustHidden divider window ID.
        let all = menu_bar::list_menu_bar_items(false, true);
        if let Some(hwid) = menu_bar::find_control_window_id(
            &all,
            self.hidden_window_id(),
            self.hidden_span(),
            HIDDEN_AUTOSAVE,
        ) {
            let _ = click::move_item_relative(&state.item, hwid, false);
        }
    }

    fn handle_ice_bar_item_click(self: &Rc<Self>, item: MenuBarItem, button: ClickButton) {
        // Release Ice Bar image buffers immediately before clicking through.
        self.close_ice_bar();

        if let Some(old) = self.pending_click_timer.borrow_mut().take() {
            old.invalidate();
        }

        // Wait 25ms on the main run loop so physical mouseUp finishes settling and the Ice Bar
        // panel has completely ordered out before posting synthetic move/click events.
        let weak_self = Rc::downgrade(self);
        let blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
            if let Some(ctrl) = weak_self.upgrade() {
                ctrl.pending_click_timer.borrow_mut().take();
                ctrl.perform_ice_bar_item_click(item.clone(), button);
            }
        });
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.025, false, &blk)
        };
        *self.pending_click_timer.borrow_mut() = Some(timer);
    }

    fn perform_ice_bar_item_click(self: &Rc<Self>, item: MenuBarItem, button: ClickButton) {
        if !cgs::is_accessibility_trusted() {
            cgs::log_line(&format!(
                "Accessibility permission required to forward clicks to '{}'",
                item.display_name
            ));
        }

        let strategy = self.config.borrow().click_strategy;
        let rehide_secs = self.config.borrow().temp_show_rehide_secs.clamp(2.0, 30.0);

        // If item is already visibly positioned on the main display, click it directly.
        let display = cgs::main_display_bounds();
        if let Some(live_frame) = cgs::window_frame(item.window_id) {
            if live_frame.origin.x >= display.origin.x
                && live_frame.origin.x + live_frame.size.width
                    <= display.origin.x + display.size.width + 2.0
            {
                let _ = click::click_item_at_current_frame(&item, button);
                return;
            }
        }

        match strategy {
            ClickStrategy::ExpandClick => {
                self.expand_and_click_item(item, button, rehide_secs);
            }
            ClickStrategy::TempMove => {
                if !self.temp_move_and_click_item(item.clone(), button, rehide_secs) {
                    self.expand_and_click_item(item, button, rehide_secs);
                }
            }
        }
    }

    /// Moves ONLY the clicked hidden item into the visible section (immediately next to `≡`),
    /// leaving the hidden divider expanded so none of the other hidden items bounce back to the
    /// top menu bar. Returns `false` if moving failed so the caller can fall back to ExpandClick.
    fn temp_move_and_click_item(
        self: &Rc<Self>,
        item: MenuBarItem,
        button: ClickButton,
        rehide_secs: f64,
    ) -> bool {
        if !item.is_movable() {
            return false;
        }
        if self.temp_shown.borrow().is_some() {
            self.return_temp_shown_now();
            thread::sleep(Duration::from_millis(35));
        }

        let own_pid = std::process::id() as i32;
        let display = cgs::main_display_bounds();
        let all = menu_bar::list_menu_bar_items(false, true);
        let main_span = self.main_span();
        let hidden_span = self.hidden_span();
        let main_wid = menu_bar::find_control_window_id(
            &all,
            self.main_window_id(),
            main_span,
            MAIN_AUTOSAVE,
        );
        let hidden_wid = menu_bar::find_control_window_id(
            &all,
            self.hidden_window_id(),
            hidden_span,
            HIDDEN_AUTOSAVE,
        );
        let part = menu_bar::partition_items(
            &all,
            own_pid,
            self.main_window_id(),
            self.hidden_window_id(),
            main_span,
            hidden_span,
        );

        let fresh_item = part
            .hidden
            .iter()
            .find(|i| i.window_id == item.window_id)
            .cloned()
            .or_else(|| all.iter().find(|i| i.window_id == item.window_id).cloned())
            .unwrap_or(item);

        // Build exact-position return anchor chain before moving the item out.
        let mut return_anchors: Vec<(u32, bool)> = Vec::with_capacity(3);
        if let Some(pos) = part
            .hidden
            .iter()
            .position(|i| i.window_id == fresh_item.window_id)
        {
            if pos + 1 < part.hidden.len() {
                return_anchors.push((part.hidden[pos + 1].window_id, false));
            }
            if pos > 0 {
                return_anchors.push((part.hidden[pos - 1].window_id, true));
            }
        }
        if let Some(hwid) = hidden_wid {
            return_anchors.push((hwid, false));
        }

        // Pick an onscreen anchor right next to IceRustMain (`≡`), ensuring clearance to the right
        // of the center notch on MacBook displays.
        let notch_right_x = display.origin.x + display.size.width * 0.5 + 110.0;
        let target_anchor: Option<(u32, bool)> = main_wid
            .filter(|&mwid| {
                cgs::window_frame(mwid)
                    .map(|f| f.origin.x - fresh_item.frame.size.width > notch_right_x)
                    .unwrap_or(true)
            })
            .map(|mwid| (mwid, false))
            .or_else(|| {
                part.visible
                    .iter()
                    .find(|i| {
                        i.frame.origin.x >= display.origin.x
                            && i.frame.origin.x - fresh_item.frame.size.width > notch_right_x
                    })
                    .map(|i| (i.window_id, false))
            })
            .or_else(|| main_wid.map(|mwid| (mwid, false)))
            .or_else(|| {
                part.visible
                    .iter()
                    .find(|i| i.frame.origin.x >= display.origin.x)
                    .map(|i| (i.window_id, false))
            });

        let Some((anchor_wid, anchor_right_of)) = target_anchor else {
            cgs::log_line("temp_move: no visible anchor found; falling back to ExpandClick");
            return false;
        };

        if let Err(err) = click::move_item_relative(&fresh_item, anchor_wid, anchor_right_of) {
            cgs::log_line(&format!("temp_move show failed: {err}; falling back to ExpandClick"));
            return false;
        }

        // Verify the item actually arrived onscreen before clicking.
        let onscreen = cgs::window_frame(fresh_item.window_id)
            .map(|f| {
                f.origin.x >= display.origin.x
                    && f.origin.x + f.size.width <= display.origin.x + display.size.width + 2.0
            })
            .unwrap_or(false);
        if !onscreen {
            cgs::log_line(&format!(
                "temp_move wid={} remained offscreen after move; falling back to ExpandClick",
                fresh_item.window_id
            ));
            return false;
        }

        // Snapshot on-screen windows AFTER moving and BEFORE clicking so popup detection ignores
        // the status bar windows that shifted during the move.
        let tracker = PopupTracker::capture_baseline(own_pid);
        if let Err(err) = click::click_item_at_current_frame(&fresh_item, button) {
            cgs::log_line(&format!("temp_move click failed: {err}"));
        }

        *self.temp_shown.borrow_mut() = Some(TempShownState {
            item: fresh_item,
            return_anchors,
        });
        self.schedule_rehide_after_popup(tracker, rehide_secs, true);
        true
    }

    fn expand_and_click_item(self: &Rc<Self>, item: MenuBarItem, button: ClickButton, rehide_secs: f64) {
        let was_hiding = self.hiding_active.get();
        let own_pid = std::process::id() as i32;

        if was_hiding {
            self.hiding_active.set(false);
            self.apply_hidden_divider_state();
            thread::sleep(Duration::from_millis(45));
        }

        let tracker = PopupTracker::capture_baseline(own_pid);
        if let Err(err) = click::click_item_at_current_frame(&item, button) {
            cgs::log_line(&format!("click forwarding failed: {err}"));
        }

        if was_hiding && !self.layout_edit_mode.get() {
            self.schedule_rehide_after_popup(tracker, rehide_secs, false);
        }
    }

    fn schedule_rehide_after_popup(
        self: &Rc<Self>,
        tracker: PopupTracker,
        rehide_secs: f64,
        is_temp_move: bool,
    ) {
        if let Some(old) = self.rehide_timer.borrow_mut().take() {
            old.invalidate();
        }
        let start = Instant::now();
        let tracker = RefCell::new(tracker);
        let closed_ticks = Cell::new(0u8);
        let no_popup_wait = rehide_secs.clamp(2.2, 4.0);
        let weak_self = Rc::downgrade(self);

        let block = RcBlock::new(move |timer_ptr: std::ptr::NonNull<NSTimer>| {
            let timer = unsafe { timer_ptr.as_ref() };
            let Some(ctrl) = weak_self.upgrade() else {
                timer.invalidate();
                return;
            };
            let elapsed = start.elapsed().as_secs_f64();
            let mouse_down = cgs::any_mouse_button_down();
            let (saw_popup, popup_open) = {
                let mut tr = tracker.borrow_mut();
                let open = tr.is_popup_open();
                (tr.saw_popup(), open)
            };

            let should_finish = if mouse_down {
                closed_ticks.set(0);
                false
            } else if saw_popup {
                if popup_open {
                    closed_ticks.set(0);
                    elapsed >= 300.0
                } else {
                    let ticks = closed_ticks.get().saturating_add(1);
                    closed_ticks.set(ticks);
                    ticks >= 2
                }
            } else {
                elapsed >= no_popup_wait
            };

            if should_finish {
                timer.invalidate();
                ctrl.rehide_timer.borrow_mut().take();
                if is_temp_move {
                    ctrl.return_temp_shown_now();
                } else if !ctrl.layout_edit_mode.get() {
                    ctrl.hiding_active.set(true);
                    ctrl.apply_hidden_divider_state();
                }
            }
        });

        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.20, true, &block) };
        *self.rehide_timer.borrow_mut() = Some(timer);
    }

    pub fn toggle_layout_edit_mode(&self) {
        self.close_ice_bar();
        self.return_temp_shown_now();
        let next = !self.layout_edit_mode.get();
        self.layout_edit_mode.set(next);
        if !next {
            self.hiding_active.set(true);
        }
        self.apply_hidden_divider_state();
    }

    pub fn reload_config(&self) {
        let cfg = Config::load_or_default();
        *self.config.borrow_mut() = cfg;
        self.apply_hidden_divider_state();
    }

    pub fn update_config(&self, cfg: Config) {
        *self.config.borrow_mut() = cfg;
        self.apply_hidden_divider_state();
    }

    pub fn fetch_layout_snapshot(&self) -> LayoutSnapshot {
        let own_pid = std::process::id() as i32;
        let all_items = menu_bar::list_menu_bar_items(false, true);
        let part = menu_bar::partition_items(
            &all_items,
            own_pid,
            self.main_window_id(),
            self.hidden_window_id(),
            self.main_span(),
            self.hidden_span(),
        );
        let auto_invert = self.config.borrow().appearance.auto_invert_dark_icons;
        let snap =
            settings::capture_layout_snapshot(self.mtm, &part.visible, &part.hidden, auto_invert);

        if snap.screen_perm
            && !part.hidden.is_empty()
            && capture::count_non_empty(&snap.hidden) == 0
            && self.hiding_active.get()
            && !self.layout_edit_mode.get()
        {
            cgs::log_line("layout snapshot got 0 non-empty hidden items; briefly waking menu bar");
            self.hiding_active.set(false);
            self.apply_hidden_divider_state();
            thread::sleep(Duration::from_millis(50));
            let woken = settings::capture_layout_snapshot(
                self.mtm,
                &part.visible,
                &part.hidden,
                auto_invert,
            );
            self.hiding_active.set(true);
            self.apply_hidden_divider_state();
            return woken;
        }
        snap
    }

    pub fn reorder_menu_bar_item(
        &self,
        item: MenuBarItem,
        target_section: LayoutSection,
        target_index: usize,
    ) -> Result<String, String> {
        if !cgs::is_accessibility_trusted() {
            return Err("请先在「系统设置 → 辅助功能」勾选 IceRust 并重启".to_string());
        }
        if !item.is_movable() {
            return Err(format!("「{}」为系统固定项，不可移动", item.display_name));
        }

        // Briefly shrink the hidden divider so both sections sit at compact coordinates
        // and WindowServer reliably accepts Command-drag positioning on macOS 26.
        let was_hiding = self.hiding_active.get() && !self.layout_edit_mode.get();
        if was_hiding {
            self.hiding_active.set(false);
            self.apply_hidden_divider_state();
            thread::sleep(Duration::from_millis(60));
        }

        let move_result = (|| -> Result<String, String> {
            let own_pid = std::process::id() as i32;
            let all = menu_bar::list_menu_bar_items(false, true);
            let main_span = self.main_span();
            let hidden_span = self.hidden_span();
            let hidden_wid = menu_bar::find_control_window_id(
                &all,
                self.hidden_window_id(),
                hidden_span,
                HIDDEN_AUTOSAVE,
            );
            let part = menu_bar::partition_items(
                &all,
                own_pid,
                self.main_window_id(),
                self.hidden_window_id(),
                main_span,
                hidden_span,
            );

            let fresh_item = all
                .iter()
                .find(|i| i.window_id == item.window_id)
                .cloned()
                .unwrap_or(item);

            let (anchor_wid, right_of): (u32, bool) = match target_section {
                LayoutSection::Visible => {
                    let others: Vec<&MenuBarItem> = part
                        .visible
                        .iter()
                        .filter(|i| i.window_id != fresh_item.window_id)
                        .collect();
                    if target_index < others.len() {
                        (others[target_index].window_id, false)
                    } else if let Some(last_movable) = others.iter().rev().find(|i| i.is_movable()) {
                        (last_movable.window_id, true)
                    } else if let Some(hwid) = hidden_wid {
                        (hwid, true)
                    } else if let Some(first) = others.first() {
                        (first.window_id, false)
                    } else {
                        return Err("未找到常显区参考锚点窗口".to_string());
                    }
                }
                LayoutSection::Hidden => {
                    let others: Vec<&MenuBarItem> = part
                        .hidden
                        .iter()
                        .filter(|i| i.window_id != fresh_item.window_id)
                        .collect();
                    if target_index < others.len() {
                        (others[target_index].window_id, false)
                    } else if let Some(hwid) = hidden_wid {
                        (hwid, false)
                    } else if let Some(last) = others.last() {
                        (last.window_id, true)
                    } else {
                        return Err("未找到隐藏分隔符锚点窗口".to_string());
                    }
                }
            };

            click::move_item_relative(&fresh_item, anchor_wid, right_of)?;
            thread::sleep(Duration::from_millis(60));
            let sec_name = match target_section {
                LayoutSection::Visible => "常显区",
                LayoutSection::Hidden => "隐藏区",
            };
            Ok(format!("已将图标移动至{sec_name}"))
        })();

        if was_hiding {
            self.hiding_active.set(true);
            self.apply_hidden_divider_state();
            thread::sleep(Duration::from_millis(45));
        }

        move_result
    }

    pub fn close_settings(&self) {
        let win_ctrl = self.settings_window.borrow().clone();
        if let Some(win_ctrl) = win_ctrl {
            win_ctrl.close_window();
        }
    }

    pub fn open_settings(self: &Rc<Self>) {
        self.close_ice_bar();
        self.return_temp_shown_now();
        let existing = self.settings_window.borrow().clone();
        if let Some(existing) = existing {
            existing.bring_to_front(self.mtm);
            return;
        }

        let weak_fetch = Rc::downgrade(self);
        let weak_move = Rc::downgrade(self);
        let weak_get = Rc::downgrade(self);
        let weak_upd = Rc::downgrade(self);
        let weak_close = Rc::downgrade(self);

        let callbacks = SettingsCallbacks {
            fetch_snapshot: Rc::new(move || {
                weak_fetch
                    .upgrade()
                    .map(|c| c.fetch_layout_snapshot())
                    .unwrap_or(LayoutSnapshot {
                        visible: Vec::new(),
                        hidden: Vec::new(),
                        screen_perm: false,
                        ax_perm: false,
                    })
            }),
            move_item: Rc::new(move |item, sec, idx| {
                let Some(ctrl) = weak_move.upgrade() else {
                    return Err("controller dropped".to_string());
                };
                ctrl.reorder_menu_bar_item(item, sec, idx)
            }),
            get_config: Rc::new(move || {
                weak_get
                    .upgrade()
                    .map(|c| c.config.borrow().clone())
                    .unwrap_or_default()
            }),
            update_config: Rc::new(move |cfg| {
                if let Some(ctrl) = weak_upd.upgrade() {
                    ctrl.update_config(cfg);
                }
            }),
            on_closed: Rc::new(move || {
                if let Some(ctrl) = weak_close.upgrade() {
                    *ctrl.settings_window.borrow_mut() = None;
                }
            }),
        };

        let win_ctrl = SettingsController::open(self.mtm, callbacks);
        *self.settings_window.borrow_mut() = Some(win_ctrl);
    }

    pub fn build_context_menu(&self, target: &AppDelegate) -> Retained<NSMenu> {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(self.mtm), &NSString::from_str("IceRust"));

        let add_item = |title: &str, action: objc2::runtime::Sel, key: &str, checked: bool| {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(self.mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            };
            unsafe { item.setTarget(Some(target)) };
            if checked {
                item.setState(1);
            }
            menu.addItem(&item);
        };

        add_item(
            "Settings & Menu Bar Layout…",
            sel!(onMenuOpenSettings:),
            ",",
            false,
        );

        menu.addItem(&NSMenuItem::separatorItem(self.mtm));

        let bar_title = if self.ice_bar.borrow().is_open() {
            "Hide Ice Bar"
        } else {
            "Show Ice Bar"
        };
        add_item(bar_title, sel!(onMenuToggleBar:), "", false);
        add_item(
            "Expand Menu Bar (⌘-Drag Layout)",
            sel!(onMenuToggleLayout:),
            "",
            self.layout_edit_mode.get(),
        );
        add_item("Preview Pill (Sample Icons)", sel!(onMenuPreviewBar:), "", false);

        menu.addItem(&NSMenuItem::separatorItem(self.mtm));

        add_item("Open Config File…", sel!(onMenuOpenConfig:), "", false);
        add_item("Reload Config", sel!(onMenuReloadConfig:), "r", false);

        if !cgs::has_screen_capture_permission() {
            add_item(
                "Request Screen Recording Permission…",
                sel!(onMenuRequestScreenPerm:),
                "",
                false,
            );
        }
        if !cgs::is_accessibility_trusted() {
            add_item(
                "Request Accessibility Permission…",
                sel!(onMenuRequestAxPerm:),
                "",
                false,
            );
        }

        menu.addItem(&NSMenuItem::separatorItem(self.mtm));

        let quit = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm),
                &NSString::from_str("Quit IceRust"),
                Some(sel!(onMenuQuit:)),
                &NSString::from_str("q"),
            )
        };
        unsafe { quit.setTarget(Some(target)) };
        menu.addItem(&quit);

        menu
    }

    pub fn show_context_menu(&self, target: &AppDelegate) {
        self.close_ice_bar();
        let menu = self.build_context_menu(target);
        self.main_item.setMenu(Some(&menu));
        if let Some(btn) = self.main_item.button(self.mtm) {
            unsafe { btn.performClick(None) };
        }
        self.main_item.setMenu(None);
    }
}

pub struct RunOptions {
    pub demo_mode: bool,
    pub open_settings: bool,
    pub no_hide: bool,
    pub bench_cycle: bool,
}

pub struct AppDelegateIvars {
    controller: RefCell<Option<Rc<AppController>>>,
    options: Cell<(bool, bool, bool, bool)>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IceRustAppDelegate"]
    #[ivars = AppDelegateIvars]
    pub struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn application_did_finish_launching(&self, _notification: &NSNotification) {
            let mtm = MainThreadMarker::from(self);
            let (demo_mode, open_settings, no_hide, bench_cycle) = self.ivars().options.get();
            let mut cfg = Config::load_or_default();
            if no_hide {
                cfg.start_hidden = false;
            }
            let ctrl = AppController::new(mtm, cfg);
            ctrl.bind_actions(self);

            // Close Ice Bar automatically when active space changes.
            let ws_nc = NSWorkspace::sharedWorkspace().notificationCenter();
            unsafe {
                ws_nc.addObserver_selector_name_object(
                    self,
                    sel!(onActiveSpaceChanged:),
                    Some(objc2_app_kit::NSWorkspaceActiveSpaceDidChangeNotification),
                    None,
                );
            }

            if bench_cycle {
                eprintln!("[bench] phase=idle pid={}", std::process::id());
                let ctrl_open = ctrl.clone();
                let open_blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_open.show_ice_bar(true);
                    eprintln!("[bench] phase=open pid={}", std::process::id());
                });
                let _t1 = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(2.0, false, &open_blk)
                };

                let ctrl_close = ctrl.clone();
                let close_blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_close.close_ice_bar();
                    eprintln!("[bench] phase=closed pid={}", std::process::id());
                });
                let _t2 = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(5.0, false, &close_blk)
                };

                let ctrl_settings_open = ctrl.clone();
                let s_open_blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_settings_open.open_settings();
                    eprintln!("[bench] phase=settings_open pid={}", std::process::id());
                });
                let _t3 = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(7.5, false, &s_open_blk)
                };

                let ctrl_settings_close = ctrl.clone();
                let s_close_blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_settings_close.close_settings();
                    eprintln!("[bench] phase=settings_closed pid={}", std::process::id());
                });
                let _t4 = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(10.0, false, &s_close_blk)
                };

                let quit_blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    eprintln!("[bench] phase=done pid={}", std::process::id());
                    if let Some(m) = MainThreadMarker::new() {
                        NSApplication::sharedApplication(m).terminate(None);
                    }
                });
                let _t5 = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(13.0, false, &quit_blk)
                };
            } else if open_settings {
                let ctrl_s = ctrl.clone();
                let blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_s.open_settings();
                });
                let _t = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.25, false, &blk)
                };
            } else if demo_mode {
                let ctrl_d = ctrl.clone();
                let blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                    ctrl_d.show_ice_bar(true);
                });
                let _t = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.25, false, &blk)
                };
            }
            *self.ivars().controller.borrow_mut() = Some(ctrl);
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.close_ice_bar();
                ctrl.return_temp_shown_now();
            }
        }
    }

    impl AppDelegate {
        #[unsafe(method(onMainItemClicked:))]
        fn on_main_item_clicked(&self, _sender: Option<&AnyObject>) {
            let mtm = MainThreadMarker::from(self);
            let Some(ctrl) = self.ivars().controller.borrow().clone() else {
                return;
            };
            let app = NSApplication::sharedApplication(mtm);
            let Some(event) = app.currentEvent() else {
                ctrl.toggle_ice_bar();
                return;
            };
            let etype = event.r#type();
            let mods = event.modifierFlags();
            if etype == NSEventType::RightMouseUp
                || etype == NSEventType::RightMouseDown
                || mods.contains(NSEventModifierFlags::Control)
            {
                ctrl.show_context_menu(self);
            } else {
                ctrl.toggle_ice_bar();
            }
        }

        #[unsafe(method(onHiddenItemClicked:))]
        fn on_hidden_item_clicked(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.toggle_layout_edit_mode();
            }
        }

        #[unsafe(method(onActiveSpaceChanged:))]
        fn on_active_space_changed(&self, _note: &NSNotification) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.close_ice_bar();
                // If we cold-started inside a fullscreen Space with no cached icons yet,
                // warm up the lightweight disk snapshot once as soon as the user enters a desktop Space.
                if !cgs::is_active_space_fullscreen()
                    && !capture::has_cached_icons()
                    && cgs::has_screen_capture_permission()
                {
                    let ctrl_warm = ctrl.clone();
                    let blk = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
                        if !cgs::is_active_space_fullscreen() {
                            let _ = ctrl_warm.fetch_layout_snapshot();
                            let win_ctrl = ctrl_warm.settings_window.borrow().clone();
                            if let Some(wc) = win_ctrl {
                                wc.refresh_layout(None);
                            }
                        }
                    });
                    let _t = unsafe {
                        NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.45, false, &blk)
                    };
                }
            }
        }

        #[unsafe(method(onMenuOpenSettings:))]
        fn on_menu_open_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.open_settings();
            }
        }

        #[unsafe(method(onMenuToggleBar:))]
        fn on_menu_toggle_bar(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.toggle_ice_bar();
            }
        }

        #[unsafe(method(onMenuToggleLayout:))]
        fn on_menu_toggle_layout(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.toggle_layout_edit_mode();
            }
        }

        #[unsafe(method(onMenuPreviewBar:))]
        fn on_menu_preview_bar(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.show_ice_bar(true);
            }
        }

        #[unsafe(method(onMenuOpenConfig:))]
        fn on_menu_open_config(&self, _sender: Option<&AnyObject>) {
            if let Some(path) = Config::ensure_default_file() {
                let _ = Command::new("open").arg(path).spawn();
            }
        }

        #[unsafe(method(onMenuReloadConfig:))]
        fn on_menu_reload_config(&self, _sender: Option<&AnyObject>) {
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.reload_config();
            }
        }

        #[unsafe(method(onMenuRequestScreenPerm:))]
        fn on_menu_request_screen_perm(&self, _sender: Option<&AnyObject>) {
            cgs::request_screen_capture_permission();
        }

        #[unsafe(method(onMenuRequestAxPerm:))]
        fn on_menu_request_ax_perm(&self, _sender: Option<&AnyObject>) {
            cgs::request_accessibility_permission();
        }

        #[unsafe(method(onMenuQuit:))]
        fn on_menu_quit(&self, _sender: Option<&AnyObject>) {
            let mtm = MainThreadMarker::from(self);
            if let Some(ctrl) = self.ivars().controller.borrow().clone() {
                ctrl.close_ice_bar();
                ctrl.return_temp_shown_now();
            }
            NSApplication::sharedApplication(mtm).terminate(None);
        }
    }
);

impl AppDelegate {
    pub fn new(mtm: MainThreadMarker, opts: RunOptions) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AppDelegateIvars {
            controller: RefCell::new(None),
            options: Cell::new((
                opts.demo_mode,
                opts.open_settings,
                opts.no_hide,
                opts.bench_cycle,
            )),
        });
        unsafe { msg_send![super(this), init] }
    }
}

fn ensure_single_instance() -> bool {
    let my_pid = std::process::id() as i32;
    let bundle_id = NSBundle::mainBundle()
        .bundleIdentifier()
        .unwrap_or_else(|| NSString::from_str("dev.wstki.IceRust"));
    let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id);
    for app in running {
        if app.processIdentifier() != my_pid {
            eprintln!(
                "[ice-rust] another instance (pid={}) is already running; exiting.",
                app.processIdentifier()
            );
            return false;
        }
    }
    true
}

pub fn run_app(opts: RunOptions) {
    if !opts.bench_cycle && !ensure_single_instance() {
        return;
    }
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let delegate = AppDelegate::new(mtm, opts);
    app.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*delegate)));
    app.run();
    // Keep delegate alive for the entire run loop.
    let _ = Bool::YES;
    drop(delegate);
}
