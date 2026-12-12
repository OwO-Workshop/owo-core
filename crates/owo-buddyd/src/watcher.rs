//! Sole `FSEvents` pack watcher on `~/.owo/buddy/` with:
//! - Deterministic `Clock`-driven `80 ms + 120 ms` two-stage debounce (`CHARTER.md` §5, §10.2)
//! - Fail-closed PNG `IEND` completeness checks + `owo-packs` validation
//! - Strictly 1-file `buddy.json` enforcement (`voice_prompt <= 280` chars, zero overlays or cross-buddy borrowing)
//! - Last-Known-Good (LKG) fallback on invalid pack updates
//! - Monotonic `pack_rev` + deterministic BLAKE3 asset index

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use owo_ctl::Clock;
use owo_packs::{
    AudioPack, BiomePack, BuddyPersonality, GearPack, PackKind, PackManifest, PropPack, load_pack,
    validate_png_bytes,
};
use serde::{Deserialize, Serialize};

use crate::brain::validate_voice_prompt;
use crate::error::BuddyError;
use crate::hash::blake3_hex;

/// Stage-1 burst coalesce window in milliseconds (`80 ms`).
pub const DEBOUNCE_STAGE1_MS: u64 = 80;

/// Stage-2 quiet stability window in milliseconds (`120 ms`).
pub const DEBOUNCE_STAGE2_MS: u64 = 120;

/// Minimum total debounce window (`80 ms + 120 ms = 200 ms`).
pub const DEBOUNCE_TOTAL_MS: u64 = DEBOUNCE_STAGE1_MS + DEBOUNCE_STAGE2_MS;

/// Exact 12-byte terminating PNG `IEND` chunk (length=0, type="IEND", CRC32=0xAE426082).
const PNG_IEND_TRAILER: [u8; 12] = [
    0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

/// Maximum asset file size hashed into the BLAKE3 index (16 MiB).
const MAX_INDEXED_ASSET_BYTES: usize = 16 * 1024 * 1024;

/// Single validated file entry in the BLAKE3 asset index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetIndexEntry {
    pub rel_path: String,
    pub pack_id: String,
    pub pack_kind: PackKind,
    pub byte_len: u64,
    pub blake3: String,
}

/// Non-fatal validation rejection recorded when LKG fallback preserves the last valid snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackValidationNotice {
    pub pack_rel_dir: String,
    pub reason: String,
}

/// Atomic validated pack snapshot published by [`PackWatcher`].
#[derive(Debug, Clone, PartialEq)]
pub struct PackIndexSnapshot {
    pub pack_rev: u64,
    pub index_blake3: String,
    pub buddies: BTreeMap<String, BuddyPersonality>,
    pub props: BTreeMap<String, PropPack>,
    pub biomes: BTreeMap<String, BiomePack>,
    pub gear: BTreeMap<String, GearPack>,
    pub audio_packs: BTreeMap<String, AudioPack>,
    pub assets: BTreeMap<String, AssetIndexEntry>,
    pub notices: Vec<PackValidationNotice>,
}

impl Default for PackIndexSnapshot {
    fn default() -> Self {
        Self {
            pack_rev: 0,
            index_blake3: blake3_hex(b"empty-pack-index"),
            buddies: BTreeMap::new(),
            props: BTreeMap::new(),
            biomes: BTreeMap::new(),
            gear: BTreeMap::new(),
            audio_packs: BTreeMap::new(),
            assets: BTreeMap::new(),
            notices: Vec::new(),
        }
    }
}

/// Abstract filesystem event source (`MacOsFsEventsSource` in production; [`ManualFsEventSource`]
/// in deterministic `Clock`-driven tests).
pub trait FsEventSource: Send {
    /// Returns paths reported changed since the last drain (non-blocking).
    fn drain_events(&mut self) -> Vec<PathBuf>;
}

/// Deterministic in-memory event source for zero-sleep unit and integration tests.
#[derive(Debug, Default, Clone)]
pub struct ManualFsEventSource {
    pending: Arc<Mutex<Vec<PathBuf>>>,
}

impl ManualFsEventSource {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Injects a synthetic filesystem change event.
    pub fn push_event(&self, path: impl Into<PathBuf>) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.push(path.into());
        }
    }
}

