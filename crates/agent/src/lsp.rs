//! Minimal language server (LSP) client, for F12, Shift-F12 and completions.
//!
//! There's one server per project and language, started the first time it's
//! asked and stopped with its task or after an hour unused. Only `initialize`,
//! `didOpen`, `didChange`, `didClose`, `didChangeWatchedFiles`, `definition`,
//! `references`, `completion`, `documentSymbol`, `formatting` and `rename` are used. For the file we send the editor's
//! text (saved or not) and close it when asking about another one, so the
//! server reads everything else from disk; changes on disk (from Claude, for
//! example) reach it through the same watcher the tree uses.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use proto::{LspCompletion, LspLocation, LspOp, LspSignature, LspSymbol, Response};

use crate::format::Indent;
use serde_json::{Value, json};

/// How long a server may take to start (rust-analyzer on a large repo).
const INIT_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// After a server fails to start, how long before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// A server not asked anything for this long is stopped: it may hold
/// gigabytes (rust-analyzer), and is started again when next needed.
const IDLE_STOP: Duration = Duration::from_secs(60 * 60);
/// Messages beyond this size are taken as garbage.
const MAX_MESSAGE: usize = 64 << 20;
/// LSP "content modified" error: retried.
const CONTENT_MODIFIED: i64 = -32801;
/// Beyond this many, a completion list counts as incomplete.
const MAX_COMPLETIONS: usize = 2000;
/// Beyond this many, the symbols of a task are left out: typing more finds them.
const MAX_SYMBOLS: usize = 500;
/// Names each completion list, for `resolve`.
static NEXT_LIST: AtomicU64 = AtomicU64::new(1);

/// A language: its server and how to find its project root.
struct Language {
    /// Server name (the key, together with the root).
    name: &'static str,
    /// Candidate commands, in order of preference.
    commands: &'static [&'static [&'static str]],
    /// Files that mark a project root.
    markers: &'static [&'static str],
    /// Root: the topmost folder with a marker (a Cargo workspace) or the one
    /// closest to the file (a Go module).
    topmost: bool,
}

const RUST: Language = Language {
    name: "rust-analyzer",
    commands: &[&["rust-analyzer"]],
    markers: &["Cargo.toml"],
    topmost: true,
};
/// Its command is picked by `typescript_command`, depending on the TypeScript available.
const TYPESCRIPT: Language = Language {
    name: "typescript",
    commands: &[],
    markers: &["tsconfig.json", "jsconfig.json", "package.json"],
    topmost: true,
};
const GO: Language = Language {
    name: "gopls",
    commands: &[&["gopls"]],
    markers: &["go.work", "go.mod"],
    topmost: false,
};
const PYTHON: Language = Language {
    name: "python",
    commands: &[&["pyright-langserver", "--stdio"], &["basedpyright-langserver", "--stdio"], &["pylsp"]],
    markers: &["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt"],
    topmost: true,
};
const C: Language = Language {
    name: "clangd",
    commands: &[&["clangd"]],
    markers: &["compile_commands.json", ".clangd", "CMakeLists.txt", "Makefile"],
    topmost: true,
};

/// sourcekit-lsp comes with Xcode and its Command Line Tools. A package
/// is the nearest `Package.swift`; an Xcode project needs a
/// `buildServer.json` (xcode-build-server) to be understood.
const SWIFT: Language = Language {
    name: "sourcekit-lsp",
    commands: &[&["sourcekit-lsp"], &["xcrun", "sourcekit-lsp"]],
    markers: &["Package.swift", "buildServer.json"],
    topmost: false,
};

/// A file's language and its LSP `languageId`.
fn language(path: &Path) -> Option<(&'static Language, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => (&RUST, "rust"),
        "ts" | "mts" | "cts" => (&TYPESCRIPT, "typescript"),
        "tsx" => (&TYPESCRIPT, "typescriptreact"),
        "js" | "mjs" | "cjs" => (&TYPESCRIPT, "javascript"),
        "jsx" => (&TYPESCRIPT, "javascriptreact"),
        "go" => (&GO, "go"),
        "py" | "pyi" => (&PYTHON, "python"),
        "c" | "h" => (&C, "c"),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => (&C, "cpp"),
        "swift" => (&SWIFT, "swift"),
        _ => return None,
    })
}

/// Project root of the file, within the task (`task`).
fn project_root(language: &Language, task: &Path, file: &Path) -> PathBuf {
    let mut found = None;
    let mut dir = file.parent();
    while let Some(d) = dir {
        if !d.starts_with(task) {
            break;
        }
        if language.markers.iter().any(|marker| d.join(marker).exists()) {
            found = Some(d.to_path_buf());
            if !language.topmost {
                break;
            }
        }
        dir = d.parent();
    }
    found.unwrap_or_else(|| task.to_path_buf())
}

/// The requests waiting for their reply, by id.
type Pending = Arc<Mutex<HashMap<i64, mpsc::Sender<Result<Value, String>>>>>;

