//! Git panel backend — a port of dsh-git's RPC endpoints.
//!
//! Every command runs through `git` with a fixed argument array — no shell —
//! so paths, branches and messages are passed verbatim and can never be
//! reinterpreted by a shell.
//!
//! Two slices live here:
//!   * read-only (`status` / `diff` / `log`): pure repository inspection;
//!   * mutating (`stage` / `commit` / `push` / `stash` / `stash_pop` /
//!     `discard` / `fetch` / `pull` / `checkout` / `create_branch`): everyday,
//!     low-risk actions gated by the Web UI's own confirmation and by the
//!     dsh-git NON_GOALS boundary — no force push, no history rewriting
//!     (rebase / reset / cherry-pick), no bulk discard, no arbitrary git config
//!     writes (the only exception is the explicit `--local` user.name / user
//!     .email dialog below), and credentials always come from the system store.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use rpi_ai::{
    AssistantMessageEvent, Context as AiContext, Message as AiMessage,
    SimpleStreamOptions, UserContent, UserMessage,
};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::protocol::{AppConfig, now_ms};

/// Timeout for fast local git operations (status / diff / log / add).
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer timeout for network operations (fetch / pull / push).
const GIT_NET_TIMEOUT: Duration = Duration::from_secs(120);

/// Run `git` in `cwd` with `args`, returning stdout on success. Stderr is
/// folded into the error message so the UI can show git's own words.
async fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    git_with_timeout(cwd, args, GIT_TIMEOUT).await
}

/// Run `git`, feeding `stdin` to the child. Used by `commit` so a message with
/// spaces / quotes / newlines / shell metacharacters is recorded verbatim
/// (via `--cleanup=whitespace --file=-`).
async fn git_stdin(cwd: &Path, args: &[&str], stdin: &str, timeout: Duration) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| anyhow!("git 启动失败: {e}"))?;
    // Write the message and close stdin so git sees EOF. Dropping stdin is
    // what triggers git to consume the message.
    if let Some(mut pipe) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        pipe.write_all(stdin.as_bytes()).await.ok();
        pipe.shutdown().await.ok();
    }

    let wait = tokio::time::timeout(timeout, child.wait_with_output());
    tokio::pin!(wait);
    let output = match wait.await {
        Ok(out) => out.map_err(|e| anyhow!("git 执行失败: {e}"))?,
        Err(_) => bail!("git 命令超时"),
    };

    finish_git(args, output)
}

async fn git_with_timeout(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let wait = tokio::time::timeout(timeout, cmd.output());
    tokio::pin!(wait);
    let output = match wait.await {
        Ok(out) => out.map_err(|e| anyhow!("git 启动失败: {e}"))?,
        Err(_) => bail!("git 命令超时"),
    };

    finish_git(args, output)
}

/// Shared success/failure interpretation for a finished git run.
fn finish_git(args: &[&str], output: std::process::Output) -> Result<String> {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        bail!("git {} 失败（退出码 {}）：{}", args.join(" "), output.status.code().unwrap_or(-1), detail);
    }
    Ok(stdout)
}

// ---------------------------------------------------------------------------
// repo init & identity
// ---------------------------------------------------------------------------

/// `git init` for a workspace that is not yet a repository. Deliberate config
///-adjacent feature: the Web git tab offers this explicitly on an empty pane.
pub async fn init(cwd: &Path) -> Result<Value> {
    if is_repo(cwd).await {
        bail!("already-repo");
    }
    let out = git(cwd, &["init"]).await?;
    Ok(json!({ "message": out.trim() }))
}

