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
    each_row, given_tags, is_call, parse_account, parse_call_id, parse_cost_lines,
    parse_rfc3339_unix, parse_tags, parse_timestamp, parse_token_counts, tag_value,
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
                marks: marks_of(obj, &parse_tags(obj, line_no, path)?).map_err(wrong)?,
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

/// A name of the work a call was for: that of a worktree or of a branch, and the
/// repository it is one of, when that is told. The same name in two is two.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Name {
    tie: Tie,
    name: String,
    repo: Option<String>,
}

/// A step of the ledger that tells of the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// What was worked on, by the call or by those of its prompt.
    WorkedOn,
    /// Where the call was made.
    MadeIn,
    /// The branch it was made on.
    Branch,
}

/// What the ledger tells of a piece of work: its name, unless the repository alone is
/// told, and its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    name: Option<(Tie, String)>,
    repo: Option<String>,
}

/// What the `work` of a row says a call was for: the candidates of one step, more than
/// one when the ledger does not say which.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Work {
    step: Step,
    candidates: Vec<Candidate>,
}

impl Work {
    /// The `work` of the row, or `None` when it says nothing. The error says what is
    /// wrong: a form that is not known is not taken for one that says nothing.
    fn of(obj: &Map<String, Value>) -> Result<Option<Work>, String> {
        let work = match obj.get("work") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Object(work)) => work,
            Some(_) => return Err("a `work` that is no object".to_string()),
        };
        let step = match text(work, "rests_on") {
            Some("worked_on" | "prompt") => Step::WorkedOn,
            Some("made_in") => Step::MadeIn,
            Some("branch") => Step::Branch,
            _ => return Err("a `work` that rests on nothing that is known".to_string()),
        };
        let candidates = match work.get("several") {
            None => vec![Self::candidate(work, step)?],
            Some(Value::Array(several)) if several.len() > 1 => {
                if ["worktree", "branch", "repo"]
                    .iter()
                    .any(|it| work.contains_key(*it))
                {
                    return Err("a `work` that names one and several".to_string());
                }
                let one = |value: &Value| match value {
                    Value::Object(one) => Self::candidate(one, step),
                    _ => Err("a candidate in `work` that is no object".to_string()),
                };
                several.iter().map(one).collect::<Result<_, _>>()?
            }
            Some(_) => return Err("a `several` in `work` that is not several".to_string()),
        };
        Ok(Some(Work { step, candidates }))
    }

    fn candidate(obj: &Map<String, Value>, step: Step) -> Result<Candidate, String> {
        let word = |member: &str| match obj.get(member) {
            None => Ok(None),
            Some(Value::String(word)) if !word.is_empty() => Ok(Some(word.clone())),
            Some(_) => Err("a name in `work` that is empty or no text".to_string()),
        };
        let name = match (word("worktree")?, word("branch")?) {
            (None, None) => None,
            (Some(name), None) if step != Step::Branch => Some((Tie::Worktree, name)),
            (None, Some(name)) if step == Step::Branch => Some((Tie::Branch, name)),
            _ => return Err("a `work` with a name it does not rest on".to_string()),
        };
        let repo = word("repo")?.map(|repo| repo.to_lowercase());
        if name.is_none() && (repo.is_none() || step == Step::Branch) {
            return Err("a `work` that names nothing".to_string());
        }
        Ok(Candidate { name, repo })
    }

    /// The one repository of all its candidates.
    fn repo(&self) -> Option<&str> {
        let first = self.candidates.first()?.repo.as_deref()?;
        let is_first = |one: &Candidate| one.repo.as_deref() == Some(first);
        self.candidates.iter().all(is_first).then_some(first)
    }
}

