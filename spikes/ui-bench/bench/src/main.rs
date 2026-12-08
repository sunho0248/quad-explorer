//! Launches each UI spike, measures startup / idle / scroll, prints a markdown table.
//! Usage: bench <exe[|extra-arg]>... (exes speak the common bench protocol)
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::Threading::*;

const STARTUP_RUNS: usize = 7;

fn launch(exe: &Path, out: &Path, extra: &[&str]) -> Child {
    let _ = std::fs::remove_file(out);
    let t0 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros();
    Command::new(exe)
        .arg("--out")
        .arg(out)
        .arg("--t0")
        .arg(t0.to_string())
        .args(extra)
        .spawn()
        .expect("spawn")
}

fn wait_key(out: &Path, key: &str, timeout: Duration) -> Option<f64> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(s) = std::fs::read_to_string(out)
            && let Some(v) = value(&s, key)
        {
            return Some(v);
        }
        sleep(Duration::from_millis(2));
    }
    None
}

fn value(s: &str, key: &str) -> Option<f64> {
    s.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
}

fn cpu_ms(h: HANDLE) -> f64 {
    let z = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) };
    let t =
        |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 10_000.0;
    t(k) + t(u)
}

struct Snap {
    private_mb: f64,
    ws_mb: f64,
    handles: u32,
    gdi: u32,
    user: u32,
    threads: u32,
}

fn snap(child: &Child) -> Snap {
    let h = child.as_raw_handle() as HANDLE;
    unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        GetProcessMemoryInfo(h, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, m.cb);
        let mut handles = 0;
        GetProcessHandleCount(h, &mut handles);
        Snap {
            private_mb: m.PrivateUsage as f64 / 1048576.0,
            ws_mb: m.WorkingSetSize as f64 / 1048576.0,
            handles,
            gdi: GetGuiResources(h, GR_GDIOBJECTS),
            user: GetGuiResources(h, GR_USEROBJECTS),
            threads: thread_count(child.id()),
        }
    }
}

fn thread_count(pid: u32) -> u32 {
    unsafe {
        let s = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut n = 0;
        let mut ok = Thread32First(s, &mut e);
        while ok != 0 {
            n += (e.th32OwnerProcessID == pid) as u32;
            ok = Thread32Next(s, &mut e);
        }
        CloseHandle(s);
        n
    }
}

fn kill(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}

fn main() {
    let out = std::env::temp_dir().join("ui-bench-out.txt");
    println!(
        "| app | startup median (min) ms | idle CPU ms/10s | private MB | working set MB | handles | GDI | USER | threads | scroll fps | p99 frame ms | janky frames/750 | scroll CPU % of 1 core | private MB after scroll |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    for arg in std::env::args().skip(1) {
        let (exe, mode) = arg.split_once('|').unwrap_or((&arg, ""));
        let exe = Path::new(exe);
        let modes: Vec<&str> = mode.split_whitespace().collect();
        let name = format!("{} {mode}", exe.file_stem().unwrap().to_string_lossy());

        let mut starts: Vec<f64> = (0..STARTUP_RUNS)
            .map(|_| {
                let c = launch(exe, &out, &modes);
                let v =
                    wait_key(&out, "startup_ms", Duration::from_secs(30)).expect("no first frame");
                sleep(Duration::from_millis(300));
                kill(c);
                v
            })
            .collect();
        starts.sort_by(f64::total_cmp);

        let c = launch(exe, &out, &modes);
        wait_key(&out, "startup_ms", Duration::from_secs(30));
        sleep(Duration::from_secs(3));
        let h = c.as_raw_handle() as HANDLE;
        let cpu0 = cpu_ms(h);
        sleep(Duration::from_secs(10));
        let idle_cpu = cpu_ms(h) - cpu0;
        let s = snap(&c);
        kill(c);

        let c = launch(exe, &out, &[&modes[..], &["--scroll"]].concat());
        wait_key(&out, "startup_ms", Duration::from_secs(30));
        let h = c.as_raw_handle() as HANDLE;
        let (cpu0, t0) = (cpu_ms(h), Instant::now());
        wait_key(&out, "scroll_done", Duration::from_secs(60)).expect("scroll did not finish");
        let scroll_cpu = (cpu_ms(h) - cpu0) / t0.elapsed().as_secs_f64() / 10.0;
        let after = snap(&c);
        kill(c);
        let r = std::fs::read_to_string(&out).unwrap();
        let v = |k| value(&r, k).unwrap_or(f64::NAN);

        println!(
            "| {name} | {:.0} ({:.0}) | {idle_cpu:.0} | {:.1} | {:.1} | {} | {} | {} | {} | {:.1} | {:.1} | {} | {scroll_cpu:.0} | {:.1} |",
            starts[STARTUP_RUNS / 2],
            starts[0],
            s.private_mb,
            s.ws_mb,
            s.handles,
            s.gdi,
            s.user,
            s.threads,
            v("fps"),
            v("p99_ms"),
            v("janky"),
            after.private_mb
        );
    }
    let _ = std::fs::remove_file(out);
}
