use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};

use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreateImage, CGBitmapContextGetData, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGWindowID, CGWindowImageOption,
};

use crate::cgs;
use crate::menu_bar::MenuBarItem;

#[derive(Clone)]
struct CachedRgba {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    point_size: CGSize,
}

const CACHE_MAGIC: &[u8; 8] = b"ICERUST1";

fn disk_cache_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/dev.wstki.IceRust/icons.bin"))
}

fn load_disk_cache() -> HashMap<CGWindowID, CachedRgba> {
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
    for _ in 0..count.min(64) {
        if off + 28 > bytes.len() {
            break;
        }
        let wid = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let w = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
        let h = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()) as usize;
        let pt_w = f64::from_le_bytes(bytes[off + 12..off + 20].try_into().unwrap());
        let pt_h = f64::from_le_bytes(bytes[off + 20..off + 28].try_into().unwrap());
        off += 28;
        let px_len = w.saturating_mul(h).saturating_mul(4);
        if w == 0 || h == 0 || px_len > 2_000_000 || off + px_len > bytes.len() {
            break;
        }
        map.insert(
            wid,
            CachedRgba {
                width: w,
                height: h,
                pixels: bytes[off..off + px_len].to_vec(),
                point_size: CGSize::new(pt_w, pt_h),
            },
        );
        off += px_len;
    }
    map
}

fn save_disk_cache(map: &HashMap<CGWindowID, CachedRgba>) {
    let Some(path) = disk_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut out = Vec::with_capacity(12 + map.len() * 18_000);
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&(map.len() as u32).to_le_bytes());
    for (&wid, entry) in map {
        out.extend_from_slice(&wid.to_le_bytes());
        out.extend_from_slice(&(entry.width as u32).to_le_bytes());
        out.extend_from_slice(&(entry.height as u32).to_le_bytes());
        out.extend_from_slice(&entry.point_size.width.to_le_bytes());
        out.extend_from_slice(&entry.point_size.height.to_le_bytes());
        out.extend_from_slice(&entry.pixels);
    }
    let _ = fs::write(path, out);
}

/// Ultra-lightweight CPU-only fallback store of the last known non-empty pixels per menu bar
/// window ID (~15 KB/icon, ~220 KB total, zero retained CGImage/IOSurface, persisted to Caches
/// so even cold launches inside a fullscreen Space render crisp icons immediately).
fn fallback_store() -> &'static Mutex<HashMap<CGWindowID, CachedRgba>> {
    static STORE: OnceLock<Mutex<HashMap<CGWindowID, CachedRgba>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(load_disk_cache()))
}

