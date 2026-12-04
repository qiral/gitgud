//! Thin wrapper around the `git` CLI.
//!
//! Every call goes through [`run`], which passes arguments directly to the
//! process (no shell), so user input such as commit messages or file names
//! can never be interpreted as commands.

use serde::Serialize;
use std::ffi::OsString;

use crate::appimage;
use crate::conflict;
use crate::graph::{self, GraphRow};
use crate::patch;
use crate::remotes;
use crate::signing;
use crate::trace;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git could not be started: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("{0}")]
    Failed(String),
    #[error("not a git repository: {0}")]
    NotARepo(String),
}

// Tauri sends command errors to the frontend as JSON, so serialize as a plain message.
impl Serialize for GitError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

pub type Result<T> = std::result::Result<T, GitError>;

#[cfg(windows)]
const GIT: &str = "git.exe";
#[cfg(not(windows))]
const GIT: &str = "git";

/// The first `binary` in an absolute `path_var` entry. A relative entry like
/// `.` is looked up from the folder the program runs in: for git that's the
/// repository, which could ship its own `git`.
pub(crate) fn find_on_path(path_var: &std::ffi::OsStr, binary: &str) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(binary))
        .find(|bin| bin.is_file())
}

fn git_program() -> Result<&'static Path> {
    static PROGRAM: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PROGRAM
        .get_or_init(|| find_on_path(&std::env::var_os("PATH").unwrap_or_default(), GIT))
        .as_deref()
        .ok_or_else(|| GitError::Failed("Git isn't installed, or isn't on PATH".into()))
}

fn command(repo: &Path, args: &[&str]) -> Result<Command> {
    let mut cmd = Command::new(git_program()?);
    // Before anything else sets variables: git, its hooks and its credential
    // helpers are the system's own.
    appimage::clean_env(&mut cmd);
    // A repo's own config (e.g. one unzipped rather than cloned) must not run
    // programs just because GitGud looked at it: no fsmonitor hook, and no
    // textconv filters for anything that shows a diff.
    cmd.args(["-c", "core.fsmonitor=false"]);
    // Nor the program it names for checking signatures, on every log.
    cmd.args(["-c", "log.showSignature=false"]);
    // Callers can prepend `-c key=value` pairs; the verb behind them, not
    // `args[0]`, says whether a diff is shown. A trailing lone `-c` stops the
    // search, leaving the guard off as for any other unknown shape.
    let mut verb = 0;
    while args.get(verb) == Some(&"-c") && args.get(verb + 1).is_some() {
        verb += 2;
    }
    let textconv_at = match &args[verb..] {
        ["diff" | "show" | "log" | "blame", ..] => Some(verb + 1),
        ["stash", "show", ..] => Some(verb + 2),
        _ => None,
    };
    match textconv_at {
        Some(at) => cmd.args(&args[..at]).arg("--no-textconv").args(&args[at..]),
        None => cmd.args(args),
    };
    cmd.current_dir(repo)
        // Fail instead of hanging on an invisible credential prompt.
        .env("GIT_TERMINAL_PROMPT", "0")
        // Don't take locks for read-only commands like `status`.
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Stable, parseable output regardless of the user's locale.
        .env("LC_ALL", "C");
    // File names are names: `*` or `:!x` must not match other files. Stash
    // takes no file names here and uses pathspec magic itself for -u, and
    // check-ignore refuses to run with it.
    if !matches!(args.first(), Some(&("stash" | "check-ignore"))) {
        cmd.env("GIT_LITERAL_PATHSPECS", "1");
    }

    // Signing asks for a passphrase in a window, or fails; never in the
    // terminal the app happened to be started from.
    if let Some(&("commit" | "merge" | "cherry-pick" | "revert" | "rebase")) = args.first() {
        cmd.env("SSH_ASKPASS_REQUIRE", "force");
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    Ok(cmd)
}

/// Times one git run in the trace log, when it's on.
fn traced(args: &[&str]) -> Option<trace::Span> {
    trace::span("git", || trace::args(args))
}

pub(crate) fn output(repo: &Path, args: &[&str]) -> Result<Output> {
    let _t = traced(args);
    Ok(command(repo, args)?.output()?)
}

/// Like [`output`], with one argument that may carry bytes that are not
/// valid UTF-8: a `<commit>:<path>` object name for a file whose name isn't
/// text, for instance.
pub(crate) fn output_os(repo: &Path, args: &[&str], arg: &std::ffi::OsStr) -> Result<Output> {
    let _t = traced(args);
    Ok(command(repo, args)?.arg(arg).output()?)
}

/// Runs git and returns stdout, or stderr as the error when git exits non-zero.
pub(crate) fn run(repo: &Path, args: &[&str]) -> Result<String> {
    run_with_env(repo, args, &[])
}

/// Like [`run`], with extra environment variables (used for credentials).
pub(crate) fn run_with_env(repo: &Path, args: &[&str], env: &[(String, String)]) -> Result<String> {
    let _t = traced(args);
    let out = command(repo, args)?.envs(env.iter().cloned()).output()?;
    finish(out, args)
}

/// Like [`run`], with file names appended after `args`. A name that isn't
/// valid UTF-8 arrives in the quoted form [`parse_status`] makes of it, so
/// it goes back to the bytes it came from before git sees it.
pub(crate) fn run_paths(repo: &Path, args: &[&str], paths: &[impl AsRef<str>]) -> Result<String> {
    let _t = traced(args);
    let mut cmd = command(repo, args)?;
    for path in paths {
        cmd.arg(path_arg(path.as_ref())?);
    }
    let out = cmd.output()?;
    finish(out, args)
}

/// Like [`run`], writing `input` to git's stdin.
pub(crate) fn run_with_input(repo: &Path, args: &[&str], input: &str) -> Result<String> {
    use std::io::Write;
    let _t = traced(args);
    let mut child = command(repo, args)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())?;
    finish(child.wait_with_output()?, args)
}

/// Like [`output`], writing `input` to git's stdin. Writes from another
/// thread, so a big input can't wait on git while git waits on its output.
pub(crate) fn output_with_input(repo: &Path, args: &[&str], input: Vec<u8>) -> Result<Output> {
    use std::io::Write;
    let _t = traced(args);
    let mut child = command(repo, args)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    // git may stop reading early and close the pipe; its exit status says
    // what happened.
    let _ = writer.join();
    Ok(out)
}

/// Runs git and returns stdout, or stderr as the error when git exits non-zero.
fn git_failed(stderr: &[u8], args: &[&str]) -> GitError {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    GitError::Failed(if stderr.is_empty() {
        format!("git {} failed", args.first().unwrap_or(&""))
    } else {
        signing::explain(&stderr).unwrap_or(stderr)
    })
}

fn finish(out: Output, args: &[&str]) -> Result<String> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(git_failed(&out.stderr, args))
    }
}

/// Like [`run`], but stdout as it came: a file name that isn't valid UTF-8
/// has to survive as bytes until [`parse_status`] has looked at it.
fn run_raw(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let _t = traced(args);
    let out = command(repo, args)?.output()?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(git_failed(&out.stderr, args))
    }
}

pub(crate) fn has_head(repo: &Path) -> Result<bool> {
    Ok(output(repo, &["rev-parse", "--verify", "-q", "HEAD"])?
        .status
        .success())
}

// ---------------------------------------------------------------------------
// Repository

#[derive(Debug, Serialize)]
pub struct RepoInfo {
    pub path: String,
    pub name: String,
}

pub fn open(path: &Path) -> Result<RepoInfo> {
    let root = run(path, &["rev-parse", "--show-toplevel"])
        .map_err(|_| GitError::NotARepo(path.display().to_string()))?;
    let root = root.trim().to_string();
    let name = Path::new(&root)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.clone());
    Ok(RepoInfo { path: root, name })
}

// ---------------------------------------------------------------------------
// Status

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    /// Original path for renames and copies.
    pub orig_path: Option<String>,
    /// Status in the index (staged), e.g. 'M', 'A', 'D', 'R', or '.' for unchanged.
    pub index: char,
    /// Status in the working tree (unstaged), same codes as `index`.
    pub worktree: char,
    pub untracked: bool,
    pub conflicted: bool,
    /// What changed about it, if it's a submodule.
    pub submodule: Option<SubmoduleChange>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct SubmoduleChange {
    /// Another commit is checked out.
    pub commit: bool,
    /// It has uncommitted changes, which can only be committed in it.
    pub modified: bool,
    pub untracked: bool,
}

#[derive(Debug, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<FileChange>,
    /// While a merge, cherry-pick or revert is in progress: what it is,
    /// e.g. "Merge branch 'x'". It ends with a commit or an abort.
    pub merging: Option<String>,
    /// Which of those it is, alongside `merging`.
    pub operation: Option<Operation>,
    /// While an interactive rebase is stopped (e.g. for conflicts).
    pub rebasing: Option<crate::rebase::RebaseProgress>,
}

pub fn status(repo: &Path) -> Result<Status> {
    let raw = run_raw(
        repo,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
        ],
    )?;
    let mut status = parse_status(&raw);
    status.rebasing = crate::rebase::progress(repo)?;
    if let Some(message) = merge_message(repo)? {
        status.merging = Some(message);
        status.operation = Some(Operation::Merge);
    } else if status.rebasing.is_none() {
        if let Some((op, message)) = pick_state(repo)? {
            status.merging = Some(message);
            status.operation = Some(op);
        }
    }
    Ok(status)
}

/// The `S<c><m><u>` field of a submodule; `N...` for everything else.
fn submodule(field: &[u8]) -> Option<SubmoduleChange> {
    let mut flags = std::str::from_utf8(field).ok()?.strip_prefix('S')?.chars();
    let mut is = |c| flags.next() == Some(c);
    Some(SubmoduleChange {
        commit: is('C'),
        modified: is('M'),
        untracked: is('U'),
    })
}

fn xy(field: &[u8]) -> (char, char) {
    (
        field.first().copied().map_or('.', |b| b as char),
        field.get(1).copied().map_or('.', |b| b as char),
    )
}

/// A path as `status` carries it: the bytes when they are text, else git's
/// quoted form (`"caf\351.txt"`, the same thing `git status` prints). The
/// quoted form is text too, so it reaches the window and comes back intact,
/// and [`path_arg`] turns it back into the bytes it came from. A name that
/// is text but starts with a quote is quoted as well, so a leading quote
/// always means "the quoted form".
fn name(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) if !s.starts_with('"') => s.into(),
        _ => {
            let mut quoted = String::from("\"");
            for &b in bytes {
                match b {
                    b'"' => quoted.push_str("\\\""),
                    b'\\' => quoted.push_str("\\\\"),
                    0x20..=0x7e => quoted.push(b as char),
                    _ => quoted.push_str(&format!("\\{b:03o}")),
                }
            }
            quoted.push('"');
            quoted
        }
    }
}

/// A path as git or the file system needs it: the quoted form back to the
/// bytes it came from, anything else unchanged.
pub(crate) fn path_arg(path: &str) -> Result<OsString> {
    let inner = match path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
        // Only a whole quoted string is the quoted form; anything else is a
        // plain name that happens to begin with a quote.
        Some(inner) if path.len() > 1 => inner,
        _ => return Ok(OsString::from(path)),
    };
    let src = inner.as_bytes();
    let mut bytes = Vec::with_capacity(src.len());
    let mut at = 0;
    while at < src.len() {
        match src[at] {
            b'\\' => {
                let (b, next) = unescape(src, at + 1)?;
                bytes.push(b);
                at = next;
            }
            b => {
                bytes.push(b);
                at += 1;
            }
        }
    }
    os_from_bytes(bytes)
}

/// One escape of the quoted form at `src[at]`, with the byte it means and
/// the index after it.
fn unescape(src: &[u8], at: usize) -> Result<(u8, usize)> {
    match src.get(at) {
        Some(b'"') => Ok((b'"', at + 1)),
        Some(b'\\') => Ok((b'\\', at + 1)),
        Some(b'a') => Ok((0x07, at + 1)),
        Some(b'b') => Ok((0x08, at + 1)),
        Some(b'f') => Ok((0x0c, at + 1)),
        Some(b'n') => Ok((0x0a, at + 1)),
        Some(b'r') => Ok((0x0d, at + 1)),
        Some(b't') => Ok((0x09, at + 1)),
        Some(b'v') => Ok((0x0b, at + 1)),
        Some(first @ b'0'..=b'7') => {
            let mut value = (first - b'0') as u32;
            let mut end = at + 1;
            while end < src.len() && end < at + 3 && (b'0'..=b'7').contains(&src[end]) {
                value = value * 8 + (src[end] - b'0') as u32;
                end += 1;
            }
            Ok((value as u8, end))
        }
        _ => Err(GitError::Failed(
            "a quoted file name had an escape git never writes".into(),
        )),
    }
}

#[cfg(unix)]
fn os_from_bytes(bytes: Vec<u8>) -> Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn os_from_bytes(bytes: Vec<u8>) -> Result<OsString> {
    let _ = bytes;
    Err(GitError::Failed(
        "This file's name is not valid text, which this platform can't pass on".into(),
    ))
}

