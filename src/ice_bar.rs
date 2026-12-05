use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSEventMask, NSFont, NSImage, NSImageScaling,
    NSImageView, NSPanel, NSScreen, NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_core_graphics::{CGWindowLevelForKey, CGWindowLevelKey};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::kCACornerCurveContinuous;

use crate::capture::CapturedItem;
use crate::click::ClickButton;
use crate::config::{BarAppearance, BarLocation, Config};
use crate::menu_bar::MenuBarItem;

pub type ItemClickCallback = Rc<dyn Fn(MenuBarItem, ClickButton)>;
pub type DismissCallback = Rc<dyn Fn()>;
pub type ActionCallback = Rc<dyn Fn()>;

struct ClickableMessageIvars {
    on_click: RefCell<Option<ActionCallback>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "IceRustMessagePillView"]
    #[ivars = ClickableMessageIvars]
    struct ClickableMessageView;

    impl ClickableMessageView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> Bool {
            Bool::YES
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            if let Some(cb) = self.ivars().on_click.borrow().clone() {
                cb();
            }
        }
    }
);

impl ClickableMessageView {
    fn new(mtm: MainThreadMarker, frame: NSRect, on_click: Option<ActionCallback>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ClickableMessageIvars {
            on_click: RefCell::new(on_click),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

struct ItemViewIvars {
    item: RefCell<Option<MenuBarItem>>,
    on_click: RefCell<Option<ItemClickCallback>>,
    hover_rgba: Cell<[f64; 4]>,
    hovered: Cell<bool>,
    pressed: Cell<bool>,
    left_down: Cell<Option<(Instant, NSPoint)>>,
    right_down: Cell<Option<(Instant, NSPoint)>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "IceRustBarItemView"]
    #[ivars = ItemViewIvars]
    struct IceBarItemView;

    impl IceBarItemView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> Bool {
            Bool::YES
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.ivars().hovered.set(true);
            self.apply_hover_bg();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().hovered.set(false);
            self.ivars().pressed.set(false);
            self.apply_hover_bg();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            self.ivars()
                .left_down
                .set(Some((Instant::now(), NSEvent::mouseLocation())));
            self.ivars().pressed.set(true);
            self.apply_hover_bg();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().pressed.set(false);
            self.apply_hover_bg();
            if let Some((t, loc)) = self.ivars().left_down.take() {
                let now_loc = NSEvent::mouseLocation();
                let dist = (now_loc.x - loc.x).hypot(now_loc.y - loc.y);
                if t.elapsed().as_secs_f64() < 0.6 && dist < 8.0 {
                    self.trigger_click(ClickButton::Left);
                }
            }
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, _event: &NSEvent) {
            self.ivars()
                .right_down
                .set(Some((Instant::now(), NSEvent::mouseLocation())));
            self.ivars().pressed.set(true);
            self.apply_hover_bg();
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, _event: &NSEvent) {
            self.ivars().pressed.set(false);
            self.apply_hover_bg();
            if let Some((t, loc)) = self.ivars().right_down.take() {
                let now_loc = NSEvent::mouseLocation();
                let dist = (now_loc.x - loc.x).hypot(now_loc.y - loc.y);
                if t.elapsed().as_secs_f64() < 0.6 && dist < 8.0 {
                    self.trigger_click(ClickButton::Right);
                }
            }
        }
    }
);

impl IceBarItemView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        item: MenuBarItem,
        hover_rgba: [f64; 4],
        on_click: ItemClickCallback,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ItemViewIvars {
            item: RefCell::new(Some(item.clone())),
            on_click: RefCell::new(Some(on_click)),
            hover_rgba: Cell::new(hover_rgba),
            hovered: Cell::new(false),
            pressed: Cell::new(false),
            left_down: Cell::new(None),
            right_down: Cell::new(None),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            layer.setCornerRadius(6.0);
            unsafe {
                layer.setCornerCurve(kCACornerCurveContinuous);
            }
            layer.setMasksToBounds(true);
        }

        let tip = NSString::from_str(&item.display_name);
        view.setToolTip(Some(&tip));

