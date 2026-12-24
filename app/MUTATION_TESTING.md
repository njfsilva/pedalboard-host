# Mutation testing

The mutation gate uses [cargo-mutants](https://mutants.rs/) 27.1.0.

## Run it

From `app/`:

```powershell
cargo mutants --list                         # show the 1,336 mutants in scope
powershell -ExecutionPolicy Bypass -File scripts/mutation-gate.ps1
```

`scripts/mutation-gate.ps1` runs `cargo mutants --in-place` and exits non-zero unless the viable-mutant kill rate reaches 90%. Pass `-MinimumKillRate` to override the threshold and `-List` to inspect the scope. The script backs up and restores an existing `settings.json` and removes one created by a mutated test path.

For a faster local run, shard `cargo mutants --in-place --shard k/6` (zero-based) across isolated worktrees, then combine the `outcomes.json` files. The final result below was measured that way on commit `14d9656`.

On this Windows GNU toolchain, install the prebuilt `cargo-mutants-x86_64-pc-windows-msvc.zip` release into `~/.cargo/bin`. `cargo install cargo-mutants` currently fails while compiling dependencies because the GNU toolchain has no `dlltool` for raw-dylib imports.

## Scope

`.cargo/mutants.toml` covers 17 core-logic modules: `app_mappings.rs`, `builtins/sound_files.rs`, `colours.rs`, `engine/bridge.rs`, `engine/latency.rs`, `engine/mixed.rs`, `engine/mod.rs`, `engine/rt.rs`, `graph.rs`, `midi.rs`, `osc.rs`, `pdl.rs`, `plugins/mod.rs`, `plugins/vst3.rs`, `plugins/vst3/host.rs`, `settings.rs`, `tempo.rs`.

UI rendering, COM/audio-driver device wrappers and tests requiring real hardware or third-party plugins remain outside the gate. `#[cfg(test)]` helpers are excluded automatically. Hardware-only functions inside included files use `#[mutants::skip]` with a visible reason: real `midir` port enumeration/connection, Windows MMCSS/VirtualLock calls, live ASIO/WASAPI stream start and device queries, the optional plugin `InitDll` call, and the scanner child process spawn/stdout entry points. Surrounding pure logic (port selection, delivery, latency arithmetic, flag handling, child output parsing, scanner line encoding) is tested directly.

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

Surviving mutants are mainly defensive/rarely exercised branches rather than untested modules: bridge fade/trim formula variants (16), graph normalization/unused defaults plus live-plugin success paths (10), engine graph index/fanout guards (7), OSC server stop/shutdown threading (2), and one each in mappings, sound decoders, and base64 bounds. Five timeout mutants are infinite-loop or slow arithmetic mutations in colour blending, patch parsing, graph lookup, and base64 encoding. The `sound_files` miss (`media_foundation -> None`) is only observable on a Windows install without media decoders, where the existing test intentionally skips.
