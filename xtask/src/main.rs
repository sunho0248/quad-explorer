//! Workspace automation tasks (`cargo xtask ...`).
//!
//! - `fixtures`: synthetic folders (1k, 10k, 100k mixed Korean/English names) for QA and `perf`.
//! - `perf`: the §5 budgets of docs/architecture.md against the release app; non-zero exit on a miss.
//! - `soak`: the §4.6 / B10 long-running leak soak test against the `--features soak` release app.
//! - `measure`: one-off idle snapshot of any executable.

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// Fixture folders made by `cargo xtask fixtures` (name, entry count).
const FIXTURES: [(&str, usize, Entries); 4] = [
    ("f1k", 1_000, listing_entry),
    ("f10k", 10_000, listing_entry),
    ("f100k", 100_000, listing_entry),
    ("ficons", 1_000, icon_churn_entry),
];
/// Name of entry `i` and whether it is a folder.
type Entries = fn(usize) -> (String, bool);

/// Mixed Korean/English names from `qx_core::listing::fixture_name`, 1 in 50 a folder.
fn listing_entry(i: usize) -> (String, bool) {
    (qx_core::listing::fixture_name(i), i.is_multiple_of(50))
}

/// 700 distinct extensions (more than the 512-entry type cache) and 300 `.ico` files (more than
/// the 256-entry per-file icon cache), so paging through it fills and evicts both caches.
fn icon_churn_entry(i: usize) -> (String, bool) {
    if i < 700 {
        (format!("t{i:04}.x{i}"), false)
    } else {
        (format!("i{i:04}.ico"), false)
    }
}
/// `spikes/ui-bench` load guard: above this whole-machine CPU load timings are not comparable.
const MAX_BACKGROUND_LOAD: f64 = 25.0;
/// `SW_SHOWNOACTIVATE`: the app paints but never takes the foreground, so the OS input stack
/// (TSF/IME, Language Bar) is not injected into it (see the B6 note in §5).
const SW_SHOWNOACTIVATE: u16 = 4;
/// Timed runs per time budget, after one untimed warm-up (§5).
const RUNS: usize = 7;

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fixtures") => cmd_fixtures(&args[1..]),
        Some("perf") => cmd_perf(&args[1..]),
        Some("soak") => cmd_soak(&args[1..]),
        Some("measure") => cmd_measure(&args[1..]),
        _ => {
            eprintln!("Usage:");
            eprintln!(
                "  cargo xtask fixtures [dir]             Create f1k, f10k, f100k under [dir] (default target/qx-fixtures)"
            );
            eprintln!(
                "  cargo xtask fixtures <dir> <count>     Create a new folder with <count> synthetic entries"
            );
            eprintln!(
                "  cargo xtask perf [--ci] [--exe <path>] [--fixtures <dir>]   Check the §5 budgets"
            );
            eprintln!(
                "  cargo xtask soak [--iterations N] [--hours H] [--windows-menu] [--fixtures <dir>] [--exe <path>]"
            );
            eprintln!(
                "                                         Run B10 soak test (default: --iterations 2000)"
            );
            eprintln!(
                "  cargo xtask measure <exe> [args...]    Launch app, settle 3s, measure 10s idle CPU & counters"
            );
            Ok(())
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn default_fixtures_dir() -> PathBuf {
    workspace_root().join("target").join("qx-fixtures")
}

/// Fills a NEW folder `dir` with `count` entries named by `entries`; files are under 600 bytes
/// (resident in the MFT, so 100k files stay small).
fn make_fixture(dir: &Path, count: usize, entries: Entries) -> Res<()> {
    std::fs::create_dir(dir)?; // refuse to reuse an existing folder: never clobber user data
    make_fixture_in(dir, count, entries)
}

/// Fills the empty folder `dir` that the caller just created.
fn make_fixture_in(dir: &Path, count: usize, entries: Entries) -> Res<()> {
    for i in 0..count {
        let (name, is_dir) = entries(i);
        let path = dir.join(name);
        if is_dir {
            std::fs::create_dir(path)?;
        } else {
            std::fs::File::create_new(path)?.set_len((i as u64 * 7919) % 600)?;
        }
    }
    Ok(())
}

fn cmd_fixtures(args: &[String]) -> Res<()> {
    if let [dir, count] = args {
        let count: usize = count.parse()?;
        make_fixture(Path::new(dir), count, listing_entry)?;
        println!("Created {count} entries in {dir}");
        return Ok(());
    }
    let root = args
        .first()
        .map_or_else(default_fixtures_dir, PathBuf::from);
    ensure_fixtures(&root)
}

/// Ownership marker INSIDE a fixture folder: written while the folder is still this run's
/// exclusive temp folder, so it is never created, written or deleted anywhere else.
const MARKER: &str = ".qx-fixture";

/// Creates the standard set under `root`, reusing folders this tool completed before.
///
/// Nothing outside the run's own temp folders is ever written or deleted by name. A fixture name
/// that exists without our marker inside (or with a changed entry count) stops the run before
/// anything is created, and the folder is kept. Each folder is built in a temp folder this run
/// creates exclusively, the marker is written inside it, and one rename that never replaces
/// publishes it; on failure only that temp folder is removed.
fn ensure_fixtures(root: &Path) -> Res<()> {
    ensure_fixture_subset(root, &FIXTURES)
}

fn ensure_fixture_subset(root: &Path, subset: &[(&str, usize, Entries)]) -> Res<()> {
    std::fs::create_dir_all(root)?;
    let mut reusable = vec![false; subset.len()];
    let mut conflicts = Vec::new();
    for (slot, &(name, count, _)) in reusable.iter_mut().zip(subset) {
        let dir = root.join(name);
        let owned = dir.join(MARKER).is_file() && std::fs::read_dir(&dir)?.count() == count + 1;
        if owned {
            *slot = true;
        } else if dir.exists() {
            conflicts.push(dir.display().to_string());
        }
    }
    if !conflicts.is_empty() {
        return Err(format!(
            "refusing to touch existing paths not made (or since changed) by `xtask fixtures`: {}. \
             Move them away or choose another root.",
            conflicts.join(", ")
        )
        .into());
    }
    let unique = format!("{}-{}", std::process::id(), now_us());
    for (&reuse, &(name, count, entries)) in reusable.iter().zip(subset) {
        if reuse {
            continue; // passed preflight as owned and complete
        }
        let dir = root.join(name);
        let t = Instant::now();
        publish_fixture(root, name, count, entries, &unique)?;
        println!(
            "Created {} ({count} entries) in {:.1} s",
            dir.display(),
            t.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// Builds `root/<name>.partial-<unique>` (created exclusively relative to `root`'s pinned handle
/// without `FILE_SHARE_DELETE`), writes the marker inside, then publishes it to `root/<name>` via
/// handle-bound no-replace `FileRenameInformationEx`. On any failure, deletes ONLY the exact
/// created folder handle relative to itself — never touching any path by name.
fn publish_fixture(
    root: &Path,
    name: &str,
    count: usize,
    entries: Entries,
    unique: &str,
) -> Res<()> {
    use qx_win::file_ops::{
        OpenAccess, ShareMode, create_relative_dir_exclusive, delete_owned_dir_tree_by_handle,
        open_existing_dir_follow, rename_by_handle_relative,
    };

    let root_wide = qx_core::WidePath::from_os_str(root.as_os_str())?.extended_cstr()?;
    let root_handle =
        open_existing_dir_follow(&root_wide, OpenAccess::DirCreateWrite, ShareMode::ReadWrite)?;

    let tmp_name_str = format!("{name}.partial-{unique}");
    let tmp_name_w: Vec<u16> = tmp_name_str.encode_utf16().collect();
    let final_name_w: Vec<u16> = name.encode_utf16().collect();

    // Exclusive create (`FILE_CREATE`) pinned without `FILE_SHARE_DELETE`: nobody else can swap,
    // rename, or delete this temp folder while we populate and publish (or clean up) it.
    let tmp_handle = create_relative_dir_exclusive(
        &root_handle,
        &tmp_name_w,
        OpenAccess::DirHoldDelete,
        ShareMode::ReadWrite,
    )?;
    let tmp = root.join(&tmp_name_str);

    let built = make_fixture_in(&tmp, count, entries)
        .and_then(|()| {
            std::fs::File::create_new(tmp.join(MARKER))?;
            Ok(())
        })
        .and_then(|()| {
            rename_by_handle_relative(&tmp_handle, &root_handle, &final_name_w, false, false)
                .map_err(|e| format!("publishing {name}: {e}").into())
        });
    if built.is_err() {
        let _ = delete_owned_dir_tree_by_handle(tmp_handle);
    }
    built
}

fn now_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros())
}

/// Waits up to 60 s for whole-machine CPU load below 25 % and returns the last reading. Locally
/// a busy machine is an error; in CI (`allow`) it is only a warning, as times are not enforced
/// exactly there.
fn wait_until_quiet(allow: bool) -> Res<f64> {
    let mut load = 0.0;
    for _ in 0..120 {
        load = qx_win::metrics::system_busy_percent(500);
        if load < MAX_BACKGROUND_LOAD {
            return Ok(load);
        }
    }
    let msg = format!("background CPU load {load:.0} % stays above {MAX_BACKGROUND_LOAD} %");
    if allow {
        eprintln!("warning: {msg}; timings may be inflated");
        Ok(load)
    } else {
        Err(format!("{msg}; stop other work (builds, indexing) and rerun").into())
    }
}

/// A launched app with its `QX_PERF_OUT` marks.
struct Run {
    child: Child,
    launched_us: u128,
    out: PathBuf,
}

impl Run {
    fn start(
        exe: &Path,
        dirs: &[&Path],
        env: &[(&str, &str)],
        out: &Path,
        profile_dir: &Path,
    ) -> Res<Self> {
        let _ = std::fs::remove_file(out);
        std::fs::create_dir_all(profile_dir)?;
        let mut cmd = Command::new(exe);
        cmd.args(dirs)
            .env("QX_PERF_OUT", out)
            .env("APPDATA", profile_dir)
            .env("LOCALAPPDATA", profile_dir)
            .show_window(SW_SHOWNOACTIVATE);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let launched_us = now_us();
        let child = cmd.spawn()?;
        Ok(Self {
            child,
            launched_us,
            out: out.to_path_buf(),
        })
    }

    /// All `key=value` lines so far (a key may repeat; values keep their order).
    fn marks(&self) -> HashMap<String, Vec<f64>> {
        let mut m: HashMap<String, Vec<f64>> = HashMap::new();
        for line in std::fs::read_to_string(&self.out)
            .unwrap_or_default()
            .lines()
        {
            if let Some((k, v)) = line.split_once('=')
                && let Ok(v) = v.trim().parse::<f64>()
            {
                m.entry(k.to_string()).or_default().push(v);
            }
        }
        m
    }

    fn wait_for(&mut self, key: &str, timeout: Duration) -> Res<HashMap<String, Vec<f64>>> {
        self.wait_for_count(key, 1, timeout)
    }

    fn wait_for_count(
        &mut self,
        key: &str,
        count: usize,
        timeout: Duration,
    ) -> Res<HashMap<String, Vec<f64>>> {
        let deadline = Instant::now() + timeout;
        loop {
            let m = self.marks();
            if m.get(key).map_or(0, Vec::len) >= count {
                return Ok(m);
            }
            if let Some(status) = self.child.try_wait()? {
                return Err(format!("app exited ({status}) before `{key}`").into());
            }
            if Instant::now() > deadline {
                return Err(format!("no `{key}` mark within {timeout:?}").into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn path_str(p: &Path) -> Res<&str> {
    p.to_str()
        .ok_or_else(|| format!("non-UTF-8 path {}", p.display()).into())
}

fn mark(m: &HashMap<String, Vec<f64>>, key: &str) -> Res<f64> {
    m.get(key)
        .and_then(|v| v.first().copied())
        .ok_or_else(|| format!("missing `{key}` mark").into())
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
}

#[derive(Default)]
struct Report {
    rows: Vec<String>,
    failures: Vec<String>,
    notes: Vec<String>,
}

impl Report {
    /// One budget row. `enforce` is false for report-only rows.
    fn row(
        &mut self,
        id: &str,
        what: &str,
        value: String,
        budget: String,
        ok: bool,
        enforce: bool,
    ) {
        let verdict = match (ok, enforce) {
            (true, _) => "pass",
            (false, true) => "**FAIL**",
            (false, false) => "over (report only)",
        };
        if !ok && enforce {
            self.failures
                .push(format!("{id} {what}: {value} > {budget}"));
        }
        println!("{id:4} {what:<44} {value:>22}  budget {budget:<12} {verdict}");
        self.rows.push(format!(
            "| {id} | {what} | {value} | {budget} | {verdict} |"
        ));
    }

    /// A time budget: median of `runs`, CI gets `scale` x the target.
    fn time(
        &mut self,
        id: &str,
        what: &str,
        runs: &mut [f64],
        target_ms: f64,
        scale: f64,
        load: f64,
    ) {
        let min = runs.iter().copied().fold(f64::INFINITY, f64::min);
        let med = median(runs);
        let budget = target_ms * scale;
        let value = format!(
            "{med:.1} ms (min {min:.1}, n={}, load {load:.0}%)",
            runs.len()
        );
        self.row(
            id,
            what,
            value,
            format!("{budget:.0} ms"),
            med <= budget,
            true,
        );
    }

    fn count(&mut self, id: &str, what: &str, value: f64, budget: f64, unit: &str, enforce: bool) {
        self.row(
            id,
            what,
            format!("{value:.2} {unit}"),
            format!("{budget} {unit}"),
            value <= budget,
            enforce,
        );
    }
}

struct PerfCfg {
    ci: bool,
    exe: PathBuf,
    fixtures: PathBuf,
    work: PathBuf,
}

fn cmd_perf(args: &[String]) -> Res<()> {
    let mut ci = false;
    let mut exe = None;
    let mut fixtures = default_fixtures_dir();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--ci" => ci = true,
            "--exe" => exe = it.next().map(PathBuf::from),
            "--fixtures" => fixtures = it.next().map(PathBuf::from).ok_or("--fixtures <dir>")?,
            other => return Err(format!("unknown perf argument `{other}`").into()),
        }
    }
    ensure_fixtures(&fixtures)?; // before the build: a refusal costs nothing
    let root = workspace_root();
    let exe = match exe {
        Some(e) => e,
        None => {
            let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .args(["build", "--release", "--locked", "-p", "quad-explorer"])
                .current_dir(&root)
                .status()?;
            if !status.success() {
                return Err("release build failed".into());
            }
            root.join("target")
                .join("release")
                .join("quad-explorer.exe")
        }
    };
    let work = root.join("target").join("qx-perf");
    std::fs::create_dir_all(&work)?;
    let cfg = PerfCfg {
        ci,
        exe,
        fixtures,
        work,
    };

    let mut r = Report::default();
    println!(
        "quad-explorer perf ({}): {}",
        if ci {
            "CI: times x3, counts exact"
        } else {
            "local: exact budgets"
        },
        cfg.exe.display()
    );
    perf_startup_and_navigation(&cfg, &mut r)?;
    perf_tab_switch(&cfg, &mut r)?;
    perf_idle(&cfg, &mut r)?;
    perf_churn(&cfg, &mut r)?;
    perf_keys_during_load(&cfg, &mut r)?;
    perf_scroll(&cfg, &mut r)?;
    perf_in_process(&cfg, &mut r)?;

    let mut md = String::from("# quad-explorer perf report\n\n");
    md += &format!(
        "Mode: {}. Exe: `quad-explorer.exe` (release).\n\n| # | metric | measured | budget | result |\n|---|---|---|---|---|\n",
        if ci {
            "CI (times x3, counts exact)"
        } else {
            "local (exact budgets)"
        }
    );
    for row in &r.rows {
        md += row;
        md.push('\n');
    }
    for n in &r.notes {
        md += &format!("\n{n}\n");
    }
    let report = cfg.work.join("perf-report.md");
    std::fs::write(&report, md)?;
    println!("\nReport: {}", report.display());
    if r.failures.is_empty() {
        println!("All enforced budgets met.");
        Ok(())
    } else {
        Err(format!("budgets missed:\n  {}", r.failures.join("\n  ")).into())
    }
}

/// B1 start (with restored 1-pane 1k session), B2 10k navigation, B3 100k first rows / complete:
/// one warm-up then `RUNS` launches.
fn perf_startup_and_navigation(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let scale = if cfg.ci { 3.0 } else { 1.0 };
    let out = cfg.work.join("marks.txt");
    let f1k = cfg.fixtures.join("f1k");
    let f10k = cfg.fixtures.join("f10k");
    let f100k = cfg.fixtures.join("f100k");

    // Prepare an isolated temp profile with a saved 1-pane session pointing at `f1k` so B1
    // measures startup with a real restored session (§5 B1).
    let b1_profile = cfg.work.join("b1-profile");
    let b1_cfg_dir = b1_profile.join("quad-explorer");
    std::fs::create_dir_all(&b1_cfg_dir)?;
    qx_core::Settings::default().save(&b1_cfg_dir.join("settings.toml"))?;
    let b1_session = qx_core::SessionState {
        layout: qx_core::LayoutMode::Single,
        split_x: 0.5,
        split_y: 0.5,
        active_pane: 0,
        window: None,
        panes: vec![qx_core::SessionPane {
            tabs: vec![qx_core::SessionTab {
                path: qx_core::WidePath::from_os_str(f1k.as_os_str())?,
                sort: qx_core::SortSpec::default(),
            }],
            active_tab: 0,
            columns: qx_core::ColumnWidths::default(),
        }],
    };
    b1_session.save(&b1_cfg_dir.join("session.toml"))?;
    let empty_profile = cfg.work.join("perf-profile");

    let (mut b1, mut b2, mut b3a, mut b3b) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut load: f64 = 0.0;
    let mut private_100k = 0.0;
    for i in 0..=RUNS {
        load = load.max(wait_until_quiet(cfg.ci)?);
        // B1: launch with NO CLI path args so the app loads settings.toml + restores session.toml,
        // and require `first_frame` / `complete_painted` to match the restored 1-pane `f1k` session.
        let mut run = Run::start(
            &cfg.exe,
            &[],
            &[
                ("QX_PERF_EXPECT_PATH", path_str(&f1k)?),
                ("QX_PERF_EXPECT_PANES", "1"),
            ],
            &out,
            &b1_profile,
        )?;
        let m = run.wait_for("complete_painted", Duration::from_secs(20))?;
        let first = (mark(&m, "first_frame")? - run.launched_us as f64) / 1000.0;
        drop(run);

        // B2 and B3 are navigations in a running app (from the 1k folder), not part of startup.
        let mut run = Run::start(
            &cfg.exe,
            &[&f1k],
            &[("QX_PERF_NAV", path_str(&f10k)?)],
            &out,
            &empty_profile,
        )?;
        let m = run.wait_for("nav2_complete_painted", Duration::from_secs(20))?;
        let nav10 = (mark(&m, "nav2_complete_painted")? - mark(&m, "nav2_start")?) / 1000.0;
        drop(run);

        let mut run = Run::start(
            &cfg.exe,
            &[&f1k],
            &[("QX_PERF_NAV", path_str(&f100k)?)],
            &out,
            &empty_profile,
        )?;
        // The second `private_bytes` is written when the 100k folder is complete.
        let m = run.wait_for_count("private_bytes", 2, Duration::from_secs(60))?;
        let start = mark(&m, "nav2_start")?;
        let rows = (mark(&m, "nav2_rows_painted")? - start) / 1000.0;
        let done = (mark(&m, "nav2_complete_painted")? - start) / 1000.0;
        private_100k = m
            .get("private_bytes")
            .and_then(|v| v.get(1))
            .copied()
            .unwrap_or(0.0)
            / 1_048_576.0;
        drop(run);

        if i > 0 {
            b1.push(first);
            b2.push(nav10);
            b3a.push(rows);
            b3b.push(done);
        }
    }
    r.time(
        "B1",
        "start → first composed frame (session, 1k)",
        &mut b1,
        120.0,
        scale,
        load,
    );
    r.time(
        "B2",
        "navigate 10k → complete, sorted, painted",
        &mut b2,
        30.0,
        scale,
        load,
    );
    r.time(
        "B3",
        "navigate 100k → first rows painted",
        &mut b3a,
        50.0,
        scale,
        load,
    );
    r.time(
        "B3",
        "navigate 100k → complete, sorted, painted",
        &mut b3b,
        200.0,
        scale,
        load,
    );
    r.row(
        "B3",
        "private bytes with 100k listed",
        format!("{private_100k:.1} MB"),
        "-".into(),
        true,
        false,
    );
    Ok(())
}

/// B5: tab switch with both listings in memory (the app's scripted `tab_switch_ms` marks).
fn perf_tab_switch(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let load = wait_until_quiet(cfg.ci)?;
    let out = cfg.work.join("marks.txt");
    let f10k = cfg.fixtures.join("f10k");
    let mut run = Run::start(
        &cfg.exe,
        &[&f10k],
        &[("QX_PERF_SCRIPT", "tab_switch")],
        &out,
        &cfg.work.join("perf-profile"),
    )?;
    let m = run.wait_for("tab_switch_done", Duration::from_secs(60))?;
    let mut v = m.get("tab_switch_ms").cloned().unwrap_or_default();
    if v.len() < RUNS {
        return Err(format!("only {} tab switches measured", v.len()).into());
    }
    let scale = if cfg.ci { 3.0 } else { 1.0 };
    r.time(
        "B5",
        "tab switch (10k, listing in memory)",
        &mut v,
        16.0,
        scale,
        load,
    );
    Ok(())
}

/// B6 idle counters and B7 idle CPU with 4 panes x 10k, 3 s settle + 10 s idle.
///
/// B7 uses per-thread `QueryThreadCycleTime` rather than only `GetProcessTimes`: the latter
/// advances in 15.625 ms timer ticks and charges whichever thread ran at the tick, including
/// OS threads (thread-pool workers of the loader, RPC/COM, DWM) that the app does not run. App
/// threads are the UI (main) thread and every thread named `qx-*`; they must use 0 cycles.
fn perf_idle(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    use qx_win::metrics::{ThreadSample, process_cpu_ms, process_snapshot, process_thread_samples};
    let out = cfg.work.join("marks.txt");
    let f10k = cfg.fixtures.join("f10k");
    let mut run = Run::start(
        &cfg.exe,
        &[&f10k, &f10k, &f10k, &f10k],
        &[],
        &out,
        &cfg.work.join("perf-profile"),
    )?;
    run.wait_for("complete_painted", Duration::from_secs(30))?;
    std::thread::sleep(Duration::from_secs(3));
    let pid = run.child.id();

    let cpu0 = process_cpu_ms(&run.child)?;
    let t0 = process_thread_samples(pid)?;
    std::thread::sleep(Duration::from_secs(10));
    let t1 = process_thread_samples(pid)?;
    let cpu1 = process_cpu_ms(&run.child)?;
    let snap = process_snapshot(&run.child, pid)?;

    let main_tid = t1.iter().min_by_key(|t| t.created).map(|t| t.tid);
    let is_app = |t: &ThreadSample| Some(t.tid) == main_tid || t.name.starts_with("qx-");
    let (mut app_cycles, mut os_cycles) = (0u64, 0u64);
    let mut busy = Vec::new();
    for t in &t1 {
        let before = t0.iter().find(|b| b.tid == t.tid).map_or(0, |b| b.cycles);
        let d = t.cycles.saturating_sub(before);
        if is_app(t) {
            app_cycles += d;
            if d > 0 {
                busy.push(format!("{} ({}): {d} cycles", t.name, t.tid));
            }
        } else {
            os_cycles += d;
        }
    }
    for t in t0.iter().filter(|t| is_app(t)) {
        if !t1.iter().any(|n| n.tid == t.tid) {
            busy.push(format!(
                "{} ({}) exited during the idle window",
                t.name, t.tid
            ));
            app_cycles += 1;
        }
    }
    let app_threads = t1.iter().filter(|t| is_app(t)).count();

    r.count(
        "B6",
        "idle private bytes (4 x 10k)",
        snap.private_bytes as f64 / 1_048_576.0,
        25.0,
        "MB",
        true,
    );
    r.count(
        "B6",
        "idle working set (4 x 10k)",
        snap.working_set_bytes as f64 / 1_048_576.0,
        35.0,
        "MB",
        true,
    );
    r.count("B6", "threads", f64::from(snap.threads), 6.0, "", true);
    // 300: about 70 of these are the OS-owned shell icon cache, created once (§5 B6 note);
    // `perf_churn` proves the count does not grow.
    r.count("B6", "handles", f64::from(snap.handles), 300.0, "", true);
    r.count(
        "B6",
        "GDI objects",
        f64::from(snap.gdi_objects),
        100.0,
        "",
        true,
    );
    r.count(
        "B6",
        "USER objects",
        f64::from(snap.user_objects),
        60.0,
        "",
        true,
    );
    r.count(
        "B7",
        "idle CPU cycles, app threads (10 s)",
        app_cycles as f64,
        0.0,
        "cycles",
        true,
    );
    r.notes.push(format!(
        "B7 detail: {app_threads} app threads (UI + `qx-*`), {} OS threads. OS threads used {os_cycles} \
         cycles; `GetProcessTimes` delta {:.3} ms (tick-granular, includes OS threads). Busy app \
         threads: {}.",
        t1.len() - app_threads,
        cpu1 - cpu0,
        if busy.is_empty() { "none".to_string() } else { busy.join(", ") }
    ));
    println!(
        "     OS threads: {os_cycles} cycles; process times {:.3} ms",
        cpu1 - cpu0
    );
    Ok(())
}

/// B11 input while a 100k folder streams: Down keys are posted to pane 1 one at a time from
/// another thread of the app between the first rows and completion; each sample is post → the
/// pane's key handler runs. No input budget is stated elsewhere, so the target is one 60 Hz
/// frame (16 ms) for the median, as for every §5 time (CI x3); the slowest key, which arrives
/// while the completion step and its full repaint run, is reported but not enforced.
fn perf_keys_during_load(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let scale = if cfg.ci { 3.0 } else { 1.0 };
    let out = cfg.work.join("marks.txt");
    let (f1k, f100k) = (cfg.fixtures.join("f1k"), cfg.fixtures.join("f100k"));
    let mut launches = Vec::new();
    let mut load: f64 = 0.0;
    for _ in 0..3 {
        load = load.max(wait_until_quiet(cfg.ci)?);
        let mut run = Run::start(
            &cfg.exe,
            &[&f1k],
            &[("QX_PERF_NAV", path_str(&f100k)?), ("QX_PERF_KEYS", "1")],
            &out,
            &cfg.work.join("perf-profile"),
        )?;
        let m = run.wait_for("keys_done", Duration::from_secs(60))?;
        launches.push((
            m.get("key_ms").cloned().unwrap_or_default(),
            m.contains_key("key_timeout"),
        ));
    }
    let (value, ok) = keys_gate(&launches, 16.0 * scale);
    r.row(
        "B11",
        "key input while 100k streams → handled",
        format!("{value} (load {load:.0}%)"),
        format!("{:.0} ms", 16.0 * scale),
        ok,
        true,
    );
    let max = launches
        .iter()
        .flat_map(|l| &l.0)
        .copied()
        .fold(0.0, f64::max);
    r.row(
        "B11",
        "slowest key (lands on completion + repaint)",
        format!("{max:.2} ms"),
        format!("{:.0} ms", 16.0 * scale),
        max <= 16.0 * scale,
        false,
    );
    Ok(())
}

/// The app's B11 key timeout (`perf.rs` `KEY_TIMEOUT`).
const KEY_TIMEOUT_MS: f64 = 1000.0;

/// B11 gate over (samples, timed out) per launch: every launch handled at least one key while
/// loading and none waited past the app's timeout; then the pooled median is within `budget_ms`.
fn keys_gate(launches: &[(Vec<f64>, bool)], budget_ms: f64) -> (String, bool) {
    if launches.is_empty() {
        return ("no launch".into(), false);
    }
    for (i, (samples, timed_out)) in launches.iter().enumerate() {
        if samples.is_empty() {
            return (
                format!("launch {}: no key handled while loading", i + 1),
                false,
            );
        }
        // The sample check holds even if the app's timeout flag was missed.
        if *timed_out || samples.iter().any(|&ms| ms >= KEY_TIMEOUT_MS) {
            return (format!("launch {}: a key waited 1 s or more", i + 1), false);
        }
    }
    let mut all: Vec<f64> = launches.iter().flat_map(|l| &l.0).copied().collect();
    let med = median(&mut all);
    (
        format!("{med:.2} ms median (n={})", all.len()),
        med <= budget_ms,
    )
}

/// B6 zero growth: the app opens the icon-churn folder, pages through it (filling and evicting
/// the type and per-file icon caches, starting and stopping the shell thread), goes back and
/// settles, six times. Counts after the warm-up cycle (which initialises the OS icon cache) are
/// the baseline; no later cycle may be above it (a drop is not a leak).
fn perf_churn(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let out = cfg.work.join("marks.txt");
    let f1k = cfg.fixtures.join("f1k");
    let ficons = cfg.fixtures.join("ficons");
    let mut run = Run::start(
        &cfg.exe,
        &[&f1k],
        &[("QX_PERF_CHURN", path_str(&ficons)?)],
        &out,
        &cfg.work.join("perf-profile"),
    )?;
    let m = run.wait_for("churn_done", Duration::from_secs(120))?;
    if let Err(why) = churn_measured(&m, FICONS_ROWS) {
        r.row(
            "B6",
            "icon/folder churn measured",
            why,
            "valid run".into(),
            false,
            true,
        );
        return Ok(());
    }
    for (key, what) in [
        ("churn_handles", "handles"),
        ("churn_gdi", "GDI objects"),
        ("churn_user", "USER objects"),
    ] {
        let v = m.get(key).cloned().unwrap_or_default();
        let (base, delta, ok) = churn_growth(&v).ok_or("no churn samples")?;
        r.row(
            "B6",
            &format!("{what} growth over 5 icon/folder churn cycles"),
            format!("{delta:+} (baseline {base}, samples {:?})", &v[1..]),
            "≤ 0".into(),
            ok,
            true,
        );
    }
    Ok(())
}

/// B6 zero-growth gate for one counter: the first sample (after the warm-up cycle) is the
/// baseline, and any later sample above it fails; a drop (the OS freeing something) passes.
/// Returns (baseline, largest signed change from it, pass); `None` without later samples.
fn churn_growth(v: &[f64]) -> Option<(f64, f64, bool)> {
    let (base, rest) = v.split_first()?;
    let delta = rest.iter().map(|x| x - base).reduce(f64::max)?;
    Some((*base, delta, delta <= 0.0))
}

/// Rows the app lists for the `ficons` fixture: its entries plus the ownership marker.
const FICONS_ROWS: f64 = 1_001.0;
/// Churn cycles the app runs (`perf.rs` `CHURN_CYCLES`): warm-up + 5 measured.
const CHURN_CYCLES: usize = 6;

/// Zero growth means something only if the churn really ran: six positive samples per counter,
/// the full fixture listed every cycle, and both icon caches evicting during the measured cycles.
fn churn_measured(m: &HashMap<String, Vec<f64>>, rows: f64) -> Result<(), String> {
    let get = |k: &str| m.get(k).cloned().unwrap_or_default();
    for key in ["churn_handles", "churn_gdi", "churn_user"] {
        let v = get(key);
        if v.len() != CHURN_CYCLES || v.iter().any(|&x| x <= 0.0) {
            return Err(format!(
                "{key}: {v:?}, want {CHURN_CYCLES} positive samples"
            ));
        }
    }
    let listed = get("churn_rows");
    if listed.len() != CHURN_CYCLES || listed.iter().any(|&x| x != rows) {
        return Err(format!(
            "churn folder rows {listed:?}, want {CHURN_CYCLES} x {rows}"
        ));
    }
    for key in ["churn_type_evictions", "churn_file_evictions"] {
        // Cumulative counts: every measured cycle must have evicted from this cache.
        let v = get(key);
        if v.len() != CHURN_CYCLES || !v.windows(2).all(|w| w[1] > w[0]) {
            return Err(format!(
                "{key}: {v:?}, want an eviction in every measured cycle"
            ));
        }
    }
    Ok(())
}

/// B8 frame-rate gate: frames per second against the display's own refresh rate.
fn b8_frame_rate_ok(fps: f64, display_hz: f64) -> bool {
    display_hz > 0.0 && fps >= 0.99 * display_hz
}

/// B8: scroll 4 panes x 10k by 7 px per composed frame. Report-only in CI (no GPU, virtual display).
fn perf_scroll(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let load = wait_until_quiet(cfg.ci)?;
    let out = cfg.work.join("marks.txt");
    let f10k = cfg.fixtures.join("f10k");
    let mut run = Run::start(
        &cfg.exe,
        &[&f10k, &f10k, &f10k, &f10k],
        &[("QX_PERF_SCROLL", "1")],
        &out,
        &cfg.work.join("perf-profile"),
    )?;
    run.wait_for("scroll_start", Duration::from_secs(30))?;
    let (cpu0, t0) = (qx_win::metrics::process_cpu_ms(&run.child)?, Instant::now());
    let m = run.wait_for("scroll_done", Duration::from_secs(60))?;
    let cpu = qx_win::metrics::process_cpu_ms(&run.child)? - cpu0;
    let core_pct = 100.0 * cpu / (t0.elapsed().as_secs_f64() * 1000.0);
    let fps = mark(&m, "fps")?;
    // Read by the app from the monitor's display settings (or DWM), not from its own frames.
    let display_hz = mark(&m, "display_hz")?;
    let enforce = !cfg.ci;
    r.row(
        "B8",
        "scroll 4 panes: frame rate vs display refresh",
        format!("{fps:.1} fps on a {display_hz:.1} Hz display (load {load:.0}%)"),
        "≥ 99 %".into(),
        b8_frame_rate_ok(fps, display_hz),
        enforce,
    );
    r.count(
        "B8",
        "janky frames (of 750)",
        mark(&m, "janky")?,
        7.0,
        "",
        enforce,
    );
    r.count(
        "B8",
        "CPU while scrolling",
        core_pct,
        25.0,
        "% core",
        enforce,
    );
    Ok(())
}

/// B4 (release `qx-core` perf test) and B9 (bytes per entry of a 100k fixture listing + view).
fn perf_in_process(cfg: &PerfCfg, r: &mut Report) -> Res<()> {
    let l = qx_core::listing::fixture_listing(100_000);
    // The view holds two u32 per entry (`indices` + `name_order`).
    let per_entry = (l.non_name_bytes() + l.len() * 2 * size_of::<u32>()) / l.len();
    r.count(
        "B9",
        "bytes per entry incl. sort key + view",
        per_entry as f64,
        150.0,
        "B",
        true,
    );

    let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args([
            "test",
            "--release",
            "--locked",
            "-p",
            "qx-core",
            "--lib",
            "--",
            "--ignored",
            "perf_resort",
            "--nocapture",
        ])
        .env("QX_PERF_TIME_SCALE", if cfg.ci { "3" } else { "1" })
        .current_dir(workspace_root())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout
        .lines()
        .filter(|l| l.starts_with("B4") || l.starts_with("full name sort"))
    {
        println!("     {line}");
        r.notes.push(format!("{line}  "));
    }
    r.row(
        "B4",
        "re-sort 100k (name ≤15 ms, size/date/type ≤5 ms)",
        if output.status.success() {
            "within"
        } else {
            "exceeded"
        }
        .into(),
        if cfg.ci { "x3" } else { "x1" }.into(),
        output.status.success(),
        true,
    );
    Ok(())
}

fn cmd_measure(args: &[String]) -> Res<()> {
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

// =================================================================================================
// B10 Soak test (`cargo xtask soak`, docs/architecture.md §4.6, §5 B10)
// =================================================================================================

/// Default CI iteration count (§4.6 & §7 CI).
const SOAK_DEFAULT_ITERATIONS: u64 = 2_000;
/// Sample external counters every N iterations (§4.6).
const SOAK_DEFAULT_SAMPLE_EVERY: u64 = 100;
/// Ignore the first N iterations while caches fill (§4.6).
const SOAK_DEFAULT_WARMUP: u64 = 200;
/// Max stall time waiting for the next sample checkpoint before aborting.
const SOAK_STALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Idle settle wait before sampling quiesced threads at baseline and end (> 2 s worker idle exit).
const SOAK_QUIESCE_WAIT: Duration = Duration::from_millis(3_000);
/// Number of idle samples taken at both baseline and end under the same quiesced condition.
const SOAK_QUIESCE_SAMPLES: usize = 3;
/// Spacing between consecutive quiesced idle samples.
const SOAK_QUIESCE_STEP: Duration = Duration::from_millis(500);

/// §4.6 growth caps (from post-warmup baseline to the end) plus per-1k-iteration slope caps.
const SOAK_MAX_PRIVATE_GROWTH_BYTES: f64 = 2.0 * 1_048_576.0;
const SOAK_MAX_PRIVATE_SLOPE_PER_1K: f64 = 512.0 * 1024.0;
const SOAK_MAX_HANDLES_GROWTH: f64 = 20.0;
const SOAK_MAX_HANDLES_SLOPE_PER_1K: f64 = 2.0;
const SOAK_MAX_GDI_GROWTH: f64 = 10.0;
const SOAK_MAX_GDI_SLOPE_PER_1K: f64 = 1.0;
const SOAK_MAX_USER_GROWTH: f64 = 10.0;
const SOAK_MAX_USER_SLOPE_PER_1K: f64 = 1.0;
const SOAK_MAX_THREADS_GROWTH: f64 = 0.0;

#[derive(Debug, Clone, Copy)]
struct SoakSample {
    iter: u64,
    metrics: qx_win::metrics::ProcessMetrics,
}

#[derive(Debug, Clone)]
struct ThreadRiseEvent {
    iter: u64,
    phase: &'static str,
    prev_threads: u32,
    threads: u32,
    added: Vec<qx_win::metrics::ThreadSample>,
    all: Vec<qx_win::metrics::ThreadSample>,
}

#[derive(Debug, Clone)]
struct SoakThreadVerdict {
    baseline_idle_samples: Vec<u32>,
    end_idle_samples: Vec<u32>,
    baseline_idle_median: f64,
    end_idle_median: f64,
    retained_growth: f64,
    peak_active: u32,
    peak_delta_from_idle: f64,
    ok: bool,
}

fn format_thread_entry(t: &qx_win::metrics::ThreadSample) -> String {
    match (t.name.is_empty(), t.start_address) {
        (false, Some(addr)) => format!("tid={} name=\"{}\" start=0x{addr:016x}", t.tid, t.name),
        (false, None) => format!("tid={} name=\"{}\"", t.tid, t.name),
        (true, Some(addr)) => format!("tid={} start=0x{addr:016x}", t.tid),
        (true, None) => format!("tid={}", t.tid),
    }
}

fn format_thread_list(threads: &[qx_win::metrics::ThreadSample]) -> String {
    if threads.is_empty() {
        return "(none)".to_string();
    }
    threads
        .iter()
        .map(format_thread_entry)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses `sample=<iter>` or `sample=<iter> final=1`.
fn parse_soak_sample_line(line: &str) -> Option<(u64, bool)> {
    let rest = line.strip_prefix("sample=")?.trim();
    let mut parts = rest.split_whitespace();
    let iter = parts.next()?.parse::<u64>().ok()?;
    let is_final = parts.any(|p| p == "final=1");
    Some((iter, is_final))
}

#[derive(Debug, Clone)]
struct SoakMetricVerdict {
    name: &'static str,
    unit: &'static str,
    scale: f64,
    baseline: f64,
    end: f64,
    max_delta: f64,
    slope_per_1k: f64,
    fitted_growth: f64,
    max_growth_limit: f64,
    slope_limit_per_1k: f64,
    ok: bool,
}

/// Ordinary least-squares linear-fit slope `dy / dx` over `(x_i, y_i)`.
fn linear_fit_slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len().min(ys.len());
    if n < 2 {
        return 0.0;
    }
    let nf = n as f64;
    let mx = xs[..n].iter().sum::<f64>() / nf;
    let my = ys[..n].iter().sum::<f64>() / nf;
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 0..n {
        let dx = xs[i] - mx;
        num += dx * (ys[i] - my);
        den += dx * dx;
    }
    if den <= 0.0 { 0.0 } else { num / den }
}

/// Evaluates §4.6 B10 soak samples, ignoring all samples with `iter < warmup`.
fn evaluate_soak(samples: &[SoakSample], warmup: u64) -> Result<Vec<SoakMetricVerdict>, String> {
    let measured: Vec<&SoakSample> = samples.iter().filter(|s| s.iter >= warmup).collect();
    if measured.len() < 2 {
        return Err(format!(
            "need at least 2 post-warmup samples (iter >= {warmup}), got {}",
            measured.len()
        ));
    }
    let xs: Vec<f64> = measured.iter().map(|s| s.iter as f64).collect();
    let span = (xs.last().copied().unwrap_or(0.0) - xs.first().copied().unwrap_or(0.0)).max(1.0);

    let check = |name: &'static str,
                 unit: &'static str,
                 scale: f64,
                 ys: Vec<f64>,
                 max_growth_limit: f64,
                 slope_limit_per_1k: f64|
     -> SoakMetricVerdict {
        let baseline = ys[0];
        let end = *ys.last().unwrap_or(&baseline);
        let max_delta = ys[1..]
            .iter()
            .map(|&v| v - baseline)
            .fold(f64::NEG_INFINITY, f64::max);
        let slope = linear_fit_slope(&xs, &ys);
        let slope_per_1k = slope * 1000.0;
        let fitted_growth = slope * span;
        let eps = 1e-9;
        let ok = max_delta <= max_growth_limit + eps
            && fitted_growth <= max_growth_limit + eps
            && slope_per_1k <= slope_limit_per_1k + eps;
        SoakMetricVerdict {
            name,
            unit,
            scale,
            baseline,
            end,
            max_delta,
            slope_per_1k,
            fitted_growth,
            max_growth_limit,
            slope_limit_per_1k,
            ok,
        }
    };

    Ok(vec![
        check(
            "private bytes",
            "MB",
            1_048_576.0,
            measured
                .iter()
                .map(|s| s.metrics.private_bytes as f64)
                .collect(),
            SOAK_MAX_PRIVATE_GROWTH_BYTES,
            SOAK_MAX_PRIVATE_SLOPE_PER_1K,
        ),
        check(
            "handles",
            "",
            1.0,
            measured
                .iter()
                .map(|s| f64::from(s.metrics.handles))
                .collect(),
            SOAK_MAX_HANDLES_GROWTH,
            SOAK_MAX_HANDLES_SLOPE_PER_1K,
        ),
        check(
            "GDI objects",
            "",
            1.0,
            measured
                .iter()
                .map(|s| f64::from(s.metrics.gdi_objects))
                .collect(),
            SOAK_MAX_GDI_GROWTH,
            SOAK_MAX_GDI_SLOPE_PER_1K,
        ),
        check(
            "USER objects",
            "",
            1.0,
            measured
                .iter()
                .map(|s| f64::from(s.metrics.user_objects))
                .collect(),
            SOAK_MAX_USER_GROWTH,
            SOAK_MAX_USER_SLOPE_PER_1K,
        ),
    ])
}

/// Evaluates B10 thread-leak gate by comparing multiple idle samples taken after the exact same
/// quiesced condition at baseline and at the end of the run, failing on ANY retained growth
/// (`<= 0`, zero allowance), while preserving the active-run peak for visibility in the report.
fn evaluate_soak_threads_quiesced(
    samples: &[SoakSample],
    warmup: u64,
    baseline_idle: &[u32],
    end_idle: &[u32],
) -> Result<SoakThreadVerdict, String> {
    let measured: Vec<&SoakSample> = samples.iter().filter(|s| s.iter >= warmup).collect();
    if measured.len() < 2 {
        return Err(format!(
            "need at least 2 post-warmup samples (iter >= {warmup}), got {}",
            measured.len()
        ));
    }
    if baseline_idle.len() < SOAK_QUIESCE_SAMPLES || end_idle.len() < SOAK_QUIESCE_SAMPLES {
        return Err(format!(
            "need {SOAK_QUIESCE_SAMPLES} quiesced idle thread samples at both baseline (got {}) and end (got {})",
            baseline_idle.len(),
            end_idle.len()
        ));
    }
    let mut base_f: Vec<f64> = baseline_idle.iter().map(|&x| f64::from(x)).collect();
    let mut end_f: Vec<f64> = end_idle.iter().map(|&x| f64::from(x)).collect();
    let baseline_idle_median = median(&mut base_f);
    let end_idle_median = median(&mut end_f);
    let retained_growth = end_idle_median - baseline_idle_median;

    let base_min = baseline_idle.iter().copied().min().unwrap_or(0);
    let end_min = end_idle.iter().copied().min().unwrap_or(0);
    let peak_active = measured
        .iter()
        .map(|s| s.metrics.threads)
        .chain(baseline_idle.iter().copied())
        .chain(end_idle.iter().copied())
        .max()
        .unwrap_or(0);
    let peak_delta_from_idle = f64::from(peak_active) - baseline_idle_median;

    // Zero-growth budget: ANY retained growth at idle fails (no allowance).
    let eps = 1e-9;
    let ok = retained_growth <= SOAK_MAX_THREADS_GROWTH + eps && end_min <= base_min;

    Ok(SoakThreadVerdict {
        baseline_idle_samples: baseline_idle.to_vec(),
        end_idle_samples: end_idle.to_vec(),
        baseline_idle_median,
        end_idle_median,
        retained_growth,
        peak_active,
        peak_delta_from_idle,
        ok,
    })
}

struct ScratchCleanup(PathBuf);

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Creates `run_dir` exclusively with `std::fs::create_dir` and returns its recursive cleanup
/// guard ONLY after exclusive creation succeeds. Pre-existing directories are never touched.
fn create_exclusive_run_dir(run_dir: &Path) -> std::io::Result<ScratchCleanup> {
    std::fs::create_dir(run_dir)?;
    Ok(ScratchCleanup(run_dir.to_path_buf()))
}

fn allocate_exclusive_run_dir(soak_root: &Path) -> Res<(PathBuf, ScratchCleanup)> {
    let pid = std::process::id();
    let ts = now_us();
    for attempt in 0..64u32 {
        let name = if attempt == 0 {
            format!("run-{pid}-{ts}")
        } else {
            format!("run-{pid}-{ts}-{attempt}")
        };
        let candidate = soak_root.join(name);
        match create_exclusive_run_dir(&candidate) {
            Ok(guard) => return Ok((candidate, guard)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("could not allocate an exclusive soak run directory".into())
}

fn first_soak_error(content: &str) -> Option<&str> {
    content
        .lines()
        .find_map(|line| line.strip_prefix("error=").map(str::trim))
}

struct SoakProtocolCfg<'a> {
    out_file: &'a Path,
    ack_file: &'a Path,
    target_iters: u64,
    warmup: u64,
    started: Instant,
    quiesce_wait: Duration,
    quiesce_step: Duration,
    stall_timeout: Duration,
}

struct SoakRunData {
    samples: Vec<SoakSample>,
    last_sampled_iter: u64,
    done_iters: Option<u64>,
    thread_rise_events: Vec<ThreadRiseEvent>,
    baseline_idle_threads: Vec<u32>,
    end_idle_threads: Vec<u32>,
    baseline_idle_snapshot: Vec<qx_win::metrics::ThreadSample>,
    end_idle_snapshot: Vec<qx_win::metrics::ThreadSample>,
}

trait SoakTarget {
    fn sample_metrics(&mut self) -> Res<qx_win::metrics::ProcessMetrics>;
    fn count_threads(&mut self) -> Res<u32>;
    fn sample_threads(&mut self) -> Vec<qx_win::metrics::ThreadSample>;
    fn poll_exit(&mut self) -> Res<Option<Result<(), String>>>;
}

struct ChildSoakTarget<'a> {
    child: &'a mut Child,
    pid: u32,
}

impl SoakTarget for ChildSoakTarget<'_> {
    fn sample_metrics(&mut self) -> Res<qx_win::metrics::ProcessMetrics> {
        Ok(qx_win::metrics::process_snapshot(self.child, self.pid)?)
    }

    fn count_threads(&mut self) -> Res<u32> {
        Ok(qx_win::metrics::count_process_threads(self.pid)?)
    }

    fn sample_threads(&mut self) -> Vec<qx_win::metrics::ThreadSample> {
        qx_win::metrics::process_thread_samples(self.pid).unwrap_or_default()
    }

    fn poll_exit(&mut self) -> Res<Option<Result<(), String>>> {
        Ok(self.child.try_wait()?.map(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("soak app exited with {status}"))
            }
        }))
    }
}

/// Drives the `sample=` / `final=1` / `ack` / `done=` checkpoint protocol with the soak process,
/// collecting `SOAK_QUIESCE_SAMPLES` idle thread samples at both the baseline checkpoint and the
/// final checkpoint and refusing a `done=` exit that never emitted a `final=1` sample.
fn drive_soak_protocol(cfg: &SoakProtocolCfg<'_>, target: &mut dyn SoakTarget) -> Res<SoakRunData> {
    let mut samples: Vec<SoakSample> = Vec::new();
    let mut last_sampled_iter = 0u64;
    let mut done_iters: Option<u64> = None;
    let mut saw_final_sample = false;
    let mut last_progress = Instant::now();
    let mut prev_threads: Option<u32> = None;
    let mut seen_tids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut thread_rise_events: Vec<ThreadRiseEvent> = Vec::new();
    let mut baseline_idle_threads: Vec<u32> = Vec::new();
    let mut end_idle_threads: Vec<u32> = Vec::new();
    let mut baseline_idle_snapshot: Vec<qx_win::metrics::ThreadSample> = Vec::new();
    let mut end_idle_snapshot: Vec<qx_win::metrics::ThreadSample> = Vec::new();

    let mut record_thread_rise =
        |target: &mut dyn SoakTarget, iter: u64, phase: &'static str, count: u32| {
            let raised = prev_threads.is_some_and(|p| count > p);
            if prev_threads.is_none() {
                for t in target.sample_threads() {
                    seen_tids.insert(t.tid);
                }
            } else if raised {
                let prev = prev_threads.unwrap_or(0);
                let all = target.sample_threads();
                let added: Vec<qx_win::metrics::ThreadSample> = all
                    .iter()
                    .filter(|t| !seen_tids.contains(&t.tid))
                    .cloned()
                    .collect();
                for t in &all {
                    seen_tids.insert(t.tid);
                }
                println!(
                    "    [thread rise @ iter {iter} ({phase})]: {prev} -> {count} | new: {}",
                    format_thread_list(&added),
                );
                thread_rise_events.push(ThreadRiseEvent {
                    iter,
                    phase,
                    prev_threads: prev,
                    threads: count,
                    added,
                    all,
                });
            }
            prev_threads = Some(count);
        };

    loop {
        let content = std::fs::read_to_string(cfg.out_file).unwrap_or_default();
        if let Some(err_msg) = first_soak_error(&content) {
            return Err(format!("soak workload verification failed: {err_msg}").into());
        }
        for line in content.lines() {
            if let Some((iter, is_final)) = parse_soak_sample_line(line)
                && iter > last_sampled_iter
            {
                let snap = target.sample_metrics()?;
                samples.push(SoakSample {
                    iter,
                    metrics: snap,
                });
                last_sampled_iter = iter;
                if is_final {
                    saw_final_sample = true;
                }
                last_progress = Instant::now();
                println!(
                    "  iter {:>6} ({:>6.1}s): private {:>6.2} MB | handles {:>4} | GDI {:>3} | USER {:>3} | threads {:>2}",
                    iter,
                    cfg.started.elapsed().as_secs_f64(),
                    snap.private_bytes as f64 / 1_048_576.0,
                    snap.handles,
                    snap.gdi_objects,
                    snap.user_objects,
                    snap.threads,
                );
                record_thread_rise(target, iter, "active", snap.threads);

                let is_baseline_quiesce = baseline_idle_threads.is_empty() && iter >= cfg.warmup;
                let is_end_quiesce = !is_baseline_quiesce
                    && (is_final || (cfg.target_iters > 0 && iter >= cfg.target_iters));
                if is_baseline_quiesce || is_end_quiesce {
                    let phase_label = if is_baseline_quiesce {
                        "baseline-idle"
                    } else {
                        "end-idle"
                    };
                    // Pause while the app sits idle in `WaitAck` so elastic background
                    // workers exit under the exact same idle condition at baseline and end.
                    std::thread::sleep(cfg.quiesce_wait);
                    let mut idle_counts = Vec::with_capacity(SOAK_QUIESCE_SAMPLES);
                    for idx in 0..SOAK_QUIESCE_SAMPLES {
                        if idx > 0 {
                            std::thread::sleep(cfg.quiesce_step);
                        }
                        let tcount = target.count_threads()?;
                        idle_counts.push(tcount);
                        record_thread_rise(target, iter, phase_label, tcount);
                        last_progress = Instant::now();
                    }
                    let idle_threads = target.sample_threads();
                    println!(
                        "    [{phase_label} @ iter {iter}]: quiesced threads = {idle_counts:?}"
                    );
                    if is_baseline_quiesce {
                        baseline_idle_threads = idle_counts;
                        baseline_idle_snapshot = idle_threads;
                    } else {
                        end_idle_threads = idle_counts;
                        end_idle_snapshot = idle_threads;
                    }
                }

                std::fs::write(cfg.ack_file, iter.to_string())?;
            } else if let Some(val) = line.strip_prefix("done=")
                && let Ok(total) = val.trim().parse::<u64>()
            {
                done_iters = Some(total);
            }
        }

        if done_iters.is_some() {
            if !saw_final_sample {
                return Err(format!(
                    "soak exited with done={} without emitting a final=1 checkpoint",
                    done_iters.unwrap_or(0)
                )
                .into());
            }
            let exit_deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < exit_deadline {
                if let Some(res) = target.poll_exit()? {
                    res.map_err(Box::<dyn std::error::Error>::from)?;
                    return Ok(SoakRunData {
                        samples,
                        last_sampled_iter,
                        done_iters,
                        thread_rise_events,
                        baseline_idle_threads,
                        end_idle_threads,
                        baseline_idle_snapshot,
                        end_idle_snapshot,
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return Err("soak app did not exit within 15 s after `done`".into());
        }

        if let Some(res) = target.poll_exit()? {
            let suffix = match res {
                Ok(()) => "exit code 0".to_string(),
                Err(msg) => msg,
            };
            return Err(format!(
                "soak app exited prematurely ({suffix}) at iter {last_sampled_iter}"
            )
            .into());
        }
        if last_progress.elapsed() > cfg.stall_timeout {
            return Err(format!(
                "soak stalled for > {:?} at iter {last_sampled_iter}",
                cfg.stall_timeout
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn cmd_soak(args: &[String]) -> Res<()> {
    let mut iterations: Option<u64> = None;
    let mut hours: Option<f64> = None;
    let mut fixtures = default_fixtures_dir();
    let mut exe: Option<PathBuf> = None;
    let mut windows_menu = false;
    let mut sample_every = SOAK_DEFAULT_SAMPLE_EVERY;
    let mut warmup = SOAK_DEFAULT_WARMUP;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--iterations" => {
                iterations = Some(
                    it.next()
                        .ok_or("--iterations <N>")?
                        .parse::<u64>()
                        .map_err(|_| "--iterations expects a non-negative integer")?,
                );
            }
            "--hours" => {
                hours = Some(
                    it.next()
                        .ok_or("--hours <H>")?
                        .parse::<f64>()
                        .map_err(|_| "--hours expects a positive number")?,
                );
            }
            "--fixtures" => fixtures = it.next().map(PathBuf::from).ok_or("--fixtures <dir>")?,
            "--exe" => exe = it.next().map(PathBuf::from),
            "--windows-menu" => windows_menu = true,
            "--sample-every" => {
                sample_every = it
                    .next()
                    .ok_or("--sample-every <M>")?
                    .parse::<u64>()
                    .map_err(|_| "--sample-every expects a positive integer")?
                    .max(1);
            }
            "--warmup" => {
                warmup = it
                    .next()
                    .ok_or("--warmup <W>")?
                    .parse::<u64>()
                    .map_err(|_| "--warmup expects a non-negative integer")?;
            }
            other => return Err(format!("unknown soak argument `{other}`").into()),
        }
    }

    let max_seconds: Option<u64> = match hours {
        Some(h) if h.is_finite() && h > 0.0 => Some((h * 3600.0).ceil() as u64),
        Some(_) => return Err("--hours must be > 0".into()),
        None => None,
    };
    let target_iters = match (iterations, max_seconds) {
        (Some(n), _) => n,
        (None, Some(_)) => 0, // run until duration expires
        (None, None) => SOAK_DEFAULT_ITERATIONS,
    };

    // Ensure only the 10k fixture exists (using the same ownership-verified publisher).
    ensure_fixture_subset(&fixtures, &[FIXTURES[1]])?;
    let f10k = fixtures.join("f10k");

    let root = workspace_root();
    let exe = match exe {
        Some(e) => e,
        None => {
            let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .args([
                    "build",
                    "--release",
                    "--locked",
                    "-p",
                    "quad-explorer",
                    "--features",
                    "soak",
                ])
                .current_dir(&root)
                .status()?;
            if !status.success() {
                return Err("release soak build failed".into());
            }
            root.join("target")
                .join("release")
                .join("quad-explorer.exe")
        }
    };

    let soak_root = root.join("target").join("qx-soak");
    std::fs::create_dir_all(&soak_root)?;
    let (run_dir, _cleanup) = allocate_exclusive_run_dir(&soak_root)?;

    let src_dir = run_dir.join("src");
    let dst_dir = run_dir.join("dst");
    let empty_dir = run_dir.join("empty");
    let profile_dir = run_dir.join("profile");
    std::fs::create_dir_all(&src_dir)?;
    std::fs::create_dir_all(&dst_dir)?;
    std::fs::create_dir_all(&empty_dir)?;
    std::fs::create_dir_all(&profile_dir)?;
    std::fs::write(
        src_dir.join("soak-seed.txt"),
        b"quad-explorer soak seed file\n",
    )?;

    let out_file = run_dir.join("soak-out.txt");
    let ack_file = run_dir.join("soak-ack.txt");

    let mode_label = if windows_menu {
        "with Windows menu"
    } else {
        "without Windows menu"
    };
    println!(
        "quad-explorer soak (B10, {mode_label}): target_iters={target_iters}, max_seconds={max_seconds:?}, sample_every={sample_every}, warmup={warmup}"
    );

    let mut cmd = Command::new(&exe);
    cmd.arg(&src_dir)
        .arg(&dst_dir)
        .arg(&empty_dir)
        .arg(&empty_dir)
        .arg("--layout")
        .arg("1")
        .arg("--soak")
        .arg(target_iters.to_string())
        .arg("--soak-sample-every")
        .arg(sample_every.to_string())
        .arg("--soak-out")
        .arg(&out_file)
        .arg("--soak-ack")
        .arg(&ack_file)
        .arg("--soak-f10k")
        .arg(&f10k)
        .arg("--soak-src")
        .arg(&src_dir)
        .arg("--soak-dst")
        .arg(&dst_dir)
        .env("APPDATA", &profile_dir)
        .env("LOCALAPPDATA", &profile_dir)
        .show_window(SW_SHOWNOACTIVATE);
    if let Some(secs) = max_seconds {
        cmd.arg("--soak-seconds").arg(secs.to_string());
    }
    if windows_menu {
        cmd.arg("--soak-windows-menu");
    }

    let started = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();

    let proto_cfg = SoakProtocolCfg {
        out_file: &out_file,
        ack_file: &ack_file,
        target_iters,
        warmup,
        started,
        quiesce_wait: SOAK_QUIESCE_WAIT,
        quiesce_step: SOAK_QUIESCE_STEP,
        stall_timeout: SOAK_STALL_TIMEOUT,
    };
    let mut target = ChildSoakTarget {
        child: &mut child,
        pid,
    };
    let run_res = drive_soak_protocol(&proto_cfg, &mut target);

    let data = match run_res {
        Ok(d) => d,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let SoakRunData {
        samples,
        last_sampled_iter,
        done_iters,
        thread_rise_events,
        baseline_idle_threads,
        end_idle_threads,
        baseline_idle_snapshot,
        end_idle_snapshot,
    } = data;

    let elapsed = started.elapsed();
    let total_iters = done_iters.unwrap_or(last_sampled_iter);
    if target_iters > 0 && total_iters < target_iters {
        return Err(format!(
            "soak completed only {total_iters} of {target_iters} required iterations"
        )
        .into());
    }
    if !src_dir.join("soak-seed.txt").is_file() {
        return Err("soak workload check failed: src/soak-seed.txt missing after run".into());
    }
    if dst_dir.join("soak-seed.txt").exists() {
        return Err("soak workload check failed: dst/soak-seed.txt was not deleted".into());
    }
    let verdicts = evaluate_soak(&samples, warmup).map_err(Box::<dyn std::error::Error>::from)?;
    let thread_verdict =
        evaluate_soak_threads_quiesced(&samples, warmup, &baseline_idle_threads, &end_idle_threads)
            .map_err(Box::<dyn std::error::Error>::from)?;

    let mut md = format!(
        "# quad-explorer soak report (B10)\n\n\
         Mode: **{mode_label}**. Completed **{total_iters}** iterations in **{:.1} s** \
         (warmup ignored: first {warmup} iterations, sampled every {sample_every}; private bytes measured uncompacted without soak-only heap compaction; threads compared across {SOAK_QUIESCE_SAMPLES} quiesced idle samples after {} ms at baseline and end with zero retained-growth budget).\n\n\
         | metric | baseline (@{warmup}) | end | max delta / peak | slope / 1k iters | budget | result |\n\
         |---|---|---|---|---|---|---|\n",
        elapsed.as_secs_f64(),
        SOAK_QUIESCE_WAIT.as_millis()
    );

    let mut failures = Vec::new();
    println!(
        "\nB10 Soak Summary ({mode_label}, {total_iters} iterations in {:.1} s):",
        elapsed.as_secs_f64()
    );
    for v in &verdicts {
        let fmt_val = |x: f64| -> String {
            if v.unit.is_empty() {
                format!("{x:.1}")
            } else {
                format!("{:.2} {}", x / v.scale, v.unit)
            }
        };
        let fmt_signed = |x: f64| -> String {
            if v.unit.is_empty() {
                format!("{x:+.1}")
            } else {
                format!("{:+.2} {}", x / v.scale, v.unit)
            }
        };
        let status = if v.ok { "pass" } else { "**FAIL**" };
        let budget = format!(
            "Δ ≤ {}, slope ≤ {}/1k",
            fmt_val(v.max_growth_limit),
            fmt_val(v.slope_limit_per_1k)
        );
        println!(
            "  {:<14} base {:>9} | end {:>9} | max Δ {:>9} | slope {:>9}/1k | {status}",
            v.name,
            fmt_val(v.baseline),
            fmt_val(v.end),
            fmt_signed(v.max_delta),
            fmt_signed(v.slope_per_1k),
        );
        md += &format!(
            "| {} | {} | {} | {} | {}/1k | {} | {} |\n",
            v.name,
            fmt_val(v.baseline),
            fmt_val(v.end),
            fmt_signed(v.max_delta),
            fmt_signed(v.slope_per_1k),
            budget,
            status
        );
        if !v.ok {
            failures.push(format!(
                "{}: max_delta={}, fitted_growth={}, slope={}/1k (limit Δ ≤ {}, slope ≤ {}/1k)",
                v.name,
                fmt_signed(v.max_delta),
                fmt_signed(v.fitted_growth),
                fmt_signed(v.slope_per_1k),
                fmt_val(v.max_growth_limit),
                fmt_val(v.slope_limit_per_1k),
            ));
        }
    }

    let thread_status = if thread_verdict.ok {
        "pass"
    } else {
        "**FAIL**"
    };
    println!(
        "  {:<14} base {:>5.1} {:?} | end {:>5.1} {:?} | retained {:>+5.1} | peak {} ({:+.1}) | {thread_status}",
        "threads",
        thread_verdict.baseline_idle_median,
        thread_verdict.baseline_idle_samples,
        thread_verdict.end_idle_median,
        thread_verdict.end_idle_samples,
        thread_verdict.retained_growth,
        thread_verdict.peak_active,
        thread_verdict.peak_delta_from_idle,
    );
    md += &format!(
        "| threads | {:.1} (idle {:?}) | {:.1} (idle {:?}) | retained {:+.1} (peak {}, {:+.1}) | n/a (quiesced) | retained Δ ≤ 0.0 (zero growth) | {} |\n",
        thread_verdict.baseline_idle_median,
        thread_verdict.baseline_idle_samples,
        thread_verdict.end_idle_median,
        thread_verdict.end_idle_samples,
        thread_verdict.retained_growth,
        thread_verdict.peak_active,
        thread_verdict.peak_delta_from_idle,
        thread_status,
    );
    if !thread_verdict.ok {
        let base_tids: std::collections::HashSet<u32> =
            baseline_idle_snapshot.iter().map(|t| t.tid).collect();
        let retained_new: Vec<qx_win::metrics::ThreadSample> = end_idle_snapshot
            .iter()
            .filter(|t| !base_tids.contains(&t.tid))
            .cloned()
            .collect();
        failures.push(format!(
            "threads: retained={:+.1} (baseline idle {:?}, end idle {:?}, peak={}, limit Δ ≤ 0.0); new end threads: {}",
            thread_verdict.retained_growth,
            thread_verdict.baseline_idle_samples,
            thread_verdict.end_idle_samples,
            thread_verdict.peak_active,
            format_thread_list(&retained_new),
        ));
    }

    md += "\n## Thread Rise Diagnostics\n\n";
    md += &format!(
        "- Peak thread count observed: **{}** ({:+.1} vs quiesced baseline median {:.1})\n",
        thread_verdict.peak_active,
        thread_verdict.peak_delta_from_idle,
        thread_verdict.baseline_idle_median,
    );
    md += &format!(
        "- Baseline quiesced idle samples: `{:?}` -> {}\n",
        thread_verdict.baseline_idle_samples,
        format_thread_list(&baseline_idle_snapshot),
    );
    md += &format!(
        "- End quiesced idle samples: `{:?}` -> {}\n",
        thread_verdict.end_idle_samples,
        format_thread_list(&end_idle_snapshot),
    );
    if thread_rise_events.is_empty() {
        md += "- Thread count rises during run: none\n";
    } else {
        md += &format!(
            "- Thread count rises during run: **{}** event(s)\n\n| iter | phase | threads | newly observed threads (TID / name / start address) | all threads at rise |\n|---|---|---|---|---|\n",
            thread_rise_events.len()
        );
        for ev in &thread_rise_events {
            md += &format!(
                "| {} | {} | {} -> {} | {} | {} |\n",
                ev.iter,
                ev.phase,
                ev.prev_threads,
                ev.threads,
                format_thread_list(&ev.added),
                format_thread_list(&ev.all),
            );
        }
    }

    md += "\n## Samples\n\n| iter | private MB | working set MB | handles | GDI | USER | threads |\n|---|---|---|---|---|---|---|\n";
    for s in &samples {
        md += &format!(
            "| {} | {:.2} | {:.2} | {} | {} | {} | {} |\n",
            s.iter,
            s.metrics.private_bytes as f64 / 1_048_576.0,
            s.metrics.working_set_bytes as f64 / 1_048_576.0,
            s.metrics.handles,
            s.metrics.gdi_objects,
            s.metrics.user_objects,
            s.metrics.threads,
        );
    }

    let report_path = soak_root.join("soak-report.md");
    std::fs::write(&report_path, md)?;
    println!("\nReport: {}", report_path.display());

    if failures.is_empty() {
        println!("B10 soak passed.");
        Ok(())
    } else {
        Err(format!("B10 soak failed:\n  {}", failures.join("\n  ")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A steady 30 fps on a 60 Hz display fails; full rate passes; an unknown rate fails.
    #[test]
    fn b8_gate_uses_the_display_rate() {
        assert!(!b8_frame_rate_ok(30.0, 60.0));
        assert!(b8_frame_rate_ok(59.9, 60.0));
        assert!(b8_frame_rate_ok(74.7, 75.0));
        assert!(!b8_frame_rate_ok(30.0, 0.0));
    }

    /// Growth gate: a drop below the baseline passes with its real signed delta, any rise fails.
    #[test]
    fn churn_growth_fails_only_on_increase() {
        assert_eq!(
            churn_growth(&[276.0, 276.0, 275.0, 276.0, 276.0, 275.0]),
            Some((276.0, 0.0, true))
        );
        assert_eq!(
            churn_growth(&[276.0, 275.0, 275.0, 275.0, 275.0, 275.0]),
            Some((276.0, -1.0, true))
        );
        assert_eq!(
            churn_growth(&[365.0, 365.0, 364.0, 366.0, 365.0, 365.0]),
            Some((365.0, 1.0, false))
        );
        assert_eq!(churn_growth(&[365.0]), None);
        assert_eq!(format!("{:+}", -1.0_f64), "-1");
    }

    #[test]
    fn keys_gate_needs_samples_per_launch_and_bounds_the_median() {
        let ok = |v: &[f64]| (v.to_vec(), false);
        assert!(!keys_gate(&[], 16.0).1);
        // Two launches without a key and one fast sample must not pass on pooling.
        assert!(!keys_gate(&[ok(&[]), ok(&[]), ok(&[0.4])], 16.0).1);
        assert!(!keys_gate(&[ok(&[0.4]), (vec![0.3, 1200.0], true), ok(&[0.5])], 16.0).1);
        // A 1,001 ms sample without the flag (the handler beat the poll) still fails.
        assert!(!keys_gate(&[ok(&[0.4, 0.5, 1001.0]), ok(&[0.4]), ok(&[0.5])], 16.0).1);
        assert!(keys_gate(&[ok(&[0.4]), ok(&[2.0]), ok(&[21.0])], 16.0).1);
        assert!(!keys_gate(&[ok(&[0.4]), ok(&[16.5]), ok(&[21.0])], 16.0).1);
    }

    /// The churn gate rejects a baseline without follow-ups, a short or empty listing and a run
    /// without evictions, and accepts a complete run.
    #[test]
    fn churn_gate_requires_a_real_measurement() {
        let full = |k: &str, v: Vec<f64>, m: &mut HashMap<String, Vec<f64>>| {
            m.insert(k.to_string(), v);
        };
        let mut good = HashMap::new();
        for k in ["churn_handles", "churn_gdi", "churn_user"] {
            full(k, vec![300.0; 6], &mut good);
        }
        full("churn_rows", vec![1000.0; 6], &mut good);
        full(
            "churn_type_evictions",
            (0..6).map(|i| f64::from(i) * 200.0).collect(),
            &mut good,
        );
        full(
            "churn_file_evictions",
            (0..6).map(|i| f64::from(i) * 40.0).collect(),
            &mut good,
        );
        assert_eq!(churn_measured(&good, 1000.0), Ok(()));

        let mut baseline_only = good.clone();
        full("churn_handles", vec![300.0], &mut baseline_only);
        assert!(churn_measured(&baseline_only, 1000.0).is_err());

        let mut empty = good.clone();
        full("churn_rows", vec![0.0], &mut empty);
        assert!(churn_measured(&empty, 1000.0).is_err());

        let mut short = good.clone();
        full(
            "churn_rows",
            vec![1000.0, 1000.0, 1000.0, 1000.0, 1000.0, 12.0],
            &mut short,
        );
        assert!(churn_measured(&short, 1000.0).is_err());

        let mut no_evict = good.clone();
        full("churn_file_evictions", vec![5.0; 6], &mut no_evict);
        assert!(churn_measured(&no_evict, 1000.0).is_err());

        // Evictions in only one measured cycle are not enough: each pair must increase.
        let mut once = good.clone();
        full(
            "churn_type_evictions",
            vec![10.0, 900.0, 900.0, 900.0, 900.0, 900.0],
            &mut once,
        );
        assert!(churn_measured(&once, 1000.0).is_err());
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "qx-xtask-{tag}-{}-{}",
            std::process::id(),
            now_us()
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    /// Paths that are not provably ours survive both `fixtures` and `perf --fixtures`: a
    /// same-name folder without the marker inside, a file at the old sibling-marker name, and
    /// a partial folder with another run's name. Nothing is created next to them.
    #[test]
    fn fixtures_and_perf_keep_existing_user_paths() {
        let root = temp_root("keep");
        let user = root.join("f1k");
        std::fs::create_dir(&user).unwrap();
        std::fs::write(user.join("mine.txt"), b"user data").unwrap();
        std::fs::write(root.join("f1k.qx-fixture"), b"user notes").unwrap();
        let partial = root.join("f10k.partial-1-2");
        std::fs::create_dir(&partial).unwrap();
        std::fs::write(partial.join("mine.txt"), b"user data").unwrap();
        let root_s = root.to_str().unwrap().to_string();

        let err = cmd_fixtures(std::slice::from_ref(&root_s))
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing"), "{err}");
        let err = cmd_perf(&[
            "--exe".into(),
            "unused.exe".into(),
            "--fixtures".into(),
            root_s,
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("refusing"), "{err}");

        assert_eq!(std::fs::read(user.join("mine.txt")).unwrap(), b"user data");
        assert_eq!(
            std::fs::read(root.join("f1k.qx-fixture")).unwrap(),
            b"user notes"
        );
        assert_eq!(
            std::fs::read(partial.join("mine.txt")).unwrap(),
            b"user data"
        );
        assert_eq!(
            names_in(&root),
            ["f10k.partial-1-2", "f1k", "f1k.qx-fixture"]
        );
        assert_eq!(names_in(&user), ["mine.txt"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Publication fails when the final name appeared after the preflight (here: created before
    /// calling `publish_fixture` directly). The rename does not replace it, only this run's temp
    /// folder is removed, and every pre-existing path is left as it was.
    #[test]
    fn failed_publication_leaves_existing_paths_untouched() {
        let root = temp_root("publish");
        let user = root.join("ficons");
        std::fs::create_dir(&user).unwrap();
        std::fs::write(user.join("mine.txt"), b"user data").unwrap();
        std::fs::write(root.join("ficons.qx-fixture"), b"user notes").unwrap();
        let other = root.join("ficons.partial-other");
        std::fs::create_dir(&other).unwrap();

        let (name, count, entries) = FIXTURES[3];
        assert_eq!(name, "ficons");
        let err = publish_fixture(&root, name, count, entries, "test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("publishing ficons"), "{err}");

        assert_eq!(names_in(&user), ["mine.txt"]);
        assert_eq!(std::fs::read(user.join("mine.txt")).unwrap(), b"user data");
        assert_eq!(
            std::fs::read(root.join("ficons.qx-fixture")).unwrap(),
            b"user notes"
        );
        assert_eq!(
            names_in(&root),
            ["ficons", "ficons.partial-other", "ficons.qx-fixture"]
        );
        // An existing temp name (another run's) is refused before anything is written into it.
        assert!(publish_fixture(&root, name, count, entries, "other").is_err());
        assert!(names_in(&other).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A folder this tool completed (marker + expected count) is reused; one that was changed
    /// afterwards is refused, not rebuilt.
    #[test]
    fn completed_fixture_is_reused_but_a_changed_one_is_refused() {
        let root = temp_root("owned");
        // Pre-create every fixture as "ours" cheaply: marker + right entry count via the
        // smallest set, then check the refusal path for a modified one.
        for (name, count, entries) in FIXTURES {
            if count > 1_000 {
                continue;
            }
            publish_fixture(&root, name, count, entries, "test").unwrap();
        }
        std::fs::write(root.join("f1k").join("extra.txt"), b"user").unwrap();
        let err = ensure_fixtures(&root).unwrap_err().to_string();
        assert!(err.contains("f1k"), "{err}");
        assert!(
            !err.contains("ficons"),
            "complete owned fixture must not conflict: {err}"
        );
        assert!(root.join("f1k").join("extra.txt").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn mk_sample(
        iter: u64,
        priv_mb: f64,
        handles: u32,
        gdi: u32,
        user: u32,
        threads: u32,
    ) -> SoakSample {
        SoakSample {
            iter,
            metrics: qx_win::metrics::ProcessMetrics {
                private_bytes: (priv_mb * 1_048_576.0) as usize,
                working_set_bytes: (priv_mb * 1_048_576.0) as usize,
                handles,
                gdi_objects: gdi,
                user_objects: user,
                threads,
            },
        }
    }

    #[test]
    fn soak_gate_ignores_warmup_and_passes_flat_run() {
        let mut samples = vec![
            mk_sample(100, 8.0, 180, 30, 18, 5), // warmup cache fill — ignored
        ];
        for i in (200..=2000).step_by(100) {
            // Flat counters with realistic tiny +/- 1 OS oscillation.
            let jitter = u32::from((i / 100) % 2 == 0);
            samples.push(mk_sample(
                i,
                12.0 + f64::from(jitter) * 0.05,
                240 - jitter,
                42,
                22,
                6,
            ));
        }
        let verdicts = evaluate_soak(&samples, 200).unwrap();
        assert!(verdicts.iter().all(|v| v.ok), "{verdicts:?}");
    }

    #[test]
    fn soak_gate_catches_slow_monotonic_leak_below_delta_cap_via_slope() {
        // Leaks +0.5 handle every 100 iters => +9 handles over 1,800 iters (< 20 handle delta cap!),
        // but slope is +5.0 handles / 1,000 iters (> 2.0 / 1k cap) so slope check MUST fail!
        let mut samples = Vec::new();
        for step in 0..=18u64 {
            let iter = 200 + step * 100;
            let leaked_handles = (step / 2) as u32;
            samples.push(mk_sample(iter, 12.0, 240 + leaked_handles, 42, 22, 6));
        }
        let verdicts = evaluate_soak(&samples, 200).unwrap();
        let handles = verdicts.iter().find(|v| v.name == "handles").unwrap();
        assert!(handles.max_delta < SOAK_MAX_HANDLES_GROWTH);
        assert!(
            !handles.ok,
            "slow handle leak must fail slope check: {handles:?}"
        );
    }

    #[test]
    fn soak_gate_rejects_any_retained_thread_growth_and_reports_transient_peak() {
        // 1) Any retained +1 thread across quiesced idle samples MUST fail (zero allowance).
        let samples = vec![
            mk_sample(200, 12.0, 240, 42, 22, 6),
            mk_sample(300, 12.0, 240, 42, 22, 6),
            mk_sample(400, 12.0, 240, 42, 22, 7),
        ];
        let leak = evaluate_soak_threads_quiesced(&samples, 200, &[6, 6, 6], &[7, 7, 7]).unwrap();
        assert!(!leak.ok, "retained thread growth of +1 must fail: {leak:?}");
        assert_eq!(leak.retained_growth, 1.0);
        assert_eq!(leak.peak_active, 7);

        // Even a +1 shift in two of three end idle samples fails (zero allowance).
        let leak_partial =
            evaluate_soak_threads_quiesced(&samples, 200, &[6, 6, 6], &[6, 7, 7]).unwrap();
        assert!(
            !leak_partial.ok,
            "retained median +1 must fail: {leak_partial:?}"
        );

        // 2) Mid-run transient OS threadpool spike (6 -> 10 -> 6) that quiesces back to exact
        // baseline across all end idle samples passes while keeping peak visible!
        let transient = vec![
            mk_sample(200, 12.0, 240, 42, 22, 6),
            mk_sample(1400, 12.0, 240, 42, 22, 10),
            mk_sample(1900, 12.0, 240, 42, 22, 10),
            mk_sample(2000, 12.0, 240, 42, 22, 6),
        ];
        let pass = evaluate_soak_threads_quiesced(&transient, 200, &[6, 6, 6], &[6, 6, 6]).unwrap();
        assert!(
            pass.ok,
            "zero retained growth at idle should pass: {pass:?}"
        );
        assert_eq!(pass.retained_growth, 0.0);
        assert_eq!(pass.peak_active, 10);
        assert_eq!(pass.peak_delta_from_idle, 4.0);

        // 3) Sample line parser and thread diagnostic formatting (TID + name + hex start address).
        assert_eq!(parse_soak_sample_line("sample=200"), Some((200, false)));
        assert_eq!(
            parse_soak_sample_line("sample=2000 final=1"),
            Some((2000, true))
        );
        let named = qx_win::metrics::ThreadSample {
            tid: 4242,
            cycles: 0,
            created: 0,
            name: "qx-io-0".to_string(),
            start_address: Some(0x7ff8_1234_5678),
        };
        assert_eq!(
            format_thread_entry(&named),
            "tid=4242 name=\"qx-io-0\" start=0x00007ff812345678"
        );
        let unnamed = qx_win::metrics::ThreadSample {
            tid: 9001,
            cycles: 0,
            created: 0,
            name: String::new(),
            start_address: Some(0x7ff8_abcd_0000),
        };
        assert_eq!(
            format_thread_entry(&unnamed),
            "tid=9001 start=0x00007ff8abcd0000"
        );
    }

    #[test]
    fn soak_run_dir_refuses_existing_directory_and_preserves_sentinel() {
        let root = temp_root("soak-excl");
        let existing = root.join("run-existing");
        std::fs::create_dir(&existing).unwrap();
        let sentinel = existing.join("keep.txt");
        std::fs::write(&sentinel, b"must not be deleted").unwrap();

        let err = create_exclusive_run_dir(&existing).err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(existing.is_dir(), "existing run directory must survive");
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"must not be deleted",
            "sentinel inside existing directory must survive"
        );

        // Creating a fresh directory succeeds and removes ONLY that directory on drop.
        let fresh = root.join("run-fresh");
        {
            let _guard = create_exclusive_run_dir(&fresh).unwrap();
            assert!(fresh.is_dir());
            std::fs::write(fresh.join("scratch.txt"), b"temp").unwrap();
        }
        assert!(
            !fresh.exists(),
            "exclusively created dir should be cleaned up"
        );
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"must not be deleted",
            "existing directory sentinel must remain untouched"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn soak_error_marker_fails_immediately() {
        assert_eq!(first_soak_error("sample=100\ndone=200\n"), None);
        assert_eq!(
            first_soak_error("sample=100\nerror=soak copy failed at iter 101: skipped=1\n"),
            Some("soak copy failed at iter 101: skipped=1")
        );
    }

    #[test]
    fn timed_soak_deadline_during_ordinary_ack_produces_three_end_idle_samples_and_passes() {
        use std::io::Write;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = temp_root("soak-timed-final");
        let out_file = root.join("soak-out.txt");
        let ack_file = root.join("soak-ack.txt");

        let app_done = Arc::new(AtomicBool::new(false));
        let app_done_bg = Arc::clone(&app_done);
        let out_bg = out_file.clone();
        let ack_bg = ack_file.clone();

        // Simulate a timed `--hours` soak child (`target_iters = 0`, deadline = 40 ms) that follows
        // the exact latched-final checkpoint protocol:
        //   1. Iter 2 completes BEFORE the 40 ms deadline -> latches `is_final = false`, emits
        //      `sample=2`, and waits for `ack=2`.
        //   2. `drive_soak_protocol` takes its 3 baseline idle samples (80 ms > 40 ms deadline!)
        //      so the timed deadline expires WHILE `ack=2` is pending.
        //   3. After `ack=2` arrives, the app MUST NOT exit; it runs iter 3, latches
        //      `is_final = true`, emits `sample=3 final=1`, and waits for `ack=3`.
        //   4. `drive_soak_protocol` takes its 3 end idle samples and writes `ack=3`; only then
        //      does the app write `done=3` and exit.
        let child_handle = std::thread::spawn(move || {
            let started = Instant::now();
            let deadline = Duration::from_millis(40);
            let sample_every = 2u64;
            let mut completed_iters = 0u64;

            let append_line = |line: &str| {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&out_bg)
                    .unwrap();
                writeln!(f, "{line}").unwrap();
            };
            let wait_ack = |iter: u64| {
                let limit = Instant::now() + Duration::from_secs(5);
                while Instant::now() < limit {
                    if let Ok(s) = std::fs::read_to_string(&ack_bg)
                        && s.trim().parse::<u64>().is_ok_and(|a| a >= iter)
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("timed out waiting for ack={iter}");
            };

            loop {
                completed_iters += 1;
                let is_final = started.elapsed() >= deadline;
                if is_final || completed_iters.is_multiple_of(sample_every) {
                    if is_final {
                        append_line(&format!("sample={completed_iters} final=1"));
                    } else {
                        append_line(&format!("sample={completed_iters}"));
                    }
                    wait_ack(completed_iters);
                    if is_final {
                        append_line(&format!("done={completed_iters}"));
                        break;
                    }
                }
            }
            app_done_bg.store(true, Ordering::Release);
        });

        let cfg = SoakProtocolCfg {
            out_file: &out_file,
            ack_file: &ack_file,
            target_iters: 0, // timed `--hours` run
            warmup: 2,
            started: Instant::now(),
            // Longer than the child's 40 ms deadline so the deadline deterministically expires
            // while the ordinary baseline sample's ack is pending!
            quiesce_wait: Duration::from_millis(80),
            quiesce_step: Duration::from_millis(10),
            stall_timeout: Duration::from_secs(5),
        };
        let active_metrics = qx_win::metrics::ProcessMetrics {
            private_bytes: 8 * 1_048_576,
            working_set_bytes: 16 * 1_048_576,
            handles: 250,
            gdi_objects: 60,
            user_objects: 20,
            threads: 8,
        };
        struct MockSoakTarget {
            metrics: qx_win::metrics::ProcessMetrics,
            idle_threads: u32,
            done: Arc<AtomicBool>,
        }
        impl SoakTarget for MockSoakTarget {
            fn sample_metrics(&mut self) -> Res<qx_win::metrics::ProcessMetrics> {
                Ok(self.metrics)
            }
            fn count_threads(&mut self) -> Res<u32> {
                Ok(self.idle_threads)
            }
            fn sample_threads(&mut self) -> Vec<qx_win::metrics::ThreadSample> {
                Vec::new()
            }
            fn poll_exit(&mut self) -> Res<Option<Result<(), String>>> {
                Ok(self.done.load(Ordering::Acquire).then_some(Ok(())))
            }
        }
        let mut target = MockSoakTarget {
            metrics: active_metrics,
            idle_threads: 6,
            done: Arc::clone(&app_done),
        };
        let data = drive_soak_protocol(&cfg, &mut target).unwrap();
        child_handle.join().unwrap();

        assert_eq!(data.done_iters, Some(3));
        assert_eq!(data.baseline_idle_threads, vec![6, 6, 6]);
        assert_eq!(data.end_idle_threads, vec![6, 6, 6]);
        assert_eq!(data.samples.len(), 2);
        assert_eq!(data.samples[0].iter, 2);
        assert_eq!(data.samples[1].iter, 3);

        let verdicts = evaluate_soak(&data.samples, 2).unwrap();
        assert!(verdicts.iter().all(|v| v.ok), "{verdicts:?}");
        let tv = evaluate_soak_threads_quiesced(
            &data.samples,
            2,
            &data.baseline_idle_threads,
            &data.end_idle_threads,
        )
        .unwrap();
        assert!(tv.ok, "{tv:?}");
        assert_eq!(tv.retained_growth, 0.0);
        assert_eq!(tv.peak_active, 8);

        // Also verify a timed run that exits with `done=` without ever emitting `final=1` is
        // rejected instead of silently skipping end-idle sampling.
        let bad_out = root.join("bad-out.txt");
        let bad_ack = root.join("bad-ack.txt");
        std::fs::write(&bad_out, "sample=2\ndone=2\n").unwrap();
        let bad_cfg = SoakProtocolCfg {
            out_file: &bad_out,
            ack_file: &bad_ack,
            target_iters: 0,
            warmup: 2,
            started: Instant::now(),
            quiesce_wait: Duration::from_millis(5),
            quiesce_step: Duration::from_millis(5),
            stall_timeout: Duration::from_secs(2),
        };
        let mut bad_target = MockSoakTarget {
            metrics: active_metrics,
            idle_threads: 6,
            done: Arc::new(AtomicBool::new(true)),
        };
        let err = drive_soak_protocol(&bad_cfg, &mut bad_target)
            .err()
            .expect("done= without final=1 must fail")
            .to_string();
        assert!(err.contains("final=1"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
