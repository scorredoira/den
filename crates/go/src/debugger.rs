//! The Go bridge: Den's debug protocol v1 on one side, `dlv dap` on the other.

use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    net::{Shutdown, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender},
    },
    time::Duration,
};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::{
    dap::{Dap, DapEvent},
    options::{Mode, Options},
};

const VERSION: u64 = 1;
const MAX_FRAMES: u64 = 64;
const INITIAL_LOCALS_LIMIT: u64 = 200;

pub enum Input {
    Dap(DapEvent),
    DapClosed,
    Connected {
        generation: u64,
        stream: TcpStream,
        hello: Value,
    },
    Request {
        generation: u64,
        request: Value,
    },
    Disconnected {
        generation: u64,
    },
    Shutdown,
}

#[derive(Clone, Default)]
pub struct Out(Arc<Mutex<Option<(u64, TcpStream)>>>);

impl Out {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(u64, TcpStream)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, value: &Value) {
        self.send_if(None, value);
    }

    fn send_if(&self, generation: Option<u64>, value: &Value) {
        let mut guard = self.lock();
        let Some((current, stream)) = guard.as_mut() else {
            return;
        };
        if generation.is_some_and(|g| g != *current) {
            return;
        }
        let mut line = value.to_string();
        line.push('\n');
        let _ = stream.write_all(line.as_bytes());
        let _ = stream.flush();
    }

    fn replace(&self, generation: u64, stream: TcpStream) {
        let mut guard = self.lock();
        if let Some((_, old)) = guard.replace((generation, stream)) {
            let _ = old.shutdown(Shutdown::Both);
        }
    }

    fn clear_if(&self, generation: u64) -> bool {
        let mut guard = self.lock();
        if guard.as_ref().is_some_and(|(current, _)| *current == generation) {
            if let Some((_, old)) = guard.take() {
                let _ = old.shutdown(Shutdown::Both);
            }
            return true;
        }
        false
    }
}

#[derive(Clone, Debug)]
struct UserBp {
    line: u32,
    condition: String,
    hit: String,
    log: String,
}

#[derive(Clone, Debug)]
struct TempBp {
    abs_path: PathBuf,
    line: u32,
}

#[derive(Clone, Debug)]
struct FrameEntry {
    dap_id: u64,
    function: String,
    file: String,
    line: u32,
}

#[derive(Clone, Debug)]
struct StoppedGoroutine {
    vm: u64,
    label: String,
    reason: String,
    file: String,
    line: u32,
    exception: Option<Value>,
    frames: Vec<FrameEntry>,
    locals: Vec<Value>,
    globals: u64,
}

#[derive(Clone, Debug)]
struct VarRef {
    dap_ref: u64,
    indexed: u64,
}

pub struct Core {
    dap: Arc<Dap>,
    out: Out,
    options: Options,
    /// True until `configurationDone` has been sent to `dlv dap`.
    waiting: bool,
    /// Breakpoints requested by the current client, keyed by absolute path.
    breakpoints: HashMap<PathBuf, Vec<UserBp>>,
    /// Temporary one-shot breakpoint for `runTo`.
    temp_bp: Option<TempBp>,
    /// Temporary one-shot function breakpoint for `--stop-on-entry`.
    entry_bp_active: bool,
    /// Whether `Uncaught exceptions` (Go panics) is enabled.
    break_on_panic: bool,
    /// Currently stopped goroutines (empty while running).
    stopped: BTreeMap<u64, StoppedGoroutine>,
    /// Focused goroutine (the one that triggered the stop).
    focused_vm: Option<u64>,
    /// Last known total goroutine count.
    running_count: u64,
    /// Monotonic variable reference table, reset on every resume.
    next_ref: u64,
    refs: HashMap<u64, VarRef>,
    /// Generation of the active Den client.
    client_gen: Option<u64>,
}

impl Core {
    pub fn new(dap: Arc<Dap>, out: Out, options: Options) -> Self {
        Self {
            dap,
            out,
            options,
            waiting: true,
            breakpoints: HashMap::new(),
            temp_bp: None,
            entry_bp_active: false,
            break_on_panic: false,
            stopped: BTreeMap::new(),
            focused_vm: None,
            running_count: 1,
            next_ref: 1,
            refs: HashMap::new(),
            client_gen: None,
        }
    }

    pub fn run(mut self, receiver: Receiver<Input>) -> Result<()> {
        while let Ok(input) = receiver.recv() {
            match input {
                Input::Dap(event) => {
                    if self.on_dap_event(event) {
                        break;
                    }
                }
                Input::DapClosed => break,
                Input::Connected { generation, stream, hello } => {
                    self.on_connected(generation, stream, hello);
                }
                Input::Request { generation, request } => {
                    if self.client_gen == Some(generation) {
                        self.on_request(generation, request);
                    }
                }
                Input::Disconnected { generation } => {
                    self.on_disconnected(generation);
                }
                Input::Shutdown => break,
            }
        }
        Ok(())
    }

