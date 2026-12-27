//! JSONL adapter implementing [`runcollect_core::app::EventStore`].

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::PathBuf;

use runcollect_core::app::{AppError, EventStore};
use runcollect_core::domain::{ProcessEvent, new_process_event};

use crate::infra::dto::ProcessEventDto;

/// Persists [`ProcessEvent`] records as newline-delimited JSON (`events.jsonl`).
#[derive(Debug, Clone)]
pub struct JsonlEventStore {
    path: PathBuf,
}

impl JsonlEventStore {
    /// Create a new JSONL event store backed by `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl EventStore for JsonlEventStore {
    fn read_events(&self) -> Result<Vec<ProcessEvent>, AppError> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(AppError::EventStore(format!(
                    "failed to open {}: {err}",
                    self.path.display()
                )));
            }
        };

        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for (idx, line_res) in reader.lines().enumerate() {
            let line_no = idx + 1;
            let line = line_res.map_err(|err| {
                AppError::EventStore(format!(
                    "failed to read line {line_no} of {}: {err}",
                    self.path.display()
                ))
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let dto: ProcessEventDto = serde_json::from_str(trimmed).map_err(|err| {
                AppError::EventStore(format!(
                    "invalid JSON on line {line_no} of {}: {err}",
                    self.path.display()
                ))
            })?;
            let event =
                new_process_event(dto.id, dto.timestamp, dto.kind.into(), dto.title, dto.repo)?;
            events.push(event);
        }
        Ok(events)
    }

    fn append_event(&mut self, event: ProcessEvent) -> Result<(), AppError> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|err| {
                AppError::EventStore(format!(
                    "failed to create directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        let dto = ProcessEventDto::from(&event);
        let line = serde_json::to_string(&dto).map_err(|err| {
            AppError::EventStore(format!("failed to serialize process event: {err}"))
        })?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|err| {
                AppError::EventStore(format!(
                    "failed to open {} for append: {err}",
                    self.path.display()
                ))
            })?;
        writeln!(file, "{line}").map_err(|err| {
            AppError::EventStore(format!(
                "failed to append to {}: {err}",
                self.path.display()
            ))
        })?;
        Ok(())
    }
}
