//! Sample conversions between device buffers and planar `f32`.
//!
//! Every function here is real-time safe: no allocation, no locks, no system calls and no panics.
//! Buffers that are too short are handled by converting what fits and zero-filling the rest.
//!
//! # Scaling
//!
//! Integer samples use one of two rules ([`Scaling`]). The values are a
//! compatibility requirement: 1.x recordings and meter readings must not shift by an LSB, so the
//! rules below are pinned bit for bit by this module's tests. With `full = 2^(bits-1)` and
//! `max = full - 1`:
//!
//! | rule | decode (int → f32) | encode (f32 → int) |
//! |------|--------------------|--------------------|
//! | [`Scaling::Wasapi`], 16/24-bit | `v / full` | `round(x · full)` clamped to `±max` |
//! | [`Scaling::Wasapi`], 32-bit | `v / full` | `trunc(clamp(x, -1, 1) · max)` |
//! | [`Scaling::Peak`], 16-bit | `v / full` | `round(x · max)` clamped to `±max` |
//! | [`Scaling::Peak`], 18/20/24/32-bit | `v / max` | `round(x · max)` clamped to `±max` |
//!
//! `round` is round-half-to-even; products are computed in `f64` and decoded values are rounded
//! once to `f32`. Non-finite input encodes as: NaN → 0, ±∞ → ±max. Floating-point device formats
//! pass through unchanged (no clamping), `f64` is rounded to the nearest `f32` on input.
//!
//! Where 1.x had no defined result we chose our own: right-justified 18/20-bit samples are
//! scaled by their own width (1.x scaled them as 24-bit, 24/36 dB too quiet), right-justified
//! containers are written sign-extended (1.x left the upper bytes untouched), big-endian floats
//! are byte-swapped and `f64` samples are supported.

use hyperion_core::{AudioView, AudioViewMut};

use crate::AudioIoError;

/// Byte order of samples in a device buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ByteOrder {
    /// Least significant byte first.
    Little,
    /// Most significant byte first.
    Big,
}

/// Sample encodings found in device buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SampleType {
    /// 16-bit two's complement in 2 bytes.
    I16,
    /// 24-bit two's complement packed in 3 bytes.
    I24,
    /// 32-bit two's complement in 4 bytes. WASAPI's left-justified 20/24-in-32 formats use this
    /// type too: the device ignores the low bits it does not have.
    I32,
    /// `bits` significant bits (16, 18, 20 or 24) right-justified and sign-extended in 4
    /// bytes.
    I32Right(u8),
    /// IEEE-754 single precision.
    F32,
    /// IEEE-754 double precision.
    F64,
}

impl SampleType {
    /// Bytes per sample in the device buffer.
    pub const fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::I32 | Self::I32Right(_) | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    /// `true` for floating-point encodings.
    pub const fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }
}

/// A sample type with its byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SampleFormat {
    /// Encoding.
    pub sample_type: SampleType,
    /// Byte order.
    pub byte_order: ByteOrder,
}

impl SampleFormat {
    /// Creates a format.
    pub const fn new(sample_type: SampleType, byte_order: ByteOrder) -> Self {
        Self {
            sample_type,
            byte_order,
        }
    }

    /// Little-endian format (all Windows devices).
    pub const fn le(sample_type: SampleType) -> Self {
        Self::new(sample_type, ByteOrder::Little)
    }

    /// Bytes per sample in the device buffer.
    pub const fn bytes_per_sample(&self) -> usize {
        self.sample_type.bytes()
    }
}

/// Integer scaling rule (see the [module documentation](self) for the formulas).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scaling {
    /// WASAPI rule: power-of-two full scale; 32-bit encodes by truncation (see the module table).
    Wasapi,
    /// Peak rule: `2^(bits-1) - 1` full scale except 16-bit input, rounding (see the module table).
    Peak,
}

/// Precomputed integer scaling constants.
#[derive(Debug, Clone, Copy, PartialEq)]
struct IntRule {
    /// Multiplier from the integer value to `f32` full scale.
    in_gain: f64,
    /// Multiplier from `f32` full scale to the integer value.
    out_scale: f64,
    /// Symmetric clamp of the scaled value.
    out_limit: f64,
    /// Truncate toward zero instead of rounding half to even.
    truncate: bool,
    /// Significant bits (sign extension of right-justified containers).
    bits: u32,
}