impl FsEventSource for ManualFsEventSource {
    fn drain_events(&mut self) -> Vec<PathBuf> {
        self.pending
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

/// Production macOS `CoreServices` `FSEvents` stream watcher (`80 ms` kernel coalescing latency).
#[cfg(target_os = "macos")]
pub struct MacOsFsEventsSource {
    stream: *mut std::ffi::c_void,
    queue: *mut std::ffi::c_void,
    channel: Box<FsEventChannel>,
}

#[cfg(target_os = "macos")]
// SAFETY: `FSEventStream` is pinned to its serial GCD queue and only stopped/released on `Drop`,
// while `channel` uses `Mutex<Vec<PathBuf>>`.
unsafe impl Send for MacOsFsEventsSource {}

#[cfg(target_os = "macos")]
struct FsEventChannel {
    root: PathBuf,
    events: Mutex<Vec<PathBuf>>,
}

#[cfg(target_os = "macos")]
mod fsevents_ffi {
    use std::ffi::{c_char, c_double, c_long, c_void};

    pub type CFAllocatorRef = *const c_void;
    pub type CFStringRef = *const c_void;
    pub type CFArrayRef = *const c_void;
    pub type CFTypeRef = *const c_void;
    pub type FSEventStreamRef = *mut c_void;
    pub type ConstFSEventStreamRef = *const c_void;
    pub type DispatchQueueRef = *mut c_void;
    pub type FSEventStreamEventId = u64;
    pub type FSEventStreamCreateFlags = u32;
    pub type FSEventStreamEventFlags = u32;

    pub const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    pub const FS_EVENT_ID_SINCE_NOW: FSEventStreamEventId = 0xFFFF_FFFF_FFFF_FFFF;
    pub const FS_EVENT_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x0000_0010;

    pub type FSEventStreamCallback = unsafe extern "C" fn(
        stream_ref: ConstFSEventStreamRef,
        client_callback_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        event_ids: *const FSEventStreamEventId,
    );

    #[repr(C)]
    pub struct FSEventStreamContext {
        pub version: c_long,
        pub info: *mut c_void,
        pub retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        pub release: Option<unsafe extern "C" fn(*const c_void)>,
        pub copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: c_long,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        pub fn CFArrayCreate(
            alloc: CFAllocatorRef,
            values: *const *const c_void,
            num_values: c_long,
            callbacks: *const c_void,
        ) -> CFArrayRef;
        pub fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        pub fn FSEventStreamCreate(
            allocator: CFAllocatorRef,
            callback: FSEventStreamCallback,
            context: *mut FSEventStreamContext,
            paths_to_watch: CFArrayRef,
            since_when: FSEventStreamEventId,
            latency: c_double,
            flags: FSEventStreamCreateFlags,
        ) -> FSEventStreamRef;
        pub fn FSEventStreamSetDispatchQueue(stream_ref: FSEventStreamRef, q: DispatchQueueRef);
        pub fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> u8;
        pub fn FSEventStreamStop(stream_ref: FSEventStreamRef);
        pub fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
        pub fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
    }

    unsafe extern "C" {
        pub fn dispatch_queue_create(
            label: *const c_char,
            attr: *const c_void,
        ) -> DispatchQueueRef;
        pub fn dispatch_release(object: DispatchQueueRef);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn fsevents_callback(
    _stream_ref: fsevents_ffi::ConstFSEventStreamRef,
    client_callback_info: *mut std::ffi::c_void,
    num_events: usize,
    event_paths: *mut std::ffi::c_void,
    _event_flags: *const fsevents_ffi::FSEventStreamEventFlags,
    _event_ids: *const fsevents_ffi::FSEventStreamEventId,
) {
    let Some(info_nn) = std::ptr::NonNull::new(client_callback_info.cast::<FsEventChannel>()) else {
        return;
    };
    // SAFETY: `info_nn` points to the heap-allocated `FsEventChannel` kept alive until after
    // `FSEventStreamInvalidate` completes in `Drop`.
    let channel = unsafe { info_nn.as_ref() };
    let Ok(mut guard) = channel.events.lock() else {
        return;
    };

    if let Some(paths_nn) = std::ptr::NonNull::new(event_paths.cast::<*const std::ffi::c_char>()) {
        let capped = num_events.min(256);
        for idx in 0..capped {
            // SAFETY: `event_paths` is an array of `num_events` NUL-terminated C strings.
            let cstr_ptr = unsafe { *paths_nn.as_ptr().add(idx) };
            if let Some(cstr_nn) = std::ptr::NonNull::new(cstr_ptr.cast_mut()) {
                // SAFETY: Kernel-provided NUL-terminated UTF-8 path string.
                let bytes = unsafe { std::ffi::CStr::from_ptr(cstr_nn.as_ptr()) }.to_bytes();
                let path = PathBuf::from(String::from_utf8_lossy(bytes).into_owned());
                guard.push(path);
            }
        }
    } else if num_events > 0 {
        guard.push(channel.root.clone());
    }
}

#[cfg(target_os = "macos")]
impl MacOsFsEventsSource {
    /// Starts a real macOS `FSEvents` watcher rooted at `buddy_root`.
    pub fn start(buddy_root: &Path) -> Result<Self, BuddyError> {
        use std::ffi::CString;
        use std::ptr::{NonNull, null};

        let root_str = buddy_root.to_str().ok_or_else(|| {
            BuddyError::InvalidParams(format!(
                "buddy root '{}' is not valid UTF-8 for FSEvents",
                buddy_root.display()
            ))
        })?;
        let mut channel = Box::new(FsEventChannel {
            root: buddy_root.to_path_buf(),
            events: Mutex::new(Vec::new()),
        });
        let info_ptr: *mut std::ffi::c_void = (&raw mut *channel).cast();

        let label = CString::new("dev.owo.buddyd.fsevents")
            .map_err(|_| BuddyError::InvalidParams("invalid dispatch queue label".into()))?;
        // SAFETY: Valid NUL-terminated label; `null()` selects a serial dispatch queue.
        let queue_raw = unsafe { fsevents_ffi::dispatch_queue_create(label.as_ptr(), null()) };
        let Some(queue_nn) = NonNull::new(queue_raw) else {
            return Err(BuddyError::Io {
                context: "dispatch_queue_create".into(),
                source: std::io::Error::other("failed to create FSEvents dispatch queue"),
            });
        };

        // SAFETY: `root_str` bytes are valid UTF-8 for the duration of `CFStringCreateWithBytes`.
        let cf_str = unsafe {
            fsevents_ffi::CFStringCreateWithBytes(
                null(),
                root_str.as_ptr(),
                root_str.len() as std::ffi::c_long,
                fsevents_ffi::CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if cf_str.is_null() {
            // SAFETY: `queue_nn` was created above and has not yet been released.
            unsafe { fsevents_ffi::dispatch_release(queue_nn.as_ptr()) };
            return Err(BuddyError::Io {
                context: "CFStringCreateWithBytes".into(),
                source: std::io::Error::other("failed to allocate CFString for FSEvents"),
            });
        }

        let values = [cf_str];
        // SAFETY: `values` holds 1 valid `CFStringRef`.
        let cf_arr = unsafe { fsevents_ffi::CFArrayCreate(null(), values.as_ptr(), 1, null()) };
        if cf_arr.is_null() {
            // SAFETY: Cleaning up `cf_str` and `queue_nn` on error path.
            unsafe {
                fsevents_ffi::CFRelease(cf_str);
                fsevents_ffi::dispatch_release(queue_nn.as_ptr());
            }
            return Err(BuddyError::Io {
                context: "CFArrayCreate".into(),
                source: std::io::Error::other("failed to allocate CFArray for FSEvents"),
            });
        }

        let mut ctx = fsevents_ffi::FSEventStreamContext {
            version: 0,
            info: info_ptr,
            retain: None,
            release: None,
            copy_description: None,
        };
        let latency_secs = (DEBOUNCE_STAGE1_MS as f64) / 1000.0;
        // SAFETY: `ctx`, `cf_arr`, and `fsevents_callback` are valid; `FSEventStreamCreate` copies `ctx`.
        let stream_raw = unsafe {
            fsevents_ffi::FSEventStreamCreate(
                null(),
                fsevents_callback,
                &raw mut ctx,
                cf_arr,
                fsevents_ffi::FS_EVENT_ID_SINCE_NOW,
                latency_secs,
                fsevents_ffi::FS_EVENT_FLAG_FILE_EVENTS,
            )
        };
        // SAFETY: `FSEventStreamCreate` retains its own copy of paths; release temporary CF objects.
        unsafe {
            fsevents_ffi::CFRelease(cf_arr);
            fsevents_ffi::CFRelease(cf_str);
        }

        let Some(stream_nn) = NonNull::new(stream_raw) else {
            // SAFETY: Release queue on stream creation failure.
            unsafe { fsevents_ffi::dispatch_release(queue_nn.as_ptr()) };
            return Err(BuddyError::Io {
                context: "FSEventStreamCreate".into(),
                source: std::io::Error::other("FSEventStreamCreate returned null"),
            });
        };

        // SAFETY: Both `stream_nn` and `queue_nn` are valid non-null handles.
        unsafe {
            fsevents_ffi::FSEventStreamSetDispatchQueue(stream_nn.as_ptr(), queue_nn.as_ptr());
            if fsevents_ffi::FSEventStreamStart(stream_nn.as_ptr()) == 0 {
                fsevents_ffi::FSEventStreamInvalidate(stream_nn.as_ptr());
                fsevents_ffi::FSEventStreamRelease(stream_nn.as_ptr());
                fsevents_ffi::dispatch_release(queue_nn.as_ptr());
                return Err(BuddyError::Io {
                    context: "FSEventStreamStart".into(),
                    source: std::io::Error::other("failed to start FSEvents stream"),
                });
            }
        }

        Ok(Self {
            stream: stream_nn.as_ptr(),
            queue: queue_nn.as_ptr(),
            channel,
        })
    }
}

#[cfg(target_os = "macos")]
impl FsEventSource for MacOsFsEventsSource {
    fn drain_events(&mut self) -> Vec<PathBuf> {
        self.channel
            .events
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacOsFsEventsSource {
    fn drop(&mut self) {
        // SAFETY: Stop, invalidate (synchronized with dispatch queue), and release stream BEFORE
        // `self.channel` drops so `fsevents_callback` can never observe freed memory.
        unsafe {
            fsevents_ffi::FSEventStreamStop(self.stream);
            fsevents_ffi::FSEventStreamInvalidate(self.stream);
            fsevents_ffi::FSEventStreamRelease(self.stream);
            fsevents_ffi::dispatch_release(self.queue);
        }
    }
}

/// Two-stage deterministic `80 ms + 120 ms` debounce state machine.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TwoStageDebouncer {
    first_event_ms: Option<u64>,
    last_event_ms: Option<u64>,
}

impl TwoStageDebouncer {
    /// Records an incoming filesystem change at monotonic `now_ms`.
    pub fn record_event(&mut self, now_ms: u64) {
        if self.first_event_ms.is_none() {
            self.first_event_ms = Some(now_ms);
        }
        self.last_event_ms = Some(now_ms);
    }

    /// Returns `true` when both Stage 1 (`80 ms` burst coalesce) AND Stage 2 (`120 ms` quiet
    /// settle) have elapsed, resetting the debouncer for the next batch.
    pub fn poll_ready(&mut self, now_ms: u64) -> bool {
        let Some(first_ms) = self.first_event_ms else {
            return false;
        };
        let last_ms = self.last_event_ms.unwrap_or(first_ms);
        let stage1_plus_stage2 = first_ms.saturating_add(DEBOUNCE_TOTAL_MS);
        let quiet_due = last_ms.saturating_add(DEBOUNCE_STAGE2_MS);
        let due_ms = stage1_plus_stage2.max(quiet_due);
        if now_ms >= due_ms {
            self.first_event_ms = None;
            self.last_event_ms = None;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.first_event_ms.is_some()
    }
}

/// Sole FSEvents pack watcher, fail-closed validator, LKG keeper, and monotonic `pack_rev` publisher.
pub struct PackWatcher {
    buddy_root: PathBuf,
    clock: Arc<dyn Clock + Send + Sync>,
    source: Box<dyn FsEventSource>,
    debouncer: TwoStageDebouncer,
    lkg: PackIndexSnapshot,
    lkg_fallback_count: u64,
}

impl PackWatcher {
    /// Constructs a [`PackWatcher`] with an explicit [`FsEventSource`] and [`Clock`].
    pub fn with_source(
        buddy_root: PathBuf,
        clock: Arc<dyn Clock + Send + Sync>,
        source: Box<dyn FsEventSource>,
    ) -> Result<Self, BuddyError> {
        let mut watcher = Self {
            buddy_root,
            clock,
            source,
            debouncer: TwoStageDebouncer::default(),
            lkg: PackIndexSnapshot::default(),
            lkg_fallback_count: 0,
        };
        let _ = watcher.force_rescan()?;
        Ok(watcher)
    }

    /// Starts the production macOS `FSEvents` watcher on `buddy_root`.
    #[cfg(target_os = "macos")]
    pub fn new_live(
        buddy_root: PathBuf,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, BuddyError> {
        let source = MacOsFsEventsSource::start(&buddy_root)?;
        Self::with_source(buddy_root, clock, Box::new(source))
    }

    #[must_use]
    pub fn buddy_root(&self) -> &Path {
        &self.buddy_root
    }

    #[must_use]
    pub const fn snapshot(&self) -> &PackIndexSnapshot {
        &self.lkg
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.lkg.pack_rev
    }

    #[must_use]
    pub const fn lkg_fallback_count(&self) -> u64 {
        self.lkg_fallback_count
    }

    #[must_use]
    pub const fn debounce_pending(&self) -> bool {
        self.debouncer.is_pending()
    }

    /// Drains pending filesystem events and triggers an atomic rescan once the `80 ms + 120 ms`
    /// debounce window completes. Returns `Ok(Some(new_pack_rev))` iff a valid update incremented
    /// `pack_rev`.
    pub fn poll(&mut self) -> Result<Option<u64>, BuddyError> {
        let now_ms = self.clock.now_ms();
        let events = self.source.drain_events();
        if !events.is_empty() {
            self.debouncer.record_event(now_ms);
        }
        if self.debouncer.poll_ready(now_ms) {
            return self.force_rescan();
        }
        Ok(None)
    }

    /// Immediately scans `~/.owo/buddy/`, validates every pack fail-closed (PNG `IEND`, strictly
    /// 1-file `buddy.json` with `voice_prompt <= 280` chars, zero symlinks/remote URLs), preserves
    /// LKG entries for any invalid pack update, and bumps `pack_rev` monotonically when valid
    /// content changes.
    pub fn force_rescan(&mut self) -> Result<Option<u64>, BuddyError> {
        let scan = scan_buddy_root(&self.buddy_root, &self.lkg)?;
        let had_fallbacks = scan.lkg_fallbacks > 0;
        if had_fallbacks {
            self.lkg_fallback_count = self.lkg_fallback_count.saturating_add(scan.lkg_fallbacks);
        }

        let content_changed = self.lkg.pack_rev == 0
            || scan.index_blake3 != self.lkg.index_blake3
            || scan.buddies != self.lkg.buddies
            || scan.props != self.lkg.props
            || scan.biomes != self.lkg.biomes
            || scan.gear != self.lkg.gear
            || scan.audio_packs != self.lkg.audio_packs;

        if content_changed {
            let next_rev = self.lkg.pack_rev.saturating_add(1);
            self.lkg = PackIndexSnapshot {
                pack_rev: next_rev,
                index_blake3: scan.index_blake3,
                buddies: scan.buddies,
                props: scan.props,
                biomes: scan.biomes,
                gear: scan.gear,
                audio_packs: scan.audio_packs,
                assets: scan.assets,
                notices: scan.notices,
            };
            Ok(Some(next_rev))
        } else {
            // Update notices (e.g. an invalid edit fell back cleanly to LKG without bumping pack_rev).
            self.lkg.notices = scan.notices;
            Ok(None)
        }
    }
}

struct ScanAccumulator {
    buddies: BTreeMap<String, BuddyPersonality>,
    props: BTreeMap<String, PropPack>,
    biomes: BTreeMap<String, BiomePack>,
    gear: BTreeMap<String, GearPack>,
    audio_packs: BTreeMap<String, AudioPack>,
    assets: BTreeMap<String, AssetIndexEntry>,
    notices: Vec<PackValidationNotice>,
    lkg_fallbacks: u64,
    index_blake3: String,
}

/// Checks raw PNG bytes for complete `IEND` termination AND full `owo-packs` PNG integrity.
pub fn verify_png_complete(bytes: &[u8]) -> Result<(), BuddyError> {
    if bytes.len() < 8 + PNG_IEND_TRAILER.len()
        || !bytes.ends_with(&PNG_IEND_TRAILER)
    {
        return Err(BuddyError::PackValidation(
            "truncated or incomplete PNG missing terminating IEND chunk".into(),
        ));
    }
    let _ = validate_png_bytes(bytes)?;
    Ok(())
}

/// Enforces strictly 1-file `buddy.json` isolation inside `<buddy_id>/`:
/// - `buddy.json` must be the ONLY `.json` manifest in the directory
/// - Zero subdirectories (no overlay folders!)
/// - Zero cross-buddy references or symlinks
/// - `voice_prompt <= 280` chars enforced explicitly
/// - `sheet_path` PNG verified for `IEND` completeness and exact grid dimensions
pub fn validate_single_file_buddy_dir(dir: &Path) -> Result<BuddyPersonality, BuddyError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| BuddyError::io(format!("read buddy dir '{}'", dir.display()), err))?;

    let mut json_files = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| BuddyError::io(format!("iterate buddy dir '{}'", dir.display()), err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", path.display()), err))?;
        if meta.file_type().is_symlink() {
            return Err(BuddyError::SymlinkRefused(path));
        }
        if meta.is_dir() {
            return Err(BuddyError::PackValidation(format!(
                "buddy directory '{}' must be flat with zero overlay subdirectories (found '{}')",
                dir.display(),
                entry.file_name().to_string_lossy()
            )));
        }
        if let Some(name) = entry.file_name().to_str() {
            if name.ends_with(".json") {
                json_files.push(name.to_owned());
            }
            if name.ends_with(".png") {
                let bytes = read_file_nofollow(&path, MAX_INDEXED_ASSET_BYTES)?;
                verify_png_complete(&bytes)?;
            }
        }
    }

    if json_files != ["buddy.json"] {
        return Err(BuddyError::PackValidation(format!(
            "buddy directory '{}' must contain strictly one manifest 'buddy.json' (found {:?})",
            dir.display(),
            json_files
        )));
    }

    let validated = load_pack(dir)?;
    let PackManifest::Buddy(buddy) = validated.manifest else {
        return Err(BuddyError::PackValidation(format!(
            "buddy directory '{}' did not resolve to schema owo.buddy-personality.v1",
            dir.display()
        )));
    };
    if let Some(ref vp) = buddy.voice_prompt {
        validate_voice_prompt(vp)?;
    }
    if buddy.sprite.sheet_path.contains('/') || buddy.sprite.sheet_path.contains("..") {
        return Err(BuddyError::PackValidation(format!(
            "buddy '{}' sprite.sheet_path '{}' must be local single-directory PNG",
            buddy.id, buddy.sprite.sheet_path
        )));
    }
    Ok(*buddy)
}

fn scan_buddy_root(root: &Path, prev_lkg: &PackIndexSnapshot) -> Result<ScanAccumulator, BuddyError> {
    let mut acc = ScanAccumulator {
        buddies: BTreeMap::new(),
        props: BTreeMap::new(),
        biomes: BTreeMap::new(),
        gear: BTreeMap::new(),
        audio_packs: BTreeMap::new(),
        assets: BTreeMap::new(),
        notices: Vec::new(),
        lkg_fallbacks: 0,
        index_blake3: String::new(),
    };

    if !root.exists() {
        acc.index_blake3 = compute_index_digest(&acc.assets);
        return Ok(acc);
    }

    // 1. `~/.owo/buddy/global/buddies/<id>/` (strictly 1-file buddy.json + local PNG)
    for dir in list_pack_dirs(&root.join("global").join("buddies")) {
        let rel = rel_display(root, &dir);
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        match validate_single_file_buddy_dir(&dir) {
            Ok(buddy) => {
                let id = buddy.id.clone();
                if let Err(err) = index_pack_dir_assets(root, &dir, &id, PackKind::Buddy, &mut acc.assets) {
                    apply_buddy_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
                } else {
                    acc.buddies.insert(id, buddy);
                }
            }
            Err(err) => {
                apply_buddy_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
            }
        }
    }

    // 2. `~/.owo/buddy/global/props/<id>/` (standalone declarative prop FSM packs)
    for dir in list_pack_dirs(&root.join("global").join("props")) {
        let rel = rel_display(root, &dir);
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        match validate_generic_pack_dir(&dir, PackKind::Prop) {
            Ok(PackManifest::Prop(prop)) => {
                let id = prop.id.clone();
                if let Err(err) = index_pack_dir_assets(root, &dir, &id, PackKind::Prop, &mut acc.assets) {
                    apply_prop_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
                } else {
                    acc.props.insert(id, *prop);
                }
            }
            Ok(_) => apply_prop_lkg(&dir_id, &rel, "expected owo.prop-pack.v1".into(), prev_lkg, &mut acc),
            Err(err) => apply_prop_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 3. `~/.owo/buddy/global/gear/` (supports `<id>/` or `<slot>/<id>/`)
    for dir in list_nested_pack_dirs(&root.join("global").join("gear"), 2) {
        let rel = rel_display(root, &dir);
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        match validate_generic_pack_dir(&dir, PackKind::Gear) {
            Ok(PackManifest::Gear(gear)) => {
                let id = gear.id.clone();
                if let Err(err) = index_pack_dir_assets(root, &dir, &id, PackKind::Gear, &mut acc.assets) {
                    apply_gear_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
                } else {
                    acc.gear.insert(id, *gear);
                }
            }
            Ok(_) => apply_gear_lkg(&dir_id, &rel, "expected owo.gear-pack.v1".into(), prev_lkg, &mut acc),
            Err(err) => apply_gear_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 4. `~/.owo/buddy/global/audio/<id>/`
    for dir in list_pack_dirs(&root.join("global").join("audio")) {
        let rel = rel_display(root, &dir);
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        match validate_generic_pack_dir(&dir, PackKind::Audio) {
            Ok(PackManifest::Audio(audio)) => {
                let id = audio.id.clone();
                if let Err(err) = index_pack_dir_assets(root, &dir, &id, PackKind::Audio, &mut acc.assets) {
                    apply_audio_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
                } else {
                    acc.audio_packs.insert(id, *audio);
                }
            }
            Ok(_) => apply_audio_lkg(&dir_id, &rel, "expected owo.audio-pack.v1".into(), prev_lkg, &mut acc),
            Err(err) => apply_audio_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 5. `~/.owo/buddy/products/mux/` (biomes under `products/mux/biomes/<id>/` or `products/mux/<id>/`)
    for dir in list_nested_pack_dirs(&root.join("products").join("mux"), 2) {
        let rel = rel_display(root, &dir);
        let dir_id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        match validate_generic_pack_dir(&dir, PackKind::Biome) {
            Ok(PackManifest::Biome(biome)) => {
                let id = biome.id.clone();
                if let Err(err) = index_pack_dir_assets(root, &dir, &id, PackKind::Biome, &mut acc.assets) {
                    apply_biome_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc);
                } else {
                    // Register any inline props declared in biome.rooms.props as live prop FSMs.
                    if let Some(ref rooms) = biome.rooms {
                        if let Some(ref prop_refs) = rooms.props {
                            for pref in prop_refs {
                                if let owo_packs::PropRef::Inline(p) = pref {
                                    acc.props.entry(p.id.clone()).or_insert_with(|| (**p).clone());
                                }
                            }
                        }
                    }
                    acc.biomes.insert(id, *biome);
                }
            }
            Ok(_) => apply_biome_lkg(&dir_id, &rel, "expected owo.biome-pack.v1".into(), prev_lkg, &mut acc),
            Err(err) => apply_biome_lkg(&dir_id, &rel, err.to_string(), prev_lkg, &mut acc),
        }
    }

    acc.index_blake3 = compute_index_digest(&acc.assets);
    Ok(acc)
}

fn validate_generic_pack_dir(dir: &Path, expected_kind: PackKind) -> Result<PackManifest, BuddyError> {
    verify_all_pngs_in_dir(dir)?;
    let validated = load_pack(dir)?;
    if validated.kind != expected_kind {
        return Err(BuddyError::PackValidation(format!(
            "pack '{}' has kind {:?}, expected {:?}",
            dir.display(),
            validated.kind,
            expected_kind
        )));
    }
    Ok(validated.manifest)
}

fn verify_all_pngs_in_dir(dir: &Path) -> Result<(), BuddyError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| BuddyError::io(format!("read pack dir '{}'", dir.display()), err))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| BuddyError::io(format!("iterate pack dir '{}'", dir.display()), err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", path.display()), err))?;
        if meta.file_type().is_symlink() {
            return Err(BuddyError::SymlinkRefused(path));
        }
        if meta.is_dir() {
            verify_all_pngs_in_dir(&path)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("png") {
            let bytes = read_file_nofollow(&path, MAX_INDEXED_ASSET_BYTES)?;
            verify_png_complete(&bytes)?;
        }
    }
    Ok(())
}

fn apply_buddy_lkg(
    dir_id: &str,
    rel: &str,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel.to_owned(),
        reason,
    });
    if let Some(prev) = prev_lkg.buddies.get(dir_id) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
        acc.buddies.insert(prev.id.clone(), prev.clone());
        copy_prev_assets(&prev.id, PackKind::Buddy, prev_lkg, &mut acc.assets);
    }
}

fn apply_prop_lkg(
    dir_id: &str,
    rel: &str,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel.to_owned(),
        reason,
    });
    if let Some(prev) = prev_lkg.props.get(dir_id) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
        acc.props.insert(prev.id.clone(), prev.clone());
        copy_prev_assets(&prev.id, PackKind::Prop, prev_lkg, &mut acc.assets);
    }
}

fn apply_gear_lkg(
    dir_id: &str,
    rel: &str,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel.to_owned(),
        reason,
    });
    if let Some(prev) = prev_lkg.gear.get(dir_id) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
        acc.gear.insert(prev.id.clone(), prev.clone());
        copy_prev_assets(&prev.id, PackKind::Gear, prev_lkg, &mut acc.assets);
    }
}

fn apply_audio_lkg(
    dir_id: &str,
    rel: &str,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel.to_owned(),
        reason,
    });
    if let Some(prev) = prev_lkg.audio_packs.get(dir_id) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
        acc.audio_packs.insert(prev.id.clone(), prev.clone());
        copy_prev_assets(&prev.id, PackKind::Audio, prev_lkg, &mut acc.assets);
    }
}

