//! Userspace UAC1/UAC2 bit-perfect USB Audio driver over Linux `usbdevfs`.
//!
//! Designed for Android (via `UsbManager.openDevice(device).fileDescriptor`) and Linux:
//! bypasses Android's AudioFlinger / resampler completely, switches the USB DAC hardware clock
//! to the track's exact sample rate, packs PCM samples bit-for-bit without dithering or scaling,
//! streams over multi-URB isochronous USB transfers with explicit asynchronous feedback tracking,
//! and exposes the DAC's UAC Feature Unit hardware volume control.
//!
//! DSD plays natively (UAC2 `RAW_DATA` alternate settings) or as DoP; the bytes are never
//! altered either way.

pub mod descriptors;
pub mod format;
pub mod ring;
pub mod stream;
pub mod timing;
pub mod uac;
pub mod usbfs;
pub mod wire;

use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use descriptors::{IsoSyncType, ParsedUsbAudio, StreamAltSetting, UacVersion, parse_raw_descriptors};
use format::{
    DsdTransport, InputPcmFormat, pack_dop, pack_dsd_native, pack_pcm_to_wire, select_alt_setting,
    select_dsd_alt_setting,
};
use stream::{IsoStreamParams, IsoStreamThread, StreamShared};
use timing::UsbSpeed;
use uac::{ProbedClockRoute, VolumeControlInfo};
use wire::WireKind;

#[derive(Debug, thiserror::Error)]
pub enum UsbAudioError {
    #[error("invalid USB descriptors: {0}")]
    InvalidDescriptors(String),
    #[error("no USB AudioControl interface found on this device")]
    NoAudioControlInterface,
    #[error("no playable PCM AudioStreaming OUT interface found on this device")]
    NoAudioStreamingInterface,
    #[error("DAC does not support {requested} Hz natively (supported: {supported:?})")]
    UnsupportedSampleRate { requested: u32, supported: Vec<u32> },
    #[error("DAC does not support {channels}-channel PCM playback")]
    UnsupportedChannels { channels: u8 },
    #[error("DAC cannot play {dsd_rate} Hz DSD via {transport:?}")]
    UnsupportedDsd { dsd_rate: u32, transport: DsdTransport },
    #[error("DAC rejected {requested} Hz clock (hardware stayed at {actual} Hz)")]
    SampleRateRejected { requested: u32, actual: u32 },
    #[error("USB control transfer failed: {0}")]
    ControlFailed(String),
    #[error("USB stream is not configured")]
    NotConfigured,
    #[error("USB DAC was disconnected")]
    Disconnected,
}

/// Capabilities probed from the connected USB DAC before playback starts.
#[derive(Debug, Clone)]
pub struct UsbDeviceCapabilities {
    pub vendor_id: u16,
    pub product_id: u16,
    pub uac_version: UacVersion,
    pub speed: UsbSpeed,
    pub ac_interface: u8,
    pub as_interface: u8,
    /// Interfaces that must be claimed exclusively by Android `UsbDeviceConnection`.
    pub required_interfaces: Vec<u8>,
    /// All hardware sample rates supported natively by this DAC (sorted, deduplicated).
    pub supported_rates: Vec<u32>,
    /// All PCM bit depths supported natively by this DAC (e.g. `[16, 24, 32]`).
    pub supported_bit_depths: Vec<u8>,
    /// Maximum PCM channels supported on the chosen playback interface.
    pub max_channels: u8,
    pub has_async_feedback: bool,
    pub hardware_volume: Option<HardwareVolumeState>,
    /// The DAC exposes native DSD (`RAW_DATA`) alternate settings.
    pub native_dsd: bool,
}

/// Snapshot of the DAC's UAC Feature Unit hardware volume control.
#[derive(Debug, Clone, Copy)]
pub struct HardwareVolumeState {
    pub min_db: f32,
    pub max_db: f32,
    /// User's chosen listening level in dB (before ReplayGain offset).
    pub user_db: f32,
    /// Active per-track ReplayGain offset applied on the DAC hardware mixer (dB).
    pub replay_gain_db: f32,
    /// Effective hardware dB written to the DAC (`user_db + replay_gain_db`, clamped).
    pub current_db: f32,
    /// User's normalized slider position `[0.0, 1.0]`.
    pub normalized: f32,
}

impl From<VolumeControlInfo> for HardwareVolumeState {
    fn from(v: VolumeControlInfo) -> Self {
        Self {
            min_db: v.min_db(),
            max_db: v.max_db(),
            user_db: v.user_db(),
            replay_gain_db: v.replay_gain_db,
            current_db: v.current_db(),
            normalized: v.normalized(),
        }
    }
}

/// DSD part of an [`ActiveStreamInfo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DsdStreamInfo {
    /// 1-bit rate per channel (2_822_400 = DSD64).
    pub dsd_rate: u32,
    pub transport: DsdTransport,
}

/// Live parameters of the currently configured bit-perfect USB hardware stream.
#[derive(Debug, Clone)]
pub struct ActiveStreamInfo {
    pub uac_version: UacVersion,
    /// Wire frame rate the DAC clock runs at (for DSD: `dsd_rate / bits per wire frame`).
    pub sample_rate: u32,
    pub bit_resolution: u8,
    pub subslot_bytes: u8,
    pub channels: u8,
    pub sync_type: IsoSyncType,
    pub has_feedback: bool,
    /// Set when the stream carries DSD.
    pub dsd: Option<DsdStreamInfo>,
}

/// What the producer writes into a configured stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamInput {
    /// PCM in the given layout.
    Pcm(InputPcmFormat),
    /// Interleaved `DSD_U8` byte frames (one byte per channel, MSB = earliest bit).
    Dsd { dsd_rate: u32, transport: DsdTransport },
}

impl StreamInput {
    /// Input bytes that make up one wire frame (or one PCM frame) for `channels` and `alt`.
    fn bytes_per_wire_frame(self, channels: u8, alt: &StreamAltSetting) -> usize {
        let ch = usize::from(channels);
        match self {
            Self::Pcm(f) => ch * f.bytes_per_sample(),
            Self::Dsd { transport: DsdTransport::Native, .. } => ch * usize::from(alt.subslot_bytes),
            Self::Dsd { transport: DsdTransport::Dop, .. } => ch * 2,
        }
    }

    fn wire_kind(self, alt: &StreamAltSetting) -> WireKind {
        match self {
            Self::Pcm(_) => WireKind::Pcm,
            Self::Dsd { transport: DsdTransport::Native, .. } => WireKind::NativeDsd,
            Self::Dsd { transport: DsdTransport::Dop, .. } => WireKind::Dop {
                subslot_bytes: alt.subslot_bytes,
                channels: alt.channels,
            },
        }
    }
}

