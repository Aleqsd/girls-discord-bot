//! Container durations for the OpenAI cost estimate (F2 W9, design §5.8): real encoder output in
//! `fixtures/audio/` (ffmpeg 8.0; expected values checked against ffprobe and a full decode), large
//! synthetic files that need a second window, forged headers, and a sweep over corrupted inputs.

use girls_core::container::*;

const AUDIO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/audio/");

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{AUDIO}{name}")).unwrap()
}

fn slice(file: &[u8], offset: u64, len: u64) -> Vec<u8> {
    let start = (offset as usize).min(file.len());
    let end = ((offset + len) as usize).min(file.len());
    file[start..end].to_vec()
}

/// Runs the probe the way the consumer does: the head window, then each window it asks for (read
/// from `file`; bytes past its end are simply missing), at most `MAX_WINDOWS` in all. Returns the
/// duration and the number of windows read.
fn run_with(limits: Limits, size: u64, file: &[u8]) -> (Option<Measured>, usize) {
    let mut held: Vec<(u64, Vec<u8>)> = vec![(0, slice(file, 0, limits.head.min(size)))];
    loop {
        let windows: Vec<Window<'_>> = held
            .iter()
            .map(|(offset, bytes)| Window {
                offset: *offset,
                bytes,
            })
            .collect();
        match probe_with(limits, size, &windows) {
            Probe::Done(m) => {
                if let Some(m) = m {
                    assert!(m.seconds.is_finite() && (0.0..=MAX_SECONDS).contains(&m.seconds));
                }
                return (m, held.len());
            }
            Probe::Need { offset, len } => {
                assert!(
                    len > 0 && offset < size && offset + len <= size,
                    "asked for {offset}+{len} outside a {size}-byte file"
                );
                if held.len() >= MAX_WINDOWS {
                    return (None, held.len());
                }
                held.push((offset, slice(file, offset, len)));
            }
        }
    }
}

fn run(file: &[u8]) -> (Option<Measured>, usize) {
    run_with(Limits::default(), file.len() as u64, file)
}

fn assert_measures(name: &str, file: &[u8], container: Container, trust: Trust, seconds: f64) {
    let (m, windows) = run(file);
    let m = m.unwrap_or_else(|| panic!("{name}: no duration"));
    assert_eq!((m.container, m.trust), (container, trust), "{name}");
    assert!(
        (m.seconds - seconds).abs() < 0.002,
        "{name}: {} s, expected {seconds} s",
        m.seconds
    );
    assert!(windows <= MAX_WINDOWS, "{name}: {windows} windows");
}

#[test]
fn real_files_state_their_duration() {
    use Container::*;
    use Trust::*;
    // (file, container, trust, seconds): ffprobe's value, or the decoded length where ffprobe
    // estimates (AMR) or trims the encoder delay that OpenAI is billed for anyway (MP3).
    let cases: [(&str, Container, Trust, f64); 19] = [
        ("opus_6k.ogg", Ogg, Claimed, 10.0), // last granule minus pre-skip (312)
        ("vorbis.ogg", Ogg, Claimed, 2.0),   // Vorbis, 22.05 kHz granules
        ("flac_in.ogg", Ogg, Claimed, 1.0),  // FLAC in Ogg
        ("speex.ogg", Ogg, Claimed, 2.995),  // Speex, 8 kHz granules
        ("cbr8k_noxing.mp3", Mp3, Claimed, 10.152), // MPEG-2.5 8 kbps, no Xing: frame sizes
        ("cbr128.mp3", Mp3, Claimed, 40.0 * 1152.0 / 44_100.0), // LAME Info tag: 40 frames
        ("vbr.mp3", Mp3, Claimed, 79.0 * 576.0 / 22_050.0), // Xing: 79 MPEG-2 frames
        ("adts.aac", Adts, Claimed, 2.112),  // ADTS frame sizes
        ("amrnb.amr", Amr, Claimed, 3.02),   // 151 frames of 20 ms
        ("amrwb.amr", Amr, Claimed, 3.0),    // 150 frames of 20 ms
        ("pcm16_8k.wav", Wav, Exact, 0.5),   // PCM: bytes / (rate × frame)
        ("ulaw.wav", Wav, Exact, 1.0),       // G.711 µ-law
        ("ima_adpcm.wav", Wav, Claimed, 1.0), // `fact` sample count
        ("gsm.wav", Wav, Claimed, 2.0),      // `fact` sample count
        ("tone.flac", Flac, Claimed, 1.0),   // STREAMINFO total samples
        ("aac_fast.m4a", Mp4, Claimed, 2.0), // `moov` before `mdat`
        ("aac_end.m4a", Mp4, Claimed, 2.0),  // `moov` after `mdat`
        ("opus.webm", Matroska, Claimed, 10.008), // Info duration
        ("opus_live.webm", Matroska, Claimed, 10.001), // no duration: last cluster + last block
    ];
    for (name, container, trust, seconds) in cases {
        assert_measures(name, &fixture(name), container, trust, seconds);
    }
}