    fn on_connected(&mut self, generation: u64, stream: TcpStream, hello: Value) {
        self.client_gen = Some(generation);
        self.out.replace(generation, stream);
        let id = hello.get("id").and_then(Value::as_u64).unwrap_or(0);
        let stopped: Vec<Value> = self.stopped.values().map(|s| self.stop_to_json(s)).collect();
        let running = if self.stopped.is_empty() && !self.waiting { self.running_count } else { 0 };
        self.reply_ok(
            generation,
            id,
            json!({
                "version": VERSION,
                "cwd": self.options.root.to_string_lossy(),
                "waiting": self.waiting,
                "running": running,
                "stopped": stopped,
            }),
        );
    }

    fn on_disconnected(&mut self, generation: u64) {
        if !self.out.clear_if(generation) {
            return;
        }
        self.client_gen = None;
        // Clear user breakpoints and resume if attached, so a server isn't left frozen.
        let paths: Vec<PathBuf> = self.breakpoints.keys().cloned().collect();
        self.breakpoints.clear();
        self.temp_bp = None;
        for path in paths {
            let _ = self.dap.request(
                "setBreakpoints",
                json!({ "source": { "path": path.to_string_lossy() }, "breakpoints": [] }),
            );
        }
        if self.break_on_panic {
            self.break_on_panic = false;
            let _ = self.dap.request("setExceptionBreakpoints", json!({ "filters": [] }));
        }
        if !self.stopped.is_empty() {
            let vm = self.focused_vm.unwrap_or(1);
            self.clear_stopped();
            let _ = self.dap.request("continue", json!({ "threadId": vm }));
        }
    }

    fn on_request(&mut self, generation: u64, request: Value) {
        let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
        let cmd = request.get("cmd").and_then(Value::as_str).unwrap_or("");
        let result = match cmd {
            "hello" => {
                let stopped: Vec<Value> = self.stopped.values().map(|s| self.stop_to_json(s)).collect();
                let running = if self.stopped.is_empty() && !self.waiting { self.running_count } else { 0 };
                Ok(json!({
                    "version": VERSION,
                    "cwd": self.options.root.to_string_lossy(),
                    "waiting": self.waiting,
                    "running": running,
                    "stopped": stopped,
                }))
            }
            "run" => self.cmd_run(&request),
            "setBreakpoints" => self.cmd_set_breakpoints(&request),
            "setExceptions" => self.cmd_set_exceptions(&request),
            "continue" => self.cmd_step("continue", &request),
            "next" => self.cmd_step("next", &request),
            "stepIn" => self.cmd_step("stepIn", &request),
            "stepOut" => self.cmd_step("stepOut", &request),
            "pause" => self.cmd_pause(&request),
            "runTo" => self.cmd_run_to(&request),
            "jump" => Err("Go (Delve) does not support setting the next statement".into()),
            "inspect" => Err("Go (Delve) does not support widget inspect".into()),
            "frame" => self.cmd_frame(&request),
            "expand" => self.cmd_expand(&request),
            "eval" => self.cmd_eval(&request),
            "threads" => self.cmd_threads(),
            other => Err(format!("unknown command {other:?}")),
        };
        match result {
            Ok(body) => self.reply_ok(generation, id, body),
            Err(error) => self.reply_err(generation, id, &error),
        }
    }

    fn cmd_run(&mut self, req: &Value) -> Result<Value, String> {
        if !self.waiting {
            return Ok(json!({}));
        }
        let entry = req.get("entry").and_then(Value::as_bool).unwrap_or(false);
        let stop_at_entry = self.options.stop_on_entry
            || (entry && matches!(self.options.mode, Mode::Test { test_name: Some(_), .. }));
        if stop_at_entry {
            self.entry_bp_active = true;
            let _ = self.sync_function_breakpoints();
        }
        self.waiting = false;
        self.dap
            .request("configurationDone", json!({}))
            .map_err(|e| format!("{e:#}"))?;
        Ok(json!({}))
    }

    fn cmd_set_breakpoints(&mut self, req: &Value) -> Result<Value, String> {
        let file = req.get("file").and_then(Value::as_str).unwrap_or("");
        if file.is_empty() {
            return Ok(json!({ "breakpoints": [] }));
        }
        let abs_path = self.to_abs_path(file);
        let raw_bps = req.get("breakpoints").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut user_bps = Vec::with_capacity(raw_bps.len());
        for bp in &raw_bps {
            let line = bp.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
            let condition = bp.get("condition").and_then(Value::as_str).unwrap_or("").to_string();
            let hit = bp.get("hit").and_then(Value::as_str).unwrap_or("").to_string();
            let log = bp.get("log").and_then(Value::as_str).unwrap_or("").to_string();
            user_bps.push(UserBp { line, condition, hit, log });
        }
        if user_bps.is_empty() {
            self.breakpoints.remove(&abs_path);
        } else {
            self.breakpoints.insert(abs_path.clone(), user_bps.clone());
        }
        let placed = self.sync_file_breakpoints(&abs_path)?;
        // Only return the results corresponding to the user's breakpoints (not any temp runTo bp).
        let trimmed: Vec<Value> = placed.into_iter().take(user_bps.len()).collect();
        Ok(json!({ "breakpoints": trimmed }))
    }

