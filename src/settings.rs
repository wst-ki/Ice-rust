use std::cell::{Cell, RefCell};
use std::process::Command;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSColor, NSEvent, NSFont, NSImage,
    NSImageScaling, NSImageView, NSMenu, NSMenuItem, NSPopUpButton, NSScreen, NSSlider,
    NSStatusBar, NSTabView, NSTabViewItem, NSTextField, NSView, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use objc2_quartz_core::kCACornerCurveContinuous;

use crate::capture::{self, CapturedItem};
use crate::cgs;
use crate::config::{self, BarLocation, ClickStrategy, Config};
use crate::macos27;
use crate::menu_bar::{self, MenuBarItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutSection {
    Visible,
    Hidden,
}

pub struct LayoutSnapshot {
    pub visible: Vec<CapturedItem>,
    pub hidden: Vec<CapturedItem>,
    pub screen_perm: bool,
    pub ax_perm: bool,
    pub is_macos27: bool,
}

pub struct SettingsCallbacks {
    pub fetch_snapshot: Rc<dyn Fn() -> LayoutSnapshot>,
    pub move_item: Rc<dyn Fn(MenuBarItem, LayoutSection, usize) -> Result<String, String>>,
    pub get_config: Rc<dyn Fn() -> Config>,
    pub update_config: Rc<dyn Fn(Config)>,
    pub on_closed: Rc<dyn Fn()>,
}

#[derive(Clone)]
struct PlacedTile {
    section: LayoutSection,
    index: usize,
    rect: NSRect,
    item: MenuBarItem,
    point_size: CGSize,
    /// Kept in view hierarchy; we re-use its NSImage for drag ghost preview.
    image: Option<Retained<NSImage>>,
}

struct DragState {
    tile: PlacedTile,
    start_pt: NSPoint,
    dragging: bool,
    ghost: Option<Retained<NSView>>,
    drop_target: Option<(LayoutSection, usize, NSRect)>,
}

struct LayoutBoardIvars {
    visible_slot_rect: Cell<NSRect>,
    hidden_slot_rect: Cell<NSRect>,
    tiles: RefCell<Vec<PlacedTile>>,
    drag: RefCell<Option<DragState>>,
    indicator: RefCell<Option<Retained<NSView>>>,
    status_label: RefCell<Option<Retained<NSTextField>>>,
    callbacks: RefCell<Option<Rc<SettingsCallbacks>>>,
    on_request_refresh: RefCell<Option<Rc<dyn Fn(Option<String>)>>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "IceRustLayoutBoardView"]
    #[ivars = LayoutBoardIvars]
    struct LayoutBoardView;

    impl LayoutBoardView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> Bool {
            Bool::YES
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> Bool {
            Bool::YES
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let hit = self
                .ivars()
                .tiles
                .borrow()
                .iter()
                .find(|t| point_in_rect(pt, t.rect))
                .cloned();
            if let Some(tile) = hit {
                if !tile.item.is_movable() {
                    let msg = if tile.item.ax_no_bundle_id {
                        format!(
                            "「{}」无 Bundle ID，隐藏期间会被 macOS 27 自动收起",
                            tile.item.display_name
                        )
                    } else {
                        format!("「{}」为 macOS 系统固定项，不可移动", tile.item.display_name)
                    };
                    self.set_status(&msg);
                    return;
                }
                *self.ivars().drag.borrow_mut() = Some(DragState {
                    tile,
                    start_pt: pt,
                    dragging: false,
                    ghost: None,
                    drop_target: None,
                });
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let mut drag_ref = self.ivars().drag.borrow_mut();
            let Some(state) = drag_ref.as_mut() else {
                return;
            };
            let dist = ((pt.x - state.start_pt.x).powi(2) + (pt.y - state.start_pt.y).powi(2)).sqrt();
            if !state.dragging && dist < 5.0 {
                return;
            }
            if !state.dragging {
                state.dragging = true;
                let ghost = make_drag_ghost(mtm, &state.tile);
                self.addSubview(&ghost);
                state.ghost = Some(ghost);
            }
            if let Some(ref ghost) = state.ghost {
                let gs = ghost.frame().size;
                ghost.setFrameOrigin(NSPoint::new(pt.x - gs.width / 2.0, pt.y - gs.height / 2.0));
            }
            let target = self.compute_drop_target(pt, state.tile.item.window_id);
            self.update_indicator(mtm, target.as_ref().map(|(_, _, r)| *r));
            state.drop_target = target;
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let drag = self.ivars().drag.borrow_mut().take();
            self.hide_indicator();
            let Some(state) = drag else {
                return;
            };
            if let Some(ghost) = state.ghost {
                ghost.removeFromSuperview();
            }

            if !state.dragging {
                // Short click opens a compact quick-move context menu for accessibility / trackpad ease.
                self.show_quick_move_menu(&state.tile, event);
                return;
            }

            let Some((target_sec, target_idx, _)) = state.drop_target else {
                return;
            };
            if target_sec == state.tile.section && target_idx == state.tile.index {
                return;
            }
            self.perform_move(state.tile.item, target_sec, target_idx);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let hit = self
                .ivars()
                .tiles
                .borrow()
                .iter()
                .find(|t| point_in_rect(pt, t.rect))
                .cloned();
            if let Some(tile) = hit {
                if !tile.item.is_movable() {
                    let msg = if tile.item.ax_no_bundle_id {
                        format!(
                            "「{}」无 Bundle ID，隐藏期间会被 macOS 27 自动收起",
                            tile.item.display_name
                        )
                    } else {
                        format!("「{}」为 macOS 系统固定项，不可移动", tile.item.display_name)
                    };
                    self.set_status(&msg);
                    return;
                }
                self.show_quick_move_menu(&tile, event);
            }
        }

        #[unsafe(method(onQuickMoveAction:))]
        fn on_quick_move_action(&self, sender: Option<&NSMenuItem>) {
            let Some(mi) = sender else {
                return;
            };
            let tag = mi.tag();
            // Encoded as: section_bit (0=Visible, 1=Hidden) * 100000 + target_idx * 1000 + tile_idx
            if tag < 0 {
                return;
            }
            let raw = tag as usize;
            let tile_idx = raw % 1000;
            let target_idx = (raw / 1000) % 100;
            let target_sec = if (raw / 100_000) == 0 {
                LayoutSection::Visible
            } else {
                LayoutSection::Hidden
            };
            let tile = self.ivars().tiles.borrow().get(tile_idx).cloned();
            if let Some(t) = tile {
                self.perform_move(t.item, target_sec, target_idx);
            }
        }
    }
);

impl LayoutBoardView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        callbacks: Rc<SettingsCallbacks>,
        on_request_refresh: Rc<dyn Fn(Option<String>)>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(LayoutBoardIvars {
            visible_slot_rect: Cell::new(NSRect::ZERO),
            hidden_slot_rect: Cell::new(NSRect::ZERO),
            tiles: RefCell::new(Vec::new()),
            drag: RefCell::new(None),
            indicator: RefCell::new(None),
            status_label: RefCell::new(None),
            callbacks: RefCell::new(Some(callbacks)),
            on_request_refresh: RefCell::new(Some(on_request_refresh)),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_status(&self, msg: &str) {
        if let Some(ref lbl) = *self.ivars().status_label.borrow() {
            lbl.setStringValue(&NSString::from_str(msg));
        }
    }

    fn perform_move(&self, item: MenuBarItem, target_sec: LayoutSection, target_idx: usize) {
        let cb = self.ivars().callbacks.borrow().clone();
        let refresh = self.ivars().on_request_refresh.borrow().clone();
        if let Some(cb) = cb {
            let res = (cb.move_item)(item, target_sec, target_idx);
            let msg = match res {
                Ok(ok_msg) => ok_msg,
                Err(err_msg) => format!("移动未完成：{err_msg}"),
            };
            if let Some(ref r) = refresh {
                r(Some(msg));
            } else {
                self.set_status(&msg);
            }
        }
    }

    fn show_quick_move_menu(&self, tile: &PlacedTile, event: &NSEvent) {
        let mtm = MainThreadMarker::from(self);
        let tile_idx = self
            .ivars()
            .tiles
            .borrow()
            .iter()
            .position(|t| t.item.window_id == tile.item.window_id)
            .unwrap_or(0);
        let same_section_len = self
            .ivars()
            .tiles
            .borrow()
            .iter()
            .filter(|t| t.section == tile.section)
            .count();

        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Arrange"));

        let encode = |sec: LayoutSection, idx: usize| -> isize {
            let s = match sec {
                LayoutSection::Visible => 0usize,
                LayoutSection::Hidden => 1usize,
            };
            (s * 100_000 + (idx.min(99)) * 1000 + (tile_idx.min(999))) as isize
        };

        let add = |title: &str, tag: isize| {
            let mi = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(sel!(onQuickMoveAction:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { mi.setTarget(Some(self)) };
            mi.setTag(tag);
            menu.addItem(&mi);
        };

        match tile.section {
            LayoutSection::Hidden => {
                add("移到常显区（Visible）", encode(LayoutSection::Visible, 0));
            }
            LayoutSection::Visible => {
                add("移到隐藏区（Hidden）", encode(LayoutSection::Hidden, 99));
            }
        }
        if tile.index > 0 {
            add("向左移一位", encode(tile.section, tile.index - 1));
        }
        if tile.index + 1 < same_section_len {
            let next_idx = if macos27::is_macos_27_or_later() {
                tile.index + 1
            } else {
                tile.index + 2
            };
            add("向右移一位", encode(tile.section, next_idx));
        }

        NSMenu::popUpContextMenu_withEvent_forView(&menu, event, self);
    }

    fn compute_drop_target(
        &self,
        pt: NSPoint,
        dragged_wid: u32,
    ) -> Option<(LayoutSection, usize, NSRect)> {
        let vis_rect = self.ivars().visible_slot_rect.get();
        let hid_rect = self.ivars().hidden_slot_rect.get();
        let section = if point_in_rect_padded(pt, vis_rect, 14.0) {
            LayoutSection::Visible
        } else if point_in_rect_padded(pt, hid_rect, 14.0) {
            LayoutSection::Hidden
        } else {
            return None;
        };

        let slot_rect = match section {
            LayoutSection::Visible => vis_rect,
            LayoutSection::Hidden => hid_rect,
        };

        let tiles = self.ivars().tiles.borrow();
        let sec_tiles: Vec<&PlacedTile> = tiles
            .iter()
            .filter(|t| t.section == section && t.item.window_id != dragged_wid)
            .collect();

        if sec_tiles.is_empty() {
            let ind = NSRect::new(
                NSPoint::new(slot_rect.origin.x + 14.0, slot_rect.origin.y + 8.0),
                NSSize::new(3.0, 32.0),
            );
            return Some((section, 0, ind));
        }

        // Find the closest row (for wrapped multi-row hidden slots) then closest horizontal gap.
        let mut best_idx = sec_tiles.len();
        let mut best_rect = {
            let last = sec_tiles[sec_tiles.len() - 1];
            NSRect::new(
                NSPoint::new(last.rect.origin.x + last.rect.size.width + 2.0, last.rect.origin.y + 2.0),
                NSSize::new(3.0, last.rect.size.height - 4.0),
            )
        };
        let mut best_dist = f64::MAX;

        for (i, t) in sec_tiles.iter().enumerate() {
            let row_dy = (pt.y - (t.rect.origin.y + t.rect.size.height / 2.0)).abs();
            // Left edge candidate
            let left_x = t.rect.origin.x - 2.0;
            let d_left = (pt.x - left_x).abs() + row_dy * 3.0;
            if d_left < best_dist {
                best_dist = d_left;
                best_idx = i;
                best_rect = NSRect::new(
                    NSPoint::new(left_x, t.rect.origin.y + 2.0),
                    NSSize::new(3.0, t.rect.size.height - 4.0),
                );
            }
            // Right edge candidate
            let right_x = t.rect.origin.x + t.rect.size.width + 2.0;
            let d_right = (pt.x - right_x).abs() + row_dy * 3.0;
            if d_right < best_dist {
                best_dist = d_right;
                best_idx = i + 1;
                best_rect = NSRect::new(
                    NSPoint::new(right_x, t.rect.origin.y + 2.0),
                    NSSize::new(3.0, t.rect.size.height - 4.0),
                );
            }
        }

        Some((section, best_idx, best_rect))
    }

    fn update_indicator(&self, mtm: MainThreadMarker, rect: Option<NSRect>) {
        match rect {
            Some(r) => {
                let mut ind_ref = self.ivars().indicator.borrow_mut();
                if let Some(ref view) = *ind_ref {
                    view.setFrame(r);
                    view.setHidden(false);
                } else {
                    let v = NSView::initWithFrame(NSView::alloc(mtm), r);
                    v.setWantsLayer(true);
                    if let Some(layer) = v.layer() {
                        let c = NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.58, 1.0, 1.0)
                            .CGColor();
                        layer.setBackgroundColor(Some(&c));
                        layer.setCornerRadius(1.5);
                    }
                    self.addSubview(&v);
                    *ind_ref = Some(v);
                }
            }
            None => self.hide_indicator(),
        }
    }

    fn hide_indicator(&self) {
        if let Some(ref v) = *self.ivars().indicator.borrow() {
            v.setHidden(true);
        }
    }

    fn rebuild(&self, mtm: MainThreadMarker, snapshot: LayoutSnapshot, status_override: Option<&str>) {
        // Detach all prior subviews so previous CGImages/NSImages are immediately released.
        let existing: Vec<Retained<NSView>> = self.subviews().to_vec();
        for v in existing {
            v.removeFromSuperview();
        }
        self.ivars().tiles.borrow_mut().clear();
        *self.ivars().indicator.borrow_mut() = None;
        *self.ivars().drag.borrow_mut() = None;

        let bounds = self.bounds();
        let pad_x = 20.0;
        let content_w = (bounds.size.width - pad_x * 2.0).max(320.0);

        let mut y = 14.0;

        // Tip line
        let tip_text = if snapshot.is_macos27 {
            "拖动应用图标即可切换常显 / 隐藏（单击也可切换；macOS 27 由系统排布栏内顺序，隐藏区顺序用于 Ice Bar）"
        } else {
            "拖动下方图标即可在常显区与隐藏区之间排布（单击图标可快速移动，也支持在菜单栏按 ⌘ 拖动）"
        };
        let tip = make_label(
            mtm,
            tip_text,
            12.0,
            false,
            NSColor::secondaryLabelColor(),
        );
        tip.setFrame(NSRect::new(NSPoint::new(pad_x, y), NSSize::new(content_w, 18.0)));
        self.addSubview(&tip);
        y += 28.0;

        // Visible Section header
        let vis_hdr = make_label(
            mtm,
            &format!("常显区 · Visible Section（{} 个图标）", snapshot.visible.len()),
            13.0,
            true,
            NSColor::labelColor(),
        );
        vis_hdr.setFrame(NSRect::new(NSPoint::new(pad_x, y), NSSize::new(content_w, 18.0)));
        self.addSubview(&vis_hdr);
        y += 24.0;

        let vis_rect = self.build_section_slot(
            mtm,
            LayoutSection::Visible,
            NSPoint::new(pad_x, y),
            content_w,
            snapshot.visible,
            "拖拽图标到这里以在菜单栏常显",
        );
        self.ivars().visible_slot_rect.set(vis_rect);
        y += vis_rect.size.height + 22.0;

        // Hidden Section header
        let hid_hdr = make_label(
            mtm,
            &format!("隐藏区 · Hidden Section（{} 个图标，显示在 Ice Bar 胶囊中）", snapshot.hidden.len()),
            13.0,
            true,
            NSColor::labelColor(),
        );
        hid_hdr.setFrame(NSRect::new(NSPoint::new(pad_x, y), NSSize::new(content_w, 18.0)));
        self.addSubview(&hid_hdr);
        y += 24.0;

        let hidden_missing_imgs = snapshot.hidden.iter().filter(|c| c.image.is_none()).count();
        let hid_rect = self.build_section_slot(
            mtm,
            LayoutSection::Hidden,
            NSPoint::new(pad_x, y),
            content_w,
            snapshot.hidden,
            "拖拽图标到这里以收纳进悬浮 Ice Bar",
        );
        self.ivars().hidden_slot_rect.set(hid_rect);
        y += hid_rect.size.height + 16.0;

        // Permission & status line
        let default_status = if !snapshot.screen_perm {
            "提示：尚未授予「录屏与系统录音」权限，无法抓取菜单栏图标预览".to_string()
        } else if hidden_missing_imgs > 0 && cgs::is_active_space_fullscreen() {
            "当前为全屏空间（系统已收起菜单栏）：切回普通桌面点一次「刷新图标列表」即可永久缓存图标".to_string()
        } else if !snapshot.ax_perm {
            "提示：拖动排布需要开启「辅助功能」权限（可在下方或「外观与行为」标签页一键跳转）".to_string()
        } else if snapshot.is_macos27 {
            "就绪（macOS 27 按应用分组模式）：已连接 MenuBarClientCore，拖动或单击即可立即切换显隐".to_string()
        } else {
            "就绪：录屏与辅助功能权限已开启，可直接拖动排布或单击微调".to_string()
        };
        let status_text = status_override.unwrap_or(&default_status);
        let status_lbl = make_label(
            mtm,
            status_text,
            11.5,
            false,
            NSColor::secondaryLabelColor(),
        );
        status_lbl.setFrame(NSRect::new(
            NSPoint::new(pad_x, y),
            NSSize::new(content_w, 20.0),
        ));
        self.addSubview(&status_lbl);
        *self.ivars().status_label.borrow_mut() = Some(status_lbl);
    }

    fn build_section_slot(
        &self,
        mtm: MainThreadMarker,
        section: LayoutSection,
        origin: NSPoint,
        width: f64,
        items: Vec<CapturedItem>,
        empty_placeholder: &str,
    ) -> NSRect {
        let pad_x = 12.0;
        let pad_y = 9.0;
        let row_h = 34.0;
        let row_gap = 6.0;
        let item_gap = 6.0;
        let usable_w = (width - pad_x * 2.0).max(120.0);

        // Pre-layout tiles with automatic wrapping so all hidden items stay visible without clipping.
        let mut cursor_x = 0.0;
        let mut cursor_y = 0.0;
        let mut rows = 1usize;
        let mut layout_coords: Vec<(f64, f64, f64, CapturedItem)> = Vec::with_capacity(items.len());

        for cap in items {
            let tile_w = if cap.image.is_none() && macos27::is_macos_27_or_later() {
                let char_cnt = cap.item.display_name.chars().count().min(12) as f64;
                (char_cnt * 10.5 + 18.0).clamp(42.0, 140.0)
            } else {
                (cap.point_size.width + 12.0).clamp(32.0, 180.0)
            };
            if cursor_x > 0.0 && cursor_x + tile_w > usable_w {
                cursor_x = 0.0;
                cursor_y += row_h + row_gap;
                rows += 1;
            }
            layout_coords.push((cursor_x, cursor_y, tile_w, cap));
            cursor_x += tile_w + item_gap;
        }

        let slot_h = (pad_y * 2.0 + (rows as f64) * row_h + ((rows - 1) as f64) * row_gap).max(52.0);
        let slot_rect = NSRect::new(origin, NSSize::new(width, slot_h));

        let slot_bg = NSView::initWithFrame(NSView::alloc(mtm), slot_rect);
        slot_bg.setWantsLayer(true);
        if let Some(layer) = slot_bg.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.055, 0.055, 0.068, 0.96).CGColor();
            layer.setBackgroundColor(Some(&bg));
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.14).CGColor();
            layer.setBorderColor(Some(&border));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(14.0);
            unsafe {
                layer.setCornerCurve(kCACornerCurveContinuous);
            }
            layer.setMasksToBounds(true);
        }
        self.addSubview(&slot_bg);

        if layout_coords.is_empty() {
            let empty_lbl = make_label(
                mtm,
                empty_placeholder,
                12.0,
                false,
                NSColor::colorWithSRGBRed_green_blue_alpha(0.75, 0.75, 0.80, 0.8),
            );
            empty_lbl.setFrame(NSRect::new(
                NSPoint::new(origin.x + pad_x + 4.0, origin.y + (slot_h - 18.0) / 2.0),
                NSSize::new(usable_w, 18.0),
            ));
            self.addSubview(&empty_lbl);
            return slot_rect;
        }

        for (idx, (rx, ry, tile_w, cap)) in layout_coords.into_iter().enumerate() {
            let tile_rect = NSRect::new(
                NSPoint::new(origin.x + pad_x + rx, origin.y + pad_y + ry),
                NSSize::new(tile_w, row_h),
            );
            let tile_view = NSView::initWithFrame(NSView::alloc(mtm), tile_rect);
            tile_view.setWantsLayer(true);
            if let Some(layer) = tile_view.layer() {
                let fill = if cap.item.is_movable() {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.07)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.025)
                };
                let cg = fill.CGColor();
                layer.setBackgroundColor(Some(&cg));
                layer.setCornerRadius(7.0);
                unsafe {
                    layer.setCornerCurve(kCACornerCurveContinuous);
                }
            }
            let tip_str = if cap.item.ax_no_bundle_id {
                format!("{}（无 Bundle ID，隐藏期间会被 macOS 27 自动收起）", cap.item.display_name)
            } else if cap.item.is_movable() {
                format!("{}（拖动排布 / 单击移动）", cap.item.display_name)
            } else {
                format!("{}（系统固定项）", cap.item.display_name)
            };
            tile_view.setToolTip(Some(&NSString::from_str(&tip_str)));

            let ns_img: Option<Retained<NSImage>> = cap.image.map(|cg| {
                NSImage::initWithCGImage_size(
                    NSImage::alloc(),
                    &cg,
                    NSSize::new(cap.point_size.width, cap.point_size.height),
                )
            });

            if let Some(ref img) = ns_img {
                let draw_w = cap.point_size.width.min(tile_w - 6.0).max(16.0);
                let draw_h = cap.point_size.height.min(row_h - 4.0).max(16.0);
                let iv = NSImageView::initWithFrame(
                    NSImageView::alloc(mtm),
                    NSRect::new(
                        NSPoint::new((tile_w - draw_w) / 2.0, (row_h - draw_h) / 2.0),
                        NSSize::new(draw_w, draw_h),
                    ),
                );
                iv.setImage(Some(img));
                iv.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                tile_view.addSubview(&iv);
            } else {
                render_native_fallback_into_tile(mtm, &tile_view, &cap.item, tile_w, row_h);
            }

            self.addSubview(&tile_view);
            self.ivars().tiles.borrow_mut().push(PlacedTile {
                section,
                index: idx,
                rect: tile_rect,
                item: cap.item,
                point_size: cap.point_size,
                image: ns_img,
            });
        }

        slot_rect
    }
}