/// Each project and language's server.
type Servers = HashMap<(PathBuf, &'static str), Arc<Mutex<Slot>>>;

static SERVERS: LazyLock<Mutex<Servers>> = LazyLock::new(Default::default);

/// A project and language's server. Locked on its own while the server
/// starts, so other servers aren't kept waiting.
#[derive(Default)]
struct Slot {
    server: Option<Arc<Server>>,
    /// When and why it last failed to start.
    failed: Option<(Instant, String)>,
    /// When it was last asked for.
    used: Option<Instant>,
}
/// Binaries already looked up (including missing ones).
static BINARIES: LazyLock<Mutex<HashMap<String, Option<PathBuf>>>> = LazyLock::new(Default::default);

pub fn request(task: &Path, path: &Path, text: &str, line: u32, column: u32, op: LspOp) -> Result<Response> {
    let none = || match op {
        LspOp::Completion => Response::Completions { server: None, list: 0, items: Vec::new(), incomplete: false },
        LspOp::SignatureHelp => Response::Signature(None),
        LspOp::Symbols => Response::Symbols { server: None, symbols: Vec::new() },
        LspOp::Warm => Response::Ok,
        LspOp::Hover => Response::Hover(None),
        _ => Response::Lsp { server: None, locations: Vec::new() },
    };
    let Some((language, language_id)) = language(path) else {
        return Ok(none());
    };
    let root = project_root(language, task, path);
    let Some(server) = server(language, &root)? else {
        return Ok(none());
    };
    if op == LspOp::Warm {
        let opened = {
            let mut open = server.open.lock().unwrap();
            if open.as_ref().is_none_or(|(open_path, ..)| open_path != path) {
                server.sync(&mut open, path, text, language_id)?;
                true
            } else {
                false
            }
        };
        if opened {
            // Ask for document symbols once so lazy servers (notably tsserver)
            // parse and load the project before the first completion.
            let params = json!({ "textDocument": { "uri": uri(path) } });
            let _ = server.request("textDocument/documentSymbol", params, REQUEST_TIMEOUT);
        }
        return Ok(Response::Ok);
    }
    let line_text = text.lines().nth(line as usize).unwrap_or("");
    let mut params = json!({
        "textDocument": { "uri": uri(path) },
        "position": { "line": line, "character": server.encode_column(line_text, column) },
    });
    let method = match op {
        LspOp::Definition => "textDocument/definition",
        LspOp::References => {
            params["context"] = json!({ "includeDeclaration": true });
            "textDocument/references"
        }
        LspOp::Completion => {
            params["context"] = json!({ "triggerKind": 1 });
            "textDocument/completion"
        }
        LspOp::SignatureHelp => "textDocument/signatureHelp",
        LspOp::Symbols => {
            params = json!({ "textDocument": { "uri": uri(path) } });
            "textDocument/documentSymbol"
        }
        LspOp::Hover => "textDocument/hover",
        LspOp::Warm => unreachable!(),
    };
    let result = ask(&server, language, path, text, language_id, method, params)?;
    if op == LspOp::SignatureHelp {
        return Ok(Response::Signature(server.signature(&result)));
    }
    if op == LspOp::Hover {
        return Ok(Response::Hover(hover_contents(&result)));
    }
    if op == LspOp::Symbols {
        return Ok(Response::Symbols { server: Some(language.name.to_string()), symbols: server.symbols(&result, path, text) });
    }
    if op == LspOp::Completion {
        let (items, raw, incomplete) = server.completions(&result, line, line_text, column);
        let list = NEXT_LIST.fetch_add(1, Ordering::Relaxed);
        *server.last_completions.lock().unwrap() = (list, raw);
        return Ok(Response::Completions { server: Some(language.name.to_string()), list, items, incomplete });
    }
    let mut locations = server.locations(&result, path, text);
    locations.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
    locations.dedup();
    Ok(Response::Lsp { server: Some(language.name.to_string()), locations })
}

/// Sends `method` about `path` (its text, `text`) and waits for the answer.
/// While the project loads, the server may answer "content modified": it
/// keeps retrying for a while.
fn ask(server: &Server, language: &Language, path: &Path, text: &str, language_id: &str, method: &str, params: Value) -> Result<Value> {
    let mut tries = 0;
    loop {
        let sent = server.sync_and_send(path, text, language_id, method, params.clone())?;
        match server.wait(sent, REQUEST_TIMEOUT) {
            Err(err) if err.to_string().contains(&format!("({CONTENT_MODIFIED})")) && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(err) if err.to_string().contains(&format!("({CONTENT_MODIFIED})")) => {
                bail!("{}: still loading the project, try again in a moment", language.name)
            }
            result => return result,
        }
    }
}

/// Renames what's at `line`, `column` of `path` (its editor's text, `text`)
/// to `name`: the file's new text is answered, for its editor, and the other
/// files that change are written, all or none: none if one of them is in
/// `unsaved`, or a file would be created, renamed or deleted.
pub fn rename(task: &Path, path: &Path, text: &str, line: u32, column: u32, name: &str, unsaved: &[PathBuf]) -> Result<Response> {
    let none = Response::Renamed { server: None, text: None, files: 0, changes: 0 };
    let Some((language, language_id)) = language(path) else {
        return Ok(none);
    };
    let Some(server) = server(language, &project_root(language, task, path))? else {
        return Ok(none);
    };
    let line_text = text.lines().nth(line as usize).unwrap_or("");
    let params = json!({
        "textDocument": { "uri": uri(path) },
        "position": { "line": line, "character": server.encode_column(line_text, column) },
        "newName": name,
    });
    let result = ask(&server, language, path, text, language_id, "textDocument/rename", params)?;
    if result.is_null() {
        bail!("{}: there's nothing to rename here", language.name);
    }
    // `documentChanges` takes precedence over `changes` per the LSP spec.
    let mut edits: Vec<(PathBuf, &Value)> = Vec::new();
    if let Some(doc_changes) = result["documentChanges"].as_array() {
        for change in doc_changes {
            if change.get("kind").is_some() {
                bail!("Not renamed: it would create, rename or delete files too, which den doesn't do");
            }
            let file = change["textDocument"]["uri"].as_str().unwrap_or_default();
            edits.push((path_from_uri(file).with_context(|| format!("bad URI {file}"))?, &change["edits"]));
        }
    } else if let Some(changes) = result["changes"].as_object() {
        for (file, file_edits) in changes {
            edits.push((path_from_uri(file).with_context(|| format!("bad URI {file}"))?, file_edits));
        }
    }
    let changes = edits.iter().map(|(_, edits)| edits.as_array().map_or(0, Vec::len)).sum();
    let mut current = None;
    let mut others: std::collections::BTreeMap<PathBuf, String> = std::collections::BTreeMap::new();
    for (file, file_edits) in edits {
        if file == path {
            current = Some(server.apply(current.as_deref().unwrap_or(text), file_edits));
            continue;
        }
        if unsaved.contains(&file) {
            bail!("Not renamed: {} has unsaved changes; save it first", file.display());
        }
        let old = match others.remove(&file) {
            Some(old) => old,
            None => {
                let bytes = std::fs::read(&file).with_context(|| format!("could not read {}", file.display()))?;
                String::from_utf8(bytes).map_err(|_| anyhow!("{} is not UTF-8 text", file.display()))?
            }
        };
        others.insert(file, server.apply(&old, file_edits));
    }
    for (file, new) in &others {
        crate::fs::write(file, new.as_bytes())?;
    }
    Ok(Response::Renamed {
        server: Some(language.name.to_string()),
        text: current.filter(|new| new != text),
        files: others.len(),
        changes,
    })
}

/// The symbols of the task at `task` that match `query`, from every language
/// server running for it and that of `path` (the file in front, as `text`),
/// which is started if it isn't. A server that fails is left out, unless all do.
pub fn workspace_symbols(task: &Path, path: Option<&Path>, text: &str, query: &str) -> Result<Response> {
    let mut servers: Vec<(&'static str, Arc<Server>)> = SERVERS
        .lock()
        .unwrap()
        .iter()
        .filter(|((root, _), _)| root.starts_with(task))
        // One that's starting isn't waited for.
        .filter_map(|((_, name), slot)| Some((*name, slot.try_lock().ok()?.server.clone()?)))
        .filter(|(_, server)| server.alive.load(Ordering::Relaxed))
        .collect();
    let file = path.and_then(|path| Some((path, language(path)?)));
    // If it can't start, the others still answer.
    let mut failed = None;
    let front = match file {
        Some((path, (language, _))) => server(language, &project_root(language, task, path)).unwrap_or_else(|err| {
            failed = Some(err);
            None
        }),
        None => None,
    };
    servers.retain(|(_, server)| !front.as_ref().is_some_and(|front| Arc::ptr_eq(front, server)));
    if servers.is_empty() && front.is_none() {
        return match failed {
            Some(err) => Err(err),
            None => Ok(Response::Symbols { server: None, symbols: Vec::new() }),
        };
    }
    let params = json!({ "query": query });
    let mut sent = Vec::new();
    // The file in front is opened on its server: TypeScript only searches
    // the projects of the files it has open.
    if let (Some((path, (language, language_id))), Some(front)) = (file, front) {
        let request = front.sync_and_send(path, text, language_id, "workspace/symbol", params.clone());
        sent.push((language.name, front, request));
    }
    for (name, server) in servers {
        let request = server.send_request("workspace/symbol", params.clone());
        sent.push((name, server, request));
    }
    let mut names = Vec::new();
    let mut symbols = Vec::new();
    // The file in front as the editor has it; the rest, from disk.
    let mut files: HashMap<PathBuf, Option<String>> =
        path.map(|path| (path.to_path_buf(), Some(text.to_string()))).into_iter().collect();
    for (name, server, request) in sent {
        match request.and_then(|request| server.wait(request, REQUEST_TIMEOUT)) {
            Ok(result) => {
                names.push(name);
                symbols.extend(server.workspace_symbols(&result, &mut files));
            }
            Err(err) => failed = failed.or(Some(err.context(name))),
        }
    }
    if let (true, Some(err)) = (names.is_empty(), failed) {
        return Err(err);
    }
    // Not the language's own declarations (TypeScript's `lib.d.ts`). The
    // server may give the real path of a task reached through a link.
    let real = task.canonicalize().unwrap_or_else(|_| task.to_path_buf());
    symbols.retain(|symbol| symbol.path.starts_with(task) || symbol.path.starts_with(&real));
    symbols.truncate(MAX_SYMBOLS);
    Ok(Response::Symbols { server: Some(names.join(", ")), symbols })
}

/// Asks the server that gave completion list `list` for the rest of its
/// `item`; nothing if it has already given another list or doesn't resolve.
pub fn resolve(task: &Path, path: &Path, list: u64, item: u32) -> Result<Response> {
    let nothing = Response::Resolved { detail: None, documentation: None };
    let Some((language, _)) = language(path) else {
        return Ok(nothing);
    };
    let key = (project_root(language, task, path), language.name);
    let Some(slot) = SERVERS.lock().unwrap().get(&key).cloned() else {
        return Ok(nothing);
    };
    // If it's starting there's no list to resolve yet.
    let Some(server) = slot.try_lock().ok().and_then(|slot| slot.server.clone()) else {
        return Ok(nothing);
    };
    let raw = {
        let last = server.last_completions.lock().unwrap();
        match last.1.get(item as usize) {
            Some(raw) if last.0 == list && server.resolves => raw.clone(),
            _ => return Ok(nothing),
        }
    };
    let resolved = server.request("completionItem/resolve", raw, REQUEST_TIMEOUT)?;
    Ok(Response::Resolved { detail: detail(&resolved), documentation: documentation(&resolved) })
}

/// `text` formatted by its language server, and the server's name; `None`
/// if there's no server or it doesn't format. Without `indent` (nothing is
/// indented yet), tabs.
pub fn format(task: &Path, path: &Path, text: &str, indent: Option<Indent>) -> Result<Option<(String, String)>> {
    let Some((language, language_id)) = language(path) else {
        return Ok(None);
    };
    let Some(server) = server(language, &project_root(language, task, path))? else {
        return Ok(None);
    };
    if !server.formats {
        return Ok(None);
    }
    let (tab_size, spaces) = match indent {
        Some(Indent::Spaces(n)) => (n, true),
        _ => (4, false),
    };
    let params = json!({
        "textDocument": { "uri": uri(path) },
        "options": { "tabSize": tab_size, "insertSpaces": spaces, "trimTrailingWhitespace": true, "insertFinalNewline": true },
    });
    let sent = server.sync_and_send(path, text, language_id, "textDocument/formatting", params)?;
    let edits = server.wait(sent, REQUEST_TIMEOUT)?;
    Ok(Some((server.apply(text, &edits), language.name.to_string())))
}

/// The `language` server for `root`, starting it if needed.
/// `None` if it isn't installed.
fn server(language: &'static Language, root: &Path) -> Result<Option<Arc<Server>>> {
    let key = (root.to_path_buf(), language.name);
    let slot = SERVERS.lock().unwrap().entry(key).or_default().clone();
    let mut slot = slot.lock().unwrap();
    slot.used = Some(Instant::now());
    if let Some(server) = &slot.server {
        if server.alive.load(Ordering::Relaxed) {
            return Ok(Some(server.clone()));
        }
        slot.server = None;
    }
    if let Some((when, why)) = &slot.failed
        && when.elapsed() < RETRY_AFTER
    {
        bail!("{why}");
    }
    let command = if language.name == TYPESCRIPT.name {
        typescript_command(root)
    } else {
        language.commands.iter().find_map(|command| {
            let args = command[1..].iter().map(|arg| arg.to_string()).collect();
            binary(command[0]).map(|binary| (binary, args, Value::Null))
        })
    };
    let Some((program, args, options)) = command else {
        return Ok(None);
    };
    // GUI apps and SSH sessions may have a minimal PATH. Finding the server
    // by absolute path isn't enough: npm scripts use `/usr/bin/env node`,
    // and servers may spawn other tools from their installation directory.
    let mut path = binary_dirs();
    if let Some(dir) = program.parent() {
        path.push(dir.to_path_buf());
    }
    if language.name == TYPESCRIPT.name
        && let Some(node) = binary("node")
        && let Some(dir) = node.parent()
    {
        path.push(dir.to_path_buf());
    }
    let mut command = crate::platform::script_command(&program);
    command.args(args).env("PATH", std::env::join_paths(path)?);
    // Starting may take a while; meanwhile, requests for this server wait.
    match Server::start(command, root, options) {
        Ok(server) => {
            slot.server = Some(server.clone());
            slot.failed = None;
            Ok(Some(server))
        }
        Err(err) => {
            let why = format!("{} did not start: {err:#}", language.name);
            slot.failed = Some((Instant::now(), why.clone()));
            bail!("{why}")
        }
    }
}

/// Stops the servers of the task at `task`, which is gone. Each process
/// goes as soon as no request is waiting for it.
pub fn stop(task: &Path) {
    SERVERS.lock().unwrap().retain(|(root, _), _| !root.starts_with(task));
}

/// Stops the servers not asked anything for `IDLE_STOP`. One that's busy
/// starting or answering isn't idle.
pub fn stop_idle() {
    SERVERS.lock().unwrap().retain(|_, slot| {
        let Ok(slot) = slot.try_lock() else {
            return true;
        };
        slot.server.is_none() || slot.used.is_none_or(|used| used.elapsed() < IDLE_STOP)
    });
}

/// TypeScript server, as in VS Code: the project's `typescript` or, if it has
/// none, the global one (`tsc`'s). TypeScript 7 ships its own server
/// (`tsc --lsp --stdio`); up to 6, `typescript-language-server` on top of its
/// `tsserver.js`.
fn typescript_command(root: &Path) -> Option<(PathBuf, Vec<String>, Value)> {
    let native = |tsc: PathBuf| Some((tsc, vec!["--lsp".to_string(), "--stdio".to_string()], Value::Null));
    let classic = |options: Value| binary("typescript-language-server").map(|server| (server, vec!["--stdio".to_string()], options));
    if let Some(modules) = root.ancestors().map(|dir| dir.join("node_modules")).find(|dir| dir.join("typescript").is_dir()) {
        if modules.join("typescript/lib/tsserver.js").is_file() {
            return classic(Value::Null);
        }
        if modules.join(".bin/tsc").is_file() {
            return native(modules.join(".bin/tsc"));
        }
    }
    let tsc = binary("tsc")?;
    // `…/typescript/bin/tsc` → `…/typescript`.
    let package = tsc.canonicalize().ok()?.parent()?.parent()?.to_path_buf();
    let tsserver = package.join("lib/tsserver.js");
    if tsserver.is_file() {
        classic(json!({ "tsserver": { "path": tsserver } }))
    } else {
        native(tsc)
    }
}

/// Path of an executable: in the agent's PATH, in the usual install folders
/// or, failing that, in the user's shell PATH (the agent may have started
/// over SSH, without the interactive shell's PATH).
fn binary(name: &str) -> Option<PathBuf> {
    if let Some(found) = BINARIES.lock().unwrap().get(name) {
        return found.clone();
    }
    let found = binary_dirs()
        .iter()
        .find_map(|dir| crate::platform::executable(dir, name))
        .or_else(|| from_shell(name));
    BINARIES.lock().unwrap().insert(name.to_string(), found.clone());
    found
}

/// PATH as the user's shell sets it, asked once: an app opened from the
/// Finder has a minimal one, and servers need what the terminal finds
/// (gopls runs `go`, which is often only in the rc file's PATH).
static SHELL_PATH: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
    #[cfg(unix)]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        crate::platform::shell_path(&shell).map(|path| std::env::split_paths(&path).collect()).unwrap_or_default()
    }
    #[cfg(windows)]
    Vec::new()
});

