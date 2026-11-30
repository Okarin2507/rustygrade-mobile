//! UniFFI bridge for the DSD -> PCM decimator (`rustygrade_core::dsd_pcm`).

use std::sync::{Mutex, MutexGuard};

use rustygrade_core::dsd_pcm::{DsdToPcm, pick_pcm_rate};

#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum DsdDecodeError {
    #[error("{0}")]
    Invalid(String),
}

struct DecoderState {
    decoder: DsdToPcm,
    /// Reused i32 output buffer, so `process` only allocates the returned bytes.
    pcm: Vec<i32>,
}

/// Streaming DSD to PCM decoder for outputs that cannot take DSD (the phone speaker, or a USB DAC
/// without DSD support).
#[derive(uniffi::Object)]
pub struct DsdPcmDecoder {
    state: Mutex<DecoderState>,
}

#[uniffi::export]
impl DsdPcmDecoder {
    /// `dsd_rate`: 1-bit rate per channel (2_822_400 = DSD64). `out_rate` must be
    /// `dsd_rate / 2^k` with k in 3..=9 and at least 32 kHz (see [`dsd_pcm_rate`]). `gain_db`
    /// applies to the output. DSD's 0 dB reference is 50 % modulation, so pass +6.0.
    #[uniffi::constructor]
    pub fn new(dsd_rate: u32, channels: u16, out_rate: u32, gain_db: f32) -> Result<Self, DsdDecodeError> {
        let decoder = DsdToPcm::new(dsd_rate, channels, out_rate, gain_db)
            .map_err(|e| DsdDecodeError::Invalid(e.to_string()))?;
        Ok(Self { state: Mutex::new(DecoderState { decoder, pcm: Vec::new() }) })
    }

    /// Takes interleaved DSD_U8 (one byte per channel per 8 DSD samples, MSB first) and returns
    /// interleaved little-endian i32 PCM bytes (the Media3 `C.ENCODING_PCM_32BIT` layout). A
    /// partial trailing byte frame is kept for the next call.
    pub fn process(&self, input: Vec<u8>) -> Vec<u8> {
        let mut guard = self.state();
        let DecoderState { decoder, pcm } = &mut *guard;
        pcm.clear();
        decoder.process(&input, pcm);
        let mut bytes = Vec::with_capacity(pcm.len() * 4);
        for s in pcm.iter() {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        bytes
    }

    /// Clears the filter history and any buffered partial frame (call this on seek).
    pub fn reset(&self) {
        self.state().decoder.reset();
    }

    pub fn out_rate(&self) -> u32 {
        self.state().decoder.out_rate()
    }

    /// Delay of the filter chain, in microseconds.
    pub fn latency_us(&self) -> u64 {
        (self.state().decoder.latency_seconds() * 1e6).round() as u64
    }
}

impl DsdPcmDecoder {
    fn state(&self) -> MutexGuard<'_, DecoderState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The PCM rate to decode `dsd_rate` to: the largest supported `dsd_rate / 2^k` that is
/// <= `max_rate` and in `accepted_rates`. An empty list accepts every rate. Returns 0 when no
/// rate fits.
#[uniffi::export]
pub fn dsd_pcm_rate(dsd_rate: u32, max_rate: u32, accepted_rates: Vec<u32>) -> u32 {
    pick_pcm_rate(dsd_rate, max_rate, |r| accepted_rates.is_empty() || accepted_rates.contains(&r))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DSD64: u32 = 2_822_400;

    #[test]
    fn decodes_to_little_endian_i32_frames() {
        let dec = DsdPcmDecoder::new(DSD64, 2, 88_200, 6.0).unwrap();
        assert_eq!(dec.out_rate(), 88_200);
        let latency = dec.latency_us();
        assert!(latency > 50 && latency < 1_000, "{latency} us");
        // 1001 stereo byte frames + 1 stray byte -> 250 frames of 2 x 4 bytes.
        let out = dec.process(vec![0x69; 2003]);
        assert_eq!(out.len(), 250 * 2 * 4);
        // The stray byte plus 3 more frames completes one more output frame.
        assert_eq!(dec.process(vec![0x69; 7]).len(), 2 * 4);
        // All-ones decodes (after settling) to positive full scale, clipped.
        let out = dec.process(vec![0xFF; 8_000]);
        let last = i32::from_le_bytes(out[out.len() - 4..].try_into().unwrap());
        assert_eq!(last, i32::MAX);
        dec.reset();
        let out = dec.process(vec![0x69; 400]);
        assert!(out.chunks(4).all(|b| i32::from_le_bytes(b.try_into().unwrap()).abs() < 1 << 16));
    }

    #[test]
    fn invalid_arguments_are_errors() {
        assert!(matches!(DsdPcmDecoder::new(DSD64, 2, 96_000, 6.0), Err(DsdDecodeError::Invalid(_))));
        assert!(matches!(DsdPcmDecoder::new(DSD64, 0, 88_200, 6.0), Err(DsdDecodeError::Invalid(_))));
    }

    #[test]
    fn picks_pcm_rate() {
        assert_eq!(dsd_pcm_rate(DSD64, 384_000, vec![]), 352_800);
        assert_eq!(dsd_pcm_rate(DSD64, 384_000, vec![44_100, 88_200, 176_400]), 176_400);
        assert_eq!(dsd_pcm_rate(DSD64 * 2, 96_000, vec![]), 88_200);
        assert_eq!(dsd_pcm_rate(DSD64, 384_000, vec![48_000, 96_000]), 0);
        assert_eq!(dsd_pcm_rate(0, 384_000, vec![]), 0);
    }
}
