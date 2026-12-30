//! Tag post-processing shared by the decoders (Vorbis comments, ID3, MP4 atoms).

use crate::{LoopRegion, Metadata};

/// First number in `s` that lies in 40..=300 (the legacy BPM tag heuristic).
pub(crate) fn first_bpm(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let mut start = None;
    for i in 0..=bytes.len() {
        let is_num = bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'.');
        match (is_num, start) {
            (true, None) => start = Some(i),
            (false, Some(st)) => {
                if let Ok(v) = s[st..i].parse::<f64>()
                    && (40.0..=300.0).contains(&v)
                {
                    return Some(v);
                }
                start = None;
            }
            _ => {}
        }
    }
    None
}

fn find<'a>(m: &'a Metadata, key: &str) -> Option<&'a str> {
    m.tags
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Derives tempo from `bpm`/`tempo` tags and loop points from the `LOOPSTART`/`LOOPLENGTH`
/// Vorbis comments the legacy game export writes. Idempotent.
pub(crate) fn finalize(meta: &mut Metadata) {
    if meta.tempo_bpm.is_none() {
        meta.tempo_bpm = meta
            .tags
            .iter()
            .filter(|(k, _)| {
                let k = k.to_ascii_lowercase();
                k.contains("bpm") || k.contains("tempo")
            })
            .find_map(|(_, v)| first_bpm(v));
    }
    if meta.loops.is_empty()
        && let (Some(start), Some(len)) = (find(meta, "LOOPSTART"), find(meta, "LOOPLENGTH"))
        && let (Ok(start), Ok(len)) = (start.trim().parse::<u64>(), len.trim().parse::<u64>())
        && len > 0
        && let Some(end) = start.checked_add(len)
    {
        meta.loops.push(LoopRegion { start, end });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bpm_heuristic_picks_first_plausible_number() {
        assert_eq!(first_bpm("128"), Some(128.0));
        assert_eq!(first_bpm("track 7 at 93.5 bpm"), Some(93.5));
        assert_eq!(first_bpm("12 and 1000"), None);
    }

    #[test]
    fn loop_comments_become_a_region() {
        let mut m = Metadata {
            tags: vec![
                ("LOOPSTART".to_owned(), "1000".to_owned()),
                ("LOOPLENGTH".to_owned(), "2000".to_owned()),
                ("TBPM".to_owned(), "140".to_owned()),
            ],
            ..Metadata::default()
        };
        finalize(&mut m);
        assert_eq!(
            m.loops,
            vec![LoopRegion {
                start: 1000,
                end: 3000
            }]
        );
        assert_eq!(m.tempo_bpm, Some(140.0));
    }

    #[test]
    fn a_loop_past_the_number_range_is_ignored() {
        let mut m = Metadata {
            tags: vec![
                ("LOOPSTART".to_owned(), u64::MAX.to_string()),
                ("LOOPLENGTH".to_owned(), "2".to_owned()),
            ],
            ..Metadata::default()
        };
        finalize(&mut m);
        assert!(m.loops.is_empty());
    }
}
