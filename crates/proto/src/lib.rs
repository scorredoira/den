//! Protocol between the UI and the agent: a stream of frames, the same over a
//! local socket as over SSH. Each frame is a `u32` length (little endian)
//! followed by the message in MessagePack.

use std::{
    io::{Read, Write},
    path::PathBuf,
};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Bumped for every incompatible change: a field added, removed or changed in
/// any message or type it carries, a variant changed or moved. Adding requests,
/// responses or events isn't one: they are ALWAYS ADDED AT THE END of their
/// enum, and whoever receives something unknown rejects it without dropping
/// the connection (see `Decoded`). The `wire_changes_bump_the_protocol` test
/// holds it against `wire.txt`. Each version has its own socket; an agent of a
/// newer one, on starting, shuts down those of older ones and takes their
/// terminals, so `Hello` and `Shutdown` stay the first requests of every version.
pub const PROTOCOL: u32 = 9;

/// Maximum frame size, so garbage input can't make us allocate without limit.
const MAX_FRAME: usize = 64 * 1024 * 1024;

/// Largest file payload, leaving room for the response envelope in a frame.
pub const MAX_FILE_BYTES: usize = MAX_FRAME - 1024;

#[derive(Debug)]
pub struct FrameTooLarge(pub usize);

impl std::fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "frame too large: {} bytes (maximum {MAX_FRAME})", self.0)
    }
}

impl std::error::Error for FrameTooLarge {}

pub type TermId = u64;

