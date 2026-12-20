//! Per-terminal coalition isolation on macOS.
//!
//! On macOS, force-quitting a GUI process from the Dock (including "Stop
//! Running in Background") terminates every process in the same XNU coalition.
//! `setsid()` and `fork`/`exec` inherit the parent's coalition; only `launchd`
//! creates a new one. Starting the agent daemon and each terminal's shell via
//! a transient `launchd` job (with `AbandonProcessGroup = true`, then booting
//! out the job right away) gives each its own XNU coalition while leaving no
//! lingering jobs in `launchd`.

use std::{
    ffi::CString,
    io::{Read as _, Write as _},
    os::unix::{
        ffi::OsStrExt as _,
        fs::{OpenOptionsExt as _, PermissionsExt as _},
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
        net::{UnixListener, UnixStream},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use portable_pty::{Child, ChildKiller, CommandBuilder, ExitStatus};
use serde::{Deserialize, Serialize};

const DAEMON_LABEL_ENV: &str = "DEN_LAUNCHD_LABEL";
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const BUNDLE_ID: &str = "com.prisnap.den";

/// Enabled only by `den-agent daemon`: unit tests running inside the test
/// harness binary cannot re-exec themselves with `pty-exec`.
static ISOLATE_PTY: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);
/// The copy of the agent the daemon was started from, held while it runs.
static DAEMON_COPY: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

pub fn enable_pty_isolation() {
    ISOLATE_PTY.store(true, Ordering::Relaxed);
}

pub fn pty_isolation_enabled() -> bool {
    ISOLATE_PTY.load(Ordering::Relaxed)
}

/// If this daemon was started through our transient `launchd` job, forks into
/// a new session (keeping the fresh `launchd` coalition) and boots out the
/// transient job so nothing lingers in `launchctl list` even on SIGKILL.
/// Must be called at startup before any threads are spawned.
pub fn detach_from_launchd() {
    let Some(label) = std::env::var(DAEMON_LABEL_ENV).ok() else {
        return;
    };
    // SAFETY: called at daemon startup before spawning any threads.
    unsafe { std::env::remove_var(DAEMON_LABEL_ENV) };

    let pid = unsafe { libc::fork() };
    if pid > 0 {
        unsafe { libc::_exit(0) };
    }
    if pid == 0 {
        unsafe { libc::setsid() };
        bootout_async(&label);
        *DAEMON_COPY.lock().unwrap() = hold_copy();
    }
}

/// Holds the copy of the agent this process runs from for as long as it,
/// and whatever it runs, lives. A process `launchd` starts has the
/// permissions macOS gave that copy's app (the Downloads and Documents
/// folders, say) only while the copy is still on disk: once it's deleted,
/// opening them fails with "Operation not permitted". The app deletes the
/// copies of older builds, except the ones held (`remove_other_copies` in
/// the client).
fn hold_copy() -> Option<std::fs::File> {
    let file = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
    file.try_lock_shared().ok()?;
    Some(file)
}

/// The descriptor of the copy the daemon holds, to hand over to the agent
/// that replaces it: the process stays the one `launchd` started from it.
pub fn daemon_copy_fd() -> Option<i32> {
    use std::os::fd::AsRawFd as _;
    DAEMON_COPY.lock().unwrap().as_ref().map(|file| file.as_raw_fd())
}

/// The copy the agent before held, handed over.
pub fn adopt_daemon_copy(fd: i32) {
    // SAFETY: the agent before left it open for this one, which takes it once.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    *DAEMON_COPY.lock().unwrap() = Some(file);
}

fn bootout(label: &str) {
    let target = format!("gui/{}/{label}", uid());
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn bootout_async(label: &str) {
    let target = format!("gui/{}/{label}", uid());
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[derive(Serialize, Deserialize)]
struct PtySpec {
    tty: PathBuf,
    cwd: PathBuf,
    program: String,
    argv0: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    ready_sock: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LaunchdChild {
    pid: u32,
}

impl ChildKiller for LaunchdChild {
    fn kill(&mut self) -> std::io::Result<()> {
        match unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGHUP) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl Child for LaunchdChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if pid_exited(self.pid) {
            return Ok(Some(ExitStatus::with_exit_code(0)));
        }
        Ok(None)
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        wait_pid(self.pid)
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid)
    }
}

/// Starts a terminal's command in a fresh `launchd` coalition, attached to
/// `slave_path` (`/dev/ttysNNN`). Returns once the helper has forked, opened
/// the slave tty, and `exec`ed the target program (guaranteed by the CLOEXEC
/// handshake), and boots out the transient `launchd` job right away.
pub fn spawn_pty(term: proto::TermId, slave_path: &Path, cmd: &CommandBuilder) -> Result<LaunchdChild> {
    let exe = std::env::current_exe().context("could not find den-agent executable")?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let agent_pid = std::process::id();
    let label = format!("com.prisnap.den.term.{agent_pid}.{term}.{seq}");

    let (program, argv0, args) = resolve_program(cmd)?;
    let cwd = resolve_cwd(cmd);
    let env = collect_env(cmd);

    let spec_dir = spec_dir()?;
    let spec_path = spec_dir.join(format!("spec-{agent_pid}-{seq}.json"));
    let plist_path = spec_dir.join(format!("{label}.plist"));
    let ready_sock = ready_sock_path(agent_pid, seq);

    let _ = std::fs::remove_file(&ready_sock);
    let listener = UnixListener::bind(&ready_sock)
        .with_context(|| format!("could not bind ready socket {}", ready_sock.display()))?;
    let _ = std::fs::set_permissions(&ready_sock, std::fs::Permissions::from_mode(0o600));
    let _guard = RemoveFiles([&ready_sock, &spec_path, &plist_path]);

    let spec = PtySpec {
        tty: slave_path.to_path_buf(),
        cwd,
        program,
        argv0,
        args,
        env,
        ready_sock: ready_sock.clone(),
    };
    write_private(&spec_path, &serde_json::to_vec(&spec)?)?;

    let plist = build_pty_plist(&label, &exe, &spec_path);
    write_private(&plist_path, plist.as_bytes())?;

    let status = Command::new("/bin/launchctl")
        .args(["bootstrap", &format!("gui/{}", uid())])
        .arg(&plist_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not run launchctl bootstrap")?;
    let _ = std::fs::remove_file(&plist_path);
    anyhow::ensure!(status.success(), "launchctl bootstrap failed with {status}");

    let result = wait_ready(&listener);
    // The helper parent has exited and its child is in a new session inside
    // this job's fresh coalition (`AbandonProcessGroup = true`), so booting
    // out removes the job record immediately while leaving the shell alive in
    // its isolated coalition.
    bootout(&label);

    let pid = result?;
    Ok(LaunchdChild { pid })
}

/// Entry point of `den-agent pty-exec <spec>`: forks out of launchd's process
/// group so `setsid()` and `TIOCSCTTY` succeed, attaches stdin/stdout/stderr
/// to the tty, notifies the parent with the child PID, and `exec`s in place.
pub fn run_pty_exec(spec_path: &Path) -> Result<()> {
    let raw = std::fs::read(spec_path)
        .with_context(|| format!("could not read {}", spec_path.display()))?;
    let _ = std::fs::remove_file(spec_path);
    let spec: PtySpec = serde_json::from_slice(&raw)?;

    // launchd spawns jobs as process group leaders (`pgid == pid`), where
    // POSIX forbids `setsid()`. Forking once lets the child call `setsid()`
    // and acquire the tty as its controlling terminal while keeping the fresh
    // coalition created by launchd.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        if let Ok(mut sock) = UnixStream::connect(&spec.ready_sock) {
            let _ = sock.write_all(&0u32.to_le_bytes());
            let _ = sock.write_all(format!("fork: {err}").as_bytes());
            let _ = sock.flush();
        }
        return Err(err).context("fork failed");
    }
    if pid > 0 {
        unsafe { libc::_exit(0) };
    }

    client::raise_nofile();

    let mut sock = UnixStream::connect(&spec.ready_sock)
        .with_context(|| format!("could not connect to {}", spec.ready_sock.display()))?;
    set_cloexec(sock.as_raw_fd());

    let mut command = match prepare_tty_and_command(&spec) {
        Ok(command) => command,
        Err(err) => {
            let _ = sock.write_all(&0u32.to_le_bytes());
            let _ = sock.write_all(format!("{err:#}").as_bytes());
            let _ = sock.flush();
            return Err(err);
        }
    };

    // Report our PID before exec. Because `sock` has FD_CLOEXEC, a successful
    // exec closes it atomically (parent sees 4 bytes + EOF). If exec fails,
    // we write the error bytes after the PID so the parent gets the exact error.
    // The terminal's programs keep it open: the copy stays as long as any of
    // them runs.
    if let Some(file) = hold_copy() {
        use std::os::fd::IntoRawFd as _;
        let fd = file.into_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
        }
    }

    sock.write_all(&std::process::id().to_le_bytes())?;
    sock.flush()?;

    let err = command.exec();
    let _ = sock.write_all(format!("exec {}: {err}", spec.program).as_bytes());
    let _ = sock.flush();
    Err(err).with_context(|| format!("could not exec {}", spec.program))
}

