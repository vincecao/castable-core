//! Byte-range playlist generation for indexed fragmented media (ME-201).
//!
//! Some streaming sources serve one long fragmented-MP4 file per stream,
//! indexed by the file's own `sidx` box: the exact byte length and duration
//! of every fragment, sitting in the file head. HLS version 7 can reference
//! those bytes without copying them — `EXT-X-MAP` points the player at the
//! initialization section and one `EXT-X-BYTERANGE` entry per fragment
//! covers the media — so the player fetches byte ranges straight from the
//! source. Nothing is remuxed, re-encoded or downloaded first, and the
//! playlist is complete at generation time: playback starts at the beginning
//! with the full duration known, and seeking works. A playlist that grows
//! while playing is treated as live instead, and a live join rejects seeks
//! (verified on the macOS receiver, 2026-12-21: correct duration from the
//! start, instant seeks at arbitrary positions).
//!
//! Everything here is pure arithmetic: bytes in, playlist text out. Fetching
//! stream heads, registering sources with the stream proxy and wiring loads
//! into a session all live elsewhere. This module knows nothing about where
//! the media came from, and every playlist it emits ends with
//! `EXT-X-ENDLIST`.

use std::num::NonZeroU32;

/// One indexed media fragment: where it is in the source file and how long
/// it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fragment {
    /// Absolute byte offset of the fragment start in the source file.
    pub offset: u64,
    /// Byte length of the fragment.
    pub len: u64,
    /// Duration in units of the index's `timescale`.
    pub duration: u32,
}

/// The byte layout of one indexed stream: everything a byte-range media
/// playlist needs, parsed from the stream head. The invariants playlist
/// generation relies on — a non-zero timescale and at least one fragment —
/// are enforced at construction, so a `StreamIndex` is always playable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamIndex {
    /// Byte length of the initialization section at offset 0 — everything up
    /// to and including the `moov` box.
    init_len: u64,
    /// The stream's timescale: how many fragment `duration` units make one
    /// second.
    timescale: NonZeroU32,
    /// Fragments in presentation order, exactly as indexed.
    fragments: Vec<Fragment>,
}

impl StreamIndex {
    /// Build an index from validated parts. An empty fragment list is the
    /// one invariant the types cannot carry, so it is checked here.
    pub fn new(init_len: u64, timescale: NonZeroU32, fragments: Vec<Fragment>) -> Result<Self, IndexError> {
        if fragments.is_empty() {
            return Err(IndexError::EmptyIndex);
        }
        Ok(Self { init_len, timescale, fragments })
    }

    /// Byte length of the initialization section at offset 0.
    pub fn init_len(&self) -> u64 {
        self.init_len
    }

    /// The stream's timescale: how many fragment `duration` units make one
    /// second.
    pub fn timescale(&self) -> NonZeroU32 {
        self.timescale
    }

    /// Fragments in presentation order.
    pub fn fragments(&self) -> &[Fragment] {
        &self.fragments
    }

    /// Total indexed duration in seconds, derived from the fragments.
    pub fn duration_seconds(&self) -> f64 {
        let units: u64 = self.fragments.iter().map(|f| u64::from(f.duration)).sum();
        units as f64 / f64::from(self.timescale.get())
    }
}

/// Why a stream head cannot be indexed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IndexError {
    /// The input ended in the middle of a structure. Fetching more of the
    /// head may succeed.
    #[error("truncated stream head")]
    Truncated,
    /// No `moov` box in the head: nothing to initialize playback with.
    #[error("no moov box in stream head")]
    MissingInit,
    /// No `sidx` box in the head: the stream does not index itself.
    #[error("no sidx box in stream head")]
    MissingIndex,
    /// The index references no fragments.
    #[error("sidx references no fragments")]
    EmptyIndex,
    /// The index declares a zero timescale, so its durations are meaningless.
    #[error("zero timescale in sidx")]
    ZeroTimescale,
    /// A box declares a size impossible for the layout it appears in.
    #[error("malformed box layout")]
    MalformedLayout,
    /// The index nests further indexes instead of referencing media
    /// fragments directly; multi-level indexing is out of scope.
    #[error("sidx nests child indexes, which is unsupported")]
    NestedIndex,
}

fn be16(head: &[u8], off: u64) -> Result<u16, IndexError> {
    let off = off as usize;
    let bytes = head.get(off..off + 2).ok_or(IndexError::Truncated)?;
    Ok(u16::from_be_bytes(bytes.try_into().expect("2 bytes")))
}

