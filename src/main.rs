mod app;
mod capture;
mod cgs;
mod click;
mod config;
mod ice_bar;
mod menu_bar;
mod settings;

use std::env;

use objc2_core_graphics::CGImage;

fn run_probe(do_capture: bool) {
    let display = cgs::main_display_bounds();
    let screen_perm = cgs::has_screen_capture_permission();
    let ax_perm = cgs::is_accessibility_trusted();
    let space = cgs::active_space_id();

    println!("=== IceRust macOS Probe ===");
    println!(
        "Main display: ({:.0}, {:.0}) {:.0}x{:.0} | active_space={}",
        display.origin.x, display.origin.y, display.size.width, display.size.height, space
    );
    println!(
        "Permissions : screen_recording={} | accessibility={}",
        screen_perm, ax_perm
    );

    let items = menu_bar::list_menu_bar_items(false, true);
    println!("Menu bar items (active space): {}", items.len());
    println!(
        "{:<8} {:<7} {:<8} {:<24} {:<26} {}",
        "WID", "PID", "ON_SCR", "FRAME (x,y,w,h)", "DISPLAY_NAME", "TITLE"
    );
    for item in &items {
        let f = item.frame;
        println!(
            "{:<8} {:<7} {:<8} {:<24} {:<26} {}",
            item.window_id,
            item.owner_pid,
            item.is_on_screen,
            format!("{:.0},{:.0},{:.0}x{:.0}", f.origin.x, f.origin.y, f.size.width, f.size.height),
            truncate(&item.display_name, 25),
            item.title.as_deref().unwrap_or("<none>"),
        );
    }

    if do_capture {
        println!("\n=== On-Demand Capture Test (CGWindowListCreateImageFromArray) ===");
        let sample: Vec<_> = items
            .into_iter()
            .filter(|i| i.frame.size.width < 5000.0 && i.can_be_hidden())
            .take(8)
            .collect();
        let captured = capture::capture_items_once(&sample, 2.0, 24.0);
        let mut ok_count = 0usize;
        for c in &captured {
            if let Some(img) = &c.image {
                ok_count += 1;
                println!(
                    "  OK   wid={:<6} {:<22} px={}x{} pt={:.1}x{:.1}",
                    c.item.window_id,
                    truncate(&c.item.display_name, 21),
                    CGImage::width(Some(img)),
                    CGImage::height(Some(img)),
                    c.point_size.width,
                    c.point_size.height
                );
            } else {
                println!(
                    "  MISS wid={:<6} {:<22} (no CGImage; screen_recording={})",
                    c.item.window_id,
                    truncate(&c.item.display_name, 21),
                    screen_perm
                );
            }
        }
        println!("Captured {}/{} items; dropping buffers now.", ok_count, captured.len());
        drop(captured);
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("ice-rust — lightweight macOS menu bar manager & floating Ice Bar");
        println!("  ice-rust                 Start menu bar agent");
        println!("  ice-rust --no-hide       Start without expanding hidden divider (safe alongside original Ice)");
        println!("  ice-rust --probe         Inspect permissions & active-space menu bar items");
        println!("  ice-rust --capture-test  Probe + single-frame capture benchmark");
        println!("  ice-rust --demo-bar      Start agent and immediately open preview Ice Bar");
        println!("  ice-rust --settings      Start agent and immediately open Settings & Layout window");
        println!("  ice-rust --bench-cycle   Run idle -> open Ice Bar -> close lifecycle for vmmap profiling");
        return;
    }

    if args.iter().any(|a| a == "--diag-capture") {
        capture::diagnose_all_menu_bar_windows();
        return;
    }
    if args.iter().any(|a| a == "--request-screen-perm") {
        cgs::run_screen_capture_permission_helper();
        return;
    }
    if args.iter().any(|a| a == "--capture-test") {
        run_probe(true);
        return;
    }
    if args.iter().any(|a| a == "--probe") {
        run_probe(false);
        return;
    }

    let opts = app::RunOptions {
        demo_mode: args.iter().any(|a| a == "--demo-bar"),
        open_settings: args.iter().any(|a| a == "--settings"),
        no_hide: args.iter().any(|a| a == "--no-hide"),
        bench_cycle: args.iter().any(|a| a == "--bench-cycle"),
    };
    app::run_app(opts);
}
