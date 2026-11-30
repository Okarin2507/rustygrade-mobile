use std::io::{BufReader, Cursor};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use lofty::config::ParseOptions;
use lofty::file::TaggedFile;
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::probe::Probe;
use lofty::properties::FileProperties;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};

use super::{Parsed, ScanCtx};
use crate::dsd_file::{self, DsdFileInfo};
use crate::error_log;
use crate::library::{REPLAY_GAIN_KEY, SCAN_SCHEMA, SCAN_SCHEMA_KEY};
use crate::models::ReplayGain;

/// Opens `path` (real file or SAF document) and reads its tags. Mirrors `Probe::open`: the type is
/// taken from the extension when known, otherwise guessed from the content.
pub(super) fn read_tagged(path: &Path, ctx: &ScanCtx<'_>, read_cover: bool) -> Result<TaggedFile, ParseFailure> {
    if is_dsd_path(path) {
        return read_dsd(path, ctx, read_cover).map(|(tagged, _)| tagged);
    }
    let file = ctx.open(path).ok_or(ParseFailure::Unavailable)?;
    let mut probe = Probe::new(BufReader::new(file))
        .options(ParseOptions::new().read_cover_art(read_cover));
    probe = match FileType::from_path(path) {
        Some(ft) => probe.set_file_type(ft),
        None => probe.guess_file_type().map_err(|_| ParseFailure::Unparseable)?,
    };
    probe.read().map_err(|_| ParseFailure::Unparseable)
}

fn is_dsd_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(dsd_file::is_dsd_extension)
}

/// A DSF / DFF file: lofty does not know these containers, so the layout comes from
/// [`dsd_file::probe`] and the tags from the embedded ID3v2 tag, parsed on its own as an
/// ID3v2-only "MPEG" buffer (properties off, so no audio frame is required). Without one, a DFF's
/// `DIIN` title / artist fill an otherwise empty tag. The returned `TaggedFile` carries no
/// properties: they are in the `DsdFileInfo`.
fn read_dsd(path: &Path, ctx: &ScanCtx<'_>, read_cover: bool) -> Result<(TaggedFile, DsdFileInfo), ParseFailure> {
    let mut file = BufReader::new(ctx.open(path).ok_or(ParseFailure::Unavailable)?);
    let info = dsd_file::probe(&mut file).map_err(|e| match e {
        dsd_file::DsdFileError::Io(_) => ParseFailure::Unavailable,
        _ => ParseFailure::Unparseable,
    })?;
    let mut tagged = dsd_file::read_id3_blob(&mut file, &info)
        .and_then(|blob| parse_id3_blob(blob, read_cover))
        .unwrap_or_else(|| TaggedFile::new(FileType::Mpeg, FileProperties::default(), Vec::new()));
    if info.dff_title.is_some() || info.dff_artist.is_some() {
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(TagType::Id3v2));
        }
        if let Some(tag) = tagged.primary_tag_mut() {
            if let Some(title) = &info.dff_title
                && tag.title().is_none()
            {
                tag.set_title(title.clone());
            }
            if let Some(artist) = &info.dff_artist
                && tag.artist().is_none()
            {
                tag.set_artist(artist.clone());
            }
        }
    }
    Ok((tagged, info))
}

/// The ID3v2 tag of a DSD file, or `None` if lofty rejects it (the audio is still usable).
fn parse_id3_blob(mut blob: Vec<u8>, read_cover: bool) -> Option<TaggedFile> {
    // lofty's MPEG reader looks for trailing ID3v1 / Lyrics3 / APE tags by seeking back from the
    // end, which fails on a buffer shorter than 128 bytes. Zeros are ID3v2 padding: harmless.
    blob.resize(blob.len() + 128, 0);
    Probe::new(Cursor::new(blob))
        .set_file_type(FileType::Mpeg)
        .options(ParseOptions::new().read_properties(false).read_cover_art(read_cover))
        .read()
        .ok()
}

/// Why a file produced no track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParseFailure {
    /// It could not be opened: possibly temporary, so it is retried on the next scan.
    Unavailable,
    /// It opened but is not readable audio (corrupt, wrong format, or the parser panicked).
    Unparseable,
}

/// `parse_file` that survives a panic in the tag parser: the file is skipped and logged.
pub(super) fn parse_guarded(path: &Path, ctx: &ScanCtx<'_>) -> Result<Parsed, ParseFailure> {
    match catch_unwind(AssertUnwindSafe(|| parse_file(path, ctx))) {
        Ok(parsed) => parsed,
        Err(_) => {
            error_log::write("scanner", &format!("panic while parsing {}", path.display()));
            Err(ParseFailure::Unparseable)
        }
    }
}

