//! Deterministic fuzz smoke test: random and mutated inputs must never panic any parser.
//!
//! The default run is short (20k iterations per target). For a long run with millions of inputs:
//!
//! ```text
//! HYP_FUZZ_ITERS=2000000 cargo test -p hyperion-compat --test fuzz_smoke --release -- --ignored
//! ```

use hyperion_compat::{
    Datum, XmlTag, base64, binary_xml,
    json::{self, JsonLayout},
    numtext,
};

/// xorshift64*: tiny, deterministic, dependency free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap_or(0)
    }
}

const JSON_ALPHABET: &[&str] = &[
    "{", "}", "[", "]", ":", ",", "\"", "'", "\\", " ", "\r\n", "0", "1", "9", "-", "+", ".", "e",
    "E", "true", "false", "null", "\\u", "\\u00e9", "\\ud83d", "\\ude00", "é", "😀", "key", "\0",
];

const XML_ALPHABET: &[&str] = &[
    "<",
    ">",
    "/",
    "=",
    "\"",
    "'",
    "&",
    ";",
    "#",
    "x",
    "!",
    "?",
    "-",
    "[",
    "]",
    " ",
    "\r\n",
    "A",
    "b",
    "1",
    "&amp;",
    "&#233;",
    "&#x1F600;",
    "<![CDATA[",
    "]]>",
    "<!--",
    "-->",
    "<?xml ?>",
    "é",
    "😀",
    "\0",
];

fn random_text(rng: &mut Rng, alphabet: &[&str], max_pieces: usize) -> String {
    let pieces = rng.below(max_pieces + 1);
    let mut out = String::new();
    for _ in 0..pieces {
        out.push_str(alphabet[rng.below(alphabet.len())]);
    }
    out
}

fn mutate(rng: &mut Rng, seed: &str) -> String {
    let mut bytes = seed.as_bytes().to_vec();
    for _ in 0..=rng.below(4) {
        if bytes.is_empty() {
            break;
        }
        let at = rng.below(bytes.len());
        match rng.below(3) {
            0 => bytes[at] = u8::try_from(rng.below(256)).unwrap_or(0),
            1 => {
                bytes.remove(at);
            }
            _ => bytes.insert(at, u8::try_from(rng.below(128)).unwrap_or(b'x')),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn iterations() -> usize {
    std::env::var("HYP_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000)
}

fn sample_json() -> String {
    let mut root = hyperion_compat::Object::new();
    root.set("format", "HyperIONProject");
    root.set("bpm", 120.5);
    root.set(
        "tracks",
        Datum::Array(vec![
            Datum::Int(1),
            Datum::Long(1 << 40),
            Datum::from("é\n"),
        ]),
    );
    json::to_string(&Datum::Object(root), &JsonLayout::project())
}

fn sample_xml() -> String {
    let mut root = XmlTag::new("KNOWNPLUGINS");
    let plugin = root.push_tag(XmlTag::new("PLUGIN"));
    plugin.put_attr("name", "Ünï <&>").put_attr("uid", "1a2b");
    plugin.push_text("text & more");
    root.render(&hyperion_compat::XmlStyle::new())
}

/// `HYP_FUZZ_ONLY=json|xml|base64|binxml|numbers` restricts a run to one target (for triage).
fn enabled(target: &str) -> bool {
    std::env::var("HYP_FUZZ_ONLY").map_or(true, |only| only == target)
}

fn run(iterations: usize, seed: u64) {
    let mut rng = Rng(seed);
    let json_seed = sample_json();
    let xml_seed = sample_xml();
    let blob_seed = base64::encode(&[1, 2, 3, 250, 251, 252, 0, 7]);
    let wrapped_seed = binary_xml::wrap_text(&xml_seed);

    for i in 0..iterations {
        // JSON.
        let text = if i % 2 == 0 {
            random_text(&mut rng, JSON_ALPHABET, 40)
        } else {
            mutate(&mut rng, &json_seed)
        };
        if enabled("json") {
            let _ = json::parse(&text);
            let _ = json::parse_value(&text);
        }

        // XML.
        let text = if i % 2 == 0 {
            random_text(&mut rng, XML_ALPHABET, 40)
        } else {
            mutate(&mut rng, &xml_seed)
        };
        if enabled("xml") {
            let _ = XmlTag::parse(&text);
        }

        // Base64 (older block form and standard).
        let text = if i % 2 == 0 {
            format!(
                "{}.{}",
                rng.below(2000),
                random_text(&mut rng, JSON_ALPHABET, 30)
            )
        } else {
            mutate(&mut rng, &blob_seed)
        };
        if enabled("base64") {
            let _ = base64::decode_with_limit(&text, 1 << 20);
            let _ = base64::standard_decode(&text);
        }

        // Binary XML container: random bytes and mutated valid blobs.
        let mut blob = wrapped_seed.clone();
        for _ in 0..=rng.below(6) {
            let at = rng.below(blob.len());
            blob[at] = u8::try_from(rng.below(256)).unwrap_or(0);
        }
        if i % 3 == 0 {
            blob.truncate(rng.below(blob.len() + 1));
        }
        if enabled("binxml") {
            let _ = binary_xml::unwrap_element(&blob);
        }

        // Number readers.
        let text = random_text(&mut rng, JSON_ALPHABET, 12);
        if enabled("numbers") {
            let _ = numtext::leading_f64(&text);
            let _ = numtext::leading_i32(&text);
            let _ = numtext::leading_i64(&text);
        }
    }
}

#[test]
fn parsers_survive_random_and_mutated_input() {
    run(iterations(), 0x1234_5678_9ABC_DEF1);
}

#[test]
#[ignore = "long run: set HYP_FUZZ_ITERS (default 20000)"]
fn long_fuzz_run() {
    run(iterations(), 0xDEAD_BEEF_CAFE_F00D);
}
