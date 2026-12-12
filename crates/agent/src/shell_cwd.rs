//! Tracks OSC 7 directory reports across arbitrary PTY output boundaries.
//! The initial directory remains useful for shells without integration.

use std::path::PathBuf;

use crate::osc::OscScan;

pub struct ShellCwd {
    pub path: PathBuf,
    scan: OscScan,
}

impl ShellCwd {
    pub fn new(path: PathBuf) -> Self { Self { path, scan: OscScan::new() } }

    pub fn advance(&mut self, bytes: &[u8]) {
        let path = &mut self.path;
        self.scan.advance(bytes, |osc| {
            if let Some(reported) = reported_path(osc) {
                *path = reported;
            }
        });
    }
}

/// The directory an OSC 7 reports.
fn reported_path(osc: &[u8]) -> Option<PathBuf> {
    let uri = osc.strip_prefix(b"7;").and_then(|s| std::str::from_utf8(s).ok())?;
    let mut url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" { return None }
    // OSC 7 includes the local hostname; it is not a UNC network share.
    let _ = url.set_host(None);
    let path = url.to_file_path().ok()?;
    Some(path.canonicalize().unwrap_or(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_reports_survive_split_reads_and_ignore_other_osc() {
        let path = if cfg!(windows) { PathBuf::from(r"C:\repo\with space") } else { PathBuf::from("/repo/with space") };
        let uri = url::Url::from_file_path(&path).unwrap();
        let report = format!("hello\x1b]7;{uri}\x1b\\");
        for split in 0..report.len() {
            let mut cwd = ShellCwd::new(PathBuf::from("initial"));
            cwd.advance(&report.as_bytes()[..split]);
            cwd.advance(&report.as_bytes()[split..]);
            cwd.advance(b"\x1b]0;window title\x07");
            assert_eq!(cwd.path, path);
        }
    }
}
