//! Sole-writer lifecycle wrapper: ownership lock, Prometheus telemetry,
//! periodic passive WAL checkpointing, and fail-closed error handling.

use std::{
    fs::File,
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use sole_writer::{WriteError, WriteOutcome, WriterObserver};
#[cfg(test)]
use sqlx::SqliteConnection;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::{db::LiveDb, health::queued_write_depth};
use crate::metrics::{CheckpointOutcome, DatabaseCondition, DatabaseMetrics, TransactionOutcome};

/// Advisory file lock guarding exclusive single-writer ownership of a database.
pub(super) struct OwnershipLock(Option<File>);

impl OwnershipLock {
    pub(super) fn new(file: File) -> Self {
        Self(Some(file))
    }

    pub(super) fn unlock(&mut self) -> io::Result<()> {
        if let Some(file) = self.0.take() {
            file.unlock()
        } else {
            Ok(())
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn try_clone(&self) -> io::Result<File> {
        self.0
            .as_ref()
            .expect("database ownership lock already released")
            .try_clone()
    }
}

impl Drop for OwnershipLock {
    fn drop(&mut self) {
        // A concurrent fork duplicates descriptors before close-on-exec runs.
        // Unlock explicitly so an inherited descriptor cannot extend ownership.
        if let Some(file) = self.0.take()
            && let Err(error) = file.unlock()
        {
            tracing::error!(%error, "database ownership unlock failed on drop");
        }
    }
}

/// Coordinates fail-closed writer shutdown on unrecoverable SQLite or
/// stored-state corruption errors observed inside write closures.
pub(super) struct FatalState {
    error: Mutex<Option<DatabaseWriterError>>,
    signal: CancellationToken,
    failed_tx: AtomicBool,
    metrics: DatabaseMetrics,
}

impl FatalState {
    pub(super) fn new(metrics: DatabaseMetrics) -> Self {
        Self {
            error: Mutex::new(None),
            signal: CancellationToken::new(),
            failed_tx: AtomicBool::new(false),
            metrics,
        }
    }

    pub(super) fn record(&self, error: DatabaseWriterError) {
        self.failed_tx.store(true, Ordering::Release);
        let mut slot = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            self.metrics.set_condition(error.condition());
            *slot = Some(error);
        }
        drop(slot);
        self.signal.cancel();
    }

    pub(super) fn is_triggered(&self) -> bool {
        self.signal.is_cancelled()
    }

    async fn triggered(&self) {
        self.signal.cancelled().await;
    }

    fn take(&self) -> Option<DatabaseWriterError> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn take_failed_tx(&self) -> bool {
        self.failed_tx.swap(false, Ordering::AcqRel)
    }
}

/// Bridges `sole_writer::WriterObserver` callbacks into Maincopy's Prometheus metrics.
pub(super) struct MetricsObserver {
    metrics: DatabaseMetrics,
    active_writes: Arc<AtomicUsize>,
    fatal: Arc<FatalState>,
    closed: Arc<AtomicBool>,
    suppress_tx_metrics: Arc<AtomicBool>,
}

impl MetricsObserver {
    pub(super) fn new(
        metrics: DatabaseMetrics,
        active_writes: Arc<AtomicUsize>,
        fatal: Arc<FatalState>,
        closed: Arc<AtomicBool>,
        suppress_tx_metrics: Arc<AtomicBool>,
    ) -> Self {
        Self {
            metrics,
            active_writes,
            fatal,
            closed,
            suppress_tx_metrics,
        }
    }
}

impl WriterObserver for MetricsObserver {
    fn on_admitted(&self) {
        let active = self.active_writes.fetch_add(1, Ordering::AcqRel) + 1;
        self.metrics
            .queue_depth
            .set(queued_write_depth(active) as i64);
    }

    fn on_active_done(&self) {
        let previous = self.active_writes.fetch_sub(1, Ordering::AcqRel);
        let active = previous.saturating_sub(1);
        self.metrics
            .queue_depth
            .set(queued_write_depth(active) as i64);
    }

    fn on_outcome(&self, outcome: WriteOutcome) {
        if self.suppress_tx_metrics.load(Ordering::Acquire) {
            return;
        }
        match outcome {
            WriteOutcome::Committed => {
                self.metrics
                    .observe_transaction_outcome(TransactionOutcome::Committed);
                #[cfg(test)]
                abort_after_commit_for_test();
            }
            WriteOutcome::RolledBack => {
                if self.fatal.take_failed_tx() {
                    self.metrics
                        .observe_transaction_outcome(TransactionOutcome::Failed);
                } else if !self.fatal.is_triggered() {
                    self.metrics
                        .observe_transaction_outcome(TransactionOutcome::Rejected);
                }
            }
            WriteOutcome::Failed => {
                self.closed.store(true, Ordering::Release);
                self.metrics
                    .observe_transaction_outcome(TransactionOutcome::Failed);
            }
            WriteOutcome::Rejected | WriteOutcome::ReplyLost => {}
        }
    }

    fn on_duration(&self, elapsed: Duration) {
        if self.suppress_tx_metrics.swap(false, Ordering::AcqRel) {
            return;
        }
        self.metrics.observe_transaction_duration(elapsed);
    }
}

struct CloseOnDrop(Arc<AtomicBool>);

impl CloseOnDrop {
    fn mark_closed(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.mark_closed();
    }
}

/// Supervises the `sole_writer::Writer` task, periodic passive WAL checkpoints,
/// and exclusive file-lock ownership.
pub(crate) struct DatabaseWriter {
    // Mark closed before stopping the SQLite task, and stop the SQLite task
    // before unlocking the file if the writer is dropped without calling `run`.
    closed: CloseOnDrop,
    writer: sole_writer::Writer,
    db: Weak<LiveDb>,
    ownership_lock: OwnershipLock,
    metrics: DatabaseMetrics,
    fatal: Arc<FatalState>,
    suppress_tx_metrics: Arc<AtomicBool>,
}

impl DatabaseWriter {
    pub(super) fn new(
        writer: sole_writer::Writer,
        db: Weak<LiveDb>,
        ownership_lock: OwnershipLock,
        metrics: DatabaseMetrics,
        fatal: Arc<FatalState>,
        closed: Arc<AtomicBool>,
        suppress_tx_metrics: Arc<AtomicBool>,
    ) -> Self {
        Self {
            closed: CloseOnDrop(closed),
            writer,
            db,
            ownership_lock,
            metrics,
            fatal,
            suppress_tx_metrics,
        }
    }

    pub(crate) async fn run(self, shutdown: CancellationToken) -> Result<(), DatabaseWriterError> {
        let Self {
            closed,
            writer,
            db,
            mut ownership_lock,
            metrics,
            fatal,
            suppress_tx_metrics,
        } = self;

        metrics.writer_up.set(1);
        let internal_shutdown = CancellationToken::new();
        let writer_future = writer.run(internal_shutdown.clone());
        tokio::pin!(writer_future);

        let mut checkpoint = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(30),
            Duration::from_secs(30),
        );
        checkpoint.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut stop_reason: Option<Result<(), DatabaseWriterError>> = None;
        let writer_result = loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    stop_reason = Some(Ok(()));
                    closed.mark_closed();
                    internal_shutdown.cancel();
                    break (&mut writer_future).await;
                }
                () = fatal.triggered() => {
                    stop_reason = Some(Err(fatal
                        .take()
                        .unwrap_or(DatabaseWriterError::MutationChannelClosed)));
                    closed.mark_closed();
                    internal_shutdown.cancel();
                    break (&mut writer_future).await;
                }
                result = &mut writer_future => {
                    closed.mark_closed();
                    break result;
                }
                _ = checkpoint.tick() => {
                    let checkpoint_future =
                        checkpoint_database(&db, &metrics, &suppress_tx_metrics);
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => {
                            stop_reason = Some(Ok(()));
                            closed.mark_closed();
                            internal_shutdown.cancel();
                            break (&mut writer_future).await;
                        }
                        () = fatal.triggered() => {
                            stop_reason = Some(Err(fatal
                                .take()
                                .unwrap_or(DatabaseWriterError::MutationChannelClosed)));
                            closed.mark_closed();
                            internal_shutdown.cancel();
                            break (&mut writer_future).await;
                        }
                        result = &mut writer_future => {
                            closed.mark_closed();
                            break result;
                        }
                        outcome = checkpoint_future => {
                            if let Err(error) = outcome {
                                stop_reason = Some(Err(error));
                                closed.mark_closed();
                                internal_shutdown.cancel();
                                break (&mut writer_future).await;
                            }
                        }
                    }
                }
            }
        };

        closed.mark_closed();
        drop(closed);
        metrics.writer_up.set(0);

        // `fork` briefly duplicates every descriptor before `exec` applies
        // close-on-exec. Unlock explicitly so such a child cannot extend
        // ownership beyond the supervised writer's completed shutdown.
        let unlock = ownership_lock.unlock();
        drop(ownership_lock);

        let writer_result = writer_result.map_err(|error| match error.downcast::<sqlx::Error>() {
            Ok(source) => DatabaseWriterError::Close { source },
            Err(error) => map_sole_writer_message(error.to_string()),
        });

        let processing = match (stop_reason, writer_result) {
            (Some(Err(error)), Err(source)) => {
                tracing::error!(error = %source, "database writer task failed during error shutdown");
                Err(error)
            }
            (Some(Err(error)), Ok(())) => Err(error),
            (Some(Ok(())), Ok(())) => {
                if let Some(error) = fatal.take() {
                    Err(error)
                } else {
                    Ok(())
                }
            }
            (Some(Ok(())), Err(error)) | (None, Err(error)) => Err(error),
            (None, Ok(())) => Err(fatal
                .take()
                .unwrap_or(DatabaseWriterError::MutationChannelClosed)),
        };

        let result = match (processing, unlock) {
            (Err(error), unlock) => {
                if let Err(source) = unlock {
                    tracing::error!(error = %source, "database ownership unlock failed after task failure");
                }
                Err(error)
            }
            (Ok(()), Err(source)) => Err(DatabaseWriterError::Unlock { source }),
            (Ok(()), Ok(())) => Ok(()),
        };
        metrics.set_condition(match &result {
            Ok(()) => DatabaseCondition::Stopped,
            Err(error) => error.condition(),
        });
        result
    }

    #[cfg(test)]
    pub(crate) async fn close(self) -> Result<(), DatabaseWriterError> {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        self.run(shutdown).await
    }

    #[cfg(test)]
    async fn checkpoint(&self) -> Result<(), DatabaseWriterError> {
        checkpoint_database(&self.db, &self.metrics, &self.suppress_tx_metrics).await
    }

    #[cfg(all(test, unix))]
    fn clone_ownership_lock(&self) -> io::Result<File> {
        self.ownership_lock.try_clone()
    }
}