fn prepare_tty_and_command(spec: &PtySpec) -> Result<Command> {
    if unsafe { libc::setsid() } < 0 {
        return Err(std::io::Error::last_os_error()).context("setsid failed");
    }

    let tty_c = CString::new(spec.tty.as_os_str().as_bytes()).context("invalid tty path")?;
    let tty_fd = unsafe { libc::open(tty_c.as_ptr(), libc::O_RDWR) };
    if tty_fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("could not open {}", spec.tty.display()));
    }
    if unsafe { libc::ioctl(tty_fd, libc::TIOCSCTTY as _, 0 as libc::c_int) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(tty_fd) };
        return Err(err).context("TIOCSCTTY failed");
    }
    for target in 0..=2 {
        if tty_fd != target && unsafe { libc::dup2(tty_fd, target) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(tty_fd) };
            return Err(err).context("dup2 tty failed");
        }
    }
    if tty_fd > 2 {
        unsafe { libc::close(tty_fd) };
    }

    // Restore standard signal handling in case launchd changed anything.
    unsafe {
        for sig in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGPIPE,
            libc::SIGTERM,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGCHLD,
        ] {
            libc::signal(sig, libc::SIG_DFL);
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
    }

    std::env::set_current_dir(&spec.cwd)
        .with_context(|| format!("could not chdir to {}", spec.cwd.display()))?;

    if let Some((_, path)) = spec.env.iter().rev().find(|(k, _)| k == "PATH") {
        // SAFETY: single-threaded helper process immediately before exec.
        unsafe { std::env::set_var("PATH", path) };
    }

    let mut command = Command::new(&spec.program);
    command.arg0(&spec.argv0);
    command.args(&spec.args);
    command.env_clear();
    command.envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    Ok(command)
}

