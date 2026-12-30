//! Disk writer thread: turns captured chunks into committed WAV takes and collects MIDI takes.
//!
//! Per audio take: `<stem>.recording.part` is created on the first chunk, written through
//! [`hyperion_audio_file::WavEncoder`] (32-bit float, RF64 past 4 GiB), and on the take's end
//! marker the header is patched, the data flushed and `fsync`ed, the handle closed and the part
//! renamed to `<stem>.wav`. Any failure leaves no `.wav`; the part stays for recovery.
//!
//! While a take is open the writer checkpoints it after every [`CHECKPOINT_SECONDS`] of
//! recorded audio (legacy: the take writer flushes once a second): the header is patched for
//! the frames written so far and the data flushed and synced, so after a crash the part file
//! is a valid WAV that lacks at most that much audio. Checkpoints do not change the finished
//! file.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, Dither, EncoderConfig, FileFormat, Metadata, SampleEncoding, WavEncoder,
};
use hyperion_core::AudioBuffer;
use hyperion_rt::spsc::{Consumer, Producer};

use super::packet::{AudioEnd, AudioPacket, Chunk, MidiPacket};
use super::types::{RecordEvent, RecordFailure, RecordedTake};
use crate::session::TrackId;

/// Extension of a take while it is being written (legacy recovery naming).
pub const PART_EXTENSION: &str = "recording.part";

/// Recorded audio between two checkpoints of an open take, in seconds.
pub const CHECKPOINT_SECONDS: u32 = 1;

/// Packets handled per queue before the control channel is checked again.
const PACKETS_PER_ROUND: usize = 4096;

/// Control -> writer messages.
#[derive(Debug)]
pub(crate) enum Control {
    /// Where takes of `track` go.
    Target {
        track: TrackId,
        directory: PathBuf,
        name: String,
    },
    /// Finish everything and exit.
    Shutdown,
}

/// Writer -> handle results.
#[derive(Debug)]
pub(crate) enum WriterOutput {
    Event(RecordEvent),
    Midi(RawMidiTake),
    /// A take is through: whatever it gives was sent before this.
    TakeDone,
}

/// A finished MIDI take in timeline samples (converted to beats by the handle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawMidiTake {
    pub track: TrackId,
    pub damaged: bool,
    pub dropped_events: u64,
    pub runs: Vec<RawMidiRun>,
}

/// One contiguous run of a MIDI take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawMidiRun {
    pub pass: u32,
    pub start: i64,
    pub end: i64,
    pub notes: Vec<RawNote>,
    pub expressions: Vec<RawExpression>,
}

/// A captured note expression message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawExpression {
    pub timeline: i64,
    pub channel: u8,
    /// Curve target: 0 pitch, 1 pressure, 2 timbre.
    pub target: u8,
    /// Bits of the bipolar curve value (pitch in units of 4 semitones, not limited).
    pub value_bits: u32,
    /// The 1.x recorder would have kept this message.
    pub coarse: bool,
    /// The controller announced the bend range of the channel.
    pub announced: bool,
}

/// A captured note-on (`velocity > 0`) or note-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawNote {
    pub timeline: i64,
    pub channel: u8,
    pub key: u8,
    pub velocity: u8,
}

/// Fixed writer settings.
#[derive(Debug, Clone)]
pub(crate) struct WriterConfig {
    pub sample_rate: u32,
    pub min_take_frames: u64,
    pub poll: Duration,
    pub default_directory: PathBuf,
    pub encoding: super::RecordEncoding,
}

#[derive(Debug, Clone, Copy)]
struct RunInfo {
    run: u32,
    pass: u32,
    timeline_start: i64,
    file_offset: u64,
    frames: u64,
}

type Encoder = WavEncoder<BufWriter<Arc<File>>>;

struct AudioFileTake {
    track: TrackId,
    channels: u16,
    directory: PathBuf,
    stem: String,
    part: Option<PathBuf>,
    file: Option<Arc<File>>,
    encoder: Option<Encoder>,
    error: Option<String>,
    /// The failure was announced; the take is over for good.
    reported: bool,
    frames: u64,
    padded: u64,
    /// `frames` at the last checkpoint.
    checkpointed: u64,
    runs: Vec<RunInfo>,
}

