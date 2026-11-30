//! Dedicated real-time USB isochronous streaming thread.
//!
//! Keeps a pool of `OUT` isochronous URBs (plus optional asynchronous `IN` feedback URBs) in
//! flight over Linux `usbdevfs`, pulling bit-exact wire-formatted PCM / DSD from
//! [`PcmRingBuffer`] and advancing `played_frames` as each completed URB returns from the USB host
//! controller.
//!
//! The URB queue is the only buffer between this (unprivileged) thread and the DAC: if the thread
//! is not scheduled for longer than the queued bus time, the host controller runs dry and the DAC
//! hears a gap. The queue is therefore sized in bus time ([`TARGET_QUEUE_US`]) rather than URB
//! count, so screen-off CPU throttling has ~100 ms of slack.
//!
//! Many DACs mute their output for a moment whenever the isochronous stream starts, stops or the
//! clock changes, which swallows the first notes of a track. The thread therefore keeps the bus
//! running with format-correct silence whenever it has nothing to play:
//!
//! * **warm-up** — a fresh stream (new rate / format) first sends [`IsoStreamParams::warmup_us`]
//!   of silence, so the DAC has locked and unmuted before the first real sample;
//! * **gate** — real audio only starts once the ring holds a comfortable amount
//!   (prebuffer), and after the ring ran dry it waits for that amount again (rebuffer), so a slow
//!   decoder produces one clean gap instead of a crackle of tiny ones;
//! * **hot standby** — a paused stream keeps a shallow queue of silence (and the feedback loop)
//!   running for [`HOT_STANDBY`], so resuming is instant and does not re-trigger the DAC's mute;
//! * **seek** — [`IsoStreamThread::flush`] discards the queued audio without stopping the thread.

use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::descriptors::{FeedbackEndpoint, IsoEndpoint};
use crate::ring::PcmRingBuffer;
use crate::timing::{IsoPacer, UsbSpeed, packets_per_sec};
use crate::usbfs::{self, IsoUrb};
use crate::wire::{DopStamper, WireKind, fill_silence};

/// Configuration for one active isochronous streaming thread.
#[derive(Debug, Clone)]
pub struct IsoStreamParams {
    pub fd: RawFd,
    /// Wire frame rate (for DSD: the DSD rate divided by the bits one wire frame carries).
    pub sample_rate: u32,
    pub frame_bytes: usize,
    pub speed: UsbSpeed,
    pub out_ep: IsoEndpoint,
    pub fb_ep: Option<FeedbackEndpoint>,
    pub wire: WireKind,
    /// Silence sent before the first real audio of a fresh thread (DAC clock lock and unmute).
    pub warmup_us: u64,
    /// Silence sent when audio resumes after the bus was stopped (hot standby expired).
    pub resume_warmup_us: u64,
    /// Most OUT URBs the host controller accepted on this device so far (`0` = never limited).
    /// Shared by every stream of the device, so a controller limit is learned only once.
    pub depth_limit: Arc<AtomicUsize>,
}

/// `priority` values of [`StreamHealthCounters`].
pub const PRIORITY_UNKNOWN: u8 = 0;
pub const PRIORITY_ELEVATED: u8 = 1;
pub const PRIORITY_DENIED: u8 = 2;

/// `feedback` values of [`StreamHealthCounters`].
pub const FEEDBACK_NONE: u8 = 0;
pub const FEEDBACK_ACQUIRING: u8 = 1;
pub const FEEDBACK_LOCKED: u8 = 2;

/// Lock-free diagnostics that tell the two kinds of audible dropout apart:
///
/// * **bus gap** — the iso thread was not scheduled in time and every queued URB completed before
///   it refilled them, so the USB bus carried no audio for a moment (CPU throttling, OEM power
///   management, priority starvation).
/// * **ring underrun** — the thread was on time but the ring held less audio than the next URB
///   needed (the decoder / ExoPlayer side fell behind).
pub struct StreamHealthCounters {
    /// Bus time held by the full OUT URB queue (µs); 0 until the thread first starts.
    pub queue_depth_us: AtomicU64,
    /// Wakeups that found every queued OUT URB already completed.
    pub bus_gaps: AtomicU64,
    /// Distinct episodes of the ring running short while real audio was playing.
    pub ring_underruns: AtomicU64,
    /// Smallest bus time still queued at a wakeup (µs); `u64::MAX` until measured.
    pub min_headroom_us: AtomicU64,
    /// Longest wall-clock interval between two consecutive reaping wakeups (µs).
    pub max_wake_interval_us: AtomicU64,
    /// URB submissions the kernel rejected without a disconnect (the audio is kept and resent).
    pub submit_failures: AtomicU64,
    /// Whether the iso thread obtained a raised scheduling priority (`PRIORITY_*`).
    pub priority: AtomicU8,
    /// Nice value the iso thread runs at (`i32::MIN` when it runs `SCHED_FIFO`).
    pub nice: AtomicI32,
    /// Asynchronous feedback state (`FEEDBACK_*`).
    pub feedback: AtomicU8,
    /// DAC clock relative to nominal, from feedback (ppm).
    pub drift_ppm: AtomicI32,
}

impl StreamHealthCounters {
    fn new() -> Self {
        Self {
            queue_depth_us: AtomicU64::new(0),
            bus_gaps: AtomicU64::new(0),
            ring_underruns: AtomicU64::new(0),
            min_headroom_us: AtomicU64::new(u64::MAX),
            max_wake_interval_us: AtomicU64::new(0),
            submit_failures: AtomicU64::new(0),
            priority: AtomicU8::new(PRIORITY_UNKNOWN),
            nice: AtomicI32::new(0),
            feedback: AtomicU8::new(FEEDBACK_NONE),
            drift_ppm: AtomicI32::new(0),
        }
    }

    fn record(&self, obs: QueueObservation) {
        if obs.bus_gap {
            self.bus_gaps.fetch_add(1, Ordering::Relaxed);
        }
        self.min_headroom_us.fetch_min(obs.headroom_us, Ordering::Relaxed);
        if let Some(interval) = obs.wake_interval_us {
            self.max_wake_interval_us.fetch_max(interval, Ordering::Relaxed);
        }
    }
}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_THREAD_GEN: AtomicUsize = AtomicUsize::new(0);

/// Shared lock-free telemetry & control flags between the ExoPlayer thread and USB thread.
pub struct StreamShared {
    /// Process-unique id of this stream, so observers can tell a fresh stream (counters back at
    /// zero) from the same stream after a pause or seek.
    pub id: u64,
    pub ring: PcmRingBuffer,
    pub stop: AtomicBool,
    /// Pause request: the thread stops taking audio from the ring, lets the queued URBs play out
    /// (no audio is dropped, `played_frames` stays exact) and then sends silence (hot standby)
    /// until resumed, or idles once the standby expired.
    pub paused: AtomicBool,
    /// True while paused with no real audio left on the bus.
    pub idle: AtomicBool,
    pub eos: AtomicBool,
    pub drained: AtomicBool,
    pub disconnected: AtomicBool,
    /// Seek request for a running thread: discard queued audio, clear the ring, reset the frame
    /// clock. The thread clears it once done.
    pub flush_req: AtomicBool,
    /// True while the thread sends warm-up silence before real audio.
    pub warming_up: AtomicBool,
    /// True while paused and keeping the DAC fed with silence.
    pub standby: AtomicBool,
    pub played_frames: AtomicU64,
    pub submitted_real_frames: AtomicU64,
    pub health: StreamHealthCounters,
}

