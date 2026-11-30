//! Bit-exact PCM format selection and wire packing for USB Audio Class Type I streams.
//!
//! Per the UAC1 (Type I 2.2.2) and UAC2 (Formats 2.3.1.5) specifications, USB Audio Type I PCM
//! samples are ALWAYS little-endian signed two's complement, MSB-aligned (left-justified) inside
//! `bSubslotSize` bytes with unused LSBs zero-padded:
//! - 2-byte subslot: `S16_LE`
//! - 3-byte subslot: `S24_3LE` (16-bit input is shifted left by 8, LSB = 0x00)
//! - 4-byte subslot: `S32_LE` (16-bit shifted left by 16, 24-bit shifted left by 8 — 100% bit-exact)
//!
//! No dithering, no gain scaling, and no sample-rate conversion ever occur here.

use crate::descriptors::{StreamAltSetting, UacVersion};
use crate::timing::{UsbSpeed, packets_per_sec};

/// Input PCM encoding delivered by the player/decoder (matches Android/Media3 `C.ENCODING_PCM_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPcmFormat {
    /// 16-bit signed little-endian integer.
    Pcm16Le,
    /// 24-bit signed little-endian packed (3 bytes/sample).
    Pcm24Le,
    /// 24-bit signed big-endian packed (3 bytes/sample).
    Pcm24Be,
    /// 32-bit signed little-endian integer (full 32-bit MSB-aligned).
    Pcm32Le,
    /// 32-bit signed big-endian integer.
    Pcm32Be,
    /// 32-bit IEEE-754 little-endian float (`[-1.0, 1.0)`).
    ///
    /// Android's `c2.android.flac.decoder` outputs 16-bit and 24-bit FLAC as `sample / 2^15` or
    /// `sample / 2^23` in IEEE-754 float32, which is a pure exponent shift (all 16 or 24 bits are
    /// preserved with zero rounding error and recovered bit-for-bit identically).
    PcmFloat32Le,
}

impl InputPcmFormat {
    /// Bytes per individual sample (one channel).
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Pcm16Le => 2,
            Self::Pcm24Le | Self::Pcm24Be => 3,
            Self::Pcm32Le | Self::Pcm32Be | Self::PcmFloat32Le => 4,
        }
    }

    /// Significant bits carried by this PCM representation when `source_bits` is unknown (0).
    pub const fn default_bits(self) -> u8 {
        match self {
            Self::Pcm16Le => 16,
            Self::Pcm24Le | Self::Pcm24Be | Self::PcmFloat32Le => 24,
            Self::Pcm32Le | Self::Pcm32Be => 32,
        }
    }
}

/// How well an alternate setting's OUT endpoint carries `rate` frames per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PacketFit {
    /// `wMaxPacketSize` cannot even hold the nominal frames per packet: the stream would run slow.
    TooSmall,
    /// Holds the nominal rate but not an asynchronous DAC asking for ~2% more.
    Tight,
    /// Holds the nominal rate plus the feedback headroom.
    Headroom,
}

/// Checks `alt`'s packet size against `rate` at `speed` (`frame_bytes` = wire bytes per frame).
pub fn packet_fit(alt: &StreamAltSetting, rate: u32, speed: UsbSpeed) -> PacketFit {
    let pps = u64::from(packets_per_sec(speed, alt.out_endpoint.interval).max(1));
    let frame_bytes = alt.frame_bytes().max(1) as u64;
    let mps = u64::from(alt.out_endpoint.max_packet_size);
    let nominal = u64::from(rate).div_ceil(pps);
    // The pacer emits floor(rate/pps) or +1 frames; a fast async DAC can ask for ~2% more.
    let fast = (u64::from(rate) * 102).div_ceil(100 * pps);
    if mps < nominal * frame_bytes {
        PacketFit::TooSmall
    } else if mps < fast * frame_bytes {
        PacketFit::Tight
    } else {
        PacketFit::Headroom
    }
}

fn alt_supports_uac1_rate(alt: &StreamAltSetting, uac_version: UacVersion, rate: u32) -> bool {
    uac_version != UacVersion::Uac1 || alt.uac1_rates.as_ref().is_some_and(|r| r.supports(rate))
}

