//! Audio duration from container metadata, for the OpenAI cost estimate (F2 W9, design §5.8).
//!
//! A plain upload reaches OpenAI without a trustworthy duration: Discord sends none for it, and the
//! byte size says little (10 MB of Opus at 6 kbps holds 3.7 h of audio). Before such a file goes to
//! OpenAI, the consumer reads its head (and, when the format keeps its length elsewhere, its tail or
//! one box) with Range requests and asks [`probe`] what the container states. Nothing is decoded:
//!
//! - [`Trust::Claimed`]: header fields, or an extrapolation from the first frames. Right for files as
//!   encoders write them, but an uploader can forge them, so the cost rule keeps a size floor for these
//!   (`jobs::AttachmentJob::cost_seconds`).
//! - [`Trust::Exact`]: PCM WAV, whose decoded length follows from the byte count and the same `fmt `
//!   fields a decoder uses.
//!
//! Formats: Ogg (Opus, Vorbis, FLAC, Speex: granule position of the stream's last page), MP3 (Xing,
//! Info or VBRI frame count, else the average size of the first frames), ADTS AAC and AMR (average
//! frame size), WAV (`fmt ` + `data`, `fact`), FLAC (`STREAMINFO`), MP4/M4A/3GP (`mvhd`) and
//! WebM/Matroska (`Info` duration, else the last cluster's timestamp). Anything else, or a container
//! without a usable length, gives no duration.

use memchr::memmem;

/// Unwraps `Result<T, Probe>`, returning the `Probe` from the enclosing function.
macro_rules! take {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(p) => return p,
        }
    };
}

/// Unwraps an `Option`, ending the probe without a duration on `None`.
macro_rules! some {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return Probe::Done(None),
        }
    };
}

/// First window: the start of the file.
pub const HEAD_BYTES: u64 = 65_536;
/// Last window: the end of the file (a maximal Ogg page is 65,307 bytes, so the last page fits).
pub const TAIL_BYTES: u64 = 65_536;
/// Window for a box or chunk found by walking the file (MP4 `moov`, WAV chunks, the frames after a
/// long ID3v2 tag start with a head-sized window instead).
pub const CHUNK_BYTES: u64 = 16_384;
/// Windows one probe may use in total, the head included; the caller stops asking after that.
pub const MAX_WINDOWS: usize = 3;
/// Longer durations are clamped to this (a week), which keeps every sum finite.
pub const MAX_SECONDS: f64 = 7.0 * 86_400.0;

/// Bytes the Ogg tail scan may checksum (two maximal pages).
pub const OGG_CRC_BUDGET: usize = 131_072;
/// EBML elements the Matroska last-cluster search may read in the tail (an encoder's last cluster
/// holds a few hundred blocks).
pub const MKV_ELEMENT_BUDGET: usize = 20_000;

/// Ogg page header length before the segment table.
const OGG_HEADER: usize = 27;
/// `0x02` in an Ogg page's header type: first page of a logical stream.
const OGG_BOS: u8 = 0x02;
/// EBML magic (WebM/Matroska).
const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
const MKV_EBML: u32 = 0x1A45_DFA3;
const MKV_SEGMENT: u32 = 0x1853_8067;
const MKV_INFO: u32 = 0x1549_A966;
const MKV_TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
const MKV_DURATION: u32 = 0x4489;
const MKV_CLUSTER: u32 = 0x1F43_B675;
const MKV_CLUSTER_TIMESTAMP: u32 = 0xE7;
const MKV_SIMPLE_BLOCK: u32 = 0xA3;
const MKV_BLOCK_GROUP: u32 = 0xA0;
const MKV_BLOCK: u32 = 0xA1;
/// Matroska's default timestamp scale (1 ms).
const MKV_DEFAULT_SCALE: u64 = 1_000_000;

/// The container a duration came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Ogg,
    Mp3,
    Adts,
    Amr,
    Wav,
    Flac,
    Mp4,
    Matroska,
}

impl Container {
    /// Name used in logs.
    pub fn name(self) -> &'static str {
        match self {
            Container::Ogg => "Ogg",
            Container::Mp3 => "MP3",
            Container::Adts => "ADTS",
            Container::Amr => "AMR",
            Container::Wav => "WAV",
            Container::Flac => "FLAC",
            Container::Mp4 => "MP4",
            Container::Matroska => "Matroska",
        }
    }
}

/// How far a measured duration can be trusted (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The decoded length follows from the byte count (PCM WAV): an uploader cannot shorten it.
    Exact,
    /// Header fields or an extrapolation: right for encoder output, forgeable by an uploader.
    Claimed,
}

/// A duration read from a container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measured {
    pub container: Container,
    /// Seconds, finite, `0 ≤ seconds ≤ MAX_SECONDS`.
    pub seconds: f64,
    pub trust: Trust,
}

/// Bytes of the file the caller already holds, starting at `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window<'a> {
    pub offset: u64,
    pub bytes: &'a [u8],
}

