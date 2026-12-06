//! URLs: their host, resolving a relative one, reading a `data:` URL and
//! fetching an `http:` one (source maps of a local server).

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};

use crate::sourcemap::decode_base64;

/// The host of an `http(s)` URL, lowercase and without the port.
pub fn host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(inner) = authority.strip_prefix('[') {
        inner.split(']').next().unwrap_or(inner)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    Some(host.to_ascii_lowercase())
}

/// Whether a host is in the list: `name` is that host, `*.name` its
/// subdomains.
pub fn host_matches(host: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| match pattern.strip_prefix("*.") {
        Some(domain) => host.len() > domain.len() + 1 && host.ends_with(&format!(".{domain}")),
        None => host == pattern,
    })
}

/// `relative` resolved against `base`, as a browser does for the URLs it
/// knows: absolute, protocol-relative, root-relative or path-relative.
pub fn resolve_url(base: &str, relative: &str) -> String {
    let has_scheme = relative.split_once(':').is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    if has_scheme {
        return relative.to_string();
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return relative.to_string();
    };
    if let Some(rest) = relative.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let origin = format!("{scheme}://{}", &rest[..authority_end]);
    let path = rest[authority_end..].split(['?', '#']).next().unwrap_or("");
    let joined = if relative.starts_with('/') {
        relative.to_string()
    } else {
        let dir = &path[..path.rfind('/').map(|at| at + 1).unwrap_or(0)];
        let dir = if dir.is_empty() { "/" } else { dir };
        format!("{dir}{relative}")
    };
    let (path, query) = match joined.find(['?', '#']) {
        Some(at) => (&joined[..at], &joined[at..]),
        None => (joined.as_str(), ""),
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/').skip(1) {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("{origin}/{}{query}", parts.join("/"))
}

/// Where an `http(s)` URL's server may listen (both IPv4 and IPv6 loopback for `localhost`).
pub fn addresses(url: &str) -> Result<Vec<SocketAddr>> {
    let (rest, default_port) = if let Some(rest) = url.strip_prefix("http://") {
        (rest, 80)
    } else if let Some(rest) = url.strip_prefix("https://") {
        (rest, 443)
    } else {
        bail!("{} is not an http(s) URL", short(url));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = host(url).context("a URL without a host")?;
    let port_text = if hostport.starts_with('[') {
        hostport.split_once("]:").map(|(_, port)| port)
    } else {
        hostport.rsplit_once(':').map(|(_, port)| port)
    };
    let port = match port_text {
        Some(port) => port.parse::<u16>().with_context(|| format!("{port:?} is not a port"))?,
        None => default_port,
    };
    // Chrome resolves localhost and its subdomains to either loopback;
    // the system resolver may not know `app.localhost`.
    if host == "localhost" || host.ends_with(".localhost") {
        return Ok(vec![
            SocketAddr::from(([127, 0, 0, 1], port)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ]);
    }
    let list: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("resolve {host}"))?
        .collect();
    if list.is_empty() {
        bail!("{host} has no address");
    }
    Ok(list)
}

/// The text of a `data:` or `http:` URL.
pub fn load(url: &str) -> Result<String> {
    if let Some(data) = url.strip_prefix("data:") {
        return read_data_url(data);
    }
    if url.starts_with("http://") {
        return http_get(url);
    }
    bail!("only data: and http: source maps are read, not {}", short(url))
}

fn read_data_url(data: &str) -> Result<String> {
    let (meta, payload) = data.split_once(',').context("a data: URL without a comma")?;
    let bytes = if meta.split(';').any(|part| part.eq_ignore_ascii_case("base64")) {
        decode_base64(payload).context("the data: URL is not valid base64")?
    } else {
        percent_decode(payload)?
    };
    String::from_utf8(bytes).context("the data: URL is not UTF-8")
}

fn percent_decode(text: &str) -> Result<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3).context("a % escape is cut short")?;
            let byte = u8::from_str_radix(hex, 16).with_context(|| format!("%{hex} is not an escape"))?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Ok(out)
}

/// The most a response may take, all of it, and its most bytes: the bridge
/// waits for it, and a server that trickles or never ends must not keep it.
const TOTAL_TIME: Duration = Duration::from_secs(30);
const MAX_RESPONSE: usize = 64 << 20;