impl StreamShared {
    pub fn new(ring_bytes: usize) -> Self {
        Self {
            id: NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed),
            ring: PcmRingBuffer::with_capacity(ring_bytes),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            eos: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            disconnected: AtomicBool::new(false),
            flush_req: AtomicBool::new(false),
            warming_up: AtomicBool::new(false),
            standby: AtomicBool::new(false),
            played_frames: AtomicU64::new(0),
            submitted_real_frames: AtomicU64::new(0),
            health: StreamHealthCounters::new(),
        }
    }

    /// True only while paused with no real audio on the bus. A resumed stream is never parked,
    /// even before its thread has woken up to clear `idle`.
    pub fn is_parked(&self) -> bool {
        self.paused.load(Ordering::Acquire) && self.idle.load(Ordering::Acquire)
    }

    /// Marks the stream drained unless a gapless `configure` cleared `eos` meanwhile. `configure`
    /// stores `eos = false` before `drained = false` (both `SeqCst`), so re-checking `eos` after the
    /// store either sees the new track and undoes it, or the reset lands after this store.
    fn publish_drained(&self) {
        if self.drained.load(Ordering::SeqCst) {
            return;
        }
        self.drained.store(true, Ordering::SeqCst);
        if !self.eos.load(Ordering::SeqCst) {
            self.drained.store(false, Ordering::SeqCst);
        }
    }
}

/// Handle to a running isochronous USB streaming thread.
pub struct IsoStreamThread {
    shared: Arc<StreamShared>,
    handle: Option<JoinHandle<()>>,
}

/// Bus time the OUT URB queue should hold (~96 ms: 24 URBs of 4 ms). Pausing plays this much of
/// the already-queued audio out before going silent; flushing (seek) discards it immediately.
pub const TARGET_QUEUE_US: u64 = 96_000;
/// While only silence is sent (warm-up, waiting for audio, paused) the queue is kept this shallow,
/// so real audio starts at most this much bus time after it arrives.
const SILENCE_QUEUE_URBS: usize = 8;
/// How long a paused stream keeps the DAC fed with silence before the bus is stopped.
pub const HOT_STANDBY: Duration = Duration::from_secs(60);
/// Audio the ring must hold before real audio starts, and again after it ran dry.
const PREBUFFER_US: u64 = 40_000;
const MIN_OUT_URBS: usize = 8;
const MAX_OUT_URBS: usize = 48;
const FB_URB_COUNT: usize = 3;
const FB_TAG_OFFSET: usize = 1000;
/// A feedback URB still in flight after this long is considered hung and discarded (it is then
/// reaped and resubmitted like any other).
const FB_HANG: Duration = Duration::from_secs(2);
/// URB tags carry the owning thread's generation above this shift, so a URB a previous thread had
/// to leak (still in flight at teardown) can never be mistaken for one of ours when it completes.
const TAG_GEN_SHIFT: u32 = 16;
const TAG_INDEX_MASK: usize = (1 << TAG_GEN_SHIFT) - 1;
/// After a rejected submission, the first wait before probing one URB deeper (doubles per failure).
const DEPTH_RETRY_START: Duration = Duration::from_secs(2);
const DEPTH_RETRY_MAX: Duration = Duration::from_secs(60);
/// A device-wide queue limit is only learned after this many rejections at the same depth, and
/// never below [`MIN_LEARNED_DEPTH`], so one transient error cannot shrink every later stream.
const LEARN_AFTER_REJECTIONS: u32 = 2;
const MIN_LEARNED_DEPTH: usize = 4;
/// How long a fully stopped, paused thread sleeps between disconnect checks (unparked on resume).
const IDLE_PARK: Duration = Duration::from_millis(1000);
/// How long [`IsoStreamThread::flush`] waits for the thread before restarting it instead.
const FLUSH_WAIT: Duration = Duration::from_millis(300);

/// Number of OUT URBs needed to keep [`TARGET_QUEUE_US`] of bus time queued.
fn out_urb_count(urb_us: u64) -> usize {
    let wanted = TARGET_QUEUE_US.div_ceil(urb_us.max(1));
    usize::try_from(wanted).unwrap_or(MAX_OUT_URBS).clamp(MIN_OUT_URBS, MAX_OUT_URBS)
}

/// Frames of `rate` that last `us` microseconds.
fn frames_for_us(rate: u32, us: u64) -> u64 {
    (u64::from(rate) * us) / 1_000_000
}

impl IsoStreamThread {
    /// Spawns the thread. It honours `shared.paused`: a thread started while paused goes straight
    /// to hot standby.
    pub fn start(params: IsoStreamParams, shared: Arc<StreamShared>) -> Self {
        shared.stop.store(false, Ordering::Release);
        shared.drained.store(false, Ordering::Release);
        shared.flush_req.store(false, Ordering::Release);
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rustygrade-usb-iso".into())
            .spawn(move || run_iso_loop(params, thread_shared))
            .expect("spawn USB iso thread");
        Self {
            shared,
            handle: Some(handle),
        }
    }