enum CheckpointWriteError {
    Sqlx(sqlx::Error),
    Write(WriteError),
}

impl From<WriteError> for CheckpointWriteError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

async fn checkpoint_database(
    db: &Weak<LiveDb>,
    metrics: &DatabaseMetrics,
    suppress_tx_metrics: &Arc<AtomicBool>,
) -> Result<(), DatabaseWriterError> {
    let Some(live) = db.upgrade() else {
        return Ok(());
    };
    if live.is_closed() {
        return Ok(());
    }
    let live_for_write = Arc::clone(&live);
    let suppress = Arc::clone(suppress_tx_metrics);
    let result: Result<(i64, i64, i64), CheckpointWriteError> = live
        .db
        .write(move |conn, _now| {
            Box::pin(async move {
                // `sole-writer` runs one command at a time and calls `on_outcome`
                // followed by `on_duration`, which clears this flag before the
                // next command executes.
                suppress.store(true, Ordering::Release);
                if live_for_write.is_closed() {
                    return Err(CheckpointWriteError::Write(WriteError::Unavailable));
                }
                sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(PASSIVE)")
                    .fetch_one(conn)
                    .await
                    .map_err(CheckpointWriteError::Sqlx)
            })
        })
        .await;
    match result {
        Ok(row) => record_checkpoint_result(Ok(row), metrics),
        Err(CheckpointWriteError::Sqlx(source)) => record_checkpoint_result(Err(source), metrics),
        Err(CheckpointWriteError::Write(WriteError::Unavailable)) => {
            if !live.is_closed() {
                metrics.observe_checkpoint(CheckpointOutcome::Busy);
            }
            Ok(())
        }
        Err(CheckpointWriteError::Write(WriteError::OutcomeUnknown)) => {
            metrics.observe_checkpoint(CheckpointOutcome::Busy);
            Ok(())
        }
        Err(CheckpointWriteError::Write(WriteError::Database(source))) => {
            record_checkpoint_result(Err(source), metrics)
        }
        Err(CheckpointWriteError::Write(WriteError::Invariant(message))) => {
            metrics.observe_checkpoint(CheckpointOutcome::Failed);
            Err(DatabaseWriterError::Checkpoint {
                source: sqlx::Error::Protocol(message.to_owned()),
            })
        }
    }
}

#[cfg(test)]
async fn checkpoint_connection(
    connection: &mut SqliteConnection,
    metrics: &DatabaseMetrics,
) -> Result<(), DatabaseWriterError> {
    let result = sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(PASSIVE)")
        .fetch_one(connection)
        .await;
    record_checkpoint_result(result, metrics)
}

fn record_checkpoint_result(
    result: Result<(i64, i64, i64), sqlx::Error>,
    metrics: &DatabaseMetrics,
) -> Result<(), DatabaseWriterError> {
    let report = result
        .map_err(|source| DatabaseWriterError::Checkpoint { source })
        .and_then(CheckpointReport::try_from);
    match report {
        Ok(report) => {
            metrics.wal_frames.set(report.frames);
            metrics.checkpointed_frames.set(report.copied);
            metrics.observe_checkpoint(report.outcome);
            Ok(())
        }
        Err(error) => {
            metrics.observe_checkpoint(CheckpointOutcome::Failed);
            Err(error)
        }
    }
}

