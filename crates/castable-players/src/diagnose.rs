//! Turning what a player printed into a [`CastError`], the same way for every
//! player. mpv, IINA, ffplay and VLC mostly print ffmpeg's messages, so one
//! table of phrases covers them; add a row to [`RULES`] for a new phrase.
//!
//! The detail a screen shows is [`tidy`]'d into the one shape every player
//! uses (the phone apps' native players too): `<source>[ <native code>]:
//! <reason>`, one short line, with hosts instead of links, so no token or
//! password from a URL reaches a screen.
//! The raw line stays in the debug log.

use castable_net::{CastError, ErrorCode};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Phrases (lower case) that identify an error, checked in order: the first
/// row with a matching phrase wins, so more specific rows come first.
const RULES: &[(&[&str], ErrorCode)] = &[
    (
        &[
            "http error 401",
            "http error 403",
            "401 unauthorized",
            "403 forbidden",
            "server returned 403",
            "server returned 401",
        ],
        ErrorCode::Forbidden,
    ),
    (
        &["http error 404", "http error 410", "404 not found", "server returned 404", "no such file or directory"],
        ErrorCode::NotFound,
    ),
    (&["timed out", "timeout", "operation too slow"], ErrorCode::Timeout),
    (
        &[
            "connection refused",
            "connection reset",
            "network is unreachable",
            "could not resolve",
            "failed to resolve",
            "name or service not known",
            "nodename nor servname",
            "no route to host",
            "ssl error",
            "tls error",
            "certificate",
            "http error 5",
            "server returned 5",
            "network error",
        ],
        ErrorCode::Network,
    ),
    (
        &[
            "unrecognized file format",
            "failed to recognize file format",
            "no video or audio streams",
            "no audio or video data played",
            "unsupported",
            "codec not found",
            "no decoder",
            "your input can't be opened",
        ],
        ErrorCode::Unsupported,
    ),
    (&["invalid data found", "error while decoding", "corrupt", "decoding error"], ErrorCode::Decode),
];

/// The code a line of player output points to, if any.
pub fn classify(line: &str) -> Option<ErrorCode> {
    let line = line.to_lowercase();
    RULES.iter().find(|(phrases, _)| phrases.iter().any(|p| line.contains(p))).map(|&(_, code)| code)
}

/// How many of a player's last output lines are kept.
const KEEP: usize = 5;

/// A player's last meaningful output lines, shared by the reader tasks that
/// fill it and the code that reports a failure.
#[derive(Debug, Clone, Default)]
pub struct Tail(Arc<Mutex<VecDeque<String>>>);

impl Tail {
    pub fn push(&self, line: String) {
        if let Ok(mut t) = self.0.lock() {
            if t.len() == KEEP {
                t.pop_front();
            }
            t.push_back(line);
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.lock().map(|t| t.iter().cloned().collect()).unwrap_or_default()
    }

    /// An error from what the player said: the newest line that names a known
    /// error sets the code and is the detail; otherwise `fallback` with the
    /// last lines as detail.
    pub fn diagnose(&self, fallback: ErrorCode) -> CastError {
        let lines = self.lines();
        match lines.iter().rev().find_map(|l| classify(l).map(|code| (code, l))) {
            Some((code, line)) => CastError::with_detail(code, tidy(line)),
            None => CastError::with_detail(fallback, tidy_lines(&lines)),
        }
    }

    /// Like [`Tail::diagnose`], but keeps `error` unless the output is more
    /// specific (a player's own event often says only "loading failed").
    pub fn refine(&self, error: CastError) -> CastError {
        match self.diagnose(error.code) {
            better if better.code != error.code => better,
            _ => error,
        }
    }
}

/// How long a detail may be, in characters.
const MAX_DETAIL: usize = 160;

/// Cuts a detail to [`MAX_DETAIL`] characters, with an ellipsis.
pub fn cap(detail: &str) -> String {
    if detail.chars().count() > MAX_DETAIL {
        format!("{}…", detail.chars().take(MAX_DETAIL - 1).collect::<String>().trim_end())
    } else {
        detail.to_owned()
    }
}

/// Several lines, none of which names a known error, as one detail: each
/// [`tidy`]'d on its own, joined oldest first, and the oldest dropped first
/// when they don't fit, since the newest line is usually the reason.
fn tidy_lines(lines: &[String]) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut len = 0;
    for line in lines.iter().rev().map(|l| tidy(l)).filter(|l| !l.is_empty()) {
        let added = line.chars().count() + if kept.is_empty() { 0 } else { 3 };
        if !kept.is_empty() && len + added > MAX_DETAIL {
            break;
        }
        len += added;
        kept.push(line);
    }
    kept.reverse();
    cap(&kept.join(" · "))
}

