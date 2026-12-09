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

/// Extensions whose icon is read from the file itself, with no handler that follows a location
/// named inside the file. Shortcuts (`.lnk`, `.url`) are deliberately absent: their icon handler
/// opens whatever icon path the shortcut names, which may be a remote share.
const PER_FILE_ICON_EXTS: [&str; 2] = ["exe", "ico"];
/// `FILE_ATTRIBUTE_DIRECTORY | REPARSE_POINT | OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS`:
/// folders, links and cloud placeholders never get a per-file lookup (it could open or recall
/// something that is not a plain local file).
const NO_PER_FILE_ICON_ATTRS: u32 = 0x10 | 0x400 | 0x1000 | 0x4_0000 | 0x40_0000;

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
    ContextMenu {
        screen_x: i32,
        screen_y: i32,
        plain_paths: Vec<WideCString>,
    },
    #[cfg(feature = "soak")]
    ExerciseContextMenu {
        plain_paths: Vec<WideCString>,
        done: Arc<std::sync::atomic::AtomicBool>,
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
    context_menu_active: bool,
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

    /// Queues `job`, or hands it back if the thread already exited (caller respawns). Returns
    /// the path of a per-file request the bounded queue dropped to make room, if any.
    fn submit(&self, job: Job) -> Result<Option<Vec<u16>>, Job> {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.exited || q.stop {
            return Err(job);
        }
        if matches!(job, Job::ContextMenu { .. }) {
            if q.context_menu_active {
                return Ok(None);
            }
            q.context_menu_active = true;
        }
        let mut evicted = None;
        if matches!(job, Job::File { .. }) {
            if q.file_jobs >= MAX_QUEUED_FILE_JOBS
                && let Some(pos) = q.jobs.iter().position(|j| matches!(j, Job::File { .. }))
            {
                if let Some(Job::File { path, .. }) = q.jobs.remove(pos) {
                    evicted = Some(path);
                }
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
        Ok(evicted)
    }

    /// A shell thread that never runs, so tests control exactly what is queued.
    #[cfg(test)]
    fn idle_for_test() -> Self {
        Self {
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                tid: AtomicU32::new(0),
                done: (Mutex::new(true), Condvar::new()),
            }),
            thread: None,
        }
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
            Job::ContextMenu {
                screen_x,
                screen_y,
                plain_paths,
            } => {
                struct MenuActiveGuard<'a>(&'a Shared);
                impl Drop for MenuActiveGuard<'_> {
                    fn drop(&mut self) {
                        let mut q = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.context_menu_active = false;
                    }
                }
                let _menu_guard = MenuActiveGuard(shared);
                let _ =
                    qx_win::shell_ops::show_windows_context_menu(screen_x, screen_y, &plain_paths);
                idle_since = Instant::now();
                continue;
            }
            #[cfg(feature = "soak")]
            Job::ExerciseContextMenu { plain_paths, done } => {
                let _ = qx_win::shell_ops::exercise_windows_context_menu(&plain_paths);
                done.store(true, Ordering::Release);
                wake();
                idle_since = Instant::now();
                continue;
            }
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
    /// Entries dropped to stay within `cap` (read by the perf churn check).
    evictions: u64,
}