/// The names of worktrees and of branches that say what a call was for. The first of
/// these that names any decides:
///
/// ```text
/// a tag of a person or an agent    `#worktree:<name>`, `#branch:<name>`
/// `work` of the row                what the ledger works out; every candidate when
///                                  there are several
/// `worktree`, `branch` of the row  where the call was made
/// ```
///
/// Where a call was made is asked last: a session in the main checkout can work on a
/// worktree by its path. When the work is on the worktree the call was made in, the
/// branch of that place is a name of it too: a worktree can hold a branch of another
/// name. The branch is of the repository of that place, which the ledger says only when
/// the work rests on the place.
fn work_names(obj: &Map<String, Value>, work: Option<&Work>) -> Vec<Name> {
    let given = given_names(obj);
    if !given.is_empty() {
        return given;
    }
    // `repo` is that of the place, when it is told.
    let place = |repo: Option<&String>| -> Vec<Name> {
        [(Tie::Worktree, "worktree"), (Tie::Branch, "branch")]
            .into_iter()
            .filter_map(|(tie, member)| {
                Some(Name {
                    tie,
                    name: text(obj, member)?.to_string(),
                    repo: repo.cloned(),
                })
            })
            .collect()
    };
    let Some(work) = work else {
        return place(None);
    };
    if let [Candidate { name, repo }] = work.candidates.as_slice() {
        let is_the_place = match name {
            // Another repository can have a worktree of the same name: the place is the same
            // for sure when the work rests on it, and when no repository is told.
            Some((tie, name)) => {
                *tie == Tie::Worktree
                    && text(obj, "worktree") == Some(name.as_str())
                    && (work.step == Step::MadeIn || repo.is_none())
            }
            None => work.step == Step::MadeIn,
        };
        if is_the_place {
            return place(repo.as_ref());
        }
    }
    // Of one that is told by its repository alone nothing is named: what was worked on
    // is not at the place.
    let named = work.candidates.iter().filter_map(|one| {
        let (tie, name) = one.name.clone()?;
        Some(Name {
            tie,
            name,
            repo: one.repo.clone(),
        })
    });
    named.collect()
}

fn given_names(obj: &Map<String, Value>) -> Vec<Name> {
    given_tags(obj)
        .filter_map(|tag| {
            let named = |tie, prefix| {
                Some(Name {
                    tie,
                    name: tag_value(tag, prefix)?.to_string(),
                    repo: None,
                })
            };
            named(Tie::Worktree, "#worktree:").or_else(|| named(Tie::Branch, "#branch:"))
        })
        .collect()
}

/// The repositories a person or an agent says the call was for, each once. A word that
/// is no `owner/name` names none.
fn given_repos(obj: &Map<String, Value>) -> Vec<String> {
    let mut repos: Vec<String> = given_tags(obj)
        .filter_map(|tag| tag_value(tag, "#repo:"))
        .filter(|repo| repo.contains('/'))
        .map(str::to_lowercase)
        .collect();
    repos.sort_unstable();
    repos.dedup();
    repos
}