/// What [`probe`] decided.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Probe {
    /// The duration, or `None` when the file is not a known container or states no usable length.
    Done(Option<Measured>),
    /// Fetch `len` bytes at `offset` (inside the file) and call [`probe`] again with that window added.
    Need { offset: u64, len: u64 },
}

/// Window sizes (the defaults are the constants above; tests shrink them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub head: u64,
    pub tail: u64,
    pub chunk: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            head: HEAD_BYTES,
            tail: TAIL_BYTES,
            chunk: CHUNK_BYTES,
        }
    }
}

/// The duration the container of a `size`-byte file states, from the windows held so far. Call it
/// first with the head window (`offset` 0, up to [`HEAD_BYTES`]), then once more per [`Probe::Need`]
/// answered, at most [`MAX_WINDOWS`] windows in all. It never asks for a range it already holds.
pub fn probe(size: u64, windows: &[Window<'_>]) -> Probe {
    probe_with(Limits::default(), size, windows)
}

/// [`probe`] with explicit window sizes.
pub fn probe_with(limits: Limits, size: u64, windows: &[Window<'_>]) -> Probe {
    if size == 0 {
        return Probe::Done(None);
    }
    let v = View {
        size,
        windows,
        limits,
    };
    let head = take!(v.span(0, 12, limits.head));
    if head.starts_with(b"OggS") {
        ogg(&v)
    } else if head.starts_with(b"fLaC") {
        flac(&v, 0)
    } else if (head.starts_with(b"RIFF") || head.starts_with(b"RF64") || head.starts_with(b"BW64"))
        && head.get(8..12) == Some(b"WAVE".as_slice())
    {
        wav(&v)
    } else if head.get(4..8) == Some(b"ftyp".as_slice()) {
        mp4(&v)
    } else if head.starts_with(&EBML_MAGIC) {
        matroska(&v)
    } else if head.starts_with(b"#!AMR") {
        amr(&v)
    } else if head.starts_with(b"ID3") {
        after_id3(&v)
    } else {
        frames(&v, 0)
    }
}

/// `⏱️ {filename}: …; OpenAI cost {cost}s` (DEBUG): what the container stated and the cost counted.
pub fn duration_log(filename: &str, measured: Option<&Measured>, cost_seconds: f64) -> String {
    match measured {
        Some(m) => format!(
            "\u{23F1}\u{FE0F} {filename}: {} states {:.1}s{}; OpenAI cost {cost_seconds:.0}s",
            m.container.name(),
            m.seconds,
            match m.trust {
                Trust::Exact => "",
                Trust::Claimed => " (claimed)",
            }
        ),
        None => format!(
            "\u{23F1}\u{FE0F} {filename}: no duration in the container; OpenAI cost {cost_seconds:.0}s"
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Sparse view of the file
// ---------------------------------------------------------------------------------------------

struct View<'a> {
    size: u64,
    windows: &'a [Window<'a>],
    limits: Limits,
}

impl<'a> View<'a> {
    /// The bytes from `offset` to the end of the longest held window that contains it, never past
    /// the end of the file.
    fn from(&self, offset: u64) -> Option<&'a [u8]> {
        let in_file = usize::try_from(self.size.checked_sub(offset)?).unwrap_or(usize::MAX);
        let mut best: Option<&'a [u8]> = None;
        for w in self.windows {
            let Some(rel) = offset
                .checked_sub(w.offset)
                .and_then(|r| usize::try_from(r).ok())
            else {
                continue;
            };
            let Some(s) = w.bytes.get(rel..) else {
                continue;
            };
            let s = s.get(..s.len().min(in_file)).unwrap_or(s);
            if !s.is_empty() && best.is_none_or(|b| s.len() > b.len()) {
                best = Some(s);
            }
        }
        best
    }

    /// Exactly `len` bytes at `offset`, when one held window contains them.
    fn get(&self, offset: u64, len: usize) -> Option<&'a [u8]> {
        self.from(offset)?.get(..len)
    }

    /// Exactly `len` bytes at `offset`, else the request for a window there.
    fn bytes(&self, offset: u64, len: usize) -> Result<&'a [u8], Probe> {
        let want = self.limits.chunk.max(len as u64);
        self.get(offset, len).ok_or_else(|| self.need(offset, want))
    }

    /// The held bytes from `offset`, provided there are at least `at_least` of them (fewer when the
    /// file ends first), else the request for a `want`-byte window there.
    fn span(&self, offset: u64, at_least: u64, want: u64) -> Result<&'a [u8], Probe> {
        let remaining = self.size.saturating_sub(offset);
        match self.from(offset) {
            Some(b) if b.len() as u64 >= at_least.min(remaining) => Ok(b),
            _ => Err(self.need(offset, want.max(at_least))),
        }
    }

    /// The bytes from `offset` to the end of the file.
    fn to_end(&self, offset: u64) -> Result<&'a [u8], Probe> {
        let remaining = self.size.saturating_sub(offset);
        self.span(offset, remaining, remaining)
    }

    /// Asks for `len` bytes at `offset` (clipped to the file); ends the probe instead when that range
    /// is outside the file or already held (its bytes then simply do not parse).
    fn need(&self, offset: u64, len: u64) -> Probe {
        if offset >= self.size {
            return Probe::Done(None);
        }
        let len = len.clamp(1, self.size - offset);
        let held = self.from(offset).map_or(0, |b| b.len() as u64);
        if held >= len {
            return Probe::Done(None);
        }
        Probe::Need { offset, len }
    }
}

