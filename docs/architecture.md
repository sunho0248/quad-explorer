# quad-explorer architecture

Status: design for the MVP, step 1 of the project. Numbers come from the spike in
[`spikes/ui-bench`](../spikes/ui-bench) on one test PC: Intel Core i5-12400
(6 cores / 12 threads), 16 GB RAM, NVMe SSD, Windows 11 Home build 26300, 75 Hz
display at 100 % scaling. Release builds, warm file cache, medians of repeated runs.

## 요약 (owner summary)

- **UI는 Win32(`windows` crate) + 직접 그리는 가상화 리스트(GDI 백버퍼, 스크롤 시 블릿 후 새로 드러난 줄만 그림)로 결정했습니다.**
  이 PC에서 4개 창 x 1만 행 기준으로 첫 화면까지 73 ms, 메모리(private) 10 MB, 스레드 4개, 핸들 130개, 유휴 CPU 0, 스크롤 75 fps(끊김 0, CPU 16 %)였습니다.
  egui는 180–390 MB에 255–376 ms, Slint는 198 MB에 349 ms, Direct2D(GPU)는 43 MB에 핸들 758개였습니다. GPU를 쓰는 방식은 그래픽 드라이버가 프로세스에 올라오기 때문에 무겁고, 우리가 통제할 수 없는 핸들과 스레드가 많아집니다.
  시스템 ListView 컨트롤도 GDI만큼 가볍지만 시작이 2배 느리고(152 ms) 한 줄 단위로만 스크롤되어 대안으로만 남겨둡니다.
- 대신 화면 낭독기 지원(UI Automation), 선택/키보드 처리를 직접 만들어야 하며, 이 작업은 구현 계획(PR 3)에 넣었습니다.
- **파일 목록 읽기**는 `GetFileInformationByHandleEx`(10만 개 46 ms, `std::fs`는 77 ms)로 하고, 항상 UI 스레드 밖에서 읽습니다. 다른 폴더로 이동하면 바로 취소되며, 큰 폴더는 읽는 도중에도 정렬된 상태로 보여 줍니다.
- **이름 정렬**은 Windows 탐색기와 같은 순서(`file2` < `file10`, 한글 포함)를 미리 만든 정렬 키로 처리합니다. 10만 개 기준 35 ms로, 일반 비교 방식(158 ms)보다 4.5배 빠르고 결과 순서는 100 % 같습니다.
- **Windows 셸은 세 곳에서만, 필요할 때만** 씁니다. 파일 아이콘(크기 제한이 있는 캐시), 휴지통 삭제, 선택 메뉴인 "Windows 메뉴"입니다. 복사/이동/이름 바꾸기/새 폴더/영구 삭제는 모두 직접 구현합니다.
- **누수 방지:** 모든 핸들과 COM 객체를 해제를 보장하는 래퍼 타입으로만 다루고, 직접 해제 호출은 clippy로 금지합니다. 캐시는 모두 상한이 있습니다. 탭과 폴더를 수천 번 열고 닫으면서 메모리, 핸들, GDI/USER 객체, 스레드 수가 늘지 않는지 확인하는 soak 테스트를 CI(짧게)와 로컬(24시간)에서 돌립니다.
- **성능 목표(§5):** 시작 ≤ 120 ms, 1만 개 폴더 표시 ≤ 30 ms, 10만 개 폴더 첫 화면 ≤ 50 ms / 정렬 완료 ≤ 200 ms, 4개 창 유휴 메모리 ≤ 25 MB, 유휴 CPU 0입니다. 모두 자동으로 측정합니다.
- **MVP는 PR 5개로 나눕니다:** ① 뼈대·창 배치 ② 탭·주소창·키보드·변경 감지 ③ 열·정렬·큰 폴더·아이콘·접근성 ④ 파일 작업 ⑤ 설정·폴더 세트·세션 복원.
  외부 앱과의 드래그 앤 드롭, 미리보기, 검색, 압축 파일, 다크 모드 등은 MVP 범위에서 뺐습니다.