/// Message from the UI to the agent. Without an `id` no response is expected.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClientMessage {
    pub id: Option<u64>,
    pub request: Request,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Hello { protocol: u32 },
    /// Terminates the agent and all its terminals.
    Shutdown,
    /// `group` groups terminals (today, the project folder; later, the task).
    TermCreate {
        group: String,
        cwd: PathBuf,
        command: Option<Vec<String>>,
        cols: u16,
        rows: u16,
    },
    TermList { group: String },
    /// Responds with the terminal's snapshot; its `TermOutput`s follow.
    TermAttach { term: TermId },
    TermDetach { term: TermId },
    TermInput { term: TermId, #[serde(with = "serde_bytes")] data: Vec<u8> },
    TermResize { term: TermId, cols: u16, rows: u16 },
    TermKill { term: TermId },
    /// Current directory of the foreground process.
    TermCwd { term: TermId },
    /// Saves a pasted image to a temporary file on the agent's machine and
    /// responds with its path, to paste it into the terminal.
    SavePastedImage { extension: String, #[serde(with = "serde_bytes")] data: Vec<u8> },
    /// Adds a git repo (or a worktree's repo) to those the agent knows.
    RepoAdd { path: PathBuf },
    /// Forgets a repo (touches nothing on disk).
    RepoRemove { path: PathBuf },
    /// Repos the agent knows.
    RepoList,
    /// Tasks from all known repos: their worktrees, the main one included.
    TaskList,
    /// Creates a task in the repo of `repo` (a worktree works too): `git
    /// worktree add` at `<repo>_worktrees/<name>`, then `.den/setup` if it exists.
    /// May take a while; the response arrives when it's done. With `open`, the
    /// connected UIs open it (`den task` from a den terminal).
    TaskCreate { repo: PathBuf, name: String, open: bool },
    /// Removes the task (its worktree): to the Trash, uncommitted changes and
    /// all, and its branch if merged into the main branch. Refused while git
    /// holds it (locked, a rebase or merge under way…). Closes its terminals.
    TaskRemove { path: PathBuf },
    /// What the task at `path` has changed against its base branch (or, with
    /// `uncommitted`, only what isn't committed yet), not counting ignored files.
    GitChanges { path: PathBuf, uncommitted: bool },
    /// Unified diff of `file` (relative to `path`) using the same criteria.
    GitDiff { path: PathBuf, file: String, uncommitted: bool },
    /// All files under `path` (relative), without what git ignores.
    FindFiles { path: PathBuf },
    /// Searches for `query` in the files under `path`, without what git
    /// ignores: only in those `include` matches, if it has any globs, and
    /// never in those `exclude` matches.
    Search {
        path: PathBuf,
        query: SearchQuery,
        include: Vec<String>,
        exclude: Vec<String>,
        max_hits: usize,
    },
    ReadFile { path: PathBuf },
    WriteFile { path: PathBuf, #[serde(with = "serde_bytes")] data: Vec<u8> },
    /// A folder without what git ignores: folders first, by name.
    ListDir { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
    CreateFile { path: PathBuf },
    CreateDir { path: PathBuf },
    /// To the Trash, not deleted. Responds `Path`: what `Untrash` puts back
    /// (`None` where the system doesn't say; `Ok` from older agents).
    Trash { path: PathBuf },
    /// Reports changes inside `path` to this connection with `FsChanged`;
    /// a file's (an open one), whatever git ignores.
    Watch { path: PathBuf },
    Unwatch { path: PathBuf },
    /// Fingerprint of the agent binary (`build_id`), to know whether there's a new one.
    Version,
    /// A git operation on the repo at `path` (the task folder).
    Git { path: PathBuf, op: GitOp },
    /// Asks the language server of file `path` (in the task at `root`) about
    /// what's at `line`, `column` (0-based, in characters).
    /// `text` is the editor's text, saved or not. Responds `Lsp`.
    Lsp {
        root: PathBuf,
        path: PathBuf,
        text: String,
        line: u32,
        column: u32,
        op: LspOp,
    },
    /// Tasks (groups) waiting for an answer right now. Responds `Files`.
    BlockedList,
    /// Replaces what `Search` with the same `query` finds in `files`
    /// (relative to `path`) with `replacement` (`$1`… with `regex`). With
    /// `preserve_case`, each replacement takes the case of what it
    /// replaces. Responds `Replaced`.
    Replace {
        path: PathBuf,
        files: Vec<String>,
        query: SearchQuery,
        replacement: String,
        preserve_case: bool,
    },
    /// TCP ports that processes started from the terminals listen on.
    /// Responds `Ports`.
    Ports,
    /// The detail and documentation of completion `item` of `list` (a
    /// `Completions` for file `path` in the task at `root`), which some
    /// servers only give when asked for one. Responds `Resolved`.
    LspResolve { root: PathBuf, path: PathBuf, list: u64, item: u32 },
    /// `text`, the editor's, formatted for file `path` in the task at
    /// `root`. Responds `Formatted`.
    Format { root: PathBuf, path: PathBuf, text: String },
    /// `den <path>` in a terminal: asks the UIs connected to this agent to
    /// open `root` as a workspace, with `file` in it. Responds `Count`: how
    /// many other connections it was sent to (none: no app is listening).
    Open { root: PathBuf, file: Option<PathBuf> },
    /// Connects to `port` at the agent's loopback and relays lines of text
    /// both ways: how the UI talks to a debugger listening there, local or
    /// over SSH. Responds `Relay`; the lines arrive as `RelayLine`.
    RelayConnect { port: u16 },
    /// A TCP port free at the agent's loopback, for a debugger the UI starts
    /// to listen on: its own, apart from any other program's. Responds `Port`.
    FreePort,
    /// Writes `line` and a newline to the relay.
    RelaySend { relay: u64, line: String },
    RelayClose { relay: u64 },
    /// This connection is an app: `den` commands that need one are sent to
    /// it (to the last one that said so) as `Event::Command`.
    Serve,
    /// A `den` command run in a terminal (`args` after `den`), for the app.
    /// `term` is the terminal it ran in, if it was one of den's. Responds
    /// `Text` once the app answers with `CommandDone`.
    Command { args: Vec<String>, cwd: PathBuf, term: Option<TermId> },
    /// The app's answer to `Event::Command`: what to print, or the error.
    CommandDone { command: u64, result: Result<String, String> },
    /// The text of terminal `term`: its last `lines` lines (screen and
    /// history), without trailing blanks. Responds `Text`.
    TermRead { term: TermId, lines: u32 },
    /// Whether terminal `term` runs something in front of its shell.
    /// Responds `Busy`; always false where the agent can't tell.
    TermBusy { term: TermId },
    /// The folder `path` names on this machine: `~` expanded, links
    /// followed. Responds `Path`.
    Resolve { path: PathBuf },
    /// The symbols of the task at `root` that match `query`, from the
    /// language servers running for it and, with `path` (the file in front,
    /// `text` its editor's text), the one of that file, started if needed.
    /// Responds `Symbols`.
    LspWorkspaceSymbols { root: PathBuf, path: Option<PathBuf>, text: String, query: String },
    /// The terminals running a coding agent right now. Responds `Agents`;
    /// `Event::Agents` says when they change.
    AgentList,
    /// `TaskRemove` even while git holds it: for when it was refused.
    TaskForceRemove { path: PathBuf },
    /// `ListDir` with what git ignores too (`target/`, `node_modules`…);
    /// never `.git`. Responds `Dir`.
    ListDirAll { path: PathBuf },
    /// Clears terminal `term` like Cmd-K: its history and screen go, the
    /// cursor's line moves to the top. Every view of it clears with the
    /// agent's, as output of the process. Responds `Ok`.
    TermClear { term: TermId },
    /// Copies the file or folder `from` to `to`, never over anything: if
    /// `to` exists, the copy is named as `copy_name` says. Responds `Path`
    /// with where it went.
    Copy { from: PathBuf, to: PathBuf },
    /// Puts `item`, from a `Trash` response, back at `to`, where it was;
    /// never over anything. Responds `Ok`.
    Untrash { item: PathBuf, to: PathBuf },
    /// What the editor of workspace `group` shows: its file and selection,
    /// or none. For Claude Code in that workspace's terminals, which the
    /// agent tells as an IDE would (`ide.rs`). Sent as a notification.
    IdeSelection { group: String, selection: Option<IdeSelection> },
    /// Replaces the agent with the binary `exe` (on the agent's machine,
    /// relative to its home folder): the same process runs it, keeping its
    /// terminals and what runs in them. No response once it did, as the
    /// connection closes; an error if it can't (Windows), and an agent
    /// older than this request rejects it: then only `Shutdown` updates it.
    ReplaceAgent { exe: PathBuf },
    /// F2: renames what's at `line`, `column` of file `path` (in the task at
    /// `root`; `text` its editor's text) to `name`, with its language
    /// server. The other files it changes are written on disk, unless one
    /// is in `unsaved` (open with unsaved changes): then nothing is.
    /// Responds `Renamed`.
    LspRename {
        root: PathBuf,
        path: PathBuf,
        text: String,
        line: u32,
        column: u32,
        name: String,
        unsaved: Vec<PathBuf>,
    },
    /// What the UI draws terminal `term` with, for the agent to answer the
    /// process's questions about it (OSC 4/10/11/12, CSI 14t): only it
    /// answers, so the replies come in the order they were asked. `colors`
    /// are the 256 indexed ones, then text, background and cursor, as RGB;
    /// `cell_width` and `cell_height` in pixels. Sent as a notification
    /// whenever they change.
    TermLook { term: TermId, colors: Vec<(u8, u8, u8)>, cell_width: u16, cell_height: u16 },
    /// Like `TaskCreate`, branching off `base` when given (and remembering it
    /// as the repo's default base branch in local git config).
    TaskCreateFrom { repo: PathBuf, name: String, base: Option<String>, open: bool },
}

/// The file in front in an editor, and what's selected in it (the cursor
/// alone, if nothing is). Lines and characters from 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdeSelection {
    pub file: PathBuf,
    pub text: String,
    pub start: (u32, u32),
    pub end: (u32, u32),
}

/// The name of the `n`th copy of `name`, as Finder names them: `n` 0 is the
/// name itself, then `a copy.txt`, `a copy 2.txt`… (`.env` copy: `.env copy`).
pub fn copy_name(name: &str, n: usize) -> String {
    if n == 0 {
        return name.to_string();
    }
    let suffix = if n == 1 { " copy".to_string() } else { format!(" copy {n}") };
    match name.rfind('.').filter(|&dot| dot > 0) {
        Some(dot) => format!("{}{suffix}{}", &name[..dot], &name[dot..]),
        None => format!("{name}{suffix}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum LspOp {
    Definition,
    References,
    /// Responds `Completions`.
    Completion,
    /// Responds `Signature`.
    SignatureHelp,
    /// The file's symbols; `line` and `column` don't matter. Responds `Symbols`.
    Symbols,
    /// Starts the file's server and opens the file so later requests don't wait
    /// on cold start; `line` and `column` don't matter. Responds `Ok`.
    Warm,
    /// Type and documentation at the cursor. Responds `Hover`.
    Hover,
}

/// The signature of the call the cursor is in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspSignature {
    pub label: String,
    /// The parameter the cursor is on: its start and end in `label`, in
    /// characters.
    pub active: Option<(u32, u32)>,
    /// That parameter's documentation or, without one, the signature's;
    /// plain text.
    pub documentation: Option<String>,
}

/// A completion the language server offers at the cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspCompletion {
    pub label: String,
    /// LSP `CompletionItemKind`.
    pub kind: Option<u32>,
    /// The type or signature, shown next to the label.
    pub detail: Option<String>,
    /// Markdown.
    pub documentation: Option<String>,
    /// What replaces the text from `start` to the cursor.
    pub text: String,
    /// 0-based column, in characters, on the cursor's line.
    pub start: u32,
    /// What the typed text is matched against.
    pub filter: String,
    /// What orders it among the others.
    pub sort: String,
}

/// A code location returned by the language server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: PathBuf,
    /// 0-based; the column and length, in characters of the line.
    pub line: u32,
    pub column: u32,
    pub length: u32,
    /// The whole line, for display.
    pub text: String,
}

/// A symbol (a function, a class, a method…), for Go to Symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspSymbol {
    pub path: PathBuf,
    pub name: String,
    /// LSP `SymbolKind`.
    pub kind: u32,
    /// What it's inside of (its class, its function), if anything.
    pub container: Option<String>,
    /// Where its name is: 0-based, the column in characters.
    pub line: u32,
    pub column: u32,
    /// How many symbols it's inside of (of the file's: 0 for those of the
    /// workspace).
    pub depth: u32,
    /// Inside a function or a variable (a local, a closure, a field of an
    /// object literal…): not part of the file's outline.
    pub local: bool,
}

