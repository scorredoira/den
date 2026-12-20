//! Paths and URLs in terminal text, to open them with Cmd-click.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Url(String),
    Path {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
        /// Where a range (`path:40-49`, `path:3:5-4:2`) ends: its line and,
        /// if given, its column.
        end: Option<(u32, Option<u32>)>,
    },
}

/// Finds a URL or a `path[:line[:column]][-line[:column]]` path at position `col`
/// (in characters) of `line`, and also returns which characters it spans.
/// Relative paths are resolved against `cwd`. With `local`, they're only
/// returned if they exist; on a server (without its disk at hand), if they
/// look like a file.
pub fn link_at(line: &str, col: usize, cwd: Option<&Path>, local: bool) -> Option<(Link, Range<usize>)> {
    let chars: Vec<char> = line.chars().collect();
    if col >= chars.len() || is_delimiter(chars[col]) {
        return None;
    }
    let start = (0..col).rev().find(|&i| is_delimiter(chars[i])).map_or(0, |i| i + 1);
    let end = (col..chars.len()).find(|&i| is_delimiter(chars[i])).unwrap_or(chars.len());
    let word: String = chars[start..end].iter().collect();
    let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let range = start..start + word.chars().count();
    if !range.contains(&col) {
        return None;
    }

    if word.starts_with("http://") || word.starts_with("https://") {
        return Some((Link::Url(word.to_string()), range));
    }

    let (word, to) = split_end(word);
    let (path, line, column) = split_position(word);
    let path = path.strip_prefix("file://").unwrap_or(path);
    if path.is_empty() {
        return None;
    }
    let path = if let Some(rest) = path.strip_prefix("~/") {
        std::env::home_dir()?.join(rest)
    } else {
        let path = Path::new(path);
        if path.has_root() {
            path.to_path_buf()
        } else {
            cwd?.join(path)
        }
    };
    let plausible = if local {
        path.exists()
    } else {
        path.extension().is_some() || word.contains(['/', '\\'])
    };
    plausible.then_some((Link::Path { path, line, column, end: to }, range))
}

/// A local HTML page linked for viewing, without a source position.
pub fn html_page(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// OSC 8 can hide a bare file path behind a label. Keep protocol links
/// (including mailto) as URLs and parse file targets like file:// URIs.
pub fn hyperlink(uri: &str) -> Link {
    let file = uri.strip_prefix("file://");
    let rest = file.unwrap_or(uri);
    let (rest, fragment) = match rest.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (rest, None),
    };
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    let rest = if file.is_some() {
        let Some(slash) = rest.find('/') else {
            return Link::Url(uri.to_string());
        };
        &rest[slash..]
    } else {
        let (name, _) = split_end(rest);
        let (name, _, _) = split_position(name);
        if name.is_empty() || rest.starts_with("//") || (!Path::new(name).has_root() && name.split('/').next().unwrap_or_default().contains(':')) {
            return Link::Url(uri.to_string());
        }
        rest
    };
    let decoded = percent_decode(rest);
    let (word, mut end) = split_end(&decoded);
    let (path, mut line, mut column) = split_position(word);
    if let Some((from, to)) = fragment.and_then(fragment_position) {
        (line, column) = (Some(from.0), from.1);
        end = to;
    }
    Link::Path {
        path: PathBuf::from(path),
        line,
        column,
        end,
    }
}

/// A line and, if given, its column.
type Point = (u32, Option<u32>);

/// `L12`, `L12C5`, `L40-L49` or `L40-49`: where it starts and ends.
fn fragment_position(fragment: &str) -> Option<(Point, Option<Point>)> {
    fn point(text: &str) -> Option<Point> {
        let text = text.strip_prefix('L').unwrap_or(text);
        match text.split_once('C') {
            Some((line, column)) => Some((line.parse().ok()?, Some(column.parse().ok()?))),
            None => Some((text.parse().ok()?, None)),
        }
    }
    match fragment.split_once('-') {
        Some((from, to)) => Some((point(from)?, Some(point(to)?))),
        None => Some((point(fragment)?, None)),
    }
}

