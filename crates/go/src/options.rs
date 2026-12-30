//! CLI options and Go target resolution for `den go`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};

pub const USAGE: &str = "\
usage: den go --port P [--root DIR] [--wd DIR] [--build-flags FLAGS] [--env K=V] [--stop-on-entry] [--dlv PATH] [target [args...]] [-- args...]
       den go --port P [opts] test <file-or-pkg> [TestName] [args...] [-- args...]
       den go --port P [opts] exec <binary> [args...] [-- args...]
       den go --port P [opts] attach <pid>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Compile and debug a Go package (`dlv dap` mode `"debug"`).
    Debug { program: PathBuf },
    /// Compile and debug a Go test package (`dlv dap` mode `"test"`).
    Test { program: PathBuf, test_name: Option<String> },
    /// Debug a pre-compiled Go binary (`dlv dap` mode `"exec"`).
    Exec { program: PathBuf },
    /// Attach to a running Go process by PID (`dlv dap` mode `"local"`).
    Attach { pid: u32 },
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Port where the bridge listens for Den on 127.0.0.1 (`0` picks a free port).
    pub port: u16,
    /// Workspace root: protocol paths under this folder are sent relative to it.
    pub root: PathBuf,
    /// Working directory of the debugged Go process (defaults to `root`).
    pub wd: PathBuf,
    /// Launch or attach mode.
    pub mode: Mode,
    /// Arguments passed to the Go program (or test binary).
    pub args: Vec<String>,
    /// Extra flags passed to `go build` (e.g. `-tags=dev`).
    pub build_flags: Option<String>,
    /// Extra environment variables (`KEY=VALUE`) for the debugged process.
    pub env: Vec<(String, String)>,
    /// Stop at the entry of `main.main` (or the test function) on launch.
    pub stop_on_entry: bool,
    /// Explicit path to the `dlv` binary.
    pub dlv: Option<PathBuf>,
}

impl Options {
    pub fn parse(raw: &[String]) -> Result<Options> {
        let mut port = None;
        let mut root = None;
        let mut wd = None;
        let mut build_flags = None;
        let mut env = Vec::new();
        let mut stop_on_entry = false;
        let mut dlv = None;
        let mut positional = Vec::new();
        let mut program_args = Vec::new();

        let mut iter = raw.iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                program_args.extend(iter.cloned());
                break;
            }
            if !positional.is_empty() {
                positional.push(arg.clone());
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut value = || -> Result<String> {
                match &inline {
                    Some(value) => Ok(value.clone()),
                    None => iter.next().cloned().with_context(|| format!("{name} needs a value\n{USAGE}")),
                }
            };
            match name {
                "--port" => {
                    let text = value()?;
                    port = Some(text.parse::<u16>().with_context(|| format!("--port {text:?} is not a port"))?);
                }
                "--root" => root = Some(PathBuf::from(value()?)),
                "--wd" => wd = Some(PathBuf::from(value()?)),
                "--build-flags" => build_flags = Some(value()?),
                "--env" => {
                    let pair = value()?;
                    let (k, v) = pair
                        .split_once('=')
                        .with_context(|| format!("--env {pair:?}: expected KEY=VALUE"))?;
                    env.push((k.to_string(), v.to_string()));
                }
                "--stop-on-entry" => stop_on_entry = true,
                "--dlv" => dlv = Some(PathBuf::from(value()?)),
                "-h" | "--help" => bail!("{USAGE}"),
                other if other.starts_with('-') => bail!("unknown argument {other:?}\n{USAGE}"),
                _ => positional.push(arg.clone()),
            }
        }

        let port = port.with_context(|| format!("--port is missing\n{USAGE}"))?;
        let cwd = std::env::current_dir().context("the working directory")?;
        let root = match root {
            Some(r) => canonicalize_or_join(&cwd, &r)?,
            None => cwd.canonicalize().context("canonicalize working directory")?,
        };
        let wd = match wd {
            Some(w) => canonicalize_or_join(&root, &w)?,
            None => root.clone(),
        };

        let (mode, mut extra_args) = resolve_mode(&root, &positional)?;
        extra_args.extend(program_args);
        Ok(Options {
            port,
            root,
            wd,
            mode,
            args: extra_args,
            build_flags,
            env,
            stop_on_entry,
            dlv,
        })
    }
}

fn canonicalize_or_join(base: &Path, path: &Path) -> Result<PathBuf> {
    let full = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
    full.canonicalize().with_context(|| format!("path {}", full.display()))
}

