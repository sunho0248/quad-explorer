# quad-explorer architecture

Status: design for the MVP, step 1 of the project. Numbers come from the spike in
[`spikes/ui-bench`](../spikes/ui-bench) on one test PC: Intel Core i5-12400
(6 cores / 12 threads), 16 GB RAM, NVMe SSD, Windows 11 Home build 26300, 75 Hz
display at 100 % scaling. Release builds, warm file cache, medians of repeated runs, whole-machine
CPU load below 25 % before every timed run. Each table states its own conditions.

## 요약 (owner summary)

- **UI는 Win32(`windows` crate) + 직접 그리는 가상화 리스트(GDI 백버퍼, 스크롤 시 블릿 후 새로 드러난 줄만 그림)로 결정했습니다.**
  이 PC에서 4개 창 x 1만 행 기준으로 첫 화면까지 81 ms(첫 프레임 표시 후 화면 합성까지, 모든 후보를 같은 시점으로 측정, 7회 중앙값, 백그라운드 CPU 부하 25 % 미만에서 측정), 메모리(private) 10 MB, 스레드 4개, 핸들 131개, 유휴 CPU 0, 스크롤 75 fps(끊김 0, CPU 17 %)였습니다.
  egui는 172–388 MB에 277–414 ms, Slint는 198 MB에 417 ms, Direct2D(GPU)는 43 MB에 142 ms, 핸들 759개였습니다. 시간 수치는 PC 부하에 민감합니다(부하 84–100 %인 QA 측정에서는 약 2배). 그래서 벤치마크는 부하가 높으면 측정을 거부합니다. GPU를 쓰는 방식은 그래픽 드라이버가 프로세스에 올라오기 때문에 무겁고, 우리가 통제할 수 없는 핸들과 스레드가 많아집니다.
  시스템 ListView 컨트롤도 GDI만큼 가볍지만 시작이 약 2배 느리고(166 ms) 한 줄 단위로만 스크롤되어 대안으로만 남겨둡니다.
- 대신 화면 낭독기 지원(UI Automation), 선택/키보드 처리를 직접 만들어야 하며, 이 작업은 구현 계획(PR 3)에 넣었습니다.
- **파일 목록 읽기**는 `GetFileInformationByHandleEx`(10만 개 47 ms, `std::fs`는 78 ms)로 하고, 항상 UI 스레드 밖에서 읽습니다. 다른 폴더로 이동하면 바로 취소되며, 큰 폴더는 읽는 도중에도 정렬된 상태로 보여 줍니다.
- **이름 정렬**은 Windows 탐색기와 같은 순서(`file2` < `file10`, 한글 포함)를 미리 만든 정렬 키로 처리합니다. 10만 개 기준 37 ms로, 일반 비교 방식(161 ms)보다 4배 이상 빠르고, 테스트한 두 이름 세트에서는 결과 순서가 100 % 같았습니다.
- **Windows 셸은 세 곳에서만, 필요할 때만** 씁니다. 파일 아이콘(크기 제한이 있는 캐시), 휴지통 삭제, 선택 메뉴인 "Windows 메뉴"입니다. 복사/이동/이름 바꾸기/새 폴더/영구 삭제는 모두 직접 구현합니다.
  삭제와 복사는 링크(심볼릭 링크, 정션 등 이름을 다른 곳으로 돌리는 모든 재분석 지점)를 절대 따라가지 않습니다. 하위 항목은 확인한 부모 핸들 기준으로만 열기 때문에, 작업 중에 폴더가 바뀌어도 선택한 폴더 밖은 건드리지 않습니다.
  다른 드라이브로 이동할 때는 복사한 바로 그 버전만 원본에서 지웁니다. 보장할 수 없는 항목은 원본에 남기고 "일부만 이동됨"으로 알립니다.
  휴지통 삭제 결과는 복원 가능한 항목, 영구 삭제된 항목, 건너뛴 항목을 따로 셉니다.
- **누수 방지:** 모든 핸들과 COM 객체를 해제를 보장하는 래퍼 타입으로만 다루고, 직접 해제 호출은 clippy로 금지합니다. 캐시는 모두 상한이 있습니다. 탭과 폴더를 수천 번 열고 닫으면서 메모리, 핸들, GDI/USER 객체, 스레드 수가 늘지 않는지 확인하는 soak 테스트를 CI(짧게)와 로컬(24시간)에서 돌립니다.
- **성능 목표(§5)는 실제 앱이 지켜야 할 목표치이고, 스파이크 결과가 아닙니다.** 시작 ≤ 120 ms, 1만 개 폴더 표시 ≤ 30 ms, 10만 개 폴더 첫 화면 ≤ 50 ms / 정렬 완료 ≤ 200 ms, 4개 창 유휴 메모리 ≤ 25 MB, 유휴 CPU 0입니다. 시간 목표에는 허용 오차가 있고, 모두 자동으로 측정합니다.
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
highlighted. Startup is measured at the same point for every candidate: the first frame has been
presented (EndDraw / EndPaint / buffer swap returned; for egui and Slint, whose callbacks run before
the swap, that is the start of the second frame), and then `DwmFlush` has returned, meaning the
compositor has run once with that frame. The `bench` harness launches it
7 times for startup, then once for 10 s idle, then once with automatic scrolling (7 px per frame
in all four panes at once, 750 measured frames). It reads the process counters from outside
(`GetProcessMemoryInfo`, `GetProcessHandleCount`, `GetGuiResources`, a toolhelp thread count).

Conditions for the table below:
- One run of the whole harness. Startup is the median (and minimum) of 7 launches; idle is one
  10 s window after 3 s of settling; scrolling is one run of 750 frames. All runs used a warm
  disk cache, because the executables had just been built and launched.
- Before every launch the harness waits until whole-machine CPU load is below 25 % and refuses
  to measure otherwise. The last column shows the highest load it saw. The test PC's own
  resident apps (a network-drive service, a file indexer and the IDE) keep it at about 17–25 %,
  which is 2–3 of the 12 logical cores.
- A QA run made while the PC was at 84–100 % load got about twice the startup times (for example
  169 ms instead of 73 ms for GDI at the earlier measuring point), late scroll frames, and an 85.6 ms enumeration instead of
  46.7 ms. That is why the guard exists. Memory, handle, GDI/USER and idle-CPU counts matched.

