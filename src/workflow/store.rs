//! Ledger path/serialization boundary. Storage stays in memory until runtime I/O is approved.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::model::validate_snapshot;
use super::WorkflowSnapshot;
use super::{WorkflowError, WorkflowId, WorkflowRecord, WorkflowStore, WorkflowSummary};

const SCHEMA_VERSION: u32 = 1;
const MAX_LEDGER_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    schema_version: u32,
    record: WorkflowRecord,
}

pub(crate) struct LedgerPaths {
    root: PathBuf,
}

impl LedgerPaths {
    /// Takes the already-approved Rumi data directory; does not create it.
    pub(crate) fn new(data_directory: &Path) -> Self {
        Self {
            root: data_directory.join("workflows"),
        }
    }

    pub(crate) fn record_path(&self, id: &WorkflowId) -> Result<PathBuf, WorkflowError> {
        id.validate()?;
        Ok(self.root.join(format!("{}.json", id.0)))
    }
}

fn validate_record(record: &WorkflowRecord) -> Result<(), WorkflowError> {
    validate_snapshot(&record.snapshot)?;
    if record.summary.id != record.snapshot.id || record.summary.stage != record.snapshot.stage {
        return Err(WorkflowError::InvalidState(
            "record summary does not match state".into(),
        ));
    }
    for (version, artifact) in [
        (record.snapshot.requirements_version, &record.requirements),
        (record.snapshot.plan_version, &record.plan),
        (record.snapshot.result_version, &record.result),
    ] {
        if version.is_some() != artifact.is_some()
            || artifact.as_ref().is_some_and(|value| !value.is_object())
        {
            return Err(WorkflowError::InvalidState(
                "artifact missing, malformed or not version-bound".into(),
            ));
        }
    }
    Ok(())
}

