//! Git CLI adapter implementing [`runcollect_core::app::GitSource`].

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use runcollect_core::app::{AppError, GitSource};
use runcollect_core::domain::{
    ReworkFact, WorkUnit, is_within_rework_window, new_work_unit, new_work_unit_id, record_rework,
};
use serde::Deserialize;

/// Parsed commit metadata extracted from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    /// Full commit hash.
    pub hash: String,
    /// Abbreviated commit hash.
    pub short_hash: String,
    /// Committer Unix timestamp in seconds.
    pub timestamp: u64,
    /// Commit subject line.
    pub subject: String,
    /// File paths modified by the commit.
    pub files: Vec<String>,
}

/// Reads commit history from a local Git repository via the `git` CLI and
/// groups commits into normalized [`WorkUnit`]s with post-merge rework detection.
#[derive(Debug, Clone)]
pub struct GitCliSource {
    repo_path: PathBuf,
    repo_name: String,
    rework_window_secs: u64,
    gh_ci: bool,
    rework_by_file_overlap: bool,
}

impl GitCliSource {
    /// Create a new [`GitCliSource`] for `repo_path` labeled as `repo_name`.
    pub fn new(
        repo_path: impl Into<PathBuf>,
        repo_name: impl Into<String>,
        rework_window_secs: u64,
    ) -> Self {
        Self {
            repo_path: repo_path.into(),
            repo_name: repo_name.into(),
            rework_window_secs,
            gh_ci: false,
            rework_by_file_overlap: false,
        }
    }

    /// Enable or disable querying GitHub Actions CI runs via `gh run list`
    /// to populate each work unit's `ci_first_pass` observation.
    pub fn with_gh_ci(mut self, enabled: bool) -> Self {
        self.gh_ci = enabled;
        self
    }

    /// Enable or disable treating any subsequent commit modifying an
    /// overlapping file within `rework_window_secs` as rework, even without
    /// a `fix:` or `revert` subject prefix.
    pub fn with_rework_by_file_overlap(mut self, enabled: bool) -> Self {
        self.rework_by_file_overlap = enabled;
        self
    }

    /// Infer an `owner/repo` slug from the repository's `origin` remote URL,
    /// falling back to the directory basename (never a full local path).
    pub fn infer_repo_name(repo_path: &Path) -> String {
        if let Some(output) = Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["remote", "get-url", "origin"])
            .output()
            .ok()
            .filter(|output| output.status.success())
        {
            let url = String::from_utf8_lossy(&output.stdout);
            if let Some(slug) = parse_remote_slug(url.trim()) {
                return slug;
            }
        }
        repo_path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("unknown")
            .to_string()
    }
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

fn extract_issue_number(subject: &str) -> Option<&str> {
    let bytes = subject.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'#' {
            continue;
        }
        if idx > 0 && bytes[idx - 1].is_ascii_alphanumeric() {
            continue;
        }
        let start = idx + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > start {
            return Some(&subject[start..end]);
        }
    }
    None
}

/// The work-unit key of issue or pull request `number` of `repo_name`.
pub(crate) fn numbered_key(repo_name: &str, number: &str) -> String {
    format!("{repo_name}#{number}")
}

fn rework_reason(subject: &str) -> Option<&'static str> {
    let trimmed = subject.trim_start();
    if trimmed.starts_with("revert") || trimmed.starts_with("Revert") {
        Some("revert")
    } else if trimmed.starts_with("fix:") || trimmed.starts_with("fix(") {
        Some("fix")
    } else {
        None
    }
}

#[derive(Debug, Deserialize)]
struct GhRunEntry {
    #[serde(rename = "headSha")]
    head_sha: Option<String>,
    conclusion: Option<String>,
}

/// Parse JSON output of `gh run list --json headSha,conclusion --limit 100`
/// into a map from commit SHA to first-pass CI status (`true` when the latest
/// completed run concluded `"success"`, `false` for failure conclusions).
pub fn parse_gh_runs_json(json: &str) -> HashMap<String, bool> {
    let Ok(entries) = serde_json::from_str::<Vec<GhRunEntry>>(json) else {
        return HashMap::new();
    };
    let mut status_by_sha = HashMap::new();
    for entry in entries {
        let Some(sha) = entry
            .head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(conclusion) = entry
            .conclusion
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        status_by_sha
            .entry(sha.to_string())
            .or_insert(conclusion == "success");
    }
    status_by_sha
}