        let opts = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                opts,
                Some(&*(Retained::as_ptr(&view) as *const AnyObject)),
                None,
            )
        };
        view.addTrackingArea(&tracking);
        view
    }

    fn apply_hover_bg(&self) {
        if let Some(layer) = self.layer() {
            let hovered = self.ivars().hovered.get();
            let pressed = self.ivars().pressed.get();
            if pressed || hovered {
                let [r, g, b, a] = self.ivars().hover_rgba.get();
                let alpha = if pressed { (a + 0.12).min(0.45) } else { a };
                let color = NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, alpha);
                let cg = color.CGColor();
                layer.setBackgroundColor(Some(&cg));
            } else {
                layer.setBackgroundColor(None);
            }
        }
    }

    fn trigger_click(&self, button: ClickButton) {
        let item = self.ivars().item.borrow().clone();
        let cb = self.ivars().on_click.borrow().clone();
        if let (Some(item), Some(cb)) = (item, cb) {
            cb(item, button);
        }
    }
}

pub struct IceBarPanel {
    panel: Retained<NSPanel>,
    is_open: bool,
    global_monitor: Option<Retained<AnyObject>>,
    local_monitor: Option<Retained<AnyObject>>,
}

impl IceBarPanel {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let style = NSWindowStyleMask::NonactivatingPanel
            | NSWindowStyleMask::Borderless
            | NSWindowStyleMask::FullSizeContentView;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, 36.0)),
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setTitle(&NSString::from_str("Ice Bar"));
        panel.setTitlebarAppearsTransparent(true);
        panel.setFloatingPanel(true);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setHidesOnDeactivate(false);
        panel.setBecomesKeyOnlyIfNeeded(true);
        let main_menu_level = CGWindowLevelForKey(CGWindowLevelKey::MainMenuWindowLevelKey) as isize;
        panel.setLevel(main_menu_level + 1);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::MoveToActiveSpace,
        );

        Self {
            panel,
            is_open: false,
            global_monitor: None,
            local_monitor: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    pub fn panel_window_number(&self) -> isize {
        self.panel.windowNumber()
    }

    /// Shows the dark rounded floating Ice Bar populated with on-demand captured items.
    /// All `CapturedItem` CGImages are consumed into lightweight NSImageViews owned solely by
    /// the panel's `contentView`; calling `close()` immediately drops `contentView` and frees all buffers.
    pub fn show(
        &mut self,
        mtm: MainThreadMarker,
        captured: Vec<CapturedItem>,
        config: &Config,
        anchor_mid_x: Option<f64>,
        status_message: Option<&str>,
        on_message_click: Option<ActionCallback>,
        on_item_click: ItemClickCallback,
        on_dismiss: DismissCallback,
    ) {
        // Clear any prior monitors/views before rebuilding.
        self.remove_monitors();
        self.panel.setContentView(None);

        let app = &config.appearance;
        let screen = NSScreen::mainScreen(mtm);
        let screen_frame = screen
            .as_ref()
            .map(|s| s.frame())
            .unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));
        let visible_frame = screen.as_ref().map(|s| s.visibleFrame()).unwrap_or(screen_frame);
        let menu_bar_h = (screen_frame.origin.y + screen_frame.size.height
            - (visible_frame.origin.y + visible_frame.size.height))
            .clamp(24.0, 48.0);
        let max_pill_w = (screen_frame.size.width - 24.0).max(240.0);

        let content_view = if captured.is_empty() {
            let msg = status_message.unwrap_or("No hidden menu bar items");
            build_message_pill(mtm, msg, app, max_pill_w, on_message_click)
        } else {
            build_items_pill(mtm, captured, app, max_pill_w, on_item_click)
        };

        let size = content_view.frame().size;
        let origin = compute_panel_origin(
            screen_frame,
            menu_bar_h,
            size,
            config.bar_location,
            anchor_mid_x,
            app.top_offset,
        );

        self.panel.setContentView(Some(&content_view));
        self.panel
            .setFrame_display(NSRect::new(origin, size), true);
        self.panel.orderFrontRegardless();
        self.is_open = true;

        self.install_dismiss_monitors(on_dismiss);
    }

    /// Closes the Ice Bar and deterministically frees all view/image buffers and event monitors.
    pub fn close(&mut self) {
        self.remove_monitors();
        if self.is_open {
            self.panel.orderOut(None);
            self.is_open = false;
        }
        // Detach content view so NSImageView -> NSImage -> CGImage refcounts drop to 0 immediately.
        self.panel.setContentView(None);
    }

    fn install_dismiss_monitors(&mut self, on_dismiss: DismissCallback) {
        let panel_win_num = self.panel_window_number();

        let dismiss_global = on_dismiss.clone();
        let global_block = RcBlock::new(move |_event: NonNull<NSEvent>| {
            dismiss_global();
        });
        let global_mask = NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown;
        self.global_monitor =
            NSEvent::addGlobalMonitorForEventsMatchingMask_handler(global_mask, &global_block);

        let dismiss_local = on_dismiss;
        let local_block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
            let event = unsafe { event_ptr.as_ref() };
            let etype = event.r#type();
            if etype == objc2_app_kit::NSEventType::KeyDown && event.keyCode() == 53 {
                dismiss_local();
                return std::ptr::null_mut();
            }
            if matches!(
                etype,
                objc2_app_kit::NSEventType::LeftMouseDown
                    | objc2_app_kit::NSEventType::RightMouseDown
            ) {
                let is_inside_panel = event.windowNumber() == panel_win_num;
                if !is_inside_panel {
                    dismiss_local();
                }
            }
            event_ptr.as_ptr()
        });
        let local_mask =
            NSEventMask::KeyDown | NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown;
        self.local_monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(local_mask, &local_block)
        };
    }

    fn remove_monitors(&mut self) {
        if let Some(m) = self.global_monitor.take() {
            unsafe { NSEvent::removeMonitor(&m) };
        }
        if let Some(m) = self.local_monitor.take() {
            unsafe { NSEvent::removeMonitor(&m) };
        }
    }
}