/// The git identity git would use for `commit` / `push` (any config scope),
/// with empty values normalized to `null` so the UI can decide to ask.
pub async fn get_identity(cwd: &Path) -> Value {
    let name = git(cwd, &["config", "user.name"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let email = git(cwd, &["config", "user.email"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    json!({ "name": name, "email": email })
}

/// Write `user.name` / `user.email` into the repo-local config only
/// (`--local`), never touching the global or system scope.
pub async fn set_identity(cwd: &Path, name: &str, email: &str) -> Result<Value> {
    let name = name.trim();
    let email = email.trim();
    if name.is_empty() || email.is_empty() {
        bail!("用户名和邮箱都不能为空");
    }
    if name.contains('\n') || email.contains('\n') {
        bail!("用户名和邮箱不能包含换行");
    }
    git(cwd, &["config", "--local", "user.name", name]).await?;
    git(cwd, &["config", "--local", "user.email", email]).await?;
    Ok(json!({ "message": "已写入仓库 git 用户信息（--local）" }))
}

/// True when the configured identity is missing or blank — push would fail
/// (e.g. server-side hooks / credentials tied to the committer) or the client
/// cannot answer git's username prompt.
pub async fn identity_missing(cwd: &Path) -> bool {
    let name_ok = git(cwd, &["config", "user.name"])
        .await
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let email_ok = git(cwd, &["config", "user.email"])
        .await
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    !name_ok || !email_ok
}

/// True when `cwd` (or an ancestor) is inside a git work tree.
pub async fn is_repo(cwd: &Path) -> bool {
    git(cwd, &["rev-parse", "--is-inside-work-tree"]).await
        .map(|out| out.trim() == "true")
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// Returns repo facts for `cwd`: current branch (or detached HEAD), dirty count,
/// ahead/behind vs upstream, and the full change list.
///
/// Port of dsh-git `status`: runs four git commands, combines results.
pub async fn status(cwd: &Path) -> Result<Value> {
    if !is_repo(cwd).await {
        bail!("当前工作区不是 git 仓库");
    }

    // Current branch / HEAD OID
    let head_output = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await.unwrap_or_default();
    let branch_raw = head_output.trim().to_string();
    let detached = branch_raw == "HEAD";
    let branch = if detached { String::new() } else { branch_raw };

    let oid = git(cwd, &["rev-parse", "HEAD"]).await.unwrap_or_default().trim().to_string();

    // Upstream + ahead/behind
    let upstream = if !detached {
        git(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .await.unwrap_or_default().trim().to_string()
    } else {
        String::new()
    };
    let (ahead, behind) = if !upstream.is_empty() {
        let ab = git(cwd, &["rev-list", "--left-right", "--count", "HEAD...@{u}"])
            .await.unwrap_or_default();
        let parts: Vec<&str> = ab.trim().split('\t').collect();
        (
            parts.first().and_then(|s| s.parse().ok()).unwrap_or(0),
            parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0),
        )
    } else {
        (0, 0)
    };

    // Change list via porcelain v2 (machine-readable, handles renames cleanly)
    let porcelain = git(cwd, &["status", "--porcelain=v2", "-z"]).await.unwrap_or_default();
    let changes = parse_porcelain_v2(&porcelain);
    let dirty = changes.len();

    // Remote names (order as configured) — the push picker lists these.
    let remotes: Vec<String> = git(cwd, &["remote"])
        .await
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    // Recent stashes (up to 50)
    let stash_list = git(cwd, &["stash", "list", "--format=%gd %s", "-n", "50"])
        .await.unwrap_or_default();
    let stashes: Vec<Value> = stash_list
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(2, ' ');
            let ref_ = parts.next()?.to_string();
            let subject = parts.next().unwrap_or("").to_string();
            Some(json!({"ref": ref_, "subject": subject}))
        })
        .collect();

    Ok(json!({
        "branch": branch,
        "detached": detached,
        "oid": oid,
        "upstream": if upstream.is_empty() { Value::Null } else { json!(upstream) },
        "ahead": ahead,
        "behind": behind,
        "dirty": dirty,
        "changes": changes,
        "stashes": stashes,
        "remotes": remotes,
    }))
}

/// Return the tail of a porcelain v2 header after `fields` space-separated
/// columns, preserving spaces inside the path itself (paths are unquoted
/// under `-z`, so a naive `split(' ')` would truncate `my file.txt`).
fn porcelain_path<'a>(rec: &'a str, fields: usize) -> &'a str {
    rec.splitn(fields, ' ').last().unwrap_or("")
}

/// Parse `git status --porcelain=v2 -z` output into a list of change entries.
/// The `-z` (NUL-separated) form is parsed manually because the standard
/// split-by-newline approach would break on paths with embedded newlines.
///
/// Record shapes (header columns are space-separated, records NUL-terminated):
///   `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
///   `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <score> <path>` + orig path record
///   `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <hW> <path>`
///   `? <path>`                                  (untracked, no XY pair)
fn parse_porcelain_v2(raw: &str) -> Vec<Value> {
    let mut changes = Vec::new();
    let records: Vec<&str> = raw.split('\0').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i < records.len() {
        let rec = records[i];

        // Untracked files have no XY pair. The file exists only in the
        // worktree, so map it to x='.' / y='?' — the same convention libgit2
        // uses and the one the UI's `y === '?'` checks already expect.
        if let Some(path) = rec.strip_prefix("? ") {
            changes.push(json!({
                "x": ".",
                "y": "?",
                "path": path,
                "origFile": "",
                "display": path,
                "index": "",
                "worktree": "?",
            }));
            i += 1;
            continue;
        }

        let fields: Vec<&str> = rec.split(' ').collect();
        // [0] is the record kind (1/2/u), NOT the XY status. Header widths
        // include that leading kind column.
        let (xy, path, renamed) = match fields.first().copied().unwrap_or("") {
            "1" => (fields.get(1).copied().unwrap_or(".."), porcelain_path(rec, 9), false),
            "2" => (fields.get(1).copied().unwrap_or(".."), porcelain_path(rec, 10), true),
            "u" => (fields.get(1).copied().unwrap_or(".."), porcelain_path(rec, 12), false),
            _ => {
                i += 1;
                continue;
            }
        };

        // For a rename/copy the original path is its own NUL-terminated record.
        let orig_file = if renamed {
            i += 1;
            records.get(i).copied().unwrap_or("")
        } else {
            ""
        };
        let x = xy.chars().next().unwrap_or('.');
        let y = xy.chars().nth(1).unwrap_or('.');
        let display = if orig_file.is_empty() {
            path.to_string()
        } else {
            format!("{} → {}", orig_file, path)
        };

        changes.push(json!({
            "x": x.to_string(),
            "y": y.to_string(),
            "path": path,
            "origFile": orig_file,
            "display": display,
            "index": if x != '.' { format!("{}", x) } else { String::new() },
            "worktree": if y != '.' { format!("{}", y) } else { String::new() },
        }));
        i += 1;
    }
    changes
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

/// Returns the unified diff for one changed path, reading both sides
/// (staged and unstaged). Port of dsh-git `diff`.
///
/// `path` is workspace-relative (safe_join-validated by the caller).
/// `orig_path` is required when the path was renamed.
pub async fn diff(cwd: &Path, path: &str, orig_path: Option<&str>) -> Result<Value> {
    if !is_repo(cwd).await {
        bail!("当前工作区不是 git 仓库");
    }

    let orig = orig_path.unwrap_or(path);

    // Unstaged diff (worktree vs index)
    let worktree_diff = git_with_timeout(
        cwd,
        &["diff", "--no-color", "--", path],
        GIT_TIMEOUT,
    ).await.unwrap_or_default();

    // Staged diff (index vs HEAD)
    let index_diff = git_with_timeout(
        cwd,
        &["diff", "--no-color", "--cached", "--", orig],
        GIT_TIMEOUT,
    ).await.unwrap_or_default();

    // Binary detection: does git report "Binary files differ"?
    let worktree_binary = worktree_diff.contains("Binary files");
    let index_binary = index_diff.contains("Binary files");

    // Check if file is untracked (git diff produces no output for untracked)
    let ls = git(cwd, &["ls-files", "--error-unmatch", "--", path]).await;
    let untracked = ls.is_err();

    let worktree_untracked_diff = if untracked {
        // Diff against empty blob for untracked files
        let empty = git(cwd, &["hash-object", "-t", "blob", "--stdin"])
            .await
            .unwrap_or_default()
            .trim()
            .to_string();
        if empty.is_empty() {
            String::new()
        } else {
            git_with_timeout(
                cwd,
                &["diff", "--no-color", "--no-index", "/dev/null", path],
                GIT_TIMEOUT,
            ).await.unwrap_or_default()
        }
    } else {
        String::new()
    };

    let (worktree_final, wt_binary) = if untracked {
        let binary = worktree_untracked_diff.contains("Binary files");
        (worktree_untracked_diff, binary)
    } else {
        (worktree_diff, worktree_binary)
    };

    Ok(json!({
        "path": path,
        "origPath": orig,
        "untracked": untracked,
        "worktree": {
            "diff": worktree_final,
            "binary": wt_binary,
        },
        "index": {
            "diff": index_diff,
            "binary": index_binary,
        },
    }))
}

// ---------------------------------------------------------------------------
// log
// ---------------------------------------------------------------------------

/// Returns the most recent commits. Port of dsh-git `log`.
///
/// Uses a NUL-separated format to safely handle commit subjects with newlines.
pub async fn log(cwd: &Path, count: usize) -> Result<Value> {
    if !is_repo(cwd).await {
        bail!("当前工作区不是 git 仓库");
    }
    let count = count.clamp(1, 50);
    let sep = "\x1f"; // unit separator: no commit message should contain this
    let fmt = format!("%H{sep}%an{sep}%s{sep}%D");
    let raw = git(cwd, &["log", &format!("-{}", count), &format!("--format={}", fmt)]).await?;
    let commits: Vec<Value> = raw
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split(sep).collect();
            if parts.len() < 3 {
                return None;
            }
            let sha = parts[0].to_string();
            let author = parts[1].to_string();
            let subject = parts[2].to_string();
            let refs = parts.get(3).copied().unwrap_or("").to_string();
            Some(json!({
                "sha": sha,
                "author": author,
                "subject": subject,
                "refs": refs,
            }))
        })
        .collect();
    Ok(json!({ "commits": commits }))
}

