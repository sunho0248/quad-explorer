//! quad-explorer: lightweight multi-pane file manager for Windows.

#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(all(feature = "test-hooks", any(qx_release_profile, not(debug_assertions))))]
compile_error!("the `test-hooks` feature is strictly forbidden in release builds");

#[cfg(all(not(test), any(qx_release_profile, not(debug_assertions))))]
const _: () = {
    assert!(
        !qx_core::TEST_HOOKS_ENABLED,
        "the `test-hooks` feature is strictly forbidden in release builds"
    );
    assert!(
        !qx_win::TEST_HELPERS_ENABLED,
        "the `test-helpers` feature is strictly forbidden in release builds"
    );
};

mod app;
mod file_ops_ui;
mod icons;
mod list_pane;
mod notify;
mod perf;
#[cfg(any(feature = "soak", test))]
mod soak;
mod theme;

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
#[cfg(feature = "soak")]
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use qx_core::{LayoutMode, WidePath};

/// Writes a crash report exclusively (`create_new(true)`) with a unique name so concurrent or
/// same-second crashes never overwrite earlier reports.
fn write_unique_crash_report(log_dir: &Path, report: &[u8]) {
    let _ = fs::create_dir_all(log_dir);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    for seq in 0..100u32 {
        let name = if seq == 0 {
            format!("crash-{secs}-{pid}.txt")
        } else {
            format!("crash-{secs}-{pid}-{seq}.txt")
        };
        let crash_path = log_dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&crash_path)
        {
            Ok(mut f) => {
                let _ = f.write_all(report);
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(move |info| {
        let bt = Backtrace::force_capture();
        let report = format!("quad-explorer panic: {info}\n\nBacktrace:\n{bt}\n");
        log::error!("{report}");
        let log_dir = qx_core::logging::current_log_dir();
        write_unique_crash_report(&log_dir, report.as_bytes());
    }));
}

fn parse_args() -> app::StartupConfig {
    let mut layout_override: Option<LayoutMode> = None;
    let mut paths: Vec<WidePath> = Vec::new();
    #[cfg(feature = "test-hooks")]
    let mut stall_unc_server: Option<String> = None;
    #[cfg(feature = "test-hooks")]
    let mut stall_uninterruptible = false;
    #[cfg(feature = "soak")]
    let mut soak_iters: Option<u64> = None;
    #[cfg(feature = "soak")]
    let mut soak_seconds: Option<u64> = None;
    #[cfg(feature = "soak")]
    let mut soak_sample_every: u64 = 100;
    #[cfg(feature = "soak")]
    let mut soak_out: Option<PathBuf> = None;
    #[cfg(feature = "soak")]
    let mut soak_ack: Option<PathBuf> = None;
    #[cfg(feature = "soak")]
    let mut soak_f10k: Option<WidePath> = None;
    #[cfg(feature = "soak")]
    let mut soak_src: Option<WidePath> = None;
    #[cfg(feature = "soak")]
    let mut soak_dst: Option<WidePath> = None;
    #[cfg(feature = "soak")]
    let mut soak_windows_menu = false;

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
        } else {
            #[cfg(feature = "soak")]
            {
                if lossy == "--soak" {
                    if let Some(val) = args.next()
                        && let Ok(n) = val.to_string_lossy().parse::<u64>()
                    {
                        soak_iters = Some(n);
                    }
                    continue;
                }
                if let Some(val) = lossy.strip_prefix("--soak=") {
                    if let Ok(n) = val.parse::<u64>() {
                        soak_iters = Some(n);
                    }
                    continue;
                }
                if lossy == "--soak-seconds" {
                    if let Some(val) = args.next()
                        && let Ok(s) = val.to_string_lossy().parse::<u64>()
                    {
                        soak_seconds = Some(s);
                    }
                    continue;
                }
                if lossy == "--soak-sample-every" {
                    if let Some(val) = args.next()
                        && let Ok(m) = val.to_string_lossy().parse::<u64>()
                    {
                        soak_sample_every = m.max(1);
                    }
                    continue;
                }
                if lossy == "--soak-out" {
                    soak_out = args.next().map(PathBuf::from);
                    continue;
                }
                if lossy == "--soak-ack" {
                    soak_ack = args.next().map(PathBuf::from);
                    continue;
                }
                if lossy == "--soak-f10k" {
                    if let Some(val) = args.next() {
                        soak_f10k = WidePath::from_os_str(&val).ok();
                    }
                    continue;
                }
                if lossy == "--soak-src" {
                    if let Some(val) = args.next() {
                        soak_src = WidePath::from_os_str(&val).ok();
                    }
                    continue;
                }
                if lossy == "--soak-dst" {
                    if let Some(val) = args.next() {
                        soak_dst = WidePath::from_os_str(&val).ok();
                    }
                    continue;
                }
                if lossy == "--soak-windows-menu" {
                    soak_windows_menu = true;
                    continue;
                }
            }
            #[cfg(feature = "test-hooks")]
            {
                if lossy == "--stall-unc" {
                    if let Some(val) = args.next() {
                        stall_unc_server = Some(val.to_string_lossy().into_owned());
                    }
                    continue;
                }
                if let Some(val) = lossy.strip_prefix("--stall-unc=") {
                    stall_unc_server = Some(val.to_string());
                    continue;
                }
                if lossy == "--stall-uninterruptible" {
                    stall_uninterruptible = true;
                    continue;
                }
            }
            if !lossy.starts_with('-') && paths.len() < 4 {
                match WidePath::from_os_str(&arg) {
                    Ok(p) => paths.push(p),
                    Err(e) => log::warn!("ignoring invalid path argument '{}': {e}", lossy),
                }
            }
        }
    }

    #[cfg(feature = "soak")]
    let soak_cfg = if let (Some(iters), Some(f10k_dir), Some(src_dir), Some(dst_dir)) =
        (soak_iters, soak_f10k, soak_src, soak_dst)
    {
        Some(soak::SoakConfig {
            iterations: iters,
            max_seconds: soak_seconds,
            sample_every: soak_sample_every,
            out_path: soak_out,
            ack_path: soak_ack,
            f10k_dir,
            src_dir,
            dst_dir,
            seed_name: "soak-seed.txt".encode_utf16().collect(),
            windows_menu: soak_windows_menu,
        })
    } else {
        None
    };

    #[cfg(feature = "soak")]
    let has_soak = soak_cfg.is_some();
    #[cfg(not(feature = "soak"))]
    let has_soak = false;

    let cli_override = layout_override.is_some() || !paths.is_empty() || has_soak;

    let layout = layout_override.unwrap_or_else(|| {
        if paths.is_empty() {
            LayoutMode::Four
        } else {
            LayoutMode::from_path_count(paths.len())
        }
    });

    app::StartupConfig {
        layout,
        paths,
        cli_override,
        resolve_default_config: true,
        config_paths: None,
        config_shutdown_timeout: qx_core::DEFAULT_CONFIG_SHUTDOWN_TIMEOUT,
        slow_net_ms: list_pane::DEFAULT_SLOW_NET_MS,
        #[cfg(feature = "soak")]
        soak: soak_cfg,
        #[cfg(any(test, feature = "test-hooks"))]
        io_hooks: {
            #[cfg(feature = "test-hooks")]
            {
                qx_core::io_pool::IoTestHooks {
                    open_hook: stall_unc_server.map(|srv| {
                        qx_core::io_pool::make_stalled_unc_hook(&srv, stall_uninterruptible)
                    }),
                    ..qx_core::io_pool::IoTestHooks::default()
                }
            }
            #[cfg(not(feature = "test-hooks"))]
            {
                qx_core::io_pool::IoTestHooks::default()
            }
        },
        #[cfg(any(test, feature = "test-hooks"))]
        config_hooks: qx_core::config_worker::ConfigTestHooks::default(),
        #[cfg(test)]
        perf_override: None,
    }
}

fn main() {
    // Zero filesystem I/O on startup thread: logger starts in memory and ConfigWorker
    // resolves portable/per-user paths + loads settings.toml / session.toml off-thread.
    let _log_path = qx_core::logging::init_default();
    install_panic_hook();
    qx_win::user::set_process_dpi_aware_v2();

    let config = parse_args();
    if let Err(e) = app::run(config) {
        log::error!("fatal startup error: {e}");
        std::process::exit(1);
    }
    #[cfg(feature = "soak")]
    if app::soak_failed() {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_reports_do_not_overwrite_same_second_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("qx-crash-test-{}-{nanos}", std::process::id()));
        write_unique_crash_report(&dir, b"first crash");
        write_unique_crash_report(&dir, b"second crash");

        let mut contents: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents, vec!["first crash", "second crash"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