/// Picks the best bit-perfect PCM alternate setting for a track's exact sample rate, channel
/// count, and bit depth.
///
/// Rules:
/// - Only PCM alternate settings; native-DSD (`RAW_DATA`) alts are never used for PCM.
/// - For UAC1, the altsetting MUST natively support `sample_rate` (zero resampling!).
/// - An endpoint too small for the nominal packet size is never used (it would play slow).
/// - Prefer exact channel match (`channels == wanted_channels`, or stereo fallback for mono input
///   when the DAC only offers stereo — duplicating L -> L+R is lossless).
/// - Prefer `bit_resolution >= wanted_bits` (so hi-res audio is NEVER truncated when a wider
///   altsetting exists), then endpoints with async-feedback packet headroom, and among those the
///   tightest bit depth / subslot size first (e.g., 16-bit track -> 16-bit if offered, else
///   24-bit zero-padded, else 32-bit zero-padded; 24-bit track -> 24-bit, else 32-bit).
/// - Prefer asynchronous endpoints with explicit feedback over adaptive/synchronous.
pub fn select_alt_setting(
    alts: &[StreamAltSetting],
    uac_version: UacVersion,
    speed: UsbSpeed,
    sample_rate: u32,
    input_channels: u8,
    wanted_bits: u8,
) -> Option<&StreamAltSetting> {
    let target_bits = if wanted_bits > 0 { wanted_bits } else { 16 };
    alts.iter()
        .filter(|alt| {
            // Channel compatibility: exact match, or mono duplicated to stereo.
            let ch_ok = alt.channels == input_channels || (input_channels == 1 && alt.channels == 2);
            alt.is_pcm()
                && ch_ok
                && alt_supports_uac1_rate(alt, uac_version, sample_rate)
                && packet_fit(alt, sample_rate, speed) != PacketFit::TooSmall
        })
        .min_by_key(|alt| {
            let ch_mismatch = u8::from(alt.channels != input_channels);
            // Strongly prefer not truncating bits (0 = preserves all source bits, 1 = truncates).
            let truncates = u8::from(alt.bit_resolution < target_bits);
            let tight = u8::from(packet_fit(alt, sample_rate, speed) != PacketFit::Headroom);
            // Among non-truncating alts, prefer closest bit_resolution >= target_bits;
            // among truncating alts (if DAC only has 16-bit for a 24-bit file), prefer highest resolution.
            let bit_distance = if alt.bit_resolution >= target_bits {
                alt.bit_resolution - target_bits
            } else {
                u8::MAX - alt.bit_resolution
            };
            let subslot_overhead = alt.subslot_bytes.saturating_mul(8).saturating_sub(alt.bit_resolution);
            let no_feedback = u8::from(alt.feedback_endpoint.is_none());
            (ch_mismatch, truncates, tight, bit_distance, subslot_overhead, no_feedback, alt.alt_setting)
        })
}

/// How a DSD stream travels to the DAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DsdTransport {
    /// Native DSD on a `RAW_DATA` alt: `subslot_bytes` DSD bytes per channel per wire frame,
    /// earliest byte first (`DSD_U32_BE` for a 4-byte subslot, as Linux `snd-usb-audio` sends).
    Native,
    /// DSD over PCM v1.1: 16 DSD bits per 24-bit PCM sample under an alternating `0x05`/`0xFA`
    /// marker byte, at `dsd_rate / 16`. Only DACs that detect DoP play it as DSD.
    Dop,
}

/// Wire frame rate of `dsd_rate` (1-bit samples per channel per second) on `alt` via `transport`.
pub fn dsd_wire_rate(dsd_rate: u32, transport: DsdTransport, alt: &StreamAltSetting) -> Option<u32> {
    let bits_per_frame = match transport {
        DsdTransport::Native => 8 * u32::from(alt.subslot_bytes),
        DsdTransport::Dop => 16,
    };
    (bits_per_frame > 0 && dsd_rate.is_multiple_of(bits_per_frame)).then(|| dsd_rate / bits_per_frame)
}