/// A finished probe with a duration (clamped to [`MAX_SECONDS`]); none for a non-finite or negative
/// value.
fn done(container: Container, seconds: f64, trust: Trust) -> Probe {
    if seconds.is_finite() && seconds >= 0.0 {
        Probe::Done(Some(Measured {
            container,
            seconds: seconds.min(MAX_SECONDS),
            trust,
        }))
    } else {
        Probe::Done(None)
    }
}

fn byte(b: &[u8], at: usize) -> Option<u8> {
    b.get(at).copied()
}

fn array<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16le(b: &[u8], at: usize) -> Option<u16> {
    array(b, at).map(u16::from_le_bytes)
}

fn u32le(b: &[u8], at: usize) -> Option<u32> {
    array(b, at).map(u32::from_le_bytes)
}

fn u64le(b: &[u8], at: usize) -> Option<u64> {
    array(b, at).map(u64::from_le_bytes)
}

fn u16be(b: &[u8], at: usize) -> Option<u16> {
    array(b, at).map(u16::from_be_bytes)
}

fn u32be(b: &[u8], at: usize) -> Option<u32> {
    array(b, at).map(u32::from_be_bytes)
}

fn u64be(b: &[u8], at: usize) -> Option<u64> {
    array(b, at).map(u64::from_be_bytes)
}

// ---------------------------------------------------------------------------------------------
// Ogg (RFC 3533; Opus RFC 7845, Vorbis I, Ogg FLAC mapping, Speex)
// ---------------------------------------------------------------------------------------------

/// CRC-32 of Ogg pages: polynomial 0x04C11DB7, no reflection, initial value 0, no final xor.
static OGG_CRC: [u32; 256] = ogg_crc_table();

#[allow(clippy::indexing_slicing)] // compile-time table: `i < 256` indexes a 256-entry array
const fn ogg_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04C1_1DB7
            } else {
                r << 1
            };
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

/// The Ogg CRC of `page` with its checksum field (bytes 22..26) taken as zero.
pub fn ogg_crc(page: &[u8]) -> u32 {
    page.iter().enumerate().fold(0u32, |crc, (i, &b)| {
        let b = if (22..26).contains(&i) { 0 } else { b };
        let idx = usize::from(((crc >> 24) as u8) ^ b);
        (crc << 8) ^ OGG_CRC.get(idx).copied().unwrap_or(0)
    })
}

struct OggPage<'a> {
    header_type: u8,
    granule: u64,
    serial: u32,
    /// Whole page length (header, segment table and body).
    len: usize,
    body: &'a [u8],
}

/// Length of the Ogg page at the start of `b` from its header alone, when the whole page is in `b`
/// (no checksum yet).
fn ogg_page_len(b: &[u8]) -> Option<usize> {
    if !b.starts_with(b"OggS") || byte(b, 4)? != 0 {
        return None;
    }
    let segments = usize::from(byte(b, 26)?);
    let table = b.get(OGG_HEADER..OGG_HEADER + segments)?;
    let body_len: usize = table.iter().map(|&s| usize::from(s)).sum();
    let len = OGG_HEADER + segments + body_len;
    (len <= b.len()).then_some(len)
}

/// The whole, checksum-valid Ogg page at the start of `b`.
fn ogg_page(b: &[u8]) -> Option<OggPage<'_>> {
    let len = ogg_page_len(b)?;
    let page = b.get(..len)?;
    if ogg_crc(page) != u32le(b, 22)? {
        return None;
    }
    let segments = usize::from(byte(b, 26)?);
    Some(OggPage {
        header_type: byte(b, 5)?,
        granule: u64le(b, 6)?,
        serial: u32le(b, 14)?,
        len,
        body: page.get(OGG_HEADER + segments..)?,
    })
}

/// `(granule rate, samples to skip)` of an audio stream from its identification packet.
fn ogg_codec(packet: &[u8]) -> Option<(f64, u64)> {
    if packet.starts_with(b"OpusHead") {
        // Granule positions count 48 kHz samples, pre-skip included.
        return Some((48_000.0, u64::from(u16le(packet, 10)?)));
    }
    let rate = if packet.starts_with(b"\x01vorbis") {
        u32le(packet, 12)?
    } else if packet.starts_with(b"\x7fFLAC") && packet.get(9..13) == Some(b"fLaC".as_slice()) {
        streaminfo(packet.get(13..)?)?.0
    } else if packet.starts_with(b"Speex   ") {
        u32le(packet, 36)?
    } else {
        return None;
    };
    (rate > 0).then_some((f64::from(rate), 0))
}