/// Silence sent ahead of real audio so the DAC has locked and unmuted before the first sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmupConfig {
    /// After a PCM (re)configuration: new rate, bit depth, or the first stream of a session.
    pub pcm: Duration,
    /// After a DSD (re)configuration (DACs switching into DSD mode take longer).
    pub dsd: Duration,
}

impl WarmupConfig {
    /// `pcm_ms` for PCM; DSD gets twice that, at least 400 ms unless warm-up is off.
    pub fn from_pcm_ms(pcm_ms: u32) -> Self {
        let pcm = Duration::from_millis(u64::from(pcm_ms.min(3000)));
        let dsd = if pcm.is_zero() { pcm } else { (pcm * 2).max(Duration::from_millis(400)) };
        Self { pcm, dsd }
    }

    fn for_input(self, input: StreamInput) -> Duration {
        match input {
            StreamInput::Pcm(_) => self.pcm,
            StreamInput::Dsd { .. } => self.dsd,
        }
    }
}

impl Default for WarmupConfig {
    fn default() -> Self {
        Self::from_pcm_ms(300)
    }
}

struct ConfiguredStream {
    alt: StreamAltSetting,
    /// Wire frame rate the DAC runs at.
    sample_rate: u32,
    input: StreamInput,
    in_channels: u8,
    frame_bytes: usize,
    wire: WireKind,
    shared: Arc<StreamShared>,
    thread: Option<IsoStreamThread>,
    pack_scratch: Vec<u8>,
    /// Warm-up silence the next fresh iso thread sends first (zero once it has started).
    warmup: Duration,
}

/// EP0 / descriptor half of a USB DAC session: probed capabilities, clock routing and the UAC
/// Feature Unit hardware volume. Every method that issues a (potentially slow, 500–1000 ms)
/// control transfer lives here, so callers can guard it with a lock separate from the PCM path.
pub struct UsbDeviceControl {
    fd: RawFd,
    parsed: ParsedUsbAudio,
    speed: UsbSpeed,
    probed_clocks: Vec<ProbedClockRoute>,
    supported_rates: Vec<u32>,
    volume: Option<VolumeControlInfo>,
}

impl UsbDeviceControl {
    /// Parses descriptors, forbids autosuspend, parks the AS interface in alt 0 and probes the
    /// DAC's clocks and hardware volume on an already-claimed `usbdevfs` file descriptor.
    pub fn open(fd: RawFd, raw_descriptors: &[u8], preferred_config: Option<u8>) -> Result<Self, UsbAudioError> {
        let parsed = parse_raw_descriptors(raw_descriptors, preferred_config)?;
        usbfs::forbid_suspend(fd);

        let speed = usbfs::query_speed(fd).unwrap_or_else(|| infer_speed(&parsed));

        // Park the streaming interface in zero-bandwidth alt 0 cleanly.
        let _ = usbfs::set_interface(fd, parsed.as_interface(), 0);

        let probed_clocks = if parsed.uac_version == UacVersion::Uac2 {
            uac::probe_uac2_clocks(fd, &parsed)
        } else {
            Vec::new()
        };
        let supported_rates = uac::collect_supported_rates(&parsed, &probed_clocks);
        let volume = parsed
            .feature_unit
            .as_ref()
            .and_then(|fu| uac::probe_hardware_volume(fd, parsed.ac_interface, parsed.uac_version, fu));

        Ok(Self {
            fd,
            parsed,
            speed,
            probed_clocks,
            supported_rates,
            volume,
        })
    }

    pub fn capabilities(&self) -> UsbDeviceCapabilities {
        let mut bit_depths: Vec<u8> = self
            .parsed
            .alt_settings
            .iter()
            .filter(|a| a.is_pcm())
            .map(|a| a.bit_resolution)
            .collect();
        bit_depths.sort_unstable();
        bit_depths.dedup();

        UsbDeviceCapabilities {
            vendor_id: self.parsed.vendor_id,
            product_id: self.parsed.product_id,
            uac_version: self.parsed.uac_version,
            speed: self.speed,
            ac_interface: self.parsed.ac_interface,
            as_interface: self.parsed.as_interface(),
            required_interfaces: self.parsed.required_interfaces(),
            supported_rates: self.supported_rates.clone(),
            supported_bit_depths: bit_depths,
            max_channels: self
                .parsed
                .alt_settings
                .iter()
                .map(|a| a.channels)
                .max()
                .unwrap_or(2),
            has_async_feedback: self
                .parsed
                .alt_settings
                .iter()
                .any(|a| a.feedback_endpoint.is_some()),
            hardware_volume: self.volume.map(HardwareVolumeState::from),
            native_dsd: self.parsed.alt_settings.iter().any(StreamAltSetting::is_raw_dsd),
        }
    }

    /// Whether the DAC clock runs `rate` for `alt` (UAC2: any probed clock route; UAC1: the alt's
    /// own rate list).
    fn alt_runs_rate(&self, alt: &StreamAltSetting, rate: u32) -> bool {
        match self.parsed.uac_version {
            UacVersion::Uac2 => self.probed_clocks.iter().any(|c| c.supports(rate)),
            UacVersion::Uac1 => alt.uac1_rates.as_ref().is_some_and(|r| r.supports(rate)),
        }
    }

    /// Whether `dsd_rate` / `channels` can be sent via `transport` (no data is touched).
    pub fn supports_dsd(&self, dsd_rate: u32, channels: u8, transport: DsdTransport) -> bool {
        select_dsd_alt_setting(&self.parsed.alt_settings, transport, self.speed, dsd_rate, channels, |a, r| {
            self.alt_runs_rate(a, r)
        })
        .is_some()
    }

    /// Mutes or unmutes the playback Feature Unit (verified by read-back). False when the DAC has
    /// no mute control or it did not take.
    pub fn set_mute(&self, muted: bool) -> bool {
        match self.parsed.feature_unit.as_ref() {
            Some(fu) if fu.has_mute() => {
                uac::set_feature_mute_verified(self.fd, self.parsed.ac_interface, self.parsed.uac_version, fu, muted)
            }
            _ => false,
        }
    }

    /// Single unverified mute write (for the transition mute, which runs on the audio path).
    fn set_mute_fast(&self, muted: bool) -> bool {
        match self.parsed.feature_unit.as_ref() {
            Some(fu) if fu.has_mute() => {
                uac::set_feature_mute(self.fd, self.parsed.ac_interface, self.parsed.uac_version, fu, muted).is_ok()
            }
            _ => false,
        }
    }