/// Git operations of the Changes mode. Files are relative to the task
/// folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GitOp {
    /// Responde `GitStatus`.
    Status,
    Stage { files: Vec<String> },
    Unstage { files: Vec<String> },
    /// Reverts unstaged changes; untracked files go to the Trash.
    Discard { files: Vec<String> },
    /// With `all`, stages everything changed first.
    Commit { message: String, all: bool },
    /// Responde `Branches`.
    Branches,
    /// Switches to the local `branch`.
    Switch { branch: String },
    /// Responds `Commits`, starting at `HEAD`.
    Log { skip: usize, limit: usize },
    /// Responds `Changes`: what the commit changed against its first parent.
    CommitFiles { commit: String },
    /// Responds `Text`: the diff of `file` in the commit.
    CommitDiff { commit: String, file: String },
    /// Responds `Text`: the whole commit, its header, message and diff.
    Show { commit: String },
    /// Responds `Text`: `file` as it was in the commit (before it, if the
    /// commit deleted it).
    FileAt { commit: String, file: String },
    /// Responds `Commits`: those of every local branch and tag whose hash,
    /// message or author contain each word of `query`.
    Search { query: String, skip: usize, limit: usize },
    /// Responds `Blame` for `file` as it is on disk.
    Blame { file: String },
    /// Responds `Text`: the unified diff of `file` with the whole file as
    /// context, for the side-by-side view. In `commit` if there is one, and
    /// otherwise as `Request::GitDiff` does.
    WholeDiff { file: String, commit: Option<String>, uncommitted: bool },
    /// Responds `Commits`: those that changed `file`, from `HEAD`.
    FileLog { file: String, skip: usize, limit: usize },
    /// Makes the folder (not in a repo yet) a git repo.
    Init,
    /// Responds `Commits`: those of `HEAD` that the main branch (the local
    /// `master` or `main`) doesn't have, the newest first.
    Unmerged { limit: usize },
    /// Responds `Graph`: the commits of every branch, tag and remote, the
    /// newest first and each before its parents, with `skip` and `limit`.
    /// Only those that changed `file`, if there's one (their parents are
    /// then the nearest that did too), or whose hash, message or author
    /// contain each word of `query`.
    Graph { query: String, file: Option<String>, skip: usize, limit: usize },
    /// As `Graph`, but of `HEAD` alone (as gitk shows it) unless `all`, and
    /// `query` looked for in `scope`.
    FindGraph { query: String, scope: GraphScope, file: Option<String>, all: bool, skip: usize, limit: usize },
    /// Responds `Text`: the repo's base branch (`den.baseBranch` in git config,
    /// else local `master` or `main`), or empty if none.
    DefaultBranch,
}