struct MidiBuild {
    track: TrackId,
    runs: Vec<RawMidiRun>,
    open: bool,
}

/// The writer thread state.
pub(crate) struct Writer {
    cfg: WriterConfig,
    audio_rx: Consumer<AudioPacket>,
    midi_rx: Consumer<MidiPacket>,
    free_tx: Producer<Box<Chunk>>,
    control: Receiver<Control>,
    out: Sender<WriterOutput>,
    targets: HashMap<TrackId, (PathBuf, String)>,
    audio: HashMap<u32, AudioFileTake>,
    midi: HashMap<u32, MidiBuild>,
    silence: AudioBuffer,
    shutdown: bool,
}

impl Writer {
    pub fn new(
        cfg: WriterConfig,
        audio_rx: Consumer<AudioPacket>,
        midi_rx: Consumer<MidiPacket>,
        free_tx: Producer<Box<Chunk>>,
        control: Receiver<Control>,
        out: Sender<WriterOutput>,
    ) -> Self {
        let mut silence = AudioBuffer::new(2, 4096);
        silence.clear();
        Self {
            cfg,
            audio_rx,
            midi_rx,
            free_tx,
            control,
            out,
            targets: HashMap::new(),
            audio: HashMap::new(),
            midi: HashMap::new(),
            silence,
            shutdown: false,
        }
    }

    /// Thread body: runs until [`Control::Shutdown`] or until the handle is gone.
    pub fn run(mut self) {
        loop {
            self.drain_control();
            let busy = self.drain_packets();
            if self.shutdown {
                // Everything the audio thread queued so far, then close what is still open.
                while self.drain_packets() {}
                self.finish_all();
                return;
            }
            if !busy {
                // The writer thread waits here; it must never be an audio thread.
                hyperion_rt::no_alloc::note_blocking_call();
                match self.control.recv_timeout(self.cfg.poll) {
                    Ok(c) => self.apply(c),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => self.shutdown = true,
                }
            }
        }
    }

