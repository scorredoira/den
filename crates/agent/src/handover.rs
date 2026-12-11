//! An agent replaced by a newer one without closing its terminals: the
//! process runs the new binary (`exec`), so the programs in its terminals
//! are still its children, and the descriptors of their ptys stay open
//! across it. What the new one doesn't find in them (which terminal each is,
//! its screen) goes in a file it's told in `DEN_HANDOVER`.
//!
//! Agents of later versions read it: fields are only added, with a default.
//! Not on Windows, where the agent has no `exec`: there it restarts.

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use proto::TermId;
use serde::{Deserialize, Serialize};

const ENV: &str = "DEN_HANDOVER";

/// A descriptor, as `RawFd` is on Unix.
type RawFd = i32;

/// The file: this, then each of the `terms` in a frame of its own (a screen
/// with its history can be large).
#[derive(Serialize, Deserialize)]
struct Header {
    listener: RawFd,
    next_term: TermId,
    terms: usize,
    ide: Option<Ide>,
    #[serde(default)]
    copy: Option<RawFd>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Ide {
    pub fd: RawFd,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub struct Term {
    pub term: TermId,
    pub group: String,
    pub cwd: PathBuf,
    pub fd: RawFd,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    pub title: Option<String>,
    /// Its screen and history, as `snapshot` writes them.
    #[serde(with = "serde_bytes")]
    pub screen: Vec<u8>,
}

pub struct Handover {
    /// The socket it listened on: listening never stops, so a UI that
    /// reconnects meanwhile waits for the new agent instead of starting one.
    #[cfg_attr(windows, allow(dead_code))]
    pub listener: RawFd,
    pub next_term: TermId,
    pub terms: Vec<Term>,
    pub ide: Option<Ide>,
    /// The copy of the agent the daemon holds (`launchd::daemon_copy_fd`).
    pub copy: Option<RawFd>,
}

/// Runs `exe` in this process with `handover`; returns only if it couldn't,
/// with everything as it was.
#[cfg(unix)]
pub fn replace(exe: &Path, handover: &Handover) -> anyhow::Error {
    let file = match write(handover) {
        Ok(file) => file,
        Err(err) => return err,
    };
    let kept = handover.fds();
    // Only what's handed over reaches the new agent: anything else open
    // (connections, watchers, language servers' pipes) closes. A program
    // another thread starts between this and the `exec` (git for a slow
    // request, say) inherits them too: the window is short, and closing it
    // would take stopping every thread that may start one.
    for fd in open_fds() {
        set_cloexec(fd, !kept.contains(&fd));
    }
    // Always clear CLOEXEC on handed-over descriptors even if `open_fds()`
    // could not list them (e.g. a minimal container without `/dev/fd`).
    for &fd in &kept {
        set_cloexec(fd, false);
    }
    use std::os::unix::process::CommandExt as _;
    let err = std::process::Command::new(exe).arg("daemon").env(ENV, &file).exec();
    for fd in kept {
        set_cloexec(fd, true);
    }
    let _ = std::fs::remove_file(&file);
    anyhow::Error::new(err).context(format!("could not run {}", exe.display()))
}

/// What the agent this process was before handed over, if it was one. Taken
/// once, at the start: the terminals the new agent starts don't inherit it.
pub fn take() -> Option<Handover> {
    if cfg!(windows) {
        return None;
    }
    let path = std::env::var_os(ENV)?;
    // SAFETY: called first thing, before the agent starts any thread.
    unsafe { std::env::remove_var(ENV) };
    let read = read(Path::new(&path));
    let _ = std::fs::remove_file(&path);
    match read {
        Ok(handover) => {
            reclaim(&handover);
            Some(handover)
        }
        Err(err) => {
            eprintln!("could not read the terminals handed over: {err:#}");
            None
        }
    }
}

/// Handed over, the descriptors are this agent's again: no program it starts
/// (git, a language server, another terminal) inherits them, or one that
/// outlives it keeps the socket listening and the other terminals' ptys open.
fn reclaim(handover: &Handover) {
    #[cfg(unix)]
    for fd in handover.fds() {
        set_cloexec(fd, true);
    }
    #[cfg(windows)]
    let _ = handover;
}

impl Handover {
    /// The descriptors it hands over.
    #[cfg_attr(windows, allow(dead_code))]
    fn fds(&self) -> Vec<RawFd> {
        self.terms
            .iter()
            .map(|term| term.fd)
            .chain([self.listener])
            .chain(self.ide.as_ref().map(|ide| ide.fd))
            .chain(self.copy)
            .collect()
    }
}

/// The handed-over pty's descriptor, now this agent's.
#[cfg(unix)]
pub fn own(fd: RawFd) -> std::os::fd::OwnedFd {
    use std::os::fd::FromRawFd as _;
    // SAFETY: the agent before left it open for this one, which takes it once.
    unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
}

#[cfg(unix)]
fn write(handover: &Handover) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let dir = proto::state_dir()?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("handover-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    let mut out = std::io::BufWriter::new(file);
    let header = Header { listener: handover.listener, next_term: handover.next_term, terms: handover.terms.len(), ide: handover.ide.clone(), copy: handover.copy };
    proto::write_frame(&mut out, &header)?;
    for term in &handover.terms {
        proto::write_frame(&mut out, term)?;
    }
    out.into_inner().map_err(|err| err.into_error())?.sync_all()?;
    Ok(path)
}

fn read(path: &Path) -> Result<Handover> {
    let mut file = std::io::BufReader::new(File::open(path)?);
    let header: Header = proto::read_frame(&mut file)?.context("empty")?;
    let terms = (0..header.terms)
        .map(|_| proto::read_frame(&mut file)?.context("cut short"))
        .collect::<Result<_>>()?;
    Ok(Handover { listener: header.listener, next_term: header.next_term, terms, ide: header.ide, copy: header.copy })
}

/// This process's open descriptors past stdin, stdout and stderr.
#[cfg(unix)]
fn open_fds() -> Vec<RawFd> {
    let entries = std::fs::read_dir("/dev/fd").or_else(|_| std::fs::read_dir("/proc/self/fd"));
    let Ok(entries) = entries else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect()
}

#[cfg(unix)]
fn set_cloexec(fd: RawFd, on: bool) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let flags = if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC };
            libc::fcntl(fd, libc::F_SETFD, flags);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn cloexec(fd: RawFd) -> bool {
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    #[test]
    fn what_is_handed_over_closes_on_exec_again() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let [read, write] = fds;
        let ide = Ide { fd: write, token: String::new() };
        let handover = Handover { listener: read, next_term: 1, terms: Vec::new(), ide: Some(ide), copy: None };
        set_cloexec(read, false);
        set_cloexec(write, false);
        reclaim(&handover);
        assert!(cloexec(read) && cloexec(write));
        drop((own(read), own(write)));
    }
}
