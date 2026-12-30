<p align="center">
<a href="https://hyperiondaw.com/engine"><img src="assets/media/banner.svg" alt="Hyperion Engine: real-time audio engine and VST 3 plug-in SDK in Rust, with a moving waveform" width="100%"></a>
</p>

<h1 align="center">Hyperion Engine: real-time audio engine and VST® 3 plug-in SDK in Rust</h1>

<p align="center">
<b>Build a DAW, a plug-in host, a game, a music tool or your own plug-in on the engine developed for
<a href="https://hyperiondaw.com">HyperION DAW</a>.</b><br>
Lock-free audio graph · WASAPI, CoreAudio and ALSA · MIDI 1.0 and 2.0 · audio files · SIMD DSP · VST3 and CLAP hosting · plug-in SDK
</p>

<p align="center">
<a href="https://github.com/HyperionDAW/hyperion-audio-engine/actions/workflows/ci.yml"><img src="https://github.com/HyperionDAW/hyperion-audio-engine/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
<a href="LICENSE.md"><img src="https://img.shields.io/badge/licence-source--available-8b5cf6" alt="Licence: Hyperion Engine Licence 1.0, source-available"></a>
<a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.97%2B-e8743b" alt="Rust 1.97 or newer"></a>
<a href="#platform-support"><img src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-22b8cf" alt="Platforms: Windows, macOS and Linux"></a>
<a href="#licence-and-pricing"><img src="https://img.shields.io/badge/free-up%20to%20%2410k%20annual%20revenue-34d399" alt="Free up to 10,000 US dollars of annual revenue"></a>
</p>

<p align="center">
<a href="#quick-start"><b>Quick start</b></a> ·
<a href="#write-your-own-plug-in"><b>Plug-in SDK</b></a> ·
<a href="#crates"><b>Crates</b></a> ·
<a href="#platform-support"><b>Platforms</b></a> ·
<a href="#licence-and-pricing"><b>Licence and pricing</b></a> ·
<a href="#faq"><b>FAQ</b></a> ·
<a href="https://hyperiondaw.com/engine"><b>Website</b></a> ·
<a href="https://hyperiondaw.com/tr/engine"><b>Türkçe</b></a>
</p>

<p align="center">
<a href="#steinberg-trademarks"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM_negative.svg"><img src="assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM.svg" alt="VST Compatible logo" width="80"></picture></a>
</p>