| candidate | startup ms, median of 7 (min) | idle CPU (ms per 10 s) | private MB | working set MB | handles | GDI | USER | threads | scroll fps (75 Hz) | p99 frame ms | janky frames /750 | CPU while scrolling (% of 1 core) | background CPU % (max, before launches) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Win32 + Direct2D (hardware) | 142 (131) | 16² | 42.5 | 47.0 | 759 | 9 | 12 | 16 | 74.9 | 16.6 | 1 | 38 | 23 |
| Win32 + Direct2D (software target) | 100 (87) | 47² | 28.1 | 40.4 | 180 | 9 | 11 | 14 | 65.2 | 28.2 | 113 | 68 | 23 |
| Win32 + GDI, full repaint per frame | 90 (79) | 0 | 10.4 | 19.2 | 131 | 14 | 10 | 4 | 72.2 | 26.0 | 29 | 54 | 24 |
| **Win32 + GDI, blit scroll** | **81 (76)** | **0** | **10.4** | **19.2** | **131** | **14** | **10** | **4** | **75.0** | **16.6** | **0** | **17** | **20** |
| Win32 + system virtual ListView (`LVS_OWNERDATA`)¹ | 166 (144) | 0 | 10.4 | 20.2 | 144 | 32 | 22 | 4 | 65.9 | 38.6 | 91 | 38 | 21 |
| egui 0.38 + glow (OpenGL) | 277 (261) | 594² | 172.0 | 103.1 | 319 | 22 | 22 | 16 | 75.0 | 16.3 | 1 | 15 | 24 |
| egui 0.38 + wgpu | 414 (400) | 0 | 387.6 | 138.2 | 407 | 18 | 23 | 19 | 59.9 | 27.6 | 191 | 13 | 25 |
| Slint 1.19 (winit + femtovg/OpenGL) | 417 (401) | 0 | 197.7 | 100.4 | 320 | 16 | 18 | 22 | 61.3 | 18.3 | 0 | 25 | 23 |

"Janky" means a frame interval above 1.5x the median. ¹ The ListView can only scroll in whole
rows, so it scrolled one row (about 20 px) per frame instead of 7 px. ² In two earlier runs at the
same commit, every candidate used 0 ms while idle. In this run, hardware Direct2D, software
Direct2D and egui + glow did use CPU while idle. The cause was not investigated; the real app is
held to 0 by budget B7. Private bytes after the scroll test stayed within 3 MB of the idle value
for every candidate. The `bench` output, including that column, is reproducible with
`spikes/ui-bench`.

Korean names rendered correctly in every toolkit; this was checked on screenshots. egui needs its
`system_fonts` feature for it.

### 1.2 Why this choice

- **Lighter.** The GPU-based stacks (egui, Slint, hardware Direct2D) load the graphics driver
  into the process: 42–388 MB private bytes, 16–22 threads, 319–759 handles before showing a
  single file. GDI uses 10 MB, 4 threads and 131 handles for the same window. For an app that
  stays open for days next to everything else, that difference is the whole point.
- **Faster startup.** 81 ms to the first composed frame, against 142 ms for hardware Direct2D,
  166 ms for the ListView and 277–417 ms for egui and Slint. Graphics device creation is a large
  part of the gap: the same Direct2D code starts 42 ms sooner on the software target than on the
  hardware one, and app code cannot remove that cost. GDI with and without blit scrolling start
  within run-to-run noise of each other (81 vs 90 ms); blitting only matters for scrolling. The
  ranking was the same in all three runs made for this document.
- **Smooth enough, and cheap.** Blit scrolling keeps up with the display (0 janky frames, p99
  16.6 ms at 75 Hz) at 17 % of one core while four lists scroll at once. Full repaints are
  heavier (55 %), so the list must repaint only what changed. That is a rule of the list widget,
  not a limit of GDI.
- **Idle CPU does not decide anything.** GDI, the ListView, egui + wgpu and Slint were at 0 in
  every run, and the others were at 0 in two of three runs (note ²). Budget B7 checks the real app.
- **Fewer things that can leak.** With GDI, the resources are a handful of fonts, brushes, a back-buffer
  bitmap and DCs that we create and wrap (§4). The GPU stacks hold hundreds of handles owned by the
  driver and the toolkit, outside our control and invisible to our soak checks.

Rejected:
- **Direct2D (hardware):** fine visually, but 4x the memory, 6x the handles and 4x the threads of
  GDI for no gain a file list needs. The **software target** removes the driver but stays at
  28 MB / 14 threads, starts later than GDI (100 ms) and scrolls worse.
- **egui:** immediate mode rebuilds the whole UI on every input and keeps its own glyph atlas.
  glow scrolls well, but it costs 172 MB and 277 ms startup, and its text input is egui's own
  widget rather than the system EDIT control (IME, clipboard and undo behave differently).
- **egui + wgpu:** heaviest (388 MB) and missed vsync on this PC (60 fps on a 75 Hz display, 191
  janky frames).
- **Slint:** a nice retained toolkit, but the same GPU cost (198 MB, 417 ms, 22 threads) and it
  dropped to 61 fps here. Its software renderer was not measured because it cannot report frames,
  which this benchmark needs.
- **System ListView:** as light as GDI, and it brings accessibility, keyboard handling and
  rubber-band selection with it. But it started about 2x slower (166 ms; not profiled), scrolls
  only by whole rows (and in this run under load, unevenly: 91 janky frames), has no supported dark mode and limits how rows look. It
  stays the fallback if the custom list turns out too costly to build.

What the choice costs us, and the plan for it:
- **Accessibility:** a custom-drawn list is invisible to screen readers unless we implement UI
  Automation. PR 3 adds a minimal UIA provider: List/ListItem, the Selection and SelectionItem
  patterns, Grid/Table for the columns, and Invoke.
  As built (`qx-win::uia`, data from `quad-explorer`): each pane answers `WM_GETOBJECT` with a
  List (Selection, Grid, Table) whose children are a Header with one HeaderItem per column
  (Invoke sorts; ItemStatus says "Sorted ascending/descending") and one ListItem per row
  (SelectionItem, Invoke = open, ScrollItem) with one Text cell per column (GridItem,
  TableItem). A row's Name carries the column values ("a.txt, Size: 1 KB, Modified: …, Type: …")
  because Narrator reads the focused item's Name, not its cells. Row and cell providers remember
  the item they were created for (pane load generation + file name), and every property read,
  navigation and action goes to that item's current row: after a sort, a streamed batch or a
  watcher update they follow the item, and once it is gone (or the pane loaded another folder)
  they fail with `UIA_E_ELEMENTNOTAVAILABLE`. The posted open request carries the same identity,
  which the UI thread checks again before it activates anything; a pane holds one pending open,
  and a second Invoke before it is dispatched fails with `UIA_E_INVALIDOPERATION`. The providers are non-agile
  COM objects on the UI thread (which is STA): UIA marshals every call there, so they read the
  pane state without locks. The provider exists only after a client asks for it, and events
  (selection, focus, structure changed) are raised only when a client listens, so there is no
  idle cost; `release_window` / `disconnect_all` drop it with the pane and on exit.
- **Our own input handling:** selection model, keyboard navigation, rubber-band selection, type-to-find
  and tooltips. The keyboard and selection logic sits in `qx-core` as plain Rust with unit tests;
  the widget only maps input to it.
- **Text:** GDI ClearType text, with fonts created per monitor DPI (per-monitor-v2 aware). Color
  emoji in file names render monochrome. If that ever matters, DirectWrite can draw into the same
  GDI back buffer (`IDWriteBitmapRenderTarget`) without a GPU device, behind the same five drawing
  calls (fill, line, text, icon, blit) that the list uses.

### 1.3 Rules for window messages

The spike's `WM_NOTIFY` handler shows the pattern every handler in the real app follows:
- Read only `NMHDR` from `lParam` first, after checking `lParam` is not null.
- Check that `hwndFrom` is one of our own child windows. Match the window handle; the control
  id alone is not enough.
