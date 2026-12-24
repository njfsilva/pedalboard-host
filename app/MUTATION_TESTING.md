# Mutation testing

The mutation gate uses [cargo-mutants](https://mutants.rs/) 27.1.0.

## Run it

From `app/`:

```powershell
cargo mutants --list                         # show the 1,336 mutants in scope
powershell -ExecutionPolicy Bypass -File scripts/mutation-gate.ps1
```

`scripts/mutation-gate.ps1` runs `cargo mutants --in-place` and exits non-zero unless the viable-mutant kill rate reaches 90%. Pass `-MinimumKillRate` to override the threshold and `-List` to inspect the scope. The script backs up and restores an existing `settings.json` and removes one created by a mutated test path.

For a faster local run, shard `cargo mutants --in-place --shard k/6` (zero-based) across isolated worktrees, then combine the `outcomes.json` files. Mutation runs pass `--skip plugins::editor::tests::ticks_arrive_every_period_and_never_pile_up` through `additional_cargo_test_args`; that unrelated UI ticker timing test is flaky under parallel load.

On this Windows GNU toolchain, install the prebuilt `cargo-mutants-x86_64-pc-windows-msvc.zip` release into `~/.cargo/bin`. `cargo install cargo-mutants` currently fails while compiling dependencies because the GNU toolchain has no `dlltool` for raw-dylib imports.

## Scope

`.cargo/mutants.toml` covers 17 core-logic modules: `app_mappings.rs`, `builtins/sound_files.rs`, `colours.rs`, `engine/bridge.rs`, `engine/latency.rs`, `engine/mixed.rs`, `engine/mod.rs`, `engine/rt.rs`, `graph.rs`, `midi.rs`, `osc.rs`, `pdl.rs`, `plugins/mod.rs`, `plugins/vst3.rs`, `plugins/vst3/host.rs`, `settings.rs`, `tempo.rs`.

UI and editor modules, audio-device driver wrappers (ASIO/WASAPI), VST2 runtime/editor code, VST3 runtime processor/UI internals, tray/watchdog and tests requiring real hardware or third-party plugins remain outside the gate. Host-side VST3 class/binary helpers and COM host objects in `vst3.rs` and `vst3/host.rs` are included and exercised with fake COM fixtures. `#[cfg(test)]` helpers are excluded automatically. Hardware-only functions inside included files use `#[mutants::skip]` with a visible reason: real `midir` port enumeration/connection, Windows MMCSS/VirtualLock calls, live ASIO/WASAPI stream start and device queries, the optional plugin `InitDll` call, and the scanner child process spawn/stdout entry points. Surrounding pure logic (port selection, delivery, latency arithmetic, flag handling, child output parsing, scanner line encoding) is tested directly.

## Result

| Run | Mutants | Caught | Missed | Timeout | Unviable | Kill rate |
|---|---:|---:|---:|---:|---:|---:|
| Initial five-module baseline | 105 | 62 | 41 | 0 | 2 | 60.2% |
| Final combined gate | 1,336 | 1,244 | 38 | 5 | 49 | 96.7% |

Kill rate is caught divided by viable mutants (`total - unviable`, so timeouts count against the rate). The final run took about 36 minutes across six shards.

| File | Total | Caught | Missed | Timeout | Unviable |
|---|---:|---:|---:|---:|---:|
| `app_mappings.rs` | 54 | 45 | 1 | 0 | 8 |
| `builtins/sound_files.rs` | 76 | 71 | 1 | 0 | 4 |
| `colours.rs` | 101 | 100 | 0 | 1 | 0 |
| `engine/bridge.rs` | 207 | 190 | 16 | 0 | 1 |
| `engine/latency.rs` | 10 | 10 | 0 | 0 | 0 |
| `engine/mixed.rs` | 13 | 11 | 0 | 0 | 2 |
| `engine/mod.rs` | 196 | 187 | 7 | 1 | 1 |
| `engine/rt.rs` | 11 | 11 | 0 | 0 | 0 |
| `graph.rs` | 266 | 245 | 10 | 1 | 10 |
| `midi.rs` | 18 | 15 | 0 | 0 | 3 |
| `osc.rs` | 91 | 86 | 2 | 1 | 2 |
| `pdl.rs` | 79 | 76 | 1 | 1 | 1 |
| `plugins/mod.rs` | 58 | 53 | 0 | 0 | 5 |
| `plugins/vst3.rs` | 28 | 23 | 0 | 0 | 5 |
| `plugins/vst3/host.rs` | 74 | 67 | 0 | 0 | 7 |
| `settings.rs` | 35 | 35 | 0 | 0 | 0 |
| `tempo.rs` | 19 | 19 | 0 | 0 | 0 |

Surviving mutants: 16 in `engine/bridge.rs` `Reader::read` (latency/wait offset, drift-correction and interpolation arithmetic, interpolation bounds, the `capacity / 2` target bound, and underrun commit/phase bounds), 10 in `graph.rs` (normalization/unused default branches plus the real-plugin success path), 7 in `engine/mod.rs` `Plan::build`/`run` (buildup/fanout guards, ordering comparison, index accumulation and pool-pointer stride arithmetic), 2 in `osc.rs` (`Server::start` stop flag and `Drop`), and one each in `app_mappings.rs` (the `NotFound` guard in `Mappings::load`), `builtins/sound_files.rs` (`media_foundation -> None`; the decoder test skips when that probe is already `None`, so it does not catch the mutant), and `pdl.rs` (`out.len() < size` to `<=`, equivalent because the buffer is resized to `size` afterwards). Five mutants exceeded the 120 s cap: `colours.rs::overlaid` `/ -> *`, `engine/mod.rs::Plan::build` `+= -> *=`, `graph.rs::midi_input_id` `Some(1)`, `osc.rs::parse_packet` `+= -> -=`, and `pdl.rs::b64_encode` `-= -> +=`.
