//! Channel mapping between the callback's planar channels and a device's interleaved buffers.
//! Platform independent; used by the backends whose devices hand over one or more interleaved
//! buffers per period (Core Audio's `AudioBufferList`, ALSA's interleaved ring).
//!
//! A device channel index counts across the buffers in order: with buffers of 2 and 8 channels,
//! channel 3 is the second channel of the second buffer. The copy helpers run on the audio
//! thread: no allocation, lock or panic.

use crate::{AudioIoError, ChannelInfo};

/// How a device's channels are split into interleaved buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLayout {
    buffers: Vec<u16>,
}

impl DeviceLayout {
    /// Channels per buffer, in the device's order (empty buffers are kept so indices match).
    pub fn new(channels_per_buffer: Vec<u16>) -> Self {
        Self {
            buffers: channels_per_buffer,
        }
    }

    /// One interleaved buffer of `channels` channels (ALSA).
    pub fn interleaved(channels: u16) -> Self {
        Self::new(vec![channels])
    }

    /// Channels per buffer.
    pub fn buffers(&self) -> &[u16] {
        &self.buffers
    }

    /// Device channels in total.
    pub fn channel_count(&self) -> usize {
        self.buffers.iter().map(|&c| usize::from(c)).sum()
    }

    /// Where device channel `channel` lives, or `None` past the last channel.
    pub fn locate(&self, channel: u16) -> Option<ChannelSlot> {
        let mut first = 0usize;
        for (index, &channels) in self.buffers.iter().enumerate() {
            let end = first + usize::from(channels);
            if usize::from(channel) < end {
                return Some(ChannelSlot {
                    buffer: u16::try_from(index).ok()?,
                    offset: u16::try_from(usize::from(channel) - first).ok()?,
                    stride: channels,
                });
            }
            first = end;
        }
        None
    }
}

/// One channel's place in the device buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelSlot {
    /// Buffer index.
    pub buffer: u16,
    /// Channel offset inside the buffer's frame.
    pub offset: u16,
    /// Channels per frame in that buffer.
    pub stride: u16,
}

/// Places the active channels (the stream's `input_channels` or `output_channels`, in callback
/// order) in `layout`. Fails on a channel past the device's last one or listed twice.
pub fn map_channels(
    active: &[u16],
    layout: &DeviceLayout,
) -> Result<Vec<ChannelSlot>, AudioIoError> {
    let mut slots = Vec::with_capacity(active.len());
    for (i, &channel) in active.iter().enumerate() {
        if active[..i].contains(&channel) {
            return Err(AudioIoError::InvalidConfig(format!(
                "channel {channel} is listed twice"
            )));
        }
        let slot = layout.locate(channel).ok_or_else(|| {
            AudioIoError::InvalidConfig(format!(
                "channel {channel} is past the device's {} channels",
                layout.channel_count()
            ))
        })?;
        slots.push(slot);
    }
    Ok(slots)
}

/// Name of a channel the driver leaves unnamed: "In N" / "Out N", 1-based. Core Audio, ALSA and
/// PipeWire use it; no 1.x file names these channels (1.x shipped on Windows only).
#[must_use]
pub fn unnamed_channel(index: u16, input: bool) -> String {
    let kind = if input { "In" } else { "Out" };
    format!("{kind} {}", u32::from(index) + 1)
}

/// Name of a Windows Audio (WASAPI) channel, which has no name of its own: "Input channel N" /
/// "Output channel N", 1-based, as 1.x named them. Kept for that reason only: 1.x saved an input
/// route with the port name (`leftName` / `rightName`) and a route resolves by index and name
/// together, so a 1.x project's Windows Audio inputs are found only under this exact text.
/// The 1.x files that carry these names: a 1.x project (each track's `physicalInput` ports, and
/// each input channel's route,
/// `input_channel_commands`) and saved input presets (`input_preset_commands`). Other backends
/// use [`unnamed_channel`].
#[must_use]
pub fn windows_audio_channel(index: u16, input: bool) -> String {
    let kind = if input { "Input" } else { "Output" };
    format!("{kind} channel {}", u32::from(index) + 1)
}