fn render_native_fallback_into_tile(
    mtm: MainThreadMarker,
    tile_view: &NSView,
    item: &MenuBarItem,
    tile_w: f64,
    row_h: f64,
) {
    let title = item.title.as_deref().unwrap_or("");
    let symbol_name = if title == "BentoBox" || title.starts_with("BentoBox-") {
        Some("switch.2")
    } else if title == "WiFi" {
        Some("wifi")
    } else if title == "NowPlaying" {
        Some("play.circle")
    } else if title == "FocusModes" {
        Some("moon.fill")
    } else if title == "Siri" {
        Some("sparkles")
    } else {
        None
    };

    if let Some(sym) = symbol_name {
        if let Some(img) =
            NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(sym), None)
        {
            img.setTemplate(true);
            let iv = NSImageView::initWithFrame(
                NSImageView::alloc(mtm),
                NSRect::new(
                    NSPoint::new((tile_w - 18.0) / 2.0, (row_h - 18.0) / 2.0),
                    NSSize::new(18.0, 18.0),
                ),
            );
            iv.setImage(Some(&img));
            iv.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.94, 0.94, 0.97, 0.95,
            )));
            iv.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            tile_view.addSubview(&iv);
            return;
        }
    }

    let text = if title == "Clock" {
        current_clock_label()
    } else if !item.display_name.is_empty() && item.display_name != "菜单栏应用" {
        item.display_name.clone()
    } else {
        "•".to_string()
    };

    let lbl = make_label(
        mtm,
        &text,
        if title == "Clock" { 12.0 } else { 11.0 },
        title == "Clock",
        NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.94, 0.97, 0.95),
    );
    lbl.sizeToFit();
    let ls = lbl.frame().size;
    let w = ls.width.min(tile_w - 8.0).max(12.0);
    lbl.setFrame(NSRect::new(
        NSPoint::new(((tile_w - w) / 2.0).max(4.0), ((row_h - ls.height) / 2.0).round()),
        NSSize::new(w, ls.height),
    ));
    tile_view.addSubview(&lbl);
}