/// Picks the alternate setting that carries `dsd_rate` / `channels` via `transport`, or `None`.
/// `rate_ok(alt, wire_rate)` answers whether the DAC clock runs `wire_rate` for that alt.
pub fn select_dsd_alt_setting(
    alts: &[StreamAltSetting],
    transport: DsdTransport,
    speed: UsbSpeed,
    dsd_rate: u32,
    channels: u8,
    rate_ok: impl Fn(&StreamAltSetting, u32) -> bool,
) -> Option<(&StreamAltSetting, u32)> {
    alts.iter()
        .filter(|alt| alt.channels == channels)
        .filter(|alt| match transport {
            DsdTransport::Native => alt.is_raw_dsd(),
            DsdTransport::Dop => alt.is_pcm() && alt.bit_resolution >= 24 && alt.subslot_bytes >= 3,
        })
        .filter_map(|alt| dsd_wire_rate(dsd_rate, transport, alt).map(|r| (alt, r)))
        .filter(|&(alt, rate)| rate_ok(alt, rate) && packet_fit(alt, rate, speed) != PacketFit::TooSmall)
        .min_by_key(|&(alt, rate)| {
            let tight = u8::from(packet_fit(alt, rate, speed) != PacketFit::Headroom);
            // Native: the widest word (fewest wire frames). DoP: the tightest container.
            let size_pref = match transport {
                DsdTransport::Native => 4u8.saturating_sub(alt.subslot_bytes),
                DsdTransport::Dop => alt.subslot_bytes,
            };
            (tight, size_pref, u8::from(alt.feedback_endpoint.is_none()), alt.alt_setting)
        })
}

/// Packs interleaved `DSD_U8` byte frames (one byte per channel, MSB = earliest bit) into native
/// DSD wire frames of `subslot_bytes` bytes per channel, earliest byte first. Appends to `out`
/// and returns the number of input **byte frames** consumed (always whole wire frames).
pub fn pack_dsd_native(input: &[u8], channels: u8, subslot_bytes: u8, out: &mut Vec<u8>) -> usize {
    let ch = usize::from(channels);
    let k = usize::from(subslot_bytes);
    if ch == 0 || k == 0 {
        return 0;
    }
    let wire_frames = input.len() / (ch * k);
    out.reserve(wire_frames * ch * k);
    for w in 0..wire_frames {
        let base = w * k * ch;
        for c in 0..ch {
            for i in 0..k {
                out.push(input[base + i * ch + c]);
            }
        }
    }
    wire_frames * k
}

/// Packs interleaved `DSD_U8` byte frames into DoP samples (`subslot_bytes` 3 or 4, little-endian
/// on the wire: `[pad,] later byte, earlier byte, marker`). The marker byte is left `0`: the iso
/// thread stamps the alternating markers as it sends, so they stay continuous across inserted
/// silence. Returns the number of input byte frames consumed (two per wire frame).
pub fn pack_dop(input: &[u8], channels: u8, subslot_bytes: u8, out: &mut Vec<u8>) -> usize {
    let ch = usize::from(channels);
    if ch == 0 || !matches!(subslot_bytes, 3 | 4) {
        return 0;
    }
    let wire_frames = input.len() / (2 * ch);
    out.reserve(wire_frames * ch * usize::from(subslot_bytes));
    for w in 0..wire_frames {
        let base = 2 * w * ch;
        for c in 0..ch {
            let earlier = input[base + c];
            let later = input[base + ch + c];
            if subslot_bytes == 4 {
                out.push(0);
            }
            out.extend_from_slice(&[later, earlier, 0]);
        }
    }
    wire_frames * 2
}

/// Packs input PCM bytes into USB Audio Type I wire bytes (little-endian, MSB-aligned in
/// `out_subslot_bytes` of 2, 3, or 4 bytes per sample).
///
/// Supports `in_channels == out_channels`, and mono (`1`) duplicated cleanly into stereo (`2`).
/// Appends packed bytes to `out` and returns the number of audio frames packed.
pub fn pack_pcm_to_wire(
    input: &[u8],
    in_format: InputPcmFormat,
    in_channels: u8,
    out_channels: u8,
    out_subslot_bytes: u8,
    out: &mut Vec<u8>,
) -> usize {
    let in_ch = in_channels as usize;
    let out_ch = out_channels as usize;
    let in_bps = in_format.bytes_per_sample();
    let in_frame_bytes = in_ch * in_bps;
    if in_frame_bytes == 0 || out_ch == 0 || !matches!(out_subslot_bytes, 2..=4) {
        return 0;
    }
    let frames = input.len() / in_frame_bytes;
    if frames == 0 {
        return 0;
    }
    let out_sub = out_subslot_bytes as usize;
    out.reserve(frames * out_ch * out_sub);

    // Fast exact-copy paths when wire format matches input format directly!
    if in_ch == out_ch {
        match (in_format, out_subslot_bytes) {
            (InputPcmFormat::Pcm16Le, 2)
            | (InputPcmFormat::Pcm24Le, 3)
            | (InputPcmFormat::Pcm32Le, 4) => {
                out.extend_from_slice(&input[..frames * in_frame_bytes]);
                return frames;
            }
            _ => {}
        }
    }

    let mono_to_stereo = in_ch == 1 && out_ch == 2;
    let channels_to_read = if mono_to_stereo { 1 } else { in_ch.min(out_ch) };

    for f in 0..frames {
        let frame_base = f * in_frame_bytes;
        for c in 0..channels_to_read {
            let s = read_sample_as_i32_msb(&input[frame_base + c * in_bps..], in_format);
            write_msb_sample(s, out_subslot_bytes, out);
            if mono_to_stereo {
                write_msb_sample(s, out_subslot_bytes, out);
            }
        }
        // If output has extra channels beyond input (not mono->stereo), zero-pad them.
        if !mono_to_stereo && out_ch > channels_to_read {
            for _ in channels_to_read..out_ch {
                write_msb_sample(0, out_subslot_bytes, out);
            }
        }
    }
    frames
}