/// Share lookup directories with the environment inherited by servers:
/// the user's shell's first, then the agent's own and the usual ones.
fn binary_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut dirs: Vec<PathBuf> = SHELL_PATH.clone();
    dirs.extend(std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default());
    dirs.extend(
        [".cargo/bin", "go/bin", ".local/bin", ".bun/bin", ".npm-global/bin"]
            .into_iter()
            .map(|dir| home.join(dir)),
    );
    #[cfg(unix)]
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].into_iter().map(PathBuf::from));
    dirs
}

/// `command -v` in an interactive user shell (nvm, pyenv… are configured
/// there), with a timeout in case the shell hangs.
#[cfg(unix)]
fn from_shell(name: &str) -> Option<PathBuf> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut command = std::process::Command::new(shell);
    command.args(["-ilc", &format!("command -v {name}")]);
    let out = crate::platform::output_within(command, Duration::from_secs(5));
    out?.lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with('/'))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

#[cfg(windows)]
fn from_shell(_name: &str) -> Option<PathBuf> { None }

struct Server {
    stdin: Arc<Mutex<ChildStdin>>,
    next_id: AtomicI64,
    pending: Pending,
    /// The currently open document and its version (only one: the rest come from disk).
    open: Mutex<Option<(PathBuf, i64, String)>>,
    /// Positions in UTF-8 bytes instead of UTF-16.
    utf8: bool,
    /// It answers `completionItem/resolve`.
    resolves: bool,
    /// It answers `textDocument/formatting`.
    formats: bool,
    /// The last completion list and its items, for `resolve`.
    last_completions: Mutex<(u64, Vec<Value>)>,
    alive: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
    /// Tells the server what changes on disk while it lives.
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
}

