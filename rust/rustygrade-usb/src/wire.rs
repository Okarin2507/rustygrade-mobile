//! Wire-level knowledge the real-time iso thread needs: what "silence" looks like for the active
//! stream format, and DoP marker stamping.
//!
//! PCM silence is all zeros. DSD silence is the balanced `0x69` idle pattern: an all-zero DSD
//! stream is a full-scale DC offset that DACs reproduce as a thump. DoP samples additionally need
//! their marker byte to alternate `0x05` / `0xFA` on *every* wire frame without a break, or the DAC
//! drops out of DSD mode (an audible click and a re-lock). The iso thread therefore stamps the
//! markers itself as it fills each URB, over real audio and inserted silence alike.

/// DSD idle pattern (balanced ones and zeros).
pub const DSD_SILENCE: u8 = 0x69;
const DOP_MARKER_A: u8 = 0x05;
const DOP_MARKER_B: u8 = 0xFA;

/// Layout of the bytes the iso thread sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireKind {
    /// Type I PCM: silence is zero.
    Pcm,
    /// Native DSD: silence is [`DSD_SILENCE`] in every byte.
    NativeDsd,
    /// DoP in `subslot_bytes` (3 or 4) per channel sample, `channels` per frame.
    Dop { subslot_bytes: u8, channels: u8 },
}

impl WireKind {
    pub fn is_dsd(self) -> bool {
        !matches!(self, Self::Pcm)
    }
}

/// Fills `buf` (a whole number of wire frames) with format-correct silence. DoP markers are left
/// for [`DopStamper::stamp`].
pub fn fill_silence(kind: WireKind, buf: &mut [u8]) {
    match kind {
        WireKind::Pcm => buf.fill(0),
        WireKind::NativeDsd => buf.fill(DSD_SILENCE),
        WireKind::Dop { subslot_bytes, .. } => {
            let k = usize::from(subslot_bytes);
            for sample in buf.chunks_exact_mut(k) {
                // `[pad,] later, earlier, marker` little-endian.
                let data = k - 3;
                if k == 4 {
                    sample[0] = 0;
                }
                sample[data] = DSD_SILENCE;
                sample[data + 1] = DSD_SILENCE;
            }
        }
    }
}

/// Alternating DoP marker generator; one per stream so the sequence never restarts mid-stream.
#[derive(Debug, Default, Clone)]
pub struct DopStamper {
    odd: bool,
}

impl DopStamper {
    /// Advances the sequence past `frames` frames that were stamped but never sent.
    pub fn skip(&mut self, frames: u64) {
        if frames % 2 == 1 {
            self.odd = !self.odd;
        }
    }

    /// Writes the marker byte of every sample of every frame in `buf`, continuing the sequence.
    pub fn stamp(&mut self, kind: WireKind, buf: &mut [u8]) {
        let WireKind::Dop { subslot_bytes, channels } = kind else {
            return;
        };
        let k = usize::from(subslot_bytes);
        let frame_bytes = k * usize::from(channels);
        if frame_bytes == 0 {
            return;
        }
        for frame in buf.chunks_exact_mut(frame_bytes) {
            let marker = if self.odd { DOP_MARKER_B } else { DOP_MARKER_A };
            self.odd = !self.odd;
            for sample in frame.chunks_exact_mut(k) {
                sample[k - 1] = marker;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_per_format() {
        let mut b = [7u8; 8];
        fill_silence(WireKind::Pcm, &mut b);
        assert_eq!(b, [0; 8]);
        fill_silence(WireKind::NativeDsd, &mut b);
        assert_eq!(b, [DSD_SILENCE; 8]);
        let mut d = [7u8; 8];
        fill_silence(WireKind::Dop { subslot_bytes: 4, channels: 2 }, &mut d);
        assert_eq!(d, [0, 0x69, 0x69, 7, 0, 0x69, 0x69, 7]);
    }

    #[test]
    fn dop_markers_alternate_per_frame_across_calls() {
        let kind = WireKind::Dop { subslot_bytes: 3, channels: 2 };
        let mut st = DopStamper::default();
        let mut a = [0u8; 12]; // two frames
        st.stamp(kind, &mut a);
        assert_eq!((a[2], a[5], a[8], a[11]), (0x05, 0x05, 0xFA, 0xFA));
        let mut b = [0u8; 6]; // the third frame continues the sequence
        st.stamp(kind, &mut b);
        assert_eq!((b[2], b[5]), (0x05, 0x05));
        // Frame 4 was stamped (0xFA) but never sent (a seek): frame 5 continues as if it had been.
        st.skip(1);
        let mut c = [0u8; 6];
        st.stamp(kind, &mut c);
        assert_eq!(c[2], 0x05, "frame 4 was skipped, frame 5 gets 0x05");
        // PCM and native DSD are never touched.
        let mut p = [1u8; 6];
        st.stamp(WireKind::Pcm, &mut p);
        assert_eq!(p, [1; 6]);
    }
}