> [!NOTE]
> **Source-available, not open source.** You may read, use, change and ship Hyperion Engine, also in
> closed-source and commercial products, under the [Hyperion Engine Licence 1.0](LICENSE.md). It is
> free up to US$10,000 annual revenue; above that a low-cost commercial licence is needed.
> See [Licence and pricing](#licence-and-pricing).

<p align="center">
<a href="https://hyperiondaw.com/engine#film"><img src="assets/media/film.webp" alt="Scene from the Hyperion Engine film: sound flows through a 3D audio graph" width="100%"></a><br>
<a href="https://hyperiondaw.com/engine#film"><b>▶ Watch the film</b></a> (58 seconds, with sound; the music was made with the engine itself)
</p>

## What is Hyperion Engine?

Hyperion Engine is the real-time audio engine developed for [HyperION DAW](https://hyperiondaw.com),
published as a set of Rust crates. Take the whole engine or only the crate you need. It covers the
parts of an audio application that must run on a real-time thread, and the parts around them:

| You want to | Start with |
|---|---|
| play and record through real audio hardware | [`hyperion-audio-io`](crates/hyperion-audio-io) |
| run effects and instruments in a graph with delay compensation | [`hyperion-graph`](crates/hyperion-graph) |
| have a session with tracks, mixer, automation, recording and export | [`hyperion-engine`](crates/hyperion-engine) |
| load VST3, CLAP, LV2 or Audio Unit plug-ins | [`hyperion-plugin-host`](crates/hyperion-plugin-host) |
| **write your own VST3 plug-in** | [`hyperion-plugin-sdk`](crates/hyperion-plugin-sdk) |
| read and write WAV, FLAC, MP3, Ogg, Opus and more | [`hyperion-audio-file`](crates/hyperion-audio-file) |
| talk to MIDI keyboards, clocks and control surfaces | [`hyperion-midi`](crates/hyperion-midi) and [`hyperion-midi-io`](crates/hyperion-midi-io) |

## Highlights

### A graph that keeps every path in time

<p align="center"><img src="assets/media/graph.svg" alt="Animated audio graph: three paths with different latency are delayed to match and meet at the master at the same moment" width="100%"></p>

You connect processors; the engine compiles them into a plan. It rejects cycles, reuses buffers,
delays the faster paths so that everything arrives together (plug-in delay compensation), and runs
independent branches in parallel. Parallel execution gives bit-identical output to serial execution
for any thread count.

### An audio thread that never waits for your interface

<p align="center"><img src="assets/media/threads.svg" alt="Animated diagram: the control thread sends a new plan through a lock-free queue, the audio thread takes it at the next block and sends the old one back to be freed" width="100%"></p>

Edits are prepared on your thread and handed over through lock-free queues at the start of a block.
Old data travels back and is freed away from the audio thread. Everything reachable from the
engine's device callback is allocation-free, lock-free and panic-free, and the repository has the
tools to prove it in your own tests: an allocation-checking allocator and optional `loom` model
checking.

### A broken plug-in does not take your program down

<p align="center"><img src="assets/media/scan.svg" alt="Animated diagram: plug-ins are scanned in a separate process; a crashing plug-in ends only that process and goes to quarantine" width="100%"></p>

Plug-ins are scanned in a separate program with a watchdog. One that crashes or hangs goes to
quarantine and the scan continues. A crash shield guards the calls into loaded plug-ins, and on
Windows a plug-in can run in its own process (feature `sandbox`).

### A plug-in SDK in the same repository

<p align="center"><img src="assets/media/sdk.svg" alt="Animated workflow: a gain effect in Rust is built with cargo, written as a VST3 bundle and loaded in a host" width="100%"></p>

Write an effect or an instrument as one Rust type. The SDK does the VST3 format, automation, saved
state, soft bypass, latency reporting and the bundle for Windows, macOS and Linux.
[Go to the example](#write-your-own-plug-in).

### And the rest

- **Low-level device I/O.** WASAPI (exclusive, shared and low-latency shared) on Windows, CoreAudio
  on macOS, ALSA on Linux, and null and fake devices for tests and offline rendering.
- **MIDI 1.0 and MIDI 2.0.** Universal MIDI Packets with 1.0 ↔ 2.0 translation, MPE, Standard MIDI
  Files, MIDI clock, MTC, MMC, MIDI Learn, Mackie Control and HUI.
- **Audio files.** WAV/BWF/RF64/W64, AIFF, FLAC, MP3, Ogg Vorbis and Opus; AAC/M4A through the
  codecs of Windows and macOS; disk streaming, sample-rate conversion, dither, EBU R128 loudness and
  a memory-mapped peak cache for waveforms.
- **SIMD DSP.** Filters, FFT, convolution, oversampling, resampling, reverb, loudness with true peak,
  time-stretching and analysis. SIMD kernels are tested for bit-equality against scalar code.
- **Hosting.** VST3 and CLAP on all three systems, LV2 on Linux, Audio Units on macOS, and ARA 2.

## Built with Hyperion Engine

<p align="center"><a href="https://hyperiondaw.com"><img src="assets/media/hyperion-daw.webp" alt="HyperION DAW 2.0: arrangement, mixer and control room of a music project, running on Hyperion Engine" width="100%"></a></p>

[**HyperION DAW**](https://hyperiondaw.com) is the music studio this engine was made for: arrangement,
mixer, piano roll, plug-in hosting, recording and export all run on the crates in this repository.
The DAW's own interface and stock plug-ins are not part of the engine.

## Architecture

```mermaid
graph TD
    APP["Your application<br/>(DAW, host, game, tool)"] --> ENGINE["hyperion-engine<br/>transport, mixer, automation,<br/>clips, recording, render"]
    APP --> PH["hyperion-plugin-host<br/>VST3, CLAP, LV2, AU, ARA 2"]
    APP --> MIDIIO["hyperion-midi-io<br/>MIDI device backends"]
    PH -. "spawns" .-> SCAN["hyperion-plugin-scanner<br/>out-of-process scan worker"]

    ENGINE --> GRAPH["hyperion-graph<br/>compile, PDC, parallel run,<br/>lock-free plan swap"]
    ENGINE --> AIO["hyperion-audio-io<br/>WASAPI, CoreAudio, ALSA, null"]
    ENGINE --> AFILE["hyperion-audio-file<br/>decode, encode, stream, SRC"]
    ENGINE --> MIDI["hyperion-midi<br/>MIDI 1.0/2.0, MPE, SMF, sync"]
    ENGINE --> DSP["hyperion-dsp<br/>SIMD DSP and analysis"]
    MIDIIO --> MIDI

    GRAPH --> RT["hyperion-rt<br/>real-time infrastructure"]
    AIO --> RT
    AFILE --> DSP
    MIDI --> RT
    PH --> RT
    GRAPH --> CORE["hyperion-core<br/>buffers, events, Processor trait"]
    DSP --> CORE
    AIO --> CORE
    AFILE --> COMPAT["hyperion-compat<br/>older project and preset data"]
    MIDI --> COMPAT
    PH --> COMPAT
    YOURS["Your plug-in"] --> SDK["hyperion-plugin-sdk<br/>write plug-ins, export VST3"]
```

`hyperion-core`, `hyperion-rt`, `hyperion-compat` and `hyperion-plugin-sdk` build on no other
crate of the engine (the SDK uses two of them in its tests). The rest build on `hyperion-core`
and, except `hyperion-dsp`, on `hyperion-rt`. The diagram leaves out some direct links.

## Crates

| Crate | What it does |
|---|---|
| [`hyperion-core`](crates/hyperion-core) | Core vocabulary: planar 64-byte-aligned audio buffers and views, buses, sample-accurate events, parameters, time, transport and the `Processor` trait. No dependencies. |
| [`hyperion-rt`](crates/hyperion-rt) | Real-time infrastructure: wait-free SPSC queue, triple buffer, atomic floats, deferred deallocation, allocation guard, denormal control, real-time thread promotion, host clock, worker pool. |
| [`hyperion-dsp`](crates/hyperion-dsp) | SIMD DSP primitives: filters, FFT, convolution, oversampling, resampling, dynamics, metering, time-stretching and audio analysis. |
| [`hyperion-graph`](crates/hyperion-graph) | Real-time processing graph: compilation, plug-in delay compensation, buffer reuse, parallel scheduling, lock-free plan swap. |
| [`hyperion-engine`](crates/hyperion-engine) | The engine: transport, tempo map, mixer, automation, clip and pattern playback, recording, clip launching, looper, offline render, engine↔UI protocol. |
| [`hyperion-audio-io`](crates/hyperion-audio-io) | Audio device backends: WASAPI, CoreAudio, ALSA, null and fake devices; device manager and watchdog. |
| [`hyperion-audio-file`](crates/hyperion-audio-file) | Audio file decode/encode, metadata, disk streaming, sample-rate conversion, dither, loudness, peak cache. |
| [`hyperion-midi`](crates/hyperion-midi) | MIDI model: MIDI 1.0 parsing, UMP / MIDI 2.0, MPE, Standard MIDI Files, MIDI effects, clock/MTC/SPP/MMC sync, MIDI Learn, control surfaces. |
| [`hyperion-midi-io`](crates/hyperion-midi-io) | MIDI device backends: Windows MIDI Services, WinMM, CoreMIDI, ALSA sequencer, virtual ports. |
| [`hyperion-plugin-host`](crates/hyperion-plugin-host) | Plug-in hosting: VST3, CLAP, LV2, AU, ARA 2; scanning, editors, presets, crash shield. |
| [`hyperion-plugin-scanner`](crates/hyperion-plugin-scanner) | Out-of-process plug-in scanner binary: a crashing or hanging plug-in never takes down the host. |
| [`hyperion-compat`](crates/hyperion-compat) | Compatibility layer: readers and writers for project and preset data from earlier Hyperion versions. |
| [`hyperion-plugin-sdk`](crates/hyperion-plugin-sdk) | Plug-in SDK: write audio effects and instruments in Rust and export them as VST3. |

13 crates in total.

## Features by crate

Open a crate to see what is in it.

<details>
<summary><b>hyperion-core</b>: buffers, events, the Processor trait</summary>

- `AudioBuffer`: planar `f32` storage, 64-byte aligned, with `AudioView` / `AudioViewMut` views
  (`channel`, `channel_mut`, `fill`, `clear`, `copy_from`, `mix_from`, `scale`, `scale_ramp`,
  `split_at`, `slice_mut`).
- Sample-accurate events: notes, MIDI 1.0 and MIDI 2.0 messages, parameter changes.
- The `Processor` trait: `prepare`, `process`, `reset`, `release`, latency and tail reporting,
  silence reporting through `ProcessStatus`.
- Buses, parameters, musical and sample time, transport state.

</details>

<details>
<summary><b>hyperion-rt</b>: real-time infrastructure</summary>

- Wait-free single-producer/single-consumer queue, triple buffer, `AtomicF32` / `AtomicF64`.
- Deferred deallocation (a collector that frees memory off the real-time thread).
- An allocation-checking global allocator and a checked mutex to catch real-time violations in
  tests.
- Flush-to-zero / denormals-are-zero control on x86-64 and AArch64.
- Real-time thread promotion: MMCSS "Pro Audio" on Windows; time-constraint threads on macOS;
  `SCHED_FIFO`, then rtkit, then `nice` on Linux.
- Host clock in nanoseconds (QueryPerformanceCounter, `mach_absolute_time`, `CLOCK_MONOTONIC`).
- Real-time worker pool, address-based waiting (WaitOnAddress, futex, ulock), real-time log ring,
  memory prefaulting, CPU load measurement and a task manager.
- Optional model checking of the lock-free algorithms with `loom`.

</details>

<details>
<summary><b>hyperion-dsp</b>: SIMD DSP and analysis</summary>

- Works on plain slices; every processor is real-time safe after construction.
- SIMD kernels (via `fearless_simd`) with scalar reference implementations, tested for
  bit-equality.
- Filters: biquads, topology-preserving state-variable filter, Linkwitz-Riley 4th order crossovers,
  DC blocker.
- FFT-based spectral processing (`realfft`), convolution, Hilbert transform, oversampling.
- Kaiser-windowed sinc resampling, interpolation, delay lines, smoothing, panning, modulation.
- Reverb (Freeverb tunings), vocoder, WSOLA time-stretching; optional high-quality time-stretch and
  pitch-shift with Signalsmith Stretch (feature `stretch-hq`).
- Loudness meter with K-weighting, gating, loudness range (LRA) and 4× oversampled true peak.
- Analysis: onset detection, tempo estimation, waveform peaks, spectrum, silence detection,
  similarity features and more.
- 47 public modules (46 without the optional `stretch-hq` feature), counted from the `pub mod`
  lines in `hyperion-dsp/src/lib.rs`.
- Golden-file tests.

</details>

<details>
<summary><b>hyperion-graph</b>: audio graph</summary>

- `GraphModel` → compiled `GraphPlan`: topological order (Kahn), cycle rejection, buffer reuse,
  fixed summing order.
- Plug-in delay compensation: delay lines are inserted where paths with different latency merge,
  and the total latency is reported.
- Executor with no allocation or locks. With parallel execution, the audio thread waits for its
  helper threads at the end of a run: a short spin, then a park.
- `GraphController` / `GraphRuntime`: the compiled plan is swapped lock-free at the start of a
  block.
- Parallel execution on a worker pool, bit-identical to serial execution for any thread count.
- Silence tracking (sleeping nodes) and per-node timing for profiling.
- Property-based tests; optional `loom` model checking of the parallel scheduler.

</details>

<details>
<summary><b>hyperion-engine</b>: transport, mixer, recording, render</summary>

- `Engine` implements the audio callback; `EngineHandle` is the control side, with a command and
  telemetry protocol between UI and engine.
- Transport with loop, punch, pre-roll and count-in; tempo map; metronome.
- Mixer with per-track console stages that add no latency; control room with Main and Phones
  monitor routes; reference A/B in the monitor path.
- Automation with Read, Touch, Latch and Write modes; fades.
- Audio clip and MIDI clip playback; pattern step sequencer with sampler and synth voices.
- Recording; clip launching (scene × track slots in time with the transport); live looper locked
  to the transport; preview voice for auditioning files outside the transport.
- Offline render (bounce), cancellable, with progress reporting.
- Everything reachable from `Engine::run_device_block` is allocation-free, lock-free and
  panic-free.

</details>

<details>
<summary><b>hyperion-audio-io</b>: audio devices</summary>

- `AudioBackend` trait: list devices, open a stream with a `StreamConfig`, show the driver control
  panel, watch for device changes.
- `AudioStream`: start, stop, stream info, DSP load.
- Stream events: xrun, reset request, latency / buffer size / sample rate changes, device lost,
  device list and default device changes, callback panic, clock stall.
- WASAPI in exclusive, shared and low-latency shared modes (Windows).
- CoreAudio HAL IOProc (macOS), including bridging of separate input and output devices.
- ALSA (Linux): `hw`, `plughw` and `default` devices, linked streams.
- Null device (real-time, free-running or manual pacing; offline runner) and a fake device with
  fault injection for tests.
- Sample format conversion (16/24/32-bit integer), channel mapping, latency reporting, format
  negotiation, device manager with watchdog and telemetry.

</details>

<details>
<summary><b>hyperion-audio-file</b>: audio files</summary>

- Decoding: WAV, BWF, RF64, W64, AIFF, FLAC, MP3, Ogg Vorbis, Opus (libopus, feature `opus`),
  ALAC, CAF and Matroska containers through Symphonia.
- AAC / M4A through the codecs of the system: Windows Media Foundation (feature `aac-mf`, also AAC-LC
  encoding to M4A) and macOS AudioToolbox (feature `os-codecs`), both on by default. A built-in
  decoder is off by default (feature `aac`, see [Shipping a product](#shipping-a-product)). FFmpeg
  can be used as an external program; it is never linked.
- Encoding: WAV, AIFF, FLAC (16/24-bit, up to 8 channels, streaming), Ogg Vorbis (feature
  `vorbis`), Opus (feature `opus`), MP3 (dynamically loaded LAME with feature `lame`, or an external
  `lame` / FFmpeg program).
- Content sniffing: the file type is detected from the data, not the extension.
- Metadata: BWF, loops, cue points, tempo. Gapless trimming.
- Disk streaming, sample-rate conversion in four quality levels (Draft, Cubic, Standard, High),
  TPDF dither and quantisation.
- Memory-mapped peak cache (4 levels, from 256-frame bins, each 8 times coarser) for fast waveform drawing.
- EBU R128 loudness analysis.
- Game audio export: WAV `smpl` loops, Ogg `LOOPSTART`, presets for Godot, Unity and GameMaker.

</details>

<details>
<summary><b>hyperion-midi</b>: MIDI model and sync</summary>

- MIDI 1.0 parser with running status and SysEx.
- MIDI 2.0 Universal MIDI Packets (UMP) and MIDI 1.0 ↔ 2.0 translation; MPE.
- Standard MIDI File read and write.
- MIDI effects: arpeggiator, chord, scale, velocity, transpose, humanize.
- MIDI clock generator and follower, Song Position Pointer, MIDI Time Code, MIDI Machine Control,
  timecode.
- MIDI Learn and mapping; Mackie Control and HUI control surface protocols.

</details>

<details>
<summary><b>hyperion-midi-io</b>: MIDI devices</summary>

- Windows MIDI Services (MIDI 2.0 UMP, scheduled send, virtual ports), with WinMM as the fallback
  when the Windows MIDI Services runtime is not installed.
- CoreMIDI (macOS).
- ALSA sequencer (Linux, MIDI 1.0).
- Virtual ports.
- A lock-free timed sender: the audio thread queues MIDI clock, transport, MTC and MMC messages
  without allocating or locking, and a sender thread sends each one when it is due.
- Device set-up with an overall time limit, so a native call that hangs cannot block the caller.

</details>

<details>
<summary><b>hyperion-plugin-host</b>: VST3, CLAP, LV2, AU, ARA 2</summary>

- VST3 hosting: processor/controller split, editor embedding, `.vst3preset` state.
- CLAP hosting through `clack-host`.
- Out-of-process scanning with a watchdog and quarantine for plug-ins that crash or hang.
- Crash shield around plug-in calls: structured exception handling on Windows, signal handling on
  POSIX, stack-overflow handling.
- Preset and state handling, recovery, hosting policy, MPE profile.
- LV2 on Linux with the system's `lilv` (feature `lv2-lilv`): scan, instances, worker, state and X11
  user interfaces.
- Audio Units on macOS: component list, instances, MIDI, state, factory presets and Cocoa views.
- ARA 2: document model, playback and editor roles, and archives.
- Out-of-process hosting on Windows (feature `sandbox`).

</details>

<details>
<summary><b>hyperion-plugin-scanner</b>: safe plug-in scan</summary>

- A small binary that the host starts for each plug-in to scan. If the plug-in crashes or hangs,
  only the scanner process ends.
- Usage: `--plugin-scan-worker --plugin=<path> --format=<VST3|CLAP> --output=<file.xml>`.

</details>

<details>
<summary><b>hyperion-compat</b>: older project data</summary>

- Readers and writers for data written by earlier Hyperion versions: base64, a binary XML container,
  JSON, number and text encodings, string hashes, variant values and XML.
- Golden-file and property-based tests.

</details>

<details>
<summary><b>hyperion-plugin-sdk</b>: write VST3 plug-ins</summary>

- Effects and instruments, mono, stereo or multichannel, with side-chain inputs.
- Parameters with units, steps, lists, switches and sample-accurate automation.
- Notes with sample positions, pitch bend, pressure and MIDI controllers.
- State saving and loading, soft bypass that matches your latency.
- Your own window (`Editor`) with live signals such as level meters (`Monitor`).
- Bundles for Windows, macOS (also universal) and Linux, written by one Rust call on any system.
- Bad host calls get an error code, and a panic in your code does not take the host down.

</details>

## Quick start

The crates are not on crates.io yet; use the Git repository. Pin a `rev` or a `tag` to keep your
build stable.

```toml
[dependencies]
hyperion-core     = { git = "https://github.com/HyperionDAW/hyperion-audio-engine", tag = "v2.0.0" }
hyperion-rt       = { git = "https://github.com/HyperionDAW/hyperion-audio-engine", tag = "v2.0.0" }
hyperion-graph    = { git = "https://github.com/HyperionDAW/hyperion-audio-engine", tag = "v2.0.0" }
hyperion-audio-io = { git = "https://github.com/HyperionDAW/hyperion-audio-engine", tag = "v2.0.0" }
```

### Make a sound

A quiet 440 Hz sine into the null device: the callback runs on a real-time thread, but nothing
reaches the speakers. For real hardware, open `WasapiBackend`, CoreAudio or ALSA through the same
`AudioBackend` interface.

```rust
use std::f32::consts::TAU;
use std::time::Duration;

use hyperion_audio_io::{AudioIo, AudioStream, CallbackFn, NullBackend, StreamEvent};

fn main() {
    let rate: u32 = 48_000;
    let frames: u32 = 64;

    let backend = NullBackend::new();
    let config = backend.config(rate, frames);

    let mut phase = 0.0f32;
    let step = 440.0 * TAU / rate as f32;

    // Runs on the real-time audio thread: no allocation, no locks, no blocking.
    let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
        for i in 0..io.frames as usize {
            let sample = phase.sin() * 0.01;
            phase = (phase + step) % TAU;
            for ch in 0..io.output.num_channels() {
                io.output.channel_mut(ch)[i] = sample;
            }
        }
    });

    // Stream events (xruns, device changes, ...) arrive here.
    let events = Box::new(|event: StreamEvent| eprintln!("event: {event:?}"));

    let mut stream = backend
        .open(&config, Box::new(callback), events)
        .expect("open the null device");

    stream.start().expect("start the stream");
    std::thread::sleep(Duration::from_secs(2));
    let _ = stream.stop();

    println!("{} Hz, {} frames", stream.info().sample_rate, stream.info().buffer_frames);
}
```

### Build a graph

A signal goes two ways: straight to the output, and through an effect with 32 samples of latency.
The graph delays the direct path, so both arrive together.

<details>
<summary><b>Show the program</b> (one file, no audio device needed)</summary>

```rust
use hyperion_core::{
    AudioBuffer, BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
    TransportInfo,
};
use hyperion_graph::{AudioConnection, GraphConfig, GraphIo, NodeSpec, graph};
use hyperion_rt::Collector;

/// Delays its input and reports the delay as latency, like a look-ahead limiter.
struct LookAhead {
    frames: usize,
    line: Vec<Vec<f32>>,
}

impl Processor for LookAhead {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.line = vec![vec![0.0; self.frames]; info.layout.main_channels()];
        Ok(())
    }

    // Audio thread: no allocation, no locks.
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for (ch, line) in self.line.iter_mut().enumerate() {
            for sample in &mut ctx.main.channel_mut(ch)[..ctx.frames as usize] {
                line.rotate_left(1);
                std::mem::swap(sample, &mut line[self.frames - 1]);
            }
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.frames as u32
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `control` stays on your thread, `audio` goes to the audio callback.
    let mut collector = Collector::new();
    let (mut control, mut audio) = graph(GraphConfig::new(48_000.0, 256), &collector.handle())?;

    // One input, two paths: one direct, one through an effect with 32 samples of latency.
    let input = control.add_audio_input(0, 2)?;
    let output = control.add_audio_output(0, 2)?;
    let effect = control.add_processor(
        NodeSpec::new("look-ahead", BusLayout::stereo_effect()),
        Box::new(LookAhead { frames: 32, line: Vec::new() }),
    )?;
    control.connect(AudioConnection::main(input, output).gain(0.5))?;
    control.connect(AudioConnection::main(input, effect))?;
    control.connect(AudioConnection::main(effect, output).gain(0.5))?;
    control.commit()?; // compiles the plan; the audio side takes it at the next block

    // One block with a single click at sample 0.
    let mut dry = AudioBuffer::new(2, 256);
    let mut mix = AudioBuffer::new(2, 256);
    dry.channel_mut(0)[0] = 1.0;
    dry.channel_mut(1)[0] = 1.0;
    audio.process(&mut GraphIo {
        frames: 256,
        audio_in: &[dry.view()],
        audio_out: &mut [mix.view_mut()],
        events_in: &[],
        events_out: &mut [],
        transport: &TransportInfo::default(),
    });

    // Both paths arrive together: one click of 1.0 at sample 32, not two of 0.5.
    let peak = mix.channel(0).iter().position(|s| *s == 1.0);
    println!("latency {} samples, click at {peak:?}", control.latency().total);
    collector.collect(); // frees replaced plans, never on the audio thread
    Ok(())
}
```

It prints `latency 32 samples, click at Some(32)`.

</details>

### Write your own plug-in

A complete VST3 gain effect. This is all the code:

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
```

**[Your first plug-in](crates/hyperion-plugin-sdk/docs/first-plugin.md)** goes from an empty folder to
a plug-in in your host in six short steps. The
[SDK page](crates/hyperion-plugin-sdk) lists what it does and what it cannot do yet, and has four
examples: effects, a 16-voice synth, an effect with its own window, and a tool that writes bundles.
The SDK is young and its API may still change. It exports VST3 with 32-bit audio, and plug-in windows are tested on Windows
and experimental on macOS and Linux.

### Run the examples

```sh
git clone https://github.com/HyperionDAW/hyperion-audio-engine
cd hyperion-audio-engine
cargo run -p hyperion-audio-io --example null_play      # null device, prints timing statistics
cargo run -p hyperion-audio-io --example wasapi_list    # Windows: list audio devices
cargo run -p hyperion-midi-io  --example list_ports     # list MIDI ports
cargo build -p hyperion-plugin-sdk --examples           # the example plug-ins
```

## Platform support

| Area | Windows | macOS | Linux |
|---|---|---|---|
| Audio I/O | WASAPI (exclusive, shared, low-latency shared) | CoreAudio HAL | ALSA (`hw`, `plughw`, `default`) |
| Audio I/O, not yet available | — | — | JACK and PipeWire: placeholders only, they list no devices |
| MIDI I/O | Windows MIDI Services (MIDI 2.0, needs the runtime), WinMM fallback | CoreMIDI | ALSA sequencer (MIDI 1.0; unit-tested, not yet tested against a real sequencer) |
| Plug-in hosting | VST3, CLAP; hosting in a separate process (feature `sandbox`) | VST3, CLAP, Audio Units | VST3, CLAP; LV2 (feature `lv2-lilv`, needs system `lilv`) |
| ARA 2 | Yes | Yes | — |
| Plug-in SDK | VST3 effects, instruments and windows | VST3 effects and instruments; windows experimental | VST3 effects and instruments; windows experimental |
| Real-time threads | MMCSS "Pro Audio" | Time-constraint threads | `SCHED_FIFO` → rtkit → `nice` |
| AAC / M4A | Media Foundation | AudioToolbox | external FFmpeg program |

Android / AAudio and iOS are not implemented. The null and fake devices work on every platform.

Notes:

- The repository's Cargo configuration builds Windows and Linux x86-64 for `x86-64-v2` CPUs
  (SSE4.2 / POPCNT). Hot DSP paths select AVX2 / AVX-512 at run time.
- On Linux, the ALSA backend needs the ALSA development package (`libasound`) at build time; it is
  linked dynamically.

## Cargo features

| Crate | Feature | What it enables |
|---|---|---|
| `hyperion-audio-file` | `opus` | Ogg Opus decode and encode on libopus (built from source, needs CMake) |
| `hyperion-audio-file` | `vorbis` | Ogg Vorbis encoding (libvorbis) |
| `hyperion-audio-file` | `lame` | MP3 encoding through a dynamically loaded LAME library |
| `hyperion-audio-file` | `aac` | AAC-LC decoding through Symphonia. Off by default because of AAC patents |
| `hyperion-audio-file` | `aac-mf` (default) | AAC / M4A through Windows Media Foundation (Windows) |
| `hyperion-audio-file` | `os-codecs` (default) | System codecs through AudioToolbox (macOS) |
| `hyperion-dsp` | `stretch-hq` | High-quality time-stretch and pitch-shift (Signalsmith Stretch). Needs libclang to build |
| `hyperion-plugin-host` | `lv2-lilv` | LV2 scanning and hosting through the system `lilv` (Linux) |
| `hyperion-plugin-host` | `sandbox` | Out-of-process plug-in hosting (Windows) |
| `hyperion-rt`, `hyperion-graph` | `loom` | Model checking of lock-free code (tests only) |
| `hyperion-engine` | `output-capture` | Development capture of the device output (not for shipped builds) |

## Building and testing

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.97.1 with `rustfmt` and `clippy`);
`rustup` installs it automatically.

```sh
cargo build --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny check licenses bans sources   # if cargo-deny is installed
```

The workspace denies `unsafe_op_in_unsafe_fn`, undocumented `unsafe` blocks and `dbg!`, and warns on
missing docs, `unwrap` / `expect` outside tests and printing from library code. See
[CONTRIBUTING.md](CONTRIBUTING.md).

## Licence and pricing

Hyperion Engine is **source-available** under the [Hyperion Engine Licence 1.0](LICENSE.md). The
full licence text is the only binding version; this is a short summary. In Türkiye the
[Turkish text](LICENSE.tr.md) applies.

| Tier | Annual revenue (you and your affiliates) | Price |
|---|---|---|
| **Free** | up to US$10,000 | Free. Ship your product with the credit "Hyperion Engine by Feo Matif". |
| **Standard** | more than US$10,000, up to US$50,000 | US$20 per month, or US$200 once (lifetime) |
| **Pro** | more than US$50,000 | US$40 per month, or US$400 once (lifetime) |
| **Education** | students, teachers and schools, for teaching or study only | Free |

- One commercial licence covers you and your affiliates, for any number of developers, computers
  and products.
- If your revenue grows past your tier, you have 60 days to buy the licence for the new tier.
- A lifetime licence never expires and covers future versions for its tier.
- Standard and Pro licence holders may leave out the credit line.
- You may build and sell closed-source products with the engine. You may not sell the engine itself
  (or a lightly changed copy) as a competing stand-alone engine, framework, library or SDK.

Buy a commercial licence: <https://hyperiondaw.com/engine>

## FAQ

**Is Hyperion Engine open source?**
No. It is source-available. You can read, change and ship the code under the Hyperion Engine
Licence 1.0, but the licence is not OSI-approved and has paid tiers above US$10,000 annual revenue.

**Can I use it in a closed-source commercial product?**
Yes. The licence allows closed-source and commercial products. Up to US$10,000 annual revenue it is
free with a credit line; above that you need a Standard or Pro licence.

**How is "annual revenue" counted?**
It is the gross revenue of you and your affiliates, from any source, in the last 12 months, before
costs and taxes, in US dollars. For an individual it is the revenue from the work or products in
which the engine is used.

**I am a student or a teacher. Do I pay?**
No. Use for teaching or study is in the Free tier, whatever the school's revenue.

**What credit do I have to show on the Free tier?**
"Hyperion Engine by Feo Matif" in your credits, about box, documentation or licence notices. See
[CREDITS](CREDITS).

**Which platforms are supported?**
Windows, macOS and Linux. See [Platform support](#platform-support) for what is finished and what
is not available yet.

**Does it support ASIO?**
No. Steinberg licenses ASIO to each developer directly, so this repository has no ASIO code. On
Windows, use WASAPI in exclusive mode for low latency. If you have your own agreement with Steinberg,
you can add your own backend through the `AudioBackend` trait.

**Which plug-in formats can it host?**
VST3 and CLAP on Windows, macOS and Linux, LV2 on Linux, Audio Units on macOS, and ARA 2.

**Can I publish my changed version?**
Yes, if it stays under the same licence, keeps every notice and has a different name. A free public
fork is fine.

**Can I send pull requests?**
Yes. See [CONTRIBUTING.md](CONTRIBUTING.md). Contributions are licensed to the licensor under the
contributions clause (section 5) of [LICENSE.md](LICENSE.md).

**Is there a plug-in SDK?**
Yes. [`hyperion-plugin-sdk`](crates/hyperion-plugin-sdk) turns a Rust type into a VST3 effect or
instrument. Start with [Your first plug-in](crates/hyperion-plugin-sdk/docs/first-plugin.md). It has
the same licence as the engine.

**Can I use it from C or C++?**
There is no C API today. The engine and the SDK are used as Rust crates.

**Can I use only one crate?**
Yes. Each crate is a normal Cargo dependency and brings only the crates it needs.

## Contributing

Bug reports, fixes and improvements are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md)
first: it explains the code style, the checks to run, the real-time rules, and how contributions
are licensed.

## Credits and third-party notices

**Hyperion Engine by Feo Matif.** Copyright (c) 2026 Onur Muhammet Karadereli (Feo Matif).

Hyperion Engine uses third-party crates and libraries under their own licences, including
Symphonia (MPL-2.0, used unmodified), the `vst3` bindings (MIT), CLAP / `clack-host` (MIT),
Signalsmith Stretch (MIT, optional), libopus / libogg / libvorbis (BSD-3-Clause, optional), and
bindings generated from Windows MIDI Services metadata (MIT). The ARA 2 declarations are written from
the public ARA SDK API headers (Apache-2.0). See [NOTICE](NOTICE) for the list and
`THIRD-PARTY-LICENSES.txt` for the full licence texts.

### Shipping a product

- Put the licence texts of the parts you ship (`THIRD-PARTY-LICENSES.txt`) in your product or its
  documentation. This applies in every tier.
- Symphonia is under MPL-2.0: tell your users where its source code is (the link in NOTICE). If you
  change Symphonia's own files, publish those files. Your own code stays yours.
- AAC: patent licences for AAC may be needed by whoever ships an end-user product that decodes or
  encodes it. The operating system's own codec (`aac-mf`, `os-codecs`) avoids shipping a decoder of
  your own. If you turn on `aac`, check this yourself.
- If you name VST in your product, follow Steinberg's VST usage guidelines.

Plug-in format SDKs and driver SDKs are not part of Hyperion Engine; you accept their terms
yourself when you use them.

<a id="steinberg-trademarks"></a>
<picture><source media="(prefers-color-scheme: dark)" srcset="assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM_negative.svg"><img src="assets/steinberg/VST_Compatible_Logo_Steinberg_with_TM.svg" alt="VST Compatible logo" width="80"></picture>

VST is a registered trademark of Steinberg Media Technologies GmbH. ASIO is a trademark of Steinberg Media Technologies GmbH, registered in Europe and other countries.

## Links

- Hyperion Engine: <https://hyperiondaw.com/engine>
- Hyperion Engine (Türkçe): <https://hyperiondaw.com/tr/engine>
- HyperION DAW: <https://hyperiondaw.com>
- Your first plug-in: [guide](crates/hyperion-plugin-sdk/docs/first-plugin.md)
- For AI tools: [llms.txt](llms.txt)
- Licence: [LICENSE.md](LICENSE.md)
- Third-party notices: [NOTICE](NOTICE)