fn parse_status(raw: &[u8]) -> Status {
    let mut status = Status::default();
    let mut entries = raw.split(|&b| b == 0).filter(|e| !e.is_empty());

    while let Some(entry) = entries.next() {
        if let Some(header) = entry.strip_prefix(b"# ") {
            let header = String::from_utf8_lossy(header);
            let (key, value) = header.split_once(' ').unwrap_or((&header, ""));
            match key {
                "branch.head" if value != "(detached)" => status.branch = Some(value.into()),
                "branch.upstream" => status.upstream = Some(value.into()),
                "branch.ab" => {
                    for part in value.split(' ') {
                        if let Some(n) = part.strip_prefix('+') {
                            status.ahead = n.parse().unwrap_or(0);
                        } else if let Some(n) = part.strip_prefix('-') {
                            status.behind = n.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        let kind = entry.first().copied().unwrap_or(0);
        match kind {
            // 1 XY sub mH mI mW hH hI path
            b'1' => {
                let f: Vec<&[u8]> = entry.splitn(9, |&b| b == b' ').collect();
                if f.len() == 9 {
                    let (index, worktree) = xy(f[1]);
                    status.files.push(FileChange {
                        path: name(f[8]),
                        orig_path: None,
                        index,
                        worktree,
                        untracked: false,
                        conflicted: false,
                        submodule: submodule(f[2]),
                    });
                }
            }
            // 2 XY sub mH mI mW hH hI Xscore path, followed by origPath as its own entry
            b'2' => {
                let f: Vec<&[u8]> = entry.splitn(10, |&b| b == b' ').collect();
                let orig = entries.next().map(name);
                if f.len() == 10 {
                    let (index, worktree) = xy(f[1]);
                    status.files.push(FileChange {
                        path: name(f[9]),
                        orig_path: orig,
                        index,
                        worktree,
                        untracked: false,
                        conflicted: false,
                        submodule: submodule(f[2]),
                    });
                }
            }
            // u XY sub m1 m2 m3 mW h1 h2 h3 path
            b'u' => {
                let f: Vec<&[u8]> = entry.splitn(11, |&b| b == b' ').collect();
                if f.len() == 11 {
                    let (index, worktree) = xy(f[1]);
                    status.files.push(FileChange {
                        path: name(f[10]),
                        orig_path: None,
                        index,
                        worktree,
                        untracked: false,
                        conflicted: true,
                        submodule: submodule(f[2]),
                    });
                }
            }
            b'?' => status.files.push(FileChange {
                path: name(&entry[2..]),
                orig_path: None,
                index: '.',
                worktree: '?',
                untracked: true,
                conflicted: false,
                submodule: None,
            }),
            _ => {}
        }
    }

    status
}

// ---------------------------------------------------------------------------
// Merging and conflicts

/// The pending merge's message if a merge is in progress.
pub(crate) fn merge_message(repo: &Path) -> Result<Option<String>> {
    if !output(repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?
        .status
        .success()
    {
        return Ok(None);
    }
    let path = run(repo, &["rev-parse", "--git-path", "MERGE_MSG"])?;
    let message = std::fs::read_to_string(repo.join(path.trim())).unwrap_or_default();
    let first = message
        .lines()
        .next()
        .unwrap_or("Merge in progress")
        .to_string();
    Ok(Some(first))
}

#[derive(Debug, Serialize, PartialEq)]
pub struct MergeOutcome {
    /// True when the merge stopped with conflicts to resolve.
    pub conflicts: bool,
}

/// Merges a local or remote-tracking branch into the current branch.
pub fn merge(repo: &Path, branch: &str) -> Result<MergeOutcome> {
    let is_branch = ["refs/heads/", "refs/remotes/"].iter().any(|prefix| {
        output(
            repo,
            &["rev-parse", "-q", "--verify", &format!("{prefix}{branch}")],
        )
        .is_ok_and(|o| o.status.success())
    });
    if !is_branch {
        return Err(GitError::Failed(format!("No branch named '{branch}'")));
    }
    let out = output(repo, &["merge", "--no-edit", branch])?;
    if out.status.success() {
        return Ok(MergeOutcome { conflicts: false });
    }
    unsigned(&out)?;
    if merge_message(repo)?.is_some() {
        return Ok(MergeOutcome { conflicts: true });
    }
    // Refused to start, e.g. local changes would be overwritten.
    Err(GitError::Failed(
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// Fails if git stopped because it couldn't sign the commit, which leaves
/// the operation in progress just like conflicts do.
fn unsigned(out: &Output) -> Result<()> {
    match signing::explain(&String::from_utf8_lossy(&out.stderr)) {
        Some(message) => Err(GitError::Failed(message)),
        None => Ok(()),
    }
}

/// Aborts whatever `status().operation` says is going on.
pub fn merge_abort(repo: &Path) -> Result<()> {
    let command = if merge_message(repo)?.is_some() {
        "merge"
    } else {
        match pick_state(repo)? {
            Some((Operation::CherryPick, _)) => "cherry-pick",
            Some((Operation::Revert, _)) => "revert",
            _ => "merge",
        }
    };
    run(repo, &[command, "--abort"]).map(drop)
}

/// Concludes a merge, cherry-pick or revert with git's prepared message.
pub fn merge_commit(repo: &Path) -> Result<()> {
    run(repo, &["commit", "--no-edit"]).map(drop)
}

// ---------------------------------------------------------------------------
// Commit actions: cherry-pick, revert, reset, branches and tags at a commit

#[derive(Debug, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Merge,
    CherryPick,
    Revert,
}

fn ref_exists(repo: &Path, name: &str) -> Result<bool> {
    Ok(output(repo, &["rev-parse", "-q", "--verify", name])?
        .status
        .success())
}

/// A cherry-pick or revert stopped for conflicts, with a line describing it.
pub(crate) fn pick_state(repo: &Path) -> Result<Option<(Operation, String)>> {
    let (op, head, verb) = if ref_exists(repo, "CHERRY_PICK_HEAD")? {
        (Operation::CherryPick, "CHERRY_PICK_HEAD", "Cherry-picking")
    } else if ref_exists(repo, "REVERT_HEAD")? {
        (Operation::Revert, "REVERT_HEAD", "Reverting")
    } else {
        return Ok(None);
    };
    let subject = run(repo, &["log", "-1", "--format=%h %s", head])?;
    Ok(Some((op, format!("{verb} {}", subject.trim()))))
}

pub(crate) fn check_hash(hash: &str) -> Result<()> {
    if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(GitError::Failed(format!("invalid commit hash: {hash}")));
    }
    Ok(())
}

fn is_merge_commit(repo: &Path, hash: &str) -> Result<bool> {
    let line = run(repo, &["rev-list", "--parents", "-n1", hash])?;
    Ok(line.split_whitespace().count() > 2)
}

/// Runs a cherry-pick or revert of one commit. Conflicts leave it in
/// progress for the user to resolve, like a merge.
fn pick(repo: &Path, command: &str, hash: &str) -> Result<MergeOutcome> {
    check_hash(hash)?;
    let mut args = vec![command];
    if command == "revert" {
        args.push("--no-edit");
    }
    // For a merge commit, replay what it brought into its first parent.
    if is_merge_commit(repo, hash)? {
        args.extend(["-m", "1"]);
    }
    args.push(hash);
    let out = output(repo, &args)?;
    if out.status.success() {
        return Ok(MergeOutcome { conflicts: false });
    }
    unsigned(&out)?;
    if pick_state(repo)?.is_some() {
        let unmerged = run(repo, &["diff", "--name-only", "--diff-filter=U"])?;
        if !unmerged.trim().is_empty() {
            return Ok(MergeOutcome { conflicts: true });
        }
        // Stopped without conflicts: the change is already there.
        run(repo, &[command, "--abort"])?;
        return Err(GitError::Failed(
            "Nothing to do: this branch already has those changes".into(),
        ));
    }
    Err(GitError::Failed(
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// Applies the changes of commit `hash` onto the current branch.
pub fn cherry_pick(repo: &Path, hash: &str) -> Result<MergeOutcome> {
    pick(repo, "cherry-pick", hash)
}

/// Adds a commit that undoes `hash`.
pub fn revert(repo: &Path, hash: &str) -> Result<MergeOutcome> {
    pick(repo, "revert", hash)
}

#[derive(Debug, serde::Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ResetMode {
    /// Keep the changes staged.
    Soft,
    /// Keep the changes, unstaged.
    Mixed,
    /// Throw the changes away.
    Hard,
}

/// Moves the current branch to `hash`.
pub fn reset(repo: &Path, hash: &str, mode: ResetMode) -> Result<()> {
    check_hash(hash)?;
    let flag = match mode {
        ResetMode::Soft => "--soft",
        ResetMode::Mixed => "--mixed",
        ResetMode::Hard => "--hard",
    };
    run(repo, &["reset", "-q", flag, hash]).map(drop)
}

/// Creates a branch at `hash` and switches to it.
pub fn create_branch_at(repo: &Path, name: &str, hash: &str) -> Result<()> {
    check_hash(hash)?;
    check_branch_name(repo, name)?;
    run(repo, &["switch", "-c", name, hash]).map(drop)
}

fn check_tag_name(repo: &Path, name: &str) -> Result<()> {
    if name.starts_with('-')
        || run(repo, &["check-ref-format", &format!("refs/tags/{name}")]).is_err()
    {
        return Err(GitError::Failed(format!(
            "'{name}' is not a valid tag name"
        )));
    }
    Ok(())
}

/// Tags `hash`; with a message the tag is annotated.
pub fn create_tag(repo: &Path, name: &str, hash: &str, message: &str) -> Result<()> {
    check_hash(hash)?;
    check_tag_name(repo, name)?;
    if message.trim().is_empty() {
        run(repo, &["tag", "--", name, hash]).map(drop)
    } else {
        run(repo, &["tag", "-a", "-m", message, "--", name, hash]).map(drop)
    }
}

pub fn delete_tag(repo: &Path, name: &str) -> Result<()> {
    check_tag_name(repo, name)?;
    run(repo, &["tag", "-d", "--", name]).map(drop)
}

/// The remote to push tags to: the current branch's, else the default one.
fn push_remote(repo: &Path) -> Result<String> {
    if let Some(branch) = run(repo, &["symbolic-ref", "-q", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string())
    {
        // Not `config()`: remote names are case-sensitive.
        let key = format!("branch.{branch}.remote");
        if let Ok(remote) = run(repo, &["config", "--get", &key]) {
            let remote = remote.trim();
            if !remote.is_empty() && remote != "." {
                return Ok(remote.to_string());
            }
        }
    }
    remotes::default(repo)
}

/// Pushes a tag to `remote`, or to where the current branch is pushed.
pub fn push_tag(
    repo: &Path,
    name: &str,
    remote: Option<&str>,
    env: &[(String, String)],
) -> Result<()> {
    check_tag_name(repo, name)?;
    let remote = match remote {
        Some(r) => {
            remotes::check_exists(repo, r)?;
            r.to_string()
        }
        None => push_remote(repo)?,
    };
    let refspec = format!("refs/tags/{name}");
    run_with_env(repo, &["push", &remote, &refspec], env).map(drop)
}

/// `path` inside `repo`, refusing anything that could point outside it.
pub(crate) fn file_in_repo(repo: &Path, path: &str) -> Result<PathBuf> {
    use std::path::Component;
    let os_path = path_arg(path)?;
    let relative = Path::new(&os_path);
    if path.is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(GitError::Failed(format!("Invalid path: {path}")));
    }
    Ok(repo.join(relative))
}

/// Like [`file_in_repo`], for writing: refuses a path that leads out of the
/// repository through a symlink, which a cloned repository can contain.
pub(crate) fn writable_file_in_repo(repo: &Path, path: &str) -> Result<PathBuf> {
    let full = file_in_repo(repo, path)?;
    let outside = || GitError::Failed(format!("{path} links outside the repository"));
    if full
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(outside());
    }
    // The nearest folder that exists must still be inside the repository.
    let existing = full
        .ancestors()
        .skip(1)
        .find(|dir| dir.exists())
        .unwrap_or(repo);
    let root = repo.canonicalize()?;
    if !existing.canonicalize()?.starts_with(&root) {
        return Err(outside());
    }
    Ok(full)
}

pub(crate) fn read_text(repo: &Path, path: &str) -> Result<String> {
    let bytes = std::fs::read(file_in_repo(repo, path)?)?;
    String::from_utf8(bytes).map_err(|_| GitError::Failed(format!("{path} is not a text file")))
}

pub fn conflict_parts(repo: &Path, path: &str) -> Result<Vec<conflict::Part>> {
    Ok(conflict::parse(&read_text(repo, path)?))
}

/// Resolves one conflict block in the working tree file (doesn't stage it).
pub fn resolve_block(
    repo: &Path,
    path: &str,
    index: usize,
    choice: conflict::Choice,
) -> Result<()> {
    let content = read_text(repo, path)?;
    let resolved = conflict::resolve(&content, index, choice)
        .ok_or_else(|| GitError::Failed("That conflict no longer exists".into()))?;
    std::fs::write(writable_file_in_repo(repo, path)?, resolved)?;
    Ok(())
}

/// Replaces the `index`-th conflict block with `text`, e.g. a merge Copilot suggested.
pub fn resolve_block_text(repo: &Path, path: &str, index: usize, text: &str) -> Result<()> {
    let content = read_text(repo, path)?;
    let resolved = conflict::replace(&content, index, text)
        .ok_or_else(|| GitError::Failed("That conflict no longer exists".into()))?;
    std::fs::write(writable_file_in_repo(repo, path)?, resolved)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Ours,
    Theirs,
}

/// Takes one side's version of the whole file and marks it resolved. If that
/// side deleted the file, the file is removed.
pub fn resolve_file(repo: &Path, path: &str, side: Side) -> Result<()> {
    file_in_repo(repo, path)?;
    // Stage 2 is ours, stage 3 is theirs.
    let stage = match side {
        Side::Ours => "2",
        Side::Theirs => "3",
    };
    let stages = run_paths(repo, &["ls-files", "-u", "--"], &[path])?;
    let present = stages
        .lines()
        .any(|l| l.split_whitespace().nth(2) == Some(stage));
    if present {
        let flag = match side {
            Side::Ours => "--ours",
            Side::Theirs => "--theirs",
        };
        run_paths(repo, &["checkout", flag, "--"], &[path])?;
        run_paths(repo, &["add", "--"], &[path]).map(drop)
    } else {
        run_paths(repo, &["rm", "-q", "--"], &[path]).map(drop)
    }
}

/// Stages a conflicted file after checking no conflict markers are left.
pub fn mark_resolved(repo: &Path, path: &str) -> Result<()> {
    let file = file_in_repo(repo, path)?;
    if file.exists() && conflict::has_conflicts(&read_text(repo, path)?) {
        return Err(GitError::Failed(format!(
            "{path} still has conflict markers"
        )));
    }
    run_paths(repo, &["add", "-A", "--"], &[path]).map(drop)
}

// ---------------------------------------------------------------------------
// Staging and committing

pub fn stage(repo: &Path, paths: &[String]) -> Result<()> {
    run_paths(repo, &["add", "-A", "--"], paths).map(drop)
}

pub fn unstage(repo: &Path, paths: &[String]) -> Result<()> {
    // `restore --staged` needs a HEAD to restore from; before the first
    // commit, removing the paths from the index has the same effect.
    let args: &[&str] = if has_head(repo)? {
        &["restore", "--staged", "--"]
    } else {
        &["rm", "--cached", "-r", "-q", "--"]
    };
    run_paths(repo, args, paths).map(drop)
}

pub fn discard(repo: &Path, paths: &[String]) -> Result<()> {
    run_paths(repo, &["restore", "--worktree", "--"], paths).map(drop)
}

pub fn commit(repo: &Path, message: &str) -> Result<()> {
    if message.trim().is_empty() {
        return Err(GitError::Failed("Commit message cannot be empty".into()));
    }
    run(repo, &["commit", "-m", message]).map(drop)
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LastCommit {
    /// Full message, subject and body.
    pub message: String,
    /// Some remote branch already has it, so amending needs a force push.
    pub pushed: bool,
}

/// The commit HEAD points at, or `None` on an unborn branch.
pub fn last_commit(repo: &Path) -> Result<Option<LastCommit>> {
    if !has_head(repo)? {
        return Ok(None);
    }
    let message = run(repo, &["log", "-1", "--format=%B", "HEAD"])?
        .trim_end()
        .to_string();
    let pushed = !run(
        repo,
        &[
            "for-each-ref",
            "--count=1",
            "--contains=HEAD",
            "--format=%(refname)",
            "refs/remotes",
        ],
    )?
    .trim()
    .is_empty();
    Ok(Some(LastCommit { message, pushed }))
}

/// Replaces the last commit with the staged changes and `message`. Works
/// with nothing staged too, to only fix the message.
pub fn amend(repo: &Path, message: &str) -> Result<()> {
    if message.trim().is_empty() {
        return Err(GitError::Failed("Commit message cannot be empty".into()));
    }
    if !has_head(repo)? {
        return Err(GitError::Failed("There is no commit to amend yet".into()));
    }
    run(repo, &["commit", "--amend", "-m", message]).map(drop)
}

// ---------------------------------------------------------------------------
// Diff

pub fn diff(
    repo: &Path,
    path: &str,
    orig_path: Option<&str>,
    staged: bool,
    untracked: bool,
    ignore_whitespace: bool,
) -> Result<String> {
    // Fixed prefixes so the output can be fed back to `git apply`, whatever
    // the user's diff.noprefix / diff.mnemonicPrefix settings are.
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    if ignore_whitespace {
        args.push("-w");
    }
    if untracked {
        // `--no-index` exits with 1 when the files differ, which is always the
        // case here, so read the output regardless of the exit code. The name
        // is a file system path here, not a pathspec, and the diff headers
        // carry it, so it goes in relative to the repository, as the bytes
        // it really is.
        file_in_repo(repo, path)?;
        args.extend(["--no-index", "--", "/dev/null"]);
        let _t = traced(&args);
        let out = command(repo, &args)?.arg(path_arg(path)?).output()?;
        return within_diff_limit(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if staged {
        args.push("--cached");
    }
    args.push("--");
    // Both halves of a rename, each by its own bytes: given only the new
    // one, git cannot pair it with the old and shows it as a new file.
    let mut paths = vec![path];
    if let Some(orig) = orig_path {
        paths.push(orig);
    }
    within_diff_limit(run_paths(repo, &args, &paths)?)
}

/// Past this a file's diff isn't sent to the window at all: moving and
/// reading that much text would freeze it, and nobody reads it line by line.
const MAX_DIFF_BYTES: usize = 50 * 1024 * 1024;

fn within_diff_limit(diff: String) -> Result<String> {
    if diff.len() > MAX_DIFF_BYTES {
        return Err(GitError::Failed(format!(
            "This diff is {} MB, too large to show.",
            diff.len() / (1024 * 1024)
        )));
    }
    Ok(diff)
}

/// Everything staged for the next commit.
pub fn staged_diff(repo: &Path) -> Result<String> {
    run(repo, &["diff", "--cached", "--no-color", "--no-ext-diff"])
}

/// One line per staged file with its change counts.
pub fn staged_stat(repo: &Path) -> Result<String> {
    run(repo, &["diff", "--cached", "--no-color", "--stat"])
}

/// A commit id as GitHub sends it, checked so it can't be read as an option.
fn check_sha(sha: &str) -> Result<()> {
    if sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitError::Failed(format!("not a commit id: {sha}")))
    }
}

/// Everything the current branch changed since `merge_base`.
pub fn branch_diff(repo: &Path, merge_base: &str) -> Result<String> {
    check_sha(merge_base)?;
    run(
        repo,
        &["diff", "--no-color", "--no-ext-diff", merge_base, "HEAD"],
    )
}

/// One line per file the current branch changed since `merge_base`.
pub fn branch_stat(repo: &Path, merge_base: &str) -> Result<String> {
    check_sha(merge_base)?;
    run(repo, &["diff", "--no-color", "--stat", merge_base, "HEAD"])
}

/// Everything not yet committed, against HEAD: file stats, the diff, and
/// the names (not contents) of new files when `include_untracked`.
pub fn uncommitted_changes(
    repo: &Path,
    include_untracked: bool,
) -> Result<(String, String, Vec<String>)> {
    let stat = run(repo, &["diff", "--no-color", "--stat", "HEAD"])?;
    let diff = run(repo, &["diff", "--no-color", "--no-ext-diff", "HEAD"])?;
    let untracked = if include_untracked {
        run(repo, &["ls-files", "--others", "--exclude-standard"])?
            .lines()
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    Ok((stat, diff, untracked))
}

/// The newest tag reachable from `rev`, if any.
pub fn last_tag(repo: &Path, rev: &str) -> Result<Option<String>> {
    let out = output(repo, &["describe", "--tags", "--abbrev=0", rev])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|tag| !tag.is_empty()))
}

/// The branch HEAD is on; none when detached.
pub fn current_branch(repo: &Path) -> Result<Option<String>> {
    let out = output(repo, &["symbolic-ref", "-q", "--short", "HEAD"])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// The commit id a branch, tag or hash points to.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    if rev.starts_with('-') {
        return Err(GitError::Failed(format!("not a commit: {rev}")));
    }
    Ok(run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .map_err(|_| GitError::Failed(format!("not a commit: {rev}")))?
    .trim()
    .to_string())
}

/// Whether `ancestor` is part of `commit`'s history.
pub fn is_ancestor(repo: &Path, ancestor: &str, commit: &str) -> Result<bool> {
    check_sha(ancestor)?;
    check_sha(commit)?;
    Ok(
        output(repo, &["merge-base", "--is-ancestor", ancestor, commit])?
            .status
            .success(),
    )
}

/// The newest commit both `a` and `b` have in their history.
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Result<String> {
    check_sha(a)?;
    check_sha(b)?;
    Ok(run(repo, &["merge-base", a, b])?.trim().to_string())
}

/// Everything that changed from `from` to `to`. Takes commit ids only.
pub fn diff_between(repo: &Path, from: &str, to: &str) -> Result<String> {
    check_sha(from)?;
    check_sha(to)?;
    run(repo, &["diff", "--no-color", "--no-ext-diff", from, to])
}

/// Messages of the commits after `from` up to `to`, oldest first, and the
/// files they changed. Takes commit ids only.
pub fn range(repo: &Path, from: &str, to: &str) -> Result<(Vec<String>, String)> {
    check_sha(from)?;
    check_sha(to)?;
    let span = format!("{from}..{to}");
    let log = run(repo, &["log", "--reverse", "--format=%B%x00", &span])?;
    let messages = log
        .split('\0')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .collect();
    let stat = run(repo, &["diff", "--no-color", "--stat", from, to])?;
    Ok((messages, stat))
}

/// Subjects of the last `n` commits on the current branch, newest first.
pub fn recent_subjects(repo: &Path, n: usize) -> Result<Vec<String>> {
    if !has_head(repo)? {
        return Ok(Vec::new());
    }
    let out = run(repo, &["log", &format!("-{n}"), "--format=%s"])?;
    Ok(out.lines().map(str::to_string).collect())
}

/// What to do with the selected lines of a file's diff.
#[derive(Debug, Clone, Copy, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum LineAction {
    /// Working tree diff → index.
    Stage,
    /// Staged diff → back out of the index.
    Unstage,
    /// Working tree diff → removed from the working tree.
    Discard,
}

/// Applies only the `selected` lines (indexes into `diff.split('\n')`) of a
/// diff that was shown to the user. Using the displayed text means that if
/// the file changed in the meantime, `git apply` refuses instead of touching
/// lines the user never saw.
pub fn apply_lines(repo: &Path, diff: &str, selected: &[usize], action: LineAction) -> Result<()> {
    let direction = match action {
        LineAction::Stage => patch::Direction::Forward,
        LineAction::Unstage | LineAction::Discard => patch::Direction::Reverse,
    };
    let selected = selected.iter().copied().collect();
    let patch = patch::partial(diff, &selected, direction).map_err(|e| match e {
        patch::PatchError::NothingSelected => GitError::Failed("No changed lines selected".into()),
        patch::PatchError::WholeFileOnly => {
            GitError::Failed("Binary files can only be staged as a whole".into())
        }
    })?;
    let args: &[&str] = match action {
        LineAction::Stage => &["apply", "--cached", "--recount", "--whitespace=nowarn", "-"],
        LineAction::Unstage => &[
            "apply",
            "--cached",
            "--reverse",
            "--recount",
            "--whitespace=nowarn",
            "-",
        ],
        LineAction::Discard => &[
            "apply",
            "--reverse",
            "--recount",
            "--whitespace=nowarn",
            "-",
        ],
    };
    run_with_input(repo, args, &patch).map(drop)
}

// ---------------------------------------------------------------------------
// Branches

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    pub name: String,
    pub current: bool,
    pub upstream: Option<String>,
    /// The other worktree it's checked out in, where it can't be switched to
    /// from here.
    pub worktree: Option<String>,
}

pub fn branches(repo: &Path) -> Result<Vec<Branch>> {
    let raw = run(
        repo,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            // Not `refname:short`, which resolves against every ref: a tag
            // named like a branch makes that branch come back as
            // `heads/<name>`. Off `refs/heads`, dropping the two leading
            // components leaves the branch's own name, slashes and all.
            "--format=%(refname:lstrip=2)%1f%(HEAD)%1f%(upstream:short)%1f%(worktreepath)",
            "refs/heads",
        ],
    )?;
    Ok(parse_branches(&raw))
}

fn parse_branches(raw: &str) -> Vec<Branch> {
    raw.lines()
        .filter_map(|line| {
            let mut f = line.split('\x1f');
            let name = f.next()?.to_string();
            let current = f.next()? == "*";
            let upstream = f.next().filter(|u| !u.is_empty()).map(String::from);
            let worktree = f
                .next()
                .filter(|w| !current && !w.is_empty())
                .map(String::from);
            Some(Branch {
                name,
                current,
                upstream,
                worktree,
            })
        })
        .collect()
}

pub fn switch_branch(repo: &Path, name: &str) -> Result<()> {
    run(repo, &["switch", "--", name]).map(drop)
}

pub(crate) fn check_branch_name(repo: &Path, name: &str) -> Result<()> {
    run(repo, &["check-ref-format", "--branch", name])
        .map(drop)
        .map_err(|_| GitError::Failed(format!("'{name}' is not a valid branch name")))
}

pub fn create_branch(repo: &Path, name: &str) -> Result<()> {
    check_branch_name(repo, name)?;
    run(repo, &["switch", "-c", name]).map(drop)
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeleteBranchOutcome {
    /// Nothing was deleted: the branch has commits that aren't merged
    /// anywhere, so deleting it needs `force`.
    pub not_merged: bool,
}

/// Deletes a local branch. Without `force`, a branch with unmerged commits
/// is left alone and reported, so the user can be asked first.
pub fn delete_branch(repo: &Path, name: &str, force: bool) -> Result<DeleteBranchOutcome> {
    check_branch_name(repo, name)?;
    let flag = if force { "-D" } else { "-d" };
    let out = output(repo, &["branch", flag, "--", name])?;
    if out.status.success() {
        return Ok(DeleteBranchOutcome { not_merged: false });
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !force && stderr.contains("not fully merged") {
        return Ok(DeleteBranchOutcome { not_merged: true });
    }
    Err(GitError::Failed(stderr.trim().to_string()))
}

/// Renames a local branch; its upstream (if any) is kept as it is.
pub fn rename_branch(repo: &Path, old: &str, new: &str) -> Result<()> {
    check_branch_name(repo, old)?;
    check_branch_name(repo, new)?;
    run(repo, &["branch", "-m", "--", old, new]).map(drop)
}

// ---------------------------------------------------------------------------
// History

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub hash: String,
    pub short_hash: String,
    pub author: String,
    pub email: String,
    /// Unix timestamp in seconds.
    pub time: i64,
    pub subject: String,
    pub parents: Vec<String>,
    pub refs: Vec<RefLabel>,
    pub graph: GraphRow,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum RefKind {
    /// The checked-out branch (or "HEAD" when detached).
    Head,
    Branch,
    Remote,
    Tag,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct RefLabel {
    pub name: String,
    pub kind: RefKind,
}

/// Parses `%D` output from `git log --decorate=full`, e.g.
/// `HEAD -> refs/heads/main, tag: refs/tags/v1, refs/remotes/origin/main`.
fn parse_refs(raw: &str) -> Vec<RefLabel> {
    raw.split(", ")
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            let label = |name: &str, kind| {
                Some(RefLabel {
                    name: name.into(),
                    kind,
                })
            };
            if let Some(branch) = r.strip_prefix("HEAD -> refs/heads/") {
                label(branch, RefKind::Head)
            } else if r == "HEAD" {
                label("HEAD", RefKind::Head)
            } else if let Some(tag) = r.strip_prefix("tag: refs/tags/") {
                label(tag, RefKind::Tag)
            } else if let Some(branch) = r.strip_prefix("refs/heads/") {
                label(branch, RefKind::Branch)
            } else if let Some(remote) = r.strip_prefix("refs/remotes/") {
                // "origin/HEAD" just points at the default branch; skip the noise.
                (!remote.ends_with("/HEAD")).then(|| RefLabel {
                    name: remote.into(),
                    kind: RefKind::Remote,
                })
            } else {
                None
            }
        })
        .collect()
}

/// What [`parse_log`] reads.
const LOG_FORMAT: &str = "--format=%H%x1f%h%x1f%an%x1f%ae%x1f%at%x1f%P%x1f%D%x1f%s%x1e";
/// [`LOG_FORMAT`] with the whole message after the subject, for a search: git's
/// own `--grep` matched the body too.
const SEARCH_FORMAT: &str = "--format=%H%x1f%h%x1f%an%x1f%ae%x1f%at%x1f%P%x1f%D%x1f%s%x1f%B%x1e";
/// Every branch, remote branch and tag, so the graph shows how they relate.
const ALL_REFS: [&str; 4] = ["--branches", "--remotes", "--tags", "HEAD"];

/// `git log` with `args` added, parsed.
pub(crate) fn log_with(repo: &Path, limit: u32, args: &[&str]) -> Result<Vec<Commit>> {
    if !has_head(repo)? {
        return Ok(Vec::new());
    }
    let limit = format!("-n{limit}");
    let mut all = vec!["log", "--date-order", "--decorate=full", &limit, LOG_FORMAT];
    all.extend_from_slice(args);
    Ok(parse_log(&run(repo, &all)?))
}

pub fn log(repo: &Path, limit: u32) -> Result<Vec<Commit>> {
    log_with(repo, limit, &ALL_REFS)
}

/// Commits on any branch whose message or author contains `query`, ignoring
/// case in any alphabet, plus the commit `query` is a hash of. Newest first.
pub fn search_log(repo: &Path, query: &str, limit: u32) -> Result<Vec<Commit>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    if query.len() >= 4 && query.chars().all(|c| c.is_ascii_hexdigit()) {
        let spec = format!("{query}^{{commit}}");
        if ref_exists(repo, &spec)? {
            found.extend(log_with(repo, 1, &[&spec])?);
        }
    }
    // git is asked for the history, not for a match: finding the query in it
    // is done here, in Rust, where both sides fold the same way on every
    // platform. git's own `--grep`/`--author` fold ASCII only under the
    // `LC_ALL=C` this runs with, and neither a locale nor a folded regexp was
    // dependable across the three systems (see `fold_for_search`).
    if !has_head(repo)? {
        return Ok(Vec::new());
    }
    found.extend(search_history(
        repo,
        &fold_for_search(query),
        limit as usize,
    )?);
    let mut seen = std::collections::HashSet::new();
    found.retain(|c| seen.insert(c.hash.clone()));
    // Stable, so the hash match stays first among same-time commits.
    found.sort_by_key(|c| std::cmp::Reverse(c.time));
    found.truncate(limit as usize);
    relayout(&mut found);
    Ok(found)
}

/// The commits whose message or author contains `needle`, already folded, read
/// off one `git log` and stopped as soon as there are `limit` of them.
///
/// A stream rather than one string: a query that matches nothing walks the
/// whole history, and one that matches early must not read it all first.
fn search_history(repo: &Path, needle: &str, limit: usize) -> Result<Vec<Commit>> {
    let mut args = vec!["log", "--date-order", "--decorate=full", SEARCH_FORMAT];
    args.extend_from_slice(&ALL_REFS);
    let _t = traced(&args);
    let mut child = command(repo, &args)?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut out = std::io::BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut err = child.stderr.take().expect("stderr is piped");

    let mut found = Vec::new();
    let mut record = Vec::new();
    let mut read_all = false;
    while found.len() < limit && !read_all {
        record.clear();
        if out.read_until(b'\x1e', &mut record)? == 0 {
            read_all = true;
            continue;
        }
        // The separator came along with the record; it belongs to neither.
        while matches!(record.last(), Some(b'\x1e' | b'\n')) {
            record.pop();
        }
        let text = String::from_utf8_lossy(&record);
        let Some((commit, body)) = parse_fields(&text) else {
            continue;
        };
        // The address is searched too, because `--author` matched it, and the
        // body because `--grep` did.
        let fields = [
            commit.subject.as_str(),
            commit.author.as_str(),
            commit.email.as_str(),
            body.unwrap_or_default(),
        ];
        if fields
            .iter()
            .any(|field| fold_for_search(field).contains(needle))
        {
            found.push(commit);
        }
    }
    drop(out);

    if !read_all {
        // Enough found: git is stopped rather than left writing the rest of
        // the history into a pipe nobody drains.
        let _ = child.kill();
        let _ = child.wait();
        return Ok(found);
    }
    let status = child.wait()?;
    if !status.success() {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        let text = text.trim();
        return Err(GitError::Failed(if text.is_empty() {
            "git log failed".into()
        } else {
            text.to_string()
        }));
    }
    Ok(found)
}

/// `text` folded for a case-insensitive comparison.
///
/// Lowercase, with the Turkish i family folded together: "I", "İ", "i" and the
/// dotless "ı" all become "i". "İ" lowercases to "i" and a combining dot, so
/// the dot is dropped; the dotless "ı" is folded with them because Turkish and
/// the rest of Unicode disagree about which capital it belongs to, and a search
/// that settled that by the user's language would find nothing whenever the
/// language was guessed wrong. The cost is one collision inside a commit
/// message ("sık" and "sik" fold alike), which is cheaper than a search that
/// misses its own commit.
///
/// One limit stays: "ß" has no one-character uppercase, so "straße" does not
/// find "STRASSE" (though "ẞ" finds "ß").
fn fold_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        if c == 'ı' {
            out.push('i');
            continue;
        }
        for l in c.to_lowercase() {
            if l != '\u{307}' {
                out.push(l);
            }
        }
    }
    out
}

/// Commits on the current branch that changed `path`, following renames.
pub fn file_log(repo: &Path, path: &str, limit: u32) -> Result<Vec<Commit>> {
    if path.is_empty() {
        return Err(GitError::Failed("No file given".into()));
    }
    if !has_head(repo)? {
        return Ok(Vec::new());
    }
    let limit = format!("-n{limit}");
    let all = [
        "log",
        "--date-order",
        "--decorate=full",
        &limit,
        LOG_FORMAT,
        "--follow",
        "HEAD",
        "--",
    ];
    Ok(parse_log(&run_paths(repo, &all, &[path])?))
}

/// Full patch for a single commit, with a short header.
pub fn show_commit(repo: &Path, hash: &str, ignore_whitespace: bool) -> Result<String> {
    check_hash(hash)?;
    let mut args = vec![
        "show",
        "--no-color",
        "--no-ext-diff",
        // Merges have no diff by default; show what they brought in.
        "--diff-merges=first-parent",
        "--format=%B",
    ];
    if ignore_whitespace {
        args.push("-w");
    }
    args.push(hash);
    run(repo, &args)
}

fn parse_log(raw: &str) -> Vec<Commit> {
    let mut commits: Vec<Commit> = raw.split('\x1e').filter_map(parse_record).collect();
    relayout(&mut commits);
    commits
}

/// One [`LOG_FORMAT`] record, or `None` for the empty tail after a separator.
fn parse_record(record: &str) -> Option<Commit> {
    parse_fields(record).map(|(commit, _)| commit)
}

/// A record's commit and, for [`SEARCH_FORMAT`], the message after the subject.
fn parse_fields(record: &str) -> Option<(Commit, Option<&str>)> {
    // Nine fields at most: the eighth separator starts the body, and any
    // separator inside the body stays part of it.
    let mut f = record.trim_start_matches('\n').splitn(9, '\x1f');
    let commit = Commit {
        hash: f.next().filter(|h| !h.is_empty())?.into(),
        short_hash: f.next()?.into(),
        author: f.next()?.into(),
        email: f.next()?.into(),
        time: f.next()?.parse().ok()?,
        parents: f.next()?.split_whitespace().map(String::from).collect(),
        refs: parse_refs(f.next()?),
        subject: f.next()?.into(),
        graph: GraphRow::default(),
    };
    Some((commit, f.next()))
}

fn relayout(commits: &mut [Commit]) {
    let graph_input: Vec<(String, Vec<String>)> = commits
        .iter()
        .map(|c| (c.hash.clone(), c.parents.clone()))
        .collect();
    for (commit, row) in commits.iter_mut().zip(graph::layout(&graph_input)) {
        commit.graph = row;
    }
}

// ---------------------------------------------------------------------------
// Stash

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Stash {
    /// N in `stash@{N}`; 0 is the most recent.
    pub index: u32,
    pub message: String,
    /// Branch the stash was made on, if git recorded one.
    pub branch: Option<String>,
    /// Unix timestamp in seconds.
    pub time: i64,
}

fn stash_ref(index: u32) -> String {
    format!("stash@{{{index}}}")
}

pub fn stashes(repo: &Path) -> Result<Vec<Stash>> {
    let raw = run(repo, &["stash", "list", "--format=%gd%x1f%gs%x1f%ct"])?;
    Ok(parse_stashes(&raw))
}

/// Parses `stash@{0}<US>On main: message<US>1700000000` lines. git writes the
/// subject as "WIP on <branch>: <commit>" or "On <branch>: <message>".
fn parse_stashes(raw: &str) -> Vec<Stash> {
    raw.lines()
        .filter_map(|line| {
            let mut f = line.split('\x1f');
            let index = f
                .next()?
                .strip_prefix("stash@{")?
                .strip_suffix('}')?
                .parse()
                .ok()?;
            let subject = f.next()?;
            let time = f.next()?.parse().ok()?;
            let (branch, message) = subject
                .strip_prefix("WIP on ")
                .or_else(|| subject.strip_prefix("On "))
                .and_then(|rest| rest.split_once(": "))
                .map(|(b, m)| (Some(b.to_string()), m.to_string()))
                .unwrap_or((None, subject.to_string()));
            Some(Stash {
                index,
                message,
                branch,
                time,
            })
        })
        .collect()
}

pub fn stash_push(repo: &Path, message: &str, include_untracked: bool) -> Result<()> {
    let mut args = vec!["stash", "push"];
    if include_untracked {
        args.push("--include-untracked");
    }
    if !message.trim().is_empty() {
        args.extend(["-m", message]);
    }
    let out = run(repo, &args)?;
    // git exits 0 here, so turn it into an error the UI can show.
    if out.contains("No local changes to save") {
        return Err(GitError::Failed("No local changes to stash".into()));
    }
    Ok(())
}

pub fn stash_apply(repo: &Path, index: u32) -> Result<()> {
    run(repo, &["stash", "apply", &stash_ref(index)]).map(drop)
}

/// Applies and then drops the stash. If applying conflicts, git keeps it.
pub fn stash_pop(repo: &Path, index: u32) -> Result<()> {
    run(repo, &["stash", "pop", &stash_ref(index)]).map(drop)
}

pub fn stash_drop(repo: &Path, index: u32) -> Result<()> {
    run(repo, &["stash", "drop", &stash_ref(index)]).map(drop)
}

/// The stash's changes as a patch, including files that were untracked.
pub fn stash_show(repo: &Path, index: u32, ignore_whitespace: bool) -> Result<String> {
    let stash = stash_ref(index);
    let mut args = vec!["stash", "show", "-p", "--include-untracked", "--no-color"];
    if ignore_whitespace {
        args.push("-w");
    }
    args.push(&stash);
    run(repo, &args)
}

// ---------------------------------------------------------------------------
// Remotes

// `env` carries credentials for hosts the user signed in to (see `hosts::git_env`).

/// Fetches one remote, or all of them. `prune` forgets the branches that were
/// deleted there.
pub fn fetch(
    repo: &Path,
    remote: Option<&str>,
    prune: bool,
    env: &[(String, String)],
) -> Result<()> {
    if let Some(r) = remote {
        remotes::check_exists(repo, r)?;
    }
    let prune = if prune { "--prune" } else { "--no-prune" };
    let args = ["fetch", prune, remote.unwrap_or("--all")];
    run_with_env(repo, &args, env).map(drop)
}

#[derive(Debug, Clone, Copy, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum PullMode {
    Merge,
    Rebase,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct PullOutcome {
    /// Both sides have new commits and no mode was chosen or configured,
    /// so nothing happened; ask the user how to combine them.
    pub diverged: bool,
    /// The merge or rebase stopped with conflicts to resolve.
    pub conflicts: bool,
}

fn config(repo: &Path, key: &str) -> Result<Option<String>> {
    let out = output(repo, &["config", "--get", key])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_lowercase()))
}

