//! File icons and type names from the Windows shell, looked up on one on-demand STA shell thread
//! (docs/architecture.md §3.1) and cached on the UI thread in bounded LRU caches.
//!
//! - Type lookups (`SHGFI_USEFILEATTRIBUTES`, extension only) give an index into the shell's
//!   system image list plus the type name. Cache: extension -> info, capped at 512.
//! - Per-file icons (`.exe`, `.lnk`, `.ico`, ...) are loaded only for visible rows on local
//!   drives into an `Icon` (HICON) LRU capped at 256; eviction drops `Icon`, which destroys it.
//! - The shell thread starts on first use and exits after `SHELL_IDLE_EXIT` without work.

#![deny(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::shell::{SysImageList, file_small_icon, type_info};
use qx_win::{ComInit, Icon, OwnedThread, WideCString};

/// Extension-keyed type cache capacity (§3.1).
pub const TYPE_CACHE_CAP: usize = 512;
/// Per-file HICON cache capacity (§3.1).
pub const FILE_ICON_CACHE_CAP: usize = 256;
/// The shell thread exits after this long without work, unloading what the shell pulled in and
/// keeping the idle thread count within budget B6.
const SHELL_IDLE_EXIT: Duration = Duration::from_secs(2);
/// Bounded shutdown: a shell call stuck in a third-party extension is detached after this.
const SHELL_JOIN_TIMEOUT: Duration = Duration::from_millis(250);
/// Queued per-file requests beyond this drop the oldest (rows scrolled out of view).
const MAX_QUEUED_FILE_JOBS: usize = 256;

/// Extensions whose icon lives in the file itself.
const PER_FILE_ICON_EXTS: [&str; 6] = ["exe", "lnk", "ico", "cur", "ani", "url"];

enum Job {
    Type {
        key: Vec<u16>,
        probe: WideCString,
        attrs: u32,
    },
    File {
        path: Vec<u16>,
        ext_path: WideCString,
    },
}

/// Shell reply. `Icon` (HICON) and the image list are process-wide handles, so they may cross
/// threads; the UI thread owns and destroys every `Icon`.
enum Reply {
    Type {
        key: Vec<u16>,
        info: Option<(SysImageList, i32, Vec<u16>)>,
    },
    File {
        path: Vec<u16>,
        icon: Option<Icon>,
    },
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    file_jobs: usize,
    stop: bool,
    exited: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    tid: AtomicU32,
    done: (Mutex<bool>, Condvar),
}

/// Wake callback run after each reply so the UI thread drains results (e.g. `PostMessageW`).
pub type Wake = Arc<dyn Fn() + Send + Sync>;

struct ShellThread {
    shared: Arc<Shared>,
    thread: Option<OwnedThread>,
}

impl ShellThread {
    fn spawn(tx: mpsc::Sender<Reply>, wake: Wake) -> Option<Self> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            tid: AtomicU32::new(0),
            done: (Mutex::new(false), Condvar::new()),
        });
        let s = Arc::clone(&shared);
        let thread = OwnedThread::spawn("qx-shell", move || {
            struct Done(Arc<Shared>);
            impl Drop for Done {
                fn drop(&mut self) {
                    let mut q = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.exited = true;
                    drop(q);
                    let (lock, cvar) = &self.0.done;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cvar.notify_all();
                }
            }
            let _done = Done(Arc::clone(&s));
            shell_loop(&s, &tx, &wake);
        })
        .map_err(|e| log::warn!("failed to start shell thread: {e}"))
        .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Queues `job`, or hands it back if the thread already exited (caller respawns).
    fn submit(&self, job: Job) -> Result<(), Job> {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.exited || q.stop {
            return Err(job);
        }
        if matches!(job, Job::File { .. }) {
            if q.file_jobs >= MAX_QUEUED_FILE_JOBS
                && let Some(pos) = q.jobs.iter().position(|j| matches!(j, Job::File { .. }))
            {
                q.jobs.remove(pos);
                q.file_jobs -= 1;
            }
            q.file_jobs += 1;
        }
        q.jobs.push_back(job);
        drop(q);
        let tid = self.shared.tid.load(Ordering::Acquire);
        // tid == 0: the thread has not reached its first queue check yet and will see the job.
        if tid != 0 {
            let _ = qx_win::user::post_thread_wake(tid);
        }
        Ok(())
    }
}