impl Drop for IceBarPanel {
    fn drop(&mut self) {
        self.close();
    }
}

fn style_pill_container(view: &NSView, app: &BarAppearance, height: f64) {
    view.setWantsLayer(true);
    if let Some(layer) = view.layer() {
        let [br, bg, bb, ba] = app.background_rgba;
        let bg_color = NSColor::colorWithSRGBRed_green_blue_alpha(br, bg, bb, ba).CGColor();
        layer.setBackgroundColor(Some(&bg_color));

        let [er, eg, eb, ea] = app.border_rgba;
        let border_color = NSColor::colorWithSRGBRed_green_blue_alpha(er, eg, eb, ea).CGColor();
        layer.setBorderColor(Some(&border_color));
        layer.setBorderWidth(app.border_width);

        let radius = if app.pill_shape {
            height / 2.0
        } else {
            app.corner_radius.min(height / 2.0)
        };
        layer.setCornerRadius(radius);
        unsafe {
            layer.setCornerCurve(kCACornerCurveContinuous);
        }
        layer.setMasksToBounds(true);
    }
}

fn build_message_pill(
    mtm: MainThreadMarker,
    msg: &str,
    app: &BarAppearance,
    max_width: f64,
    on_click: Option<ActionCallback>,
) -> Retained<NSView> {
    let height = app.min_height.max(34.0);
    let label = NSTextField::labelWithString(&NSString::from_str(msg), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
    label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
        0.92, 0.92, 0.95, 0.94,
    )));
    label.sizeToFit();
    let lsize = label.frame().size;
    let pad = (app.horizontal_padding + 10.0).max(18.0);
    let width = (lsize.width + pad * 2.0).clamp(160.0, max_width);
    let container_view = ClickableMessageView::new(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
        on_click,
    );
    let container: Retained<NSView> = Retained::into_super(container_view);
    style_pill_container(&container, app, height);

    let clamped_lw = lsize.width.min(width - pad * 2.0).max(40.0);
    let lx = ((width - clamped_lw) / 2.0).max(pad);
    let ly = ((height - lsize.height) / 2.0).round();
    label.setFrame(NSRect::new(
        NSPoint::new(lx, ly),
        NSSize::new(clamped_lw, lsize.height),
    ));
    container.addSubview(&label);
    container
}