    fn sync_file_breakpoints(&self, abs_path: &Path) -> Result<Vec<Value>, String> {
        let mut dap_bps = Vec::new();
        if let Some(list) = self.breakpoints.get(abs_path) {
            for bp in list {
                let mut obj = Map::new();
                obj.insert("line".into(), json!(bp.line));
                if !bp.condition.is_empty() {
                    obj.insert("condition".into(), json!(bp.condition));
                }
                if !bp.hit.is_empty() {
                    obj.insert("hitCondition".into(), json!(translate_hit_condition(&bp.hit)));
                }
                if !bp.log.is_empty() {
                    obj.insert("logMessage".into(), json!(bp.log));
                }
                dap_bps.push(Value::Object(obj));
            }
        }
        if let Some(temp) = &self.temp_bp
            && temp.abs_path == abs_path
        {
            dap_bps.push(json!({ "line": temp.line }));
        }
        let body = self
            .dap
            .request(
                "setBreakpoints",
                json!({
                    "source": { "path": abs_path.to_string_lossy() },
                    "breakpoints": dap_bps,
                }),
            )
            .map_err(|e| format!("{e:#}"))?;
        let mut out = Vec::new();
        if let Some(arr) = body.get("breakpoints").and_then(Value::as_array) {
            for bp in arr {
                let line = bp.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
                let verified = bp.get("verified").and_then(Value::as_bool).unwrap_or(false);
                if verified {
                    out.push(json!({ "line": line }));
                } else {
                    let msg = bp
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("could not set breakpoint");
                    out.push(json!({ "line": line, "error": msg }));
                }
            }
        }
        Ok(out)
    }

    fn cmd_set_exceptions(&mut self, req: &Value) -> Result<Value, String> {
        let uncaught = req.get("uncaught").and_then(Value::as_bool).unwrap_or(false);
        let all = req.get("all").and_then(Value::as_bool).unwrap_or(false);
        self.break_on_panic = uncaught || all;
        let filters: Vec<&str> = if self.break_on_panic {
            vec!["unrecovered-panic", "runtime-fatal-throw"]
        } else {
            Vec::new()
        };
        let _ = self.dap.request("setExceptionBreakpoints", json!({ "filters": filters }));
        Ok(json!({}))
    }

    fn sync_function_breakpoints(&self) -> Result<(), String> {
        let mut fns = Vec::new();
        if self.entry_bp_active {
            let entry = match &self.options.mode {
                Mode::Test { test_name: Some(name), .. } => name.clone(),
                _ => "main.main".to_string(),
            };
            fns.push(json!({ "name": entry }));
        }
        self.dap
            .request("setFunctionBreakpoints", json!({ "breakpoints": fns }))
            .map_err(|e| format!("{e:#}"))?;
        Ok(())
    }

    fn cmd_step(&mut self, dap_cmd: &str, req: &Value) -> Result<Value, String> {
        let vm = req
            .get("vm")
            .and_then(Value::as_u64)
            .or(self.focused_vm)
            .unwrap_or(1);
        let stopped_vms: Vec<u64> = self.stopped.keys().copied().collect();
        self.clear_stopped();
        for s_vm in stopped_vms {
            self.out.send(&json!({ "event": "resumed", "vm": s_vm }));
        }
        self.dap
            .request(dap_cmd, json!({ "threadId": vm }))
            .map_err(|e| format!("{e:#}"))?;
        Ok(json!({}))
    }

    fn cmd_pause(&mut self, req: &Value) -> Result<Value, String> {
        let vm = req.get("vm").and_then(Value::as_u64).unwrap_or(1);
        self.dap
            .request("pause", json!({ "threadId": vm }))
            .map_err(|e| format!("{e:#}"))?;
        Ok(json!({}))
    }

    fn cmd_run_to(&mut self, req: &Value) -> Result<Value, String> {
        let vm = req
            .get("vm")
            .and_then(Value::as_u64)
            .or(self.focused_vm)
            .unwrap_or(1);
        let file = req.get("file").and_then(Value::as_str).unwrap_or("");
        let line = req.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
        if file.is_empty() || line == 0 {
            return Err("runTo requires file and line".into());
        }
        let abs_path = self.to_abs_path(file);
        self.clear_temp_bp();
        self.temp_bp = Some(TempBp { abs_path: abs_path.clone(), line });
        self.sync_file_breakpoints(&abs_path)?;

        let stopped_vms: Vec<u64> = self.stopped.keys().copied().collect();
        self.clear_stopped();
        for s_vm in stopped_vms {
            self.out.send(&json!({ "event": "resumed", "vm": s_vm }));
        }
        self.dap
            .request("continue", json!({ "threadId": vm }))
            .map_err(|e| format!("{e:#}"))?;
        Ok(json!({}))
    }

