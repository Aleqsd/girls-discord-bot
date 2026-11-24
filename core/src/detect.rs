//! Voice detection (spec §5.1), spoilers, the text health command, upload MIME types, the CDN host
//! allow-list and audio container signatures.

use crate::text::py_strip;

/// The attachment fields the detection rules read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AttachmentMeta<'a> {
    pub filename: &'a str,
    pub content_type: Option<&'a str>,
    /// `duration_secs` is present and not null.
    pub has_duration: bool,
    /// `waveform` is present and not null.
    pub has_waveform: bool,
    /// Attachment flags (`IS_SPOILER` = 1 << 3).
    pub flags: u64,
}

/// Extensions accepted by the filename rule (compared after ASCII lower-casing).
pub const VOICE_EXTENSIONS: [&str; 5] = [".ogg", ".mp3", ".wav", ".m4a", ".webm"];

/// Attachment flag `IS_SPOILER`.
pub const ATTACHMENT_FLAG_IS_SPOILER: u64 = 1 << 3;

/// discord.py `Attachment.is_voice_message()`: `duration_secs` **and** `waveform` present.
pub fn is_voice_message(att: &AttachmentMeta<'_>) -> bool {
    att.has_duration && att.has_waveform
}

fn audio_content_type(att: &AttachmentMeta<'_>) -> bool {
    att.content_type.is_some_and(|c| c.starts_with("audio/"))
}

fn ogg_content_type(att: &AttachmentMeta<'_>) -> bool {
    att.content_type == Some("application/ogg")
}

fn octet_content_type(att: &AttachmentMeta<'_>) -> bool {
    att.content_type == Some("application/octet-stream")
}

fn voice_extension(filename: &str) -> bool {
    let bytes = filename.as_bytes();
    VOICE_EXTENSIONS.iter().any(|ext| {
        bytes.len() >= ext.len()
            && bytes
                .get(bytes.len() - ext.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(ext.as_bytes()))
    })
}

/// The spec §5.1 voice-candidate rule (`bot.py:97-116`), quirks included: a case-sensitive `audio/`
/// prefix, exact `application/ogg` / `application/octet-stream`, then the lower-cased extension list.
pub fn is_voice(att: &AttachmentMeta<'_>) -> bool {
    is_voice_message(att)
        || audio_content_type(att)
        || ogg_content_type(att)
        || octet_content_type(att)
        || voice_extension(att.filename)
}

/// True when the attachment matched the voice rule **only** through `application/octet-stream`.
/// Such files get the signature sniff before any AI call (B3).
pub fn octet_only(att: &AttachmentMeta<'_>) -> bool {
    octet_content_type(att)
        && !is_voice_message(att)
        && !audio_content_type(att)
        && !ogg_content_type(att)
        && !voice_extension(att.filename)
}

/// discord.py `Attachment.is_spoiler()`: `SPOILER_` filename prefix or the `IS_SPOILER` flag.
pub fn is_spoiler(filename: &str, flags: u64) -> bool {
    filename.starts_with("SPOILER_") || flags & ATTACHMENT_FLAG_IS_SPOILER != 0
}

/// `content.strip().lower() in {"!health", "!ping"}`, with Python whitespace and ASCII case folding
/// (equal to Python's `.lower()` test for these two targets).
pub fn is_health_command(content: &str) -> bool {
    let s = py_strip(content);
    crate::strings::S3_HEALTH_TRIGGERS
        .iter()
        .any(|t| s.eq_ignore_ascii_case(t))
}

// ---------------------------------------------------------------------------------------------
// Upload MIME type (httpx `guess_content_type`, i.e. Python `mimetypes.guess_type(filename)[0]`)
// ---------------------------------------------------------------------------------------------

