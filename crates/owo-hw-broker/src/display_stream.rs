//! Single `DisplayFrameStream` 2-adapter seam for live `600x450` RGBA8 simulator frames:
//! - **Adapter A (Production):** `ShmDisplayFrameSink` / `ShmDisplayFrameSource` over `owod`
//!   `stream.open` (`shm`) using zero-copy `ShmRegion::write_slot_vectored` + canonical 28-byte
//!   little-endian `OWOR` headers (`owo-ctl`) paired with an `events.emit("hw.display.frame")`
//!   push doorbell.
//! - **Adapter B (Unit Tests):** `InMemoryDisplayFrameStream` exercising the exact same `OWOR`
//!   encode/decode, standby-HUD flag, and dedup contract without sockets.

use std::collections::BTreeMap;
use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use owo_ctl::{
    decode_owor_rgba8_frame, encode_owor_header, CtlError, ShmRegion, MAX_OWOR_FRAMEBUFFER_BYTES,
    MAX_SHM_BYTES, OWOR_HEADER_BYTES, SHM_HEADER_BYTES,
};

use crate::error::HwError;
use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};

/// Canonical `stream.open` purpose for live `600x450` RGBA8 hardware simulator frames.
pub const DISPLAY_STREAM_PURPOSE: &str = "hw.display_frame";

/// Lightweight `owod` EventBus push doorbell topic emitted strictly when at least one
/// `DisplayFrameStream` viewer is attached and the visible frame changes.
pub const EVENT_TOPIC_DISPLAY_FRAME: &str = "hw.display.frame";

/// Exact byte length of one `600x450` RGBA8 hardware display frame (`1,080,000` B).
pub const DISPLAY_FRAME_RGBA_BYTES: usize = (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize) * 4;

/// Exact byte length of one canonical `OWOR` display payload (`28` B header + `1,080,000` B RGBA8).
pub const DISPLAY_FRAME_PAYLOAD_BYTES: usize = OWOR_HEADER_BYTES + DISPLAY_FRAME_RGBA_BYTES;

/// `ShmSeqlockHeader::flags` bit indicating that the frame carries the standby HUD (no active lease).
pub const DISPLAY_FRAME_FLAG_STANDBY_HUD: u32 = 1 << 0;

/// Hard upper bound on concurrently attached `DisplayFrameStream` simulator viewers.
pub const MAX_DISPLAY_STREAM_VIEWERS: usize = 8;

/// Seqlock retry budget when reading a frame from shared memory under 60 fps updates.
const SEQLOCK_READ_RETRIES: usize = 64;

const _: () = assert!(DISPLAY_FRAME_RGBA_BYTES <= MAX_OWOR_FRAMEBUFFER_BYTES);
const _: () = assert!(SHM_HEADER_BYTES + DISPLAY_FRAME_PAYLOAD_BYTES <= MAX_SHM_BYTES);

/// Decoded `600x450` RGBA8 frame received over a [`DisplayFrameSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayFrame {
    pub frame_seq: u64,
    pub standby_hud: bool,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Producer half of the `DisplayFrameStream` seam (implemented by SHM and in-memory adapters).
pub trait DisplayFrameSink: Send + fmt::Debug {
    fn write_frame(&mut self, frame_seq: u64, rgba: &[u8], standby_hud: bool) -> Result<(), HwError>;
}

/// Consumer half of the `DisplayFrameStream` seam (implemented by SHM and in-memory adapters).
pub trait DisplayFrameSource: Send + fmt::Debug {
    /// Returns `Ok(Some(frame))` when a newer frame is available, or `Ok(None)` when unchanged.
    fn read_latest(&mut self) -> Result<Option<DisplayFrame>, HwError>;
}

const fn frame_flags(standby_hud: bool) -> u32 {
    if standby_hud {
        DISPLAY_FRAME_FLAG_STANDBY_HUD
    } else {
        0
    }
}

fn encode_display_owor_header(
    frame_seq: u64,
    rgba: &[u8],
) -> Result<[u8; OWOR_HEADER_BYTES], HwError> {
    if rgba.len() != DISPLAY_FRAME_RGBA_BYTES {
        return Err(HwError::InvalidParams(format!(
            "display frame RGBA8 length {} does not match expected {DISPLAY_FRAME_RGBA_BYTES}",
            rgba.len()
        )));
    }
    encode_owor_header(DISPLAY_WIDTH, DISPLAY_HEIGHT, frame_seq, rgba.len()).map_err(HwError::Ctl)
}

