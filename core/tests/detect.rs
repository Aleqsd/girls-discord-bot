//! Detection rules beyond the golden vectors (§9.6 row `detect`).

use girls_core::detect::{
    cdn_url_allowed, guess_mime, is_health_command, is_spoiler, is_voice, is_voice_message,
    mime_for, octet_only, sniff_audio, url_host, AttachmentMeta,
};

fn meta<'a>(content_type: Option<&'a str>, filename: &'a str) -> AttachmentMeta<'a> {
    AttachmentMeta {
        filename,
        content_type,
        has_duration: false,
        has_waveform: false,
        flags: 0,
    }
}

#[test]
fn duration_without_waveform_is_not_a_voice_message() {
    let mut att = meta(Some("image/png"), "x.png");
    att.has_duration = true;
    assert!(!is_voice_message(&att));
    assert!(!is_voice(&att));
    // Discord documents duration_secs for video files too.
    let mut video = meta(Some("video/mp4"), "clip.mp4");
    video.has_duration = true;
    assert!(!is_voice(&video));
    let mut waveform_only = meta(None, "x.png");
    waveform_only.has_waveform = true;
    assert!(!is_voice(&waveform_only));
}

#[test]
fn health_command_whitespace_and_case() {
    assert!(is_health_command("!PING\t"));
    assert!(is_health_command("\u{a0}!health\u{a0}"));
    assert!(is_health_command("\u{1c}!ping\u{1f}"));
    assert!(is_health_command("!HeAlTh"));
    assert!(!is_health_command("!healthz"));
    assert!(!is_health_command("!pingu"));
    assert!(!is_health_command("health"));
    // U+0130 lower-cases to "i̇" in Python, which is not "!ping".
    assert!(!is_health_command("!P\u{130}NG"));
    assert!(!is_health_command("\u{200b}!ping"));
}

#[test]
fn spoiler_by_prefix_and_flag() {
    assert!(is_spoiler("SPOILER_voice.ogg", 0));
    assert!(!is_spoiler("spoiler_voice.ogg", 0));
    assert!(!is_spoiler("voice.ogg", 0));
    assert!(is_spoiler("voice.ogg", 8));
    assert!(is_spoiler("voice.ogg", 8 | 4));
    assert!(!is_spoiler("voice.ogg", 4));
}

#[test]
fn octet_only_rule() {
    assert!(octet_only(&meta(
        Some("application/octet-stream"),
        "program.exe"
    )));
    assert!(octet_only(&meta(
        Some("application/octet-stream"),
        "data.bin"
    )));
    // Another clause also matches: not octet-only.
    assert!(!octet_only(&meta(
        Some("application/octet-stream"),
        "clip.ogg"
    )));
    let mut voice = meta(Some("application/octet-stream"), "x");
    voice.has_duration = true;
    voice.has_waveform = true;
    assert!(!octet_only(&voice));
    assert!(!octet_only(&meta(Some("audio/ogg"), "x.bin")));
    assert!(!octet_only(&meta(
        Some("application/octet-stream; x=y"),
        "program.exe"
    )));
}

#[test]
fn mime_for_follows_python_mimetypes() {
    assert_eq!(
        mime_for("voice-message.ogg", Some("audio/ogg")),
        "audio/ogg"
    );
    assert_eq!(mime_for("x.WAV", Some("")), "audio/x-wav");
    assert_eq!(mime_for("song.mp3", Some("text/plain")), "audio/mpeg");
    assert_eq!(mime_for("Recording.M4A", None), "audio/mp4");
    assert_eq!(mime_for("clip.webm", Some("video/webm")), "video/webm");
    assert_eq!(mime_for("note.flac", None), "audio/flac");
    assert_eq!(mime_for("a.opus", None), "audio/opus");
    assert_eq!(mime_for("a.Mp4", None), "video/mp4");
    assert_eq!(
        mime_for("a.bin", Some("audio/mpeg")),
        "application/octet-stream"
    );
    assert_eq!(
        mime_for("program.exe", Some("application/octet-stream")),
        "application/octet-stream"
    );
    assert_eq!(mime_for("a.mp3.gz", None), "audio/mpeg");
    assert_eq!(mime_for("a.tgz", None), "application/x-tar");
    assert_eq!(mime_for("ab:cd.mp3", None), "audio/mpeg");
    assert_eq!(mime_for("C:x.mp3", None), "audio/mpeg");
    // No known extension: the attachment's own audio/video type, else octet-stream.
    assert_eq!(mime_for("voice", Some("audio/ogg")), "audio/ogg");
    assert_eq!(
        mime_for("a.dat", Some("audio/mpeg; charset=x")),
        "audio/mpeg"
    );
    assert_eq!(mime_for("a.dat", Some("Audio/OGG")), "audio/ogg");
    assert_eq!(
        mime_for("a.dat", Some("image/png")),
        "application/octet-stream"
    );
    assert_eq!(mime_for(".ogg", None), "application/octet-stream");
    assert_eq!(mime_for("noext", None), "application/octet-stream");
    assert_eq!(guess_mime("a."), None);
    assert_eq!(guess_mime("archive.tar.gz"), Some("application/x-tar"));
}

