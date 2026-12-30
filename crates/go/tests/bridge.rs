//! End-to-end integration tests for `den go` against a real `dlv dap` process.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use go::{Bridge, GoOptions, find_dlv};
use serde_json::{Value, json};

struct Client {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    next_id: u64,
    events: Vec<Value>,
}

impl Client {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to bridge");
        stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        Self { reader, writer, next_id: 0, events: Vec::new() }
    }

    fn request(&mut self, cmd: &str, mut args: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let map = args.as_object_mut().expect("args must be object");
        map.insert("id".into(), json!(id));
        map.insert("cmd".into(), json!(cmd));
        let mut line = args.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.flush().unwrap();

        loop {
            let msg = self.read_line().expect("response from bridge");
            if msg.get("event").is_some() {
                self.events.push(msg);
                continue;
            }
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    fn wait_event(&mut self, event_name: &str, timeout: Duration) -> Value {
        if let Some(ix) = self.events.iter().position(|e| e.get("event").and_then(Value::as_str) == Some(event_name)) {
            return self.events.remove(ix);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let msg = self.read_line().expect("event from bridge");
            if msg.get("event").and_then(Value::as_str) == Some(event_name) {
                return msg;
            }
            self.events.push(msg);
        }
        panic!("timed out waiting for event {event_name:?}; buffered: {:?}", self.events);
    }

    fn read_line(&mut self) -> Option<Value> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        Some(serde_json::from_str(&line).expect("valid JSON line"))
    }
}

fn make_fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("den-go-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("go.mod"), "module example.com/fixture\n\ngo 1.21\n").unwrap();
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    dir.canonicalize().unwrap()
}

fn find_line(dir: &Path, file: &str, needle: &str) -> u32 {
    let content = fs::read_to_string(dir.join(file)).unwrap();
    for (ix, line) in content.lines().enumerate() {
        if line.contains(needle) {
            return (ix + 1) as u32;
        }
    }
    panic!("needle {needle:?} not found in {file}");
}