fn current_clock_label() -> String {
    let out = Command::new("date").arg("+%m月%d日 %H:%M").output();
    if let Ok(o) = out {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "时钟".to_string()
}

fn make_drag_ghost(mtm: MainThreadMarker, tile: &PlacedTile) -> Retained<NSView> {
    let w = tile.rect.size.width;
    let h = tile.rect.size.height;
    let ghost = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(tile.rect.origin, NSSize::new(w, h)),
    );
    ghost.setWantsLayer(true);
    if let Some(layer) = ghost.layer() {
        let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.18, 0.42, 0.92, 0.88).CGColor();
        layer.setBackgroundColor(Some(&bg));
        layer.setCornerRadius(8.0);
        unsafe {
            layer.setCornerCurve(kCACornerCurveContinuous);
        }
    }
    if let Some(ref img) = tile.image {
        let draw_w = tile.point_size.width.min(w - 6.0).max(16.0);
        let draw_h = tile.point_size.height.min(h - 4.0).max(16.0);
        let iv = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            NSRect::new(
                NSPoint::new((w - draw_w) / 2.0, (h - draw_h) / 2.0),
                NSSize::new(draw_w, draw_h),
            ),
        );
        iv.setImage(Some(img));
        iv.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        ghost.addSubview(&iv);
    }
    ghost
}