fn parse_file(path: &Path, ctx: &ScanCtx<'_>) -> Result<Parsed, ParseFailure> {
    let (tagged, dsd) = if is_dsd_path(path) {
        let (tagged, info) = read_dsd(path, ctx, false)?;
        (tagged, Some(info))
    } else {
        (read_tagged(path, ctx, false)?, None)
    };
    let props = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let file_path = path.to_string_lossy().into_owned();
    let album_artist = tag
        .and_then(|t| t.get_string(ItemKey::AlbumArtist))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let artist = tag
        .and_then(|t| t.artist())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| album_artist.clone())
        .unwrap_or_else(|| "Unknown Artist".to_owned());
    let title = tag
        .and_then(|t| t.title())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown")
                .to_owned()
        });
    let album = tag
        .and_then(|t| t.album())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown Album".to_owned());

    let track_number = tag.and_then(|t| t.track()).unwrap_or(0) as i32;
    let disc_number = tag.and_then(|t| t.disk()).filter(|&d| d > 0).unwrap_or(1) as i32;
    let year = tag
        .and_then(|t| t.date().map(|ts| ts.year as i32))
        .unwrap_or(0);

    // Quick cover presence check without reading large blobs for FLAC/MP3/MP4 where supported;
    // Note: with read_cover_art(false), tag.pictures() may be empty, so cover lookup inspects the
    // first tracks of albums lacking cover art in stage 6.
    let has_picture = tag.is_some_and(|t| !t.pictures().is_empty());
    let replay_gain = tag.map(read_replay_gain).unwrap_or_default();

    let (duration, codec, sample_rate, bits_per_sample, channels) = match &dsd {
        Some(info) => (
            info.duration_secs(),
            dsd_file::codec_label(info.dsd_rate),
            i32::try_from(info.dsd_rate).unwrap_or(i32::MAX),
            1,
            i32::from(info.channels),
        ),
        None => (
            props.duration().as_secs_f64(),
            codec_name(tagged.file_type(), path, props.bit_depth()),
            props.sample_rate().unwrap_or(0) as i32,
            props.bit_depth().unwrap_or(0) as i32,
            props.channels().unwrap_or(0) as i32,
        ),
    };

    Ok(Parsed {
        file_path,
        title,
        artist,
        album_artist,
        album,
        duration,
        track_number,
        disc_number,
        year,
        codec,
        sample_rate,
        bits_per_sample,
        channels,
        has_picture,
        replay_gain,
    })
}

/// The `extra` of a freshly scanned track: the schema marker and the ReplayGain tags.
pub(super) fn track_extra(rg: &ReplayGain) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::{Map, Value, json};
    let mut extra = Map::new();
    extra.insert(SCAN_SCHEMA_KEY.to_owned(), Value::from(SCAN_SCHEMA));
    if !rg.is_empty() {
        let mut o = Map::new();
        for (key, v) in [
            ("trackGain", rg.track_gain_db),
            ("trackPeak", rg.track_peak),
            ("albumGain", rg.album_gain_db),
            ("albumPeak", rg.album_peak),
        ] {
            if let Some(v) = v {
                o.insert(key.to_owned(), json!(v));
            }
        }
        extra.insert(REPLAY_GAIN_KEY.to_owned(), Value::Object(o));
    }
    extra
}

/// `"-6.54 dB"`, `"+3 dB"`, `"0.988"` -> the leading number.
pub(super) fn parse_tag_number(raw: &str) -> Option<f32> {
    // The unit is optional and may touch the number ("-6.54dB").
    let number = raw.trim().trim_end_matches(|c: char| c.is_alphabetic()).trim();
    number.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Opus stores `R128_*_GAIN` as Q7.8 dB relative to -23 LUFS; ReplayGain's reference is -18 LUFS.
pub(super) fn parse_r128_gain(raw: &str) -> Option<f32> {
    // RFC 7845: a signed 16-bit integer.
    let q: i16 = raw.trim().parse().ok()?;
    Some(f32::from(q) / 256.0 + 5.0)
}

fn read_replay_gain(tag: &lofty::tag::Tag) -> ReplayGain {
    let text = |key: ItemKey| tag.get_string(key);
    ReplayGain {
        track_gain_db: text(ItemKey::ReplayGainTrackGain)
            .and_then(parse_tag_number)
            .or_else(|| text(ItemKey::R128TrackGain).and_then(parse_r128_gain)),
        track_peak: text(ItemKey::ReplayGainTrackPeak).and_then(parse_tag_number),
        album_gain_db: text(ItemKey::ReplayGainAlbumGain)
            .and_then(parse_tag_number)
            .or_else(|| text(ItemKey::R128AlbumGain).and_then(parse_r128_gain)),
        album_peak: text(ItemKey::ReplayGainAlbumPeak).and_then(parse_tag_number),
    }
}

/// `bit_depth` is what lofty reports for the stream: in an MP4 container only the lossless codecs
/// (ALAC, FLAC) have one, so it tells an ALAC `.m4a` from an AAC one.
pub(super) fn codec_name(ft: FileType, path: &Path, bit_depth: Option<u8>) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ft {
        FileType::Flac => "FLAC".to_owned(),
        FileType::Mpeg => "MPEG 1 Layer 3".to_owned(),
        FileType::Opus => "Opus".to_owned(),
        FileType::Vorbis => "Vorbis I".to_owned(),
        FileType::Wav | FileType::Aiff => "PCM".to_owned(),
        FileType::Aac => "AAC".to_owned(),
        FileType::Mp4 => {
            if ext == "alac" || bit_depth.is_some() {
                "ALAC".to_owned()
            } else {
                "AAC".to_owned()
            }
        }
        _ => match ext.as_str() {
            "wma" => "Windows Media Audio".to_owned(),
            "" => "AUDIO".to_owned(),
            other => other.to_ascii_uppercase(),
        },
    }
}
