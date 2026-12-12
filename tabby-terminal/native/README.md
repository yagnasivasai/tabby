# Experimental Windows terminal backend

Run these commands from the repository root on Windows with Rust and the MSVC toolchain installed. Use the release build for timing comparisons.

```powershell
cargo build --release --locked --manifest-path tabby-terminal/native/Cargo.toml
$addon = 'tabby-terminal/native/target/release/tabby_terminal_native.node'
Copy-Item 'tabby-terminal/native/target/release/tabby_terminal_native.dll' $addon
node scripts/terminal-native-probe.cjs $addon
$env:ELECTRON_RUN_AS_NODE = '1'
try {
    & .\node_modules\.bin\electron.cmd scripts/terminal-native-probe.cjs $addon
} finally {
    Remove-Item Env:ELECTRON_RUN_AS_NODE
}
```

The Electron command requires Tabby's development dependencies. The probe checks that Rust can mutate an offset view of a JavaScript-owned buffer and reports p50 and p95 fill time for an 80×24 viewport. The fill timings include writing the viewport bytes. Electron runs the probe in its Node mode. A real renderer measurement still needs frame scheduling, viewport painting, and input latency instrumentation.

For the existing terminal baseline, record an Electron Performance trace while running `node scripts/terminal-burst.mjs 250000` inside a local Tabby shell opened at the repository root. Use the same dimensions, scrollback setting, and output count when comparing against the native backend. Capture frame times, renderer CPU, memory, and the time from input to visible echo during the burst.

## Enable Rust in normal local tabs

Build the addon with the PowerShell commands above and build Tabby using the repository's development workflow. Set these variables in the shell that starts a fresh Tabby process.

```powershell
$env:TABBY_RUST_TERMINAL = '1'
$env:TABBY_RUST_TERMINAL_ADDON = (Resolve-Path 'tabby-terminal/native/target/release/tabby_terminal_native.node').Path
npm start
```

Open a normal Windows local shell profile. Keyboard input goes from the focused terminal to N-API, and Canvas draws the binary viewport updates. The Rust session reuses Tabby's profile command, arguments, environment and starting directory. It supports pane resizing, scrollback, bracketed paste, application cursor keys, and session teardown. Leave the flag unset to use xterm. Tabby also uses xterm for elevated, paused-on-exit, and restored-state profiles, or if the addon fails to load.

The opt-in frontend has fixed cell geometry and basic keyboard support. Selection, search, live process and directory discovery, full mouse reporting, and raw-stream plugin hooks still need integration. Windows ConPTY and terminal modes can differ between the two backends.

## Run the comparison and try the local shell

```powershell
npm install --no-save --package-lock=false --prefix tabby-terminal/native/target/benchmark electron@43.7.0 node-pty@1.2.0-beta.15 @xterm/xterm@6.0.0 @xterm/addon-webgl@0.19.0
$env:TABBY_BENCH_NODE = (Get-Command node.exe).Source
$electron = 'tabby-terminal/native/target/benchmark/node_modules/.bin/electron.cmd'
$entry = 'tabby-terminal/native/benchmark.cjs'
node tabby-terminal/native/smoke.cjs
& $electron $entry --legacy
& $electron $entry --native
& $electron $entry --legacy --latency
& $electron $entry --native --latency
& $electron $entry --interactive
```

Both timed runs use the same Node command under ConPTY at 100 columns and 28 rows with a 25,000-line scrollback limit. They run the same 250,000-line workload by default. Set `TABBY_BENCH_LINES` to override it for both. The timer ends when the renderer sees the marker in its parsed screen. Each run prints JSON with frame intervals, process memory snapshots, JS heap size, and data movement.

The comparison uses a standalone Electron window with Tabby's pinned dependencies. The legacy harness covers node-pty, main-to-renderer IPC with backpressure, and xterm WebGL. It approximates the legacy app's IPC queue and runs outside Angular and plugin middleware. The native harness uses the production Canvas viewport and input bindings with Windows system ConPTY. The legacy harness uses node-pty's bundled ConPTY and xterm WebGL.

