# ui-bench (throwaway spike)

Measurements behind `docs/architecture.md` §1 and §2. Not product code: no tests,
no error handling beyond `unwrap`. Delete once the real perf harness exists.

| crate | what |
|---|---|
| `common` | test data (4 panes x 10,000 rows, mixed Korean/English) and the bench protocol |
| `win32` | `windows` 0.101: Direct2D (`default`, `--d2d-sw`), GDI (`--gdi`, `--gdi --blit`), system virtual ListView (`--listview`) |
| `egui` | eframe 0.38, `--features glow` or `--features wgpu` |
| `slint` | Slint 1.19 default backend (winit + femtovg/OpenGL), `ListView` |
| `bench` | launches an app, measures startup, idle CPU/memory/handles/threads, scroll frame times |
| `fsbench` | directory enumeration (std vs FindFirstFileExW vs GetFileInformationByHandleEx) and name sorting |

Protocol: every app takes `--out <file> --t0 <unix µs> [--scroll]` and appends
`startup_ms=` and frame-time stats after 750 scrolled frames (7 px per frame; ListView
scrolls one row per frame). Startup is taken at the same point for every app: the first
frame has been presented and `DwmFlush` has returned (the compositor ran once with it).

## Run (PowerShell, from this folder)

Everything a run writes goes into one new folder. `New-Item` without `-Force` fails if the
folder already exists, so a run never reuses or deletes existing data, and cleanup removes
only that folder.

```powershell
$run = Join-Path $env:TEMP "ui-bench-$([guid]::NewGuid())"
New-Item -ItemType Directory $run -ErrorAction Stop | Out-Null   # refuses an existing folder
$env:CARGO_TARGET_DIR = "$run\target"                            # build output stays out of the repo
cargo build --release -p bench -p ui-win32 -p ui-slint -p fsbench
$t = "$env:CARGO_TARGET_DIR\release"
cargo build --release -p ui-egui --features glow; Copy-Item $t\ui-egui.exe $t\ui-egui-glow.exe
cargo build --release -p ui-egui --features wgpu; Copy-Item $t\ui-egui.exe $t\ui-egui-wgpu.exe
& $t\bench.exe "$t\ui-win32.exe" "$t\ui-win32.exe|--d2d-sw" "$t\ui-win32.exe|--gdi" `
  "$t\ui-win32.exe|--gdi --blit" "$t\ui-win32.exe|--listview" "$t\ui-egui-glow.exe" "$t\ui-egui-wgpu.exe" "$t\ui-slint.exe"

& $t\fsbench.exe make "$run\fs100k" 100000   # fails if the folder exists
& $t\fsbench.exe "$run\fs100k"
Remove-Item Env:CARGO_TARGET_DIR
Remove-Item -Recurse $run                    # only the folder this run created
```

`bench` keeps its result files in its own new `%TEMP%\ui-bench-<pid>-<time>` folder and
removes only the files it wrote there. If an app does not report in time, `bench` kills and
reaps it before failing. Close other apps first; the scroll test needs the windows visible.

Both `bench` and `fsbench` wait before every timed run until whole-machine CPU load is below
25 % and refuse to measure if it stays higher for 60 s (set `QX_BENCH_ALLOW_LOAD=1` to measure
anyway with a warning). The load they saw is printed next to every result.
