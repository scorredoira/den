//! The `den` command in terminals: the agent binary itself, linked as `den`
//! in a folder that comes first in each terminal's PATH. It talks to the
//! agent on its own machine, so it works the same over SSH.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use client::Client;
use proto::{Request, Response, TermId};

use crate::platform;

pub const USAGE: &str = "\
Usage:
  den <path>          opens a folder, or a file in its repo, in a new
                      window of its own, a plain editor: the code, and
                      the files and the search from its bar; over SSH,
                      in the app connected to this server. In den's
                      terminals, in the terminal's window if it's
                      already one of its workspaces; a file, in that
                      window in any case, in the workspace in front.
                      What's open
                      in a window of its own isn't remembered unless
                      kept.
  den -n <path>       in a window of its own, also in den's terminals.
  den -t [<path>]     a new window in Terminal Mode (only the terminals,
                      with the workspaces and the agents beside them) on
                      the folder's workspace, or the current folder's.
  den -s <server> [<path>]
                      opens a window on the server (a name from
                      ~/.ssh/config or user@host) with the path there,
                      relative to its home folder, or the home folder.
                      What's open in it isn't remembered unless kept.
  den worktree <name> creates a worktree in the repo of the current folder,
                      running its .den/setup if it has one, and prints its
                      path. Inside den, the app also opens it.
  den add <path>      adds the folder (its repo, if it's in one) to the
                      workspaces, as Add to Workspaces. A folder that
                      doesn't exist yet is created.

In den's terminals, these act on the workspace of the terminal they run in.
Paths are relative to the current folder; lines and columns start at 1. The
keyboard stays in the terminal unless --focus.

  den where           prints what's in front as JSON: the workspace (server,
                      path, repo, branch, worktree or not), its tabs and
                      the active one with its cursor, the panels shown,
                      and the debugger's session (status, the command it
                      ran, the program's page, the last line it
                      revealed).
  den workspace <path | name | branch>
                      brings that workspace to the front.
  den show <file>[:<line>[:<col>]] [--focus]
                      opens the file with the cursor at that line; on a
                      file already open, goes to its tab.
  den show <file>:<line>[:<col>]-<line>[:<col>] [--focus]
                      opens it with that range selected (whole lines
                      without columns).
  den diff [<file>]   shows the uncommitted changes of the file, or the
                      list of changed files.
  den commit <sha> [<file>]
                      opens the commit (a short hash will do) in the
                      Graph tab, at the file's changes if given.
  den commits <rev>... [--files <path>...] [--exclude <path>...]
                      shows the commits (shas, or ranges a..b oldest
                      first) one after another in the Graph tab, each
                      with its message over its changes; only those of
                      the paths --files (or -- <path>...) match, not of
                      --exclude's (git's patterns: '*_test.ts'). With
                      Markdown on stdin, a `## <sha>` section's text
                      shows in place of that commit's message. A
                      click on a commit's hash opens it whole (every
                      file); Esc goes back to them as they were.
  den doc [<title>]   shows the Markdown read from stdin in a tab, which
                      opens again with the workspace until closed.
  den edit [--idle <seconds>] [<title>]
                      opens the text read from stdin in a tab with no
                      file behind it, for a program to edit text it
                      keeps (cripta: encrypted). It prints `opened`,
                      then for each save `saved <bytes>` and the text;
                      if stdin had a NUL byte after the text, the
                      program then answers each save with a line on
                      stdin, `ok` or why it couldn't. It ends when the
                      tab closes: with --idle, after that long without
                      edits and nothing unsaved, printing `idle`. The
                      text isn't written to disk nor sent to a
                      language server.
  den selection       prints the file and range selected in the editor
                      (path:line:col-line:col), then the selected text.
                      In the Graph tab, of the open commit's changes: the
                      same, ` at <sha>` (and ` (old)` from a removed
                      line), or `commit <sha>` for its message or a note.
  den tabs            lists the files open in the editor, the active one
                      with its cursor.
  den close <file> | --all
                      closes the file's tabs, or every tab; none if one
                      has unsaved changes.
  den panel show | hide <panel>
                      workspaces, agents, files, outline, search,
                      references, changes, history, debugger, callstack,
                      variables, watch, breakpoints, terminals, console
                      or notes.
  den reveal <file>   selects the file in the files panel.
  den message <text>  shows a message in the status bar.
  den shortcuts       lists the app's shortcuts: name, keys (- for none),
                      what they do, and the default if changed.
  den shortcuts set <name> <keys>
                      gives one these keys (cmd-alt-w, f16; '' for none),
                      unless another has them.
  den shortcuts reset <name>
                      gives one its default keys back.
  den keys            the last keystrokes the app got: the keys, the
                      action they ran (or nothing) and where the focus
                      was.
  den notes           prints the workspace's notes (its Notes panel).
  den notes add [<text>]
                      adds a line to them: the text, or stdin.
  den notes set [<text>]
                      replaces them with the text, or stdin; with ''
                      it clears them.
  den workspaces      lists the workspaces open on every server: working,
                      waiting (asking something) or finished unseen.
  den agents [--json] the terminals running a coding agent (Claude Code,
                      Codex, agy…) on this machine, in every workspace: id,
                      state (working, waiting or idle), agent, workspace and
                      title. Works outside den's terminals too.
  den term list       the workspace's terminals: id, title, `*` the active.
  den term new [--right | --down] [--focus] [<command>...]
                      opens a terminal (a new tab, or split from this
                      one), types the command in its shell and prints its id.
  den term read <id> [<lines>]
                      prints its last lines (50 by default).
  den term send <id> [--no-enter] <text>...
                      types the text in it, and Enter.
  den term focus <id> shows it and gives it the keyboard.
  den term close <id> closes it, ending what runs in it.

  den debug state     prints the debugger's state as JSON: the session, the
                      stopped VMs, the focused stop with its frames and
                      locals, the breakpoints and the end of the console.
  den debug start [<file>]
                      starts a session (F5) on the file, or the open one.
  den debug inspect   lets the user pick a widget on the app being debugged;
                      the line that made it opens, and `den debug state`
                      gives it as `revealed`.
  den debug stop | restart | continue | next | in | out | pause
                      Shift-F5, Cmd-Shift-F5, F5, F10, F11, Shift-F11 and F6.
  den debug break <file>:<line>
                      sets a breakpoint there.
  den debug clear [<file>:<line>]
                      removes that breakpoint, or all of them.
  den debug eval <expr>...
                      evaluates it in the focused frame: {value, type}.
  den debug wait [stop | connected | idle] [<seconds>]
                      waits for a VM to stop (or for the session to
                      connect, or to end), 30 seconds at most, and prints
                      the state. A session that fails ends the wait too.
  den debug target [<name>]
                      prints the target the launch command runs the
                      program on, and the list (`targets` in
                      .den/debug.json); with a name, picks it.
  den debug join --port <port> [--no-page] -- <command>... -- <command>...
                      one session over several programs: starts each
                      command once the one before listens ({port} in it is
                      a free port of its own) and serves them as one
                      program on <port>. See docs/debugger.md.
  den chrome ...      the Chrome bridge: a page in Chrome debugged like a
                      program. See docs/chrome.md.
  den go ...          the Go bridge (Delve): debugs Go packages, tests,
                      binaries or PIDs. See docs/go.md.