/// Opus/Vorbis/FLAC/Speex in Ogg: the granule position of the audio stream's last page.
fn ogg(v: &View<'_>) -> Probe {
    let head = take!(v.span(0, v.limits.chunk, v.limits.head));
    // All first pages (BOS) come before any data page; the first audio stream is the one measured.
    let mut off = 0usize;
    let mut audio: Option<(u32, f64, u64)> = None;
    for _ in 0..16 {
        let Some(page) = head.get(off..).and_then(ogg_page) else {
            break;
        };
        if page.header_type & OGG_BOS == 0 {
            break;
        }
        if audio.is_none() {
            audio = ogg_codec(page.body).map(|(rate, skip)| (page.serial, rate, skip));
        }
        off += page.len;
    }
    let (serial, rate, skip) = some!(audio);
    let tail_start = v.size.saturating_sub(v.limits.tail);
    let tail = take!(v.to_end(tail_start));
    // The stream's last page, searched from the end: an encoder's file needs one or two checksums,
    // and the budget keeps crafted data full of fake page headers from making the scan quadratic
    // (running out only means no duration, i.e. the conservative estimate).
    let finder = memmem::FinderRev::new(b"OggS");
    let mut budget = OGG_CRC_BUDGET;
    let mut granule: Option<u64> = None;
    for start in finder.rfind_iter(tail) {
        let Some(rest) = tail.get(start..) else {
            break;
        };
        let Some(len) = ogg_page_len(rest) else {
            continue;
        };
        if len > budget {
            break;
        }
        budget -= len;
        if let Some(page) = ogg_page(rest) {
            // -1 marks a page on which no packet ends.
            if page.serial == serial && page.granule != u64::MAX {
                granule = Some(page.granule);
                break;
            }
        }
    }
    let samples = some!(granule).saturating_sub(skip);
    done(Container::Ogg, samples as f64 / rate, Trust::Claimed)
}

// ---------------------------------------------------------------------------------------------
// MP3, ADTS (frame-based streams), ID3v2
// ---------------------------------------------------------------------------------------------

/// Total length of the ID3v2 tag at the start of `b` (header, body and optional footer).
fn id3v2_len(b: &[u8]) -> Option<u64> {
    if !b.starts_with(b"ID3") {
        return None;
    }
    let flags = byte(b, 5)?;
    let size = b.get(6..10)?;
    if size.iter().any(|&x| x & 0x80 != 0) {
        return None;
    }
    let body = size
        .iter()
        .fold(0u64, |acc, &x| (acc << 7) | u64::from(x & 0x7F));
    let footer = if flags & 0x10 != 0 { 10 } else { 0 };
    Some(10 + body + footer)
}