    fn has_mute(&self) -> bool {
        self.parsed.feature_unit.as_ref().is_some_and(descriptors::FeatureUnit::has_mute)
    }

    /// Returns true if this DAC natively supports `sample_rate` with zero resampling.
    pub fn supports_sample_rate(&self, sample_rate: u32) -> bool {
        match self.parsed.uac_version {
            UacVersion::Uac2 => {
                if self.probed_clocks.is_empty() {
                    return false;
                }
                self.probed_clocks.iter().any(|c| c.supports(sample_rate))
            }
            UacVersion::Uac1 => self
                .parsed
                .alt_settings
                .iter()
                .any(|a| a.is_pcm() && a.uac1_rates.as_ref().is_some_and(|r| r.supports(sample_rate))),
        }
    }

    /// Current hardware DAC volume state (if the DAC exposes a UAC Feature Unit).
    pub fn hardware_volume(&self) -> Option<HardwareVolumeState> {
        self.volume.map(HardwareVolumeState::from)
    }

    /// Adjusts the DAC's hardware Feature Unit base volume (`0.0..=1.0`), preserving any active
    /// per-track ReplayGain dB offset and leaving PCM audio samples 100% bit-perfect.
    pub fn set_hardware_volume(&mut self, normalized: f32) -> Result<Option<HardwareVolumeState>, UsbAudioError> {
        let Some(vol) = self.volume.as_mut() else {
            return Ok(None);
        };
        let user_raw = vol.raw_from_normalized(normalized);
        let effective = vol.effective_raw(user_raw, vol.replay_gain_db);
        uac::set_hardware_volume_raw(self.fd, vol, effective)?;
        vol.user_raw = user_raw;
        Ok(Some(HardwareVolumeState::from(*vol)))
    }

    /// Applies a per-track ReplayGain offset (in dB) through the DAC's UAC hardware volume control
    /// while leaving the USB PCM audio stream 100% bit-perfect untouched.
    pub fn set_replay_gain_db(&mut self, gain_db: f32) -> Result<Option<HardwareVolumeState>, UsbAudioError> {
        let Some(vol) = self.volume.as_mut() else {
            return Ok(None);
        };
        let sanitized = if gain_db.is_finite() { gain_db.clamp(-40.0, 24.0) } else { 0.0 };
        let effective = vol.effective_raw(vol.user_raw, sanitized);
        if effective != vol.cur_raw {
            uac::set_hardware_volume_raw(self.fd, vol, effective)?;
        }
        vol.replay_gain_db = sanitized;
        Ok(Some(HardwareVolumeState::from(*vol)))
    }

    /// Asks the Linux kernel to re-attach `snd-usb-audio` to the AC & AS interfaces.
    /// Call this AFTER Kotlin calls `UsbDeviceConnection.releaseInterface(...)` and BEFORE
    /// `UsbDeviceConnection.close()`.
    pub fn reconnect_kernel_drivers(&self) {
        for iface in self.parsed.required_interfaces() {
            usbfs::reconnect_kernel_driver(self.fd, iface);
        }
    }

    /// Parks the AS interface in zero-bandwidth alt 0 and re-allows USB autosuspend. The stream
    /// thread must already be stopped.
    pub fn park(&self) {
        let _ = usbfs::set_interface(self.fd, self.parsed.as_interface(), 0);
        usbfs::allow_suspend(self.fd);
    }
}

/// Lock-free telemetry handle of one configured stream (an `Arc` of the shared atomics plus the
/// immutable stream geometry). Cheap to clone; never performs a syscall.
#[derive(Clone)]
pub struct StreamTelemetry {
    shared: Arc<StreamShared>,
    sample_rate: u32,
    frame_bytes: usize,
}

impl StreamTelemetry {
    pub fn is_drained(&self) -> bool {
        self.shared.drained.load(Ordering::Acquire)
    }

    pub fn has_pending_data(&self) -> bool {
        self.shared.ring.available_read() > 0 || !self.shared.drained.load(Ordering::Acquire)
    }

    /// Exact playback position in microseconds driven by the USB DAC's completed URB frame counter.
    pub fn played_position_us(&self) -> u64 {
        let frames = self.shared.played_frames.load(Ordering::Acquire);
        (frames.saturating_mul(1_000_000)) / u64::from(self.sample_rate.max(1))
    }

    /// Configured ring buffer duration in microseconds (reported to ExoPlayer).
    pub fn buffer_duration_us(&self) -> u64 {
        let frames = (self.shared.ring.capacity() / self.frame_bytes.max(1)) as u64;
        (frames.saturating_mul(1_000_000)) / u64::from(self.sample_rate.max(1))
    }

    pub fn underrun_count(&self) -> u64 {
        self.shared.ring.underruns()
    }

    pub fn is_disconnected(&self) -> bool {
        self.shared.disconnected.load(Ordering::Acquire)
    }

