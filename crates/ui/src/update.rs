//! Keeping an installed den on its latest release: every few hours (unless
//! turned off in Settings) or with Check for Updates, it asks GitHub for the
//! latest release and, if it's newer, installs it in the background in place
//! of this one. It never restarts by itself: the title bar says there's an
//! update, and its button asks before restarting into it. Workspaces and
//! their tabs reopen as they were, and terminals live in the agent, so
//! they're still there after restarting.
//!
//! Only an installed app updates: `Den.app` on macOS, or what the Linux
//! package's `install.sh` installed. On Windows it only checks: a newer
//! release is downloaded by hand. A build run from `target` doesn't.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use gpui_kit::{App, Global};

pub const RELEASES: &str = "https://github.com/scorredoira/den/releases";

/// The public half of the key the release workflow signs `SHA256SUMS`
/// with. A checksum from the same place as the archive only tells a damaged
/// download; the signature tells a release that wasn't made by that
/// workflow, even if it reached the repository's releases.
const RELEASE_KEY: &str = include_str!("../../../packaging/minisign.pub");

/// The first check, once the app has settled.
const FIRST_CHECK: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// How this den was installed, which is what an update replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Install {
    /// `…/Den.app` on macOS.
    Bundle(PathBuf),
    /// `<data>/den/app/den`, by the Linux package's `install.sh`.
    Linux(PathBuf),
    /// Windows' release, extracted or put in place by `install.ps1`: a
    /// newer one is only announced, to download by hand.
    Manual,
}

/// Where updating is at, for About.
#[derive(Clone, Default, PartialEq)]
pub enum Status {
    /// Not checked yet.
    #[default]
    Idle,
    Checking,
    /// The latest release, which is this one or older.
    UpToDate(String),
    Failed(String),
    /// A build run from `target`: it doesn't update.
    NotInstalled,
    /// Installed: restarting runs it.
    Ready(String),
    /// A newer release, to download by hand (Windows).
    Available(String),
}

#[derive(Default)]
pub struct Updates {
    pub status: Status,
    /// What to start once the app has quit, when restarting into it.
    relaunch: Option<Vec<String>>,
    restarting: bool,
}

impl Global for Updates {}

impl Updates {
    /// The version installed and waiting for the restart.
    pub fn ready(&self) -> Option<&str> {
        match &self.status {
            Status::Ready(version) => Some(version),
            _ => None,
        }
    }

    /// The newer release there is to download by hand.
    pub fn available(&self) -> Option<&str> {
        match &self.status {
            Status::Available(version) => Some(version),
            _ => None,
        }
    }
}

/// Where updating is at.
pub fn status(cx: &App) -> Status {
    cx.try_global::<Updates>().map(|updates| updates.status.clone()).unwrap_or_default()
}

/// Starts checking for updates in the background: shortly after starting,
/// then every few hours, while Settings has it on.
pub fn init(cx: &mut App) {
    cx.set_global(Updates::default());
    // Before an update can move them.
    let _ = crate::agent::agents_dir();
    let Some(install) = install() else {
        cx.global_mut::<Updates>().status = Status::NotInstalled;
        return;
    };
    // The previous build's, kept for it until it restarted into this one.
    if let Some(previous) = kept(&install) {
        cx.background_executor().spawn(async move {
            let _ = std::fs::remove_dir_all(previous);
        })
        .detach();
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(FIRST_CHECK).await;
        loop {
            cx.update(|cx| {
                if crate::config::Config::get(cx).checks_for_updates() {
                    check_now(cx);
                }
            });
            cx.background_executor().timer(CHECK_EVERY).await;
        }
    })
    .detach();
}