fn validate_update(
    previous: &WorkflowRecord,
    record: &WorkflowRecord,
) -> Result<(), WorkflowError> {
    if previous.summary.id != record.summary.id
        || matches!(
            previous.snapshot.stage,
            super::WorkflowStage::Accepted | super::WorkflowStage::Cancelled
        ) && previous.snapshot != record.snapshot
    {
        return Err(WorkflowError::InvalidState(
            "ledger identity or terminal state cannot be replaced".into(),
        ));
    }
    for ((before, old), (after, new)) in [
        (
            (
                previous.snapshot.requirements_version,
                &previous.requirements,
            ),
            (record.snapshot.requirements_version, &record.requirements),
        ),
        (
            (previous.snapshot.plan_version, &previous.plan),
            (record.snapshot.plan_version, &record.plan),
        ),
        (
            (previous.snapshot.result_version, &previous.result),
            (record.snapshot.result_version, &record.result),
        ),
    ] {
        if after < before || before == after && old != new {
            return Err(WorkflowError::StaleVersion(
                "artifact rollback or edit without a new version".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn encode(record: &WorkflowRecord) -> Result<Vec<u8>, WorkflowError> {
    validate_record(record)?;
    let bytes = serde_json::to_vec(&Envelope {
        schema_version: SCHEMA_VERSION,
        record: record.clone(),
    })
    .map_err(|error| {
        WorkflowError::InvalidState(format!("ledger serialization failed: {error}"))
    })?;
    if bytes.len() as u64 > MAX_LEDGER_BYTES {
        return Err(WorkflowError::InvalidState(
            "workflow ledger exceeds 4 MiB".into(),
        ));
    }
    Ok(bytes)
}

pub(crate) fn decode(bytes: &[u8]) -> Result<WorkflowRecord, WorkflowError> {
    if bytes.len() as u64 > MAX_LEDGER_BYTES {
        return Err(WorkflowError::InvalidState(
            "workflow ledger exceeds 4 MiB".into(),
        ));
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|error| {
        WorkflowError::InvalidState(format!("corrupt workflow ledger: {error}"))
    })?;
    if envelope.schema_version != SCHEMA_VERSION {
        return Err(WorkflowError::StaleVersion(format!(
            "unsupported ledger schema {}",
            envelope.schema_version
        )));
    }
    validate_record(&envelope.record)?;
    Ok(envelope.record)
}

/// Explicit caller-approved directory only; there is no RUMI_DATA/HOME fallback.
pub(crate) struct FileWorkflowStore {
    root: PathBuf,
}

enum WriteGuard {
    Unconditional,
    Current(Option<WorkflowSnapshot>),
}

impl FileWorkflowStore {
    pub(crate) fn open(root: &Path) -> Result<Self, WorkflowError> {
        if !root.is_absolute() {
            return Err(WorkflowError::InvalidState(
                "ledger root must be an absolute approved path".into(),
            ));
        }
        reject_symlinks(root)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root).map_err(io_error)?;
        let root = root.canonicalize().map_err(io_error)?;
        Ok(Self { root })
    }

    fn path(&self, id: &WorkflowId) -> Result<PathBuf, WorkflowError> {
        id.validate()?;
        let path = self.root.join(format!("{}.json", id.0));
        reject_symlinks(&path)?;
        Ok(path)
    }

    fn write(&mut self, record: WorkflowRecord, guard: WriteGuard) -> Result<(), WorkflowError> {
        let bytes = encode(&record)?;
        let path = self.path(&record.summary.id)?;
        let tmp = path.with_extension("pending");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(io_error)?;
        let result = (|| {
            let current = match self.load(&record.summary.id) {
                Ok(record) => Some(record),
                Err(WorkflowError::NotFound(_)) => None,
                Err(error) => return Err(error),
            };
            if let Some(previous) = &current {
                validate_update(previous, &record)?;
            }
            if let WriteGuard::Current(expected) = guard {
                if current.map(|record| record.snapshot) != expected {
                    return Err(WorkflowError::StaleVersion(
                        "ledger changed since it was read".into(),
                    ));
                }
            }
            file.write_all(&bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            self.path(&record.summary.id)?;
            std::fs::rename(&tmp, &path).map_err(io_error)?;
            std::fs::File::open(&self.root)
                .and_then(|dir| dir.sync_all())
                .map_err(io_error)
        })();
        if result.is_err() {
            match std::fs::remove_file(&tmp) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(WorkflowError::Unavailable(format!(
                        "ledger write failed: {result:?}; pending cleanup failed: {error}"
                    )))
                }
            }
        }
        result
    }
}

fn io_error(error: std::io::Error) -> WorkflowError {
    WorkflowError::Unavailable(format!("workflow ledger I/O failed: {error}"))
}

fn reject_symlinks(path: &Path) -> Result<(), WorkflowError> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err(WorkflowError::InvalidState(
                "ledger path contains parent traversal".into(),
            ));
        }
        prefix.push(component);
        match std::fs::symlink_metadata(&prefix) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(WorkflowError::InvalidState("symlink in ledger path".into()))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

impl WorkflowStore for FileWorkflowStore {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        let mut summaries = Vec::new();
        for entry in std::fs::read_dir(&self.root).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("pending") {
                return Err(WorkflowError::Unavailable(format!(
                    "incomplete or busy workflow transaction: {}",
                    path.display()
                )));
            }
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| WorkflowError::InvalidState("invalid ledger filename".into()))?;
            summaries.push(self.load(&WorkflowId(id.into()))?.summary);
        }
        summaries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        Ok(summaries)
    }

    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        let path = self.path(id)?;
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(WorkflowError::NotFound(id.clone()))
            }
            Err(error) => return Err(io_error(error)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_LEDGER_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        let record = decode(&bytes)?;
        if &record.summary.id != id {
            return Err(WorkflowError::InvalidState(
                "ledger filename and record id differ".into(),
            ));
        }
        Ok(record)
    }

    fn save(&mut self, record: WorkflowRecord) -> Result<(), WorkflowError> {
        self.write(record, WriteGuard::Unconditional)
    }

    fn save_if_current(
        &mut self,
        record: WorkflowRecord,
        expected: Option<&WorkflowSnapshot>,
    ) -> Result<(), WorkflowError> {
        self.write(record, WriteGuard::Current(expected.cloned()))
    }
}

#[derive(Default)]
pub(crate) struct MemoryWorkflowStore {
    records: BTreeMap<String, Vec<u8>>,
}