    /// Dropout diagnostics of this stream (counters survive pause/seek, reset on reconfigure).
    pub fn health(&self) -> StreamHealth {
        let h = &self.shared.health;
        let min_headroom = h.min_headroom_us.load(Ordering::Relaxed);
        let nice = h.nice.load(Ordering::Relaxed);
        StreamHealth {
            stream_id: self.shared.id,
            queue_depth_us: h.queue_depth_us.load(Ordering::Relaxed),
            bus_gaps: h.bus_gaps.load(Ordering::Relaxed),
            ring_underruns: h.ring_underruns.load(Ordering::Relaxed),
            min_headroom_us: (min_headroom != u64::MAX).then_some(min_headroom),
            max_wake_interval_us: h.max_wake_interval_us.load(Ordering::Relaxed),
            submit_failures: h.submit_failures.load(Ordering::Relaxed),
            priority_elevated: match h.priority.load(Ordering::Relaxed) {
                stream::PRIORITY_ELEVATED => Some(true),
                stream::PRIORITY_DENIED => Some(false),
                _ => None,
            },
            realtime: nice == i32::MIN,
            nice: if nice == i32::MIN { 0 } else { nice },
            feedback_locked: match h.feedback.load(Ordering::Relaxed) {
                stream::FEEDBACK_LOCKED => Some(true),
                stream::FEEDBACK_ACQUIRING => Some(false),
                _ => None,
            },
            clock_drift_ppm: h.drift_ppm.load(Ordering::Relaxed),
            warming_up: self.shared.warming_up.load(Ordering::Relaxed),
            standby: self.shared.standby.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of [`StreamTelemetry::health`]: why (and how close) the stream came to dropping out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHealth {
    /// Process-unique id of the stream these counters belong to (they restart with a new id).
    pub stream_id: u64,
    /// Bus time held by the full OUT URB queue (µs); 0 before the iso thread first ran.
    pub queue_depth_us: u64,
    /// Times the iso thread woke to find the whole URB queue completed: the USB bus went silent
    /// because the thread was not scheduled in time (CPU throttling / power management).
    pub bus_gaps: u64,
    /// Episodes of the ring running short while the thread was on time: the decoder fell behind.
    pub ring_underruns: u64,
    /// Smallest bus time still queued when the thread woke (µs); `None` until measured.
    pub min_headroom_us: Option<u64>,
    /// Longest interval between two reaping wakeups of the iso thread (µs).
    pub max_wake_interval_us: u64,
    /// URB submissions the host controller rejected (the audio is kept and resent, and the queue
    /// depth that worked is remembered for the device).
    pub submit_failures: u64,
    /// Whether the iso thread got a raised priority; `None` before it first ran.
    pub priority_elevated: Option<bool>,
    /// The iso thread runs `SCHED_FIFO`.
    pub realtime: bool,
    /// Nice value of the iso thread (0 when unknown or real-time).
    pub nice: i32,
    /// Async feedback: `Some(true)` locked onto the DAC clock, `Some(false)` acquiring, `None`
    /// when the endpoint has no feedback.
    pub feedback_locked: Option<bool>,
    /// DAC clock relative to nominal, from feedback (ppm).
    pub clock_drift_ppm: i32,
    /// Warm-up silence is being sent ahead of the audio.
    pub warming_up: bool,
    /// Paused, with the DAC kept fed with silence (instant resume).
    pub standby: bool,
}

/// PCM half of a USB DAC session: the configured stream, its ring buffer and the real-time
/// isochronous thread. `write_pcm` / `mark_end_of_stream` never issue EP0 control transfers.
pub struct UsbStreamControl {
    fd: RawFd,
    speed: UsbSpeed,
    stream: Option<ConfiguredStream>,
    /// Host-controller queue limit learned on this device (see [`IsoStreamParams::depth_limit`]).
    depth_limit: Arc<AtomicUsize>,
    warmup: WarmupConfig,
    /// The Feature Unit is muted for a stream transition: it must be unmuted once the new
    /// stream's warm-up is under way ([`Self::start`]) or the stream goes away
    /// ([`Self::unmute_if_needed`]).
    dac_muted: bool,
}

/// A delayed unmute the caller has to perform (see [`UsbStreamControl::start`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingUnmute {
    /// Wait this long (the warm-up silence is playing meanwhile) ...
    pub after: Duration,
    /// ... then unmute only if this stream is still the configured one.
    pub stream_id: u64,
}

impl UsbStreamControl {
    pub fn new(control: &UsbDeviceControl) -> Self {
        Self {
            fd: control.fd,
            speed: control.speed,
            stream: None,
            depth_limit: Arc::new(AtomicUsize::new(0)),
            warmup: WarmupConfig::default(),
            dac_muted: false,
        }
    }

    /// Unmutes a DAC left muted by a transition (on shutdown, failures, or a delayed unmute whose
    /// stream is still current). `stream_id`: only if this stream is still configured. The flag
    /// stays set when the unmute did not verifiably take, so the next attempt retries it.
    pub fn unmute_if_needed(&mut self, control: &UsbDeviceControl, stream_id: Option<u64>) {
        if self.take_unmute(stream_id) && !control.set_mute(false) {
            self.dac_muted = true;
        }
    }

    /// Claims a pending transition unmute (clearing the flag) when one is due for `stream_id`
    /// (any stream when `None`). The caller then unmutes without holding this half's lock and
    /// calls [`Self::restore_unmute`] if that failed.
    pub fn take_unmute(&mut self, stream_id: Option<u64>) -> bool {
        if !self.dac_muted {
            return false;
        }
        if let Some(id) = stream_id
            && self.stream.as_ref().map(|s| s.shared.id) != Some(id)
        {
            return false;
        }
        self.dac_muted = false;
        true
    }

    /// Puts back an unmute claimed with [`Self::take_unmute`] whose transfer failed.
    pub fn restore_unmute(&mut self) {
        self.dac_muted = true;
    }

    /// Sets the warm-up silence used by the next (re)configurations.
    pub fn set_warmup(&mut self, warmup: WarmupConfig) {
        self.warmup = warmup;
    }

    /// Telemetry handle of the currently configured stream (`None` when unconfigured).
    pub fn telemetry(&self) -> Option<StreamTelemetry> {
        self.stream.as_ref().map(|s| StreamTelemetry {
            shared: Arc::clone(&s.shared),
            sample_rate: s.sample_rate,
            frame_bytes: s.frame_bytes,
        })
    }

    /// Configures the DAC hardware for exact bit-perfect playback at `(sample_rate, channels,
    /// in_format, source_bits)`. Never resamples.
    ///
    /// If the DAC is already running with the exact same hardware parameters (gapless track
    /// transition at the same rate/bit-depth), the stream stays open without glitches.
    pub fn configure(
        &mut self,
        control: &UsbDeviceControl,
        sample_rate: u32,
        in_channels: u8,
        in_format: InputPcmFormat,
        source_bits: u8,
    ) -> Result<ActiveStreamInfo, UsbAudioError> {
        if !control.supports_sample_rate(sample_rate) {
            return Err(UsbAudioError::UnsupportedSampleRate {
                requested: sample_rate,
                supported: control.supported_rates.clone(),
            });
        }
        let wanted_bits = if source_bits > 0 {
            source_bits
        } else {
            in_format.default_bits()
        };
        let alt = select_alt_setting(
            &control.parsed.alt_settings,
            control.parsed.uac_version,
            control.speed,
            sample_rate,
            in_channels,
            wanted_bits,
        )
        .ok_or(UsbAudioError::UnsupportedChannels { channels: in_channels })?
        .clone();
        self.configure_alt(control, alt, sample_rate, in_channels, StreamInput::Pcm(in_format))
    }

    /// Configures native DSD or DoP playback of `dsd_rate` (1-bit rate per channel) with
    /// `channels`. The producer then writes interleaved `DSD_U8` byte frames.
    pub fn configure_dsd(
        &mut self,
        control: &UsbDeviceControl,
        dsd_rate: u32,
        channels: u8,
        transport: DsdTransport,
    ) -> Result<ActiveStreamInfo, UsbAudioError> {
        let (alt, wire_rate) = select_dsd_alt_setting(
            &control.parsed.alt_settings,
            transport,
            control.speed,
            dsd_rate,
            channels,
            |a, r| control.alt_runs_rate(a, r),
        )
        .map(|(a, r)| (a.clone(), r))
        .ok_or(UsbAudioError::UnsupportedDsd { dsd_rate, transport })?;
        self.configure_alt(control, alt, wire_rate, channels, StreamInput::Dsd { dsd_rate, transport })
    }

    fn configure_alt(
        &mut self,
        control: &UsbDeviceControl,
        alt: StreamAltSetting,
        wire_rate: u32,
        in_channels: u8,
        input: StreamInput,
    ) -> Result<ActiveStreamInfo, UsbAudioError> {
        // Fast path: gapless track change with identical USB hardware configuration.
        if let Some(existing) = self.stream.as_mut()
            && !existing.shared.disconnected.load(Ordering::Acquire)
            && existing.sample_rate == wire_rate
            && existing.alt.alt_setting == alt.alt_setting
            && existing.in_channels == in_channels
            && existing.input == input
        {
            // SeqCst and in this order: the iso thread's `publish_drained` relies on it.
            existing.shared.eos.store(false, Ordering::SeqCst);
            existing.shared.drained.store(false, Ordering::SeqCst);
            return Ok(active_info_of(&alt, control.parsed.uac_version, wire_rate, input));
        }

        // Clock and altsetting changes click on many DACs: mute the Feature Unit (when it has a
        // mute control) until the new stream's warm-up silence is under way.
        let warmup = self.warmup.for_input(input);
        if !warmup.is_zero() && control.has_mute() {
            if !self.dac_muted {
                // Even a partly failed write may have muted some channels: always plan the
                // unmute (a verified one), never leave the DAC muted.
                let _ = control.set_mute_fast(true);
                self.dac_muted = true;
            }
        } else {
            self.unmute_if_needed(control, None);
        }

        // Teardown any existing stream before switching sample rate / altsetting.
        self.stop();

        let confirmed_rate = match uac::configure_hardware_stream(
            control.fd,
            &control.parsed,
            &control.probed_clocks,
            &alt,
            wire_rate,
        ) {
            Ok(r) => r,
            Err(e) => {
                self.unmute_if_needed(control, None);
                return Err(e);
            }
        };

        let frame_bytes = alt.frame_bytes();
        // ~350 ms ring buffer (rounded to power of two) — resilient against Android screen-off jitter.
        let target_ring_bytes = (usize::try_from(confirmed_rate).unwrap_or(48_000) * frame_bytes * 350) / 1000;
        let shared = Arc::new(StreamShared::new(target_ring_bytes.max(32_768)));

        self.stream = Some(ConfiguredStream {
            wire: input.wire_kind(&alt),
            alt: alt.clone(),
            sample_rate: confirmed_rate,
            input,
            in_channels,
            frame_bytes,
            shared,
            thread: None,
            pack_scratch: Vec::with_capacity(16_384),
            warmup,
        });

        Ok(active_info_of(&alt, control.parsed.uac_version, confirmed_rate, input))
    }

    fn stream_params(&self, s: &ConfiguredStream, warmup: Duration) -> IsoStreamParams {
        let resume = match s.input {
            StreamInput::Pcm(_) => self.warmup.pcm / 2,
            StreamInput::Dsd { .. } => self.warmup.dsd / 2,
        };
        IsoStreamParams {
            fd: self.fd,
            sample_rate: s.sample_rate,
            frame_bytes: s.frame_bytes,
            speed: self.speed,
            out_ep: s.alt.out_endpoint.clone(),
            fb_ep: s.alt.feedback_endpoint,
            wire: s.wire,
            warmup_us: u64::try_from(warmup.as_micros()).unwrap_or(u64::MAX),
            resume_warmup_us: u64::try_from(resume.as_micros()).unwrap_or(u64::MAX),
            depth_limit: Arc::clone(&self.depth_limit),
        }
    }

    /// Starts (or resumes) the real-time isochronous streaming thread.
    ///
    /// Returns the delayed unmute the caller must perform (via [`Self::unmute_if_needed`]) when
    /// the configuration muted the DAC for the transition. It is left to the caller because it is
    /// an EP0 transfer that must not block the audio thread.
    pub fn start(&mut self) -> Result<Option<PendingUnmute>, UsbAudioError> {
        let Some(s) = self.stream.as_ref() else {
            return Err(UsbAudioError::NotConfigured);
        };
        if s.shared.disconnected.load(Ordering::Acquire) {
            return Err(UsbAudioError::Disconnected);
        }
        if let Some(thread) = s.thread.as_ref() {
            // Paused (draining or in standby) thread: feed the bus again, seamlessly.
            thread.resume();
            return Ok(None);
        }
        let params = self.stream_params(s, s.warmup);
        let s = self.stream.as_mut().expect("checked above");
        s.shared.paused.store(false, Ordering::Release);
        s.thread = Some(IsoStreamThread::start(params, Arc::clone(&s.shared)));
        let unmute = self.dac_muted.then(|| PendingUnmute {
            after: s.warmup / 2,
            stream_id: s.shared.id,
        });
        s.warmup = Duration::ZERO;
        Ok(unmute)
    }

    /// True while the DAC is muted for a stream transition.
    pub fn dac_muted(&self) -> bool {
        self.dac_muted
    }

    /// Pauses without blocking: the thread stops taking audio from the ring, lets the queued URBs
    /// play out (no audio is dropped, the frame clock stays exact), then keeps the DAC fed with
    /// silence (hot standby) so resuming is instant. Buffered ring audio is kept for
    /// [`Self::start`].
    pub fn pause(&mut self) {
        if let Some(s) = self.stream.as_ref()
            && let Some(thread) = s.thread.as_ref()
        {
            thread.pause();
        }
    }

    /// Flushes all buffered audio and resets the frame clock (called on seek / track reload).
    /// Discards the queued URBs at once, even mid-drain, so a seek is not delayed by old audio,
    /// while keeping the bus running so the DAC does not re-mute.
    pub fn flush(&mut self) {
        let Some(s) = self.stream.as_mut() else { return };
        s.shared.eos.store(false, Ordering::Release);
        s.shared.drained.store(false, Ordering::Release);
        if s.thread.as_ref().is_some_and(IsoStreamThread::flush) {
            return;
        }
        // No thread, or it did not answer in time: the old way, stop and restart.
        let was_running = s.thread.is_some() && !s.shared.paused.load(Ordering::Acquire);
        if let Some(thread) = s.thread.take() {
            thread.stop();
        }
        s.shared.ring.clear();
        s.shared.played_frames.store(0, Ordering::Release);
        s.shared.submitted_real_frames.store(0, Ordering::Release);
        s.shared.eos.store(false, Ordering::Release);
        s.shared.drained.store(false, Ordering::Release);
        if was_running && !s.shared.disconnected.load(Ordering::Acquire) {
            let params = self.stream_params(self.stream.as_ref().expect("present"), Duration::ZERO);
            let s = self.stream.as_mut().expect("present");
            s.thread = Some(IsoStreamThread::start(params, Arc::clone(&s.shared)));
        }
    }

    /// Writes PCM bytes (matching the configured `InputPcmFormat`) or, for a DSD stream,
    /// interleaved `DSD_U8` byte frames into the ring buffer.
    ///
    /// Returns the number of **input** bytes consumed (always a whole number of wire frames;
    /// returns `0` when the ring buffer is full so ExoPlayer retries on its next render pass).
    pub fn write_pcm(&mut self, pcm: &[u8]) -> Result<usize, UsbAudioError> {
        let s = self.stream.as_mut().ok_or(UsbAudioError::NotConfigured)?;
        if s.shared.disconnected.load(Ordering::Acquire) {
            return Err(UsbAudioError::Disconnected);
        }
        let in_unit = s.input.bytes_per_wire_frame(s.in_channels, &s.alt);
        if in_unit == 0 || pcm.len() < in_unit {
            return Ok(0);
        }
        let free_wire_bytes = s.shared.ring.available_write();
        let max_frames = free_wire_bytes / s.frame_bytes.max(1);
        if max_frames == 0 {
            return Ok(0);
        }
        // Only whole wire frames are ever consumed; a trailing partial one stays with the caller.
        let take_frames = (pcm.len() / in_unit).min(max_frames);
        let take_in_bytes = take_frames * in_unit;

        let channels_match = s.in_channels == s.alt.channels;
        let passthrough = channels_match
            && matches!(
                (s.input, s.alt.subslot_bytes),
                (StreamInput::Pcm(InputPcmFormat::Pcm16Le), 2)
                    | (StreamInput::Pcm(InputPcmFormat::Pcm24Le), 3)
                    | (StreamInput::Pcm(InputPcmFormat::Pcm32Le), 4)
                    | (StreamInput::Dsd { transport: DsdTransport::Native, .. }, 1)
            );
        if passthrough {
            // Zero-copy: the wire layout equals the input layout, so write straight into the ring
            // (the single producer already checked that `take_frames` fit).
            let written = s.shared.ring.write(&pcm[..take_in_bytes]);
            return Ok((written / in_unit) * in_unit);
        }

        s.pack_scratch.clear();
        let input = &pcm[..take_in_bytes];
        let packed = match s.input {
            StreamInput::Pcm(fmt) => pack_pcm_to_wire(
                input,
                fmt,
                s.in_channels,
                s.alt.channels,
                s.alt.subslot_bytes,
                &mut s.pack_scratch,
            ),
            StreamInput::Dsd { .. } if !channels_match => 0,
            StreamInput::Dsd { transport: DsdTransport::Native, .. } => {
                pack_dsd_native(input, s.in_channels, s.alt.subslot_bytes, &mut s.pack_scratch)
            }
            StreamInput::Dsd { transport: DsdTransport::Dop, .. } => {
                pack_dop(input, s.in_channels, s.alt.subslot_bytes, &mut s.pack_scratch)
            }
        };
        if packed == 0 {
            return Ok(0);
        }
        let written_wire = s.shared.ring.write(&s.pack_scratch);
        let written_frames = written_wire / s.frame_bytes;
        Ok(written_frames * in_unit)
    }

    /// Signals end-of-stream so the streaming thread drains all queued audio cleanly.
    pub fn mark_end_of_stream(&mut self) {
        if let Some(s) = self.stream.as_mut() {
            s.shared.eos.store(true, Ordering::SeqCst);
            // Ring first, then parked: the thread only takes ring data while not paused, so an
            // empty ring followed by a parked thread proves nothing real is still queued on the bus.
            let ring_empty = s.shared.ring.available_read() == 0;
            let thread_idle = s.thread.is_none() || s.shared.is_parked();
            if ring_empty && thread_idle {
                s.shared.drained.store(true, Ordering::Release);
            }
        }
    }

    /// Stops the streaming thread (joining it) and drops the configured stream.
    pub fn stop(&mut self) {
        if let Some(mut s) = self.stream.take()
            && let Some(thread) = s.thread.take()
        {
            thread.stop();
        }
    }
}

/// Live session owning one opened USB DAC file descriptor (the caller keeps `UsbDeviceConnection`
/// alive for the entire lifetime of this struct and closes it only after `close()` / `Drop`).
///
/// Single-owner convenience composite of [`UsbDeviceControl`] + [`UsbStreamControl`]; callers that
/// need the PCM path to stay unblocked by EP0 transfers hold the two halves behind separate locks.
pub struct UsbAudioSession {
    control: UsbDeviceControl,
    stream: UsbStreamControl,
    closed: bool,
}

impl UsbAudioSession {
    /// Parses the DAC's descriptors without touching `fd` (used by Android to learn which
    /// interfaces to `claimInterface(iface, true)` before calling [`Self::open`]).
    pub fn inspect_interfaces(raw_descriptors: &[u8], preferred_config: Option<u8>) -> Result<Vec<u8>, UsbAudioError> {
        let parsed = parse_raw_descriptors(raw_descriptors, preferred_config)?;
        Ok(parsed.required_interfaces())
    }

    /// Opens a bit-perfect USB audio session on an already-claimed `usbdevfs` file descriptor.
    pub fn open(
        fd: RawFd,
        raw_descriptors: &[u8],
        preferred_config: Option<u8>,
    ) -> Result<Self, UsbAudioError> {
        let control = UsbDeviceControl::open(fd, raw_descriptors, preferred_config)?;
        let stream = UsbStreamControl::new(&control);
        Ok(Self {
            control,
            stream,
            closed: false,
        })
    }

    pub fn capabilities(&self) -> UsbDeviceCapabilities {
        self.control.capabilities()
    }

    /// Returns true if this DAC natively supports `sample_rate` with zero resampling.
    pub fn supports_sample_rate(&self, sample_rate: u32) -> bool {
        self.control.supports_sample_rate(sample_rate)
    }

    /// See [`UsbStreamControl::configure`].
    pub fn configure(
        &mut self,
        sample_rate: u32,
        in_channels: u8,
        in_format: InputPcmFormat,
        source_bits: u8,
    ) -> Result<ActiveStreamInfo, UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        self.stream
            .configure(&self.control, sample_rate, in_channels, in_format, source_bits)
    }

    /// See [`UsbStreamControl::configure_dsd`].
    pub fn configure_dsd(
        &mut self,
        dsd_rate: u32,
        channels: u8,
        transport: DsdTransport,
    ) -> Result<ActiveStreamInfo, UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        self.stream.configure_dsd(&self.control, dsd_rate, channels, transport)
    }