// ---------------------------------------------------------------------------
// commit detail (files changed in a single commit)
// ---------------------------------------------------------------------------

/// File-level detail for one commit, shown when a row in the log is expanded.
/// Uses `git show --numstat` so each changed path carries added/deleted line
/// counts plus a status letter (A/M/D/R/C/T/U/X). Purely read-only.
///
/// `sha` comes from the client; validate it as a full/abbreviated hex object
/// id before passing it to git. Even though args are passed as an array (no
/// shell), a well-formed sha guarantees it can never be read as a git option.
pub async fn show(cwd: &Path, sha: &str) -> Result<Value> {
    if !is_repo(cwd).await {
        bail!("当前工作区不是 git 仓库");
    }
    let sha = sha.trim();
    if sha.is_empty() || sha.len() > 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("无效的提交 sha");
    }

    // `--root` makes the initial commit show up too; `--no-renames` keeps
    // numstat paths aligned with the name-status list (rename becomes D + A).
    let numstat = git(cwd, &["show", "--numstat", "--format=", "--no-renames", sha]).await?;
    let name_status = git(cwd, &["show", "--name-status", "--format=", "--no-renames", sha]).await?;

    // numstat lines: "added\tdeleted\tpath" (binary -> "-\t-\tpath").
    // name-status lines: "STATUS\tpath" (rename -> "R100\told\tnew", but we
    // passed --no-renames so every line has exactly two fields).
    let mut added_by_path = std::collections::HashMap::new();
    let mut deleted_by_path = std::collections::HashMap::new();
    for line in numstat.lines() {
        let mut parts = line.splitn(3, '\t');
        let added = parts.next().unwrap_or("");
        let deleted = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if path.is_empty() { continue; }
        added_by_path.insert(path.to_string(), added.parse::<u64>().unwrap_or(0));
        deleted_by_path.insert(path.to_string(), deleted.parse::<u64>().unwrap_or(0));
    }

    let mut files: Vec<Value> = Vec::new();
    let mut total_added = 0u64;
    let mut total_deleted = 0u64;
    for line in name_status.lines() {
        let mut parts = line.splitn(2, '\t');
        let status = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        if path.is_empty() { continue; }
        let added = added_by_path.get(&path).copied().unwrap_or(0);
        let deleted = deleted_by_path.get(&path).copied().unwrap_or(0);
        total_added += added;
        total_deleted += deleted;
        let binary = !added_by_path.contains_key(&path);
        files.push(json!({
            "status": status,
            "path": path,
            "added": added,
            "deleted": deleted,
            "binary": binary,
        }));
    }

    Ok(json!({
        "sha": sha,
        "files": files,
        "stats": {
            "files": files.len(),
            "added": total_added,
            "deleted": total_deleted,
        },
    }))
}

