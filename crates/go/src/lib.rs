//! `den go`: debugs Go programs and tests with Den's debugger via `dlv dap`.
//! Speaks Den's debug protocol v1 (`docs/debugger.md`) to Den and DAP to Delve.

mod dap;
mod debugger;
mod options;

use std::{
    io::{BufRead as _, BufReader, Read as _},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;

use crate::{
    dap::Dap,
    debugger::{Core, Input, Out, initialize_target},
    options::{Mode, Options},
};

pub use options::{Options as GoOptions, find_dlv};

/// Runs `den go` until the debugged Go program exits or the process is interrupted.
pub fn run(args: &[String]) -> Result<()> {
    let options = Options::parse(args)?;
    let bridge = Bridge::start(options)?;
    on_interrupt(bridge.inputs.clone())?;
    println!("debugger listening on 127.0.0.1:{}", bridge.port());
    bridge.wait()
}

#[cfg(unix)]
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn interrupted(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn on_interrupt(inputs: Sender<Input>) -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: handler only stores to an atomic.
        let previous = unsafe { libc::signal(signal, interrupted as *const () as libc::sighandler_t) };
        if previous == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error()).context("handle interrupts");
        }
    }
    thread::Builder::new()
        .name("go-interrupt".into())
        .spawn(move || {
            while !INTERRUPTED.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(50));
            }
            let _ = inputs.send(Input::Shutdown);
        })
        .context("watch for interrupts")?;
    Ok(())
}

#[cfg(not(unix))]
fn on_interrupt(_: Sender<Input>) -> Result<()> {
    Ok(())
}

pub struct Bridge {
    port: u16,
    inputs: Sender<Input>,
    worker: Option<JoinHandle<Result<()>>>,
    dap: Arc<Dap>,
    terminate_debuggee: bool,
    closing: Arc<AtomicBool>,
}

impl Bridge {
    pub fn start(options: Options) -> Result<Bridge> {
        let dlv_path = find_dlv(options.dlv.as_deref())?;
        let terminate_debuggee = !matches!(options.mode, Mode::Attach { .. });

        let (inputs, receiver) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let init_signal = Arc::new(Mutex::new(Some(init_tx)));

        let events_tx = inputs.clone();
        let init_on_event = init_signal.clone();
        let closed_tx = inputs.clone();
        let init_on_close = init_signal;

        let dap = Dap::spawn(
            &dlv_path,
            &options.wd,
            move |event| {
                if event.event == "initialized"
                    && let Some(tx) = init_on_event.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = tx.send(Ok(()));
                }
                // Surface early build/output errors to stderr while still initializing.
                if event.event == "output"
                    && init_on_event.lock().unwrap_or_else(|e| e.into_inner()).is_some()
                    && let Some(text) = event.body.get("output").and_then(Value::as_str)
                {
                    eprint!("{text}");
                }
                let _ = events_tx.send(Input::Dap(event));
            },
            move |reason| {
                if let Some(tx) = init_on_close.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(Err(reason.clone()));
                }
                let _ = closed_tx.send(Input::DapClosed);
            },
        )?;

        if let Err(err) = initialize_target(&dap, &options, &inputs, init_rx) {
            dap.shutdown(terminate_debuggee);
            return Err(err);
        }

        let listener = TcpListener::bind(("127.0.0.1", options.port))
            .with_context(|| format!("listen on 127.0.0.1:{}", options.port))?;
        let port = listener.local_addr().context("the address listened on")?.port();

        let core = Core::new(dap.clone(), Out::default(), options);
        let worker = thread::Builder::new()
            .name("go-bridge".into())
            .spawn(move || core.run(receiver))
            .context("start go bridge")?;

        let closing = Arc::new(AtomicBool::new(false));
        let accepting = inputs.clone();
        let stop = closing.clone();
        thread::Builder::new()
            .name("go-accept".into())
            .spawn(move || accept(listener, accepting, stop))
            .context("start accepting clients")?;

        Ok(Bridge {
            port,
            inputs,
            worker: Some(worker),
            dap,
            terminate_debuggee,
            closing,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn wait(mut self) -> Result<()> {
        let worker = self.worker.take().context("the bridge already ended")?;
        let result = worker.join().map_err(|_| anyhow!("the bridge's thread panicked"))?;
        self.shutdown();
        result
    }

    fn shutdown(&mut self) {
        if !self.closing.swap(true, Ordering::SeqCst) {
            let _ = TcpStream::connect(("127.0.0.1", self.port));
        }
        let _ = self.inputs.send(Input::Shutdown);
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("go: {err:#}"),
                Err(_) => eprintln!("go: the bridge's thread panicked"),
            }
        }
        self.dap.shutdown(self.terminate_debuggee);
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept(listener: TcpListener, inputs: Sender<Input>, closing: Arc<AtomicBool>) {
    let generations = Arc::new(AtomicU64::new(1));
    for stream in listener.incoming() {
        if closing.load(Ordering::SeqCst) {
            return;
        }
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("go: accept client: {err}");
                continue;
            }
        };
        let generation = generations.fetch_add(1, Ordering::SeqCst);
        let inputs = inputs.clone();
        let _ = thread::Builder::new().name("go-client".into()).spawn(move || {
            if let Err(err) = serve(stream, generation, &inputs) {
                eprintln!("go: {err:#}");
            }
        });
    }
}

fn serve(stream: TcpStream, generation: u64, inputs: &Sender<Input>) -> Result<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .context("set client read timeout")?;
    let mut reader = BufReader::new(stream.try_clone().context("clone client socket")?);
    let mut first = String::new();
    (&mut reader)
        .take(1 << 20)
        .read_line(&mut first)
        .context("refused a client: no hello")?;
    let hello: Value = serde_json::from_str(&first)
        .map_err(|err| anyhow!("refused a client: first line is not a hello: {err}"))?;
    if hello.get("cmd").and_then(Value::as_str) != Some("hello") {
        bail!("refused a client: first line is {:?}, not a hello", hello.get("cmd"));
    }
    stream
        .set_read_timeout(None)
        .context("clear client read timeout")?;
    if inputs.send(Input::Connected { generation, stream, hello }).is_err() {
        bail!("the bridge has ended");
    }
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("go: read from client: {err}");
                break;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(request) => {
                if inputs.send(Input::Request { generation, request }).is_err() {
                    return Ok(());
                }
            }
            Err(err) => eprintln!("go: invalid JSON request: {err}"),
        }
    }
    let _ = inputs.send(Input::Disconnected { generation });
    Ok(())
}
