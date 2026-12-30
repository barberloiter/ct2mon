use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

/// Holds the flock for the lifetime of the process; dropping it releases the lock.
/// Kept alive by `main` so a second `ct2mon` sees it and exits instead of spawning
/// a competing monitor (the Ctrl+Shift+Esc shortcut reuses the running instance).
pub struct InstanceLock {
    _file: File,
}

pub enum Acquire {
    Acquired(InstanceLock),
    AlreadyRunning { pid: Option<u32>, path: PathBuf },
}

/// Lock file location, mirroring the path `ct2mon-launch` checks before launching:
/// `$XDG_RUNTIME_DIR/ct2mon.lock`, falling back to `$XDG_CACHE_HOME` / `~/.cache`.
pub fn lock_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir.join("ct2mon.lock");
        }
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".cache")
        });
    base.join("ct2mon").join("ct2mon.lock")
}

pub fn acquire() -> io::Result<Acquire> {
    let path = lock_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&path)?;

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        // On Linux EWOULDBLOCK == EAGAIN: another process already holds the lock.
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            let mut text = String::new();
            let _ = file.read_to_string(&mut text);
            let pid = text.trim().parse::<u32>().ok();
            return Ok(Acquire::AlreadyRunning { pid, path });
        }
        return Err(err);
    }

    // The lock is ours now; record the holder pid so a rejected instance can report it.
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();

    Ok(Acquire::Acquired(InstanceLock { _file: file }))
}
