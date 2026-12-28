//! Shared helpers: atomic writes, JSON loading, and calls that can block forever on a misbehaving volume
//! (a wedged USB bridge, a stalled FSKit driver, or a pending macOS privacy
//! prompt all make `open()` sleep in the kernel).

use crate::darwin_io;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Write a file so that it is either complete or absent: temporary file in
/// the same folder, flush to stable media, rename. With `replace: false` an
/// existing file is never overwritten.
pub fn write_atomic(path: &Path, data: &[u8], replace: bool) -> io::Result<()> {
    let tmp = path.with_file_name(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("rollvault")));
    let res = File::create(&tmp)
        .and_then(|mut f| f.write_all(data).and_then(|_| darwin_io::full_fsync(&f)))
        .and_then(|_| if replace { fs::rename(&tmp, path) } else { darwin_io::rename_no_replace(&tmp, path) });
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    if let Some(parent) = path.parent() {
        let _ = darwin_io::fsync_dir(parent);
    }
    Ok(())
}

/// Read one of the app's own JSON files. `None` when it does not exist. A
/// file that cannot be read or parsed is renamed to `<name>.corrupt-<time>`
/// first, so the next save cannot destroy it.
pub fn load_json_or_backup<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let err = match fs::read(path) {
        Ok(data) => match serde_json::from_slice(&data) {
            Ok(v) => return Some(v),
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => e.to_string(),
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let backup = path.with_file_name(format!("{name}.corrupt-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    eprintln!("[rollvault] {} is unreadable ({err}); kept as {}", path.display(), backup.display());
    let _ = fs::rename(path, &backup);
    None
}

/// Whether a path read from a file (an MHL manifest, a chain) stays inside
/// the folder it is joined to: relative, with no `..`.
pub fn is_safe_rel(rel: &str) -> bool {
    !rel.is_empty() && !rel.contains('\0') && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
}

pub fn human_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1e12 {
        format!("{:.2} TB", f / 1e12)
    } else if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.0} KB", f / 1e3)
    } else {
        format!("{b} B")
    }
}

/// Run `f` on a helper thread and give up after `timeout`. When it times
/// out the helper thread is left behind (it is stuck in the kernel and
/// cannot be cancelled) and `None` is returned.
pub fn run_with_timeout<T, F>(timeout: Duration, f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("rv-timeout".into()).spawn(move || {
        let _ = tx.send(f());
    });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(timeout).ok()
}

/// `Command::output()` with a deadline; the child is killed on timeout.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = PipeReader::spawn(stdout);
    let err_reader = PipeReader::spawn(stderr);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output { status, stdout: out_reader.finish(), stderr: err_reader.finish() })
}

/// Drains a child's pipe on its own thread. A grandchild (Chrome's helpers)
/// can inherit the pipe and keep it open after the child exits, so the end
/// of the stream is only waited for briefly.
struct PipeReader {
    data: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl PipeReader {
    const GRACE: Duration = Duration::from_secs(2);

    fn spawn(pipe: Option<impl Read + Send + 'static>) -> PipeReader {
        let data = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        let sink = data.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 64 * 1024];
            if let Some(mut p) = pipe {
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut v) = sink.lock() {
                                v.extend_from_slice(&chunk[..n]);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(());
        });
        PipeReader { data, done }
    }

    fn finish(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(Self::GRACE);
        self.data.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }
}

fn epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64 + 1
}

/// Marks when a thread entered a potentially blocking system call, so a
/// supervisor can tell "slow but working" from "stuck in the kernel"
/// (a yanked USB drive, a hung NAS).
#[derive(Default)]
pub struct Busy(std::sync::atomic::AtomicU64);

pub struct BusyGuard<'a>(&'a Busy);

impl Busy {
    pub fn enter(&self) -> BusyGuard<'_> {
        self.0.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        BusyGuard(self)
    }

    /// How long the current call has been running (zero when idle).
    pub fn stuck_for(&self) -> Duration {
        let start = self.0.load(std::sync::atomic::Ordering::Relaxed);
        if start == 0 { Duration::ZERO } else { Duration::from_millis(now_ms().saturating_sub(start)) }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.0.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Run `f` on its own thread. Returns `None` if `f` stays inside one busy
/// section longer than `stall` (the thread is then abandoned).
pub fn supervised<T, F>(stall: Duration, f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&Busy) -> T + Send + 'static,
{
    let busy = std::sync::Arc::new(Busy::default());
    let b2 = busy.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rv-supervised".into())
        .spawn(move || {
            let _ = tx.send(f(&b2));
        })
        .ok()?;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(v) => return Some(v),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if busy.stuck_for() > stall {
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_returns_none_for_slow_work() {
        let r = run_with_timeout(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(500));
            1
        });
        assert!(r.is_none());
        assert_eq!(run_with_timeout(Duration::from_secs(2), || 7), Some(7));
    }

    #[test]
    fn supervised_abandons_stuck_work_only() {
        let slow_but_progressing = supervised(Duration::from_millis(150), |b| {
            for _ in 0..6 {
                let _g = b.enter();
                std::thread::sleep(Duration::from_millis(60));
            }
            7
        });
        assert_eq!(slow_but_progressing, Some(7));
        let stuck = supervised(Duration::from_millis(150), |b| {
            let _g = b.enter();
            std::thread::sleep(Duration::from_secs(3));
            1
        });
        assert_eq!(stuck, None);
    }

    #[test]
    fn command_timeout_kills_child() {
        let start = Instant::now();
        let r = output_with_timeout(Command::new("/bin/sleep").arg("5"), Duration::from_millis(200));
        assert!(r.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        let ok = output_with_timeout(Command::new("/bin/echo").arg("hi"), Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "hi");
    }

    #[test]
    fn output_survives_a_grandchild_holding_the_pipe() {
        let start = Instant::now();
        let out = output_with_timeout(Command::new("/bin/sh").args(["-c", "echo hi; sleep 8 &"]), Duration::from_secs(20)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
        assert!(start.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn large_output_is_complete() {
        let out = output_with_timeout(Command::new("/usr/bin/head").args(["-c", "3000000", "/dev/zero"]), Duration::from_secs(20)).unwrap();
        assert_eq!(out.stdout.len(), 3_000_000);
    }

    #[test]
    fn atomic_write_respects_replace() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.json");
        write_atomic(&p, b"1", false).unwrap();
        assert!(write_atomic(&p, b"2", false).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"1");
        write_atomic(&p, b"3", true).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"3");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "no temporary file left");
    }

    #[test]
    fn unreadable_json_is_kept_aside() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("history.json");
        assert_eq!(load_json_or_backup::<Vec<u32>>(&p), None);
        fs::write(&p, b"[1,2").unwrap();
        assert_eq!(load_json_or_backup::<Vec<u32>>(&p), None);
        assert!(!p.exists());
        let kept = fs::read_dir(d.path()).unwrap().next().unwrap().unwrap();
        assert!(kept.file_name().to_string_lossy().starts_with("history.json.corrupt-"));
        assert_eq!(fs::read(kept.path()).unwrap(), b"[1,2");
        fs::write(&p, b"[1,2]").unwrap();
        assert_eq!(load_json_or_backup::<Vec<u32>>(&p), Some(vec![1, 2]));
    }

    #[test]
    fn unsafe_relative_paths() {
        for ok in ["A.MP4", "PRIVATE/M4ROOT/CLIP/C0001.MP4", "..name.mp4"] {
            assert!(is_safe_rel(ok), "{ok}");
        }
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a\0b"] {
            assert!(!is_safe_rel(bad), "{bad:?}");
        }
    }
}
