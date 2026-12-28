//! Git CLI adapter implementing [`runcollect_core::app::GitSource`].
//!
//! ```text
//! --repo, or read_repo_list(--repos) ──> GitRepo (one per repository)
//!                                           │
//!        git log ──> GitCommit ─────────────┤
//!        gh run list ──> CiRun ─────────────┴──> RepoWork (its work units and windows)
//! ```
//!
//! What the commits and the runs say about the work is decided in
//! [`runcollect_core::work`]. Here they are read.
//!
//! # CI results
//!
//! A run counts when it is completed and concluded `success` (passed), or
//! `failure`, `timed_out` or `startup_failure` (did not pass). Any other
//! conclusion, such as `cancelled` or `skipped`, says nothing about the code
//! and is no observation. [`ci_by_commit`] makes the result of a commit of
//! those that count.
//!
//! # Errors
//!
//! - `git log failed`: the path is not a Git repository, or Git is not
//!   installed.
//! - `gh run list failed`: `gh` is not signed in or cannot see the repository.
//!   Without `gh_ci`, it is not run.
//! - `invalid output of gh run list`: `gh` wrote something else than the
//!   expected JSON. It is not read as "no run".
//! - `invalid repository list`: the file is not the JSON [`read_repo_list`]
//!   describes.
//! - `cannot name the repository`: it has no `origin`, and its directory has no
//!   name to use. Give `--repo-name`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use runcollect_core::app::{AppError, GitSource};
use runcollect_core::domain::{
    RepoName, RepoWork, WorkUnit, check_distinct_repos, new_repo_name, new_repo_work,
};
use runcollect_core::work::{self, CiRun, GitCommit, ci_by_commit};
use serde::Deserialize;

/// Fallback window of a repository that does not give one, in seconds.
pub const DEFAULT_FALLBACK_WINDOW_SECS: u64 = 14_400;

/// Rework window of a repository that does not give one, in days.
pub const DEFAULT_REWORK_WINDOW_DAYS: u64 = 7;

const SECS_PER_DAY: u64 = 86_400;

/// How many of the newest workflow runs are read. The commits of older ones
/// have no CI observation.
const GH_RUN_LIMIT: &str = "1000";

/// A local Git repository to collect, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    /// The name its work is recorded under.
    pub name: RepoName,
    /// Path to the local repository.
    pub path: PathBuf,
    /// Query GitHub Actions runs via `gh run list` for the CI results. Without
    /// it no CI result is observed.
    pub gh_ci: bool,
    /// How long after a merge rework is looked for, in days.
    pub rework_window_days: u64,
    /// Treat any subsequent commit modifying an overlapping file within the
    /// rework window as rework, even without a `fix:` or `revert` subject
    /// prefix.
    pub rework_by_file_overlap: bool,
    /// Window for attribution by time, in seconds.
    pub fallback_window_secs: u64,
}

impl GitRepo {
    /// A repository collected with the default settings.
    pub fn new(name: RepoName, path: impl Into<PathBuf>) -> Self {
        Self {
            name,
            path: path.into(),
            gh_ci: false,
            rework_window_days: DEFAULT_REWORK_WINDOW_DAYS,
            rework_by_file_overlap: false,
            fallback_window_secs: DEFAULT_FALLBACK_WINDOW_SECS,
        }
    }
}

/// An item of a repository list.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoListItem {
    repo: String,
    path: PathBuf,
    gh_ci: Option<bool>,
    rework_window_days: Option<u64>,
    rework_by_file_overlap: Option<bool>,
    fallback_window_secs: Option<u64>,
}

/// Read a repository list: a JSON array with one object per repository.
///
/// ```json
/// [
///   {"repo": "acme/demo", "path": "../demo", "gh_ci": true},
///   {"repo": "acme/tools", "path": "../tools", "rework_window_days": 14}
/// ]
/// ```
///
/// `repo` and `path` are required. `gh_ci`, `rework_window_days`,
/// `rework_by_file_overlap` and `fallback_window_secs` are optional, with the
/// defaults of [`GitRepo::new`]. A relative `path` starts at the directory of
/// the list. An unknown field, an empty array and a repository given twice are
/// errors.
pub fn read_repo_list(list: &Path) -> Result<Vec<GitRepo>, AppError> {
    let raw = fs::read_to_string(list).map_err(|err| {
        AppError::GitSource(format!(
            "failed to read repository list {}: {err}",
            list.display()
        ))
    })?;
    let invalid = |what: String| {
        AppError::GitSource(format!(
            "invalid repository list {}: {what}",
            list.display()
        ))
    };
    let items: Vec<RepoListItem> =
        serde_json::from_str(&raw).map_err(|err| invalid(err.to_string()))?;
    if items.is_empty() {
        return Err(invalid("it has no repository".to_string()));
    }
    let base = list.parent().unwrap_or(Path::new(""));
    let mut repos = Vec::with_capacity(items.len());
    for item in items {
        let name = new_repo_name(&item.repo).map_err(|err| invalid(err.to_string()))?;
        let defaults = GitRepo::new(name, base.join(item.path));
        repos.push(GitRepo {
            gh_ci: item.gh_ci.unwrap_or(defaults.gh_ci),
            rework_window_days: item
                .rework_window_days
                .unwrap_or(defaults.rework_window_days),
            rework_by_file_overlap: item
                .rework_by_file_overlap
                .unwrap_or(defaults.rework_by_file_overlap),
            fallback_window_secs: item
                .fallback_window_secs
                .unwrap_or(defaults.fallback_window_secs),
            ..defaults
        });
    }
    let names: Vec<RepoName> = repos.iter().map(|repo| repo.name.clone()).collect();
    check_distinct_repos(&names).map_err(|err| invalid(err.to_string()))?;
    Ok(repos)
}