/// What a row says of the work its call was for.
///
/// A number and a name hold only beside one repository:
///
/// ```text
/// the tags `#repo` of a person or an agent   several name none
/// the repository beside the name             told by the ledger of the same place
/// the repository of `work`                   for a number or a name that a tag gave
/// ```
///
/// A name the ledger has in another repository than the tags say is no mark: it is not
/// one of theirs.
fn marks_of(obj: &Map<String, Value>, tags: &[String]) -> Result<Vec<Mark>, String> {
    let work = Work::of(obj)?;
    let given = given_repos(obj);
    let repo_beside = |own: Option<&str>| -> Option<String> {
        match (given.as_slice(), own) {
            ([], own) => own.map(str::to_string),
            ([repo], None) => Some(repo.clone()),
            ([repo], Some(own)) => (repo == own).then(|| repo.clone()),
            _ => None,
        }
    };
    // Of a tag that gives a number or a name, the repository is said by another tag or
    // by the ledger, and the word of a person comes before that of the ledger.
    let of_a_tag = match given.as_slice() {
        [] => work.as_ref().and_then(Work::repo).map(str::to_string),
        [repo] => Some(repo.clone()),
        _ => None,
    };
    let is_the_ledgers = given_names(obj).is_empty();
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
            let is_number = number.bytes().all(|b| b.is_ascii_digit());
            is_number.then_some(Mark {
                tie,
                repo: of_a_tag.clone()?,
                key: number.to_string(),
            })
        })
        .collect();
    let named = work_names(obj, work.as_ref()).into_iter();
    marks.extend(named.filter(|one| !one.name.is_empty()).filter_map(|one| {
        let repo = if is_the_ledgers {
            repo_beside(one.repo.as_deref())
        } else {
            of_a_tag.clone()
        };
        Some(Mark {
            tie: one.tie,
            repo: repo?,
            key: one.name,
        })
    }));
    marks.sort_unstable();
    marks.dedup();
    Ok(marks)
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

    /// The marks of a row with these members, as `<tie> <repository> <key>`.
    fn marks(members: &[&str]) -> Vec<String> {
        let row = format!("{{{}}}", members.join(","));
        let row: Map<String, Value> = serde_json::from_str(&row).expect("a row");
        let tags = parse_tags(&row, 1, Path::new("rows")).expect("tags");
        let marks = marks_of(&row, &tags).expect("a row that can be read");
        let tie = |tie| match tie {
            Tie::Commit => "commit",
            Tie::PullRequest => "pr",
            Tie::Issue => "issue",
            Tie::Worktree => "worktree",
            Tie::Branch => "branch",
            Tie::NextCommit => "next",
        };
        let shown = |mark: &Mark| format!("{} {} {}", tie(mark.tie), mark.repo, mark.key);
        marks.iter().map(shown).collect()
    }

    const PLACE: &str = r#""worktree":"here","branch":"feat/long""#;

    #[test]
    fn a_number_or_a_name_without_one_repository_is_no_mark() {
        assert!(marks(&[PLACE, r##""tags":["#issue:5"]"##]).is_empty());
        assert!(marks(&[PLACE, r##""tags":["#issue:5","#repo:a/b","#repo:a/c"]"##]).is_empty());
        assert_eq!(
            marks(&[
                PLACE,
                r##""tags":["#issue:5","#repo:A/b","#commit:ABCDEF1","#commit:HEAD"]"##
            ]),
            [
                "commit  abcdef1",
                "issue a/b 5",
                "worktree a/b here",
                "branch a/b feat/long"
            ]
        );
    }

    #[test]
    fn what_a_call_was_for_comes_before_where_it_was_made() {
        let is_here = ["worktree a/b here", "branch a/b feat/long"];
        for (work, expected) in [
            ("null", is_here.to_vec()),
            (
                r#"{"worktree":"there","rests_on":"worked_on"}"#,
                vec!["worktree a/b there"],
            ),
            (
                r#"{"several":[{"worktree":"a"},{"worktree":"b"}],"rests_on":"prompt"}"#,
                vec!["worktree a/b a", "worktree a/b b"],
            ),
            (
                r#"{"several":[{"branch":"a"},{"branch":"b"}],"rests_on":"branch"}"#,
                vec!["branch a/b a", "branch a/b b"],
            ),
            // The branch of the place names the same work when that is on the worktree there.
            (
                r#"{"worktree":"here","rests_on":"made_in"}"#,
                is_here.to_vec(),
            ),
            (
                r#"{"worktree":"here","rests_on":"worked_on"}"#,
                is_here.to_vec(),
            ),
        ] {
            let work = format!(r#""work":{work}"#);
            assert_eq!(
                marks(&[PLACE, &work, r##""tags":["#repo:a/b"]"##]),
                expected,
                "{work}"
            );
        }
    }

    #[test]
    fn a_name_is_of_the_repository_the_ledger_says_beside_it() {
        for (work, expected) in [
            (
                r#"{"worktree":"x","repo":"A/b","rests_on":"worked_on"}"#,
                vec!["worktree a/b x"],
            ),
            (
                r#"{"branch":"x","repo":"a/b","rests_on":"branch"}"#,
                vec!["branch a/b x"],
            ),
            (
                r#"{"worktree":"here","repo":"a/b","rests_on":"made_in"}"#,
                vec!["worktree a/b here", "branch a/b feat/long"],
            ),
            // One of the same name can be in another repository than the place.
            (
                r#"{"worktree":"here","repo":"a/b","rests_on":"worked_on"}"#,
                vec!["worktree a/b here"],
            ),
            (
                r#"{"several":[{"worktree":"x","repo":"a/b"},{"worktree":"x","repo":"a/c"}],"rests_on":"worked_on"}"#,
                vec!["worktree a/b x", "worktree a/c x"],
            ),
            // One whose repository is not told is none.
            (
                r#"{"several":[{"worktree":"x","repo":"a/b"},{"worktree":"y"}],"rests_on":"worked_on"}"#,
                vec!["worktree a/b x"],
            ),
            (r#"{"worktree":"x","rests_on":"worked_on"}"#, vec![]),
            // The repository of the place is that of its names; one worked on is not.
            (
                r#"{"repo":"a/b","rests_on":"made_in"}"#,
                vec!["worktree a/b here", "branch a/b feat/long"],
            ),
            (r#"{"repo":"a/b","rests_on":"worked_on"}"#, vec![]),
        ] {
            assert_eq!(
                marks(&[PLACE, &format!(r#""work":{work}"#)]),
                expected,
                "{work}"
            );
        }
    }

    #[test]
    fn what_a_person_or_an_agent_says_comes_first() {
        let work = r#""work":{"worktree":"there","repo":"a/b","rests_on":"worked_on"}"#;
        for (tags, expected) in [
            // A tag of the ledger itself is what `work` says already.
            (
                r##"{"tag":"#worktree:there","from":[{"work":{}}]},{"tag":"#repo:a/b","from":[{"work":{}}]}"##,
                vec!["worktree a/b there"],
            ),
            (
                r##"{"tag":"#worktree:said","from":[{"work":{}},{"label":"l"}]}"##,
                vec!["worktree a/b said"],
            ),
            (
                r##"{"tag":"#branch:feat/said","from":[]}"##,
                vec!["branch a/b feat/said"],
            ),
            (r##""#worktree:said""##, vec!["worktree a/b said"]),
            (r##""#issue:5""##, vec!["issue a/b 5", "worktree a/b there"]),
            // It is said to be of another repository, and the name is not one of that.
            (r##""#repo:a/c""##, vec![]),
            (r##""#repo:a/c","#issue:5""##, vec!["issue a/c 5"]),
            (
                r##""#repo:a/c","#issue:5",{"tag":"#repo:a/b","from":[{"work":{}}]}"##,
                vec!["issue a/c 5"],
            ),
            (
                r##""#repo:a/c","#worktree:said""##,
                vec!["worktree a/c said"],
            ),
            (r##""#repo:a/c","#repo:a/b""##, vec![]),
            // No repository is named by a word without its owner.
            (r##""#repo:b""##, vec!["worktree a/b there"]),
        ] {
            let tags = format!(r#""tags":[{tags}]"#);
            assert_eq!(marks(&[PLACE, work, &tags]), expected, "{tags}");
        }
    }

    /// A number and a name of a tag are of one repository, and the ledger names two.
    #[test]
    fn a_tag_beside_several_repositories_of_the_ledger_is_no_mark() {
        let work = |of: &str| {
            format!(
                r#""work":{{"several":[{{"worktree":"x","repo":"a/b"}},{{"worktree":"y","repo":"{of}"}}],"rests_on":"worked_on"}}"#
            )
        };
        let said = r##""tags":["#issue:5","#worktree:said"]"##;
        assert!(marks(&[&work("a/c"), said]).is_empty());
        assert_eq!(
            marks(&[&work("a/b"), said]),
            ["issue a/b 5", "worktree a/b said"]
        );
    }

    #[test]
    fn a_name_that_is_given_twice_is_one_mark() {
        let tags = r##""tags":["#repo:a/b","#worktree:x","#worktree:x"]"##;
        assert_eq!(marks(&[tags]), ["worktree a/b x"]);
    }

    #[test]
    fn a_work_in_a_form_not_known_is_an_error() {
        for work in [
            r#""x""#,
            "{}",
            r#"{"rests_on":"worked_on"}"#,
            r#"{"rests_on":"no_such_step","worktree":"a"}"#,
            r#"{"rests_on":"no_such_step","several":["a","b"]}"#,
            r#"{"rests_on":"worked_on","worktree":""}"#,
            r#"{"rests_on":"worked_on","worktree":1}"#,
            r#"{"rests_on":"worked_on","worktree":"a","branch":"b"}"#,
            r#"{"rests_on":"branch","worktree":"a"}"#,
            r#"{"rests_on":"prompt","worktree":"a","several":["a","b"]}"#,
            r#"{"rests_on":"prompt","several":"a"}"#,
            r#"{"rests_on":"prompt","several":["a"]}"#,
            r#"{"rests_on":"prompt","several":["a","b"]}"#,
            r#"{"rests_on":"prompt","several":[{"worktree":"a"},{}]}"#,
            r#"{"rests_on":"prompt","several":[{"worktree":"a"},{"branch":"b"}]}"#,
            r#"{"rests_on":"prompt","repo":"a/b","several":[{"worktree":"a"},{"worktree":"b"}]}"#,
            r#"{"rests_on":"worked_on","worktree":"a","repo":1}"#,
            r#"{"rests_on":"branch","repo":"a/b"}"#,
        ] {
            let row = serde_json::from_str(&format!(r#"{{"work":{work}}}"#)).expect("a row");
            assert!(marks_of(&row, &[]).is_err(), "{work}");
        }
    }
}