fn be32(head: &[u8], off: u64) -> Result<u32, IndexError> {
    let off = off as usize;
    let bytes = head.get(off..off + 4).ok_or(IndexError::Truncated)?;
    Ok(u32::from_be_bytes(bytes.try_into().expect("4 bytes")))
}

fn be64(head: &[u8], off: u64) -> Result<u64, IndexError> {
    let off = off as usize;
    let bytes = head.get(off..off + 8).ok_or(IndexError::Truncated)?;
    Ok(u64::from_be_bytes(bytes.try_into().expect("8 bytes")))
}

/// The result of walking a head's top-level boxes.
struct BoxWalk {
    /// `(type, box start, box end)` for each complete box. Box sizes are
    /// file lengths, not payload lengths.
    boxes: Vec<([u8; 4], u64, u64)>,
    /// The type of the box the head ended inside, when it stopped mid-box
    /// with enough bytes to name it — `None` when it ended inside a partial
    /// box header or the walk never stopped early.
    open: Option<[u8; 4]>,
    /// The input ended in the middle of a box or box header — the ordinary
    /// case for a fetched head, which ends inside the media data. When a
    /// required box is missing, this is what separates "fetch more of the
    /// head" (`Truncated`) from "the layout is genuinely absent".
    truncated: bool,
}

/// Walk the top-level box layout of `head`, stopping at the first box the
/// head does not fully hold — except when that box is the index itself:
/// without its end there is no fragment anchor, so that is a truncation
/// worth reporting immediately. Sizes are attacker-controlled, so every
/// addition is checked: a largesize smaller than its own 16-byte header is
/// malformed rather than a stall, and arithmetic that cannot represent a
/// box end is malformed rather than a wrap.
fn top_level_boxes(head: &[u8]) -> Result<BoxWalk, IndexError> {
    let mut boxes = Vec::new();
    let mut open = None;
    let mut off = 0u64;
    let len = head.len() as u64;
    while off + 8 <= len {
        let mut size = u64::from(be32(head, off)?);
        let typ: [u8; 4] = head[off as usize + 4..off as usize + 8].try_into().expect("4 bytes");
        if size == 1 {
            // 64-bit largesize follows the type.
            if off + 16 > len {
                open = Some(typ);
                break;
            }
            size = be64(head, off + 8)?;
            if size < 16 {
                return Err(IndexError::MalformedLayout);
            }
        } else if size == 0 {
            // Box extends to the end of the data.
            size = len - off;
        } else if size < 8 {
            return Err(IndexError::MalformedLayout);
        }
        let end = off.checked_add(size).ok_or(IndexError::MalformedLayout)?;
        if end > len {
            if typ == *b"sidx" {
                return Err(IndexError::Truncated);
            }
            open = Some(typ);
            break;
        }
        boxes.push((typ, off, end));
        off = end;
    }
    // Anything left over — a partial header or a partial box — means the
    // input ended mid-structure.
    Ok(BoxWalk { boxes, open, truncated: off < len })
}

/// Whether the head reached media data — an `mdat` or `moof` box, complete
/// or still open — before any top-level `sidx` could appear. Indexing is
/// then definitively impossible, so a caller fetching growing prefixes can
/// stop rather than reading up to the cap for an answer already known.
pub(crate) fn media_reached(head: &[u8]) -> bool {
    let Ok(walk) = top_level_boxes(head) else { return false };
    walk.open.is_some_and(|typ| typ == *b"mdat" || typ == *b"moof")
        || walk.boxes.iter().any(|(typ, _, _)| *typ == *b"mdat" || *typ == *b"moof")
}