fn decode_display_owor_frame(bytes: &[u8], flags: u32) -> Result<DisplayFrame, HwError> {
    let decoded = decode_owor_rgba8_frame(bytes)?;
    if decoded.width != DISPLAY_WIDTH || decoded.height != DISPLAY_HEIGHT {
        return Err(HwError::InvalidParams(format!(
            "unexpected display OWOR dimensions {}x{} (expected {DISPLAY_WIDTH}x{DISPLAY_HEIGHT})",
            decoded.width, decoded.height
        )));
    }
    Ok(DisplayFrame {
        frame_seq: decoded.timestamp_ms,
        standby_hud: (flags & DISPLAY_FRAME_FLAG_STANDBY_HUD) != 0,
        width: decoded.width,
        height: decoded.height,
        rgba: decoded.rgba.to_vec(),
    })
}

fn validate_shm_capacity(region: &ShmRegion) -> Result<(), HwError> {
    if region.capacity() < DISPLAY_FRAME_PAYLOAD_BYTES {
        return Err(HwError::InvalidParams(format!(
            "display SHM capacity {} B is smaller than required {DISPLAY_FRAME_PAYLOAD_BYTES} B",
            region.capacity()
        )));
    }
    Ok(())
}

/// Production producer adapter publishing `OWOR` RGBA8 frames directly into an unlinked `0600`
/// `ShmRegion` via zero-copy [`ShmRegion::write_slot_vectored`].
#[derive(Debug)]
pub struct ShmDisplayFrameSink {
    region: ShmRegion,
}

impl ShmDisplayFrameSink {
    /// Wraps an already-mapped writable [`ShmRegion`] after checking payload capacity.
    pub fn from_region(region: ShmRegion) -> Result<Self, HwError> {
        validate_shm_capacity(&region)?;
        Ok(Self { region })
    }

    /// Maps an `SCM_RIGHTS`-received `Shm` descriptor read-write after `fstat(2)` and capacity checks.
    pub fn from_fd(fd: &OwnedFd) -> Result<Self, HwError> {
        let region = ShmRegion::map_from_fd(fd, true)?;
        Self::from_region(region)
    }
}

impl DisplayFrameSink for ShmDisplayFrameSink {
    fn write_frame(
        &mut self,
        frame_seq: u64,
        rgba: &[u8],
        standby_hud: bool,
    ) -> Result<(), HwError> {
        let header = encode_display_owor_header(frame_seq, rgba)?;
        let _ = self
            .region
            .write_slot_vectored(&[&header, rgba], frame_flags(standby_hud))?;
        Ok(())
    }
}

/// Production consumer adapter reading `OWOR` RGBA8 frames from a read-only `ShmRegion` seqlock.
#[derive(Debug)]
pub struct ShmDisplayFrameSource {
    region: ShmRegion,
    scratch: Vec<u8>,
    last_shm_seq: u64,
}

impl ShmDisplayFrameSource {
    /// Wraps an already-mapped [`ShmRegion`] after checking payload capacity.
    pub fn from_region(region: ShmRegion) -> Result<Self, HwError> {
        validate_shm_capacity(&region)?;
        Ok(Self {
            region,
            scratch: Vec::with_capacity(DISPLAY_FRAME_PAYLOAD_BYTES),
            last_shm_seq: 0,
        })
    }

    /// Maps an `SCM_RIGHTS`-received `Shm` descriptor read-only after `fstat(2)` and capacity checks.
    pub fn from_fd(fd: &OwnedFd) -> Result<Self, HwError> {
        let region = ShmRegion::map_from_fd(fd, false)?;
        Self::from_region(region)
    }
}

impl DisplayFrameSource for ShmDisplayFrameSource {
    fn read_latest(&mut self) -> Result<Option<DisplayFrame>, HwError> {
        let current = self.region.seq();
        if current == 0 || current == self.last_shm_seq {
            return Ok(None);
        }
        let (seq, flags) = self
            .region
            .read_slot(&mut self.scratch, SEQLOCK_READ_RETRIES)?;
        if seq == 0 || seq == self.last_shm_seq {
            return Ok(None);
        }
        let frame = decode_display_owor_frame(&self.scratch, flags)?;
        self.last_shm_seq = seq;
        Ok(Some(frame))
    }
}

#[derive(Debug, Default)]
struct InMemoryDisplaySlot {
    seq: u64,
    flags: u32,
    payload: Vec<u8>,
    wakeups: u64,
}

#[derive(Debug)]
struct InMemoryDisplayFrameSink {
    slot: Arc<Mutex<InMemoryDisplaySlot>>,
}

