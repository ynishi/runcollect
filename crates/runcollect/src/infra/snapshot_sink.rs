//! File adapter implementing [`runcollect_core::app::SnapshotSink`].

use std::fs;
use std::path::PathBuf;

use runcollect_core::app::{AppError, SnapshotSink};
use runcollect_core::domain::{
    ClearedSnapshot, DomainError, detect_leak_pattern, into_public_snapshot,
};

use crate::infra::dto::PublicSnapshotDto;

/// Consumes a linear [`ClearedSnapshot`] once and writes formatted JSON to a file.
///
/// Re-checks the serialized payload against [`detect_leak_pattern`] before
/// touching disk so any leak pattern aborts fail-closed.
#[derive(Debug, Clone)]
pub struct FileSnapshotSink {
    path: PathBuf,
}

impl FileSnapshotSink {
    /// Create a snapshot sink targeting `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl SnapshotSink for FileSnapshotSink {
    fn write(&mut self, snapshot: ClearedSnapshot) -> Result<(), AppError> {
        let public = into_public_snapshot(snapshot);
        let dto = PublicSnapshotDto::from(public);
        let mut json = serde_json::to_string_pretty(&dto).map_err(|err| {
            AppError::SnapshotSink(format!("failed to serialize snapshot: {err}"))
        })?;
        json.push('\n');

        if let Some(pattern) = detect_leak_pattern(&json) {
            return Err(AppError::Domain(DomainError::LeakDetected {
                field: "snapshot_json".to_string(),
                pattern: pattern.to_string(),
            }));
        }

        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|err| {
                AppError::SnapshotSink(format!(
                    "failed to create directory {}: {err}",
                    parent.display()
                ))
            })?;
        }

        fs::write(&self.path, json).map_err(|err| {
            AppError::SnapshotSink(format!(
                "failed to write snapshot {}: {err}",
                self.path.display()
            ))
        })?;

        Ok(())
    }
}