// ---------------------------------------------------------------------------
// mutating operations (everyday, low-risk; see module doc for boundaries)
// ---------------------------------------------------------------------------

/// Validate and normalize a commit message the way git itself does: CRLF -> LF,
/// strip trailing whitespace per line, drop leading/trailing blank lines, fold
/// runs of blank lines. Empty / oversized / control-character messages are
/// rejected. Passed to git over stdin (`--cleanup=whitespace --file=-`) so
/// spaces, quotes, newlines and shell metacharacters are recorded verbatim.
pub fn normalize_commit_message(raw: &str) -> Result<String> {
    if raw.len() > 10_000 {
        bail!("invalid-message");
    }
    if raw.chars().any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t') {
        bail!("invalid-message");
    }
    let mut out: Vec<String> = Vec::new();
    for line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            if out.last().map(|s| s.is_empty()).unwrap_or(false) {
                continue;
            }
            out.push(String::new());
        } else {
            out.push(trimmed.to_string());
        }
    }
    while out.first().map(|s| s.is_empty()).unwrap_or(false) {
        out.remove(0);
    }
    while out.last().map(|s| s.is_empty()).unwrap_or(false) {
        out.pop();
    }
    let msg = out.join("\n");
    if msg.trim().is_empty() {
        bail!("invalid-message");
    }
    Ok(msg)
}

/// `git add --all` — stage every change so the next commit has something to record.
pub async fn stage(cwd: &Path) -> Result<Value> {
    let out = git(cwd, &["add", "--all"]).await?;
    Ok(json!({ "message": out.trim() }))
}

/// `git commit` (message via stdin). Never implicitly stages: only commits what
/// is already staged. `amend: true` rewrites HEAD through the same message path
/// (the caller is responsible for the pushed-check + UI confirmation).
pub async fn commit(cwd: &Path, message: &str, amend: bool) -> Result<Value> {
    let msg = normalize_commit_message(message)?;
    // Missing author-config is the most common failure; check up front so the
    // error is clear instead of git's generic "Please tell me who you are".
    let has_name = git(cwd, &["config", "user.name"]).await.is_ok();
    let has_email = git(cwd, &["config", "user.email"]).await.is_ok();
    if !has_name || !has_email {
        bail!("missing-author");
    }
    let mut args: Vec<&str> = vec!["commit", "--cleanup=whitespace", "--file=-"];
    if amend {
        // Reject with a clear code when there is no HEAD to amend.
        let head = git(cwd, &["rev-parse", "--verify", "HEAD"]).await;
        if head.is_err() {
            bail!("no-commit");
        }
        args.push("--amend");
    }
    let out = git_stdin(cwd, &args, &msg, GIT_TIMEOUT).await?;
    Ok(json!({ "message": out.trim() }))
}

/// The current HEAD commit message, for prefilling the amend input.
pub async fn head_message(cwd: &Path) -> Result<Value> {
    let out = git(cwd, &["log", "-1", "--format=%B"]).await?;
    Ok(json!({ "message": out.trim_end() }))
}