pub fn has_cached_icons() -> bool {
    !fallback_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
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

        let mut used_composite = false;
        if composite_ok {
            let comp = composite.expect("checked Some");
            let mut candidate: Vec<Option<CFRetained<CGImage>>> = vec![None; items.len()];
            let mut non_empty = 0usize;
            for &(idx, _, frame) in &live_frames {
                let crop = CGRect::new(
                    CGPoint::new(
                        (frame.origin.x - u_rect.origin.x) * scale,
                        (frame.origin.y - u_rect.origin.y) * scale,
                    ),
                    CGSize::new(frame.size.width * scale, frame.size.height * scale),
                );
                if let Some(sub) = CGImage::with_image_in_rect(Some(&comp), crop) {
                    if image_has_visible_pixels(&sub) {
                        non_empty += 1;
                    }
                    candidate[idx] = Some(sub);
                }
            }
            if non_empty > 0 {
                images = candidate;
                used_composite = true;
                cgs::log_line(&format!(
                    "capture composite ok: {}/{} non-empty (total={} union_w={:.0} img={}x{})",
                    non_empty,
                    live_frames.len(),
                    live_frames.len(),
                    u_rect.size.width,
                    CGImage::width(Some(&comp)),
                    CGImage::height(Some(&comp)),
                ));
            } else {
                cgs::log_line(&format!(
                    "capture composite returned BLANK transparent image (0/{} non-empty, img={}x{}); falling back to per-window",
                    live_frames.len(),
                    CGImage::width(Some(&comp)),
                    CGImage::height(Some(&comp)),
                ));
            }
            // `comp` is dropped here; cropped sub-images are dropped as soon as Ice Bar closes.
        }

        if !used_composite {
            // Fallback: capture each window individually (handles offscreen/multi-display & blank composite).
            let default_h_px = status_bar_thickness * scale;
            let mut per_win_ok = 0usize;
            let mut per_win_non_empty = 0usize;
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
                let final_img = if img_h > default_h_px + 2.0 {
                    let y = (img_h / 2.0 - default_h_px / 2.0).max(0.0);
                    let crop = CGRect::new(
                        CGPoint::new(0.0, y),
                        CGSize::new(
                            (frame.size.width * scale).min(img_w),
                            default_h_px.min(img_h - y),
                        ),
                    );
                    CGImage::with_image_in_rect(Some(&img), crop).unwrap_or(img)
                } else {
                    img
                };
                if image_has_visible_pixels(&final_img) {
                    per_win_non_empty += 1;
                }
                images[idx] = Some(final_img);
            }
            cgs::log_line(&format!(
                "capture fallback per-window: {}/{} ok, {}/{} non-empty (expected_w={:.0})",
                per_win_ok,
                live_frames.len(),
                per_win_non_empty,
                live_frames.len(),
                expected_w
            ));
        }
    }

    let active_wids: HashSet<CGWindowID> = items.iter().map(|i| i.window_id).collect();
    let mut reused_fallback = 0usize;
    let mut updated_any = false;
    let mut out = Vec::with_capacity(items.len());

    {
        let mut store = fallback_store().lock().unwrap_or_else(|e| e.into_inner());
        for (item, maybe_img) in items.iter().cloned().zip(images) {
            let live_buf = maybe_img.as_deref().and_then(rasterize_rgba8);
            let live_non_empty = live_buf
                .as_ref()
                .is_some_and(|b| b.pixels.chunks_exact(4).any(|px| px[3] >= 12));

            if live_non_empty {
                let buf = live_buf.expect("checked");
                let pt = CGSize::new(buf.width as f64 / scale, buf.height as f64 / scale);
                store.insert(
                    item.window_id,
                    CachedRgba {
                        width: buf.width,
                        height: buf.height,
                        pixels: buf.pixels,
                        point_size: pt,
                    },
                );
                updated_any = true;
                out.push(CapturedItem {
                    item,
                    image: maybe_img,
                    point_size: pt,
                });
            } else if let Some(cached) = store.get(&item.window_id) {
                reused_fallback += 1;
                let restored = image_from_rgba8(&RgbaBuffer {
                    width: cached.width,
                    height: cached.height,
                    pixels: cached.pixels.clone(),
                });
                out.push(CapturedItem {
                    item,
                    image: restored,
                    point_size: cached.point_size,
                });
            } else {
                // Never pass an all-transparent blank CGImage through as `Some`, so the UI can
                // render a crisp native symbol/label fallback (e.g. Control Center / Clock in fullscreen).
                let point_size = CGSize::new(
                    item.frame.size.width.clamp(22.0, 160.0),
                    status_bar_thickness.max(22.0),
                );
                out.push(CapturedItem {
                    item,
                    image: None,
                    point_size,
                });
            }
        }
        // Prune stale window IDs if store ever grows past active items + small margin.
        if store.len() > 48 {
            store.retain(|wid, _| active_wids.contains(wid));
        }
        if updated_any {
            save_disk_cache(&store);
        }
    }

    if reused_fallback > 0 {
        cgs::log_line(&format!(
            "capture restored {reused_fallback}/{} blank items from lightweight CPU snapshot",
            out.len()
        ));
    }

    out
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

#[allow(deprecated)]
pub fn diagnose_all_menu_bar_windows() {
    use objc2_core_graphics::{CGWindowListCreateImage, CGWindowListOption};
    cgs::log_line("=== DIAG CAPTURE START ===");
    let items = crate::menu_bar::list_menu_bar_items(false, true);
    let option = CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution;
    for item in &items {
        let f = item.frame;
        let img1 = cgs::capture_windows_image(&[item.window_id], cgs::cg_rect_null(), option);
        let (s1, px1) = summarize_img(img1.as_deref());
        #[allow(deprecated)]
        let img2 = CGWindowListCreateImage(
            cgs::cg_rect_null(),
            CGWindowListOption::OptionIncludingWindow,
            item.window_id,
            option,
        );
        let (s2, px2) = summarize_img(img2.as_deref());
        cgs::log_line(&format!(
            "diag wid={:<6} x={:<6.0} w={:<5.0} on={} title={:?} | fromArray={} (nz={}) | single={} (nz={})",
            item.window_id,
            f.origin.x,
            f.size.width,
            item.is_on_screen,
            item.title.as_deref().unwrap_or(""),
            s1,
            px1,
            s2,
            px2,
        ));
    }
    cgs::log_line("=== DIAG CAPTURE END ===");
}

fn summarize_img(img: Option<&CGImage>) -> (String, usize) {
    let Some(img) = img else {
        return ("None".to_string(), 0);
    };
    let w = CGImage::width(Some(img));
    let h = CGImage::height(Some(img));
    let nz = rasterize_rgba8(img)
        .map(|b| b.pixels.chunks_exact(4).filter(|p| p[3] >= 12).count())
        .unwrap_or(0);
    (format!("{w}x{h}"), nz)
}