impl IntRule {
    /// Constants for floating-point formats (unused by their converters).
    const FLOAT: Self = Self {
        in_gain: 1.0,
        out_scale: 1.0,
        out_limit: 1.0,
        truncate: false,
        bits: 32,
    };

    fn new(sample_type: SampleType, scaling: Scaling) -> Result<Self, AudioIoError> {
        let bits: u32 = match sample_type {
            SampleType::I16 => 16,
            SampleType::I24 => 24,
            SampleType::I32 => 32,
            SampleType::I32Right(bits @ (16 | 18 | 20 | 24)) => u32::from(bits),
            SampleType::I32Right(bits) => {
                return Err(AudioIoError::InvalidConfig(format!(
                    "unsupported right-justified sample width: {bits} bits"
                )));
            }
            SampleType::F32 | SampleType::F64 => return Ok(Self::FLOAT),
        };
        let full = f64::from(1u32 << (bits - 1));
        let max = full - 1.0;
        Ok(match scaling {
            Scaling::Wasapi => Self {
                in_gain: 1.0 / full,
                out_scale: if bits == 32 { max } else { full },
                out_limit: max,
                truncate: bits == 32,
                bits,
            },
            Scaling::Peak => Self {
                in_gain: if bits == 16 { 1.0 / full } else { 1.0 / max },
                out_scale: max,
                out_limit: max,
                truncate: false,
                bits,
            },
        })
    }
}

/// Rounds half to even. Exact for `|v| < 2^51`, which covers every clamped device value.
///
/// Adding 1.5 · 2^52 moves the value into the binade where the `f64` spacing is exactly 1, so the
/// addition itself rounds to an integer under the default IEEE rounding mode; subtracting the
/// same constant is exact. Unlike `f64::round_ties_even` it never becomes a library call on
/// targets without SSE4.1, so the loops vectorize.
#[inline]
fn round_half_even(v: f64) -> f64 {
    const SHIFT: f64 = 6_755_399_441_055_744.0;
    (v + SHIFT) - SHIFT
}

/// Converts samples of one [`SampleFormat`] to and from `f32` with a [`Scaling`] rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampleCodec {
    format: SampleFormat,
    scaling: Scaling,
    rule: IntRule,
}

impl SampleCodec {
    /// Creates a codec. Fails for unsupported right-justified widths.
    pub fn new(format: SampleFormat, scaling: Scaling) -> Result<Self, AudioIoError> {
        Ok(Self {
            format,
            scaling,
            rule: IntRule::new(format.sample_type, scaling)?,
        })
    }

    /// The device format.
    pub const fn format(&self) -> SampleFormat {
        self.format
    }

    /// The scaling rule.
    pub const fn scaling(&self) -> Scaling {
        self.scaling
    }

    /// Bytes per sample in the device buffer.
    pub const fn bytes_per_sample(&self) -> usize {
        self.format.bytes_per_sample()
    }

    #[inline]
    fn int_to_f32(&self, v: i32) -> f32 {
        #[allow(clippy::cast_possible_truncation)] // rounding to f32 is the conversion
        let x = (f64::from(v) * self.rule.in_gain) as f32;
        x
    }

    #[inline]
    fn f32_to_int(&self, x: f32) -> i32 {
        let v =
            (f64::from(x) * self.rule.out_scale).clamp(-self.rule.out_limit, self.rule.out_limit);
        let v = if self.rule.truncate {
            v
        } else {
            round_half_even(v)
        };
        // In range by the clamp; NaN saturates to 0.
        #[allow(clippy::cast_possible_truncation)]
        let i = v as i32;
        i
    }

    #[inline]
    fn sign_extend(&self, raw: i32) -> i32 {
        let shift = 32 - self.rule.bits;
        raw.wrapping_shl(shift).wrapping_shr(shift)
    }

    /// Decodes one sample from the start of `bytes` (zero if `bytes` is too short).
    pub fn decode_sample(&self, bytes: &[u8]) -> f32 {
        let mut out = [0.0];
        self.decode(bytes, 0, self.bytes_per_sample(), &mut out);
        out[0]
    }