#[test]
fn breakpoints_stepping_vars_eval_assign_and_run_to() {
    if find_dlv(None).is_err() {
        eprintln!("skipping go bridge test: dlv not installed");
        return;
    }
    let src = r#"package main

import "fmt"

type User struct {
	Name string
	Age  int
}

var appVersion = "1.0"

func double(n int) int {
	res := n * 2
	return res // BP_HELPER
}

func main() {
	user := User{Name: "Santi", Age: 40}
	items := []int{10, 20, 30, 40}
	total := 0
	for i := 0; i < len(items); i++ {
		total += items[i] // BP_LOOP
	}
	doubled := double(total) // BP_BEFORE_CALL
	fmt.Println(appVersion, user.Name, doubled) // BP_AFTER_CALL
}
"#;
    let dir = make_fixture("main", &[("main.go", src)]);
    let bp_before_call = find_line(&dir, "main.go", "BP_BEFORE_CALL");
    let bp_after_call = find_line(&dir, "main.go", "BP_AFTER_CALL");

    let args = vec![
        "--port".into(),
        "0".into(),
        "--root".into(),
        dir.to_string_lossy().into(),
        "main.go".into(),
    ];
    let bridge = Bridge::start(GoOptions::parse(&args).unwrap()).expect("start go bridge");
    let mut client = Client::connect(bridge.port());

    let hello = client.request("hello", json!({ "version": 1 }));
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["waiting"], true);

    let bps = client.request(
        "setBreakpoints",
        json!({ "file": "main.go", "breakpoints": [{ "line": bp_before_call }] }),
    );
    assert_eq!(bps["ok"], true);
    assert_eq!(bps["breakpoints"][0]["line"], bp_before_call);

    assert_eq!(client.request("run", json!({ "entry": true }))["ok"], true);

    // Stops at BP_BEFORE_CALL
    let stop = client.wait_event("stopped", Duration::from_secs(15));
    assert_eq!(stop["file"], "main.go");
    assert_eq!(stop["line"], bp_before_call);
    let vm = stop["vm"].as_u64().unwrap();
    assert!(stop["label"].as_str().unwrap().starts_with("Goroutine "));

    // Locals contain user, items, total
    let locals = stop["locals"].as_array().unwrap();
    let total_var = locals.iter().find(|v| v["name"] == "total").expect("total local");
    assert_eq!(total_var["value"], "100");
    let user_var = locals.iter().find(|v| v["name"] == "user").expect("user local");
    let user_ref = user_var["ref"].as_u64().unwrap();
    assert!(user_ref > 0);

    // Expand struct `user`
    let expanded = client.request("expand", json!({ "ref": user_ref, "start": 0, "count": 50 }));
    assert_eq!(expanded["ok"], true);
    let fields = expanded["vars"].as_array().unwrap();
    assert!(fields.iter().any(|f| f["name"] == "Name" && f["value"].as_str().unwrap().contains("Santi")));

    // Eval expression
    let eval = client.request("eval", json!({ "vm": vm, "frame": 0, "expr": "len(items)" }));
    assert_eq!(eval["ok"], true);
    assert_eq!(eval["value"], "4");

    // Assign variable via eval (`total = 250`)
    let assign = client.request("eval", json!({ "vm": vm, "frame": 0, "expr": "total = 250" }));
    assert_eq!(assign["ok"], true);
    let frame = client.request("frame", json!({ "vm": vm, "frame": 0 }));
    let updated_total = frame["locals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "total")
        .unwrap();
    assert_eq!(updated_total["value"], "250");

    // Step Into `double(total)`
    assert_eq!(client.request("stepIn", json!({ "vm": vm }))["ok"], true);
    let stop_in = client.wait_event("stopped", Duration::from_secs(10));
    assert!(stop_in["frames"][0]["function"].as_str().unwrap().contains("double"));

    // Run to Cursor back in `main` at BP_AFTER_CALL
    assert_eq!(
        client.request("runTo", json!({ "vm": vm, "file": "main.go", "line": bp_after_call }))["ok"],
        true
    );
    let stop_after = client.wait_event("stopped", Duration::from_secs(10));
    assert_eq!(stop_after["line"], bp_after_call);
    let doubled_var = stop_after["locals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "doubled")
        .expect("doubled local");
    assert_eq!(doubled_var["value"], "500");

    // Continue to exit
    assert_eq!(client.request("continue", json!({ "vm": vm }))["ok"], true);
    drop(client);
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn conditional_breakpoint_and_test_mode() {
    if find_dlv(None).is_err() {
        eprintln!("skipping go bridge test: dlv not installed");
        return;
    }
    let src = r#"package main

import "testing"

func TestSum(t *testing.T) {
	sum := 0
	for i := 0; i < 6; i++ {
		sum += i // BP_COND
	}
	if sum != 15 {
		t.Fatalf("unexpected sum %d", sum)
	}
}
"#;
    let dir = make_fixture("testmode", &[("sum_test.go", src)]);
    let bp_cond = find_line(&dir, "sum_test.go", "BP_COND");

    let args = vec![
        "--port".into(),
        "0".into(),
        "--root".into(),
        dir.to_string_lossy().into(),
        "test".into(),
        "sum_test.go".into(),
        "TestSum".into(),
    ];
    let bridge = Bridge::start(GoOptions::parse(&args).unwrap()).expect("start go test bridge");
    let mut client = Client::connect(bridge.port());

    assert_eq!(client.request("hello", json!({ "version": 1 }))["ok"], true);
    let bps = client.request(
        "setBreakpoints",
        json!({
            "file": "sum_test.go",
            "breakpoints": [{ "line": bp_cond, "condition": "i == 4" }]
        }),
    );
    assert_eq!(bps["ok"], true);
    assert_eq!(client.request("run", json!({ "entry": false }))["ok"], true);

    let stop = client.wait_event("stopped", Duration::from_secs(15));
    assert_eq!(stop["file"], "sum_test.go");
    assert_eq!(stop["line"], bp_cond);
    let i_var = stop["locals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "i")
        .expect("i local");
    assert_eq!(i_var["value"], "4");

    let vm = stop["vm"].as_u64().unwrap();
    assert_eq!(client.request("continue", json!({ "vm": vm }))["ok"], true);
    drop(client);
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn catches_uncaught_panic_as_exception() {
    if find_dlv(None).is_err() {
        eprintln!("skipping go bridge test: dlv not installed");
        return;
    }
    let src = r#"package main

func boom() {
	panic("something broke")
}

func main() {
	boom()
}
"#;
    let dir = make_fixture("panic", &[("main.go", src)]);
    let args = vec![
        "--port".into(),
        "0".into(),
        "--root".into(),
        dir.to_string_lossy().into(),
        "main.go".into(),
    ];
    let bridge = Bridge::start(GoOptions::parse(&args).unwrap()).expect("start panic bridge");
    let mut client = Client::connect(bridge.port());

    assert_eq!(client.request("hello", json!({ "version": 1 }))["ok"], true);
    assert_eq!(client.request("setExceptions", json!({ "uncaught": true, "all": false }))["ok"], true);
    assert_eq!(client.request("run", json!({ "entry": false }))["ok"], true);

    let stop = client.wait_event("stopped", Duration::from_secs(15));
    assert_eq!(stop["reason"], "exception");
    assert!(stop["exception"]["message"].as_str().is_some());

    drop(client);
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mode_entry_stops_at_test_function() {
    if find_dlv(None).is_err() {
        eprintln!("skipping go bridge test: dlv not installed");
        return;
    }
    let src = r#"package main

import "testing"

func TestEntry(t *testing.T) {
	x := 42
	if x != 42 {
		t.Fatal("bad")
	}
}
"#;
    let dir = make_fixture("testentry", &[("entry_test.go", src)]);
    let args = vec![
        "--port".into(),
        "0".into(),
        "--root".into(),
        dir.to_string_lossy().into(),
        "test".into(),
        "entry_test.go".into(),
        "TestEntry".into(),
    ];
    let bridge = Bridge::start(GoOptions::parse(&args).unwrap()).expect("start go test bridge");
    let mut client = Client::connect(bridge.port());

    assert_eq!(client.request("hello", json!({ "version": 1 }))["ok"], true);
    // No breakpoints set: clicking Debug on a test sends `run { entry: true }`.
    assert_eq!(client.request("run", json!({ "entry": true }))["ok"], true);

    let stop = client.wait_event("stopped", Duration::from_secs(15));
    assert_eq!(stop["file"], "entry_test.go");
    assert_eq!(stop["reason"], "entry");
    assert!(stop["frames"][0]["function"].as_str().unwrap().contains("TestEntry"));

    let vm = stop["vm"].as_u64().unwrap();
    assert_eq!(client.request("continue", json!({ "vm": vm }))["ok"], true);
    drop(client);
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
}
