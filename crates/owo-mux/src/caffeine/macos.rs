//! IOKit owns the assertion on behalf of this PID, including cleanup on process death.
use std::ffi::{c_char, c_void, CStr};
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::Mutex;

static KEEP_AWAKE_LEASE: Mutex<Option<File>> = Mutex::new(None);

fn keep_awake_lock_path() -> PathBuf {
    let home = std::env::var_os("OWO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".owo")))
        .unwrap_or_else(|| PathBuf::from(".owo"));
    home.join("host").join("keep-awake.lock")
}

fn acquire_keep_awake_lease() -> Result<(), String> {
    let mut slot = KEEP_AWAKE_LEASE
        .lock()
        .map_err(|_| "keep-awake lease lock poisoned".to_string())?;
    if slot.is_some() {
        return Ok(());
    }
    let path = keep_awake_lock_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("keep-awake lease dir: {err}"))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|err| format!("keep-awake lease open: {err}"))?;
    // SAFETY: exclusive non-blocking flock on the host keep-awake lease file.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err("keep-awake lease held by another owner".into());
    }
    *slot = Some(file);
    Ok(())
}

fn release_keep_awake_lease() {
    if let Ok(mut slot) = KEEP_AWAKE_LEASE.lock() {
        if let Some(file) = slot.take() {
            // SAFETY: unlock the advisory flock held by this process.
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

type CFRef = *const c_void;
const UTF8: u32 = 0x0800_0100;
const LEVEL_ON: u32 = 255;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(allocator: CFRef, string: *const c_char, encoding: u32) -> CFRef;
    fn CFStringGetCString(string: CFRef, buffer: *mut c_char, capacity: isize, encoding: u32)
        -> u8;
    fn CFRelease(reference: CFRef);
}
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> CFRef;
    fn IOPSGetProvidingPowerSourceType(snapshot: CFRef) -> CFRef;
    fn IOPMAssertionCreateWithName(kind: CFRef, level: u32, reason: CFRef, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

struct Owned(CFRef);
impl Owned {
    fn string(value: &CStr) -> Result<Self, String> {
        // SAFETY: value is NUL terminated and CF copies it using the default allocator.
        let string = unsafe { CFStringCreateWithCString(ptr::null(), value.as_ptr(), UTF8) };
        if string.is_null() {
            Err("Cannot create assertion name".into())
        } else {
            Ok(Self(string))
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: Only non-null Create/Copy references are wrapped, each once.
        unsafe { CFRelease(self.0) }
    }
}

pub const DISPLAY_SLEEP_ASSERTION_TYPE: &CStr = c"PreventUserIdleDisplaySleep";
pub const DISPLAY_SLEEP_ASSERTION_NAME: &CStr = c"OwO Mux Screensaver";

fn acquire_named(kind: &CStr, reason: &CStr) -> Result<u32, String> {
    let kind = Owned::string(kind)?;
    let reason = Owned::string(reason)?;
    let mut id = 0;
    // SAFETY: both CF strings outlive the call and id is a writable output.
    let status = unsafe { IOPMAssertionCreateWithName(kind.0, LEVEL_ON, reason.0, &mut id) };
    if status == 0 {
        Ok(id)
    } else {
        Err(format!("Keep awake failed ({status:#x})"))
    }
}

pub struct MacPower;
impl super::Power for MacPower {
    fn on_ac(&self) -> Result<bool, String> {
        let mut buf = [0; 32];
        // SAFETY: the borrowed CFString is used only while its snapshot is alive.
        // CFStringGetCString NUL terminates this buffer on success.
        unsafe {
            let snapshot = IOPSCopyPowerSourcesInfo();
            if snapshot.is_null() {
                return Err("Power source unavailable".into());
            }
            let owned = Owned(snapshot);
            let source = IOPSGetProvidingPowerSourceType(owned.0);
            if source.is_null()
                || CFStringGetCString(source, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0
            {
                return Err("Unknown power source".into());
            }
            match CStr::from_ptr(buf.as_ptr()).to_bytes() {
                b"AC Power" => Ok(true),
                b"Battery Power" | b"UPS Power" => Ok(false),
                _ => Err("Unknown power source".into()),
            }
        }
    }
    fn acquire(&self) -> Result<u32, String> {
        acquire_keep_awake_lease()?;
        match acquire_named(c"PreventUserIdleSystemSleep", c"OwO Mux Caffeine") {
            Ok(id) => Ok(id),
            Err(err) => {
                release_keep_awake_lease();
                Err(err)
            }
        }
    }
    fn acquire_display(&self) -> Result<u32, String> {
        acquire_named(DISPLAY_SLEEP_ASSERTION_TYPE, DISPLAY_SLEEP_ASSERTION_NAME)
    }
    fn release(&self, id: u32) -> Result<(), String> {
        // SAFETY: id is a live assertion held by Caffeine.
        let status = unsafe { IOPMAssertionRelease(id) };
        release_keep_awake_lease();
        if status == 0 {
            Ok(())
        } else {
            Err(format!("Release failed ({status:#x})"))
        }
    }
}
