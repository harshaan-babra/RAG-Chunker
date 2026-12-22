//! Runs external converters (pandoc, pdftohtml, soffice) with a timeout that also kills
//! the helpers they fork.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, process::Command};

use crate::convert::ConvertError;

/// A private temp directory, deleted with everything in it when dropped. Drop also runs when
/// a request is cancelled mid-conversion (client gone), so uploads never pile up on disk.
pub struct TempDir(PathBuf);

impl TempDir {
    pub async fn new() -> std::io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("olympia-{}-{seq}", std::process::id()));
        // Fails if the path exists, and 0700 keeps other users out, so no one can plant a
        // file or symlink where an upload is about to be written.
        tokio::fs::DirBuilder::new().mode(0o700).create(&path).await?;
        Ok(TempDir(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// SIGKILLs a converter's process group when dropped, unless disarmed with None.
struct KillGroup(Option<u32>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: plain syscall; the group id is the child's pid, set by process_group(0).
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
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
        // Own process group, so a kill also reaches helpers it forks (soffice runs soffice.bin).
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    // kill_on_drop only reaches the direct child; this kills the whole group when the run ends
    // early, on timeout or because the request was cancelled.
    let mut group = KillGroup(child.id());

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = tokio::spawn(async move { stdin.write_all(&input).await });
    let Ok(out) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        return Err(ConvertError::Timeout(program));
    };
    // The child has exited and its pid may be reused: never signal that group now.
    group.0 = None;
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
        let dir = TempDir::new().await.unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let err = run_for("sh", &["-c", &script], b"", Duration::from_millis(300)).await.unwrap_err();
        assert!(matches!(err, ConvertError::Timeout("sh")), "{err:?}");
        let grandchild: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // SAFETY: signal 0 only checks whether the process exists.
        assert_ne!(unsafe { libc::kill(grandchild, 0) }, 0, "forked process survived the timeout");
    }
    #[tokio::test]
    async fn temp_dir_is_removed_when_the_request_is_cancelled() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let request = tokio::spawn(async move {
            let dir = TempDir::new().await.unwrap();
            std::fs::write(dir.path().join("upload"), b"data").unwrap();
            tx.send(dir.path().to_path_buf()).unwrap();
            std::future::pending::<()>().await; // a converter that is still running
        });
        let path = rx.await.unwrap();
        assert!(path.join("upload").exists());

        // What axum does when the client disconnects: the handler's future is dropped.
        request.abort();
        let _ = request.await;
        assert!(!path.exists(), "temp dir survived the cancelled request");
    }
    #[tokio::test]
    async fn cancelled_converter_takes_its_forked_helpers_down() {
        let dir = TempDir::new().await.unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let run = tokio::spawn(async move { run_for("sh", &["-c", &script], b"", TIMEOUT).await });
        while !pid_file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await; // let the shell finish writing
        let helper: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();

        // What axum does when the client disconnects: the handler's future is dropped.
        run.abort();
        let _ = run.await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        // SAFETY: signal 0 only checks whether the process exists.
        assert_ne!(unsafe { libc::kill(helper, 0) }, 0, "forked helper survived the cancelled request");
    }
}