- Check that `code` is a known notification, and only then cast to the structure that belongs to
  that code (for example `NMLVDISPINFOW` for `LVN_GETDISPINFOW`).
- Validate everything taken from the message before use: output pointers non-null, buffer
  capacity > 0 (and always leave room for the terminator), row and column indices within the
  current model. An out-of-range index means "draw nothing", never a panic or an out-of-bounds
  write.
- Never hold a `RefCell` borrow of app state across a call that can send or pump messages
  (`SendMessageW`, `RedrawWindow`, `UpdateWindow`, `DestroyWindow`, `SetMenu`, `SetWindowTextW`,
  `BeginPaint`, `MessageBoxW`, `ImageList_Draw` on the shell's image list, other shell and COM
  calls): take what is needed, drop the borrow, then call (or `PostMessageW` it). If a message
  still arrives while app state is borrowed: user input and commands (keys, mouse, menu and
  context-menu commands, UIA invokes) are dropped, never replayed, since stale input can run out
  of order or change meaning; close, file-op and config wake-ups, repaints, size, DPI, focus,
  activation and capture changes, and the app's own `WM_APP_*` notifications are noted, and one
  `WM_APP_DRAIN` (never more than one, posted or running) re-reads the current state for them once
  the outermost borrow ends, a close last, through the normal close path. Dropping input never
  leaves half-done state behind: a dropped button-up or capture change cancels any splitter,
  column-divider or file drag (no resize, no drop) the moment the outermost borrow ends, before
  any later mouse handler runs, and releases capture only while the window that took it for the
  gesture still holds it, never another window's; a dropped scroll
  puts the scrollbar back on the view; a dropped UIA invoke frees its one-at-a-time reservation.
  If the main window is
  already gone, teardown completes as soon as the borrow ends, exactly once. Everything else gets
  native handling. Such messages are counted, and UI tests fail on a non-zero count.

## 2. File system core

**Decision: enumerate with `GetFileInformationByHandleEx(FileFullDirectoryInfo)` and a 64 KiB
buffer, on worker threads, cancellable, shown incrementally. Sort by name with precomputed
`LCMapStringEx` sort keys.** Measured with `spikes/ui-bench/fsbench` on a local NVMe folder that
the run had just created (warm cache), names mixed Korean/English. Each step is the median of 5
runs, and every run waited for background CPU load below 25 % (the highest seen was 25 %):

| step | 10,000 entries (ms) | 100,000 entries (ms) |
|---|---|---|
| `std::fs::read_dir` + `metadata()` | 7.9 | 78.4 |
| `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` | 4.6 | 52.6 |
| **`GetFileInformationByHandleEx(FileFullDirectoryInfo)`, 64 KiB** | **5.0** | **46.7** |
| sort with `StrCmpLogicalW` as comparator | 12.5 | 161.1 |
| **build sort keys `LCMapStringEx(LCMAP_SORTKEY \| NORM_IGNORECASE \| SORT_DIGITSASNUMBERS)`** | **3.2** | **28.7** |
| **sort indices by key (`memcmp`)** | **0.7** | **8.1** |
| sort indices by size | 0.2 | 3.2 |

At 10,000 entries the two Win32 calls are within noise of each other (an earlier run gave
4.0 / 3.6 ms). The handle-based call is ahead at 100,000 in every run.

- `std::fs` was 1.7x slower here, and it also gives each name to us as an `OsString` (WTF-8),
  which would have to be converted back to UTF-16 for display. The handle-based call returns name,
  size, times and attributes for many entries per call into one buffer, with no per-entry
  allocation. `FindFirstFileExW` with large fetch is close behind and stays an acceptable fallback.
- On the two generated sets tested here (10,000 and 100,000 names of the forms
  `보고서 N 최종.xlsx` and `photo_N.jpg`), key-based sorting gave exactly the `StrCmpLogicalW`
  order (every position matched), at 37 ms total instead of 161 ms for 100,000 names. That proves
  the speed, not general equivalence. Punctuation, mixed scripts, leading zeros and very long digit
  runs were not tested. PR 3 added `sort_key_order_matches_strcmplogicalw_except_documented_cases`
  (qx-core), which compares the two orders pair by pair on a corpus with punctuation, leading
  zeros, 20-digit runs, version numbers, case, accents, Hangul syllables and jamo, CJK, Greek and
  emoji: no differences were found, so the documented list is empty.
  A re-sort after the keys exist takes 8 ms. Keys are built on the worker during enumeration,
  so the UI thread only sorts indices.
- A complete 100,000-entry folder is therefore enumerated, keyed and sorted in about 84 ms
  off the UI thread, and a 10,000-entry folder in about 9 ms.
- Not measured here: cold cache (needs a reboot or admin rights to flush) and SMB shares (no NAS
  on the test PC). `xtask perf --fixtures <dir>` runs against fixture sets made elsewhere with
  `xtask fixtures <dir>` (another volume, a share), so both can be measured on real setups later.

### 2.1 Data model

- A folder listing is one `Listing`: a `Vec<Entry>` plus one `Vec<u16>` arena for all names.
  `Entry` is `{ name: (u32 offset, u16 len), attrs: u32, size: u64, mtime: i64, key: (u32, u16) }`,
  40 bytes plus the name and its sort key; 100,000 entries come to roughly 15 MB.
  No per-entry heap allocation.
- Names stay **UTF-16 from the OS to the screen**. Windows returns UTF-16, GDI and DirectWrite take
  UTF-16; converting to `String` and back would cost time and break unpaired surrogates, which
  NTFS allows. Conversion to UTF-8 happens only for logs (lossy, with `U+FFFD`) and for the
  settings and session files (lossless, see §7 "Config").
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
- Big folders: the sort keys are built on the worker; each batch's indices are sorted and merged
  into the view (O(n)) on the UI thread, so the list is always sorted and the selection does not
  jump. Sorting one 64 KiB batch (about 1,000 entries) costs well under a millisecond, so it was
  not worth a second copy of the batch to do it on the worker.
- A call that blocks inside the kernel (an offline SMB server can block `CreateFileW` for
  20+ s) cannot see the cancel flag. The worker registers its thread handle before every
  blocking call, and cancel calls `CancelSynchronousIo` on it, retrying with backoff until the
  job leaves its blocking call so a cancel that lands right before a kernel call is never lost.
  At most one outstanding worker is admitted per network server (UNC server name or
  `DRIVE_REMOTE` mapped drive), capped at 4 distinct servers total; additional requests to a
  server whose worker is already active or stalled are queued per pane on that server's worker
  (replacing only the same pane's superseded pending request, while serving distinct panes in
  order), so one unresponsive server can occupy at most 1 of the 4 network slots while healthy
  servers proceed. When all 4 slots are occupied by distinct slow servers,
  new requests to a 5th server fail fast with "server not responding". If a call still does not
  return within 2 s the pane shows "connecting to \\server…" with a cancel button, and on
  shutdown workers still stuck past a bounded grace period are detached rather than hanging exit.

### 2.3 Sorting

