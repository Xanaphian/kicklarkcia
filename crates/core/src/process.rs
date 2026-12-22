use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::error::{CoreError, Result};

pub const DEFAULT_STDERR_TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPaths {
    pub yt_dlp: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub agy: PathBuf,
}

impl Default for ToolPaths {
    fn default() -> Self {
        Self {
            yt_dlp: PathBuf::from("yt-dlp"),
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            agy: PathBuf::from("agy"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr_tail: String,
}

/// Runs an external program with an argument list (never via a shell),
/// sets `kill_on_drop(true)`, captures stdout, and retains a bounded tail of stderr.
pub async fn run_command_capture(
    program: &Path,
    args: &[OsString],
    max_stderr_bytes: usize,
) -> Result<CommandOutput> {
    run_command_capture_in_dir(program, args, None, max_stderr_bytes).await
}

/// Runs an external program with an optional working directory (never via a shell),
/// sets `kill_on_drop(true)`, captures stdout, and retains a bounded tail of stderr.
pub async fn run_command_capture_in_dir(
    program: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    max_stderr_bytes: usize,
) -> Result<CommandOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = cmd.spawn().map_err(|err| map_spawn_error(program, err))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Internal("stdout borusu alınamadı.".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Internal("stderr borusu alınamadı.".to_string()))?;

    let (stdout_res, stderr_res, status_res) = tokio::join!(
        read_all_utf8(stdout_pipe),
        read_bounded_tail(stderr_pipe, max_stderr_bytes),
        child.wait()
    );

    let stdout = stdout_res?;
    let stderr_tail = stderr_res?;
    let status = status_res?;

    Ok(CommandOutput {
        status_code: status.code(),
        success: status.success(),
        stdout,
        stderr_tail,
    })
}

/// Runs an external program without a shell, streaming stdout lines (split on `\n` or `\r`)
/// to `on_line`, while capturing a bounded tail of stderr.
pub async fn run_command_streaming<F>(
    program: &Path,
    args: &[OsString],
    max_stderr_bytes: usize,
    mut on_line: F,
) -> Result<CommandOutput>
where
    F: FnMut(&str) + Send,
{
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|err| map_spawn_error(program, err))?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Internal("stdout borusu alınamadı.".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Internal("stderr borusu alınamadı.".to_string()))?;

    let stdout_fut = async move {
        let mut buf = [0u8; 4096];
        let mut line_buf = Vec::new();
        loop {
            let n = stdout_pipe.read(&mut buf).await?;
            if n == 0 {
                if !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf);
                    on_line(line.trim());
                    line_buf.clear();
                }
                break;
            }
            for &b in &buf[..n] {
                if b == b'\n' || b == b'\r' {
                    if !line_buf.is_empty() {
                        let line = String::from_utf8_lossy(&line_buf);
                        on_line(line.trim());
                        line_buf.clear();
                    }
                } else if line_buf.len() < 8192 {
                    line_buf.push(b);
                }
            }
        }
        Ok::<(), std::io::Error>(())
    };

    let (stdout_res, stderr_res, status_res) = tokio::join!(
        stdout_fut,
        read_bounded_tail(stderr_pipe, max_stderr_bytes),
        child.wait()
    );

    stdout_res?;
    let stderr_tail = stderr_res?;
    let status = status_res?;

    Ok(CommandOutput {
        status_code: status.code(),
        success: status.success(),
        stdout: String::new(),
        stderr_tail,
    })
}

fn map_spawn_error(program: &Path, err: std::io::Error) -> CoreError {
    if err.kind() == ErrorKind::NotFound {
        CoreError::ToolNotFound {
            tool: program.display().to_string(),
        }
    } else {
        CoreError::Io(err)
    }
}

async fn read_all_utf8<R: AsyncRead + Unpin>(mut reader: R) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn read_bounded_tail<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<String> {
    let cap = max_bytes.max(1);
    let mut tail = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..n]);
        if tail.len() > cap.saturating_mul(2) {
            let drain_count = tail.len() - cap;
            tail.drain(..drain_count);
        }
    }

    if tail.len() > cap {
        let drain_count = tail.len() - cap;
        tail.drain(..drain_count);
    }

    Ok(String::from_utf8_lossy(&tail).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_tail_keeps_last_bytes() {
        let data = b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec();
        let tail = read_bounded_tail(std::io::Cursor::new(data), 10)
            .await
            .expect("tail read");
        assert_eq!(tail, "qrstuvwxyz");
    }
}