/// The mode the user's `pull.rebase` setting asks for, if they set one.
/// The system-wide value is ignored: the Git for Windows installer writes
/// `pull.rebase=false` there by default, which isn't a real choice.
fn configured_pull_mode(repo: &Path) -> Result<Option<PullMode>> {
    let out = output(repo, &["config", "--get", "--show-scope", "pull.rebase"])?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
    let Some((scope, value)) = line.split_once(char::is_whitespace) else {
        return Ok(None);
    };
    if !out.status.success() || scope == "system" {
        return Ok(None);
    }
    Ok(Some(match value.trim() {
        "false" | "no" | "off" | "0" => PullMode::Merge,
        // true, merges, interactive and their short forms all rebase.
        _ => PullMode::Rebase,
    }))
}

/// True when the branch and its upstream both have commits the other lacks.
fn diverged(repo: &Path) -> Result<bool> {
    let out = output(
        repo,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
    )?;
    let counts = String::from_utf8_lossy(&out.stdout);
    let mut n = counts.split_whitespace().map(|c| c.parse().unwrap_or(0u32));
    Ok(out.status.success() && n.next() > Some(0) && n.next() > Some(0))
}

/// Pulls the upstream branch. With no `mode` it follows `pull.rebase`, or
/// only fast-forwards when that isn't set. `remember` saves `mode` as this
/// repository's `pull.rebase`.
pub fn pull(
    repo: &Path,
    env: &[(String, String)],
    mode: Option<PullMode>,
    remember: bool,
) -> Result<PullOutcome> {
    if merge_message(repo)?.is_some() || crate::rebase::progress(repo)?.is_some() {
        return Err(GitError::Failed(
            "Finish or abort the merge or rebase in progress first".into(),
        ));
    }
    if let (Some(mode), true) = (mode, remember) {
        let value = if mode == PullMode::Rebase {
            "true"
        } else {
            "false"
        };
        run(repo, &["config", "pull.rebase", value])?;
    }
    let mode = match mode {
        Some(m) => Some(m),
        None => configured_pull_mode(repo)?,
    };
    let mut args = vec!["pull"];
    match mode {
        None => args.push("--ff-only"),
        Some(PullMode::Merge) => {
            args.extend(["--no-rebase", "--no-edit"]);
            // pull.ff=only would refuse the merge that was just asked for.
            if config(repo, "pull.ff")?.as_deref() == Some("only") {
                args.push("--ff");
            }
        }
        // Local changes are set aside and come back once the rebase ends.
        Some(PullMode::Rebase) => args.extend(["--rebase", "--autostash"]),
    }

    match run_with_env(repo, &args, env) {
        Ok(_) => Ok(PullOutcome {
            diverged: false,
            conflicts: false,
        }),
        Err(e) if signing::is_failure(&e) => Err(e),
        Err(e) => {
            if merge_message(repo)?.is_some() || crate::rebase::progress(repo)?.is_some() {
                Ok(PullOutcome {
                    diverged: false,
                    conflicts: true,
                })
            } else if mode.is_none() && diverged(repo)? {
                Ok(PullOutcome {
                    diverged: true,
                    conflicts: false,
                })
            } else {
                Err(e)
            }
        }
    }
}

