//! End-to-end test on macOS: the agent daemon and each terminal it starts get
//! distinct XNU coalitions via transient `launchd` jobs, leave no lingering
//! jobs in `launchctl list`, and keep exit detection working across handover.
#![cfg(target_os = "macos")]

use std::{
    path::Path,
    process::Command,
    time::Duration,
};

use client::Client;
use proto::{PROTOCOL, Request, Response, TermId};

use crate::common::{serial, wait_for};

fn text(client: &Client, term: TermId) -> String {
    match smol::block_on(client.request(Request::TermRead { term, lines: 50 })) {
        Ok(Response::Text(text)) => text,
        _ => String::new(),
    }
}

fn ppid(pid: u32) -> Option<u32> {
    let out = Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn parse_marker_pid(output: &str, prefix: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let rest = line.split(prefix).nth(1)?;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    })
}

fn term_list(client: &Client) -> Vec<TermId> {
    let Response::TermList(terms) =
        smol::block_on(client.request(Request::TermList { group: "coalition".into() })).unwrap()
    else {
        panic!("no list");
    };
    terms.into_iter().map(|info| info.term).collect()
}

fn create_shell(client: &Client, dir: &Path) -> TermId {
    let Response::TermCreated { term } = smol::block_on(client.request(Request::TermCreate {
        group: "coalition".into(),
        cwd: dir.to_path_buf(),
        command: Some(vec!["/bin/sh".into()]),
        cols: 60,
        rows: 12,
    }))
    .unwrap() else {
        panic!("no terminal");
    };
    term
}

/// Reads the jetsam coalition id that `runningboardd` logged for `pid` when it
/// acquired a power assertion (triggered by `caffeinate`).
fn jetsam_coalition_for(pid: u32) -> Option<u64> {
    let out = Command::new("/usr/bin/log")
        .args([
            "show",
            "--last",
            "15s",
            "--predicate",
            &format!("process == \"runningboardd\" AND eventMessage CONTAINS \"PID {pid},\""),
            "--style",
            "compact",
        ])
        .output()
        .ok()?;
    let needle = "jetsam coalition id: ";
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(rest) = line.split(needle).nth(1)
            && let Some(id_str) = rest.split(|c: char| !c.is_ascii_digit()).next()
            && let Ok(id) = id_str.parse()
        {
            return Some(id);
        }
    }
    None
}

fn lingering_den_jobs(prefix: &str) -> Vec<String> {
    let Ok(out) = Command::new("/bin/launchctl").arg("list").output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .filter(|label| label.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

#[test]
fn daemon_and_each_terminal_run_in_separate_coalitions() {
    let _serial = serial();
    let dir = std::env::temp_dir().join(format!("den-agent-coalition-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let socket = dir.join("agent.sock");
    let state_dir = dir.join("state");
    // SAFETY: the test is the only thread touching the environment.
    unsafe {
        std::env::set_var("DEN_AGENT_SOCKET", &socket);
        std::env::set_var("DEN_STATE_DIR", &state_dir);
        std::env::set_var("DEN_CONFIG_DIR", dir.join("config"));
    }
    let agent = Path::new(env!("CARGO_BIN_EXE_den-agent"));

    let client = Client::connect_local(agent).unwrap();
    let Response::Hello { pid: agent_pid, .. } =
        smol::block_on(client.request(Request::Hello { protocol: PROTOCOL })).unwrap()
    else {
        panic!("no hello");
    };
    assert_eq!(ppid(agent_pid), Some(1), "daemon should be detached under launchd");

    // Start two terminals; both must be detached under launchd (not children of agent_pid).
    let term1 = create_shell(&client, &dir);
    let term2 = create_shell(&client, &dir);

    client.notify(Request::TermInput {
        term: term1,
        data: b"printf 'T1PID:%s\\n' $$; /usr/bin/caffeinate -t 2 >/dev/null 2>&1 & printf 'C1PID:%s\\n' $!\r".to_vec(),
    });
    client.notify(Request::TermInput {
        term: term2,
        data: b"KEPT=alive; printf 'T2PID:%s\\n' $$; /usr/bin/caffeinate -t 2 >/dev/null 2>&1 & printf 'C2PID:%s\\n' $!\r".to_vec(),
    });
    wait_for("term1 pids", || {
        let out = text(&client, term1);
        parse_marker_pid(&out, "T1PID:").is_some() && parse_marker_pid(&out, "C1PID:").is_some()
    });
    wait_for("term2 pids", || {
        let out = text(&client, term2);
        parse_marker_pid(&out, "T2PID:").is_some() && parse_marker_pid(&out, "C2PID:").is_some()
    });

    let out1 = text(&client, term1);
    let out2 = text(&client, term2);
    let pid1 = parse_marker_pid(&out1, "T1PID:").unwrap();
    let pid2 = parse_marker_pid(&out2, "T2PID:").unwrap();
    let caf1 = parse_marker_pid(&out1, "C1PID:").unwrap();
    let caf2 = parse_marker_pid(&out2, "C2PID:").unwrap();

    assert_eq!(ppid(pid1), Some(1), "term1 must not be a child of den-agent");
    assert_eq!(ppid(pid2), Some(1), "term2 must not be a child of den-agent");
    assert_ne!(ppid(pid1), Some(agent_pid));
    assert_ne!(ppid(pid2), Some(agent_pid));

    // Verify no fallback happened in agent.log.
    let log = std::fs::read_to_string(state_dir.join("agent.log")).unwrap_or_default();
    assert!(!log.contains("launchd pty spawn failed"), "unexpected fallback in agent.log:\n{log}");

    // Verify distinct XNU coalition IDs for the two terminals' processes.
    let mut coal1 = None;
    let mut coal2 = None;
    wait_for("runningboardd coalition ids", || {
        if coal1.is_none() {
            coal1 = jetsam_coalition_for(caf1);
        }
        if coal2.is_none() {
            coal2 = jetsam_coalition_for(caf2);
        }
        coal1.is_some() && coal2.is_some()
    });
    assert_ne!(coal1, coal2, "terminals must run in different XNU coalitions: {coal1:?} vs {coal2:?}");

    // No transient launchd jobs should linger while the terminals are running.
    let agent_prefix = format!("com.prisnap.den.agent.{}.", std::process::id());
    let term_prefix = format!("com.prisnap.den.term.{agent_pid}.");
    wait_for("agent transient launchd job booted out", || lingering_den_jobs(&agent_prefix).is_empty());
    assert!(
        lingering_den_jobs(&term_prefix).is_empty(),
        "lingering term jobs: {:?}",
        lingering_den_jobs(&term_prefix)
    );

    // Exiting term1 removes only term1 (via kqueue NOTE_EXIT).
    client.notify(Request::TermInput { term: term1, data: b"exit\r".to_vec() });
    wait_for("term1 removed on exit", || term_list(&client) == vec![term2]);

    // Handover keeps term2 alive and exit detection still works after handover.
    let replaced = client.request(Request::ReplaceAgent { exe: agent.to_path_buf() });
    assert!(smol::block_on(replaced).is_err(), "handover closes connection");
    drop(client);

    let client = Client::connect_local(agent).unwrap();
    client.notify(Request::TermInput { term: term2, data: b"echo STILL=$KEPT\r".to_vec() });
    wait_for("term2 survived handover", || text(&client, term2).contains("STILL=alive"));
    client.notify(Request::TermInput { term: term2, data: b"exit\r".to_vec() });
    wait_for("term2 removed on exit after handover", || term_list(&client).is_empty());

    client.notify(Request::Shutdown);
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(&dir);
}