/// Where the history's search looks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphScope {
    /// The hash, the message or the author.
    #[default]
    Message,
    /// The paths of the files the commit changed.
    Paths,
    /// What the commit added or removed: the text appears more or fewer
    /// times after it (`git log -S`).
    Content,
}

/// Repo status for the Changes mode, uncommitted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitStatus {
    /// `None` with a detached `HEAD`.
    pub branch: Option<String>,
    /// In the index, ready to commit.
    pub staged: Vec<ChangedFile>,
    /// In the folder and unstaged, untracked files included.
    pub unstaged: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub hash: String,
    pub short: String,
    pub author: String,
    /// Seconds since 1970.
    pub time: i64,
    /// Branches and tags pointing at it, as `git log --decorate` shows them.
    pub refs: String,
    pub subject: String,
}

/// Message from the agent to the UI.
#[derive(Debug, Serialize, Deserialize)]
pub enum ServerMessage {
    Response { id: u64, result: Result<Response, String> },
    Event(Event),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Hello { protocol: u32, pid: u32 },
    Ok,
    TermCreated { term: TermId },
    TermList(Vec<TermInfo>),
    /// Escape sequences that reproduce the screen, history, cursor and modes
    /// in a fresh `cols` × `rows` emulator.
    TermSnapshot { cols: u16, rows: u16, #[serde(with = "serde_bytes")] data: Vec<u8> },
    Path(Option<PathBuf>),
    Tasks(Vec<TaskInfo>),
    Repos(Vec<PathBuf>),
    Task(TaskInfo),
    Changes { base: Option<String>, files: Vec<ChangedFile> },
    Text(String),
    Files(Vec<String>),
    SearchResults { hits: Vec<SearchHit>, truncated: bool },
    Bytes(#[serde(with = "serde_bytes")] Vec<u8>),
    Dir(Vec<DirEntryInfo>),
    GitStatus(GitStatus),
    Branches { current: Option<String>, branches: Vec<String> },
    Commits(Vec<CommitInfo>),
    /// `server` is the server that responded; `None` if there's none for that
    /// language (and then `locations` is empty).
    Lsp { server: Option<String>, locations: Vec<LspLocation> },
    /// Who last changed each line of a file: `lines[i]` is the index in
    /// `commits` of line `i`'s commit, or `None` if it isn't committed.
    Blame { commits: Vec<CommitInfo>, lines: Vec<Option<u32>> },
    /// How many replacements were made in how many files.
    Replaced { files: usize, replacements: usize },
    Ports(Vec<PortInfo>),
    /// `server` as in `Lsp`. `incomplete`: typing more may bring others,
    /// so they're asked again instead of filtering these. `list` names them
    /// for `LspResolve`.
    Completions { server: Option<String>, list: u64, items: Vec<LspCompletion>, incomplete: bool },
    /// What `LspResolve` adds to a completion; `None` what the server didn't say.
    Resolved { detail: Option<String>, documentation: Option<String> },
    /// `None` outside a call.
    Signature(Option<LspSignature>),
    /// `None` if nothing formats that kind of file; `by` says what did.
    Formatted { text: Option<String>, by: Option<String> },
    Count(usize),
    Relay(u64),
    Port(u16),
    Busy(bool),
    /// Of a file, in its order. `server` as in `Lsp`; of a task, the servers
    /// that answered, separated by commas.
    Symbols { server: Option<String>, symbols: Vec<LspSymbol> },
    Agents(Vec<AgentInfo>),
    Graph(Vec<GraphCommit>),
    /// `server` as in `Lsp`. `text`: the file's new text, for its editor,
    /// if it changed; `files` the others written; `changes` how many
    /// places changed in all.
    Renamed { server: Option<String>, text: Option<String>, files: usize, changes: usize },
    /// Markdown hover content at the cursor, or `None` if there is nothing.
    Hover(Option<String>),
}

/// A commit of the history's graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphCommit {
    pub hash: String,
    pub short: String,
    pub author: String,
    pub email: String,
    /// When it was written, `2026-10-05 16:22:33`, in its author's time zone.
    pub date: String,
    pub parents: Vec<String>,
    /// What points at it, in full: `HEAD`, `refs/heads/…`, `refs/tags/…`,
    /// `refs/remotes/…`.
    pub refs: Vec<String>,
    pub subject: String,
}

/// A port a process started from a terminal listens on (at loopback or on
/// every address).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortInfo {
    pub port: u16,
    /// Group of the terminal that started it (its task).
    pub group: String,
    /// Name of the process listening.
    pub process: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
}