/// A server that failed to start or was replaced: its process goes too,
/// even if it hung.
impl Drop for Server {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(mut child) = child {
            std::thread::spawn(move || {
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

impl Server {
    fn start(mut command: std::process::Command, root: &Path, options: Value) -> Result<Arc<Server>> {
        let mut child = command
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().context("no stdin")?;
        // The last thing it says on stderr, to explain why it didn't start.
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let mut tail = tail.lock().unwrap();
                    if tail.len() > 2000 {
                        tail.clear();
                    }
                    tail.push_str(&line);
                    tail.push('\n');
                }
            });
        }
        let stdout = child.stdout.take().context("no stdout")?;
        let pending: Pending = Default::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (replies_tx, replies_rx) = mpsc::channel::<Value>();
        {
            let (pending, alive) = (pending.clone(), alive.clone());
            std::thread::spawn(move || read_loop(stdout, pending, alive, replies_tx));
        }
        let stdin = Arc::new(Mutex::new(stdin));
        // Requests from the server (configuration, capability registration,
        // progress) are answered on their own thread, from the start: some
        // servers ask before answering `initialize`.
        {
            let stdin = stdin.clone();
            std::thread::spawn(move || {
                while let Ok(request) = replies_rx.recv() {
                    let result = match request["method"].as_str() {
                        Some("workspace/configuration") => {
                            let items = request["params"]["items"].as_array().map_or(0, Vec::len);
                            Value::Array(vec![Value::Null; items])
                        }
                        _ => Value::Null,
                    };
                    if send(&stdin, &json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })).is_err() {
                        break;
                    }
                }
            });
        }
        let mut server = Server {
            stdin,
            next_id: AtomicI64::new(1),
            pending,
            open: Mutex::new(None),
            utf8: false,
            resolves: false,
            formats: false,
            last_completions: Default::default(),
            alive,
            child: Mutex::new(Some(child)),
            watcher: Mutex::new(None),
        };
        let init = server.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": uri(root),
                "rootPath": root,
                "workspaceFolders": [{
                    "uri": uri(root),
                    "name": root.file_name().map(|name| name.to_string_lossy()).unwrap_or_default(),
                }],
                "clientInfo": { "name": "den" },
                "initializationOptions": options,
                "capabilities": {
                    "general": { "positionEncodings": ["utf-8", "utf-16"] },
                    "textDocument": {
                        "synchronization": { "dynamicRegistration": false },
                        "definition": { "linkSupport": true },
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "references": {},
                        "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                        "formatting": {},
                        "rename": {},
                        "signatureHelp": {
                            "signatureInformation": {
                                "documentationFormat": ["plaintext", "markdown"],
                                "parameterInformation": { "labelOffsetSupport": true },
                                "activeParameterSupport": true,
                            },
                        },
                        "completion": {
                            "completionItem": {
                                "snippetSupport": false,
                                "labelDetailsSupport": true,
                                "documentationFormat": ["markdown", "plaintext"],
                                "resolveSupport": { "properties": ["detail", "documentation"] },
                            },
                            "contextSupport": true,
                        },
                    },
                    "workspace": {
                        "workspaceFolders": true,
                        "configuration": true,
                        "symbol": {},
                        "didChangeWatchedFiles": { "dynamicRegistration": false },
                    },
                },
            }),
            INIT_TIMEOUT,
        )
        .map_err(|err| {
            // Give time for whatever it wrote while dying to arrive.
            std::thread::sleep(Duration::from_millis(200));
            match stderr_tail.lock().unwrap().trim() {
                "" => err,
                tail => anyhow!("{err}: {}", tail.lines().last().unwrap_or(tail)),
            }
        })?;
        server.utf8 = init["capabilities"]["positionEncoding"] == "utf-8";
        server.resolves = init["capabilities"]["completionProvider"]["resolveProvider"] == true;
        let formatting = &init["capabilities"]["documentFormattingProvider"];
        server.formats = formatting == true || formatting.is_object();
        server.notify("initialized", json!({}))?;
        let server = Arc::new(server);
        // Whatever changes on disk (minus ignored files) goes to the server.
        *server.watcher.lock().unwrap() = {
            let weak = Arc::downgrade(&server);
            crate::fs::watch(root, false, move |paths| {
                let Some(server) = weak.upgrade() else { return };
                let changes: Vec<Value> = paths
                    .iter()
                    .map(|path| json!({ "uri": uri(path), "type": if path.exists() { 2 } else { 3 } }))
                    .collect();
                let _ = server.notify("workspace/didChangeWatchedFiles", json!({ "changes": changes }));
            })
            .ok()
        };
        Ok(server)
    }

    fn send(&self, message: &Value) -> Result<()> {
        send(&self.stdin, message)
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let sent = self.send_request(method, params)?;
        self.wait(sent, timeout)
    }

    /// Sends a request; its answer comes with `wait`.
    fn send_request(&self, method: &str, params: Value) -> Result<Sent> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        // Once the reader has stopped nobody would answer.
        if !self.alive.load(Ordering::Relaxed) {
            self.pending.lock().unwrap().remove(&id);
            bail!("{method}: the server exited");
        }
        if let Err(err) = self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })) {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        Ok(Sent { id, method: method.to_string(), rx })
    }

    fn wait(&self, sent: Sent, timeout: Duration) -> Result<Value> {
        let Sent { id, method, rx } = sent;
        let result = rx.recv_timeout(timeout);
        self.pending.lock().unwrap().remove(&id);
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => bail!("{method}: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // So it doesn't keep working on it.
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                bail!("{method}: the server did not respond (still indexing?)")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("{method}: the server exited"),
        }
    }

    /// Sends a request about `path` as it is in `text`. Both go out together:
    /// a request sent after another thread synced other text would ask
    /// about positions in a document they don't belong to.
    fn sync_and_send(&self, path: &Path, text: &str, language_id: &str, method: &str, params: Value) -> Result<Sent> {
        let mut open = self.open.lock().unwrap();
        self.sync(&mut open, path, text, language_id)?;
        self.send_request(method, params)
    }

    /// Leaves `path` open on the server with `text`; closes the previous one.
    fn sync(&self, open: &mut Option<(PathBuf, i64, String)>, path: &Path, text: &str, language_id: &str) -> Result<()> {
        match open.as_mut() {
            Some((open_path, _, open_text)) if open_path == path && open_text == text => return Ok(()),
            Some((open_path, version, open_text)) if open_path == path => {
                *version += 1;
                *open_text = text.to_string();
                return self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": { "uri": uri(path), "version": version },
                        "contentChanges": [{ "text": text }],
                    }),
                );
            }
            Some((open_path, _, _)) => {
                self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri(open_path) } }))?;
            }
            None => {}
        }
        *open = Some((path.to_path_buf(), 1, text.to_string()));
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri(path), "languageId": language_id, "version": 1, "text": text },
            }),
        )
    }

    /// Column in characters → the server's unit.
    fn encode_column(&self, line: &str, column: u32) -> u32 {
        let prefix = line.chars().take(column as usize);
        if self.utf8 {
            prefix.map(char::len_utf8).sum::<usize>() as u32
        } else {
            prefix.map(char::len_utf16).sum::<usize>() as u32
        }
    }

    /// Server's unit → characters.
    fn decode_column(&self, line: &str, units: u32) -> u32 {
        let mut count = 0u32;
        let mut chars = 0u32;
        for ch in line.chars() {
            if count >= units {
                break;
            }
            count += if self.utf8 { ch.len_utf8() } else { ch.len_utf16() } as u32;
            chars += 1;
        }
        chars
    }

    /// The items of a `completion` response (a list or `CompletionList`),
    /// with what each one writes from where on the cursor's line.
    /// Also the items themselves, one per completion, for `resolve`.
    fn completions(&self, result: &Value, line: u32, line_text: &str, column: u32) -> (Vec<LspCompletion>, Vec<Value>, bool) {
        let (items, incomplete) = match result {
            Value::Array(items) => (items.as_slice(), false),
            Value::Object(list) => (
                list.get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice),
                list.get("isIncomplete").and_then(Value::as_bool).unwrap_or(false),
            ),
            _ => (&[][..], false),
        };
        let truncated = items.len() > MAX_COMPLETIONS;
        let word_start = word_start(line_text, column);
        let (items, raw): (Vec<LspCompletion>, Vec<Value>) = items
            .iter()
            .take(MAX_COMPLETIONS)
            .filter_map(|item| {
                let label = item["label"].as_str()?.to_string();
                let edit = &item["textEdit"];
                let range = edit.get("insert").or_else(|| edit.get("range"));
                let (mut text, start) = match (edit["newText"].as_str(), range) {
                    (Some(text), Some(range)) if range["start"]["line"] == line => {
                        let start = self.decode_column(line_text, range["start"]["character"].as_u64()? as u32);
                        (text.to_string(), start.min(column))
                    }
                    _ => (item["insertText"].as_str().unwrap_or(&label).to_string(), word_start),
                };
                if item["insertTextFormat"] == 2 {
                    text = strip_snippet(&text);
                }
                let completion = LspCompletion {
                    filter: item["filterText"].as_str().unwrap_or(&label).to_string(),
                    sort: item["sortText"].as_str().unwrap_or(&label).to_string(),
                    kind: item["kind"].as_u64().map(|kind| kind as u32),
                    detail: detail(item),
                    documentation: documentation(item),
                    label,
                    text,
                    start,
                };
                Some((completion, item.clone()))
            })
            .unzip();
        let incomplete = incomplete || truncated;
        (items, raw, incomplete)
    }

    /// `text` with a list of `TextEdit`s applied.
    fn apply(&self, text: &str, edits: &Value) -> String {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(ix, _)| ix + 1));
        let offset = |position: &Value| -> Option<usize> {
            let line = position["line"].as_u64()? as usize;
            let Some(&start) = starts.get(line) else {
                return Some(text.len());
            };
            let line_text = text[start..].split('\n').next().unwrap_or("");
            let chars = self.decode_column(line_text, position["character"].as_u64()? as u32) as usize;
            Some(start + line_text.char_indices().nth(chars).map_or(line_text.len(), |(ix, _)| ix))
        };
        let mut edits: Vec<(usize, usize, &str)> = edits
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|edit| Some((offset(&edit["range"]["start"])?, offset(&edit["range"]["end"])?, edit["newText"].as_str()?)))
            .collect();
        edits.sort_by_key(|(start, end, _)| (*start, *end));
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for (start, end, new) in edits {
            if start < at || end < start {
                continue;
            }
            out.push_str(&text[at..start]);
            out.push_str(new);
            at = end;
        }
        out.push_str(&text[at..]);
        out
    }

    /// The active signature of a `signatureHelp` response, with its active
    /// parameter.
    fn signature(&self, help: &Value) -> Option<LspSignature> {
        let signatures = help["signatures"].as_array()?;
        let signature = signatures.get(help["activeSignature"].as_u64().unwrap_or(0) as usize).or(signatures.first())?;
        let label = signature["label"].as_str()?.to_string();
        let active = signature["activeParameter"].as_u64().or_else(|| help["activeParameter"].as_u64());
        let parameter = active.and_then(|ix| signature["parameters"].get(ix as usize));
        let range = parameter.and_then(|parameter| match &parameter["label"] {
            Value::String(name) => {
                let start = label.find(name.as_str())?;
                let start = label[..start].chars().count() as u32;
                Some((start, start + name.chars().count() as u32))
            }
            Value::Array(offsets) => Some((
                self.decode_column(&label, offsets.first()?.as_u64()? as u32),
                self.decode_column(&label, offsets.get(1)?.as_u64()? as u32),
            )),
            _ => None,
        });
        let documentation = parameter
            .and_then(documentation)
            .or_else(|| documentation(signature))
            .map(|text| text.split("\n\n").next().unwrap_or(&text).trim().to_string());
        Some(LspSignature { label, active: range, documentation })
    }

    /// The symbols in a `documentSymbol` response for `path`, a tree of
    /// `DocumentSymbol` or a list of `SymbolInformation`, flattened in the
    /// order of the file.
    fn symbols(&self, result: &Value, path: &Path, text: &str) -> Vec<LspSymbol> {
        #[allow(clippy::too_many_arguments)]
        fn walk(server: &Server, items: &[Value], container: Option<&str>, depth: u32, local: bool, path: &Path, text: &str, out: &mut Vec<LspSymbol>) {
            for item in items {
                // `DocumentSymbol` has where the name is; `SymbolInformation`, the whole thing.
                let range = item.get("selectionRange").or_else(|| item.get("range")).unwrap_or(&item["location"]["range"]);
                out.extend(server.symbol(item, path, range, container, Some(text)).map(|symbol| LspSymbol { depth, local, ..symbol }));
                if let (Some(name), Some(children)) = (item["name"].as_str(), item["children"].as_array()) {
                    let local = local || !holds_members(item["kind"].as_u64().unwrap_or(0));
                    walk(server, children, Some(name), depth + 1, local, path, text, out);
                }
            }
        }
        let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
        let nested;
        let items = if items.iter().any(|item| item.get("location").is_some()) {
            nested = nest(items);
            &nested
        } else {
            items
        };
        let mut symbols = Vec::new();
        walk(self, items, None, 0, false, path, text, &mut symbols);
        // Stable: a parent stays before the children that start on its line.
        symbols.sort_by_key(|symbol| (symbol.line, symbol.column));
        symbols
    }

    /// The symbols in a `workspace/symbol` response, `SymbolInformation` or
    /// `WorkspaceSymbol` (which may come without a range: then, line 1).
    /// `files` keeps the files already read, to find the columns.
    fn workspace_symbols(&self, result: &Value, files: &mut HashMap<PathBuf, Option<String>>) -> Vec<LspSymbol> {
        let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
        items
            .iter()
            .filter_map(|item| {
                let path = path_from_uri(item["location"]["uri"].as_str()?)?;
                let text = files.entry(path.clone()).or_insert_with(|| std::fs::read_to_string(&path).ok());
                self.symbol(item, &path, &item["location"]["range"], None, text.as_deref())
            })
            .collect()
    }

    /// The symbol `item` of `path` (whose text is `text`) that starts at
    /// `range`: where its name is, if it's on that line (a whole declaration
    /// starts at `export`, `pub`…).
    fn symbol(&self, item: &Value, path: &Path, range: &Value, container: Option<&str>, text: Option<&str>) -> Option<LspSymbol> {
        let name = item["name"].as_str()?;
        let line = range["start"]["line"].as_u64().unwrap_or(0) as u32;
        let units = range["start"]["character"].as_u64().unwrap_or(0) as u32;
        let line_text = text.and_then(|text| text.lines().nth(line as usize)).unwrap_or("");
        let mut column = self.decode_column(line_text, units);
        let rest: String = line_text.chars().skip(column as usize).collect();
        if let Some(at) = rest.find(name) {
            column += rest[..at].chars().count() as u32;
        }
        let container = container.or_else(|| item["containerName"].as_str()).filter(|name| !name.is_empty());
        Some(LspSymbol {
            path: path.to_path_buf(),
            name: name.to_string(),
            kind: item["kind"].as_u64().unwrap_or(0) as u32,
            container: container.map(str::to_string),
            line,
            column,
            depth: 0,
            local: false,
        })
    }

    /// The locations in a `definition` or `references` response: nothing, a
    /// `Location`, or a list of `Location` or `LocationLink`.
    fn locations(&self, result: &Value, current: &Path, current_text: &str) -> Vec<LspLocation> {
        let items: Vec<&Value> = match result {
            Value::Array(items) => items.iter().collect(),
            Value::Null => Vec::new(),
            item => vec![item],
        };
        let mut files: HashMap<PathBuf, Option<String>> = HashMap::new();
        items
            .into_iter()
            .filter_map(|item| {
                let (uri, range) = match item.get("targetUri") {
                    Some(uri) => (uri, item.get("targetSelectionRange").or_else(|| item.get("targetRange"))?),
                    None => (item.get("uri")?, item.get("range")?),
                };
                let path = path_from_uri(uri.as_str()?)?;
                let text = if path == current {
                    Some(current_text.to_string())
                } else {
                    files
                        .entry(path.clone())
                        .or_insert_with(|| std::fs::read_to_string(&path).ok())
                        .clone()
                };
                let start = &range["start"];
                let end = &range["end"];
                let line = start["line"].as_u64()? as u32;
                let line_text = text.as_deref().and_then(|text| text.lines().nth(line as usize)).unwrap_or("");
                let column = self.decode_column(line_text, start["character"].as_u64()? as u32);
                let length = if end["line"] == start["line"] {
                    self.decode_column(line_text, end["character"].as_u64().unwrap_or(0) as u32)
                        .saturating_sub(column)
                } else {
                    0
                };
                Some(LspLocation {
                    path,
                    line,
                    column,
                    length,
                    text: line_text.chars().take(500).collect(),
                })
            })
            .collect()
    }
}