    fn cmd_frame(&mut self, req: &Value) -> Result<Value, String> {
        let vm = req.get("vm").and_then(Value::as_u64).or(self.focused_vm).unwrap_or(1);
        let frame_ix = req.get("frame").and_then(Value::as_u64).unwrap_or(0) as usize;
        let dap_frame_id = self
            .stopped
            .get(&vm)
            .and_then(|s| s.frames.get(frame_ix))
            .map(|f| f.dap_id)
            .ok_or_else(|| format!("frame {frame_ix} not found"))?;
        let (locals, globals) = self.fetch_frame_vars(dap_frame_id)?;
        Ok(json!({ "locals": locals, "globals": globals }))
    }

    fn cmd_expand(&mut self, req: &Value) -> Result<Value, String> {
        let reference = req.get("ref").and_then(Value::as_u64).unwrap_or(0);
        let start = req.get("start").and_then(Value::as_u64).unwrap_or(0);
        let count = req.get("count").and_then(Value::as_u64).unwrap_or(INITIAL_LOCALS_LIMIT);
        let Some(info) = self.refs.get(&reference).cloned() else {
            return Ok(json!({ "vars": [] }));
        };
        let mut args = json!({ "variablesReference": info.dap_ref });
        if info.indexed > 0 {
            args["filter"] = json!("indexed");
            args["start"] = json!(start);
            args["count"] = json!(count);
        } else if start > 0 {
            // Non-indexed scopes/structs aren't paged in Delve; avoid duplicating on load-more.
            return Ok(json!({ "vars": [] }));
        }
        let body = self
            .dap
            .request("variables", args)
            .map_err(|e| format!("{e:#}"))?;
        let vars = self.decode_dap_vars(body.get("variables").and_then(Value::as_array));
        Ok(json!({ "vars": vars }))
    }

    fn cmd_eval(&mut self, req: &Value) -> Result<Value, String> {
        let vm = req.get("vm").and_then(Value::as_u64).or(self.focused_vm).unwrap_or(1);
        let frame_ix = req.get("frame").and_then(Value::as_u64).unwrap_or(0) as usize;
        let expr = req.get("expr").and_then(Value::as_str).unwrap_or("").trim();
        if expr.is_empty() {
            return Err("empty expression".into());
        }
        let dap_frame_id = self
            .stopped
            .get(&vm)
            .and_then(|s| s.frames.get(frame_ix))
            .map(|f| f.dap_id)
            .ok_or_else(|| "not stopped".to_string())?;

        if let Some((lhs, rhs)) = split_assignment(expr) {
            return self.assign_value(dap_frame_id, expr, lhs, rhs);
        }

        let body = self
            .dap
            .request(
                "evaluate",
                json!({
                    "frameId": dap_frame_id,
                    "expression": expr,
                    "context": "repl",
                }),
            )
            .map_err(|e| format!("{e:#}"))?;
        let value = body.get("result").and_then(Value::as_str).unwrap_or("").to_string();
        let kind = body.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let (reference, count) = self.register_dap_ref(&body);
        Ok(json!({
            "name": expr,
            "value": value,
            "type": kind,
            "ref": reference,
            "count": count,
        }))
    }

    fn cmd_threads(&self) -> Result<Value, String> {
        let stopped: Vec<u64> = self.stopped.keys().copied().collect();
        let running = if stopped.is_empty() && !self.waiting { self.running_count } else { 0 };
        Ok(json!({ "running": running, "stopped": stopped }))
    }

    /// Returns `true` when the debug session has ended and the loop should exit.
    fn on_dap_event(&mut self, event: DapEvent) -> bool {
        match event.event.as_str() {
            "stopped" => {
                self.on_dap_stopped(&event.body);
                false
            }
            "continued" => {
                let stopped_vms: Vec<u64> = self.stopped.keys().copied().collect();
                if !stopped_vms.is_empty() {
                    self.clear_stopped();
                    for vm in stopped_vms {
                        self.out.send(&json!({ "event": "resumed", "vm": vm }));
                    }
                }
                false
            }
            "output" => {
                let category = event.body.get("category").and_then(Value::as_str).unwrap_or("console");
                let output = event.body.get("output").and_then(Value::as_str).unwrap_or("");
                if !output.is_empty() && category != "telemetry" {
                    let file = event
                        .body
                        .get("source")
                        .and_then(|s| s.get("path"))
                        .and_then(Value::as_str)
                        .map(|p| self.to_protocol_path(p))
                        .unwrap_or_default();
                    let line = event.body.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let error = category == "stderr";
                    self.out.send(&json!({
                        "event": "output",
                        "text": output,
                        "file": file,
                        "line": line,
                        "error": error,
                    }));
                }
                false
            }
            "exited" => {
                let code = event.body.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
                if code != 0 {
                    self.out.send(&json!({
                        "event": "output",
                        "text": format!("Process exited with status {code}"),
                        "file": "",
                        "line": 0,
                        "error": true,
                    }));
                }
                false
            }
            "terminated" => true,
            _ => false,
        }
    }