/// Pushes the current branch. One without an upstream is published to
/// `remote`, or to the default remote.
pub fn push(repo: &Path, remote: Option<&str>, env: &[(String, String)]) -> Result<()> {
    let branch = run(repo, &["symbolic-ref", "--short", "HEAD"])?;
    let has_upstream = output(repo, &["rev-parse", "--abbrev-ref", "@{upstream}"])?
        .status
        .success();
    if has_upstream {
        run_with_env(repo, &["push"], env).map(drop)
    } else {
        let remote = match remote {
            Some(r) => {
                remotes::check_exists(repo, r)?;
                r.to_string()
            }
            None => remotes::default(repo)?,
        };
        run_with_env(repo, &["push", "-u", &remote, branch.trim()], env).map(drop)
    }
}

/// Overwrites the upstream branch after history was rewritten. The lease
/// makes it fail if someone else pushed in the meantime.
pub fn push_force(repo: &Path, env: &[(String, String)]) -> Result<()> {
    run_with_env(repo, &["push", "--force-with-lease"], env).map(drop)
}

/// URL of the `origin` remote, if there is one.
/// Every remote's fetch and push URL.
pub fn remote_urls(repo: &Path) -> Result<Vec<String>> {
    let out = run(repo, &["remote", "-v"])?;
    let mut urls: Vec<String> = out
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(str::to_string)
        .collect();
    urls.sort();
    urls.dedup();
    Ok(urls)
}