    /// Starts (or resumes) the real-time isochronous streaming thread. A DAC muted for the
    /// transition is unmuted here after the returned wait (this convenience type has no worker).
    pub fn start(&mut self) -> Result<(), UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        if let Some(unmute) = self.stream.start()? {
            std::thread::sleep(unmute.after);
            self.stream.unmute_if_needed(&self.control, Some(unmute.stream_id));
        }
        Ok(())
    }

    /// See [`UsbStreamControl::pause`]: non-blocking, the queued URBs play out first.
    pub fn pause(&mut self) {
        self.stream.pause();
    }

    /// Flushes all buffered audio and resets the frame clock (called on seek / track reload).
    pub fn flush(&mut self) {
        self.stream.flush();
    }

    /// See [`UsbStreamControl::write_pcm`].
    pub fn write_pcm(&mut self, pcm: &[u8]) -> Result<usize, UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        self.stream.write_pcm(pcm)
    }

    /// Signals end-of-stream so the streaming thread drains all queued PCM cleanly.
    pub fn mark_end_of_stream(&mut self) {
        self.stream.mark_end_of_stream();
    }

    pub fn is_drained(&self) -> bool {
        self.stream.telemetry().is_none_or(|t| t.is_drained())
    }

    pub fn has_pending_data(&self) -> bool {
        self.stream.telemetry().is_some_and(|t| t.has_pending_data())
    }

    /// Exact playback position in microseconds driven by the USB DAC's completed URB frame counter.
    pub fn played_position_us(&self) -> u64 {
        self.stream.telemetry().map_or(0, |t| t.played_position_us())
    }

    /// Configured ring buffer duration in microseconds (reported to ExoPlayer).
    pub fn buffer_duration_us(&self) -> u64 {
        self.stream.telemetry().map_or(0, |t| t.buffer_duration_us())
    }

    pub fn underrun_count(&self) -> u64 {
        self.stream.telemetry().map_or(0, |t| t.underrun_count())
    }

    pub fn is_disconnected(&self) -> bool {
        self.closed || self.stream.telemetry().is_some_and(|t| t.is_disconnected())
    }

    /// Current hardware DAC volume state (if the DAC exposes a UAC Feature Unit).
    pub fn hardware_volume(&self) -> Option<HardwareVolumeState> {
        self.control.hardware_volume()
    }

    /// See [`UsbDeviceControl::set_hardware_volume`].
    pub fn set_hardware_volume(&mut self, normalized: f32) -> Result<Option<HardwareVolumeState>, UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        self.control.set_hardware_volume(normalized)
    }

    /// See [`UsbDeviceControl::set_replay_gain_db`].
    pub fn set_replay_gain_db(&mut self, gain_db: f32) -> Result<Option<HardwareVolumeState>, UsbAudioError> {
        if self.closed {
            return Err(UsbAudioError::Disconnected);
        }
        self.control.set_replay_gain_db(gain_db)
    }

    /// Stops streaming, parks AS altsetting 0, re-allows USB autosuspend, and marks the session closed.
    /// Does NOT close `fd` (Android's `UsbDeviceConnection` owns the fd).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.stream.stop();
        self.stream.unmute_if_needed(&self.control, None);
        self.control.park();
        self.closed = true;
    }

    /// Asks the Linux kernel to re-attach `snd-usb-audio` to the AC & AS interfaces.
    pub fn reconnect_kernel_drivers(&self) {
        self.control.reconnect_kernel_drivers();
    }
}