fn map_sole_writer_message(message: String) -> DatabaseWriterError {
    if message.starts_with("begin a write transaction:") {
        DatabaseWriterError::Begin {
            source: sqlx::Error::Protocol(message),
        }
    } else if message.starts_with("commit a write transaction:") {
        DatabaseWriterError::Commit {
            source: sqlx::Error::Protocol(message),
        }
    } else if message.starts_with("roll back a write transaction:") {
        DatabaseWriterError::Rollback {
            source: sqlx::Error::Protocol(message),
        }
    } else {
        DatabaseWriterError::Close {
            source: sqlx::Error::Protocol(message),
        }
    }
}

/// SQLite reports -1/-1 only when the connection has no WAL; mixed sentinel values are invalid.
struct CheckpointReport {
    frames: i64,
    copied: i64,
    outcome: CheckpointOutcome,
}

impl TryFrom<(i64, i64, i64)> for CheckpointReport {
    type Error = DatabaseWriterError;

    fn try_from((busy, frames, copied): (i64, i64, i64)) -> Result<Self, Self::Error> {
        let (frames, copied) = match (frames, copied) {
            (-1, -1) => (0, 0),
            (frames, copied) if copied >= 0 && frames >= copied => (frames, copied),
            _ => return Err(DatabaseWriterError::InvalidCheckpoint),
        };
        let outcome = match busy {
            0 if copied == frames => CheckpointOutcome::Complete,
            0 | 1 => CheckpointOutcome::Busy,
            _ => return Err(DatabaseWriterError::InvalidCheckpoint),
        };
        Ok(Self {
            frames,
            copied,
            outcome,
        })
    }
}

#[cfg(test)]
const CRASH_POINT_ENV: &str = "MAINCOPY_TEST_WRITER_CRASH_POINT";

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WriterCrashPoint {
    AfterApplyBeforeCommit,
    AfterCommitBeforeReply,
}

#[cfg(test)]
impl WriterCrashPoint {
    const fn name(self) -> &'static str {
        match self {
            Self::AfterApplyBeforeCommit => "after-apply-before-commit",
            Self::AfterCommitBeforeReply => "after-commit-before-reply",
        }
    }
}

#[cfg(test)]
fn abort_at(reached: WriterCrashPoint) {
    if std::env::var(CRASH_POINT_ENV).as_deref() == Ok(reached.name()) {
        eprintln!("writer crash point reached: {reached:?}");
        std::process::abort();
    }
}

#[cfg(test)]
pub(super) fn abort_before_commit_for_test() {
    abort_at(WriterCrashPoint::AfterApplyBeforeCommit);
}

#[cfg(test)]
fn abort_after_commit_for_test() {
    abort_at(WriterCrashPoint::AfterCommitBeforeReply);
}

#[derive(Debug, Error)]
pub(crate) enum DatabaseWriterError {
    #[error("the passive WAL checkpoint failed")]
    Checkpoint {
        #[source]
        source: sqlx::Error,
    },
    #[error("the passive WAL checkpoint returned invalid state")]
    InvalidCheckpoint,
    #[error("all database store handles closed unexpectedly")]
    MutationChannelClosed,
    #[error("database transaction could not begin")]
    Begin {
        #[source]
        source: sqlx::Error,
    },
    #[error("database command execution failed")]
    Operation {
        #[source]
        source: sqlx::Error,
    },
    #[error("persisted {entity} data is invalid")]
    CorruptData { entity: &'static str },
    #[error("database transaction rollback failed")]
    Rollback {
        #[source]
        source: sqlx::Error,
    },
    #[error("database transaction commit result is unknown")]
    Commit {
        #[source]
        source: sqlx::Error,
    },
    #[error("database writer connection failed to close")]
    Close {
        #[source]
        source: sqlx::Error,
    },
    #[error("database ownership lock failed to release")]
    Unlock {
        #[source]
        source: io::Error,
    },
}

impl DatabaseWriterError {
    fn condition(&self) -> DatabaseCondition {
        match self {
            Self::CorruptData { .. } => DatabaseCondition::Corruption,
            Self::Checkpoint { .. } | Self::InvalidCheckpoint => {
                DatabaseCondition::CheckpointFailed
            }
            Self::MutationChannelClosed => DatabaseCondition::Stopped,
            Self::Begin { source }
            | Self::Operation { source }
            | Self::Rollback { source }
            | Self::Commit { source }
            | Self::Close { source } => classify_database_failure(source),
            Self::Unlock { .. } => DatabaseCondition::IoFailure,
        }
    }
}

fn sqlite_error_code(error: &sqlx::Error) -> Option<u32> {
    if let Some(code) = error
        .as_database_error()
        .and_then(|error| error.code())
        .and_then(|code| code.parse::<u32>().ok())
    {
        return Some(code);
    }
    if let sqlx::Error::Protocol(message) = error
        && let Some((_, rest)) = message.split_once("error returned from database: (code: ")
        && let Some((digits, _)) = rest.split_once(')')
        && let Ok(code) = digits.parse::<u32>()
    {
        return Some(code);
    }
    None
}

fn classify_database_failure(error: &sqlx::Error) -> DatabaseCondition {
    let code = sqlite_error_code(error).map(|code| code & 0xff);
    match code {
        Some(11 | 26) => DatabaseCondition::Corruption,
        Some(13) => DatabaseCondition::DiskFull,
        _ => DatabaseCondition::IoFailure,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future as _,
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        task::{Context, Poll, Waker},
    };

    use sqlx::Connection as _;
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::*;
    use crate::{
        config::{
            DatabaseBusyTimeout, DatabaseConfigurationView, DatabaseReadPoolSize,
            DatabaseWriterQueueCapacity,
        },
        database::{
            self, DatabaseAdmissionError, DatabaseCommandError, DatabaseMutationError,
            DatabaseStore,
        },
        domain::publication::store::{
            ActivationIntent, BeginPublishNow, BeginScheduledActivation, CommandIdempotencyKey,
            FinishPublication, InstallStartupSnapshot, ObservedPostRevision, PublicationRoute,
            PublicationRouteOwnershipError, PublishNowState, SchedulePublication, SiteHead,
        },
    };
    use markdown_compiler::{
        ContentTreeDigest, DraftStatus, PostAlias, PostId, PostRevisionDigest, PostSlug,
        PreviewDigest, SiteSnapshotDigest,
    };

    const POST_ID: &str = "11111111-1111-4111-8111-111111111111";
    const OTHER_POST_ID: &str = "22222222-2222-4222-8222-222222222222";
    const REVISION_BYTES: [u8; 32] = [0x11; 32];
    const PUBLICATION_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const OTHER_PUBLICATION_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const COMMAND_ID: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    const OTHER_COMMAND_ID: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
    const CRASH_DATABASE_ENV: &str = "MAINCOPY_TEST_WRITER_CRASH_DATABASE";
    const CRASH_HELPER_TEST: &str = "database::writer::tests::begin_publication_crash_process";

    fn configuration(path: &Path) -> DatabaseConfigurationView<'_> {
        configuration_with_capacity(path, 8)
    }