- 측정 코드는 `spikes/ui-bench`에 있고, 같은 명령으로 다시 측정할 수 있습니다.

---

## 1. UI stack

**Decision: plain Win32 through the `windows` crate, with our own custom-drawn, virtualized
list rendered with GDI into a back buffer. Scrolling blits the buffer and repaints only the
newly exposed strip.** Standard controls are used where they already do the job: EDIT for the
address bar and inline rename (IME, clipboard and undo come for free), and menus. Tabs, pane
splitters and the list are drawn by us.

### 1.1 What was measured

Every candidate draws the same window: 1600x1000, 2x2 panes, each a 10,000-row list with three
columns (name, size, modified). One row in three has a Korean name, and every tenth row is
highlighted. Each app reports when its first frame is presented. The `bench` harness launches it
7 times for startup, then once for 10 s idle, then once with automatic scrolling (7 px per frame
in all four panes at once, 750 measured frames). It reads the process counters from outside
(`GetProcessMemoryInfo`, `GetProcessHandleCount`, `GetGuiResources`, a toolhelp thread count).

| candidate | startup ms median (min) | idle CPU (ms per 10 s) | private MB | working set MB | handles | GDI | USER | threads | scroll fps (75 Hz) | p99 frame ms | janky frames /750 | CPU while scrolling (% of 1 core) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Win32 + Direct2D (hardware) | 141 (122) | 0 | 42.5 | 47.0 | 758 | 9 | 12 | 16 | 75.0 | 15.2 | 0 | 34 |
| Win32 + Direct2D (software target) | 82 (81) | 0 | 27.7 | 40.0 | 178 | 9 | 11 | 15 | 73.9 | 23.5 | 11 | 69 |
| Win32 + GDI, full repaint per frame | 90 (72) | 0 | 10.4 | 19.2 | 130 | 14 | 10 | 4 | 73.9 | 24.4 | 11 | 55 |
| **Win32 + GDI, blit scroll** | **73 (68)** | **0** | **10.3** | **19.2** | **130** | **14** | **10** | **4** | **75.0** | **15.7** | **0** | **16** |
| Win32 + system virtual ListView (`LVS_OWNERDATA`)¹ | 152 (150) | 0 | 10.4 | 20.2 | 144 | 32 | 22 | 4 | 74.8 | 15.2 | 2 | 39 |
| egui 0.38 + glow (OpenGL) | 255 (245) | 0 | 181.5 | 93.6 | 316 | 22 | 20 | 16 | 75.0 | 15.6 | 0 | 16 |
| egui 0.38 + wgpu | 376 (367) | 0 | 387.7 | 138.3 | 406 | 18 | 23 | 19 | 59.9 | 27.3 | 189 | 12 |
| Slint 1.19 (winit + femtovg/OpenGL) | 349 (337) | 0 | 197.8 | 100.3 | 318 | 16 | 18 | 22 | 61.3 | 18.1 | 0 | 23 |

"Janky" means a frame interval above 1.5x the median. ¹ The ListView can only scroll in whole
rows, so it scrolled one row (about 20 px) per frame instead of 7 px.
Private bytes after the scroll test stayed within 3 MB of the idle value for every candidate
(egui + glow dropped by 8 MB). The `bench` output, including that column, is reproducible with
`spikes/ui-bench`.

Korean names rendered correctly in every toolkit; this was checked on screenshots. egui needs its
`system_fonts` feature for it.

### 1.2 Why this choice

- **Lighter.** The GPU-based stacks (egui, Slint, hardware Direct2D) load the graphics driver
  into the process: 42–388 MB private bytes, 16–22 threads, 300–760 handles before showing a
  single file. GDI uses 10 MB, 4 threads and 130 handles for the same window. For an app that
  stays open for days next to everything else, that difference is the whole point.
- **Faster startup.** 73 ms to the first frame, against 255–376 ms for egui and Slint. Graphics
  device creation is a large part of that: the same Direct2D code starts 60 ms sooner on the
  software target than on the hardware one, and app code cannot remove that cost.
