//! The sample bridge's frames: what the sandbox asks of the application
//! while a plug-in reads a streamed audio source, and what the application answers. They
//! travel on two anonymous pipes of their own (worker to host, host to worker), framed like the
//! control pipe ([`super::write_frame`], [`super::read_frame`]), not on the control pipe, which
//! carries one request at a time and is busy while the plug-in reads.

use super::{Reader, WireError, Writer};

/// Most frames one [`BridgeRequest::Read`] may ask for. The sandbox splits a longer plug-in read
/// into requests of at most this size, and the application refuses a larger one, so one answer
/// is at most `MAX_CHUNK_FRAMES * channels * 4` bytes.
pub const MAX_CHUNK_FRAMES: u32 = 16_384;

/// Most channels of a streamed source (bounds an answer and a scratch block).
pub const MAX_STREAM_CHANNELS: u32 = 64;

/// Worker to application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeRequest {
    /// Reads `frames` frames from sample `start` of `stream` on behalf of `reader`.
    Read {
        /// Matches the answer to the request.
        id: u64,
        /// The stream the source was created with.
        stream: u32,
        /// The plug-in's reader (document-wide id).
        reader: u64,
        /// First sample.
        start: i64,
        /// Frame count, at most [`MAX_CHUNK_FRAMES`].
        frames: u32,
    },
    /// The plug-in created a reader (no answer).
    ReaderOpened {
        /// The stream.
        stream: u32,
        /// The reader.
        reader: u64,
        /// Whether it asked for 64-bit samples.
        wide: bool,
    },
    /// The plug-in destroyed a reader (no answer).
    ReaderClosed {
        /// The stream.
        stream: u32,
        /// The reader.
        reader: u64,
    },
}

/// Application to worker.
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeReply {
    /// The samples, one channel after the other.
    Samples {
        /// The request's id.
        id: u64,
        /// Channel count.
        channels: u32,
        /// Frames per channel.
        frames: u32,
        /// `channels * frames` values.
        data: Vec<f32>,
    },
    /// The read failed (provider error, range, unknown stream).
    Failed {
        /// The request's id.
        id: u64,
        /// Why.
        reason: String,
    },
}

impl BridgeRequest {
    /// The frame payload.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Read {
                id,
                stream,
                reader,
                start,
                frames,
            } => {
                w.u8(1)
                    .u64(*id)
                    .u32(*stream)
                    .u64(*reader)
                    .u64(u64::from_le_bytes(start.to_le_bytes()))
                    .u32(*frames);
            }
            Self::ReaderOpened {
                stream,
                reader,
                wide,
            } => {
                w.u8(2).u32(*stream).u64(*reader).u8(u8::from(*wide));
            }
            Self::ReaderClosed { stream, reader } => {
                w.u8(3).u32(*stream).u64(*reader);
            }
        }
        w.0
    }

    /// Parses a frame payload.
    ///
    /// # Errors
    /// [`WireError`] for a malformed frame.
    pub fn decode(data: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(data);
        let message = match r.u8()? {
            1 => Self::Read {
                id: r.u64()?,
                stream: r.u32()?,
                reader: r.u64()?,
                start: i64::from_le_bytes(r.u64()?.to_le_bytes()),
                frames: r.u32()?,
            },
            2 => Self::ReaderOpened {
                stream: r.u32()?,
                reader: r.u64()?,
                wide: r.u8()? != 0,
            },
            3 => Self::ReaderClosed {
                stream: r.u32()?,
                reader: r.u64()?,
            },
            _ => return Err(WireError),
        };
        r.finish()?;
        Ok(message)
    }
}

impl BridgeReply {
    /// The frame payload.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Samples {
                id,
                channels,
                frames,
                data,
            } => {
                w.u8(1).u64(*id).u32(*channels).u32(*frames);
                w.0.reserve(data.len() * 4);
                for v in data {
                    w.0.extend_from_slice(&v.to_bits().to_le_bytes());
                }
            }
            Self::Failed { id, reason } => {
                w.u8(2).u64(*id).str(reason);
            }
        }
        w.0
    }

    /// Parses a frame payload.
    ///
    /// # Errors
    /// [`WireError`] for a malformed frame, or samples that do not fill `channels * frames`
    /// (bounded by [`MAX_CHUNK_FRAMES`] and [`MAX_STREAM_CHANNELS`]).
    pub fn decode(data: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(data);
        let message = match r.u8()? {
            1 => {
                let id = r.u64()?;
                let channels = r.u32()?;
                let frames = r.u32()?;
                if channels > MAX_STREAM_CHANNELS || frames > MAX_CHUNK_FRAMES {
                    return Err(WireError);
                }
                let n = usize::try_from(channels).map_err(|_| WireError)?
                    * usize::try_from(frames).map_err(|_| WireError)?;
                let mut values = Vec::with_capacity(n);
                for _ in 0..n {
                    values.push(f32::from_bits(r.u32()?));
                }
                Self::Samples {
                    id,
                    channels,
                    frames,
                    data: values,
                }
            }
            2 => Self::Failed {
                id: r.u64()?,
                reason: r.str()?,
            },
            _ => return Err(WireError),
        };
        r.finish()?;
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        for m in [
            BridgeRequest::Read {
                id: 9,
                stream: 2,
                reader: 77,
                start: -5,
                frames: 100,
            },
            BridgeRequest::ReaderOpened {
                stream: 1,
                reader: 3,
                wide: true,
            },
            BridgeRequest::ReaderClosed {
                stream: 1,
                reader: 3,
            },
        ] {
            assert_eq!(BridgeRequest::decode(&m.encode()).unwrap(), m);
        }
        for m in [
            BridgeReply::Samples {
                id: 4,
                channels: 2,
                frames: 3,
                data: vec![0.0, 1.0, 2.0, 3.0, 4.0, -5.5],
            },
            BridgeReply::Failed {
                id: 5,
                reason: "no".into(),
            },
        ] {
            assert_eq!(BridgeReply::decode(&m.encode()).unwrap(), m);
        }
    }

    #[test]
    fn oversized_or_short_replies_are_refused() {
        let big = BridgeReply::Samples {
            id: 1,
            channels: 1,
            frames: MAX_CHUNK_FRAMES + 1,
            data: Vec::new(),
        };
        assert!(BridgeReply::decode(&big.encode()).is_err());
        let mut short = BridgeReply::Samples {
            id: 1,
            channels: 2,
            frames: 2,
            data: vec![0.0; 4],
        }
        .encode();
        short.truncate(short.len() - 4);
        assert!(BridgeReply::decode(&short).is_err());
        assert!(BridgeRequest::decode(&[9]).is_err());
    }
}