fn point_in_rect(pt: NSPoint, r: NSRect) -> bool {
    pt.x >= r.origin.x
        && pt.x <= r.origin.x + r.size.width
        && pt.y >= r.origin.y
        && pt.y <= r.origin.y + r.size.height
}

fn point_in_rect_padded(pt: NSPoint, r: NSRect, pad: f64) -> bool {
    pt.x >= r.origin.x - pad
        && pt.x <= r.origin.x + r.size.width + pad
        && pt.y >= r.origin.y - pad
        && pt.y <= r.origin.y + r.size.height + pad
}

fn make_label(
    mtm: MainThreadMarker,
    text: &str,
    size: f64,
    bold: bool,
    color: Retained<NSColor>,
) -> Retained<NSTextField> {
    let lbl = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    lbl.setFont(Some(&font));
    lbl.setTextColor(Some(&color));
    lbl
}

// ---------------------------------------------------------------------------
// SettingsWindowController (on-demand creation, deterministic drop on close)
// ---------------------------------------------------------------------------

pub struct SettingsControllerIvars {
    window: RefCell<Option<Retained<NSWindow>>>,
    board: RefCell<Option<Retained<LayoutBoardView>>>,
    callbacks: RefCell<Option<Rc<SettingsCallbacks>>>,
    chk_use_ice_bar: RefCell<Option<Retained<NSButton>>>,
    chk_auto_invert: RefCell<Option<Retained<NSButton>>>,
    chk_pill_shape: RefCell<Option<Retained<NSButton>>>,
    chk_show_divider: RefCell<Option<Retained<NSButton>>>,
    chk_start_hidden: RefCell<Option<Retained<NSButton>>>,
    chk_launch_login: RefCell<Option<Retained<NSButton>>>,
    pop_location: RefCell<Option<Retained<NSPopUpButton>>>,
    pop_click_strategy: RefCell<Option<Retained<NSPopUpButton>>>,
    slider_opacity: RefCell<Option<Retained<NSSlider>>>,
    lbl_opacity_val: RefCell<Option<Retained<NSTextField>>>,
    lbl_perm_summary: RefCell<Option<Retained<NSTextField>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IceRustSettingsController"]
    #[ivars = SettingsControllerIvars]
    pub struct SettingsController;