- Name order matches what Windows users expect (`file2` before `file10`, case-insensitive,
  locale-aware for Korean). Sort keys are built once per entry on the worker with
  `LCMapStringEx(LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS)` and sorting compares
  keys with `memcmp`. Folders first, then the key, then the raw name as a tie-break, so the
  order is total and stable.
- Size, date and type sort on plain integers / the extension key. All sorts are on `u32`
  index vectors with `sort_unstable_by`, which is allocation-free.
- As built: the view keeps the name order (`name_order`) and derives the other orders from it
  with one packed `u128` key per entry (folder flag, column value, name position), so they are
  name-ordered within equal values without comparing names again. Folders stay first in both
  directions; descending inverts only the column value. The Type column shows the shell's type
  name ("Microsoft Excel Worksheet") but sorts by the whole extension (ASCII case folded; the
  packed key holds 4 units and ties are broken on the rest, so `json` < `jsonl`): the type name
  comes from the shell thread later, and sorting must not wait for it or change when it arrives.
- Input: click a column header (again to reverse), Ctrl+F3 name, Ctrl+F4 type, Ctrl+F5
  modified, Ctrl+F6 size (the Sort menu has the same), or Invoke on a UIA header item.
  The selected item stays selected across a re-sort.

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
- Guaranteed cleanup. The kernel owns the `OVERLAPPED` and the buffer until the completion
  packet for that I/O has been **dequeued from the port**. Waiting with `GetOverlappedResult` is
  not enough, because the packet stays queued and would later point at freed memory. So:
  - Each watch is a `WatchSlot` (directory handle, `OVERLAPPED`, 64 KiB buffer, state) in a
    `Box`, owned only by the watcher thread, so its address never moves. The completion key is
    the slot id.
  - What a pane holds is a `Watch` handle: just the id plus a sender. Dropping it sends
    `Close(id)` to the watcher thread. Nothing is freed on the UI thread.
  - On `Close(id)` the watcher marks the slot `Closing` (a completion for a closing slot is
    never re-armed with another `ReadDirectoryChangesW`) and calls `CancelIoEx(handle, &ov)`.
    If no read is pending (the slot is between a completion and its re-arm), the slot is freed
    at once.
  - Otherwise the slot stays pinned until `GetQueuedCompletionStatusEx` returns the packet for
    that `OVERLAPPED`, whether it carries `ERROR_OPERATION_ABORTED` or real data. Only then does
    the watcher close the directory handle and drop the slot (buffer included).
  - Shutdown: `Close` for every slot, then keep dequeuing until no slot is left, then close the
    port and join the thread.
  - A debug live counter counts slots and pending reads.
- Acceptance test (PR 2): a helper thread keeps creating, renaming and deleting files in a
  folder. Meanwhile the test opens and closes 1,000 tabs on that folder and navigates panes in
  and out of it, including closes that land while a notification is in flight. It passes when
  nothing crashes under the debug heap (Application Verifier heap checks locally), the slot and
  pending-read counters return to 0, and the process handle count is back to its starting value.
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
a channel. The thread exits after 2 s idle, which unloads what the shell pulled into the process.
(The first design said 60 s. Measured in PR 3, a live shell thread would be the 7th thread of
the idle 4-pane app and break B6's limit of 6, while restarting it costs about 1 ms; so it
exits as soon as the visible rows have their icons.) Shutdown waits at most 250 ms for it, then
detaches it like a stuck I/O worker.