impl Drop for ShellThread {
    fn drop(&mut self) {
        {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.stop = true;
            q.jobs.clear();
        }
        let tid = self.shared.tid.load(Ordering::Acquire);
        if tid != 0 {
            let _ = qx_win::user::post_thread_wake(tid);
        }
        let (lock, cvar) = &self.shared.done;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (finished, _) = cvar
            .wait_timeout_while(guard, SHELL_JOIN_TIMEOUT, |d| !*d)
            .unwrap_or_else(|e| e.into_inner());
        let finished = *finished;
        if let Some(t) = self.thread.take() {
            if finished {
                let _ = t.join();
            } else {
                log::warn!("shell thread stuck in a shell call at shutdown; detaching it");
                t.detach_stuck();
            }
        }
    }
}

fn shell_loop(shared: &Shared, tx: &mpsc::Sender<Reply>, wake: &Wake) {
    // Message queue first, so a wake posted after any later queue check is never lost.
    let tid = qx_win::user::init_thread_message_queue();
    shared.tid.store(tid, Ordering::Release);
    let _com = match ComInit::sta() {
        Ok(c) => c,
        Err(e) => {
            log::warn!("shell thread CoInitializeEx failed: {e}");
            return;
        }
    };
    let mut idle_since = Instant::now();
    loop {
        let job = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.stop {
                return;
            }
            let job = q.jobs.pop_front();
            if matches!(job, Some(Job::File { .. })) {
                q.file_jobs -= 1;
            }
            if job.is_none() && idle_since.elapsed() >= SHELL_IDLE_EXIT {
                // Marked under the lock: a concurrent `submit` sees `exited` and respawns.
                q.exited = true;
                return;
            }
            job
        };
        let Some(job) = job else {
            let left = SHELL_IDLE_EXIT.saturating_sub(idle_since.elapsed());
            qx_win::user::wait_and_pump_thread_messages(left.as_millis() as u32 + 1);
            continue;
        };
        let reply = match job {
            Job::Type { key, probe, attrs } => Reply::Type {
                key,
                info: type_info(&probe, attrs).map(|t| (t.image_list, t.icon_index, t.type_name)),
            },
            Job::File { path, ext_path } => Reply::File {
                path,
                icon: file_small_icon(&ext_path),
            },
        };
        if tx.send(reply).is_err() {
            return;
        }
        wake();
        idle_since = Instant::now();
    }
}

/// Minimal LRU map: `HashMap` plus a use counter; eviction scans for the oldest (caps are small).
struct Lru<V> {
    map: HashMap<Vec<u16>, (u64, V)>,
    cap: usize,
    tick: u64,
}

impl<V> Lru<V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            cap,
            tick: 0,
        }
    }

    fn get(&mut self, key: &[u16]) -> Option<&V> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(key).map(|(t, v)| {
            *t = tick;
            &*v
        })
    }

    fn insert(&mut self, key: Vec<u16>, value: V) {
        self.tick += 1;
        if !self.map.contains_key(&key)
            && self.map.len() >= self.cap
            && let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
        {
            self.map.remove(&oldest); // drops an `Icon` -> DestroyIcon
        }
        self.map.insert(key, (self.tick, value));
    }
}

/// What to draw for one row.
pub enum RowIcon<'a> {
    None,
    System(SysImageList, i32),
    File(&'a Icon),
}

/// UI-thread icon and type-name caches plus the shell thread that fills them.
pub struct IconCache {
    types: Lru<Option<(SysImageList, i32, Vec<u16>)>>,
    files: Lru<Option<Icon>>,
    pending: HashSet<Vec<u16>>,
    shell: Option<ShellThread>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    wake: Wake,
}