- **Smooth enough, and cheap.** Blit scrolling keeps up with the display (0 janky frames, p99
  15.7 ms at 75 Hz) at 16 % of one core while four lists scroll at once. Full repaints are
  heavier (55 %), so the list must repaint only what changed. That is a rule of the list widget,
  not a limit of GDI.
- **Idle is 0 for everyone.** None of the candidates used CPU while idle, so idle CPU does not
  decide anything. The budget in §5 still checks it.
- **Fewer things that can leak.** With GDI, the resources are a handful of fonts, brushes, a back-buffer
  bitmap and DCs that we create and wrap (§4). The GPU stacks hold hundreds of handles owned by the
  driver and the toolkit, outside our control and invisible to our soak checks.

Rejected:
- **Direct2D (hardware):** fine visually, but 4x the memory, 6x the handles and 4x the threads of
  GDI for no gain a file list needs. The **software target** removes the driver but stays at
  28 MB / 15 threads and is slower to scroll than GDI.
- **egui:** immediate mode rebuilds the whole UI on every input and keeps its own glyph atlas.
  glow scrolls well, but it costs 180 MB and 255 ms startup, and its text input is egui's own
  widget rather than the system EDIT control (IME, clipboard and undo behave differently).
- **egui + wgpu:** heaviest (388 MB) and missed vsync on this PC (60 fps on a 75 Hz display, 189
  janky frames).
- **Slint:** a nice retained toolkit, but the same GPU cost (198 MB, 349 ms, 22 threads) and it
  dropped to 61 fps here. Its software renderer was not measured because it cannot report frames,
  which this benchmark needs.
- **System ListView:** as light as GDI, and it brings accessibility, keyboard handling and
  rubber-band selection with it. But it started 2x slower (152 ms; not profiled), scrolls
  only by whole rows, has no supported dark mode and limits how rows look. It
  stays the fallback if the custom list turns out too costly to build.

What the choice costs us, and the plan for it:
- **Accessibility:** a custom-drawn list is invisible to screen readers unless we implement UI
  Automation. PR 3 adds a minimal UIA provider: List/ListItem, the Selection and SelectionItem
  patterns, Grid/Table for the columns, and Invoke.
- **Our own input handling:** selection model, keyboard navigation, rubber-band selection, type-to-find
  and tooltips. The keyboard and selection logic sits in `qx-core` as plain Rust with unit tests;
  the widget only maps input to it.
- **Text:** GDI ClearType text, with fonts created per monitor DPI (per-monitor-v2 aware). Color
  emoji in file names render monochrome. If that ever matters, DirectWrite can draw into the same
  GDI back buffer (`IDWriteBitmapRenderTarget`) without a GPU device, behind the same five drawing
  calls (fill, line, text, icon, blit) that the list uses.

## 2. File system core

**Decision: enumerate with `GetFileInformationByHandleEx(FileFullDirectoryInfo)` and a 64 KiB
buffer, on worker threads, cancellable, shown incrementally. Sort by name with precomputed
`LCMapStringEx` sort keys.** Measured with `spikes/ui-bench/fsbench` on a local NVMe folder,
warm cache, names mixed Korean/English, each step the median of 5 runs:

| step | 10,000 entries (ms) | 100,000 entries (ms) |
|---|---|---|
| `std::fs::read_dir` + `metadata()` | 8.3 | 77.2 |
| `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` | 4.0 | 51.6 |
| **`GetFileInformationByHandleEx(FileFullDirectoryInfo)`, 64 KiB** | **3.6** | **45.7** |
| sort with `StrCmpLogicalW` as comparator | 13.1 | 158.3 |
| **build sort keys `LCMapStringEx(LCMAP_SORTKEY \| NORM_IGNORECASE \| SORT_DIGITSASNUMBERS)`** | **2.7** | **28.1** |
| **sort indices by key (`memcmp`)** | **0.7** | **6.9** |
| sort indices by size | 0.2 | 2.8 |

