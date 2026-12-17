# KarryCode TUI Redesign Benchmark & Compatibility Report

Measured on 17 December 2026 on Windows 11 (`Intel(R) Core(TM) i3-10105F`, 4 cores / 8 logical CPUs, Rust `1.100.0`, release profile with `lto = "thin"` and `strip = true`).

## Binaries compared

| Build | File | Size | SHA-256 |
| --- | --- | ---: | --- |
| Before (pre-TUI baseline) | `target/tui-before.exe` | 12.46 MiB (13,061,632 B) | `6ba6402be9c8fb9924b81bbd02d5c1c245ca81c42228cf0cdab99ed1dccf2a3a` |
| After (`feat/tui-12`) | `target/release/karrycode.exe` | 14.29 MiB (14,987,264 B) | `54dc1feb1f3eb15affc1efce99cedbb9892a49e30e0bcff21cdccfc374d3d856` |

## Before vs. After (5 sequential runs on Windows ConPTY)

Each build ran `benchmarks/windows_cli.py --runs 5` sequentially against the same loopback 101-chunk / 6,418-byte SSE stream (50 ms per chunk) in isolated temporary profiles and project directories.

| Metric (median of 5 runs) | Before (`tui-before.exe`) | After (`karrycode.exe`) | Delta | Target |
| --- | ---: | ---: | ---: | --- |
| Time to interactive prompt | 1.201 s | 1.211 s | +0.8% | ≤ +10% |
| Idle working set | 12.84 MiB | 13.00 MiB | +1.2% | ≤ +10% |
| Streaming peak working set | 14.79 MiB | 15.09 MiB | +2.0% | ≤ +10% |
| Full-turn peak (age + `scrypt(18)` save) | 270.77 MiB | 271.23 MiB | +0.2% | ≤ +10% |
| Settled working set after turn | 14.89 MiB | 15.21 MiB | +2.1% | ≤ +10% |
| Streaming CPU (share of 8 logical CPUs) | 0.109% | 0.036% | −67.0% | lower is better |
| Full-turn active wall time | 8.147 s | 7.730 s | −5.1% | lower is better |

### Individual runs (`windows_cli.py`)

| Build | Run | Time to prompt, s | Idle, MiB | Streaming peak, MiB | Full-turn peak, MiB | After turn, MiB | Streaming CPU |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Before | 1 | 1.595 | 12.98 | 14.92 | 270.81 | 14.97 | 0.109% |
| Before | 2 | 1.133 | 12.79 | 14.67 | 270.70 | 14.79 | 0.074% |
| Before | 3 | 1.148 | 12.81 | 14.82 | 270.77 | 14.96 | 0.153% |
| Before | 4 | 1.252 | 12.84 | 14.79 | 270.77 | 14.77 | 0.037% |
| Before | 5 | 1.201 | 12.85 | 14.79 | 270.73 | 14.89 | 0.113% |
| After | 1 | 1.776 | 13.12 | 15.13 | 271.13 | 15.14 | 0.152% |
| After | 2 | 1.137 | 13.00 | 15.09 | 271.23 | 15.22 | 0.000% |
| After | 3 | 1.161 | 12.98 | 15.04 | 271.24 | 15.21 | 0.000% |
| After | 4 | 1.221 | 13.00 | 15.02 | 271.22 | 15.21 | 0.036% |
| After | 5 | 1.211 | 13.03 | 15.13 | 271.38 | 15.32 | 0.036% |

## Streaming input latency (100 timed keystrokes during 100-line SSE stream)

Measured via `benchmarks/tui_scenarios.py --case stream_latency --size 120x30` (timestamps recorded from `PtyProcess.write` until the typed character appears in the parsed `pyte` composer frame):

| Metric | Measured | Target |
| --- | ---: | ---: |
| Samples | 100 | 100 |
| Median key-to-frame latency | **9.68 ms** | — |
| p95 key-to-frame latency | **34.27 ms** | **≤ 50 ms** |
| Max key-to-frame latency | **36.06 ms** | — |
| Clean exit after stream | Yes | Yes |

## Multi-tab resource release (10 tabs × 20 open/close cycles)

Measured via `benchmarks/tui_scenarios.py --case tabs_leak --size 120x30` (180 tab opens + 180 closes):

| Metric | Start | After Cycle 1 | After Cycle 20 | Delta (Cycle 1 → 20) |
| --- | ---: | ---: | ---: | ---: |
| Process tree RSS | 13.07 MiB | 13.13 MiB | 13.13 MiB | **0.00 MiB** |
| OS Handles | 180 | 180 | 180 | **0** |
| Child processes | 0 | 0 | 0 | **0** |

## Terminal workflow scenarios (`benchmarks/tui_scenarios.py --case all`)

