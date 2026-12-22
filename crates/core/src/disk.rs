use std::path::Path;

use crate::error::{CoreError, Result};

const BYTES_PER_MB: u64 = 1024 * 1024;
/// Estimated bitrate for 1080p Kick VOD (~8 Mbps = 1 MB/s) plus margin.
const ESTIMATED_BYTES_PER_SEC: f64 = 1_000_000.0;
const SAFETY_FLOOR_BYTES: u64 = 256 * BYTES_PER_MB;
const UNKNOWN_DURATION_ESTIMATE_BYTES: u64 = 2 * 1024 * BYTES_PER_MB;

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
    match duration_sec {
        Some(d) if d.is_finite() && d > 0.0 => {
            let raw = (d.max(60.0) * ESTIMATED_BYTES_PER_SEC) as u64;
            let with_margin = raw.saturating_add(raw / 3);
            with_margin.saturating_add(SAFETY_FLOOR_BYTES)
        }
        _ => UNKNOWN_DURATION_ESTIMATE_BYTES,
    }
}

pub fn ensure_disk_space(
    checker: &dyn DiskSpaceChecker,
    target_dir: &Path,
    duration_sec: Option<f64>,
) -> Result<()> {
    let required = estimate_required_bytes(duration_sec);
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
fn query_available_bytes(_path: &Path) -> Result<u64> {
    Ok(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_grows_with_duration_and_margin() {
        let short = estimate_required_bytes(Some(120.0));
        let long = estimate_required_bytes(Some(7200.0));
        assert!(short >= SAFETY_FLOOR_BYTES);
        assert!(long > short);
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