- `std::fs` was 1.7x slower here, and it also gives each name to us as an `OsString` (WTF-8),
  which would have to be converted back to UTF-16 for display. The handle-based call returns name,
  size, times and attributes for many entries per call into one buffer, with no per-entry
  allocation. `FindFirstFileExW` with large fetch is close behind and stays an acceptable fallback.
- Key-based sorting gives **exactly** the `StrCmpLogicalW` order (verified: 100,000/100,000
  positions match), which is the order Windows users know, at 35 ms total instead of 158 ms.
  A re-sort after the keys exist takes 7 ms. Keys are built on the worker during enumeration,
  so the UI thread only sorts indices.
- A complete 100,000-entry folder is therefore enumerated, keyed and sorted in about 81 ms
  off the UI thread, and a 10,000-entry folder in about 7 ms.
- Not measured here: cold cache (needs a reboot or admin rights to flush) and SMB shares (no NAS
  on the test PC). `xtask perf` takes a `--path` argument so both can be measured on real setups
  later.

### 2.1 Data model

- A folder listing is one `Listing`: a `Vec<Entry>` plus one `Vec<u16>` arena for all names.
  `Entry` is `{ name: (u32 offset, u16 len), attrs: u32, size: u64, mtime: i64, key: (u32, u16) }`,
  40 bytes plus the name and its sort key; 100,000 entries come to roughly 15 MB.
  No per-entry heap allocation.
- Names stay **UTF-16 from the OS to the screen**. Windows returns UTF-16, GDI and DirectWrite take
  UTF-16; converting to `String` and back would cost time and break unpaired surrogates, which
  NTFS allows. Conversion to UTF-8 happens only for logs and the settings file.
- A pane shows a **view**: a `Vec<u32>` of indices into the listing, sorted and filtered.
  Re-sorting or filtering never touches the entries. Selection is a set of entry indices
  remapped by name on refresh.

### 2.2 Loading off the UI thread, cancellation, incremental display

- The UI thread never calls a function that can touch the disk or network. That includes
  `GetFileAttributesW` for address-bar validation and `GetVolumeInformationW` for the drive list.
- Loads run on a small fixed **I/O pool** (2 threads, plus 1 per network server that is
  currently slow, capped at 4 more). Each request carries a `generation: u64` and an
  `Arc<AtomicBool>` cancel flag. Navigating away sets the flag; the worker checks it between
  64 KiB batches and drops its result. The UI also ignores any batch whose generation is not
  the pane's current one, so a late result can never show in the wrong folder.
- Batches are posted to the UI thread with a channel plus `PostMessageW(WM_APP_LOADED)`:
  the first batch as soon as it arrives (first rows on screen after one buffer of entries),
  then at most every 50 ms. Below 5,000 entries the listing is shown only once complete, so
  small folders never flicker.
- Big folders: each batch is sorted on the worker and merged into the view (O(n)) on the UI
  thread, so the list is always sorted and the selection does not jump.
- A call that blocks inside the kernel (an offline SMB server can block `CreateFileW` for
  20+ s) cannot see the cancel flag. The worker registers its thread handle before every
  blocking call, and cancel also calls `CancelSynchronousIo` on it. If the call still does not
  return within 2 s the pane shows "connecting to \\server…" with a cancel button, and the
  thread is left to finish on its own. It is counted against the cap above; when the cap is
  reached new requests to that server fail fast with "server not responding".

### 2.3 Sorting

- Name order matches what Windows users expect (`file2` before `file10`, case-insensitive,
  locale-aware for Korean). Sort keys are built once per entry on the worker with
  `LCMapStringEx(LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS)` and sorting compares
  keys with `memcmp`. Folders first, then the key, then the raw name as a tie-break, so the
  order is total and stable.
- Size, date and type sort on plain integers / the extension key. All sorts are on `u32`
  index vectors with `sort_unstable_by`, which is allocation-free.

### 2.4 Change watching

