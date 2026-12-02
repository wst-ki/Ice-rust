use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGWindowID, CGWindowImageOption,
};

use crate::cgs;
use crate::menu_bar::MenuBarItem;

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
}

/// A single on-demand captured menu bar item.
/// Dropping this struct immediately releases its `CFRetained<CGImage>`.
pub struct CapturedItem {
    pub item: MenuBarItem,
    pub image: Option<CFRetained<CGImage>>,
    pub point_size: CGSize,
}

fn rect_union(a: Option<CGRect>, b: CGRect) -> CGRect {
    match a {
        None => b,
        Some(acc) => {
            let min_x = acc.origin.x.min(b.origin.x);
            let min_y = acc.origin.y.min(b.origin.y);
            let max_x = (acc.origin.x + acc.size.width).max(b.origin.x + b.size.width);
            let max_y = (acc.origin.y + acc.size.height).max(b.origin.y + b.size.height);
            CGRect::new(
                CGPoint::new(min_x, min_y),
                CGSize::new(max_x - min_x, max_y - min_y),
            )
        }
    }
}

/// Captures a single frame of the given menu bar items on demand.
/// Never caches across opens; caller owns and drops all images immediately when Ice Bar closes.
pub fn capture_items_once(
    items: &[MenuBarItem],
    backing_scale: f64,
    status_bar_thickness: f64,
) -> Vec<CapturedItem> {
    if items.is_empty() {
        return Vec::new();
    }

    let scale = if backing_scale > 0.0 { backing_scale } else { 2.0 };
    let option = CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution;

    let mut live_frames: Vec<(usize, CGWindowID, CGRect)> = Vec::with_capacity(items.len());
    let mut union_rect: Option<CGRect> = None;

    for (idx, item) in items.iter().enumerate() {
        let frame = cgs::window_frame(item.window_id).unwrap_or(item.frame);
        if frame.size.width <= 0.0 || frame.size.height <= 0.0 {
            continue;
        }
        union_rect = Some(rect_union(union_rect, frame));
        live_frames.push((idx, item.window_id, frame));
    }

    let mut images: Vec<Option<CFRetained<CGImage>>> = vec![None; items.len()];

    if let Some(u_rect) = union_rect {
        let wids: Vec<CGWindowID> = live_frames.iter().map(|(_, wid, _)| *wid).collect();
        // Only try composite capture when items are reasonably contiguous; huge gaps waste GPU memory.
        let composite = if u_rect.size.width <= 1200.0 {
            cgs::capture_windows_image(&wids, cgs::cg_rect_null(), option)
        } else {
            None
        };
        let expected_w = u_rect.size.width * scale;

        let composite_ok = composite.as_ref().is_some_and(|img| {
            let w = CGImage::width(Some(img)) as f64;
            w > 0.0 && (w - expected_w).abs() <= 4.0
        });

        if composite_ok {
            let comp = composite.expect("checked Some");
            for &(idx, _, frame) in &live_frames {
                let crop = CGRect::new(
                    CGPoint::new(
                        (frame.origin.x - u_rect.origin.x) * scale,
                        (frame.origin.y - u_rect.origin.y) * scale,
                    ),
                    CGSize::new(frame.size.width * scale, frame.size.height * scale),
                );
                images[idx] = CGImage::with_image_in_rect(Some(&comp), crop);
            }
            cgs::log_line(&format!(
                "capture composite ok: {} windows, union_w={:.0}",
                live_frames.len(),
                u_rect.size.width
            ));
            // `comp` is dropped here; cropped sub-images are dropped as soon as Ice Bar closes.
        } else {
            // Fallback: capture each window individually (handles offscreen/multi-display edge cases).
            let comp_w = composite
                .as_ref()
                .map(|img| CGImage::width(Some(img)))
                .unwrap_or(0);
            drop(composite);
            let default_h_px = status_bar_thickness * scale;
            let mut per_win_ok = 0usize;
            for &(idx, wid, frame) in &live_frames {
                let Some(img) = cgs::capture_windows_image(&[wid], cgs::cg_rect_null(), option)
                else {
                    continue;
                };
                let img_w = CGImage::width(Some(&img)) as f64;
                let img_h = CGImage::height(Some(&img)) as f64;
                if img_w <= 0.0 || img_h <= 0.0 {
                    continue;
                }
                per_win_ok += 1;
                if img_h > default_h_px + 2.0 {
                    let y = (img_h / 2.0 - default_h_px / 2.0).max(0.0);
                    let crop = CGRect::new(
                        CGPoint::new(0.0, y),
                        CGSize::new(
                            (frame.size.width * scale).min(img_w),
                            default_h_px.min(img_h - y),
                        ),
                    );
                    images[idx] = CGImage::with_image_in_rect(Some(&img), crop).or(Some(img));
                } else {
                    images[idx] = Some(img);
                }
            }
            cgs::log_line(&format!(
                "capture fallback per-window: {}/{} ok (composite_w={} expected_w={:.0})",
                per_win_ok,
                live_frames.len(),
                comp_w,
                expected_w
            ));
        }
    }

    items
        .iter()
        .cloned()
        .zip(images)
        .map(|(item, image)| {
            let point_size = match &image {
                Some(img) => CGSize::new(
                    CGImage::width(Some(img)) as f64 / scale,
                    CGImage::height(Some(img)) as f64 / scale,
                ),
                None => CGSize::new(
                    item.frame.size.width.clamp(18.0, 40.0),
                    status_bar_thickness.max(22.0),
                ),
            };
            CapturedItem {
                item,
                image,
                point_size,
            }
        })
        .collect()
}