/// Whether HEAD is already contained in any remote-tracking branch (read-only,
/// no fetch). Used to warn before amending a published commit — amending it
/// needs a force push, which this panel never does.
pub async fn amend_check(cwd: &Path) -> Result<Value> {
    let head = git(cwd, &["rev-parse", "--verify", "HEAD"]).await;
    if head.is_err() {
        bail!("no-commit");
    }
    let refs_raw = git(cwd, &["branch", "-r", "--contains", "HEAD", "--format=%(refname:short)"])
        .await
        .unwrap_or_default();
    let refs: Vec<String> = refs_raw
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .take(5)
        .collect();
    let pushed = !refs.is_empty();
    let upstream = git(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(json!({ "pushed": pushed, "refs": refs, "upstream": upstream }))
}

/// `git push`. A branch without an upstream (the state every just-created branch
/// is in) is pushed with `--set-upstream <remote> <branch>`, which git itself
/// suggests. Never force-pushes. Detached HEAD is refused.
///
/// `remotes` (the Web git panel's multi-select) overrides remote selection:
/// each listed remote is pushed to in turn — branches with an upstream get a
/// plain `git push <remote>`, ones without get `--set-upstream` against it.
/// One failing remote does not abort the others; per-remote outcomes are
/// returned so the UI can show what landed where.
pub async fn push(cwd: &Path, remotes: &[String]) -> Result<Value> {
    let head = git(cwd, &["symbolic-ref", "-q", "HEAD"]).await;
    if head.is_err() {
        bail!("detached-head");
    }
    // Identity check up front: without user.name / user.email many servers
    // (and credential helpers) reject the push with a username prompt we can
    // never answer headlessly. Bail with the `no-identity` code so the Web UI
    // pops its identity dialog instead of showing raw git stderr.
    if identity_missing(cwd).await {
        bail!("no-identity");
    }
    // No remote configured at all: bail with the `no-remote` code so the Web
    // UI pops its add-remote dialog instead of a confusing git stderr.
    let any_remote = git(cwd, &["remote"])
        .await
        .map(|out| out.lines().any(|l| !l.trim().is_empty()))
        .unwrap_or(false);
    if !any_remote {
        bail!("no-remote");
    }
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    let branch = branch.trim().to_string();

    let has_upstream = git(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .await
        .is_ok();

    // Multi-remote push: the panel hands us the checked remotes, we run one
    // git push per remote and aggregate the results.
    if !remotes.is_empty() {
        let mut results: Vec<Value> = Vec::new();
        for remote in remotes {
            let name = remote.trim();
            if name.is_empty() || name.contains(char::is_whitespace) || name.starts_with('-') {
                results.push(json!({ "remote": remote, "ok": false, "message": "无效的 remote 名称" }));
                continue;
            }
            let exists = git(cwd, &["remote", "get-url", name]).await.is_ok();
            if !exists {
                results.push(json!({ "remote": name, "ok": false, "message": "remote 不存在" }));
                continue;
            }
            let args: Vec<&str> = if has_upstream {
                vec!["push", name]
            } else {
                vec!["push", "--set-upstream", name, &branch]
            };
            match git_with_timeout(cwd, &args, GIT_NET_TIMEOUT).await {
                Ok(out) => results.push(json!({ "remote": name, "ok": true, "message": out.trim() })),
                Err(e) => results.push(json!({ "remote": name, "ok": false, "message": e.to_string() })),
            }
        }
        let ok = results.iter().all(|r| r["ok"].as_bool().unwrap_or(false));
        return Ok(json!({ "ok": ok, "results": results }));
    }

    let out = if has_upstream {
        git_with_timeout(cwd, &["push"], GIT_NET_TIMEOUT).await?
    } else {
        // Pick the remote: remote.pushDefault -> origin -> the sole remote.
        // Several remotes without a pushDefault bail out — the UI asks the
        // user to pick (the multi-remote flow above).
        let candidates = git(cwd, &["remote"]).await.unwrap_or_default();
        let all: Vec<&str> = candidates.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        let remote = git(cwd, &["config", "--get", "remote.pushDefault"])
            .await
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if all.iter().any(|r| *r == "origin") {
                    Some("origin".to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                if all.len() == 1 {
                    all[0].to_string()
                } else {
                    String::new()
                }
            });
        if remote.is_empty() {
            bail!("no-remote");
        }
        git_with_timeout(cwd, &["push", "--set-upstream", &remote, &branch], GIT_NET_TIMEOUT).await?
    };
    Ok(json!({ "message": out.trim() }))
}

/// Remote management: list / add / remove. Names are validated so they can
/// never be reinterpreted as git options (no whitespace, no leading `-`).
fn valid_remote_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(char::is_whitespace)
        && !name.starts_with('-')
        && name != "."
        && !name.contains("..")
        && !name.ends_with(".lock")
}

/// All push remotes with their URLs (`git remote -v`, push lines deduped).
pub async fn remotes(cwd: &Path) -> Result<Value> {
    let out = git(cwd, &["remote", "-v"]).await?;
    let mut seen = std::collections::HashSet::new();
    let list: Vec<Value> = out
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            // Format: "<name>\t<url> (fetch)" / "(push)".
            let (name, rest) = line.split_once('\t')?;
            if !rest.ends_with("(push)") || !seen.insert(name.to_string()) {
                return None;
            }
            let url = rest.trim_end_matches("(push)").trim();
            Some(json!({ "name": name, "url": url }))
        })
        .collect();
    Ok(json!({ "remotes": list }))
}

/// `git remote add <name> <url>`.
pub async fn add_remote(cwd: &Path, name: &str, url: &str) -> Result<Value> {
    let name = name.trim();
    let url = url.trim();
    if !valid_remote_name(name) {
        bail!("无效的 remote 名称（不能为空、含空白或以 - 开头）");
    }
    if url.is_empty() {
        bail!("remote URL 不能为空");
    }
    let out = git(cwd, &["remote", "add", name, url]).await?;
    Ok(json!({ "message": if out.trim().is_empty() { format!("已添加 remote {name}") } else { out.trim().to_string() } }))
}