    /// Non-blocking pause: queued audio keeps playing until the URB queue drains.
    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::Release);
    }

    /// Resumes feeding the bus (also cancels a pause whose drain is still in progress).
    pub fn resume(&self) {
        self.shared.paused.store(false, Ordering::Release);
        self.unpark();
    }

    /// Asks the running thread to drop all queued audio, clear the ring and reset the frame clock,
    /// keeping the bus alive. Returns false if the thread did not do it in time (or has exited):
    /// the caller then restarts it.
    pub fn flush(&self) -> bool {
        if self.handle.as_ref().is_none_or(JoinHandle::is_finished) {
            return false;
        }
        self.shared.flush_req.store(true, Ordering::SeqCst);
        self.unpark();
        let deadline = Instant::now() + FLUSH_WAIT;
        while self.shared.flush_req.load(Ordering::SeqCst) {
            if Instant::now() >= deadline || self.handle.as_ref().is_none_or(JoinHandle::is_finished) {
                return false;
            }
            thread::sleep(Duration::from_micros(500));
        }
        // An exiting thread clears the request too: only a live thread actually flushed.
        !self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn unpark(&self) {
        if let Some(h) = self.handle.as_ref() {
            h.thread().unpark();
        }
    }

    /// Hard stop: discards every in-flight URB and joins the thread.
    pub fn stop(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for IsoStreamThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Generation for a new iso thread: non-zero and small enough to fit any `usize` tag.
fn next_thread_gen() -> usize {
    (NEXT_THREAD_GEN.fetch_add(1, Ordering::Relaxed) & 0x7FFF) + 1
}

fn make_tag(generation: usize, index: usize) -> usize {
    (generation << TAG_GEN_SHIFT) | index
}

/// Index of a reaped URB's tag if it belongs to `generation`, `None` for a stale (leaked) URB.
fn tag_index(tag: usize, generation: usize) -> Option<usize> {
    (tag >> TAG_GEN_SHIFT == generation).then_some(tag & TAG_INDEX_MASK)
}

/// Raises the calling thread's scheduling priority as far as the platform allows: real-time
/// `SCHED_FIFO` (only granted to privileged processes), else the strongest nice value accepted
/// (Android's `THREAD_PRIORITY_URGENT_AUDIO` -19, `THREAD_PRIORITY_AUDIO` -16, then -10).
/// Returns the nice value obtained (`i32::MIN` for `SCHED_FIFO`), or `None` if all were refused.
fn elevate_audio_thread_priority() -> Option<i32> {
    // SAFETY: plain syscalls on the calling thread (`pid 0` / `who 0` = this thread on Linux).
    unsafe {
        let param = libc::sched_param { sched_priority: 2 };
        if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 {
            return Some(i32::MIN);
        }
        for nice in [-19, -16, -10] {
            if libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0 {
                return Some(nice);
            }
        }
    }
    None
}

/// What one reaping wakeup revealed about the OUT queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueObservation {
    /// Every URB queued at wakeup had already completed: the bus ran (or was about to run) dry.
    pub bus_gap: bool,
    /// Bus time still queued at wakeup (µs).
    pub headroom_us: u64,
    /// Wall-clock time since the previous reaping wakeup (µs), when both were judged.
    pub wake_interval_us: Option<u64>,
}

/// Judges each reaping wakeup of the iso thread.
///
/// `out_in_flight` is only cleared when a URB is reaped, so a stalled thread still sees every URB
/// "in flight" even though the kernel finished them all. The reliable signal is per wakeup: if the
/// batch reaps as many OUT URBs as were in flight when the thread woke, nothing was left queued.
///
/// The first batch after any non-judged stretch (start, pause, EOS, before real audio) is skipped:
/// it only re-arms the watch, since the queue is legitimately short or empty there.
#[derive(Debug)]
pub(crate) struct QueueWatch {
    urb_us: u64,
    armed: bool,
    last_wake_us: Option<u64>,
}

impl QueueWatch {
    pub fn new(urb_us: u64) -> Self {
        Self {
            urb_us,
            armed: false,
            last_wake_us: None,
        }
    }

    /// Forgets the previous wakeup (the queue is being re-primed or deliberately drained).
    pub fn disarm(&mut self) {
        self.armed = false;
        self.last_wake_us = None;
    }

    /// `in_flight_at_wake`: OUT URBs marked in flight right after `poll` returned (before reaping).
    /// `reaped`: OUT URBs reaped in this batch. `judged`: real audio is streaming at full depth.
    pub fn observe(
        &mut self,
        now_us: u64,
        in_flight_at_wake: usize,
        reaped: usize,
        judged: bool,
    ) -> Option<QueueObservation> {
        if !judged || in_flight_at_wake == 0 || reaped == 0 {
            if !judged {
                self.disarm();
            }
            return None;
        }
        let previous = self.last_wake_us.replace(now_us);
        if !self.armed {
            self.armed = true;
            return None;
        }
        let remaining = in_flight_at_wake.saturating_sub(reaped) as u64;
        Some(QueueObservation {
            bus_gap: remaining == 0,
            headroom_us: remaining * self.urb_us,
            wake_interval_us: previous.map(|p| now_us.saturating_sub(p)),
        })
    }
}

/// Whether real audio may (re)start: the ring must hold a full prebuffer (enough to fill the
/// queue for a while), except at end of stream where whatever is left is played out.
fn gate_may_open(ring_bytes: usize, prebuffer_bytes: usize, eos: bool) -> bool {
    ring_bytes >= prebuffer_bytes || (eos && ring_bytes > 0)
}

/// How many OUT URBs should be in flight right now.
fn target_depth(depth_cap: usize, real_audio: bool, standby_expired: bool) -> usize {
    if standby_expired {
        0
    } else if real_audio {
        depth_cap
    } else {
        SILENCE_QUEUE_URBS.min(depth_cap)
    }
}

/// Ring shortfalls only count as underruns while real (non-EOS) audio has started flowing.
fn counts_underruns(shared: &StreamShared) -> bool {
    !shared.eos.load(Ordering::Acquire) && shared.submitted_real_frames.load(Ordering::Relaxed) > 0
}

/// Per-thread state deciding what each URB carries.
struct FillState {
    wire: WireKind,
    frame_bytes: usize,
    prebuffer_bytes: usize,
    /// Real audio flows from the ring (closed: silence until the ring holds a prebuffer).
    gate_open: bool,
    /// Warm-up silence frames still to send before any real audio.
    silence_left: u64,
    stamper: DopStamper,
    /// Wire frames the last [`Self::fill`] put into its URB.
    last_frames: u64,
}

impl FillState {
    /// True when the next URB would carry real audio (or tries to).
    fn wants_real(&mut self, shared: &StreamShared) -> bool {
        if shared.paused.load(Ordering::Acquire) || self.silence_left > 0 {
            return false;
        }
        if !self.gate_open
            && gate_may_open(
                shared.ring.available_read(),
                self.prebuffer_bytes,
                shared.eos.load(Ordering::Acquire),
            )
        {
            self.gate_open = true;
        }
        self.gate_open
    }

    /// Fills one OUT URB (packet lengths from the pacer, then real audio or silence) and returns
    /// the real frames it carries.
    fn fill(&mut self, urb: &mut IsoUrb, pacer: &mut IsoPacer, shared: &StreamShared) -> u64 {
        let fb = self.frame_bytes;
        let mut total_bytes = 0usize;
        let max_len = urb.data().len();
        for pkt in urb.packets_mut() {
            let mut bytes = (pacer.next_packet_frames() as usize) * fb;
            if total_bytes + bytes > max_len {
                bytes = ((max_len - total_bytes) / fb) * fb;
            }
            pkt.length = bytes as u32;
            pkt.actual_length = 0;
            pkt.status = 0;
            total_bytes += bytes;
        }

        let real = self.wants_real(shared);
        let data = &mut urb.data_mut()[..total_bytes];
        let real_bytes = if real {
            let count = counts_underruns(shared);
            let n = shared.ring.read_or_silence(data, count);
            if n < total_bytes {
                fill_silence(self.wire, &mut data[n..]);
                // Ran dry: wait for a full prebuffer again instead of trickling scraps.
                self.gate_open = false;
                if count {
                    shared.health.ring_underruns.fetch_add(1, Ordering::Relaxed);
                }
            }
            n
        } else {
            fill_silence(self.wire, data);
            let frames = (total_bytes / fb) as u64;
            if self.silence_left > 0 && !shared.paused.load(Ordering::Acquire) {
                self.silence_left = self.silence_left.saturating_sub(frames);
            }
            0
        };
        self.stamper.stamp(self.wire, data);
        urb.set_buffer_length(total_bytes);
        self.last_frames = (total_bytes / fb) as u64;

        let real_frames = (real_bytes / fb) as u64;
        if real_frames > 0 {
            shared.submitted_real_frames.fetch_add(real_frames, Ordering::Relaxed);
            // Real audio is (about to be) on the bus: the stream is not parked, whatever the loop
            // top last published.
            shared.idle.store(false, Ordering::Release);
        }
        real_frames
    }

    /// Whether the queue may grow by one more URB of real audio: only when the ring can fill it
    /// completely (or at end of stream). Otherwise growing right after the gate opened would run
    /// the ring dry and insert a gap; the queue then grows as more audio arrives.
    fn may_grow_real(&self, shared: &StreamShared, urb_need_bytes: usize) -> bool {
        shared.eos.load(Ordering::Acquire) || shared.ring.available_read() >= urb_need_bytes
    }
}

/// OUT URB pool of one thread.
struct OutPool {
    urbs: Vec<Option<IsoUrb>>,
    in_flight: Vec<bool>,
    real_frames: Vec<u64>,
    /// Wire frames (real + silence) each URB carries, for DoP marker parity across a seek.
    frames: Vec<u64>,
    /// Submission order of each in-flight URB (higher = queued later).
    seq: Vec<u64>,
    next_seq: u64,
    /// A filled URB whose submission was rejected: its audio is kept and resent first.
    pending: Option<usize>,
}

impl OutPool {
    fn in_flight_count(&self) -> usize {
        self.in_flight.iter().filter(|&&f| f).count()
    }

    fn real_on_bus(&self) -> bool {
        self.in_flight.iter().zip(&self.real_frames).any(|(&f, &r)| f && r > 0)
            || self.pending.is_some_and(|p| self.real_frames[p] > 0)
    }

    fn mark_submitted(&mut self, slot: usize) {
        self.in_flight[slot] = true;
        self.seq[slot] = self.next_seq;
        self.next_seq += 1;
    }

    fn idle_slot(&self) -> Option<usize> {
        (0..self.urbs.len()).find(|&i| !self.in_flight[i] && Some(i) != self.pending && self.urbs[i].is_some())
    }
}

/// Outcome of one submission attempt.
enum Submit {
    Ok,
    Rejected,
    Disconnected,
}

fn submit(fd: RawFd, urb: &mut IsoUrb) -> Submit {
    match usbfs::submit_urb(fd, urb) {
        Ok(()) => Submit::Ok,
        Err(e) if is_disconnect_error(&e) => Submit::Disconnected,
        Err(_) => Submit::Rejected,
    }
}

/// Depth bookkeeping after the host controller rejected or accepted a submission.
struct DepthControl {
    out_count: usize,
    cap: usize,
    retry_at: Option<Instant>,
    backoff: Duration,
    limit: Arc<AtomicUsize>,
    /// Depth of the last rejection and how many times in a row it was rejected there.
    rejected_at: Option<(usize, u32)>,
}

impl DepthControl {
    fn new(out_count: usize, limit: Arc<AtomicUsize>) -> Self {
        let learned = limit.load(Ordering::Relaxed);
        let (cap, retry_at) = if learned > 0 && learned < out_count {
            (learned, Some(Instant::now() + DEPTH_RETRY_START))
        } else {
            (out_count, None)
        };
        Self {
            out_count,
            cap,
            retry_at,
            backoff: DEPTH_RETRY_START,
            limit,
            rejected_at: None,
        }
    }

    /// The controller refused one more URB with `accepted` in flight. With nothing in flight it is
    /// not a depth limit at all (the caller counts it towards a dead device instead).
    fn rejected(&mut self, accepted: usize, shared: &StreamShared) {
        shared.health.submit_failures.fetch_add(1, Ordering::Relaxed);
        if accepted == 0 {
            return;
        }
        self.cap = accepted;
        let streak = match self.rejected_at {
            Some((depth, n)) if depth == accepted => n + 1,
            _ => 1,
        };
        self.rejected_at = Some((accepted, streak));
        if streak >= LEARN_AFTER_REJECTIONS && accepted >= MIN_LEARNED_DEPTH {
            self.limit.store(accepted, Ordering::Relaxed);
        }
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(DEPTH_RETRY_MAX);
    }

    /// A submission succeeded with `in_flight` URBs now queued.
    fn accepted(&self, in_flight: usize) {
        let learned = self.limit.load(Ordering::Relaxed);
        if learned > 0 && in_flight > learned {
            self.limit.store(in_flight, Ordering::Relaxed);
        }
    }

    /// Lets the queue probe one URB deeper once the backoff elapsed.
    fn maybe_probe(&mut self) {
        if self.retry_at.is_some_and(|t| Instant::now() >= t) {
            self.cap = (self.cap + 1).min(self.out_count);
            self.retry_at = (self.cap < self.out_count).then(|| Instant::now() + self.backoff);
        }
    }
}

/// Submits every idle feedback URB. Returns `Err(())` on a disconnect.
fn submit_idle_fb(
    fd: RawFd,
    fb_urbs: &mut [Option<IsoUrb>],
    fb_in_flight: &mut [bool],
    fb_since: &mut [Option<Instant>],
) -> Result<(), ()> {
    for (i, slot) in fb_urbs.iter_mut().enumerate() {
        if fb_in_flight[i] {
            continue;
        }
        let Some(urb) = slot.as_mut() else { continue };
        prepare_fb_urb(urb);
        match submit(fd, urb) {
            Submit::Ok => {
                fb_in_flight[i] = true;
                fb_since[i] = Some(Instant::now());
            }
            Submit::Disconnected => return Err(()),
            Submit::Rejected => {}
        }
    }
    Ok(())
}

fn run_iso_loop(params: IsoStreamParams, shared: Arc<StreamShared>) {
    let (priority, nice) = match elevate_audio_thread_priority() {
        Some(n) => (PRIORITY_ELEVATED, n),
        None => (PRIORITY_DENIED, 0),
    };
    shared.health.priority.store(priority, Ordering::Relaxed);
    shared.health.nice.store(nice, Ordering::Relaxed);

    let fd = params.fd;
    let pps = packets_per_sec(params.speed, params.out_ep.interval);
    // ~4 ms per URB: 32 packets on HS (8000/s) or 4 packets on FS (1000/s).
    let packets_per_urb = ((pps / 250).clamp(2, 32)) as usize;
    let max_pkt = usize::from(params.out_ep.max_packet_size).max(params.frame_bytes);
    let max_urb_bytes = packets_per_urb * max_pkt;
    let urb_us = (packets_per_urb as u64 * 1_000_000) / u64::from(pps.max(1));
    // Ring bytes one URB consumes at the nominal rate, plus ~3% for async feedback running fast.
    let urb_nominal_frames = (u64::from(params.sample_rate) * packets_per_urb as u64).div_ceil(u64::from(pps.max(1)));
    let urb_need_bytes =
        usize::try_from(urb_nominal_frames + urb_nominal_frames / 32 + 1).unwrap_or(usize::MAX) * params.frame_bytes;
    let prebuffer_frames = usize::try_from(frames_for_us(params.sample_rate, PREBUFFER_US)).unwrap_or(usize::MAX);
    let prebuffer_bytes = (prebuffer_frames * params.frame_bytes)
        .max(urb_need_bytes * 2)
        .min(shared.ring.capacity() / 2)
        / params.frame_bytes
        * params.frame_bytes;
    let out_count = out_urb_count(urb_us);

    let mut pacer = IsoPacer::new(
        params.sample_rate,
        params.speed,
        params.out_ep.interval,
        params.out_ep.max_packet_size,
        params.frame_bytes,
    );

    let generation = next_thread_gen();
    // URBs live in `Option`s so teardown can deliberately leak (`mem::forget`) any URB the kernel
    // may still reference instead of freeing DMA memory out from under `usbdevfs`.
    let mut out = OutPool {
        urbs: (0..out_count)
            .map(|i| {
                Some(IsoUrb::new(
                    params.out_ep.address,
                    packets_per_urb,
                    max_urb_bytes,
                    make_tag(generation, i),
                ))
            })
            .collect(),
        in_flight: vec![false; out_count],
        real_frames: vec![0u64; out_count],
        frames: vec![0u64; out_count],
        seq: vec![0u64; out_count],
        next_seq: 0,
        pending: None,
    };

    let mut fb_urbs: Vec<Option<IsoUrb>> = if let Some(fb) = params.fb_ep {
        let fb_pkt_len = usize::from(fb.max_packet_size).clamp(3, 8);
        (0..FB_URB_COUNT)
            .map(|i| Some(IsoUrb::new(fb.address, 1, fb_pkt_len, make_tag(generation, FB_TAG_OFFSET + i))))
            .collect()
    } else {
        Vec::new()
    };
    let mut fb_in_flight = [false; FB_URB_COUNT];
    let mut fb_since: [Option<Instant>; FB_URB_COUNT] = [None; FB_URB_COUNT];
    shared.health.feedback.store(
        if params.fb_ep.is_some() { FEEDBACK_ACQUIRING } else { FEEDBACK_NONE },
        Ordering::Relaxed,
    );

    let mut fill = FillState {
        wire: params.wire,
        frame_bytes: params.frame_bytes,
        prebuffer_bytes,
        gate_open: false,
        silence_left: frames_for_us(params.sample_rate, params.warmup_us),
        stamper: DopStamper::default(),
        last_frames: 0,
    };
    let mut depth = DepthControl::new(out_count, Arc::clone(&params.depth_limit));
    shared.health.queue_depth_us.store(depth.cap as u64 * urb_us, Ordering::Relaxed);

    let mut fatal_disconnect = false;
    let mut watch = QueueWatch::new(urb_us);
    let mut failed_prime_passes = 0u32;
    let mut standby_since: Option<Instant> = None;
    let mut bus_stopped = false;
    let epoch = Instant::now();

    'outer: while !shared.stop.load(Ordering::Acquire) {
        if shared.flush_req.load(Ordering::SeqCst) {
            if !discard_queued_audio(fd, generation, &mut out, &mut fb_in_flight, &mut fill.stamper, &shared) {
                fatal_disconnect = true;
                break;
            }
            fill.gate_open = false;
            watch.disarm();
            shared.flush_req.store(false, Ordering::SeqCst);
        }

        let paused = shared.paused.load(Ordering::Acquire);
        if paused {
            standby_since.get_or_insert_with(Instant::now);
        } else {
            standby_since = None;
            if bus_stopped {
                // The DAC saw the stream stop: give it time to lock again before the audio.
                bus_stopped = false;
                fill.silence_left = fill
                    .silence_left
                    .max(frames_for_us(params.sample_rate, params.resume_warmup_us));
            }
        }
        let standby_expired = standby_since.is_some_and(|t| t.elapsed() >= HOT_STANDBY);
        depth.maybe_probe();

        // Grow the queue to the depth this moment calls for. The pending (rejected) URB goes first
        // so its audio is never overtaken by newer audio.
        loop {
            let real = fill.wants_real(&shared);
            let target = target_depth(depth.cap, real, standby_expired);
            let in_flight = out.in_flight_count();
            if in_flight >= target {
                break;
            }
            if real
                && out.pending.is_none()
                && in_flight >= SILENCE_QUEUE_URBS.min(depth.cap)
                && !fill.may_grow_real(&shared, urb_need_bytes)
            {
                break;
            }
            let (slot, fresh) = match out.pending {
                Some(p) => (p, false),
                None => match out.idle_slot() {
                    Some(i) => (i, true),
                    None => break,
                },
            };
            let Some(urb) = out.urbs[slot].as_mut() else { break };
            if fresh {
                out.real_frames[slot] = fill.fill(urb, &mut pacer, &shared);
                out.frames[slot] = fill.last_frames;
            }
            match submit(fd, urb) {
                Submit::Ok => {
                    out.mark_submitted(slot);
                    out.pending = None;
                    depth.accepted(in_flight + 1);
                    failed_prime_passes = 0;
                }
                Submit::Disconnected => {
                    fatal_disconnect = true;
                    break 'outer;
                }
                Submit::Rejected => {
                    out.pending = Some(slot);
                    // Only a fresh URB's rejection says something about the depth: retries of
                    // the same pending URB while the queue drains must not ratchet it down.
                    if fresh {
                        depth.rejected(in_flight, &shared);
                        shared.health.queue_depth_us.store(depth.cap as u64 * urb_us, Ordering::Relaxed);
                    }
                    if in_flight == 0 {
                        // Nothing at all is accepted: retry once after the poll, then give up
                        // rather than spin on a dead device.
                        failed_prime_passes += 1;
                        if failed_prime_passes >= 3 {
                            fatal_disconnect = true;
                            break 'outer;
                        }
                    }
                    break;
                }
            }
        }

        let bus_running = out.in_flight_count() > 0;
        shared.warming_up.store(fill.silence_left > 0 && !paused, Ordering::Relaxed);
        shared.standby.store(paused && bus_running && !out.real_on_bus(), Ordering::Relaxed);
        shared.idle.store(paused && !out.real_on_bus(), Ordering::Release);
        maybe_publish_drained(&shared, &out);

        // Feedback only matters while audio flows; with an empty queue it restarts with the first
        // OUT URB.
        if bus_running && submit_idle_fb(fd, &mut fb_urbs, &mut fb_in_flight, &mut fb_since).is_err() {
            fatal_disconnect = true;
            break;
        }
        let fb_busy = fb_in_flight.iter().any(|&f| f);
        let may_park = !bus_running && (standby_expired || (paused && out.pending.is_none()));

        if may_park || (!bus_running && !fb_busy) {
            if may_park {
                // Paused with the standby over: every queued frame has played. Sleep until resumed.
                // A feedback URB still out is cancelled (it is reaped once the bus runs again), so
                // one that never completes cannot keep the thread awake.
                for (i, slot) in fb_urbs.iter().enumerate() {
                    if let (true, Some(urb)) = (fb_in_flight[i], slot.as_ref()) {
                        let _ = usbfs::discard_urb(fd, urb);
                        fb_since[i] = None;
                    }
                }
                bus_stopped = true;
                watch.disarm();
                shared.standby.store(false, Ordering::Relaxed);
                match usbfs::poll_urb_ready(fd, 0) {
                    Ok(ev) if (ev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0 => {}
                    _ => {
                        fatal_disconnect = true;
                        break;
                    }
                }
                if shared.paused.load(Ordering::Acquire)
                    && !shared.stop.load(Ordering::Acquire)
                    && !shared.flush_req.load(Ordering::SeqCst)
                {
                    thread::park_timeout(IDLE_PARK);
                }
                continue;
            }
            // Nothing could be queued (a rejected submission to retry). With nothing in flight
            // `poll` only reports a disconnect, so this doubles as a 15 ms wait.
            match usbfs::poll_urb_ready(fd, 15) {
                Ok(ev) if (ev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0 => continue,
                _ => {
                    fatal_disconnect = true;
                    break;
                }
            }
        }

        let revents = match usbfs::poll_urb_ready(fd, 15) {
            Ok(ev) => ev,
            Err(_) => {
                // EINTR is retried inside `poll_urb_ready`. Any other poll failure ends this thread,
                // so report the stream as dead: otherwise `start()` sees a live `thread` and
                // `write_pcm` keeps returning 0 forever.
                fatal_disconnect = true;
                break;
            }
        };
        if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            fatal_disconnect = true;
            break;
        }

        let in_flight_at_wake = out.in_flight_count();
        let wake_us = u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX);
        let real_at_wake = fill.gate_open;
        let mut reaped_out = 0usize;

        loop {
            let tag = match usbfs::reap_urb_ndelay(fd) {
                Ok(Some(t)) => t,
                Ok(None) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if is_disconnect_error(&e) {
                        fatal_disconnect = true;
                    }
                    break;
                }
            };
            // A URB leaked by a previous thread of this fd finally completed: not ours, ignore.
            let Some(tag) = tag_index(tag, generation) else {
                continue;
            };
            let stopping = shared.stop.load(Ordering::Acquire);

            if tag >= FB_TAG_OFFSET {
                let idx = tag - FB_TAG_OFFSET;
                let Some(urb) = fb_urbs.get_mut(idx).and_then(Option::as_mut) else {
                    continue;
                };
                fb_in_flight[idx] = false;
                fb_since[idx] = None;
                let st = urb.status();
                if st == -libc::ENODEV || st == -libc::ESHUTDOWN {
                    fatal_disconnect = true;
                    break;
                }
                if st == 0 {
                    let pkt = urb.packets()[0];
                    if pkt.status == 0 && pkt.actual_length >= 3 {
                        let len = (pkt.actual_length as usize).min(urb.data().len());
                        if pacer.apply_feedback(&urb.data()[..len]) {
                            shared.health.feedback.store(
                                if pacer.feedback_locked() { FEEDBACK_LOCKED } else { FEEDBACK_ACQUIRING },
                                Ordering::Relaxed,
                            );
                            shared.health.drift_ppm.store(pacer.drift_ppm(), Ordering::Relaxed);
                        }
                    }
                }
                // Feedback keeps flowing only while OUT URBs do; an empty queue restarts it.
                if !stopping && out.in_flight_count() > 0 {
                    prepare_fb_urb(urb);
                    match submit(fd, urb) {
                        Submit::Ok => {
                            fb_in_flight[idx] = true;
                            fb_since[idx] = Some(Instant::now());
                        }
                        Submit::Disconnected => {
                            fatal_disconnect = true;
                            break;
                        }
                        Submit::Rejected => {}
                    }
                }
            } else if tag < out_count {
                if !out.in_flight[tag] {
                    continue;
                }
                reaped_out += 1;
                out.in_flight[tag] = false;
                let completed_real = std::mem::take(&mut out.real_frames[tag]);
                if completed_real > 0 {
                    shared.played_frames.fetch_add(completed_real, Ordering::Release);
                }
                let st = out.urbs[tag].as_ref().map_or(0, IsoUrb::status);
                if st == -libc::ENODEV || st == -libc::ESHUTDOWN {
                    fatal_disconnect = true;
                    break;
                }
                if stopping || shared.flush_req.load(Ordering::SeqCst) {
                    continue;
                }

                // Older audio rejected earlier goes out before anything new.
                if let Some(p) = out.pending {
                    if let Some(urb) = out.urbs[p].as_mut() {
                        match submit(fd, urb) {
                            Submit::Ok => {
                                out.mark_submitted(p);
                                out.pending = None;
                            }
                            Submit::Disconnected => {
                                fatal_disconnect = true;
                                break;
                            }
                            Submit::Rejected => {}
                        }
                    }
                    continue;
                }

                let target = target_depth(depth.cap, fill.wants_real(&shared), standby_expired);
                let in_flight = out.in_flight_count();
                if in_flight >= target {
                    // Shrinking (pause / out of audio): leave this URB idle.
                    continue;
                }
                let Some(urb) = out.urbs[tag].as_mut() else { continue };
                out.real_frames[tag] = fill.fill(urb, &mut pacer, &shared);
                out.frames[tag] = fill.last_frames;
                match submit(fd, urb) {
                    Submit::Ok => {
                        out.mark_submitted(tag);
                        depth.accepted(in_flight + 1);
                    }
                    Submit::Disconnected => {
                        fatal_disconnect = true;
                        break;
                    }
                    Submit::Rejected => {
                        out.pending = Some(tag);
                        depth.rejected(in_flight, &shared);
                        shared.health.queue_depth_us.store(depth.cap as u64 * urb_us, Ordering::Relaxed);
                    }
                }
            }
        }

        if fatal_disconnect {
            break;
        }
        shared.idle.store(shared.paused.load(Ordering::Acquire) && !out.real_on_bus(), Ordering::Release);

        // A feedback URB the controller never completes would silently freeze clock tracking.
        for (i, since) in fb_since.iter_mut().enumerate() {
            if fb_in_flight[i]
                && since.is_some_and(|t| t.elapsed() >= FB_HANG)
                && let Some(urb) = fb_urbs[i].as_ref()
            {
                let _ = usbfs::discard_urb(fd, urb);
                *since = None; // reaped (as -ENOENT) and resubmitted by the reap loop
            }
        }

        // Only a full-depth queue of real audio is judged: while it is still growing after a
        // start / seek, or sends silence, a shallow queue running dry says nothing about lateness.
        let judged = real_at_wake
            && !shared.paused.load(Ordering::Acquire)
            && counts_underruns(&shared)
            && in_flight_at_wake >= depth.cap;
        if let Some(obs) = watch.observe(wake_us, in_flight_at_wake, reaped_out, judged) {
            shared.health.record(obs);
        }
    }

    shared.idle.store(false, Ordering::Release);
    shared.warming_up.store(false, Ordering::Relaxed);
    shared.standby.store(false, Ordering::Relaxed);
    if fatal_disconnect {
        shared.disconnected.store(true, Ordering::Release);
    }
    // A flush waiting on us must not wait for the full timeout.
    shared.flush_req.store(false, Ordering::SeqCst);

    // Teardown: discard every still-in-flight URB and reap it before dropping the URB memory!
    for (i, slot) in out.urbs.iter().enumerate() {
        if let (true, Some(urb)) = (out.in_flight[i], slot.as_ref()) {
            let _ = usbfs::discard_urb(fd, urb);
        }
    }
    for (i, slot) in fb_urbs.iter().enumerate() {
        if let (true, Some(urb)) = (fb_in_flight[i], slot.as_ref()) {
            let _ = usbfs::discard_urb(fd, urb);
        }
    }

    let deadline = Instant::now() + Duration::from_millis(250);
    while (out.in_flight.iter().any(|&f| f) || fb_in_flight.iter().any(|&f| f)) && Instant::now() < deadline {
        match usbfs::reap_urb_ndelay(fd) {
            Ok(Some(raw_tag)) => {
                let Some(tag) = tag_index(raw_tag, generation) else {
                    continue;
                };
                if tag >= FB_TAG_OFFSET {
                    let idx = tag - FB_TAG_OFFSET;
                    if idx < fb_in_flight.len() {
                        fb_in_flight[idx] = false;
                    }
                } else if tag < out_count {
                    out.in_flight[tag] = false;
                }
            }
            Ok(None) => {
                let _ = usbfs::poll_urb_ready(fd, 5);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    // Any URB still in flight may be referenced by usbdevfs: leak it rather than freeing memory
    // the kernel could still DMA into.
    for (i, slot) in out.urbs.iter_mut().enumerate() {
        if out.in_flight[i]
            && let Some(urb) = slot.take()
        {
            std::mem::forget(urb);
        }
    }
    for (i, slot) in fb_urbs.iter_mut().enumerate() {
        if fb_in_flight[i]
            && let Some(urb) = slot.take()
        {
            std::mem::forget(urb);
        }
    }
}

/// End of stream is reached once the ring is empty and no real audio is queued on the bus.
fn maybe_publish_drained(shared: &StreamShared, out: &OutPool) {
    if shared.eos.load(Ordering::Acquire) && shared.ring.available_read() == 0 && !out.real_on_bus() {
        shared.publish_drained();
    }
}

/// OUT URBs a seek leaves on the bus (uncounted, so their few ms of old audio do not move the
/// frame clock): the bus never empties, so the DAC does not see the stream stop.
const SEEK_KEEP_URBS: usize = 2;

/// Seek: cancels the queued OUT URBs except the [`SEEK_KEEP_URBS`] oldest (their audio is dropped
/// uncounted), clears the ring and resets the frame clock. The DoP marker sequence skips the
/// cancelled frames, so the frames that follow continue it without a repeat. Feedback URBs keep
/// running. Returns false on a disconnect.
fn discard_queued_audio(
    fd: RawFd,
    generation: usize,
    out: &mut OutPool,
    fb_in_flight: &mut [bool],
    stamper: &mut DopStamper,
    shared: &StreamShared,
) -> bool {
    let mut skipped_frames = out.pending.take().map_or(0, |p| out.frames[p]);
    out.real_frames.iter_mut().for_each(|r| *r = 0);
    let mut queued: Vec<usize> = (0..out.urbs.len()).filter(|&i| out.in_flight[i]).collect();
    queued.sort_unstable_by_key(|&i| out.seq[i]);
    let mut cancelled = vec![false; out.urbs.len()];
    for &i in queued.iter().skip(SEEK_KEEP_URBS) {
        if let Some(urb) = out.urbs[i].as_ref()
            && usbfs::discard_urb(fd, urb).is_ok()
        {
            cancelled[i] = true;
            skipped_frames += out.frames[i];
        }
    }
    stamper.skip(skipped_frames);
    let deadline = Instant::now() + Duration::from_millis(100);
    while (0..out.urbs.len()).any(|i| cancelled[i] && out.in_flight[i]) && Instant::now() < deadline {
        match usbfs::reap_urb_ndelay(fd) {
            Ok(Some(raw)) => {
                let Some(tag) = tag_index(raw, generation) else { continue };
                if tag >= FB_TAG_OFFSET {
                    // Resubmitted by the next prime pass.
                    if let Some(f) = fb_in_flight.get_mut(tag - FB_TAG_OFFSET) {
                        *f = false;
                    }
                } else if let Some(f) = out.in_flight.get_mut(tag) {
                    // A kept URB completing here played old audio: uncounted (real_frames is 0).
                    *f = false;
                }
            }
            Ok(None) => {
                if usbfs::poll_urb_ready(fd, 2).is_err() {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                if is_disconnect_error(&e) {
                    return false;
                }
                break;
            }
        }
    }
    // The producer (ExoPlayer's thread) is blocked in `flush`, so clearing from here is safe.
    shared.ring.clear();
    shared.played_frames.store(0, Ordering::Release);
    shared.submitted_real_frames.store(0, Ordering::Release);
    true
}

fn prepare_fb_urb(urb: &mut IsoUrb) {
    let len = urb.data().len();
    for pkt in urb.packets_mut() {
        pkt.length = len as u32;
        pkt.actual_length = 0;
        pkt.status = 0;
    }
    urb.set_buffer_length(len);
}

fn is_disconnect_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENODEV | libc::ESHUTDOWN | libc::ENOENT | libc::EBADF)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const URB_US: u64 = 4_000;

    #[test]
    fn queue_depth_targets_about_100ms_of_bus_time() {
        // 4 ms URBs (HS 32 packets, FS 4 packets) -> 24 URBs = 96 ms.
        assert_eq!(out_urb_count(4_000), 24);
        // Long URBs (low packet rate) never drop below the old fixed pool of 8.
        assert_eq!(out_urb_count(16_000), 8);
        // Degenerate tiny URBs are capped.
        assert_eq!(out_urb_count(1), MAX_OUT_URBS);
        assert_eq!(out_urb_count(0), MAX_OUT_URBS);
    }

    #[test]
    fn tags_from_another_thread_generation_are_ignored() {
        let generation = next_thread_gen();
        assert_eq!(tag_index(make_tag(generation, 23), generation), Some(23));
        assert_eq!(tag_index(make_tag(generation, FB_TAG_OFFSET + 1), generation), Some(FB_TAG_OFFSET + 1));
        assert_eq!(tag_index(make_tag(generation + 1, 23), generation), None);
        // Legacy-style untagged values never match a non-zero generation.
        assert_eq!(tag_index(5, generation), None);
    }

    #[test]
    fn drained_is_withdrawn_when_a_gapless_configure_cleared_eos() {
        let shared = StreamShared::new(4096);
        shared.eos.store(true, Ordering::SeqCst);
        shared.publish_drained();
        assert!(shared.drained.load(Ordering::SeqCst));

        shared.drained.store(false, Ordering::SeqCst);
        shared.eos.store(false, Ordering::SeqCst); // next track configured meanwhile
        shared.publish_drained();
        assert!(!shared.drained.load(Ordering::SeqCst));
    }

    #[test]
    fn every_stream_gets_a_distinct_id() {
        assert_ne!(StreamShared::new(4096).id, StreamShared::new(4096).id);
    }

    #[test]
    fn only_a_paused_idle_stream_is_parked() {
        let shared = StreamShared::new(4096);
        assert!(!shared.is_parked());
        shared.paused.store(true, Ordering::Release);
        assert!(!shared.is_parked(), "still draining");
        shared.idle.store(true, Ordering::Release);
        assert!(shared.is_parked());
        // Resumed but the thread has not woken yet to clear `idle`: no longer parked.
        shared.paused.store(false, Ordering::Release);
        assert!(!shared.is_parked());
    }

    #[test]
    fn first_judged_batch_only_arms_the_watch() {
        let mut w = QueueWatch::new(URB_US);
        assert_eq!(w.observe(0, 24, 24, true), None);
        let obs = w.observe(4_000, 24, 1, true).unwrap();
        assert!(!obs.bus_gap);
        assert_eq!(obs.headroom_us, 23 * URB_US);
        assert_eq!(obs.wake_interval_us, Some(4_000));
    }

    #[test]
    fn reaping_every_queued_urb_is_a_bus_gap() {
        let mut w = QueueWatch::new(URB_US);
        w.observe(0, 24, 1, true);
        // Thread stalled ~120 ms: all 24 URBs completed before it woke.
        let obs = w.observe(120_000, 24, 24, true).unwrap();
        assert!(obs.bus_gap);
        assert_eq!(obs.headroom_us, 0);
        assert_eq!(obs.wake_interval_us, Some(120_000));
    }

    #[test]
    fn a_late_wakeup_with_urbs_left_is_not_a_gap() {
        let mut w = QueueWatch::new(URB_US);
        w.observe(0, 24, 1, true);
        // 60 ms late, but 9 URBs (36 ms) were still queued: the deeper queue absorbed it.
        let obs = w.observe(60_000, 24, 15, true).unwrap();
        assert!(!obs.bus_gap);
        assert_eq!(obs.headroom_us, 9 * URB_US);
    }

    #[test]
    fn unjudged_batches_disarm_and_skip() {
        let mut w = QueueWatch::new(URB_US);
        w.observe(0, 24, 1, true);
        w.observe(4_000, 24, 1, true).unwrap();
        // Paused / EOS: the queue drains on purpose, nothing is recorded.
        assert_eq!(w.observe(8_000, 3, 3, false), None);
        // The first batch after resuming re-arms instead of reporting the drained queue as a gap.
        assert_eq!(w.observe(500_000, 24, 24, true), None);
        let obs = w.observe(504_000, 24, 1, true).unwrap();
        assert_eq!(obs.wake_interval_us, Some(4_000));
    }

    #[test]
    fn empty_batches_are_ignored() {
        let mut w = QueueWatch::new(URB_US);
        assert_eq!(w.observe(0, 0, 0, true), None);
        assert_eq!(w.observe(15_000, 24, 0, true), None);
        // Still unarmed: the next real batch only arms.
        assert_eq!(w.observe(19_000, 24, 1, true), None);
    }

    #[test]
    fn health_counters_keep_minimum_headroom_and_maximum_interval() {
        let h = StreamHealthCounters::new();
        h.record(QueueObservation {
            bus_gap: false,
            headroom_us: 40_000,
            wake_interval_us: Some(5_000),
        });
        h.record(QueueObservation {
            bus_gap: true,
            headroom_us: 0,
            wake_interval_us: Some(110_000),
        });
        h.record(QueueObservation {
            bus_gap: false,
            headroom_us: 80_000,
            wake_interval_us: None,
        });
        assert_eq!(h.bus_gaps.load(Ordering::Relaxed), 1);
        assert_eq!(h.min_headroom_us.load(Ordering::Relaxed), 0);
        assert_eq!(h.max_wake_interval_us.load(Ordering::Relaxed), 110_000);
    }

    #[test]
    fn gate_waits_for_a_prebuffer_except_at_end_of_stream() {
        assert!(!gate_may_open(0, 7_000, false));
        assert!(!gate_may_open(6_999, 7_000, false));
        assert!(gate_may_open(7_000, 7_000, false));
        assert!(gate_may_open(10, 7_000, true), "the EOS tail always plays");
        assert!(!gate_may_open(0, 7_000, true));
    }

    #[test]
    fn queue_is_shallow_while_silent_and_empty_after_standby() {
        assert_eq!(target_depth(24, true, false), 24);
        assert_eq!(target_depth(24, false, false), SILENCE_QUEUE_URBS);
        assert_eq!(target_depth(5, false, false), 5, "never deeper than the controller allows");
        assert_eq!(target_depth(24, false, true), 0);
    }

    #[test]
    fn rejected_depth_is_learned_and_probed_again_later() {
        let limit = Arc::new(AtomicUsize::new(0));
        let shared = StreamShared::new(4096);
        let mut d = DepthControl::new(24, Arc::clone(&limit));
        assert_eq!(d.cap, 24);
        // Nothing in flight is not a depth limit; a single rejection is not learned yet.
        d.rejected(0, &shared);
        assert_eq!((d.cap, limit.load(Ordering::Relaxed)), (24, 0));
        d.rejected(7, &shared);
        assert_eq!((d.cap, limit.load(Ordering::Relaxed)), (7, 0));
        d.rejected(7, &shared);
        assert_eq!((d.cap, limit.load(Ordering::Relaxed)), (7, 7));
        assert_eq!(shared.health.submit_failures.load(Ordering::Relaxed), 3);
        // A tiny accepted depth is never learned for the device.
        let tiny = Arc::new(AtomicUsize::new(0));
        let mut t = DepthControl::new(24, Arc::clone(&tiny));
        t.rejected(2, &shared);
        t.rejected(2, &shared);
        assert_eq!((t.cap, tiny.load(Ordering::Relaxed)), (2, 0));
        // The next stream of the device starts at the learned depth.
        let d2 = DepthControl::new(24, Arc::clone(&limit));
        assert_eq!(d2.cap, 7);
        assert!(d2.retry_at.is_some());
        // Probing deeper raises the learned limit once a deeper queue is accepted.
        d.retry_at = Some(Instant::now());
        d.maybe_probe();
        assert_eq!(d.cap, 8);
        d.accepted(8);
        assert_eq!(limit.load(Ordering::Relaxed), 8);
    }

    fn fill_state(wire: WireKind, frame_bytes: usize, warmup_frames: u64) -> FillState {
        FillState {
            wire,
            frame_bytes,
            prebuffer_bytes: 64,
            gate_open: false,
            silence_left: warmup_frames,
            stamper: DopStamper::default(),
            last_frames: 0,
        }
    }

    fn urb_for(frame_bytes: usize) -> (IsoUrb, IsoPacer) {
        // 48 kHz on Full-Speed: 48 frames per 1 ms packet, 2 packets per URB.
        let pacer = IsoPacer::new(48_000, UsbSpeed::Full, 1, 1024, frame_bytes);
        (IsoUrb::new(0x01, 2, 2 * 1024, 0), pacer)
    }

    #[test]
    fn warmup_sends_silence_without_touching_the_ring() {
        let shared = StreamShared::new(4096);
        shared.ring.write(&[0x55; 1024]);
        let mut fs = fill_state(WireKind::NativeDsd, 8, 100);
        let (mut urb, mut pacer) = urb_for(8);
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 0);
        assert!(urb.data()[..96 * 8].iter().all(|&b| b == crate::wire::DSD_SILENCE));
        assert_eq!(shared.ring.available_read(), 1024, "warm-up keeps the audio queued");
        assert_eq!(fs.silence_left, 4, "100 - 96 frames of warm-up left");
        // Second URB: the last 4 warm-up frames, then real audio from the next one on.
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 0);
        assert_eq!(fs.silence_left, 0);
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 96);
    }

    #[test]
    fn running_dry_pads_with_format_silence_and_closes_the_gate() {
        let shared = StreamShared::new(4096);
        shared.ring.write(&[0x11; 6 * 11]); // 11 DoP frames (prebuffer of 64 B reached)
        let wire = WireKind::Dop { subslot_bytes: 3, channels: 2 };
        let mut fs = fill_state(wire, 6, 0);
        let (mut urb, mut pacer) = urb_for(6);
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 11);
        assert!(!fs.gate_open, "short read: wait for a prebuffer again");
        let data = urb.data();
        // Real frames keep their DSD bytes, padding is DoP silence, every frame carries a marker.
        assert_eq!(&data[..2], &[0x11, 0x11]);
        assert_eq!(&data[66..68], &[0x69, 0x69]);
        assert_eq!((data[2], data[8], data[68], data[74]), (0x05, 0xFA, 0xFA, 0x05));
        // With the gate closed and too little queued, the next URB is silence only.
        shared.ring.write(&[0x22; 12]);
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 0);
        assert_eq!(shared.ring.available_read(), 12);
    }

    #[test]
    fn paused_streams_send_silence_and_keep_the_warmup() {
        let shared = StreamShared::new(4096);
        shared.ring.write(&[0x33; 1024]);
        shared.paused.store(true, Ordering::Release);
        let mut fs = fill_state(WireKind::Pcm, 4, 10);
        let (mut urb, mut pacer) = urb_for(4);
        assert_eq!(fs.fill(&mut urb, &mut pacer, &shared), 0);
        assert_eq!(fs.silence_left, 10, "standby silence does not count as warm-up");
        assert!(urb.data()[..96 * 4].iter().all(|&b| b == 0));
    }

    #[test]
    fn the_queue_grows_with_real_audio_only_while_the_ring_can_fill_a_urb() {
        let shared = StreamShared::new(4096);
        let fs = fill_state(WireKind::Pcm, 4, 0);
        shared.ring.write(&[0u8; 100]);
        assert!(!fs.may_grow_real(&shared, 772));
        shared.ring.write(&[0u8; 672]);
        assert!(fs.may_grow_real(&shared, 772));
        let empty = StreamShared::new(4096);
        empty.eos.store(true, Ordering::Release);
        assert!(fs.may_grow_real(&empty, 772), "the EOS tail always goes out");
    }
}
