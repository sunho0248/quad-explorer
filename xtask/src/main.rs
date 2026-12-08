//! Workspace automation tasks (`cargo xtask ...`).
//!
//! PR 1 provides `fixtures` (synthetic folder generator for manual and QA testing)
//! and `measure` (process idle CPU / memory / handle / GDI / USER / thread snapshot).
//! Full `perf` and `soak` harnesses arrive in PR 3 and PR 5 per docs/architecture.md §6.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fixtures") => cmd_fixtures(&args[1..]),
        Some("measure") => cmd_measure(&args[1..]),
        _ => {
            eprintln!("Usage:");
            eprintln!(
                "  cargo xtask fixtures <dir> <count>     Create a new folder with <count> synthetic files"
            );
            eprintln!(
                "  cargo xtask measure <exe> [args...]    Launch app, settle 3s, measure 10s idle CPU & counters"
            );
            Ok(())
        }
    }
}

fn cmd_fixtures(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.len() < 2 {
        return Err("usage: cargo xtask fixtures <dir> <count>".into());
    }
    let dir = Path::new(&args[0]);
    let count: usize = args[1].parse()?;
    // Refuse to reuse an existing folder so we never clobber user data.
    std::fs::create_dir(dir)?;
    for i in 0..count {
        let name = if i % 3 == 0 {
            format!("보고서_{i:05}_최종.xlsx")
        } else {
            format!("photo_{i:05}.jpg")
        };
        let _ = std::fs::File::create_new(dir.join(name))?;
    }
    println!("Created {count} files in {}", dir.display());
    Ok(())
}

fn cmd_measure(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.is_empty() {
        return Err("usage: cargo xtask measure <exe> [args...]".into());
    }
    let exe = PathBuf::from(&args[0]);
    let mut child = Command::new(&exe).args(&args[1..]).spawn()?;
    let pid = child.id();

    let bg_before = qx_win::metrics::system_busy_percent(500);
    std::thread::sleep(Duration::from_secs(3));
    let cpu0 = qx_win::metrics::process_cpu_ms(&child)?;
    std::thread::sleep(Duration::from_secs(10));
    let cpu1 = qx_win::metrics::process_cpu_ms(&child)?;
    let snap = qx_win::metrics::process_snapshot(&child, pid)?;
    let bg_after = qx_win::metrics::system_busy_percent(500);

    let _ = child.kill();
    let _ = child.wait();

    println!("Measured: {}", exe.display());
    println!("  idle CPU (10s): {:.2} ms", cpu1 - cpu0);
    println!(
        "  private bytes:  {:.2} MB",
        snap.private_bytes as f64 / 1_048_576.0
    );
    println!(
        "  working set:    {:.2} MB",
        snap.working_set_bytes as f64 / 1_048_576.0
    );
    println!("  handles:        {}", snap.handles);
    println!("  GDI objects:    {}", snap.gdi_objects);
    println!("  USER objects:   {}", snap.user_objects);
    println!("  threads:        {}", snap.threads);
    println!("  system CPU bg:  {bg_before:.1}% before, {bg_after:.1}% after");
    Ok(())
}