/// A changed file in a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Relative to the task folder.
    pub path: String,
    /// `A` added, `M` modified, `D` deleted, `?` untracked, `U` conflicted.
    pub status: char,
    pub added: u32,
    pub removed: u32,
}

/// What a search looks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: String,
    pub regex: bool,
    pub case_sensitive: bool,
    /// Only where `text` is a whole word: bounded on its sides that are
    /// word characters.
    pub whole_word: bool,
}

/// A search match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Relative to the search folder.
    pub path: String,
    /// 1-based, as in editors.
    pub line: u32,
    /// Column (in characters, 0-based) and length of the match.
    pub column: u32,
    pub length: u32,
    pub text: String,
}

/// A task is a worktree of a known repo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    /// Folder of the repo's main checkout.
    pub repo: PathBuf,
    /// Worktree folder; also the group of its terminals.
    pub path: PathBuf,
    pub branch: Option<String>,
    /// It's the main checkout, not an added worktree.
    pub main: bool,
    /// One of its terminals is producing output.
    pub working: bool,
}

/// A terminal running a coding agent (Claude Code, Codex…).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub term: TermId,
    /// The task (worktree) of its terminal.
    pub group: String,
    /// Which agent: `claude`, `codex`…
    pub name: String,
    /// The terminal's title: Claude Code puts what it's working on there.
    pub title: Option<String>,
    /// Producing output now.
    pub working: bool,
    /// Waiting for an answer.
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermInfo {
    pub term: TermId,
    pub title: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Event {
    TermOutput { term: TermId, #[serde(with = "serde_bytes")] data: Vec<u8> },
    TermTitle { term: TermId, title: Option<String> },
    TermExit { term: TermId },
    /// A task started or stopped working (its terminals produce output). Sent
    /// to every connection, whether attached to its terminals or not.
    Activity { group: String, working: bool },
    /// Asks the UI to open this newly created task.
    OpenTask { path: PathBuf },
    /// Something changed inside a folder watched with `Watch`.
    FsChanged { root: PathBuf, paths: Vec<PathBuf> },
    /// A task started or stopped waiting for an answer (Claude is asking something).
    /// Sent to every connection, like `Activity`.
    Blocked { group: String, blocked: bool },
    /// Asks the UI to open `root` as a workspace, with `file` in it (see
    /// `Request::Open`).
    Open { root: PathBuf, file: Option<PathBuf> },
    /// A line read from a relay, without its newline.
    RelayLine { relay: u64, line: String },
    /// The other end closed the relay, or it failed.
    RelayClosed { relay: u64 },
    /// A `den` command for the app to run (see `Request::Command`), from
    /// terminal `term` of workspace `group` if it ran in one. Answered with
    /// `Request::CommandDone`.
    Command { command: u64, args: Vec<String>, cwd: PathBuf, term: Option<TermId>, group: Option<String> },
    /// The terminals running an agent, again whenever one starts, stops,
    /// changes state or title. Sent to every connection.
    Agents { agents: Vec<AgentInfo> },
    /// The folders inside watched `root` (see `Request::Watch`) where
    /// something git ignores changed, which `FsChanged` leaves out: for a
    /// file tree that shows ignored files to read them again.
    FsIgnoredChanged { root: PathBuf, dirs: Vec<PathBuf> },
}

/// Fingerprint of a binary (64-bit FNV-1a): tells agent versions apart.
pub fn build_id(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ *byte as u64).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, message: &T) -> Result<()> {
    writer.write_all(&encode_frame(message)?)?;
    writer.flush()?;
    Ok(())
}

/// A message as `write_frame` writes it: its length, then its body. Too
/// large is rejected here, before anything is written, so the next frame is
/// still readable.
pub fn encode_frame<T: Serialize>(message: &T) -> Result<Vec<u8>> {
    let body = rmp_serde::to_vec(message)?;
    if body.len() > MAX_FRAME {
        return Err(FrameTooLarge(body.len()).into());
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// What was read from a frame that may carry something this side doesn't know.
pub enum Decoded<T> {
    Known(T),
    /// A message from a newer version. `id` is its request, if any, so it can be
    /// answered (or treated as failed) without dropping the connection.
    Unknown { id: Option<u64> },
}

/// Like `read_frame`, but a frame that can't be understood isn't an error.
pub fn read_message<T: DeserializeOwned, Envelope: DeserializeOwned + MessageId>(
    reader: &mut impl Read,
) -> Result<Option<Decoded<T>>> {
    let Some(body) = read_body(reader)? else {
        return Ok(None);
    };
    if let Ok(message) = rmp_serde::from_slice::<T>(&body) {
        return Ok(Some(Decoded::Known(message)));
    }
    let id = rmp_serde::from_slice::<Envelope>(&body).ok().and_then(|envelope| envelope.id());
    Ok(Some(Decoded::Unknown { id }))
}

/// The request a message belongs to, read without understanding the rest.
pub trait MessageId {
    fn id(&self) -> Option<u64>;
}

/// `ClientMessage` with the request left unread.
#[derive(Deserialize)]
pub struct ClientEnvelope {
    id: Option<u64>,
    #[allow(dead_code)]
    request: serde::de::IgnoredAny,
}

impl MessageId for ClientEnvelope {
    fn id(&self) -> Option<u64> {
        self.id
    }
}

/// `ServerMessage` with the response and event left unread.
#[derive(Deserialize)]
pub enum ServerEnvelope {
    Response {
        id: u64,
        #[allow(dead_code)]
        result: serde::de::IgnoredAny,
    },
    Event(serde::de::IgnoredAny),
}

impl MessageId for ServerEnvelope {
    fn id(&self) -> Option<u64> {
        match self {
            ServerEnvelope::Response { id, .. } => Some(*id),
            ServerEnvelope::Event(_) => None,
        }
    }
}

fn read_body(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match reader.read_exact(&mut len) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes");
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Reads a frame; `None` if the stream closed cleanly between frames.
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> Result<Option<T>> {
    let Some(body) = read_body(reader)? else {
        return Ok(None);
    };
    Ok(Some(rmp_serde::from_slice(&body).context("invalid frame")?))
}

/// The app's state directory (the agent's socket and log).
pub fn state_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEN_STATE_DIR") { return Ok(path.into()); }
    let base = dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .context("no state directory")?;
    Ok(base.join(APP))
}

/// The app's config directory.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEN_CONFIG_DIR") { return Ok(path.into()); }
    Ok(dirs::config_dir().context("no config directory")?.join(APP))
}

/// The local agent's socket identity. Windows maps it to a per-user named pipe;
/// the filesystem path also locates restart state.
/// `DEN_AGENT_SOCKET` overrides it (tests, or a separate development agent).
pub fn socket_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEN_AGENT_SOCKET") {
        return Ok(PathBuf::from(path));
    }
    Ok(state_dir()?.join(format!("agent-{PROTOCOL}.sock")))
}

