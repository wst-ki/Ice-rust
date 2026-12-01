# AGENTS.md — Ice-rust

Project instructions for coding agents working in this repository. `CLAUDE.md` is a symlink to this file; edit `AGENTS.md`.

## Project Overview

`Ice-rust` is a public fork of `jordanbaird/Ice` focused on building a lightweight, low-memory **Rust** implementation of macOS menu bar hiding and a floating **Ice Bar** (dark rounded pill displaying hidden menu bar items with native click-through).

- **Core goals**:
  - Minimal idle memory footprint (`~10–20 MB` idle, `~25–45 MB` peak while the Ice Bar is open, releasing capture buffers immediately on close) compared to the SwiftUI upstream baseline (`~268 MB` resident over long uptime).
  - Pure Rust + thin `objc2` AppKit/CoreGraphics/`SkyLight`/`ScreenCaptureKit` bindings — no SwiftUI, no WebView/Tauri, no persistent background screen-capture stream.
  - Lightweight configuration (`serde` + `toml` + native `NSMenu`) rather than a heavy preferences window.
- **Reference upstream**: `upstream` tracks `https://github.com/jordanbaird/Ice.git`. Keep `main` easy to compare against upstream; do active Rust rewrite work on a dedicated development branch (e.g. `rust`).

## Repository & Privacy Hygiene (Public Repo)

This repository (`wst-ki/Ice-rust`) is **PUBLIC**.

- Local planning notes and internal docs live under `plan/`, `plans/`, and `docs/`, which are gitignored in `.gitignore`.
- **Never** force-add (`git add -f`) `plan/`, `plans/`, `docs/`, credentials, machine paths, or private infrastructure details into git commits.
- Keep tracked files (`src/`, `Cargo.toml`, `AGENTS.md`, `README.md`, build scripts) clean, self-contained, and safe for public open-source distribution.

## Local Build & Verification Conventions

- Target platform: macOS Apple Silicon (`arm64`, macOS 15+ / 26+).
- Toolchain: Rust (`cargo` / `rustc`) + Apple Command Line Tools (`clang`, `swiftc`, `codesign`, `lipo`, `MacOSX.sdk` with `ScreenCaptureKit.framework`); full `Xcode.app` is not required for the Rust build.
- TCC permissions (Screen Recording / Accessibility) require packaging into a signed `.app` bundle with `LSUIElement = true` and a stable local code signature (`codesign`).
- Always verify memory footprint (idle, open Ice Bar peak, post-close recovery) with `vmmap` / `footprint` against the upstream baseline.
