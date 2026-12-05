//! `:gate <cmd...>` — machine-wide build semaphore.
//!
//! Runs the command only while holding one of `XC_BUILD_SLOTS` (default 2)
//! flock slots, so parallel worktrees queue instead of all compiling at once.
//! Commands that pass the same `-derivedDataPath` also run one at a time,
//! since concurrent builds into one DerivedData fail with "database is locked".
//! `XC_BUILD_GATE=0` runs the command ungated. The exit code is the command's.

use crate::error::{Result, XcDevError};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_SLOTS: usize = 2;
const POLL: Duration = Duration::from_millis(500);
const ACTIONS: &[&str] = &[
    "build",
    "test",
    "build-for-testing",
    "test-without-building",
    "archive",
    "clean",
];

static CHILD: AtomicI32 = AtomicI32::new(0);

pub fn run(cmd: &[String]) -> Result<i32> {
    if cmd.is_empty() {
        return Err(XcDevError::Other("`:gate` requires a command".into()));
    }
    if std::env::var("XC_BUILD_GATE").as_deref() == Ok("0") {
        return spawn_and_wait(cmd);
    }
    let slots = std::env::var("XC_BUILD_SLOTS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SLOTS)
        .max(1);
    let dir = lock_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;

    let dd = derived_data_arg(cmd);
    // Held (not read) until the command exits; dropping it releases the lock.
    let _worktree = match &dd {
        Some(d) => Some(lock_worktree(d)?),
        None => None,
    };
    let slot = acquire(&dir, slots)?;
    slot.set_len(0).ok();
    writeln!(&slot, "{}", describe(cmd, dd.as_deref())).ok();

    let code = spawn_and_wait(cmd);
    slot.set_len(0).ok();
    code
}

fn lock_dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("XC_BUILD_GATE_DIR") {
        return Ok(PathBuf::from(d));
    }
    let home = std::env::var("HOME").map_err(|_| XcDevError::Other("HOME is not set".into()))?;
    Ok(Path::new(&home).join("Library/Caches/xc-dev-gate"))
}

fn derived_data_arg(cmd: &[String]) -> Option<String> {
    cmd.windows(2)
        .find(|w| w[0] == "-derivedDataPath")
        .map(|w| w[1].clone())
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| io_err(path, e))
}

fn try_lock(f: &File) -> Result<bool> {
    // SAFETY: flock on a valid, owned fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EWOULDBLOCK) | Some(libc::EINTR) => Ok(false),
        _ => Err(XcDevError::Other(format!("flock: {err}"))),
    }
}

fn lock_worktree(dd: &str) -> Result<File> {
    let path = PathBuf::from(format!("{}.gate.lock", dd.trim_end_matches('/')));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let f = open_lock(&path)?;
    if try_lock(&f)? {
        return Ok(f);
    }
    say("another build is using this DerivedData, waiting");
    let started = Instant::now();
    while !try_lock(&f)? {
        std::thread::sleep(POLL);
    }
    say(&format!(
        "DerivedData free after {}s",
        started.elapsed().as_secs()
    ));
    Ok(f)
}

fn acquire(dir: &Path, slots: usize) -> Result<File> {
    let started = Instant::now();
    let mut announced = false;
    loop {
        for i in 0..slots {
            let f = open_lock(&dir.join(format!("slot-{i}.lock")))?;
            if try_lock(&f)? {
                if announced {
                    say(&format!(
                        "got build slot {i} after {}s",
                        started.elapsed().as_secs()
                    ));
                }
                return Ok(f);
            }
        }
        if !announced {
            let mut msg = format!("all {slots} build slots busy, waiting:");
            for h in holders(dir, slots) {
                msg.push_str(&format!("\n  {h}"));
            }
            say(&msg);
            announced = true;
        }
        std::thread::sleep(POLL);
    }
}

fn holders(dir: &Path, slots: usize) -> Vec<String> {
    (0..slots)
        .filter_map(|i| std::fs::read_to_string(dir.join(format!("slot-{i}.lock"))).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn describe(cmd: &[String], dd: Option<&str>) -> String {
    let action = cmd[1..]
        .iter()
        .find(|a| ACTIONS.contains(&a.as_str()))
        .map(String::as_str)
        .unwrap_or("build");
    let place = match dd {
        Some(d) => d
            .trim_end_matches('/')
            .trim_end_matches("/.xc-dev/DerivedData")
            .to_string(),
        None => std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    };
    let since = chrono::Local::now().format("%H:%M:%S");
    format!("pid {} {action} {place} since {since}", std::process::id())
}

/// "note:" lines survive xcbeautify, which drops other unrecognized output.
fn say(msg: &str) {
    for line in msg.lines() {
        eprintln!("note: xc-dev gate: {line}");
    }
}

extern "C" fn forward(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn spawn_and_wait(cmd: &[String]) -> Result<i32> {
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .spawn()
        .map_err(|e| XcDevError::Other(format!("{}: {e}", cmd[0])))?;
    CHILD.store(child.id() as i32, Ordering::Relaxed);
    // SAFETY: installing plain handlers; `forward` only calls kill.
    unsafe {
        let handler = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGHUP, handler);
        // Terminal Ctrl-C already reaches the child through the process group.
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let status = child
        .wait()
        .map_err(|e| XcDevError::Other(format!("wait: {e}")))?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

fn io_err(path: &Path, e: std::io::Error) -> XcDevError {
    XcDevError::Other(format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_derived_data_arg() {
        let cmd = v(&[
            "xcodebuild",
            "-scheme",
            "X",
            "-derivedDataPath",
            "/w/.xc-dev/DerivedData",
        ]);
        assert_eq!(
            derived_data_arg(&cmd).as_deref(),
            Some("/w/.xc-dev/DerivedData")
        );
        assert_eq!(derived_data_arg(&v(&["xcodebuild", "build"])), None);
    }

    #[test]
    fn describe_names_action_and_worktree() {
        let cmd = v(&[
            "xcodebuild",
            "-scheme",
            "Pulse",
            "-derivedDataPath",
            "/w/.xc-dev/DerivedData",
            "build",
        ]);
        let d = describe(&cmd, derived_data_arg(&cmd).as_deref());
        assert!(d.contains(" build /w since "), "{d}");
        let d = describe(&v(&["xcodebuild", "test", "-scheme", "PulseTests"]), None);
        assert!(d.contains(" test "), "{d}");
    }
}