/// Reads one sample from `src` and returns it as a signed 32-bit MSB-aligned integer (`i32`).
#[inline]
fn read_sample_as_i32_msb(src: &[u8], fmt: InputPcmFormat) -> i32 {
    match fmt {
        InputPcmFormat::Pcm16Le => {
            let s = i16::from_le_bytes([src[0], src[1]]);
            i32::from(s) << 16
        }
        InputPcmFormat::Pcm24Le => {
            // 3-byte signed LE -> bits 31..8, bits 7..0 = 0
            i32::from_le_bytes([0, src[0], src[1], src[2]])
        }
        InputPcmFormat::Pcm24Be => {
            // 3-byte signed BE -> bits 31..8, bits 7..0 = 0
            i32::from_le_bytes([0, src[2], src[1], src[0]])
        }
        InputPcmFormat::Pcm32Le => i32::from_le_bytes([src[0], src[1], src[2], src[3]]),
        InputPcmFormat::Pcm32Be => i32::from_be_bytes([src[0], src[1], src[2], src[3]]),
        InputPcmFormat::PcmFloat32Le => {
            let f = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
            if !f.is_finite() {
                return 0;
            }
            // Scale by 2^31 in f64: for any i16/2^15 or i24/2^23 value in f32, multiplying by
            // 2^31 is an exact power-of-2 exponent shift yielding `s16 << 16` or `s24 << 8` with
            // ZERO rounding error! Clamp handles +1.0f cleanly without wrapping to i32::MIN.
            let scaled = (f64::from(f) * 2_147_483_648.0).round();
            if scaled >= 2_147_483_647.0 {
                i32::MAX
            } else if scaled <= -2_147_483_648.0 {
                i32::MIN
            } else {
                scaled as i32
            }
        }
    }
}