impl IconCache {
    pub fn new(wake: Wake) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            types: Lru::new(TYPE_CACHE_CAP),
            files: Lru::new(FILE_ICON_CACHE_CAP),
            pending: HashSet::new(),
            shell: None,
            tx,
            rx,
            wake,
        }
    }

    fn submit(&mut self, job: Job) {
        let job = match &self.shell {
            Some(s) => match s.submit(job) {
                Ok(()) => return,
                Err(job) => job,
            },
            None => job,
        };
        // Not started yet, or exited after idling: (re)start it (joining the exited one).
        self.shell = None;
        self.shell = ShellThread::spawn(self.tx.clone(), Arc::clone(&self.wake));
        if let Some(s) = &self.shell {
            let _ = s.submit(job);
        }
    }

    /// Type cache key: lowercased extension, or a marker for folders.
    fn type_key(name: &[u16], is_dir: bool) -> Vec<u16> {
        if is_dir {
            return vec![u16::from(b'\\')];
        }
        let mut k: Vec<u16> = qx_core::listing::extension(name).to_vec();
        for c in &mut k {
            if (u16::from(b'A')..=u16::from(b'Z')).contains(c) {
                *c += 32;
            }
        }
        k
    }

    fn type_entry(&mut self, name: &[u16], is_dir: bool) -> Option<&(SysImageList, i32, Vec<u16>)> {
        let key = Self::type_key(name, is_dir);
        if self.types.get(&key).is_none() {
            if self.pending.insert(key.clone()) {
                let mut probe: Vec<u16> = "x.".encode_utf16().collect();
                probe.extend_from_slice(&key);
                let attrs = if is_dir { 0x10 } else { 0x80 };
                if let Ok(probe) =
                    WideCString::from_utf16(if is_dir { &probe[..1] } else { &probe })
                {
                    self.submit(Job::Type { key, probe, attrs });
                }
            }
            return None;
        }
        self.types.get(&key).and_then(Option::as_ref)
    }

    /// Display type name for a row ("File folder", "Text Document", ...), once the shell answered.
    pub fn type_name(&mut self, name: &[u16], is_dir: bool) -> Option<&[u16]> {
        self.type_entry(name, is_dir).map(|t| t.2.as_slice())
    }

    /// Icon for a visible row. `full_path` is given only for local folders; per-file icons are
    /// never loaded for network paths (§3.1).
    pub fn row_icon(
        &mut self,
        name: &[u16],
        is_dir: bool,
        full_path: Option<&[u16]>,
    ) -> RowIcon<'_> {
        if !is_dir
            && let Some(path) = full_path
            && has_per_file_icon(name)
        {
            match self.files.get(path).map(Option::is_some) {
                None => {
                    if self.pending.insert(path.to_vec())
                        && let Ok(ext_path) = WideCString::from_utf16(path)
                    {
                        self.submit(Job::File {
                            path: path.to_vec(),
                            ext_path,
                        });
                    }
                }
                Some(true) => {
                    return match self.files.get(path) {
                        Some(Some(icon)) => RowIcon::File(icon),
                        _ => RowIcon::None,
                    };
                }
                Some(false) => {} // no icon of its own: use the type icon
            }
        }
        match self.type_entry(name, is_dir) {
            Some(&(list, index, _)) => RowIcon::System(list, index),
            None => RowIcon::None,
        }
    }

    /// Moves shell replies into the caches. Returns `true` if anything new can be drawn.
    pub fn drain(&mut self) -> bool {
        let mut any = false;
        while let Ok(reply) = self.rx.try_recv() {
            any = true;
            match reply {
                Reply::Type { key, info } => {
                    self.pending.remove(&key);
                    self.types.insert(key, info);
                }
                Reply::File { path, icon } => {
                    self.pending.remove(&path);
                    self.files.insert(path, icon);
                }
            }
        }
        // Requests dropped by the bounded queue (or lost to a stuck thread) can be asked again.
        if self.pending.len() > MAX_QUEUED_FILE_JOBS * 2 {
            self.pending.clear();
        }
        any
    }

    /// Number of cached per-file icons (each one HICON).
    #[cfg(test)]
    pub fn file_icon_count(&self) -> usize {
        self.files.map.values().filter(|(_, v)| v.is_some()).count()
    }
}