    /// Encodes one sample into the start of `bytes` (no-op if `bytes` is too short).
    pub fn encode_sample(&self, x: f32, bytes: &mut [u8]) {
        self.encode(&[x], bytes, 0, self.bytes_per_sample());
    }

    /// Decodes `dst.len()` samples that start at byte `offset` of `src` and lie `stride` bytes
    /// apart. Samples that do not fit in `src` (or all of them when `stride` is smaller than a
    /// sample) are set to 0. Returns the number of samples decoded.
    pub fn decode(&self, src: &[u8], offset: usize, stride: usize, dst: &mut [f32]) -> usize {
        let src = src.get(offset..).unwrap_or(&[]);
        let order = self.format.byte_order;
        match self.format.sample_type {
            SampleType::I16 => decode_strided::<2>(src, stride, dst, |b| {
                let v = match order {
                    ByteOrder::Little => i16::from_le_bytes(b),
                    ByteOrder::Big => i16::from_be_bytes(b),
                };
                self.int_to_f32(i32::from(v))
            }),
            SampleType::I24 => decode_strided::<3>(src, stride, dst, |[a, b, c]| {
                let raw = match order {
                    ByteOrder::Little => i32::from_le_bytes([0, a, b, c]),
                    ByteOrder::Big => i32::from_be_bytes([a, b, c, 0]),
                };
                self.int_to_f32(raw >> 8)
            }),
            SampleType::I32 => decode_strided::<4>(src, stride, dst, |b| {
                self.int_to_f32(match order {
                    ByteOrder::Little => i32::from_le_bytes(b),
                    ByteOrder::Big => i32::from_be_bytes(b),
                })
            }),
            SampleType::I32Right(_) => decode_strided::<4>(src, stride, dst, |b| {
                let raw = match order {
                    ByteOrder::Little => i32::from_le_bytes(b),
                    ByteOrder::Big => i32::from_be_bytes(b),
                };
                self.int_to_f32(self.sign_extend(raw))
            }),
            SampleType::F32 => decode_strided::<4>(src, stride, dst, |b| match order {
                ByteOrder::Little => f32::from_le_bytes(b),
                ByteOrder::Big => f32::from_be_bytes(b),
            }),
            SampleType::F64 => decode_strided::<8>(src, stride, dst, |b| {
                let v = match order {
                    ByteOrder::Little => f64::from_le_bytes(b),
                    ByteOrder::Big => f64::from_be_bytes(b),
                };
                #[allow(clippy::cast_possible_truncation)] // rounding to f32 is the conversion
                let x = v as f32;
                x
            }),
        }
    }

    /// Encodes `src` into `dst`, the first sample at byte `offset`, consecutive samples `stride`
    /// bytes apart. Bytes between samples are left untouched. Samples that do not fit are
    /// dropped. Returns the number of samples written.
    pub fn encode(&self, src: &[f32], dst: &mut [u8], offset: usize, stride: usize) -> usize {
        let Some(dst) = dst.get_mut(offset..) else {
            return 0;
        };
        let order = self.format.byte_order;
        match self.format.sample_type {
            SampleType::I16 => encode_strided::<2>(src, dst, stride, |x| {
                // The clamp keeps the value in i16 range.
                #[allow(clippy::cast_possible_truncation)]
                let v = self.f32_to_int(x) as i16;
                match order {
                    ByteOrder::Little => v.to_le_bytes(),
                    ByteOrder::Big => v.to_be_bytes(),
                }
            }),
            SampleType::I24 => encode_strided::<3>(src, dst, stride, |x| {
                let v = self.f32_to_int(x);
                match order {
                    ByteOrder::Little => {
                        let [a, b, c, _] = v.to_le_bytes();
                        [a, b, c]
                    }
                    ByteOrder::Big => {
                        let [_, a, b, c] = v.to_be_bytes();
                        [a, b, c]
                    }
                }
            }),
            SampleType::I32 | SampleType::I32Right(_) => {
                encode_strided::<4>(src, dst, stride, |x| {
                    let v = self.f32_to_int(x);
                    match order {
                        ByteOrder::Little => v.to_le_bytes(),
                        ByteOrder::Big => v.to_be_bytes(),
                    }
                })
            }
            SampleType::F32 => encode_strided::<4>(src, dst, stride, |x| match order {
                ByteOrder::Little => x.to_le_bytes(),
                ByteOrder::Big => x.to_be_bytes(),
            }),
            SampleType::F64 => encode_strided::<8>(src, dst, stride, |x| match order {
                ByteOrder::Little => f64::from(x).to_le_bytes(),
                ByteOrder::Big => f64::from(x).to_be_bytes(),
            }),
        }
    }

