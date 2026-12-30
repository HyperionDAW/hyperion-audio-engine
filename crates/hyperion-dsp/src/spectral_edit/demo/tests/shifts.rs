//! The 1.x bars of the singers across the male range: the demo's
//! backing line moved from 19 to 25 semitones down (its default, 22, runs in the plain
//! tests). A low male line stays one voice, its mutes and the lead's keep the 1.x bars, and
//! the tag is still found at its places in the mix.

macro_rules! at_shifts {
    ($($name:ident: $shift:expr),* $(,)?) => {$(
        mod $name {
            use super::super::{mutes, the_two_singers_are_two_vocal_layers};
            use crate::spectral_edit::demo::with_backing_shift;

            #[test]
            fn mix_mutes_and_tag() {
                with_backing_shift($shift, mutes::song_layers_and_vocal_mutes);
            }

            #[test]
            fn stem_mutes() {
                with_backing_shift($shift, mutes::stems_find_every_part_and_mute_it);
            }

            #[test]
            fn two_singers() {
                with_backing_shift($shift, the_two_singers_are_two_vocal_layers);
            }
        }
    )*};
}

at_shifts! {
    down_19: -19.0,
    down_20: -20.0,
    down_21: -21.0,
    down_23: -23.0,
    down_24: -24.0,
    down_25: -25.0,
}
