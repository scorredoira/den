//! What depends on the operating system. See "Platforms" in plan.md.

use std::{
    io::{Read, Write},
    path::Path,
};

use anyhow::Result;

/// A connection to the agent: its reading end, its writing end, and what
/// closes both.
pub type Socket = (Box<dyn Read + Send>, Box<dyn Write + Send>, crate::CloseStream);

/// Connects to the agent's local socket: one end for reading and one for writing.
#[cfg(unix)]
pub fn connect(socket: &Path) -> Result<Socket> {
    split(std::os::unix::net::UnixStream::connect(socket)?)
}

#[cfg(unix)]
pub(crate) fn split(stream: std::os::unix::net::UnixStream) -> Result<Socket> {
    let closer = stream.try_clone()?;
    let close = Box::new(move || {
        let _ = closer.shutdown(std::net::Shutdown::Both);
    });
    Ok((Box::new(stream.try_clone()?), Box::new(stream), close))
}

#[cfg(windows)]
pub fn connect(socket: &Path) -> Result<Socket> {
    let stream = crate::windows_pipe::Stream::connect(socket)?;
    let closer = stream.clone();
    Ok((Box::new(stream.clone()), Box::new(stream), Box::new(move || closer.close())))
}

/// Raises the process's open file descriptor soft limit (`RLIMIT_NOFILE`) so
/// macOS `launchd`'s default of 256 doesn't cap the daemon, UI, or terminal
/// shells. Never lowers an already higher limit.
#[cfg(unix)]
pub fn raise_nofile() {
    // 65536 covers thousands of terminals and watchers; fall back to macOS's
    // OPEN_MAX (10240) if a kernel configuration rejects higher soft limits.
    const TARGETS: &[libc::rlim_t] = &[65_536, 10_240];

    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    for &target in TARGETS {
        let desired = if limit.rlim_max == libc::RLIM_INFINITY {
            target
        } else {
            target.min(limit.rlim_max)
        };
        if limit.rlim_cur >= desired {
            return;
        }
        let next = libc::rlimit { rlim_cur: desired, rlim_max: limit.rlim_max };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &next) } == 0 {
            return;
        }
    }
}

#[cfg(not(unix))]
pub fn raise_nofile() {}

/// Starts the agent daemon. It detaches itself from the app's session, so it
/// survives the app closing. On macOS, it starts through `launchd` so the
/// daemon gets a coalition of its own and force-quitting the app doesn't kill
/// it; if no GUI `launchd` domain is available (e.g. an SSH session), it falls
/// back to spawning directly.
pub fn spawn_daemon(agent_bin: &Path, log: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    if spawn_daemon_launchd(agent_bin, log).is_ok() {
        return Ok(());
    }

    let log = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    let mut command = std::process::Command::new(agent_bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No inherited console; the agent owns the ConPTY sessions independently.
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log)
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn spawn_daemon_launchd(agent_bin: &Path, log: &Path) -> Result<()> {
    use std::{
        os::unix::fs::OpenOptionsExt as _,
        process::{Command, Stdio},
        sync::atomic::{AtomicU64, Ordering},
    };

    unsafe extern "C" {
        fn getuid() -> u32;
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    // Ensure the log file exists and is writable before handing its path to launchd.
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(log)?;

    let uid = unsafe { getuid() };
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let label = format!("com.prisnap.den.agent.{}.{seq}", std::process::id());
    let dir = log.parent().unwrap_or_else(|| Path::new("/tmp"));
    let plist_path = dir.join(format!("{label}.plist"));

    let mut plist = String::new();
    plist.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    plist.push_str(&format!("  <key>Label</key><string>{}</string>\n", xml_escape(&label)));
    plist.push_str("  <key>AssociatedBundleIdentifiers</key><string>com.prisnap.den</string>\n");
    plist.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    plist.push_str(&format!("    <string>{}</string>\n", xml_escape(&agent_bin.to_string_lossy())));
    plist.push_str("    <string>daemon</string>\n  </array>\n");
    plist.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
    for (key, value) in std::env::vars() {
        if key == "DEN_LAUNCHD_LABEL" || key.is_empty() {
            continue;
        }
        plist.push_str(&format!(
            "    <key>{}</key><string>{}</string>\n",
            xml_escape(&key),
            xml_escape(&value)
        ));
    }
    plist.push_str(&format!(
        "    <key>DEN_LAUNCHD_LABEL</key><string>{}</string>\n  </dict>\n",
        xml_escape(&label)
    ));
    plist.push_str("  <key>RunAtLoad</key><true/>\n");
    plist.push_str("  <key>ProcessType</key><string>Interactive</string>\n");
    plist.push_str("  <key>AbandonProcessGroup</key><true/>\n");
    plist.push_str("  <key>StandardInPath</key><string>/dev/null</string>\n");
    plist.push_str("  <key>StandardOutPath</key><string>/dev/null</string>\n");
    plist.push_str(&format!(
        "  <key>StandardErrorPath</key><string>{}</string>\n",
        xml_escape(&log.to_string_lossy())
    ));
    plist.push_str("</dict>\n</plist>\n");

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&plist_path)?;
    file.write_all(plist.as_bytes())?;
    drop(file);

    let status = Command::new("/bin/launchctl")
        .args(["bootstrap", &format!("gui/{uid}")])
        .arg(&plist_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(&plist_path);

    let status = status?;
    anyhow::ensure!(status.success(), "launchctl bootstrap failed with {status}");
    Ok(())
}

#[cfg(target_os = "macos")]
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

#[cfg(all(test, unix))]
mod tests {
    use super::raise_nofile;

    #[test]
    fn raises_nofile_soft_limit_without_lowering() {
        let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) }, 0);

        raise_nofile();

        let mut after = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) }, 0);
        let floor = if after.rlim_max == libc::RLIM_INFINITY {
            10_240
        } else {
            10_240.min(after.rlim_max)
        };
        assert!(after.rlim_cur >= before.rlim_cur, "must not lower soft limit: {} < {}", after.rlim_cur, before.rlim_cur);
        assert!(after.rlim_cur >= floor, "soft limit {} stayed below {}", after.rlim_cur, floor);
    }
}