- One watcher thread owns every watch and waits on one I/O completion port.
  A watch is `ReadDirectoryChangesW` (overlapped, 64 KiB buffer, the SMB maximum) on a
  directory handle opened with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED`.
- Only folders shown in a **visible pane** are watched (at most 4). A tab that becomes visible
  again does a cheap re-enumerate instead of having been watched in the background. So the
  number of watches, handles and buffers is bounded no matter how many tabs are open.
- Debounce: events for a folder are collected for 100 ms after the first one, then applied
  as a delta (stat the changed names on the I/O pool, add/remove/update entries). If the buffer
  overflowed (`ERROR_NOTIFY_ENUM_DIR`, or a completion with 0 bytes) or more than 500 names
  changed, the folder is re-enumerated instead.
- Guaranteed cleanup: the `Watch` type owns the handle, the `OVERLAPPED` and the buffer
  together. Its `Drop` calls `CancelIoEx`, then waits for that I/O to complete
  (`GetOverlappedResult(.., TRUE)`), then closes the handle, and only then frees the buffer.
  Freeing the buffer while the kernel can still write into it is the classic watcher bug.
- Network shares often stop delivering events silently. For UNC paths the pane also
  re-enumerates when it is activated; there is no background polling.

### 2.5 Paths: long, UNC, network, Unicode

- Internally every path is an absolute, normalized UTF-16 path; every API call gets the
  extended form `\\?\C:\…` or `\\?\UNC\server\share\…`. That lifts the 260-character limit
  without relying on the `LongPathsEnabled` registry setting (the manifest still declares
  `longPathAware`). Because `\\?\` turns off normalization, input from the address bar is first
  run through `GetFullPathNameW`. Names with a trailing dot or space, which only work with
  `\\?\`, can therefore be listed, renamed and deleted.
- The address bar shows the normal form (`C:\…`, `\\server\share\…`).
- Mapped drives that are disconnected are shown with their remembered UNC target. The
  app never touches the network at startup: restored tabs on network paths load only when
  shown.
- Korean and other scripts: GDI and DirectWrite pick a fallback font from the system font link
  table (verified in the spike: Hangul renders in all variants). Text input such as rename and
  the address bar uses the standard EDIT control, so the IME works with no extra code.
  Names from macOS-based NAS boxes are often in NFD (decomposed Hangul). They are displayed
  as given. Type-to-find and filter compare after `NormalizeString(NormalizationC, …)`.

## 3. Where the Windows shell is still used

The shell is used for three things only, and only on demand. Everything runs on one
**shell thread**: a single-threaded-apartment thread created on first use. A `ComInit`
guard calls `CoUninitialize` in `Drop`; the thread runs a message loop and takes jobs through
a channel. The thread exits after 60 s idle, which unloads what the shell pulled into the process.

1. **File icons.** `SHGetFileInfoW(path, attrs, SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES)`
   gives an index into the system image list from the extension alone, without opening the
   file. Cache: extension → index, LRU capped at 512. Drawing uses the system image list
   (owned by the shell, never destroyed by us). Per-file icons (`.exe`, `.lnk`, `.ico`) are
   loaded only for visible rows on local drives, into an `HICON` LRU capped at 256; eviction
   drops an `Icon` wrapper that calls `DestroyIcon`. Network paths always use the type icon.
2. **Recycle Bin delete.** `IFileOperation` with `FOFX_RECYCLEONDELETE | FOF_NOCONFIRMATION`
   (we ask for confirmation ourselves), on the shell thread. Shift+Delete deletes permanently
   with native calls and no shell.
3. **"Windows menu" (optional).** Our own right-click menu is native. It has an entry, also
   reachable with Shift+right-click, that shows the shell context menu:
   `SHParseDisplayName` → `SHBindToParent` → `IShellFolder::GetUIObjectOf(IContextMenu)` →
   `QueryContextMenu` into a `Menu` wrapper → `TrackPopupMenuEx` → `InvokeCommand`.
   `WM_INITMENUPOPUP`, `WM_DRAWITEM`, `WM_MEASUREITEM` and `WM_MENUCHAR` are forwarded to
   `IContextMenu3` while it is open. When it closes, the menu is destroyed, the COM objects are
   dropped, and `CoFreeUnusedLibrariesEx` runs. Shell extensions are third-party code
   inside our process and can leak on their own, so this menu stays opt-in. The soak test
   runs with it and without it, and reports separately.

How release is guaranteed: `windows` crate interface types call `Release` in `Drop`, and
COM pointers never leave the shell thread or go into a `static`. PIDLs are wrapped in a `Pidl`
type that calls `CoTaskMemFree` in `Drop`, and the `HMENU` in a `Menu` type that calls
`DestroyMenu` in `Drop`.

**Native (no shell):** copy `CopyFileExW` (progress callback, cancel flag,
`COPY_FILE_NO_BUFFERING` above 256 MB); move `MoveFileWithProgressW`, which on the same volume
is a rename; rename `MoveFileExW`; new folder `CreateDirectoryW`; permanent delete with
`DeleteFileW` / `RemoveDirectoryW` walking bottom-up, clearing the read-only attribute when the
user agrees. Name conflicts, retry, skip and cancel are our own dialogs. Operations run on a
dedicated file-operation thread, one queue, with a progress strip in the window.
Drag between our own panes is internal (no OLE). Drag to or from other applications needs OLE
`IDropTarget` / `DoDragDrop` and is out of MVP scope.

## 4. Resource-leak strategy

1. **One owning type per handle kind**, all in the `qx-win` crate, each with a `Drop` that
   calls the one correct release function:

   | type | release | notes |
   |---|---|---|
   | `std::os::windows::io::OwnedHandle` | `CloseHandle` | files, events, threads, directory handles (std already has it) |
   | `FindHandle` | `FindClose` | only if `FindFirstFileExW` is used anywhere |
   | `GdiObj<T>` (font, brush, pen, bitmap, region) | `DeleteObject` | |
   | `MemDc` / `WindowDc` | `DeleteDC` / `ReleaseDC` | different release functions, so two types |
   | `Selected<'dc>` | re-selects the previous object | a GDI object deleted while still selected into a DC leaks |
   | `Icon`, `Menu`, `Pidl`, `ComInit` | `DestroyIcon`, `DestroyMenu`, `CoTaskMemFree`, `CoUninitialize` | |
   | `Watch` | `CancelIoEx` + wait + `CloseHandle` + free buffer | see §2.4 |
   | COM interfaces | `Release` | already done by the `windows` crate |

   `clippy.toml` `disallowed-methods` bans calling `CloseHandle`, `DeleteObject`,
   `DestroyIcon`, `FindClose` and similar directly outside `qx-win`, so a raw handle
   cannot be released (or forgotten) by hand somewhere else.