/// ID3v2 tags (album art can make them long), then FLAC or a frame-based stream.
fn after_id3(v: &View<'_>) -> Probe {
    let mut off = 0u64;
    for _ in 0..4 {
        let header = take!(v.bytes(off, 10));
        let Some(len) = id3v2_len(header) else {
            break;
        };
        off = some!(off.checked_add(len));
    }
    let start = take!(v.span(off, 4, v.limits.head));
    if start.starts_with(b"fLaC") {
        flac(v, off)
    } else {
        frames(v, off)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    container: Container,
    /// Fields every frame of one stream shares (version, layer, rate index; or the ADTS profile).
    stream: u32,
    sample_rate: u32,
    /// PCM samples one frame decodes to.
    samples: u32,
    len: usize,
    /// MPEG-1 (Xing offsets differ from MPEG-2/2.5).
    mpeg1: bool,
    mono: bool,
}

const MPEG_RATES: [[u32; 3]; 3] = [
    [44_100, 48_000, 32_000], // MPEG-1
    [22_050, 24_000, 16_000], // MPEG-2
    [11_025, 12_000, 8_000],  // MPEG-2.5
];
/// kbps by bitrate index: MPEG-1 layers I, II, III, then MPEG-2/2.5 layer I, layers II and III.
const MPEG_KBPS: [[u16; 15]; 5] = [
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];
const ADTS_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// An MPEG audio frame header (layers I–III, MPEG-1/2/2.5; free-format frames are not accepted).
fn mpeg_frame(h: &[u8]) -> Option<Frame> {
    let (b1, b2, b3) = (byte(h, 1)?, byte(h, 2)?, byte(h, 3)?);
    if byte(h, 0)? != 0xFF || b1 & 0xE0 != 0xE0 {
        return None;
    }
    let version = (b1 >> 3) & 0x03; // 0: MPEG-2.5, 1: reserved, 2: MPEG-2, 3: MPEG-1
    let layer_bits = (b1 >> 1) & 0x03; // 1: III, 2: II, 3: I
    let bitrate_index = usize::from(b2 >> 4);
    let rate_bits = (b2 >> 2) & 0x03;
    let rate_index = usize::from(rate_bits);
    if version == 1 || layer_bits == 0 || bitrate_index == 0 || bitrate_index == 15 {
        return None;
    }
    let mpeg1 = version == 3;
    let version_row = match version {
        3 => 0,
        2 => 1,
        _ => 2,
    };
    let sample_rate = *MPEG_RATES.get(version_row)?.get(rate_index)?;
    let layer = 4 - layer_bits; // 1, 2 or 3
    let table = match (mpeg1, layer) {
        (true, 1) => 0,
        (true, 2) => 1,
        (true, _) => 2,
        (false, 1) => 3,
        (false, _) => 4,
    };
    let bitrate = u32::from(*MPEG_KBPS.get(table)?.get(bitrate_index)?) * 1_000;
    let padding = u32::from((b2 >> 1) & 0x01);
    let samples: u32 = match (layer, mpeg1) {
        (1, _) => 384,
        (2, _) | (3, true) => 1_152,
        _ => 576,
    };
    let len = if layer == 1 {
        (12 * bitrate / sample_rate + padding) * 4
    } else {
        samples / 8 * bitrate / sample_rate + padding
    };
    Some(Frame {
        container: Container::Mp3,
        stream: (u32::from(version) << 8) | (u32::from(layer_bits) << 4) | u32::from(rate_bits),
        sample_rate,
        samples,
        len: usize::try_from(len).ok()?,
        mpeg1,
        mono: b3 >> 6 == 0x03,
    })
}

/// An ADTS (AAC) frame header.
fn adts_frame(h: &[u8]) -> Option<Frame> {
    let (b1, b2, b3, b4, b5, b6) = (
        byte(h, 1)?,
        byte(h, 2)?,
        byte(h, 3)?,
        byte(h, 4)?,
        byte(h, 5)?,
        byte(h, 6)?,
    );
    if byte(h, 0)? != 0xFF || b1 & 0xF6 != 0xF0 {
        return None;
    }
    let rate_bits = (b2 >> 2) & 0x0F;
    let sample_rate = *ADTS_RATES.get(usize::from(rate_bits))?;
    let header = if b1 & 0x01 == 0 { 9 } else { 7 };
    let len = (usize::from(b3 & 0x03) << 11) | (usize::from(b4) << 3) | usize::from(b5 >> 5);
    if len <= header {
        return None;
    }
    let blocks = u32::from(b6 & 0x03) + 1;
    Some(Frame {
        container: Container::Adts,
        stream: (u32::from(b2 >> 6) << 8) | (u32::from(b2 & 0x01) << 4) | u32::from(rate_bits),
        sample_rate,
        samples: 1_024 * blocks,
        len,
        mpeg1: false,
        mono: false,
    })
}

fn frame_at(b: &[u8], at: usize) -> Option<Frame> {
    let h = b.get(at..)?;
    adts_frame(h).or_else(|| mpeg_frame(h))
}

/// True when the frame at `at` starts a run of consistent frames: three more, or as many as fit
/// before the held bytes end (at least one, or the first frame ends exactly there).
fn frame_run(b: &[u8], at: usize, first: &Frame) -> bool {
    let mut pos = at;
    let mut len = first.len;
    for checked in 0..3 {
        pos = match pos.checked_add(len) {
            Some(p) => p,
            None => return false,
        };
        if pos.saturating_add(4) > b.len() {
            return checked > 0 || pos == b.len();
        }
        match frame_at(b, pos) {
            Some(next) if next.stream == first.stream => len = next.len,
            _ => return false,
        }
    }
    true
}

/// The first frame of a consistent run in `b`.
fn first_frame(b: &[u8]) -> Option<(usize, Frame)> {
    let mut from = 0usize;
    while let Some(found) = b.get(from..).and_then(|rest| memchr::memchr(0xFF, rest)) {
        let at = from + found;
        if let Some(frame) = frame_at(b, at) {
            if frame_run(b, at, &frame) {
                return Some((at, frame));
            }
        }
        from = at + 1;
    }
    None
}

/// Frames counted by a Xing/Info or VBRI header in the first MPEG layer III frame.
fn vbr_header_frames(frame: &[u8], f: &Frame) -> Option<u64> {
    if f.container != Container::Mp3 || f.samples == 384 {
        return None;
    }
    let side_info = match (f.mpeg1, f.mono) {
        (true, true) => 17,
        (true, false) => 32,
        (false, true) => 9,
        (false, false) => 17,
    };
    let xing = frame.get(4 + side_info..).unwrap_or_default();
    if xing.starts_with(b"Xing") || xing.starts_with(b"Info") {
        let flags = u32be(xing, 4)?;
        return (flags & 0x01 != 0)
            .then(|| u32be(xing, 8))
            .flatten()
            .filter(|&n| n > 0)
            .map(u64::from);
    }
    let vbri = frame.get(36..).unwrap_or_default();
    if vbri.starts_with(b"VBRI") {
        return u32be(vbri, 14).filter(|&n| n > 0).map(u64::from);
    }
    None
}

/// MP3 or ADTS from `start`: the VBR header's frame count, else the file's frame count estimated
/// from the average size of the frames in the window.
fn frames(v: &View<'_>, start: u64) -> Probe {
    let b = take!(v.span(start, v.limits.chunk, v.limits.head));
    let (at, first) = some!(first_frame(b));
    let samples_per_second = f64::from(first.sample_rate);
    if let Some(n) = b.get(at..).and_then(|f| vbr_header_frames(f, &first)) {
        let seconds = n as f64 * f64::from(first.samples) / samples_per_second;
        return done(first.container, seconds, Trust::Claimed);
    }
    let mut pos = at;
    let (mut count, mut bytes, mut samples) = (0u64, 0u64, 0u64);
    while let Some(f) = frame_at(b, pos).filter(|f| f.stream == first.stream) {
        let Some(end) = pos.checked_add(f.len).filter(|&e| e <= b.len()) else {
            break;
        };
        count += 1;
        bytes += f.len as u64;
        samples += u64::from(f.samples);
        pos = end;
    }
    if count == 0 || bytes == 0 {
        return Probe::Done(None);
    }
    let audio_bytes = v.size.saturating_sub(start.saturating_add(at as u64));
    let seconds = audio_bytes as f64 * (samples as f64 / bytes as f64) / samples_per_second;
    done(first.container, seconds, Trust::Claimed)
}

// ---------------------------------------------------------------------------------------------
// AMR (RFC 4867 storage format)
// ---------------------------------------------------------------------------------------------

/// Frame sizes (TOC byte included) by frame type; each frame is 20 ms.
const AMR_NB_FRAME: [u8; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 1, 1, 1, 1, 1, 1, 1];
const AMR_WB_FRAME: [u8; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 1, 1, 1, 1, 1, 1];

fn amr(v: &View<'_>) -> Probe {
    let b = take!(v.span(0, v.limits.chunk, v.limits.head));
    let (table, start) = if b.starts_with(b"#!AMR\n") {
        (&AMR_NB_FRAME, 6usize)
    } else if b.starts_with(b"#!AMR-WB\n") {
        (&AMR_WB_FRAME, 9usize)
    } else {
        return Probe::Done(None);
    };
    let mut pos = start;
    let (mut count, mut bytes) = (0u64, 0u64);
    while let Some(&toc) = b.get(pos) {
        let len = usize::from(*some!(table.get(usize::from((toc >> 3) & 0x0F))));
        if pos + len > b.len() {
            break;
        }
        count += 1;
        bytes += len as u64;
        pos += len;
    }
    if count == 0 {
        return Probe::Done(None);
    }
    let frames = v.size.saturating_sub(start as u64) as f64 * count as f64 / bytes as f64;
    done(Container::Amr, frames * 0.02, Trust::Claimed)
}

// ---------------------------------------------------------------------------------------------
// FLAC
// ---------------------------------------------------------------------------------------------

/// `(sample rate, total samples)` from a STREAMINFO block (4-byte block header first).
fn streaminfo(block: &[u8]) -> Option<(u32, u64)> {
    if byte(block, 0)? & 0x7F != 0 {
        return None;
    }
    let info = block.get(4..38)?;
    let rate = (u32::from(byte(info, 10)?) << 12)
        | (u32::from(byte(info, 11)?) << 4)
        | (u32::from(byte(info, 12)?) >> 4);
    let total = (u64::from(byte(info, 13)? & 0x0F) << 32) | u64::from(u32be(info, 14)?);
    Some((rate, total))
}

fn flac(v: &View<'_>, start: u64) -> Probe {
    let b = take!(v.bytes(start, 42));
    let (rate, total) = some!(b.get(4..).and_then(streaminfo));
    if rate == 0 || total == 0 {
        return Probe::Done(None);
    }
    done(
        Container::Flac,
        total as f64 / f64::from(rate),
        Trust::Claimed,
    )
}

// ---------------------------------------------------------------------------------------------
// WAV (RIFF, RF64/BW64)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct WavFormat {
    tag: u16,
    channels: u16,
    rate: u32,
    byte_rate: u32,
    bits: u16,
}