    fn on_dap_stopped(&mut self, body: &Value) {
        // Clear one-shot breakpoints (runTo / stopOnEntry).
        self.clear_temp_bp();
        let was_entry = self.entry_bp_active;
        if self.entry_bp_active {
            self.entry_bp_active = false;
            let _ = self.sync_function_breakpoints();
        }

        let thread_id = body.get("threadId").and_then(Value::as_u64).unwrap_or(1);
        let dap_reason = body.get("reason").and_then(Value::as_str).unwrap_or("breakpoint");
        let mut reason = match dap_reason {
            "step" => "step",
            "pause" => "pause",
            "exception" => "exception",
            "entry" => "entry",
            "function breakpoint" if was_entry => "entry",
            _ => "breakpoint",
        }
        .to_string();

        self.clear_stopped();

        // Fetch all goroutines so the Call Stack shows user goroutines and total count.
        let threads_list = self
            .dap
            .request("threads", json!({}))
            .ok()
            .and_then(|b| b.get("threads").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        if !threads_list.is_empty() {
            self.running_count = threads_list.len() as u64;
        }

        let mut primary = match self.build_stop(thread_id, &threads_list, &reason) {
            Ok(stop) => stop,
            Err(_) => return,
        };

        // Detect panic stops (`runtime.fatalpanic` / `runtime.throw`) and surface as exception.
        if self.break_on_panic && is_panic_stop(&primary.frames) {
            reason = "exception".to_string();
            primary.reason = reason.clone();
            let panic_msg = body
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| self.extract_panic_message(&primary))
                .unwrap_or_else(|| "panic".to_string());
            primary.exception = Some(json!({ "message": panic_msg, "stack": "" }));
        }

        // Collect up to 8 other goroutines currently stopped at a frame in workspace code
        // so the user can inspect concurrent goroutines without runtime noise.
        let mut others = Vec::new();
        for t in &threads_list {
            if others.len() >= 8 {
                break;
            }
            let tid = t.get("id").and_then(Value::as_u64).unwrap_or(0);
            if tid == 0 || tid == thread_id {
                continue;
            }
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            if is_runtime_goroutine_name(name) {
                continue;
            }
            if let Ok(other) = self.build_stop(tid, &threads_list, "pause")
                && other
                    .frames
                    .first()
                    .is_some_and(|f| !Path::new(&f.file).is_absolute() && !f.file.is_empty())
            {
                others.push(other);
            }
        }

        // Send other goroutines first and the primary stopped goroutine last so Den focuses it.
        for other in others {
            let msg = self.stop_event_json(&other);
            self.stopped.insert(other.vm, other);
            self.out.send(&msg);
        }
        let primary_msg = self.stop_event_json(&primary);
        self.focused_vm = Some(primary.vm);
        self.stopped.insert(primary.vm, primary);
        self.out.send(&primary_msg);
    }

    fn build_stop(&mut self, vm: u64, threads: &[Value], reason: &str) -> Result<StoppedGoroutine, String> {
        let stack_body = self
            .dap
            .request(
                "stackTrace",
                json!({ "threadId": vm, "startFrame": 0, "levels": MAX_FRAMES }),
            )
            .map_err(|e| format!("{e:#}"))?;
        let raw_frames = stack_body
            .get("stackFrames")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut frames = Vec::with_capacity(raw_frames.len());
        for f in &raw_frames {
            let dap_id = f.get("id").and_then(Value::as_u64).unwrap_or(0);
            let function = f.get("name").and_then(Value::as_str).unwrap_or("<unknown>").to_string();
            let file = f
                .get("source")
                .and_then(|s| s.get("path"))
                .and_then(Value::as_str)
                .map(|p| self.to_protocol_path(p))
                .unwrap_or_default();
            let line = f.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
            frames.push(FrameEntry { dap_id, function, file, line });
        }

        let (file, line) = frames
            .first()
            .map(|f| (f.file.clone(), f.line))
            .unwrap_or_default();
        let (locals, globals) = match frames.first() {
            Some(top) => self.fetch_frame_vars(top.dap_id).unwrap_or_default(),
            None => (Vec::new(), 0),
        };
        let label = goroutine_label(vm, threads);
        Ok(StoppedGoroutine {
            vm,
            label,
            reason: reason.to_string(),
            file,
            line,
            exception: None,
            frames,
            locals,
            globals,
        })
    }