pub fn count_non_empty(items: &[CapturedItem]) -> usize {
    items
        .iter()
        .filter(|c| c.image.as_deref().is_some_and(image_has_visible_pixels))
        .count()
}

fn image_has_visible_pixels(img: &CGImage) -> bool {
    let Some(buf) = rasterize_rgba8(img) else {
        return false;
    };
    buf.pixels.chunks_exact(4).any(|px| px[3] >= 12)
}

/// Builds an independent CGImage backed by CoreGraphics-owned memory (passing NULL data to
/// CGBitmapContextCreate) so dropping `RgbaBuffer` never causes a use-after-free or blank black image.
fn image_from_rgba8(buf: &RgbaBuffer) -> Option<CFRetained<CGImage>> {
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let bytes_per_row = buf.width * 4;
    let raw_ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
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
        std::ptr::copy_nonoverlapping(buf.pixels.as_ptr(), dst, buf.pixels.len());
    }
    CGBitmapContextCreateImage(Some(&ctx))
}

/// Per-icon dark-pill contrast adaptation: on macOS 26, onscreen system icons (e.g. Control
/// Center / Clock) and offscreen hidden items can simultaneously have opposite polarities
/// (light-bar black vs dark-bar white). Evaluate each icon's neutral pixels independently so
/// dark monochrome icons and dark numerals inside colored rings invert cleanly to white, while
/// white icons, colored app icons, and light-card badges stay untouched.
pub fn adapt_dark_icons_for_dark_pill(captured: &mut [CapturedItem]) {
    let mut inverted_cnt = 0usize;
    let mut evaluated_cnt = 0usize;

    for cap in captured.iter_mut() {
        let Some(mut buf) = cap.image.as_deref().and_then(rasterize_rgba8) else {
            continue;
        };

        let total_px = buf.width.saturating_mul(buf.height);
        let mut opaque_px = 0usize;
        let mut min_luma = 1.0_f64;
        let mut max_luma = 0.0_f64;

        let mut neutral_luma_sum = 0.0_f64;
        let mut neutral_weight_sum = 0.0_f64;
        let mut bright_neutral_weight = 0.0_f64;
        let mut dark_neutral_weight = 0.0_f64;

        for px in buf.pixels.chunks_exact(4) {
            let a = px[3];
            if a >= 24 {
                opaque_px += 1;
                let af = a as f64;
                let r = ((px[0] as f64) * 255.0 / af).min(255.0);
                let g = ((px[1] as f64) * 255.0 / af).min(255.0);
                let bl = ((px[2] as f64) * 255.0 / af).min(255.0);
                let luma = (0.299 * r + 0.587 * g + 0.114 * bl) / 255.0;
                min_luma = min_luma.min(luma);
                max_luma = max_luma.max(luma);
            }
            if a < 36 {
                continue;
            }
            let af = a as f64;
            let r = ((px[0] as f64) * 255.0 / af).min(255.0);
            let g = ((px[1] as f64) * 255.0 / af).min(255.0);
            let bl = ((px[2] as f64) * 255.0 / af).min(255.0);
            let chroma = r.max(g).max(bl) - r.min(g).min(bl);
            if chroma <= 42.0 {
                let luma = (0.299 * r + 0.587 * g + 0.114 * bl) / 255.0;
                let w = af / 255.0;
                neutral_luma_sum += luma * w;
                neutral_weight_sum += w;
                if luma >= 0.72 {
                    bright_neutral_weight += w;
                } else if luma <= 0.45 {
                    dark_neutral_weight += w;
                }
            }
        }

        // Never invert a flat solid monochrome block (e.g. a corrupted black capture).
        if total_px > 0 && opaque_px * 10 > total_px * 9 && (max_luma - min_luma) < 0.05 {
            continue;
        }

        if neutral_weight_sum < 1.0 {
            continue;
        }
        evaluated_cnt += 1;
        let icon_avg_luma = neutral_luma_sum / neutral_weight_sum;
        // Skip white-card icons (large bright neutral background) and already-white template icons.
        let is_white_card = bright_neutral_weight > dark_neutral_weight * 1.4 && icon_avg_luma >= 0.50;
        let should_invert = !is_white_card && (icon_avg_luma < 0.48 || dark_neutral_weight > bright_neutral_weight * 2.0);
        if !should_invert {
            continue;
        }

        inverted_cnt += 1;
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

    cgs::log_line(&format!(
        "dark-pill adapt (per-icon): inverted={inverted_cnt}/{evaluated_cnt} (total={})",
        captured.len()
    ));
}