#[test]
fn small_windows_take_the_second_window_paths() {
    let small = Limits {
        head: 1_024,
        tail: 4_096,
        chunk: 256,
    };
    for (name, expected_windows) in [
        ("aac_end.m4a", 2),    // `moov` is past the head: one box window
        ("opus_6k.ogg", 2),    // the last page is past the head: the tail window
        ("speex.ogg", 2),      // same
        ("opus_live.webm", 2), // no Info duration: the tail window for the last cluster
        ("aac_fast.m4a", 1),   // `moov` is in the head
        ("pcm16_8k.wav", 1),
    ] {
        let file = fixture(name);
        let (small_result, windows) = run_with(small, file.len() as u64, &file);
        assert_eq!(windows, expected_windows, "{name}");
        assert_eq!(small_result, run(&file).0, "{name}");
    }
}

#[test]
fn files_shorter_than_the_head_need_one_window() {
    for name in ["opus_6k.ogg", "opus_live.webm", "aac_end.m4a", "cbr128.mp3"] {
        let file = fixture(name);
        let window = [Window {
            offset: 0,
            bytes: &file,
        }];
        assert!(
            matches!(probe(file.len() as u64, &window), Probe::Done(Some(_))),
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Large synthetic files
// ---------------------------------------------------------------------------------------------

/// One Ogg page of stream `serial` whose body is `packet`.
fn ogg_page(header_type: u8, granule: u64, serial: u32, seq: u32, packet: &[u8]) -> Vec<u8> {
    let mut lacing = vec![255u8; packet.len() / 255];
    lacing.push((packet.len() % 255) as u8);
    let mut page = b"OggS\0".to_vec();
    page.push(header_type);
    page.extend_from_slice(&granule.to_le_bytes());
    page.extend_from_slice(&serial.to_le_bytes());
    page.extend_from_slice(&seq.to_le_bytes());
    page.extend_from_slice(&[0; 4]);
    page.push(lacing.len() as u8);
    page.extend_from_slice(&lacing);
    page.extend_from_slice(packet);
    let crc = ogg_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    page
}

/// An Ogg Opus file of about `size` bytes whose last granule says `seconds` (pre-skip 312).
fn long_opus(size: usize, seconds: f64) -> Vec<u8> {
    let mut head = b"OpusHead\x01\x01".to_vec();
    head.extend_from_slice(&312u16.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes());
    head.extend_from_slice(&[0, 0, 0]);
    let mut file = ogg_page(0x02, 0, 7, 0, &head);
    file.extend(ogg_page(0, 0, 7, 1, b"OpusTags\0\0\0\0\0\0\0\0"));
    let body: Vec<u8> = (0..4_000u32).map(|i| (i * 7 + 3) as u8).collect();
    let pages = size / 4_030;
    let last = (seconds * 48_000.0) as u64 + 312;
    for n in 1..=pages {
        let granule = last * n as u64 / pages as u64;
        let kind = if n == pages { 0x04 } else { 0 };
        file.extend(ogg_page(kind, granule, 7, n as u32 + 1, &body));
    }
    file
}

#[test]
fn long_ogg_reads_the_head_and_the_tail() {
    // 1 MB of Opus at 6 kbps lasts 22 min: 21× what its size says at 128 kbps.
    let file = long_opus(1_000_000, 1_333.0);
    assert!(file.len() > 900_000);
    let (m, windows) = run(&file);
    let m = m.unwrap();
    assert_eq!(
        (m.container, m.trust, windows),
        (Container::Ogg, Trust::Claimed, 2)
    );
    assert!((m.seconds - 1_333.0).abs() < 0.01, "{}", m.seconds);
}

/// An ID3v2.4 tag of `body` bytes (zero padding).
fn id3(body: usize) -> Vec<u8> {
    let mut tag = b"ID3\x04\x00\x00".to_vec();
    tag.extend([21u32, 14, 7, 0].map(|shift| ((body >> shift) & 0x7F) as u8));
    tag.resize(10 + body, 0);
    tag
}

#[test]
fn mp3_after_a_long_id3_tag_reads_one_more_window() {
    // Album art can push the first frame past the head.
    let mut file = id3(200_000);
    file.extend(fixture("cbr8k_noxing.mp3"));
    let (m, windows) = run(&file);
    let m = m.unwrap();
    assert_eq!((m.container, windows), (Container::Mp3, 2));
    assert!((m.seconds - 10.152).abs() < 0.002, "{}", m.seconds);
    // FLAC behind an ID3 tag too.
    let mut flac = id3(100);
    flac.extend(fixture("tone.flac"));
    assert_measures(
        "id3 + tone.flac",
        &flac,
        Container::Flac,
        Trust::Claimed,
        1.0,
    );
}

/// The top-level MP4 boxes of `file`: (type, bytes).
fn mp4_boxes(file: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut boxes = vec![];
    let mut off = 0;
    while off + 8 <= file.len() {
        let len = u32::from_be_bytes(file[off..off + 4].try_into().unwrap()) as usize;
        boxes.push((
            file[off + 4..off + 8].try_into().unwrap(),
            file[off..off + len].to_vec(),
        ));
        off += len;
    }
    boxes
}

#[test]
fn mp4_with_moov_after_a_large_mdat_reads_one_box_window() {
    let boxes = mp4_boxes(&fixture("aac_end.m4a"));
    let kinds: Vec<&[u8; 4]> = boxes.iter().map(|(k, _)| k).collect();
    assert_eq!(kinds, [b"ftyp", b"free", b"mdat", b"moov"]);
    let mut file = boxes[0].1.clone();
    file.extend((300_008u32).to_be_bytes());
    file.extend(b"mdat");
    file.resize(file.len() + 300_000, 0);
    file.extend(&boxes[3].1);
    assert_measures("large mdat", &file, Container::Mp4, Trust::Claimed, 2.0);
    assert_eq!(run(&file).1, 2);
    // A 64-bit `mdat` size (size field 1).
    let mut large = boxes[0].1.clone();
    large.extend(1u32.to_be_bytes());
    large.extend(b"mdat");
    large.extend(100_016u64.to_be_bytes());
    large.resize(large.len() + 100_000, 0);
    large.extend(&boxes[3].1);
    assert_measures("64-bit mdat", &large, Container::Mp4, Trust::Claimed, 2.0);
}

/// A PCM WAV file (16-bit mono at `rate`) with `pad` bytes of `LIST` chunk before `data`.
fn wav(rate: u32, pad: usize, data: usize) -> Vec<u8> {
    let mut file = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    file.extend(16u32.to_le_bytes());
    file.extend(1u16.to_le_bytes()); // PCM
    file.extend(1u16.to_le_bytes());
    file.extend(rate.to_le_bytes());
    file.extend((rate * 2).to_le_bytes());
    file.extend(2u16.to_le_bytes());
    file.extend(16u16.to_le_bytes());
    file.extend(b"LIST");
    file.extend((pad as u32).to_le_bytes());
    file.resize(file.len() + pad, 0);
    file.extend(b"data");
    file.extend((data as u32).to_le_bytes());
    file.resize(file.len() + data, 0);
    file
}

#[test]
fn pcm_wav_is_exact_wherever_its_data_chunk_starts() {
    assert_measures(
        "wav",
        &wav(8_000, 0, 16_000),
        Container::Wav,
        Trust::Exact,
        1.0,
    );
    let far = wav(8_000, 100_000, 16_000);
    assert_measures("far data", &far, Container::Wav, Trust::Exact, 1.0);
    assert_eq!(run(&far).1, 2);
    // A forged `data` size cannot shorten it: the bytes after the header are what plays.
    let mut lying = wav(8_000, 0, 160_000);
    let at = lying.len() - 160_000 - 4;
    lying[at..at + 4].copy_from_slice(&16u32.to_le_bytes());
    assert_measures(
        "lying data size",
        &lying,
        Container::Wav,
        Trust::Exact,
        10.0,
    );
}

// ---------------------------------------------------------------------------------------------
// Forged and broken files
// ---------------------------------------------------------------------------------------------

/// Offsets of the Ogg pages of `file` (contiguous from 0).
fn ogg_page_offsets(file: &[u8]) -> Vec<usize> {
    let mut offsets = vec![];
    let mut off = 0;
    while off + 27 <= file.len() {
        offsets.push(off);
        let segments = file[off + 26] as usize;
        let body: usize = file[off + 27..off + 27 + segments]
            .iter()
            .map(|&s| s as usize)
            .sum();
        off += 27 + segments + body;
    }
    offsets
}

fn set_granule(file: &mut [u8], page: usize, granule: u64) {
    file[page + 6..page + 14].copy_from_slice(&granule.to_le_bytes());
    let segments = file[page + 26] as usize;
    let len = 27
        + segments
        + file[page + 27..page + 27 + segments]
            .iter()
            .map(|&s| s as usize)
            .sum::<usize>();
    let crc = ogg_crc(&file[page..page + len]);
    file[page + 22..page + 26].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn forged_headers_are_only_claimed() {
    // A last page rewritten to say 1 s (valid checksum): the probe reports what the file claims; the
    // cost rule then applies its 128 kbps floor to Claimed values (jobs tests).
    let mut file = fixture("opus_6k.ogg");
    let last = *ogg_page_offsets(&file).last().unwrap();
    set_granule(&mut file, last, 48_000 + 312);
    let (m, _) = run(&file);
    assert_eq!(
        m,
        Some(Measured {
            container: Container::Ogg,
            seconds: 1.0,
            trust: Trust::Claimed
        })
    );
    // A last page with a bad checksum is skipped: the previous page of the stream counts.
    let mut broken = fixture("opus_6k.ogg");
    let offsets = ogg_page_offsets(&broken);
    let last = *offsets.last().unwrap();
    broken[last + 22] ^= 0xFF;
    let (m, _) = run(&broken);
    let m = m.unwrap();
    assert!(m.seconds > 5.0 && m.seconds < 10.0, "{}", m.seconds);
    // A huge claimed duration is clamped (and then refused by any cap).
    let mut huge = fixture("opus_6k.ogg");
    set_granule(&mut huge, last, u64::MAX - 1);
    assert_eq!(run(&huge).0.unwrap().seconds, MAX_SECONDS);
}

#[test]
fn no_duration_without_a_known_container() {
    assert_eq!(probe(0, &[]), Probe::Done(None));
    assert_eq!(
        probe(1_000_000, &[]),
        Probe::Need {
            offset: 0,
            len: HEAD_BYTES
        }
    );
    assert_eq!(
        probe(100, &[]),
        Probe::Need {
            offset: 0,
            len: 100
        }
    );
    let text = b"This is not audio at all, just some words.".repeat(100);
    let jpeg: Vec<u8> = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]
        .into_iter()
        .chain((0..5_000u32).map(|i| (i % 251) as u8))
        .collect();
    let zeros = vec![0u8; 70_000];
    let ones = vec![0xFFu8; 70_000];
    for (name, file) in [
        ("text", text),
        ("jpeg", jpeg),
        ("zeros", zeros),
        ("0xff", ones),
    ] {
        assert_eq!(run(&file).0, None, "{name}");
    }
    // Known magic without a usable duration.
    let mut no_total = fixture("tone.flac"); // STREAMINFO total samples = 0 (unknown)
    no_total[8 + 13] &= 0xF0;
    no_total[8 + 14..8 + 18].copy_from_slice(&[0; 4]);
    assert_eq!(run(&no_total).0, None);
    let mut zero_mvhd = fixture("aac_fast.m4a");
    let at = zero_mvhd.windows(4).position(|w| w == b"mvhd").unwrap();
    zero_mvhd[at + 4 + 16..at + 4 + 20].copy_from_slice(&[0; 4]);
    assert_eq!(run(&zero_mvhd).0, None);
    let mut no_data = wav(8_000, 0, 0);
    no_data.truncate(no_data.len() - 8); // no `data` chunk at all
    assert_eq!(run(&no_data).0, None);
    let mut bad_ogg = fixture("opus_6k.ogg");
    bad_ogg[30] ^= 0x55; // the OpusHead page's checksum no longer matches
    assert_eq!(run(&bad_ogg).0, None);
    // A file truncated by the CDN (shorter than its declared size).
    let file = fixture("opus_6k.ogg");
    assert_eq!(run_with(Limits::default(), 100_000, &file).0, None);
}

#[test]
fn log_line() {
    let m = Measured {
        container: Container::Ogg,
        seconds: 13_333.33,
        trust: Trust::Claimed,
    };
    assert_eq!(
        duration_log("talk.ogg", Some(&m), 13_333.33),
        "\u{23F1}\u{FE0F} talk.ogg: Ogg states 13333.3s (claimed); OpenAI cost 13333s"
    );
    let exact = Measured {
        container: Container::Wav,
        seconds: 1.0,
        trust: Trust::Exact,
    };
    assert_eq!(
        duration_log("a.wav", Some(&exact), 60.0),
        "\u{23F1}\u{FE0F} a.wav: WAV states 1.0s; OpenAI cost 60s"
    );
    assert_eq!(
        duration_log("x.mp3", None, 3_750.0),
        "\u{23F1}\u{FE0F} x.mp3: no duration in the container; OpenAI cost 3750s"
    );
}

// ---------------------------------------------------------------------------------------------
// Bounded work on crafted tails
// ---------------------------------------------------------------------------------------------

/// `head`, zero filler, then `tail` as the last `TAIL_BYTES` of the file.
fn with_tail(head: &[u8], tail: &[u8]) -> Vec<u8> {
    assert_eq!(tail.len() as u64, TAIL_BYTES);
    let mut file = head.to_vec();
    file.resize(200_000, 0);
    file.extend_from_slice(tail);
    file
}

#[test]
fn crafted_ogg_pages_exhaust_the_checksum_budget() {
    let real = fixture("opus_6k.ogg");
    let offsets = ogg_page_offsets(&real);
    let bos = &real[..offsets[1]]; // the OpusHead page (serial of the real stream)
    let serial = u32::from_le_bytes(real[14..18].try_into().unwrap());
    // The stream's real last page at the start of the tail window: found when nothing hides it.
    let last = ogg_page(0x04, 48_000 * 60 + 312, serial, 9, b"\x01\x02\x03");
    let mut tail = last.clone();
    tail.resize(TAIL_BYTES as usize, 0);
    assert_eq!(run(&with_tail(bos, &tail)).0.unwrap().seconds, 60.0);
    // Behind it, fake page headers that each claim ~60 KB inside the window with a wrong checksum:
    // checksumming them all would be quadratic; the scan stops once two pages' worth is spent.
    for k in 0..4 {
        let at = last.len() + k * 300;
        tail[at..at + 6].copy_from_slice(b"OggS\0\0");
        tail[at + 26] = 255;
        tail[at + 27..at + 27 + 255].fill(235); // 255 × 235 = 59,925 body bytes
    }
    const _: () = assert!(4 * (27 + 255 + 255 * 235) > OGG_CRC_BUDGET);
    let started = std::time::Instant::now();
    assert_eq!(run(&with_tail(bos, &tail)).0, None);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn crafted_matroska_clusters_exhaust_the_element_budget() {
    let live = fixture("opus_live.webm");
    let first_cluster = live
        .windows(4)
        .position(|w| w == [0x1F, 0x43, 0xB6, 0x75])
        .unwrap();
    let head = &live[..first_cluster]; // EBML header, Segment, Info without Duration, Tracks
                                       // A real last cluster at the start of the tail window: timestamp 5,000 ms, one block at +20 ms.
    let cluster: &[u8] = &[
        0x1F, 0x43, 0xB6, 0x75, 0x8B, // Cluster, 11 bytes
        0xE7, 0x82, 0x13, 0x88, // Timestamp 5000
        0xA3, 0x85, 0x81, 0x00, 0x14, 0x80, 0x00, // SimpleBlock: track 1, +20, flags, 1 byte
    ];
    let mut tail = cluster.to_vec();
    tail.resize(TAIL_BYTES as usize, 0);
    assert_eq!(run(&with_tail(head, &tail)).0.unwrap().seconds, 5.02);
    // Behind it, unknown-size fake clusters hidden inside Void elements: walking each one to the end
    // of the window would be quadratic; the search stops once the element budget is spent.
    let unit: &[u8] = &[
        0xEC, 0x8C, 0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    let mut at = cluster.len();
    while at + unit.len() <= tail.len() {
        tail[at..at + unit.len()].copy_from_slice(unit);
        at += unit.len();
    }
    let fakes = (tail.len() - cluster.len()) / unit.len();
    assert!(fakes * fakes / 2 > 100 * MKV_ELEMENT_BUDGET);
    let started = std::time::Instant::now();
    assert_eq!(run(&with_tail(head, &tail)).0, None);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

// ---------------------------------------------------------------------------------------------
// Robustness
// ---------------------------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[test]
fn corrupted_inputs_never_panic_and_stay_bounded() {
    let mut rng = Lcg(0x5eed);
    let names: Vec<String> = std::fs::read_dir(AUDIO)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 19);
    let mut files: Vec<Vec<u8>> = names.iter().map(|n| fixture(n)).collect();
    files.push(long_opus(200_000, 500.0));
    files.push(wav(8_000, 70_000, 1_000));
    for original in &files {
        for round in 0..150 {
            let mut file = original.clone();
            match round % 5 {
                0 => {
                    for _ in 0..1 + rng.below(8) {
                        let at = rng.below(file.len());
                        file[at] = rng.next() as u8;
                    }
                }
                1 => file.truncate(rng.below(file.len())),
                2 => {
                    // Overwrite a header-sized run near the start or the end.
                    let at = if rng.below(2) == 0 {
                        rng.below(64)
                    } else {
                        file.len().saturating_sub(1 + rng.below(64))
                    };
                    for i in at..(at + 16).min(file.len()) {
                        file[i] = rng.next() as u8;
                    }
                }
                3 => {
                    let at = rng.below(file.len());
                    let junk: Vec<u8> = (0..rng.below(300)).map(|_| rng.next() as u8).collect();
                    file.splice(at..at, junk);
                }
                _ => {}
            }
            let limits = match rng.below(3) {
                0 => Limits::default(),
                1 => Limits {
                    head: 512 + rng.below(4_096) as u64,
                    tail: 512 + rng.below(8_192) as u64,
                    chunk: 64 + rng.below(1_024) as u64,
                },
                _ => Limits {
                    head: 1,
                    tail: 1,
                    chunk: 1,
                },
            };
            // The declared size may disagree with the bytes the CDN returns.
            let size = match rng.below(4) {
                0 => file.len() as u64 + rng.below(5_000) as u64,
                1 => (file.len() as u64).saturating_sub(rng.below(100) as u64),
                _ => file.len() as u64,
            };
            let _ = run_with(limits, size, &file);
        }
    }
}
