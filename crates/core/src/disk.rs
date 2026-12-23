use std::path::Path;

use crate::error::{CoreError, Result};

const BYTES_PER_MB: u64 = 1024 * 1024;
/// Estimated bitrate for 360p Kick VOD (~80 KB/s) plus margin.
const ESTIMATED_360P_BYTES_PER_SEC: f64 = 80_000.0;
/// Estimated bitrate for 1080p Kick VOD (~8 Mbps = 1 MB/s) plus margin.
const ESTIMATED_1080P_BYTES_PER_SEC: f64 = 1_000_000.0;
const SAFETY_FLOOR_BYTES: u64 = 256 * BYTES_PER_MB;
const UNKNOWN_DURATION_360P_ESTIMATE_BYTES: u64 = 512 * BYTES_PER_MB;
const UNKNOWN_DURATION_1080P_ESTIMATE_BYTES: u64 = 2 * 1024 * BYTES_PER_MB;

pub trait DiskSpaceChecker: Send + Sync {
    fn available_bytes(&self, path: &Path) -> Result<u64>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsDiskSpaceChecker;

impl DiskSpaceChecker for OsDiskSpaceChecker {
    fn available_bytes(&self, path: &Path) -> Result<u64> {
        let existing = find_existing_ancestor(path)?;
        query_available_bytes(&existing)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FixedDiskSpaceChecker {
    pub available: u64,
}

impl DiskSpaceChecker for FixedDiskSpaceChecker {
    fn available_bytes(&self, _path: &Path) -> Result<u64> {
        Ok(self.available)
    }
}

/// Estimates required disk space (with safety margin) for downloading and processing a VOD.
pub fn estimate_required_bytes(duration_sec: Option<f64>) -> u64 {
    estimate_required_bytes_for_mode(duration_sec, true)
}

/// Estimates required disk space for either 360p default mode (~80 KB/s) or 1080p full-HD mode (~1 MB/s).
pub fn estimate_required_bytes_for_mode(duration_sec: Option<f64>, full_hd: bool) -> u64 {
    let bytes_per_sec = if full_hd {
        ESTIMATED_1080P_BYTES_PER_SEC
    } else {
        ESTIMATED_360P_BYTES_PER_SEC
    };
    let unknown_default = if full_hd {
        UNKNOWN_DURATION_1080P_ESTIMATE_BYTES
    } else {
        UNKNOWN_DURATION_360P_ESTIMATE_BYTES
    };

    match duration_sec {
        Some(d) if d.is_finite() && d > 0.0 => {
            let raw = (d.max(60.0) * bytes_per_sec) as u64;
            let with_margin = raw.saturating_add(raw / 3);
            with_margin.saturating_add(SAFETY_FLOOR_BYTES)
        }
        _ => unknown_default,
    }
}

pub fn ensure_disk_space(
    checker: &dyn DiskSpaceChecker,
    target_dir: &Path,
    duration_sec: Option<f64>,
) -> Result<()> {
    ensure_disk_space_for_mode(checker, target_dir, duration_sec, true)
}

pub fn ensure_disk_space_for_mode(
    checker: &dyn DiskSpaceChecker,
    target_dir: &Path,
    duration_sec: Option<f64>,
    full_hd: bool,
) -> Result<()> {
    let required = estimate_required_bytes_for_mode(duration_sec, full_hd);
    let available = checker.available_bytes(target_dir)?;
    if available < required {
        return Err(CoreError::InsufficientDiskSpace {
            required_mb: required.div_ceil(BYTES_PER_MB),
            available_mb: available / BYTES_PER_MB,
        });
    }
    Ok(())
}

fn find_existing_ancestor(path: &Path) -> Result<std::path::PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            return Ok(current);
        }
        if !current.pop() {
            return std::env::current_dir().map_err(CoreError::from);
        }
    }
}

#[cfg(windows)]
fn query_available_bytes(path: &Path) -> Result<u64> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;

    // SAFETY: `wide` is NUL-terminated UTF-16 and all out-pointers are valid stack variables.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(CoreError::Io(std::io::Error::last_os_error()));
    }
    Ok(free_available)
}

#[cfg(not(windows))]
#[allow(clippy::unnecessary_cast)] // field types differ between systems
fn query_available_bytes(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| CoreError::Internal("Geçersiz klasör yolu.".to_string()))?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `info` is written before it is read on success.
    let info = unsafe {
        if libc::statvfs(path.as_ptr(), info.as_mut_ptr()) != 0 {
            return Err(CoreError::Io(std::io::Error::last_os_error()));
        }
        info.assume_init()
    };
    Ok((info.f_bavail as u64).saturating_mul(info.f_frsize as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_free_space_is_read() {
        let free = OsDiskSpaceChecker.available_bytes(Path::new(".")).unwrap();
        assert!(free > 0 && free < u64::MAX / 2, "{free}");
    }

    #[test]
    fn estimate_grows_with_duration_and_margin_and_differs_by_mode() {
        let short = estimate_required_bytes_for_mode(Some(120.0), true);
        let long = estimate_required_bytes_for_mode(Some(7200.0), true);
        let long_360 = estimate_required_bytes_for_mode(Some(7200.0), false);
        assert!(short >= SAFETY_FLOOR_BYTES);
        assert!(long > short);
        assert!(long > long_360 * 5);
        assert!(long_360 > SAFETY_FLOOR_BYTES);
    }

    #[test]
    fn insufficient_disk_space_returns_turkish_error() {
        let checker = FixedDiskSpaceChecker {
            available: 50 * BYTES_PER_MB,
        };
        let err = ensure_disk_space(&checker, Path::new("."), Some(600.0)).unwrap_err();
        match err {
            CoreError::InsufficientDiskSpace {
                required_mb,
                available_mb,
            } => {
                assert!(required_mb > available_mb);
                assert_eq!(available_mb, 50);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(err.to_string().contains("boş disk alanı"));
    }
}