1. **File icons.** `SHGetFileInfoW(path, attrs, SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES)`
   gives an index into the system image list from the extension alone, without opening the
   file. Cache: extension → index, LRU capped at 512. Drawing uses the system image list
   (owned by the shell, never destroyed by us). Per-file icons are loaded only for visible rows
   in folders on a local volume, only for plain files (no folder, reparse point, offline or recall-on-access
   placeholder) of types whose icon is read from the file itself (`.exe`, `.ico`), into an
   `HICON` LRU capped at 256; eviction drops an `Icon` wrapper that calls `DestroyIcon`.
   Shortcuts (`.lnk`, `.url`) and every other type use the type icon with
   `SHGFI_USEFILEATTRIBUTES` (no file access): their icon handler would follow the icon location
   the shortcut names, which can be a remote share. "Local volume" is decided by the I/O worker
   on the opened folder handle (`GetFinalPathNameByHandleW`, so links and junctions are resolved:
   a `\\?\UNC\` target or a remote drive is not local; a drive of unknown type or without a
   root is unknown). A verified local final path is stored on the listing, and per-file lookups
   are built from it, never from the address-bar path, so a link retargeted after the folder
   was opened cannot redirect them. The shell gets the plain `X:\...` form only when dropping
   `\\?\` keeps the meaning of the whole lookup path (no trailing dot or space, `.`/`..` or DOS
   device component; `reports.` must not become `reports`). Otherwise, or without a verified
   local path, the type icon is used.
   A per-file request the bounded queue drops is forgotten, so revisiting its row asks again. The same `SHGetFileInfoW` call returns the type name for the Type column.
   Paint never waits: a missing icon is queued (at most 256 pending per-file jobs), the row is
   drawn with the folder/generic icon, and the shell thread posts `WM_APP` when results are in.
   A test runs 20 cache fill/evict/thread-exit cycles and checks HICON, GDI and USER counts
   return exactly to baseline.
2. **Recycle Bin delete.** Rule: **the shell never deletes anything permanently during a
   Recycle Bin operation.** A permanent delete happens only through our own verified delete,
   after the user chose it in our dialog.
   - Before calling the shell we check each item. Network shares, drives whose Recycle Bin is
     turned off (`SHQueryRecycleBinW` fails for the root, or `NukeOnDelete` is set), and files
     larger than the volume's Recycle Bin can hold (its `MaxCapacity`, or Windows' default
     quota) cannot recycle. Neither can a folder with named data streams, or one whose streams
     cannot be listed: the protection below does not cover a folder the shell deletes as one
     item (a childless one), so its stream data needs the user's consent. Those items are taken out of the request and listed in our dialog:
     "These 3 items cannot go to the Recycle Bin. Delete them permanently / Skip them". Skip is
     the default. An approved item is deleted by our own permanent delete, bound to the file ID
     shown in the dialog: if it was replaced while the dialog was open, the replacement is
     skipped. Right before the shell call a folder's streams are checked again through its held
     handle; a folder that gained a stream while the dialog or the queue waited, or whose
     streams cannot be read, goes to the same dialog instead of the shell. That dialog is a wait
     too, so every folder still pinned is checked again after it; the shell gets the items only
     after a check that opened no dialog.
   - The rest goes to `IFileOperation::DeleteItems` on the shell thread with
     `FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI`. There is no
     `FOF_WANTNUKEWARNING`: the shell never offers a permanent delete. `FOF_NOERRORUI` keeps
     its errors in our report instead of shell dialogs.
   - The shell can still decide on its own, at delete time, to delete an item permanently
     instead of recycling it (the bin was turned off after our check, a folder is larger than
     the bin, or its size rule differs from ours). `PreDeleteItem`'s flags do not tell (measured:
     the same `0x282` for a recycled and a nuked file), so:
     - **Files** get a second name first: a hard link `~qx-keep-<pid>-<n>.tmp` in the same
       folder, created through the verified handle (`FileLinkInformation`). Recycling moves the
       selected name into the bin; a permanent delete removes only that name, and the data stays
       under the keep link. After the shell call the keep link is removed only if the selected
       name still holds the file (same file ID) or the file was really recycled (its pinned
       handle now lives at the Recycle Bin path the shell reported). A link count is never used:
       a file can have other hard links. Otherwise the keep link is renamed back to the
       selected name and the item is reported as skipped (not recyclable) instead of deleted.
       A keep link that cannot be removed or renamed back stays where it is and is listed with
       its path in the banner, in one of three lists: a spare second name of a file confirmed
       elsewhere (same file ID; the user may delete it), a name the file could not be put back
       from (it may be the only copy: "this is your file, keep it"), or a name whose content
       cannot be verified (no advice). When the shell deleted the selected name and the file is
       not confirmed anywhere, the item's outcome is reported as unknown, once, never as
       deleted. A file that cannot get a keep link (a file system
       without hard links) is not handed to the shell and is reported as skipped.
     - **Folders:** the shell walks a folder's children only when it deletes the folder
       permanently (recycling moves it as one item). `PreDeleteItem` refuses any child of a
       selected folder, which stops the operation before anything in it is deleted. The folder
       is reported as skipped; items after it in the same shell call are reported as not
       touched. A stop caused by such a refusal is not reported as a user cancel.
     - **Residual:** an empty folder without named streams (no children to walk) and a folder
       link (junction or directory symlink, which is deleted as one item) are still deleted
       permanently if the shell decides so at delete time, after our check said the volume can
       recycle. Neither carries file data. Such a result is reported as "deleted permanently",
       never as recycled.
   - Each item is bound to the object the user selected: its file ID is checked, and a handle to
     it (read + delete sharing, no write sharing) stays open from that check through the shell's
     delete, so the object can be moved or deleted but not rewritten. `PreDeleteItem` checks
     through that handle that the object is still at the path, and `PostDeleteItem` checks that
     the object the shell acted on was ours: a recycled item must now be at the new Recycle Bin
     path, a deleted one must be gone. Otherwise the item is reported as replaced, with what
     happened: where the shell put the replacement (restorable from the bin) and where the
     selected item is now. When that cannot be read, the outcome is reported as unknown; it is
     never claimed that the selected item was recycled or deleted.
   - **Threat model.** In scope: changes while the user waits (confirmation dialogs, the
     operation queue), the shell turning a recycle into a permanent delete because conditions
     changed, and our own bookkeeping. Out of scope: another process of the same user renaming
     and replacing an item in the microseconds between `PreDeleteItem` and the shell's own
     path-based delete; Explorer has the same window, and that process could delete the file
     directly anyway. Such a replacement is detected and reported when the pinned handle shows
     it, as above, but nothing more is built to prevent it.
   - Results are reported as they really happened. An `IFileOperationProgressSink` classifies
     every `PostDeleteItem(flags, item, hrDelete, psiNewlyCreated)` call:
     - success with `psiNewlyCreated` **not NULL**: **recycled**, which is restorable;
     - success with `psiNewlyCreated` **NULL**: the shell deleted the name; a file is restored
       from its keep link and reported as skipped, anything else is **deleted permanently**;
     - failure: **failed**, with its HRESULT.

     A callback that names no item we submitted, or whose path cannot be read, counts for
     nothing. An item `PreDeleteItem` cleared that ends without a confirmed outcome is reported
     as **unknown**; items that never reached `PreDeleteItem` were **not reached**. Items taken
     out by our pre-check and skipped by the user are **skipped**. `GetAnyOperationsAborted`
     tells us the user cancelled. If a later shell call cannot be set up, the error is reported
     together with everything the earlier calls recorded.
   - The report shows each group separately, and only the recycled count is called restorable.
     For example: "Cancelled. Recycle Bin: 30 (can be restored). Deleted permanently: 2.
     Skipped: 3. Failed: 1. Not touched: 4." Nothing is reported as recycled that was not, and
     nothing as deleted that was not.
   - Acceptance tests (PR 4):
     - A unit test feeds the sink every combination of `PostDeleteItem` results, plus missing
       calls and an abort, and checks each count.
     - An integration test deletes one batch that mixes: files that are recycled; one file
       deleted permanently by choice in our pre-check dialog (from a volume with the Recycle Bin
       turned off); one file skipped in that dialog; and a sparse file larger than the bin, which
       goes to our dialog too and never to the shell. Expected: the restorable count equals the
       number of items whose `psiNewlyCreated` was not NULL, and equals the increase in
       `SHQueryRecycleBinW`'s item count; no shell nuke dialog appears.
     - The shell's own permanent delete at delete time is simulated by letting an oversized
       file and an oversized folder past the pre-check: both are left intact and reported as
       skipped, and no keep link is left behind.
   - Shift+Delete is the explicit permanent delete. It is native and uses no shell (below).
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

**Native (no shell):** copy is our own read/write loop on handles opened relative to verified
parents (see below), with a progress callback, a cancel flag, and unbuffered I/O above 256 MB.
It is the same engine that cross-volume move uses, and it writes destinations only through the
rules in "Writing the destination" below. Rename uses `MoveFileExW`; new folder
`CreateDirectoryW`; permanent delete (below). Name conflicts, retry, skip and cancel are our own dialogs. Operations
run on a dedicated file-operation thread, one queue, with a progress strip in the window.
The file IDs of the selection are captured on an I/O worker when the user issues the command.
Commands enter the queue strictly in the order they were issued: one whose capture is still
running holds back every later one, even if their captures finished first. The I/O pool answers
every capture with its request ID, also when it is cancelled or dropped (window closing, pane
closed, network queue full); a cancelled capture verifies nothing, so its items are skipped and
reported. At most 32 captures can be in flight; past that the command is refused with a banner
instead of queueing behind a slow share.

**Links and reparse points.** Recursive delete and copy **never leave the selected tree**:
- Classification uses only the reparse tag read from an open handle (`FileAttributeTagInfo`).
  **Any tag with the name-surrogate bit set** (`IsReparseTagNameSurrogate`, bit 29) points
  somewhere else by name. That covers symlinks and junctions, but also every other tag of that
  kind, including ones we do not know. Such an item is **never traversed or opened through**. The
  operation acts on the link itself or skips it and lists it as skipped. Tags without that bit
  (cloud placeholders, dedup, WOF-compressed files and the like) describe how data is stored, not
  where a name points, so they are ordinary files and folders to us.
- **Relative opens through verified parents.** The root of the operation is opened once, with
  `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS`, and checked. Every child is then
  opened **relative to its parent's handle**: `NtCreateFile` with `OBJECT_ATTRIBUTES.RootDirectory`
  set to the parent handle and only the child's name, with `FILE_OPEN_REPARSE_POINT`, so the open
  itself never follows a link. Each directory is checked (attributes, tag, file ID) through its own
  new handle before anything inside it is opened. A path string is never resolved again below the
  root, so renaming or replacing an ancestor after it was checked cannot redirect the operation.
- **Ancestors are held.** Each directory on the current descent path stays open, without
  `FILE_SHARE_DELETE`, until its subtree is finished. While we work in it, nobody else can rename,
  delete or replace it. At most one handle is held per level of depth, and all are released in
  `Drop` when unwinding.
- If an entry that was listed as a plain folder turns out to be a name surrogate when opened, or
  its file ID differs from the listing, the subtree changed while we worked. That item is skipped
  and reported; nothing below it is touched.
- **Delete** removes the link itself. Each item is deleted through the handle that was opened and
  checked: `SetFileInformationByHandle(FileDispositionInfoEx, DELETE | POSIX_SEMANTICS)` on a handle
  opened with `DELETE` access and `FILE_OPEN_REPARSE_POINT`. What was checked is what gets deleted.
  Read-only items are cleared only after the user agrees.
- **Copy** reproduces the link, not its target, for the two link kinds whose data we understand.
  The target is read from the link's own handle (`FSCTL_GET_REPARSE_POINT`). Symlinks are
  recreated with `CreateSymbolicLinkW` and junctions with `FSCTL_SET_REPARSE_POINT`, with that
  same target. Any
  other name-surrogate item, or a symlink we are not allowed to create (no symlink privilege and no
  developer mode), is skipped and listed.
- Acceptance tests (PR 4) run on a temp folder that contains a junction (`mklink /J`, no admin
  needed) to a mock folder **outside** it:
  - Permanent delete of the folder leaves the outside folder and its files byte-identical.
  - Copy of the folder creates a junction, not a second copy of the files.
  - **Unknown name-surrogate tag:** a folder carrying a reparse point with a tag the app does not
    know but that has the name-surrogate bit (set with `FSCTL_SET_REPARSE_POINT`, which needs admin:
    CI runners are elevated, and locally the test is skipped when not elevated). Delete and copy do
    not traverse it; it is removed as a link or reported as skipped. A unit test also checks the
    classifier for every known tag and for the bit alone.
  - **Parent swapped after verification:** a test hook pauses the delete right after a subfolder
    was opened and checked. The test then tries to rename that subfolder away and put a junction to
    the outside folder in its place. The rename fails with a sharing violation because the folder
    is held. Even if the test hook forces the swap through first, the relative opens never reach the
    junction's target. Expected: the outside folder is byte-identical, and the swapped item is
    reported as skipped.

**Writing the destination.** These rules apply to both copy and move:
- **Never write into an existing file.** A file can have other hard-linked names, possibly outside
  the selected tree, and reparse checks do not reveal them. Writing into it would change every
  name. So each file is written into a **new temporary file**. It is created exclusively
  (`FILE_CREATE`, so it fails if the name exists) relative to the verified destination parent
  handle, named `.quad-explorer-<operation id>-<n>.tmp`. All data and streams are copied into it
  and verified. Then **only the chosen name** is replaced: `SetFileInformationByHandle` with
  `FileRenameInfoEx` and `FILE_RENAME_FLAG_REPLACE_IF_EXISTS`, on the temp file's handle, with
  `RootDirectory` set to the destination parent handle. That changes the directory entry; the old
  file's other hard links keep the old data.
- If a safe replace is not possible, the item is skipped and reported, and the temp file is
  deleted through its handle. Examples: the target name is a folder, it is open without delete
  sharing, it is read-only and the user declined, or the file system does not support
  replace-on-rename.
- On cancel or failure, the temp file is deleted through its handle. Temp files left behind by a
  crash are listed in the next session's log and offered for removal. They are never deleted
  automatically.
- **Encrypted (EFS) files.** Reading an EFS file through a normal handle returns plaintext, so
  plain copying would leave an unencrypted copy. In the MVP, the source's attributes are checked
  through its handle **before any destination file is created**. Every item with
  `FILE_ATTRIBUTE_ENCRYPTED` is **skipped and reported**; in a move its source is kept, and no temp
  file is created for it. Copying encrypted files comes after the MVP. It needs either the raw EFS
  backup APIs, or a destination created encrypted with the attribute confirmed before the first
  byte is written.
- Acceptance tests (PR 4):
  - **Hard link:** the destination file has a second hard link outside the copy tree
    (`CreateHardLinkW`). After overwriting the destination with a copy, the destination has the new
    content and the outside link still has the old content, byte for byte.
  - **EFS:** an encrypted source file containing a known marker string is copied and moved.
    Expected: no file and no temp file for it is ever created in the destination, no destination
    file contains the marker, the source is still there, and the item is reported as skipped. EFS cannot be turned on in Windows Home, so the test runs in CI
    (Windows Server runners) and is skipped locally where EFS is unavailable.

**Move.** Same volume, decided by volume serial and file ID of both parents: `MoveFileExW`, a
rename, which is atomic and instant. Across volumes, `MoveFileWithProgressW` cannot move folders,
so a move is **copy, verify, then remove the source**. The rule is that **the version deleted is the
version that was copied**:
1. Each source file is opened, relative to its verified parent as above, with
   `GENERIC_READ | DELETE` and share mode `FILE_SHARE_READ` only. Share modes apply **per stream**,
   so this protects only the main data stream.
   - The file's stream list is read through that handle (`FileStreamInfo`).
   - **Every named stream** (for example `Zone.Identifier`) is opened relative to the held file
     handle, also with `FILE_SHARE_READ` only.
   - All these handles are held until the source is deleted. From then on, no one can write to any
     existing stream, rename the file or delete it.
   - If any of these opens fails, for example because another program has the file or one of its
     streams open for writing, the file is not moved: it stays at the source and is reported.
2. The data of every stream is copied **through those same handles** with the read/write loop,
   into the destination temp file (see "Writing the destination"). Attributes and timestamps are
   copied too. At this point we record the size, the stream list, and `ChangeTime` from
   `FILE_BASIC_INFO`. NTFS updates `ChangeTime` on any write or metadata change to any stream of
   the file.
3. The destination is verified (size of every stream, then a re-read through the destination
   handle) and moved into place.
4. The source is deleted only if the **complete stream set that was copied** still matches at the
   deletion. Only delete-pending blocks the creation of a new named stream on NTFS, so the order is:
   the normal stream/`ChangeTime` check, then mark the held source handle delete-pending, then
   enumerate its streams through that handle and delete only on an exact match with the verified
   destination; on a mismatch the mark is cleared (its error checked), the source is kept, and the
   item is reported as a **partial move** ("source kept, copy kept"). The accepted residual window
   is a stream added between the check and the mark combined with the process being killed before
   the mark is cleared. If the stream list cannot be read or any check fails, the source is kept
   the same way. On volumes without named streams (FAT/exFAT), the main stream's size and
   last-write time are what is compared.
5. Source folders are removed bottom-up only once they are empty, through their held handles.
   There is no recursive force delete. A file that appeared in a source folder during the move
   keeps that folder, and both are reported.

Anything that cannot be guaranteed this way stays at the source, and the result is reported as a
**partial move**: what moved, what stayed and why. On cancel, nothing more is deleted. The user
sees exactly what happened, for example "Cancelled: 120 of 300 items moved to D:\Work, 180 still
at the source", with a choice to remove destination copies of items that were not moved. That
removes only items this operation recorded as created, never anything that was already in the
destination, and only while each one is unchanged (same file ID, same content hash of every stream,
no added stream); a copy whose state cannot be verified is left in place. Each copy is checked,
marked delete-pending, and checked again through the held handle; if the second check fails and
the mark cannot be cleared (after one retry), the copy may still go when the handle closes, so
it is reported with its path as uncertain, never as kept.

Acceptance tests (PR 4):
- Cancel in the middle of a cross-volume move of a tree. Every source file that was not moved is
  byte-identical, every moved file exists only at the destination, and the report matches both.
- **Modify after verify:** a test hook pauses right after a source file was copied and verified.
  The test then tries to append to that file. The write fails with a sharing violation, and the
  deleted source equals the destination copy.
- A source file held open for writing by another process before the move starts stays at the
  source with its newest content, and is reported as not moved.
- A unit test of the step 4 decision with injected metadata (changed size, changed `ChangeTime`, a
  changed stream list, FAT without streams) always keeps the source.
- **Alternate data stream:** the main data stays unchanged, but another handle has a named stream
  of the source open for writing. The source is kept, with both streams intact, and reported as
  not moved.
- **Stream added during or after copying:** a test hook creates a new named stream on the source
  while it is being copied, and in a second run after verification. In both runs the source is
  kept with every stream, including the new one, and the item is reported as a partial move.
- PR 4 note: before requesting deletion, compare the final source stream names and sizes with the
  **manifest of streams actually written to the destination**, not with the list read at the
  start. That way a stream added during copying is caught.
- Interruption: the process is killed at each step of a move (during copy, after verify, around
  the deletion request). Afterwards, for every source item, the source is intact OR the destination
  has a verified complete copy.

CI has one volume, so the tests force the cross-volume code path with a test switch. They also run
by hand against a real second drive before each release.

**Scope of this design (owner decision).** The rules above fix the safety principles for file
operations: never leave the selected tree, never delete a version that was not copied, never write
through an existing file, never produce plaintext from encrypted data, and report exactly what
happened. Further file-operation edge cases found from now on are handled in PR 4's own review and
acceptance tests, not by changing this design PR.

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
   | `Watch` / `WatchSlot` | `Close(id)` to the watcher; it cancels and frees the slot only after dequeuing the final completion packet | see §2.4 |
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

These are **targets for the real app**, not spike results. The spike numbers next to them only
show that each target is reachable on this hardware; the real app does more work per frame and
per folder than the spike.

How a target is checked:
- Reference machine: the test PC above, release build, local NVMe fixture folders made by
  `xtask fixtures` (1k, 10k and 100k files, mixed Korean/English names), warm cache (one
  untimed warm-up run first).
- Times: the median of at least 7 runs must be at or below the target, and every run must start
  with whole-machine CPU load below 25 % (the same guard as `spikes/ui-bench`; `xtask perf`
  refuses otherwise and prints the load). The tolerance is in the target itself: each one is
  roughly 1.5–3x the spike's reference number, so normal variance passes and a real regression
  fails. The report always prints median, minimum, run count and background load.
- Counts (memory, handles, GDI/USER objects, threads, idle CPU): checked exactly, with no
  tolerance, because they do not depend on machine load.
- CI runners are slower virtual machines without a GPU, with noisy timing. In CI the counts are
  enforced as written; times get 3x the target and are uploaded as an artifact so trends stay
  visible. The exact time targets are enforced locally with `xtask perf` before each release.

| # | target for the real app | reference (spike, this PC) | measured by |
|---|---|---|---|
| B1 | start, process start → first composed frame with the last session (1 pane, ≤ 1,000 entries): **≤ 120 ms** | 81 ms for a 4 x 10,000-row GDI window | first-frame timestamp vs launch time, same point as §1.1 |
| B2 | navigate to a 10,000-entry folder → complete, sorted, painted: **≤ 30 ms** | enumerate + key + sort: 9 ms | the app's `navigate→painted` mark per navigation, read by xtask |
| B3 | 100,000-entry folder: first rows painted **≤ 50 ms**, complete and sorted **≤ 200 ms** | 47 + 29 + 8 = 84 ms off the UI thread | `first-batch` and `complete` marks |
| B4 | re-sort 100,000 entries by name **≤ 15 ms**, by size/date/type **≤ 5 ms** | 8.1 ms / 3.2 ms | ignored-by-default perf test in `qx-core` (`cargo test --release -- --ignored perf`) |
| B5 | tab switch with the listing in memory: **≤ 16 ms** (one frame at 60 Hz) | not measured | `navigate→painted` mark |
| B6 | idle, 4 panes x 10,000 entries: private **≤ 25 MB**, working set **≤ 35 MB**, threads **≤ 6**, handles **≤ 300** (250 until PR 3, see note), GDI **≤ 100**, USER **≤ 60** | 10.4 / 19.2 MB, 4 threads, 131 handles, 14 GDI, 10 USER | process counters read from outside after 3 s settle |
| B7 | idle CPU: **0 ms** of CPU time over 10 s with 4 panes open and nothing changing | GDI: 0 in every run | `GetProcessTimes` delta |
| B8 | scrolling 4 panes: ≥ 99 % of display refresh, **≤ 1 % janky frames** (≤ 7 of 750), **≤ 25 %** of one core | 75.0 fps, 0 janky, 17 % at 20 % background load; a QA run at 84–100 % load got 71.7 fps and 33 late frames | `--scroll` mode, as in `bench`, under the load guard |
| B9 | memory per listing: **≤ 150 bytes per entry** including the sort key, plus the name | design estimate in §2.1 | debug counter of listing bytes, checked in a unit test |
| B10 | soak: flat private bytes, handles, GDI, USER and threads (§4.6) | not measured | `xtask soak` |
| B11 | key input while a 100,000-entry folder streams: **≤ 16 ms** median (one 60 Hz frame) from posting a Down key to pane 1 until its key handler runs; the slowest key is reported | median 0.65 ms (n = 32), slowest 19.7 ms on the test PC (the slowest lands on the completion step plus its full repaint) | `QX_PERF_KEYS=1`: a thread in the app keeps exactly one key in flight (the next is posted only after the previous one is handled) between first rows and complete; the key pending at completion is counted; a key not handled within 1 s fails the run; 3 launches, each must handle at least one key |

Note on B6 counts and OS IME/Text Services injection (measured on PR 1 release build, 4 panes x 10,000 synthetic files, 3 s settle + 10 s idle):
- **App-owned share (idle):** 3 threads (1 UI + 2 fixed `IoPool` workers), 2 kernel handles (worker thread handles for `CancelSynchronousIo`), 19 GDI objects (11 in `Theme` + 8 across four pane `BackBuffer`s when painted; 11 before paint), and 8 USER objects (1 main window + 4 pane child windows + 3 menu handles).
- **Without foreground OS IME injection (minimized, 19 loaded DLLs):** 0.00 ms idle CPU, 5.67 MB private, 11.34 MB working set, 95 handles, 14 GDI, 12 USER, 6 threads (3 app + 3 OS threadpool) — all within B6/B7.
- **With Windows 11 Korean IME / Language Bar active in the foreground (visible, 56 loaded DLLs):** activating the top-level window causes Windows TSF/Cicero to inject `msctfmonitor.dll`, `MSUTB.dll`, `InputSwitch.dll`, `textinputframework.dll`, `CoreMessaging.dll`, `DUI70.dll`, `SHELL32.dll`, `d3d11.dll`, `D3D10Warp.dll`, and `dcomp.dll` into the process, bringing totals to 0.00 ms idle CPU, 9.05 MB private, 28.84 MB working set, 62 GDI, 54 USER, 375 handles (+280 OS), and 15 threads (+9 OS). Those extra handles and threads belong to Windows's IME/Language Bar stack outside app control; B6 handle/thread limits apply to the app + standard Win32 baseline (no IME bar injection, such as CI runners and non-IME sessions).

Note on B6 handles and the shell icon cache (PR 3): the first `SHGetFileInfoW(SHGFI_SYSICONINDEX)`
call initialises the system image list and the shell's icon cache, which adds about 70 OS-owned
handles once (ETW registrations, mutants, `iconcache_*.db` files, HKCR keys, COM catalog sections;
the type-name lookup adds 4). They stay for the life of the process, whether or not our shell
thread is running. Measured idle with 4 x 10k: 150 handles without icons and 242 with them on
the test PC, and 272 on the CI runner, so the limit was raised from 250 to 300. So that the higher
limit cannot hide a leak, `xtask perf` also runs six cycles of "open a 1,000-entry folder with 700
extensions and 300 `.ico` files, page through every row (filling and evicting both icon caches,
starting and stopping the shell thread), go back, settle 4 s" and requires handles, GDI and USER
objects after every cycle to be at or below the counts after the first (warm-up) cycle: any
rise fails, a drop (the OS freeing something, e.g. one USER object) passes, and the report shows
the real signed change. The gate only counts a run that really churned: six positive samples per
counter, all rows listed in every cycle (1,000 entries plus the fixture's ownership marker; an
empty or failed listing stops the script), and evictions in both icon caches in every measured
cycle. Measured:
365 handles / 833 GDI / 275 USER after each cycle (with 256 cached per-file icons), zero growth.

How `xtask perf` measures (PR 3). `cargo xtask fixtures` makes `target/qx-fixtures/{f1k,f10k,f100k,ficons}`
(names from `qx_core::listing::fixture_name`, 1 in 50 a folder, files under 600 bytes so they
stay in the MFT). It never writes or deletes anything by name outside its own temp folders: each
fixture is built in a uniquely named `<name>.partial-<pid>-<time>` folder it creates exclusively,
with a `.qx-fixture` marker inside, and published by one rename that never replaces an existing
path; on failure only that temp folder is removed. An existing name without the marker inside
(or with a changed entry count) stops `fixtures` and `perf` with an error and is left as it is. `cargo xtask perf [--ci]` builds the release app and launches it with
`QX_PERF_OUT=<file>`; only then does the app append `key=value` marks (Unix µs) to that file, so
the shipped binary pays nothing. The app is started with `SW_SHOWNOACTIVATE`: it paints, but never
becomes the foreground window, so the IME / Language Bar stack described in the B6 note is not
injected and the counts are the app's own, as on a CI runner.
- B1: launch (taken by xtask just before `CreateProcess`) → `first_frame` (after `DwmFlush`).
- B2/B3: `QX_PERF_NAV=<folder>` makes the app navigate pane 1 there after the start folder is
  painted, so they time a navigation in a running app (`nav2_start` → `nav2_rows_painted` /
  `nav2_complete_painted`), not window creation.
- B5: `QX_PERF_SCRIPT=tab_switch` opens a second tab and switches 9 times (2 warm-up), each timed
  from the posted switch to pane 1's next paint.
- B6/B7: 4 x 10k, 3 s settle after the listing is painted, then 10 s idle. B7 samples every thread
  with `QueryThreadCycleTime`; the UI thread and every `qx-*` thread must use 0 cycles, and OS
  threads are reported separately. `GetProcessTimes` is printed too but not used for the verdict:
  it moves in 15.625 ms timer ticks and charges a whole tick to whichever thread was running, OS
  threads included. That explains the single 15.625 ms sample seen in PR 2: one tick landing on a
  thread, not 15 ms of app work. With per-thread cycles, app threads were at 0 cycles.
- B8: `QX_PERF_SCROLL=1` scrolls every pane 7 px per frame, painting synchronously and pacing with
  `DwmFlush`, 30 warm-up + 750 measured frames; frame rate is compared with the refresh rate
  of the window's monitor read from its display settings (DWM's composition rate when a VM
  reports none), never derived from the app's own frames, and a frame longer than 1.5 display
  intervals counts as janky, so a steady 30 fps on a 60 Hz display fails. In CI B8 is printed but not enforced (no GPU, virtual display).
- B4 runs the ignored `qx-core` perf test in release (`QX_PERF_TIME_SCALE=3` in CI); B9 is
  computed from a 100k fixture listing including the view's two `u32` per entry.
- The report goes to `target/qx-perf/perf-report.md` (a CI artifact); a missed enforced budget
  exits non-zero.

PR 3 result on the test PC (local, exact budgets, median of 7): B1 48 ms, B2 23 ms, B3 first rows
29 ms / complete 86 ms (16 MB private with 100k listed), B4 name 0.3 ms / size, date, type ≤ 3.5 ms,
B5 3.3 ms, B6 10.3 MB private / 24.0 MB working set / 6 threads / 242 handles / 74 GDI / 24 USER
and zero growth over the churn cycles,
B7 0 cycles on app and OS threads (0.000 ms process time), B8 74.8 fps at 75 Hz with 1 janky
frame and 18 % of a core, B9 79 bytes per entry.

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
   Recycle Bin, drag between panes, optional Windows menu, and every file-operation acceptance
   test in §3: links, swapped parents, modify-after-verify, partial moves, Recycle Bin accounting.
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

On close, `session.toml` is written only if the session (every saved field, including window
placement and active pane) differs from what was restored or shown at startup, so an unchanged
window never overwrites another instance's save. If startup found no `session.toml`, the first
save uses a no-replace rename and leaves alone a file another instance created in the meantime.
When two windows both changed their sessions, the last one to close wins.

Paths in settings, folder sets and the session are written losslessly. A path that is valid
UTF-16 is stored as a normal TOML string. TOML cannot hold an unpaired surrogate, so such a path is
stored as the raw UTF-16 code units in hex instead:
`{ utf16 = "0043003A005C00D800…" }`. On load either form gives back exactly the original `u16`
sequence; the hex form is never shown to the user. Tests:
- `qx-core` unit test (PR 5): round-trip paths with a lone high surrogate, a lone low surrogate, a
  reversed pair and normal Korean text. Each must load back identical code unit for code unit.
- Integration test (PR 5): create a folder whose name contains `U+D800` with `CreateDirectoryW`,
  open it in a tab, save and restore the session, and check that the tab opens that same folder.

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