impl DisplayFrameSink for InMemoryDisplayFrameSink {
    fn write_frame(
        &mut self,
        frame_seq: u64,
        rgba: &[u8],
        standby_hud: bool,
    ) -> Result<(), HwError> {
        let header = encode_display_owor_header(frame_seq, rgba)?;
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
        guard.payload.clear();
        guard.payload.reserve(DISPLAY_FRAME_PAYLOAD_BYTES);
        guard.payload.extend_from_slice(&header);
        guard.payload.extend_from_slice(rgba);
        guard.flags = frame_flags(standby_hud);
        guard.seq = guard.seq.saturating_add(2);
        guard.wakeups = guard.wakeups.saturating_add(1);
        Ok(())
    }
}

/// Deterministic in-memory `DisplayFrameStream` adapter sharing the exact `OWOR` wire codec and
/// standby-HUD flag path used by [`ShmDisplayFrameSink`] / [`ShmDisplayFrameSource`].
#[derive(Debug)]
pub struct InMemoryDisplayFrameStream {
    slot: Arc<Mutex<InMemoryDisplaySlot>>,
    last_read_seq: u64,
}

impl Default for InMemoryDisplayFrameStream {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryDisplayFrameStream {
    /// Creates an empty in-memory display stream slot (`seq = 0`, `wakeups = 0`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            slot: Arc::new(Mutex::new(InMemoryDisplaySlot::default())),
            last_read_seq: 0,
        }
    }

    /// Returns a producer [`DisplayFrameSink`] writing into this in-memory slot.
    #[must_use]
    pub fn sink(&self) -> Box<dyn DisplayFrameSink> {
        Box::new(InMemoryDisplayFrameSink {
            slot: Arc::clone(&self.slot),
        })
    }

    /// Total number of frame writes published into this stream slot.
    #[must_use]
    pub fn wakeups(&self) -> u64 {
        self.slot.lock().map_or(0, |g| g.wakeups)
    }
}

impl DisplayFrameSource for InMemoryDisplayFrameStream {
    fn read_latest(&mut self) -> Result<Option<DisplayFrame>, HwError> {
        let (seq, flags, payload) = {
            let guard = self
                .slot
                .lock()
                .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
            if guard.seq == 0 || guard.seq == self.last_read_seq {
                return Ok(None);
            }
            (guard.seq, guard.flags, guard.payload.clone())
        };
        let frame = decode_display_owor_frame(&payload, flags)?;
        self.last_read_seq = seq;
        Ok(Some(frame))
    }
}

/// Bounded fan-out registry of attached [`DisplayFrameSink`] viewers inside [`crate::HwBroker`].
///
/// Tracks `(frame_seq, standby_hud)` to suppress duplicate RGBA conversions and duplicate SHM
/// writes when the visible display frame has not changed.
#[derive(Debug, Default)]
pub struct DisplayFrameStreamHub {
    viewers: BTreeMap<u32, Box<dyn DisplayFrameSink>>,
    last_published: Option<(u64, bool)>,
}