fn build_items_pill(
    mtm: MainThreadMarker,
    captured: Vec<CapturedItem>,
    app: &BarAppearance,
    max_width: f64,
    on_item_click: ItemClickCallback,
) -> Retained<NSView> {
    let max_item_h = captured
        .iter()
        .map(|c| c.point_size.height)
        .fold(22.0_f64, f64::max);
    let height = (max_item_h + app.vertical_padding * 2.0).max(app.min_height);

    let mut total_w = app.horizontal_padding;
    let mut slots: Vec<(f64, f64, CapturedItem)> = Vec::with_capacity(captured.len());
    for (idx, cap) in captured.into_iter().enumerate() {
        let slot_w = (cap.point_size.width + 6.0).clamp(26.0, 72.0);
        let next_x = if idx > 0 {
            total_w + app.item_spacing
        } else {
            total_w
        };
        if next_x + slot_w + app.horizontal_padding > max_width && !slots.is_empty() {
            break;
        }
        slots.push((next_x, slot_w, cap));
        total_w = next_x + slot_w;
    }
    total_w += app.horizontal_padding;

    let container = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(total_w, height)),
    );
    style_pill_container(&container, app, height);

    for (x, slot_w, cap) in slots {
        let item_rect = NSRect::new(
            NSPoint::new(x, app.vertical_padding),
            NSSize::new(slot_w, height - app.vertical_padding * 2.0),
        );
        let slot_view = IceBarItemView::new(
            mtm,
            item_rect,
            cap.item.clone(),
            app.hover_rgba,
            on_item_click.clone(),
        );

        // Never fall back to NSRunningApplication(owner_pid).icon() — on macOS 26 all status
        // items share ControlCenter's PID and would render as identical Control Center icons.
        let ns_image: Option<Retained<NSImage>> = cap.image.map(|cg_img| {
            NSImage::initWithCGImage_size(
                NSImage::alloc(),
                &cg_img,
                NSSize::new(cap.point_size.width, cap.point_size.height),
            )
        });

        if let Some(img) = ns_image {
            let draw_w = cap.point_size.width.min(slot_w - 4.0).max(16.0);
            let draw_h = cap
                .point_size
                .height
                .min(item_rect.size.height - 2.0)
                .max(16.0);
            let img_view = NSImageView::initWithFrame(
                NSImageView::alloc(mtm),
                NSRect::new(
                    NSPoint::new(
                        (slot_w - draw_w) / 2.0,
                        (item_rect.size.height - draw_h) / 2.0,
                    ),
                    NSSize::new(draw_w, draw_h),
                ),
            );
            img_view.setImage(Some(&img));
            img_view.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            slot_view.addSubview(&img_view);
        } else {
            let lbl = NSTextField::labelWithString(&NSString::from_str("•"), mtm);
            lbl.setFont(Some(&NSFont::boldSystemFontOfSize(14.0)));
            lbl.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.85, 0.85, 0.9, 0.7,
            )));
            lbl.sizeToFit();
            let ls = lbl.frame().size;
            lbl.setFrameOrigin(NSPoint::new(
                (slot_w - ls.width) / 2.0,
                (item_rect.size.height - ls.height) / 2.0,
            ));
            slot_view.addSubview(&lbl);
        }

        container.addSubview(&slot_view);
    }

    container
}

fn compute_panel_origin(
    screen_frame: NSRect,
    menu_bar_h: f64,
    panel_size: NSSize,
    location: BarLocation,
    anchor_mid_x: Option<f64>,
    top_offset: f64,
) -> NSPoint {
    let origin_y =
        screen_frame.origin.y + screen_frame.size.height - menu_bar_h - panel_size.height - top_offset;
    let min_x = screen_frame.origin.x + 8.0;
    let max_x = (screen_frame.origin.x + screen_frame.size.width - panel_size.width - 8.0).max(min_x);

    let desired_x = match location {
        BarLocation::ScreenRight => max_x,
        BarLocation::MousePointer => {
            let mouse = NSEvent::mouseLocation();
            mouse.x - panel_size.width / 2.0
        }
        BarLocation::IceIcon => anchor_mid_x
            .map(|mid_x| mid_x - panel_size.width / 2.0)
            .unwrap_or(max_x),
    };

    let clamped_x = desired_x.clamp(min_x, max_x);
    let _ = CGPoint::ZERO;
    let _ = CGSize::ZERO;
    NSPoint::new(clamped_x, origin_y)
}