    /// Decodes the device channels listed in `map` from an interleaved buffer with
    /// `device_channels` samples per frame: planar channel `j` of `dst` receives device channel
    /// `map[j]` for `dst.frames()` frames. Planar channels without a valid mapping and frames
    /// missing from `src` are zero-filled.
    pub fn decode_interleaved(
        &self,
        src: &[u8],
        device_channels: usize,
        map: &[u16],
        dst: &mut AudioViewMut<'_>,
    ) {
        let bps = self.bytes_per_sample();
        let stride = device_channels.saturating_mul(bps);
        for j in 0..dst.num_channels() {
            let Some(out) = dst.get_channel_mut(j) else {
                break;
            };
            match map.get(j).map(|&ch| usize::from(ch)) {
                Some(ch) if ch < device_channels => {
                    self.decode(src, ch * bps, stride, out);
                }
                _ => out.fill(0.0),
            }
        }
    }

    /// Encodes `frames` frames into an interleaved buffer with `device_channels` samples per
    /// frame: planar channel `j` of `src` goes to device channel `map[j]`. Every other sample of
    /// those frames is set to silence, as are frames beyond `src.frames()`.
    pub fn encode_interleaved(
        &self,
        src: &AudioView<'_>,
        map: &[u16],
        device_channels: usize,
        dst: &mut [u8],
        frames: usize,
    ) {
        let bps = self.bytes_per_sample();
        let stride = device_channels.saturating_mul(bps);
        let len = frames.saturating_mul(stride).min(dst.len());
        // All-zero bytes are silence for every supported encoding.
        if let Some(region) = dst.get_mut(..len) {
            region.fill(0);
        }
        let Some(dst) = dst.get_mut(..len) else {
            return;
        };
        for (j, &ch) in map.iter().enumerate() {
            let ch = usize::from(ch);
            if ch >= device_channels {
                continue;
            }
            let Some(channel) = src.get_channel(j) else {
                break;
            };
            let n = frames.min(channel.len());
            self.encode(channel.get(..n).unwrap_or(&[]), dst, ch * bps, stride);
        }
    }
}

#[inline]
fn decode_strided<const N: usize>(
    src: &[u8],
    stride: usize,
    dst: &mut [f32],
    convert: impl Fn([u8; N]) -> f32,
) -> usize {
    let mut done = 0;
    if stride >= N {
        for (chunk, out) in src.chunks(stride).zip(dst.iter_mut()) {
            let Some(bytes) = chunk.first_chunk::<N>() else {
                break;
            };
            *out = convert(*bytes);
            done += 1;
        }
    }
    for out in dst.iter_mut().skip(done) {
        *out = 0.0;
    }
    done
}

