# Development notes

## Build and test

```powershell
cd app
cargo build --release   # writes app/target/release/pedalhost.exe
cargo test
```

The **`stable-x86_64-pc-windows-gnu`** toolchain is pinned in `app/rust-toolchain.toml`. Install it once with `rustup toolchain install stable-gnu`; from then on `rustup` uses it automatically. (rustup 1.29 only accepts a target-qualified channel from the toolchain file once that toolchain is installed.) Debug builds are also compiled with optimisation (`opt-level = 2`) so the audio path stays fast during development.

## Continuous integration and releases

[`.github/workflows/build.yml`](../.github/workflows/build.yml) runs on every push to `main`, every pull request and on demand:

1. **Test**: `cargo test --locked` with the pinned toolchain.
2. **Build release**: `cargo build --release --locked`, then packages `pedalhost.exe` with the README and licence as `pedalhost-<version>-windows-x64.zip`, plus a SHA-256 checksum. Both are uploaded as a build artifact.
3. **Publish release** (tags only): creates a GitHub Release with the zip and checksum, and release notes from the commits since the previous tag.

To publish, push a version tag. Tags containing `alpha`, `beta` or `rc` are marked as pre-releases:

```powershell
git tag 0.6-alpha
git push origin 0.6-alpha
```

The executable needs no extra DLLs: it links only against Windows system libraries. Releases aren't code-signed, so Windows SmartScreen may warn the first time a new build is downloaded.

## Command line

```text
pedalhost.exe [file.pdl] [--screenshot out.png]
```

| Option | Description |
|---|---|
| `<file.pdl>` | Open a patch file at startup |
| `--screenshot <file.png>` | Draw about 120 frames, save a screenshot of the window, then exit (used for automated checks) |
| `--scan-plugin <file>` | *Internal.* Prints a description of one plugin file as JSON. The plugin scanner uses this. |

## Project layout

```text
app/
├── Cargo.toml            # crate "pedalhost"
├── MECHANICS.md          # values from the original program and how the rebuild uses them
├── mechanics.json        # the same values in machine-readable form
├── vendor/webbrowser/    # patched crate (avoids linking shlwapi on the GNU toolchain)
└── src/
    ├── main.rs           # entry point, fonts, 1 ms timer precision
    ├── app.rs            # main application state and patch handling
    ├── app/file_drop.rs  # files dropped on the board and the main window
    ├── field.rs          # plugin canvas: boxes, pins and cables
    ├── graph.rs          # processing graph and the precompiled plan
    ├── bars.rs           # menu bar and bottom transport bar
    ├── dialogs.rs        # settings, built-in and generic processor editors
    ├── editors.rs        # processor mappings, patch organiser and preset manager
    ├── app_mappings.rs   # application commands and AppMappings.xml
    ├── app_mappings/     # mapping editor and keyboard shortcut handling
    ├── subwin.rs         # desktop dialogs, prompts and drop-down lists
    ├── builtins.rs       # built-in processors (+ builtins/view.rs for their controls)
    ├── builtins/sound_files.rs # FLAC, Ogg Vorbis and Windows media decoding
    ├── engine/           # audio engine: asio.rs, wasapi.rs, mixed.rs (ASIO + WASAPI),
    │                     #   bridge.rs (cross-device resampling), latency.rs
    ├── plugins/          # VST2 (vst2.rs), VST3 (vst3/), plugin editor windows
    ├── plugin_list.rs    # plugin folders, out-of-process scanning and the known plugins
    ├── midi.rs, osc.rs   # MIDI and OSC input
    ├── pdl.rs            # .pdl patch file reading and writing
    ├── presets.rs        # per-processor preset bars and .fxp preset files
    ├── colours.rs        # colour schemes and JUCE-style colour maths
    ├── settings.rs       # settings stored as JSON
    ├── tempo.rs          # tap tempo
    ├── tray.rs           # system tray icon
    ├── widgets.rs        # shared drawing helpers: fonts, gradient buttons, scrollbars
    └── watchdog.rs       # freeze and crash notes
```

## Design notes

### Real-time audio

See [How the audio engine works](audio.md#how-the-audio-engine-works) for the audio thread rules, the plan hand-off and the mixed-route bridge.

### Responsiveness

- Requests **1 ms timer precision** (`timeBeginPeriod(1)`) and opts out of Windows 11 power throttling. Without this, plugin GUIs that pace themselves with timers drop from about 49 fps to about 13 fps.
- VST2 editors get an idle call every 10 ms from a dedicated ticker thread.
- Vsync is off because plugin windows share the main window's thread.
- The plugin scanner runs each file in a separate process, so a plugin that crashes during a scan can't take the host down. Plugin files dropped on the board are examined the same way.
- Sound files are decoded completely into memory when they're loaded, so playback never reads from the disk. Windows' media decoders are loaded only when a file needs them, on a thread of their own, so the host still starts on Windows editions without them.
- A watchdog writes a note and a memory snapshot if the window stops responding for 5 s or the program crashes.

### Fidelity to the original

The UI recreates Pedalboard2's layout, colours, fonts (Verdana) and JUCE's software colour blending. The values come from the original binary and from measurements of its screenshots. [`app/MECHANICS.md`](../app/MECHANICS.md) lists each value with its source address, and marks the ones that were estimated.

Patch files (`.pdl`), plugin state (JUCE base64), mapping XML and colour schemes use the original's formats.