/// Python 3.13 `mimetypes` strict defaults, plus the audio entries Python reads from the host's
/// system tables (`.ogg`, `.oga`, `.m4a`, `.flac`, `.weba`, `.mka`, `.amr`, `.mpga`), which the
/// built-in defaults lack. Sorted by extension (without the dot) for binary search.
const MIME_TABLE: &[(&str, &str)] = &[
    ("3g2", "audio/3gpp2"),
    ("3gp", "audio/3gpp"),
    ("3gpp", "audio/3gpp"),
    ("3gpp2", "audio/3gpp2"),
    ("a", "application/octet-stream"),
    ("aac", "audio/aac"),
    ("adts", "audio/aac"),
    ("ai", "application/postscript"),
    ("aif", "audio/x-aiff"),
    ("aifc", "audio/x-aiff"),
    ("aiff", "audio/x-aiff"),
    ("amr", "audio/amr"),
    ("ass", "audio/aac"),
    ("au", "audio/basic"),
    ("avi", "video/x-msvideo"),
    ("avif", "image/avif"),
    ("bat", "text/plain"),
    ("bcpio", "application/x-bcpio"),
    ("bin", "application/octet-stream"),
    ("bmp", "image/bmp"),
    ("c", "text/plain"),
    ("cdf", "application/x-netcdf"),
    ("cpio", "application/x-cpio"),
    ("csh", "application/x-csh"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("dll", "application/octet-stream"),
    ("doc", "application/msword"),
    ("dot", "application/msword"),
    ("dvi", "application/x-dvi"),
    ("eml", "message/rfc822"),
    ("eps", "application/postscript"),
    ("etx", "text/x-setext"),
    ("exe", "application/octet-stream"),
    ("flac", "audio/flac"),
    ("gif", "image/gif"),
    ("gtar", "application/x-gtar"),
    ("h", "text/plain"),
    ("h5", "application/x-hdf5"),
    ("hdf", "application/x-hdf"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/vnd.microsoft.icon"),
    ("ief", "image/ief"),
    ("jpe", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("ksh", "text/plain"),
    ("latex", "application/x-latex"),
    ("loas", "audio/aac"),
    ("m1v", "video/mpeg"),
    ("m3u", "application/vnd.apple.mpegurl"),
    ("m3u8", "application/vnd.apple.mpegurl"),
    ("m4a", "audio/mp4"),
    ("man", "application/x-troff-man"),
    ("markdown", "text/markdown"),
    ("md", "text/markdown"),
    ("me", "application/x-troff-me"),
    ("mht", "message/rfc822"),
    ("mhtml", "message/rfc822"),
    ("mif", "application/x-mif"),
    ("mjs", "text/javascript"),
    ("mka", "audio/x-matroska"),
    ("mov", "video/quicktime"),
    ("movie", "video/x-sgi-movie"),
    ("mp2", "audio/mpeg"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("mpa", "video/mpeg"),
    ("mpe", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("mpg", "video/mpeg"),
    ("mpga", "audio/mpeg"),
    ("ms", "application/x-troff-ms"),
    ("n3", "text/n3"),
    ("nc", "application/x-netcdf"),
    ("nq", "application/n-quads"),
    ("nt", "application/n-triples"),
    ("nws", "message/rfc822"),
    ("o", "application/octet-stream"),
    ("obj", "application/octet-stream"),
    ("oda", "application/oda"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/opus"),
    ("p12", "application/x-pkcs12"),
    ("p7c", "application/pkcs7-mime"),
    ("pbm", "image/x-portable-bitmap"),
    ("pdf", "application/pdf"),
    ("pfx", "application/x-pkcs12"),
    ("pgm", "image/x-portable-graymap"),
    ("pl", "text/plain"),
    ("png", "image/png"),
    ("pnm", "image/x-portable-anymap"),
    ("pot", "application/vnd.ms-powerpoint"),
    ("ppa", "application/vnd.ms-powerpoint"),
    ("ppm", "image/x-portable-pixmap"),
    ("pps", "application/vnd.ms-powerpoint"),
    ("ppt", "application/vnd.ms-powerpoint"),
    ("ps", "application/postscript"),
    ("pwz", "application/vnd.ms-powerpoint"),
    ("py", "text/x-python"),
    ("pyc", "application/x-python-code"),
    ("pyo", "application/x-python-code"),
    ("qt", "video/quicktime"),
    ("ra", "audio/x-pn-realaudio"),
    ("ram", "application/x-pn-realaudio"),
    ("ras", "image/x-cmu-raster"),
    ("rdf", "application/xml"),
    ("rgb", "image/x-rgb"),
    ("roff", "application/x-troff"),
    ("rst", "text/x-rst"),
    ("rtf", "text/rtf"),
    ("rtx", "text/richtext"),
    ("sgm", "text/x-sgml"),
    ("sgml", "text/x-sgml"),
    ("sh", "application/x-sh"),
    ("shar", "application/x-shar"),
    ("snd", "audio/basic"),
    ("so", "application/octet-stream"),
    ("src", "application/x-wais-source"),
    ("srt", "text/plain"),
    ("sv4cpio", "application/x-sv4cpio"),
    ("sv4crc", "application/x-sv4crc"),
    ("svg", "image/svg+xml"),
    ("swf", "application/x-shockwave-flash"),
    ("t", "application/x-troff"),
    ("tar", "application/x-tar"),
    ("tcl", "application/x-tcl"),
    ("tex", "application/x-tex"),
    ("texi", "application/x-texinfo"),
    ("texinfo", "application/x-texinfo"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("tr", "application/x-troff"),
    ("trig", "application/trig"),
    ("tsv", "text/tab-separated-values"),
    ("txt", "text/plain"),
    ("ustar", "application/x-ustar"),
    ("vcf", "text/x-vcard"),
    ("vtt", "text/vtt"),
    ("wasm", "application/wasm"),
    ("wav", "audio/x-wav"),
    ("weba", "audio/webm"),
    ("webm", "video/webm"),
    ("webmanifest", "application/manifest+json"),
    ("webp", "image/webp"),
    ("wiz", "application/msword"),
    ("wsdl", "application/xml"),
    ("xbm", "image/x-xbitmap"),
    ("xlb", "application/vnd.ms-excel"),
    ("xls", "application/vnd.ms-excel"),
    ("xml", "text/xml"),
    ("xpdl", "application/xml"),
    ("xpm", "image/x-xpixmap"),
    ("xsl", "application/xml"),
    ("xwd", "image/x-xwindowdump"),
    ("zip", "application/zip"),
];

/// Python `mimetypes.suffix_map` (compared lower-cased).
const SUFFIX_MAP: &[(&str, &str)] = &[
    (".svgz", ".svg.gz"),
    (".tgz", ".tar.gz"),
    (".taz", ".tar.gz"),
    (".tz", ".tar.gz"),
    (".tbz2", ".tar.bz2"),
    (".txz", ".tar.xz"),
];

/// Python `mimetypes.encodings_map` (case-sensitive, as in Python).
const ENCODING_SUFFIXES: [&str; 5] = [".gz", ".Z", ".bz2", ".xz", ".br"];

/// Python `posixpath.splitext`: the extension starts at the last dot of the last path segment,
/// unless every character before that dot is a dot.
fn splitext(path: &str) -> (&str, &str) {
    let seg_start = path.rfind('/').map_or(0, |i| i + 1);
    let Some(dot) = path.rfind('.') else {
        return (path, "");
    };
    if dot < seg_start {
        return (path, "");
    }
    let leading = path.get(seg_start..dot).unwrap_or("");
    if leading.chars().all(|c| c == '.') {
        return (path, "");
    }
    (path.get(..dot).unwrap_or(""), path.get(dot..).unwrap_or(""))
}

/// The path part that Python 3.13 `mimetypes.guess_type` looks at: a name such as `ab:cd.ogg` parses
/// as a URL with a scheme (length > 1), whose path is kept; anything else is a file path.
fn guess_path(name: &str) -> &str {
    let scheme_end = name.find(':');
    let Some(colon) = scheme_end else {
        return name;
    };
    let scheme = name.get(..colon).unwrap_or("");
    let valid_scheme = scheme.len() > 1
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !valid_scheme {
        return name;
    }
    let mut rest = name.get(colon + 1..).unwrap_or("");
    if let Some(after) = rest.strip_prefix("//") {
        rest = after.find('/').map_or("", |i| after.get(i..).unwrap_or(""));
    }
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    rest.get(..end).unwrap_or("")
}

/// Python `mimetypes.guess_type(filename)[0]` with the table above (Python 3.13 algorithm:
/// `suffix_map` loop, one case-sensitive encoding suffix, then a lower-cased lookup).
pub fn guess_mime(filename: &str) -> Option<&'static str> {
    let (b, e) = splitext(guess_path(filename));
    let mut base = b.to_owned();
    let mut ext = e.to_owned();
    // The suffix map never maps back onto itself, so the loop ends after one or two rounds.
    for _ in 0..8 {
        let lower = ext.to_ascii_lowercase();
        let Some((_, replacement)) = SUFFIX_MAP.iter().find(|(s, _)| *s == lower) else {
            break;
        };
        let joined = format!("{base}{replacement}");
        let (nb, ne) = splitext(&joined);
        let (nb, ne) = (nb.to_owned(), ne.to_owned());
        base = nb;
        ext = ne;
    }
    if ENCODING_SUFFIXES.contains(&ext.as_str()) {
        let (_, e) = splitext(&base);
        ext = e.to_owned();
    }
    lookup_ext(&ext)
}

fn lookup_ext(ext: &str) -> Option<&'static str> {
    let key = ext.strip_prefix('.')?.to_ascii_lowercase();
    MIME_TABLE
        .binary_search_by(|(e, _)| (*e).cmp(key.as_str()))
        .ok()
        .and_then(|i| MIME_TABLE.get(i))
        .map(|(_, mime)| *mime)
}

/// Content type of the uploaded file part: httpx's guess from the filename; when the filename has no
/// known extension, the attachment's own `audio/*` or `video/*` content type (parameters dropped); else
/// `application/octet-stream`.
pub fn mime_for(filename: &str, content_type: Option<&str>) -> String {
    if let Some(m) = guess_mime(filename) {
        return m.to_owned();
    }
    if let Some(ct) = content_type {
        let base = py_strip(ct.split(';').next().unwrap_or("")).to_ascii_lowercase();
        let valid = (base.starts_with("audio/") || base.starts_with("video/"))
            && base.len() > 6
            && base
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '+' | '-'));
        if valid {
            return base;
        }
    }
    "application/octet-stream".to_owned()
}

// ---------------------------------------------------------------------------------------------
// CDN URL allow-list
// ---------------------------------------------------------------------------------------------

/// Hosts accepted verbatim.
const CDN_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];
/// Domains whose subdomains are accepted.
const CDN_PARENT_DOMAINS: [&str; 3] = [".discordapp.com", ".discordapp.net", ".discord.com"];

/// Parsed authority of an absolute URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UrlParts<'a> {
    pub scheme: &'a str,
    pub userinfo: Option<&'a str>,
    pub host: &'a str,
    pub port: Option<&'a str>,
}

/// Splits `scheme://[userinfo@]host[:port]/...` (backslashes end the authority, as in browsers).
pub fn parse_url(url: &str) -> Option<UrlParts<'_>> {
    let colon = url.find("://")?;
    let scheme = url.get(..colon)?;
    let after = url.get(colon + 3..)?;
    let end = after.find(['/', '?', '#', '\\']).unwrap_or(after.len());
    let authority = after.get(..end)?;
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(authority.get(..at)?), authority.get(at + 1..)?),
        None => (None, authority),
    };
    let (host, port) = match hostport.rfind(':') {
        Some(c) if !hostport.starts_with('[') => (hostport.get(..c)?, Some(hostport.get(c + 1..)?)),
        _ => (hostport, None),
    };
    Some(UrlParts {
        scheme,
        userinfo,
        host,
        port,
    })
}