/// The sockets of the agents of earlier protocols, which may still be
/// running. None with `DEN_AGENT_SOCKET`: that agent stands alone.
pub fn older_socket_paths() -> Result<Vec<PathBuf>> {
    if std::env::var_os("DEN_AGENT_SOCKET").is_some() {
        return Ok(Vec::new());
    }
    let dir = state_dir()?;
    Ok((1..PROTOCOL).map(|protocol| dir.join(format!("agent-{protocol}.sock"))).collect())
}

/// App name: paths and binaries derive from it.
pub const APP: &str = "den";

/// Folder holding the `den` link, which the agent puts in its terminals' PATH.
pub fn bin_dir() -> Result<PathBuf> {
    Ok(state_dir()?.join("bin"))
}

/// An agent with a state of its own: a test's, or a development one.
pub fn isolated() -> bool {
    std::env::var_os("DEN_STATE_DIR").is_some() || std::env::var_os("DEN_AGENT_SOCKET").is_some()
}

/// Links `den` to the agent binary `exe`, for den's terminals and, in
/// `~/.local/bin` if there is one, for any other (unless something else is
/// called `den` there). The agent links itself on starting, and the app the
/// new copy it makes, which deletes the older ones. An isolated agent (tests,
/// a development agent) leaves `~/.local/bin` alone: its link would outlive it.
pub fn link_den(exe: &std::path::Path) -> Result<()> {
    let dir = bin_dir()?;
    std::fs::create_dir_all(&dir)?;
    symlink(exe, &dir.join(APP))?;
    if !isolated()
        && let Some(local) = std::env::home_dir().map(|home| home.join(".local/bin")).filter(|dir| dir.is_dir())
    {
        let link = local.join(APP);
        let ours = match std::fs::read_link(&link) {
            Ok(target) => links_to_den(&target),
            Err(_) => !link.exists(),
        };
        if ours {
            symlink(exe, &link)?;
        }
    }
    Ok(())
}

/// Whether a `den` link in `~/.local/bin` pointing to `target` is ours to
/// replace: an agent (it runs from versioned copies, `den-agent-6-…`), or
/// the app the Linux package's `install.sh` linked there before it linked
/// the agent, `<data>/den/app/den`, which opened every `den <command>` as
/// a folder.
fn links_to_den(target: &std::path::Path) -> bool {
    let named = |path: Option<&std::path::Path>, name: &str| path.and_then(|path| path.file_name()).is_some_and(|file| file == name);
    target.file_name().is_some_and(|name| name.to_string_lossy().starts_with("den-agent"))
        || (named(Some(target), APP) && named(target.parent(), "app") && named(target.parent().and_then(|app| app.parent()), APP))
}

