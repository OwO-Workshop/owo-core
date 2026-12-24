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

use owo_ctl::{Clock, FdPollerWaker};
use owo_packs::{
    AudioPack, BiomePack, BuddyPersonality, GearPack, PackKind, PackManifest, PropPack, PropRef,
    load_pack, parse_manifest_str, validate_png_bytes,
};
use serde::{Deserialize, Serialize};

use crate::error::BuddyError;
use crate::hash::blake3_hex;

/// Stage-1 burst coalesce window in milliseconds (`80 ms`).
pub const DEBOUNCE_STAGE1_MS: u64 = 80;

/// Stage-2 quiet stability window in milliseconds (`120 ms`).
pub const DEBOUNCE_STAGE2_MS: u64 = 120;

/// Minimum total debounce window (`80 ms + 120 ms = 200 ms`).
pub const DEBOUNCE_TOTAL_MS: u64 = DEBOUNCE_STAGE1_MS + DEBOUNCE_STAGE2_MS;

/// Maximum asset file size hashed into the BLAKE3 index (16 MiB).
const MAX_INDEXED_ASSET_BYTES: usize = 16 * 1024 * 1024;

/// Maximum JSON prop file size when resolving biome `rooms.props` file references (1 MiB).
const MAX_PROP_MANIFEST_BYTES: usize = 1024 * 1024;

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
    /// Maps relative pack directory -> `(PackKind, pack_id)` for exact LKG lookup.
    pub dir_to_pack: BTreeMap<String, (PackKind, String)>,
    /// Maps biome ID -> prop IDs contributed by that biome so biome LKG fallback restores them.
    pub biome_props: BTreeMap<String, Vec<PropPack>>,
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
            dir_to_pack: BTreeMap::new(),
            biome_props: BTreeMap::new(),
        }
    }
}

/// Abstract filesystem event source (`MacOsFsEventsSource` in production; [`ManualFsEventSource`]
/// in deterministic `Clock`-driven tests).
pub trait FsEventSource: Send {
    /// Returns paths reported changed since the last drain (non-blocking).
    fn drain_events(&mut self) -> Vec<PathBuf>;

    /// Attaches (or detaches) an [`FdPollerWaker`] woken when filesystem events arrive.
    fn set_waker(&mut self, _waker: Option<FdPollerWaker>) {}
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
    stream: std::ptr::NonNull<std::ffi::c_void>,
    queue: std::ptr::NonNull<std::ffi::c_void>,
    channel: Arc<FsEventChannel>,
}

#[cfg(target_os = "macos")]
// SAFETY: `FSEventStream` is pinned to its serial GCD queue and stopped/invalidated + barriered
// via `dispatch_sync_f` on `Drop`; `channel` is shared via `Arc<FsEventChannel>` with `Mutex`.
unsafe impl Send for MacOsFsEventsSource {}

