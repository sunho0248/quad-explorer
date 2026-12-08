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
`startup_ms=` after its first frame is presented and frame-time stats after
750 scrolled frames (7 px per frame; ListView scrolls one row per frame).

## Run (PowerShell, from this folder)

```powershell
$env:CARGO_TARGET_DIR = "$env:TEMP\ui-bench-target"   # keep build output out of the repo
cargo build --release -p bench -p ui-win32 -p ui-slint -p fsbench
$t = "$env:CARGO_TARGET_DIR\release"
cargo build --release -p ui-egui --features glow; Copy-Item $t\ui-egui.exe $t\ui-egui-glow.exe
cargo build --release -p ui-egui --features wgpu; Copy-Item $t\ui-egui.exe $t\ui-egui-wgpu.exe
& $t\bench.exe "$t\ui-win32.exe" "$t\ui-win32.exe|--d2d-sw" "$t\ui-win32.exe|--gdi" `
  "$t\ui-win32.exe|--gdi --blit" "$t\ui-win32.exe|--listview" "$t\ui-egui-glow.exe" "$t\ui-egui-wgpu.exe" "$t\ui-slint.exe"

& $t\fsbench.exe make "$env:TEMP\fs100k" 100000
& $t\fsbench.exe "$env:TEMP\fs100k"
Remove-Item -Recurse "$env:TEMP\fs100k", $env:CARGO_TARGET_DIR
```

Close other apps first; the scroll test needs the windows visible.
