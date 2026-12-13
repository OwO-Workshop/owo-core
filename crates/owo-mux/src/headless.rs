//! Headless `mux.capture` and `mux.inject` seams for `owo-mux` (`CHARTER.md` §9).
//!
//! - [`HeadlessMuxHost`]: coordinates a [`MuxRenderTarget`], injectable [`Clock`],
//!   [`InputInjector`], and [`MuxSlotBridge`] to serve `mux.capture` (dirfd-pinned atomic
//!   `0600` PNG under `~/.owo/global/captures/` + structured `layout_rects`) and strictly
//!   in-process `mux.inject` batches.
//! - [`InputInjector`]: deterministic keyboard/pointer/chord/hold/drop/clock state machine
//!   routed through real `LayoutRect` hit-testing with zero OS-global `CGEvent` synthesis.

use std::ffi::{c_int, c_ulong, CString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use owo_ctl::{
    validate_artifact_path, ArtifactKind, ArtifactRef, CaptureRequest, CaptureResult, Clock,
    CtlError, InjectBatchParams, InjectEvent, LayoutRect,
};

use crate::metal_renderer::MetalSceneRenderer;
use crate::raster::SceneRasterTarget;
use crate::render_target::{
    BoringSlotBridge, ColorRgba, MuxRenderTarget, MuxSlotBridge, RenderError, RenderScene,
    SceneQuad, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE, DEFAULT_CAPTURE_WIDTH,
};
use crate::{resolve_display_mode, DisplayMode, MonitorOverlay};

/// Canonical double-tap timing window in milliseconds (`CHARTER.md` §9, Variant `#16`).
pub const DOUBLE_TAP_WINDOW_MS: u64 = 260;

/// Canonical hold-to-delete duration threshold in milliseconds (`CHARTER.md` §9).
pub const HOLD_DELETE_THRESHOLD_MS: u64 = 1_600;

/// Canonical Variant `#16` geometry constants (`CHARTER.md` §3.4 / `#10` / `#65`).
pub const SHELL_PAD_Y: f64 = 12.0;
pub const SHELL_PAD_X: f64 = 14.0;
pub const SHELL_GAP_Y: f64 = 10.0;
pub const SHELL_GAP_X: f64 = 12.0;
pub const TOP_BAR_HEIGHT: f64 = 46.0;
pub const AUTH_PILL_HEIGHT: f64 = 26.0;
pub const LEFT_RAIL_WIDTH: f64 = 288.0;
pub const STATUS_STRIP_HEIGHT: f64 = 92.0;
pub const SESSION_TILE_HEIGHT: f64 = 62.0;
pub const RIGHT_PANEL_WIDTH: f64 = 316.0;

/// Default Boring skin identifier.
pub const DEFAULT_BORING_SKIN: &str = "clean-studio";

/// Default Fun skin identifier.
pub const DEFAULT_FUN_SKIN: &str = "pixel-biome";

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[link(name = "z")]
unsafe extern "C" {
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
}

/// Computes standard IEEE 802.3 CRC-32 (used by PNG chunks).
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut w = [0u32; 64];
    for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// Pure-Rust streaming FIPS 180-4 SHA-256 digest returned as lowercase 64-character hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let (full_blocks, rem) = data.as_chunks::<64>();
    for block in full_blocks {
        sha256_compress(&mut h, block);
    }

    // Pad remaining `< 64` bytes into 1 or 2 fixed stack blocks (zero heap copy).
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail_len = if rem.len() < 56 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[total_tail_len - 8..total_tail_len].copy_from_slice(&bit_len.to_be_bytes());

    let (tail_blocks, _) = tail[..total_tail_len].as_chunks::<64>();
    for block in tail_blocks {
        sha256_compress(&mut h, block);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for byte in word.to_be_bytes() {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), RenderError> {
    // ISO/IEC 15948 bounds every PNG chunk length to 2^31 - 1.
    let len_i32 = i32::try_from(data.len()).map_err(|_| {
        RenderError::PngEncoding("PNG chunk exceeds ISO 2^31-1 length limit".into())
    })?;
    let len = len_i32 as u32;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[crc_start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Encodes an RGBA8 pixel buffer (`width * height * 4` bytes) into a valid compressed PNG.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    if width == 0 || height == 0 || i32::try_from(width).is_err() || i32::try_from(height).is_err()
    {
        return Err(RenderError::PngEncoding(
            "PNG dimensions must be in 1..=2147483647".into(),
        ));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RenderError::PngEncoding("row size overflow".into()))?;
    let expected_rgba = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| RenderError::PngEncoding("framebuffer size overflow".into()))?;
    if rgba.len() != expected_rgba {
        return Err(RenderError::PngEncoding(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({})",
            rgba.len(),
            width,
            height,
            expected_rgba
        )));
    }

    // Prepend PNG filter byte 0 (`None`) to each scanline.
    let raw_len = (row_bytes + 1)
        .checked_mul(height as usize)
        .ok_or_else(|| RenderError::PngEncoding("scanline buffer size overflow".into()))?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }

    let src_len = c_ulong::try_from(raw.len())
        .map_err(|_| RenderError::PngEncoding("scanline length exceeds zlib limit".into()))?;
    // SAFETY: `compressBound` is a pure calculation taking only the source length.
    let bound = unsafe { compressBound(src_len) };
    let bound_usize = usize::try_from(bound)
        .map_err(|_| RenderError::PngEncoding("zlib bound exceeds usize".into()))?;
    let mut compressed = vec![0u8; bound_usize];
    let mut dest_len = bound;

    // Level 1 yields fast (~ms) compression while shrinking flat UI frames by >50x.
    // SAFETY: `compressed` is writable for `dest_len` bytes; `raw` is readable for `src_len` bytes.
    let rc = unsafe {
        compress2(
            compressed.as_mut_ptr(),
            &raw mut dest_len,
            raw.as_ptr(),
            src_len,
            1,
        )
    };
    if rc != 0 {
        return Err(RenderError::PngEncoding(format!(
            "zlib compress2 failed with code {rc}"
        )));
    }
    let final_len = usize::try_from(dest_len)
        .map_err(|_| RenderError::PngEncoding("zlib output length exceeds usize".into()))?;
    if final_len > compressed.len() {
        return Err(RenderError::PngEncoding(
            "zlib output length exceeded destination buffer".into(),
        ));
    }
    compressed.truncate(final_len);

    let mut png = Vec::with_capacity(PNG_SIGNATURE.len() + 64 + compressed.len());
    png.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit channels
    ihdr[9] = 6; // RGBA color type
    ihdr[10] = 0; // deflate compression
    ihdr[11] = 0; // adaptive filter method 0
    ihdr[12] = 0; // no interlace
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &compressed)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    Ok(png)
}