    fn configuration_with_capacity(path: &Path, capacity: usize) -> DatabaseConfigurationView<'_> {
        DatabaseConfigurationView {
            path,
            busy_timeout: DatabaseBusyTimeout::from_milliseconds(1_000).unwrap(),
            writer_queue_capacity: DatabaseWriterQueueCapacity::new(capacity).unwrap(),
            read_pool_size: DatabaseReadPoolSize::new(2).unwrap(),
        }
    }

    async fn database_with_initial_snapshot(
        capacity: usize,
    ) -> (tempfile::TempDir, PathBuf, DatabaseStore, DatabaseWriter) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state/maincopy.db");
        let (store, writer) = database::open(configuration_with_capacity(&path, capacity))
            .await
            .unwrap();
        store
            .sole_writer()
            .write::<_, WriteError, _>(move |conn, _now| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO site_revisions (\
                            site_revision_digest, version, activated_at_ns\
                         ) VALUES (?, 1, 10)",
                    )
                    .bind(site_digest(0x10).as_bytes().as_slice())
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO site_state (singleton, current_site_digest, version) \
                         VALUES (1, ?, 1)",
                    )
                    .bind(site_digest(0x10).as_bytes().as_slice())
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO post_revisions (\
                            stable_post_id, revision_digest, slug, publication_status, \
                            first_observed_at_ns\
                         ) VALUES (?, ?, 'first', 'publishable', 1)",
                    )
                    .bind(uuid(POST_ID).as_bytes().as_slice())
                    .bind(REVISION_BYTES.as_slice())
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        (root, path, store, writer)
    }

    async fn empty_database(
        capacity: usize,
    ) -> (tempfile::TempDir, PathBuf, DatabaseStore, DatabaseWriter) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state/maincopy.db");
        let (store, writer) = database::open(configuration_with_capacity(&path, capacity))
            .await
            .unwrap();
        (root, path, store, writer)
    }

    fn uuid(value: &str) -> Uuid {
        Uuid::parse_str(value).unwrap()
    }

    fn startup_command(
        expected: Option<SiteHead>,
        candidate: SiteSnapshotDigest,
    ) -> InstallStartupSnapshot {
        InstallStartupSnapshot {
            expected,
            candidate_digest: candidate,
            activated_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
            source_commit: None,
            posts: vec![ObservedPostRevision {
                stable_post_id: PostId::parse(POST_ID).unwrap(),
                revision_digest: PostRevisionDigest::from_bytes(REVISION_BYTES),
                publication_status: DraftStatus::Publishable,
                slug: PostSlug::parse("first").unwrap(),
            }],
        }
    }

    fn site_digest(byte: u8) -> SiteSnapshotDigest {
        SiteSnapshotDigest::from_bytes([byte; 32])
    }

    fn content_digest(byte: u8) -> ContentTreeDigest {
        ContentTreeDigest::from_bytes([byte; 32])
    }

    fn preview_digest(byte: u8) -> PreviewDigest {
        PreviewDigest::from_bytes([byte; 32])
    }

    fn begin_publication(
        creation_key: &str,
        publication_id: &str,
        expected_site: SiteHead,
        candidate: SiteSnapshotDigest,
        now: i64,
    ) -> BeginPublishNow {
        BeginPublishNow {
            creation_key: CommandIdempotencyKey::new(uuid(creation_key)),
            publication_id: uuid(publication_id),
            stable_post_id: PostId::parse(POST_ID).unwrap(),
            pinned_post_digest: PostRevisionDigest::from_bytes(REVISION_BYTES),
            expected_revision: None,
            expected_site,
            source_commit: None,
            content_digest: content_digest(0x44),
            accepted_preview_digest: preview_digest(0x55),
            now: OffsetDateTime::from_unix_timestamp(now).unwrap(),
            candidate_site_digest: candidate,
        }
    }

    fn schedule_command(
        creation_key: &str,
        publication_id: &str,
        expected_site: SiteHead,
        retained_content: ContentTreeDigest,
    ) -> SchedulePublication {
        SchedulePublication {
            creation_key: CommandIdempotencyKey::new(uuid(creation_key)),
            publication_id: uuid(publication_id),
            stable_post_id: PostId::parse(POST_ID).unwrap(),
            pinned_post_digest: PostRevisionDigest::from_bytes(REVISION_BYTES),
            expected_revision: None,
            expected_site,
            source_commit: None,
            content_digest: retained_content,
            accepted_preview_digest: preview_digest(0x55),
            slug: PostSlug::parse("first").unwrap(),
            aliases: Arc::from([
                PostAlias::parse("former-first").unwrap(),
                PostAlias::parse("legacy-first").unwrap(),
            ]),
            accepted_at: OffsetDateTime::from_unix_timestamp(20).unwrap(),
            scheduled_at: OffsetDateTime::from_unix_timestamp(30).unwrap(),
        }
    }

    fn finish_publication_command(
        publication_id: &str,
        expected_site: SiteHead,
        candidate: SiteSnapshotDigest,
    ) -> FinishPublication {
        FinishPublication {
            publication_id: uuid(publication_id),
            newsletter: None,
            teaser: None,
            expected_publication_version: 2,
            expected_site,
            candidate_site_digest: candidate,
            slug: PostSlug::parse("first").unwrap(),
            aliases: Arc::from([
                PostAlias::parse("former-first").unwrap(),
                PostAlias::parse("legacy-first").unwrap(),
            ]),
        }
    }

    async fn stop_writer(
        shutdown: CancellationToken,
        task: tokio::task::JoinHandle<Result<(), DatabaseWriterError>>,
    ) {
        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    fn run_crash_process(path: &Path, crash_point: WriterCrashPoint) {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(CRASH_HELPER_TEST)
            .arg("--nocapture")
            .env(CRASH_DATABASE_ENV, path)
            .env(CRASH_POINT_ENV, crash_point.name())
            .output()
            .unwrap();

        assert!(
            !output.status.success(),
            "crash process unexpectedly survived:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("writer crash point reached: {crash_point:?}")),
            "crash process failed before reaching {crash_point:?}:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    async fn count_canonical_publications(store: &DatabaseStore) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM canonical_publications")
            .fetch_one(store.readers())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn startup_snapshot_install_is_idempotent_cas_guarded_and_reuses_history() {
        let (_root, path, store, writer) = empty_database(4).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let first = store
            .publications
            .install_startup_snapshot(startup_command(None, site_digest(0x11)))
            .await
            .unwrap();
        assert_eq!(first.version, 1);
        assert_eq!(
            store
                .publications
                .startup_snapshot_state()
                .await
                .unwrap()
                .site,
            Some(first.clone())
        );

        let retry = store
            .publications
            .install_startup_snapshot(startup_command(None, first.digest.clone()))
            .await
            .unwrap();
        assert_eq!(retry, first);

        let second = store
            .publications
            .install_startup_snapshot(startup_command(Some(first.clone()), site_digest(0x22)))
            .await
            .unwrap();
        assert_eq!(second.version, 2);

        let restored = store
            .publications
            .install_startup_snapshot(startup_command(Some(second.clone()), first.digest.clone()))
            .await
            .unwrap();
        assert_eq!(restored.version, 3);
        assert_eq!(restored.digest, first.digest);

        let stale = store
            .publications
            .install_startup_snapshot(startup_command(Some(first), site_digest(0x33)))
            .await;
        assert_eq!(
            stale,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );
        assert_eq!(
            store
                .publications
                .startup_snapshot_state()
                .await
                .unwrap()
                .site,
            Some(restored)
        );

        stop_writer(shutdown, task).await;
        drop(store);
        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        let site_revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM site_revisions")
            .fetch_one(reopened_store.readers())
            .await
            .unwrap();
        let post_revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM post_revisions")
            .fetch_one(reopened_store.readers())
            .await
            .unwrap();
        assert_eq!(site_revisions, 2);
        assert_eq!(post_revisions, 1);
        reopened_writer.close().await.unwrap();
        drop(reopened_store);
    }

    #[tokio::test]
    async fn immediate_publication_is_recoverable_and_idempotent() {
        let (_root, path, store, writer) = empty_database(8).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let initial = store
            .publications
            .install_startup_snapshot(startup_command(None, site_digest(0x10)))
            .await
            .unwrap();
        let candidate = site_digest(0x20);
        let begun = store
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                initial.clone(),
                candidate.clone(),
                20,
            ))
            .await
            .unwrap();
        let PublishNowState::Activating(begun) = begun else {
            panic!("new publication must be activating");
        };
        assert_eq!(begun.publication.view().version, 2);
        assert_eq!(
            begun
                .publication
                .view()
                .activation_started_at
                .unwrap()
                .unix_timestamp(),
            20
        );
        assert_eq!(begun.candidate_site_digest, candidate);
        assert_eq!(begun.content_digest, content_digest(0x44));
        assert_eq!(begun.accepted_preview_digest, preview_digest(0x55));

        let mut activating_replay = begin_publication(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial.clone(),
            site_digest(0x99),
            99,
        );
        activating_replay.content_digest = content_digest(0x99);
        let PublishNowState::Activating(activating_replay) = store
            .publications
            .begin_publish_now(activating_replay)
            .await
            .unwrap()
        else {
            panic!("an activating retry must remain activating");
        };
        assert_eq!(activating_replay.content_digest, content_digest(0x44));
        assert_eq!(
            activating_replay.accepted_preview_digest,
            preview_digest(0x55)
        );

        let recovery = store.publications.startup_snapshot_state().await.unwrap();
        assert!(recovery.ledger.is_empty());
        assert_eq!(recovery.activating.len(), 1);
        assert_eq!(recovery.activating[0].candidate_site_digest, candidate);
        assert_eq!(recovery.activating[0].content_digest, content_digest(0x44));
        assert_eq!(
            recovery.activating[0].accepted_preview_digest,
            preview_digest(0x55)
        );

        let finished = store
            .publications
            .finish_publication(finish_publication_command(
                PUBLICATION_ID,
                initial.clone(),
                candidate.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(finished.publication.view().version, 3);
        assert_eq!(
            finished
                .publication
                .view()
                .published_at
                .unwrap()
                .unix_timestamp(),
            20
        );
        assert_eq!(finished.site.digest, candidate);
        assert_eq!(finished.site.version, 2);
        assert_eq!(finished.accepted_preview_digest, preview_digest(0x55));

        let state = store.publications.startup_snapshot_state().await.unwrap();
        assert!(state.activating.is_empty());
        assert_eq!(state.ledger.len(), 1);
        assert_eq!(state.site, Some(finished.site.clone()));

        let finish_retry = store
            .publications
            .finish_publication(finish_publication_command(
                PUBLICATION_ID,
                initial.clone(),
                candidate.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(finish_retry, finished);

        let mut replay = begin_publication(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial,
            site_digest(0x99),
            99,
        );
        replay.content_digest = content_digest(0x99);
        let begin_retry = store.publications.begin_publish_now(replay).await.unwrap();
        let PublishNowState::Published(begin_retry) = begin_retry else {
            panic!("creation-key retry must return the committed publication");
        };
        let finished_view = finished.publication.view();
        assert_eq!(begin_retry.publication_id, finished.publication_id);
        assert_eq!(begin_retry.stable_post_id, finished_view.stable_post_id);
        assert_eq!(begin_retry.revision, finished_view.pinned_post_digest);
        assert_eq!(
            begin_retry.accepted_preview_digest,
            finished.accepted_preview_digest
        );
        assert_eq!(
            begin_retry.published_at,
            finished_view.published_at.unwrap()
        );
        assert_eq!(begin_retry.site, finished.site);

        let mut conflicting_replay = begin_publication(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            finished.site.clone(),
            site_digest(0x98),
            98,
        );
        conflicting_replay.accepted_preview_digest = preview_digest(0x56);
        assert_eq!(
            store
                .publications
                .begin_publish_now(conflicting_replay)
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::IdempotencyConflict
            ))
        );

        stop_writer(shutdown, task).await;
        drop(store);
        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        let routes: Vec<(String, Vec<u8>, Vec<u8>, String)> = sqlx::query_as(
            "SELECT route, stable_post_id, revision_digest, kind \
             FROM publication_routes ORDER BY route",
        )
        .fetch_all(reopened_store.readers())
        .await
        .unwrap();
        assert_eq!(routes.len(), 3);
        for (_, post_id, revision, _) in &routes {
            assert_eq!(post_id, uuid(POST_ID).as_bytes());
            assert_eq!(revision, &REVISION_BYTES);
        }
        assert_eq!(routes[0].0, "first");
        assert_eq!(routes[0].3, "post");
        assert_eq!(routes[1].0, "former-first");
        assert_eq!(routes[1].3, "alias");
        assert_eq!(routes[2].0, "legacy-first");
        assert_eq!(routes[2].3, "alias");
        let canonical: (String, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT state, creation_key, activation_site_digest, content_tree_digest, \
                    accepted_preview_digest \
             FROM canonical_publications WHERE publication_id = ?",
        )
        .bind(uuid(PUBLICATION_ID).as_bytes().as_slice())
        .fetch_one(reopened_store.readers())
        .await
        .unwrap();
        assert_eq!(canonical.0, "published");
        assert_eq!(canonical.1, uuid(COMMAND_ID).as_bytes());
        assert_eq!(canonical.2, candidate.as_bytes());
        assert_eq!(canonical.3, content_digest(0x44).as_bytes());
        assert_eq!(canonical.4, preview_digest(0x55).as_bytes());
        reopened_writer.close().await.unwrap();
        drop(reopened_store);
    }

    #[tokio::test]
    async fn publication_finish_rejects_a_route_claimed_after_activation_began() {
        let (_root, _path, store, writer) = empty_database(8).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let mut startup = startup_command(None, site_digest(0x31));
        startup.posts.push(ObservedPostRevision {
            stable_post_id: PostId::parse(OTHER_POST_ID).unwrap(),
            revision_digest: PostRevisionDigest::from_bytes([0x22; 32]),
            publication_status: DraftStatus::Publishable,
            slug: PostSlug::parse("second").unwrap(),
        });
        let initial = store
            .publications
            .install_startup_snapshot(startup)
            .await
            .unwrap();
        let candidate = site_digest(0x32);
        let activating = store
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                initial.clone(),
                candidate.clone(),
                20,
            ))
            .await
            .unwrap();
        assert!(matches!(activating, PublishNowState::Activating(_)));

        let mut competing = schedule_command(
            OTHER_COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial.clone(),
            content_digest(0x52),
        );
        competing.stable_post_id = PostId::parse(OTHER_POST_ID).unwrap();
        competing.pinned_post_digest = PostRevisionDigest::from_bytes([0x22; 32]);
        competing.slug = PostSlug::parse("second").unwrap();
        competing.aliases = Arc::from([PostAlias::parse("legacy-first").unwrap()]);
        store
            .publications
            .schedule_publication(competing)
            .await
            .unwrap();

        assert_eq!(
            store
                .publications
                .finish_publication(finish_publication_command(
                    PUBLICATION_ID,
                    initial.clone(),
                    candidate,
                ))
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );
        let durable = store.publications.startup_snapshot_state().await.unwrap();
        assert_eq!(durable.site, Some(initial));
        assert_eq!(durable.activating.len(), 1);
        assert_eq!(durable.scheduled.len(), 1);
        assert!(
            store
                .publications
                .ensure_routes_available(
                    &PostId::parse(POST_ID).unwrap(),
                    &PostSlug::parse("first").unwrap(),
                    &[PostAlias::parse("former-first").unwrap()],
                )
                .await
                .is_ok()
        );
        assert!(matches!(
            store
                .publications
                .ensure_routes_available(
                    &PostId::parse(POST_ID).unwrap(),
                    &PostSlug::parse("unclaimed").unwrap(),
                    &[PostAlias::parse("legacy-first").unwrap()],
                )
                .await,
            Err(PublicationRouteOwnershipError::Conflict {
                route: PublicationRoute::Alias(alias),
            }) if alias.as_str() == "legacy-first"
        ));

        stop_writer(shutdown, task).await;
        drop(store);
    }

    #[tokio::test]
    async fn scheduled_publication_reserves_routes_and_replays_retained_content() {
        let (_root, path, store, writer) = empty_database(8).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let mut startup = startup_command(None, site_digest(0x21));
        startup.posts.push(ObservedPostRevision {
            stable_post_id: PostId::parse(OTHER_POST_ID).unwrap(),
            revision_digest: PostRevisionDigest::from_bytes([0x22; 32]),
            publication_status: DraftStatus::Publishable,
            slug: PostSlug::parse("second").unwrap(),
        });
        let initial = store
            .publications
            .install_startup_snapshot(startup)
            .await
            .unwrap();
        let retained = content_digest(0x51);
        let scheduled = store
            .publications
            .schedule_publication(schedule_command(
                COMMAND_ID,
                PUBLICATION_ID,
                initial.clone(),
                retained.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(scheduled.content_digest, retained);
        assert_eq!(scheduled.accepted_preview_digest, preview_digest(0x55));
        assert!(matches!(
            store
                .publications
                .ensure_routes_available(
                    &PostId::parse(OTHER_POST_ID).unwrap(),
                    &PostSlug::parse("unrelated").unwrap(),
                    &[PostAlias::parse("former-first").unwrap()],
                )
                .await,
            Err(PublicationRouteOwnershipError::Conflict {
                route: PublicationRoute::Alias(alias),
            }) if alias.as_str() == "former-first"
        ));

        let mut route_conflict = schedule_command(
            OTHER_COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial.clone(),
            content_digest(0x54),
        );
        route_conflict.stable_post_id = PostId::parse(OTHER_POST_ID).unwrap();
        route_conflict.pinned_post_digest = PostRevisionDigest::from_bytes([0x22; 32]);
        route_conflict.slug = PostSlug::parse("second").unwrap();
        route_conflict.aliases = Arc::from([
            PostAlias::parse("new-reservation").unwrap(),
            PostAlias::parse("former-first").unwrap(),
        ]);
        assert_eq!(
            store
                .publications
                .schedule_publication(route_conflict)
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );
        assert!(
            store
                .publications
                .ensure_routes_available(
                    &PostId::parse("33333333-3333-4333-8333-333333333333").unwrap(),
                    &PostSlug::parse("second").unwrap(),
                    &[PostAlias::parse("new-reservation").unwrap()],
                )
                .await
                .is_ok()
        );
        let replay = store
            .publications
            .schedule_publication(schedule_command(
                COMMAND_ID,
                OTHER_PUBLICATION_ID,
                initial.clone(),
                content_digest(0x52),
            ))
            .await
            .unwrap();
        assert_eq!(replay, scheduled);
        let mut preview_conflict = schedule_command(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial.clone(),
            content_digest(0x53),
        );
        preview_conflict.accepted_preview_digest = preview_digest(0x56);
        assert_eq!(
            store
                .publications
                .schedule_publication(preview_conflict)
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::IdempotencyConflict
            ))
        );
        let mut conflicting = schedule_command(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            initial.clone(),
            content_digest(0x53),
        );
        conflicting.scheduled_at = OffsetDateTime::from_unix_timestamp(31).unwrap();
        assert_eq!(
            store.publications.schedule_publication(conflicting).await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::IdempotencyConflict
            ))
        );
        let next = store
            .publications
            .next_scheduled_publication()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.content_digest, retained);
        assert_eq!(next.accepted_preview_digest, preview_digest(0x55));

        let begun = store
            .publications
            .begin_scheduled_activation(BeginScheduledActivation {
                intent: ActivationIntent::Due,
                publication_id: uuid(PUBLICATION_ID),
                expected_publication_version: 1,
                expected_site: initial,
                now: OffsetDateTime::from_unix_timestamp(30).unwrap(),
                candidate_site_digest: site_digest(0x22),
            })
            .await
            .unwrap();
        assert_eq!(begun.content_digest, retained);
        assert_eq!(begun.accepted_preview_digest, preview_digest(0x55));

        stop_writer(shutdown, task).await;
        drop(store);
        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        let reserved_routes: i64 = sqlx::query_scalar("SELECT count(*) FROM publication_routes")
            .fetch_one(reopened_store.readers())
            .await
            .unwrap();
        assert_eq!(reserved_routes, 3);
        let persisted: (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT content_tree_digest, accepted_preview_digest \
             FROM canonical_publications WHERE publication_id = ?",
        )
        .bind(uuid(PUBLICATION_ID).as_bytes().as_slice())
        .fetch_one(reopened_store.readers())
        .await
        .unwrap();
        assert_eq!(persisted.0, retained.as_bytes());
        assert_eq!(persisted.1, preview_digest(0x55).as_bytes());
        let reopened_shutdown = CancellationToken::new();
        let reopened_task = tokio::spawn(reopened_writer.run(reopened_shutdown.clone()));
        assert!(matches!(
            reopened_store
                .publications
                .ensure_routes_available(
                    &PostId::parse(OTHER_POST_ID).unwrap(),
                    &PostSlug::parse("unrelated").unwrap(),
                    &[PostAlias::parse("former-first").unwrap()],
                )
                .await,
            Err(PublicationRouteOwnershipError::Conflict {
                route: PublicationRoute::Alias(alias),
            }) if alias.as_str() == "former-first"
        ));
        stop_writer(reopened_shutdown, reopened_task).await;
        drop(reopened_store);
    }

    #[tokio::test]
    async fn publication_begin_guards_head_history_concurrency_and_creation_identity() {
        let (_root, _path, store, writer) = empty_database(8).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));
        let first = store
            .publications
            .install_startup_snapshot(startup_command(None, site_digest(0x31)))
            .await
            .unwrap();
        let current = store
            .publications
            .install_startup_snapshot(startup_command(Some(first.clone()), site_digest(0x32)))
            .await
            .unwrap();

        for rejected in [
            begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                first.clone(),
                site_digest(0x33),
                20,
            ),
            begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                current.clone(),
                first.digest.clone(),
                20,
            ),
        ] {
            assert_eq!(
                store.publications.begin_publish_now(rejected).await,
                Err(DatabaseMutationError::Command(
                    DatabaseCommandError::Rejected
                ))
            );
        }

        store
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                current.clone(),
                site_digest(0x34),
                20,
            ))
            .await
            .unwrap();
        assert_eq!(
            store
                .publications
                .begin_publish_now(begin_publication(
                    OTHER_COMMAND_ID,
                    OTHER_PUBLICATION_ID,
                    current.clone(),
                    site_digest(0x35),
                    21,
                ))
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );

        let mut conflicting = begin_publication(
            COMMAND_ID,
            OTHER_PUBLICATION_ID,
            current,
            site_digest(0x36),
            22,
        );
        conflicting.stable_post_id = PostId::parse(OTHER_POST_ID).unwrap();
        assert_eq!(
            store.publications.begin_publish_now(conflicting).await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::IdempotencyConflict
            ))
        );
        stop_writer(shutdown, task).await;
    }

    #[tokio::test]
    async fn publication_begin_rejects_a_draft_revision_without_consuming_the_key() {
        let (_root, _path, store, writer) = empty_database(4).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));
        let mut install = startup_command(None, site_digest(0x40));
        install.posts[0].publication_status = DraftStatus::Draft;
        let initial = store
            .publications
            .install_startup_snapshot(install)
            .await
            .unwrap();

        assert_eq!(
            store
                .publications
                .begin_publish_now(begin_publication(
                    COMMAND_ID,
                    PUBLICATION_ID,
                    initial,
                    site_digest(0x41),
                    20,
                ))
                .await,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );
        stop_writer(shutdown, task).await;
    }

    #[tokio::test]
    async fn begin_publication_crash_process() {
        let Some(path) = std::env::var_os(CRASH_DATABASE_ENV) else {
            return;
        };
        let path = PathBuf::from(path);
        let (handle, writer) = database::open(configuration_with_capacity(&path, 1))
            .await
            .unwrap();
        let _task = tokio::spawn(writer.run(CancellationToken::new()));
        let response = handle
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                SiteHead {
                    digest: site_digest(0x10),
                    version: 1,
                },
                site_digest(0x20),
                20,
            ))
            .await;

        panic!("writer did not abort: response={response:?}");
    }

    #[tokio::test]
    async fn begin_publication_recovers_at_both_crash_boundaries() {
        for (crash_point, committed_rows) in [
            (WriterCrashPoint::AfterApplyBeforeCommit, 0),
            (WriterCrashPoint::AfterCommitBeforeReply, 1),
        ] {
            let (_root, path, store, writer) = database_with_initial_snapshot(4).await;
            writer.close().await.unwrap();
            drop(store);

            run_crash_process(&path, crash_point);

            let (reopened_store, reopened_writer) =
                database::open(configuration_with_capacity(&path, 1))
                    .await
                    .unwrap();
            assert_eq!(
                count_canonical_publications(&reopened_store).await,
                committed_rows
            );

            if crash_point == WriterCrashPoint::AfterCommitBeforeReply {
                let shutdown = CancellationToken::new();
                let task = tokio::spawn(reopened_writer.run(shutdown.clone()));
                let retry = reopened_store
                    .publications
                    .begin_publish_now(begin_publication(
                        COMMAND_ID,
                        PUBLICATION_ID,
                        SiteHead {
                            digest: site_digest(0x10),
                            version: 1,
                        },
                        site_digest(0x20),
                        20,
                    ))
                    .await
                    .unwrap();
                let PublishNowState::Activating(retry) = retry else {
                    panic!("a committed immediate publication must replay as activating");
                };
                assert_eq!(retry.publication_id, uuid(PUBLICATION_ID));
                assert_eq!(retry.candidate_site_digest, site_digest(0x20));
                stop_writer(shutdown, task).await;
                drop(reopened_store);

                let (verified_store, verified_writer) =
                    database::open(configuration(&path)).await.unwrap();
                assert_eq!(count_canonical_publications(&verified_store).await, 1);
                verified_writer.close().await.unwrap();
                drop(verified_store);
            } else {
                reopened_writer.close().await.unwrap();
                drop(reopened_store);
            }
        }
    }

    #[tokio::test]
    async fn a_dropped_response_does_not_cancel_an_accepted_write() {
        let (_root, _path, handle, writer) = database_with_initial_snapshot(4).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let (started, release) = handle.sole_writer().mutations().hold();
        started.await.unwrap();

        let mut abandoned = Box::pin(handle.publications.begin_publish_now(begin_publication(
            COMMAND_ID,
            PUBLICATION_ID,
            SiteHead {
                digest: site_digest(0x10),
                version: 1,
            },
            site_digest(0x20),
            20,
        )));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            abandoned.as_mut().poll(&mut context),
            Poll::Pending
        ));
        drop(abandoned);
        release.send(()).unwrap();

        let replay = handle
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                SiteHead {
                    digest: site_digest(0x10),
                    version: 1,
                },
                site_digest(0x20),
                20,
            ))
            .await
            .unwrap();
        let PublishNowState::Activating(replay) = replay else {
            panic!("the accepted publication must commit after its receiver is dropped");
        };
        assert_eq!(replay.publication_id, uuid(PUBLICATION_ID));

        stop_writer(shutdown, task).await;
    }

    #[tokio::test]
    async fn command_failure_rolls_back_and_writer_continues() {
        let (_root, path, handle, writer) = database_with_initial_snapshot(4).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let rejected = handle
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                SiteHead {
                    digest: site_digest(0x99),
                    version: 1,
                },
                site_digest(0x20),
                20,
            ))
            .await;
        assert_eq!(
            rejected,
            Err(DatabaseMutationError::Command(
                DatabaseCommandError::Rejected
            ))
        );

        let accepted = handle
            .publications
            .begin_publish_now(begin_publication(
                COMMAND_ID,
                PUBLICATION_ID,
                SiteHead {
                    digest: site_digest(0x10),
                    version: 1,
                },
                site_digest(0x20),
                20,
            ))
            .await
            .unwrap();
        assert!(matches!(accepted, PublishNowState::Activating(_)));
        stop_writer(shutdown, task).await;
        drop(handle);

        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        let key_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM canonical_publications WHERE creation_key = ?",
        )
        .bind(uuid(COMMAND_ID).as_bytes().as_slice())
        .fetch_one(reopened_store.readers())
        .await
        .unwrap();
        assert_eq!(key_count, 1);
        reopened_writer.close().await.unwrap();
        drop(reopened_store);
    }

    #[test]
    fn checkpoint_rows_reject_impossible_counts_and_classify_partial_progress() {
        for (row, frames, copied, outcome) in [
            ((0, 5, 5), 5, 5, CheckpointOutcome::Complete),
            ((0, 5, 3), 5, 3, CheckpointOutcome::Busy),
            ((1, 5, 5), 5, 5, CheckpointOutcome::Busy),
            ((0, -1, -1), 0, 0, CheckpointOutcome::Complete),
        ] {
            let report = CheckpointReport::try_from(row).unwrap();
            assert_eq!((report.frames, report.copied), (frames, copied));
            assert_eq!(report.outcome, outcome);
        }
        for row in [(2, 5, 5), (0, -2, -2), (0, -1, 0), (0, 0, -1), (0, 3, 4)] {
            assert!(matches!(
                CheckpointReport::try_from(row),
                Err(DatabaseWriterError::InvalidCheckpoint)
            ));
        }
    }

    #[tokio::test]
    async fn writer_checkpoints_the_wal_and_returns_typed_failure_when_a_transaction_blocks_it() {
        let (_root, path, handle, writer) = database_with_initial_snapshot(4).await;
        writer.checkpoint().await.unwrap();
        assert!(handle.health.metrics.wal_frames.get() >= 1);
        assert_eq!(
            handle.health.metrics.wal_frames.get(),
            handle.health.metrics.checkpointed_frames.get()
        );
        let metrics = handle.health.metrics.clone();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        writer.run(shutdown).await.unwrap();
        assert_eq!(handle.health.metrics.writer_up.get(), 0);
        drop(handle);

        let mut connection = SqliteConnection::connect(path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut connection)
            .await
            .unwrap();
        let error = checkpoint_connection(&mut connection, &metrics)
            .await
            .unwrap_err();
        assert!(matches!(error, DatabaseWriterError::Checkpoint { .. }));
        assert_eq!(error.condition(), DatabaseCondition::CheckpointFailed);
        sqlx::query("ROLLBACK")
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn real_sqlite_disk_full_and_corrupt_file_errors_map_to_typed_database_conditions() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA max_page_count = 2")
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE payload (bytes BLOB)")
            .execute(&mut connection)
            .await
            .unwrap();
        let source = sqlx::query("INSERT INTO payload VALUES (zeroblob(8192))")
            .execute(&mut connection)
            .await
            .unwrap_err();
        let commit_message = format!("commit a write transaction: {source}");
        assert_eq!(
            DatabaseWriterError::Operation { source }.condition(),
            DatabaseCondition::DiskFull
        );
        assert_eq!(
            map_sole_writer_message(commit_message).condition(),
            DatabaseCondition::DiskFull
        );
        connection.close().await.unwrap();

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("corrupt.db");
        std::fs::write(&path, [0xab; 8192]).unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true);
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        let source = sqlx::query("SELECT name FROM sqlite_schema")
            .fetch_all(&mut connection)
            .await
            .unwrap_err();
        connection.close().await.unwrap();
        let begin_message = format!("begin a write transaction: {source}");
        let rollback_message = format!("roll back a write transaction: {source}");
        assert_eq!(
            DatabaseWriterError::Begin { source }.condition(),
            DatabaseCondition::Corruption
        );
        assert_eq!(
            map_sole_writer_message(begin_message).condition(),
            DatabaseCondition::Corruption
        );
        assert_eq!(
            map_sole_writer_message(rollback_message).condition(),
            DatabaseCondition::Corruption
        );
        assert_eq!(
            DatabaseWriterError::CorruptData { entity: "fixture" }.condition(),
            DatabaseCondition::Corruption
        );
        assert_eq!(
            DatabaseWriterError::InvalidCheckpoint.condition(),
            DatabaseCondition::CheckpointFailed
        );
        assert_eq!(
            DatabaseWriterError::MutationChannelClosed.condition(),
            DatabaseCondition::Stopped
        );
        assert_eq!(
            DatabaseWriterError::Close {
                source: sqlx::Error::PoolClosed
            }
            .condition(),
            DatabaseCondition::IoFailure
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn writer_shutdown_unlocks_a_descriptor_inherited_before_exec() {
        let (_root, path, handle, writer) = empty_database(4).await;
        let inherited_descriptor = writer.clone_ownership_lock().unwrap();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        stop_writer(shutdown, task).await;
        drop(handle);

        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        reopened_writer.close().await.unwrap();
        drop(reopened_store);
        drop(inherited_descriptor);
    }

    #[tokio::test]
    async fn bounded_queue_rejects_full_then_drains_accepted_commands_on_shutdown() {
        let (_root, path, handle, writer) = empty_database(1).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown.clone()));

        let (started, release) = handle.sole_writer().mutations().hold();
        started.await.unwrap();

        let mut queued = Box::pin(
            handle
                .publications
                .install_startup_snapshot(startup_command(None, site_digest(0x11))),
        );
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(queued.as_mut().poll(&mut context), Poll::Pending));
        assert_eq!(
            handle
                .publications
                .install_startup_snapshot(startup_command(None, site_digest(0x22)))
                .await,
            Err(DatabaseMutationError::Admission(
                DatabaseAdmissionError::QueueFull
            ))
        );

        handle.health.sample().await.unwrap();
        assert_eq!(handle.health.metrics.queue_depth.get(), 1);
        assert_eq!(handle.health.metrics.queue_capacity.get(), 1);
        assert_eq!(handle.health.metrics.writer_up.get(), 1);

        shutdown.cancel();
        release.send(()).unwrap();
        queued.await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(
            handle
                .publications
                .install_startup_snapshot(startup_command(None, site_digest(0x33)))
                .await,
            Err(DatabaseMutationError::Admission(
                DatabaseAdmissionError::WriterClosed
            ))
        );
        drop(handle);

        let (reopened_store, reopened_writer) = database::open(configuration(&path)).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM site_revisions")
            .fetch_one(reopened_store.readers())
            .await
            .unwrap();
        assert_eq!(count, 1);
        reopened_writer.close().await.unwrap();
        drop(reopened_store);
    }

    #[tokio::test]
    async fn losing_every_handle_stops_the_writer_as_a_failure() {
        let (_root, _path, handle, writer) = empty_database(1).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(writer.run(shutdown));
        drop(handle);

        assert!(matches!(
            task.await.unwrap(),
            Err(DatabaseWriterError::MutationChannelClosed)
        ));
    }
}
