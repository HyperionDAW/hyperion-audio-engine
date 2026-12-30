//! Golden test of the number spelling, the number and integer readers, the string hashes and
//! the older block base64, recorded from the code before the 2026-12-18 rewrite.
//!
//! Every group runs a seeded case list and compares one FNV-1a hash per run of
//! [`CHUNK`] results with `codec_golden/expected.txt`, so a difference names the cases to look
//! at. Set `HYPERION_RECORD_CODEC_GOLDEN=1` to print the current lines instead of comparing
//! (record only from a commit whose output is the reference).
#![allow(
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test data generation; a broken golden file should stop the test"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;

use hyperion_compat::{base64, number, numtext};

/// Results hashed together into one golden line.
const CHUNK: usize = 512;

/// Marsaglia xorshift64 (13, 7, 17).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Hashes `results` in chunks into `lines` under `group`.
fn record(lines: &mut BTreeMap<String, String>, group: &str, results: &[String]) {
    for (n, chunk) in results.chunks(CHUNK).enumerate() {
        let joined = chunk.join("\u{1}");
        lines.insert(
            format!("{group} {n:03}"),
            format!("{:016x} {}", fnv(joined.as_bytes()), chunk.len()),
        );
    }
}

fn doubles(rng: &mut Rng) -> Vec<f64> {
    let mut out = vec![0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
    out.extend([f64::MAX, f64::MIN, f64::MIN_POSITIVE, 5e-324, -5e-324]);
    for edge in [1.0e-5, 1.0e6, 1.0e-4, 0.1, 1.0, 10.0, 1.0e5] {
        let bits = f64::to_bits(edge);
        for delta in 0..4_u64 {
            for v in [f64::from_bits(bits + delta), f64::from_bits(bits - delta)] {
                out.extend([v, -v]);
            }
        }
    }
    for power in -330..=308 {
        let v: f64 = format!("1e{power}").parse().expect("power of ten");
        out.extend([v, -v, v * 1.5, v * 9.999_999, v * 0.5]);
    }
    for k in 0..2000_i32 {
        out.extend([f64::from(k), f64::from(k) + 0.5, f64::from(k) / 7.0]);
    }
    for _ in 0..12_000 {
        let v = match rng.below(4) {
            0 => f64::from_bits(rng.next()),
            1 => (rng.next() as i64 % 10_000_000) as f64 / 10f64.powi(rng.below(12) as i32),
            2 => (rng.next() >> 11) as f64 / (1_u64 << 53) as f64,
            _ => {
                let mantissa = (rng.next() >> 11) as f64 / (1_u64 << 53) as f64 + 1.0;
                mantissa * 2f64.powi(rng.below(200) as i32 - 100)
            }
        };
        out.push(v);
    }
    out
}

/// Strings for the readers: number-like text in many shapes, plus noise.
fn number_texts(rng: &mut Rng, values: &[f64]) -> Vec<String> {
    let mut out: Vec<String> = [
        "",
        " ",
        "-",
        "+",
        ".",
        "-.",
        "+.",
        "e5",
        "1e",
        "1e+",
        "1e-",
        "1.2.3",
        "--1",
        "+-1",
        "0x1f",
        "nan",
        "NaN",
        "-nan",
        "inf",
        "-INF",
        "+Inf",
        "infinity",
        "in",
        "na",
        "1é",
        "\t\n 42 ",
        "00000000000000000000000000001",
        "0.000000000000000000000000001",
        "123456789012345678901234567890",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775809",
        "2147483647",
        "2147483648",
        "-2147483649",
        "1e308",
        "1e309",
        "1e-308",
        "1e-309",
        "4.9e-324",
        "2.4703282292062327e-324",
        "1.7976931348623158e308",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let digits = |rng: &mut Rng, max: u64| -> String {
        let n = rng.below(max + 1);
        let zeros = if rng.below(4) == 0 { rng.below(6) } else { 0 };
        let mut s = "0".repeat(zeros as usize);
        for _ in 0..n {
            s.push(char::from(b'0' + rng.below(10) as u8));
        }
        s
    };
    for _ in 0..16_000 {
        let mut s = String::new();
        s.push_str(rng.pick(&["", "", "", " ", "\t", "  \r\n"]));
        s.push_str(rng.pick(&["", "", "-", "+", "-", "+-"]));
        if rng.below(30) == 0 {
            let word = rng.pick(&["nan", "inf", "infinity", "nAn", "iNf"]);
            s.push_str(word);
        } else {
            s.push_str(&digits(rng, 25));
            if rng.below(3) > 0 {
                s.push('.');
                s.push_str(&digits(rng, 25));
            }
            if rng.below(3) == 0 {
                s.push(*rng.pick(&['e', 'E']));
                s.push_str(rng.pick(&["", "-", "+"]));
                let longest = if rng.below(10) == 0 { 12 } else { 3 };
                s.push_str(&digits(rng, longest));
            }
        }
        s.push_str(rng.pick(&["", "", "", "x", ",", "]", ".5", "e", " 7", "é"]));
        out.push(s);
    }
    for v in values.iter().step_by(3) {
        out.push(number::spell_f64(*v, 17));
        out.push(number::spell_f64(*v, 0));
        out.push(format!("{v:e}"));
    }
    out
}

fn unicode_texts(rng: &mut Rng) -> Vec<String> {
    let pool = [
        'a', 'Z', '0', '9', 'f', 'F', 'g', '-', ' ', 'é', 'ß', '中', '😀', '\u{1}', '\u{ffff}',
        'x', 'X', '.',
    ];
    (0..6000)
        .map(|_| {
            let n = rng.below(40);
            (0..n).map(|_| *rng.pick(&pool)).collect()
        })
        .collect()
}

fn block_inputs(rng: &mut Rng) -> (Vec<Vec<u8>>, Vec<String>) {
    let mut data = vec![Vec::new()];
    for len in 1..80 {
        data.push((0..len).map(|_| rng.next() as u8).collect());
    }
    for _ in 0..1500 {
        let len = rng.below(300) as usize;
        let fill = rng.below(4);
        data.push(
            (0..len)
                .map(|i| match fill {
                    0 => 0,
                    1 => 0xff,
                    2 => i as u8,
                    _ => rng.next() as u8,
                })
                .collect(),
        );
    }
    let mut texts: Vec<String> = [
        "",
        ".",
        "0.",
        "1.",
        "4.",
        "-1.A",
        " 2x.HkF",
        "2147483647.A",
        "3.A",
        "1.,+",
        "1._+",
        "1.+ ~é C",
        "2.Hk\0F",
        "12345",
        "1.+CAAAA",
        "0.+C",
        "+3.ABCD",
        "1 0.AB",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let noise = [
        ',', '_', '~', 'é', '\0', ' ', '=', '/', '-', '[', '`', '@', '*',
    ];
    for bytes in data.iter().take(800) {
        let good = base64::encode(bytes);
        texts.push(good.clone());
        let mut chars: Vec<char> = good.chars().collect();
        if chars.len() > 2 {
            for _ in 0..1 + rng.below(3) {
                let at = 1 + rng.below(chars.len() as u64 - 1) as usize;
                match rng.below(3) {
                    0 => chars[at] = *rng.pick(&noise),
                    1 => chars.insert(at, *rng.pick(&noise)),
                    _ => {
                        chars.remove(at);
                    }
                }
            }
        }
        texts.push(chars.into_iter().collect());
        let body = good.split_once('.').map_or("", |(_, b)| b).to_owned();
        let declared = bytes.len() as i64 + rng.below(7) as i64 - 3;
        texts.push(format!("{declared}.{body}"));
    }
    (data, texts)
}

fn bytes_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// State blocks of six stock effects as 1.x saved them, one per line.
fn state_blocks() -> Vec<String> {
    include_str!("codec_golden/state_blocks.txt")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn current_lines() -> BTreeMap<String, String> {
    let mut rng = Rng(0x5eed_c0de_2026_1218);
    let mut lines = BTreeMap::new();

    let values = doubles(&mut rng);
    for places in [-1, 0, 1, 2, 3, 6, 15, 17, 20] {
        let spelled: Vec<String> = values
            .iter()
            .map(|v| number::spell_f64(*v, places))
            .collect();
        record(&mut lines, &format!("spell p{places:+03}"), &spelled);
    }
    let printf: Vec<String> = values.iter().map(|v| number::printf_g6(*v)).collect();
    record(&mut lines, "printf_g", &printf);

    let texts = number_texts(&mut rng, &values);
    let read: Vec<String> = texts
        .iter()
        .enumerate()
        .map(|(n, t)| {
            let start = if n % 11 == 0 {
                t.char_indices().nth(1).map_or(0, |(i, _)| i)
            } else {
                0
            };
            let (v, end) = numtext::scan_f64(t, start);
            format!("{:016x} {end}", v.to_bits())
        })
        .collect();
    record(&mut lines, "read_f64", &read);
    let ints: Vec<String> = texts
        .iter()
        .map(|t| format!("{} {}", numtext::leading_i32(t), numtext::leading_i64(t)))
        .collect();
    record(&mut lines, "read_int", &ints);

    let words = unicode_texts(&mut rng);
    let hashes: Vec<String> = words
        .iter()
        .chain(texts.iter())
        .map(|t| {
            format!(
                "{} {} {:x} {:x} {} {}",
                numtext::hash32_1x(t),
                numtext::hash64_1x(t),
                numtext::hex_digits_u32(t),
                numtext::hex_digits_u64(t),
                numtext::hex32(numtext::hash32_1x(t)),
                numtext::hex64(numtext::hash64_1x(t)),
            )
        })
        .collect();
    record(&mut lines, "hash_hex", &hashes);

    let (data, block_texts) = block_inputs(&mut rng);
    let encoded: Vec<String> = data.iter().map(|d| base64::encode(d)).collect();
    record(&mut lines, "block_encode", &encoded);
    let decoded: Vec<String> = block_texts
        .iter()
        .chain(state_blocks().iter())
        .map(|t| match base64::decode_with_limit(t, 1 << 16) {
            Ok(bytes) => format!("ok {}", bytes_hex(&bytes)),
            Err(e) => format!("err {e:?}"),
        })
        .collect();
    record(&mut lines, "block_decode", &decoded);
    let fixtures: Vec<String> = state_blocks()
        .iter()
        .map(|t| {
            let bytes = base64::decode(t).expect("fixture block decodes");
            format!("{} {}", bytes.len(), base64::encode(&bytes) == *t)
        })
        .collect();
    record(&mut lines, "block_fixture", &fixtures);
    lines
}

/// Speed check for the rewrite (run by hand with `--ignored --nocapture`, release build).
#[test]
#[ignore = "timing, run by hand"]
fn codec_timing() {
    use std::time::Instant;
    let mut rng = Rng(7);
    let values = doubles(&mut rng);
    let texts = number_texts(&mut rng, &values);
    let (data, _) = block_inputs(&mut rng);
    let mut tree = hyperion_compat::xml::XmlTag::new("ROOT");
    for n in 0..400 {
        let mut child = hyperion_compat::xml::XmlTag::new("PLUGIN");
        for a in 0..8 {
            child.put_attr(&format!("attr{a}"), format!("value {n} & <{a}> é"));
        }
        child.push_text(format!("text {n}\r\n"));
        tree.push_tag(child);
    }
    let format = hyperion_compat::xml::XmlStyle::new();
    let doc = tree.render(&format);
    let time = |label: &str, f: &mut dyn FnMut() -> usize| {
        let start = Instant::now();
        let mut sink = 0;
        for _ in 0..20 {
            sink += f();
        }
        println!("{label}: {:?} per round ({sink})", start.elapsed() / 20);
    };
    time("spell", &mut || {
        values.iter().map(|v| number::spell_f64(*v, 17).len()).sum()
    });
    time("read_f64", &mut || {
        texts.iter().map(|t| numtext::scan_f64(t, 0).1).sum()
    });
    time("block", &mut || {
        data.iter()
            .map(|d| base64::decode(&base64::encode(d)).map_or(0, |b| b.len()))
            .sum()
    });
    time("xml_write", &mut || tree.render(&format).len());
    time("xml_read", &mut || {
        hyperion_compat::xml::XmlTag::parse(&doc).map_or(0, |e| e.children().len())
    });
}

#[test]
fn codecs_match_the_recorded_output() {
    let current = current_lines();
    if std::env::var_os("HYPERION_RECORD_CODEC_GOLDEN").is_some() {
        let mut text = String::from(
            "# codec_golden: label<TAB>fnv count. Recorded before the 2026-12-18 rewrite.\n",
        );
        for (label, value) in &current {
            let _ = writeln!(text, "{label}\t{value}");
        }
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/codec_golden/expected.txt"
        );
        std::fs::write(path, text).expect("write golden");
        return;
    }
    let expected: BTreeMap<&str, &str> = include_str!("codec_golden/expected.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split_once('\t').expect("label<TAB>value"))
        .collect();
    let mut differences = Vec::new();
    for (label, value) in &current {
        match expected.get(label.as_str()) {
            Some(want) if want == value => {}
            Some(want) => differences.push(format!("{label}: want {want}, got {value}")),
            None => differences.push(format!("{label}: not recorded")),
        }
    }
    assert_eq!(
        current.len(),
        expected.len(),
        "every recorded line is checked"
    );
    assert!(
        differences.is_empty(),
        "{} differ:\n{}",
        differences.len(),
        differences.join("\n")
    );
}