    unsafe impl NSObjectProtocol for SettingsController {}

    unsafe impl NSWindowDelegate for SettingsController {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            // Immediately release all UI subviews and CGImage buffers when closed.
            if let Some(win) = self.ivars().window.borrow_mut().take() {
                win.setDelegate(None);
                win.setContentView(None);
            }
            *self.ivars().board.borrow_mut() = None;
            let cb = self.ivars().callbacks.borrow().clone();
            if let Some(cb) = cb {
                (cb.on_closed)();
            }
        }
    }

    impl SettingsController {
        #[unsafe(method(onRefreshLayout:))]
        fn on_refresh_layout(&self, _sender: Option<&AnyObject>) {
            self.refresh_layout(None);
        }

        #[unsafe(method(onRequestScreenPerm:))]
        fn on_request_screen_perm(&self, _sender: Option<&AnyObject>) {
            cgs::request_screen_capture_permission();
        }

        #[unsafe(method(onRequestAxPerm:))]
        fn on_request_ax_perm(&self, _sender: Option<&AnyObject>) {
            cgs::request_accessibility_permission();
        }

        #[unsafe(method(onOpenConfigFile:))]
        fn on_open_config_file(&self, _sender: Option<&AnyObject>) {
            if let Some(path) = Config::ensure_default_file() {
                let _ = Command::new("open").arg(path).spawn();
            }
        }

        #[unsafe(method(onSettingsControlChanged:))]
        fn on_settings_control_changed(&self, _sender: Option<&AnyObject>) {
            self.apply_controls_to_config();
        }

        #[unsafe(method(onLaunchLoginToggled:))]
        fn on_launch_login_toggled(&self, _sender: Option<&AnyObject>) {
            if let Some(ref chk) = *self.ivars().chk_launch_login.borrow() {
                let enabled = chk.state() != 0;
                if let Err(e) = config::set_launch_at_login(enabled) {
                    cgs::log_line(&format!("set_launch_at_login({enabled}) failed: {e}"));
                    chk.setState(if config::is_launch_at_login_enabled() { 1 } else { 0 });
                }
            }
        }
    }
);

