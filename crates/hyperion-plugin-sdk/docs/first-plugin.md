# Your first plug-in

This guide makes a gain effect as a VST® 3 plug-in and loads it in a host. You need Rust (from
[rustup.rs](https://rustup.rs)), and on Windows the Visual Studio C++ build tools that rustup asks
for.

## 1. Make a crate

```text
cargo new --lib my-gain
cd my-gain
```

Put this in `Cargo.toml`:

```toml
[package]
name = "my-gain"
version = "1.0.0"
edition = "2024"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
hyperion-plugin-sdk = { git = "https://github.com/hyperiondaw/hyperion-audio-engine" }
```

`cdylib` is the plug-in file. `rlib` lets your tests and the bundle step below use the same code.

## 2. Write the effect

This is all of `src/lib.rs`:

```rust
use hyperion_plugin_sdk::{
    Layout, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id_from_uuid, export_vst3,
};

pub struct Gain;

impl Plugin for Gain {
    const INFO: PluginInfo = PluginInfo::effect(
        "My Gain",
        class_id_from_uuid("5b1e8a52-7c0d-4f39-9a86-2f4f7d10c3e7"),
    )
    .vendor("My Company");

    fn new() -> Self {
        Gain
    }

    fn params() -> Vec<ParamInfo> {
        vec![ParamInfo::continuous("gain", "Gain", -60.0, 12.0, 0.0).unit("dB")]
    }

    fn prepare(&mut self, _setup: &Setup, _layout: &Layout) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let gain = 10f64.powf(ctx.param(0).value() / 20.0) as f32;
        for channel in ctx.channels_mut() {
            for sample in channel {
                *sample *= gain;
            }
        }
    }
}

export_vst3!(Gain);

#[test]
fn the_plugin_is_valid() {
    assert_eq!(hyperion_plugin_sdk::check_plugin::<Gain>(), Ok(()));
}
```

**Make your own UUID** for `class_id_from_uuid` (any UUID generator works). Hosts find your plug-in
by it, so two plug-ins must never share one, and it must never change after a release.

`process` runs on the audio thread. Do not allocate memory, lock or open files there; make your
buffers in `prepare`.

## 3. Build it

```text
cargo test
cargo build --release
```

`cargo test` tells you when a parameter or an id is not valid. The build writes one file to
`target/release`:

| System  | File                   |
| ------- | ---------------------- |
| Windows | `my_gain.dll`          |
| macOS   | `libmy_gain.dylib`     |
| Linux   | `libmy_gain.so`        |

## 4. Make the bundle

Hosts load a folder that ends in `.vst3`. Let your crate write it: put this in
`examples/bundle.rs`:

```rust,no_run
# mod my_gain {
#     use hyperion_plugin_sdk::*;
#     pub struct Gain;
#     impl Plugin for Gain {
#         const INFO: PluginInfo = PluginInfo::effect("My Gain", class_id(1, 2, 3, 4));
#         fn new() -> Self { Gain }
#         fn params() -> Vec<ParamInfo> { Vec::new() }
#         fn prepare(&mut self, _: &Setup, _: &Layout) {}
#         fn process(&mut self, _: &mut ProcessContext<'_>) {}
#     }
# }
use hyperion_plugin_sdk::bundle::{Bundle, BundleError};
use hyperion_plugin_sdk::{Plugin, module_info::ModuleRecord};
use my_gain::Gain;

fn main() -> Result<(), BundleError> {
    let info = Gain::INFO;
    let mut bundle = Bundle::new(info.name, info.version)?
        .identifier("com.example.my-gain")
        .module_info(ModuleRecord::for_classes(info.name, info.version, &[info]));
    for file in std::env::args().skip(1) {
        bundle = bundle.binary_file(file)?;
    }
    println!("{}", bundle.write("dist")?.display());
    Ok(())
}
```

Then run it with the file from step 3:

```text
cargo run --release --example bundle -- target/release/my_gain.dll
```

You get `dist/My Gain.vst3`. You can give files for several systems at once; they all go into the
same bundle.

On a Mac, one bundle for Intel and Apple silicon takes two builds:

```text
rustup target add x86_64-apple-darwin aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
cargo build --release --target aarch64-apple-darwin
cargo run --release --example bundle -- target/x86_64-apple-darwin/release/libmy_gain.dylib target/aarch64-apple-darwin/release/libmy_gain.dylib
codesign --force --sign - "dist/My Gain.vst3"
```

The last line signs the bundle for your own computer. It needs no certificate.

## 5. Copy it to your plug-in folder

| System  | Folder                                              |
| ------- | --------------------------------------------------- |
| Windows | `C:\Program Files\Common Files\VST3`                |
| macOS   | `~/Library/Audio/Plug-Ins/VST3`                     |
| Linux   | `~/.vst3`                                           |

Copy the whole `My Gain.vst3` folder, start your host and scan for new plug-ins.

## 6. Shipping your plug-in

- **Name it as your own.** Use your own company name in `.vendor(…)`, your own class id and your
  own bundle identifier. Never ship the names or ids of this guide or of the SDK examples.
- **Give credit.** Write "Hyperion Engine by Feo Matif" in the credits, the about box, the manual
  or the licence notices of your plug-in. Only holders of a Standard or Pro Commercial Licence may
  leave it out. `LICENSE.md` says which tier is yours.
- **Include the third-party texts.** Your plug-in contains the parts listed in
  `THIRD-PARTY-LICENSES.txt` of the SDK. Ship that file with your plug-in (in the installer, the
  download or the manual) and add the texts of the other crates you use. This holds in every tier.
- **Name the format correctly.** Read Steinberg's
  [VST usage guidelines](https://steinbergmedia.github.io/vst3_dev_portal/pages/VST+3+Licensing/Usage+guidelines.html)
  before you write "VST" in your product text, and do not put it in the name of your plug-in or
  company.
- **Sign it.** On other people's computers macOS wants a plug-in that is signed with a Developer ID
  and notarised by Apple; the `codesign` line of step 4 is only for your own computer. On Windows a
  signature is optional.

## Where to go next

- **Instruments, delays, saved data:** the `hyperion_sdk_synth` and `hyperion_sdk_effects` examples
  of the SDK.
- **Your own window:** the `hyperion_sdk_window` example, with a slider, keys and a level meter.
- **Changes during a block:** `ctx.param(0).segments(ctx.frames())` splits a block where automation
  moves a parameter.

The API is young and may still change. To keep a project building, pin the SDK with
`rev = "…"` in `Cargo.toml` and update it when you want to.

<picture><source media="(prefers-color-scheme: dark)" srcset="../../../assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM_negative.svg"><img src="../../../assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM.svg" alt="VST Compatible logo" width="80"></picture>

VST is a registered trademark of Steinberg Media Technologies GmbH.