";

/// Links `den` to this binary (see `proto::link_den`).
pub fn install() -> Result<()> {
    proto::link_den(&std::env::current_exe()?)
}

/// The Claude Code skill that tells Claude about the `den` commands.
const SKILL: &str = include_str!("skill.md");

/// Installs the skill where Claude Code looks for the user's, if Claude
/// Code is installed (`~/.claude` exists). Kept up to date with the agent.
pub fn install_skill() -> Result<()> {
    let Some(claude) = std::env::home_dir().map(|home| home.join(".claude")).filter(|dir| dir.is_dir()) else {
        return Ok(());
    };
    let dir = claude.join("skills").join(proto::APP);
    let file = dir.join("SKILL.md");
    if std::fs::read_to_string(&file).is_ok_and(|text| text == SKILL) {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(file, SKILL)?;
    Ok(())
}

/// Whether we were invoked through the `den` link rather than as `den-agent`.
pub fn invoked_as_den() -> bool {
    std::env::args_os()
        .next()
        .map(PathBuf::from)
        .and_then(|path| path.file_stem().map(|name| name == proto::APP))
        .unwrap_or(false)
}

/// `den <path>`: in den's terminals, the window showing the terminal opens
/// it if it's already one of its workspaces, or if it's a file (else the app opens a window
/// of its own); outside them (or if that window doesn't answer), a window of its
/// own, as `den -n`, so that it isn't remembered unless kept.
pub fn open(arg: &str) -> Result<()> {
    let path = std::path::absolute(arg)?;
    let path = path.canonicalize().with_context(|| format!("{arg}: no such file or folder"))?;
    let (root, file) = proto::open_target(&path);
    if own_term().is_some() && open_here(root, file).is_ok() {
        return Ok(());
    }
    open_new(&[arg.to_string()])
}

/// `den -n <path>`: asks the app to open it in a new window of its own, a
/// plain editor. With no app connected, it starts one on this machine (its
/// first window is one of its own); over SSH, there's no app to start.
pub fn open_new(args: &[String]) -> Result<()> {
    let [arg] = args else {
        eprint!("{USAGE}");
        std::process::exit(2);
    };
    let path = std::path::absolute(arg)?;
    let path = path.canonicalize().with_context(|| format!("{arg}: no such file or folder"))?;
    let (root, file) = proto::open_target(&path);
    let mut command = vec!["window".to_string(), root.to_string_lossy().into_owned()];
    command.extend(file.map(|file| file.to_string_lossy().into_owned()));
    let asked = connect().and_then(|client| {
        smol::block_on(client.request(Request::Command {
            args: command,
            cwd: std::env::current_dir()?,
            term: own_term(),
        }))
    });
    match asked {
        Ok(_) => Ok(()),
        Err(_) if std::env::var_os("SSH_CONNECTION").is_none() => platform::launch_app(&[path.as_os_str()]),
        Err(err) => Err(err).with_context(|| format!("could not open {arg}")),
    }
}

/// `den -t [<path>]`: asks the app for a new window in Terminal Mode on the
/// workspace of `path` (or of the current folder). With no app connected,
/// it starts one on this machine.
pub fn open_terminals(args: &[String]) -> Result<()> {
    let arg = match args {
        [] => ".",
        [arg] => arg.as_str(),
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    };
    let path = std::path::absolute(arg)?;
    let path = path.canonicalize().with_context(|| format!("{arg}: no such file or folder"))?;
    let (root, _) = proto::open_target(&path);
    let command = vec!["-t".to_string(), root.to_string_lossy().into_owned()];
    let asked = connect().and_then(|client| {
        smol::block_on(client.request(Request::Command {
            args: command.clone(),
            cwd: std::env::current_dir()?,
            term: own_term(),
        }))
    });
    match asked {
        Ok(_) => Ok(()),
        Err(_) if std::env::var_os("SSH_CONNECTION").is_none() => {
            let command: Vec<&std::ffi::OsStr> = command.iter().map(|arg| arg.as_ref()).collect();
            platform::launch_app(&command)
        }
        Err(err) => Err(err).with_context(|| format!("could not open {arg}")),
    }
}

/// `den -s <server> [<path>]`: asks the app to open a window on `server`,
/// with `path` there. With no app connected, it starts one on this machine.
pub fn server(args: &[String]) -> Result<()> {
    let ([server] | [server, _]) = args else {
        eprint!("{USAGE}");
        std::process::exit(2);
    };
    let mut command = vec!["-s".to_string()];
    command.extend(args.iter().cloned());
    let asked = connect().and_then(|client| {
        smol::block_on(client.request(Request::Command {
            args: command.clone(),
            cwd: std::env::current_dir()?,
            term: own_term(),
        }))
    });
    match asked {
        Ok(_) => Ok(()),
        Err(_) if std::env::var_os("SSH_CONNECTION").is_none() => {
            let command: Vec<&std::ffi::OsStr> = command.iter().map(|arg| arg.as_ref()).collect();
            platform::launch_app(&command)
        }
        Err(err) => Err(err).with_context(|| format!("could not open {server}")),
    }
}

/// `den worktree <name>`: prints only the path on stdout (messages go to
/// stderr), so that `cd "$(den task x)"` works.
pub fn task(args: &[String]) -> Result<()> {
    let [name] = args else {
        eprint!("{USAGE}");
        std::process::exit(2);
    };
    let cwd = std::env::current_dir()?;
    let client = Client::connect_local(&std::env::current_exe()?).context("could not talk to the agent")?;
    eprintln!("creating worktree {name}…");
    let response = smol::block_on(client.request(Request::TaskCreate {
        repo: cwd.clone(),
        name: name.clone(),
        open: false,
    }))?;
    let Response::Task(task) = response else {
        bail!("unexpected response from the agent: {response:?}");
    };
    // The app lists it as the user's, as one made from its New Worktree;
    // with the app closed nothing lists it yet.
    let _ = smol::block_on(client.request(Request::Command {
        args: vec!["own".into(), task.path.to_string_lossy().into_owned()],
        cwd: cwd.clone(),
        term: own_term(),
    }));
    if own_term().is_some()
        && let Err(err) = open_here(task.path.clone(), None)
    {
        eprintln!("could not open it: {err:#}");
    }
    println!("{}", task.path.display());
    Ok(())
}

/// `den add <path>`: the agent keeps it in its list, so it's added with the
/// app closed too; the app's window running the command then reads the list
/// again (a window of `den -s` keeps it, for the main window to list).
pub fn add(args: &[String]) -> Result<()> {
    let [arg] = args else {
        eprint!("{USAGE}");
        std::process::exit(2);
    };
    let path = std::path::absolute(arg)?;
    let created = !path.exists();
    if created {
        std::fs::create_dir_all(&path).with_context(|| format!("could not create {arg}"))?;
    }
    let path = path.canonicalize()?;
    if created {
        eprintln!("created {}", path.display());
    }
    if !path.is_dir() {
        bail!("{arg} is not a folder");
    }
    // What the workspaces list: its repo, if it's in one.
    let kept = crate::tasks::folder_for(&path)?;
    let client = connect()?;
    smol::block_on(client.request(Request::RepoAdd { path: path.clone() }))?;
    // No window to show it yet: it's listed when the app opens.
    let _ = smol::block_on(client.request(Request::Command {
        args: vec!["add".into(), kept.to_string_lossy().into_owned()],
        cwd: std::env::current_dir()?,
        term: own_term(),
    }));
    Ok(())
}

/// Opens `root`, with `file` in it, in the window showing this terminal.
fn open_here(root: PathBuf, file: Option<PathBuf>) -> Result<()> {
    let mut args = vec!["open".to_string(), root.to_string_lossy().into_owned()];
    args.extend(file.map(|file| file.to_string_lossy().into_owned()));
    let response = smol::block_on(connect()?.request(Request::Command {
        args,
        cwd: std::env::current_dir()?,
        term: own_term(),
    }))?;
    match response {
        Response::Text(_) => Ok(()),
        other => bail!("unexpected response from the agent: {other:?}"),
    }
}

/// The terminal of den this runs in, if any.
fn own_term() -> Option<TermId> {
    std::env::var("DEN_TERM").ok()?.parse().ok()
}

fn connect() -> Result<std::sync::Arc<Client>> {
    Client::connect_local(&std::env::current_exe()?).context("could not talk to the agent")
}

/// A command the app runs (see `USAGE`): it prints the app's answer.
pub fn command(args: &[String]) -> Result<()> {
    let mut args = args.to_vec();
    // Markdown comes from stdin; the app gets it as the last argument.
    if args[0] == "doc" {
        if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!("pipe the Markdown into it: echo \"# Title\" | den doc");
        }
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        let title = match args[1..].join(" ") {
            title if title.is_empty() => "Notes".to_string(),
            title => title,
        };
        args = vec!["doc".into(), title, text];
    }
    if args[0] == "commits" {
        args = commits(&args[1..])?;
    }
    // `den notes add|set`: the words, or stdin.
    if args[0] == "notes" && args.len() >= 2 && matches!(args[1].as_str(), "add" | "set") {
        let text = if args.len() > 2 {
            args[2..].join(" ")
        } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
            text
        } else {
            bail!("the text? den notes {} <text>, or pipe it in", args[1]);
        };
        args = vec!["notes".into(), args[1].clone(), text];
    }
    let client = connect()?;
    let response = smol::block_on(client.request(Request::Command {
        args,
        cwd: std::env::current_dir()?,
        term: own_term(),
    }))?;
    let Response::Text(text) = response else {
        bail!("unexpected response from the agent: {response:?}");
    };
    print_text(&text);
    Ok(())
}