/// Channel descriptions: the driver's name where it gives a non-empty one, otherwise
/// [`unnamed_channel`].
pub fn channel_infos(count: usize, names: &[String], input: bool) -> Vec<ChannelInfo> {
    (0..count)
        .filter_map(|i| u16::try_from(i).ok())
        .map(|index| ChannelInfo {
            index,
            name: names
                .get(usize::from(index))
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .map_or_else(|| unnamed_channel(index, input), str::to_owned),
        })
        .collect()
}

/// Copies one planar channel into its place in an interleaved device buffer: frame `f` goes to
/// `dst[f * stride + offset]`. Copies the frames both sides have; returns how many.
pub fn interleave_into(src: &[f32], slot: ChannelSlot, dst: &mut [f32]) -> usize {
    let stride = usize::from(slot.stride);
    let offset = usize::from(slot.offset);
    if stride == 0 || offset >= stride {
        return 0;
    }
    let mut copied = 0;
    for (sample, frame) in src.iter().zip(dst.chunks_exact_mut(stride)) {
        frame[offset] = *sample;
        copied += 1;
    }
    copied
}

/// Copies one channel out of an interleaved device buffer into a planar channel. Copies the
/// frames both sides have; returns how many.
pub fn deinterleave_from(src: &[f32], slot: ChannelSlot, dst: &mut [f32]) -> usize {
    let stride = usize::from(slot.stride);
    let offset = usize::from(slot.offset);
    if stride == 0 || offset >= stride {
        return 0;
    }
    let mut copied = 0;
    for (sample, frame) in dst.iter_mut().zip(src.chunks_exact(stride)) {
        *sample = frame[offset];
        copied += 1;
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_count_across_buffers() {
        let layout = DeviceLayout::new(vec![2, 0, 8]);
        assert_eq!(layout.channel_count(), 10);
        assert_eq!(
            layout.locate(1),
            Some(ChannelSlot {
                buffer: 0,
                offset: 1,
                stride: 2
            })
        );
        assert_eq!(
            layout.locate(3),
            Some(ChannelSlot {
                buffer: 2,
                offset: 1,
                stride: 8
            })
        );
        assert_eq!(layout.locate(10), None);
        assert_eq!(DeviceLayout::interleaved(4).locate(3).unwrap().stride, 4);
    }

    #[test]
    fn mapping_rejects_unknown_and_repeated_channels() {
        let layout = DeviceLayout::new(vec![2, 2]);
        let slots = map_channels(&[3, 0], &layout).unwrap();
        assert_eq!(slots[0].buffer, 1);
        assert_eq!(slots[0].offset, 1);
        assert_eq!(slots[1].buffer, 0);
        assert!(matches!(
            map_channels(&[4], &layout),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert!(matches!(
            map_channels(&[1, 1], &layout),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert_eq!(map_channels(&[], &layout), Ok(Vec::new()));
    }

    #[test]
    fn channel_names_fall_back_to_generic_ones() {
        let names = vec!["Mic L".to_owned(), "  ".to_owned()];
        let infos = channel_infos(3, &names, true);
        let names: Vec<&str> = infos.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Mic L", "In 2", "In 3"]);
        assert_eq!(channel_infos(1, &[], false)[0].name, "Out 1");
        assert_eq!(windows_audio_channel(0, true), "Input channel 1");
        assert_eq!(windows_audio_channel(11, false), "Output channel 12");
        assert_eq!(infos[2].index, 2);
    }

    #[test]
    fn interleaving_round_trips_one_channel_in_place() {
        let slot = ChannelSlot {
            buffer: 0,
            offset: 2,
            stride: 3,
        };
        let mut device = [9.0f32; 12];
        assert_eq!(
            interleave_into(&[1.0, 2.0, 3.0, 4.0, 5.0], slot, &mut device),
            4
        );
        // Exact copies: compare the bits.
        let bits = |samples: &[f32]| samples.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
        assert_eq!(
            bits(&device),
            bits(&[9.0, 9.0, 1.0, 9.0, 9.0, 2.0, 9.0, 9.0, 3.0, 9.0, 9.0, 4.0])
        );
        let mut planar = [0.0f32; 4];
        assert_eq!(deinterleave_from(&device, slot, &mut planar), 4);
        assert_eq!(bits(&planar), bits(&[1.0, 2.0, 3.0, 4.0]));
        let bad = ChannelSlot { offset: 3, ..slot };
        assert_eq!(interleave_into(&[1.0], bad, &mut device), 0);
        assert_eq!(deinterleave_from(&device, bad, &mut planar), 0);
    }
}