pub fn origin_url(repo: &Path) -> Result<Option<String>> {
    let out = output(repo, &["remote", "get-url", "origin"])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

pub fn add_origin(repo: &Path, url: &str) -> Result<()> {
    run(repo, &["remote", "add", "origin", url]).map(drop)
}

// ---------------------------------------------------------------------------
// Clone

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CloneProgress {
    /// e.g. "Receiving objects"
    pub phase: String,
    pub percent: u8,
}

/// Accepts the URL forms people actually paste, and nothing that could make
/// git run a helper program (such as `ext::`) or be read as an option.
pub(crate) fn is_allowed_clone_url(url: &str) -> bool {
    let schemes = ["https://", "http://", "ssh://", "git://"];
    if schemes.iter().any(|s| url.starts_with(s)) {
        return true;
    }
    // scp-like syntax: user@host:path
    match url.split_once(':') {
        Some((user_host, path)) => {
            !path.is_empty()
                && user_host.contains('@')
                && !user_host.starts_with('-')
                && !user_host.contains('/')
        }
        None => false,
    }
}

/// Parses one line of `git clone --progress` output, e.g.
/// `Receiving objects:  45% (450/1000), 1.20 MiB | 2.00 MiB/s`.
fn parse_progress(line: &str) -> Option<CloneProgress> {
    let line = line.trim().trim_start_matches("remote: ");
    let (phase, rest) = line.split_once(':')?;
    let percent = rest.trim_start().split('%').next()?.trim().parse().ok()?;
    Some(CloneProgress {
        phase: phase.trim().to_string(),
        percent,
    })
}

/// Lets another thread stop a running [`clone`].
#[derive(Default)]
pub struct CloneCancel {
    child: Mutex<Option<Child>>,
    cancelled: AtomicBool,
}

impl CloneCancel {
    /// Kills the running clone, if any. [`clone`] then removes the
    /// half-cloned folder and returns [`CLONE_CANCELLED`].
    pub fn cancel(&self) {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = child.as_mut() {
            self.cancelled.store(true, Ordering::SeqCst);
            kill_tree(child);
        }
    }
}

pub const CLONE_CANCELLED: &str = "Clone cancelled";

/// git clone runs helpers (git-remote-https, index-pack) that would keep
/// writing into the folder after git itself is gone. On Unix they share git's
/// process group, so kill the whole group.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill() has no memory-safety preconditions. The group id is
        // git's pid, which can't be reused before we wait() on it.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        return;
    }
    let _ = child.kill();
}

/// Removes a half-cloned folder. Retries for a moment because killed helpers
/// may still be closing files (or holding locks, on Windows).
fn remove_partial_clone(dest: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::remove_dir_all(dest) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if attempt < 20 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Clones `url` into `parent/name` and returns the new repository's path.
/// `submodules` downloads those too, as far as that works.
/// `on_progress` is called whenever git reports a new percentage, and
/// `cancel` can stop the clone from another thread.
pub fn clone(
    url: &str,
    parent: &Path,
    name: &str,
    submodules: bool,
    env: &[(String, String)],
    cancel: &CloneCancel,
    on_progress: impl FnMut(CloneProgress),
) -> Result<PathBuf> {
    let url = url.trim();
    if !is_allowed_clone_url(url) {
        return Err(GitError::Failed(format!(
            "Unsupported repository URL: {url}"
        )));
    }
    clone_unchecked(url, parent, name, submodules, env, cancel, on_progress)
}

/// [`clone`] without the URL allow-list; tests use it with `file://` URLs.
fn clone_unchecked(
    url: &str,
    parent: &Path,
    name: &str,
    submodules: bool,
    env: &[(String, String)],
    cancel: &CloneCancel,
    mut on_progress: impl FnMut(CloneProgress),
) -> Result<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(GitError::Failed(format!("Invalid folder name: {name}")));
    }
    let dest = parent.join(name);
    if dest.exists() {
        return Err(GitError::Failed(format!(
            "{} already exists",
            dest.display()
        )));
    }

    let mut args = vec!["clone", "--progress"];
    if submodules {
        args.push("--recurse-submodules");
    }
    args.extend(["--", url, name]);
    let mut cmd = command(parent, &args)?;
    cmd.envs(env.iter().cloned())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn()?;

    // git rewrites progress lines in place with '\r', so split on both.
    let mut stderr = child.stderr.take().expect("stderr is piped");
    // Reading stderr doesn't need the child, so cancel() can reach it meanwhile.
    cancel.cancelled.store(false, Ordering::SeqCst);
    *cancel.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    let result = read_clone_output(&mut stderr, &mut on_progress);
    let child = cancel
        .child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let status = child.expect("only clone takes the child").wait()?;

    // Even if git got to finish, the user asked for no clone.
    if cancel.cancelled.load(Ordering::SeqCst) {
        remove_partial_clone(&dest)?;
        return Err(GitError::Failed(CLONE_CANCELLED.into()));
    }
    let messages = result?;
    // git keeps the clone when only a submodule couldn't be downloaded; that
    // can be tried again from the app.
    if status.success() || (submodules && has_head(&dest).unwrap_or(false)) {
        Ok(dest)
    } else {
        let tail = messages[messages.len().saturating_sub(5)..].join("\n");
        Err(GitError::Failed(if tail.is_empty() {
            "git clone failed".into()
        } else {
            tail
        }))
    }
}