/// A player's line as a screen's detail: `<source>: <reason>`. The source is
/// the line's `[tag]` (`[ffmpeg/demuxer]` is ffmpeg, `[ytdl_hook]` is
/// yt-dlp); `ERROR:` and further tags go, as do a Python exception's repeat
/// (`(caused by …)`), `[Errno 61]` and its `HTTPSConnection(host='h',
/// port=443)` (just `h:443`); a link becomes its host, a word carrying a query
/// string goes; and it's cut to [`MAX_DETAIL`] characters.
pub fn tidy(line: &str) -> String {
    let line = line.split(" (caused by").next().unwrap_or(line);
    let mut rest = line.trim();
    let mut source = None;
    loop {
        if let Some(tagged) = rest.strip_prefix('[') {
            if let Some((tag, after)) = tagged.split_once(']') {
                let tag = tag.split('/').next().unwrap_or(tag);
                source.get_or_insert(if tag == "ytdl_hook" { "yt-dlp" } else { tag });
                rest = after.trim_start();
                continue;
            }
        }
        match rest.strip_prefix("ERROR:") {
            Some(after) => rest = after.trim_start(),
            None => break,
        }
    }
    let mut text = python_connections(rest);
    while let Some(start) = text.find("[Errno ") {
        let Some(len) = text[start..].find(']') else { break };
        text.replace_range(start..start + len + 1, "");
    }
    let words: Vec<String> = text.split_whitespace().filter_map(word).collect();
    let reason = words.join(" ");
    let reason = reason.trim_start_matches([':', ' ']);
    match source {
        Some(source) if !reason.is_empty() => cap(&format!("{source}: {reason}")),
        _ => cap(reason),
    }
}

/// `HTTPSConnection(host='h', port=443)` (Python's, in yt-dlp's errors) as `h:443`.
fn python_connections(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("(host='") {
        // Byte offsets from char-aware trimming: a space may be several bytes (U+00A0, U+3000).
        let word_start = rest[..at].trim_end_matches(|c: char| !c.is_whitespace()).len();
        let Some(close) = rest[at..].find(')') else { break };
        let inside = &rest[at + 1..at + close];
        let host = inside.split('\'').nth(1).unwrap_or_default();
        let port = inside.split("port=").nth(1).map(|p| p.trim_matches(|c: char| !c.is_ascii_digit()));
        out.push_str(&rest[..word_start]);
        out.push_str(host);
        if let Some(port) = port.filter(|p| !p.is_empty()) {
            out.push(':');
            out.push_str(port);
        }
        rest = &rest[at + close + 1..];
    }
    out.push_str(rest);
    out
}

/// One word of a detail: a link becomes its host (without any `user:password@`),
/// a word with a query string (a token, often) goes, and the punctuation after
/// either stays. A word that only ends in `?` is a question, and stays.
fn word(w: &str) -> Option<String> {
    let body = w.trim_end_matches([':', ',', '.', ';']);
    let tail = &w[body.len()..];
    if let Some((_, after)) = body.split_once("://") {
        let authority = after.split(['/', '?', '#', '\'', '"']).next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        return Some(format!("{host}{tail}"));
    }
    let query = body.split_once('?').is_some_and(|(_, q)| !q.is_empty());
    (!query).then(|| w.to_owned())
}

