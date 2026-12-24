# Mutation testing

The fast mutation gate uses [cargo-mutants](https://mutants.rs/) 27.1.0.

## Run it

From `app/`:

```powershell
cargo mutants --list                 # show the 72 mutants in scope
cargo mutants --in-place             # run them; output goes to mutants.out/
powershell -ExecutionPolicy Bypass -File scripts/mutation-gate.ps1
```

`scripts/mutation-gate.ps1` runs the gate and exits non-zero if the viable-mutant kill rate is below 90%. Pass `-MinimumKillRate` to override the threshold and `-List` to inspect the scope.

On this Windows GNU toolchain, install the prebuilt `cargo-mutants-x86_64-pc-windows-msvc.zip` release into `~/.cargo/bin`. `cargo install cargo-mutants` currently fails while compiling dependencies because the GNU toolchain has no `dlltool` for raw-dylib imports.

## Scope

`.cargo/mutants.toml` targets deterministic pure-logic modules with real behavior tests:

- `src/tempo.rs`
- `src/engine/latency.rs`
- `src/settings.rs`
- `src/midi.rs`

Rendering, OS/COM glue, live audio-device orchestration (`engine/mixed.rs`, ASIO/WASAPI device open/callback code, VST2/VST3 loading) and tests that need MIDI or audio hardware are outside this fast gate. Two MIDI hardware boundaries (`Inputs::open` and `port_names`) are marked `#[mutants::skip]` with the reason beside them; `#[cfg(test)]` helpers are excluded automatically by cargo-mutants.

## Result

| Run | Mutants | Caught | Missed | Unviable | Kill rate |
|---|---:|---:|---:|---:|---:|
| Initial five-module baseline (tempo, latency, settings, midi, mixed) | 105 | 62 | 41 | 2 | 60.2% |
| Final configured gate | 72 | 72 | 0 | 0 | 100.0% |

Kill rate is caught ÷ viable mutants (all mutants except unviable ones). The final run took 7 minutes with `--in-place`; `mutants.out/` is ignored by git.
