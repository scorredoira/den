//! Connection to a server's agent over SSH: uses the system `ssh` (with
//! `~/.ssh/config`, keys, agent and ProxyJump) and, if the server doesn't have
//! this version's agent, uploads it over the same connection (compressed:
//! it's a few MB, and a home uplink takes seconds for each). On Windows a
//! `wsl:<distro>` destination goes through `wsl.exe` the same way (`wsl.rs`).

use std::{
    io::Write as _,
    net::{Ipv4Addr, Ipv6Addr, TcpListener},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use proto::{PROTOCOL, Request, Response};

use crate::Client;

/// Name, next to the app, of the agent built for Linux x86_64 servers.
pub const AGENT_LINUX_X86_64: &str = "den-agent-linux-x86_64";

/// Server folder (relative to its `$HOME`) where the agent is installed.
const REMOTE_DIR: &str = ".local/share/den";

/// Common options: never prompt for passwords (keys or agent), and detect a
/// dropped connection in about 45 s.
const OPTIONS: [&str; 8] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Shared master connection: opening more streams to the server is instant.
#[cfg(unix)]
const CONTROL_PATH: &str = "ControlPath=~/.ssh/den-%C";

/// Ensures the master connection. It's created separately with no input or
/// output: if the first regular `ssh` created it, staying in the background it
/// would hold on to its output and whoever reads it would never finish.
#[cfg(unix)]
fn ensure_master(destination: &str) -> Result<()> {
    let status = Command::new("ssh")
        .args(OPTIONS)
        .args(["-o", "ControlMaster=auto", "-o", CONTROL_PATH, "-o", "ControlPersist=10m", "-N", "-f"])
        .arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not run ssh")?;
    if !status.success() {
        bail!("could not connect to {destination} over SSH (SSH key or agent?)");
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_master(_destination: &str) -> Result<()> { Ok(()) }

/// A destination `ssh` would take for one of its options (`-oProxyCommand=…`),
/// which run commands here, is refused.
fn check_destination(destination: &str) -> Result<()> {
    if destination.starts_with('-') {
        bail!("{destination:?} is not an SSH destination");
    }
    Ok(())
}

fn ssh_command() -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

/// `ssh` that uses the master connection if it exists (and its own otherwise).
/// The next argument is the command to run there.
fn ssh(destination: &str) -> Command {
    #[cfg(windows)]
    if let Some(distro) = crate::wsl::distro(destination) {
        return crate::wsl::shell(distro);
    }
    let mut command = ssh_command();
    command.args(OPTIONS);
    #[cfg(unix)]
    command.args(["-o", "ControlMaster=no", "-o", CONTROL_PATH]);
    command.arg(destination);
    command
}

/// `script` as the server's login shell should get it: run by `sh`, since
/// that shell may not be a POSIX one (fish). WSL runs it with `sh` already.
#[cfg_attr(unix, allow(unused_variables))]
fn in_sh(destination: &str, script: &str) -> String {
    #[cfg(windows)]
    if crate::wsl::distro(destination).is_some() {
        return script.to_string();
    }
    format!("sh -c '{}'", script.replace('\'', r"'\''"))
}

fn run(destination: &str, script: &str, input: Option<&[u8]>) -> Result<String> {
    let mut child = ssh(destination)
        .arg(in_sh(destination, script))
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run ssh")?;
    // A write fails when the remote command stops reading (it failed): its
    // stderr says why, rather than "Broken pipe".
    let written = input.map(|input| child.stdin.take().expect("stdin").write_all(input));
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "ssh {destination}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written.transpose().context("could not send the input to ssh")?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Installs the agent on the server (if needed) and returns its path there
/// and the path of the matching local binary. `agents` is the folder with the
/// agents for other systems. `step` is told what it's doing.
fn install(destination: &str, agents: &Path, step: &dyn Fn(&'static str)) -> Result<(String, std::path::PathBuf)> {
    let system = run(destination, "uname -sm", None)?;
    let name = match system.trim() {
        "Linux x86_64" => AGENT_LINUX_X86_64,
        other => bail!("server system not supported yet: {other}"),
    };
    // Next to the app in development; in `Den.app`, in `Contents/Resources`
    // (`Contents/MacOS` may only contain macOS code, because of signing).
    let local = [agents.join(name), agents.join("../Resources").join(name)]
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or_else(|| agents.join(name));
    let id = crate::fingerprint(&local)
        .with_context(|| format!("missing the agent for the server: {}", local.display()))?;
    let remote = format!("{REMOTE_DIR}/den-agent-{PROTOCOL}-{id}");
    // Whether it's there and, if not, whether the server can unpack gzip.
    let present = run(
        destination,
        &format!("test -x {remote} && echo si || {{ command -v gzip >/dev/null && echo gzip || echo raw; }}"),
        None,
    )?;
    let present = present.trim();
    if present != "si" {
        step("uploading the agent…");
        let binary = std::fs::read(&local).with_context(|| format!("could not read {}", local.display()))?;
        if proto::build_id(&binary) != id {
            bail!("the agent for the server changed while connecting: {}", local.display());
        }
        let (unpack, payload) = if present == "gzip" {
            ("gzip -dc", gzip(&binary)?)
        } else {
            ("cat", binary)
        };
        run(
            destination,
            // Old versions are deleted: an agent still using them doesn't notice.
            // Each upload writes to a PID-unique `.part` file so concurrent
            // connections don't overwrite or delete each other's upload.
            &format!(
                "mkdir -p {REMOTE_DIR} && part=\"{remote}.$$.part\" \
                 && ({{ {unpack} > \"$part\" && chmod +x \"$part\" && mv \"$part\" {remote}; }} || {{ rm -f \"$part\"; exit 1; }}) \
                 && find {REMOTE_DIR} -maxdepth 1 -name \"den-agent-*\" ! -path {remote} ! -name \"*.part\" -delete"
            ),
            Some(&payload),
        )
        .context("could not upload the agent")?;
        step("starting the agent…");
    }
    Ok((remote, local))
}

/// `bytes` as `gzip -dc` reads them.
fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

/// Connects to the agent on `destination` (a name from `~/.ssh/config` or
/// `user@host`), installing it if needed. `step` is told what it's doing
/// when it isn't just connecting (uploading the agent takes a while).
pub fn connect_ssh(destination: &str, agents: &Path, step: &dyn Fn(&'static str)) -> Result<Arc<Client>> {
    check_destination(destination)?;
    ensure_master(destination)?;
    let (remote, local) = install(destination, agents, step)?;
    let mut process = ssh(destination)
        .arg(format!("{remote} bridge"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run ssh")?;
    let reader = process.stdout.take().expect("stdout");
    let writer = process.stdin.take().expect("stdin");
    let client = Client::from_stream(Box::new(reader), Box::new(writer), Some(process), None, Some(destination.to_string()));
    match client.request_within(Request::Hello { protocol: PROTOCOL }, crate::ANSWER_TIMEOUT)? {
        #[cfg_attr(unix, allow(unused_variables))]
        Response::Hello { protocol, pid } if protocol == PROTOCOL => {
            #[cfg(windows)]
            if let Some(distro) = crate::wsl::distro(destination) {
                crate::wsl::hold(distro, pid)?;
            }
            // `ssh` runs the agent from the home folder: so does the path.
            client.check_version(&local, || Some(std::path::Path::new("~").join(&remote)))?;
            Ok(client)
        }
        other => bail!("the agent on {destination} does not speak protocol {PROTOCOL}: {other:?}"),
    }
}

/// An `http(s)` URL pointing at the machine it was seen on.
pub(crate) struct LoopbackUrl<'a> {
    scheme: &'a str,
    /// As written in the URL (`[::1]` with its brackets).
    host: &'a str,
    pub port: u16,
    /// Everything after the port: path, query and fragment.
    rest: &'a str,
}

impl<'a> LoopbackUrl<'a> {
    pub fn parse(url: &'a str) -> Option<Self> {
        let (scheme, after) = url.split_once("://")?;
        let default_port = match scheme {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(end);
        let (host, port) = match authority.rfind(':') {
            Some(colon) if !authority[colon..].contains(']') => (&authority[..colon], Some(&authority[colon + 1..])),
            _ => (authority, None),
        };
        let port = match port {
            Some(port) => port.parse().ok()?,
            None => default_port,
        };
        let loopback = match host.trim_start_matches('[').trim_end_matches(']') {
            "localhost" | "0.0.0.0" | "::" => true,
            host => host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
        };
        loopback.then_some(Self { scheme, host, port, rest })
    }

    /// Where the server should connect: `0.0.0.0` and `[::]` listen on every
    /// address, loopback among them.
    fn target_host(&self) -> &str {
        match self.host {
            "0.0.0.0" => "127.0.0.1",
            "[::]" => "[::1]",
            host => host,
        }
    }

    /// The URL on this machine, where the server's port is `port`.
    pub fn with_port(&self, port: u16) -> String {
        let host = match self.host {
            "0.0.0.0" | "[::]" => "localhost",
            host => host,
        };
        format!("{}://{host}:{port}{}", self.scheme, self.rest)
    }
}

/// Whether nothing on this machine listens on `port`, on IPv4 or IPv6 (only
/// "in use" counts: a machine without IPv6 can't bind `::1` at all).
fn port_free(port: u16) -> bool {
    let in_use = |result: std::io::Result<TcpListener>| {
        matches!(result, Err(err) if err.kind() == std::io::ErrorKind::AddrInUse)
    };
    !in_use(TcpListener::bind((Ipv4Addr::LOCALHOST, port))) && !in_use(TcpListener::bind((Ipv6Addr::LOCALHOST, port)))
}

/// Forwards the URL's port on the server to a port on this machine through
/// the master connection, and returns the local port: the same one if it's
/// free (dev servers often check the `Host` or put the port in redirects),
/// any free one otherwise.
#[cfg(unix)]
pub(crate) fn forward(destination: &str, url: &LoopbackUrl) -> Result<Forward> {
    check_destination(destination)?;
    // `-O forward` or `-O cancel` of the same forwarding.
    let control = |operation: &str, local: u16| {
        let mut command = Command::new("ssh");
        command
            .args(OPTIONS)
            .args(["-o", CONTROL_PATH, "-O", operation, "-L"])
            .arg(format!("{local}:{}:{}", url.target_host(), url.port))
            .arg(destination)
            .stdin(Stdio::null());
        command
    };
    let add = |local: u16| -> Result<Forward> {
        let output = control("forward", local).output().context("could not run ssh")?;
        if !output.status.success() {
            bail!(
                "could not forward port {} of {destination}: {}",
                url.port,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Forward { port: local, process: None, cancel: Some(control("cancel", local)) })
    };
    if port_free(url.port)
        && let Ok(forward) = add(url.port)
    {
        return Ok(forward);
    }
    add(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?.port())
}

/// A port forwarded, until dropped. A Windows tunnel has its own SSH
/// process; otherwise the master connection forwards it until `cancel`.
pub(crate) struct Forward {
    pub port: u16,
    process: Option<std::process::Child>,
    cancel: Option<Command>,
}

impl Drop for Forward {
    fn drop(&mut self) {
        if let Some(child) = self.process.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Not waited for here: dropping a client mustn't wait for ssh.
        if let Some(mut cancel) = self.cancel.take()
            && let Ok(mut child) = cancel.stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        {
            std::thread::spawn(move || child.wait());
        }
    }
}

#[cfg(windows)]
pub(crate) fn forward(destination: &str, url: &LoopbackUrl) -> Result<Forward> {
    check_destination(destination)?;
    use std::{net::TcpStream, time::{Duration, Instant}};
    // WSL2 already forwards the distro's localhost.
    if crate::wsl::distro(destination).is_some() {
        return Ok(Forward { port: url.port, process: None, cancel: None });
    }
    let port = if port_free(url.port) { url.port } else {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?.port()
    };
    let child = ssh_command().args(OPTIONS)
        .args(["-N", "-o", "ExitOnForwardFailure=yes", "-L"])
        .arg(format!("127.0.0.1:{port}:{}:{}", url.target_host(), url.port))
        .arg(destination)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let mut forward = Forward { port, process: Some(child), cancel: None };
    let start = Instant::now();
    loop {
        if let Some(status) = forward.process.as_mut().unwrap().try_wait()? {
            bail!("SSH port forwarding failed ({status})");
        }
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() { return Ok(forward); }
        if start.elapsed() > Duration::from_secs(10) { bail!("SSH port forwarding timed out"); }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::LoopbackUrl;

    /// The upload is unpacked on the server with `gzip -dc`.
    #[test]
    #[cfg(unix)]
    fn the_upload_unpacks_with_gzip() {
        use std::io::Write as _;
        let binary: Vec<u8> = (0..200_000u32).flat_map(|n| (n % 251).to_le_bytes()).collect();
        let packed = super::gzip(&binary).unwrap();
        assert!(packed.len() < binary.len() / 2);
        let mut child = std::process::Command::new("gzip")
            .arg("-dc")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&packed).unwrap();
        assert_eq!(child.wait_with_output().unwrap().stdout, binary);
    }

    /// What the server's shell gets runs in `sh` as written, quotes and all.
    #[test]
    #[cfg(unix)]
    fn scripts_run_in_sh() {
        let script = super::in_sh("server", r#"x='it'\''s'; echo "$x" | tr a-z A-Z"#);
        let output = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "IT'S\n");
    }

    #[test]
    fn an_option_is_no_destination() {
        assert!(super::check_destination("-oProxyCommand=touch /tmp/x").is_err());
        assert!(super::check_destination("user@host").is_ok());
        assert!(super::check_destination("wsl:Ubuntu").is_ok());
    }

    #[test]
    fn parses_loopback_urls() {
        let url = LoopbackUrl::parse("http://localhost:5173/app?x=1").unwrap();
        assert_eq!((url.port, url.target_host()), (5173, "localhost"));
        assert_eq!(url.with_port(5174), "http://localhost:5174/app?x=1");

        let url = LoopbackUrl::parse("http://0.0.0.0:8000").unwrap();
        assert_eq!((url.port, url.target_host()), (8000, "127.0.0.1"));
        assert_eq!(url.with_port(8000), "http://localhost:8000");

        let url = LoopbackUrl::parse("http://[::1]:3000/").unwrap();
        assert_eq!((url.port, url.target_host()), (3000, "[::1]"));
        assert_eq!(LoopbackUrl::parse("https://127.0.0.1/").unwrap().port, 443);

        assert!(LoopbackUrl::parse("https://example.com:8080/").is_none());
        assert!(LoopbackUrl::parse("http://192.168.1.10:8080/").is_none());
        assert!(LoopbackUrl::parse("ftp://localhost:21/").is_none());
    }
}
