//! A smoke run of every target on stable Rust: each target gets its seeds, inputs mutated from
//! them, and random bytes, from a fixed seed so a failure repeats.

use std::panic::{AssertUnwindSafe, catch_unwind};

use mkc_core::clipboard::{html, image};
use mkc_proto::message::{Capability, Edge, Enter, Hello, Monitor, Scroll};
use mkc_proto::pairing::{About, MAX_PAIRING, PairMessage};
use mkc_proto::{HidUsage, Message, PointerButton, Transfer, frame};

use super::TARGETS;

/// Inputs per target, beyond its seeds.
const ROUNDS: usize = 4_000;

/// xorshift64*: enough randomness for mutations, and the same every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(bound.max(1)).unwrap_or(1)).unwrap_or(0)
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

/// One to four edits of the kinds that find parser bugs: bits flipped, boundary values written,
/// cuts, insertions, repeats, and splices of another seed.
fn mutate(random: &mut Random, input: &[u8], seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut data = input.to_vec();
    for _ in 0..=random.below(4) {
        let at = random.below(data.len() + 1);
        match random.below(6) {
            0 if !data.is_empty() => {
                let at = at.min(data.len() - 1);
                data[at] ^= 1 << random.below(8);
            }
            1 if !data.is_empty() => {
                let at = at.min(data.len() - 1);
                data[at] = [0, 1, 0x7F, 0x80, 0xFF][random.below(5)];
            }
            2 => data.truncate(at),
            3 => {
                let inserted: Vec<u8> = (0..random.below(8) + 1).map(|_| random.byte()).collect();
                data.splice(at..at, inserted);
            }
            4 if !data.is_empty() => {
                let from = random.below(data.len());
                let len = random.below(data.len() - from) + 1;
                let repeated = data[from..from + len].to_vec();
                data.splice(at..at, repeated);
            }
            _ => {
                if let Some(other) = seeds.get(random.below(seeds.len())) {
                    let from = random.below(other.len() + 1);
                    data.truncate(at);
                    data.extend_from_slice(&other[from..]);
                }
            }
        }
    }
    data
}

/// The payload of a frame, without its length.
fn payload(frame: Vec<u8>) -> Vec<u8> {
    frame[frame::HEADER..].to_vec()
}

fn hello() -> Hello {
    Hello {
        protocol: 0,
        name: "desk".into(),
        os: "linux".into(),
        version: "0.1.0".into(),
        capabilities: vec![Capability::new("input", 0), Capability::new("clipboard", 0)],
        monitors: vec![Monitor {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
        }],
    }
}

/// A bitmap header of `size` bytes for `width` by `height` pixels.
fn bitmap(size: u32, width: i32, height: i32, bits: u16, compression: u32) -> Vec<u8> {
    let mut dib = Vec::new();
    dib.extend_from_slice(&size.to_le_bytes());
    dib.extend_from_slice(&width.to_le_bytes());
    dib.extend_from_slice(&height.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&bits.to_le_bytes());
    dib.extend_from_slice(&compression.to_le_bytes());
    dib.resize(40, 0);
    dib
}