/// Waits for any process (even a non-child owned by `launchd`) to exit via
/// macOS `kqueue` `EVFILT_PROC` / `NOTE_EXIT`.
pub fn wait_pid(pid: u32) -> std::io::Result<ExitStatus> {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(std::io::Error::last_os_error());
    }
    set_cloexec(kq);
    // SAFETY: newly created file descriptor owned by this scope.
    let kq = unsafe { OwnedFd::from_raw_fd(kq) };

    let change = libc::kevent {
        ident: pid as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    let mut registering = true;

    loop {
        let (changelist, nchanges) = if registering { (&change as *const _, 1) } else { (std::ptr::null(), 0) };
        let res = unsafe { libc::kevent(kq.as_raw_fd(), changelist, nchanges, &mut event, 1, std::ptr::null()) };
        if res < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(ExitStatus::with_exit_code(0));
            }
            return Err(err);
        }
        registering = false;
        if res == 0 {
            continue;
        }
        if event.flags & libc::EV_ERROR != 0 {
            if event.data == libc::ESRCH as isize {
                return Ok(ExitStatus::with_exit_code(0));
            }
            return Err(std::io::Error::from_raw_os_error(event.data as i32));
        }
        let status = event.data as libc::c_int;
        return if libc::WIFEXITED(status) {
            Ok(ExitStatus::with_exit_code(libc::WEXITSTATUS(status) as u32))
        } else {
            Ok(ExitStatus::with_signal("killed"))
        };
    }
}

