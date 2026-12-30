//! What the input callback of an Audio Unit hands the unit, as plain slice logic so it is tested
//! on every platform (the callback itself, `au::toolbox::pull_input`, is macOS only).
//!
//! A unit asks for `asked` frames of one input channel and either lends its own buffer (we copy
//! into it) or none (we lend one of ours). The frames given are bounded by what the processor
//! holds for this render (`block`) and, when the unit lends a buffer, by that buffer's capacity:
//! a unit that asks for more never makes us read or write past either. A channel the processor
//! has no input for gets silence: zeros copied, or a silence buffer lent (never a null pointer).

/// What to hand the unit for one input buffer.
#[derive(Debug, PartialEq)]
pub enum Pulled<'a> {
    /// We copied this many frames into the unit's buffer.
    Copied(usize),
    /// The unit lent no buffer: lend it these frames of ours (the input or silence).
    Lend(&'a [f32]),
}

/// Fills one input buffer of a pull.
///
/// * `asked`: frames the unit asks for;
/// * `block`: frames the processor holds for this render;
/// * `target`: the unit's own buffer at its full capacity, or `None` when it lends none;
/// * `source`: this channel's input for the block, `None` past the input's channels;
/// * `silence`: zeros, at least the largest block long.
pub fn pull<'a>(
    asked: usize,
    block: usize,
    target: Option<&mut [f32]>,
    source: Option<&'a [f32]>,
    silence: &'a [f32],
) -> Pulled<'a> {
    let frames = asked.min(block);
    match target {
        Some(target) => {
            let frames = frames.min(target.len());
            let copied = source.map_or(0, |source| {
                let n = frames.min(source.len());
                target[..n].copy_from_slice(&source[..n]);
                n
            });
            target[copied..frames].fill(0.0);
            Pulled::Copied(frames)
        }
        None => {
            let lent = source.unwrap_or(silence);
            Pulled::Lend(&lent[..frames.min(lent.len())])
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "samples are copied, not computed: exact values"
)]
mod tests {
    use super::*;

    const SILENCE: [f32; 8] = [0.0; 8];

    #[test]
    fn a_pull_never_goes_past_the_block_or_the_units_buffer() {
        let source = [1.0_f32, 2.0, 3.0, 4.0];
        // The unit asks for 64 frames of a 4-frame block into a 6-frame buffer: 4 copied, the
        // buffer past them untouched.
        let mut buffer = [9.0_f32; 6];
        assert_eq!(
            pull(64, 4, Some(&mut buffer), Some(&source), &SILENCE),
            Pulled::Copied(4)
        );
        assert_eq!(buffer, [1.0, 2.0, 3.0, 4.0, 9.0, 9.0]);
        // A buffer smaller than the block: only its capacity is written.
        let mut small = [9.0_f32; 2];
        assert_eq!(
            pull(4, 4, Some(&mut small), Some(&source), &SILENCE),
            Pulled::Copied(2)
        );
        assert_eq!(small, [1.0, 2.0]);
        // Lending ours: never more than the block.
        assert_eq!(
            pull(64, 3, None, Some(&source), &SILENCE),
            Pulled::Lend(&source[..3])
        );
    }

    #[test]
    fn a_channel_without_input_gets_silence_not_a_null_buffer() {
        let mut buffer = [9.0_f32; 4];
        assert_eq!(
            pull(4, 4, Some(&mut buffer), None, &SILENCE),
            Pulled::Copied(4)
        );
        assert_eq!(buffer, [0.0; 4]);
        let Pulled::Lend(lent) = pull(4, 4, None, None, &SILENCE) else {
            panic!("lends");
        };
        assert_eq!(lent, &[0.0; 4]);
        assert_eq!(lent.as_ptr(), SILENCE.as_ptr());
        // A block longer than the silence buffer is cut to it.
        let Pulled::Lend(lent) = pull(64, 64, None, None, &SILENCE) else {
            panic!("lends");
        };
        assert_eq!(lent.len(), SILENCE.len());
    }
}