#[cfg(target_os = "macos")]
struct FsEventChannel {
    root: PathBuf,
    events: Mutex<Vec<PathBuf>>,
    waker: Mutex<Option<FdPollerWaker>>,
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
        pub static kCFTypeArrayCallBacks: c_void;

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
        pub fn dispatch_sync_f(
            queue: DispatchQueueRef,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        pub fn dispatch_release(object: DispatchQueueRef);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn channel_retain(info: *const std::ffi::c_void) -> *const std::ffi::c_void {
    if !info.is_null() {
        // SAFETY: `info` was created by `Arc::into_raw` for `FsEventChannel`.
        unsafe { Arc::increment_strong_count(info.cast::<FsEventChannel>()) };
    }
    info
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn channel_release(info: *const std::ffi::c_void) {
    if !info.is_null() {
        // SAFETY: Matches `Arc::into_raw` / `channel_retain` strong count balance.
        let _ = unsafe { Arc::from_raw(info.cast::<FsEventChannel>()) };
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn noop_dispatch_barrier(_ctx: *mut std::ffi::c_void) {}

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
    // SAFETY: `FSEventStream` retains an `Arc<FsEventChannel>` via `channel_retain`/`channel_release`
    // for the entire callback lifetime.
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
    let pushed = !guard.is_empty();
    drop(guard);
    if pushed {
        if let Ok(wguard) = channel.waker.lock() {
            if let Some(ref waker) = *wguard {
                let _ = waker.wake();
            }
        }
    }
}

/// Returns the roots watched by `FSEvents` for a given `buddy_root`: `buddy_root` itself plus
/// sibling `$OWO_HOME/packs/biomes` when `buddy_root` is `$OWO_HOME/buddy`.
#[must_use]
pub fn watch_roots_for_buddy_root(buddy_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![buddy_root.to_path_buf()];
    if buddy_root.file_name().and_then(|s| s.to_str()) == Some("buddy") {
        if let Some(owo_home) = buddy_root.parent() {
            roots.push(owo_home.join("packs").join("biomes"));
        }
    }
    roots
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

#[cfg(target_os = "macos")]
impl MacOsFsEventsSource {
    /// Starts a real macOS `FSEvents` watcher rooted at `buddy_root` (and sibling
    /// `$OWO_HOME/packs/biomes` when `buddy_root` ends with `buddy`).
    pub fn start(buddy_root: &Path) -> Result<Self, BuddyError> {
        use std::ffi::CString;
        use std::ptr::{NonNull, null};

        let watch_roots = watch_roots_for_buddy_root(buddy_root);
        let mut root_strs = Vec::with_capacity(watch_roots.len());
        for wr in &watch_roots {
            let s = wr.to_str().ok_or_else(|| {
                BuddyError::InvalidParams(format!(
                    "watch root '{}' is not valid UTF-8 for FSEvents",
                    wr.display()
                ))
            })?;
            root_strs.push(s);
        }
        let channel = Arc::new(FsEventChannel {
            root: buddy_root.to_path_buf(),
            events: Mutex::new(Vec::new()),
            waker: Mutex::new(None),
        });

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

        let mut cf_strs: Vec<*const std::ffi::c_void> = Vec::with_capacity(root_strs.len());
        for s in root_strs {
            // SAFETY: `s` bytes are valid UTF-8 for the duration of `CFStringCreateWithBytes`.
            let cf_str = unsafe {
                fsevents_ffi::CFStringCreateWithBytes(
                    null(),
                    s.as_ptr(),
                    s.len() as std::ffi::c_long,
                    fsevents_ffi::CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            if cf_str.is_null() {
                // SAFETY: Release any already-allocated CFStrings and queue on error path.
                unsafe {
                    for prev in &cf_strs {
                        fsevents_ffi::CFRelease(*prev);
                    }
                    fsevents_ffi::dispatch_release(queue_nn.as_ptr());
                }
                return Err(BuddyError::Io {
                    context: "CFStringCreateWithBytes".into(),
                    source: std::io::Error::other("failed to allocate CFString for FSEvents"),
                });
            }
            cf_strs.push(cf_str);
        }

        // SAFETY: `cf_strs` holds valid `CFStringRef`s; `&kCFTypeArrayCallBacks` retains/releases CF objects.
        let cf_arr = unsafe {
            fsevents_ffi::CFArrayCreate(
                null(),
                cf_strs.as_ptr(),
                cf_strs.len() as std::ffi::c_long,
                &raw const fsevents_ffi::kCFTypeArrayCallBacks,
            )
        };
        if cf_arr.is_null() {
            // SAFETY: Cleaning up `cf_strs` and `queue_nn` on error path.
            unsafe {
                for s in &cf_strs {
                    fsevents_ffi::CFRelease(*s);
                }
                fsevents_ffi::dispatch_release(queue_nn.as_ptr());
            }
            return Err(BuddyError::Io {
                context: "CFArrayCreate".into(),
                source: std::io::Error::other("failed to allocate CFArray for FSEvents"),
            });
        }

        // Transfer one `Arc` strong reference into `FSEventStreamContext.info`; `FSEventStreamCreate`
        // calls `channel_retain` (+1) if it succeeds, so we always balance the seed reference right
        // after `FSEventStreamCreate`.
        let info_ptr = Arc::into_raw(Arc::clone(&channel)).cast_mut().cast();
        let mut ctx = fsevents_ffi::FSEventStreamContext {
            version: 0,
            info: info_ptr,
            retain: Some(channel_retain),
            release: Some(channel_release),
            copy_description: None,
        };
        let latency_secs = (DEBOUNCE_STAGE1_MS as f64) / 1000.0;
        // SAFETY: `ctx`, `cf_arr`, and `fsevents_callback` are valid; `FSEventStreamCreate` copies
        // `ctx` and invokes `channel_retain` when returning a non-null stream.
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
        // SAFETY: Drop the seed strong reference we passed via `Arc::into_raw`; the stream owns
        // its own retained reference (released by `channel_release` on `FSEventStreamRelease`).
        unsafe {
            let _ = Arc::from_raw(info_ptr.cast::<FsEventChannel>());
            fsevents_ffi::CFRelease(cf_arr);
            for s in &cf_strs {
                fsevents_ffi::CFRelease(*s);
            }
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
            stream: stream_nn,
            queue: queue_nn,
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

    fn set_waker(&mut self, waker: Option<FdPollerWaker>) {
        if let Ok(mut guard) = self.channel.waker.lock() {
            *guard = waker;
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacOsFsEventsSource {
    fn drop(&mut self) {
        // SAFETY: Stop and invalidate stream, barrier on the serial GCD queue so any already-
        // dequeued callback finishes cleanly, then release the stream and queue.
        unsafe {
            fsevents_ffi::FSEventStreamStop(self.stream.as_ptr());
            fsevents_ffi::FSEventStreamInvalidate(self.stream.as_ptr());
            fsevents_ffi::dispatch_sync_f(
                self.queue.as_ptr(),
                std::ptr::null_mut(),
                noop_dispatch_barrier,
            );
            fsevents_ffi::FSEventStreamRelease(self.stream.as_ptr());
            fsevents_ffi::dispatch_release(self.queue.as_ptr());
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
    dir_fingerprints: BTreeMap<String, String>,
    last_scan_revalidated_packs: usize,
    models_fingerprint: String,
    models_changed: bool,
}

impl PackWatcher {
    /// Constructs a [`PackWatcher`] with an explicit [`FsEventSource`] and [`Clock`].
    pub fn with_source(
        buddy_root: PathBuf,
        clock: Arc<dyn Clock + Send + Sync>,
        source: Box<dyn FsEventSource>,
    ) -> Result<Self, BuddyError> {
        let initial_models_fp = scan_models_fingerprint(&buddy_root);
        let mut watcher = Self {
            buddy_root,
            clock,
            source,
            debouncer: TwoStageDebouncer::default(),
            lkg: PackIndexSnapshot::default(),
            lkg_fallback_count: 0,
            dir_fingerprints: BTreeMap::new(),
            last_scan_revalidated_packs: 0,
            models_fingerprint: initial_models_fp,
            models_changed: false,
        };
        let _ = watcher.force_rescan()?;
        watcher.models_changed = false;
        Ok(watcher)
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
    pub const fn last_scan_revalidated_packs(&self) -> usize {
        self.last_scan_revalidated_packs
    }

    /// Attaches (or detaches) an [`FdPollerWaker`] notified when FSEvents delivers paths.
    pub fn set_event_waker(&mut self, waker: Option<FdPollerWaker>) {
        self.source.set_waker(waker);
    }

    #[must_use]
    pub const fn debounce_pending(&self) -> bool {
        self.debouncer.is_pending()
    }

    /// Returns `true` (and clears the flag) if `<buddy_root>/models/` changed since the last check.
    pub fn take_models_changed(&mut self) -> bool {
        std::mem::take(&mut self.models_changed)
    }

    /// Drains pending filesystem events (ignoring `buddy.db*`, `db-versions.json`, `*.tmp`, and
    /// `*.bak` so SQLite writes never self-trigger rescans) and runs an atomic rescan once the
    /// `80 ms + 120 ms` debounce window completes.
    pub fn poll(&mut self) -> Result<Option<u64>, BuddyError> {
        let now_ms = self.clock.now_ms();
        let events = self.source.drain_events();
        if events.iter().any(|p| is_pack_watch_path(&self.buddy_root, p)) {
            self.debouncer.record_event(now_ms);
        }
        if self.debouncer.poll_ready(now_ms) {
            return self.force_rescan();
        }
        Ok(None)
    }

    /// Immediately scans `~/.owo/buddy/`, validates every pack fail-closed (PNG `IEND`, strictly
    /// 1-file `buddy.json` with `voice_prompt <= 280` chars, zero symlinks/remote URLs), preserves
    /// LKG entries for any invalid pack update, checks `<buddy_root>/models/` metadata for hot model
    /// availability updates, and bumps `pack_rev` monotonically when valid pack content changes.
    pub fn force_rescan(&mut self) -> Result<Option<u64>, BuddyError> {
        let next_models_fp = scan_models_fingerprint(&self.buddy_root);
        if next_models_fp != self.models_fingerprint {
            self.models_fingerprint = next_models_fp;
            self.models_changed = true;
        }

        let scan = scan_buddy_root(&self.buddy_root, &self.lkg, &self.dir_fingerprints)?;
        self.dir_fingerprints = scan.dir_fingerprints;
        self.last_scan_revalidated_packs = scan.revalidated_packs;
        if scan.lkg_fallbacks > 0 {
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
                dir_to_pack: scan.dir_to_pack,
                biome_props: scan.biome_props,
            };
            Ok(Some(next_rev))
        } else {
            self.lkg.notices = scan.notices;
            Ok(None)
        }
    }
}

/// Returns `true` iff `path` targets a watched buddy subtree (`global/`, `products/`, or `models/`)
/// and is not a SQLite database, WAL/SHM sidecar, version ledger, backup, or atomic temp file.
#[must_use]
pub fn is_pack_watch_path(buddy_root: &Path, path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name == "buddy.db"
            || name.starts_with("buddy.db-")
            || name.starts_with("buddy.db.")
            || name == "db-versions.json"
            || name.ends_with(".tmp")
            || name.ends_with(".bak")
        {
            return false;
        }
    }
    if let Ok(rel) = path.strip_prefix(buddy_root) {
        let first = rel.components().next().and_then(|c| c.as_os_str().to_str());
        return matches!(first, Some("global" | "products" | "models") | None);
    }
    true
}

/// Returns `true` iff `path` targets a non-temp entry inside `<buddy_root>/models/`.
#[must_use]
pub fn is_model_watch_path(buddy_root: &Path, path: &Path) -> bool {
    if !is_pack_watch_path(buddy_root, path) {
        return false;
    }
    path.strip_prefix(buddy_root)
        .ok()
        .and_then(|rel| rel.components().next())
        .and_then(|c| c.as_os_str().to_str())
        == Some("models")
}

/// Computes a fast metadata-only fingerprint of `<buddy_root>/models/` (no multi-GB file reads).
fn scan_models_fingerprint(buddy_root: &Path) -> String {
    let models_dir = buddy_root.join(crate::llm_worker::MODELS_SUBDIR);
    let Ok(rd) = fs::read_dir(&models_dir) else {
        return String::new();
    };
    let mut rows = Vec::new();
    for entry_res in rd.flatten() {
        let Ok(name) = entry_res.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name.ends_with(".tmp") || name.ends_with(".bak") {
            continue;
        }
        let path = entry_res.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            rows.push(format!(
                "{name}:{}:{}:{mtime_ns}",
                meta.file_type().is_symlink(),
                meta.len()
            ));
        }
    }
    rows.sort();
    blake3_hex(rows.join("\n").as_bytes())
}

struct ScanAccumulator {
    buddies: BTreeMap<String, BuddyPersonality>,
    props: BTreeMap<String, PropPack>,
    biomes: BTreeMap<String, BiomePack>,
    gear: BTreeMap<String, GearPack>,
    audio_packs: BTreeMap<String, AudioPack>,
    assets: BTreeMap<String, AssetIndexEntry>,
    notices: Vec<PackValidationNotice>,
    dir_to_pack: BTreeMap<String, (PackKind, String)>,
    biome_props: BTreeMap<String, Vec<PropPack>>,
    dir_fingerprints: BTreeMap<String, String>,
    revalidated_packs: usize,
    lkg_fallbacks: u64,
    index_blake3: String,
}

/// Computes a fast metadata-only fingerprint of a pack directory tree (zero file reads or PNG
/// decodes) so unchanged packs can be reused from `prev_lkg` during `force_rescan`.
fn scan_pack_dir_fingerprint(dir: &Path) -> Result<String, BuddyError> {
    let mut rows = Vec::new();
    collect_pack_dir_fingerprint_rows(dir, dir, &mut rows)?;
    rows.sort();
    Ok(blake3_hex(rows.join("\n").as_bytes()))
}

fn collect_pack_dir_fingerprint_rows(
    base: &Path,
    dir: &Path,
    rows: &mut Vec<String>,
) -> Result<(), BuddyError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| BuddyError::io(format!("read dir '{}'", dir.display()), err))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| BuddyError::io(format!("iterate dir '{}'", dir.display()), err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", path.display()), err))?;
        let rel = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let kind = if meta.file_type().is_symlink() {
            "l"
        } else if meta.is_dir() {
            "d"
        } else if meta.is_file() {
            "f"
        } else {
            "o"
        };
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        #[cfg(unix)]
        let unix_extra = {
            use std::os::unix::fs::MetadataExt;
            format!(":{}:{}:{}", meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let unix_extra = String::new();
        rows.push(format!("{rel}:{kind}:{}:{mtime_ns}{unix_extra}", meta.len()));
        if meta.is_dir() && !meta.file_type().is_symlink() {
            collect_pack_dir_fingerprint_rows(base, &path, rows)?;
        }
    }
    Ok(())
}

/// Validates PNG bytes fail-closed (signature, CRC32, `IHDR`, `IDAT`, terminating `IEND`, and
/// `<= 16 MiB` decoded RGBA) via `owo-packs`.
pub fn verify_png_complete(bytes: &[u8]) -> Result<(), BuddyError> {
    let _ = validate_png_bytes(bytes)?;
    Ok(())
}

/// Enforces strictly 1-file `buddy.json` isolation inside `<buddy_id>/`:
/// - `buddy.json` must be the ONLY `.json` manifest in the directory (case-insensitive on APFS)
/// - Zero subdirectories (no overlay folders)
/// - Zero non-UTF-8 filenames, zero symlinks, zero cross-buddy references
/// - `buddy.id` matches directory basename and `voice_prompt <= 280` chars via `owo-packs`
pub fn validate_single_file_buddy_dir(dir: &Path) -> Result<BuddyPersonality, BuddyError> {
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            BuddyError::PackValidation(format!(
                "buddy directory '{}' has non-UTF-8 name",
                dir.display()
            ))
        })?;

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
        let name = entry.file_name().into_string().map_err(|_| {
            BuddyError::PackValidation(format!(
                "buddy directory '{}' contains non-UTF-8 filename",
                dir.display()
            ))
        })?;
        if has_ext_ignore_ascii_case(&path, "json") {
            json_files.push(name);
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
    if buddy.id != dir_name {
        return Err(BuddyError::PackValidation(format!(
            "buddy id '{}' must match directory name '{dir_name}'",
            buddy.id
        )));
    }
    if buddy.sprite.sheet_path.contains('/') || buddy.sprite.sheet_path.contains("..") {
        return Err(BuddyError::PackValidation(format!(
            "buddy '{}' sprite.sheet_path '{}' must be local single-directory PNG",
            buddy.id, buddy.sprite.sheet_path
        )));
    }
    Ok(*buddy)
}

fn scan_buddy_root(
    root: &Path,
    prev_lkg: &PackIndexSnapshot,
    prev_fingerprints: &BTreeMap<String, String>,
) -> Result<ScanAccumulator, BuddyError> {
    let mut acc = ScanAccumulator {
        buddies: BTreeMap::new(),
        props: BTreeMap::new(),
        biomes: BTreeMap::new(),
        gear: BTreeMap::new(),
        audio_packs: BTreeMap::new(),
        assets: BTreeMap::new(),
        notices: Vec::new(),
        dir_to_pack: BTreeMap::new(),
        biome_props: BTreeMap::new(),
        dir_fingerprints: BTreeMap::new(),
        revalidated_packs: 0,
        lkg_fallbacks: 0,
        index_blake3: String::new(),
    };

    if !root.exists() {
        acc.index_blake3 = compute_index_digest(&acc.assets);
        return Ok(acc);
    }

    // 1. `~/.owo/buddy/global/buddies/<id>/` (strictly 1-file buddy.json + local PNG)
    for dir in list_pack_dirs(&root.join("global").join("buddies"))? {
        let rel = rel_display(root, &dir);
        let fp = scan_pack_dir_fingerprint(&dir).ok();
        if let Some(ref fp_val) = fp {
            if prev_fingerprints.get(&rel) == Some(fp_val)
                && reuse_cached_pack(&rel, PackKind::Buddy, prev_lkg, &mut acc)
            {
                acc.dir_fingerprints.insert(rel, fp_val.clone());
                continue;
            }
        }
        acc.revalidated_packs = acc.revalidated_packs.saturating_add(1);
        let result = validate_single_file_buddy_dir(&dir).and_then(|buddy| {
            let staged = stage_pack_dir_assets(root, &dir, &buddy.id, PackKind::Buddy)?;
            Ok((buddy, staged))
        });
        match result {
            Ok((buddy, staged)) => {
                let id = buddy.id.clone();
                acc.assets.extend(staged);
                acc.dir_to_pack.insert(rel.clone(), (PackKind::Buddy, id.clone()));
                if let Some(fp_val) = fp {
                    acc.dir_fingerprints.insert(rel, fp_val);
                }
                acc.buddies.insert(id, buddy);
            }
            Err(err) => apply_lkg_fallback(&rel, PackKind::Buddy, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 2. `~/.owo/buddy/global/props/<id>/`
    for dir in list_pack_dirs(&root.join("global").join("props"))? {
        let rel = rel_display(root, &dir);
        let fp = scan_pack_dir_fingerprint(&dir).ok();
        if let Some(ref fp_val) = fp {
            if prev_fingerprints.get(&rel) == Some(fp_val)
                && reuse_cached_pack(&rel, PackKind::Prop, prev_lkg, &mut acc)
            {
                acc.dir_fingerprints.insert(rel, fp_val.clone());
                continue;
            }
        }
        acc.revalidated_packs = acc.revalidated_packs.saturating_add(1);
        let result = validate_generic_pack_dir(&dir, PackKind::Prop).and_then(|manifest| {
            let PackManifest::Prop(prop) = manifest else {
                return Err(BuddyError::PackValidation("expected owo.prop-pack.v1".into()));
            };
            let staged = stage_pack_dir_assets(root, &dir, &prop.id, PackKind::Prop)?;
            Ok((*prop, staged))
        });
        match result {
            Ok((prop, staged)) => {
                let id = prop.id.clone();
                acc.assets.extend(staged);
                acc.dir_to_pack.insert(rel.clone(), (PackKind::Prop, id.clone()));
                if let Some(fp_val) = fp {
                    acc.dir_fingerprints.insert(rel, fp_val);
                }
                acc.props.insert(id, prop);
            }
            Err(err) => apply_lkg_fallback(&rel, PackKind::Prop, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 3. `~/.owo/buddy/global/gear/` (`<id>/` or `<slot>/<id>/`)
    for dir in list_nested_pack_dirs(&root.join("global").join("gear"), 2)? {
        let rel = rel_display(root, &dir);
        let fp = scan_pack_dir_fingerprint(&dir).ok();
        if let Some(ref fp_val) = fp {
            if prev_fingerprints.get(&rel) == Some(fp_val)
                && reuse_cached_pack(&rel, PackKind::Gear, prev_lkg, &mut acc)
            {
                acc.dir_fingerprints.insert(rel, fp_val.clone());
                continue;
            }
        }
        acc.revalidated_packs = acc.revalidated_packs.saturating_add(1);
        let result = validate_generic_pack_dir(&dir, PackKind::Gear).and_then(|manifest| {
            let PackManifest::Gear(gear) = manifest else {
                return Err(BuddyError::PackValidation("expected owo.gear-pack.v1".into()));
            };
            let staged = stage_pack_dir_assets(root, &dir, &gear.id, PackKind::Gear)?;
            Ok((*gear, staged))
        });
        match result {
            Ok((gear, staged)) => {
                let id = gear.id.clone();
                acc.assets.extend(staged);
                acc.dir_to_pack.insert(rel.clone(), (PackKind::Gear, id.clone()));
                if let Some(fp_val) = fp {
                    acc.dir_fingerprints.insert(rel, fp_val);
                }
                acc.gear.insert(id, gear);
            }
            Err(err) => apply_lkg_fallback(&rel, PackKind::Gear, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 4. `~/.owo/buddy/global/audio/<id>/`
    for dir in list_pack_dirs(&root.join("global").join("audio"))? {
        let rel = rel_display(root, &dir);
        let fp = scan_pack_dir_fingerprint(&dir).ok();
        if let Some(ref fp_val) = fp {
            if prev_fingerprints.get(&rel) == Some(fp_val)
                && reuse_cached_pack(&rel, PackKind::Audio, prev_lkg, &mut acc)
            {
                acc.dir_fingerprints.insert(rel, fp_val.clone());
                continue;
            }
        }
        acc.revalidated_packs = acc.revalidated_packs.saturating_add(1);
        let result = validate_generic_pack_dir(&dir, PackKind::Audio).and_then(|manifest| {
            let PackManifest::Audio(audio) = manifest else {
                return Err(BuddyError::PackValidation("expected owo.audio-pack.v1".into()));
            };
            let staged = stage_pack_dir_assets(root, &dir, &audio.id, PackKind::Audio)?;
            Ok((*audio, staged))
        });
        match result {
            Ok((audio, staged)) => {
                let id = audio.id.clone();
                acc.assets.extend(staged);
                acc.dir_to_pack.insert(rel.clone(), (PackKind::Audio, id.clone()));
                if let Some(fp_val) = fp {
                    acc.dir_fingerprints.insert(rel, fp_val);
                }
                acc.audio_packs.insert(id, audio);
            }
            Err(err) => apply_lkg_fallback(&rel, PackKind::Audio, err.to_string(), prev_lkg, &mut acc),
        }
    }

    // 5. `~/.owo/buddy/products/mux/` (biomes under `products/mux/biomes/<id>/` or `products/mux/<id>/`)
    //    and sibling `$OWO_HOME/packs/biomes/<id>/` when `root` is `$OWO_HOME/buddy`.
    let mut biome_dirs = list_nested_pack_dirs(&root.join("products").join("mux"), 2)?;
    if root.file_name().and_then(|s| s.to_str()) == Some("buddy") {
        if let Some(owo_home) = root.parent() {
            let packs_dir = owo_home.join("packs");
            let shared_biomes = packs_dir.join("biomes");
            if is_non_symlink_dir(&packs_dir) && is_non_symlink_dir(&shared_biomes) {
                biome_dirs.extend(list_nested_pack_dirs(&shared_biomes, 1)?);
            }
        }
    }
    for dir in biome_dirs {
        let rel = rel_display(root, &dir);
        let fp = scan_pack_dir_fingerprint(&dir).ok();
        if let Some(ref fp_val) = fp {
            if prev_fingerprints.get(&rel) == Some(fp_val)
                && reuse_cached_pack(&rel, PackKind::Biome, prev_lkg, &mut acc)
            {
                acc.dir_fingerprints.insert(rel, fp_val.clone());
                continue;
            }
        }
        acc.revalidated_packs = acc.revalidated_packs.saturating_add(1);
        let result = validate_generic_pack_dir(&dir, PackKind::Biome).and_then(|manifest| {
            let PackManifest::Biome(biome) = manifest else {
                return Err(BuddyError::PackValidation(
                    "expected owo.biome-pack.v1 or owo.biome-pack.v2".into(),
                ));
            };
            let staged = stage_pack_dir_assets(root, &dir, &biome.id, PackKind::Biome)?;
            let loaded_props = extract_biome_props(&dir, &biome)?;
            Ok((*biome, staged, loaded_props))
        });
        match result {
            Ok((biome, staged, loaded_props)) => {
                let id = biome.id.clone();
                acc.assets.extend(staged);
                for p in &loaded_props {
                    acc.props.entry(p.id.clone()).or_insert_with(|| p.clone());
                }
                if !loaded_props.is_empty() {
                    acc.biome_props.insert(id.clone(), loaded_props);
                }
                acc.dir_to_pack.insert(rel.clone(), (PackKind::Biome, id.clone()));
                if let Some(fp_val) = fp {
                    acc.dir_fingerprints.insert(rel, fp_val);
                }
                acc.biomes.insert(id, biome);
            }
            Err(err) => apply_lkg_fallback(&rel, PackKind::Biome, err.to_string(), prev_lkg, &mut acc),
        }
    }

    acc.index_blake3 = compute_index_digest(&acc.assets);
    Ok(acc)
}

fn validate_generic_pack_dir(dir: &Path, expected_kind: PackKind) -> Result<PackManifest, BuddyError> {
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

fn extract_biome_props(dir: &Path, biome: &BiomePack) -> Result<Vec<PropPack>, BuddyError> {
    let mut out = Vec::new();
    let Some(ref rooms) = biome.rooms else {
        return Ok(out);
    };
    let Some(ref prop_refs) = rooms.props else {
        return Ok(out);
    };
    for pref in prop_refs {
        match pref {
            PropRef::Inline(p) => out.push((**p).clone()),
            PropRef::Path(rel) => {
                let bytes = read_file_nofollow(&dir.join(rel), MAX_PROP_MANIFEST_BYTES)?;
                let text = String::from_utf8(bytes).map_err(|err| {
                    BuddyError::PackValidation(format!("prop '{rel}' is not valid UTF-8: {err}"))
                })?;
                if let PackManifest::Prop(p) = parse_manifest_str(&text, false)? {
                    out.push(*p);
                }
            }
        }
    }
    Ok(out)
}

/// Copies a previously validated pack, its BLAKE3 assets, and (for biomes) its embedded props
/// from `prev_lkg` into `acc`. Returns `true` if the entry existed and matched `expected_kind`.
fn reuse_cached_pack(
    rel_dir: &str,
    expected_kind: PackKind,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) -> bool {
    let Some((prev_kind, pack_id)) = prev_lkg.dir_to_pack.get(rel_dir) else {
        return false;
    };
    if *prev_kind != expected_kind {
        return false;
    }

    let restored = match expected_kind {
        PackKind::Buddy => prev_lkg.buddies.get(pack_id).map(|v| {
            acc.buddies.insert(v.id.clone(), v.clone());
        }),
        PackKind::Prop => prev_lkg.props.get(pack_id).map(|v| {
            acc.props.insert(v.id.clone(), v.clone());
        }),
        PackKind::Gear => prev_lkg.gear.get(pack_id).map(|v| {
            acc.gear.insert(v.id.clone(), v.clone());
        }),
        PackKind::Audio => prev_lkg.audio_packs.get(pack_id).map(|v| {
            acc.audio_packs.insert(v.id.clone(), v.clone());
        }),
        PackKind::Biome => prev_lkg.biomes.get(pack_id).map(|v| {
            acc.biomes.insert(v.id.clone(), v.clone());
            if let Some(bprops) = prev_lkg.biome_props.get(pack_id) {
                for p in bprops {
                    acc.props.entry(p.id.clone()).or_insert_with(|| p.clone());
                }
                acc.biome_props.insert(pack_id.clone(), bprops.clone());
            }
        }),
        PackKind::Sprite | PackKind::Skin => None,
    };

    if restored.is_some() {
        acc.dir_to_pack
            .insert(rel_dir.to_owned(), (expected_kind, pack_id.clone()));
        for (k, entry) in &prev_lkg.assets {
            if entry.pack_id == *pack_id && entry.pack_kind == expected_kind {
                acc.assets.insert(k.clone(), entry.clone());
            }
        }
        true
    } else {
        false
    }
}

/// Restores the last-known-good pack, its BLAKE3 assets, and (for biomes) its embedded props
/// whenever an on-disk pack edit fails fail-closed validation.
fn apply_lkg_fallback(
    rel_dir: &str,
    expected_kind: PackKind,
    reason: String,
    prev_lkg: &PackIndexSnapshot,
    acc: &mut ScanAccumulator,
) {
    acc.notices.push(PackValidationNotice {
        pack_rel_dir: rel_dir.to_owned(),
        reason,
    });
    if reuse_cached_pack(rel_dir, expected_kind, prev_lkg, acc) {
        acc.lkg_fallbacks = acc.lkg_fallbacks.saturating_add(1);
    }
}

/// Validates every PNG (including unreferenced ones, case-insensitively) and computes BLAKE3
/// digests in a single atomic staging pass. Never mutates `acc.assets` on error.
fn stage_pack_dir_assets(
    buddy_root: &Path,
    dir: &Path,
    pack_id: &str,
    pack_kind: PackKind,
) -> Result<BTreeMap<String, AssetIndexEntry>, BuddyError> {
    let mut staged = BTreeMap::new();
    stage_pack_dir_assets_rec(buddy_root, dir, pack_id, pack_kind, &mut staged)?;
    Ok(staged)
}

fn stage_pack_dir_assets_rec(
    buddy_root: &Path,
    dir: &Path,
    pack_id: &str,
    pack_kind: PackKind,
    staged: &mut BTreeMap<String, AssetIndexEntry>,
) -> Result<(), BuddyError> {
    let mut entries = Vec::new();
    for entry_res in fs::read_dir(dir)
        .map_err(|err| BuddyError::io(format!("read dir '{}'", dir.display()), err))?
    {
        let entry = entry_res
            .map_err(|err| BuddyError::io(format!("iterate dir '{}'", dir.display()), err))?;
        entries.push(entry.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", path.display()), err))?;
        if meta.file_type().is_symlink() {
            return Err(BuddyError::SymlinkRefused(path));
        }
        if meta.is_dir() {
            stage_pack_dir_assets_rec(buddy_root, &path, pack_id, pack_kind, staged)?;
        } else if meta.is_file() {
            let bytes = read_file_nofollow(&path, MAX_INDEXED_ASSET_BYTES)?;
            if has_ext_ignore_ascii_case(&path, "png") {
                verify_png_complete(&bytes)?;
            }
            let rel_path = rel_display(buddy_root, &path);
            let digest = blake3_hex(&bytes);
            staged.insert(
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
    let file = OpenOptions::new()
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
    let meta_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if meta_len > max_bytes {
        return Err(BuddyError::PackValidation(format!(
            "'{}' exceeds maximum indexed asset size {max_bytes}",
            path.display()
        )));
    }
    // Bound reads strictly to `max_bytes + 1` to defend against TOCTOU concurrent file growth.
    let mut buf = Vec::with_capacity(meta_len);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| BuddyError::io(format!("read '{}'", path.display()), err))?;
    if buf.len() > max_bytes {
        return Err(BuddyError::PackValidation(format!(
            "'{}' grew past maximum indexed asset size {max_bytes}",
            path.display()
        )));
    }
    Ok(buf)
}

fn list_pack_dirs(parent: &Path) -> Result<Vec<PathBuf>, BuddyError> {
    let rd = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(BuddyError::io(format!("read dir '{}'", parent.display()), err)),
    };
    let mut dirs = Vec::new();
    for entry_res in rd {
        let entry = entry_res
            .map_err(|err| BuddyError::io(format!("iterate dir '{}'", parent.display()), err))?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p)
            .map_err(|err| BuddyError::io(format!("lstat '{}'", p.display()), err))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            dirs.push(p);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn list_nested_pack_dirs(parent: &Path, max_depth: usize) -> Result<Vec<PathBuf>, BuddyError> {
    let mut out = Vec::new();
    collect_nested_pack_dirs(parent, max_depth, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_nested_pack_dirs(
    parent: &Path,
    remaining_depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), BuddyError> {
    if remaining_depth == 0 {
        return Ok(());
    }
    for dir in list_pack_dirs(parent)? {
        if has_manifest_file(&dir) {
            out.push(dir);
        } else {
            collect_nested_pack_dirs(&dir, remaining_depth - 1, out)?;
        }
    }
    Ok(())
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

fn has_ext_ignore_ascii_case(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn rel_display(root: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(root) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if root.file_name().and_then(|s| s.to_str()) == Some("buddy") {
        if let Some(owo_home) = root.parent() {
            if let Ok(rel) = path.strip_prefix(owo_home) {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
    }
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn watcher_includes_shared_biomes_and_rejects_symlinked_packs_dir() {
        let base = std::env::temp_dir().join(format!(
            "owo-buddyd-watcher-symlink-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let buddy_root = base.join("buddy");
        let outside = base.join("outside-biomes");
        let packs_dir = base.join("packs");
        let _ = fs::create_dir_all(&buddy_root);
        let _ = fs::create_dir_all(&outside);
        let _ = fs::create_dir_all(&packs_dir);

        let watch_roots = watch_roots_for_buddy_root(&buddy_root);
        assert_eq!(watch_roots.len(), 2);
        assert_eq!(watch_roots[1], base.join("packs").join("biomes"));

        // rel_display normalizes sibling packs/biomes paths without leaking absolute paths.
        let sample_biome = base.join("packs").join("biomes").join("space");
        assert_eq!(rel_display(&buddy_root, &sample_biome), "packs/biomes/space");

        // Symlinked $OWO_HOME/packs/biomes must be rejected fail-closed.
        let link_biomes = packs_dir.join("biomes");
        let _ = symlink(&outside, &link_biomes);
        assert!(!is_non_symlink_dir(&link_biomes));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn force_rescan_skips_unchanged_packs_and_revalidates_on_change() -> Result<(), BuddyError> {
        struct TestClock;
        impl Clock for TestClock {
            fn now_ms(&self) -> u64 {
                10_000
            }

            fn sleep(&self, _: std::time::Duration) {}
        }

        let base = std::env::temp_dir().join(format!(
            "owo-buddyd-watcher-incremental-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let buddy_root = base.join("buddy");
        let pincer_dir = buddy_root.join("global").join("buddies").join("pincer");
        fs::create_dir_all(&pincer_dir)
            .map_err(|err| BuddyError::io("create pincer dir", err))?;

        let spec_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("spec")
            .join("buddies")
            .join("pincer");
        fs::copy(spec_dir.join("buddy.json"), pincer_dir.join("buddy.json"))
            .map_err(|err| BuddyError::io("copy buddy.json", err))?;
        fs::copy(spec_dir.join("sheet.png"), pincer_dir.join("sheet.png"))
            .map_err(|err| BuddyError::io("copy sheet.png", err))?;

        let mut watcher = PackWatcher::with_source(
            buddy_root.clone(),
            Arc::new(TestClock),
            Box::new(ManualFsEventSource::default()),
        )?;
        assert_eq!(watcher.pack_rev(), 1);
        assert_eq!(watcher.last_scan_revalidated_packs(), 1);
        assert!(watcher.snapshot().buddies.contains_key("pincer"));

        // 1. Unchanged rescan skips re-decoding and completes well under 100 ms.
        let started = std::time::Instant::now();
        let bumped = watcher.force_rescan()?;
        let elapsed = started.elapsed();
        assert!(bumped.is_none());
        assert_eq!(watcher.last_scan_revalidated_packs(), 0);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "no-op force_rescan took {elapsed:?} (budget < 100 ms)"
        );

        // 2. Modifying a pack file invalidates only that pack and bumps pack_rev.
        let orig_json = fs::read_to_string(pincer_dir.join("buddy.json"))
            .map_err(|err| BuddyError::io("read buddy.json", err))?;
        let mut parsed: serde_json::Value = serde_json::from_str(&orig_json)
            .map_err(|err| BuddyError::json("parse buddy.json", err))?;
        if let Some(obj) = parsed.as_object_mut() {
            obj.insert("voice_prompt".into(), serde_json::Value::String("Snappy!".into()));
        }
        let updated_json = serde_json::to_string_pretty(&parsed)
            .map_err(|err| BuddyError::json("serialize buddy.json", err))?;
        fs::write(pincer_dir.join("buddy.json"), updated_json)
            .map_err(|err| BuddyError::io("write updated buddy.json", err))?;

        let bumped = watcher.force_rescan()?;
        assert_eq!(bumped, Some(2));
        assert_eq!(watcher.last_scan_revalidated_packs(), 1);
        assert_eq!(
            watcher
                .snapshot()
                .buddies
                .get("pincer")
                .and_then(|b| b.voice_prompt.as_deref()),
            Some("Snappy!")
        );

        // 3. Invalid pack is NOT cached and keeps emitting notices on subsequent rescans.
        fs::write(pincer_dir.join("buddy.json"), "{invalid json")
            .map_err(|err| BuddyError::io("write corrupt buddy.json", err))?;
        let bumped = watcher.force_rescan()?;
        assert!(bumped.is_none());
        assert_eq!(watcher.last_scan_revalidated_packs(), 1);
        assert_eq!(watcher.lkg_fallback_count(), 1);
        assert!(!watcher.snapshot().notices.is_empty());

        let bumped = watcher.force_rescan()?;
        assert!(bumped.is_none());
        assert_eq!(watcher.last_scan_revalidated_packs(), 1);
        assert_eq!(watcher.lkg_fallback_count(), 2);

        // 4. Deleting the pack directory removes it and bumps pack_rev.
        fs::remove_dir_all(&pincer_dir)
            .map_err(|err| BuddyError::io("remove pincer dir", err))?;
        let bumped = watcher.force_rescan()?;
        assert_eq!(bumped, Some(3));
        assert!(watcher.snapshot().buddies.is_empty());

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