    fn drain_control(&mut self) {
        loop {
            match self.control.try_recv() {
                Ok(c) => self.apply(c),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.shutdown = true;
                    return;
                }
            }
        }
    }

    fn apply(&mut self, control: Control) {
        match control {
            Control::Target {
                track,
                directory,
                name,
            } => {
                self.targets.insert(track, (directory, name));
            }
            Control::Shutdown => self.shutdown = true,
        }
    }

    fn drain_packets(&mut self) -> bool {
        let mut busy = false;
        for _ in 0..PACKETS_PER_ROUND {
            let Some(packet) = self.audio_rx.pop() else {
                break;
            };
            busy = true;
            match packet {
                AudioPacket::Data(chunk) => self.audio_data(chunk),
                AudioPacket::End(end) => {
                    self.audio_end(end);
                    self.send(WriterOutput::TakeDone);
                }
            }
        }
        for _ in 0..PACKETS_PER_ROUND {
            let Some(packet) = self.midi_rx.pop() else {
                break;
            };
            busy = true;
            let ends = matches!(packet, MidiPacket::End { .. });
            self.midi_packet(packet);
            if ends {
                self.send(WriterOutput::TakeDone);
            }
        }
        busy
    }

    fn recycle(&mut self, mut chunk: Box<Chunk>) {
        chunk.frames = 0;
        let capacity = chunk.audio.capacity();
        chunk.audio.set_frames(capacity);
        // The free queue holds the whole pool, so this only fails if the pool was resized.
        drop(self.free_tx.push(chunk));
    }

    fn target(&mut self, track: TrackId) -> (PathBuf, String) {
        if !self.targets.contains_key(&track) {
            // The handle registers the target before arming; make sure it was received.
            self.drain_control();
        }
        self.targets.get(&track).cloned().unwrap_or_else(|| {
            (
                self.cfg.default_directory.clone(),
                format!("Track{}", track.0),
            )
        })
    }

    fn open_audio(&mut self, chunk: &Chunk) -> AudioFileTake {
        hyperion_rt::no_alloc::note_blocking_call();
        let (directory, name) = self.target(chunk.track);
        let mut take = AudioFileTake {
            track: chunk.track,
            channels: chunk.channels.clamp(1, 2),
            directory,
            stem: String::new(),
            part: None,
            file: None,
            encoder: None,
            error: None,
            reported: false,
            frames: 0,
            padded: 0,
            checkpointed: 0,
            runs: Vec::new(),
        };
        match create_part(&take.directory, &sanitize(&name)) {
            Ok((stem, part, file)) => {
                let file = Arc::new(file);
                let cfg = EncoderConfig {
                    format: FileFormat::Wav,
                    sample_rate: self.cfg.sample_rate,
                    channels: take.channels,
                    encoding: match self.cfg.encoding {
                        super::RecordEncoding::Float32 => SampleEncoding::Float { bits: 32 },
                        super::RecordEncoding::Pcm24 => SampleEncoding::Int { bits: 24 },
                    },
                    quality: None,
                    dither: Dither::None,
                    metadata: Metadata {
                        // Timeline sample of file frame 0.
                        bwf_time_reference: u64::try_from(chunk.timeline_start).ok(),
                        ..Metadata::default()
                    },
                };
                let sink = BufWriter::with_capacity(1 << 18, Arc::clone(&file));
                match WavEncoder::new(sink, &cfg) {
                    Ok(encoder) => {
                        take.encoder = Some(encoder);
                        take.file = Some(file);
                    }
                    Err(e) => take.error = Some(e.to_string()),
                }
                take.stem = stem;
                take.part = Some(part);
            }
            Err(e) => {
                take.error = Some(format!(
                    "cannot create a take file in {}: {e}",
                    take.directory.display()
                ));
            }
        }
        take
    }

    fn audio_data(&mut self, mut chunk: Box<Chunk>) {
        hyperion_rt::no_alloc::note_blocking_call();
        if chunk.frames == 0 {
            self.recycle(chunk);
            return;
        }
        let mut take = match self.audio.remove(&chunk.serial) {
            Some(t) => t,
            None => self.open_audio(&chunk),
        };
        if take.error.is_none() {
            let gap = match take.runs.last() {
                Some(r) if r.run == chunk.run => {
                    chunk.timeline_start - (r.timeline_start + i64::try_from(r.frames).unwrap_or(0))
                }
                _ => -1,
            };
            if gap < 0 {
                take.runs.push(RunInfo {
                    run: chunk.run,
                    pass: chunk.pass,
                    timeline_start: chunk.timeline_start,
                    file_offset: take.frames,
                    frames: 0,
                });
            } else if gap > 0 {
                // Frames the audio thread could not buffer: silence keeps the take aligned.
                let gap = u64::try_from(gap).unwrap_or(0);
                write_silence(&mut take, &mut self.silence, gap);
                take.padded += gap;
            }
            let frames = chunk.frames as usize;
            chunk.audio.set_frames(frames);
            if let Some(encoder) = take.encoder.as_mut()
                && let Err(e) = encoder.write(&chunk.audio.view())
            {
                take.error = Some(e.to_string());
            }
            advance(&mut take, u64::from(chunk.frames));
            checkpoint(
                &mut take,
                u64::from(self.cfg.sample_rate) * u64::from(CHECKPOINT_SECONDS),
            );
        }
        self.report_failure(&mut take);
        self.audio.insert(chunk.serial, take);
        self.recycle(chunk);
    }

    /// Announces a take that failed, once and at once: the user must not play on into a
    /// recording that is not there. What was written so far stays in the part file.
    fn report_failure(&mut self, take: &mut AudioFileTake) {
        if take.reported {
            return;
        }
        let Some(error) = take.error.clone() else {
            return;
        };
        take.reported = true;
        if let Some(encoder) = take.encoder.take() {
            // Best effort: a readable header for the recovery.
            drop(Box::new(encoder).finish());
        }
        take.file = None;
        self.emit(RecordEvent::Failed(RecordFailure {
            track: take.track,
            part_path: take.part.clone().filter(|p| p.exists()),
            error,
        }));
    }

    fn audio_end(&mut self, end: AudioEnd) {
        let Some(take) = self.audio.remove(&end.serial) else {
            if end.dropped_frames > 0 {
                self.emit(RecordEvent::Failed(RecordFailure {
                    track: end.track,
                    part_path: None,
                    error: format!(
                        "the disk writer fell behind: all {} frames of the take were lost",
                        end.dropped_frames
                    ),
                }));
            }
            return;
        };
        let damaged = end.damaged || end.dropped_frames > 0 || take.padded > 0;
        self.commit(take, damaged, end.dropped_frames);
    }

    fn commit(&mut self, mut take: AudioFileTake, damaged: bool, dropped_frames: u64) {
        hyperion_rt::no_alloc::note_blocking_call();
        if take.error.is_some() {
            self.report_failure(&mut take);
            return;
        }
        let encoder = take.encoder.take();
        let file = take.file.take();
        let finished = encoder.map(|e| Box::new(e).finish());
        let fail = |take: &AudioFileTake, error: String| {
            RecordEvent::Failed(RecordFailure {
                track: take.track,
                part_path: take.part.clone().filter(|p| p.exists()),
                error,
            })
        };
        let (Some(part), Some(file), Some(finished)) = (take.part.clone(), file, finished) else {
            return;
        };
        // Recorded timeline length: written frames (gaps already padded) plus the frames lost
        // before the first and after the last written chunk.
        let recorded = take.frames + dropped_frames.saturating_sub(take.padded);
        if recorded < self.cfg.min_take_frames {
            // Legacy: accidental takes of at most 128 frames are discarded.
            drop(file);
            drop(fs::remove_file(&part));
            return;
        }
        let synced = finished
            .map_err(|e| e.to_string())
            .and_then(|()| file.sync_all().map_err(|e| e.to_string()));
        drop(file);
        if let Err(error) = synced {
            let event = fail(&take, format!("cannot finish the take file: {error}"));
            self.emit(event);
            return;
        }
        let final_path = match free_final_path(&take.directory, &take.stem) {
            Ok(p) => p,
            Err(e) => {
                let event = fail(&take, format!("no free take file name: {e}"));
                self.emit(event);
                return;
            }
        };
        if let Err(e) = fs::rename(&part, &final_path) {
            let event = fail(
                &take,
                format!(
                    "cannot commit {} to {}: {e}",
                    part.display(),
                    final_path.display()
                ),
            );
            self.emit(event);
            return;
        }
        sync_directory(&take.directory);
        for run in &take.runs {
            self.emit(RecordEvent::Audio(RecordedTake {
                track: take.track,
                path: final_path.clone(),
                file_offset: run.file_offset,
                timeline_start: run.timeline_start,
                frames: run.frames,
                pass: run.pass,
                channels: take.channels,
                sample_rate: self.cfg.sample_rate,
                damaged,
                dropped_frames,
            }));
        }
    }

    fn midi_packet(&mut self, packet: MidiPacket) {
        match packet {
            MidiPacket::RunStart {
                serial,
                track,
                pass,
                timeline,
            } => {
                let build = self.midi.entry(serial).or_insert_with(|| MidiBuild {
                    track,
                    runs: Vec::new(),
                    open: false,
                });
                close_open_run(build);
                build.runs.push(RawMidiRun {
                    pass,
                    start: timeline,
                    end: timeline,
                    notes: Vec::new(),
                    expressions: Vec::new(),
                });
                build.open = true;
            }
            MidiPacket::Expression {
                serial,
                timeline,
                channel,
                target,
                value_bits,
                coarse,
                announced,
            } => {
                if let Some(build) = self.midi.get_mut(&serial)
                    && build.open
                    && let Some(run) = build.runs.last_mut()
                {
                    run.expressions.push(RawExpression {
                        timeline,
                        channel,
                        target,
                        value_bits,
                        coarse,
                        announced,
                    });
                }
            }
            MidiPacket::Note {
                serial,
                timeline,
                channel,
                key,
                velocity,
            } => {
                if let Some(build) = self.midi.get_mut(&serial)
                    && build.open
                    && let Some(run) = build.runs.last_mut()
                {
                    run.notes.push(RawNote {
                        timeline,
                        channel,
                        key,
                        velocity,
                    });
                }
            }
            MidiPacket::RunEnd { serial, timeline } => {
                if let Some(build) = self.midi.get_mut(&serial)
                    && build.open
                    && let Some(run) = build.runs.last_mut()
                {
                    run.end = timeline.max(run.start);
                    build.open = false;
                }
            }
            MidiPacket::End {
                serial,
                track,
                dropped_events,
                damaged,
            } => {
                let Some(mut build) = self.midi.remove(&serial) else {
                    if dropped_events > 0 {
                        self.emit(RecordEvent::Failed(RecordFailure {
                            track,
                            part_path: None,
                            error: format!(
                                "the MIDI queue overflowed: all {dropped_events} events of the \
                                 take were lost"
                            ),
                        }));
                    }
                    return;
                };
                let unterminated = build.open;
                close_open_run(&mut build);
                self.send(WriterOutput::Midi(RawMidiTake {
                    track: build.track,
                    damaged: damaged || dropped_events > 0 || unterminated,
                    dropped_events,
                    runs: build.runs,
                }));
            }
        }
    }

    /// Shutdown: closes every take that did not receive its end marker (tail incomplete).
    fn finish_all(&mut self) {
        let mut serials: Vec<u32> = self.audio.keys().copied().collect();
        serials.sort_unstable();
        for serial in serials {
            if let Some(take) = self.audio.remove(&serial) {
                self.commit(take, true, 0);
            }
        }
        let mut serials: Vec<u32> = self.midi.keys().copied().collect();
        serials.sort_unstable();
        for serial in serials {
            if let Some(mut build) = self.midi.remove(&serial) {
                close_open_run(&mut build);
                self.send(WriterOutput::Midi(RawMidiTake {
                    track: build.track,
                    damaged: true,
                    dropped_events: 0,
                    runs: build.runs,
                }));
            }
        }
    }

    fn emit(&self, event: RecordEvent) {
        self.send(WriterOutput::Event(event));
    }

    fn send(&self, output: WriterOutput) {
        // The handle may already be gone; nothing to report to then.
        drop(self.out.send(output));
    }
}