fn wav_format(b: &[u8]) -> Option<WavFormat> {
    let mut tag = u16le(b, 0)?;
    if tag == 0xFFFE {
        // WAVE_FORMAT_EXTENSIBLE: the sub-format GUID starts with the format tag.
        tag = u16le(b, 24)?;
    }
    Some(WavFormat {
        tag,
        channels: u16le(b, 2)?,
        rate: u32le(b, 4)?,
        byte_rate: u32le(b, 8)?,
        bits: u16le(b, 14)?,
    })
}

fn wav(v: &View<'_>) -> Probe {
    let mut off = 12u64;
    let mut format: Option<WavFormat> = None;
    let mut fact: Option<u32> = None;
    for _ in 0..64 {
        let chunk = take!(v.bytes(off, 8));
        let len = u64::from(some!(u32le(chunk, 4)));
        let body = off + 8;
        match chunk.get(..4) {
            Some(b"fmt ") => {
                let want = usize::try_from(len.min(40)).unwrap_or(40);
                format = wav_format(take!(v.bytes(body, want)));
            }
            Some(b"fact") => fact = u32le(take!(v.bytes(body, 4)), 0),
            Some(b"data") => return wav_duration(v, format, fact, body),
            _ => {}
        }
        off = some!(body.checked_add(len + (len & 1)));
        if off >= v.size {
            break;
        }
    }
    Probe::Done(None)
}