impl DisplayFrameStreamHub {
    /// Returns `true` when zero display viewers are currently attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.viewers.is_empty()
    }

    /// Returns the number of currently attached display viewers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.viewers.len()
    }

    /// Attaches a new viewer under `stream_id` after enforcing the [`MAX_DISPLAY_STREAM_VIEWERS`]
    /// cap and writing the initial frame fail-closed before mutating hub state.
    pub fn attach(
        &mut self,
        stream_id: u32,
        mut sink: Box<dyn DisplayFrameSink>,
        initial_frame_seq: u64,
        initial_rgba: &[u8],
        initial_standby_hud: bool,
    ) -> Result<(), HwError> {
        if stream_id == 0 {
            return Err(HwError::InvalidParams(
                "display stream_id must be >= 1".into(),
            ));
        }
        if self.viewers.contains_key(&stream_id) {
            return Err(HwError::Conflict(format!(
                "display stream_id {stream_id} is already attached"
            )));
        }
        if self.viewers.len() >= MAX_DISPLAY_STREAM_VIEWERS {
            return Err(HwError::Conflict(format!(
                "display frame stream viewer cap ({MAX_DISPLAY_STREAM_VIEWERS}) reached"
            )));
        }
        sink.write_frame(initial_frame_seq, initial_rgba, initial_standby_hud)?;
        self.viewers.insert(stream_id, sink);
        self.last_published = Some((initial_frame_seq, initial_standby_hud));
        Ok(())
    }

    /// Detaches one viewer by `stream_id`, returning `true` if it was present.
    pub fn detach(&mut self, stream_id: u32) -> bool {
        let removed = self.viewers.remove(&stream_id).is_some();
        if self.viewers.is_empty() {
            self.last_published = None;
        }
        removed
    }

    /// Clears all attached viewers (called on hub disconnect/restart so mappings are reclaimed).
    pub fn clear(&mut self) {
        self.viewers.clear();
        self.last_published = None;
    }

    /// Publishes a new RGBA8 frame to all attached viewers strictly when `(frame_seq, standby_hud)`
    /// changed since the last publish. Returns `true` if at least one viewer received the frame.
    pub fn publish_if_changed<F: FnOnce() -> Vec<u8>>(
        &mut self,
        frame_seq: u64,
        standby_hud: bool,
        build_rgba: F,
    ) -> bool {
        if self.viewers.is_empty() {
            return false;
        }
        if self.last_published == Some((frame_seq, standby_hud)) {
            return false;
        }
        let rgba = build_rgba();
        let mut failed_ids = Vec::new();
        let mut delivered = 0usize;
        for (&stream_id, sink) in &mut self.viewers {
            if sink.write_frame(frame_seq, &rgba, standby_hud).is_ok() {
                delivered += 1;
            } else {
                failed_ids.push(stream_id);
            }
        }
        for id in failed_ids {
            self.viewers.remove(&id);
        }
        if self.viewers.is_empty() {
            self.last_published = None;
            return false;
        }
        if delivered > 0 {
            self.last_published = Some((frame_seq, standby_hud));
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SHM_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempShmDir(PathBuf);
    impl TempShmDir {
        fn new(tag: &str) -> Result<Self, HwError> {
            let seq = SHM_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "owo-hw-disp-{tag}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            Ok(Self(path))
        }
    }
    impl Drop for TempShmDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn solid_rgba(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut buf = Vec::with_capacity(DISPLAY_FRAME_RGBA_BYTES);
        for _ in 0..(DISPLAY_WIDTH as usize * DISPLAY_HEIGHT as usize) {
            buf.extend_from_slice(&[r, g, b, 255]);
        }
        buf
    }

    #[test]
    fn in_memory_display_stream_round_trips_owor_and_deduplicates_reads() -> Result<(), HwError> {
        let mut stream = InMemoryDisplayFrameStream::new();
        assert_eq!(stream.wakeups(), 0);
        assert_eq!(stream.read_latest()?, None);

        let mut sink = stream.sink();
        let teal = solid_rgba(45, 212, 191);
        sink.write_frame(7, &teal, false)?;
        assert_eq!(stream.wakeups(), 1);

        let frame = stream
            .read_latest()?
            .ok_or_else(|| HwError::InvalidParams("expected frame".into()))?;
        assert_eq!(frame.frame_seq, 7);
        assert!(!frame.standby_hud);
        assert_eq!(frame.width, DISPLAY_WIDTH);
        assert_eq!(frame.height, DISPLAY_HEIGHT);
        assert_eq!(&frame.rgba[0..4], &[45, 212, 191, 255]);

        // Unchanged slot returns Ok(None) without redundant decode.
        assert_eq!(stream.read_latest()?, None);

        // Standby HUD transition sets flag bit cleanly.
        let standby = solid_rgba(20, 24, 32);
        sink.write_frame(8, &standby, true)?;
        assert_eq!(stream.wakeups(), 2);
        let standby_frame = stream
            .read_latest()?
            .ok_or_else(|| HwError::InvalidParams("expected standby frame".into()))?;
        assert_eq!(standby_frame.frame_seq, 8);
        assert!(standby_frame.standby_hud);
        assert_eq!(&standby_frame.rgba[0..4], &[20, 24, 32, 255]);

        // Wrong RGBA length fails closed before mutating slot.
        assert!(matches!(
            sink.write_frame(9, &[0u8; 16], false),
            Err(HwError::InvalidParams(_))
        ));
        assert_eq!(stream.wakeups(), 2);
        Ok(())
    }

    #[test]
    fn shm_display_stream_round_trips_vectored_owor_and_rejects_undersized_shm()
    -> Result<(), HwError> {
        let dir = TempShmDir::new("shm-rt")?;

        // Undersized SHM fails closed on both sink and source construction.
        let (small_region, small_fd) = ShmRegion::create_unlinked(&dir.0, 256)?;
        assert!(matches!(
            ShmDisplayFrameSink::from_region(small_region),
            Err(HwError::InvalidParams(_))
        ));
        assert!(matches!(
            ShmDisplayFrameSource::from_fd(&small_fd),
            Err(HwError::InvalidParams(_))
        ));

        // Exact-capacity SHM round-trips zero-copy OWOR RGBA8 frames cleanly.
        let (_writer_region, fd) =
            ShmRegion::create_unlinked(&dir.0, DISPLAY_FRAME_PAYLOAD_BYTES)?;
        let mut sink = ShmDisplayFrameSink::from_fd(&fd)?;
        let mut source = ShmDisplayFrameSource::from_fd(&fd)?;
        assert_eq!(source.read_latest()?, None);

        let amber = solid_rgba(245, 158, 11);
        sink.write_frame(42, &amber, false)?;
        let frame = source
            .read_latest()?
            .ok_or_else(|| HwError::InvalidParams("expected shm frame".into()))?;
        assert_eq!(frame.frame_seq, 42);
        assert!(!frame.standby_hud);
        assert_eq!(&frame.rgba[0..4], &[245, 158, 11, 255]);
        assert_eq!(source.read_latest()?, None);

        let hud = solid_rgba(18, 22, 32);
        sink.write_frame(43, &hud, true)?;
        let hud_frame = source
            .read_latest()?
            .ok_or_else(|| HwError::InvalidParams("expected standby shm frame".into()))?;
        assert_eq!(hud_frame.frame_seq, 43);
        assert!(hud_frame.standby_hud);
        assert_eq!(&hud_frame.rgba[0..4], &[18, 22, 32, 255]);
        Ok(())
    }

    #[test]
    fn hub_enforces_viewer_cap_dedup_standby_transition_and_cleanup() -> Result<(), HwError> {
        let mut hub = DisplayFrameStreamHub::default();
        let initial = solid_rgba(10, 20, 30);

        // stream_id == 0 rejected fail-closed.
        let bad = InMemoryDisplayFrameStream::new();
        assert!(matches!(
            hub.attach(0, bad.sink(), 0, &initial, true),
            Err(HwError::InvalidParams(_))
        ));

        let mut streams = Vec::new();
        for id in 1..=(MAX_DISPLAY_STREAM_VIEWERS as u32) {
            let s = InMemoryDisplayFrameStream::new();
            hub.attach(id, s.sink(), 0, &initial, true)?;
            streams.push(s);
        }
        assert_eq!(hub.len(), MAX_DISPLAY_STREAM_VIEWERS);

        // Duplicate stream_id and (cap + 1)th viewer fail closed.
        let dup = InMemoryDisplayFrameStream::new();
        assert!(matches!(
            hub.attach(1, dup.sink(), 0, &initial, true),
            Err(HwError::Conflict(_))
        ));
        let overflow = InMemoryDisplayFrameStream::new();
        assert!(matches!(
            hub.attach(
                (MAX_DISPLAY_STREAM_VIEWERS as u32) + 1,
                overflow.sink(),
                0,
                &initial,
                true,
            ),
            Err(HwError::Conflict(_))
        ));

        // Duplicate (frame_seq, standby_hud) skips RGBA builder and emits 0 wakeups.
        let mut builder_calls = 0usize;
        assert!(!hub.publish_if_changed(0, true, || {
            builder_calls += 1;
            solid_rgba(1, 2, 3)
        }));
        assert_eq!(builder_calls, 0);
        assert_eq!(streams[0].wakeups(), 1);

        // Active frame publish fans out once to every attached viewer.
        assert!(hub.publish_if_changed(1, false, || {
            builder_calls += 1;
            solid_rgba(99, 88, 77)
        }));
        assert_eq!(builder_calls, 1);
        for s in &mut streams {
            assert_eq!(s.wakeups(), 2);
            let f = s
                .read_latest()?
                .ok_or_else(|| HwError::InvalidParams("expected active frame".into()))?;
            assert_eq!(f.frame_seq, 1);
            assert!(!f.standby_hud);
            assert_eq!(&f.rgba[0..4], &[99, 88, 77, 255]);
        }

        // Detach frees a slot cleanly; clear empties all viewers.
        assert!(hub.detach(1));
        assert!(!hub.detach(1));
        assert_eq!(hub.len(), MAX_DISPLAY_STREAM_VIEWERS - 1);
        hub.clear();
        assert!(hub.is_empty());
        assert!(!hub.publish_if_changed(2, false, || {
            builder_calls += 1;
            solid_rgba(0, 0, 0)
        }));
        assert_eq!(builder_calls, 1);
        Ok(())
    }
}
