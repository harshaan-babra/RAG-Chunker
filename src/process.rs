//! Runs external converters (pandoc, pdftohtml, soffice) with a timeout that also kills
//! the helpers they fork.

use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, process::Command};

use crate::convert::ConvertError;

/// A fresh path in the temp dir, unique across processes and concurrent requests.
pub fn temp_path(suffix: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("olympia-{}-{seq}{suffix}", std::process::id()))
}

/// Wall-clock cap per converter run, so one hostile or huge upload can't hold a worker forever.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Runs a converter, feeding `input` on stdin and returning stdout.
pub async fn run(program: &'static str, args: &[&str], input: &[u8]) -> Result<String, ConvertError> {
    run_for(program, args, input, TIMEOUT).await
}

async fn run_for(program: &'static str, args: &[&str], input: &[u8], timeout: Duration) -> Result<String, ConvertError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group, so a timeout also reaches helpers it forks (soffice runs soffice.bin).
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id();

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = tokio::spawn(async move { stdin.write_all(&input).await });
    let Ok(out) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        if let Some(pid) = pid {
            // SAFETY: plain syscall; the group id is the child's pid, set by process_group(0).
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
        return Err(ConvertError::Timeout(program));
    };
    let out = out?;

    if !out.status.success() {
        return Err(ConvertError::Tool(program, String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    writer.await.map_err(std::io::Error::other)??;
    Ok(String::from_utf8(out.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_converter_times_out() {
        let started = std::time::Instant::now();
        let err = run_for("sleep", &["5"], b"", Duration::from_millis(200)).await.unwrap_err();
        assert!(matches!(err, ConvertError::Timeout("sleep")), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));

        // Processes the converter forked die with it.
        let pid_file = temp_path(".pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let err = run_for("sh", &["-c", &script], b"", Duration::from_millis(300)).await.unwrap_err();
        assert!(matches!(err, ConvertError::Timeout("sh")), "{err:?}");
        let grandchild: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let _ = std::fs::remove_file(&pid_file);
        tokio::time::sleep(Duration::from_millis(100)).await;
        // SAFETY: signal 0 only checks whether the process exists.
        assert_ne!(unsafe { libc::kill(grandchild, 0) }, 0, "forked process survived the timeout");
    }
}
