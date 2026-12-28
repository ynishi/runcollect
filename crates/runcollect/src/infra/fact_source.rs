//! Adapter implementing [`FactSource`]: asks git, GitHub and the ledgers of
//! `tokenprobe`, and translates the answers to facts.
//!
//! ```text
//! git fetch, log, diff, blame ──> Commit, LinesRemoved, Reverted
//! gh pr list, gh pr view ───────> Pull
//! gh run list, gh run view ─────> Checked
//! tokenprobe rows ──────────────> Call, SessionCommit
//! ```
//!
//! It tells what is so and not what it means: no title and no label is read. The
//! subject of a commit is taken only to know it again after a rebase
//! ([`Authored`]).
//!
//! - The default branch is that of `origin`, after a fetch. What is checked out
//!   does not matter.
//! - A commit that is held is not asked for again, and neither are the commits
//!   of a pull request that its source did not change since. What was held before
//!   the authors were asked for is asked for once more.
//! - White space and moves of a whole file remove no line.
//! - A commit takes another one back when its message has a line
//!   `This reverts commit <hash>`, as `git revert` writes it.
//! - Which runs are taken is said by [`checks_to_take`]. The others are asked for
//!   again. Of a run that was started again, the first attempt is asked for too.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use runcollect_core::app::{AppError, FactSource};
use runcollect_core::entry::{Account, CallId, Mark};
use runcollect_core::fact::{
    Authored, Fact, FactBook, FactKey, Intake, PullEnd, Run, RunEnd, Stream, checks_to_take,
};
use runcollect_core::item::Tie;
use runcollect_core::object::At;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::git_source::GitRepo;
use super::token_source::{
    each_row, is_call, parse_account, parse_call_id, parse_cost_lines, parse_rfc3339_unix,
    parse_tags, parse_timestamp, parse_token_counts, tag_value,
};

/// The most pull requests and runs asked for at once.
const LIMIT: usize = 1000;

/// Asks the outside for facts.
#[derive(Debug, Clone)]
pub struct OutsideSource {
    repos: Vec<GitRepo>,
    ledgers: Vec<PathBuf>,
    now: At,
}

impl OutsideSource {
    /// Ask for `repos` and read `ledgers`, at the time `now`.
    pub fn new(repos: Vec<GitRepo>, ledgers: Vec<PathBuf>, now: At) -> Self {
        Self {
            repos,
            ledgers,
            now,
        }
    }
}

impl FactSource for OutsideSource {
    fn ask(&self, book: &FactBook) -> Result<Vec<Intake>, AppError> {
        let mut intakes = Vec::new();
        let mut told = |stream: Stream, facts: Vec<Fact>| {
            intakes.push(Intake {
                stream,
                heard_at: self.now,
                facts,
            });
        };
        for repo in &self.repos {
            // The id of a repository is its name in lower case, as GitHub does
            // not tell names apart by case.
            let id = repo.name.as_str().to_lowercase();
            let commits = ask_commits(&repo.path, &id, book)?;
            told(Stream::Commits(id.clone()), commits);
            let pulls = ask_pulls(repo.name.as_str(), &id, book)?;
            told(Stream::Pulls(id.clone()), pulls);
            let checks = ask_checks(repo.name.as_str(), &id, book)?;
            told(Stream::Checks(id), checks);
        }
        if !self.ledgers.is_empty() {
            told(Stream::Ledger, read_ledgers(&self.ledgers)?);
        }
        Ok(intakes)
    }
}