/// `den commits <rev>... [--files <path>...] [--exclude <path>...] [-- <path>...]`:
/// read here, where the repo is, and sent as `commits`, how many, the notes
/// read from stdin (if it isn't a terminal) and what `git show` said.
fn commits(args: &[String]) -> Result<Vec<String>> {
    let (mut revs, mut files, mut exclude) = (Vec::new(), Vec::new(), Vec::new());
    let mut into = &mut revs;
    let mut paths = false;
    for arg in args {
        match arg.as_str() {
            "--files" if !paths => into = &mut files,
            "--exclude" if !paths => into = &mut exclude,
            "--" if !paths => (into, paths) = (&mut files, true),
            flag if flag.starts_with("--") && !paths => bail!("{flag}: den commits <rev>... [--files <path>...] [--exclude <path>...]"),
            _ => into.push(arg.clone()),
        }
    }
    if revs.is_empty() {
        bail!("which commits? den commits <rev>... (a sha or a range a..b)");
    }
    let mut notes = String::new();
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut notes)?;
    }
    let (count, show) = crate::git::show_commits(&std::env::current_dir()?, &revs, &files, &exclude)?;
    if show.len() > MAX_COMMITS_TEXT {
        bail!("the {count} commits' changes are {} MB, too many to show: fewer commits, or --files", show.len() >> 20);
    }
    Ok(vec!["commits".into(), count.to_string(), notes, show])
}