/// `git remote remove <name>`.
pub async fn remove_remote(cwd: &Path, name: &str) -> Result<Value> {
    let name = name.trim();
    if !valid_remote_name(name) {
        bail!("无效的 remote 名称");
    }
    git(cwd, &["remote", "remove", name]).await?;
    Ok(json!({ "message": format!("已删除 remote {name}") }))
}

/// `git stash push` — set tracked changes aside. Untracked files are excluded
/// unless `include_untracked` (mirrors git's default).
pub async fn stash(cwd: &Path, message: Option<&str>, include_untracked: bool) -> Result<Value> {
    let mut args: Vec<&str> = vec!["stash", "push"];
    if include_untracked {
        args.push("-u");
    }
    // A single-line message (<=200 chars, no controls). Empty lets git write
    // "WIP on <branch>".
    if let Some(m) = message {
        let m = m.trim();
        if !m.is_empty() {
            if m.len() > 200 || m.chars().any(|c| c.is_control()) {
                bail!("invalid-message");
            }
            args.push("-m");
            args.push(m);
        }
    }
    let out = git(cwd, &args).await?;
    if out.contains("No local changes to save") {
        bail!("no-changes");
    }
    Ok(json!({ "message": out.trim() }))
}

/// `git stash pop <ref>`. `ref` only accepts `stash@{N}`. A conflict keeps the
/// stash entry (git's own behaviour) and is reported as `stash-conflict`.
pub async fn stash_pop(cwd: &Path, ref_: &str) -> Result<Value> {
    let ok = ref_.starts_with("stash@{") && ref_.ends_with('}');
    if !ok {
        bail!("invalid-ref");
    }
    match git(cwd, &["stash", "pop", ref_]).await {
        Ok(out) => Ok(json!({ "message": out.trim() })),
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains("CONFLICT") || msg.contains("could not restore") {
                bail!("stash-conflict");
            }
            bail!("{}", msg)
        }
    }
}

/// `git fetch --all` — refresh remote-tracking refs. Read-only w.r.t. the
/// working tree; never merges.
pub async fn fetch(cwd: &Path) -> Result<Value> {
    let out = git_with_timeout(cwd, &["fetch", "--all"], GIT_NET_TIMEOUT).await?;
    Ok(json!({ "message": out.trim() }))
}

/// `git pull --ff-only` — never produces a surprise merge commit; conflicts
/// surface as errors instead.
pub async fn pull(cwd: &Path) -> Result<Value> {
    let out = git_with_timeout(cwd, &["pull", "--ff-only"], GIT_NET_TIMEOUT).await?;
    Ok(json!({ "message": out.trim() }))
}

/// Branch list for the switcher: local + remote with full tracking refs.
pub async fn branches(cwd: &Path) -> Result<Value> {
    let current = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_default()
        .trim()
        .to_string();
    let local_raw = git(cwd, &[
        "for-each-ref",
        "--format=%(refname:short)%09%(objectname:short)",
        "refs/heads",
    ])
    .await
    .unwrap_or_default();
    let local: Vec<Value> = local_raw
        .lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            let name = it.next()?.trim().to_string();
            let sha = it.next().unwrap_or("").trim().to_string();
            Some(json!({ "name": name, "current": name == current, "sha": sha }))
        })
        .collect();
    let remote_raw = git(cwd, &[
        "for-each-ref",
        "--format=%(refname:short)%09%(objectname:short)",
        "refs/remotes",
    ])
    .await
    .unwrap_or_default();
    let remote: Vec<Value> = remote_raw
        .lines()
        .filter(|l| !l.ends_with("/HEAD"))
        .filter_map(|l| {
            let mut it = l.split('\t');
            let full = it.next()?.trim().to_string(); // e.g. origin/main
            let sha = it.next().unwrap_or("").trim().to_string();
            let (remote, branch) = full.split_once('/').map(|(r, b)| (r.to_string(), b.to_string()))?;
            Some(json!({ "remote": remote, "branch": branch, "name": full, "sha": sha }))
        })
        .collect();
    Ok(json!({ "current": current, "local": local, "remote": remote }))
}

/// Branch / ref names accepted from the client. Git stays the authority on
/// what a valid ref is; we only reject names that could be read as a git
/// option (`--detach`, `--orphan`, …) or that git refuses with a confusing
/// message (whitespace, control characters, `..`).
fn valid_ref_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.contains(char::is_whitespace)
        && !name.chars().any(|c| c.is_control())
}