/// `%20` and the like, back to their bytes.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut value = None;
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3).and_then(|hex| std::str::from_utf8(hex).ok());
            value = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
        }
        if let Some(value) = value {
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits `path:40-49` (or `path:3:5-4:2`) into `path:40` and where the
/// range ends. A `-` with no line before it is part of the name.
fn split_end(word: &str) -> (&str, Option<(u32, Option<u32>)>) {
    let Some((start, end)) = word.rsplit_once('-') else {
        return (word, None);
    };
    if split_position(start).1.is_none() {
        return (word, None);
    }
    let mut parts = end.split(':');
    let line = parts.next().and_then(|line| line.parse::<u32>().ok());
    let column = parts.next().map(str::parse::<u32>);
    match (line, column, parts.next()) {
        (Some(line), None, None) => (start, Some((line, None))),
        (Some(line), Some(Ok(column)), None) => (start, Some((line, Some(column)))),
        _ => (word, None),
    }
}

/// Splits `path:12:5` into path, line and column.
fn split_position(word: &str) -> (&str, Option<u32>, Option<u32>) {
    let mut parts = word.rsplitn(3, ':');
    let last = parts.next().unwrap_or_default();
    let middle = parts.next();
    let first = parts.next();
    match (first, middle.map(str::parse::<u32>), last.parse::<u32>()) {
        (Some(path), Some(Ok(line)), Ok(column)) => (path, Some(line), Some(column)),
        _ => match (middle, last.parse::<u32>()) {
            (Some(_), Ok(line)) => {
                let path = &word[..word.len() - last.len() - 1];
                (path, Some(line), None)
            }
            _ => (word, None, None),
        },
    }
}

fn is_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '|' | '│')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_positions() {
        assert_eq!(split_position("src/a.rs"), ("src/a.rs", None, None));
        assert_eq!(split_position("src/a.rs:12"), ("src/a.rs", Some(12), None));
        assert_eq!(split_position("src/a.rs:12:5"), ("src/a.rs", Some(12), Some(5)));
        assert_eq!(split_position(r"C:\src\a.rs:12:5"), (r"C:\src\a.rs", Some(12), Some(5)));
        assert_eq!(split_position(r"C:\src\a.rs:12"), (r"C:\src\a.rs", Some(12), None));
        assert_eq!(split_position(r"C:\src\a.rs"), (r"C:\src\a.rs", None, None));
    }

    #[test]
    fn splits_ranges() {
        assert_eq!(split_end("src/a.rs:40-49"), ("src/a.rs:40", Some((49, None))));
        assert_eq!(split_end("src/a.rs:3:5-4:2"), ("src/a.rs:3:5", Some((4, Some(2)))));
        assert_eq!(split_end("src/a.rs:40"), ("src/a.rs:40", None));
        assert_eq!(split_end("src/my-file.rs"), ("src/my-file.rs", None));
        assert_eq!(split_end("src/a-12.rs:3"), ("src/a-12.rs:3", None));
        assert_eq!(split_end("src/a.rs:40-x"), ("src/a.rs:40-x", None));
    }

    #[test]
    fn file_hyperlinks_open_in_the_editor() {
        let path = |path: &str, line, column, end| Link::Path {
            path: PathBuf::from(path),
            line,
            column,
            end,
        };
        assert_eq!(hyperlink("runs/drive-graphics/circuitos.html"), path("runs/drive-graphics/circuitos.html", None, None, None));
        assert_eq!(hyperlink("/tmp/a%20b.html#L8"), path("/tmp/a b.html", Some(8), None, None));
        assert_eq!(hyperlink("mailto:user@example.org"), Link::Url("mailto:user@example.org".into()));
        assert_eq!(hyperlink("file:///a/b%20c.go"), path("/a/b c.go", None, None, None));
        assert_eq!(hyperlink("file://host/a/b.go#L169-L177"), path("/a/b.go", Some(169), None, Some((177, None))));
        assert_eq!(hyperlink("file:///a/b.go#L3C5"), path("/a/b.go", Some(3), Some(5), None));
        assert_eq!(hyperlink("file:///a/b.go:12:4"), path("/a/b.go", Some(12), Some(4), None));
        assert_eq!(hyperlink("file:///a/b.go:40-49"), path("/a/b.go", Some(40), None, Some((49, None))));
        assert_eq!(hyperlink("file:///a/b.go?v=1#L5"), path("/a/b.go", Some(5), None, None));
        assert_eq!(hyperlink("file://host#a/b"), Link::Url("file://host#a/b".into()));
        assert_eq!(hyperlink("https://example.com/x"), Link::Url("https://example.com/x".into()));
    }

    #[test]
    fn remote_absolute_paths_keep_their_root() {
        let line = "/home/user/project/main.rs:12";
        let Some((Link::Path { path, line, .. }, _)) = link_at(line, 3, Some(Path::new("other")), false) else { panic!() };
        assert_eq!(path, Path::new("/home/user/project/main.rs"));
        assert_eq!(line, Some(12));
    }

    #[test]
    fn finds_urls_and_paths() {
        let cwd = std::env::current_dir().unwrap();
        let line = "error in src/links.rs:10:3, see https://example.com/x.";
        assert_eq!(
            link_at(line, 12, Some(&cwd), true),
            Some((
                Link::Path {
                    path: cwd.join("src/links.rs"),
                    line: Some(10),
                    column: Some(3),
                    end: None,
                },
                9..26
            ))
        );
        assert_eq!(
            link_at(line, 40, Some(&cwd), true),
            Some((Link::Url("https://example.com/x".into()), 32..53))
        );
        assert_eq!(link_at(line, 2, Some(&cwd), true), None);
        let line = "see /tmp/a.rs:40-49.";
        assert_eq!(
            link_at(line, 6, None, false),
            Some((
                Link::Path {
                    path: PathBuf::from("/tmp/a.rs"),
                    line: Some(40),
                    column: None,
                    end: Some((49, None)),
                },
                4..19
            ))
        );
    }
}