/// Ends an unterminated run at its last note (the run end marker never arrived).
fn close_open_run(build: &mut MidiBuild) {
    if build.open
        && let Some(run) = build.runs.last_mut()
    {
        let last = run
            .notes
            .iter()
            .map(|n| n.timeline + 1)
            .max()
            .unwrap_or(run.start);
        run.end = run.end.max(last);
    }
    build.open = false;
}

fn advance(take: &mut AudioFileTake, frames: u64) {
    take.frames += frames;
    if let Some(run) = take.runs.last_mut() {
        run.frames += frames;
    }
}

/// Makes the part file a valid WAV up to the frames written so far once `interval` frames
/// have been recorded since the last time, and syncs it to disk.
fn checkpoint(take: &mut AudioFileTake, interval: u64) {
    if take.error.is_some() || take.frames - take.checkpointed < interval.max(1) {
        return;
    }
    take.checkpointed = take.frames;
    let Some(encoder) = take.encoder.as_mut() else {
        return;
    };
    let synced = encoder
        .checkpoint()
        .map_err(|e| e.to_string())
        .and_then(|()| {
            take.file
                .as_ref()
                .map_or(Ok(()), |file| file.sync_data().map_err(|e| e.to_string()))
        });
    if let Err(e) = synced {
        take.error = Some(e);
    }
}