/// Switch branches. A local name goes through `git switch`; a full remote ref
/// (`origin/main`) creates a local tracking branch and switches to it. Never
/// detaches, and refuses (HEAD untouched) when a same-name local branch already
/// tracks a different remote.
pub async fn checkout(cwd: &Path, target: &str) -> Result<Value> {
    if target.is_empty() || target.starts_with('-') || target.contains("..") {
        bail!("invalid-branch");
    }
    let out = if target.contains('/') {
        // A full remote ref like origin/main -> create a local tracking branch.
        let local = target.split('/').last().unwrap_or(target).to_string();
        let exists = git(cwd, &["show-ref", "--verify", &format!("refs/heads/{local}")])
            .await
            .is_ok();
        if exists {
            bail!("checkout-remote-conflict");
        }
        git(cwd, &["switch", "--track", target]).await?
    } else {
        git(cwd, &["switch", "--guess", target]).await?
    };
    let oid = git(cwd, &["rev-parse", "HEAD"]).await.unwrap_or_default().trim().to_string();
    Ok(json!({ "branch": target, "message": out.trim(), "oid": oid }))
}

/// Create a new branch from a base (defaults to HEAD) and switch to it.
/// Both the new name and the base are client-supplied, so they are validated
/// as plain refs — a base of `--detach` must never reach git as an option.
pub async fn create_branch(cwd: &Path, branch: &str, base: Option<&str>) -> Result<Value> {
    let branch = branch.trim();
    if !valid_ref_name(branch) {
        bail!("invalid-branch");
    }
    let base = base.map(str::trim).filter(|b| !b.is_empty());
    if let Some(b) = base {
        if !valid_ref_name(b) {
            bail!("invalid-base");
        }
    }
    let exists = git(cwd, &["show-ref", "--verify", &format!("refs/heads/{branch}")])
        .await
        .is_ok();
    if exists {
        bail!("branch-exists");
    }
    let mut args: Vec<&str> = vec!["switch", "--create", branch];
    if let Some(b) = base {
        args.push(b);
    }
    let out = git(cwd, &args).await?;
    let oid = git(cwd, &["rev-parse", "HEAD"]).await.unwrap_or_default().trim().to_string();
    Ok(json!({ "branch": branch, "message": out.trim(), "oid": oid }))
}

/// Discard ONE path's uncommitted changes. The host decides from its own
/// status read: conflicted paths are refused, untracked go through
/// `git clean -f -d` (never `-x`, so ignored files are untouched), tracked
/// through `git restore --staged --worktree`. There is no "discard all".
pub async fn discard(cwd: &Path, path: &str) -> Result<Value> {
    let status = git(cwd, &["status", "--porcelain=v2", "-z", "--", path]).await?;
    let entries = parse_porcelain_v2(&status);
    let entry = entries.first().ok_or_else(|| anyhow!("no-changes"))?;
    let x = entry["x"].as_str().unwrap_or(".");
    let y = entry["y"].as_str().unwrap_or(".");

    // Unmerged / conflict -> must be resolved in a terminal.
    if x == "U" || y == "U" || x == "A" && y == "A" {
        bail!("discard-conflict");
    }

    // Untracked entries are parsed as x='.' / y='?' (worktree-only); see
    // parse_porcelain_v2. Keep the old check as a fallback for safety.
    let untracked = y == "?" || x == "?";
    let out = if untracked {
        // clean -f -d (never -x: ignored files stay untouched)
        git(cwd, &["clean", "-f", "-d", "--", path]).await?
    } else {
        git(cwd, &["restore", "--staged", "--worktree", "--", path]).await?
    };
    Ok(json!({ "message": out.trim() }))
}

// ---------------------------------------------------------------------------
// AI-drafted commit message (port of dsh-git `generateMessage`)
// ---------------------------------------------------------------------------
// One auxiliary model call over the diff of the selected scope. It deliberately
// does NOT go through Session/Agent: no event log rows, no message history, no
// tool approvals — the result only fills the commit textarea in the UI.

const LLM_DIFF_MAX_CHARS: usize = 12_000;
const LLM_STAT_MAX_CHARS: usize = 2_000;
const LLM_TIMEOUT: Duration = Duration::from_secs(120);

/// Clamp at a character boundary (not a byte boundary) so UTF-8 paths and
/// messages can never be cut in half.
fn clamp_for_model(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("\n… (truncated)");
    out
}

fn generation_prompt(stat: &str, diff: &str, language: Option<&str>) -> (String, String) {
    let mut rules: Vec<String> = vec![
        "You write one git commit message for the change set below.",
        "Rules:",
        "- Reply with the commit message only: no preamble, no quotes, no Markdown fences.",
        "- One imperative subject line under 72 characters; add a short body only when the change needs it.",
        "- Describe what changed and why, not how.",
    ].into_iter().map(str::to_string).collect();
    match language {
        None => rules.push(
            "- Write in the language already used by the codebase's comments and existing commit subjects.".to_string()
        ),
        Some(lang) => rules.push(format!(
            "- Write the entire commit message — subject and body — in {lang}, and in no other language. The user chose this language explicitly, so it overrides the diff, the code comments and the existing commit subjects even when those are written in a different one. Do not translate the message back."
        )),
    }
    let system = rules.join("\n");
    let body = format!(
        "## Diffstat\n{}\n\n## Diff\n{}",
        if stat.is_empty() { "(unavailable)" } else { stat },
        if diff.is_empty() { "(empty)" } else { diff },
    );
    (system, body)
}