/// Asks for the latest release now and, if it's newer, installs it for the
/// next start. Check for Updates, and the periodic check.
pub fn check_now(cx: &mut App) {
    let Some(install) = install() else {
        cx.default_global::<Updates>().status = Status::NotInstalled;
        cx.refresh_windows();
        return;
    };
    let updates = cx.default_global::<Updates>();
    if matches!(updates.status, Status::Checking | Status::Ready(_)) {
        return;
    }
    updates.status = Status::Checking;
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx.background_executor().spawn(async move { check_and_install(&install) }).await;
        cx.update(|cx| {
            let updates = cx.global_mut::<Updates>();
            match result {
                Ok(Checked::UpToDate(latest)) => updates.status = Status::UpToDate(latest),
                Ok(Checked::Available(version)) => updates.status = Status::Available(version),
                Ok(Checked::Installed(version, relaunch)) => {
                    updates.status = Status::Ready(version);
                    updates.relaunch = Some(relaunch);
                }
                Err(err) => updates.status = Status::Failed(format!("{err:#}")),
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Quits (asking about unsaved files, as Cmd-Q does) and starts the
/// updated app.
pub fn restart(cx: &mut App) {
    cx.default_global::<Updates>().restarting = true;
    crate::app::quit(cx);
}

/// Reload Window: quits as Cmd-Q does (asking about unsaved files) and
/// starts again, the update if one is waiting, else this same build.
pub fn reload(cx: &mut App) {
    let updates = cx.default_global::<Updates>();
    if updates.relaunch.is_none() {
        updates.relaunch = this_app();
    }
    restart(cx);
}

/// How to start this build again.
fn this_app() -> Option<Vec<String>> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    Some(match install_of(&exe) {
        Some(Install::Bundle(bundle)) => vec!["open".into(), "-a".into(), bundle.to_string_lossy().into_owned()],
        _ => vec![exe.to_string_lossy().into_owned()],
    })
}

/// The quit dialog was cancelled: no restart until asked again.
pub fn cancel_restart(cx: &mut App) {
    cx.default_global::<Updates>().restarting = false;
}

/// Right before quitting: if restarting into an update, starts it once
/// this process is gone, so it doesn't find this one still running.
pub fn relaunch_if_restarting(cx: &App) {
    let Some(updates) = cx.try_global::<Updates>() else {
        return;
    };
    let (true, Some(relaunch)) = (updates.restarting, &updates.relaunch) else {
        return;
    };
    #[cfg(not(windows))]
    let mut command = {
        let script = r#"pid=$1; shift; while kill -0 "$pid" 2>/dev/null; do sleep 0.1; done; exec "$@""#;
        let mut command = Command::new("sh");
        command.args(["-c", script, "sh", &std::process::id().to_string()]).args(relaunch);
        command
    };
    // No `sh` on Windows (Reload Window; updates there are by hand).
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let quote = |arg: &String| format!("'{}'", arg.replace('\'', "''"));
        let (exe, args) = relaunch.split_first().expect("something to start");
        let mut start = format!("Start-Process -FilePath {}", quote(exe));
        if !args.is_empty() {
            start += &format!(" -ArgumentList {}", args.iter().map(quote).collect::<Vec<_>>().join(","));
        }
        let script = format!("Wait-Process -Id {} -ErrorAction SilentlyContinue; {start}", std::process::id());
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", &script]).creation_flags(CREATE_NO_WINDOW);
        command
    };
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(err) = spawned {
        eprintln!("update: could not restart: {err}");
    }
}

/// `true` with a `v1.2.3` newer than this build. A prerelease never updates
/// anything, nor is it updated.
fn is_newer(latest: &str, current: &str) -> bool {
    let release = |version: &str| -> Option<[u64; 3]> {
        let version = version.strip_prefix('v').unwrap_or(version);
        let mut parts = version.split('.').map(|part| part.parse().ok());
        let release = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(release)
    };
    match (release(latest), release(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

fn install() -> Option<Install> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    install_of(&exe)
}

/// Where an update keeps the running build's files until it restarts: the
/// agents it connects to and uploads to servers, which must be its own.
fn kept(install: &Install) -> Option<PathBuf> {
    match install {
        Install::Bundle(bundle) => {
            let name = bundle.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            Some(bundle.with_file_name(format!(".{name}.old")))
        }
        Install::Linux(exe) => Some(exe.with_file_name(".previous")),
        Install::Manual => None,
    }
}

fn install_of(exe: &Path) -> Option<Install> {
    if cfg!(target_os = "macos") {
        let bundle = exe.ancestors().find(|dir| dir.extension().is_some_and(|ext| ext == "app"))?;
        return Some(Install::Bundle(bundle.to_path_buf()));
    }
    let app = exe.parent()?;
    let named = |path: Option<&Path>, name: &str| path.and_then(Path::file_name).is_some_and(|file| file == name);
    // On Windows, anywhere but inside a build's `target` (its tests run
    // from `target\debug\deps`).
    if cfg!(windows) {
        return (!exe.ancestors().any(|dir| named(Some(dir), "target"))).then_some(Install::Manual);
    }
    (cfg!(target_os = "linux") && named(Some(app), "app") && named(app.parent(), "den"))
        .then(|| Install::Linux(exe.to_path_buf()))
}

/// The tag of the latest release: where GitHub's "latest" link lands.
fn latest() -> Result<String> {
    let output = Command::new("curl")
        .args(["-fsSLI", "-o", if cfg!(windows) { "NUL" } else { "/dev/null" }, "-w", "%{url_effective}", &format!("{RELEASES}/latest")])
        .stderr(Stdio::piped())
        .output()
        .context("could not run curl")?;
    if !output.status.success() {
        bail!("could not reach GitHub: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let url = String::from_utf8_lossy(&output.stdout);
    Ok(url.trim().rsplit('/').next().unwrap_or_default().to_string())
}

/// What a check found.
enum Checked {
    /// Nothing newer: the latest release.
    UpToDate(String),
    /// A newer one, to download by hand.
    Available(String),
    /// A newer one installed, and what starts it.
    Installed(String, Vec<String>),
}

/// Installs the latest release if it's newer, or only says so where it
/// can't be installed from here.
fn check_and_install(install: &Install) -> Result<Checked> {
    let tag = latest()?;
    let version = tag.trim_start_matches('v').to_string();
    if !is_newer(&tag, env!("CARGO_PKG_VERSION")) {
        return Ok(Checked::UpToDate(version));
    }
    let (platform, extension) = match install {
        Install::Bundle(_) => ("macos", "zip"),
        Install::Linux(_) => ("linux", "tar.gz"),
        Install::Manual => return Ok(Checked::Available(version)),
    };
    let label = format!("den-{version}-{platform}-{}", std::env::consts::ARCH);
    let archive_name = format!("{label}.{extension}");
    let work = tempdir()?;
    let result = (|| {
        let archive = work.join(&archive_name);
        download(&format!("{RELEASES}/download/{tag}/{archive_name}"), &archive)?;
        let sums = work.join("SHA256SUMS");
        download(&format!("{RELEASES}/download/{tag}/SHA256SUMS"), &sums)?;
        let signature = work.join("SHA256SUMS.minisig");
        download(&format!("{RELEASES}/download/{tag}/SHA256SUMS.minisig"), &signature)?;
        let sums = std::fs::read(&sums)?;
        verify_signature(RELEASE_KEY, &sums, &std::fs::read_to_string(&signature)?, &tag)?;
        let expected = String::from_utf8(sums)?
            .lines()
            .find_map(|line| {
                let (sum, name) = line.split_once(char::is_whitespace)?;
                (name.trim().trim_start_matches('*') == archive_name).then(|| sum.to_lowercase())
            })
            .with_context(|| format!("{archive_name} is not in SHA256SUMS"))?;
        if sha256(&archive)? != expected {
            bail!("{archive_name} does not match its checksum");
        }
        match install {
            Install::Bundle(bundle) => {
                let relaunch = replace_bundle(&archive, bundle, &work)?;
                if let Some(old) = kept(install) {
                    crate::agent::agents_moved(old.join("Contents/MacOS"));
                }
                Ok(relaunch)
            }
            Install::Linux(exe) => {
                run(Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&work))?;
                let agents = crate::agent::agents_dir()?;
                let previous = kept(install).context("nowhere to keep the agents")?;
                keep_agents(&agents, &previous)?;
                run(Command::new("sh").arg(work.join(&label).join("install.sh")))?;
                crate::agent::agents_moved(previous);
                Ok(vec![exe.to_string_lossy().into_owned()])
            }
            // Announced above, never downloaded.
            Install::Manual => bail!("this den is updated by hand"),
        }
    })();
    let _ = std::fs::remove_dir_all(&work);
    Ok(Checked::Installed(version, result?))
}

/// Unpacks the release's `Den.app` beside `bundle` and swaps it in. The
/// running app keeps its files: the old bundle stays, hidden beside it (see
/// `kept`), until the next start, which is the new one.
fn replace_bundle(archive: &Path, bundle: &Path, work: &Path) -> Result<Vec<String>> {
    run(Command::new("ditto").args(["-x", "-k"]).arg(archive).arg(work))?;
    let unpacked = work.join("Den.app");
    if !unpacked.join("Contents/MacOS/den").is_file() {
        bail!("the release has no Den.app");
    }
    let parent = bundle.parent().context("the app is not in a folder")?;
    let name = bundle.file_name().context("the app has no name")?.to_string_lossy().into_owned();
    // Copied next to it first: a rename only works within a disk.
    let staged = parent.join(format!(".{name}.update"));
    let old = parent.join(format!(".{name}.old"));
    let _ = std::fs::remove_dir_all(&staged);
    let _ = std::fs::remove_dir_all(&old);
    run(Command::new("ditto").arg(&unpacked).arg(&staged))?;
    if let Err(err) = sign_locally(&staged) {
        eprintln!("could not sign the update with this Mac's certificate, it keeps the release's: {err:#}");
    }
    std::fs::rename(bundle, &old).with_context(|| format!("could not replace {}", bundle.display()))?;
    if let Err(err) = std::fs::rename(&staged, bundle) {
        let _ = std::fs::rename(&old, bundle);
        return Err(err).with_context(|| format!("could not replace {}", bundle.display()));
    }
    Ok(vec!["open".into(), "-a".into(), bundle.to_string_lossy().into_owned()])
}

/// Signs the bundle with this Mac's certificate, as `install` does, when
/// there is one. The release is signed ad hoc, and macOS ties what the app
/// was allowed (Accessibility, Screen Recording) to an ad hoc signature's
/// exact build: every update would lose it. With a certificate it's tied to
/// the certificate, so it stays.
fn sign_locally(bundle: &Path) -> Result<()> {
    let output = Command::new("security").args(["find-identity", "-v", "-p", "codesigning"]).output()?;
    let identities = String::from_utf8_lossy(&output.stdout);
    let Some(identity) = signing_identity(&identities) else {
        return Ok(());
    };
    run(Command::new("codesign").args(["--force", "--sign", &identity]).arg(bundle.join("Contents/Helpers").join(crate::agent::AGENT_APP)))?;
    run(Command::new("codesign").args(["--force", "--sign", &identity]).arg(bundle))
}

/// The certificate to sign with, from `security find-identity`'s output:
/// a Developer ID, else an Apple Development one.
fn signing_identity(identities: &str) -> Option<String> {
    let names: Vec<&str> = identities.lines().filter_map(|line| line.split('"').nth(1)).collect();
    ["Developer ID Application", "Apple Development"]
        .iter()
        .find_map(|kind| names.iter().find(|name| name.starts_with(kind)))
        .map(|name| name.to_string())
}

/// Copies the agents in `from` to `to`, before `install.sh` puts the next
/// build's in their place.
fn keep_agents(from: &Path, to: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("den-agent") {
            std::fs::copy(entry.path(), to.join(entry.file_name()))
                .with_context(|| format!("could not keep {}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn download(url: &str, to: &Path) -> Result<()> {
    run(Command::new("curl").args(["-fsSL", "-o"]).arg(to).arg(url)).with_context(|| format!("could not download {url}"))
}

/// Checks that `sums` is the `SHA256SUMS` signed for `tag` by `key`. The
/// signed comment names the release, so the signed sums of another one
/// can't be passed off as this one's.
fn verify_signature(key: &str, sums: &[u8], signature: &str, tag: &str) -> Result<()> {
    let key = minisign_verify::PublicKey::decode(key).context("the release key is not valid")?;
    let signature = minisign_verify::Signature::decode(signature).context("the release's signature is not valid")?;
    key.verify(sums, &signature, false).context("SHA256SUMS is not signed by Den's release key")?;
    if signature.trusted_comment() != format!("den {tag} SHA256SUMS") {
        bail!("SHA256SUMS is signed for another release: {}", signature.trusted_comment());
    }
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .or_else(|_| Command::new("sha256sum").arg(path).output())
        .context("no shasum or sha256sum to check the download")?;
    if !output.status.success() {
        bail!("could not compute the checksum of {}", path.display());
    }
    let out = String::from_utf8_lossy(&output.stdout);
    Ok(out.split_whitespace().next().unwrap_or_default().to_lowercase())
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.stdin(Stdio::null()).output().context("could not run it")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{}", stderr.lines().last().unwrap_or("failed"));
    }
    Ok(())
}

/// A new folder only this user can enter: under a shared `/tmp`, a folder
/// with a name known in advance could be another user's, who could then swap
/// the archive after its checksum or the `install.sh` that is run.
fn tempdir() -> Result<PathBuf> {
    Ok(tempfile::Builder::new().prefix("den-update-").tempdir()?.keep())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key made for these tests only, and sums signed with it.
    const TEST_KEY: &str = "untrusted comment: minisign public key 1D468AA41E9C978B
RWSLl5wepIpGHfYQcqqq5qICb0We/Y11qdK9zOg1JzYGkU+XDgI/RiNj
";
    const SUMS: &str = "abc123  den-9.9.9-macos-aarch64.zip\n";
    const SIGNATURE: &str = "untrusted comment: signature from minisign secret key
RUSLl5wepIpGHbxfHbzwzFrPiGrXW43XYo3/APeIPXK+ce/H+pxVH810j1NUsKwdRbk/mZbm0O0pPVBIdUkw35NJT+MJwzhAQwE=
trusted comment: den v9.9.9 SHA256SUMS
xTXliG/BdamJkyXurYv5A7rPeoMf2alJJMKwXhqq+JPN9m6VZ4mFharriGWJsSiIJIr7F50b5ay16hRfK6bcCg==
";

    #[test]
    fn only_signed_sums_of_that_release_are_trusted() {
        verify_signature(TEST_KEY, SUMS.as_bytes(), SIGNATURE, "v9.9.9").unwrap();
        let changed = SUMS.replace("abc123", "abc124");
        assert!(verify_signature(TEST_KEY, changed.as_bytes(), SIGNATURE, "v9.9.9").is_err());
        assert!(verify_signature(TEST_KEY, SUMS.as_bytes(), SIGNATURE, "v9.9.10").is_err());
        assert!(verify_signature(RELEASE_KEY, SUMS.as_bytes(), SIGNATURE, "v9.9.9").is_err());
    }

    #[test]
    fn the_release_key_is_valid() {
        minisign_verify::PublicKey::decode(RELEASE_KEY).unwrap();
    }

    #[test]
    fn a_developer_id_is_preferred_to_sign_with() {
        let both = "  1) AB \"Apple Development: Me (X)\"\n  2) CD \"Developer ID Application: Me (Y)\"\n     2 valid identities found\n";
        assert_eq!(signing_identity(both).as_deref(), Some("Developer ID Application: Me (Y)"));
        let one = "  1) AB \"Apple Development: Me (X)\"\n     1 valid identities found\n";
        assert_eq!(signing_identity(one).as_deref(), Some("Apple Development: Me (X)"));
        assert_eq!(signing_identity("     0 valid identities found\n"), None);
    }

    #[test]
    fn only_a_later_release_is_newer() {
        assert!(is_newer("v0.1.5", "0.1.4"));
        assert!(is_newer("v0.2.0", "0.1.10"));
        assert!(is_newer("v0.1.10", "0.1.9"));
        assert!(!is_newer("v0.1.4", "0.1.4"));
        assert!(!is_newer("v0.1.3", "0.1.4"));
        // Prereleases neither update nor are updated.
        assert!(!is_newer("v0.2.0-beta.1", "0.1.4"));
        assert!(!is_newer("v0.2.0", "0.2.0-beta.1"));
        assert!(!is_newer("", "0.1.4"));
    }

    #[test]
    fn where_the_app_is_tells_how_it_was_installed() {
        if cfg!(target_os = "macos") {
            assert_eq!(
                install_of(Path::new("/Applications/Den.app/Contents/MacOS/den")),
                Some(Install::Bundle(PathBuf::from("/Applications/Den.app")))
            );
            assert_eq!(install_of(Path::new("/Users/u/den/target/release/den")), None);
        }
        if cfg!(target_os = "linux") {
            let exe = Path::new("/home/u/.local/share/den/app/den");
            assert_eq!(install_of(exe), Some(Install::Linux(exe.to_path_buf())));
            assert_eq!(install_of(Path::new("/home/u/den/target/release/den")), None);
        }
        if cfg!(windows) {
            assert_eq!(install_of(Path::new(r"C:\Users\u\AppData\Local\Programs\Den\den.exe")), Some(Install::Manual));
            assert_eq!(install_of(Path::new(r"C:\Users\u\den\target\release\den.exe")), None);
            assert_eq!(install_of(Path::new(r"C:\Users\u\den\target\debug\deps\den-0a1b.exe")), None);
        }
    }

    #[test]
    fn the_running_build_is_kept_beside_the_install() {
        assert_eq!(kept(&Install::Bundle("/Applications/Den.app".into())).unwrap(), Path::new("/Applications/.Den.app.old"));
        let exe = PathBuf::from("/home/u/.local/share/den/app/den");
        assert_eq!(kept(&Install::Linux(exe)).unwrap(), Path::new("/home/u/.local/share/den/app/.previous"));
        assert_eq!(kept(&Install::Manual), None);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod network {
    use super::*;

    /// Downloads a published release and swaps it into a bundle in a temporary folder.
    #[test]
    #[ignore = "downloads a release from GitHub"]
    fn installs_a_release_over_a_bundle() {
        let work = tempdir().unwrap();
        let apps = work.join("Applications");
        let bundle = apps.join("Den.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/old"), "").unwrap();
        let tag = "v0.1.4";
        let name = format!("den-0.1.4-macos-{}.zip", std::env::consts::ARCH);
        let archive = work.join(&name);
        download(&format!("{RELEASES}/download/{tag}/{name}"), &archive).unwrap();
        download(&format!("{RELEASES}/download/{tag}/SHA256SUMS"), &work.join("SHA256SUMS")).unwrap();
        let sums = std::fs::read_to_string(work.join("SHA256SUMS")).unwrap();
        assert!(sums.contains(&sha256(&archive).unwrap()));
        let unpack = work.join("unpack");
        std::fs::create_dir_all(&unpack).unwrap();
        let relaunch = replace_bundle(&archive, &bundle, &unpack).unwrap();
        assert!(bundle.join("Contents/MacOS/den").is_file());
        assert!(!bundle.join("Contents/MacOS/old").exists());
        // The old one stays until the next start, for the agents of the app still running.
        assert!(apps.join(".Den.app.old/Contents/MacOS/old").exists() && !apps.join(".Den.app.update").exists());
        assert_eq!(relaunch[..2], ["open", "-a"]);
        let _ = std::fs::remove_dir_all(&work);
    }
}