/// A completion's type or signature.
fn detail(item: &Value) -> Option<String> {
    item["detail"]
        .as_str()
        .or_else(|| item["labelDetails"]["detail"].as_str())
        .or_else(|| item["labelDetails"]["description"].as_str())
        .map(|detail| detail.trim().to_string())
        .filter(|detail| !detail.is_empty())
}

/// A completion's documentation, a string or `MarkupContent`, as Markdown.
fn documentation(item: &Value) -> Option<String> {
    let documentation = &item["documentation"];
    documentation
        .as_str()
        .or_else(|| documentation["value"].as_str())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// The Markdown text of a `textDocument/hover` response (`MarkupContent`,
/// `MarkedString` or a list of `MarkedString`s).
fn hover_contents(result: &Value) -> Option<String> {
    fn one(value: &Value) -> Option<String> {
        if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        let text = value["value"].as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        if let Some(language) = value["language"].as_str() {
            return Some(format!("```{language}\n{text}\n```"));
        }
        Some(text.to_string())
    }
    let contents = result.get("contents")?;
    let text = match contents {
        Value::Array(items) => items.iter().filter_map(one).collect::<Vec<_>>().join("\n\n"),
        other => one(other)?,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Start, in characters, of the identifier that ends at `column`.
pub fn word_start(line: &str, column: u32) -> u32 {
    let before: Vec<char> = line.chars().take(column as usize).collect();
    let word = before.iter().rev().take_while(|ch| ch.is_alphanumeric() || **ch == '_' || **ch == '$').count();
    (before.len() - word) as u32
}

/// The text of a snippet: its placeholders' text, without tab stops.
fn strip_snippet(snippet: &str) -> String {
    let mut out = String::new();
    let mut open = 0;
    let mut chars = snippet.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.extend(chars.next()),
            '$' if chars.peek() == Some(&'{') => {
                chars.next();
                open += 1;
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                }
                if chars.peek() == Some(&':') {
                    chars.next();
                }
            }
            '$' if chars.peek().is_some_and(char::is_ascii_digit) => {
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                }
            }
            '}' if open > 0 => open -= 1,
            ch => out.push(ch),
        }
    }
    out
}

