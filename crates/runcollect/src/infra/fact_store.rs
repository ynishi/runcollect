//! Adapter implementing [`FactStore`]: the facts that were taken in, as JSON
//! Lines.
//!
//! A line is one intake: `{"stream":…,"heard_at":…,"facts":[…]}`. Lines are only
//! ever added. An intake is one line, so it is kept whole or not at all: a last
//! line without its end is one that broke off, and is not read. The next intake
//! asks for what was in it again.
//!
//! A line that was written before `authored` was asked for has none. It is read
//! as not known, and the next intake asks for it. The subjects of commits are in
//! the file, so it is as private as the repositories are.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use runcollect_core::app::{AppError, FactStore};
use runcollect_core::entry::{Account, CallId, Mark};
use runcollect_core::fact::{Authored, Fact, Intake, PullEnd, Stream};
use runcollect_core::item::{LineId, Tie};
use runcollect_core::object::At;
use runcollect_core::price::TokenCounts;
use serde::{Deserialize, Serialize};

/// The version of the lines.
const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntakeDto {
    v: u32,
    stream: StreamDto,
    heard_at: u64,
    facts: Vec<FactDto>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StreamDto {
    Commits(String),
    Pulls(String),
    Checks(String),
    Ledger,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PullEndDto {
    Open,
    Merged { at: u64, commit: String },
    Closed { at: u64 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TieDto {
    Commit,
    PullRequest,
    Issue,
    NextCommit,
    Worktree,
    Branch,
}

#[derive(Debug, Serialize, Deserialize)]
struct MarkDto {
    tie: TieDto,
    repo: String,
    key: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TokensDto {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct AuthoredDto {
    at: u64,
    subject: String,
}

impl From<Authored> for AuthoredDto {
    fn from(authored: Authored) -> Self {
        Self {
            at: authored.at.0,
            subject: authored.subject,
        }
    }
}

impl From<AuthoredDto> for Authored {
    fn from(authored: AuthoredDto) -> Self {
        Self {
            at: At(authored.at),
            subject: authored.subject,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
enum FactDto {
    Commit {
        repo: String,
        hash: String,
        at: u64,
        lines_written: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authored: Option<AuthoredDto>,
    },
    LinesRemoved {
        repo: String,
        by: String,
        of: String,
        lines: u64,
    },
    Reverted {
        repo: String,
        by: String,
        of: String,
    },
    Checked {
        repo: String,
        run: u64,
        attempt: u32,
        branch: String,
        commit: String,
        at: u64,
        passed: bool,
    },
    Pull {
        repo: String,
        number: u64,
        opened_at: u64,
        updated_at: u64,
        branch: String,
        commits: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        authored: BTreeMap<String, AuthoredDto>,
        closes: Vec<u64>,
        end: PullEndDto,
    },
    Call {
        call: String,
        at: u64,
        session: String,
        model: String,
        tokens: Option<TokensDto>,
        lines: BTreeMap<String, u64>,
        account: Option<String>,
        marks: Vec<MarkDto>,
    },
    SessionCommit {
        session: String,
        commit: String,
        at: u64,
    },
}

impl From<Tie> for TieDto {
    fn from(tie: Tie) -> Self {
        match tie {
            Tie::Commit => Self::Commit,
            Tie::PullRequest => Self::PullRequest,
            Tie::Issue => Self::Issue,
            Tie::NextCommit => Self::NextCommit,
            Tie::Worktree => Self::Worktree,
            Tie::Branch => Self::Branch,
        }
    }
}

impl From<TieDto> for Tie {
    fn from(tie: TieDto) -> Self {
        match tie {
            TieDto::Commit => Self::Commit,
            TieDto::PullRequest => Self::PullRequest,
            TieDto::Issue => Self::Issue,
            TieDto::NextCommit => Self::NextCommit,
            TieDto::Worktree => Self::Worktree,
            TieDto::Branch => Self::Branch,
        }
    }
}

impl From<&Fact> for FactDto {
    fn from(fact: &Fact) -> Self {
        match fact.clone() {
            Fact::Commit {
                repo,
                hash,
                at,
                lines_written,
                authored,
            } => Self::Commit {
                repo,
                hash,
                at: at.0,
                lines_written,
                authored: authored.map(AuthoredDto::from),
            },
            Fact::LinesRemoved {
                repo,
                by,
                of,
                lines,
            } => Self::LinesRemoved {
                repo,
                by,
                of,
                lines,
            },
            Fact::Reverted { repo, by, of } => Self::Reverted { repo, by, of },
            Fact::Checked {
                repo,
                run,
                attempt,
                branch,
                commit,
                at,
                passed,
            } => Self::Checked {
                repo,
                run,
                attempt,
                branch,
                commit,
                at: at.0,
                passed,
            },
            Fact::Pull {
                repo,
                number,
                opened_at,
                updated_at,
                branch,
                commits,
                authored,
                closes,
                end,
            } => Self::Pull {
                repo,
                number,
                opened_at: opened_at.0,
                updated_at: updated_at.0,
                branch,
                commits,
                authored: authored
                    .into_iter()
                    .map(|(hash, authored)| (hash, authored.into()))
                    .collect(),
                closes,
                end: match end {
                    PullEnd::Open => PullEndDto::Open,
                    PullEnd::Merged { at, commit } => PullEndDto::Merged { at: at.0, commit },
                    PullEnd::Closed { at } => PullEndDto::Closed { at: at.0 },
                },
            },
            Fact::Call {
                call,
                at,
                session,
                model,
                tokens,
                lines,
                account,
                marks,
            } => Self::Call {
                call: call.0,
                at: at.0,
                session,
                model,
                tokens: tokens.map(|tokens| TokensDto {
                    input: tokens.input,
                    output: tokens.output,
                    cache_read: tokens.cache_read,
                    cache_write: tokens.cache_write,
                    cache_write_1h: tokens.cache_write_1h,
                }),
                lines: lines
                    .into_iter()
                    .map(|(line, micros)| (line.0, micros))
                    .collect(),
                account: account.map(|account| account.0),
                marks: marks
                    .into_iter()
                    .map(|Mark { tie, repo, key }| MarkDto {
                        tie: tie.into(),
                        repo,
                        key,
                    })
                    .collect(),
            },
            Fact::SessionCommit {
                session,
                commit,
                at,
            } => Self::SessionCommit {
                session,
                commit,
                at: at.0,
            },
        }
    }
}

impl From<FactDto> for Fact {
    fn from(fact: FactDto) -> Self {
        match fact {
            FactDto::Commit {
                repo,
                hash,
                at,
                lines_written,
                authored,
            } => Self::Commit {
                repo,
                hash,
                at: At(at),
                lines_written,
                authored: authored.map(Authored::from),
            },
            FactDto::LinesRemoved {
                repo,
                by,
                of,
                lines,
            } => Self::LinesRemoved {
                repo,
                by,
                of,
                lines,
            },
            FactDto::Reverted { repo, by, of } => Self::Reverted { repo, by, of },
            FactDto::Checked {
                repo,
                run,
                attempt,
                branch,
                commit,
                at,
                passed,
            } => Self::Checked {
                repo,
                run,
                attempt,
                branch,
                commit,
                at: At(at),
                passed,
            },
            FactDto::Pull {
                repo,
                number,
                opened_at,
                updated_at,
                branch,
                commits,
                authored,
                closes,
                end,
            } => Self::Pull {
                repo,
                number,
                opened_at: At(opened_at),
                updated_at: At(updated_at),
                branch,
                commits,
                authored: authored
                    .into_iter()
                    .map(|(hash, authored)| (hash, authored.into()))
                    .collect(),
                closes,
                end: match end {
                    PullEndDto::Open => PullEnd::Open,
                    PullEndDto::Merged { at, commit } => PullEnd::Merged { at: At(at), commit },
                    PullEndDto::Closed { at } => PullEnd::Closed { at: At(at) },
                },
            },
            FactDto::Call {
                call,
                at,
                session,
                model,
                tokens,
                lines,
                account,
                marks,
            } => Self::Call {
                call: CallId(call),
                at: At(at),
                session,
                model,
                tokens: tokens.map(|tokens| TokenCounts {
                    input: tokens.input,
                    output: tokens.output,
                    cache_read: tokens.cache_read,
                    cache_write: tokens.cache_write,
                    cache_write_1h: tokens.cache_write_1h,
                }),
                lines: lines
                    .into_iter()
                    .map(|(line, micros)| (LineId(line), micros))
                    .collect(),
                account: account.map(Account),
                marks: marks
                    .into_iter()
                    .map(|MarkDto { tie, repo, key }| Mark {
                        tie: tie.into(),
                        repo,
                        key,
                    })
                    .collect(),
            },
            FactDto::SessionCommit {
                session,
                commit,
                at,
            } => Self::SessionCommit {
                session,
                commit,
                at: At(at),
            },
        }
    }
}

/// Keeps intakes in a JSON Lines file. One process at a time may add to it.
#[derive(Debug, Clone)]
pub struct JsonlFactStore {
    path: PathBuf,
}

impl JsonlFactStore {
    /// The store in the file `path`, which need not be there yet.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn failed(&self, what: &str, err: &dyn std::fmt::Display) -> AppError {
        AppError::FactStore(format!("failed to {what} {}: {err}", self.path.display()))
    }

    /// What is in the file up to the end of its last whole line.
    fn whole_lines(&self) -> Result<String, AppError> {
        let mut raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(String::new()),
            Err(err) => return Err(self.failed("read", &err)),
        };
        raw.truncate(raw.rfind('\n').map_or(0, |end| end + 1));
        Ok(raw)
    }
}

/// Take away what is after the last whole line of the file.
fn drop_broken_end(file: &File, whole: usize) -> std::io::Result<()> {
    let whole = whole as u64;
    if file.metadata()?.len() > whole {
        file.set_len(whole)?;
    }
    Ok(())
}

impl FactStore for JsonlFactStore {
    fn read(&self) -> Result<Vec<Intake>, AppError> {
        let mut intakes = Vec::new();
        for (idx, line) in self.whole_lines()?.lines().enumerate() {
            let what = format!("read line {} of", idx + 1);
            let dto: IntakeDto =
                serde_json::from_str(line).map_err(|err| self.failed(&what, &err))?;
            if dto.v != VERSION {
                return Err(self.failed(&what, &format!("version {} is not known", dto.v)));
            }
            intakes.push(Intake {
                stream: match dto.stream {
                    StreamDto::Commits(repo) => Stream::Commits(repo),
                    StreamDto::Pulls(repo) => Stream::Pulls(repo),
                    StreamDto::Checks(repo) => Stream::Checks(repo),
                    StreamDto::Ledger => Stream::Ledger,
                },
                heard_at: At(dto.heard_at),
                facts: dto.facts.into_iter().map(Fact::from).collect(),
            });
        }
        Ok(intakes)
    }

    fn append(&mut self, intake: &Intake) -> Result<(), AppError> {
        let dto = IntakeDto {
            v: VERSION,
            stream: match intake.stream.clone() {
                Stream::Commits(repo) => StreamDto::Commits(repo),
                Stream::Pulls(repo) => StreamDto::Pulls(repo),
                Stream::Checks(repo) => StreamDto::Checks(repo),
                Stream::Ledger => StreamDto::Ledger,
            },
            heard_at: intake.heard_at.0,
            facts: intake.facts.iter().map(FactDto::from).collect(),
        };
        let mut line = serde_json::to_string(&dto).map_err(|err| self.failed("write", &err))?;
        line.push('\n');
        if let Some(parent) = self.path.parent().filter(|parent| *parent != Path::new("")) {
            fs::create_dir_all(parent).map_err(|err| self.failed("make the directory of", &err))?;
        }
        let whole = self.whole_lines()?.len();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|err| self.failed("open", &err))?;
        drop_broken_end(&file, whole)
            .and_then(|()| file.write_all(line.as_bytes()))
            .and_then(|()| file.sync_all())
            .map_err(|err| self.failed("write", &err))
    }
}