/// Strips trailing `/` bytes (preserving `"/"`) so POSIX `lstat`/`O_NOFOLLOW` never dereferences
/// a trailing-slash directory symlink.
fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Rejects `.`/`..` segments and any symlink along `path`, permitting only macOS top-level
/// `/tmp` and `/var` system links when they appear strictly as non-terminal ancestors.
fn validate_no_symlinks_in_path(path: &Path) -> Result<(), RenderError> {
    if !path.is_absolute() {
        return Err(RenderError::PathRejected(format!(
            "path '{}' must be absolute",
            path.display()
        )));
    }
    let mut current = PathBuf::new();
    let components: Vec<Component<'_>> = path.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        match comp {
            Component::RootDir => current.push("/"),
            Component::Normal(seg) => {
                current.push(seg);
                let is_terminal = idx + 1 == components.len();
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let is_macos_root_syslink = cfg!(target_os = "macos")
                            && !is_terminal
                            && idx == 1
                            && matches!(seg.as_bytes(), b"tmp" | b"var");
                        if !is_macos_root_syslink {
                            return Err(RenderError::PathRejected(format!(
                                "path component '{}' must not be a symlink",
                                current.display()
                            )));
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(RenderError::Io(err)),
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(RenderError::PathRejected(format!(
                    "path '{}' must not contain '.' or '..' segments",
                    path.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(RenderError::PathRejected(format!(
                    "unsupported path prefix in '{}'",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Opens an existing directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// so subsequent `fstat`/`fchmod`/`openat`/`renameat` operations are pinned against TOCTOU.
fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, RenderError> {
    let clean = strip_trailing_slashes(path);
    let c_path = CString::new(clean.as_os_str().as_bytes())
        .map_err(|_| RenderError::PathRejected("directory path contains NUL byte".into()))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `open` flags require no mode arg.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(RenderError::PathRejected(format!(
                "directory '{}' is a symlink or not a directory",
                clean.display()
            )));
        }
        return Err(RenderError::Io(err));
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor owned solely by this `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, RenderError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(RenderError::Io(io::Error::last_os_error()));
    }
    Ok(st)
}

/// Resolves the `$OWO_HOME` root directory (`explicit` > `OWO_HOME` env > `$HOME/.owo`).
pub fn resolve_owo_home(explicit: Option<&Path>) -> Result<PathBuf, RenderError> {
    let raw = if let Some(root) = explicit {
        root.to_path_buf()
    } else if let Some(env_root) = std::env::var_os("OWO_HOME") {
        if !env_root.is_empty() {
            PathBuf::from(env_root)
        } else {
            default_home_owo()?
        }
    } else {
        default_home_owo()?
    };

    let clean = strip_trailing_slashes(&raw);
    if !clean.is_absolute() {
        return Err(RenderError::PathRejected(
            "owo_home must be an absolute path".into(),
        ));
    }
    Ok(clean)
}

fn default_home_owo() -> Result<PathBuf, RenderError> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            RenderError::PathRejected("neither OWO_HOME nor HOME is set in environment".into())
        })?;
    let home_path = strip_trailing_slashes(&PathBuf::from(home));
    if !home_path.is_absolute() {
        return Err(RenderError::PathRejected(
            "HOME must be an absolute path".into(),
        ));
    }
    Ok(home_path.join(".owo"))
}

/// Creates or opens `path` without following symlinks, verifies owner UID == `geteuid()`,
/// and enforces mode `0700` via `fchmod` on the pinned directory FD (zero TOCTOU).
fn ensure_private_dir(path: &Path) -> Result<(), RenderError> {
    let clean = strip_trailing_slashes(path);
    validate_no_symlinks_in_path(&clean)?;

    match DirBuilder::new().recursive(true).mode(0o700).create(&clean) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(RenderError::Io(err)),
    }

    let dir_fd = open_dir_nofollow(&clean)?;
    let st = fstat_fd(&dir_fd)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(RenderError::PathRejected(format!(
            "path '{}' is not a directory",
            clean.display()
        )));
    }
    // SAFETY: `geteuid` is always safe and infallible.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(RenderError::PathRejected(format!(
            "directory '{}' is owned by uid {}, expected {euid}",
            clean.display(),
            st.st_uid
        )));
    }
    if (st.st_mode & 0o777) != 0o700 {
        // SAFETY: `dir_fd` is a pinned directory FD opened with `O_NOFOLLOW`.
        if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Ensures `<owo_home>/global/captures/` exists with `0700` permissions and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    let root = strip_trailing_slashes(owo_home);
    ensure_private_dir(&root)?;
    let global_dir = root.join("global");
    ensure_private_dir(&global_dir)?;
    let captures_dir = global_dir.join("captures");
    ensure_private_dir(&captures_dir)?;
    Ok(captures_dir)
}

/// Validates an explicit capture output path and returns `(parent_dir, file_name_cstr, utf8_path)`.
fn validate_capture_destination(dest: &Path) -> Result<(PathBuf, CString, String), RenderError> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| RenderError::PathRejected("capture path must be valid UTF-8".into()))?;
    validate_artifact_path(dest_str)?;
    if dest_str.split('/').any(|seg| seg == ".") {
        return Err(RenderError::PathRejected(format!(
            "capture path '{dest_str}' must not contain '.' segments"
        )));
    }
    validate_no_symlinks_in_path(dest)?;

    let parent = dest.parent().ok_or_else(|| {
        RenderError::PathRejected("capture path must have a parent directory".into())
    })?;
    let file_name = dest
        .file_name()
        .ok_or_else(|| RenderError::PathRejected("capture path must include a file name".into()))?;
    let file_cstr = CString::new(file_name.as_bytes())
        .map_err(|_| RenderError::PathRejected("capture file name contains NUL byte".into()))?;

    // Verify parent exists and is not a symlink (via pinned FD check).
    let _parent_fd = open_dir_nofollow(parent)?;
    Ok((parent.to_path_buf(), file_cstr, dest_str.to_owned()))
}

fn check_dest_not_symlink_or_dir(dir_fd: &OwnedFd, dest_name: &CString) -> Result<(), RenderError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open and `dest_name` is a valid NUL-terminated basename.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            dest_name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Err(RenderError::PathRejected(
                "capture destination must not be a symlink".into(),
            ));
        }
        if kind == libc::S_IFDIR {
            return Err(RenderError::PathRejected(
                "capture destination must not be a directory".into(),
            ));
        }
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    Err(RenderError::Io(err))
}

/// Writes `bytes` atomically to `dest` with mode `0600` using a dirfd-pinned `openat`
/// (`O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`) -> `fchmod(0600)` -> `fsync` -> `renameat`,
/// rejecting ancestor/target symlinks and `.`/`..` segments fail-closed.
pub fn write_atomic_0600(dest: &Path, bytes: &[u8], temp_seq: u64) -> Result<(), RenderError> {
    let (parent, dest_cstr, _) = validate_capture_destination(dest)?;
    let dir_fd = open_dir_nofollow(&parent)?;
    check_dest_not_symlink_or_dir(&dir_fd, &dest_cstr)?;

    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_cstr, mut file) = loop {
        let tmp_name = format!(".owo-capture-{pid}-{temp_seq}-{attempt}.tmp");
        let tmp_cstr = CString::new(tmp_name)
            .map_err(|_| RenderError::PathRejected("invalid temp file name".into()))?;
        // SAFETY: Creates a fresh exclusive `0600` temp file inside pinned `dir_fd`.
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: `fd >= 0` is a newly created descriptor owned exclusively by `File`.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            break (tmp_cstr, File::from(owned));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists && attempt < 16 {
            attempt += 1;
            continue;
        }
        return Err(RenderError::Io(err));
    };

    let commit_res = (|| -> Result<(), RenderError> {
        file.write_all(bytes)?;
        // Clamp mode to 0600 directly on the open FD regardless of process umask.
        // SAFETY: `file` holds a valid open FD.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
        file.sync_all()?;
        drop(file);

        check_dest_not_symlink_or_dir(&dir_fd, &dest_cstr)?;
        // SAFETY: Atomic rename strictly inside pinned `dir_fd`.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                dir_fd.as_raw_fd(),
                dest_cstr.as_ptr(),
            )
        } != 0
        {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
        Ok(())
    })();

    if commit_res.is_err() {
        // SAFETY: Best-effort cleanup of the exclusive temp file inside pinned `dir_fd`.
        let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), tmp_cstr.as_ptr(), 0) };
    }
    commit_res
}

fn validate_mux_surface(surface: Option<&str>) -> Result<(), RenderError> {
    if let Some(surf) = surface {
        if surf != "mux" {
            return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                "owo-mux only serves surface 'mux', got '{surf}'"
            ))));
        }
    }
    Ok(())
}

/// Outcome recorded for each individual injected [`InjectEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchedInput {
    pub timestamp_ms: u64,
    pub action: String,
    pub hit_target_id: Option<String>,
    pub point: Option<(f64, f64)>,
}

/// Summary returned by [`InputInjector::inject_batch`].
#[derive(Debug, Clone, PartialEq)]
pub struct InjectBatchReport {
    pub dispatched: Vec<DispatchedInput>,
    pub end_clock_ms: u64,
    pub focused_id: Option<String>,
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub auth_popover_open: bool,
    pub hold_delete_triggered: bool,
}

/// Strictly in-process UI input & gesture router for `mux.inject` (`CHARTER.md` §9).
///
/// Routes every [`InjectEvent`] through real `LayoutRect` hit-testing and a deterministic
/// keyboard/gesture state machine driven by the injected [`Clock`] — never synthesizing
/// OS-global `CGEvent` clicks or keystrokes.
#[derive(Debug, Default, Clone)]
pub struct InputInjector {
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub auth_popover_open: bool,
    pub focused_id: Option<String>,
    pub hovered_id: Option<String>,
    pub pointer_pos: (f64, f64),
    pub scroll_offset: (f64, f64),
    pub text_buffer: String,
    pub dropped_files: Vec<(Option<String>, Vec<String>)>,
    pub hold_delete_triggered: bool,
    pub active_keys: Vec<(String, Vec<String>)>,
    pub double_tap_count: u64,
    last_tap: Option<(String, Vec<String>, u64)>,
}

impl InputInjector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hit-tests logical point `(x, y)` against `layout_rects` in reverse draw order
    /// (topmost rendered element wins).
    #[must_use]
    pub fn hit_test(layout_rects: &[LayoutRect], x: f64, y: f64) -> Option<&LayoutRect> {
        layout_rects.iter().rev().find(|rect| {
            x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
        })
    }

    /// Resolves an optional semantic `target_id` to its `LayoutRect` center, or validates
    /// raw finite `(x, y)` coordinates.
    pub fn resolve_target_point(
        layout_rects: &[LayoutRect],
        x: f64,
        y: f64,
        target_id: Option<&str>,
    ) -> Result<(f64, f64), RenderError> {
        if let Some(tid) = target_id {
            let rect = layout_rects
                .iter()
                .rev()
                .find(|r| r.id == tid)
                .ok_or_else(|| {
                    RenderError::Ctl(CtlError::InvalidParams(format!(
                        "unknown target_id '{tid}' in current layout_rects"
                    )))
                })?;
            return Ok((rect.x + rect.width * 0.5, rect.y + rect.height * 0.5));
        }
        if !x.is_finite() || !y.is_finite() {
            return Err(RenderError::Ctl(CtlError::InvalidParams(
                "pointer coordinates must be finite".into(),
            )));
        }
        Ok((x, y))
    }

    /// Validates and dispatches a [`InjectBatchParams`] sequence against a static layout slice.
    pub fn inject_batch(
        &mut self,
        batch: &InjectBatchParams,
        layout_rects: &[LayoutRect],
        clock: &impl Clock,
    ) -> Result<InjectBatchReport, RenderError> {
        self.inject_batch_with_layout(batch, clock, |_| layout_rects.to_vec())
    }

    /// Validates and dispatches a [`InjectBatchParams`] sequence, refreshing `layout_rects`
    /// before each event so mid-batch overlay toggles are immediately hit-testable.
    pub fn inject_batch_with_layout<F>(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
        mut layout_fn: F,
    ) -> Result<InjectBatchReport, RenderError>
    where
        F: FnMut(&Self) -> Vec<LayoutRect>,
    {
        batch.validate()?;
        validate_mux_surface(batch.surface.as_deref())?;
        let mut dispatched = Vec::with_capacity(batch.events.len());
        for event in &batch.events {
            let rects = layout_fn(self);
            dispatched.push(self.inject_event(event, &rects, clock)?);
        }
        Ok(InjectBatchReport {
            dispatched,
            end_clock_ms: clock.now_ms(),
            focused_id: self.focused_id.clone(),
            monitor_overlay: self.monitor_overlay,
            settings_open: self.settings_open,
            command_palette_open: self.command_palette_open,
            auth_popover_open: self.auth_popover_open,
            hold_delete_triggered: self.hold_delete_triggered,
        })
    }

    /// Validates and dispatches one [`InjectEvent`] through the in-process state machine.
    pub fn inject_event(
        &mut self,
        event: &InjectEvent,
        layout_rects: &[LayoutRect],
        clock: &impl Clock,
    ) -> Result<DispatchedInput, RenderError> {
        event.validate()?;
        match event {
            InjectEvent::KeyDown { key, modifiers } => {
                let key_norm = key.to_ascii_lowercase();
                let norm = normalize_mods(modifiers);
                if !self
                    .active_keys
                    .iter()
                    .any(|(k, m)| *k == key_norm && *m == norm)
                {
                    self.active_keys.push((key_norm.clone(), norm));
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_down:{key_norm}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyUp { key, modifiers } => {
                let key_norm = key.to_ascii_lowercase();
                let norm = normalize_mods(modifiers);
                self.active_keys
                    .retain(|(k, m)| !(*k == key_norm && *m == norm));
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_up:{key_norm}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyTap {
                key,
                modifiers,
                count,
            } => {
                let key_norm = key.to_ascii_lowercase();
                let norm = normalize_mods(modifiers);
                let now = clock.now_ms();
                let mut action = String::new();
                for _ in 0..*count {
                    let is_double = self.last_tap.as_ref().is_some_and(|(lk, lm, lts)| {
                        *lk == key_norm
                            && *lm == norm
                            && crate::clock::is_within_window(*lts, now, DOUBLE_TAP_WINDOW_MS)
                    });
                    if is_double {
                        self.double_tap_count = self.double_tap_count.saturating_add(1);
                        // Reset after consuming a double-tap so a 3rd rapid tap starts a fresh pair.
                        self.last_tap = None;
                    } else {
                        self.last_tap = Some((key_norm.clone(), norm.clone(), now));
                    }
                    action = self.apply_key_chord(&key_norm, &norm, is_double);
                }
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyHold {
                key,
                modifiers,
                duration_ms,
            } => {
                clock.sleep(Duration::from_millis(*duration_ms));
                let key_norm = key.to_ascii_lowercase();
                if modifiers.is_empty()
                    && (key_norm == "escape" || key_norm == "esc")
                    && *duration_ms >= HOLD_DELETE_THRESHOLD_MS
                {
                    self.hold_delete_triggered = true;
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_hold:{key_norm}:{duration_ms}ms"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::Text { text } => {
                self.text_buffer.push_str(text);
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("text:{}B", text.len()),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::PointerClick {
                x,
                y,
                button,
                count,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                let is_left = is_primary_button(button.as_deref());
                if is_left {
                    self.focused_id.clone_from(&hit);
                    if hit.as_deref() == Some("auth_pill") && (*count % 2 == 1) {
                        self.auth_popover_open = !self.auth_popover_open;
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_click:x{count}"),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerDown {
                x,
                y,
                button,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                if is_primary_button(button.as_deref()) {
                    self.focused_id.clone_from(&hit);
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_down".into(),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerMove { x, y } => {
                self.pointer_pos = (*x, *y);
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                self.hovered_id.clone_from(&hit);
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_move".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::PointerUp { x, y, button: _ } => {
                self.pointer_pos = (*x, *y);
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_up".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::PointerHold {
                x,
                y,
                duration_ms,
                button,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                let is_left = is_primary_button(button.as_deref());
                if is_left {
                    self.focused_id.clone_from(&hit);
                }
                clock.sleep(Duration::from_millis(*duration_ms));
                if is_left && hit.is_some() && *duration_ms >= HOLD_DELETE_THRESHOLD_MS {
                    self.hold_delete_triggered = true;
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_hold:{duration_ms}ms"),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::Scroll { x, y, dx, dy } => {
                let next_x = self.scroll_offset.0 + *dx;
                let next_y = self.scroll_offset.1 + *dy;
                if !next_x.is_finite() || !next_y.is_finite() {
                    return Err(RenderError::Ctl(CtlError::InvalidParams(
                        "scroll offset overflowed finite f64 bounds".into(),
                    )));
                }
                self.pointer_pos = (*x, *y);
                self.scroll_offset = (next_x, next_y);
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "scroll".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::DropFiles {
                x,
                y,
                paths,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                self.dropped_files.push((hit.clone(), paths.clone()));
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("drop_files:{}", paths.len()),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::AdvanceMs { ms } => {
                clock.sleep(Duration::from_millis(*ms));
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("advance_ms:{ms}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::HardwareKey { key_id, pressed } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!(
                    "hardware_key:{key_id}:{}",
                    if *pressed { "down" } else { "up" }
                ),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            InjectEvent::AudioFixture { path } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!("audio_fixture:{path}"),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            _ => Err(RenderError::Ctl(CtlError::InvalidParams(
                "unsupported InjectEvent variant for owo-mux".into(),
            ))),
        }
    }

    fn apply_key_chord(&mut self, key_lower: &str, mods: &[String], is_double: bool) -> String {
        let has_cmd = mods.iter().any(|m| m == "cmd");

        if has_cmd {
            match key_lower {
                "m" => {
                    self.monitor_overlay = self.monitor_overlay.on_cmd_m();
                    return format!("chord:cmd+m->{:?}", self.monitor_overlay);
                }
                "/" => {
                    self.settings_open = !self.settings_open;
                    return format!("chord:cmd+/->settings:{}", self.settings_open);
                }
                "k" => {
                    self.command_palette_open = !self.command_palette_open;
                    return format!(
                        "chord:cmd+k{}->palette:{}",
                        if is_double { "x2" } else { "" },
                        self.command_palette_open
                    );
                }
                "u" => {
                    self.auth_popover_open = !self.auth_popover_open;
                    return format!("chord:cmd+u->auth:{}", self.auth_popover_open);
                }
                _ => {}
            }
        } else if key_lower == "escape" || key_lower == "esc" {
            self.monitor_overlay = MonitorOverlay::Closed;
            self.settings_open = false;
            self.command_palette_open = false;
            self.auth_popover_open = false;
            return "key_tap:escape->close_overlays".into();
        }

        if is_double {
            format!("key_tap:{key_lower}:double")
        } else {
            format!("key_tap:{key_lower}")
        }
    }
}

fn is_primary_button(button: Option<&str>) -> bool {
    matches!(button, None | Some("left"))
}

fn normalize_mods(modifiers: &[String]) -> Vec<String> {
    let mut norm: Vec<String> = modifiers
        .iter()
        .map(|m| match m.to_ascii_lowercase().as_str() {
            "super" | "meta" | "cmd" => "cmd".to_owned(),
            other => other.to_owned(),
        })
        .collect();
    norm.sort();
    norm.dedup();
    norm
}

/// Palette colors for Variant `#16` shell rendering across Boring (`clean-studio`) and Fun
/// (`pixel-biome`) display modes while keeping layout geometry 100% identical (§3.4).
#[derive(Debug, Clone, Copy)]
struct ShellPalette {
    background: ColorRgba,
    top_bar: ColorRgba,
    mux_badge: ColorRgba,
    auth_pill: ColorRgba,
    picker: ColorRgba,
    left_rail: ColorRgba,
    status_strip: ColorRgba,
    session_tile: ColorRgba,
    session_tile_alt: ColorRgba,
    keybar: ColorRgba,
    terminal_pane: ColorRgba,
    right_panel: ColorRgba,
    overlay_monitor: ColorRgba,
    overlay_wire: ColorRgba,
    overlay_settings: ColorRgba,
    overlay_palette: ColorRgba,
    overlay_auth: ColorRgba,
    focus_accent: ColorRgba,
}

impl ShellPalette {
    const fn for_mode(mode: DisplayMode) -> Self {
        match mode {
            DisplayMode::Boring => Self {
                background: ColorRgba::rgb(18, 20, 24),
                top_bar: ColorRgba::rgb(26, 29, 36),
                mux_badge: ColorRgba::rgb(52, 62, 82),
                auth_pill: ColorRgba::rgb(36, 98, 72),
                picker: ColorRgba::rgb(44, 49, 60),
                left_rail: ColorRgba::rgb(22, 25, 31),
                status_strip: ColorRgba::rgb(31, 36, 46),
                session_tile: ColorRgba::rgb(38, 44, 56),
                session_tile_alt: ColorRgba::rgb(33, 38, 49),
                keybar: ColorRgba::rgb(29, 33, 42),
                terminal_pane: ColorRgba::rgb(14, 16, 20),
                right_panel: ColorRgba::rgb(24, 27, 34),
                overlay_monitor: ColorRgba::rgba(46, 118, 186, 230),
                overlay_wire: ColorRgba::rgba(162, 84, 198, 235),
                overlay_settings: ColorRgba::rgba(52, 134, 112, 235),
                overlay_palette: ColorRgba::rgba(68, 76, 96, 240),
                overlay_auth: ColorRgba::rgba(40, 122, 88, 240),
                focus_accent: ColorRgba::rgba(92, 174, 255, 220),
            },
            DisplayMode::Fun => Self {
                background: ColorRgba::rgb(26, 20, 34),
                top_bar: ColorRgba::rgb(42, 30, 56),
                mux_badge: ColorRgba::rgb(112, 64, 148),
                auth_pill: ColorRgba::rgb(64, 152, 110),
                picker: ColorRgba::rgb(78, 52, 102),
                left_rail: ColorRgba::rgb(34, 25, 46),
                status_strip: ColorRgba::rgb(58, 44, 82),
                session_tile: ColorRgba::rgb(66, 48, 88),
                session_tile_alt: ColorRgba::rgb(54, 40, 74),
                keybar: ColorRgba::rgb(46, 34, 62),
                terminal_pane: ColorRgba::rgb(20, 15, 28),
                right_panel: ColorRgba::rgb(38, 28, 52),
                overlay_monitor: ColorRgba::rgba(74, 156, 224, 230),
                overlay_wire: ColorRgba::rgba(214, 96, 178, 235),
                overlay_settings: ColorRgba::rgba(82, 176, 138, 235),
                overlay_palette: ColorRgba::rgba(102, 74, 134, 240),
                overlay_auth: ColorRgba::rgba(68, 166, 122, 240),
                focus_accent: ColorRgba::rgba(255, 198, 92, 230),
            },
        }
    }
}

/// Pure Variant `#16` shell quad builder (zero side effects on `MuxSlotBridge`).
fn build_shell_quads(
    injector: &InputInjector,
    mode: DisplayMode,
    logical_width: u32,
    logical_height: u32,
) -> Vec<SceneQuad> {
    let pal = ShellPalette::for_mode(mode);
    let w = f64::from(logical_width);
    let h = f64::from(logical_height);
    let content_h = (h - TOP_BAR_HEIGHT).max(1.0);
    let left_w = LEFT_RAIL_WIDTH.min(w * 0.4);
    let right_w = RIGHT_PANEL_WIDTH.min(w * 0.4);
    let center_w = (w - left_w - right_w).max(1.0);
    let picker_w = 144.0_f64.min((w - 260.0).max(40.0));
    let picker_x = (w - picker_w - 12.0).max(260.0);
    let keybar_h = 76.0_f64.min(content_h * 0.25);
    let keybar_y = (h - keybar_h - 8.0).max(TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT);
    let tile_w = (left_w - 16.0).max(16.0);

    let mut quads = vec![
        SceneQuad::new(
            "top_bar",
            "chrome",
            0.0,
            0.0,
            w,
            TOP_BAR_HEIGHT,
            pal.top_bar,
        ),
        SceneQuad::new(
            "mux_badge",
            "badge",
            12.0,
            7.0,
            96.0,
            AUTH_PILL_HEIGHT,
            pal.mux_badge,
        ),
        SceneQuad::new(
            "auth_pill",
            "auth_pill",
            120.0,
            7.0,
            132.0,
            AUTH_PILL_HEIGHT,
            pal.auth_pill,
        ),
        SceneQuad::new(
            "palette_picker",
            "picker",
            picker_x,
            7.0,
            picker_w,
            AUTH_PILL_HEIGHT,
            pal.picker,
        ),
        SceneQuad::new(
            "left_rail",
            "chrome",
            0.0,
            TOP_BAR_HEIGHT,
            left_w,
            content_h,
            pal.left_rail,
        ),
        SceneQuad::new(
            "status_strip",
            "status_strip",
            0.0,
            TOP_BAR_HEIGHT,
            left_w,
            STATUS_STRIP_HEIGHT,
            pal.status_strip,
        ),
        SceneQuad::new(
            "session_tile_0",
            "session_tile",
            8.0,
            TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT + 8.0,
            tile_w,
            SESSION_TILE_HEIGHT,
            pal.session_tile,
        ),
        SceneQuad::new(
            "session_tile_1",
            "session_tile",
            8.0,
            TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT + 8.0 + SESSION_TILE_HEIGHT + 8.0,
            tile_w,
            SESSION_TILE_HEIGHT,
            pal.session_tile_alt,
        ),
        SceneQuad::new(
            "keybar", "keybar", 8.0, keybar_y, tile_w, keybar_h, pal.keybar,
        ),
        SceneQuad::new(
            "terminal_pane",
            "terminal",
            left_w,
            TOP_BAR_HEIGHT,
            center_w,
            content_h,
            pal.terminal_pane,
        ),
        SceneQuad::new(
            "right_panel",
            "panel",
            left_w + center_w,
            TOP_BAR_HEIGHT,
            right_w,
            content_h,
            pal.right_panel,
        ),
    ];

    match injector.monitor_overlay {
        MonitorOverlay::Closed => {}
        MonitorOverlay::Monitor => {
            quads.push(SceneQuad::new(
                "monitor_overlay",
                "overlay",
                left_w + 24.0,
                TOP_BAR_HEIGHT + 24.0,
                (center_w - 48.0).max(32.0),
                (content_h - 48.0).max(32.0),
                pal.overlay_monitor,
            ));
        }
        MonitorOverlay::WireInspector => {
            quads.push(SceneQuad::new(
                "wire_inspector",
                "overlay",
                left_w + 24.0,
                TOP_BAR_HEIGHT + 24.0,
                (center_w - 48.0).max(32.0),
                (content_h - 48.0).max(32.0),
                pal.overlay_wire,
            ));
        }
    }
    if injector.settings_open {
        quads.push(SceneQuad::new(
            "settings_view",
            "overlay",
            left_w + 40.0,
            TOP_BAR_HEIGHT + 40.0,
            (center_w - 80.0).max(32.0),
            (content_h - 80.0).max(32.0),
            pal.overlay_settings,
        ));
    }
    if injector.command_palette_open {
        let pal_w = 520.0_f64.min((w - 80.0).max(40.0));
        quads.push(SceneQuad::new(
            "command_palette",
            "overlay",
            (w - pal_w) * 0.5,
            TOP_BAR_HEIGHT + 56.0,
            pal_w,
            220.0_f64.min(content_h * 0.5),
            pal.overlay_palette,
        ));
    }
    if injector.auth_popover_open {
        quads.push(SceneQuad::new(
            "auth_popover",
            "popover",
            120.0,
            TOP_BAR_HEIGHT + 4.0,
            260.0,
            148.0,
            pal.overlay_auth,
        ));
    }

    quads
}

/// Headless `owo-mux` host wiring [`MuxRenderTarget`], injectable [`Clock`],
/// [`InputInjector`], and [`MuxSlotBridge`] for `mux.capture` and `mux.inject`.
pub struct HeadlessMuxHost<T: MuxRenderTarget, C: Clock> {
    target: T,
    clock: C,
    injector: InputInjector,
    slot_bridge: Box<dyn MuxSlotBridge>,
    skin: String,
    requested_mode: DisplayMode,
    buddy_installed: bool,
    owo_home: Option<PathBuf>,
    capture_seq: u64,
}

impl<C: Clock> HeadlessMuxHost<MetalSceneRenderer, C> {
    /// Creates a [`HeadlessMuxHost`] backed by the live Apple Silicon [`MetalSceneRenderer`]
    /// offscreen `MTLTexture` path (same 4-pipeline MSL shaders as `--window`).
    pub fn new_metal(clock: C) -> Result<Self, RenderError> {
        Ok(Self::new(MetalSceneRenderer::new()?, clock))
    }
}

impl<C: Clock> HeadlessMuxHost<SceneRasterTarget, C> {
    /// Creates a [`HeadlessMuxHost`] backed by the CPU [`SceneRasterTarget`] fallback and
    /// visual-parity reference renderer.
    pub fn new_raster(clock: C) -> Result<Self, RenderError> {
        Ok(Self::new(SceneRasterTarget::new()?, clock))
    }
}

impl<T: MuxRenderTarget, C: Clock> HeadlessMuxHost<T, C> {
    /// Creates a new 100% Boring [`HeadlessMuxHost`] (`clean-studio`, `BoringSlotBridge`).
    #[must_use]
    pub fn new(target: T, clock: C) -> Self {
        Self {
            target,
            clock,
            injector: InputInjector::new(),
            slot_bridge: Box::new(BoringSlotBridge),
            skin: DEFAULT_BORING_SKIN.to_owned(),
            requested_mode: DisplayMode::Boring,
            buddy_installed: false,
            owo_home: None,
            capture_seq: 0,
        }
    }

    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.owo_home = Some(root);
        self
    }

    pub fn set_slot_bridge(&mut self, bridge: Box<dyn MuxSlotBridge>) {
        self.slot_bridge = bridge;
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        self.slot_bridge.on_pack_rev(pack_rev);
    }

    /// Configures display skin, requested mode, and whether optional `owo-buddy` is installed.
    ///
    /// Preserves custom Boring palette names when `requested_mode == DisplayMode::Boring`;
    /// falls back to [`DEFAULT_BORING_SKIN`] when downgrading `Fun -> Boring` (`!buddy_installed`)
    /// or when `skin` is empty.
    pub fn set_display(
        &mut self,
        skin: impl Into<String>,
        requested_mode: DisplayMode,
        buddy_installed: bool,
    ) {
        self.requested_mode = requested_mode;
        self.buddy_installed = buddy_installed;
        let requested_skin = skin.into();
        let effective = self.effective_display_mode();
        self.skin = match (requested_mode, effective) {
            (DisplayMode::Fun, DisplayMode::Boring) => DEFAULT_BORING_SKIN.to_owned(),
            _ if requested_skin.is_empty() => DEFAULT_BORING_SKIN.to_owned(),
            _ => requested_skin,
        };
    }

    #[must_use]
    pub const fn effective_display_mode(&self) -> DisplayMode {
        resolve_display_mode(self.requested_mode, self.buddy_installed)
    }

    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    #[must_use]
    pub const fn injector(&self) -> &InputInjector {
        &self.injector
    }

    pub fn injector_mut(&mut self) -> &mut InputInjector {
        &mut self.injector
    }

    #[must_use]
    pub const fn target(&self) -> &T {
        &self.target
    }

    pub fn target_mut(&mut self) -> &mut T {
        &mut self.target
    }

    /// Builds the canonical Variant `#16` [`RenderScene`] for `(width, height, scale)`,
    /// enforcing §3.4 Strict Layout Invariant across Boring and Fun skins.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let mode = self.effective_display_mode();
        let pal = ShellPalette::for_mode(mode);
        let mut quads = build_shell_quads(&self.injector, mode, logical_width, logical_height);

        // Canonical layout rects remain strictly invariant between Boring and Fun modes (§3.4).
        let canonical_rects: Vec<LayoutRect> =
            quads.iter().map(SceneQuad::to_layout_rect).collect();

        if let Some(ref fid) = self.injector.focused_id {
            if let Some(rect) = canonical_rects.iter().rev().find(|r| r.id == *fid) {
                quads.push(SceneQuad::new(
                    "focus_indicator",
                    "focus",
                    rect.x + 2.0,
                    rect.y + 2.0,
                    (rect.width - 4.0).max(2.0),
                    4.0_f64.min(rect.height),
                    pal.focus_accent,
                ));
            }
        }

        let now_ms = self.clock.now_ms();
        let mut sprites = Vec::new();
        if let Some(slot) = self.slot_bridge.sync_frame(now_ms, mode)? {
            quads.extend(slot.quads);
            sprites.extend(slot.sprites);
        }

        let scene = RenderScene {
            logical_width,
            logical_height,
            scale,
            clear_color: pal.background,
            skin: self.skin.clone(),
            display_mode: mode,
            frame_time_ms: now_ms,
            anim_seed: 0,
            quads,
            texts: Vec::new(),
            sprites,
            glows: Vec::new(),
        };
        Ok((scene, canonical_rects))
    }

    /// Executes `mux.inject` on canonical `1440×900` geometry, refreshing layout rects per event
    /// so overlays opened mid-batch are immediately hit-testable without mutating `slot_bridge`.
    pub fn inject(&mut self, batch: &InjectBatchParams) -> Result<InjectBatchReport, RenderError> {
        let mode = self.effective_display_mode();
        self.injector
            .inject_batch_with_layout(batch, &self.clock, |inj| {
                build_shell_quads(inj, mode, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)
                    .iter()
                    .map(SceneQuad::to_layout_rect)
                    .collect()
            })
    }

    /// Executes `mux.capture` for the host's built-in Variant `#16` scene.
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        validate_mux_surface(req.surface.as_deref())?;
        let dest_path = self.resolve_and_validate_capture_dest(req)?;

        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(DEFAULT_CAPTURE_SCALE);

        let (scene, canonical_rects) = self.build_scene(logical_w, logical_h, scale)?;
        self.render_and_write_capture(req, &scene, &canonical_rects, &dest_path)
    }

    /// Executes `mux.capture` for an externally constructed [`RenderScene`] and [`LayoutRect`]s
    /// (Wave 5 `#10`/`#11` integration seam for custom shell & `MuxSkin`/`SlotCanvas` scenes).
    pub fn capture_scene(
        &mut self,
        req: &CaptureRequest,
        scene: &RenderScene,
        layout_rects: &[LayoutRect],
    ) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        validate_mux_surface(req.surface.as_deref())?;
        let dest_path = self.resolve_and_validate_capture_dest(req)?;
        self.render_and_write_capture(req, scene, layout_rects, &dest_path)
    }

    /// Renders `scene` through the host's [`MuxRenderTarget`] and encodes RGBA8 PNG bytes in memory.
    pub fn capture_png(&mut self, scene: &RenderScene) -> Result<Vec<u8>, RenderError> {
        let frame = self.target.render_frame(scene)?;
        encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)
    }

    fn resolve_and_validate_capture_dest(
        &mut self,
        req: &CaptureRequest,
    ) -> Result<PathBuf, RenderError> {
        match req.out_path {
            Some(ref explicit) => {
                let path = PathBuf::from(explicit);
                // Validate destination BEFORE GPU rendering so rejected paths fail fast.
                let _ = validate_capture_destination(&path)?;
                Ok(path)
            }
            None => {
                let root = resolve_owo_home(self.owo_home.as_deref())?;
                let captures_dir = ensure_captures_dir(&root)?;
                let next_seq = self.capture_seq.saturating_add(1);
                Ok(captures_dir.join(format!("mux-{}-{next_seq}.png", self.clock.now_ms())))
            }
        }
    }

    fn render_and_write_capture(
        &mut self,
        req: &CaptureRequest,
        scene: &RenderScene,
        canonical_rects: &[LayoutRect],
        dest_path: &Path,
    ) -> Result<CaptureResult, RenderError> {
        let frame = self.target.render_frame(scene)?;
        let png_bytes = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
        let digest = sha256_hex(&png_bytes);

        self.capture_seq = self.capture_seq.saturating_add(1);
        let seq = self.capture_seq;

        let png_path = dest_path
            .to_str()
            .ok_or_else(|| RenderError::PathRejected("capture path must be valid UTF-8".into()))?
            .to_owned();
        let artifact = ArtifactRef {
            artifact_id: format!("mux-capture-{}-{seq}", scene.frame_time_ms),
            path: png_path.clone(),
            mime_type: "image/png".to_owned(),
            byte_len: u64::try_from(png_bytes.len()).unwrap_or(u64::MAX),
            sha256: digest.clone(),
            expires_at_unix_ms: None,
            host_id: req.host_id.clone(),
            kind: Some(ArtifactKind::Screenshot),
            extra: serde_json::Map::new(),
        };

        let mut extra = serde_json::Map::new();
        extra.insert(
            "renderer".to_owned(),
            serde_json::Value::String(self.target.backend_name().to_owned()),
        );
        let result = CaptureResult {
            png_path,
            width: frame.width,
            height: frame.height,
            scale: frame.scale,
            sha256: digest,
            skin: scene.skin.clone(),
            display_mode: scene.display_mode.as_str().to_owned(),
            render_ms: frame.render_ms,
            layout_rects: if req.include_layout_rects {
                Some(canonical_rects.to_vec())
            } else {
                None
            },
            artifact: Some(artifact),
            extra,
        };
        // Validate DTO BEFORE writing to disk so invalid metadata never leaves an orphan PNG.
        result.validate()?;
        write_atomic_0600(dest_path, &png_bytes, seq)?;
        Ok(result)
    }
}

/// Popover preset for `--headless-capture --popover <auth|biome>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePopover {
    Auth,
    Biome,
}

impl CapturePopover {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auth" => Ok(Self::Auth),
            "biome" | "palette" => Ok(Self::Biome),
            other => Err(format!(
                "invalid --popover '{other}' (expected auth | biome)"
            )),
        }
    }
}

/// Modal preset for `--headless-capture --modal <palette|helper|picker|sysmon|wire|settings|buddy|ticket>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureModal {
    Palette,
    Helper,
    Picker,
    Sysmon,
    Wire,
    Settings,
    Buddy,
    BuddyHats,
    BuddyAccessories,
    Ticket,
}

impl CaptureModal {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "palette" | "command-palette" => Ok(Self::Palette),
            "helper" | "hallway" => Ok(Self::Helper),
            "picker" | "session-picker" => Ok(Self::Picker),
            "sysmon" | "monitor" => Ok(Self::Sysmon),
            "wire" | "wire-inspector" => Ok(Self::Wire),
            "settings" => Ok(Self::Settings),
            "buddy" | "buddy-picker" => Ok(Self::Buddy),
            "buddy-hats" | "hats" => Ok(Self::BuddyHats),
            "buddy-accessories" | "accessories" => Ok(Self::BuddyAccessories),
            "ticket" | "ticket-detail" => Ok(Self::Ticket),
            other => Err(format!(
                "invalid --modal '{other}' (expected palette | helper | picker | sysmon | wire | settings | buddy | ticket)"
            )),
        }
    }
}

/// Validated headless visual-regression state configuration for `--headless-capture`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadlessCaptureState {
    pub biome: Option<String>,
    pub palette: Option<String>,
    pub popover: Option<CapturePopover>,
    pub modal: Option<CaptureModal>,
    pub tab: Option<crate::right_panel::RightPanelTab>,
    pub collapse_right: bool,
}

impl HeadlessCaptureState {
    /// Validates a Fun biome ID against canonical Variant `#16` biomes (when
    /// `embedded-fun-assets` is enabled) or safe runtime pack slug rules in Boring base builds.
    pub fn validate_biome(raw: &str) -> Result<String, String> {
        let norm = raw.trim().to_ascii_lowercase();
        #[cfg(feature = "embedded-fun-assets")]
        {
            if crate::biome_art::ALL_BIOME_IDS.contains(&norm.as_str()) {
                Ok(norm)
            } else {
                Err(format!(
                    "invalid --biome '{raw}' (expected one of: {})",
                    crate::biome_art::ALL_BIOME_IDS.join(", ")
                ))
            }
        }
        #[cfg(not(feature = "embedded-fun-assets"))]
        {
            let valid = !norm.is_empty()
                && norm.len() <= 64
                && !norm.starts_with('-')
                && norm.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                });
            if valid {
                Ok(norm)
            } else {
                Err(format!(
                    "invalid --biome '{raw}' (expected lowercase pack slug [a-z0-9][a-z0-9_-]*)"
                ))
            }
        }
    }

    /// Validates a Boring palette ID against all 4 canonical corporate palettes.
    pub fn validate_palette(raw: &str) -> Result<String, String> {
        const BORING_IDS: [&str; 4] = ["slate-dark", "graphite", "paper-light", "nord-clean"];
        let norm = raw.trim().to_ascii_lowercase();
        if BORING_IDS.contains(&norm.as_str()) {
            Ok(norm)
        } else {
            Err(format!(
                "invalid --palette '{raw}' (expected one of: {})",
                BORING_IDS.join(", ")
            ))
        }
    }

    /// Validates a Right Panel tab flag (`tickets | speak | artifacts`, with `files` alias).
    pub fn parse_tab(raw: &str) -> Result<crate::right_panel::RightPanelTab, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tickets" => Ok(crate::right_panel::RightPanelTab::Tickets),
            "speak" => Ok(crate::right_panel::RightPanelTab::Speak),
            "artifacts" | "files" => Ok(crate::right_panel::RightPanelTab::Files),
            other => Err(format!(
                "invalid --tab '{other}' (expected tickets | speak | artifacts)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    #[link(name = "z")]
    unsafe extern "C" {
        fn uncompress(
            dest: *mut u8,
            dest_len: *mut c_ulong,
            source: *const u8,
            source_len: c_ulong,
        ) -> c_int;
    }

    #[test]
    fn sha256_matches_single_and_multi_block_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte NIST FIPS 180-4 2-block boundary vector.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn encode_rgba_png_roundtrips_chunks_crc_and_decompressed_pixels() -> Result<(), RenderError> {
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png = encode_rgba_png(2, 2, &pixels)?;
        assert_eq!(&png[..8], &PNG_SIGNATURE);

        let mut cursor = 8usize;
        let mut chunk_types = Vec::new();
        let mut idat_bytes = Vec::new();
        while cursor < png.len() {
            let len = u32::from_be_bytes([
                png[cursor],
                png[cursor + 1],
                png[cursor + 2],
                png[cursor + 3],
            ]) as usize;
            let ctype = &png[cursor + 4..cursor + 8];
            let data_end = cursor + 8 + len;
            let stored_crc = u32::from_be_bytes([
                png[data_end],
                png[data_end + 1],
                png[data_end + 2],
                png[data_end + 3],
            ]);
            assert_eq!(stored_crc, crc32(&png[cursor + 4..data_end]));
            if ctype == b"IDAT" {
                idat_bytes.extend_from_slice(&png[cursor + 8..data_end]);
            }
            chunk_types.push([ctype[0], ctype[1], ctype[2], ctype[3]]);
            cursor = data_end + 4;
        }
        assert_eq!(chunk_types, vec![*b"IHDR", *b"IDAT", *b"IEND"]);

        // Decompress IDAT via libz and verify filter byte 0 + exact RGBA scanlines.
        let expected_raw = vec![
            0, 255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let mut decoded = vec![0u8; expected_raw.len()];
        let mut decoded_len = c_ulong::try_from(decoded.len()).unwrap_or(0);
        let src_len = c_ulong::try_from(idat_bytes.len()).unwrap_or(0);
        // SAFETY: `decoded` and `idat_bytes` are valid buffers matching their passed lengths.
        let rc = unsafe {
            uncompress(
                decoded.as_mut_ptr(),
                &raw mut decoded_len,
                idat_bytes.as_ptr(),
                src_len,
            )
        };
        assert_eq!(rc, 0, "libz uncompress failed");
        assert_eq!(decoded_len as usize, expected_raw.len());
        assert_eq!(decoded, expected_raw);
        Ok(())
    }

    #[test]
    fn input_injector_handles_double_taps_case_meta_buttons_and_holds() -> Result<(), RenderError> {
        let clock = ManualClock::new(1_000);
        let mut injector = InputInjector::new();
        let rects = vec![
            LayoutRect {
                id: "auth_pill".into(),
                x: 120.0,
                y: 7.0,
                width: 132.0,
                height: 26.0,
                kind: Some("auth_pill".into()),
                extra: serde_json::Map::new(),
            },
            LayoutRect {
                id: "session_tile_0".into(),
                x: 8.0,
                y: 140.0,
                width: 272.0,
                height: 62.0,
                kind: Some("session_tile".into()),
                extra: serde_json::Map::new(),
            },
        ];

        // Mixed-case "K" + "meta" matches "k" + "cmd" within 300ms; 3rd tap starts a fresh pair.
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "K".into(),
                    modifiers: vec!["meta".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 200 },
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 200 },
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: serde_json::Map::new(),
        };
        let report = injector.inject_batch(&batch, &rects, &clock)?;
        assert_eq!(report.end_clock_ms, 1_400);
        assert_eq!(injector.double_tap_count, 1);

        // Cmd+/ toggles settings; Escape closes overlays.
        let _ = injector.inject_event(
            &InjectEvent::KeyTap {
                key: "/".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            &rects,
            &clock,
        )?;
        assert!(injector.settings_open);
        let _ = injector.inject_event(
            &InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: vec![],
                count: 1,
            },
            &rects,
            &clock,
        )?;
        assert!(!injector.settings_open);

        // Right-clicking auth_pill must NOT toggle auth popover; left-click does.
        let _ = injector.inject_event(
            &InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("right".into()),
                count: 1,
                target_id: Some("auth_pill".into()),
            },
            &rects,
            &clock,
        )?;
        assert!(!injector.auth_popover_open);
        let _ = injector.inject_event(
            &InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("auth_pill".into()),
            },
            &rects,
            &clock,
        )?;
        assert!(injector.auth_popover_open);

        // Unknown target_id and wrong surface fail closed.
        assert!(injector
            .inject_event(
                &InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("missing_target".into()),
                },
                &rects,
                &clock,
            )
            .is_err());
        assert!(injector
            .inject_batch(
                &InjectBatchParams {
                    surface: Some("hw".into()),
                    events: vec![InjectEvent::AdvanceMs { ms: 10 }],
                    extra: serde_json::Map::new(),
                },
                &rects,
                &clock,
            )
            .is_err());

        // Cmd+Escape hold or PointerHold on empty space / right button must NOT trigger delete.
        let _ = injector.inject_event(
            &InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: vec!["cmd".into()],
                duration_ms: 1_600,
            },
            &rects,
            &clock,
        )?;
        assert!(!injector.hold_delete_triggered);
        let _ = injector.inject_event(
            &InjectEvent::PointerHold {
                x: 900.0,
                y: 900.0,
                duration_ms: 1_600,
                button: Some("left".into()),
                target_id: None,
            },
            &rects,
            &clock,
        )?;
        assert!(!injector.hold_delete_triggered);

        // Unmodified 1600ms Escape hold triggers delete.
        let _ = injector.inject_event(
            &InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: vec![],
                duration_ms: 1_600,
            },
            &rects,
            &clock,
        )?;
        assert!(injector.hold_delete_triggered);
        Ok(())
    }
}