fn apply_biome_lkg(
    dir_id: &str,
    rel: &str,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel.to_owned(),
        reason,
    });
    if let Some(prev) = prev_lkg.biomes.get(dir_id) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
        acc.biomes.insert(prev.id.clone(), prev.clone());
        copy_prev_assets(&prev.id, PackKind::Biome, prev_lkg, &mut acc.assets);
    }
}

fn copy_prev_assets(
    pack_id: &str,
    kind: PackKind,
    prev_lkg: &PackIndexSnapshot,
    dst: &mut BTreeMap<String, AssetIndexEntry>,
) {
    for (k, entry) in &prev_lkg.assets {
        if entry.pack_id == pack_id && entry.pack_kind == kind {
            dst.insert(k.clone(), entry.clone());
        }
    }
}

fn index_pack_dir_assets(
    buddy_root: &Path,
    dir: &Path,
    pack_id: &str,
    pack_kind: PackKind,
    assets: &mut BTreeMap<String, AssetIndexEntry>,
) -> Result<(), BuddyError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| BuddyError::io(format!("read dir '{}'", dir.display()), err))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", path.display()), err))?;
        if meta.file_type().is_symlink() {
            return Err(BuddyError::SymlinkRefused(path));
        }
        if meta.is_dir() {
            index_pack_dir_assets(buddy_root, &path, pack_id, pack_kind, assets)?;
        } else if meta.is_file() {
            let bytes = read_file_nofollow(&path, MAX_INDEXED_ASSET_BYTES)?;
            let rel_path = rel_display(buddy_root, &path);
            let digest = blake3_hex(&bytes);
            assets.insert(
                rel_path.clone(),
                AssetIndexEntry {
                    rel_path,
                    pack_id: pack_id.to_owned(),
                    pack_kind,
                    byte_len: bytes.len() as u64,
                    blake3: digest,
                },
            );
        }
    }
    Ok(())
}