/// True for extensions whose icon lives in the file itself.
pub fn has_per_file_icon(name: &[u16]) -> bool {
    let ext = qx_core::listing::extension(name);
    PER_FILE_ICON_EXTS.iter().any(|e| {
        e.len() == ext.len()
            && e.bytes()
                .zip(ext.iter())
                .all(|(a, &b)| u16::from(a) == b || u16::from(a) == b + 32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recently_used_at_capacity() {
        let mut lru: Lru<u32> = Lru::new(2);
        lru.insert(vec![1], 1);
        lru.insert(vec![2], 2);
        assert!(lru.get(&[1]).is_some()); // 1 is now newer than 2
        lru.insert(vec![3], 3);
        assert!(lru.get(&[2]).is_none());
        assert!(lru.get(&[1]).is_some() && lru.get(&[3]).is_some());
        assert_eq!(lru.map.len(), 2);
    }

    #[test]
    fn per_file_icon_extensions_match_case_insensitively() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(has_per_file_icon(&w("Setup.EXE")));
        assert!(has_per_file_icon(&w("a.lnk")));
        assert!(!has_per_file_icon(&w("a.exe.txt")));
        assert!(!has_per_file_icon(&w("exe")));
    }

    /// One cache lifetime: request a per-file icon and two type lookups, wait, then drop.
    fn icon_cache_cycle() {
        let mut cache = IconCache::new(Arc::new(|| {}));
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let exe = w(&format!(r"{sys}\System32\notepad.exe"));
        let t0 = Instant::now();
        // First calls only queue work and return immediately.
        assert!(matches!(
            cache.row_icon(&w("notepad.exe"), false, Some(&exe)),
            RowIcon::None
        ));
        assert!(cache.type_name(&w("a.txt"), false).is_none());
        assert!(cache.type_name(&w("sub"), true).is_none());
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "lookups must not block"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            cache.drain();
            if cache.file_icon_count() == 1
                && cache.type_name(&w("a.txt"), false).is_some()
                && cache.type_name(&w("sub"), true).is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cache.file_icon_count(), 1, "notepad.exe icon not loaded");
        assert!(matches!(
            cache.row_icon(&w("notepad.exe"), false, Some(&exe)),
            RowIcon::File(_)
        ));
        assert!(
            !cache
                .type_name(&w("b.TXT"), false)
                .unwrap_or(&[])
                .is_empty()
        );
    }

    /// Icons and type names resolve on the shell thread without blocking the caller; every
    /// HICON is destroyed and the thread joined when the cache drops. After one warm-up (the
    /// shell's own process-wide image list and caches), repeated cycles return GDI/USER objects
    /// and handles exactly to baseline.
    #[test]
    fn shell_thread_fills_caches_and_releases_every_icon() {
        let _guard = crate::app::UI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        icon_cache_cycle();
        let before = qx_win::LiveCounters::snapshot();
        let gui0 = qx_win::metrics::current_process_gui_counts();
        let handles0 = qx_win::metrics::current_process_handle_count().unwrap();
        for _ in 0..20 {
            icon_cache_cycle();
        }
        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.icons, before.icons);
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.com_inits, before.com_inits);
        let gui1 = qx_win::metrics::current_process_gui_counts();
        assert_eq!(
            gui1, gui0,
            "(GDI, USER) objects grew across 20 icon cache cycles"
        );
        let handles1 = qx_win::metrics::current_process_handle_count().unwrap();
        assert!(handles1 <= handles0 + 2, "handles {handles0} -> {handles1}");
    }
}