/// Writes an MSB-aligned signed `i32` into 2, 3, or 4 little-endian wire bytes.
#[inline]
fn write_msb_sample(sample_msb: i32, subslot_bytes: u8, out: &mut Vec<u8>) {
    let le = sample_msb.to_le_bytes();
    match subslot_bytes {
        2 => out.extend_from_slice(&le[2..4]),
        3 => out.extend_from_slice(&le[1..4]),
        4 => out.extend_from_slice(&le[0..4]),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptors::parse_raw_descriptors;
    use crate::descriptors::tests::{
        sample_uac1_dac_descriptors, sample_uac2_dac_descriptors, sample_uac2_dsd_dac_descriptors,
    };

    #[test]
    fn exhaustive_i16_via_float32_is_bit_exact_for_16_24_32_wire() {
        let mut float_bytes = Vec::with_capacity(65536 * 4);
        for s in i16::MIN..=i16::MAX {
            let f = (s as f32) / 32768.0f32;
            float_bytes.extend_from_slice(&f.to_le_bytes());
        }

        let mut wire16 = Vec::new();
        assert_eq!(pack_pcm_to_wire(&float_bytes, InputPcmFormat::PcmFloat32Le, 1, 1, 2, &mut wire16), 65536);
        let mut wire24 = Vec::new();
        assert_eq!(pack_pcm_to_wire(&float_bytes, InputPcmFormat::PcmFloat32Le, 1, 1, 3, &mut wire24), 65536);
        let mut wire32 = Vec::new();
        assert_eq!(pack_pcm_to_wire(&float_bytes, InputPcmFormat::PcmFloat32Le, 1, 1, 4, &mut wire32), 65536);

        for (idx, s) in (i16::MIN..=i16::MAX).enumerate() {
            let got16 = i16::from_le_bytes([wire16[idx * 2], wire16[idx * 2 + 1]]);
            assert_eq!(got16, s, "S16 mismatch at {s}");

            let exp_le = (i32::from(s) << 16).to_le_bytes();
            assert_eq!(&wire24[idx * 3..idx * 3 + 3], &exp_le[1..4], "S24_3LE mismatch at {s}");
            assert_eq!(&wire32[idx * 4..idx * 4 + 4], &exp_le[0..4], "S32_LE mismatch at {s}");
        }
    }

    #[test]
    fn i24_boundaries_and_stride_via_float32_are_bit_exact() {
        let samples = [
            -8_388_608i32,
            -8_388_607,
            -4_194_304,
            -123_456,
            -1,
            0,
            1,
            123_456,
            4_194_304,
            8_388_606,
            8_388_607,
        ];
        let mut float_bytes = Vec::new();
        for s in samples {
            let f = (s as f32) / 8_388_608.0f32;
            float_bytes.extend_from_slice(&f.to_le_bytes());
        }
        let mut wire24 = Vec::new();
        pack_pcm_to_wire(&float_bytes, InputPcmFormat::PcmFloat32Le, 1, 1, 3, &mut wire24);
        let mut wire32 = Vec::new();
        pack_pcm_to_wire(&float_bytes, InputPcmFormat::PcmFloat32Le, 1, 1, 4, &mut wire32);

        for (i, &s) in samples.iter().enumerate() {
            let exp_msb = (s << 8).to_le_bytes();
            assert_eq!(&wire24[i * 3..i * 3 + 3], &exp_msb[1..4], "24-bit wire mismatch for {s}");
            assert_eq!(&wire32[i * 4..i * 4 + 4], &exp_msb[0..4], "32-bit wire mismatch for {s}");
        }
    }

    #[test]
    fn direct_integer_packing_preserves_every_bit_and_duplicates_mono() {
        // 24-bit packed LE input: [0x11, 0x22, 0x33] (0x332211)
        let in24 = [0x11u8, 0x22, 0x33];
        let mut out32_stereo = Vec::new();
        assert_eq!(pack_pcm_to_wire(&in24, InputPcmFormat::Pcm24Le, 1, 2, 4, &mut out32_stereo), 1);
        assert_eq!(out32_stereo, vec![0x00, 0x11, 0x22, 0x33, 0x00, 0x11, 0x22, 0x33]);

        // 32-bit LE passthrough
        let in32 = [0x78u8, 0x56, 0x34, 0x12, 0xF0, 0xDE, 0xBC, 0x9A];
        let mut out32 = Vec::new();
        assert_eq!(pack_pcm_to_wire(&in32, InputPcmFormat::Pcm32Le, 2, 2, 4, &mut out32), 1);
        assert_eq!(out32, in32);
    }

    #[test]
    fn alt_setting_selection_matches_bit_depth_and_uac1_rates() {
        let uac2 = parse_raw_descriptors(&sample_uac2_dac_descriptors(), None).unwrap();
        // 16-bit track picks 16-bit alt 3
        let a16 = select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 44_100, 2, 16).unwrap();
        assert_eq!((a16.alt_setting, a16.bit_resolution, a16.subslot_bytes), (3, 16, 2));
        // 24-bit track picks 24-bit alt 1
        let a24 = select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 192_000, 2, 24).unwrap();
        assert_eq!((a24.alt_setting, a24.bit_resolution, a24.subslot_bytes), (1, 24, 3));
        // 32-bit track picks 32-bit alt 2
        let a32 = select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 384_000, 2, 32).unwrap();
        assert_eq!((a32.alt_setting, a32.bit_resolution, a32.subslot_bytes), (2, 32, 4));

        let uac1 = parse_raw_descriptors(&sample_uac1_dac_descriptors(), None).unwrap();
        assert!(select_alt_setting(&uac1.alt_settings, UacVersion::Uac1, UsbSpeed::Full, 96_000, 2, 24).is_some());
        // 192 kHz is NOT in the UAC1 discrete rate list -> rejected (no resampling!)
        assert!(select_alt_setting(&uac1.alt_settings, UacVersion::Uac1, UsbSpeed::Full, 192_000, 2, 24).is_none());
    }

    #[test]
    fn pcm_selection_ignores_native_dsd_alts_and_undersized_endpoints() {
        let uac2 = parse_raw_descriptors(&sample_uac2_dsd_dac_descriptors(), None).unwrap();
        for bits in [16, 24, 32] {
            let alt = select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 96_000, 2, bits).unwrap();
            assert!(alt.is_pcm(), "{bits}-bit picked a DSD alt");
        }
        // 768 kHz 24-bit stereo needs 96 frames * 6 B = 576 B per microframe: alt 1 (384 B) is too
        // small, so the 32-bit alt 2 (512 B) is too, and nothing fits.
        assert!(select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 768_000, 2, 24).is_none());
        // 384 kHz 24-bit: alt 1 needs 48 * 6 = 288 B (fits with headroom).
        let a = select_alt_setting(&uac2.alt_settings, UacVersion::Uac2, UsbSpeed::High, 384_000, 2, 24).unwrap();
        assert_eq!(a.alt_setting, 1);
    }

    #[test]
    fn packet_fit_grades_headroom() {
        let uac2 = parse_raw_descriptors(&sample_uac2_dac_descriptors(), None).unwrap();
        let alt1 = &uac2.alt_settings[0]; // 24-bit stereo, 384 B per microframe
        assert_eq!(packet_fit(alt1, 384_000, UsbSpeed::High), PacketFit::Headroom); // 48 -> 49 frames
        assert_eq!(packet_fit(alt1, 512_000, UsbSpeed::High), PacketFit::Tight); // 64 * 6 = 384, +2% does not fit
        assert_eq!(packet_fit(alt1, 520_000, UsbSpeed::High), PacketFit::TooSmall);
    }

    #[test]
    fn dsd_alt_selection_native_and_dop() {
        let uac2 = parse_raw_descriptors(&sample_uac2_dsd_dac_descriptors(), None).unwrap();
        let any = |_: &StreamAltSetting, _: u32| true;
        let (n, rate) = select_dsd_alt_setting(&uac2.alt_settings, DsdTransport::Native, UsbSpeed::High, 2_822_400, 2, any).unwrap();
        assert_eq!((n.alt_setting, rate), (4, 88_200));
        let (d, rate) = select_dsd_alt_setting(&uac2.alt_settings, DsdTransport::Dop, UsbSpeed::High, 2_822_400, 2, any).unwrap();
        assert_eq!((d.alt_setting, d.subslot_bytes, rate), (1, 3, 176_400));
        // No native DSD alt on a PCM-only DAC; a rejected clock rate is never chosen.
        let pcm_only = parse_raw_descriptors(&sample_uac2_dac_descriptors(), None).unwrap();
        assert!(select_dsd_alt_setting(&pcm_only.alt_settings, DsdTransport::Native, UsbSpeed::High, 2_822_400, 2, any).is_none());
        assert!(select_dsd_alt_setting(&uac2.alt_settings, DsdTransport::Dop, UsbSpeed::High, 2_822_400, 2, |_, r| r != 176_400).is_none());
        // DoP DSD256 at 705.6 kHz needs 89 frames * 6 B per microframe: too much for alt 1 (384 B).
        assert!(select_dsd_alt_setting(&uac2.alt_settings, DsdTransport::Dop, UsbSpeed::High, 11_289_600, 2, any).is_none());
    }

    #[test]
    fn native_dsd_packs_time_ordered_bytes_per_channel() {
        // 4 byte frames of stereo: L0 R0 L1 R1 L2 R2 L3 R3, plus a stray partial frame.
        let input = [0x10, 0x20, 0x11, 0x21, 0x12, 0x22, 0x13, 0x23, 0x14, 0x24];
        let mut out = Vec::new();
        assert_eq!(pack_dsd_native(&input, 2, 4, &mut out), 4);
        assert_eq!(out, [0x10, 0x11, 0x12, 0x13, 0x20, 0x21, 0x22, 0x23]);
    }

    #[test]
    fn dop_packs_two_dsd_bytes_under_a_marker_slot() {
        let input = [0xA0, 0xB0, 0xA1, 0xB1, 0xA2]; // L0 R0 L1 R1 + a partial frame
        let mut out24 = Vec::new();
        assert_eq!(pack_dop(&input, 2, 3, &mut out24), 2);
        assert_eq!(out24, [0xA1, 0xA0, 0, 0xB1, 0xB0, 0]);
        let mut out32 = Vec::new();
        assert_eq!(pack_dop(&input, 2, 4, &mut out32), 2);
        assert_eq!(out32, [0, 0xA1, 0xA0, 0, 0, 0xB1, 0xB0, 0]);
    }
}