/// A line worth keeping: no terminal colours, no blank or status lines
/// (mpv's "(Paused) AV: 00:00:01 / ...", "Exiting... (Errors when loading file)").
pub fn meaningful(line: &str) -> Option<String> {
    let last = line.split('\r').next_back().unwrap_or("");
    let clean = strip_ansi_escapes::strip_str(last);
    let clean = clean.trim();
    let status = ["(Paused)", "AV:", "A:", "V:", "Exiting...", "Playing:", "(+)"];
    (!clean.is_empty() && !status.iter().any(|s| clean.starts_with(s))).then(|| clean.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_output_maps_to_codes() {
        let cases = [
            ("[ffmpeg] https: HTTP error 403 Forbidden", Some(ErrorCode::Forbidden)),
            ("[ffmpeg/demuxer] hls: HTTP error 404 Not Found", Some(ErrorCode::NotFound)),
            ("[ffmpeg] tcp: Connection timed out", Some(ErrorCode::Timeout)),
            (
                "[ffmpeg] tcp: Failed to resolve hostname cdn.example.com: nodename nor servname provided",
                Some(ErrorCode::Network),
            ),
            ("Failed to recognize file format.", Some(ErrorCode::Unsupported)),
            ("main: Your input can't be opened", Some(ErrorCode::Unsupported)),
            ("[ffmpeg/video] h264: Invalid data found when processing input", Some(ErrorCode::Decode)),
            ("Playing: https://media.example.com/a.m3u8", None),
        ];
        for (line, code) in cases {
            assert_eq!(classify(line), code, "{line}");
        }
    }

    #[test]
    fn the_newest_known_line_wins() {
        let t = Tail::default();
        for l in [
            "Playing: https://media.example.com/a.m3u8",
            "[ffmpeg] https: HTTP error 403 Forbidden",
            "Failed to open https://media.example.com/a.m3u8.",
        ] {
            t.push(l.into());
        }
        let e = t.diagnose(ErrorCode::PlayerCrashed);
        assert_eq!(
            (e.code, e.detail.as_deref()),
            (ErrorCode::Forbidden, Some("ffmpeg: https: HTTP error 403 Forbidden"))
        );
        let quiet = Tail::default().diagnose(ErrorCode::PlayerCrashed);
        assert_eq!((quiet.code, quiet.detail), (ErrorCode::PlayerCrashed, None));
        let vague = CastError::with_detail(ErrorCode::Unknown, "loading failed");
        assert_eq!(t.refine(vague).code, ErrorCode::Forbidden);
    }

    #[test]
    fn details_are_short_and_carry_no_tokens() {
        // yt-dlp failing on a web page's link (mpv's ytdl_hook): one reason, the host, no token.
        let ytdl = "[ytdl_hook] ERROR: [generic] m.php?data=9JNpgjlvwTy_6Y8t7EDm8zDjgmk1lV449vNkAWpr4mkwb67dq7v4pEnZ0&xyz: \
            Unable to download webpage: HTTPSConnection(host='media.example.com', port=443): Failed to establish a new \
            connection: [Errno 61] Connection refused (caused by TransportError(\"HTTPSConnection(host='media.example.com', \
            port=443): Failed to establish a new connection: [Errno 61] Connection refused\"))";
        assert_eq!(classify(ytdl), Some(ErrorCode::Network));
        assert_eq!(
            tidy(ytdl),
            "yt-dlp: Unable to download webpage: media.example.com:443: Failed to establish a new connection: Connection refused"
        );
        assert_eq!(
            tidy("[ffmpeg/demuxer] hls: Failed to open https://cdn.example.com/a/b.m3u8?token=secret."),
            "ffmpeg: hls: Failed to open cdn.example.com."
        );
        assert_eq!(tidy("Failed to recognize file format."), "Failed to recognize file format.");
        // No password from a link, no panic on a wide space, and a question is a question.
        assert_eq!(tidy("Failed to open https://user:s3cret@cdn.example.com/a.m3u8"), "Failed to open cdn.example.com");
        assert_eq!(
            tidy("Opening\u{a0}HTTPSConnection(host='media.example.com', port=443)"),
            "Opening media.example.com:443"
        );
        assert_eq!(
            tidy("Opening\u{3000}HTTPSConnection(host='media.example.com', port=443)"),
            "Opening media.example.com:443"
        );
        assert_eq!(tidy("Is this a playlist? no"), "Is this a playlist? no");
        let long = tidy(&"word ".repeat(100));
        assert_eq!(long.chars().count(), MAX_DETAIL);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn unknown_lines_keep_the_newest() {
        let t = Tail::default();
        for i in 0..4 {
            t.push(format!("[ffmpeg] Opening segment {i} of a long list of segments that says nothing useful at all"));
        }
        t.push("[cplayer] Exiting: the final line naming the real reason".into());
        let detail = t.diagnose(ErrorCode::PlayerCrashed).detail.unwrap();
        assert!(detail.ends_with("cplayer: Exiting: the final line naming the real reason"), "{detail}");
        assert!(detail.chars().count() <= MAX_DETAIL);
        assert!(!detail.contains("[ffmpeg]"), "every line loses its tag: {detail}");
    }

    #[test]
    fn status_lines_are_dropped() {
        assert_eq!(
            meaningful("\x1b[31mFailed to open https://media.example.com/a.m3u8.\x1b[0m").as_deref(),
            Some("Failed to open https://media.example.com/a.m3u8.")
        );
        assert_eq!(meaningful("(Paused) AV: 00:00:01 / 00:10:00 (0%)"), None);
        assert_eq!(meaningful("Exiting... (Errors when loading file)"), None);
        assert_eq!(meaningful("   "), None);
    }
}