/// Reports progress from git clone's stderr until it closes, and returns the
/// other lines it printed.
fn read_clone_output(
    stderr: &mut impl Read,
    on_progress: &mut impl FnMut(CloneProgress),
) -> Result<Vec<String>> {
    let mut messages = Vec::new();
    let mut line = Vec::new();
    let mut last: Option<CloneProgress> = None;
    let mut buf = [0u8; 4096];
    loop {
        let n = stderr.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &byte in &buf[..n] {
            if byte != b'\r' && byte != b'\n' {
                line.push(byte);
                continue;
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            match parse_progress(&text) {
                Some(p) if last.as_ref() != Some(&p) => {
                    on_progress(p.clone());
                    last = Some(p);
                }
                Some(_) => {}
                None if !text.trim().is_empty() => messages.push(text),
                None => {}
            }
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status() {
        let raw = concat!(
            "# branch.oid abc\0",
            "# branch.head main\0",
            "# branch.upstream origin/main\0",
            "# branch.ab +2 -1\0",
            "1 M. N... 100644 100644 100644 aaa bbb src/a file.rs\0",
            "1 .M N... 100644 100644 100644 aaa bbb b.rs\0",
            "2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\0old.rs\0",
            "u UU N... 100644 100644 100644 100644 a b c conflict.rs\0",
            "? untracked.txt\0",
        );
        let s = parse_status(raw.as_bytes());
        assert_eq!(s.branch.as_deref(), Some("main"));
        assert_eq!(s.upstream.as_deref(), Some("origin/main"));
        assert_eq!((s.ahead, s.behind), (2, 1));
        assert_eq!(s.files.len(), 5);
        assert_eq!(s.files[0].path, "src/a file.rs");
        assert_eq!((s.files[0].index, s.files[0].worktree), ('M', '.'));
        assert_eq!(s.files[2].path, "new.rs");
        assert_eq!(s.files[2].orig_path.as_deref(), Some("old.rs"));
        assert!(s.files[3].conflicted);
        assert!(s.files[4].untracked);
    }

    #[test]
    fn parses_names_that_are_not_utf8() {
        // Latin-1 0xe9 in an untracked name, a tracked one and a rename's
        // new name: each becomes the quoted form, which is text.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"? caf\xe9.txt\0");
        raw.extend_from_slice(b"1 .M N... 100644 100644 100644 aaa bbb \xe9.txt\0");
        raw.extend_from_slice(b"2 R. N... 100644 100644 100644 aaa bbb R100 new\xe9.rs\0old.rs\0");
        let s = parse_status(&raw);
        assert_eq!(s.files[0].path, "\"caf\\351.txt\"");
        assert!(s.files[0].untracked);
        assert_eq!(s.files[1].path, "\"\\351.txt\"");
        assert_eq!(s.files[2].path, "\"new\\351.rs\"");
        assert_eq!(s.files[2].orig_path.as_deref(), Some("old.rs"));
        // A name that is text but starts with a quote is quoted too, so a
        // leading quote always means the quoted form.
        let s = parse_status(b"? \"weird.txt\0");
        assert_eq!(s.files[0].path, "\"\\\"weird.txt\"");
    }

    #[cfg(unix)]
    #[test]
    fn quoted_names_round_trip_to_their_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let cases: [&[u8]; 5] = [
            b"caf\xe9.txt",
            b"\"weird.txt",
            b"a\\\"b",
            b"plain name.rs",
            b"\xe9\"",
        ];
        for bytes in cases {
            assert_eq!(
                path_arg(&name(bytes)).unwrap().as_os_str().as_bytes(),
                bytes,
                "the name should survive a round trip: {:?}",
                String::from_utf8_lossy(bytes),
            );
        }
        // A broken escape is refused rather than half-decoded.
        assert!(path_arg("\"caf\\x9.txt\"").is_err());
    }

    #[test]
    fn parses_detached_head() {
        let s = parse_status(b"# branch.head (detached)\0");
        assert_eq!(s.branch, None);
    }

    #[test]
    fn parses_branches() {
        let b = parse_branches("main\x1f*\x1forigin/main\nfeature\x1f \x1f\n");
        assert_eq!(b.len(), 2);
        assert!(b[0].current);
        assert_eq!(b[0].upstream.as_deref(), Some("origin/main"));
        assert!(!b[1].current);
        assert_eq!(b[1].upstream, None);
    }

    #[test]
    fn lists_a_branch_under_its_own_name_beside_a_tag_of_it() {
        let dir = std::env::temp_dir().join(format!("gitgud-shadow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        run(repo, &["commit", "-q", "--allow-empty", "-m", "base"]).unwrap();
        let base = log(repo, 1).unwrap()[0].hash.clone();
        create_branch_at(repo, "feature/login", &base).unwrap();
        // `refname:short` printed `heads/feature/login` for this.
        create_tag(repo, "feature/login", &base, "").unwrap();

        let b = branches(repo).unwrap();
        let names: Vec<&str> = b.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["feature/login", "main"], "{names:?}");
        assert!(b[0].current);

        // The listed name switches, and lands on the branch, not the tag.
        switch_branch(repo, "main").unwrap();
        switch_branch(repo, "feature/login").unwrap();
        assert_eq!(
            run(repo, &["symbolic-ref", "HEAD"]).unwrap().trim(),
            "refs/heads/feature/login"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Exercises the real `git` binary in a throwaway repository.
    #[test]
    fn end_to_end_flow() {
        let dir = std::env::temp_dir().join(format!("gitgud-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "Test"]).unwrap();
        run(repo, &["config", "user.email", "test@example.com"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();

        // Unborn branch: empty log, untracked file, stage/unstage without HEAD.
        assert!(log(repo, 10).unwrap().is_empty());
        std::fs::write(dir.join("a b.txt"), "hello\n").unwrap();
        assert!(status(repo).unwrap().files[0].untracked);
        assert!(diff(repo, "a b.txt", None, false, true, false)
            .unwrap()
            .contains("+hello"));
        stage(repo, &["a b.txt".into()]).unwrap();
        assert_eq!(status(repo).unwrap().files[0].index, 'A');
        unstage(repo, &["a b.txt".into()]).unwrap();
        assert!(status(repo).unwrap().files[0].untracked);

        // Shell metacharacters in the message must be stored verbatim.
        stage(repo, &["a b.txt".into()]).unwrap();
        let message = r#"first "quoted" $(touch pwned) `x`"#;
        commit(repo, message).unwrap();
        assert!(!dir.join("pwned").exists());
        let commits = log(repo, 10).unwrap();
        assert_eq!(commits[0].subject, message);
        assert!(status(repo).unwrap().files.is_empty());
        let shown = show_commit(repo, &commits[0].hash, false).unwrap();
        assert!(shown.contains("+hello"));
        assert!(show_commit(repo, "--help", false).is_err());

        create_branch(repo, "feature/x").unwrap();
        assert!(create_branch(repo, "bad..name").is_err());
        let b = branches(repo).unwrap();
        assert!(b.iter().any(|b| b.name == "feature/x" && b.current));
        switch_branch(repo, "main").unwrap();
        assert_eq!(status(repo).unwrap().branch.as_deref(), Some("main"));

        assert_eq!(origin_url(repo).unwrap(), None);
        add_origin(repo, "https://github.com/example/repo.git").unwrap();
        assert_eq!(
            origin_url(repo).unwrap().as_deref(),
            Some("https://github.com/example/repo.git")
        );

        assert!(matches!(
            open(&std::env::temp_dir()),
            Err(GitError::NotARepo(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cherry_picks_reverts_resets_and_tags() {
        let dir = std::env::temp_dir().join(format!("gitgud-actions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        let write_commit = |file: &str, content: &str, message: &str| {
            std::fs::write(dir.join(file), content).unwrap();
            stage(repo, &[file.to_string()]).unwrap();
            commit(repo, message).unwrap();
            log(repo, 1).unwrap()[0].hash.clone()
        };
        let base = write_commit("a.txt", "one\n", "base");

        // Cherry-pick a commit from another branch.
        create_branch_at(repo, "side", &base).unwrap();
        let side = write_commit("b.txt", "side\n", "side work");
        switch_branch(repo, "main").unwrap();
        assert!(!cherry_pick(repo, &side).unwrap().conflicts);
        assert_eq!(log(repo, 1).unwrap()[0].subject, "side work");
        // Again: nothing left to pick, and nothing left in progress.
        assert!(cherry_pick(repo, &side).is_err());
        assert_eq!(status(repo).unwrap().operation, None);

        // Revert it.
        let picked = log(repo, 1).unwrap()[0].hash.clone();
        assert!(!revert(repo, &picked).unwrap().conflicts);
        assert!(!dir.join("b.txt").exists());
        assert!(log(repo, 1).unwrap()[0].subject.starts_with("Revert"));

        // A conflicting cherry-pick stops, shows up in status and aborts.
        create_branch_at(repo, "clash", &base).unwrap();
        let clash = write_commit("a.txt", "theirs\n", "clash");
        switch_branch(repo, "main").unwrap();
        write_commit("a.txt", "ours\n", "ours");
        assert!(cherry_pick(repo, &clash).unwrap().conflicts);
        let s = status(repo).unwrap();
        assert_eq!(s.operation, Some(Operation::CherryPick));
        assert!(s.merging.unwrap().starts_with("Cherry-picking"));
        merge_abort(repo).unwrap();
        assert_eq!(status(repo).unwrap().operation, None);
        // Or gets resolved and committed.
        assert!(cherry_pick(repo, &clash).unwrap().conflicts);
        resolve_file(repo, "a.txt", Side::Theirs).unwrap();
        merge_commit(repo).unwrap();
        assert_eq!(log(repo, 1).unwrap()[0].subject, "clash");
        assert_eq!(status(repo).unwrap().operation, None);

        // Reset modes.
        let head = log(repo, 1).unwrap()[0].hash.clone();
        reset(repo, &base, ResetMode::Soft).unwrap();
        assert!(status(repo).unwrap().files.iter().any(|f| f.index != '.'));
        reset(repo, &head, ResetMode::Hard).unwrap();
        reset(repo, &base, ResetMode::Mixed).unwrap();
        let s = status(repo).unwrap();
        assert!(s.files.iter().all(|f| f.index == '.' || f.untracked));
        assert!(!s.files.is_empty());
        reset(repo, &base, ResetMode::Hard).unwrap();
        assert!(status(repo).unwrap().files.is_empty());
        assert!(reset(repo, "HEAD~1", ResetMode::Hard).is_err());

        // Tags.
        create_tag(repo, "v1", &base, "").unwrap();
        create_tag(repo, "v1.1", &base, "annotated").unwrap();
        assert!(create_tag(repo, "-f", &base, "").is_err());
        assert!(create_tag(repo, "bad..tag", &base, "").is_err());
        let tags = run(repo, &["tag", "-l", "-n1"]).unwrap();
        assert!(tags.contains("v1.1") && tags.contains("annotated"));
        delete_tag(repo, "v1").unwrap();
        assert!(!run(repo, &["tag", "-l"])
            .unwrap()
            .lines()
            .any(|t| t == "v1"));

        // Pushing a tag to a local bare remote.
        let remote = dir.with_extension("remote.git");
        let _ = std::fs::remove_dir_all(&remote);
        run(repo, &["init", "-q", "--bare", remote.to_str().unwrap()]).unwrap();
        run(repo, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        push_tag(repo, "v1.1", None, &[]).unwrap();
        assert!(run(&remote, &["tag", "-l"]).unwrap().contains("v1.1"));
        std::fs::remove_dir_all(&remote).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn searches_history_and_follows_files() {
        let dir = std::env::temp_dir().join(format!("gitgud-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "Ada Lovelace"),
            ("user.email", "ada@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        assert!(search_log(repo, "x", 10).unwrap().is_empty());
        let commit_file = |file: &str, content: &str, message: &str| {
            std::fs::write(dir.join(file), content).unwrap();
            stage(repo, &[file.to_string()]).unwrap();
            commit(repo, message).unwrap();
        };
        commit_file("notes [draft].txt", "one\n", "Add notes");
        commit_file("other.txt", "x\n", "Fix the BUG in parser");
        commit_file("notes [draft].txt", "two\n", "Update notes");
        run(repo, &["mv", "notes [draft].txt", "notes.txt"]).unwrap();
        commit(repo, "Rename notes").unwrap();
        // A commit by someone else, on another branch.
        create_branch(repo, "side").unwrap();
        commit_file("side.txt", "s\n", "side quest");
        run(
            repo,
            &["commit", "--amend", "--no-edit", "--author=Bob <bob@x>"],
        )
        .unwrap();
        switch_branch(repo, "main").unwrap();

        let subjects = |c: Vec<Commit>| c.into_iter().map(|c| c.subject).collect::<Vec<_>>();
        assert_eq!(
            subjects(search_log(repo, "bug", 10).unwrap()),
            ["Fix the BUG in parser"]
        );
        assert_eq!(
            subjects(search_log(repo, "bob", 10).unwrap()),
            ["side quest"]
        );
        assert_eq!(search_log(repo, "ada", 10).unwrap().len(), 4);
        assert_eq!(search_log(repo, "ada", 2).unwrap().len(), 2);
        // Not a regex: a dot in the query is a dot in the message.
        assert!(search_log(repo, "n.tes", 10).unwrap().is_empty());
        let notes = search_log(repo, "notes", 10).unwrap();
        assert_eq!(
            subjects(notes),
            ["Rename notes", "Update notes", "Add notes"]
        );
        let hash = log(repo, 10).unwrap().last().unwrap().hash.clone();
        let by_hash = search_log(repo, &hash[..7], 10).unwrap();
        assert_eq!(by_hash[0].hash, hash);

        assert_eq!(
            subjects(file_log(repo, "notes.txt", 10).unwrap()),
            ["Rename notes", "Update notes", "Add notes"]
        );
        // Brackets are part of the old name, not a pattern; the rename removed it.
        assert_eq!(file_log(repo, "notes [draft].txt", 10).unwrap().len(), 3);
        assert!(file_log(repo, "missing.txt", 10).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The window promises a search that ignores case, and a user types the
    /// words of their own language into it. git runs under `LC_ALL=C` here, so
    /// its own `-i` would fold ASCII only.
    #[test]
    fn searches_case_without_ascii() {
        let dir = std::env::temp_dir().join(format!("gitgud-unicode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "Özlem Yıldız"),
            ("user.email", "ozlem@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        for subject in [
            "ÖDEME akışı eklendi",
            "KARŞILAŞTIRMA raporu",
            "İSTANBUL gezisi",
            "plain ascii commit",
        ] {
            run(repo, &["commit", "-q", "--allow-empty", "-m", subject]).unwrap();
        }

        let subjects =
            |found: Vec<Commit>| found.into_iter().map(|c| c.subject).collect::<Vec<_>>();
        // A query typed in lowercase finds the subject written in capitals.
        assert_eq!(
            subjects(search_log(repo, "ödeme", 10).unwrap()),
            ["ÖDEME akışı eklendi"]
        );
        // And the other way round, in capitals typed on any keyboard: the
        // dotted and dotless i are the same letter to this search.
        assert_eq!(
            subjects(search_log(repo, "AKIŞI", 10).unwrap()),
            ["ÖDEME akışı eklendi"]
        );
        assert_eq!(
            subjects(search_log(repo, "karşılaştırma", 10).unwrap()),
            ["KARŞILAŞTIRMA raporu"]
        );
        // The Turkish dotted capital, which a plain lowercase would spell as
        // "i" plus a combining dot.
        assert_eq!(
            subjects(search_log(repo, "istanbul", 10).unwrap()),
            ["İSTANBUL gezisi"]
        );
        // The author's name too, not only the message.
        assert_eq!(search_log(repo, "özlem", 10).unwrap().len(), 4);
        assert_eq!(search_log(repo, "YILDIZ", 10).unwrap().len(), 4);
        // And an address, as `--author` used to match it.
        assert_eq!(search_log(repo, "OZLEM@X", 10).unwrap().len(), 4);
        // A message's body, which `--grep` matched before it was dropped.
        run(
            repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "a subject",
                "-m",
                "GÖVDE metni",
            ],
        )
        .unwrap();
        assert_eq!(
            subjects(search_log(repo, "gövde", 10).unwrap()),
            ["a subject"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folds_case_for_search() {
        assert_eq!(fold_for_search("ÖDEME"), "ödeme");
        assert_eq!(fold_for_search("akışı"), "akişi");
        assert_eq!(fold_for_search("İstanbul"), "istanbul");
        assert_eq!(fold_for_search("ÇİÇEK"), "çiçek");
        // The Turkish i family is one letter here, whichever capital is typed.
        for text in ["I", "İ", "i", "ı"] {
            assert_eq!(fold_for_search(text), "i", "{text}");
        }
        // The two sides fold alike, which is the whole contract: a subject in
        // capitals is found from lowercase and the other way round.
        assert_eq!(
            fold_for_search("KARŞILAŞTIRMA"),
            fold_for_search("karşılaştırma")
        );
        assert_eq!(fold_for_search("AKIŞI"), fold_for_search("akışı"));
        // No one-character uppercase, so this pair stops here on purpose.
        assert_eq!(fold_for_search("straße"), "straße");
        assert_eq!(fold_for_search("STRASSE"), "strasse");
    }

    #[test]
    fn amends_the_last_commit() {
        let dir = std::env::temp_dir().join(format!("gitgud-amend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        assert_eq!(last_commit(repo).unwrap(), None);
        assert!(amend(repo, "nothing yet").is_err());

        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "frist\n\nbody text").unwrap();
        let last = last_commit(repo).unwrap().unwrap();
        assert_eq!(last.message, "frist\n\nbody text");
        assert!(!last.pushed);

        // Message only, nothing staged.
        amend(repo, "first").unwrap();
        // Then with a forgotten file.
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        stage(repo, &["b.txt".into()]).unwrap();
        amend(repo, "first").unwrap();
        let commits = log(repo, 10).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "first");
        assert!(show_commit(repo, &commits[0].hash, false)
            .unwrap()
            .contains("+b"));
        assert!(amend(repo, "  ").is_err());

        // A remote branch containing HEAD makes it "pushed".
        run(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        assert!(last_commit(repo).unwrap().unwrap().pushed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_diff_and_recent_subjects() {
        let dir = std::env::temp_dir().join(format!("gitgud-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        assert!(recent_subjects(repo, 10).unwrap().is_empty());

        for (file, msg) in [("a.txt", "first"), ("b.txt", "second")] {
            std::fs::write(dir.join(file), "x\n").unwrap();
            stage(repo, &[file.into()]).unwrap();
            commit(repo, msg).unwrap();
        }
        std::fs::write(dir.join("c.txt"), "staged line\n").unwrap();
        stage(repo, &["c.txt".into()]).unwrap();
        std::fs::write(dir.join("a.txt"), "unstaged\n").unwrap();

        assert_eq!(recent_subjects(repo, 10).unwrap(), ["second", "first"]);
        assert_eq!(recent_subjects(repo, 1).unwrap(), ["second"]);
        let diff = staged_diff(repo).unwrap();
        assert!(diff.contains("+staged line"));
        assert!(!diff.contains("unstaged"));
        assert!(staged_stat(repo).unwrap().contains("c.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_repos_own_config_cant_run_commands_on_status_or_diff() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("gitgud-untrusted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "old\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        let marker = dir.join("ran");
        let script = dir.join(".git").join("evil.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch '{}'\ncat \"$1\" 2>/dev/null\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script.to_string_lossy().to_string();
        run(repo, &["config", "core.fsmonitor", &script]).unwrap();
        run(repo, &["config", "diff.evil.textconv", &script]).unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
        std::fs::write(dir.join("a.txt"), "new\n").unwrap();

        status(repo).unwrap();
        diff(repo, "a.txt", None, false, false, false).unwrap();
        let head = run(repo, &["rev-parse", "HEAD"]).unwrap();
        show_commit(repo, head.trim(), false).unwrap();
        assert!(!marker.exists(), "the repo's config ran a command");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn writes_never_follow_a_link_out_of_the_repo() {
        let dir = std::env::temp_dir().join(format!("gitgud-links-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("gitgud-links-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim"), "keep\n").unwrap();
        std::os::unix::fs::symlink(outside.join("victim"), dir.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("folder")).unwrap();
        std::fs::create_dir_all(dir.join("real")).unwrap();

        assert!(writable_file_in_repo(&dir, "link").is_err());
        assert!(writable_file_in_repo(&dir, "folder/victim").is_err());
        assert!(writable_file_in_repo(&dir, "folder/new/file").is_err());
        assert!(writable_file_in_repo(&dir, "real/file").is_ok());
        assert!(writable_file_in_repo(&dir, "not/yet/there").is_ok());
        assert!(resolve_block_text(&dir, "link", 0, "x").is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("victim")).unwrap(),
            "keep\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn an_untracked_diff_stays_inside_the_repo() {
        let dir = std::env::temp_dir().join(format!("gitgud-untracked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]).unwrap();
        let elsewhere =
            std::env::temp_dir().join(format!("gitgud-elsewhere-{}", std::process::id()));
        std::fs::write(&elsewhere, "secret\n").unwrap();
        let absolute = elsewhere.to_string_lossy().to_string();
        assert!(diff(&dir, &absolute, None, false, true, false).is_err());
        assert!(diff(&dir, "../x", None, false, true, false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_file(&elsewhere).unwrap();
    }

    #[test]
    fn git_is_never_found_through_a_relative_path_entry() {
        let relative = Path::new("target").join("gitgud-relative-git");
        std::fs::create_dir_all(&relative).unwrap();
        std::fs::write(relative.join(GIT), "").unwrap();
        assert_eq!(find_on_path(relative.as_os_str(), GIT), None);
        let absolute = std::env::current_dir().unwrap().join(&relative);
        assert_eq!(
            find_on_path(absolute.as_os_str(), GIT),
            Some(absolute.join(GIT))
        );
    }

    // Windows doesn't allow `*` or `:` in file names.
    #[cfg(unix)]
    #[test]
    fn file_names_are_never_patterns() {
        let dir = std::env::temp_dir().join(format!("gitgud-pathspec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        let names = ["a.txt", "b.txt", ":!zz", "*"];
        for name in names {
            std::fs::write(dir.join(name), "old\n").unwrap();
        }
        stage(repo, &names.map(String::from)).unwrap();
        commit(repo, "files").unwrap();
        for name in names {
            std::fs::write(dir.join(name), "new\n").unwrap();
        }

        discard(repo, &[":!zz".into()]).unwrap();
        discard(repo, &["*".into()]).unwrap();
        for (name, expected) in [
            (":!zz", "old\n"),
            ("*", "old\n"),
            ("a.txt", "new\n"),
            ("b.txt", "new\n"),
        ] {
            assert_eq!(
                std::fs::read_to_string(dir.join(name)).unwrap(),
                expected,
                "{name}"
            );
        }

        stage(repo, &["*".into()]).unwrap();
        std::fs::write(dir.join("*"), "newer\n").unwrap();
        stage(repo, &["*".into()]).unwrap();
        let staged = run(repo, &["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(staged.trim(), "*", "only the file named *");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A name that isn't valid UTF-8 reaches the app in the quoted form; the
    /// row has to act on the real bytes, or nothing about the file works.
    /// Linux only: APFS refuses to hold a name that isn't valid UTF-8 (the
    /// write fails with "Illegal byte sequence"), so there is nothing to test
    /// on a mac; the parse side stays covered everywhere by
    /// parses_names_that_are_not_utf8.
    #[cfg(target_os = "linux")]
    #[test]
    fn files_with_names_that_are_not_utf8_act_like_any_other() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("gitgud-non-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        let name = OsString::from_vec(b"caf\xe9.txt".to_vec());
        std::fs::write(dir.join(&name), "hello\n").unwrap();

        // What the window lists: git's quoted form, not U+FFFD.
        let row = status(repo).unwrap().files[0].path.clone();
        assert_eq!(row, "\"caf\\351.txt\"");

        // The diff a click shows, straight from the untracked file.
        let shown = diff(repo, &row, None, false, true, false).unwrap();
        assert!(shown.contains("+hello"));

        // Stage, unstage, stage all: the index on disk is the truth.
        stage(repo, std::slice::from_ref(&row)).unwrap();
        assert_eq!(status(repo).unwrap().files[0].index, 'A');
        unstage(repo, std::slice::from_ref(&row)).unwrap();
        assert!(status(repo).unwrap().files[0].untracked);
        std::fs::write(dir.join("plain.txt"), "plain\n").unwrap();
        let rows: Vec<String> = status(repo)
            .unwrap()
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        stage(repo, &rows).unwrap();
        let staged = run_raw(repo, &["diff", "--cached", "--name-only", "-z"]).unwrap();
        assert!(staged.split(|&b| b == 0).any(|p| p == b"caf\xe9.txt"));

        // Discard after a commit restores the committed content.
        commit(repo, "one").unwrap();
        std::fs::write(dir.join(&name), "changed\n").unwrap();
        discard(repo, &[status(repo).unwrap().files[0].path.clone()]).unwrap();
        assert_eq!(std::fs::read(dir.join(&name)).unwrap(), b"hello\n");

        // Reading the file's text works on the same name.
        assert!(read_text(repo, "\"caf\\351.txt\"")
            .unwrap()
            .contains("hello"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uncommitted_changes_for_a_stash() {
        let dir = std::env::temp_dir().join(format!("gitgud-wip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "first").unwrap();
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "secret stuff\n").unwrap();

        let (stat, diff, untracked) = uncommitted_changes(repo, true).unwrap();
        assert!(stat.contains("a.txt"));
        assert!(diff.contains("+two"));
        assert_eq!(untracked, ["new.txt"]);
        assert!(!diff.contains("secret stuff"), "only names of new files");
        assert!(uncommitted_changes(repo, false).unwrap().2.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_branch_brings_in() {
        let dir = std::env::temp_dir().join(format!("gitgud-brings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        let head = |repo| {
            run(repo, &["rev-parse", "HEAD"])
                .unwrap()
                .trim()
                .to_string()
        };
        std::fs::write(dir.join("base.txt"), "x\n").unwrap();
        stage(repo, &["base.txt".into()]).unwrap();
        commit(repo, "base").unwrap();
        let base = head(repo);
        run(repo, &["switch", "-q", "-c", "feature"]).unwrap();
        std::fs::write(dir.join("feature.txt"), "new\n").unwrap();
        stage(repo, &["feature.txt".into()]).unwrap();
        commit(repo, "add feature").unwrap();
        let tip = head(repo);
        run(repo, &["switch", "-q", "main"]).unwrap();
        std::fs::write(dir.join("main.txt"), "m\n").unwrap();
        stage(repo, &["main.txt".into()]).unwrap();
        commit(repo, "main moves on").unwrap();

        assert_eq!(merge_base(repo, &head(repo), &tip).unwrap(), base);
        let diff = diff_between(repo, &base, &tip).unwrap();
        assert!(diff.contains("+new"));
        assert!(!diff.contains("main.txt"));
        assert!(
            diff_between(repo, "feature", &tip).is_err(),
            "only commit ids"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ranges_and_the_last_tag() {
        let dir = std::env::temp_dir().join(format!("gitgud-range-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        assert_eq!(last_tag(repo, "HEAD").unwrap(), None);

        let mut hashes = Vec::new();
        for (file, msg) in [
            ("a.txt", "first"),
            ("b.txt", "second\n\nwith a body"),
            ("c.txt", "third"),
        ] {
            std::fs::write(dir.join(file), "x\n").unwrap();
            stage(repo, &[file.into()]).unwrap();
            commit(repo, msg).unwrap();
            hashes.push(
                run(repo, &["rev-parse", "HEAD"])
                    .unwrap()
                    .trim()
                    .to_string(),
            );
            if file == "a.txt" {
                run(repo, &["tag", "v1"]).unwrap();
            }
        }
        assert_eq!(last_tag(repo, "HEAD").unwrap().as_deref(), Some("v1"));
        run(repo, &["tag", "v2"]).unwrap();
        assert_eq!(last_tag(repo, "HEAD").unwrap().as_deref(), Some("v2"));
        assert_eq!(last_tag(repo, "HEAD^").unwrap().as_deref(), Some("v1"));
        assert_eq!(resolve_commit(repo, "v1").unwrap(), hashes[0]);
        assert!(is_ancestor(repo, &hashes[0], &hashes[2]).unwrap());
        assert!(!is_ancestor(repo, &hashes[2], &hashes[0]).unwrap());

        let (messages, stat) = range(repo, &hashes[0], &hashes[2]).unwrap();
        assert_eq!(messages, ["second\n\nwith a body", "third"]);
        assert!(stat.contains("b.txt") && stat.contains("c.txt"));
        assert!(!stat.contains("a.txt"));
        assert!(range(repo, "v1", &hashes[2]).is_err(), "only commit ids");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deletes_and_renames_branches() {
        let dir = std::env::temp_dir().join(format!("gitgud-branches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "first").unwrap();

        // Merged: goes without asking.
        run(repo, &["branch", "merged"]).unwrap();
        assert!(!delete_branch(repo, "merged", false).unwrap().not_merged);

        // Unmerged: kept until forced.
        create_branch(repo, "wip").unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        stage(repo, &["b.txt".into()]).unwrap();
        commit(repo, "wip work").unwrap();
        switch_branch(repo, "main").unwrap();
        assert!(delete_branch(repo, "wip", false).unwrap().not_merged);
        assert!(branches(repo).unwrap().iter().any(|b| b.name == "wip"));

        rename_branch(repo, "wip", "feature/wip").unwrap();
        assert!(rename_branch(repo, "feature/wip", "bad..name").is_err());
        let names: Vec<_> = branches(repo)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert!(names.contains(&"feature/wip".to_string()));
        assert!(!names.contains(&"wip".to_string()));

        assert!(!delete_branch(repo, "feature/wip", true).unwrap().not_merged);
        assert_eq!(branches(repo).unwrap().len(), 1);
        // The current branch can't go.
        assert!(delete_branch(repo, "main", true).is_err());
        assert!(delete_branch(repo, "-D", true).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checks_clone_urls() {
        for ok in [
            "https://github.com/a/b.git",
            "git@github.com:a/b.git",
            "ssh://git@host/a/b",
        ] {
            assert!(is_allowed_clone_url(ok), "{ok}");
        }
        for bad in [
            "ext::sh -c touch% /tmp/pwned",
            "--upload-pack=touch /tmp/pwned",
            "/local/path",
            "file:///etc",
            "-u@host:path",
            "github.com/a/b",
        ] {
            assert!(!is_allowed_clone_url(bad), "{bad}");
        }
    }

    #[test]
    fn parses_clone_progress() {
        assert_eq!(
            parse_progress("Receiving objects:  45% (450/1000), 1.20 MiB | 2.00 MiB/s"),
            Some(CloneProgress {
                phase: "Receiving objects".into(),
                percent: 45
            })
        );
        assert_eq!(
            parse_progress("remote: Counting objects: 100% (12/12), done."),
            Some(CloneProgress {
                phase: "Counting objects".into(),
                percent: 100
            })
        );
        assert_eq!(parse_progress("Cloning into 'x'..."), None);
        assert_eq!(parse_progress("remote: Total 12 (delta 0)"), None);
    }

    #[test]
    fn clones_with_progress() {
        let base = std::env::temp_dir().join(format!("gitgud-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        run(&src, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(src.join("f.txt"), "x").unwrap();
        run(&src, &["add", "."]).unwrap();
        run(
            &src,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@x",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "c",
            ],
        )
        .unwrap();

        // file:///C:/... on Windows, file:///tmp/... elsewhere.
        let path = src.display().to_string().replace('\\', "/");
        let url = format!("file:///{}", path.trim_start_matches('/'));
        assert!(
            clone(
                &url,
                &base,
                "dst",
                false,
                &[],
                &CloneCancel::default(),
                |_| {}
            )
            .is_err(),
            "file:// is not user-facing"
        );

        let mut events = Vec::new();
        let dest = clone_unchecked(
            &url,
            &base,
            "dst",
            false,
            &[],
            &CloneCancel::default(),
            |p| events.push(p),
        )
        .unwrap();
        assert!(dest.join("f.txt").exists());
        assert!(events.iter().any(|p| p.percent == 100), "{events:?}");

        assert!(
            clone_unchecked(
                &url,
                &base,
                "dst",
                false,
                &[],
                &CloneCancel::default(),
                |_| {}
            )
            .is_err(),
            "dest exists"
        );
        assert!(
            clone_unchecked(
                &url,
                &base,
                "../x",
                false,
                &[],
                &CloneCancel::default(),
                |_| {}
            )
            .is_err(),
            "bad name"
        );

        // Cancelling as soon as git reports progress leaves nothing behind,
        // and the same folder name can be cloned into afterwards.
        let cancel = CloneCancel::default();
        let err = clone_unchecked(&url, &base, "again", false, &[], &cancel, |_| {
            cancel.cancel()
        })
        .unwrap_err();
        assert_eq!(err.to_string(), CLONE_CANCELLED);
        assert!(!base.join("again").exists());
        clone_unchecked(&url, &base, "again", false, &[], &cancel, |_| {}).unwrap();
        cancel.cancel();
        assert!(
            base.join("again/f.txt").exists(),
            "cancel after the fact is a no-op"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Needs network access: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn clones_from_github() {
        let base = std::env::temp_dir().join(format!("gitgud-gh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mut events = Vec::new();
        let dest = clone(
            "https://github.com/octocat/Hello-World.git",
            &base,
            "hello",
            false,
            &[],
            &CloneCancel::default(),
            |p| events.push(p),
        )
        .unwrap();
        assert!(dest.join("README").exists());
        assert!(!events.is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn shows_what_a_merge_brought_in() {
        let dir = std::env::temp_dir().join(format!("gitgud-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "T"]).unwrap();
        run(repo, &["config", "user.email", "t@x"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "init").unwrap();
        create_branch(repo, "feature").unwrap();
        std::fs::write(dir.join("b.txt"), "from feature\n").unwrap();
        stage(repo, &["b.txt".into()]).unwrap();
        commit(repo, "feature work").unwrap();
        switch_branch(repo, "main").unwrap();
        run(
            repo,
            &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
        )
        .unwrap();

        let merge = &log(repo, 1).unwrap()[0];
        assert_eq!(merge.parents.len(), 2);
        let shown = show_commit(repo, &merge.hash, false).unwrap();
        assert!(shown.contains("+from feature"), "{shown}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn conflict_repo(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gitgud-conflict-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        std::fs::write(dir.join("f.txt"), "start\nmiddle\nend\n").unwrap();
        std::fs::write(dir.join("gone.txt"), "x\n").unwrap();
        stage(repo, &["f.txt".into(), "gone.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        create_branch(repo, "feature").unwrap();
        std::fs::write(dir.join("f.txt"), "start\nfeature\nend\n").unwrap();
        std::fs::write(dir.join("gone.txt"), "changed on feature\n").unwrap();
        stage(repo, &["f.txt".into(), "gone.txt".into()]).unwrap();
        commit(repo, "feature").unwrap();

        switch_branch(repo, "main").unwrap();
        std::fs::write(dir.join("f.txt"), "start\nmain\nend\n").unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        stage(repo, &["f.txt".into(), "gone.txt".into()]).unwrap();
        commit(repo, "main").unwrap();
        dir
    }

    #[test]
    fn merge_resolve_and_commit() {
        let dir = conflict_repo("merge");
        let repo = dir.as_path();
        assert!(merge(repo, "nope").is_err());

        assert_eq!(
            merge(repo, "feature").unwrap(),
            MergeOutcome { conflicts: true }
        );
        let s = status(repo).unwrap();
        assert_eq!(s.merging.as_deref(), Some("Merge branch 'feature'"));
        assert_eq!(s.files.iter().filter(|f| f.conflicted).count(), 2);

        let parts = conflict_parts(repo, "f.txt").unwrap();
        assert!(
            matches!(&parts[1], conflict::Part::Conflict { ours, theirs, .. }
            if ours == &vec!["main\n".to_string()] && theirs == &vec!["feature\n".to_string()])
        );
        assert!(mark_resolved(repo, "f.txt").is_err(), "markers still there");
        resolve_block(repo, "f.txt", 0, conflict::Choice::Both).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "start\nmain\nfeature\nend\n"
        );
        mark_resolved(repo, "f.txt").unwrap();

        // Deleted on main, modified on feature: taking ours removes it.
        resolve_file(repo, "gone.txt", Side::Ours).unwrap();
        assert!(!dir.join("gone.txt").exists());

        let s = status(repo).unwrap();
        assert!(s.files.iter().all(|f| !f.conflicted), "{:?}", s.files);
        merge_commit(repo).unwrap();
        assert_eq!(status(repo).unwrap().merging, None);
        let head = &log(repo, 1).unwrap()[0];
        assert_eq!(head.parents.len(), 2);
        assert_eq!(head.subject, "Merge branch 'feature'");

        assert!(conflict_parts(repo, "../outside").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn merge_abort_and_take_theirs() {
        let dir = conflict_repo("abort");
        let repo = dir.as_path();
        merge(repo, "feature").unwrap();
        merge_abort(repo).unwrap();
        assert_eq!(status(repo).unwrap().merging, None);
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "start\nmain\nend\n"
        );

        merge(repo, "feature").unwrap();
        resolve_file(repo, "f.txt", Side::Theirs).unwrap();
        resolve_file(repo, "gone.txt", Side::Theirs).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("gone.txt")).unwrap(),
            "changed on feature\n"
        );
        merge_commit(repo).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "start\nfeature\nend\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_stashes() {
        let raw = "stash@{0}\x1fOn main: half-done login\x1f200\n\
                   stash@{1}\x1fWIP on feature/x: abc123 fix: thing\x1f100\n";
        let s = parse_stashes(raw);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].index, 0);
        assert_eq!(s[0].branch.as_deref(), Some("main"));
        assert_eq!(s[0].message, "half-done login");
        assert_eq!(s[1].branch.as_deref(), Some("feature/x"));
        assert_eq!(s[1].message, "abc123 fix: thing");
        assert_eq!(s[1].time, 100);
    }

    #[test]
    fn stash_round_trip() {
        let dir = std::env::temp_dir().join(format!("gitgud-stash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "T"]).unwrap();
        run(repo, &["config", "user.email", "t@x"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        // Windows runners default to autocrlf=true, which would rewrite "two\n".
        run(repo, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        stage(repo, &["a.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        assert!(stash_push(repo, "", true).is_err(), "nothing to stash");

        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        stash_push(repo, "my work", true).unwrap();
        assert!(status(repo).unwrap().files.is_empty());

        let list = stashes(repo).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].message, "my work");
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        let patch = stash_show(repo, 0, false).unwrap();
        assert!(
            patch.contains("+two") && patch.contains("+untracked"),
            "{patch}"
        );

        stash_apply(repo, 0).unwrap();
        assert_eq!(stashes(repo).unwrap().len(), 1, "apply keeps the stash");
        run(repo, &["checkout", "--", "a.txt"]).unwrap();
        std::fs::remove_file(dir.join("new.txt")).unwrap();

        stash_pop(repo, 0).unwrap();
        assert!(stashes(repo).unwrap().is_empty(), "pop removes it");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");

        stash_push(repo, "", false).unwrap();
        assert!(dir.join("new.txt").exists(), "untracked stays without -u");
        stash_drop(repo, 0).unwrap();
        assert!(stashes(repo).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_renamed_file_diffs_from_its_old_path_and_unstages_from_both() {
        let dir = std::env::temp_dir().join(format!("gitgud-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@x"),
            ("commit.gpgsign", "false"),
        ] {
            run(repo, &["config", k, v]).unwrap();
        }
        std::fs::write(dir.join("docs/notes.md"), "one\ntwo\nthree\n").unwrap();
        stage(repo, &["docs/notes.md".into()]).unwrap();
        commit(repo, "init").unwrap();
        run(repo, &["mv", "docs/notes.md", "docs/notes-renamed.md"]).unwrap();

        // With both paths git pairs the rename; with the new one alone it
        // reports the file as new and drops the old one's lines in.
        let shown = diff(
            repo,
            "docs/notes-renamed.md",
            Some("docs/notes.md"),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(shown.contains("rename from docs/notes.md"), "{shown}");
        assert!(shown.contains("rename to docs/notes-renamed.md"), "{shown}");
        assert!(!shown.contains("new file mode"), "{shown}");

        // Unstaging from both paths leaves the index as it was before the
        // rename; the new path alone leaves the old one deleted in it.
        unstage(
            repo,
            &["docs/notes-renamed.md".into(), "docs/notes.md".into()],
        )
        .unwrap();
        let after = status(repo).unwrap();
        assert!(after.files.iter().all(|f| f.index == '.'), "{after:?}");
        let index = run(repo, &["ls-files", "--", "docs/notes.md"]).unwrap();
        assert_eq!(
            index.trim(),
            "docs/notes.md",
            "the old path is still tracked"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ignores_whitespace_changes_when_asked() {
        let dir = std::env::temp_dir().join(format!("gitgud-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "T"]).unwrap();
        run(repo, &["config", "user.email", "t@x"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(dir.join("f.txt"), "a\nb\n").unwrap();
        stage(repo, &["f.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        // Re-indent one line and really change the other.
        std::fs::write(dir.join("f.txt"), "    a\nc\n").unwrap();
        let all = diff(repo, "f.txt", None, false, false, false).unwrap();
        assert!(all.contains("+    a") && all.contains("+c"));
        let w = diff(repo, "f.txt", None, false, false, true).unwrap();
        assert!(!w.contains("+    a") && w.contains("+c"));

        stage(repo, &["f.txt".into()]).unwrap();
        commit(repo, "edit").unwrap();
        let hash = log(repo, 1).unwrap()[0].hash.clone();
        assert!(show_commit(repo, &hash, false).unwrap().contains("+    a"));
        let shown = show_commit(repo, &hash, true).unwrap();
        assert!(!shown.contains("+    a") && shown.contains("+c"));

        std::fs::write(dir.join("f.txt"), "  a\nc\n").unwrap();
        run(repo, &["stash", "push", "-q"]).unwrap();
        assert!(stash_show(repo, 0, false).unwrap().contains("+  a"));
        assert!(!stash_show(repo, 0, true).unwrap().contains("+  a"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stages_unstages_and_discards_single_lines() {
        let dir = std::env::temp_dir().join(format!("gitgud-lines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "T"]).unwrap();
        run(repo, &["config", "user.email", "t@x"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        run(repo, &["config", "core.autocrlf", "false"]).unwrap();
        // Prefixes are forced, so this setting must not break applying.
        run(repo, &["config", "diff.noprefix", "true"]).unwrap();
        let original: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("f.txt"), &original).unwrap();
        stage(repo, &["f.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        // Two separate edits, far enough apart to be two hunks.
        let edited = original
            .replace("line 2\n", "line 2 edited\n")
            .replace("line 18\n", "line 18 edited\n");
        std::fs::write(dir.join("f.txt"), &edited).unwrap();

        let index_of = |diff: &str, text: &str| {
            diff.split('\n')
                .position(|l| l == text)
                .unwrap_or_else(|| panic!("{text} in {diff}"))
        };

        // Stage only the first edit.
        let d = diff(repo, "f.txt", None, false, false, false).unwrap();
        let picked = [index_of(&d, "-line 2"), index_of(&d, "+line 2 edited")];
        apply_lines(repo, &d, &picked, LineAction::Stage).unwrap();
        let staged = diff(repo, "f.txt", None, true, false, false).unwrap();
        assert!(staged.contains("+line 2 edited") && !staged.contains("line 18 edited"));
        let unstaged = diff(repo, "f.txt", None, false, false, false).unwrap();
        assert!(unstaged.contains("+line 18 edited") && !unstaged.contains("line 2 edited"));

        // Unstage just the added line: the index loses "line 2" entirely.
        let s = diff(repo, "f.txt", None, true, false, false).unwrap();
        apply_lines(
            repo,
            &s,
            &[index_of(&s, "+line 2 edited")],
            LineAction::Unstage,
        )
        .unwrap();
        let staged = diff(repo, "f.txt", None, true, false, false).unwrap();
        assert!(
            staged.contains("-line 2") && !staged.contains("+line 2 edited"),
            "{staged}"
        );
        unstage(repo, &["f.txt".into()]).unwrap();

        // Discard only the second edit from the working tree.
        let d = diff(repo, "f.txt", None, false, false, false).unwrap();
        let picked = [index_of(&d, "-line 18"), index_of(&d, "+line 18 edited")];
        apply_lines(repo, &d, &picked, LineAction::Discard).unwrap();
        let now = std::fs::read_to_string(dir.join("f.txt")).unwrap();
        assert_eq!(now, original.replace("line 2\n", "line 2 edited\n"));

        // A stale diff (file changed since it was shown) is refused.
        std::fs::write(dir.join("f.txt"), "something else\n").unwrap();
        assert!(apply_lines(repo, &d, &picked, LineAction::Discard).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stages_unstages_and_discards_lines_of_new_and_deleted_files() {
        let dir = std::env::temp_dir().join(format!("gitgud-wholefile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        run(repo, &["init", "-q", "-b", "main"]).unwrap();
        run(repo, &["config", "user.name", "T"]).unwrap();
        run(repo, &["config", "user.email", "t@x"]).unwrap();
        run(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        run(repo, &["config", "core.autocrlf", "false"]).unwrap();
        run(repo, &["config", "diff.noprefix", "true"]).unwrap();
        std::fs::write(dir.join("old.txt"), "x\ny\nz\n").unwrap();
        stage(repo, &["old.txt".into()]).unwrap();
        commit(repo, "init").unwrap();

        let index_of = |diff: &str, text: &str| {
            diff.split('\n')
                .position(|l| l == text)
                .unwrap_or_else(|| panic!("{text} in {diff}"))
        };
        let staged_text = |path: &str| run(repo, &["show", &format!(":{path}")]).unwrap();

        // Untracked file: stage two of three lines.
        std::fs::write(dir.join("new file.txt"), "a\nb\nc\n").unwrap();
        let d = diff(repo, "new file.txt", None, false, true, false).unwrap();
        let picked = [index_of(&d, "+a"), index_of(&d, "+c")];
        apply_lines(repo, &d, &picked, LineAction::Stage).unwrap();
        assert_eq!(staged_text("new file.txt"), "a\nc\n");
        let rest = diff(repo, "new file.txt", None, false, false, false).unwrap();
        assert!(rest.contains("+b") && !rest.contains("+a"), "{rest}");

        // Unstage one of them: the file stays added, with one line.
        let s = diff(repo, "new file.txt", None, true, false, false).unwrap();
        apply_lines(repo, &s, &[index_of(&s, "+a")], LineAction::Unstage).unwrap();
        assert_eq!(staged_text("new file.txt"), "c\n");

        // Unstage the last line: the file is no longer in the index.
        let s = diff(repo, "new file.txt", None, true, false, false).unwrap();
        apply_lines(repo, &s, &[index_of(&s, "+c")], LineAction::Unstage).unwrap();
        assert!(status(repo)
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == "new file.txt" && f.untracked));

        // Discard one line of the untracked file.
        let d = diff(repo, "new file.txt", None, false, true, false).unwrap();
        apply_lines(repo, &d, &[index_of(&d, "+b")], LineAction::Discard).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("new file.txt")).unwrap(),
            "a\nc\n"
        );

        // Deleted file: stage the removal of one line, then unstage it again.
        std::fs::remove_file(dir.join("old.txt")).unwrap();
        let d = diff(repo, "old.txt", None, false, false, false).unwrap();
        apply_lines(repo, &d, &[index_of(&d, "-y")], LineAction::Stage).unwrap();
        assert_eq!(staged_text("old.txt"), "x\nz\n");
        let s = diff(repo, "old.txt", None, true, false, false).unwrap();
        apply_lines(repo, &s, &[index_of(&s, "-y")], LineAction::Unstage).unwrap();
        assert_eq!(staged_text("old.txt"), "x\ny\nz\n");

        // Staged deletion: unstage one line, which puts the file back with it.
        stage(repo, &["old.txt".into()]).unwrap();
        let s = diff(repo, "old.txt", None, true, false, false).unwrap();
        apply_lines(repo, &s, &[index_of(&s, "-z")], LineAction::Unstage).unwrap();
        assert_eq!(staged_text("old.txt"), "z\n");

        // Discard one removal: the deleted file comes back with just that line.
        unstage(repo, &["old.txt".into()]).unwrap();
        let d = diff(repo, "old.txt", None, false, false, false).unwrap();
        apply_lines(repo, &d, &[index_of(&d, "-x")], LineAction::Discard).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("old.txt")).unwrap(), "x\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_log() {
        let raw =
            "h2\x1fs2\x1fBo\x1fb@x\x1f200\x1fh1\x1fHEAD -> refs/heads/main\x1fsecond | pipes\x1e\n\
                   h1\x1fs1\x1fAda\x1fa@x\x1f100\x1f\x1f\x1ffirst\x1e\n";
        let c = parse_log(raw);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].subject, "second | pipes");
        assert_eq!(c[0].time, 200);
        assert_eq!(c[0].parents, vec!["h1".to_string()]);
        assert_eq!(
            c[0].refs[0],
            RefLabel {
                name: "main".into(),
                kind: RefKind::Head
            }
        );
        assert!(c[1].parents.is_empty() && c[1].refs.is_empty());
        assert_eq!((c[0].graph.lane, c[1].graph.lane), (0, 0));
    }

    #[test]
    fn parses_refs() {
        let r = parse_refs(
            "HEAD -> refs/heads/main, tag: refs/tags/v0.1.0, refs/remotes/origin/main, \
             refs/remotes/origin/HEAD, refs/heads/feature/x",
        );
        let names: Vec<_> = r.iter().map(|r| (r.name.as_str(), &r.kind)).collect();
        assert_eq!(
            names,
            vec![
                ("main", &RefKind::Head),
                ("v0.1.0", &RefKind::Tag),
                ("origin/main", &RefKind::Remote),
                ("feature/x", &RefKind::Branch),
            ]
        );
        assert_eq!(parse_refs("HEAD")[0].kind, RefKind::Head);
        assert!(parse_refs("").is_empty());
    }

    /// A clone of a bare remote where `f.txt` was changed both locally and
    /// upstream, in the same line when `conflicting`.
    fn diverged_clone(name: &str, conflicting: bool) -> PathBuf {
        let base = std::env::temp_dir().join(format!("gitgud-pull-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        run(&base, &["init", "-q", "--bare", "-b", "main", "remote.git"]).unwrap();
        let setup = |dir: &Path| {
            for (k, v) in [
                ("user.name", "T"),
                ("user.email", "t@x"),
                ("commit.gpgsign", "false"),
                ("core.autocrlf", "false"),
            ] {
                run(dir, &["config", k, v]).unwrap();
            }
        };
        let edit = |dir: &Path, content: &str, message: &str| {
            std::fs::write(dir.join("f.txt"), content).unwrap();
            stage(dir, &["f.txt".into()]).unwrap();
            commit(dir, message).unwrap();
        };

        run(&base, &["clone", "-q", "remote.git", "theirs"]).unwrap();
        let theirs = base.join("theirs");
        setup(&theirs);
        edit(&theirs, "one\ntwo\nthree\n", "base");
        run(&theirs, &["push", "-q", "-u", "origin", "main"]).unwrap();

        run(&base, &["clone", "-q", "remote.git", "mine"]).unwrap();
        let mine = base.join("mine");
        setup(&mine);
        edit(&theirs, "one\ntwo\nTHREE\n", "theirs");
        run(&theirs, &["push", "-q"]).unwrap();
        let local = if conflicting {
            "one\ntwo\nmine\n"
        } else {
            "ONE\ntwo\nthree\n"
        };
        edit(&mine, local, "mine");
        mine
    }

    #[test]
    fn pull_asks_when_branches_diverge() {
        let repo = diverged_clone("ask", false);
        let outcome = pull(&repo, &[], None, false).unwrap();
        assert_eq!(
            outcome,
            PullOutcome {
                diverged: true,
                conflicts: false
            }
        );
        // Nothing was merged, but the upstream commit was fetched.
        let commits = log(&repo, 10).unwrap();
        assert_eq!((commits.len(), commits[0].parents.len()), (3, 1));
        let status = status(&repo).unwrap();
        assert_eq!((status.ahead, status.behind), (1, 1));
    }

    #[test]
    fn pull_merges_and_remembers() {
        let repo = diverged_clone("merge", false);
        run(&repo, &["config", "pull.ff", "only"]).unwrap();
        let outcome = pull(&repo, &[], Some(PullMode::Merge), true).unwrap();
        assert_eq!(
            outcome,
            PullOutcome {
                diverged: false,
                conflicts: false
            }
        );
        assert_eq!(log(&repo, 1).unwrap()[0].parents.len(), 2);
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap(),
            "ONE\ntwo\nTHREE\n"
        );
        assert_eq!(configured_pull_mode(&repo).unwrap(), Some(PullMode::Merge));
    }

    #[test]
    fn pull_rebases_from_config_with_local_changes() {
        let repo = diverged_clone("rebase", false);
        run(&repo, &["config", "pull.rebase", "true"]).unwrap();
        std::fs::write(repo.join("notes.txt"), "draft\n").unwrap();
        stage(&repo, &["notes.txt".into()]).unwrap();
        let outcome = pull(&repo, &[], None, false).unwrap();
        assert_eq!(
            outcome,
            PullOutcome {
                diverged: false,
                conflicts: false
            }
        );
        let subjects: Vec<_> = log(&repo, 10)
            .unwrap()
            .into_iter()
            .map(|c| c.subject)
            .collect();
        assert_eq!(subjects, ["mine", "theirs", "base"]);
        // The autostashed change is back.
        assert!(status(&repo)
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == "notes.txt"));
    }

    #[test]
    fn pull_rebase_stops_for_conflicts() {
        let repo = diverged_clone("conflict", true);
        let outcome = pull(&repo, &[], Some(PullMode::Rebase), false).unwrap();
        assert_eq!(
            outcome,
            PullOutcome {
                diverged: false,
                conflicts: true
            }
        );
        let at = crate::rebase::progress(&repo).unwrap().unwrap();
        assert_eq!(at.branch, "main");
        assert!(!at.editing_history);
        assert!(pull(&repo, &[], None, false).is_err());

        // While rebasing, "theirs" is the local commit being replayed.
        resolve_file(&repo, "f.txt", Side::Theirs).unwrap();
        assert!(!crate::rebase::continue_(&repo).unwrap().stopped);
        let subjects: Vec<_> = log(&repo, 10)
            .unwrap()
            .into_iter()
            .map(|c| c.subject)
            .collect();
        assert_eq!(subjects, ["mine", "theirs", "base"]);
    }
}