/// Host of a URL, for logs.
pub fn url_host(url: &str) -> Option<&str> {
    parse_url(url).map(|p| p.host)
}

/// Attachment download allow-list: `https`, no userinfo, default port, host `cdn.discordapp.com`,
/// `media.discordapp.net`, or a subdomain of `discordapp.com`, `discordapp.net` or `discord.com`.
pub fn cdn_url_allowed(url: &str) -> bool {
    let Some(p) = parse_url(url) else {
        return false;
    };
    if !p.scheme.eq_ignore_ascii_case("https") || p.userinfo.is_some() {
        return false;
    }
    if let Some(port) = p.port {
        if !(port.is_empty() || port == "443") {
            return false;
        }
    }
    let host = p.host.to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    CDN_HOSTS.contains(&host.as_str())
        || CDN_PARENT_DOMAINS.iter().any(|d| {
            host.len() > d.len()
                && host.ends_with(d)
                && host
                    .get(..host.len() - d.len())
                    .is_some_and(|label| !label.ends_with('.'))
        })
}

// ---------------------------------------------------------------------------------------------
// Audio / video container signatures (first 16 bytes)
// ---------------------------------------------------------------------------------------------

/// Number of leading bytes `sniff_audio` needs.
pub const SNIFF_BYTES: usize = 16;

/// True when the first bytes look like a known audio or video container: `OggS`, `ID3`, MPEG audio
/// frame sync, ADTS, `fLaC`, `RIFF`…`WAVE`, `ftyp` at offset 4, EBML (WebM/Matroska), `#!AMR`, `caff`,
/// `FORM` (AIFF).
pub fn sniff_audio(head: &[u8]) -> bool {
    let at = |i: usize| head.get(i).copied();
    let starts = |sig: &[u8]| head.starts_with(sig);
    if starts(b"OggS") || starts(b"ID3") || starts(b"fLaC") || starts(b"#!AMR") {
        return true;
    }
    if starts(b"caff") || starts(b"FORM") || starts(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return true;
    }
    if starts(b"RIFF") && head.get(8..12) == Some(b"WAVE".as_slice()) {
        return true;
    }
    if head.get(4..8) == Some(b"ftyp".as_slice()) {
        return true;
    }
    if at(0) == Some(0xFF) {
        if let Some(b1) = at(1) {
            // MPEG audio frame sync (11 bits) or ADTS (12 bits, layer 00).
            if b1 & 0xE0 == 0xE0 || b1 & 0xF6 == 0xF0 {
                return true;
            }
        }
    }
    false
}