/// Read `git diff [--cached] --stat/--no-ext-diff` for one scope. `--no-ext-diff`
/// keeps an external diff program from opening a GUI and blocking the request.
async fn read_diff(cwd: &Path, cached: bool) -> Result<(String, String)> {
    let scope: &[&str] = if cached { &["--cached"] } else { &[] };
    let mut stat_args: Vec<&str> = vec!["diff"];
    stat_args.extend_from_slice(scope);
    stat_args.extend_from_slice(&["--stat", "--no-ext-diff"]);
    let mut diff_args: Vec<&str> = vec!["diff"];
    diff_args.extend_from_slice(scope);
    diff_args.push("--no-ext-diff");
    Ok((
        git(cwd, &stat_args).await?.trim().to_string(),
        git(cwd, &diff_args).await?.trim().to_string(),
    ))
}

async fn read_diff_for_mode(cwd: &Path, mode: &str) -> Result<(String, String)> {
    match mode {
        "staged" => read_diff(cwd, true).await,
        "unstaged" => read_diff(cwd, false).await,
        "all" => {
            let (staged_stat, staged_diff) = read_diff(cwd, true).await?;
            let (worktree_stat, worktree_diff) = read_diff(cwd, false).await?;
            let stat = [staged_stat, worktree_stat]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let diff = [staged_diff, worktree_diff]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            Ok((stat, diff))
        }
        _ => bail!("invalid-mode"),
    }
}

/// Draft a commit message for `mode` ("staged" | "unstaged" | "all") using the
/// configured model directly. `language` is an optional plain language name;
/// when absent the model follows the repository's own conventions.
pub async fn generate_message(
    cwd: &Path,
    cfg: &AppConfig,
    mode: &str,
    language: Option<&str>,
    limiter: Option<&crate::agent::ratelimit::RateLimiter>,
) -> Result<Value> {
    if !matches!(mode, "staged" | "unstaged" | "all") {
        bail!("invalid-mode");
    }
    if cfg.provider == "faux" {
        bail!("演示模型不支持 AI 生成，请在设置里切换到真实模型");
    }
    let language = language.map(str::trim).filter(|s| !s.is_empty() && *s != "auto");
    if let Some(lang) = language {
        // Keep this a plain language name — it is interpolated into the system
        // prompt, so reject anything that could smuggle in instructions.
        if lang.chars().count() > 60
            || lang.chars().any(|c| {
                c.is_control() || matches!(c, ':' | '"' | '\'' | '\\' | '\n' | '\r')
            })
        {
            bail!("invalid-language");
        }
    }

    let (stat, diff) = read_diff_for_mode(cwd, mode).await?;
    if diff.is_empty() {
        bail!("no-changes");
    }
    let (system, body) = generation_prompt(
        &clamp_for_model(&stat, LLM_STAT_MAX_CHARS),
        &clamp_for_model(&diff, LLM_DIFF_MAX_CHARS),
        language,
    );

    let (provider, model) = crate::session::build_openai_provider(cfg)?;
    let mut ctx = AiContext::new(vec![AiMessage::User(UserMessage::new(
        UserContent::Text(body),
        now_ms(),
    ))]);
    ctx.system_prompt = Some(system);
    let mut opts = SimpleStreamOptions::default();
    opts.api_key = if cfg.api_key.is_empty() {
        None
    } else {
        Some(cfg.api_key.clone())
    };
    opts.timeout = Some(LLM_TIMEOUT);
    opts.stream_idle_timeout = Some(Duration::from_secs(cfg.stream_idle_timeout_secs.max(30)));
    // One bounded attempt; a draft is cheap enough that a retry storm is worse
    // than asking the user to click again. Room for reasoning models to think.
    opts.max_retries = Some(0);
    opts.max_tokens = Some(8192);

    // Same per-model throttle as the chat turn: a draft is a real request and
    // must not burst past a low-frequency endpoint. A cancelled run (or an
    // unthrottled profile) skips the wait.
    if let Some(limiter) = limiter {
        let limits = crate::agent::ratelimit::limits_for(
            &cfg.base_url,
            &cfg.model_id,
            &cfg.api_key,
            cfg.min_interval_ms,
            cfg.rpm_per_min,
        );
        limiter.acquire(&limits, Some(&opts.signal)).await;
    }

    let mut source = provider.stream_simple(&model, &ctx, &opts).await;
    let deadline = tokio::time::Instant::now() + LLM_TIMEOUT;
    let mut message = String::new();
    loop {
        let event = tokio::time::timeout_at(deadline, source.next())
            .await
            .map_err(|_| anyhow!("AI 生成超时（120s）"))?;
        let Some(event) = event else { break };
        match event {
            AssistantMessageEvent::TextDelta { delta, .. } => message.push_str(&delta),
            AssistantMessageEvent::Error { error, .. } => {
                let detail = error
                    .error_message
                    .unwrap_or_else(|| "模型返回错误".into());
                bail!("模型返回错误：{}", detail.chars().take(160).collect::<String>());
            }
            AssistantMessageEvent::Done { .. } => break,
            _ => {}
        }
    }
    let message = message.trim().to_string();
    if message.is_empty() {
        bail!("模型未返回提交信息");
    }
    Ok(json!({ "message": message, "mode": mode }))
}