fn compute_index_digest(assets: &BTreeMap<String, AssetIndexEntry>) -> String {
    let mut buf = Vec::new();
    for (rel, entry) in assets {
        buf.extend_from_slice(rel.as_bytes());
        buf.push(b':');
        buf.extend_from_slice(entry.blake3.as_bytes());
        buf.push(b'\n');
    }
    blake3_hex(&buf)
}

fn read_file_nofollow(path: &Path, max_bytes: usize) -> Result<Vec<u8>, BuddyError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                BuddyError::SymlinkRefused(path.to_path_buf())
            } else {
                BuddyError::io(format!("open '{}'", path.display()), err)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| BuddyError::io(format!("fstat '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(BuddyError::PackValidation(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if len > max_bytes {
        return Err(BuddyError::PackValidation(format!(
            "'{}' exceeds maximum indexed asset size {max_bytes}",
            path.display()
        )));
    }
    let mut buf = Vec::with_capacity(len);
    file.read_to_end(&mut buf)
        .map_err(|err| BuddyError::io(format!("read '{}'", path.display()), err))?;
    Ok(buf)
}

fn list_pack_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            fs::symlink_metadata(p)
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    dirs
}

fn list_nested_pack_dirs(parent: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_nested_pack_dirs(parent, max_depth, &mut out);
    out.sort();
    out
}

fn collect_nested_pack_dirs(parent: &Path, remaining_depth: usize, out: &mut Vec<PathBuf>) {
    if remaining_depth == 0 {
        return;
    }
    for dir in list_pack_dirs(parent) {
        if has_manifest_file(&dir) {
            out.push(dir);
        } else {
            collect_nested_pack_dirs(&dir, remaining_depth - 1, out);
        }
    }
}

fn has_manifest_file(dir: &Path) -> bool {
    const CANDIDATES: &[&str] = &[
        "biome.json",
        "buddy.json",
        "gear.json",
        "prop.json",
        "audio.json",
        "pack.json",
    ];
    CANDIDATES.iter().any(|name| dir.join(name).is_file())
}

fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}