/// What `den commits` sends the app at most, under the largest message.
const MAX_COMMITS_TEXT: usize = 48 << 20;

/// `den term …`: reading, typing in and closing a terminal is the agent's
/// own; opening one, or anything about where it is, the app's.
pub fn term(args: &[String]) -> Result<()> {
    let id = |arg: Option<&String>| -> Result<TermId> {
        let arg = arg.context("which terminal? (`den term list`)")?;
        arg.parse().with_context(|| format!("{arg}: not a terminal id"))
    };
    match args.first().map(String::as_str) {
        Some("read") => {
            let term = id(args.get(1))?;
            let lines = match args.get(2) {
                Some(lines) => lines.parse().with_context(|| format!("{lines}: not a number of lines"))?,
                None => 50,
            };
            let response = smol::block_on(connect()?.request(Request::TermRead { term, lines }))?;
            let Response::Text(text) = response else {
                bail!("unexpected response from the agent: {response:?}");
            };
            print_text(&text);
            Ok(())
        }
        Some("send") => {
            let term = id(args.get(1))?;
            let mut words = &args[2..];
            let enter = words.first().is_none_or(|word| word != "--no-enter");
            if !enter {
                words = &words[1..];
            }
            let client = connect()?;
            let input = |data: Vec<u8>| smol::block_on(client.request(Request::TermInput { term, data }));
            input(words.join(" ").into_bytes())?;
            if enter {
                // Apart from the text: a TUI (Claude Code) takes an Enter in
                // the same burst as part of a paste, not as sending it.
                std::thread::sleep(std::time::Duration::from_millis(100));
                input(b"\r".to_vec())?;
            }
            Ok(())
        }
        Some("close") => {
            let term = id(args.get(1))?;
            smol::block_on(connect()?.request(Request::TermKill { term }))?;
            Ok(())
        }
        Some(_) => command(&[&["term".to_string()], args].concat()),
        None => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// `den agents`: the agent's own list, so it needs neither the app nor one of
/// den's terminals (a service on the machine reads and types in them by id).
pub fn agents(args: &[String]) -> Result<()> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => bail!("usage: den agents [--json]"),
    };
    let response = smol::block_on(connect()?.request(Request::AgentList))?;
    let Response::Agents(agents) = response else {
        bail!("unexpected response from the agent: {response:?}");
    };
    if json {
        let list: Vec<serde_json::Value> = agents
            .iter()
            .map(|agent| {
                serde_json::json!({
                    "term": agent.term,
                    "state": agent_state(agent),
                    "agent": agent.name,
                    "workspace": agent.group,
                    "title": agent.title,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(list));
        return Ok(());
    }
    for agent in &agents {
        let title = agent.title.as_deref().unwrap_or("");
        println!("{}\t{}\t{}\t{}\t{title}", agent.term, agent_state(agent), agent.name, agent.group);
    }
    Ok(())
}

fn agent_state(agent: &proto::AgentInfo) -> &'static str {
    if agent.blocked {
        "waiting"
    } else if agent.working {
        "working"
    } else {
        "idle"
    }
}

fn print_text(text: &str) {
    if text.is_empty() {
        return;
    }
    if text.ends_with('\n') {
        print!("{text}");
    } else {
        println!("{text}");
    }
}

/// `den edit`: see `USAGE`, and the app's `workspace/edits.rs`.
pub fn edit(args: &[String]) -> Result<()> {
    use std::io::{BufRead as _, Read as _, Write as _};

    let (idle, title) = match args {
        [flag, seconds, title @ ..] if flag == "--idle" => (seconds.clone(), title.join(" ")),
        title => (String::new(), title.join(" ")),
    };
    let title = if title.is_empty() { "Untitled".to_string() } else { title };
    let opened = std::sync::Arc::new(std::sync::OnceLock::new());
    close_edit_on_signal(opened.clone());
    let stdin = std::io::stdin();
    if std::io::IsTerminal::is_terminal(&stdin) {
        bail!("pipe the text into it: echo hello | den edit");
    }
    let mut input = stdin.lock();
    let mut text = Vec::new();
    let answers = input.read_until(0, &mut text)? > 0 && text.last() == Some(&0);
    if answers {
        text.pop();
    } else {
        input.read_to_end(&mut text)?;
    }
    let text = String::from_utf8(text).context("the text isn't UTF-8")?;

    let ask = |args: Vec<String>| -> Result<String> {
        let response = smol::block_on(connect()?.request(Request::Command {
            args,
            cwd: std::env::current_dir()?,
            term: own_term(),
        }))?;
        match response {
            Response::Text(text) => Ok(text),
            other => bail!("unexpected response from the agent: {other:?}"),
        }
    };
    let id = ask(vec!["edit".into(), title, idle, text])?;
    opened.set(id.clone()).ok();

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "opened")?;
    stdout.flush()?;
    loop {
        let event = ask(vec!["edit-next".into(), id.clone()])?;
        let Some(saved) = event.strip_prefix("saved\n") else {
            if event == "idle" {
                writeln!(stdout, "idle")?;
            }
            return Ok(());
        };
        writeln!(stdout, "saved {}", saved.len())?;
        stdout.write_all(saved.as_bytes())?;
        stdout.flush()?;
        let mut error = String::new();
        if answers {
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                ask(vec!["edit-close".into(), id])?;
                return Ok(());
            }
            let line = line.trim_end();
            if line != "ok" {
                error = line.to_string();
            }
        }
        ask(vec!["edit-saved".into(), id.clone(), error])?;
    }
}

/// Interrupted, the tab (`opened`, once it is) closes: its saves would
/// have nowhere to go. Called before any other thread starts.
#[cfg(unix)]
fn close_edit_on_signal(opened: std::sync::Arc<std::sync::OnceLock<String>>) {
    let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    // SAFETY: a signal set built on the stack and masked for this thread,
    // before any other starts, so they all inherit it and only `sigwait`
    // below takes these signals.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: `set` is a valid signal set, blocked in every thread.
        unsafe { libc::sigwait(&set, &mut signal) };
        if let Some(id) = opened.get()
            && let Ok(client) = connect()
            && let Ok(cwd) = std::env::current_dir()
        {
            let args = vec!["edit-close".into(), id.clone()];
            smol::block_on(client.request(Request::Command { args, cwd, term: own_term() })).ok();
        }
        std::process::exit(128 + signal);
    });
}

#[cfg(not(unix))]
fn close_edit_on_signal(_: std::sync::Arc<std::sync::OnceLock<String>>) {}