/// A request sent and not yet answered.
struct Sent {
    id: i64,
    method: String,
    rx: mpsc::Receiver<Result<Value, String>>,
}

fn send(stdin: &Mutex<ChildStdin>, message: &Value) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    let mut stdin = stdin.lock().unwrap();
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
    stdin.write_all(&body)?;
    stdin.flush()?;
    Ok(())
}

/// Reads the server's messages: responses go to whoever awaits them, the
/// server's requests to `replies`; notifications are ignored.
fn read_loop(
    stdout: impl Read,
    pending: Pending,
    alive: Arc<AtomicBool>,
    replies: mpsc::Sender<Value>,
) {
    let mut reader = BufReader::new(stdout);
    // Only a closed or broken pipe ends it; a bad message is skipped.
    while let Ok(message) = read_message(&mut reader) {
        let Some(message) = message else { continue };
        let is_request = message.get("method").is_some() && message.get("id").is_some();
        if is_request {
            let _ = replies.send(message);
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(tx) = pending.lock().unwrap().remove(&id) else {
            continue;
        };
        let result = match message.get("error") {
            Some(error) => Err(format!(
                "{} ({})",
                error["message"].as_str().unwrap_or("error"),
                error["code"].as_i64().unwrap_or(0)
            )),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(result);
    }
    alive.store(false, Ordering::Relaxed);
    // Anyone waiting for a response learns it won't arrive.
    pending.lock().unwrap().clear();
}

/// The next message; `None` if it isn't one (bad header or JSON), which is
/// skipped. Errors only when the pipe closes or breaks.
fn read_message(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut header = Vec::new();
        if reader.read_until(b'\n', &mut header)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let header = String::from_utf8_lossy(&header);
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let Some(length) = length else {
        return Ok(None);
    };
    if length > MAX_MESSAGE {
        std::io::copy(&mut reader.take(length as u64), &mut std::io::sink())?;
        return Ok(None);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body).ok())
}

/// `file://` with the path encoded.
fn uri(path: &Path) -> String {
    // Paths are absolute; just in case, a bad URI and not a panic.
    url::Url::from_file_path(path).map_or_else(|()| format!("file://{}", path.display()), Into::into)
}

/// Whether what's inside a symbol of LSP `SymbolKind` `kind` are its
/// members (a class's methods, a module's functions…) rather than the locals
/// of its body or value: a file, module, namespace, package, class, enum,
/// interface, object (Rust's `impl`) or struct.
fn holds_members(kind: u64) -> bool {
    matches!(kind, 1..=5 | 10 | 11 | 19 | 23)
}

/// A list of `SymbolInformation`, which only say what they're in by name,
/// as a tree like that of `DocumentSymbol`: each among the `children` of the
/// smallest symbol whose range holds its own.
fn nest(items: &[Value]) -> Vec<Value> {
    let at = |item: &Value, end: &str| {
        let position = &item["location"]["range"][end];
        (position["line"].as_u64().unwrap_or(0), position["character"].as_u64().unwrap_or(0))
    };
    let mut items: Vec<&Value> = items.iter().collect();
    // Of two that start together, the longer holds the other.
    items.sort_by_key(|item| (at(item, "start"), std::cmp::Reverse(at(item, "end"))));
    // The symbols that may hold the next one, outermost first, with their
    // children so far.
    let mut open: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut roots = Vec::new();
    let close = |open: &mut Vec<(Value, Vec<Value>)>, roots: &mut Vec<Value>| {
        let (mut item, children) = open.pop().expect("one is open");
        item["children"] = Value::Array(children);
        match open.last_mut() {
            Some((_, siblings)) => siblings.push(item),
            None => roots.push(item),
        }
    };
    for item in items {
        while open.last().is_some_and(|(parent, _)| at(parent, "end") < at(item, "end")) {
            close(&mut open, &mut roots);
        }
        open.push((item.clone(), Vec::new()));
    }
    while !open.is_empty() {
        close(&mut open, &mut roots);
    }
    roots
}

fn path_from_uri(uri: &str) -> Option<PathBuf> {
    url::Url::parse(uri).ok()?.to_file_path().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_and_word_starts() {
        assert_eq!(strip_snippet("push(${1:value})$0"), "push(value)");
        assert_eq!(strip_snippet("fn ${1}() {\\}"), "fn () {}");
        assert_eq!(word_start("    let ñame", 12), 8);
        assert_eq!(word_start("foo.", 4), 4);
    }

    #[test]
    fn a_removed_task_takes_its_servers() {
        let task = Path::new("/den-test/tasks/removed");
        let kept = (PathBuf::from("/den-test/tasks/kept"), RUST.name);
        for key in [(task.join("crate"), RUST.name), (task.to_path_buf(), GO.name), kept.clone()] {
            SERVERS.lock().unwrap().insert(key, Arc::default());
        }
        stop(task);
        let servers = SERVERS.lock().unwrap();
        let left: Vec<_> = servers.keys().filter(|(root, _)| root.starts_with("/den-test")).collect();
        assert_eq!(left, [&kept]);
    }

    #[test]
    fn bad_messages_are_skipped() {
        let stream = b"Content-Length: x\r\n\r\nContent-Length: 3\r\n\r\n{x}Content-Length: 2\r\n\r\n{}";
        let mut reader = BufReader::new(&stream[..]);
        assert!(read_message(&mut reader).unwrap().is_none());
        assert!(read_message(&mut reader).unwrap().is_none());
        assert_eq!(read_message(&mut reader).unwrap(), Some(json!({})));
        assert!(read_message(&mut reader).is_err());
    }

    #[test]
    fn uris_round_trip() {
        let path = if cfg!(windows) { Path::new(r"C:\tmp\with space\ñ%.rs") } else { Path::new("/tmp/with space/ñ%.rs") };
        let expected = if cfg!(windows) { "file:///C:/tmp/with%20space/%C3%B1%25.rs" } else { "file:///tmp/with%20space/%C3%B1%25.rs" };
        assert_eq!(uri(path), expected);
        assert_eq!(path_from_uri(&uri(path)).as_deref(), Some(path));
    }

    #[test]
    fn symbol_information_nests_by_range() {
        let symbol = |name: &str, start: (u32, u32), end: (u32, u32)| {
            json!({ "name": name, "location": { "range": {
                "start": { "line": start.0, "character": start.1 },
                "end": { "line": end.0, "character": end.1 },
            } } })
        };
        let tree = nest(&[
            symbol("helper", (8, 0), (9, 1)),
            symbol("cancel", (1, 2), (4, 3)),
            symbol("Sale", (0, 0), (5, 1)),
            symbol("total", (2, 4), (2, 20)),
        ]);
        fn names(items: &[Value]) -> Vec<String> {
            items
                .iter()
                .map(|item| {
                    let children = names(item["children"].as_array().unwrap());
                    let name = item["name"].as_str().unwrap();
                    if children.is_empty() { name.to_string() } else { format!("{name}({})", children.join(", ")) }
                })
                .collect()
        }
        assert_eq!(names(&tree), ["Sale(cancel(total))", "helper"]);
    }

    /// With real servers: `cargo test -p agent lsp -- --ignored`.
    #[test]
    #[ignore]
    fn rust_with_real_server() {
        let dir = std::env::temp_dir().join(format!("den-lsp-rust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let rust = dir.join("rust");
        std::fs::create_dir_all(rust.join("src")).unwrap();
        std::fs::write(rust.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(rust.join("src/util.rs"), "pub fn twice(x: i32) -> i32 {\n    x * 2\n}\n").unwrap();
        let main = "mod util;\n\nfn main() {\n    let ñ = util::twice(1);\n    let _ = util::twice(ñ);\n}\n";
        std::fs::write(rust.join("src/main.rs"), main).unwrap();
        let file = rust.join("src/main.rs");
        // `twice` on line 3, after `    let ñ = util::` (column in characters).
        let column = "    let ñ = util::".chars().count() as u32;
        let mut found = Vec::new();
        // rust-analyzer answers empty until it finishes loading the project.
        for _ in 0..60 {
            let Response::Lsp { locations, .. } = request(&rust, &file, main, 3, column, LspOp::Definition).unwrap() else {
                panic!()
            };
            if !locations.is_empty() {
                found = locations;
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path.canonicalize().unwrap(), rust.join("src/util.rs").canonicalize().unwrap());
        assert_eq!((found[0].line, found[0].column, found[0].length), (0, 7, 5));
        let Response::Symbols { symbols, .. } = workspace_symbols(&rust, Some(&file), main, "twice").unwrap() else { panic!() };
        assert!(symbols.iter().any(|s| s.name == "twice" && s.path.ends_with("src/util.rs") && (s.line, s.column) == (0, 7)), "{symbols:?}");
        let Response::Lsp { locations, .. } = request(&rust, &file, main, 3, column, LspOp::References).unwrap() else {
            panic!()
        };
        assert_eq!(locations.len(), 3, "{locations:?}");
        // `tw` typed after `util::`: `twice` replaces it.
        let typed = main.replace("util::twice(1)", "util::tw");
        let column = "    let ñ = util::tw".chars().count() as u32;
        let Response::Completions { items, .. } = request(&rust, &file, &typed, 3, column, LspOp::Completion).unwrap() else {
            panic!()
        };
        let twice = items.iter().find(|item| item.label.starts_with("twice")).expect("twice");
        assert_eq!((twice.start, twice.text.as_str()), (column - 2, "twice"), "{twice:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Also run the compiled test with PATH=/usr/bin:/bin to reproduce a
    /// macOS GUI launch: both the server and Node must be discovered.
    #[test]
    #[ignore]
    fn typescript_with_real_server() {
        let dir = std::env::temp_dir().join(format!("den-lsp-typescript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ts = dir.join("ts");
        std::fs::create_dir_all(&ts).unwrap();
        std::fs::write(ts.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(ts.join("util.ts"), "export function twice(x: number) {\n  return x * 2\n}\n").unwrap();
        let text = "import { twice } from \"./util\"\nconst ñ = twice(1)\n";
        std::fs::write(ts.join("main.ts"), text).unwrap();
        let column = "const ñ = ".chars().count() as u32;
        let Response::Lsp { locations, server } = request(&ts, &ts.join("main.ts"), text, 1, column, LspOp::Definition).unwrap() else {
            panic!()
        };
        assert_eq!(server.as_deref(), Some("typescript"));
        assert!(locations.iter().any(|l| l.path.ends_with("util.ts") && l.line == 0 && l.column == 16), "{locations:?}");
        let Response::Lsp { locations, .. } = request(&ts, &ts.join("main.ts"), text, 1, column, LspOp::References).unwrap() else {
            panic!()
        };
        assert_eq!(locations.len(), 3, "{locations:?}");
        // TypeScript gives the signature only on resolving the item.
        let typed = format!("{text}tw");
        let Response::Completions { list, items, .. } = request(&ts, &ts.join("main.ts"), &typed, 2, 2, LspOp::Completion).unwrap() else {
            panic!()
        };
        let ix = items.iter().position(|item| item.label == "twice").expect("twice");
        assert!(items[ix].kind.is_some(), "{:?}", items[ix]);
        let Response::Resolved { detail, .. } = resolve(&ts, &ts.join("main.ts"), list, ix as u32).unwrap() else {
            panic!()
        };
        assert!(detail.as_deref().is_some_and(|detail| detail.contains("twice(x: number)")), "{detail:?}");
        let typed = format!("{text}twice(");
        let Response::Signature(Some(signature)) = request(&ts, &ts.join("main.ts"), &typed, 2, 6, LspOp::SignatureHelp).unwrap() else {
            panic!()
        };
        let (start, end) = signature.active.expect("active parameter");
        let active: String = signature.label.chars().skip(start as usize).take((end - start) as usize).collect();
        assert_eq!(active, "x: number", "{signature:?}");
        let text = "export class Sale {\n  cancel() {\n    const total = 1;\n  }\n}\nexport function onCronTick() {}\n";
        let Response::Symbols { symbols, .. } = request(&ts, &ts.join("main.ts"), text, 0, 0, LspOp::Symbols).unwrap() else {
            panic!()
        };
        let found: Vec<_> = symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind, s.container.as_deref(), s.line, s.column, s.depth, s.local))
            .collect();
        assert_eq!(
            found,
            [
                ("Sale", 5, None, 0, 13, 0, false),
                ("cancel", 6, Some("Sale"), 1, 2, 1, false),
                // Inside the method: not in the outline.
                ("total", 13, Some("cancel"), 2, 10, 2, true),
                ("onCronTick", 12, None, 5, 16, 0, false),
            ],
        );
        // Of the whole project: util.ts from disk, main.ts as the editor has it.
        let Response::Symbols { symbols, server } = workspace_symbols(&ts, Some(&ts.join("main.ts")), text, "o").unwrap() else {
            panic!()
        };
        assert_eq!(server.as_deref(), Some("typescript"));
        let found = |name: &str| symbols.iter().find(|s| s.name == name).map(|s| (s.path.file_name().unwrap().to_owned(), s.line, s.column));
        assert_eq!(found("onCronTick"), Some(("main.ts".into(), 5, 16)), "{symbols:?}");
        let Response::Symbols { symbols, .. } = workspace_symbols(&ts, None, "", "twice").unwrap() else { panic!() };
        assert!(symbols.iter().any(|s| s.name == "twice" && s.path.ends_with("util.ts") && s.column == 16), "{symbols:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn swift_with_real_server() {
        let dir = std::env::temp_dir().join(format!("den-lsp-swift-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("demo");
        std::fs::create_dir_all(pkg.join("Sources/Demo")).unwrap();
        std::fs::write(pkg.join("Package.swift"), "// swift-tools-version:5.9\nimport PackageDescription\n\nlet package = Package(name: \"Demo\", targets: [.executableTarget(name: \"Demo\")])\n").unwrap();
        let text = "func twice(_ x: Int) -> Int {\n    x * 2\n}\n\nlet y = twice(1)\n";
        let file = pkg.join("Sources/Demo/main.swift");
        std::fs::write(&file, text).unwrap();
        let column = "let y = tw".chars().count() as u32;
        let Response::Lsp { locations, server } = request(&pkg, &file, text, 4, column, LspOp::Definition).unwrap() else {
            panic!()
        };
        assert_eq!(server.as_deref(), Some("sourcekit-lsp"));
        assert_eq!(locations.len(), 1, "{locations:?}");
        assert_eq!((locations[0].line, locations[0].column), (0, 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn go_with_real_server() {
        let dir = std::env::temp_dir().join(format!("den-lsp-go-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let go = dir.join("go");
        std::fs::create_dir_all(go.join("util")).unwrap();
        std::fs::write(go.join("go.mod"), "module demo\n\ngo 1.21\n").unwrap();
        std::fs::write(go.join("util/util.go"), "package util\n\nfunc Twice(x int) int {\n\treturn x * 2\n}\n").unwrap();
        let text = "package main\n\nimport \"demo/util\"\n\nfunc main() {\n\tñ := util.Twice(1)\n\t_ = util.Twice(ñ)\n}\n";
        std::fs::write(go.join("main.go"), text).unwrap();
        let column = "\tñ := util.".chars().count() as u32;
        let Response::Lsp { locations, server } = request(&go, &go.join("main.go"), text, 5, column, LspOp::Definition).unwrap() else {
            panic!()
        };
        assert_eq!(server.as_deref(), Some("gopls"));
        assert_eq!(locations.len(), 1, "{locations:?}");
        assert!(locations[0].path.ends_with("util/util.go"));
        assert_eq!((locations[0].line, locations[0].column, locations[0].length), (2, 5, 5));
        let Response::Lsp { locations, .. } = request(&go, &go.join("main.go"), text, 5, column, LspOp::References).unwrap() else {
            panic!()
        };
        assert_eq!(locations.len(), 3, "{locations:?}");
        let typed = text.replace("\t_ = util.Twice(ñ)", "\t_ = util.T");
        let column = "\t_ = util.T".chars().count() as u32;
        let Response::Completions { items, .. } = request(&go, &go.join("main.go"), &typed, 6, column, LspOp::Completion).unwrap() else {
            panic!()
        };
        assert!(items.iter().any(|item| item.label == "Twice" && item.start == column - 1), "{items:?}");
        let typed = text.replace("\t_ = util.Twice(ñ)", "\t_ = util.Twice(");
        let column = "\t_ = util.Twice(".chars().count() as u32;
        let Response::Signature(Some(signature)) = request(&go, &go.join("main.go"), &typed, 6, column, LspOp::SignatureHelp).unwrap() else {
            panic!()
        };
        assert!(signature.label.contains("Twice(x int) int") && signature.active.is_some(), "{signature:?}");
        let (formatted, server) = format(&go, &go.join("main.go"), "package main\nfunc main(){\nx:=1\n_=x}\n", None).unwrap().unwrap();
        assert_eq!((formatted.as_str(), server.as_str()), ("package main\n\nfunc main() {\n\tx := 1\n\t_ = x\n}\n", "gopls"));
        // `Twice` → `Double`: this file's text comes back, util.go is
        // written; not while util.go has unsaved changes.
        let column = "\tñ := util.".chars().count() as u32;
        let unsaved = [go.join("util/util.go")];
        let err = rename(&go, &go.join("main.go"), text, 5, column, "Double", &unsaved).unwrap_err();
        assert!(err.to_string().contains("unsaved changes"), "{err:#}");
        assert!(std::fs::read_to_string(go.join("util/util.go")).unwrap().contains("Twice"));
        let Response::Renamed { server, text: new, files, changes } = rename(&go, &go.join("main.go"), text, 5, column, "Double", &[]).unwrap() else {
            panic!()
        };
        assert_eq!((server.as_deref(), files, changes), (Some("gopls"), 1, 3));
        assert_eq!(new.as_deref(), Some(text.replace("Twice", "Double").as_str()));
        assert_eq!(std::fs::read_to_string(go.join("util/util.go")).unwrap(), "package util\n\nfunc Double(x int) int {\n\treturn x * 2\n}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_roots() {
        let dir = std::env::temp_dir().join(format!("den-lsp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("crates/a/src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::fs::write(dir.join("crates/a/Cargo.toml"), "").unwrap();
        std::fs::create_dir_all(dir.join("svc/sub")).unwrap();
        std::fs::write(dir.join("svc/go.mod"), "").unwrap();
        let file = dir.join("crates/a/src/lib.rs");
        assert_eq!(project_root(&RUST, &dir, &file), dir);
        assert_eq!(project_root(&GO, &dir, &dir.join("svc/sub/x.go")), dir.join("svc"));
        assert_eq!(project_root(&TYPESCRIPT, &dir, &dir.join("web/x.ts")), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_hover_contents() {
        assert_eq!(hover_contents(&Value::Null), None);
        assert_eq!(
            hover_contents(&json!({ "contents": { "kind": "markdown", "value": "  ```ts\nlet b: number\n```  " } })).as_deref(),
            Some("```ts\nlet b: number\n```"),
        );
        assert_eq!(
            hover_contents(&json!({ "contents": [{ "language": "go", "value": "func Foo()" }, "Does foo."] })).as_deref(),
            Some("```go\nfunc Foo()\n```\n\nDoes foo."),
        );
        assert_eq!(hover_contents(&json!({ "contents": "   " })), None);
    }
}