2. **Live counters in debug builds.** Each wrapper increments a per-type `AtomicUsize` on
   creation and decrements it in `Drop`. Unit and integration tests assert that the counters
   return to zero after a pane, tab or file operation is dropped. This catches most leaks in
   plain `cargo test`, without the soak test.
3. **No unbounded caches.** Every cache is a struct with a capacity: icons 512 / 256, closed-tab
   history 20, back/forward history 100 per tab, folder-size cache none. Listings belong to tabs
   and are freed when the tab closes; hidden tabs over a limit (default 32) drop their listing and
   reload when shown. A `static` holding a collection is not allowed (review rule).
4. **Threads are owned.** There are no detached threads except a worker stuck in a kernel call
   on a dead server (§2.2), and those are counted and capped. Every pool and thread is joined
   on shutdown. Timers exist only while something is animating or loading, so the process has
   **0 % CPU when idle**.
5. **GDI resources per DPI.** Fonts, brushes and pens live in one `Theme` per DPI, rebuilt on
   `WM_DPICHANGED`; the old one is dropped. Nothing is created per paint.
6. **Soak test** (`cargo xtask soak`). It starts the release app with a hidden `--soak N`
   switch (compiled only with the `soak` feature). The app then drives itself through the same
   command layer that keys use: open a tab, go to a generated 10,000-file folder, wait for the
   load, sort by each column, switch layouts 1 → 2 → 4 panes, go back, close the tab, open and
   close a rename box, copy and delete a small file. The xtask process measures the app from
   outside, with the same calls as `spikes/ui-bench/bench`: private bytes, handle count, GDI and
   USER objects, and thread count, every 100 iterations. It ignores the first 200 iterations
   (caches filling) and fails if, from there to the end, any of them grows by more than:
   private bytes 2 MB, handles 20, GDI 10, USER 10, threads 0 (plus a linear-fit slope check, so
   slow growth fails too).
   - CI: N = 2,000 (about 3 minutes) on every PR.
   - Locally / before a release: N = 100,000, or `--hours 24`, and once with the Windows menu
     enabled.