/// Link `link` pointing to `target` (replaces any previous one).
#[cfg(unix)]
fn symlink(target: &std::path::Path, link: &std::path::Path) -> Result<()> {
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

/// Hard links need no symlink privilege, and keep the exact agent binary.
#[cfg(windows)]
fn symlink(target: &std::path::Path, link: &std::path::Path) -> Result<()> {
    let link = link.with_extension("exe");
    let _ = std::fs::remove_file(&link);
    std::fs::hard_link(target, &link).or_else(|_| std::fs::copy(target, &link).map(|_| ()))?;
    Ok(())
}

/// Where the app writes its own binary's path on starting, for `den <path>`
/// to start it when it isn't running (the agent runs from a copy, elsewhere).
pub fn app_file() -> Result<PathBuf> {
    Ok(state_dir()?.join("app"))
}

/// What `den <path>` opens: a folder as it is; a file in its repo (the
/// folder of the nearest `.git` above it), or in its own folder outside one.
/// `path` is absolute.
pub fn open_target(path: &std::path::Path) -> (PathBuf, Option<PathBuf>) {
    if path.is_dir() {
        return (path.to_path_buf(), None);
    }
    let parent = path.parent().unwrap_or(path);
    let root = parent.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(parent);
    (root.to_path_buf(), Some(path.to_path_buf()))
}

/// Name of the agent binary.
pub const AGENT_BIN: &str = if cfg!(windows) { "den-agent.exe" } else { "den-agent" };

#[cfg(test)]
mod tests {
    use super::*;

    /// A serde type of this file as it goes on the wire: its attributes and
    /// declaration line, then its fields or variants, without comments.
    #[derive(Debug, PartialEq)]
    struct WireItem {
        name: String,
        head: String,
        members: Vec<String>,
        is_enum: bool,
    }

    /// The serde types and type aliases declared above the tests.
    fn wire_items(source: &str) -> Vec<WireItem> {
        let code = source.split("\n#[cfg(test)]").next().unwrap();
        let lines: Vec<&str> = code
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect();
        let mut items = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.starts_with("pub type ") {
                items.push(WireItem { name: item_name(line), head: line.to_string(), members: Vec::new(), is_enum: false });
                i += 1;
                continue;
            }
            if !(line.starts_with("#[derive(") && (line.contains("Serialize") || line.contains("Deserialize"))) {
                i += 1;
                continue;
            }
            let mut head = vec![line.trim().to_string()];
            i += 1;
            while lines[i].starts_with("#[") {
                head.push(lines[i].trim().to_string());
                i += 1;
            }
            let declaration = lines[i];
            head.push(declaration.trim().to_string());
            let is_enum = declaration.contains("enum ");
            let name = item_name(declaration);
            i += 1;
            let mut body = String::new();
            if declaration.ends_with('{') {
                while lines[i] != "}" {
                    body.push_str(lines[i].trim());
                    body.push(' ');
                    i += 1;
                }
                i += 1;
            }
            items.push(WireItem { name, head: head.join(" "), members: split_members(&body), is_enum });
        }
        items
    }

    /// The name after `struct`, `enum` or `type` in a declaration.
    fn item_name(declaration: &str) -> String {
        let name = declaration
            .split_whitespace()
            .skip_while(|word| !["struct", "enum", "type"].contains(word))
            .nth(1)
            .unwrap();
        name.trim_end_matches(['{', ';', '(']).to_string()
    }

    /// Splits at the commas outside brackets, spaces and trailing commas collapsed.
    fn split_members(body: &str) -> Vec<String> {
        let collapse = |member: &str| {
            let words = member.split_whitespace().collect::<Vec<_>>().join(" ");
            words.replace(", }", " }").replace(", )", ")")
        };
        let mut members = Vec::new();
        let mut depth = 0i32;
        let mut current = String::new();
        for c in body.chars() {
            match c {
                '{' | '(' | '[' | '<' => depth += 1,
                '}' | ')' | ']' | '>' => depth -= 1,
                _ => {}
            }
            if c == ',' && depth == 0 {
                members.push(collapse(&current));
                current.clear();
            } else {
                current.push(c);
            }
        }
        members.push(collapse(&current));
        members.retain(|member| !member.is_empty());
        members
    }

    fn wire_text(protocol: u32, items: &[WireItem]) -> String {
        let mut text = format!("protocol {protocol}\n");
        for item in items {
            text.push('\n');
            text.push_str(&item.head);
            text.push('\n');
            for member in &item.members {
                text.push_str("    ");
                text.push_str(member);
                text.push('\n');
            }
        }
        text
    }

    /// What changed in `old` that a side built with it can't read: anything
    /// but types added and variants added at the end of an enum.
    fn incompatible(old: &[WireItem], new: &[WireItem]) -> Vec<String> {
        old.iter()
            .filter(|before| {
                let Some(after) = new.iter().find(|after| after.name == before.name) else { return true };
                let members_kept = if before.is_enum {
                    after.members.starts_with(&before.members)
                } else {
                    after.members == before.members
                };
                after.head != before.head || !members_kept
            })
            .map(|item| item.name.clone())
            .collect()
    }

    fn parse_wire_text(text: &str) -> (u32, Vec<WireItem>) {
        let mut lines = text.lines();
        let protocol = lines.next().unwrap().strip_prefix("protocol ").unwrap().parse().unwrap();
        let mut items: Vec<WireItem> = Vec::new();
        for line in lines.filter(|line| !line.is_empty()) {
            if let Some(member) = line.strip_prefix("    ") {
                items.last_mut().unwrap().members.push(member.to_string());
                continue;
            }
            let name = item_name(line);
            let is_enum = line.contains(" enum ");
            items.push(WireItem { name, head: line.to_string(), members: Vec::new(), is_enum });
        }
        (protocol, items)
    }

    #[test]
    fn copies_are_named_like_finder_names_them() {
        assert_eq!(copy_name("a.txt", 0), "a.txt");
        assert_eq!(copy_name("a.txt", 1), "a copy.txt");
        assert_eq!(copy_name("a.tar.gz", 2), "a.tar copy 2.gz");
        assert_eq!(copy_name(".env", 1), ".env copy");
        assert_eq!(copy_name("src", 3), "src copy 3");
    }

    /// `wire.txt` is the wire of `PROTOCOL` as last recorded. A change a side
    /// of the old version can't read must come with a new `PROTOCOL`; any
    /// change is recorded with `UPDATE_WIRE=1 cargo test -p proto wire`.
    #[test]
    fn wire_changes_bump_the_protocol() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("wire.txt");
        let current = wire_items(include_str!("lib.rs"));
        // a Windows checkout may have CRLF line ends
        let recorded = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
        let (recorded_protocol, recorded_items) = parse_wire_text(&recorded);
        let text = wire_text(PROTOCOL, &current);
        if text == recorded {
            return;
        }
        assert!(PROTOCOL >= recorded_protocol, "PROTOCOL went back from {recorded_protocol} to {PROTOCOL}");
        let broken = incompatible(&recorded_items, &current);
        assert!(
            PROTOCOL > recorded_protocol || broken.is_empty(),
            "{} changed in a way protocol {PROTOCOL} can't read: bump PROTOCOL to {}, then \
             UPDATE_WIRE=1 cargo test -p proto wire",
            broken.join(", "),
            PROTOCOL + 1,
        );
        if std::env::var("UPDATE_WIRE").is_ok() {
            std::fs::write(&path, text).unwrap();
            return;
        }
        panic!("the wire changed: record it with UPDATE_WIRE=1 cargo test -p proto wire");
    }

    #[test]
    fn binary_payloads_are_compatible_with_legacy_byte_arrays() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Legacy { data: Vec<u8> }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Binary { #[serde(with = "serde_bytes")] data: Vec<u8> }
        let data = vec![0, 127, 128, 255];
        let legacy = Legacy { data: data.clone() };
        let binary = Binary { data };
        assert_eq!(rmp_serde::from_slice::<Legacy>(&rmp_serde::to_vec(&binary).unwrap()).unwrap(), legacy);
        assert_eq!(rmp_serde::from_slice::<Binary>(&rmp_serde::to_vec(&legacy).unwrap()).unwrap(), binary);
    }

    #[test]
    fn largest_file_payload_fits_in_a_frame() {
        let message = ServerMessage::Response {
            id: u64::MAX,
            result: Ok(Response::Bytes(vec![255; MAX_FILE_BYTES])),
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &message).unwrap();
        assert!(frame.len() <= MAX_FRAME + 4);
        let Some(ServerMessage::Response { result: Ok(Response::Bytes(data)), .. }) =
            read_frame(&mut frame.as_slice()).unwrap() else { panic!("expected file bytes") };
        assert_eq!(data.len(), MAX_FILE_BYTES);
        assert!(data.iter().all(|&byte| byte == 255));
    }

    #[test]
    fn oversized_output_does_not_corrupt_the_stream() {
        let mut frame = Vec::new();
        write_frame(&mut frame, &Response::Ok).unwrap();
        let before = frame.clone();
        let error = write_frame(&mut frame, &Response::Text("x".repeat(MAX_FRAME))).unwrap_err();
        assert!(error.is::<FrameTooLarge>());
        assert_eq!(frame, before);
        write_frame(&mut frame, &Response::Ok).unwrap();
        let mut reader = frame.as_slice();
        assert!(matches!(read_frame::<Response>(&mut reader).unwrap(), Some(Response::Ok)));
        assert!(matches!(read_frame::<Response>(&mut reader).unwrap(), Some(Response::Ok)));
        assert!(read_frame::<Response>(&mut reader).unwrap().is_none());
    }

    #[test]
    fn frames_round_trip() {
        let message = ClientMessage {
            id: Some(7),
            request: Request::TermInput {
                term: 3,
                data: b"ls\r".to_vec(),
            },
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &message).unwrap();
        write_frame(&mut buf, &message).unwrap();
        let mut reader = buf.as_slice();
        for _ in 0..2 {
            let read: ClientMessage = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(read.id, Some(7));
            assert!(matches!(read.request, Request::TermInput { term: 3, .. }));
        }
        assert!(read_frame::<ClientMessage>(&mut reader).unwrap().is_none());
    }

    /// A message from a newer version is recognized as unknown, with its id,
    /// and the next frame reads fine.
    #[test]
    fn unknown_messages_keep_the_stream_alive() {
        #[derive(Serialize)]
        enum NewRequest {
            #[allow(dead_code)]
            Hello { protocol: u32 },
            FromTheFuture { x: u32 },
        }
        #[derive(Serialize)]
        struct NewMessage {
            id: Option<u64>,
            request: NewRequest,
        }
        let mut buf = Vec::new();
        write_frame(&mut buf, &NewMessage { id: Some(9), request: NewRequest::FromTheFuture { x: 1 } }).unwrap();
        write_frame(&mut buf, &ClientMessage { id: Some(10), request: Request::TaskList }).unwrap();
        let mut reader = buf.as_slice();
        match read_message::<ClientMessage, ClientEnvelope>(&mut reader).unwrap() {
            Some(Decoded::Unknown { id }) => assert_eq!(id, Some(9)),
            _ => panic!("should have been unknown"),
        }
        match read_message::<ClientMessage, ClientEnvelope>(&mut reader).unwrap() {
            Some(Decoded::Known(message)) => assert_eq!(message.id, Some(10)),
            _ => panic!("should have been read"),
        }
    }

    #[test]
    fn a_den_link_to_an_agent_or_the_linux_app_is_ours() {
        use std::path::Path;
        assert!(links_to_den(Path::new("/home/u/.local/state/den/agents/den-agent-9-42e1aa2fd03635ea")));
        assert!(links_to_den(Path::new("/home/u/.local/share/den/app/den-agent")));
        assert!(links_to_den(Path::new("/home/u/.local/share/den/app/den")));
        assert!(!links_to_den(Path::new("/usr/bin/den")));
        assert!(!links_to_den(Path::new("/home/u/src/den/target/release/den")));
        assert!(!links_to_den(Path::new("/opt/other/app/den")));
    }
}
