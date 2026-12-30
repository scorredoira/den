//! Minimal, rock-solid DAP (Debug Adapter Protocol) client over TCP for `dlv dap`.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct DapEvent {
    pub event: String,
    pub body: Value,
}

type Pending = HashMap<u64, Sender<Result<Value, String>>>;

pub struct Dap {
    stream: TcpStream,
    writer: Mutex<TcpStream>,
    next_seq: AtomicU64,
    pending: Arc<Mutex<Pending>>,
    child: Mutex<Option<Child>>,
    closed: Arc<AtomicBool>,
    trace: bool,
}

impl Dap {
    /// Spawns `dlv dap --listen=127.0.0.1:0`, waits for its listen address,
    /// and connects a DAP TCP client to it.
    pub fn spawn(
        dlv_path: &Path,
        wd: &Path,
        on_event: impl Fn(DapEvent) + Send + 'static,
        on_closed: impl Fn(String) + Send + 'static,
    ) -> Result<Arc<Dap>> {
        let trace = std::env::var("DEN_GO_TRACE").is_ok_and(|v| !v.is_empty() && v != "0");
        let mut cmd = Command::new(dlv_path);
        cmd.arg("dap")
            .arg("--listen=127.0.0.1:0")
            .current_dir(wd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Ensure `go` is findable if user's PATH didn't include `/usr/local/go/bin`
        if let Ok(path) = std::env::var("PATH") {
            let mut dirs: Vec<_> = std::env::split_paths(&path).collect();
            for extra in ["/usr/local/go/bin", "/opt/homebrew/bin"] {
                let p = Path::new(extra);
                if p.is_dir() && !dirs.iter().any(|d| d == p) {
                    dirs.push(p.to_path_buf());
                }
            }
            if let Ok(joined) = std::env::join_paths(dirs) {
                cmd.env("PATH", joined);
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("start {} dap", dlv_path.display()))?;

        let stdout = child.stdout.take().context("dlv stdout")?;
        let stderr = child.stderr.take().context("dlv stderr")?;

        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_capture = stderr_lines.clone();
        thread::Builder::new()
            .name("dlv-stderr".into())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if trace {
                        eprintln!("[dlv stderr] {line}");
                    }
                    let mut buf = stderr_capture.lock().unwrap_or_else(|e| e.into_inner());
                    if buf.len() >= 50 {
                        buf.remove(0);
                    }
                    buf.push(line);
                }
            })
            .context("dlv stderr thread")?;