fn write_silence(take: &mut AudioFileTake, silence: &mut AudioBuffer, frames: u64) {
    let mut left = frames;
    while left > 0 {
        let n = usize::try_from(left)
            .unwrap_or(usize::MAX)
            .min(silence.capacity());
        silence.set_frames(n);
        if let Some(encoder) = take.encoder.as_mut()
            && let Err(e) = encoder.write(&silence.view())
        {
            take.error = Some(e.to_string());
            return;
        }
        advance(take, n as u64);
        left -= n as u64;
    }
}

/// Longest take name in characters and in bytes. A file name may have 255 UTF-16 units on
/// Windows and 255 bytes on Linux; the take number, a free-name suffix and the part extension
/// come on top.
const NAME_CHARS: usize = 120;
const NAME_BYTES: usize = 200;

/// Replaces characters that are not valid in file names and cuts a name that is too long for
/// one; empty names become `Take`.
pub(crate) fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = cleaned.trim();
    let end = name
        .char_indices()
        .map(|(at, c)| at + c.len_utf8())
        .take(NAME_CHARS)
        .take_while(|end| *end <= NAME_BYTES)
        .last()
        .unwrap_or(0);
    let trimmed = name[..end].trim_end().trim_end_matches('.');
    if trimmed.is_empty() {
        "Take".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn part_path(directory: &Path, stem: &str) -> PathBuf {
    directory.join(format!("{stem}.{PART_EXTENSION}"))
}

fn final_path(directory: &Path, stem: &str) -> PathBuf {
    directory.join(format!("{stem}.wav"))
}

/// Creates `<name>_<n>.recording.part` with the first `n` whose part and final file are both
/// free. Returns (stem, part path, file).
fn create_part(directory: &Path, name: &str) -> io::Result<(String, PathBuf, File)> {
    fs::create_dir_all(directory)?;
    for n in 1..=99_999u32 {
        let stem = format!("{name}_{n:03}");
        if final_path(directory, &stem).exists() {
            continue;
        }
        let part = part_path(directory, &stem);
        match OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(file) => return Ok((stem, part, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every take number is in use",
    ))
}

/// The final name for `stem`, or the next free `<stem>_<k>.wav` if something else took it while
/// recording (a commit never replaces an existing file).
fn free_final_path(directory: &Path, stem: &str) -> io::Result<PathBuf> {
    let first = final_path(directory, stem);
    if !first.exists() {
        return Ok(first);
    }
    for k in 2..=9_999u32 {
        let candidate = final_path(directory, &format!("{stem}_{k}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every alternative name is in use",
    ))
}

/// Makes the rename durable where the platform needs it (best effort).
fn sync_directory(directory: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(directory) {
            drop(dir.sync_all());
        }
    }
    #[cfg(not(unix))]
    {
        // NTFS journals the rename itself; there is no directory handle to flush on Windows.
        let _ = directory;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize("Lead Vox"), "Lead Vox");
        assert_eq!(sanitize("a/b\\c:d*?"), "a_b_c_d__");
        assert_eq!(sanitize("  "), "Take");
        assert_eq!(sanitize("x..."), "x");
    }

    /// A long track name is cut for the file, on a character, also where the limit counts
    /// bytes; without the cut the file cannot be created and the take is lost.
    #[test]
    fn long_names_are_cut_to_a_file_name() {
        assert_eq!(sanitize(&"a".repeat(120)), "a".repeat(120));
        assert_eq!(sanitize(&"a".repeat(400)), "a".repeat(120));
        assert_eq!(sanitize(&"\u{11f}".repeat(400)), "\u{11f}".repeat(100));
        assert_eq!(sanitize(&"\u{1f3a4}".repeat(400)), "\u{1f3a4}".repeat(50));
        // The cut leaves no space or dot at the end.
        let spaced = format!("{}. {}", "a".repeat(118), "b".repeat(50));
        assert_eq!(sanitize(&spaced), "a".repeat(118));

        let dir =
            std::env::temp_dir().join(format!("hyperion-record-unit-long-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        for name in [
            "a".repeat(400),
            "\u{11f}".repeat(400),
            "\u{1f3a4}".repeat(400),
        ] {
            let (_, part, file) = create_part(&dir, &sanitize(&name)).unwrap();
            drop(file);
            assert!(part.exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn take_numbers_skip_existing_files() {
        let dir =
            std::env::temp_dir().join(format!("hyperion-record-unit-names-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Gtr_001.wav"), b"x").unwrap();
        let (stem, part, file) = create_part(&dir, "Gtr").unwrap();
        drop(file);
        assert_eq!(stem, "Gtr_002");
        assert!(part.ends_with("Gtr_002.recording.part"));
        let (stem3, _, file) = create_part(&dir, "Gtr").unwrap();
        drop(file);
        assert_eq!(stem3, "Gtr_003");
        assert_eq!(
            free_final_path(&dir, "Gtr_001").unwrap(),
            dir.join("Gtr_001_2.wav")
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