fn fetch_gh_ci_status(repo_name: &str) -> Result<HashMap<String, bool>, AppError> {
    let output = Command::new("gh")
        .args([
            "run",
            "list",
            "--repo",
            repo_name,
            "--json",
            "headSha,conclusion",
            "--limit",
            "100",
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
    Ok(parse_gh_runs_json(&stdout))
}

/// Group parsed commits into [`WorkUnit`]s and attach post-merge rework facts
/// when a subsequent `fix:` / `fix(` / `revert` / `Revert` commit touches an
/// overlapping file within `rework_window_secs`.
pub fn build_work_units(
    repo_name: &str,
    rework_window_secs: u64,
    commits: &[GitCommit],
) -> Result<Vec<WorkUnit>, AppError> {
    let empty_ci = HashMap::new();
    build_work_units_with_ci(repo_name, rework_window_secs, commits, &empty_ci)
}

/// Group parsed commits into [`WorkUnit`]s, applying optional per-commit CI
/// observations from `ci_by_sha` (defaulting to `true` when a commit has no
/// recorded run) and attaching post-merge rework facts.
pub fn build_work_units_with_ci(
    repo_name: &str,
    rework_window_secs: u64,
    commits: &[GitCommit],
    ci_by_sha: &HashMap<String, bool>,
) -> Result<Vec<WorkUnit>, AppError> {
    build_work_units_with_options(repo_name, rework_window_secs, commits, ci_by_sha, false)
}

/// Group parsed commits into [`WorkUnit`]s, applying optional per-commit CI
/// observations from `ci_by_sha` and attaching post-merge rework facts.
///
/// When `rework_by_file_overlap` is `true`, any subsequent commit touching an
/// overlapping file within `rework_window_secs` records rework even without a
/// `fix:` / `revert` subject prefix.
pub fn build_work_units_with_options(
    repo_name: &str,
    rework_window_secs: u64,
    commits: &[GitCommit],
    ci_by_sha: &HashMap<String, bool>,
    rework_by_file_overlap: bool,
) -> Result<Vec<WorkUnit>, AppError> {
    let mut units: Vec<WorkUnit> = Vec::new();
    let mut unit_files: Vec<BTreeSet<String>> = Vec::new();
    let mut key_to_idx: HashMap<String, usize> = HashMap::new();
    let mut commit_keys: Vec<String> = Vec::with_capacity(commits.len());

    for commit in commits {
        let key = match extract_issue_number(&commit.subject) {
            Some(num) => numbered_key(repo_name, num),
            None => commit.short_hash.clone(),
        };
        commit_keys.push(key.clone());

        let commit_ci_pass = ci_by_sha
            .get(&commit.hash)
            .or_else(|| ci_by_sha.get(&commit.short_hash))
            .copied()
            .unwrap_or(true);

        if let Some(&idx) = key_to_idx.get(&key) {
            let wu = &mut units[idx];
            wu.commits.push(commit.short_hash.clone());
            if commit.timestamp < wu.started_at {
                wu.started_at = commit.timestamp;
            }
            wu.merged_at = Some(
                wu.merged_at
                    .map_or(commit.timestamp, |prev| prev.max(commit.timestamp)),
            );
            wu.judgement.ci_first_pass &= commit_ci_pass;
            unit_files[idx].extend(commit.files.iter().cloned());
        } else {
            let id = new_work_unit_id(repo_name.to_string(), key.clone())?;
            let wu = new_work_unit(
                id,
                vec![commit.short_hash.clone()],
                commit.timestamp,
                Some(commit.timestamp),
                commit_ci_pass,
            );
            let idx = units.len();
            units.push(wu);
            unit_files.push(commit.files.iter().cloned().collect());
            key_to_idx.insert(key, idx);
        }
    }

    for (commit, commit_key) in commits.iter().zip(commit_keys.iter()) {
        let reason = match rework_reason(&commit.subject) {
            Some(r) => r,
            None if rework_by_file_overlap => "file-overlap",
            None => continue,
        };
        if commit.files.is_empty() {
            continue;
        }

        let mut best_target: Option<(usize, u64)> = None;
        for (idx, wu) in units.iter().enumerate() {
            if wu.id.key == *commit_key || wu.judgement.rework.is_some() {
                continue;
            }
            let Some(merged_at) = wu.merged_at else {
                continue;
            };
            if merged_at > u64::MAX - rework_window_secs {
                continue;
            }
            if !is_within_rework_window(merged_at, commit.timestamp, rework_window_secs) {
                continue;
            }
            let overlaps = commit
                .files
                .iter()
                .any(|file| unit_files[idx].contains(file));
            if !overlaps {
                continue;
            }
            if best_target.is_none_or(|(_, prev_merged)| merged_at > prev_merged) {
                best_target = Some((idx, merged_at));
            }
        }

        if let Some((target_idx, _)) = best_target {
            record_rework(
                &mut units[target_idx],
                ReworkFact {
                    rework_at: commit.timestamp,
                    reason: reason.to_string(),
                },
                rework_window_secs,
            )?;
        }
    }

    Ok(units)
}

impl GitSource for GitCliSource {
    fn read_work_units(&self) -> Result<Vec<WorkUnit>, AppError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo_path)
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
                "git log failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let commits = parse_git_log(&stdout)?;
        let ci_by_sha = if self.gh_ci {
            fetch_gh_ci_status(&self.repo_name)?
        } else {
            HashMap::new()
        };
        build_work_units_with_options(
            &self.repo_name,
            self.rework_window_secs,
            &commits,
            &ci_by_sha,
            self.rework_by_file_overlap,
        )
    }
}