impl SettingsController {
    pub fn open(mtm: MainThreadMarker, callbacks: SettingsCallbacks) -> Retained<Self> {
        let cb = Rc::new(callbacks);
        let this = Self::alloc(mtm).set_ivars(SettingsControllerIvars {
            window: RefCell::new(None),
            board: RefCell::new(None),
            callbacks: RefCell::new(Some(cb.clone())),
            chk_use_ice_bar: RefCell::new(None),
            chk_auto_invert: RefCell::new(None),
            chk_pill_shape: RefCell::new(None),
            chk_show_divider: RefCell::new(None),
            chk_start_hidden: RefCell::new(None),
            chk_launch_login: RefCell::new(None),
            pop_location: RefCell::new(None),
            pop_click_strategy: RefCell::new(None),
            slider_opacity: RefCell::new(None),
            lbl_opacity_val: RefCell::new(None),
            lbl_perm_summary: RefCell::new(None),
        });
        let controller: Retained<Self> = unsafe { msg_send![super(this), init] };

        let win_w = 660.0;
        let win_h = 460.0;
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(win_w, win_h)),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str("IceRust 设置与菜单栏排布"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*controller)));
        window.center();

        let root = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(win_w, win_h)),
        );

        let tab_view = NSTabView::initWithFrame(
            NSTabView::alloc(mtm),
            NSRect::new(
                NSPoint::new(12.0, 12.0),
                NSSize::new(win_w - 24.0, win_h - 24.0),
            ),
        );

        // Tab 1: Menu Bar Layout
        let layout_tab_content = controller.build_layout_tab(mtm, win_w - 40.0, win_h - 76.0, cb.clone());
        let tab1_id = NSString::from_str("layout");
        let tab1 = unsafe {
            NSTabViewItem::initWithIdentifier(
                NSTabViewItem::alloc(),
                Some(&*(Retained::as_ptr(&tab1_id) as *const AnyObject)),
            )
        };
        tab1.setLabel(&NSString::from_str("菜单栏排布"));
        tab1.setView(Some(&layout_tab_content));
        tab_view.addTabViewItem(&tab1);

        // Tab 2: General & Appearance
        let general_tab_content = controller.build_general_tab(mtm, win_w - 40.0, win_h - 76.0, &cb);
        let tab2_id = NSString::from_str("general");
        let tab2 = unsafe {
            NSTabViewItem::initWithIdentifier(
                NSTabViewItem::alloc(),
                Some(&*(Retained::as_ptr(&tab2_id) as *const AnyObject)),
            )
        };
        tab2.setLabel(&NSString::from_str("外观与行为"));
        tab2.setView(Some(&general_tab_content));
        tab_view.addTabViewItem(&tab2);

        root.addSubview(&tab_view);
        window.setContentView(Some(&root));

        *controller.ivars().window.borrow_mut() = Some(window.clone());
        controller.refresh_layout(None);

        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        window.makeKeyAndOrderFront(None);

        controller
    }

    pub fn close_window(&self) {
        let win = self.ivars().window.borrow().clone();
        if let Some(win) = win {
            win.close();
        }
    }

    pub fn bring_to_front(&self, mtm: MainThreadMarker) {
        let win = self.ivars().window.borrow().clone();
        if let Some(win) = win {
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            win.makeKeyAndOrderFront(None);
            self.refresh_layout(None);
        }
    }

    fn build_layout_tab(
        &self,
        mtm: MainThreadMarker,
        width: f64,
        height: f64,
        cb: Rc<SettingsCallbacks>,
    ) -> Retained<NSView> {
        let container = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
        );

        // Bottom action bar (AppKit Y=0 is bottom)
        let btn_refresh = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("刷新图标列表"),
                Some(self),
                Some(sel!(onRefreshLayout:)),
                mtm,
            )
        };
        btn_refresh.setFrame(NSRect::new(NSPoint::new(20.0, 12.0), NSSize::new(112.0, 28.0)));
        container.addSubview(&btn_refresh);

        let btn_ax = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("辅助功能权限…"),
                Some(self),
                Some(sel!(onRequestAxPerm:)),
                mtm,
            )
        };
        btn_ax.setFrame(NSRect::new(NSPoint::new(142.0, 12.0), NSSize::new(124.0, 28.0)));
        container.addSubview(&btn_ax);

        let btn_scr = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("录屏权限…"),
                Some(self),
                Some(sel!(onRequestScreenPerm:)),
                mtm,
            )
        };
        btn_scr.setFrame(NSRect::new(NSPoint::new(276.0, 12.0), NSSize::new(100.0, 28.0)));
        container.addSubview(&btn_scr);

        let self_ptr = self as *const Self as usize;
        let on_refresh: Rc<dyn Fn(Option<String>)> = Rc::new(move |msg| {
            // Safe: callback lives inside LayoutBoardView which is destroyed before SettingsController.
            let ctrl = unsafe { &*(self_ptr as *const SettingsController) };
            ctrl.refresh_layout(msg.as_deref());
        });

        let board = LayoutBoardView::new(
            mtm,
            NSRect::new(NSPoint::new(0.0, 48.0), NSSize::new(width, height - 48.0)),
            cb,
            on_refresh,
        );
        container.addSubview(&board);
        *self.ivars().board.borrow_mut() = Some(board);
        container
    }

    fn build_general_tab(
        &self,
        mtm: MainThreadMarker,
        width: f64,
        height: f64,
        cb: &Rc<SettingsCallbacks>,
    ) -> Retained<NSView> {
        let cfg = (cb.get_config)();
        let container = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
        );

        let left = 24.0;
        let mut y = height - 40.0;

        let make_chk = |title: &str, checked: bool, action: objc2::runtime::Sel, pos_y: f64| {
            let b = unsafe {
                NSButton::checkboxWithTitle_target_action(
                    &NSString::from_str(title),
                    Some(self),
                    Some(action),
                    mtm,
                )
            };
            b.setState(if checked { 1 } else { 0 });
            b.setFrame(NSRect::new(NSPoint::new(left, pos_y), NSSize::new(width - 48.0, 22.0)));
            container.addSubview(&b);
            b
        };

        let c1 = make_chk(
            "使用悬浮 Ice Bar 胶囊显示隐藏图标（取消则点击入口直接在菜单栏展开）",
            cfg.use_ice_bar,
            sel!(onSettingsControlChanged:),
            y,
        );
        *self.ivars().chk_use_ice_bar.borrow_mut() = Some(c1);
        y -= 28.0;

        let c2 = make_chk(
            "亮色菜单栏自动反白深色模板图标（保护彩色图标原色）",
            cfg.appearance.auto_invert_dark_icons,
            sel!(onSettingsControlChanged:),
            y,
        );
        *self.ivars().chk_auto_invert.borrow_mut() = Some(c2);
        y -= 28.0;

        let c3 = make_chk(
            "胶囊全圆角外观（取消则使用圆角矩形）",
            cfg.appearance.pill_shape,
            sel!(onSettingsControlChanged:),
            y,
        );
        *self.ivars().chk_pill_shape.borrow_mut() = Some(c3);
        y -= 28.0;

        let c4 = make_chk(
            if macos27::is_macos_27_or_later() {
                "展开菜单栏调整布局时显示 ‹ 分隔符图标（仅 macOS 15–26）"
            } else {
                "展开菜单栏调整布局时显示 ‹ 分隔符图标"
            },
            cfg.show_divider_when_expanded,
            sel!(onSettingsControlChanged:),
            y,
        );
        if macos27::is_macos_27_or_later() {
            c4.setEnabled(false);
        }
        *self.ivars().chk_show_divider.borrow_mut() = Some(c4);
        y -= 28.0;

        let c5 = make_chk(
            "启动 IceRust 时默认开启隐藏模式",
            cfg.start_hidden,
            sel!(onSettingsControlChanged:),
            y,
        );
        *self.ivars().chk_start_hidden.borrow_mut() = Some(c5);
        y -= 28.0;

        let c6 = make_chk(
            "开机自动启动（写入 ~/Library/LaunchAgents/dev.wstki.IceRust.plist）",
            config::is_launch_at_login_enabled(),
            sel!(onLaunchLoginToggled:),
            y,
        );
        *self.ivars().chk_launch_login.borrow_mut() = Some(c6);
        y -= 38.0;

        // Bar location popup
        let lbl_loc = make_label(mtm, "胶囊弹出位置：", 12.5, false, NSColor::labelColor());
        lbl_loc.setFrame(NSRect::new(NSPoint::new(left, y + 3.0), NSSize::new(130.0, 20.0)));
        container.addSubview(&lbl_loc);

        let pop_loc = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::new(left + 135.0, y), NSSize::new(220.0, 26.0)),
            false,
        );
        pop_loc.addItemWithTitle(&NSString::from_str("对齐入口图标（推荐）"));
        pop_loc.addItemWithTitle(&NSString::from_str("跟随鼠标指针"));
        pop_loc.addItemWithTitle(&NSString::from_str("靠屏幕右侧"));
        let loc_idx = match cfg.bar_location {
            BarLocation::IceIcon => 0,
            BarLocation::MousePointer => 1,
            BarLocation::ScreenRight => 2,
        };
        pop_loc.selectItemAtIndex(loc_idx);
        unsafe {
            pop_loc.setTarget(Some(self));
            pop_loc.setAction(Some(sel!(onSettingsControlChanged:)));
        }
        container.addSubview(&pop_loc);
        *self.ivars().pop_location.borrow_mut() = Some(pop_loc);
        y -= 34.0;

        // Click strategy popup
        let lbl_clk = make_label(mtm, "点击隐藏图标方式：", 12.5, false, NSColor::labelColor());
        lbl_clk.setFrame(NSRect::new(NSPoint::new(left, y + 3.0), NSSize::new(130.0, 20.0)));
        container.addSubview(&lbl_clk);

        let pop_clk = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::new(left + 135.0, y), NSSize::new(260.0, 26.0)),
            false,
        );
        pop_clk.addItemWithTitle(&NSString::from_str("单图标临时移入（不展开菜单栏，推荐）"));
        pop_clk.addItemWithTitle(&NSString::from_str("展开整个菜单栏后点击（兼容模式）"));
        let clk_idx = match cfg.click_strategy {
            ClickStrategy::TempMove => 0,
            ClickStrategy::ExpandClick => 1,
        };
        pop_clk.selectItemAtIndex(clk_idx);
        if macos27::is_macos_27_or_later() {
            pop_clk.setEnabled(false);
        }
        unsafe {
            pop_clk.setTarget(Some(self));
            pop_clk.setAction(Some(sel!(onSettingsControlChanged:)));
        }
        container.addSubview(&pop_clk);
        *self.ivars().pop_click_strategy.borrow_mut() = Some(pop_clk);
        y -= 36.0;

        // Background opacity slider
        let alpha = cfg.appearance.background_rgba[3].clamp(0.70, 1.0);
        let lbl_op = make_label(mtm, "胶囊背景不透明度：", 12.5, false, NSColor::labelColor());
        lbl_op.setFrame(NSRect::new(NSPoint::new(left, y + 2.0), NSSize::new(130.0, 20.0)));
        container.addSubview(&lbl_op);

        let slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                alpha,
                0.70,
                1.0,
                Some(self),
                Some(sel!(onSettingsControlChanged:)),
                mtm,
            )
        };
        slider.setFrame(NSRect::new(NSPoint::new(left + 135.0, y), NSSize::new(180.0, 22.0)));
        container.addSubview(&slider);
        *self.ivars().slider_opacity.borrow_mut() = Some(slider);

        let lbl_val = make_label(
            mtm,
            &format!("{:.0}%", alpha * 100.0),
            12.0,
            false,
            NSColor::secondaryLabelColor(),
        );
        lbl_val.setFrame(NSRect::new(NSPoint::new(left + 324.0, y + 2.0), NSSize::new(50.0, 20.0)));
        container.addSubview(&lbl_val);
        *self.ivars().lbl_opacity_val.borrow_mut() = Some(lbl_val);
        y -= 42.0;

        // Permissions summary & quick buttons
        let perm_lbl = make_label(
            mtm,
            &permission_summary_text(),
            12.0,
            false,
            NSColor::secondaryLabelColor(),
        );
        perm_lbl.setFrame(NSRect::new(NSPoint::new(left, y), NSSize::new(width - 48.0, 20.0)));
        container.addSubview(&perm_lbl);
        *self.ivars().lbl_perm_summary.borrow_mut() = Some(perm_lbl);

        let btn_scr = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("录屏权限设置…"),
                Some(self),
                Some(sel!(onRequestScreenPerm:)),
                mtm,
            )
        };
        btn_scr.setFrame(NSRect::new(NSPoint::new(left, 14.0), NSSize::new(124.0, 28.0)));
        container.addSubview(&btn_scr);

        let btn_ax = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("辅助功能设置…"),
                Some(self),
                Some(sel!(onRequestAxPerm:)),
                mtm,
            )
        };
        btn_ax.setFrame(NSRect::new(NSPoint::new(left + 134.0, 14.0), NSSize::new(124.0, 28.0)));
        container.addSubview(&btn_ax);

        let btn_cfg = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("打开 config.toml"),
                Some(self),
                Some(sel!(onOpenConfigFile:)),
                mtm,
            )
        };
        btn_cfg.setFrame(NSRect::new(NSPoint::new(left + 268.0, 14.0), NSSize::new(132.0, 28.0)));
        container.addSubview(&btn_cfg);

        container
    }

    fn apply_controls_to_config(&self) {
        let Some(cb) = self.ivars().callbacks.borrow().clone() else {
            return;
        };
        let mut cfg = (cb.get_config)();
        if let Some(ref b) = *self.ivars().chk_use_ice_bar.borrow() {
            cfg.use_ice_bar = b.state() != 0;
        }
        if let Some(ref b) = *self.ivars().chk_auto_invert.borrow() {
            cfg.appearance.auto_invert_dark_icons = b.state() != 0;
        }
        if let Some(ref b) = *self.ivars().chk_pill_shape.borrow() {
            cfg.appearance.pill_shape = b.state() != 0;
        }
        if let Some(ref b) = *self.ivars().chk_show_divider.borrow() {
            cfg.show_divider_when_expanded = b.state() != 0;
        }
        if let Some(ref b) = *self.ivars().chk_start_hidden.borrow() {
            cfg.start_hidden = b.state() != 0;
        }
        if let Some(ref p) = *self.ivars().pop_location.borrow() {
            cfg.bar_location = match p.indexOfSelectedItem() {
                1 => BarLocation::MousePointer,
                2 => BarLocation::ScreenRight,
                _ => BarLocation::IceIcon,
            };
        }
        if let Some(ref p) = *self.ivars().pop_click_strategy.borrow() {
            cfg.click_strategy = match p.indexOfSelectedItem() {
                1 => ClickStrategy::ExpandClick,
                _ => ClickStrategy::TempMove,
            };
        }
        if let Some(ref s) = *self.ivars().slider_opacity.borrow() {
            let val = s.doubleValue().clamp(0.70, 1.0);
            cfg.appearance.background_rgba[3] = val;
            if let Some(ref lbl) = *self.ivars().lbl_opacity_val.borrow() {
                lbl.setStringValue(&NSString::from_str(&format!("{:.0}%", val * 100.0)));
            }
        }
        if let Err(e) = cfg.save() {
            cgs::log_line(&format!("save config failed: {e}"));
        }
        (cb.update_config)(cfg);
    }

    pub fn refresh_layout(&self, status_override: Option<&str>) {
        let mtm = MainThreadMarker::from(self);
        let Some(cb) = self.ivars().callbacks.borrow().clone() else {
            return;
        };
        let snapshot = (cb.fetch_snapshot)();
        if let Some(ref board) = *self.ivars().board.borrow() {
            board.rebuild(mtm, snapshot, status_override);
        }
        if let Some(ref lbl) = *self.ivars().lbl_perm_summary.borrow() {
            lbl.setStringValue(&NSString::from_str(&permission_summary_text()));
        }
    }
}