/// Parse one indexed stream head. `head` must cover the file from byte 0
/// through the end of the `sidx` box; in practice the index sits in the
/// first tens of kilobytes. Fragment offsets anchor at the end of the index
/// plus its declared `first_offset`, following ISO/IEC 14496-12. The first
/// `sidx` box wins: multi-period files with several indexes are out of
/// scope.
pub fn parse_stream_index(head: &[u8]) -> Result<StreamIndex, IndexError> {
    let walk = top_level_boxes(head)?;
    // A required box absent from a truncated walk may simply sit beyond the
    // fetched prefix — fetching more can succeed — while in a complete walk
    // its absence is definitive.
    let missing = |absent: IndexError| if walk.truncated { IndexError::Truncated } else { absent };
    let moov_end = walk
        .boxes
        .iter()
        .find(|(typ, _, _)| typ == b"moov")
        .map(|(_, _, end)| *end)
        .ok_or(missing(IndexError::MissingInit))?;
    let (sidx_start, sidx_end) = walk
        .boxes
        .iter()
        .find(|(typ, _, _)| typ == b"sidx")
        .map(|(_, start, end)| (*start, *end))
        .ok_or(missing(IndexError::MissingIndex))?;

    // sidx payload: version+flags (4), reference_ID (4), timescale (4), then
    // earliest_presentation_time and first_offset (4+4 at version 0, 8+8 at
    // version 1), reserved (2), reference_count (2) and 12 bytes per entry.
    // An extended-size box carries a 16-byte header rather than 8.
    let payload = sidx_start + if be32(head, sidx_start)? == 1 { 16 } else { 8 };
    let version = *head.get(payload as usize).ok_or(IndexError::Truncated)?;
    let timescale = NonZeroU32::new(be32(head, payload + 8)?).ok_or(IndexError::ZeroTimescale)?;
    let count_off = match version {
        0 => payload + 22,
        1 => payload + 30,
        _ => return Err(IndexError::MalformedLayout),
    };
    let first_offset = match version {
        0 => u64::from(be32(head, payload + 16)?),
        _ => be64(head, payload + 20)?,
    };
    let count = u64::from(be16(head, count_off)?);
    if count == 0 {
        return Err(IndexError::EmptyIndex);
    }
    let entries_off = count_off + 2;
    if entries_off + count * 12 > sidx_end {
        return Err(IndexError::MalformedLayout);
    }
    if entries_off + count * 12 > head.len() as u64 {
        return Err(IndexError::Truncated);
    }

    let mut fragments = Vec::with_capacity(count as usize);
    let mut offset = sidx_end.checked_add(first_offset).ok_or(IndexError::MalformedLayout)?;
    for i in 0..count {
        let entry = entries_off + i * 12;
        let reference = be32(head, entry)?;
        // The high bit is the reference type: set means the entry points at
        // a child index rather than media bytes, which this module does not
        // resolve.
        if reference & 0x8000_0000 != 0 {
            return Err(IndexError::NestedIndex);
        }
        let len = u64::from(reference & 0x7FFF_FFFF);
        let duration = be32(head, entry + 4)?;
        fragments.push(Fragment { offset, len, duration });
        offset = offset.checked_add(len).ok_or(IndexError::MalformedLayout)?;
    }
    StreamIndex::new(moov_end, timescale, fragments)
}

/// Emit the complete HLS media playlist for one indexed stream. `uri` is
/// emitted as the byte source of every fragment and of the initialization
/// section; it must already be a valid playlist URI (in practice a proxy
/// path or an encoded upstream URL — this function performs no escaping).
pub fn media_playlist(index: &StreamIndex, uri: &str) -> String {
    let timescale = u64::from(index.timescale().get());
    let max_units = index.fragments().iter().map(|f| u64::from(f.duration)).max().unwrap_or(0);
    // The conservative ceiling: a fragment of exactly N seconds still yields
    // N, so the target never undercuts a player's buffer planning.
    let target = max_units.div_ceil(timescale);
    let mut out = String::new();
    out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
    out.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
    out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n");
    out.push_str(&format!("#EXT-X-MAP:URI=\"{uri}\",BYTERANGE=\"{}@0\"\n", index.init_len()));
    for f in index.fragments() {
        let seconds = f64::from(f.duration) / timescale as f64;
        out.push_str(&format!("#EXTINF:{seconds:.3},\n"));
        out.push_str(&format!("#EXT-X-BYTERANGE:{}@{}\n", f.len, f.offset));
        out.push_str(uri);
        out.push('\n');
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

/// The video half of a split-stream multivariant playlist. `codecs` is the
/// full `CODECS` attribute value, covering every rendition the variant
/// joins (in practice the video and audio codec strings, comma-joined).
#[derive(Debug, Clone, Copy)]
pub struct VideoVariant<'a> {
    /// URI of the video media playlist.
    pub uri: &'a str,
    /// Peak bandwidth hint in bits per second.
    pub bandwidth: u32,
    /// The full `CODECS` attribute value.
    pub codecs: &'a str,
    /// Pixel dimensions, when known.
    pub resolution: Option<(u32, u32)>,
}

/// The audio half of a split-stream multivariant playlist.
#[derive(Debug, Clone, Copy)]
pub struct AudioRendition<'a> {
    /// URI of the audio media playlist.
    pub uri: &'a str,
    /// The rendition's display name.
    pub name: &'a str,
}