impl WorkflowStore for MemoryWorkflowStore {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        let mut summaries: Vec<_> = self
            .records
            .values()
            .map(|bytes| decode(bytes).map(|record| record.summary))
            .collect::<Result<_, _>>()?;
        summaries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        Ok(summaries)
    }

    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        id.validate()?;
        let bytes = self
            .records
            .get(&id.0)
            .ok_or_else(|| WorkflowError::NotFound(id.clone()))?;
        let record = decode(bytes)?;
        if &record.summary.id != id {
            return Err(WorkflowError::InvalidState(
                "ledger key does not match record id".into(),
            ));
        }
        Ok(record)
    }

    fn save(&mut self, record: WorkflowRecord) -> Result<(), WorkflowError> {
        let bytes = encode(&record)?;
        if let Some(previous) = self.records.get(&record.summary.id.0) {
            validate_update(&decode(previous)?, &record)?;
        }
        self.records.insert(record.summary.id.0.clone(), bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::model::WorkflowState;

    fn record() -> WorkflowRecord {
        let snapshot = WorkflowState::new(WorkflowId("mock".into()))
            .unwrap()
            .snapshot()
            .clone();
        WorkflowRecord {
            summary: WorkflowSummary {
                id: snapshot.id.clone(),
                title: "mock".into(),
                stage: snapshot.stage,
                updated_at: 1,
            },
            snapshot,
            requirements: None,
            plan: None,
            result: None,
        }
    }

    #[test]
    fn memory_ledger_round_trips_without_creating_runtime_paths() {
        let mut store = MemoryWorkflowStore::default();
        let record = record();
        store.save(record.clone()).unwrap();
        assert_eq!(store.load(&record.summary.id).unwrap(), record);
        assert_eq!(store.list().unwrap(), vec![record.summary]);
        assert!(matches!(
            store.load(&WorkflowId("missing".into())),
            Err(WorkflowError::NotFound(_))
        ));
        let paths = LedgerPaths::new(Path::new("approved-data"));
        assert_eq!(
            paths.record_path(&WorkflowId("mock".into())).unwrap(),
            PathBuf::from("approved-data/workflows/mock.json")
        );
        assert!(paths.record_path(&WorkflowId("../escape".into())).is_err());
    }

    #[test]
    fn corruption_and_unsupported_schema_are_explicit_errors() {
        assert!(matches!(
            decode(b"{broken"),
            Err(WorkflowError::InvalidState(_))
        ));
        let bytes = encode(&record()).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["schema_version"] = 2.into();
        assert!(matches!(
            decode(&serde_json::to_vec(&value).unwrap()),
            Err(WorkflowError::StaleVersion(_))
        ));
        value["schema_version"] = 1.into();
        value["record"]["unexpected"] = true.into();
        assert!(matches!(
            decode(&serde_json::to_vec(&value).unwrap()),
            Err(WorkflowError::InvalidState(_))
        ));
        let mut store = MemoryWorkflowStore::default();
        store.records.insert("mock".into(), b"broken".to_vec());
        assert!(store.list().is_err());
        assert!(store.load(&WorkflowId("mock".into())).is_err());
    }

    #[test]
    fn stale_approvals_and_mismatched_summary_cannot_be_saved() {
        let mut record = record();
        record.snapshot.approved_plan_version = Some(1);
        assert!(encode(&record).is_err());
        record.snapshot.approved_plan_version = None;
        record.summary.id = WorkflowId("other".into());
        assert!(encode(&record).is_err());
    }

    #[test]
    fn disk_roundtrip_reopen_and_compare_save_use_only_repository_fixture() {
        let dir = crate::workflow::testing::RepositoryTempDir::new();
        let mut store = FileWorkflowStore::open(&dir.0).unwrap();
        let initial = record();
        store.save_if_current(initial.clone(), None).unwrap();
        let mut updated = initial.clone();
        let mut state = WorkflowState::restore(updated.snapshot.clone()).unwrap();
        state.revise_requirements().unwrap();
        updated.snapshot = state.snapshot().clone();
        updated.summary.stage = updated.snapshot.stage;
        updated.requirements = Some(serde_json::json!({"goal":"repository-only"}));
        store
            .save_if_current(updated.clone(), Some(&initial.snapshot))
            .unwrap();
        assert!(matches!(
            store.save_if_current(initial.clone(), Some(&initial.snapshot)),
            Err(WorkflowError::StaleVersion(_))
        ));
        assert!(matches!(
            store.save_if_current(initial.clone(), None),
            Err(WorkflowError::StaleVersion(_))
        ));
        let mut reopened = FileWorkflowStore::open(&dir.0).unwrap();
        assert_eq!(reopened.load(&initial.summary.id).unwrap(), updated);
        assert_eq!(reopened.list().unwrap().len(), 1);
        assert!(!dir.0.join("mock.pending").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.0.join("mock.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }

    #[test]
    fn disk_corruption_wrong_id_pending_and_oversize_fail_explicitly() {
        let dir = crate::workflow::testing::RepositoryTempDir::new();
        let mut store = FileWorkflowStore::open(&dir.0).unwrap();
        store.save(record()).unwrap();
        std::fs::write(dir.0.join("mock.pending"), b"other writer").unwrap();
        assert!(store.save(record()).is_err());
        assert_eq!(
            std::fs::read(dir.0.join("mock.pending")).unwrap(),
            b"other writer"
        );
        assert!(store.list().is_err());
        std::fs::remove_file(dir.0.join("mock.pending")).unwrap();
        for bytes in [
            b"{broken".to_vec(),
            vec![b' '; MAX_LEDGER_BYTES as usize + 1],
        ] {
            std::fs::write(dir.0.join("mock.json"), bytes).unwrap();
            assert!(store.load(&WorkflowId("mock".into())).is_err());
            assert!(store.list().is_err());
            assert!(store.save(record()).is_err());
        }
        std::fs::write(dir.0.join("other.json"), encode(&record()).unwrap()).unwrap();
        assert!(store.load(&WorkflowId("other".into())).is_err());
        assert!(store.load(&WorkflowId("../escape".into())).is_err());
        assert!(FileWorkflowStore::open(Path::new("relative")).is_err());
        let mut missing = record();
        let mut state = WorkflowState::restore(missing.snapshot.clone()).unwrap();
        state.revise_requirements().unwrap();
        missing.snapshot = state.snapshot().clone();
        missing.summary.stage = missing.snapshot.stage;
        assert!(encode(&missing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_roots_and_records_cannot_redirect_ledger_io() {
        let dir = crate::workflow::testing::RepositoryTempDir::new();
        let root = dir.0.join("ledger");
        std::fs::create_dir(&root).unwrap();
        let target = dir.0.join("untouched");
        std::fs::write(&target, b"sentinel").unwrap();
        std::os::unix::fs::symlink(&root, dir.0.join("alias")).unwrap();
        assert!(FileWorkflowStore::open(&dir.0.join("alias")).is_err());
        let mut store = FileWorkflowStore::open(&root).unwrap();
        std::os::unix::fs::symlink(&target, root.join("mock.json")).unwrap();
        assert!(store.load(&WorkflowId("mock".into())).is_err());
        assert!(store.save(record()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"sentinel");
    }

    #[test]
    fn memory_ledger_rejects_artifact_edits_rollback_and_corruption_reset() {
        let mut store = MemoryWorkflowStore::default();
        let mut record = record();
        let mut state = WorkflowState::restore(record.snapshot.clone()).unwrap();
        state.revise_requirements().unwrap();
        record.snapshot = state.snapshot().clone();
        record.summary.stage = record.snapshot.stage;
        record.requirements = Some(serde_json::json!({"scope":"original"}));
        store.save(record.clone()).unwrap();
        let mut changed = record.clone();
        changed.requirements = Some(serde_json::json!({"scope":"unversioned edit"}));
        assert!(matches!(
            store.save(changed),
            Err(WorkflowError::StaleVersion(_))
        ));
        state.revise_requirements().unwrap();
        let mut next = record.clone();
        next.snapshot = state.snapshot().clone();
        next.requirements = Some(serde_json::json!({"scope":"revision"}));
        store.save_if_current(next, Some(&record.snapshot)).unwrap();
        assert!(matches!(
            store.save(record.clone()),
            Err(WorkflowError::StaleVersion(_))
        ));
        store.records.insert("mock".into(), b"corrupt".to_vec());
        assert!(store.save(record).is_err());
        assert_eq!(store.records["mock"], b"corrupt");
    }
}