    fn fetch_frame_vars(&mut self, dap_frame_id: u64) -> Result<(Vec<Value>, u64), String> {
        let scopes_body = self
            .dap
            .request("scopes", json!({ "frameId": dap_frame_id }))
            .map_err(|e| format!("{e:#}"))?;
        let scopes = scopes_body
            .get("scopes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut locals = Vec::new();
        let mut globals_ref = 0u64;

        for scope in &scopes {
            let name = scope.get("name").and_then(Value::as_str).unwrap_or("");
            let dap_ref = scope.get("variablesReference").and_then(Value::as_u64).unwrap_or(0);
            if dap_ref == 0 {
                continue;
            }
            if name.eq_ignore_ascii_case("Globals") || name.to_ascii_lowercase().contains("global") {
                let indexed = scope.get("indexedVariables").and_then(Value::as_u64).unwrap_or(0);
                globals_ref = self.alloc_ref(dap_ref, indexed);
            } else {
                // Locals (includes arguments and return values in Delve).
                if let Ok(vars_body) = self.dap.request(
                    "variables",
                    json!({ "variablesReference": dap_ref }),
                ) {
                    let mut decoded = self.decode_dap_vars(vars_body.get("variables").and_then(Value::as_array));
                    locals.append(&mut decoded);
                }
            }
        }
        Ok((locals, globals_ref))
    }

    fn decode_dap_vars(&mut self, arr: Option<&Vec<Value>>) -> Vec<Value> {
        let Some(arr) = arr else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let name = v.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let value = v.get("value").and_then(Value::as_str).unwrap_or("").to_string();
            let kind = v.get("type").and_then(Value::as_str).unwrap_or("").to_string();
            let (reference, count) = self.register_dap_ref(v);
            out.push(json!({
                "name": name,
                "value": value,
                "type": kind,
                "ref": reference,
                "count": count,
            }));
        }
        out
    }

    fn register_dap_ref(&mut self, obj: &Value) -> (u64, u64) {
        let dap_ref = obj.get("variablesReference").and_then(Value::as_u64).unwrap_or(0);
        if dap_ref == 0 {
            return (0, 0);
        }
        let indexed = obj.get("indexedVariables").and_then(Value::as_u64).unwrap_or(0);
        let named = obj.get("namedVariables").and_then(Value::as_u64).unwrap_or(0);
        let id = self.alloc_ref(dap_ref, indexed);
        (id, indexed + named)
    }

    fn alloc_ref(&mut self, dap_ref: u64, indexed: u64) -> u64 {
        let id = self.next_ref;
        self.next_ref += 1;
        self.refs.insert(id, VarRef { dap_ref, indexed });
        id
    }

    /// Assigns `lhs = rhs` using Delve's `setVariable` (supports locals, globals,
    /// struct fields like `user.Name = "Bob"`, and slice elements like `items[0] = 9`).
    fn assign_value(&mut self, dap_frame_id: u64, full_expr: &str, lhs: &str, rhs: &str) -> Result<Value, String> {
        let body = if let Some((parent_expr, child_name)) = split_member(lhs) {
            let parent = self
                .dap
                .request(
                    "evaluate",
                    json!({
                        "frameId": dap_frame_id,
                        "expression": parent_expr,
                        "context": "repl",
                    }),
                )
                .map_err(|e| format!("{e:#}"))?;
            let parent_ref = parent.get("variablesReference").and_then(Value::as_u64).unwrap_or(0);
            if parent_ref == 0 {
                return Err(format!("cannot assign to {lhs}"));
            }
            self.dap
                .request(
                    "setVariable",
                    json!({
                        "variablesReference": parent_ref,
                        "name": child_name,
                        "value": rhs,
                    }),
                )
                .map_err(|e| format!("{e:#}"))?
        } else {
            let scopes_body = self
                .dap
                .request("scopes", json!({ "frameId": dap_frame_id }))
                .map_err(|e| format!("{e:#}"))?;
            let scopes = scopes_body
                .get("scopes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut last_err = format!("variable {lhs} not found");
            let mut updated = None;
            for scope in &scopes {
                let scope_ref = scope.get("variablesReference").and_then(Value::as_u64).unwrap_or(0);
                if scope_ref == 0 {
                    continue;
                }
                match self.dap.request(
                    "setVariable",
                    json!({
                        "variablesReference": scope_ref,
                        "name": lhs,
                        "value": rhs,
                    }),
                ) {
                    Ok(res) => {
                        updated = Some(res);
                        break;
                    }
                    Err(err) => last_err = format!("{err:#}"),
                }
            }
            updated.ok_or(last_err)?
        };
        let value = body.get("value").and_then(Value::as_str).unwrap_or("").to_string();
        let kind = body.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let (reference, count) = self.register_dap_ref(&body);
        Ok(json!({
            "name": full_expr,
            "value": value,
            "type": kind,
            "ref": reference,
            "count": count,
        }))
    }

    fn extract_panic_message(&self, stop: &StoppedGoroutine) -> Option<String> {
        // In `runtime.fatalpanic`, the argument `msgs` is a `*runtime._panic` with `arg`.
        // In `runtime.throw`, the argument `s` is the string message.
        for var in &stop.locals {
            let name = var.get("name").and_then(Value::as_str).unwrap_or("");
            let value = var.get("value").and_then(Value::as_str).unwrap_or("");
            if (name == "s" || name == "e" || name == "msgs") && !value.is_empty() {
                return Some(format!("panic: {value}"));
            }
        }
        None
    }

    fn clear_temp_bp(&mut self) {
        if let Some(temp) = self.temp_bp.take() {
            let _ = self.sync_file_breakpoints(&temp.abs_path);
        }
    }

    fn clear_stopped(&mut self) {
        self.stopped.clear();
        self.focused_vm = None;
        self.refs.clear();
        self.next_ref = 1;
    }

    fn to_abs_path(&self, file: &str) -> PathBuf {
        let path = Path::new(file);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.options.root.join(path)
        }
    }