/// PCM (and G.711) lasts as long as the bytes after the `data` header take to play: an upper bound
/// a decoder cannot exceed. Compressed formats use the `fact` sample count, else the byte rate.
fn wav_duration(v: &View<'_>, format: Option<WavFormat>, fact: Option<u32>, data: u64) -> Probe {
    let f = some!(format);
    let bytes = v.size.saturating_sub(data) as f64;
    match f.tag {
        1 | 3 | 6 | 7 => {
            let sample_bytes = if matches!(f.tag, 6 | 7) {
                1
            } else {
                u64::from(f.bits).div_ceil(8)
            };
            let frame = u64::from(f.channels) * sample_bytes;
            if frame == 0 || f.rate == 0 {
                return Probe::Done(None);
            }
            done(
                Container::Wav,
                bytes / (f64::from(f.rate) * frame as f64),
                Trust::Exact,
            )
        }
        _ => match fact.filter(|&n| n > 0 && n != u32::MAX) {
            Some(n) if f.rate > 0 => done(
                Container::Wav,
                f64::from(n) / f64::from(f.rate),
                Trust::Claimed,
            ),
            _ if f.byte_rate > 0 => done(
                Container::Wav,
                bytes / f64::from(f.byte_rate),
                Trust::Claimed,
            ),
            _ => Probe::Done(None),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// MP4 / M4A / 3GP / MOV (ISO base media file format)
// ---------------------------------------------------------------------------------------------

/// `(type, total length, header length)` of the box at `off`; a size-0 box runs to `end`.
fn mp4_box(v: &View<'_>, off: u64, end: u64) -> Result<Option<([u8; 4], u64, u64)>, Probe> {
    let h = v.bytes(off, 8)?;
    let (Some(size), Some(kind)) = (u32be(h, 0), array::<4>(h, 4)) else {
        return Ok(None);
    };
    let (len, header) = match size {
        0 => (end.saturating_sub(off), 8),
        1 => match u64be(v.bytes(off + 8, 8)?, 0) {
            Some(large) => (large, 16),
            None => return Ok(None),
        },
        n => (u64::from(n), 8),
    };
    Ok((len >= header).then_some((kind, len, header)))
}

fn mp4(v: &View<'_>) -> Probe {
    let mut off = 0u64;
    for _ in 0..64 {
        if off >= v.size {
            break;
        }
        let (kind, len, header) = some!(take!(mp4_box(v, off, v.size)));
        if &kind == b"moov" {
            return mvhd(v, off + header, off.saturating_add(len));
        }
        off = some!(off.checked_add(len));
    }
    Probe::Done(None)
}

fn mvhd(v: &View<'_>, start: u64, end: u64) -> Probe {
    let mut off = start;
    for _ in 0..32 {
        if off.saturating_add(8) > end {
            break;
        }
        let (kind, len, header) = some!(take!(mp4_box(v, off, end)));
        if &kind == b"mvhd" {
            let b = take!(v.bytes(off + header, 32));
            let (timescale, duration) = if byte(b, 0) == Some(1) {
                (some!(u32be(b, 20)), some!(u64be(b, 24)))
            } else {
                let d = some!(u32be(b, 16));
                // All ones: duration unknown.
                (
                    some!(u32be(b, 12)),
                    if d == u32::MAX { 0 } else { u64::from(d) },
                )
            };
            if timescale == 0 || duration == 0 || duration == u64::MAX {
                return Probe::Done(None);
            }
            return done(
                Container::Mp4,
                duration as f64 / f64::from(timescale),
                Trust::Claimed,
            );
        }
        off = some!(off.checked_add(len));
    }
    Probe::Done(None)
}

// ---------------------------------------------------------------------------------------------
// WebM / Matroska (EBML)
// ---------------------------------------------------------------------------------------------

struct Element {
    id: u32,
    /// `None`: unknown size (live streams).
    size: Option<u64>,
    header: usize,
}

/// An EBML variable-size integer: `(value or None for "unknown", length)`.
fn vint(b: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = byte(b, 0)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let mask = if len >= 8 { 0 } else { 0xFFu8 >> len };
    let mut value = u64::from(first & mask);
    let mut all_ones = first & mask == mask;
    for i in 1..len {
        let x = byte(b, i)?;
        value = (value << 8) | u64::from(x);
        all_ones &= x == 0xFF;
    }
    Some(((!all_ones).then_some(value), len))
}

fn element(b: &[u8]) -> Option<Element> {
    let first = byte(b, 0)?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = b
        .get(..id_len)?
        .iter()
        .fold(0u32, |acc, &x| (acc << 8) | u32::from(x));
    let (size, size_len) = vint(b.get(id_len..)?)?;
    Some(Element {
        id,
        size,
        header: id_len + size_len,
    })
}

/// The data of a known-size element starting at `off` in `b`, and the offset after it.
fn element_data<'a>(b: &'a [u8], off: usize, e: &Element) -> Option<(&'a [u8], usize)> {
    let start = off.checked_add(e.header)?;
    let end = start.checked_add(usize::try_from(e.size?).ok()?)?;
    Some((b.get(start..end)?, end))
}

fn ebml_uint(data: &[u8]) -> Option<u64> {
    (data.len() <= 8).then(|| data.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x)))
}