With `--latency`, the workload echoes the latest probe key in every eighth log line until the next key arrives. Scrolling and the 250,000-line count are preserved. The timer starts at the renderer's trusted keydown event and stops on the animation frame after the echo reaches the renderer's draw callback. This is a paint-scheduling estimate. The harness sends one outstanding probe at a time and reports sent probes, observed echoes, and latency percentiles. Throughput differences affect how many probes fit into each run.

`--interactive` starts a Command Prompt in the standalone window with basic keyboard input and wheel scrolling.

## Viewport protocol

`openTerminal` opens ConPTY on a libuv worker and resolves to a session handle. Native read and write workers handle PTY traffic. The read worker feeds Alacritty's VT parser and grid. The renderer polls `readViewport` once per animation frame with a reusable, ordinary JavaScript-owned `Buffer`.

The buffer uses little-endian 32-bit words. The six header words contain cursor row (all ones when hidden), cursor column, display offset, history size, session flags, and the low 32 bits of the grid revision. Session flag bits 0 through 3 represent exit, bracketed paste, alternate screen, and application cursor keys. Each changed row contains its viewport row index followed by eight words per cell: Unicode code point, RGB foreground, RGB background, flags, and up to four combining code points. Allocate enough space for a full repaint. A return value of `-1` means the parser was busy. The next successful poll compares against the last delivered rows, so skipped polls do not lose changes. Resize invalidates the row cache. Calling `close()` releases the session asynchronously.

Viewport bytes in the report are bytes written into renderer-owned memory through N-API. Raw IPC bytes are bytes sent through Electron IPC. The two counters measure different boundaries and exclude header metadata and transport overhead.

## Phase 2 Windows comparison

Three runs per path with alternating run order on Electron 43.7.0.

| Median metric | Legacy WebGL | Rust prototype |
| --- | ---: | ---: |
| Time to final line | 4.81 s | 3.81 s |
| p95 frame interval | 16.8 ms | 16.7 ms |
| Frame intervals over 25 ms | 2 | 0 |
| Renderer JS heap at completion | 17.32 MiB | 4.46 MiB |
| Renderer working set at completion | 196.98 MiB | 147.61 MiB |
| Raw output over Electron IPC | 14.91 MiB | 0 MiB |
| Row payloads written through N-API | N/A | 16.51 MiB |

Legacy completion times ranged from 4.31 to 20.36 seconds. Native completion times ranged from 3.31 to 4.11 seconds. The heap and working-set figures are completion snapshots. This workload does not measure input-to-display latency or memory across multiple tabs.

## Phase 3 input latency

Three alternating runs per path on Windows with Electron 43.7.0. Values are medians of per-run measurements for the 250,000-line burst with key echoes.

| Metric | Legacy WebGL | Rust Canvas |
| --- | ---: | ---: |
| p50 keydown to scheduled display | 42.3 ms | 32.9 ms |
| p95 keydown to scheduled display | 236.8 ms | 50.0 ms |
| p95 frame interval | 16.8 ms | 16.7 ms |
| Time to final line | 2.69 s | 5.83 s |

The runs observed 62 of 63 legacy probes and 196 of 196 Rust probes. Rust had a shorter input-latency tail and took about twice as long to reach the final line. Probe latency covers the key path, PTY, fixture echo, and renderer scheduling. It excludes keyboard hardware latency and compositor scanout.

## Viewport lock comparison

The native reader can continue parsing output after the viewport snapshot is captured, while the renderer compares rows and writes changes into its buffer. The standalone benchmark accepts an absolute addon path in `TABBY_BENCH_ADDON` for comparisons between native builds.

In three alternating 250,000-line runs per build, median completion was 3.256 s before the change and 3.261 s after it. Median p95 input latency was 47.6 ms and 47.9 ms, respectively. The updated build spent about 459 ms parsing VT data and 194 ms in renderer polling and Canvas submission per run. These measurements overlap in wall-clock time. The trial did not show a throughput gain.