pub fn pid_exited(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != -1 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn wait_ready(listener: &UnixListener) -> Result<u32> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for launchd terminal helper");
        }
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as libc::c_int;
        let res = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if res < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(std::io::Error::last_os_error()).context("poll ready socket");
        }
        if res == 0 {
            bail!("timed out waiting for launchd terminal helper");
        }
        break;
    }

    let (mut stream, _) = listener.accept().context("accept ready socket")?;
    let _ = stream.set_read_timeout(Some(READY_TIMEOUT));
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).context("read ready socket")?;
    if buf.len() < 4 {
        bail!("launchd terminal helper exited without reporting its pid");
    }
    let pid = u32::from_le_bytes(buf[..4].try_into().unwrap());
    if pid == 0 || buf.len() > 4 {
        let message = String::from_utf8_lossy(&buf[4..]);
        bail!("{message}");
    }
    Ok(pid)
}

fn resolve_program(cmd: &CommandBuilder) -> Result<(String, String, Vec<String>)> {
    if cmd.is_default_prog() {
        let shell = cmd.get_shell();
        let basename = shell.rsplit('/').next().unwrap_or(&shell);
        return Ok((shell.clone(), format!("-{basename}"), Vec::new()));
    }
    let argv = cmd.get_argv();
    let Some((first, rest)) = argv.split_first() else {
        bail!("empty terminal command");
    };
    let program = first.to_string_lossy().into_owned();
    let args = rest.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    Ok((program.clone(), program, args))
}

fn resolve_cwd(cmd: &CommandBuilder) -> PathBuf {
    if let Some(cwd) = cmd.get_cwd() {
        let path = PathBuf::from(cwd);
        if path.is_dir() {
            return path;
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

fn collect_env(cmd: &CommandBuilder) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = cmd
        .iter_full_env_as_str()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if !env.iter().any(|(k, _)| k == "SHELL") {
        env.push(("SHELL".to_string(), cmd.get_shell()));
    }
    env
}

fn spec_dir() -> Result<PathBuf> {
    let dir = proto::state_dir()
        .map(|d| d.join("launchd"))
        .unwrap_or_else(|_| std::env::temp_dir().join(format!("den-launchd-{}", uid())));
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    Ok(dir)
}

fn ready_sock_path(agent_pid: u32, seq: u64) -> PathBuf {
    let name = format!("den-p-{agent_pid}-{seq}.sock");
    let candidate = std::env::temp_dir().join(&name);
    // macOS sun_path is 104 bytes including the trailing NUL.
    if candidate.as_os_str().len() < 100 {
        candidate
    } else {
        PathBuf::from("/tmp").join(name)
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

fn build_pty_plist(label: &str, exe: &Path, spec_path: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>Label</key><string>{}</string>\n\
           <key>AssociatedBundleIdentifiers</key><string>{BUNDLE_ID}</string>\n\
           <key>ProgramArguments</key>\n\
           <array>\n\
             <string>{}</string>\n\
             <string>pty-exec</string>\n\
             <string>{}</string>\n\
           </array>\n\
           <key>RunAtLoad</key><true/>\n\
           <key>ProcessType</key><string>Interactive</string>\n\
           <key>AbandonProcessGroup</key><true/>\n\
         </dict>\n\
         </plist>\n",
        xml_escape(label),
        xml_escape(&exe.to_string_lossy()),
        xml_escape(&spec_path.to_string_lossy()),
    )
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

fn set_cloexec(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

struct RemoveFiles<'a, const N: usize>([&'a Path; N]);

impl<const N: usize> Drop for RemoveFiles<'_, N> {
    fn drop(&mut self) {
        for path in self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}
