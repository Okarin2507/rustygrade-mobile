//! DSF / DSDIFF (DFF) container probing for the library scanner and the playback extractors.
//!
//! Only the container is read here: where the 1-bit sound data lives, its rate / channel layout /
//! bit order, and where an embedded ID3v2 tag (or DFF `DIIN` text) is. Every size read from the
//! file is checked against the real stream length before it is used, so truncated or garbage input
//! yields an error, never a panic or a huge allocation.

use std::io::{self, Read, Seek, SeekFrom};

/// Largest embedded ID3v2 tag [`read_id3_blob`] loads into memory.
pub const MAX_ID3_BYTES: u64 = 16 * 1024 * 1024;

/// Largest DFF `DIIN` text (title / artist) that is read; longer ones are ignored.
const MAX_DIIN_TEXT: u64 = 64 * 1024;

/// Bound on the number of chunks walked in a DFF file (each is at least 12 bytes anyway).
const MAX_DFF_CHUNKS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DsdContainer {
    Dsf,
    Dff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DsdFileInfo {
    pub container: DsdContainer,
    /// 1-bit samples per second per channel (2_822_400 = DSD64).
    pub dsd_rate: u32,
    pub channels: u16,
    /// 1-bit samples per channel (exact, not rounded to blocks).
    pub samples_per_channel: u64,
    /// Absolute offset of the first sound-data byte.
    pub data_offset: u64,
    /// Bytes of sound data (DSF: whole block groups including the padding of the last one).
    /// Clamped to what the stream actually holds (DSF: to whole block groups).
    pub data_len: u64,
    /// DSF block size per channel (normally 4096); 0 for DFF (byte-interleaved).
    pub block_size_per_channel: u32,
    /// DSF `bits per sample == 1` => LSB-first bit order; DFF is always MSB-first.
    pub lsb_first: bool,
    /// (offset, len) of an embedded ID3v2 tag, if any.
    pub id3: Option<(u64, u64)>,
    /// DFF `DIIN`/`DITI`, used only when there is no ID3 tag.
    pub dff_title: Option<String>,
    /// DFF `DIIN`/`DIAR`.
    pub dff_artist: Option<String>,
}

impl DsdFileInfo {
    pub fn duration_secs(&self) -> f64 {
        if self.dsd_rate == 0 {
            return 0.0;
        }
        self.samples_per_channel as f64 / f64::from(self.dsd_rate)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DsdFileError {
    #[error("I/O error while reading the DSD file: {0}")]
    Io(#[from] io::Error),
    #[error("not a DSF or DSDIFF file")]
    NotDsd,
    #[error("truncated DSD file")]
    Truncated,
    #[error("malformed DSD file: {0}")]
    Malformed(&'static str),
    #[error("unsupported DSD file: {0}")]
    Unsupported(&'static str),
}

/// Sniffs the `"DSD "` (DSF) or `"FRM8"` (DSDIFF) magic and reads the container layout.
pub fn probe<R: Read + Seek>(r: &mut R) -> Result<DsdFileInfo, DsdFileError> {
    let stream_len = r.seek(SeekFrom::End(0))?;
    r.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 4];
    read_exact(r, &mut magic).map_err(|e| match e {
        DsdFileError::Truncated => DsdFileError::NotDsd,
        other => other,
    })?;
    match &magic {
        b"DSD " => probe_dsf(r, stream_len),
        b"FRM8" => probe_dff(r, stream_len),
        _ => Err(DsdFileError::NotDsd),
    }
}

/// Reads the embedded ID3v2 tag (header included), or `None` when there is none, it does not start
/// with an ID3v2 header, it is larger than [`MAX_ID3_BYTES`], or it cannot be read.
pub fn read_id3_blob<R: Read + Seek>(r: &mut R, info: &DsdFileInfo) -> Option<Vec<u8>> {
    let (offset, available) = info.id3?;
    if available < 10 {
        return None;
    }
    r.seek(SeekFrom::Start(offset)).ok()?;
    let mut header = [0u8; 10];
    r.read_exact(&mut header).ok()?;
    if &header[..3] != b"ID3" {
        return None;
    }
    // The size is synchsafe (7 bits per byte) and excludes the header and the optional footer.
    let body = header[6..10]
        .iter()
        .try_fold(0u64, |acc, &b| (b & 0x80 == 0).then_some((acc << 7) | u64::from(b)))?;
    let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
    // A tag that claims more than its container holds is cut to the container: lofty then reports
    // it as broken instead of this reading past it.
    let len = (10 + body + footer).min(available);
    if len > MAX_ID3_BYTES {
        return None;
    }
    let mut blob = Vec::with_capacity(len as usize);
    blob.extend_from_slice(&header);
    r.take(len - 10).read_to_end(&mut blob).ok()?;
    (blob.len() as u64 == len).then_some(blob)
}

/// `dsf` / `dff`, case-insensitive.
pub fn is_dsd_extension(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("dsf") || ext.eq_ignore_ascii_case("dff")
}

/// `"DSD64"`, `"DSD128"`, ... (multiples of 44.1 kHz, else of 48 kHz), or `"DSD"`.
pub fn codec_label(dsd_rate: u32) -> String {
    if dsd_rate == 0 {
        "DSD".to_owned()
    } else if dsd_rate.is_multiple_of(44_100) {
        format!("DSD{}", dsd_rate / 44_100)
    } else if dsd_rate.is_multiple_of(48_000) {
        format!("DSD{}", dsd_rate / 48_000)
    } else {
        "DSD".to_owned()
    }
}

// --- DSF (little-endian) ---------------------------------------------------------------------

fn probe_dsf<R: Read + Seek>(r: &mut R, stream_len: u64) -> Result<DsdFileInfo, DsdFileError> {
    // "DSD " chunk: size(8) total_file_size(8) metadata_pointer(8).
    let mut dsd = [0u8; 24];
    read_exact(r, &mut dsd)?;
    let dsd_chunk_size = le_u64(&dsd[0..8]);
    let metadata_pointer = le_u64(&dsd[16..24]);
    if !(28..=4096).contains(&dsd_chunk_size) {
        return Err(DsdFileError::Malformed("bad DSD chunk size"));
    }

    // "fmt " chunk.
    r.seek(SeekFrom::Start(dsd_chunk_size))?;
    let mut fmt = [0u8; 52];
    read_exact(r, &mut fmt)?;
    if &fmt[0..4] != b"fmt " {
        return Err(DsdFileError::Malformed("missing fmt chunk"));
    }
    let fmt_size = le_u64(&fmt[4..12]);
    if !(52..=4096).contains(&fmt_size) {
        return Err(DsdFileError::Malformed("bad fmt chunk size"));
    }
    let format_id = le_u32(&fmt[16..20]);
    let channel_num = le_u32(&fmt[24..28]);
    let sampling_frequency = le_u32(&fmt[28..32]);
    let bits_per_sample = le_u32(&fmt[32..36]);
    let sample_count = le_u64(&fmt[36..44]);
    let block_size = le_u32(&fmt[44..48]);
    if format_id != 0 {
        return Err(DsdFileError::Unsupported("DSF format is not raw DSD"));
    }
    let channels = valid_channels(channel_num)?;
    if sampling_frequency == 0 {
        return Err(DsdFileError::Malformed("sampling frequency is 0"));
    }
    let lsb_first = match bits_per_sample {
        1 => true,
        8 => false,
        _ => return Err(DsdFileError::Malformed("bits per sample is neither 1 nor 8")),
    };
    if block_size == 0 || block_size > 1 << 20 {
        return Err(DsdFileError::Malformed("bad block size"));
    }

    // "data" chunk.
    let data_chunk = dsd_chunk_size + fmt_size;
    r.seek(SeekFrom::Start(data_chunk))?;
    let mut data = [0u8; 12];
    read_exact(r, &mut data)?;
    if &data[0..4] != b"data" {
        return Err(DsdFileError::Malformed("missing data chunk"));
    }
    let data_chunk_size = le_u64(&data[4..12]);
    if data_chunk_size < 12 {
        return Err(DsdFileError::Malformed("bad data chunk size"));
    }
    let data_offset = data_chunk + 12;
    let declared = data_chunk_size - 12;
    let present = stream_len.saturating_sub(data_offset);
    // A truncated file keeps only its whole block groups, so readers can always de-interleave.
    let group = u64::from(block_size) * u64::from(channels);
    let data_len = if present < declared { present - present % group } else { declared };
    let samples_per_channel = sample_count.min(data_len / u64::from(channels) * 8);

    // The metadata pointer leads to an ID3v2 tag that runs to the end of the file.
    let id3 = (metadata_pointer != 0 && metadata_pointer >= data_offset && metadata_pointer < stream_len)
        .then(|| (metadata_pointer, stream_len - metadata_pointer));

    Ok(DsdFileInfo {
        container: DsdContainer::Dsf,
        dsd_rate: sampling_frequency,
        channels,
        samples_per_channel,
        data_offset,
        data_len,
        block_size_per_channel: block_size,
        lsb_first,
        id3,
        dff_title: None,
        dff_artist: None,
    })
}

// --- DSDIFF (big-endian, 64-bit IFF) ---------------------------------------------------------

#[derive(Default)]
struct DffProp {
    sample_rate: Option<u32>,
    channels: Option<u16>,
    compression: Option<[u8; 4]>,
}

fn probe_dff<R: Read + Seek>(r: &mut R, stream_len: u64) -> Result<DsdFileInfo, DsdFileError> {
    let mut head = [0u8; 12];
    read_exact(r, &mut head)?;
    let form_size = be_u64(&head[0..8]);
    if &head[8..12] != b"DSD " {
        return Err(DsdFileError::NotDsd);
    }
    // The form size counts from the form type on (offset 12); a lying one is cut to the stream.
    let form_end = 12u64.saturating_add(form_size).min(stream_len);

    let mut prop: Option<DffProp> = None;
    let mut sound: Option<(u64, u64)> = None;
    let mut id3 = None;
    let mut title = None;
    let mut artist = None;

    let mut pos = 16u64;
    for _ in 0..MAX_DFF_CHUNKS {
        let Some((id, payload, size)) = chunk_header(r, pos, form_end)? else {
            break;
        };
        // Clamped to the form: the last chunk of a truncated file still counts.
        let avail = size.min(form_end - payload);
        match &id {
            b"PROP" => prop = Some(read_dff_prop(r, payload, avail)?),
            b"DSD " => sound = Some((payload, avail)),
            b"DST " => return Err(DsdFileError::Unsupported("DST-compressed DSDIFF")),
            b"ID3 " => id3 = Some((payload, avail)),
            b"DIIN" => read_dff_diin(r, payload, avail, &mut title, &mut artist)?,
            _ => {}
        }
        // Payloads are padded to an even length.
        match payload.checked_add(size).and_then(|e| e.checked_add(size & 1)) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }

    let prop = prop.ok_or(DsdFileError::Malformed("missing PROP chunk"))?;
    match prop.compression.as_ref() {
        None | Some(b"DSD ") => {}
        Some(b"DST ") => return Err(DsdFileError::Unsupported("DST-compressed DSDIFF")),
        Some(_) => return Err(DsdFileError::Unsupported("unknown DSDIFF compression")),
    }
    let dsd_rate = prop
        .sample_rate
        .filter(|&r| r > 0)
        .ok_or(DsdFileError::Malformed("missing sample rate"))?;
    let channels = prop
        .channels
        .ok_or(DsdFileError::Malformed("missing channel count"))
        .and_then(|c| valid_channels(u32::from(c)))?;
    let (data_offset, data_len) = sound.ok_or(DsdFileError::Malformed("missing DSD sound data chunk"))?;

    Ok(DsdFileInfo {
        container: DsdContainer::Dff,
        dsd_rate,
        channels,
        samples_per_channel: data_len / u64::from(channels) * 8,
        data_offset,
        data_len,
        block_size_per_channel: 0,
        lsb_first: false,
        id3,
        dff_title: title,
        dff_artist: artist,
    })
}

/// Reads the chunk header at `pos`: (id, payload offset, declared payload size). `None` when no
/// complete header fits before `end`.
fn chunk_header<R: Read + Seek>(r: &mut R, pos: u64, end: u64) -> Result<Option<([u8; 4], u64, u64)>, DsdFileError> {
    if pos.checked_add(12).is_none_or(|h| h > end) {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(pos))?;
    let mut h = [0u8; 12];
    read_exact(r, &mut h)?;
    let id = [h[0], h[1], h[2], h[3]];
    Ok(Some((id, pos + 12, be_u64(&h[4..12]))))
}

fn read_dff_prop<R: Read + Seek>(r: &mut R, payload: u64, len: u64) -> Result<DffProp, DsdFileError> {
    if len < 4 {
        return Err(DsdFileError::Malformed("PROP chunk too short"));
    }
    r.seek(SeekFrom::Start(payload))?;
    let mut kind = [0u8; 4];
    read_exact(r, &mut kind)?;
    if &kind != b"SND " {
        return Err(DsdFileError::Malformed("PROP chunk is not SND"));
    }
    let end = payload + len;
    let mut prop = DffProp::default();
    let mut pos = payload + 4;
    for _ in 0..MAX_DFF_CHUNKS {
        let Some((id, sub, size)) = chunk_header(r, pos, end)? else {
            break;
        };
        let avail = size.min(end - sub);
        r.seek(SeekFrom::Start(sub))?;
        match &id {
            b"FS  " if avail >= 4 => {
                let mut b = [0u8; 4];
                read_exact(r, &mut b)?;
                prop.sample_rate = Some(u32::from_be_bytes(b));
            }
            b"CHNL" if avail >= 2 => {
                let mut b = [0u8; 2];
                read_exact(r, &mut b)?;
                prop.channels = Some(u16::from_be_bytes(b));
            }
            b"CMPR" if avail >= 4 => {
                let mut b = [0u8; 4];
                read_exact(r, &mut b)?;
                prop.compression = Some(b);
            }
            _ => {}
        }
        match sub.checked_add(size).and_then(|e| e.checked_add(size & 1)) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }
    Ok(prop)
}

fn read_dff_diin<R: Read + Seek>(
    r: &mut R,
    payload: u64,
    len: u64,
    title: &mut Option<String>,
    artist: &mut Option<String>,
) -> Result<(), DsdFileError> {
    let end = payload + len;
    let mut pos = payload;
    for _ in 0..MAX_DFF_CHUNKS {
        let Some((id, sub, size)) = chunk_header(r, pos, end)? else {
            break;
        };
        let avail = size.min(end - sub);
        let slot = match &id {
            b"DITI" => Some(&mut *title),
            b"DIAR" => Some(&mut *artist),
            _ => None,
        };
        if let Some(slot) = slot
            && avail >= 4
        {
            r.seek(SeekFrom::Start(sub))?;
            let mut count = [0u8; 4];
            read_exact(r, &mut count)?;
            let count = u64::from(u32::from_be_bytes(count));
            if count <= avail - 4 && count <= MAX_DIIN_TEXT {
                let mut text = Vec::with_capacity(count as usize);
                r.take(count).read_to_end(&mut text)?;
                let text = String::from_utf8_lossy(&text);
                let text = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
                if !text.is_empty() {
                    *slot = Some(text.to_owned());
                }
            }
        }
        match sub.checked_add(size).and_then(|e| e.checked_add(size & 1)) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }
    Ok(())
}

// --- helpers ---------------------------------------------------------------------------------

fn valid_channels(n: u32) -> Result<u16, DsdFileError> {
    match u16::try_from(n) {
        Ok(c @ 1..=8) => Ok(c),
        _ => Err(DsdFileError::Malformed("bad channel count")),
    }
}

fn read_exact<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), DsdFileError> {
    r.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => DsdFileError::Truncated,
        _ => DsdFileError::Io(e),
    })
}

fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le_u64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

fn be_u64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_be_bytes(a)
}

// --- test fixtures ---------------------------------------------------------------------------

/// Synthetic DSD files for tests (here and in the scanner).
#[cfg(test)]
pub(crate) mod fixtures {
    /// A minimal ID3v2.4 tag with `TIT2` / `TPE1` (and `TALB` when given).
    pub fn id3_tag(title: &str, artist: &str, album: Option<&str>) -> Vec<u8> {
        id3_tag_with_cover(title, artist, album, None)
    }

    /// [`id3_tag`] plus an `APIC` front cover holding `png`.
    pub fn id3_tag_with_cover(title: &str, artist: &str, album: Option<&str>, png: Option<&[u8]>) -> Vec<u8> {
        let mut frames = Vec::new();
        let mut frame = |id: &[u8; 4], body: &[u8]| {
            frames.extend_from_slice(id);
            frames.extend_from_slice(&synchsafe(body.len() as u32));
            frames.extend_from_slice(&[0, 0]); // flags
            frames.extend_from_slice(body);
        };
        let text = |t: &str| [&[3u8][..], t.as_bytes()].concat(); // UTF-8
        frame(b"TIT2", &text(title));
        frame(b"TPE1", &text(artist));
        if let Some(album) = album {
            frame(b"TALB", &text(album));
        }
        if let Some(png) = png {
            // Latin-1, MIME type, front cover, empty description, data.
            frame(b"APIC", &[&b"\x00image/png\x00\x03\x00"[..], png].concat());
        }
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend_from_slice(&synchsafe(frames.len() as u32));
        tag.extend_from_slice(&frames);
        tag
    }

    fn synchsafe(n: u32) -> [u8; 4] {
        [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
    }

    /// A DSF file: `channels` x `groups` blocks of `block` bytes, `samples` per channel, LSB-first.
    pub fn dsf(rate: u32, channels: u32, samples: u64, block: u32, groups: u64, id3: Option<&[u8]>) -> Vec<u8> {
        let data_bytes = groups * u64::from(block) * u64::from(channels);
        let data_chunk = 12 + data_bytes;
        let data_end = 28 + 52 + data_chunk;
        let total = data_end + id3.map_or(0, |t| t.len() as u64);
        let mut b = Vec::new();
        b.extend_from_slice(b"DSD ");
        b.extend_from_slice(&28u64.to_le_bytes());
        b.extend_from_slice(&total.to_le_bytes());
        b.extend_from_slice(&(if id3.is_some() { data_end } else { 0 }).to_le_bytes());
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&52u64.to_le_bytes());
        for v in [1u32, 0, 2, channels, rate, 1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&samples.to_le_bytes());
        b.extend_from_slice(&block.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data_chunk.to_le_bytes());
        b.extend((0..data_bytes).map(|i| i as u8));
        if let Some(t) = id3 {
            b.extend_from_slice(t);
        }
        b
    }

    fn dff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = id.to_vec();
        c.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        c.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    fn diin_text(id: &[u8; 4], text: &str) -> Vec<u8> {
        let mut p = (text.len() as u32).to_be_bytes().to_vec();
        p.extend_from_slice(text.as_bytes());
        dff_chunk(id, &p)
    }

    /// A DSDIFF file with `data_bytes` of interleaved sound data.
    pub fn dff(
        rate: u32,
        channels: u16,
        compression: &[u8; 4],
        data_bytes: usize,
        id3: Option<&[u8]>,
        diin: Option<(&str, &str)>,
    ) -> Vec<u8> {
        let mut prop = b"SND ".to_vec();
        prop.extend(dff_chunk(b"FS  ", &rate.to_be_bytes()));
        let mut chnl = channels.to_be_bytes().to_vec();
        for i in 0..channels {
            chnl.extend_from_slice(if i == 0 { b"SLFT" } else { b"SRGT" });
        }
        prop.extend(dff_chunk(b"CHNL", &chnl));
        let mut cmpr = compression.to_vec();
        cmpr.extend_from_slice(b"\x0eNot compressed\x00");
        prop.extend(dff_chunk(b"CMPR", &cmpr));
        prop.extend(dff_chunk(b"ABSS", &[0; 8]));

        let mut body = b"DSD ".to_vec();
        body.extend(dff_chunk(b"FVER", &0x0105_0000u32.to_be_bytes()));
        body.extend(dff_chunk(b"PROP", &prop));
        let sound: Vec<u8> = (0..data_bytes).map(|i| i as u8).collect();
        body.extend(dff_chunk(if compression == b"DST " { b"DST " } else { b"DSD " }, &sound));
        if let Some((title, artist)) = diin {
            let mut d = diin_text(b"DIAR", artist);
            d.extend(diin_text(b"DITI", title));
            body.extend(dff_chunk(b"DIIN", &d));
        }
        if let Some(t) = id3 {
            body.extend(dff_chunk(b"ID3 ", t));
        }
        let mut b = b"FRM8".to_vec();
        b.extend_from_slice(&(body.len() as u64).to_be_bytes());
        b.extend(body);
        b
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{dff, dsf, id3_tag};
    use super::*;
    use std::io::Cursor;

    fn probe_bytes(b: &[u8]) -> Result<DsdFileInfo, DsdFileError> {
        probe(&mut Cursor::new(b))
    }

    #[test]
    fn dsf_without_id3() {
        // 3 block groups of 4096 bytes per channel; the last one is partly padding.
        let samples = 2 * 4096 * 8 + 1000;
        let b = dsf(2_822_400, 2, samples, 4096, 3, None);
        let info = probe_bytes(&b).unwrap();
        assert_eq!(
            info,
            DsdFileInfo {
                container: DsdContainer::Dsf,
                dsd_rate: 2_822_400,
                channels: 2,
                samples_per_channel: samples,
                data_offset: 92,
                data_len: 3 * 4096 * 2,
                block_size_per_channel: 4096,
                lsb_first: true,
                id3: None,
                dff_title: None,
                dff_artist: None,
            }
        );
        assert!((info.duration_secs() - samples as f64 / 2_822_400.0).abs() < 1e-12);
        assert_eq!(read_id3_blob(&mut Cursor::new(&b), &info), None);
    }

    #[test]
    fn dsf_with_id3() {
        let tag = id3_tag("Song", "Band", None);
        let b = dsf(5_644_800, 1, 4096 * 8, 4096, 1, Some(&tag));
        let info = probe_bytes(&b).unwrap();
        assert_eq!(info.dsd_rate, 5_644_800);
        assert_eq!(info.channels, 1);
        assert_eq!(info.data_offset, 92);
        assert_eq!(info.data_len, 4096);
        let id3_at = 92 + 4096;
        assert_eq!(info.id3, Some((id3_at, tag.len() as u64)));
        assert_eq!(read_id3_blob(&mut Cursor::new(&b), &info).unwrap(), tag);
    }

    #[test]
    fn dsf_msb_first_and_unsupported_format() {
        let mut b = dsf(2_822_400, 2, 8, 4096, 1, None);
        b[28 + 32..28 + 36].copy_from_slice(&8u32.to_le_bytes());
        assert!(!probe_bytes(&b).unwrap().lsb_first);
        b[28 + 16..28 + 20].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(probe_bytes(&b), Err(DsdFileError::Unsupported(_))));
    }

    #[test]
    fn dsf_truncated_data_is_clamped_and_header_truncation_errors() {
        let b = dsf(2_822_400, 2, 4 * 4096 * 8, 4096, 4, None);
        // Cut 100 bytes into the second block group: only the first, whole group is kept.
        let cut = &b[..92 + 2 * 4096 + 100];
        let info = probe_bytes(cut).unwrap();
        assert_eq!(info.data_len, 2 * 4096);
        assert_eq!(info.samples_per_channel, 4096 * 8);
        for len in [10, 40, 85] {
            assert!(matches!(probe_bytes(&b[..len]), Err(DsdFileError::Truncated)), "{len}");
        }
    }

    #[test]
    fn dsf_garbage_sizes_never_panic() {
        let tag = id3_tag("T", "A", None);
        let base = dsf(2_822_400, 2, 4096 * 8, 4096, 1, Some(&tag));
        // Corrupt every 8-byte header field with all-ones and with zero.
        for off in (4..92).step_by(4) {
            for fill in [0x00u8, 0xff] {
                let mut b = base.clone();
                b[off..off + 4].fill(fill);
                if let Ok(info) = probe_bytes(&b) {
                    let _ = read_id3_blob(&mut Cursor::new(&b), &info);
                    let _ = info.duration_secs();
                }
            }
        }
    }

    #[test]
    fn dff_without_id3() {
        let b = dff(2_822_400, 2, b"DSD ", 1000, None, None);
        let info = probe_bytes(&b).unwrap();
        assert_eq!(info.container, DsdContainer::Dff);
        assert_eq!(info.dsd_rate, 2_822_400);
        assert_eq!(info.channels, 2);
        assert_eq!(info.data_len, 1000);
        assert_eq!(info.samples_per_channel, 1000 / 2 * 8);
        assert_eq!(&b[info.data_offset as usize - 12..info.data_offset as usize - 8], b"DSD ");
        assert_eq!(b[info.data_offset as usize], 0);
        assert_eq!(b[info.data_offset as usize + 999], (999 % 256) as u8);
        assert_eq!(info.block_size_per_channel, 0);
        assert!(!info.lsb_first);
        assert_eq!(info.id3, None);
        assert_eq!(info.dff_title, None);
        assert_eq!(info.dff_artist, None);
        assert!((info.duration_secs() - 4000.0 / 2_822_400.0).abs() < 1e-12);
    }

    #[test]
    fn dff_with_id3_and_diin() {
        let tag = id3_tag("Song", "Band", Some("Album"));
        let b = dff(11_289_600, 2, b"DSD ", 64, Some(&tag), Some(("Dff Title", "Dff Artist")));
        let info = probe_bytes(&b).unwrap();
        assert_eq!(info.dsd_rate, 11_289_600);
        assert_eq!(info.data_len, 64);
        assert_eq!(info.dff_title.as_deref(), Some("Dff Title"));
        assert_eq!(info.dff_artist.as_deref(), Some("Dff Artist"));
        let (off, len) = info.id3.unwrap();
        assert_eq!(len, tag.len() as u64);
        assert_eq!(&b[off as usize..off as usize + 3], b"ID3");
        assert_eq!(read_id3_blob(&mut Cursor::new(&b), &info).unwrap(), tag);
    }

    #[test]
    fn dff_dst_is_rejected() {
        let b = dff(2_822_400, 2, b"DST ", 100, None, None);
        assert!(matches!(probe_bytes(&b), Err(DsdFileError::Unsupported(_))));
    }

    #[test]
    fn dff_truncated_inputs_error_or_clamp() {
        let b = dff(2_822_400, 2, b"DSD ", 1000, None, None);
        assert!(matches!(probe_bytes(&b[..2]), Err(DsdFileError::NotDsd)));
        assert!(matches!(probe_bytes(&b[..10]), Err(DsdFileError::Truncated)));
        // Cut inside PROP: no sound data chunk.
        assert!(probe_bytes(&b[..60]).is_err());
        // Cut inside the sound data: clamped.
        let data_offset = probe_bytes(&b).unwrap().data_offset as usize;
        let info = probe_bytes(&b[..data_offset + 100]).unwrap();
        assert_eq!(info.data_len, 100);
        for len in 0..b.len() {
            let _ = probe_bytes(&b[..len]);
        }
    }

    #[test]
    fn garbage_is_not_dsd() {
        assert!(matches!(probe_bytes(b"fLaC\0\0\0\0"), Err(DsdFileError::NotDsd)));
        assert!(matches!(probe_bytes(b""), Err(DsdFileError::NotDsd)));
        let mut b = dff(2_822_400, 2, b"DSD ", 10, None, None);
        b[12..16].copy_from_slice(b"AIFF");
        assert!(matches!(probe_bytes(&b), Err(DsdFileError::NotDsd)));
    }

    #[test]
    fn id3_blob_is_refused_when_huge_or_not_id3() {
        let tag = id3_tag("T", "A", None);
        let b = dsf(2_822_400, 1, 8, 4096, 1, Some(&tag));
        let mut info = probe_bytes(&b).unwrap();
        let (off, _) = info.id3.unwrap();
        info.id3 = Some((off + 1, 20));
        assert_eq!(read_id3_blob(&mut Cursor::new(&b), &info), None, "not at an ID3 header");
        // A header claiming a > 16 MiB tag in a container that is that large.
        let mut big = tag.clone();
        big[6..10].copy_from_slice(&[0x08, 0x00, 0x00, 0x00]);
        let b = dsf(2_822_400, 1, 8, 4096, 1, Some(&big));
        let mut info = probe_bytes(&b).unwrap();
        info.id3 = info.id3.map(|(o, _)| (o, MAX_ID3_BYTES + 100));
        assert_eq!(read_id3_blob(&mut Cursor::new(&b), &info), None);
    }

    #[test]
    fn labels_and_extensions() {
        assert_eq!(codec_label(2_822_400), "DSD64");
        assert_eq!(codec_label(5_644_800), "DSD128");
        assert_eq!(codec_label(11_289_600), "DSD256");
        assert_eq!(codec_label(22_579_200), "DSD512");
        assert_eq!(codec_label(3_072_000), "DSD64");
        assert_eq!(codec_label(1_234_567), "DSD");
        assert_eq!(codec_label(0), "DSD");
        assert!(is_dsd_extension("DSF") && is_dsd_extension("dff") && !is_dsd_extension("flac"));
    }
}