/// Reads the commit history of local Git repositories via the `git` CLI and
/// groups commits into normalized [`WorkUnit`]s with post-merge rework detection.
#[derive(Debug, Clone)]
pub struct GitCliSource {
    repos: Vec<GitRepo>,
}

impl GitCliSource {
    /// Create a new [`GitCliSource`] for `repos`.
    pub fn new(repos: Vec<GitRepo>) -> Self {
        Self { repos }
    }

    /// Infer an `owner/repo` name from the repository's `origin` remote URL,
    /// falling back to the name of the directory (never a full local path). A
    /// directory given as `.` or `..` has the name it is found under. When there
    /// is none, as for `/`, the name has to be given.
    pub fn infer_repo_name(repo_path: &Path) -> Result<RepoName, AppError> {
        if let Some(slug) = origin_slug(repo_path) {
            return Ok(new_repo_name(&slug)?);
        }
        let unnamed = |why: String| {
            AppError::GitSource(format!(
                "cannot name the repository {}: it has no `origin`, and {why}; give --repo-name",
                repo_path.display()
            ))
        };
        let directory = repo_path
            .canonicalize()
            .map_err(|err| unnamed(format!("its directory cannot be read: {err}")))?;
        directory
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(RepoName::parse)
            .ok_or_else(|| unnamed("its directory has no name to use".to_string()))
    }
}

fn origin_slug(repo_path: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    parse_remote_slug(String::from_utf8_lossy(&output.stdout).trim())
}

/// Extract an `owner/repo` slug from an HTTPS or SSH Git remote URL.
pub fn parse_remote_slug(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace(':', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        let owner = parts[parts.len() - 2];
        let repo = parts[parts.len() - 1];
        if !owner.is_empty() && !repo.is_empty() {
            return Some(format!("{owner}/{repo}"));
        }
    }
    None
}

/// Parse output of `git log --reverse --format=%x1e%H%x1f%h%x1f%ct%x1f%s%x1f --name-only`.
pub fn parse_git_log(output: &str) -> Result<Vec<GitCommit>, AppError> {
    let mut commits = Vec::new();
    for record in output.split('\x1e') {
        if record.trim().is_empty() {
            continue;
        }
        let mut fields = record.splitn(5, '\x1f');
        let hash = fields
            .next()
            .ok_or_else(|| AppError::GitSource("missing commit hash in git log".to_string()))?
            .trim()
            .to_string();
        let short_hash = fields
            .next()
            .ok_or_else(|| AppError::GitSource("missing short hash in git log".to_string()))?
            .trim()
            .to_string();
        let ts_raw = fields
            .next()
            .ok_or_else(|| AppError::GitSource("missing timestamp in git log".to_string()))?
            .trim();
        let timestamp = ts_raw.parse::<u64>().map_err(|err| {
            AppError::GitSource(format!("invalid commit timestamp `{ts_raw}`: {err}"))
        })?;
        let subject = fields
            .next()
            .ok_or_else(|| AppError::GitSource("missing subject in git log".to_string()))?
            .trim()
            .to_string();
        let files_block = fields.next().unwrap_or("");
        let files: Vec<String> = files_block
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect();

        commits.push(GitCommit {
            hash,
            short_hash,
            timestamp,
            subject,
            files,
        });
    }
    Ok(commits)
}

/// The fields of a run asked of `gh run list --json`.
const GH_RUN_FIELDS: &str = "headSha,workflowDatabaseId,status,conclusion";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRunEntry {
    head_sha: String,
    workflow_database_id: u64,
    status: String,
    /// Empty until the run is completed.
    conclusion: Option<String>,
}