## 5. Performance budgets

Budgets for the test PC above (release build, warm cache, local NVMe). The `xtask perf`
command, grown from `spikes/ui-bench/bench`, measures each one from outside the process,
on fixture folders made by `xtask fixtures` (1k, 10k and 100k files with mixed Korean/English
names).

| # | budget | spike evidence | measured by |
|---|---|---|---|
| B1 | cold start, process start → first frame with the last session (1 pane, ≤ 1,000 entries): **≤ 120 ms** | GDI window with 4 x 10,000 rows: 73 ms | `--bench-out` first-frame timestamp vs launch time (as in `bench`) |
| B2 | navigate to a 10,000-entry folder → complete, sorted, painted: **≤ 30 ms** | enumerate + key + sort: 7 ms | app logs `navigate→painted` per navigation; xtask reads it |
| B3 | 100,000-entry folder: first rows painted **≤ 50 ms**, complete and sorted **≤ 200 ms** | 46 + 28 + 7 = 81 ms off the UI thread | same log, `first-batch` and `complete` marks |
| B4 | re-sort 100,000 entries by name **≤ 15 ms**, by size/date/type **≤ 5 ms** | 6.9 ms / 2.8 ms | unit benchmark in `qx-core` (`cargo test --release -- --ignored perf`) |
| B5 | tab switch with the listing in memory: **≤ 16 ms** (one frame) | n/a | `navigate→painted` mark |
| B6 | idle, 4 panes x 10,000 entries: private **≤ 25 MB**, working set **≤ 35 MB**, threads **≤ 6**, handles **≤ 250**, GDI **≤ 100**, USER **≤ 60** | GDI spike: 10.3 / 19.2 MB, 4 threads, 130 handles, 14 GDI, 10 USER | process counters from outside, after 3 s settle |
| B7 | idle CPU: **0 ms** of CPU time over 10 s with 4 panes open and nothing changing | all candidates: 0 | `GetProcessTimes` delta |
| B8 | scrolling 4 panes: frame rate ≥ 99 % of display refresh, **≤ 1 % janky frames**, **≤ 25 %** of one core | 75.0 fps, 0 janky, 16 % | `--scroll` mode, as in `bench` |
| B9 | memory per listing: **≤ 150 bytes per entry** including the sort key, plus the name | design in §2.1 | debug counter of listing bytes, checked in a unit test |
| B10 | soak: flat private bytes / handles / GDI / USER / threads (§4.6) | n/a | `xtask soak` |

CI runners are virtual machines without a GPU and with noisy timing. So in CI the count
budgets (memory, handles, GDI/USER, threads, idle CPU) are enforced as written. Time budgets get
a 3x allowance and are uploaded as an artifact so trends are visible. Locally, `xtask perf`
enforces the budgets exactly.

## 6. MVP scope and implementation PRs

MVP features: window with 1, 2 (side by side or stacked), 3 or 4 panes; tabs per pane;
address bar with back/forward/up; columns name/size/modified/type with sorting; full keyboard
use; file operations between panes (copy, move, delete to Recycle Bin or permanently, rename,
new folder, drag between panes); saved folder sets (named layout + tabs per pane); settings file;
session restore.

PRs, in order. Each one is shippable, keeps CI green and adds its checks:

1. **Skeleton.** Cargo workspace, `qx-win` wrappers with debug live counters, main window, 1–4
   pane layouts with splitters, one folder per pane in the custom GDI list (§1), loading on the I/O
   pool with cancellation, logging, CI (fmt, clippy, test).