| Scenario | Size(s) | Result |
| --- | --- | --- |
| Baseline `tui-before.exe` `picker` check | `120×30` | Expected failure (`visible_items=[0, 0]` — no `Ctrl+P` picker) |
| `picker` (`проверка` → `Home` → `Ctrl+P` → scroll → `Esc` → `я` → `япроверка`, `history_shift=0`, `sent_requests=0`) | `40×14` (`[2, 2]`), `80×24` (`[4, 4]`), `99×24` (`[4, 4]`), `100×24` (`[4, 4]`), `118×30` (`[4, 4]`), `120×30` (`[4, 4]`), `140×36` (`[7, 7]`) | **PASS (7/7)** |
| `resize_mouse` (resize during held mouse press) | `120×30 → 96×24 → 120×30` | **PASS** (draft intact, 0 stray requests) |
| `fuzz_2200` (deterministic 2,200-event input/mouse/resize fuzz) | `120×30` | **PASS** (0 panics, exit reachable) |
| `errors_and_modes` (`401`, `429`, `400`, network down, `/temporary`, `/compact`, `-p -` clean stdout, `--safe`, `--safe-ui`) | `120×30` | **PASS (9/9)** |
| `captures` (real frames: Overview, Feed, Commands, Details, Questions, Conflict) | `120×30` | **PASS (6/6)** |
| Rollback compatibility on isolated temp profile copies | `120×30` | **PASS** (new reads old; old reads pre-migration backup AND new snapshot) |
| Windows installer smoke test (`tests/install.ps1`) | Windows x64 | **PASS** |
| Linux installer syntax check (`sh -n install.sh`) | Git Bash `sh` | **PASS** |

## Three-CLI workflow & resource comparison (same host)

Third-party CLI numbers come from the identical host & fixture setup documented in [windows.md](windows.md) (`Intel Core i3-10105F`, Windows 11, 101-chunk loopback SSE stream).

| Capability / Metric | KarryCode 1.0 | Claude Code 2.1.328 | OpenCode 2.2.5 |
| --- | --- | --- | --- |
| Idle RAM (median) | **13.00 MiB** | 233.8 MiB | 414.7 MiB |
| Streaming peak RAM (median) | **15.09 MiB** | 284.3 MiB | 523.0 MiB |
| Streaming CPU (share of 8 logical CPUs) | **0.036%** | 0.248% | 0.326% |
| Command picker preserving draft & caret (`Ctrl+P`) | Yes (`Ctrl+P`, `/ Commands` click) | Slash autocomplete | Command palette (`Ctrl+P`) |
| Multi-tab concurrent sessions & background status | Yes (`Ctrl+T`, `Alt+←/→`, `◉/?/!/✓`) | Single session per terminal | Session switcher |
| Right Overview explorer & right-click Reveal in Explorer | Yes (`Alt+S` / `F4`, `Overview ‹/▸`) | No | Sidebar |
| Inline `@` skills, tools, MCP, and binary/folder chips | Yes (`✦`, `⚙`, folder/binary chips) | `@` files | `@` files / agents |
| Read-version SHA-256 baseline + 3-way conflict UI | Yes (`Compare` / `Refresh edit` / `Cancel`, even in Full Access) | File mtime checks | Diff view |
| Clipboard paste in dialogs & Windows image paste | Yes (`Ctrl+V`, `Alt+V`, `Shift+Insert`, `F7`) | Yes | Yes |
| Encrypted local profile (`age` + `scrypt(18)` + DPAPI/Secret Service) | Yes (async background save) | OS Keychain / plaintext config | Local config |

## Shortcut fallback matrix for terminals that intercept chords

| Action | Primary shortcut | Fallback shortcut / mouse control |
| --- | --- | --- |
| Open command picker | `Ctrl+P` | `/` on empty prompt, or click `/ Commands` in footer |
| Toggle Overview / Feed | `Alt+S` (`F4`) | Click `Overview ‹` / `Overview ▸` in top bar, or `/overview` |
| Toggle Details / Tools | `Alt+D` (`F2`) / `Alt+E` (`F3`) | Click `Alt+D Details` in footer or click `› Details` / `› Tools` in feed |
| Toggle reasoning summary | `Alt+R` | Click `› Reasoning` in feed |
| Access mode (`Ask`/`Approve for me`/`Full`) | `Alt+A` (`F6`) | Click access pill in composer, or `/permissions` |
| New / close / restore / switch tab | `Ctrl+T` / `Ctrl+W` / `Ctrl+Shift+T` / `Alt+←/→` / `Alt+1..9` | Click `+`, `×`, `↶`, or tab titles in top bar; `/sessions` |
| Paste text / image (Windows) | `Ctrl+V` / `Alt+V` / `Shift+Insert` | `F7` or click `+` → Paste from clipboard |

## Platforms not executed locally in this run

- **Ubuntu 24.04 x64 (`x86_64-unknown-linux-musl`)** and **Arch Linux x64**: interactive PTY runs, Bubblewrap sandbox execution, and Secret Service keyring checks were not executed on this Windows 11 host; Linux cross-build, `cargo test --locked`, `sh -n install.sh`, and Arch package verification remain covered in `.github/workflows/ci.yml`.
- **Manual Windows Terminal visual inspection & real clipboard PNG paste**: automated ConPTY verification covered all controls, mouse hover/clicks, Cyrillic input, `Ctrl+V` / `Shift+Insert` dialog paste, and unit tests for PNG/JPEG multimodal encoding (`tui12_11_real_png_jpeg_and_corrupt_rejection`); final live visual check in Windows Terminal with a real desktop clipboard screenshot should be confirmed interactively by the user.

## Reproduce

```powershell
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --bin karrycode tui12_
cargo test --locked
cargo build --locked --release
$env:PYTHONIOENCODING = 'utf-8'
python benchmarks/tui_scenarios.py --exe target/release/karrycode.exe --case all --out target/tui-after.json
python benchmarks/windows_cli.py --karrycode target/tui-before.exe --runs 5 --out target/tui-before-bench.json
python benchmarks/windows_cli.py --karrycode target/release/karrycode.exe --runs 5 --out target/tui-after-bench.json
```