struct RgbaBuffer {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

fn rasterize_rgba8(img: &CGImage) -> Option<RgbaBuffer> {
    let w = CGImage::width(Some(img));
    let h = CGImage::height(Some(img));
    if w == 0 || h == 0 || w > 1024 || h > 512 {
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

fn image_from_rgba8(buf: &RgbaBuffer) -> Option<CFRetained<CGImage>> {
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let bytes_per_row = buf.width * 4;
    let raw_ctx = unsafe {
        CGBitmapContextCreate(
            buf.pixels.as_ptr() as *mut c_void,
            buf.width,
            buf.height,
            8,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    };
    let ctx = unsafe { CFRetained::from_raw(NonNull::new(raw_ctx)?) };
    CGBitmapContextCreateImage(Some(&ctx))
}

/// Detects whether captured menu bar icons were rendered for a light menu bar (dark monochrome
/// symbols) and selectively inverts dark neutral pixels to crisp white for a dark floating pill,
/// leaving colored icons, colored rings/arcs, and white badges intact.
pub fn adapt_dark_icons_for_dark_pill(captured: &mut [CapturedItem]) {
    let mut buffers: Vec<Option<RgbaBuffer>> = Vec::with_capacity(captured.len());
    let mut neutral_luma_sum = 0.0_f64;
    let mut neutral_weight_sum = 0.0_f64;

    for cap in captured.iter() {
        let buf = cap.image.as_deref().and_then(rasterize_rgba8);
        if let Some(ref b) = buf {
            for px in b.pixels.chunks_exact(4) {
                let a = px[3];
                if a < 40 {
                    continue;
                }
                let af = a as f64;
                let r = ((px[0] as f64) * 255.0 / af).min(255.0);
                let g = ((px[1] as f64) * 255.0 / af).min(255.0);
                let bl = ((px[2] as f64) * 255.0 / af).min(255.0);
                let chroma = r.max(g).max(bl) - r.min(g).min(bl);
                if chroma <= 38.0 {
                    let luma = (0.299 * r + 0.587 * g + 0.114 * bl) / 255.0;
                    let w = af / 255.0;
                    neutral_luma_sum += luma * w;
                    neutral_weight_sum += w;
                }
            }
        }
        buffers.push(buf);
    }

    if neutral_weight_sum < 1.0 {
        return;
    }
    let avg_luma = neutral_luma_sum / neutral_weight_sum;
    let should_invert = avg_luma < 0.45;
    cgs::log_line(&format!(
        "dark-pill adapt: neutral_avg_luma={avg_luma:.3} invert={should_invert}"
    ));
    if !should_invert {
        return;
    }

    for (cap, maybe_buf) in captured.iter_mut().zip(buffers.into_iter()) {
        let Some(mut buf) = maybe_buf else {
            continue;
        };
        for px in buf.pixels.chunks_exact_mut(4) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let af = a as f64;
            let r = ((px[0] as f64) * 255.0 / af).min(255.0);
            let g = ((px[1] as f64) * 255.0 / af).min(255.0);
            let bl = ((px[2] as f64) * 255.0 / af).min(255.0);
            let chroma = r.max(g).max(bl) - r.min(g).min(bl);
            let luma = 0.299 * r + 0.587 * g + 0.114 * bl;

            if chroma <= 54.0 && luma < 175.0 {
                let w_chroma = ((54.0 - chroma) / 26.0).clamp(0.0, 1.0);
                let w_luma = ((175.0 - luma) / 48.0).clamp(0.0, 1.0);
                let w = w_chroma * w_luma;
                let inv = (254.0 - luma * 0.65).clamp(200.0, 254.0);
                let nr = r + (inv - r) * w;
                let ng = g + (inv - g) * w;
                let nb = bl + (inv - bl) * w;
                // Mild alpha lift for thin dark monochrome strokes so subtle outline icons remain crisp.
                let new_a = if luma < 95.0 && a >= 24 && a <= 220 && w > 0.6 {
                    (((af / 255.0).powf(0.78) * 255.0).round() as u32).min(255) as u8
                } else {
                    a
                };
                let naf = new_a as f64;
                px[0] = ((nr * naf / 255.0).round() as u32).min(new_a as u32) as u8;
                px[1] = ((ng * naf / 255.0).round() as u32).min(new_a as u32) as u8;
                px[2] = ((nb * naf / 255.0).round() as u32).min(new_a as u32) as u8;
                px[3] = new_a;
            }
        }
        if let Some(new_img) = image_from_rgba8(&buf) {
            cap.image = Some(new_img);
        }
    }
}