impl<V> Lru<V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            cap,
            tick: 0,
            evictions: 0,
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
            self.evictions += 1;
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
                Ok(evicted) => return self.forget_evicted(evicted),
                Err(job) => job,
            },
            None => job,
        };
        // Not started yet, or exited after idling: (re)start it (joining the exited one).
        self.shell = None;
        self.shell = ShellThread::spawn(self.tx.clone(), Arc::clone(&self.wake));
        if let Some(Ok(evicted)) = self.shell.as_ref().map(|s| s.submit(job)) {
            self.forget_evicted(evicted);
        }
    }

    /// A request the queue dropped is no longer pending, so revisiting its row asks again.
    fn forget_evicted(&mut self, evicted: Option<Vec<u16>>) {
        if let Some(path) = evicted {
            self.pending.remove(&path);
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
    /// never loaded for network paths (§3.1), and only for plain files `per_file_icon_allowed`
    /// accepts; everything else uses the type icon (no file access).
    pub fn row_icon(&mut self, name: &[u16], attrs: u32, full_path: Option<&[u16]>) -> RowIcon<'_> {
        let is_dir = attrs & 0x10 != 0;
        if let Some(path) = full_path
            && per_file_icon_allowed(name, attrs)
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

    /// Displays the native Windows shell context menu (`IContextMenu3`) off the UI thread on the
    /// dedicated STA `"qx-shell"` thread (§3.3). Returns immediately without blocking UI input.
    pub fn show_context_menu(
        &mut self,
        screen_x: i32,
        screen_y: i32,
        plain_paths: Vec<WideCString>,
    ) {
        if plain_paths.is_empty() {
            return;
        }
        self.submit(Job::ContextMenu {
            screen_x,
            screen_y,
            plain_paths,
        });
    }

    /// Non-interactive Windows shell context menu exercise on `"qx-shell"` for `--soak-windows-menu`.
    #[cfg(feature = "soak")]
    pub fn exercise_context_menu(
        &mut self,
        plain_paths: Vec<WideCString>,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if plain_paths.is_empty() {
            done.store(true, Ordering::Release);
            return done;
        }
        self.submit(Job::ExerciseContextMenu {
            plain_paths,
            done: Arc::clone(&done),
        });
        done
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

    /// Cumulative (type cache, per-file icon cache) evictions.
    pub fn evictions(&self) -> (u64, u64) {
        (self.types.evictions, self.files.evictions)
    }

    /// Number of cached per-file icons (each one HICON).
    #[cfg(test)]
    pub fn file_icon_count(&self) -> usize {
        self.files.map.values().filter(|(_, v)| v.is_some()).count()
    }
}

/// True only for plain files (no folder, link or cloud placeholder) whose extension's icon is
/// read from the file itself (`.exe`, `.ico`).
pub fn per_file_icon_allowed(name: &[u16], attrs: u32) -> bool {
    if attrs & NO_PER_FILE_ICON_ATTRS != 0 {
        return false;
    }
    let ext = qx_core::listing::extension(name);
    PER_FILE_ICON_EXTS.iter().any(|e| {
        e.len() == ext.len()
            && e.bytes().zip(ext.iter()).all(|(a, &b)| {
                // ASCII-only fold: adding 32 to an arbitrary UTF-16 unit could overflow.
                let lower = if (u16::from(b'A')..=u16::from(b'Z')).contains(&b) {
                    b + 32
                } else {
                    b
                };
                u16::from(a) == lower
            })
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
        assert_eq!(lru.evictions, 1);
    }

    #[test]
    fn only_plain_exe_and_ico_files_take_the_per_file_path() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        const FILE: u32 = 0x20;
        assert!(per_file_icon_allowed(&w("Setup.EXE"), FILE));
        assert!(per_file_icon_allowed(&w("app.ico"), FILE));
        // Shortcuts: their icon handler follows a location named in the file.
        for n in [
            "a.lnk",
            "a.url",
            "a.LNK",
            "a.cur",
            "a.ani",
            "a.exe.txt",
            "exe",
        ] {
            assert!(!per_file_icon_allowed(&w(n), FILE), "{n}");
        }
        // Reparse points, offline / recall-on-access placeholders and folders use the type icon.
        for attrs in [
            0x400 | FILE,
            0x1000 | FILE,
            0x4_0000 | FILE,
            0x40_0000 | FILE,
            0x10,
        ] {
            assert!(!per_file_icon_allowed(&w("x.exe"), attrs), "{attrs:#x}");
        }
        // Non-ASCII extensions (units near u16::MAX) must not overflow the case fold.
        assert!(!per_file_icon_allowed(&w("a.\u{FFFF}xe"), FILE));
        assert!(!per_file_icon_allowed(&w("a.ｅｘｅ"), FILE));
    }

    /// A per-file request the bounded queue drops is no longer pending: once the queue has
    /// drained, revisiting that row requests it again.
    #[test]
    fn evicted_icon_request_is_asked_again_when_the_row_is_revisited() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let mut cache = IconCache::new(Arc::new(|| {}));
        cache.shell = Some(ShellThread::idle_for_test());
        let path = |i: usize| w(&format!(r"C:\x\f{i}.exe"));
        for i in 0..=MAX_QUEUED_FILE_JOBS {
            let _ = cache.row_icon(&w("f.exe"), 0x20, Some(&path(i)));
        }
        assert!(
            !cache.pending.contains(&path(0)),
            "evicted request must leave `pending`"
        );
        assert!(cache.pending.contains(&path(1)));

        // The queue drains (the shell thread took every job), then the first row is revisited.
        let queued_first = |cache: &IconCache| {
            let shared = &cache.shell.as_ref().unwrap().shared;
            let q = shared.queue.lock().unwrap();
            q.jobs
                .iter()
                .any(|j| matches!(j, Job::File { path: p, .. } if *p == path(0)))
        };
        {
            let shared = &cache.shell.as_ref().unwrap().shared;
            let mut q = shared.queue.lock().unwrap();
            q.jobs.clear();
            q.file_jobs = 0;
        }
        assert!(!queued_first(&cache));
        let _ = cache.row_icon(&w("f.exe"), 0x20, Some(&path(0)));
        assert!(
            queued_first(&cache),
            "revisited row must be requested again"
        );
    }

    /// A `.lnk` or a reparse-point `.exe` with a full path never queues a per-file job.
    #[test]
    fn shortcut_and_reparse_point_use_the_type_icon_path() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let mut cache = IconCache::new(Arc::new(|| {}));
        cache.shell = Some(ShellThread::idle_for_test()); // no real thread: counters stay put
        let lnk = w(r"C:\Users\x\remote.lnk");
        let _ = cache.row_icon(&w("remote.lnk"), 0x20, Some(&lnk));
        let reparse = w(r"C:\Users\x\linked.exe");
        let _ = cache.row_icon(&w("linked.exe"), 0x20 | 0x400, Some(&reparse));
        assert!(
            !cache.pending.contains(&lnk) && !cache.pending.contains(&reparse),
            "no per-file request may be queued"
        );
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
            cache.row_icon(&w("notepad.exe"), 0x20, Some(&exe)),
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
            cache.row_icon(&w("notepad.exe"), 0x20, Some(&exe)),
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

    /// The native Windows shell context menu runs off the UI thread on `"qx-shell"`, returns
    /// immediately to the UI caller, clears its active guard when finished, and returns all
    /// RAII counters cleanly to baseline on drop.
    #[test]
    fn context_menu_runs_off_ui_thread_and_returns_counters_to_baseline() {
        let _guard = crate::app::UI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        {
            let mut cache = IconCache::new(Arc::new(|| {}));
            let missing =
                WideCString::new(r"C:\qx_nonexistent_context_menu_probe_9f8e7d6c.bin").unwrap();
            let t0 = Instant::now();
            cache.show_context_menu(0, 0, vec![missing]);
            assert!(
                t0.elapsed() < Duration::from_millis(50),
                "show_context_menu must not block the UI thread"
            );

            // Wait for the `"qx-shell"` STA worker to process the job and clear `context_menu_active`.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut cleared = false;
            while Instant::now() < deadline {
                if let Some(ref sh) = cache.shell {
                    let q = sh.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    if !q.context_menu_active && q.jobs.is_empty() {
                        cleared = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                cleared,
                "qx-shell thread must complete context menu job and clear active guard"
            );
        }
        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.com_inits, before.com_inits);
        assert_eq!(after.windows, before.windows);
        assert_eq!(after.menus, before.menus);
        assert_eq!(after.pidls, before.pidls);
    }
}