fn seeds(target: &str) -> Vec<Vec<u8>> {
    match target {
        "message" => [
            Message::Hello(hello()),
            Message::Enter(Enter {
                epoch: 3,
                edge: Edge::Left,
                fraction: 0.5,
                keys: vec![HidUsage::SHIFT_LEFT],
                buttons: vec![PointerButton::Left],
                locks: None,
            }),
            Message::Motion {
                epoch: 3,
                dx: 1.5,
                dy: -2.0,
            },
            Message::Key {
                epoch: 3,
                key: HidUsage::KEY_A,
                pressed: true,
            },
            Message::Scroll {
                epoch: 3,
                scroll: Scroll::Smooth { dx: 0.0, dy: 4.0 },
            },
            Message::ClipboardOffer {
                serial: 1,
                formats: vec!["text/plain;charset=utf-8".into(), "image/png".into()],
            },
            Message::ClipboardFetch {
                request: 2,
                serial: 1,
                format: "text/html".into(),
                max: 1 << 20,
            },
            Message::ClipboardRefused {
                request: 2,
                reason: "changed".into(),
            },
        ]
        .iter()
        .map(|message| payload(frame::encode_message(message).unwrap()))
        .collect(),
        "datagram" => [
            Message::Motion {
                epoch: 9,
                dx: -4.0,
                dy: 2.5,
            },
            Message::Scroll {
                epoch: 9,
                scroll: Scroll::Smooth { dx: 0.0, dy: -1.0 },
            },
        ]
        .iter()
        .map(|message| frame::encode_datagram(message).unwrap())
        .collect(),
        "transfer" => [
            Transfer::ClipboardText { text: "hi".into() },
            Transfer::ClipboardData {
                request: 7,
                data: vec![1, 2, 3, 4],
            },
        ]
        .iter()
        .map(|transfer| payload(frame::encode_transfer(transfer).unwrap()))
        .collect(),
        "pairing" => [
            PairMessage::Spake(vec![7; 33]),
            PairMessage::Confirm(vec![9; 32]),
            PairMessage::About(About {
                name: "laptop".into(),
                os: "windows".into(),
                edge: Some(Edge::Right),
            }),
            PairMessage::Accepted,
            PairMessage::Refused("no room".into()),
        ]
        .iter()
        .map(|message| payload(frame::encode(message, MAX_PAIRING).unwrap()))
        .collect(),
        "fingerprint" => vec![
            mkc_net::Identity::generate()
                .unwrap()
                .fingerprint()
                .to_string()
                .into_bytes(),
            b"SHA256:AAAA".to_vec(),
        ],
        "html" => vec![
            html::to_windows("<b>bold</b> text"),
            b"Version:1.0\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:0000000100\r\n\
              EndFragment:0000000110\r\n<html><body><!--StartFragment-->hi<!--EndFragment-->"
                .to_vec(),
        ],
        "bitmap" => {
            let mut rgb = bitmap(40, 2, 2, 24, 0);
            rgb.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 0, 9, 9, 9, 0]);
            let mut masked = bitmap(40, 1, -1, 32, 3);
            for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
                masked.extend_from_slice(&mask.to_le_bytes());
            }
            masked.extend_from_slice(&[1, 2, 3, 4]);
            let mut v5 = bitmap(124, 1, 1, 32, 3);
            for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000] {
                v5.extend_from_slice(&mask.to_le_bytes());
            }
            v5.resize(124, 0);
            v5.extend_from_slice(&[1, 2, 3, 128]);
            vec![rgb, masked, v5]
        }
        "png" => {
            let mut dib = bitmap(40, 3, 2, 24, 0);
            dib.extend_from_slice(&[7; 24]);
            vec![image::dib_to_png(&dib).unwrap()]
        }
        "text" => vec![
            b"plain\0".to_vec(),
            [0xFF, 0xFE, b'h', 0, b'i', 0].to_vec(),
            [0xEF, 0xBB, 0xBF, b'x'].to_vec(),
        ],
        "bundle" => {
            use mkc_proto::bundle::{Bundle, Entry, Kind};
            vec![
                Bundle {
                    entries: vec![
                        Entry {
                            path: "photos".into(),
                            kind: Kind::Folder,
                        },
                        Entry {
                            path: "photos/a.jpg".into(),
                            kind: Kind::File(vec![0xFF, 0xD8]),
                        },
                    ],
                }
                .encode(),
            ]
        }
        "files" => vec![
            mkc_core::clipboard::hdrop::from_paths_text(b"C:\\a.txt\nD:\\b"),
            mkc_core::clipboard::uris::list(&["/home/u/a b.txt"]),
            mkc_core::clipboard::uris::gnome(&["/tmp/x"]),
        ],
        other => panic!("no seeds for {other}"),
    }
}

#[test]
fn every_target_survives_its_seeds_and_their_mutations() {
    let mut random = Random(0x6D6B_635F_6675_7A7A);
    for (name, target) in TARGETS {
        let seeds = seeds(name);
        let mut inputs = seeds.clone();
        for round in 0..ROUNDS {
            inputs.push(if round % 8 == 0 {
                (0..random.below(64)).map(|_| random.byte()).collect()
            } else {
                let seed = &seeds[random.below(seeds.len())];
                mutate(&mut random, seed, &seeds)
            });
        }
        for input in &inputs {
            if catch_unwind(AssertUnwindSafe(|| target(input))).is_err() {
                panic!("the {name} target failed on {input:02x?}");
            }
        }
    }
}

#[test]
fn every_target_has_a_libfuzzer_entry() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/fuzz_targets");
    for (name, _) in TARGETS {
        let file = dir.join(format!("{name}.rs"));
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("{}: {err}", file.display()));
        assert!(
            text.contains(&format!("mkc_fuzz::{}", function_name(name))),
            "{} calls its target",
            file.display()
        );
    }
}

/// The function behind a target's name.
fn function_name(target: &str) -> &str {
    match target {
        "html" => "windows_html",
        other => other,
    }
}

/// Writes each target's seeds as libFuzzer's starting corpus, into the folder `MKC_FUZZ_SEEDS`
/// names: `MKC_FUZZ_SEEDS=fuzz/corpus cargo test -p mkc-fuzz -- --ignored seeds`.
#[test]
#[ignore = "writes files; run by hand before fuzzing"]
fn write_seeds() {
    let dir = std::path::PathBuf::from(std::env::var_os("MKC_FUZZ_SEEDS").expect("MKC_FUZZ_SEEDS"));
    for (name, _) in TARGETS {
        let target = dir.join(name);
        std::fs::create_dir_all(&target).unwrap();
        for (index, seed) in seeds(name).iter().enumerate() {
            std::fs::write(target.join(format!("seed-{index}")), seed).unwrap();
        }
    }
}