/// Emit the multivariant playlist joining one video media playlist with one
/// default audio rendition — the verified shape for split-stream playback:
/// the audio rendition is grouped, default and autoselected, and the variant
/// names the group.
pub fn multivariant_playlist(video: &VideoVariant, audio: &AudioRendition) -> String {
    const GROUP: &str = "audio";
    let mut out = String::new();
    out.push_str("#EXTM3U\n");
    out.push_str(&format!(
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{GROUP}\",NAME=\"{}\",DEFAULT=YES,AUTOSELECT=YES,URI=\"{}\"\n",
        audio.name, audio.uri
    ));
    let resolution = video.resolution.map(|(w, h)| format!("RESOLUTION={w}x{h},")).unwrap_or_default();
    out.push_str(&format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={},{resolution}AUDIO=\"{GROUP}\",CODECS=\"{}\"\n",
        video.bandwidth, video.codecs
    ));
    out.push_str(video.uri);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One box with a 32-bit size.
    fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(payload.len() as u32 + 8).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    }

    /// One box with a 64-bit largesize.
    fn bx_large(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(&(payload.len() as u64 + 16).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// A version-1 sidx payload for `entries` of (byte length, duration).
    fn sidx_v1(timescale: u32, first_offset: u64, entries: &[(u32, u32)]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[1, 0, 0, 0]); // version 1, flags
        p.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&0u64.to_be_bytes()); // earliest_presentation_time
        p.extend_from_slice(&first_offset.to_be_bytes());
        p.extend_from_slice(&[0, 0]); // reserved
        p.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        for &(len, dur) in entries {
            p.extend_from_slice(&len.to_be_bytes());
            p.extend_from_slice(&dur.to_be_bytes());
            p.extend_from_slice(&0u32.to_be_bytes()); // SAP
        }
        p
    }

    /// A version-0 sidx payload.
    fn sidx_v0(timescale: u32, first_offset: u32, entries: &[(u32, u32)]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[0, 0, 0, 0]); // version 0, flags
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&first_offset.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        for &(len, dur) in entries {
            p.extend_from_slice(&len.to_be_bytes());
            p.extend_from_slice(&dur.to_be_bytes());
            p.extend_from_slice(&0u32.to_be_bytes());
        }
        p
    }

    /// A synthetic stream head: ftyp, a 64-byte moov, then the given sidx.
    fn head_with(sidx_payload: Vec<u8>) -> Vec<u8> {
        let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
        head.extend_from_slice(&bx(b"moov", &[7u8; 64]));
        head.extend_from_slice(&bx(b"sidx", &sidx_payload));
        head
    }

    fn moov_end() -> u64 {
        (12 + 8) + (64 + 8) // ftyp+moov
    }

    #[test]
    fn parses_version1_index_and_offsets_accumulate() {
        let sidx = sidx_v1(16000, 0, &[(1000, 80080), (1500, 80080), (900, 40000)]);
        let head = head_with(sidx);
        let sidx_end = head.len() as u64;
        let index = parse_stream_index(&head).expect("parses");
        assert_eq!(index.init_len(), moov_end());
        assert_eq!(index.timescale().get(), 16000);
        assert_eq!(index.fragments().len(), 3);
        assert_eq!(index.fragments()[0], Fragment { offset: sidx_end, len: 1000, duration: 80080 });
        assert_eq!(index.fragments()[1].offset, sidx_end + 1000);
        assert_eq!(index.fragments()[2].offset, sidx_end + 2500);
        assert!((index.duration_seconds() - 12.51).abs() < 0.001);
    }

    #[test]
    fn parses_version0_index() {
        let sidx = sidx_v0(90000, 0, &[(500, 450000)]);
        let head = head_with(sidx);
        let index = parse_stream_index(&head).expect("parses");
        assert_eq!(index.timescale().get(), 90000);
        assert_eq!(index.fragments()[0].len, 500);
        assert!((index.duration_seconds() - 5.0).abs() < 0.001);
    }

    #[test]
    fn first_offset_shifts_the_fragment_anchor() {
        let sidx = sidx_v1(16000, 48, &[(1000, 8000)]);
        let head = head_with(sidx);
        let sidx_end = head.len() as u64;
        let index = parse_stream_index(&head).expect("parses");
        assert_eq!(index.fragments()[0].offset, sidx_end + 48);
    }

    #[test]
    fn largesize_boxes_parse() {
        let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
        head.extend_from_slice(&bx_large(b"moov", &[7u8; 64]));
        head.extend_from_slice(&bx(b"sidx", &sidx_v1(16000, 0, &[(100, 8000)])));
        let index = parse_stream_index(&head).expect("parses");
        assert_eq!(index.init_len(), (12 + 8) + (64 + 16));
    }

    #[test]
    fn rejects_unindexable_heads() {
        // No moov at all.
        let only_sidx = bx(b"sidx", &sidx_v1(16000, 0, &[(100, 8000)]));
        assert_eq!(parse_stream_index(&only_sidx), Err(IndexError::MissingInit));

        // moov but no sidx.
        let mut no_sidx = bx(b"ftyp", b"isom\0\0\0\0isom");
        no_sidx.extend_from_slice(&bx(b"moov", &[7u8; 64]));
        assert_eq!(parse_stream_index(&no_sidx), Err(IndexError::MissingIndex));

        // Zero references.
        let empty = head_with(sidx_v1(16000, 0, &[]));
        assert_eq!(parse_stream_index(&empty), Err(IndexError::EmptyIndex));

        // Zero timescale.
        let zero_ts = head_with(sidx_v1(0, 0, &[(100, 8000)]));
        assert_eq!(parse_stream_index(&zero_ts), Err(IndexError::ZeroTimescale));

        // Entries cut short: the box header says they are there, the bytes are not.
        let mut truncated = head_with(sidx_v1(16000, 0, &[(100, 8000), (200, 8000)]));
        truncated.truncate(truncated.len() - 12);
        assert_eq!(parse_stream_index(&truncated), Err(IndexError::Truncated));

        // Nothing at all.
        assert_eq!(parse_stream_index(&[]), Err(IndexError::MissingInit));
    }

    #[test]
    fn heads_ending_inside_a_box_report_truncated() {
        // A head cut inside moov: the moov may simply continue beyond the
        // fetched prefix, so the answer is Truncated, not MissingInit.
        let mut inside_moov = bx(b"ftyp", b"isom\0\0\0\0isom");
        inside_moov.extend_from_slice(&bx(b"moov", &[7u8; 64])[..40]);
        assert_eq!(parse_stream_index(&inside_moov), Err(IndexError::Truncated));

        // A complete moov followed by a partial box header: the sidx may sit
        // further in, so Truncated rather than MissingIndex.
        let mut partial_header = bx(b"ftyp", b"isom\0\0\0\0isom");
        partial_header.extend_from_slice(&bx(b"moov", &[7u8; 64]));
        partial_header.extend_from_slice(&[0, 0, 0]);
        assert_eq!(parse_stream_index(&partial_header), Err(IndexError::Truncated));

        // The same layout carried to an exact box boundary is genuinely
        // missing its index.
        let mut exact_end = bx(b"ftyp", b"isom\0\0\0\0isom");
        exact_end.extend_from_slice(&bx(b"moov", &[7u8; 64]));
        assert_eq!(parse_stream_index(&exact_end), Err(IndexError::MissingIndex));

        // A head ending inside media data after a complete index parses
        // fine — the ordinary case for a fetched head.
        let mut indexed = head_with(sidx_v1(16000, 0, &[(100, 8000)]));
        indexed.extend_from_slice(&(1000000u32).to_be_bytes());
        indexed.extend_from_slice(b"mdat");
        indexed.extend_from_slice(&[0u8; 3]);
        assert!(parse_stream_index(&indexed).is_ok());
    }

    #[test]
    fn extended_size_sidx_parses() {
        // A largesize sidx box has a 16-byte header: the payload must not be
        // read at the 8-byte position.
        let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
        head.extend_from_slice(&bx(b"moov", &[7u8; 64]));
        head.extend_from_slice(&bx_large(b"sidx", &sidx_v1(16000, 0, &[(100, 8000)])));
        let index = parse_stream_index(&head).expect("parses");
        assert_eq!(index.timescale().get(), 16000);
        assert_eq!(index.fragments()[0].len, 100);
    }

    #[test]
    fn zero_largesize_is_malformed_not_a_stall() {
        // A largesize of zero cannot hold its own 16-byte header; before the
        // validation this looped forever at the same offset.
        let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
        head.extend_from_slice(&1u32.to_be_bytes());
        head.extend_from_slice(b"free");
        head.extend_from_slice(&0u64.to_be_bytes());
        assert_eq!(parse_stream_index(&head), Err(IndexError::MalformedLayout));
    }

    #[test]
    fn nested_index_references_are_rejected() {
        // The high bit of the first entry word marks a reference to a child
        // index rather than media bytes. Entries begin after the 32-byte
        // version-1 preamble.
        let mut entries = sidx_v1(16000, 0, &[(100, 8000)]);
        entries[32] |= 0x80;
        let head = head_with(entries);
        assert_eq!(parse_stream_index(&head), Err(IndexError::NestedIndex));
    }

    #[test]
    fn overflowing_offsets_are_malformed_not_panics() {
        // first_offset near u64::MAX: the anchor addition cannot wrap.
        let huge = head_with(sidx_v1(16000, u64::MAX, &[(100, 8000)]));
        assert_eq!(parse_stream_index(&huge), Err(IndexError::MalformedLayout));
    }

    #[test]
    fn stream_index_constructor_enforces_non_empty_fragments() {
        let timescale = NonZeroU32::new(16000).expect("nonzero");
        assert_eq!(StreamIndex::new(100, timescale, Vec::new()), Err(IndexError::EmptyIndex));
        let one = vec![Fragment { offset: 0, len: 10, duration: 5 }];
        assert!(StreamIndex::new(100, timescale, one).is_ok());
    }

    #[test]
    fn media_playlist_is_complete_and_exact() {
        let sidx = sidx_v1(16000, 0, &[(1000, 80080), (900, 40000)]);
        let head = head_with(sidx);
        let sidx_end = head.len() as u64;
        let index = parse_stream_index(&head).expect("parses");
        let playlist = media_playlist(&index, "http://192.0.2.1/p/x/0");
        let expected = format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:7\n\
             #EXT-X-TARGETDURATION:6\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-MAP:URI=\"http://192.0.2.1/p/x/0\",BYTERANGE=\"{}@0\"\n\
             #EXTINF:5.005,\n\
             #EXT-X-BYTERANGE:1000@{}\n\
             http://192.0.2.1/p/x/0\n\
             #EXTINF:2.500,\n\
             #EXT-X-BYTERANGE:900@{}\n\
             http://192.0.2.1/p/x/0\n\
             #EXT-X-ENDLIST\n",
            moov_end(),
            sidx_end,
            sidx_end + 1000
        );
        assert_eq!(playlist, expected);
    }

    #[test]
    fn target_duration_ceiling_keeps_exact_seconds() {
        // A fragment of exactly 5.000 seconds yields target 5, not 6.
        let sidx = sidx_v1(16000, 0, &[(100, 80000)]);
        let head = head_with(sidx);
        let index = parse_stream_index(&head).expect("parses");
        assert!(media_playlist(&index, "u").contains("#EXT-X-TARGETDURATION:5\n"));
    }

    #[test]
    fn multivariant_playlist_joins_video_and_audio() {
        let video = VideoVariant {
            uri: "video.m3u8",
            bandwidth: 2_000_000,
            codecs: "avc1.640032,mp4a.40.2",
            resolution: Some((1920, 1080)),
        };
        let audio = AudioRendition { uri: "audio.m3u8", name: "Audio" };
        let playlist = multivariant_playlist(&video, &audio);
        let expected = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,AUDIO=\"audio\",CODECS=\"avc1.640032,mp4a.40.2\"\n\
            video.m3u8\n";
        assert_eq!(playlist, expected);
    }

    #[test]
    fn multivariant_playlist_omits_unknown_resolution() {
        let video = VideoVariant { uri: "v", bandwidth: 100, codecs: "c", resolution: None };
        let audio = AudioRendition { uri: "a", name: "Audio" };
        let playlist = multivariant_playlist(&video, &audio);
        assert!(playlist.contains("BANDWIDTH=100,AUDIO="));
        assert!(!playlist.contains("RESOLUTION"));
    }
}