        let (addr_tx, addr_rx) = mpsc::channel::<Result<SocketAddr>>();
        thread::Builder::new()
            .name("dlv-stdout".into())
            .spawn(move || {
                let mut sent = false;
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if trace {
                        eprintln!("[dlv stdout] {line}");
                    }
                    if !sent
                        && let Some(addr_str) = line.strip_prefix("DAP server listening at: ")
                    {
                        let parsed = addr_str
                            .trim()
                            .parse::<SocketAddr>()
                            .with_context(|| format!("invalid dlv address {addr_str:?}"));
                        let _ = addr_tx.send(parsed);
                        sent = true;
                    }
                }
                if !sent {
                    let _ = addr_tx.send(Err(anyhow!("dlv dap exited before listening")));
                }
            })
            .context("dlv stdout thread")?;

        let addr = match addr_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(addr)) => addr,
            Ok(Err(err)) => {
                let tail = stderr_lines.lock().unwrap_or_else(|e| e.into_inner()).join("\n");
                let _ = child.kill();
                let _ = child.wait();
                if tail.is_empty() {
                    return Err(err);
                }
                bail!("{err}:\n{tail}");
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("dlv dap did not listen within {}s", STARTUP_TIMEOUT.as_secs());
            }
        };

        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .with_context(|| format!("connect to dlv dap at {addr}"))?;
        stream.set_nodelay(true).ok();

        let reader_stream = stream.try_clone().context("clone dlv tcp stream")?;
        let writer_stream = stream.try_clone().context("clone dlv tcp stream")?;
        let pending: Arc<Mutex<Pending>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let dap = Arc::new(Dap {
            stream,
            writer: Mutex::new(writer_stream),
            next_seq: AtomicU64::new(1),
            pending: pending.clone(),
            child: Mutex::new(Some(child)),
            closed: closed.clone(),
            trace,
        });

        let pending_reader = pending;
        let closed_reader = closed;
        thread::Builder::new()
            .name("dlv-dap-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(reader_stream);
                let reason = loop {
                    match read_dap_message(&mut reader) {
                        Ok(Some(msg)) => {
                            if trace {
                                eprintln!("[dap <-] {msg}");
                            }
                            match msg.get("type").and_then(Value::as_str) {
                                Some("response") => {
                                    let req_seq = msg.get("request_seq").and_then(Value::as_u64).unwrap_or(0);
                                    let ok = msg.get("success").and_then(Value::as_bool).unwrap_or(false);
                                    let result = if ok {
                                        Ok(msg.get("body").cloned().unwrap_or(Value::Object(Default::default())))
                                    } else {
                                        let message = msg
                                            .get("body")
                                            .and_then(|b| b.get("error"))
                                            .and_then(|e| e.get("format"))
                                            .and_then(Value::as_str)
                                            .or_else(|| msg.get("message").and_then(Value::as_str))
                                            .unwrap_or("DAP request failed")
                                            .to_string();
                                        Err(message)
                                    };
                                    if let Some(tx) = pending_reader
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&req_seq)
                                    {
                                        let _ = tx.send(result);
                                    }
                                }
                                Some("event") => {
                                    let event = msg.get("event").and_then(Value::as_str).unwrap_or("").to_string();
                                    let body = msg.get("body").cloned().unwrap_or(Value::Null);
                                    on_event(DapEvent { event, body });
                                }
                                _ => {}
                            }
                        }
                        Ok(None) => break "dlv dap closed the connection".to_string(),
                        Err(err) => break format!("dlv dap read error: {err}"),
                    }
                };
                closed_reader.store(true, Ordering::SeqCst);
                let mut map = pending_reader.lock().unwrap_or_else(|e| e.into_inner());
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(reason.clone()));
                }
                on_closed(reason);
            })
            .context("dlv dap reader thread")?;

        Ok(dap)
    }

    /// Sends a DAP request without waiting for the response, returning a receiver for it.
    pub fn send_async(&self, command: &str, arguments: Value) -> Result<mpsc::Receiver<Result<Value, String>>> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("dlv dap is closed");
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(seq, tx);

        let mut payload = json!({
            "seq": seq,
            "type": "request",
            "command": command,
        });
        if !arguments.is_null() {
            payload["arguments"] = arguments;
        }
        let body = payload.to_string();
        if self.trace {
            eprintln!("[dap ->] {body}");
        }
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = writer.write_all(header.as_bytes()).and_then(|()| writer.write_all(body.as_bytes())).and_then(|()| writer.flush()) {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&seq);
            return Err(err).with_context(|| format!("send DAP {command}"));
        }
        Ok(rx)
    }

    /// Sends a DAP request and waits for its response.
    pub fn request(&self, command: &str, arguments: Value) -> Result<Value> {
        let rx = self.send_async(command, arguments)?;
        match rx.recv_timeout(REQUEST_TIMEOUT) {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(err)) => Err(anyhow!("{err}")),
            Err(_) => Err(anyhow!("DAP {command} timed out")),
        }
    }

    /// Sends `disconnect` and terminates the `dlv` child process cleanly.
    pub fn shutdown(&self, terminate_debuggee: bool) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.send_async(
                "disconnect",
                json!({ "terminateDebuggee": terminate_debuggee }),
            );
            thread::sleep(Duration::from_millis(80));
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = guard.take() {
            #[cfg(unix)]
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGINT);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

fn read_dap_message(reader: &mut BufReader<TcpStream>) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            content_length = Some(
                val.trim()
                    .parse::<usize>()
                    .with_context(|| format!("invalid Content-Length {val:?}"))?,
            );
        }
    }
    let len = content_length.context("DAP message missing Content-Length")?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let value: Value = serde_json::from_slice(&buf).context("invalid DAP JSON body")?;
    Ok(Some(value))
}