fn http_get(url: &str) -> Result<String> {
    let rest = &url["http://".len()..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_header = authority.rsplit('@').next().unwrap_or(authority);
    let path = rest[authority_end..].split('#').next().unwrap_or("");
    let path = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    let deadline = Instant::now() + TOTAL_TIME;
    let addresses = addresses(url)?;
    let timeout = Duration::from_secs(10);
    let mut last_err = None;
    let mut connected = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let mut stream = match connected {
        Some(stream) => stream,
        None => return Err(last_err.unwrap()).with_context(|| format!("connect to {host_header}")),
    };
    stream.set_read_timeout(Some(timeout)).context("set the read timeout")?;
    stream.set_write_timeout(Some(timeout)).context("set the write timeout")?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: den-chrome\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).context("send the request")?;
    let response = read_response(&mut stream, url, deadline)?;

    let head_end = find(&response, b"\r\n\r\n").context("a response without headers")?;
    let head = String::from_utf8_lossy(&response[..head_end]).to_string();
    let body = &response[head_end + 4..];
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("");
    let code = status.split(' ').nth(1).unwrap_or("");
    if code != "200" {
        bail!("{} answered {status:?}", short(url));
    }
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().with_context(|| format!("content-length {value:?}"))?);
        } else if name.eq_ignore_ascii_case("content-encoding") && !value.eq_ignore_ascii_case("identity") {
            bail!("{} came encoded as {value}", short(url));
        }
    }
    let body = if chunked {
        dechunk(body)?
    } else if let Some(length) = length {
        body.get(..length).context("the response is shorter than its content-length")?.to_vec()
    } else {
        body.to_vec()
    };
    String::from_utf8(body).context("the response is not UTF-8")
}

/// Reads until the server closes, failing past the deadline or `MAX_RESPONSE`.
fn read_response(stream: &mut TcpStream, url: &str, deadline: Instant) -> Result<Vec<u8>> {
    let mut response = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("{} took more than {} s", short(url), TOTAL_TIME.as_secs());
        }
        stream.set_read_timeout(Some(left)).context("set the read timeout")?;
        let read = match stream.read(&mut buffer) {
            // timed out: the deadline, checked above
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            read => read.context("read the response")?,
        };
        if read == 0 {
            return Ok(response);
        }
        if response.len() + read > MAX_RESPONSE {
            bail!("{} is bigger than {} MB", short(url), MAX_RESPONSE >> 20);
        }
        response.extend_from_slice(&buffer[..read]);
    }
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = find(body, b"\r\n").context("a chunk without its size line")?;
        let size_text = String::from_utf8_lossy(&body[..line_end]).to_string();
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).with_context(|| format!("chunk size {size_text:?}"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(body.get(..size).context("a chunk is cut short")?);
        let next = size.checked_add(2).context("a chunk is cut short")?;
        body = body.get(next..).context("a chunk is cut short")?;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// A text for a message, cut: a `data:` URL can be megabytes.
pub fn short(text: &str) -> String {
    const MAX: usize = 300;
    if text.len() <= MAX {
        return text.to_string();
    }
    let cut = (0..=MAX).rev().find(|at| text.is_char_boundary(*at)).unwrap_or(0);
    format!("{}…", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host("http://localhost:9092/a").as_deref(), Some("localhost"));
        assert_eq!(host("https://App.Localhost/").as_deref(), Some("app.localhost"));
        assert_eq!(host("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(host("about:blank"), None);
        let list = vec!["localhost".to_string(), "*.localhost".to_string()];
        assert!(host_matches("localhost", &list));
        assert!(host_matches("a.localhost", &list));
        assert!(!host_matches("evillocalhost", &list));
        assert!(!host_matches("example.com", &list));
    }

    #[test]
    fn resolves_urls() {
        let base = "http://localhost:8080/js/app.js?v=1";
        assert_eq!(resolve_url(base, "app.js.map"), "http://localhost:8080/js/app.js.map");
        assert_eq!(resolve_url(base, "../maps/a.map"), "http://localhost:8080/maps/a.map");
        assert_eq!(resolve_url(base, "/a.map"), "http://localhost:8080/a.map");
        assert_eq!(resolve_url(base, "//other/a.map"), "http://other/a.map");
        assert_eq!(resolve_url(base, "data:application/json,{}"), "data:application/json,{}");
        assert_eq!(resolve_url("http://localhost:8080?v=1", "a.map"), "http://localhost:8080/a.map");
        let addrs = addresses("http://localhost:8080/").unwrap();
        assert!(addrs.contains(&SocketAddr::from(([127, 0, 0, 1], 8080))));
        assert!(addrs.contains(&SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 8080))));
        assert_eq!(addresses("http://user:pass@127.0.0.1:9090/a").unwrap(), [SocketAddr::from(([127, 0, 0, 1], 9090))]);
    }

    #[test]
    fn reads_data_urls() {
        assert_eq!(load("data:application/json;base64,eyJhIjoxfQ==").unwrap(), "{\"a\":1}");
        assert_eq!(load("data:application/json;charset=utf-8,%7B%22a%22%3A1%7D").unwrap(), "{\"a\":1}");
        assert!(load("https://example.com/a.map").is_err());
    }

    #[test]
    fn a_trickling_response_ends_at_the_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // a byte now and then, never the end
            while stream.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let started = Instant::now();
        let result = read_response(&mut stream, "http://localhost/a.map", started + Duration::from_millis(300));
        assert!(result.unwrap_err().to_string().contains("took more than"));
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(stream);
        server.join().unwrap();
    }
}