2. **Navigation.** Tabs per pane, address bar, back/forward/up, keyboard navigation (arrows,
   Enter, Backspace, Alt+←/→, Tab to switch pane, Ctrl+T/W/Tab, Ctrl+1…4 for layouts,
   type-to-find), change watching, long/UNC paths, network-slow handling.
3. **Columns, big folders, accessibility.** Columns, sorting with sort keys, incremental display,
   icons (shell thread), the minimal UI Automation provider (§1.2), `xtask fixtures` + `xtask perf`
   with the budgets in CI.
4. **File operations.** Copy/move/delete/rename/new folder, conflict dialog, progress and cancel,
   Recycle Bin, drag between panes, optional Windows menu.
5. **Persistence.** Settings file, saved folder sets, session restore, `xtask soak` in CI.

Out of scope for the MVP: drag and drop with other applications (OLE), preview pane, search,
archives, FTP/SFTP/cloud protocols, thumbnail and icon views, virtual shell folders (Control
Panel, Libraries, phones over MTP), dark mode and themes, multi-rename, folder compare, plugins,
running operations elevated, a UI language other than Korean and English.

## 7. Project layout, errors, logging, config, CI

```
Cargo.toml            workspace; shared [workspace.lints]; release profile lto = "thin", codegen-units = 1
crates/
  qx-win/             the only crate with raw handles: RAII wrappers, small safe helpers
  qx-core/            no UI: paths, listing, enumeration, sort keys, watcher, file operations, settings
  quad-explorer/      the binary: window, panes, tabs, list, input, shell thread, wiring
xtask/                fixtures, perf, soak (cargo xtask …)
spikes/               throwaway measurements, not built by CI
```

Raw Win32 calls live in `qx-win` behind safe functions. `qx-core` has `#![deny(unsafe_code)]`;
`quad-explorer` keeps `unsafe` to the window procedure and message plumbing. Dependencies stay
few: `windows` / `windows-sys`, `log`, `serde` + `toml` for settings. No async runtime, no GUI
framework.

**Errors.** `qx-core` returns `Result<T, qx_core::Error>`, a plain enum (`Io { op, path, code }`,
`Cancelled`, `Config(..)`) that implements `Display` in Korean and English. No `anyhow` in
libraries. File and network errors are normal results and show up in the pane, not as dialogs or
panics. Panics mean bugs: a panic hook writes the message and a backtrace to the log and to
`crash-<time>.txt`, and the process exits. There are no `unwrap`s on I/O results (clippy
`unwrap_used` is denied outside tests).

**Logging.** The `log` facade with a ~60-line file logger of our own, writing to
`%LOCALAPPDATA%\quad-explorer\logs\quad-explorer.log`, rotated at 1 MB with 2 files kept. The
default level is `warn`; set `QX_LOG=debug` or `log_level` in settings to change it. Nothing is
logged while idle.

**Config.** `%APPDATA%\quad-explorer\settings.toml` holds settings and saved folder sets
(roaming). `%LOCALAPPDATA%\quad-explorer\` holds session state and logs (machine-local).
Portable mode: if `settings.toml` exists next to the exe, everything lives there. Writes are
atomic (write `settings.toml.tmp`, then `MoveFileExW(.., MOVEFILE_REPLACE_EXISTING)`). An unknown
or broken setting falls back to its default with a warning in the log; the file is never
rewritten while it has errors.

**CI** (GitHub Actions, `windows-latest`), on every PR and push to `main`:

| job | command | time |
|---|---|---|
| format | `cargo fmt --all --check` | < 1 min |
| lint | `cargo clippy --workspace --all-targets -- -D warnings` | ~2 min |
| test | `cargo test --workspace` (includes debug live-counter checks) | ~2 min |
| perf smoke | `cargo xtask perf --ci` (counts strict, times x3) | ~2 min, from PR 3 |
| soak | `cargo xtask soak --iterations 2000` | ~3 min, from PR 5 |

Build output is cached with `Swatinem/rust-cache`. The 24-hour soak and exact time budgets run
locally before a release.