/// The output of a command that has to succeed.
fn run<I: AsRef<OsStr>>(
    command: &str,
    args: impl IntoIterator<Item = I>,
) -> Result<String, AppError> {
    let args: Vec<I> = args.into_iter().collect();
    let shown = args
        .iter()
        .take(4)
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let output = Command::new(command)
        .args(&args)
        .output()
        .map_err(|err| AppError::GitSource(format!("failed to spawn {command}: {err}")))?;
    if !output.status.success() {
        return Err(AppError::GitSource(format!(
            "{command} {shown} … failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git(path: &Path, args: &[&str]) -> Result<String, AppError> {
    let base = [
        OsStr::new("-c"),
        OsStr::new("core.quotepath=off"),
        OsStr::new("-C"),
    ];
    let args = args.iter().map(OsStr::new);
    run(
        "git",
        base.into_iter().chain([path.as_os_str()]).chain(args),
    )
}

// ============================================================================
// git
// ============================================================================

/// A commit as `git log` tells it.
struct Logged {
    hash: String,
    at: At,
    authored: Authored,
    parents: Vec<String>,
    reverts: Vec<String>,
    lines_written: u64,
}

fn ask_commits(path: &Path, repo: &str, book: &FactBook) -> Result<Vec<Fact>, AppError> {
    git(path, &["fetch", "--quiet", "origin"])?;
    let head = git(path, &["symbolic-ref", "refs/remotes/origin/HEAD"]).map_or_else(
        |_| "refs/remotes/origin/main".to_string(),
        |name| name.trim().to_string(),
    );
    let log = git(
        path,
        &[
            "log",
            "--reverse",
            "-w",
            "-M",
            "--numstat",
            "--format=%x1e%H%x1f%ct%x1f%at%x1f%P%x1f%B%x1f",
            &head,
        ],
    )?;
    let commits = parse_log(&log)?;
    let hashes: Vec<&str> = commits.iter().map(|commit| commit.hash.as_str()).collect();
    let mut facts = Vec::new();
    for commit in &commits {
        let held = book.get(&FactKey::Commit(repo.to_string(), commit.hash.clone()));
        if matches!(
            held,
            Some(Fact::Commit {
                authored: Some(_),
                ..
            })
        ) {
            continue;
        }
        facts.push(Fact::Commit {
            repo: repo.to_string(),
            hash: commit.hash.clone(),
            at: commit.at,
            lines_written: commit.lines_written,
            authored: Some(commit.authored.clone()),
        });
        // Only its author was not asked for: what it did is held.
        if held.is_some() {
            continue;
        }
        for given in &commit.reverts {
            if let Some(of) = hashes.iter().find(|hash| hash.starts_with(given.as_str())) {
                facts.push(Fact::Reverted {
                    repo: repo.to_string(),
                    by: commit.hash.clone(),
                    of: (*of).to_string(),
                });
            }
        }
        // What a merge removes, the commits it brings in have removed.
        if let [parent] = commit.parents.as_slice() {
            for (of, lines) in lines_removed(path, parent, &commit.hash)? {
                facts.push(Fact::LinesRemoved {
                    repo: repo.to_string(),
                    by: commit.hash.clone(),
                    of,
                    lines,
                });
            }
        }
    }
    Ok(facts)
}

fn parse_log(log: &str) -> Result<Vec<Logged>, AppError> {
    let mut commits = Vec::new();
    for record in log.split('\x1e').filter(|record| !record.trim().is_empty()) {
        let fields: Vec<&str> = record.splitn(6, '\x1f').collect();
        let &[hash, at, authored_at, parents, message, numbers] = fields.as_slice() else {
            return Err(AppError::GitSource(
                "unexpected output of git log".to_string(),
            ));
        };
        let seconds = |text: &str| {
            text.parse::<u64>()
                .map_err(|_| AppError::GitSource(format!("git log gives no time for {hash}")))
        };
        // `<added>\t<removed>\t<file>`, with `-` for a file that is not text.
        let added = |line: &str| line.split('\t').next().and_then(|n| n.parse::<u64>().ok());
        commits.push(Logged {
            hash: hash.to_string(),
            at: At(seconds(at)?),
            authored: Authored {
                at: At(seconds(authored_at)?),
                subject: first_line(message),
            },
            parents: parents
                .split_whitespace()
                .map(ToString::to_string)
                .collect(),
            reverts: message.lines().filter_map(reverted_by_line).collect(),
            lines_written: numbers.lines().filter_map(added).sum(),
        });
    }
    Ok(commits)
}

/// The first line of a message, without the white space at its end.
fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or("").trim_end().to_string()
}

/// The hash in a line `This reverts commit <hash>.`
fn reverted_by_line(line: &str) -> Option<String> {
    let hash: String = line
        .trim()
        .strip_prefix("This reverts commit ")?
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    (hash.len() >= 7).then_some(hash)
}

/// How many lines the commit removed, by the commit that had written them.
fn lines_removed(
    path: &Path,
    parent: &str,
    commit: &str,
) -> Result<BTreeMap<String, u64>, AppError> {
    let diff = git(
        path,
        &[
            "diff",
            "-w",
            "-M",
            "-U0",
            "--no-color",
            "--no-ext-diff",
            parent,
            commit,
        ],
    )?;
    let mut removed = BTreeMap::new();
    for (file, ranges) in removed_ranges(&diff) {
        let mut args = vec!["blame", "-w", "--incremental"];
        let ranges: Vec<String> = ranges
            .iter()
            .map(|(from, n)| format!("-L{from},+{n}"))
            .collect();
        args.extend(ranges.iter().map(String::as_str));
        args.extend([parent, "--", &file]);
        for (hash, lines) in git(path, &args)?.lines().filter_map(blamed) {
            *removed.entry(hash.to_string()).or_default() += lines;
        }
    }
    Ok(removed)
}

/// The commit and the number of lines of a group in `git blame --incremental`:
/// `<hash> <line then> <line now> <number of lines>`.
fn blamed(line: &str) -> Option<(&str, u64)> {
    let mut words = line.split(' ');
    let hash = words
        .next()
        .filter(|hash| hash.len() >= 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
    let numbers: Vec<u64> = words.map(str::parse).collect::<Result<_, _>>().ok()?;
    match numbers.as_slice() {
        [_, _, lines] => Some((hash, *lines)),
        _ => None,
    }
}

/// The lines a diff without context removes: file by file, where each group
/// begins in the old file and how many they are.
fn removed_ranges(diff: &str) -> BTreeMap<String, Vec<(u64, u64)>> {
    let mut ranges: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let mut file: Option<&str> = None;
    // The lines of a group can look like a header, so they are counted off.
    let mut left = 0_u64;
    for line in diff.lines() {
        if left > 0 && (line.starts_with('-') || line.starts_with('+')) {
            left -= 1;
        } else if let Some(name) = line.strip_prefix("--- ") {
            // A name with a space in it ends with a tab.
            file = name
                .strip_prefix("a/")
                .map(|name| name.trim_end_matches('\t'));
        } else if let Some(header) = line.strip_prefix("@@ -") {
            let mut parts = header.split(' ');
            let old = parts.next().and_then(range_of);
            let new = parts
                .next()
                .and_then(|part| range_of(part.trim_start_matches('+')));
            let (Some((from, removed)), Some((_, added))) = (old, new) else {
                continue;
            };
            left = removed + added;
            if let Some(file) = file.filter(|_| removed > 0) {
                ranges
                    .entry(file.to_string())
                    .or_default()
                    .push((from, removed));
            }
        }
    }
    ranges
}

/// `<from>,<count>`, or `<from>` for one line.
fn range_of(part: &str) -> Option<(u64, u64)> {
    match part.split_once(',') {
        Some((from, count)) => Some((from.parse().ok()?, count.parse().ok()?)),
        None => Some((part.parse().ok()?, 1)),
    }
}

// ============================================================================
// GitHub
// ============================================================================

fn gh<T: DeserializeOwned>(args: &[&str]) -> Result<T, AppError> {
    let shown = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    serde_json::from_str(&run("gh", args)?)
        .map_err(|err| AppError::GitSource(format!("invalid output of gh {shown}: {err}")))
}

fn time(text: &str) -> Result<At, AppError> {
    parse_rfc3339_unix(text)
        .map(At)
        .ok_or_else(|| AppError::GitSource(format!("gh gives a time that is none: {text}")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullDto {
    number: u64,
    created_at: String,
    updated_at: String,
    closed_at: Option<String>,
    merged_at: Option<String>,
    merge_commit: Option<OidDto>,
    head_ref_name: String,
    closing_issues_references: Vec<IssueDto>,
}

#[derive(Debug, Deserialize)]
struct OidDto {
    oid: String,
}

#[derive(Debug, Deserialize)]
struct IssueDto {
    number: u64,
}

#[derive(Debug, Deserialize)]
struct CommitsDto {
    commits: Vec<PullCommitDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullCommitDto {
    oid: String,
    authored_date: String,
    message_headline: String,
    message_body: String,
}

/// The first line of a message that GitHub gives in two parts. It cuts a long one
/// with `…` at the end of the headline, and the body goes on after another `…`.
fn joined_subject(headline: &str, body: &str) -> String {
    match (headline.strip_suffix('…'), body.strip_prefix('…')) {
        (Some(begin), Some(rest)) => first_line(&format!("{begin}{rest}")),
        _ => first_line(headline),
    }
}

fn ask_pulls(name: &str, repo: &str, book: &FactBook) -> Result<Vec<Fact>, AppError> {
    let limit = LIMIT.to_string();
    let fields = "number,createdAt,updatedAt,closedAt,mergedAt,mergeCommit,headRefName,\
                  closingIssuesReferences";
    let pulls: Vec<PullDto> = gh(&[
        "pr", "list", "--repo", name, "--state", "all", "--limit", &limit, "--json", fields,
    ])?;
    if pulls.len() == LIMIT {
        return Err(AppError::GitSource(format!(
            "{name} has {LIMIT} pull requests or more, and not all of them can be asked for"
        )));
    }
    let mut facts = Vec::new();
    for pull in pulls {
        let updated = time(&pull.updated_at)?;
        let held = book.get(&FactKey::Pull(repo.to_string(), pull.number));
        let is_as_held = matches!(
            held,
            Some(Fact::Pull { updated_at, commits, authored, .. })
                if *updated_at == updated
                    && commits.iter().all(|hash| authored.contains_key(hash))
        );
        if is_as_held {
            continue;
        }
        let number = pull.number.to_string();
        let told: CommitsDto = gh(&["pr", "view", &number, "--repo", name, "--json", "commits"])?;
        let mut commits = Vec::new();
        let mut authored = BTreeMap::new();
        for commit in told.commits {
            let made = Authored {
                at: time(&commit.authored_date)?,
                subject: joined_subject(&commit.message_headline, &commit.message_body),
            };
            authored.insert(commit.oid.clone(), made);
            commits.push(commit.oid);
        }
        let end = match (&pull.merged_at, pull.merge_commit, &pull.closed_at) {
            (Some(at), Some(commit), _) => PullEnd::Merged {
                at: time(at)?,
                commit: commit.oid,
            },
            (_, _, Some(at)) => PullEnd::Closed { at: time(at)? },
            (_, _, None) => PullEnd::Open,
        };
        facts.push(Fact::Pull {
            repo: repo.to_string(),
            number: pull.number,
            opened_at: time(&pull.created_at)?,
            updated_at: updated,
            branch: pull.head_ref_name,
            commits,
            authored,
            closes: pull
                .closing_issues_references
                .iter()
                .map(|issue| issue.number)
                .collect(),
            end,
        });
    }
    Ok(facts)
}

const RUN_FIELDS: &str = "databaseId,attempt,headBranch,headSha,status,conclusion,createdAt";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunDto {
    database_id: u64,
    attempt: u32,
    head_branch: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    created_at: String,
}

impl RunDto {
    fn into_run(self, repo: &str) -> Result<Run, AppError> {
        let end = match self.conclusion.as_deref() {
            _ if self.status != "completed" => RunEnd::NotYet,
            Some("success") => RunEnd::Verdict(true),
            Some("failure" | "timed_out" | "startup_failure") => RunEnd::Verdict(false),
            _ => RunEnd::NoVerdict,
        };
        Ok(Run {
            repo: repo.to_string(),
            run: self.database_id,
            attempt: self.attempt,
            branch: self.head_branch,
            commit: self.head_sha,
            at: time(&self.created_at)?,
            end,
        })
    }
}

fn ask_checks(name: &str, repo: &str, book: &FactBook) -> Result<Vec<Fact>, AppError> {
    let limit = LIMIT.to_string();
    let runs: Vec<RunDto> = gh(&[
        "run", "list", "--repo", name, "--limit", &limit, "--json", RUN_FIELDS,
    ])?;
    let holds = |run: u64| {
        book.get(&FactKey::Checked(repo.to_string(), run, 1))
            .is_some()
    };
    // The newest come first: with one that is held among them, none is missing.
    if runs.len() == LIMIT && !runs.iter().any(|run| holds(run.database_id)) {
        return Err(AppError::GitSource(format!(
            "{name} has {LIMIT} runs or more that were not heard of, and not all can be asked for"
        )));
    }
    let mut asked = Vec::new();
    for run in runs {
        if run.attempt > 1 && !holds(run.database_id) {
            let id = run.database_id.to_string();
            let first: RunDto = gh(&[
                "run",
                "view",
                &id,
                "--repo",
                name,
                "--attempt",
                "1",
                "--json",
                RUN_FIELDS,
            ])?;
            asked.push(first.into_run(repo)?);
        }
        asked.push(run.into_run(repo)?);
    }
    Ok(checks_to_take(&asked))
}

// ============================================================================
// Ledgers
// ============================================================================

/// The calls of the ledgers, and the commits of their sessions.
///
/// When a commit was made is the time of the call that asked for the tool call
/// that made it, or that of the label naming it. The earliest is taken.
pub fn read_ledgers(paths: &[PathBuf]) -> Result<Vec<Fact>, AppError> {
    let mut calls: BTreeMap<CallId, Fact> = BTreeMap::new();
    let mut made: BTreeMap<(String, String), At> = BTreeMap::new();
    let mut by_tool: Vec<(String, CallId, Vec<String>)> = Vec::new();
    for path in paths {
        each_row(path, |line_no, obj| {
            let wrong = |what: String| {
                AppError::TokenSource(format!("{what} on line {line_no} of {}", path.display()))
            };
            let session = text(obj, "session").unwrap_or_default();
            for (commit, at) in labelled_commits(obj) {
                let earliest = made.entry((session.to_string(), commit)).or_insert(at);
                *earliest = at.min(*earliest);
            }
            if !is_call(obj) {
                let commits = commits_made(obj);
                if let Some(call) = text(obj, "asked_by").filter(|_| !commits.is_empty()) {
                    by_tool.push((session.to_string(), CallId(call.to_string()), commits));
                }
                return Ok(());
            }
            let call = parse_call_id(obj)
                .map_err(wrong)?
                .map(CallId)
                .ok_or_else(|| wrong("a call without an id".to_string()))?;
            let at = parse_timestamp(obj)
                .map(At)
                .ok_or_else(|| wrong("a call without a time".to_string()))?;
            let account = Some(parse_account(obj))
                .filter(|account| !account.is_empty() && account != "unlabelled")
                .map(Account);
            let fact = Fact::Call {
                call: call.clone(),
                at,
                session: session.to_string(),
                model: text(obj, "model").unwrap_or_default().to_string(),
                tokens: parse_token_counts(obj).map_err(wrong)?,
                lines: parse_cost_lines(obj).map_err(wrong)?,
                account,
                marks: marks_of(
                    &parse_tags(obj, line_no, path)?,
                    text(obj, "worktree"),
                    text(obj, "branch"),
                ),
            };
            match calls.insert(call.clone(), fact) {
                None => Ok(()),
                Some(_) => Err(wrong(format!("call `{}` is in the ledgers twice", call.0))),
            }
        })?;
    }
    for (session, call, commits) in by_tool {
        if let Some(Fact::Call { at, .. }) = calls.get(&call) {
            for commit in commits {
                let earliest = made.entry((session.clone(), commit)).or_insert(*at);
                *earliest = (*at).min(*earliest);
            }
        }
    }
    let made = made
        .into_iter()
        .map(|((session, commit), at)| Fact::SessionCommit {
            session,
            commit,
            at,
        });
    Ok(calls.into_values().chain(made).collect())
}

fn text<'a>(obj: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    obj.get(name).and_then(Value::as_str)
}

/// A hash as a mark gives it, in lower case. `None` for a word that is no hash.
fn hash_of(word: &str) -> Option<String> {
    let is_hash = (4..=64).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit());
    is_hash.then(|| word.to_ascii_lowercase())
}

/// The commits the labels of a row name, and when each label was given.
fn labelled_commits(obj: &Map<String, Value>) -> Vec<(String, At)> {
    let tags = obj
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    tags.filter_map(|tag| {
        let commit = tag_value(tag.get("tag")?.as_str()?, "#commit:").and_then(hash_of)?;
        let from = tag.get("from")?.as_array()?;
        let given = from
            .iter()
            .filter_map(|from| parse_rfc3339_unix(from.get("at")?.as_str()?));
        Some((commit, At(given.min()?)))
    })
    .collect()
}

/// The commits a tool call made.
fn commits_made(obj: &Map<String, Value>) -> Vec<String> {
    let made = obj
        .get("made")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    made.filter_map(|made| hash_of(made.get("commit")?.as_str()?))
        .collect()
}

/// What the tags say of the work the call was for, and the names of the worktree
/// and the branch it was made in. A number and a name hold only beside the name
/// of one repository.
fn marks_of(tags: &[String], worktree: Option<&str>, branch: Option<&str>) -> Vec<Mark> {
    let mut repos: Vec<String> = tags
        .iter()
        .filter_map(|tag| tag_value(tag, "#repo:"))
        .map(str::to_lowercase)
        .collect();
    repos.sort_unstable();
    repos.dedup();
    let mut marks: Vec<Mark> = tags
        .iter()
        .filter_map(|tag| {
            if let Some(key) = tag_value(tag, "#commit:").and_then(hash_of) {
                return Some(Mark {
                    tie: Tie::Commit,
                    repo: String::new(),
                    key,
                });
            }
            let (tie, number) = match tag_value(tag, "#pr:") {
                Some(number) => (Tie::PullRequest, number),
                None => (Tie::Issue, tag_value(tag, "#issue:")?),
            };
            let [repo] = repos.as_slice() else {
                return None;
            };
            number.bytes().all(|b| b.is_ascii_digit()).then(|| Mark {
                tie,
                repo: repo.clone(),
                key: number.to_string(),
            })
        })
        .collect();
    if let [repo] = repos.as_slice() {
        let names = [(Tie::Worktree, worktree), (Tie::Branch, branch)];
        marks.extend(names.into_iter().filter_map(|(tie, name)| {
            Some(Mark {
                tie,
                repo: repo.clone(),
                key: name.filter(|name| !name.is_empty())?.to_string(),
            })
        }));
    }
    marks.sort_unstable();
    marks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_that_looks_like_a_header_is_a_removed_line() {
        let diff = "diff --git a/x y.md b/x y.md\n--- a/x y.md\t\n+++ b/x y.md\t\n\
                    @@ -3,2 +2,0 @@ title\n--- a/other\n-@@ -9 +9 @@\n@@ -8 +6 @@\n-old\n+new\n";
        let expected = BTreeMap::from([("x y.md".to_string(), vec![(3, 2), (8, 1)])]);
        assert_eq!(removed_ranges(diff), expected);
    }

    #[test]
    fn a_new_file_removes_nothing() {
        let diff = "--- /dev/null\n+++ b/new\n@@ -0,0 +1,2 @@\n+one\n+two\n";
        assert!(removed_ranges(diff).is_empty());
    }

    #[test]
    fn only_the_line_git_writes_is_a_revert() {
        assert_eq!(
            reverted_by_line("This reverts commit 0123456789abcdef."),
            Some("0123456789abcdef".to_string())
        );
        assert_eq!(reverted_by_line("Revert \"a change\""), None);
    }

    #[test]
    fn a_subject_is_the_same_from_git_and_from_github() {
        let log = "\x1eabc\x1f20\x1f10\x1fparent\x1fa long subject that goes on\n\nBody\n\x1f\n\n3\t1\tfile\n";
        let logged = parse_log(log).expect("a log");
        assert_eq!((logged[0].at, logged[0].lines_written), (At(20), 3));
        assert_eq!(logged[0].authored.at, At(10));

        let subject = joined_subject("a long subject that…", "… goes on\n\nBody");
        assert_eq!(logged[0].authored.subject, subject);
        assert_eq!(joined_subject("wait…", "Body"), "wait…");
    }

    #[test]
    fn a_number_or_a_name_without_one_repository_is_no_mark() {
        let tags = |tags: &[&str]| tags.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(marks_of(&tags(&["#issue:5"]), Some("x"), Some("feat/x")).is_empty());
        assert!(
            marks_of(
                &tags(&["#issue:5", "#repo:a/b", "#repo:a/c"]),
                Some("x"),
                None
            )
            .is_empty()
        );
        let marks = marks_of(
            &tags(&["#issue:5", "#repo:A/b", "#commit:ABCDEF1", "#commit:HEAD"]),
            Some("x"),
            Some("feat/x"),
        );
        let expected = [
            (Tie::Commit, "", "abcdef1"),
            (Tie::Issue, "a/b", "5"),
            (Tie::Worktree, "a/b", "x"),
            (Tie::Branch, "a/b", "feat/x"),
        ];
        let found: Vec<_> = marks
            .iter()
            .map(|mark| (mark.tie, mark.repo.as_str(), mark.key.as_str()))
            .collect();
        assert_eq!(found, expected);
    }
}
