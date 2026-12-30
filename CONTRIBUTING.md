# Contributing to Hyperion Engine

Thank you for helping. Bug reports, fixes, tests, documentation and new features are welcome.

## Before you start

- For a bug, open an issue with the platform, the audio or MIDI device, the steps to reproduce and,
  if possible, a minimal example.
- For a larger change (a new backend, a new crate, a change to a public API), please open an issue
  first so the design can be agreed before you write a lot of code.
- Security problems: please do not open a public issue. Use the contact page on
  <https://hyperiondaw.com>.

## How contributions are licensed

Hyperion Engine is source-available under the [Hyperion Engine Licence 1.0](LICENSE.md).

**By sending a contribution (for example a pull request), you agree that it is licensed under the
contributions clause, section 5 of [LICENSE.md](LICENSE.md).** In short: you confirm that you have
the right to send it, and you give the licensor a perpetual, worldwide, irrevocable, royalty-free
right to use, change, relicense and distribute it as part of the Software under this or any other
licence. You keep your copyright. The text in LICENSE.md is the binding version.

For anything larger than a small fix we may ask you to sign a short contribution agreement before
the change is merged. Please ask first, so that you do not write a lot of code for nothing.

## Clean-room rule

Only send code that you wrote yourself, or code whose licence clearly allows it to be included
under the Hyperion Engine Licence (for example MIT, Apache-2.0 or BSD code, with its notice kept).

- **Do not submit code copied from other audio frameworks or SDKs whose licence does not allow it.**
  This includes code from GPL, LGPL or AGPL projects, from commercial frameworks, and from plug-in
  or driver SDKs whose terms forbid redistribution.
- Do not paste code from SDK sample projects. Interfaces may be written from public API
  documentation and headers when their licence allows it; say so in the pull request.
- If you are not sure whether something may be included, ask in the issue before you write the
  code.
- New third-party dependencies must use a licence allowed by [`deny.toml`](deny.toml) and must be
  added to [NOTICE](NOTICE) when their licence needs a notice.

## Toolchain

The Rust version is pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (Rust 1.97.1 with
`rustfmt` and `clippy`). `rustup` installs it automatically when you run `cargo` in the repository.
The minimum supported Rust version is 1.97, and the crates use edition 2024.

## Checks to run before a pull request

Run these from the repository root. A pull request must pass all of them.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --no-fail-fast
cargo deny check licenses bans sources    # needs cargo-deny: cargo install cargo-deny
```

If you change a crate with optional features, also run clippy with those features, for example:

```sh
cargo clippy -p hyperion-audio-file --features aac --all-targets --locked -- -D warnings
```

Please do not change `Cargo.lock` unless your change needs a new or updated dependency, and explain
why in the pull request.

## Code style

- **Formatting:** `rustfmt` with the settings in [`rustfmt.toml`](rustfmt.toml) (edition 2024,
  line width 100, field-init shorthand).
- **Lints** (from the workspace `Cargo.toml`), all treated as errors in the checks above:
  - `unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks`: every `unsafe` block needs a
    `// SAFETY:` comment that explains why it is sound.
  - `missing_docs`, `missing_debug_implementations`: document every public item and derive or
    implement `Debug` for public types.
  - `clippy::unwrap_used`, `clippy::expect_used`, `clippy::todo`, `clippy::unimplemented`,
    `clippy::dbg_macro`: return errors instead of panicking in library code. `unwrap`, `expect`,
    `dbg!` and printing are allowed in tests ([`clippy.toml`](clippy.toml)).
  - `clippy::print_stdout`, `clippy::print_stderr`: libraries do not print; examples may allow it
    explicitly.
  - `clippy::float_cmp`, `clippy::cast_possible_truncation`, `clippy::large_stack_arrays`: compare
    floats with a tolerance, make lossy casts explicit, and keep large arrays off the stack.
- Write comments and documentation in plain English.

## Real-time rules

Code that runs on the audio thread (device callbacks, `Processor::process`, the graph executor,
everything reachable from the engine's device block) must:

- not allocate or free memory,
- not take locks or wait on other threads,
- not do file, network or console I/O,
- not panic.

Use the tools in `hyperion-rt` for this: the SPSC queue and triple buffer to pass data, the
collector to free memory off the audio thread, and the atomic types for shared values. Tests can use
the allocation-checking allocator in `hyperion_rt::no_alloc` to prove that a path does not
allocate. Allocation and set-up belong in `prepare` or on the control thread.

For DSP code with a SIMD kernel, keep a scalar reference implementation and a test that the two
give the same result.

## Tests

- Add a test for every bug fix and every new feature.
- Golden-file tests compare output with stored reference files. If your change is meant to change
  the output, update the golden file in the same pull request and explain why.
- Tests must not need a real audio or MIDI device, network access or a specific plug-in. Use the
  null or fake audio devices and the virtual MIDI backend.
- Hardware-specific behaviour (WASAPI, CoreAudio, ALSA, a particular plug-in) should be described in
  the pull request with the device and the steps you used to check it by hand.

## Pull requests

- Keep each pull request to one topic.
- Describe what changed and why, and how you tested it (platforms and devices).
- Update the documentation and the README if behaviour or public API changes.
- Be patient and kind in reviews. The maintainers may ask for changes or decline a change that does
  not fit the project.