#[test]
fn cdn_allow_list() {
    let ok = [
        "https://cdn.discordapp.com/attachments/1/2/voice-message.ogg?ex=6744f0a1&is=67439f21&hm=00&",
        "https://media.discordapp.net/attachments/1/2/a.mp3",
        "https://images-ext-1.discordapp.net/x",
        "https://cdn.discord.com/attachments/1/2/a.ogg",
        "https://cdn.discordapp.com:443/attachments/1/2/a.ogg",
        "https://CDN.DiscordApp.com/attachments/1/2/a.ogg",
        "HTTPS://cdn.discordapp.com/a",
        // Browsers treat `\` as `/` in https URLs: the host stays cdn.discordapp.com.
        "https://cdn.discordapp.com\\@evil.example/a",
    ];
    for url in ok {
        assert!(cdn_url_allowed(url), "{url}");
    }
    let refused = [
        "http://cdn.discordapp.com/attachments/1/2/a.ogg",
        "https://evil.example/a.ogg",
        "https://cdn.discordapp.com.evil.example/a.ogg",
        "https://evildiscordapp.com/a.ogg",
        "https://discordapp.com/a.ogg",
        "https://user@cdn.discordapp.com/a.ogg",
        "https://user:pw@cdn.discordapp.com/a.ogg",
        "https://cdn.discordapp.com:8443/a.ogg",
        "https://cdn.discordapp.com./a.ogg",
        "https://.discordapp.com/a.ogg",
        "wss://cdn.discordapp.com/a",
        "cdn.discordapp.com/a.ogg",
        "",
    ];
    for url in refused {
        assert!(!cdn_url_allowed(url), "{url}");
    }
    assert_eq!(
        url_host("https://evil.example:8443/x"),
        Some("evil.example")
    );
    assert_eq!(url_host("not a url"), None);
}

#[test]
fn sniff_every_signature() {
    let mut riff_wave = b"RIFF\x24\x08\x00\x00WAVEfmt ".to_vec();
    let mut mp4 = vec![0, 0, 0, 0x20];
    mp4.extend_from_slice(b"ftypM4A isom");
    let audio: Vec<Vec<u8>> = vec![
        b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x12\x34".to_vec(),
        b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec(),
        vec![0xFF, 0xFB, 0x90, 0x64],
        vec![0xFF, 0xF3, 0x48, 0xC4],
        vec![0xFF, 0xF1, 0x50, 0x80],
        vec![0xFF, 0xF9, 0x50, 0x80],
        b"fLaC\x00\x00\x00\x22".to_vec(),
        std::mem::take(&mut riff_wave),
        std::mem::take(&mut mp4),
        vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81],
        b"#!AMR\n".to_vec(),
        b"caff\x00\x01\x00\x00".to_vec(),
        b"FORM\x00\x00\x00\x00AIFF".to_vec(),
    ];
    for head in &audio {
        assert!(sniff_audio(head), "{head:?}");
    }
    let not_audio: Vec<Vec<u8>> = vec![
        b"MZ\x90\x00\x03\x00\x00\x00".to_vec(),
        b"PK\x03\x04\x14\x00".to_vec(),
        b"%PDF-1.7\n".to_vec(),
        b"RIFF\x24\x08\x00\x00AVI LIST".to_vec(),
        b"\x89PNG\r\n\x1a\n".to_vec(),
        b"<!DOCTYPE html>".to_vec(),
        vec![0xFF],
        vec![0xFF, 0x00, 0x00],
        Vec::new(),
    ];
    for head in &not_audio {
        assert!(!sniff_audio(head), "{head:?}");
    }
}