#[inline]
fn encode_strided<const N: usize>(
    src: &[f32],
    dst: &mut [u8],
    stride: usize,
    convert: impl Fn(f32) -> [u8; N],
) -> usize {
    let mut done = 0;
    if stride >= N {
        for (chunk, &x) in dst.chunks_mut(stride).zip(src) {
            let Some(bytes) = chunk.first_chunk_mut::<N>() else {
                break;
            };
            *bytes = convert(x);
            done += 1;
        }
    }
    done
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, clippy::cast_possible_truncation)]

    use hyperion_core::AudioBuffer;

    use super::*;

    fn codec(sample_type: SampleType, order: ByteOrder, scaling: Scaling) -> SampleCodec {
        SampleCodec::new(SampleFormat::new(sample_type, order), scaling).unwrap()
    }

    fn le(sample_type: SampleType, scaling: Scaling) -> SampleCodec {
        codec(sample_type, ByteOrder::Little, scaling)
    }

    fn enc(c: &SampleCodec, x: f32) -> Vec<u8> {
        let mut bytes = vec![0xAA; c.bytes_per_sample()];
        c.encode_sample(x, &mut bytes);
        bytes
    }

    fn enc_i32(c: &SampleCodec, x: f32) -> i32 {
        let b = enc(c, x);
        match b.len() {
            2 => i32::from(i16::from_le_bytes([b[0], b[1]])),
            3 => i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8,
            _ => i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        }
    }

    #[test]
    fn half_even_rounding_matches_std() {
        let mut values = vec![
            0.5,
            1.5,
            2.5,
            -0.5,
            -1.5,
            -2.5,
            0.49999999999999994,
            32766.5,
            32767.5,
            -32767.5,
            8_388_606.5,
            1_073_741_823.5,
            2_147_483_646.5,
            -2_147_483_646.5,
            2_147_483_647.0,
            -2_147_483_647.0,
            0.0,
            -0.0,
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..100_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let unit = (seed >> 11) as f64 / (1u64 << 53) as f64;
            values.push((unit * 2.0 - 1.0) * 2_147_483_647.0);
            values.push((unit * 2.0 - 1.0) * 40_000.0);
        }
        for v in values {
            assert_eq!(round_half_even(v), v.round_ties_even(), "{v}");
        }
    }

    #[test]
    fn rejects_unsupported_right_justified_widths() {
        for bits in [0, 8, 17, 32] {
            assert!(
                SampleCodec::new(SampleFormat::le(SampleType::I32Right(bits)), Scaling::Peak)
                    .is_err()
            );
        }
        for bits in [16, 18, 20, 24] {
            assert!(
                SampleCodec::new(SampleFormat::le(SampleType::I32Right(bits)), Scaling::Peak)
                    .is_ok()
            );
        }
    }

    #[test]
    fn wasapi_i16_is_exact_and_round_trips() {
        let c = le(SampleType::I16, Scaling::Wasapi);
        for v in i16::MIN..=i16::MAX {
            let x = c.decode_sample(&v.to_le_bytes());
            assert_eq!(x.to_bits(), (f32::from(v) / 32768.0).to_bits());
            let expected = if v == i16::MIN { -32767 } else { i32::from(v) };
            assert_eq!(enc_i32(&c, x), expected, "{v}");
        }
        // round(x * 32768), half to even, clamped to ±32767.
        assert_eq!(enc_i32(&c, 1.0), 32767);
        assert_eq!(enc_i32(&c, -1.0), -32767);
        assert_eq!(enc_i32(&c, 0.5 / 32768.0), 0);
        assert_eq!(enc_i32(&c, 1.5 / 32768.0), 2);
        assert_eq!(enc_i32(&c, -2.5 / 32768.0), -2);
    }

    #[test]
    fn peak_i16_keeps_the_legacy_asymmetric_scale() {
        let c = le(SampleType::I16, Scaling::Peak);
        assert_eq!(c.decode_sample(&i16::MIN.to_le_bytes()), -1.0);
        assert_eq!(c.decode_sample(&16384i16.to_le_bytes()), 0.5);
        // Encode: round(x * 32767).
        assert_eq!(enc_i32(&c, 1.0), 32767);
        assert_eq!(enc_i32(&c, -1.0), -32767);
        assert_eq!(enc_i32(&c, 0.5), 16384); // 16383.5 -> even
        assert_eq!(enc_i32(&c, -0.5), -16384);
        assert_eq!(enc_i32(&c, 0.25), 8192); // 8191.75
        // Full-scale positive loses one LSB per round trip, as in the legacy driver path.
        let x = c.decode_sample(&32767i16.to_le_bytes());
        assert_eq!(enc_i32(&c, x), 32766);
    }

    #[test]
    fn wasapi_i24_is_exact_and_round_trips_exhaustively() {
        let c = le(SampleType::I24, Scaling::Wasapi);
        let mut bytes = [0u8; 3];
        for v in -(1i32 << 23)..(1i32 << 23) {
            let [a, b, cc, _] = v.to_le_bytes();
            let x = c.decode_sample(&[a, b, cc]);
            assert_eq!(x, v as f32 / 8_388_608.0);
            c.encode_sample(x, &mut bytes);
            let back = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
            assert_eq!(back, v.max(-8_388_607));
        }
    }

    #[test]
    fn peak_i24_round_trips_exhaustively() {
        let c = le(SampleType::I24, Scaling::Peak);
        let mut bytes = [0u8; 3];
        for v in -(1i32 << 23)..(1i32 << 23) {
            let [a, b, cc, _] = v.to_le_bytes();
            let x = c.decode_sample(&[a, b, cc]);
            assert_eq!(x, (f64::from(v) / 8_388_607.0) as f32);
            c.encode_sample(x, &mut bytes);
            let back = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
            assert_eq!(back, v.max(-8_388_607));
        }
        assert_eq!(c.decode_sample(&[0xFF, 0xFF, 0x7F]), 1.0);
        assert_eq!(enc_i32(&c, 0.5), 4_194_304); // 4194303.5 -> even
    }

    #[test]
    fn wasapi_i32_truncates() {
        let c = le(SampleType::I32, Scaling::Wasapi);
        assert_eq!(c.decode_sample(&i32::MIN.to_le_bytes()), -1.0);
        assert_eq!(c.decode_sample(&(1i32 << 30).to_le_bytes()), 0.5);
        assert_eq!(c.decode_sample(&1i32.to_le_bytes()), 1.0 / 2_147_483_648.0);
        // 2^31 - 1 rounds to 1.0 in f32.
        assert_eq!(c.decode_sample(&i32::MAX.to_le_bytes()), 1.0);
        assert_eq!(enc_i32(&c, 1.0), i32::MAX);
        assert_eq!(enc_i32(&c, -1.0), -i32::MAX);
        assert_eq!(enc_i32(&c, 0.5), 1_073_741_823); // 1073741823.5 truncated
        assert_eq!(enc_i32(&c, -0.5), -1_073_741_823);
        assert_eq!(enc_i32(&c, 0.25), 536_870_911); // 536870911.75 truncated
        assert_eq!(enc_i32(&c, 3.0), i32::MAX);
    }

    #[test]
    fn peak_i32_rounds() {
        let c = le(SampleType::I32, Scaling::Peak);
        assert_eq!(c.decode_sample(&i32::MAX.to_le_bytes()), 1.0);
        assert_eq!(c.decode_sample(&i32::MIN.to_le_bytes()), -1.0);
        assert_eq!(
            c.decode_sample(&1i32.to_le_bytes()),
            (1.0f64 / 2_147_483_647.0) as f32
        );
        assert_eq!(enc_i32(&c, 1.0), i32::MAX);
        assert_eq!(enc_i32(&c, -1.0), -i32::MAX);
        assert_eq!(enc_i32(&c, 0.5), 1_073_741_824); // 1073741823.5 -> even
        assert_eq!(enc_i32(&c, -0.5), -1_073_741_824);
        assert_eq!(enc_i32(&c, 0.25), 536_870_912); // 536870911.75
    }

    #[test]
    fn non_finite_input_encodes_safely() {
        for scaling in [Scaling::Wasapi, Scaling::Peak] {
            for t in [
                SampleType::I16,
                SampleType::I24,
                SampleType::I32,
                SampleType::I32Right(20),
            ] {
                let c = le(t, scaling);
                let max = match t {
                    SampleType::I16 => 32767,
                    SampleType::I24 => 8_388_607,
                    SampleType::I32Right(_) => (1 << 19) - 1,
                    _ => i32::MAX,
                };
                assert_eq!(enc_i32(&c, f32::NAN), 0, "{t:?} {scaling:?}");
                assert_eq!(enc_i32(&c, f32::INFINITY), max, "{t:?} {scaling:?}");
                assert_eq!(enc_i32(&c, f32::NEG_INFINITY), -max, "{t:?} {scaling:?}");
            }
        }
    }

    #[test]
    fn byte_orders() {
        let be16 = codec(SampleType::I16, ByteOrder::Big, Scaling::Wasapi);
        assert_eq!(be16.decode_sample(&[0x80, 0x00]), -1.0);
        assert_eq!(be16.decode_sample(&[0x40, 0x00]), 0.5);
        assert_eq!(enc(&be16, 0.5), [0x40, 0x00]);

        let le24 = le(SampleType::I24, Scaling::Wasapi);
        assert_eq!(le24.decode_sample(&[0x00, 0x00, 0x80]), -1.0);
        assert_eq!(le24.decode_sample(&[0x00, 0x00, 0x40]), 0.5);
        assert_eq!(enc(&le24, -0.5), [0x00, 0x00, 0xC0]);
        let be24 = codec(SampleType::I24, ByteOrder::Big, Scaling::Wasapi);
        assert_eq!(be24.decode_sample(&[0x80, 0x00, 0x00]), -1.0);
        assert_eq!(enc(&be24, -0.5), [0xC0, 0x00, 0x00]);

        let be32 = codec(SampleType::I32, ByteOrder::Big, Scaling::Peak);
        assert_eq!(enc(&be32, -1.0), [0x80, 0x00, 0x00, 0x01]);
        assert_eq!(be32.decode_sample(&[0x7F, 0xFF, 0xFF, 0xFF]), 1.0);

        let bef = codec(SampleType::F32, ByteOrder::Big, Scaling::Peak);
        assert_eq!(bef.decode_sample(&0.75f32.to_be_bytes()), 0.75);
        assert_eq!(enc(&bef, 0.75), 0.75f32.to_be_bytes());
        let bed = codec(SampleType::F64, ByteOrder::Big, Scaling::Peak);
        assert_eq!(bed.decode_sample(&0.75f64.to_be_bytes()), 0.75);
        assert_eq!(enc(&bed, -0.125), (-0.125f64).to_be_bytes());
    }

    #[test]
    fn right_justified_containers() {
        // 24-bit: same values as packed Int24, sign-extended container on output.
        let c = le(SampleType::I32Right(24), Scaling::Peak);
        assert_eq!(c.decode_sample(&[0x01, 0x00, 0x80, 0xFF]), -1.0);
        // Drivers that do not sign-extend still decode correctly.
        assert_eq!(c.decode_sample(&[0x01, 0x00, 0x80, 0x00]), -1.0);
        assert_eq!(enc(&c, -1.0), [0x01, 0x00, 0x80, 0xFF]);
        assert_eq!(enc(&c, 1.0), [0xFF, 0xFF, 0x7F, 0x00]);

        // 16-bit: the legacy Int16 rule (v / 32768 in, round(x * 32767) out).
        let c = le(SampleType::I32Right(16), Scaling::Peak);
        assert_eq!(c.decode_sample(&[0x00, 0x80, 0xFF, 0xFF]), -1.0);
        assert_eq!(enc(&c, 1.0), [0xFF, 0x7F, 0x00, 0x00]);
        assert_eq!(enc(&c, -1.0), [0x01, 0x80, 0xFF, 0xFF]);

        // 20 and 18-bit: scaled by their own width.
        let c = le(SampleType::I32Right(20), Scaling::Peak);
        assert_eq!(c.decode_sample(&((1i32 << 19) - 1).to_le_bytes()), 1.0);
        assert_eq!(enc(&c, 1.0), ((1i32 << 19) - 1).to_le_bytes());
        assert_eq!(enc(&c, -0.5), (-(1i32 << 18)).to_le_bytes()); // -262143.5 -> even
        let c = le(SampleType::I32Right(18), Scaling::Peak);
        assert_eq!(c.decode_sample(&((1i32 << 17) - 1).to_le_bytes()), 1.0);
        assert_eq!(c.decode_sample(&(1 - (1i32 << 17)).to_le_bytes()), -1.0);
        let be = codec(SampleType::I32Right(18), ByteOrder::Big, Scaling::Peak);
        assert_eq!(enc(&be, 1.0), ((1i32 << 17) - 1).to_be_bytes());

        // Round trips for every 20-bit value.
        let c = le(SampleType::I32Right(20), Scaling::Peak);
        let mut bytes = [0u8; 4];
        for v in -(1i32 << 19) + 1..(1i32 << 19) {
            let x = c.decode_sample(&v.to_le_bytes());
            c.encode_sample(x, &mut bytes);
            assert_eq!(i32::from_le_bytes(bytes), v);
        }
    }

    #[test]
    fn floats_pass_through_bit_exact() {
        let c = le(SampleType::F32, Scaling::Wasapi);
        for x in [
            0.0,
            -0.0,
            1.5,
            -7.0,
            f32::MIN_POSITIVE / 2.0,
            f32::INFINITY,
            f32::from_bits(0x7FC0_1234),
        ] {
            assert_eq!(c.decode_sample(&x.to_le_bytes()).to_bits(), x.to_bits());
            assert_eq!(enc(&c, x), x.to_le_bytes());
        }
        let d = le(SampleType::F64, Scaling::Peak);
        assert_eq!(d.decode_sample(&0.1f64.to_le_bytes()), 0.1f32);
        assert_eq!(d.decode_sample(&1e300f64.to_le_bytes()), f32::INFINITY);
        assert_eq!(enc(&d, 0.1), f64::from(0.1f32).to_le_bytes());
    }

    #[test]
    fn strided_and_short_buffers() {
        let c = le(SampleType::I16, Scaling::Wasapi);
        // Two interleaved channels, 3 frames, read channel 1.
        let src: Vec<u8> = [1i16, 100, 2, 200, 3, 300]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut dst = [9.0f32; 4];
        assert_eq!(c.decode(&src, 2, 4, &mut dst), 3);
        assert_eq!(
            dst,
            [100.0 / 32768.0, 200.0 / 32768.0, 300.0 / 32768.0, 0.0]
        );
        // Offset beyond the buffer and a stride smaller than a sample.
        assert_eq!(c.decode(&src, 99, 4, &mut dst), 0);
        assert_eq!(dst, [0.0; 4]);
        dst = [9.0; 4];
        assert_eq!(c.decode(&src, 0, 1, &mut dst), 0);
        assert_eq!(dst, [0.0; 4]);

        // Encoding leaves other bytes untouched and drops what does not fit.
        let mut out = [0xEEu8; 7];
        assert_eq!(c.encode(&[0.5, -0.5, 0.25], &mut out, 1, 4), 2);
        assert_eq!(out, [0xEE, 0x00, 0x40, 0xEE, 0xEE, 0x00, 0xC0]);
        assert_eq!(c.encode(&[0.5], &mut out, 8, 4), 0);
        assert_eq!(c.encode(&[0.5], &mut out, 0, 0), 0);
    }

    #[test]
    fn interleaved_channel_maps() {
        let c = le(SampleType::I16, Scaling::Wasapi);
        // 4 device channels, 2 frames: values = 1000 * channel + frame.
        let src: Vec<u8> = (0..2i16)
            .flat_map(|f| (0..4i16).map(move |ch| 1000 * ch + f))
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut planar = AudioBuffer::new(3, 2);
        // Planar 0 <- device 3, planar 1 <- device 1, planar 2 unmapped.
        c.decode_interleaved(&src, 4, &[3, 1], &mut planar.view_mut());
        let s = 1.0 / 32768.0;
        assert_eq!(planar.view().channel(0), &[3000.0 * s, 3001.0 * s]);
        assert_eq!(planar.view().channel(1), &[1000.0 * s, 1001.0 * s]);
        assert_eq!(planar.view().channel(2), &[0.0, 0.0]);

        // Out-of-range map entries become silence on input.
        c.decode_interleaved(&src, 4, &[9, 0, 0], &mut planar.view_mut());
        assert_eq!(planar.view().channel(0), &[0.0, 0.0]);
        assert_eq!(planar.view().channel(2), &[0.0, 1.0 * s]);

        // Encode planar 0 -> device 2, planar 1 -> device 0; everything else silent.
        let mut out = vec![0xEEu8; 4 * 2 * 3];
        let mut planar = AudioBuffer::new(2, 2);
        planar
            .view_mut()
            .channel_mut(0)
            .copy_from_slice(&[0.5, -0.5]);
        planar
            .view_mut()
            .channel_mut(1)
            .copy_from_slice(&[0.25, -0.25]);
        c.encode_interleaved(&planar.view(), &[2, 0], 4, &mut out, 2);
        let samples: Vec<i16> = out
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(&samples[..8], &[8192, 0, 16384, 0, -8192, 0, -16384, 0]);
        // Bytes past `frames` are untouched.
        assert!(out[16..].iter().all(|&b| b == 0xEE));

        // More frames than the source has: the tail is silent.
        let mut out = vec![0xEEu8; 4 * 2 * 3];
        c.encode_interleaved(&planar.view(), &[2, 0], 4, &mut out, 3);
        assert!(out[16..].iter().all(|&b| b == 0));
    }
}