fn ebml_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        4 => Some(f64::from(f32::from_be_bytes(data.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
        _ => None,
    }
}

/// `(timestamp scale, duration in scale units)` from an `Info` element's data.
fn mkv_info(data: &[u8]) -> (Option<u64>, Option<f64>) {
    let (mut scale, mut duration) = (None, None);
    let mut off = 0usize;
    for _ in 0..64 {
        let Some(e) = data.get(off..).and_then(element) else {
            break;
        };
        let Some((value, next)) = element_data(data, off, &e) else {
            break;
        };
        match e.id {
            MKV_TIMESTAMP_SCALE => scale = ebml_uint(value).filter(|&s| s > 0),
            MKV_DURATION => duration = ebml_float(value),
            _ => {}
        }
        off = next;
    }
    (scale, duration)
}

/// The relative timestamp of a `SimpleBlock` or `Block`: track number, then a signed 16-bit value.
fn block_timestamp(data: &[u8]) -> Option<i64> {
    let (track, len) = vint(data)?;
    track?;
    u16be(data, len).map(|t| i64::from(t as i16))
}

/// Cluster timestamp plus its largest block timestamp, for the cluster starting at `b`. Each child
/// read takes one unit of `budget`; running out gives no answer (a partial walk could under-count).
fn cluster_ticks(b: &[u8], budget: &mut usize) -> Option<u64> {
    let cluster = element(b)?;
    if cluster.id != MKV_CLUSTER {
        return None;
    }
    let end = cluster
        .size
        .and_then(|s| usize::try_from(s).ok())
        .and_then(|s| s.checked_add(cluster.header))
        .map_or(b.len(), |e| e.min(b.len()));
    let mut off = cluster.header;
    let (mut base, mut latest) = (None, 0i64);
    while off < end {
        *budget = budget.checked_sub(1)?;
        let Some(e) = b.get(off..end).and_then(element) else {
            break;
        };
        if e.id == MKV_CLUSTER {
            break; // the next cluster of an unknown-size one
        }
        let Some((data, next)) = element_data(b, off, &e) else {
            break;
        };
        match e.id {
            MKV_CLUSTER_TIMESTAMP => base = ebml_uint(data),
            MKV_SIMPLE_BLOCK => {
                latest = latest.max(block_timestamp(data).unwrap_or(0));
            }
            MKV_BLOCK_GROUP => {
                if let Some(t) = element(data)
                    .filter(|inner| inner.id == MKV_BLOCK)
                    .and_then(|inner| element_data(data, 0, &inner))
                    .and_then(|(block, _)| block_timestamp(block))
                {
                    latest = latest.max(t);
                }
            }
            _ => {}
        }
        off = next;
    }
    Some(base?.saturating_add(u64::try_from(latest).unwrap_or(0)))
}

fn matroska(v: &View<'_>) -> Probe {
    let head = take!(v.span(0, v.limits.chunk, v.limits.head));
    let ebml = some!(element(head));
    if ebml.id != MKV_EBML {
        return Probe::Done(None);
    }
    let (_, mut off) = some!(element_data(head, 0, &ebml));
    let segment = some!(head.get(off..).and_then(element));
    if segment.id != MKV_SEGMENT {
        return Probe::Done(None);
    }
    off += segment.header;
    let mut scale = MKV_DEFAULT_SCALE;
    let mut duration = None;
    for _ in 0..64 {
        let Some(e) = head.get(off..).and_then(element) else {
            break;
        };
        if e.id == MKV_CLUSTER {
            break;
        }
        let Some((data, next)) = element_data(head, off, &e) else {
            break;
        };
        if e.id == MKV_INFO {
            let (s, d) = mkv_info(data);
            scale = s.unwrap_or(scale);
            duration = d;
            break;
        }
        off = next;
    }
    let ns_per_tick = scale as f64;
    if let Some(d) = duration.filter(|d| d.is_finite() && *d > 0.0) {
        return done(Container::Matroska, d * ns_per_tick / 1e9, Trust::Claimed);
    }
    // No duration (live recordings, MediaRecorder): the last cluster in the tail. The element budget
    // keeps crafted data full of fake cluster IDs from making the search quadratic.
    let tail = take!(v.to_end(v.size.saturating_sub(v.limits.tail)));
    let finder = memmem::FinderRev::new(&[0x1F, 0x43, 0xB6, 0x75]);
    let mut budget = MKV_ELEMENT_BUDGET;
    let mut ticks = None;
    for at in finder.rfind_iter(tail) {
        if budget == 0 {
            break;
        }
        if let Some(t) = tail.get(at..).and_then(|b| cluster_ticks(b, &mut budget)) {
            ticks = Some(t);
            break;
        }
    }
    let ticks = some!(ticks);
    done(
        Container::Matroska,
        ticks as f64 * ns_per_tick / 1e9,
        Trust::Claimed,
    )
}