fn permission_summary_text() -> String {
    let scr = if cgs::has_screen_capture_permission() {
        "已授权 ✅"
    } else {
        "未授权 ❌"
    };
    let ax = if cgs::is_accessibility_trusted() {
        "已授权 ✅"
    } else {
        "未授权 ❌"
    };
    format!("当前权限状态 · 录屏与系统录音：{scr}   |   辅助功能：{ax}")
}

/// Captures both visible and hidden sections on demand for the Layout settings tab.
pub fn capture_layout_snapshot(
    mtm: MainThreadMarker,
    visible_items: &[MenuBarItem],
    hidden_items: &[MenuBarItem],
    auto_invert: bool,
) -> LayoutSnapshot {
    let screen_perm = cgs::has_screen_capture_permission();
    let ax_perm = cgs::is_accessibility_trusted();
    let scale = NSScreen::mainScreen(mtm)
        .map(|s| s.backingScaleFactor())
        .unwrap_or(2.0);
    let thickness = NSStatusBar::systemStatusBar().thickness();

    let mut visible = if screen_perm {
        capture::capture_items_once(visible_items, scale, thickness)
    } else {
        visible_items
            .iter()
            .cloned()
            .map(|item| CapturedItem {
                point_size: CGSize::new(item.frame.size.width.clamp(18.0, 44.0), thickness.max(22.0)),
                item,
                image: None,
            })
            .collect()
    };

    let mut hidden = if screen_perm {
        capture::capture_items_once(hidden_items, scale, thickness)
    } else {
        hidden_items
            .iter()
            .cloned()
            .map(|item| CapturedItem {
                point_size: CGSize::new(item.frame.size.width.clamp(18.0, 44.0), thickness.max(22.0)),
                item,
                image: None,
            })
            .collect()
    };

    if screen_perm && auto_invert {
        // Combine visibility & hidden adaptation so light-bar detection is consistent across both slots.
        let vis_len = visible.len();
        let mut combined = Vec::with_capacity(vis_len + hidden.len());
        combined.append(&mut visible);
        combined.append(&mut hidden);
        capture::adapt_dark_icons_for_dark_pill(&mut combined);
        hidden = combined.split_off(vis_len);
        visible = combined;
    }

    LayoutSnapshot {
        visible,
        hidden,
        screen_perm,
        ax_perm,
        is_macos27: false,
    }
}

#[allow(dead_code)]
fn _keep_menu_bar_ref() {
    let _ = menu_bar::list_menu_bar_items;
}