fn resolve_mode(root: &Path, positional: &[String]) -> Result<(Mode, Vec<String>)> {
    let first = positional.first().map(String::as_str);
    match first {
        Some("test") => {
            let target = positional.get(1).map(String::as_str).unwrap_or(".");
            let (test_name, extra_start) = match positional.get(2) {
                Some(arg) if !arg.is_empty() && !arg.starts_with('-') => (Some(arg.clone()), 3),
                Some(_) => (None, 2),
                None => (None, 2),
            };
            let program = resolve_package_dir(root, target);
            let extra = positional.get(extra_start..).unwrap_or_default().to_vec();
            Ok((Mode::Test { program, test_name }, extra))
        }
        Some("exec") => {
            let bin = positional.get(1).with_context(|| format!("exec needs a binary path\n{USAGE}"))?;
            let path = Path::new(bin);
            let program = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
            let extra = positional.get(2..).unwrap_or_default().to_vec();
            Ok((Mode::Exec { program }, extra))
        }
        Some("attach") => {
            let raw_pid = positional.get(1).with_context(|| format!("attach needs a PID\n{USAGE}"))?;
            let pid: u32 = raw_pid.parse().with_context(|| format!("attach {raw_pid:?}: not a PID"))?;
            Ok((Mode::Attach { pid }, Vec::new()))
        }
        Some("") | None => Ok((Mode::Debug { program: root.to_path_buf() }, Vec::new())),
        Some(target) => {
            let extra = positional.get(1..).unwrap_or_default().to_vec();
            let candidate = if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                root.join(target)
            };
            // Pressing F5 while viewing a `*_test.go` file debugs that test package.
            if candidate.is_file()
                && candidate
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("_test.go"))
            {
                let dir = candidate.parent().unwrap_or(root).to_path_buf();
                return Ok((Mode::Test { program: dir, test_name: None }, extra));
            }
            if candidate.is_file() && candidate.extension().and_then(|e| e.to_str()) == Some("go") {
                let dir = candidate.parent().unwrap_or(root).to_path_buf();
                if dir_has_package_main(&dir) {
                    return Ok((Mode::Debug { program: dir }, extra));
                }
                if dir_has_package_main(root) {
                    return Ok((Mode::Debug { program: root.to_path_buf() }, extra));
                }
                return Ok((Mode::Debug { program: dir }, extra));
            }
            Ok((Mode::Debug { program: candidate }, extra))
        }
    }
}

fn resolve_package_dir(root: &Path, target: &str) -> PathBuf {
    if target.is_empty() || target == "." {
        return root.to_path_buf();
    }
    let path = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        root.join(target)
    };
    if path.is_file() {
        path.parent().unwrap_or(root).to_path_buf()
    } else {
        path
    }
}

/// True if any non-test `.go` file in `dir` declares `package main`.
fn dir_has_package_main(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".go") || name.ends_with("_test.go") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
                continue;
            }
            if trimmed == "package main" || trimmed.starts_with("package main ") || trimmed.starts_with("package main\t") {
                return true;
            }
            if trimmed.starts_with("package ") {
                break;
            }
        }
    }
    false
}

/// Finds the `dlv` binary: explicit flag, `DEN_DLV`, `PATH`, or common Go install locations.
pub fn find_dlv(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        bail!("--dlv {}: file not found", path.display());
    }
    if let Ok(env_path) = std::env::var("DEN_DLV")
        && !env_path.is_empty()
    {
        let p = PathBuf::from(&env_path);
        if p.is_file() {
            return Ok(p);
        }
        bail!("DEN_DLV={env_path}: file not found");
    }
    let exe = if cfg!(windows) { "dlv.exe" } else { "dlv" };
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let mut fallbacks = Vec::new();
    if let Ok(gopath) = std::env::var("GOPATH") {
        for dir in std::env::split_paths(&gopath) {
            fallbacks.push(dir.join("bin").join(exe));
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        fallbacks.push(PathBuf::from(home).join("go").join("bin").join(exe));
    }
    #[cfg(unix)]
    {
        fallbacks.push(PathBuf::from("/opt/homebrew/bin/dlv"));
        fallbacks.push(PathBuf::from("/usr/local/bin/dlv"));
    }
    for candidate in fallbacks {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("dlv not found. Install Delve: go install github.com/go-delve/delve/cmd/dlv@latest")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_debug_test_exec_attach() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let root_arg = dir.to_string_lossy().to_string();

        let opts = Options::parse(&args(&format!("--port 4444 --root {root_arg} -- --flag 1"))).unwrap();
        assert_eq!(opts.port, 4444);
        assert_eq!(opts.mode, Mode::Debug { program: dir.clone() });
        assert_eq!(opts.args, args("--flag 1"));

        let opts = Options::parse(&args(&format!("--port 0 --root {root_arg} ./cmd/gm server -v"))).unwrap();
        assert_eq!(opts.mode, Mode::Debug { program: dir.join("./cmd/gm") });
        assert_eq!(opts.args, args("server -v"));

        let opts = Options::parse(&args(&format!("--port 0 --root {root_arg} test . TestSum"))).unwrap();
        assert_eq!(opts.mode, Mode::Test { program: dir.clone(), test_name: Some("TestSum".into()) });

        let opts = Options::parse(&args(&format!("--port 0 --root {root_arg} exec ./app -- -v"))).unwrap();
        assert_eq!(opts.mode, Mode::Exec { program: dir.join("./app") });
        assert_eq!(opts.args, args("-v"));

        let opts = Options::parse(&args(&format!("--port 0 --root {root_arg} attach 12345"))).unwrap();
        assert_eq!(opts.mode, Mode::Attach { pid: 12345 });
    }
}