/// What a run says about the code: passed, did not pass, or nothing. The one
/// place that reads a conclusion; the module doc has the rule.
fn observe_run(run: &GhRunEntry) -> Option<bool> {
    if run.status != "completed" {
        return None;
    }
    match run.conclusion.as_deref() {
        Some("success") => Some(true),
        Some("failure" | "timed_out" | "startup_failure") => Some(false),
        _ => None,
    }
}

/// Parse the JSON output of `gh run list`, newest run first as `gh` writes it,
/// into a map from commit SHA to its CI result ([`ci_by_commit`]).
///
/// The fields read are `headSha`, `workflowDatabaseId`, `status` and
/// `conclusion`. Output of another shape is an error.
pub fn parse_gh_runs_json(json: &str) -> Result<HashMap<String, bool>, AppError> {
    let entries: Vec<GhRunEntry> = serde_json::from_str(json)
        .map_err(|err| AppError::GitSource(format!("invalid output of gh run list: {err}")))?;
    let runs: Vec<CiRun> = entries
        .into_iter()
        .map(|entry| CiRun {
            passed: observe_run(&entry),
            commit: entry.head_sha,
            workflow: entry.workflow_database_id,
        })
        .collect();
    Ok(ci_by_commit(&runs))
}

fn fetch_gh_ci_status(repo: &RepoName) -> Result<HashMap<String, bool>, AppError> {
    let output = Command::new("gh")
        .args([
            "run",
            "list",
            "--repo",
            repo.as_str(),
            "--json",
            GH_RUN_FIELDS,
            "--limit",
            GH_RUN_LIMIT,
        ])
        .output()
        .map_err(|err| AppError::GitSource(format!("failed to spawn gh: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::GitSource(format!(
            "gh run list failed ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_gh_runs_json(&stdout)
}

/// [`work::build_work_units`] with no CI result observed, and only commits whose
/// subjects say so as rework.
pub fn build_work_units(
    repo_name: &RepoName,
    rework_window_secs: u64,
    commits: &[GitCommit],
) -> Result<Vec<WorkUnit>, AppError> {
    let empty_ci = HashMap::new();
    build_work_units_with_ci(repo_name, rework_window_secs, commits, &empty_ci)
}

/// [`build_work_units`], with the observed CI results of `ci_by_sha`.
pub fn build_work_units_with_ci(
    repo_name: &RepoName,
    rework_window_secs: u64,
    commits: &[GitCommit],
    ci_by_sha: &HashMap<String, bool>,
) -> Result<Vec<WorkUnit>, AppError> {
    build_work_units_with_options(repo_name, rework_window_secs, commits, ci_by_sha, false)
}

/// [`build_work_units_with_ci`], with a choice of what counts as rework
/// ([`work::build_work_units`] has the rules).
pub fn build_work_units_with_options(
    repo_name: &RepoName,
    rework_window_secs: u64,
    commits: &[GitCommit],
    ci_by_sha: &HashMap<String, bool>,
    rework_by_file_overlap: bool,
) -> Result<Vec<WorkUnit>, AppError> {
    Ok(work::build_work_units(
        repo_name,
        rework_window_secs,
        commits,
        ci_by_sha,
        rework_by_file_overlap,
    )?)
}

fn read_work_units(repo: &GitRepo, rework_window_secs: u64) -> Result<Vec<WorkUnit>, AppError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo.path)
        .args([
            "log",
            "--reverse",
            "--format=%x1e%H%x1f%h%x1f%ct%x1f%s%x1f",
            "--name-only",
        ])
        .output()
        .map_err(|err| AppError::GitSource(format!("failed to spawn git: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("does not have any commits yet") {
            return Ok(Vec::new());
        }
        return Err(AppError::GitSource(format!(
            "git log failed for {} ({}): {}",
            repo.name,
            output.status,
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let commits = parse_git_log(&stdout)?;
    let ci_by_sha = if repo.gh_ci {
        fetch_gh_ci_status(&repo.name)?
    } else {
        HashMap::new()
    };
    build_work_units_with_options(
        &repo.name,
        rework_window_secs,
        &commits,
        &ci_by_sha,
        repo.rework_by_file_overlap,
    )
}

impl GitSource for GitCliSource {
    fn read_repos(&self) -> Result<Vec<RepoWork>, AppError> {
        self.repos
            .iter()
            .map(|repo| {
                let rework_window_secs = repo.rework_window_days.saturating_mul(SECS_PER_DAY);
                Ok(new_repo_work(
                    repo.name.clone(),
                    rework_window_secs,
                    repo.fallback_window_secs,
                    read_work_units(repo, rework_window_secs)?,
                )?)
            })
            .collect()
    }
}
