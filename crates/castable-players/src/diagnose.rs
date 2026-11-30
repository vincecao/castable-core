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
use regex::{Captures, Regex};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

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
            "couldn't connect to server",
            "failed to connect to",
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
pub struct Tail(Arc<Output>);

#[derive(Debug, Default)]
struct Output {
    lines: Mutex<VecDeque<String>>,
    failure_reported: AtomicBool,
}

impl Tail {
    pub fn push(&self, line: String) {
        if let Ok(mut t) = self.0.lines.lock() {
            if t.len() == KEEP {
                t.pop_front();
            }
            t.push_back(line);
        }
    }

    /// For an external mpv, only one of the process watcher and IPC session reports a failure.
    pub(crate) fn claim_failure(&self) -> bool {
        !self.0.failure_reported.swap(true, Ordering::Relaxed)
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.lines.lock().map(|t| t.iter().cloned().collect()).unwrap_or_default()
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
            better
                if better.code != error.code
                    || (error.code == ErrorCode::MediaLoadFailed && better.detail.is_some()) =>
            {
                better
            }
            _ => error,
        }
    }
}

/// How long a detail may be, in characters.
const MAX_DETAIL: usize = 160;

/// The source: the line's first `[tag]`, up to any `/` (`[ffmpeg/demuxer]` is ffmpeg).
static SOURCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\[([^\]/]*)").expect("a valid pattern"));
/// The leading `[tag]`s and `ERROR:`s.
static TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\[[^\]]*\]\s*|ERROR:\s*)+").expect("a valid pattern"));
/// A link, which becomes its host.
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[a-zA-Z][a-zA-Z0-9+.-]*://[^\s'"]+"#).expect("a valid pattern"));
/// What else goes or shrinks, in order.
static CLEAN: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"(?i)\s*\(caused by.*", ""),                             // a Python exception's repeat
        (r"\[Errno \d+\]\s*", ""),                                 // [Errno 61]
        (r"\w*Connection\(host='([^']*)', port=(\d+)\)", "$1:$2"), // HTTPSConnection(host='h', port=443)
        (r"\S*\?\S*=\S*", ""),                                     // a word with a query string: a token, often
    ]
    .into_iter()
    .map(|(pattern, to)| (Regex::new(pattern).expect("a valid pattern"), to))
    .collect()
});

/// Cuts a detail to `max` characters, with an ellipsis.
fn cap(detail: &str, max: usize) -> String {
    match detail.chars().nth(max) {
        Some(_) => format!("{}…", detail.chars().take(max.saturating_sub(1)).collect::<String>().trim_end()),
        None => detail.to_owned(),
    }
}

/// `detail (note)`, within [`MAX_DETAIL`]: the detail is cut, so the note
/// (a crashed player's exit status) always shows.
pub fn with_note(detail: Option<&str>, note: &str) -> String {
    match detail {
        Some(detail) => format!("{} ({note})", cap(detail, MAX_DETAIL.saturating_sub(note.chars().count() + 3).max(1))),
        None => cap(note, MAX_DETAIL),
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
    cap(&kept.join(" · "), MAX_DETAIL)
}

/// A player's line as a screen's detail: `<source>: <reason>`. The source is
/// the line's first `[tag]` (`[ytdl_hook]` is yt-dlp); the leading tags and
/// `ERROR:` go, as do a Python exception's repeat (`(caused by …)`), `[Errno
/// 61]` and its `HTTPSConnection(host='h', port=443)` (just `h:443`); a link
/// becomes its host (no `user:password@`), a word with a query string goes;
/// and it's cut to [`MAX_DETAIL`] characters.
pub fn tidy(line: &str) -> String {
    let source = SOURCE.captures(line).map(|c| match &c[1] {
        "ytdl_hook" => "yt-dlp".to_owned(),
        tag => tag.to_owned(),
    });
    let mut text = TAGS.replace(line, "").into_owned();
    text = LINK.replace_all(&text, |c: &Captures| host_of(&c[0])).into_owned();
    for (re, to) in CLEAN.iter() {
        text = re.replace_all(&text, *to).into_owned();
    }
    let reason = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let reason = reason.trim_start_matches([':', ' ']);
    match source {
        Some(source) if !reason.is_empty() => cap(&format!("{source}: {reason}"), MAX_DETAIL),
        _ => cap(reason, MAX_DETAIL),
    }
}

/// A link as its host (and port), keeping the punctuation after it.
fn host_of(link: &str) -> String {
    let body = link.trim_end_matches([':', ',', '.', ';', ')']);
    let host = url::Url::parse(body).ok().and_then(|u| {
        u.host_str().map(|h| match u.port() {
            Some(port) => format!("{h}:{port}"),
            None => h.to_owned(),
        })
    });
    format!("{}{}", host.unwrap_or_default(), &link[body.len()..])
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
            ("[curl] error: Couldn't connect to server", Some(ErrorCode::Network)),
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
        let vague = CastError::with_detail(ErrorCode::MediaLoadFailed, "loading failed");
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
        assert_eq!(tidy("Is this right?!"), "Is this right?!");
        // A crashed player's exit status always fits.
        let crashed = with_note(Some(&"word ".repeat(60)), "mpv exited with exit status: 139");
        assert!(crashed.ends_with("… (mpv exited with exit status: 139)"), "{crashed}");
        assert_eq!(crashed.chars().count(), MAX_DETAIL);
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