    fn to_protocol_path(&self, abs: &str) -> String {
        let path = Path::new(abs);
        if let Ok(rel) = path.strip_prefix(&self.options.root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        // Files outside workspace root (Go stdlib, GOMODCACHE) stay absolute so Den can open them.
        abs.to_string()
    }

    fn stop_to_json(&self, stop: &StoppedGoroutine) -> Value {
        let frames: Vec<Value> = stop
            .frames
            .iter()
            .map(|f| json!({ "function": f.function, "file": f.file, "line": f.line }))
            .collect();
        let mut obj = json!({
            "vm": stop.vm,
            "label": stop.label,
            "reason": stop.reason,
            "file": stop.file,
            "line": stop.line,
            "frames": frames,
            "locals": stop.locals,
            "globals": stop.globals,
        });
        if let Some(exc) = &stop.exception {
            obj["exception"] = exc.clone();
        }
        obj
    }

    fn stop_event_json(&self, stop: &StoppedGoroutine) -> Value {
        let mut obj = self.stop_to_json(stop);
        obj["event"] = json!("stopped");
        obj
    }

    fn reply_ok(&self, generation: u64, id: u64, mut body: Value) {
        if let Some(map) = body.as_object_mut() {
            map.insert("id".into(), json!(id));
            map.insert("ok".into(), json!(true));
        }
        self.out.send_if(Some(generation), &body);
    }

    fn reply_err(&self, generation: u64, id: u64, error: &str) {
        self.out.send_if(Some(generation), &json!({ "id": id, "ok": false, "error": error }));
    }
}

/// Translates Den's hit count syntax (`5`, `>= 5`, `% 5`) to Delve's `hitCondition`.
fn translate_hit_condition(hit: &str) -> String {
    let trimmed = hit.trim();
    if trimmed.chars().all(|c| c.is_ascii_digit()) && !trimmed.is_empty() {
        format!("== {trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// Splits a simple assignment (`x = 5`, `u.Name = "a"`) while ignoring `==`, `!=`, `<=`, `>=`, `:=`.
fn split_assignment(expr: &str) -> Option<(&str, &str)> {
    let bytes = expr.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' && q != b'`' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => in_quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let prev = if i > 0 { bytes[i - 1] } else { 0 };
                let next = bytes.get(i + 1).copied().unwrap_or(0);
                if next == b'=' || matches!(prev, b'=' | b'!' | b'<' | b'>' | b':' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^') {
                    i += 2;
                    continue;
                }
                let lhs = expr[..i].trim();
                let rhs = expr[i + 1..].trim();
                if !lhs.is_empty() && !rhs.is_empty() {
                    return Some((lhs, rhs));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits `user.Name` → `("user", "Name")` or `items[0]` → `("items", "[0]")`.
fn split_member(lhs: &str) -> Option<(&str, &str)> {
    let trimmed = lhs.trim();
    if trimmed.ends_with(']')
        && let Some(open) = trimmed.rfind('[')
        && open > 0
    {
        return Some((&trimmed[..open], &trimmed[open..]));
    }
    if let Some(dot) = trimmed.rfind('.')
        && dot > 0
        && dot + 1 < trimmed.len()
    {
        return Some((&trimmed[..dot], &trimmed[dot + 1..]));
    }
    None
}

fn is_panic_stop(frames: &[FrameEntry]) -> bool {
    frames
        .first()
        .is_some_and(|f| f.function == "runtime.fatalpanic" || f.function == "runtime.throw")
}

fn is_runtime_goroutine_name(name: &str) -> bool {
    name.contains("runtime.gopark")
        || name.contains("runtime.gcBgMarkWorker")
        || name.contains("runtime.runfinq")
        || name.contains("runtime.bgsweep")
        || name.contains("runtime.bgscavenge")
        || name.contains("runtime.forcegchelper")
        || name.contains("runtime.signal_recv")
}

fn goroutine_label(vm: u64, threads: &[Value]) -> String {
    if let Some(t) = threads.iter().find(|t| t.get("id").and_then(Value::as_u64) == Some(vm))
        && let Some(name) = t.get("name").and_then(Value::as_str)
        && !name.is_empty()
    {
        // Delve formats names like "* [Go 1] main.main (Thread 1234)" or "Goroutine 1".
        return format!("Goroutine {vm}");
    }
    format!("Goroutine {vm}")
}

/// Starts the DAP `initialize` + `launch`/`attach` handshake and waits for `initialized`
/// (or a launch error such as a Go compilation failure) before the bridge starts listening.
pub fn initialize_target(
    dap: &Arc<Dap>,
    options: &Options,
    inputs: &Sender<Input>,
    init_rx: Receiver<Result<(), String>>,
) -> Result<()> {
    dap.request(
        "initialize",
        json!({
            "clientID": "den",
            "clientName": "Den",
            "adapterID": "go",
            "locale": "en-US",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "pathFormat": "path",
            "supportsVariableType": true,
            "supportsVariablePaging": true,
        }),
    )?;

    let (cmd, args) = build_launch_request(options);
    let launch_rx = dap.send_async(cmd, args)?;

    // Delve responds to `launch` only after `configurationDone`, UNLESS launch/build fails early.
    // Wait until either `initialized` arrives (build succeeded, target ready for breakpoints)
    // or `launch` fails immediately (e.g. Go build error).
    loop {
        if let Ok(res) = init_rx.recv_timeout(Duration::from_millis(50)) {
            res.map_err(|e| anyhow::anyhow!("{e}"))?;
            break;
        }
        if let Ok(res) = launch_rx.try_recv() {
            match res {
                Ok(_) => break,
                Err(err) => anyhow::bail!("{err}"),
            }
        }
    }

    // Drain the eventual `launch` response on a background thread once `configurationDone` runs.
    let inputs_err = inputs.clone();
    std::thread::Builder::new()
        .name("dlv-launch-wait".into())
        .spawn(move || {
            if let Ok(Err(err)) = launch_rx.recv() {
                eprintln!("go: {err}");
                let _ = inputs_err.send(Input::Shutdown);
            }
        })
        .ok();

    Ok(())
}

fn build_launch_request(options: &Options) -> (&'static str, Value) {
    let mut env_map = Map::new();
    for (k, v) in &options.env {
        env_map.insert(k.clone(), json!(v));
    }
    match &options.mode {
        Mode::Debug { program } => {
            let mut args = json!({
                "mode": "debug",
                "program": program.to_string_lossy(),
                "cwd": options.wd.to_string_lossy(),
                "args": options.args,
                "stopOnEntry": false,
                "showGlobalVariables": true,
                "dlvLoadConfig": {
                    "followPointers": true,
                    "maxVariableRecurse": 1,
                    "maxStringLen": 512,
                    "maxArrayValues": 200,
                    "maxStructFields": -1,
                },
            });
            if let Some(flags) = &options.build_flags {
                args["buildFlags"] = json!(flags);
            }
            if !env_map.is_empty() {
                args["env"] = Value::Object(env_map);
            }
            ("launch", args)
        }
        Mode::Test { program, test_name } => {
            let mut test_args = Vec::new();
            if let Some(name) = test_name {
                let pattern = if name.starts_with('^') {
                    name.clone()
                } else {
                    format!("^{name}$")
                };
                test_args.push("-test.run".to_string());
                test_args.push(pattern);
            }
            test_args.extend(options.args.iter().cloned());
            let mut args = json!({
                "mode": "test",
                "program": program.to_string_lossy(),
                "cwd": options.wd.to_string_lossy(),
                "args": test_args,
                "stopOnEntry": false,
                "showGlobalVariables": true,
                "dlvLoadConfig": {
                    "followPointers": true,
                    "maxVariableRecurse": 1,
                    "maxStringLen": 512,
                    "maxArrayValues": 200,
                    "maxStructFields": -1,
                },
            });
            if let Some(flags) = &options.build_flags {
                args["buildFlags"] = json!(flags);
            }
            if !env_map.is_empty() {
                args["env"] = Value::Object(env_map);
            }
            ("launch", args)
        }
        Mode::Exec { program } => {
            let mut args = json!({
                "mode": "exec",
                "program": program.to_string_lossy(),
                "cwd": options.wd.to_string_lossy(),
                "args": options.args,
                "stopOnEntry": false,
                "showGlobalVariables": true,
            });
            if !env_map.is_empty() {
                args["env"] = Value::Object(env_map);
            }
            ("launch", args)
        }
        Mode::Attach { pid } => (
            "attach",
            json!({
                "mode": "local",
                "processId": pid,
                "showGlobalVariables": true,
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_condition_translation() {
        assert_eq!(translate_hit_condition("5"), "== 5");
        assert_eq!(translate_hit_condition(">= 3"), ">= 3");
        assert_eq!(translate_hit_condition("% 4"), "% 4");
    }

    #[test]
    fn assignment_detection() {
        assert_eq!(split_assignment("x = 5"), Some(("x", "5")));
        assert_eq!(split_assignment("u.Name = \"a=b\""), Some(("u.Name", "\"a=b\"")));
        assert_eq!(split_assignment("x == 5"), None);
        assert_eq!(split_assignment("x != 5"), None);
        assert_eq!(split_assignment("x <= 5"), None);
        assert_eq!(split_assignment("x := 5"), None);
        assert_eq!(split_assignment("fn(a = 1)"), None);
    }
}
