//! Linux `libasound` calls through the `alsa` crate's safe API: PCM hints, the card list, PCM
//! probes and stream opening. Nothing here runs on the device thread.

use alsa::Direction;
use alsa::card;
use alsa::ctl::{Ctl, DeviceIter};
use alsa::device_name::HintIter;
use alsa::pcm::{HwParams, PCM};

use super::AlsaSystem;
use super::model::{
    self, CardEntry, CardPcm, PcmCaps, PcmDirection, PcmHint, PcmProbe, StreamPlan,
};
use super::stream::AlsaStream;
use crate::negotiate::{AlsaLimits, RateRange};
use crate::{AudioCallback, AudioIoError, AudioStream, StreamEventHandler};

/// The system `libasound`.
#[derive(Debug, Default)]
pub(super) struct SystemAlsa {
    _private: (),
}

impl SystemAlsa {
    pub(super) fn new() -> Self {
        Self::default()
    }
}

/// An `alsa` crate error as a backend error.
pub(super) fn alsa_error(what: &str, err: &alsa::Error) -> AudioIoError {
    AudioIoError::Backend {
        code: i64::from(err.errno()),
        message: format!("ALSA {what}: {err}"),
    }
}

/// `snd_device_name_hint(-1, "pcm")`.
fn read_hints() -> Vec<PcmHint> {
    let Ok(hints) = HintIter::new_str(None, "pcm") else {
        return Vec::new();
    };
    hints
        .filter_map(|hint| {
            Some(PcmHint {
                name: hint.name?,
                description: hint.desc.unwrap_or_default(),
                direction: hint.direction.map(|d| match d {
                    Direction::Capture => PcmDirection::Input,
                    Direction::Playback => PcmDirection::Output,
                }),
            })
        })
        .collect()
}

/// The control handle and id of every card present.
fn cards() -> impl Iterator<Item = (Ctl, String, String)> {
    card::Iter::new().filter_map(|card| {
        let card = card.ok()?;
        let ctl = Ctl::from_card(&card, false).ok()?;
        let info = ctl.card_info().ok()?;
        let id = info.get_id().ok()?.to_owned();
        let name = info.get_name().unwrap_or(&id).to_owned();
        Some((ctl, id, name))
    })
}

/// Every card with its PCM devices.
fn read_cards() -> Vec<CardEntry> {
    cards()
        .map(|(ctl, id, name)| {
            let devices = DeviceIter::new(&ctl)
                .filter_map(|device| {
                    let device = u32::try_from(device).ok()?;
                    let playback = ctl.pcm_info(device, 0, Direction::Playback).ok();
                    let capture = ctl.pcm_info(device, 0, Direction::Capture).ok();
                    let name = playback
                        .as_ref()
                        .or(capture.as_ref())
                        .and_then(|info| info.get_name().ok().map(str::to_owned))
                        .unwrap_or_else(|| format!("Device {device}"));
                    Some(CardPcm {
                        device,
                        name,
                        playback: playback.is_some(),
                        capture: capture.is_some(),
                    })
                })
                .collect();
            CardEntry { id, name, devices }
        })
        .collect()
}

fn frames(value: alsa::pcm::Frames) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// Limits of one direction of a PCM, read on a non-blocking handle that is closed again.
fn probe(pcm: &str, input: bool) -> PcmProbe {
    let direction = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };
    // `PCM::new` panics on an interior NUL.
    if pcm.contains('\0') {
        return PcmProbe::Unavailable;
    }
    let handle = match PCM::new(pcm, direction, true) {
        Ok(handle) => handle,
        Err(err) if err.errno() == model::errno::EBUSY => return PcmProbe::Busy,
        Err(_) => return PcmProbe::Unavailable,
    };
    let Ok(hw) = HwParams::any(&handle) else {
        return PcmProbe::Unavailable;
    };
    let read = || -> Result<PcmCaps, alsa::Error> {
        let channel = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
        Ok(PcmCaps {
            channels_min: channel(hw.get_channels_min()?),
            channels_max: channel(hw.get_channels_max()?),
            rates: RateRange {
                min: hw.get_rate_min()?,
                max: hw.get_rate_max()?,
            },
            limits: AlsaLimits {
                period_min: frames(hw.get_period_size_min()?),
                period_max: frames(hw.get_period_size_max()?),
                periods_min: hw.get_periods_min()?,
                periods_max: hw.get_periods_max()?,
                buffer_max: frames(hw.get_buffer_size_max()?),
            },
        })
    };
    read().map_or(PcmProbe::Unavailable, PcmProbe::Ready)
}

impl AlsaSystem for SystemAlsa {
    fn hints(&self) -> Result<Vec<PcmHint>, AudioIoError> {
        Ok(model::pcm_list(read_hints(), &read_cards()))
    }

    fn caps(&self, pcm: &str, input: bool) -> PcmProbe {
        probe(pcm, input)
    }

    fn card_ids(&self) -> Result<Vec<String>, AudioIoError> {
        Ok(cards().map(|(_, id, _)| id).collect())
    }

    fn open_stream(
        &self,
        plan: &StreamPlan,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        Ok(Box::new(AlsaStream::open(plan, callback, events)?))
    }
}
