# Hyperion plug-in SDK

Write an audio effect or an instrument in Rust and get a VST® 3 plug-in for Windows, macOS and
Linux. The SDK does the plug-in format; you write the parameters and the sound.

```rust
use hyperion_plugin_sdk::{
    Layout, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id_from_uuid, export_vst3,
};

struct Gain;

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
```

**Start here:** [Your first plug-in](docs/first-plugin.md) goes from an empty folder to a plug-in
in your host. `cargo doc -p hyperion-plugin-sdk --open` shows the full API.

## What it does

- **Effects and instruments**, mono, stereo or multichannel, with side-chain inputs.
- **Parameters** with units, steps, lists, on/off switches and sample-accurate automation.
- **Notes** with sample positions, pitch bend, pressure and MIDI controllers.
- **State:** saving and loading is done for you; you can add your own data with a version number.
- **Soft bypass and latency:** the dry signal is delayed to match your plug-in.
- **Your own window** (`Editor`): size, resizing, scale factor, key presses, and live signals such
  as level meters (`Monitor`).
- **Bundles** for Windows, macOS (also universal) and Linux, written by one Rust call on any
  system.
- **Safe at the border:** bad host calls get an error code, and a panic in your code does not take
  the host down. The SDK itself does not allocate or wait in `process`.

## What it cannot do yet

- VST3 is the only format.
- Audio is 32-bit; hosts convert when they use 64-bit.
- There is no drawing library: the window gives you the parent handle and you draw in it with the
  library you like. Mouse-wheel calls of the host are not passed on.
- Windows are tested on Windows. **On macOS and Linux the window part is experimental**: it
  compiles, but has not been run in a host.
- Parameters that only show a value cannot change from inside `process`. A meter works in your own
  window, not in the host's controls.
- There is one main output: no extra outputs, no note expression and no MIDI output.
- One block takes up to 256 automation points per parameter and 2048 events; the rest is dropped.
  A note-off is dropped last. Events of an empty block count towards the next block.

## Examples

| Example                | What it shows                                                 |
| ---------------------- | ------------------------------------------------------------- |
| `hyperion_sdk_effects` | a gain with automation, a delay with latency and its own data |
| `hyperion_sdk_synth`   | a small synthesiser                                           |
| `hyperion_sdk_window`  | an effect with its own window and a level meter (Windows)     |
| `hyperion_sdk_bundle`  | a tool that writes the bundle of a built plug-in              |

```text
cargo build -p hyperion-plugin-sdk --examples
```

The names, ids and vendor of the examples belong to the SDK. Use your own in your plug-ins.

## Stability

The SDK is young: the Rust API may still change between releases. The saved-state format and the
parameter ids stay the same, so projects of your users keep loading.

## Licence

Hyperion Engine by Feo Matif. Copyright (c) 2026 Onur Muhammet Karadereli (Feo Matif).

The SDK is source-available under the Hyperion Engine Licence 1.0: see [LICENSE.md](LICENSE.md)
([Türkçe](LICENSE.tr.md)) for the free tier and the paid tiers, and [NOTICE](NOTICE) for the parts
made by others. The guide has a short part on
[shipping your plug-in](docs/first-plugin.md#6-shipping-your-plug-in).

<picture><source media="(prefers-color-scheme: dark)" srcset="../../assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM_negative.svg"><img src="../../assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM.svg" alt="VST Compatible logo" width="80"></picture>

VST is a registered trademark of Steinberg Media Technologies GmbH.
