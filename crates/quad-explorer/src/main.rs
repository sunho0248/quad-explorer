//! quad-explorer: lightweight multi-pane file manager for Windows.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod list_pane;
mod notify;
mod theme;

use std::backtrace::Backtrace;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use qx_core::{LayoutMode, WidePath};

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let bt = Backtrace::force_capture();
        let report = format!("quad-explorer panic: {info}\n\nBacktrace:\n{bt}\n");
        log::error!("{report}");

        let log_dir = qx_core::logging::default_log_dir();
        let _ = fs::create_dir_all(&log_dir);
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let crash_path = log_dir.join(format!("crash-{secs}.txt"));
        let _ = fs::write(&crash_path, report.as_bytes());
    }));
}

fn parse_args() -> app::StartupConfig {
    let mut layout_override: Option<LayoutMode> = None;
    let mut paths: Vec<WidePath> = Vec::new();
    let mut args = std::env::args_os().skip(1);

    while let Some(arg) = args.next() {
        let lossy = arg.to_string_lossy();
        if lossy == "--layout" {
            if let Some(val) = args.next()
                && let Some(mode) = LayoutMode::from_arg(&val.to_string_lossy())
            {
                layout_override = Some(mode);
            }
        } else if let Some(val) = lossy.strip_prefix("--layout=") {
            if let Some(mode) = LayoutMode::from_arg(val) {
                layout_override = Some(mode);
            }
        } else if !lossy.starts_with('-') && paths.len() < 4 {
            match WidePath::from_os_str(&arg) {
                Ok(p) => paths.push(p),
                Err(e) => log::warn!("ignoring invalid path argument '{}': {e}", lossy),
            }
        }
    }

    let layout = layout_override.unwrap_or_else(|| {
        if paths.is_empty() {
            LayoutMode::Four
        } else {
            LayoutMode::from_path_count(paths.len())
        }
    });

    app::StartupConfig { layout, paths }
}

fn main() {
    let _log_path = qx_core::logging::init_default();
    install_panic_hook();
    qx_win::user::set_process_dpi_aware_v2();

    let config = parse_args();
    if let Err(e) = app::run(config) {
        log::error!("fatal startup error: {e}");
        std::process::exit(1);
    }
}