impl Drop for UsbAudioSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn active_info_of(alt: &StreamAltSetting, uac_version: UacVersion, sample_rate: u32, input: StreamInput) -> ActiveStreamInfo {
    ActiveStreamInfo {
        uac_version,
        sample_rate,
        bit_resolution: alt.bit_resolution,
        subslot_bytes: alt.subslot_bytes,
        channels: alt.channels,
        sync_type: alt.out_endpoint.sync_type,
        has_feedback: alt.feedback_endpoint.is_some(),
        dsd: match input {
            StreamInput::Pcm(_) => None,
            StreamInput::Dsd { dsd_rate, transport } => Some(DsdStreamInfo { dsd_rate, transport }),
        },
    }
}

fn infer_speed(parsed: &ParsedUsbAudio) -> UsbSpeed {
    if parsed.bcd_usb >= 0x0300 {
        return UsbSpeed::Super;
    }
    if parsed.uac_version == UacVersion::Uac2
        || parsed.bcd_usb >= 0x0200
            && parsed
                .alt_settings
                .iter()
                .any(|a| a.out_endpoint.max_packet_size > 1023)
    {
        UsbSpeed::High
    } else {
        UsbSpeed::Full
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use descriptors::{IsoEndpoint, IsoSyncType};

    fn stream_with_input(input: StreamInput, in_channels: u8, channels: u8, subslot_bytes: u8) -> UsbStreamControl {
        let alt = StreamAltSetting {
            interface_number: 1,
            alt_setting: 1,
            terminal_link: 1,
            channels,
            subslot_bytes,
            bit_resolution: subslot_bytes * 8,
            out_endpoint: IsoEndpoint {
                address: 0x01,
                sync_type: IsoSyncType::Asynchronous,
                max_packet_size: 1024,
                interval: 1,
                synch_address: 0,
                has_sampling_freq_control: false,
            },
            feedback_endpoint: None,
            uac1_rates: None,
            format: if matches!(input, StreamInput::Dsd { transport: DsdTransport::Native, .. }) {
                descriptors::AltFormat::RawDsd
            } else {
                descriptors::AltFormat::Pcm
            },
        };
        let frame_bytes = usize::from(channels) * usize::from(subslot_bytes);
        UsbStreamControl {
            fd: -1,
            speed: UsbSpeed::High,
            depth_limit: Arc::new(AtomicUsize::new(0)),
            warmup: WarmupConfig::default(),
            dac_muted: false,
            stream: Some(ConfiguredStream {
                wire: input.wire_kind(&alt),
                alt,
                sample_rate: 48_000,
                input,
                in_channels,
                frame_bytes,
                shared: Arc::new(StreamShared::new(4096)),
                thread: None,
                pack_scratch: Vec::new(),
                warmup: Duration::ZERO,
            }),
        }
    }

    fn stream_with(in_format: InputPcmFormat, in_channels: u8, channels: u8, subslot_bytes: u8) -> UsbStreamControl {
        stream_with_input(StreamInput::Pcm(in_format), in_channels, channels, subslot_bytes)
    }

    fn drain(s: &UsbStreamControl) -> Vec<u8> {
        let shared = &s.stream.as_ref().unwrap().shared;
        let mut out = vec![0u8; shared.ring.available_read()];
        shared.ring.read_or_silence(&mut out, false);
        out
    }

    #[test]
    fn passthrough_writes_whole_frames_straight_into_the_ring() {
        let mut s = stream_with(InputPcmFormat::Pcm24Le, 2, 2, 3);
        // 2 whole 6-byte frames plus a 4-byte partial frame: only the whole frames are consumed.
        let pcm: Vec<u8> = (0..16).collect();
        assert_eq!(s.write_pcm(&pcm).unwrap(), 12);
        assert_eq!(drain(&s), pcm[..12]);
        assert!(s.stream.as_ref().unwrap().pack_scratch.is_empty(), "fast path skips the scratch buffer");
    }

    #[test]
    fn passthrough_stops_at_ring_capacity_on_a_frame_boundary() {
        let mut s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 2);
        let pcm = vec![7u8; 10_000];
        let written = s.write_pcm(&pcm).unwrap();
        assert_eq!(written, 4096, "ring capacity, a whole number of 4-byte frames");
        assert_eq!(s.write_pcm(&pcm).unwrap(), 0, "full ring: retry later");
    }

    #[test]
    fn converting_formats_still_pack_and_report_input_bytes() {
        // 16-bit input onto a 24-bit-in-32 (4-byte subslot) wire: packed through the scratch buffer.
        let mut s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 4);
        let pcm = [0x34, 0x12, 0x78, 0x56, 0xFF];
        assert_eq!(s.write_pcm(&pcm).unwrap(), 4);
        assert_eq!(drain(&s), [0, 0, 0x34, 0x12, 0, 0, 0x78, 0x56]);
    }

    #[test]
    fn telemetry_reads_the_stream_atomics() {
        let s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 2);
        let t = s.telemetry().expect("configured");
        assert!(!t.is_drained() && t.has_pending_data() && !t.is_disconnected());
        s.stream.as_ref().unwrap().shared.played_frames.store(48_000, Ordering::Release);
        assert_eq!(t.played_position_us(), 1_000_000);
        assert_eq!(t.buffer_duration_us(), (4096 / 4) * 1_000_000 / 48_000);
        assert!(UsbStreamControl { fd: -1, speed: UsbSpeed::High, stream: None, depth_limit: Arc::new(AtomicUsize::new(0)), warmup: WarmupConfig::default(), dac_muted: false }.telemetry().is_none());
    }

    #[test]
    fn health_starts_unmeasured_and_reads_the_counters() {
        let s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 2);
        let t = s.telemetry().expect("configured");
        assert_eq!(
            t.health(),
            StreamHealth {
                stream_id: s.stream.as_ref().unwrap().shared.id,
                queue_depth_us: 0,
                bus_gaps: 0,
                ring_underruns: 0,
                min_headroom_us: None,
                max_wake_interval_us: 0,
                submit_failures: 0,
                priority_elevated: None,
                realtime: false,
                nice: 0,
                feedback_locked: None,
                clock_drift_ppm: 0,
                warming_up: false,
                standby: false,
            }
        );
        let h = &s.stream.as_ref().unwrap().shared.health;
        h.bus_gaps.store(2, Ordering::Relaxed);
        h.ring_underruns.store(3, Ordering::Relaxed);
        h.min_headroom_us.store(8_000, Ordering::Relaxed);
        h.priority.store(stream::PRIORITY_DENIED, Ordering::Relaxed);
        let health = t.health();
        assert_eq!((health.bus_gaps, health.ring_underruns), (2, 3));
        assert_eq!(health.min_headroom_us, Some(8_000));
        assert_eq!(health.priority_elevated, Some(false));
    }

    #[test]
    fn end_of_stream_without_a_thread_drains_only_an_empty_ring() {
        let mut s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 2);
        // No thread and an empty ring: nothing left to play.
        s.mark_end_of_stream();
        assert!(s.telemetry().unwrap().is_drained());

        let mut s = stream_with(InputPcmFormat::Pcm16Le, 2, 2, 2);
        s.write_pcm(&[1, 0, 2, 0]).unwrap();
        s.mark_end_of_stream();
        assert!(!s.telemetry().unwrap().is_drained(), "queued PCM still has to play");
    }

    #[test]
    fn native_dsd_u32_consumes_whole_words_and_reorders_per_channel() {
        let native = StreamInput::Dsd { dsd_rate: 2_822_400, transport: DsdTransport::Native };
        let mut s = stream_with_input(native, 2, 2, 4);
        // 5 stereo byte frames: one whole 4-byte word per channel, one frame left over.
        let input = [0x10, 0x20, 0x11, 0x21, 0x12, 0x22, 0x13, 0x23, 0x14, 0x24];
        assert_eq!(s.write_pcm(&input).unwrap(), 8);
        assert_eq!(drain(&s), [0x10, 0x11, 0x12, 0x13, 0x20, 0x21, 0x22, 0x23]);
    }

    #[test]
    fn native_dsd_u8_is_a_straight_copy() {
        let native = StreamInput::Dsd { dsd_rate: 2_822_400, transport: DsdTransport::Native };
        let mut s = stream_with_input(native, 2, 2, 1);
        let input = [1, 2, 3, 4, 5];
        assert_eq!(s.write_pcm(&input).unwrap(), 4);
        assert_eq!(drain(&s), [1, 2, 3, 4]);
    }

    #[test]
    fn dop_consumes_byte_pairs() {
        let dop = StreamInput::Dsd { dsd_rate: 2_822_400, transport: DsdTransport::Dop };
        let mut s = stream_with_input(dop, 2, 2, 3);
        let input = [0xA0, 0xB0, 0xA1, 0xB1, 0xA2, 0xB2];
        assert_eq!(s.write_pcm(&input).unwrap(), 4, "the third byte frame waits for its partner");
        assert_eq!(drain(&s), [0xA1, 0xA0, 0, 0xB1, 0xB0, 0]);
    }

    #[test]
    fn warmup_config_scales_dsd() {
        let w = WarmupConfig::from_pcm_ms(150);
        assert_eq!((w.pcm, w.dsd), (Duration::from_millis(150), Duration::from_millis(400)));
        let w = WarmupConfig::from_pcm_ms(500);
        assert_eq!(w.dsd, Duration::from_millis(1000));
        assert_eq!(WarmupConfig::from_pcm_ms(0).dsd, Duration::ZERO);
    }
}
