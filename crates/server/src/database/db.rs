//! Wires `sole_writer::Database` to Maincopy's pure-SQL domain stores.
//!
//! Zero SQL lives here: every read delegates to the enforced query-only pool, and
//! every write runs in a single sole-writer transaction via `#[sole_writer::write]`.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use maincopy_shared::{
    auth::{AdminAuditEventId, AgentCredentialId, LoginChallengeId, UserId},
    source::{SourceConfigurationVersion, SourceSyncFailureCode, SourceSyncId},
};
use markdown_compiler::{PostAlias, PostId, PostSlug};
use sole_writer::WriteError;
use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    health::DatabaseHealth,
    writer::{DatabaseWriterError, FatalState},
};
use crate::domain::{
    auth::{
        CanonicalUsername, NostrPublicKey, SessionTokenDigest,
        store::{
            AcceptAgentProof, AgentCredentialMutationResult, AuthApplyError, AuthCommandError,
            AuthLoadError, AuthPage, AuthSql, BootstrapIdentity, BootstrapIdentityResult,
            BrowserSessionMutationResult, ConfiguredLoginProviders, CreateBrowserSession,
            CreateLoginChallenge, CreateUser, IdentityState, NostrLoginRecord, PasswordLoginRecord,
            PutHumanCredential, RecordAdminAuditFailure, RegisterAgentCredential,
            RemoveHumanCredential, ReplaceAgentScopes, ReplaceUserRoles, RevokeAgentCredential,
            RevokeBrowserSession, SetUserStatus, StoredAdminAuditEvent, StoredAgentCredential,
            StoredBrowserSession, StoredHumanCredential, StoredLoginChallenge, StoredUser,
            UserMutationResult,
        },
    },
    mail::{
        campaign::{Campaign, CampaignId},
        settings::{StoredMailSettings, UpdateMailSettings},
        store::{
            ApproveCampaign, CampaignApplyError, CampaignCommandError, CampaignLoadError,
            CampaignPage, CampaignSql, CancelCampaign, ClaimCampaign, CreateCampaign,
            FinishCampaign, RenewCampaignClaim,
        },
        subscriber::{
            AdmitCampaignRecipient, ApplyFeedback, AttemptOutcome, BeginFeedbackRun,
            ClaimConfirmation, ConfirmEnrollment, ConfirmationHandle, ControlOutcome,
            DeliveryAdmission, EnrollmentRequestResult, FeedbackHealth, FeedbackPollAdmission,
            FeedbackRunAdmission, FinishAttempt, ManageEnrollment, RecipientHandle,
            RecordFeedbackObservation, RequestEnrollment, ResetSubscriberConsent,
            ResetSubscriberConsentResult, SubscriberCleanup, SubscriberCommandError,
            SubscriberPolicy, SubscriberStatus,
            store::{SubscriberApplyError, SubscriberLoadError, SubscriberSql},
        },
    },
    profile::store::{
        ProfileApplyError, ProfileCommandError, ProfileLoadError, ProfileSql, SetTipRecipient,
        StoredTipRecipientSetting, StoredUserProfile, TipRecipientProjection, UpdateProfile,
    },
    publication::store::{
        BeginPublishNow, BeginScheduledActivation, BegunPublication, BlockScheduled,
        BlockedPublication, ChangeRelease, FinishPublication, FinishedPublication,
        IndexContentCatalog, InstallStartupSnapshot, LookupPublishNow, LookupSchedulePublication,
        PublicationMutationError, PublicationRouteOwnershipError, PublicationSql,
        PublishNowLookupError, PublishNowState, ReleaseApplyError, ReleaseChangeReceipt,
        ReleaseCommandError, ReleaseLoadError, ReleaseView, RetainedReleaseInput,
        SchedulePublication, SchedulePublicationLookupError, SchedulePublicationReplay,
        ScheduledPublication, SiteHead, StartupSnapshotLoadError, StartupSnapshotMutationError,
        StartupSnapshotState,
    },
    sharing::{
        settings::{Channel, StoredChannel, SubstackSettings, UpdateSubstack},
        store::{
            ClaimDelivery, DueDelivery, FinishDelivery, ShareTeaser, SharedTeaser,
            SharingApplyError, SharingCommandError, SharingLoadError, SharingSql,
        },
    },
    source::store::{
        AdvanceSourceSync, ApplyManagedSourceCatalog, BeginSourceReconfiguration, BeginSourceSync,
        BeginSourceSyncResult, FinishSourceSync, InstalledSource, PutSourceConfiguration,
        SourceApplyError, SourceLoadError, SourceSql, SourceSyncCompletion, SourceSyncPage,
        StoredSourceConfiguration, StoredSourceStatus, StoredSourceSync,
    },
};

/// The server-facing database capability.
///
/// Read methods use the query-only pool; write methods admit transactions to the
/// sole writer. This type never exposes a writable SQLx connection.
#[derive(Clone)]
pub(crate) struct DatabaseStore {
    #[cfg(test)]
    db: DbHandle,
    pub(crate) health: DatabaseHealth,
    pub(crate) auth: AuthStore,
    pub(crate) profiles: ProfileStore,
    pub(crate) publications: PublicationStore,
    pub(crate) source: SourceStore,
    pub(crate) mail: CampaignStore,
    pub(crate) subscribers: SubscriberStore,
    pub(crate) sharing: SharingStore,
}

impl DatabaseStore {
    pub(super) fn new(db: DbHandle, health: DatabaseHealth) -> Self {
        Self {
            #[cfg(test)]
            db: db.clone(),
            health,
            auth: AuthStore::new(db.clone()),
            profiles: ProfileStore::new(db.clone()),
            publications: PublicationStore::new(db.clone()),
            source: SourceStore::new(db.clone()),
            mail: CampaignStore::new(db.clone()),
            subscribers: SubscriberStore::new(db.clone()),
            sharing: SharingStore::new(db),
        }
    }

    pub(super) fn read_only(readers: SqlitePool, health: DatabaseHealth) -> Self {
        Self::new(DbHandle::read_only(readers), health)
    }

    #[cfg(test)]
    pub(crate) fn sole_writer(&self) -> &sole_writer::Database {
        self.db.sole_writer()
    }

    #[cfg(test)]
    pub(crate) fn readers(&self) -> &SqlitePool {
        self.db.readers()
    }
}

pub(super) struct LiveDb {
    pub(super) db: sole_writer::Database,
    fatal: Arc<FatalState>,
    closed: Arc<AtomicBool>,
}

impl LiveDb {
    pub(super) fn is_closed(&self) -> bool {
        self.fatal.is_triggered() || self.closed.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub(super) struct DbHandle {
    inner: DbInner,
}

#[derive(Clone)]
enum DbInner {
    Live(Arc<LiveDb>),
    ReadOnly(SqlitePool),
}

impl DbHandle {
    pub(super) fn live(
        db: sole_writer::Database,
        fatal: Arc<FatalState>,
        closed: Arc<AtomicBool>,
    ) -> (Self, Weak<LiveDb>) {
        let live = Arc::new(LiveDb { db, fatal, closed });
        let weak = Arc::downgrade(&live);
        (
            Self {
                inner: DbInner::Live(live),
            },
            weak,
        )
    }

    pub(super) fn read_only(readers: SqlitePool) -> Self {
        Self {
            inner: DbInner::ReadOnly(readers),
        }
    }

    pub(super) fn readers(&self) -> &SqlitePool {
        match &self.inner {
            DbInner::Live(live) => live.db.readers(),
            DbInner::ReadOnly(readers) => readers,
        }
    }

    #[cfg(test)]
    pub(super) fn sole_writer(&self) -> &sole_writer::Database {
        match &self.inner {
            DbInner::Live(live) => &live.db,
            DbInner::ReadOnly(_) => panic!("read-only database handle has no sole-writer"),
        }
    }

    /// Runs a single transactional write closure on `sole-writer`, mapping domain
    /// rejections to caller errors and fatal storage/corruption errors to controlled
    /// writer shutdown.
    pub(super) async fn write<T, M, F>(&self, apply: F) -> Result<T, M>
    where
        T: Send + 'static,
        M: DomainMutationError,
        F: for<'c> FnOnce(
                &'c mut SqliteConnection,
                OffsetDateTime,
            ) -> Pin<
                Box<dyn Future<Output = Result<T, InnerWriteError<M::CommandError>>> + Send + 'c>,
            > + Send
            + 'static,
    {
        let DbInner::Live(live) = &self.inner else {
            return Err(M::from(DatabaseAdmissionError::WriterClosed));
        };
        if live.is_closed() {
            return Err(M::from(DatabaseAdmissionError::WriterClosed));
        }

        let fatal = Arc::clone(&live.fatal);
        let result: Result<T, InnerWriteError<M::CommandError>> = live
            .db
            .write(move |conn, now| {
                Box::pin(async move {
                    if fatal.is_triggered() {
                        return Err(InnerWriteError::Write(WriteError::OutcomeUnknown));
                    }
                    let applied = apply(conn, now).await;
                    #[cfg(test)]
                    if applied.is_ok() {
                        super::writer::abort_before_commit_for_test();
                    }
                    match applied {
                        Ok(output) => Ok(output),
                        Err(InnerWriteError::Command(command)) => {
                            Err(InnerWriteError::Command(command))
                        }
                        Err(InnerWriteError::Operation(source)) => {
                            fatal.record(DatabaseWriterError::Operation { source });
                            Err(InnerWriteError::Write(WriteError::OutcomeUnknown))
                        }
                        Err(InnerWriteError::Corrupt(entity)) => {
                            fatal.record(DatabaseWriterError::CorruptData { entity });
                            Err(InnerWriteError::Write(WriteError::OutcomeUnknown))
                        }
                        Err(InnerWriteError::Write(error)) => Err(InnerWriteError::Write(error)),
                    }
                })
            })
            .await;

        match result {
            Ok(output) => Ok(output),
            Err(InnerWriteError::Command(command)) => Err(M::from_command(command)),
            Err(InnerWriteError::Write(WriteError::Unavailable)) => {
                if live.is_closed() {
                    Err(M::from(DatabaseAdmissionError::WriterClosed))
                } else {
                    Err(M::from(DatabaseAdmissionError::QueueFull))
                }
            }
            Err(
                InnerWriteError::Write(
                    WriteError::OutcomeUnknown | WriteError::Database(_) | WriteError::Invariant(_),
                )
                | InnerWriteError::Operation(_)
                | InnerWriteError::Corrupt(_),
            ) => Err(M::outcome_unknown()),
        }
    }
}

pub(super) enum InnerWriteError<CommandError> {
    Command(CommandError),
    Operation(sqlx::Error),
    Corrupt(&'static str),
    Write(WriteError),
}

impl<CommandError> From<WriteError> for InnerWriteError<CommandError> {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<AuthApplyError> for InnerWriteError<AuthCommandError> {
    fn from(error: AuthApplyError) -> Self {
        match error {
            AuthApplyError::Command(command) => Self::Command(command),
            AuthApplyError::Operation(source) => Self::Operation(source),
            AuthApplyError::CorruptStoredState => Self::Corrupt("admin identity"),
        }
    }
}

impl From<ProfileApplyError> for InnerWriteError<ProfileCommandError> {
    fn from(error: ProfileApplyError) -> Self {
        match error {
            ProfileApplyError::Command(command) => Self::Command(command),
            ProfileApplyError::Operation(source) => Self::Operation(source),
            ProfileApplyError::CorruptStoredState => Self::Corrupt("user profile"),
        }
    }
}

impl From<StartupSnapshotMutationError> for InnerWriteError<DatabaseCommandError> {
    fn from(error: StartupSnapshotMutationError) -> Self {
        match error {
            StartupSnapshotMutationError::Command(command) => Self::Command(command),
            StartupSnapshotMutationError::Operation(source) => Self::Operation(source),
            StartupSnapshotMutationError::CorruptStoredState => {
                Self::Corrupt("startup publication state")
            }
        }
    }
}

impl From<PublicationMutationError> for InnerWriteError<DatabaseCommandError> {
    fn from(error: PublicationMutationError) -> Self {
        match error {
            PublicationMutationError::Command(command) => Self::Command(command),
            PublicationMutationError::Operation(source) => Self::Operation(source),
            PublicationMutationError::CorruptStoredState => Self::Corrupt("canonical publication"),
        }
    }
}

impl From<SourceApplyError> for InnerWriteError<DatabaseCommandError> {
    fn from(error: SourceApplyError) -> Self {
        match error {
            SourceApplyError::Command(command) => Self::Command(command),
            SourceApplyError::Operation(source) => Self::Operation(source),
            SourceApplyError::CorruptStoredState => Self::Corrupt("managed source"),
        }
    }
}

impl From<ReleaseApplyError> for InnerWriteError<ReleaseCommandError> {
    fn from(error: ReleaseApplyError) -> Self {
        match error {
            ReleaseApplyError::Command(command) => Self::Command(command),
            ReleaseApplyError::Operation(source) => Self::Operation(source),
            ReleaseApplyError::CorruptStoredState => Self::Corrupt("release"),
        }
    }
}

impl From<CampaignApplyError> for InnerWriteError<CampaignCommandError> {
    fn from(error: CampaignApplyError) -> Self {
        match error {
            CampaignApplyError::Command(command) => Self::Command(command),
            CampaignApplyError::Operation(source) => Self::Operation(source),
            CampaignApplyError::CorruptStoredState => Self::Corrupt("mail campaign"),
        }
    }
}

impl From<SubscriberApplyError> for InnerWriteError<SubscriberCommandError> {
    fn from(error: SubscriberApplyError) -> Self {
        match error {
            SubscriberApplyError::Command(command) => Self::Command(command),
            SubscriberApplyError::Operation(source) => Self::Operation(source),
            SubscriberApplyError::CorruptStoredState => Self::Corrupt("mail subscriber"),
        }
    }
}

impl From<SharingApplyError> for InnerWriteError<SharingCommandError> {
    fn from(error: SharingApplyError) -> Self {
        match error {
            SharingApplyError::Command(command) => Self::Command(command),
            SharingApplyError::Operation(source) => Self::Operation(source),
            SharingApplyError::CorruptStoredState => Self::Corrupt("article sharing"),
        }
    }
}

pub(super) trait DomainMutationError: From<DatabaseAdmissionError> + Sized {
    type CommandError: Send + 'static;

    fn from_command(command: Self::CommandError) -> Self;
    fn outcome_unknown() -> Self;
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum DatabaseAdmissionError {
    #[error("the database writer queue is full")]
    QueueFull,
    #[error("the database writer is closed")]
    WriterClosed,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum DatabaseCommandError {
    #[error("the idempotency key is already bound to a different command")]
    IdempotencyConflict,
    #[error("the database command conflicts with durable state")]
    Rejected,
    #[error("the database command contains a value outside the persistence range")]
    InvalidValue,
    #[error("the database command outcome is unknown")]
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum DatabaseMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] DatabaseCommandError),
}

#[derive(Debug, Error)]
pub(crate) enum AuthMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] AuthCommandError),
}

#[derive(Debug, Error)]
pub(crate) enum ProfileMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] ProfileCommandError),
}

#[derive(Debug, Error)]
pub(crate) enum ReleaseMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] ReleaseCommandError),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum CampaignMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] CampaignCommandError),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum SubscriberMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] SubscriberCommandError),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum SharingMutationError {
    #[error(transparent)]
    Admission(#[from] DatabaseAdmissionError),
    #[error(transparent)]
    Command(#[from] SharingCommandError),
}

impl DomainMutationError for DatabaseMutationError {
    type CommandError = DatabaseCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(DatabaseCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for AuthMutationError {
    type CommandError = AuthCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(AuthCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for ProfileMutationError {
    type CommandError = ProfileCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(ProfileCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for ReleaseMutationError {
    type CommandError = ReleaseCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(ReleaseCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for CampaignMutationError {
    type CommandError = CampaignCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(CampaignCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for SubscriberMutationError {
    type CommandError = SubscriberCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(SubscriberCommandError::OutcomeUnknown)
    }
}

impl DomainMutationError for SharingMutationError {
    type CommandError = SharingCommandError;

    fn from_command(command: Self::CommandError) -> Self {
        Self::Command(command)
    }

    fn outcome_unknown() -> Self {
        Self::Command(SharingCommandError::OutcomeUnknown)
    }
}

// --- Domain facades wired to `sole-writer` ---

/// Authentication persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct AuthStore {
    db: DbHandle,
    sql: AuthSql,
}

impl AuthStore {
    fn new(db: DbHandle) -> Self {
        Self { db, sql: AuthSql }
    }

    pub(crate) async fn identity_state(&self) -> Result<IdentityState, AuthLoadError> {
        self.sql.identity_state(self.db.readers()).await
    }

    pub(crate) async fn user(&self, user_id: UserId) -> Result<Option<StoredUser>, AuthLoadError> {
        self.sql.user(self.db.readers(), user_id).await
    }

    pub(crate) async fn users_page(
        &self,
        after: Option<UserId>,
        limit: u16,
    ) -> Result<AuthPage<StoredUser, UserId>, AuthLoadError> {
        self.sql.users_page(self.db.readers(), after, limit).await
    }

    pub(crate) async fn user_credentials(
        &self,
        user_id: UserId,
    ) -> Result<Option<Vec<StoredHumanCredential>>, AuthLoadError> {
        self.sql.user_credentials(self.db.readers(), user_id).await
    }

    pub(crate) async fn validate_provider_compatibility(
        &self,
        providers: ConfiguredLoginProviders,
    ) -> Result<(), AuthLoadError> {
        self.sql
            .validate_provider_compatibility(self.db.readers(), providers)
            .await
    }

    pub(crate) async fn password_login(
        &self,
        username: &CanonicalUsername,
    ) -> Result<Option<PasswordLoginRecord>, AuthLoadError> {
        self.sql.password_login(self.db.readers(), username).await
    }

    pub(crate) async fn nostr_login(
        &self,
        public_key: &NostrPublicKey,
    ) -> Result<Option<NostrLoginRecord>, AuthLoadError> {
        self.sql.nostr_login(self.db.readers(), public_key).await
    }

    pub(crate) async fn browser_session(
        &self,
        token_digest: SessionTokenDigest,
    ) -> Result<Option<StoredBrowserSession>, AuthLoadError> {
        self.sql
            .browser_session(self.db.readers(), token_digest)
            .await
    }

    pub(crate) async fn login_challenge(
        &self,
        challenge_id: LoginChallengeId,
    ) -> Result<Option<StoredLoginChallenge>, AuthLoadError> {
        self.sql
            .login_challenge(self.db.readers(), challenge_id)
            .await
    }

    pub(crate) async fn agent_credential(
        &self,
        public_key: &NostrPublicKey,
    ) -> Result<Option<StoredAgentCredential>, AuthLoadError> {
        self.sql
            .agent_credential(self.db.readers(), public_key)
            .await
    }

    pub(crate) async fn agent_credential_by_id(
        &self,
        credential_id: AgentCredentialId,
    ) -> Result<Option<StoredAgentCredential>, AuthLoadError> {
        self.sql
            .agent_credential_by_id(self.db.readers(), credential_id)
            .await
    }

    pub(crate) async fn agent_credentials_page(
        &self,
        after: Option<AgentCredentialId>,
        limit: u16,
    ) -> Result<AuthPage<StoredAgentCredential, AgentCredentialId>, AuthLoadError> {
        self.sql
            .agent_credentials_page(self.db.readers(), after, limit)
            .await
    }

    pub(crate) async fn audit_events_page(
        &self,
        after: Option<AdminAuditEventId>,
        limit: u16,
    ) -> Result<AuthPage<StoredAdminAuditEvent, AdminAuditEventId>, AuthLoadError> {
        self.sql
            .audit_events_page(self.db.readers(), after, limit)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn record_admin_audit_failure(
        &self,
        command: RecordAdminAuditFailure,
    ) -> Result<(), AuthMutationError> {
        self.sql.record_admin_audit_failure(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn bootstrap_identity(
        &self,
        command: BootstrapIdentity,
    ) -> Result<BootstrapIdentityResult, AuthMutationError> {
        self.sql.bootstrap_identity(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn create_user(
        &self,
        command: CreateUser,
    ) -> Result<UserMutationResult, AuthMutationError> {
        self.sql.create_user(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn set_user_status(
        &self,
        command: SetUserStatus,
    ) -> Result<UserMutationResult, AuthMutationError> {
        self.sql.set_user_status(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn replace_user_roles(
        &self,
        command: ReplaceUserRoles,
    ) -> Result<UserMutationResult, AuthMutationError> {
        self.sql.replace_user_roles(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn put_human_credential(
        &self,
        command: PutHumanCredential,
    ) -> Result<UserMutationResult, AuthMutationError> {
        self.sql.put_human_credential(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn remove_human_credential(
        &self,
        command: RemoveHumanCredential,
    ) -> Result<UserMutationResult, AuthMutationError> {
        self.sql.remove_human_credential(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn create_login_challenge(
        &self,
        command: CreateLoginChallenge,
    ) -> Result<StoredLoginChallenge, AuthMutationError> {
        self.sql.create_login_challenge(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn create_browser_session(
        &self,
        command: CreateBrowserSession,
    ) -> Result<BrowserSessionMutationResult, AuthMutationError> {
        self.sql.create_browser_session(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn revoke_browser_session(
        &self,
        command: RevokeBrowserSession,
    ) -> Result<BrowserSessionMutationResult, AuthMutationError> {
        self.sql.revoke_browser_session(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn register_agent_credential(
        &self,
        command: RegisterAgentCredential,
    ) -> Result<AgentCredentialMutationResult, AuthMutationError> {
        self.sql.register_agent_credential(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn replace_agent_scopes(
        &self,
        command: ReplaceAgentScopes,
    ) -> Result<AgentCredentialMutationResult, AuthMutationError> {
        self.sql.replace_agent_scopes(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn revoke_agent_credential(
        &self,
        command: RevokeAgentCredential,
    ) -> Result<AgentCredentialMutationResult, AuthMutationError> {
        self.sql.revoke_agent_credential(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn accept_agent_proof(
        &self,
        command: AcceptAgentProof,
    ) -> Result<AgentCredentialMutationResult, AuthMutationError> {
        self.sql.accept_agent_proof(conn, command).await
    }
}

/// Profile persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct ProfileStore {
    db: DbHandle,
    sql: ProfileSql,
}

impl ProfileStore {
    fn new(db: DbHandle) -> Self {
        Self {
            db,
            sql: ProfileSql,
        }
    }

    #[cfg(test)]
    pub(crate) fn read_only(readers: SqlitePool) -> Self {
        Self::new(DbHandle::read_only(readers))
    }

    pub(crate) async fn profile(
        &self,
        user_id: UserId,
    ) -> Result<Option<StoredUserProfile>, ProfileLoadError> {
        self.sql.profile(self.db.readers(), user_id).await
    }

    pub(crate) async fn active_tip_recipient(
        &self,
    ) -> Result<StoredTipRecipientSetting, ProfileLoadError> {
        self.sql.active_tip_recipient(self.db.readers()).await
    }

    pub(crate) async fn effective_tip_recipient(
        &self,
    ) -> Result<Option<TipRecipientProjection>, ProfileLoadError> {
        self.sql.effective_tip_recipient(self.db.readers()).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn update_profile(
        &self,
        command: UpdateProfile,
    ) -> Result<StoredUserProfile, ProfileMutationError> {
        self.sql.update_profile(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn set_tip_recipient(
        &self,
        command: SetTipRecipient,
    ) -> Result<StoredTipRecipientSetting, ProfileMutationError> {
        self.sql.set_tip_recipient(conn, command).await
    }
}

/// Publication persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct PublicationStore {
    db: DbHandle,
    sql: PublicationSql,
}

impl PublicationStore {
    fn new(db: DbHandle) -> Self {
        Self {
            db,
            sql: PublicationSql,
        }
    }

    #[cfg(test)]
    pub(crate) fn read_only(readers: SqlitePool) -> Self {
        Self::new(DbHandle::read_only(readers))
    }

    pub(crate) async fn ensure_routes_available(
        &self,
        stable_post_id: &PostId,
        slug: &PostSlug,
        aliases: &[PostAlias],
    ) -> Result<(), PublicationRouteOwnershipError> {
        self.sql
            .ensure_routes_available(self.db.readers(), stable_post_id, slug, aliases)
            .await
    }

    pub(crate) async fn startup_snapshot_state(
        &self,
    ) -> Result<StartupSnapshotState, StartupSnapshotLoadError> {
        self.sql.startup_snapshot_state(self.db.readers()).await
    }

    pub(crate) async fn retained_release_inputs(
        &self,
    ) -> Result<Vec<RetainedReleaseInput>, StartupSnapshotLoadError> {
        self.sql.retained_release_inputs(self.db.readers()).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn install_startup_snapshot(
        &self,
        command: InstallStartupSnapshot,
    ) -> Result<SiteHead, DatabaseMutationError> {
        self.sql.install_startup_snapshot(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn index_content_catalog(
        &self,
        command: IndexContentCatalog,
    ) -> Result<(), DatabaseMutationError> {
        self.sql.index_content_catalog(conn, command).await
    }

    pub(crate) async fn publish_now_replay(
        &self,
        command: LookupPublishNow,
    ) -> Result<Option<PublishNowState>, PublishNowLookupError> {
        self.sql
            .publish_now_replay(self.db.readers(), command)
            .await
    }

    pub(crate) async fn release(
        &self,
        publication_id: Uuid,
    ) -> Result<Option<ReleaseView>, ReleaseLoadError> {
        self.sql.release(self.db.readers(), publication_id).await
    }

    pub(crate) async fn releases(
        &self,
        after: Option<Uuid>,
    ) -> Result<Vec<ReleaseView>, ReleaseLoadError> {
        self.sql.releases(self.db.readers(), after).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn change_release(
        &self,
        command: ChangeRelease,
    ) -> Result<ReleaseChangeReceipt, ReleaseMutationError> {
        self.sql.change_release(conn, command).await
    }

    pub(crate) async fn scheduled_release(
        &self,
        publication_id: Uuid,
    ) -> Result<Option<ScheduledPublication>, ReleaseLoadError> {
        self.sql
            .scheduled_release(self.db.readers(), publication_id)
            .await
    }

    pub(crate) async fn blocked_release(
        &self,
        publication_id: Uuid,
    ) -> Result<Option<BlockedPublication>, ReleaseLoadError> {
        self.sql
            .blocked_release(self.db.readers(), publication_id)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn block_scheduled(
        &self,
        command: BlockScheduled,
    ) -> Result<(), DatabaseMutationError> {
        self.sql.block_scheduled(conn, command).await
    }

    pub(crate) async fn release_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<ReleaseChangeReceipt>, ReleaseLoadError> {
        self.sql
            .release_operation(self.db.readers(), operation_id)
            .await
    }

    pub(crate) async fn schedule_publication_replay(
        &self,
        command: LookupSchedulePublication,
    ) -> Result<Option<SchedulePublicationReplay>, SchedulePublicationLookupError> {
        self.sql
            .schedule_publication_replay(self.db.readers(), command)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn begin_publish_now(
        &self,
        command: BeginPublishNow,
    ) -> Result<PublishNowState, DatabaseMutationError> {
        self.sql.begin_publish_now(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn schedule_publication(
        &self,
        command: SchedulePublication,
    ) -> Result<ScheduledPublication, DatabaseMutationError> {
        self.sql.schedule_publication(conn, command).await
    }

    pub(crate) async fn next_scheduled_publication(
        &self,
    ) -> Result<Option<ScheduledPublication>, StartupSnapshotLoadError> {
        self.sql.next_scheduled_publication(self.db.readers()).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn begin_scheduled_activation(
        &self,
        command: BeginScheduledActivation,
    ) -> Result<BegunPublication, DatabaseMutationError> {
        self.sql.begin_scheduled_activation(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn finish_publication(
        &self,
        command: FinishPublication,
    ) -> Result<FinishedPublication, DatabaseMutationError> {
        self.sql.finish_publication(conn, command).await
    }
}

/// Managed-source persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct SourceStore {
    db: DbHandle,
    sql: SourceSql,
}

impl SourceStore {
    fn new(db: DbHandle) -> Self {
        Self { db, sql: SourceSql }
    }

    pub(crate) async fn configuration(
        &self,
    ) -> Result<Option<StoredSourceConfiguration>, SourceLoadError> {
        self.sql.configuration(self.db.readers()).await
    }

    pub(crate) async fn installation(&self) -> Result<Option<InstalledSource>, SourceLoadError> {
        self.sql.installation(self.db.readers()).await
    }

    pub(crate) async fn sync(
        &self,
        source_sync_id: SourceSyncId,
    ) -> Result<Option<StoredSourceSync>, SourceLoadError> {
        self.sql.sync(self.db.readers(), source_sync_id).await
    }

    pub(crate) async fn active_sync(&self) -> Result<Option<StoredSourceSync>, SourceLoadError> {
        self.sql.active_sync(self.db.readers()).await
    }

    pub(crate) async fn status(&self) -> Result<StoredSourceStatus, SourceLoadError> {
        self.sql.status(self.db.readers()).await
    }

    pub(crate) async fn list_syncs(
        &self,
        after: Option<SourceSyncId>,
        limit: usize,
    ) -> Result<SourceSyncPage, SourceLoadError> {
        self.sql.list_syncs(self.db.readers(), after, limit).await
    }

    pub(crate) async fn configuration_revision(
        &self,
        version: SourceConfigurationVersion,
    ) -> Result<Option<StoredSourceConfiguration>, SourceLoadError> {
        self.sql
            .configuration_revision(self.db.readers(), version)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn begin_reconfiguration(
        &self,
        command: BeginSourceReconfiguration,
    ) -> Result<BeginSourceSyncResult, DatabaseMutationError> {
        self.sql.begin_reconfiguration(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn put_configuration(
        &self,
        command: PutSourceConfiguration,
    ) -> Result<StoredSourceConfiguration, DatabaseMutationError> {
        self.sql.put_configuration(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn begin_sync(
        &self,
        command: BeginSourceSync,
    ) -> Result<BeginSourceSyncResult, DatabaseMutationError> {
        self.sql.begin_sync(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn advance_sync(
        &self,
        command: AdvanceSourceSync,
    ) -> Result<StoredSourceSync, DatabaseMutationError> {
        self.sql.advance_sync(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn apply_catalog(
        &self,
        command: ApplyManagedSourceCatalog,
    ) -> Result<StoredSourceSync, DatabaseMutationError> {
        self.sql.apply_catalog(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn finish_sync(
        &self,
        command: FinishSourceSync,
    ) -> Result<StoredSourceSync, DatabaseMutationError> {
        self.sql.finish_sync(conn, command).await
    }

    pub(crate) async fn fail_interrupted_sync(
        &self,
        source_sync_id: SourceSyncId,
        expected_version: u64,
        completed_at: OffsetDateTime,
    ) -> Result<StoredSourceSync, DatabaseMutationError> {
        self.finish_sync(FinishSourceSync {
            source_sync_id,
            expected_version,
            completion: SourceSyncCompletion::Failed {
                code: SourceSyncFailureCode::Interrupted,
            },
            completed_at,
        })
        .await
    }
}

/// Newsletter campaign persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct CampaignStore {
    db: DbHandle,
    sql: CampaignSql,
}

impl CampaignStore {
    fn new(db: DbHandle) -> Self {
        Self {
            db,
            sql: CampaignSql,
        }
    }

    pub(crate) async fn campaign(
        &self,
        id: CampaignId,
    ) -> Result<Option<Campaign>, CampaignLoadError> {
        self.sql.campaign(self.db.readers(), id).await
    }

    pub(crate) async fn active_campaign(&self) -> Result<Option<Campaign>, CampaignLoadError> {
        self.sql.active_campaign(self.db.readers()).await
    }

    pub(crate) async fn list(
        &self,
        cursor: Option<CampaignId>,
        limit: usize,
    ) -> Result<CampaignPage, CampaignLoadError> {
        self.sql.list(self.db.readers(), cursor, limit).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn create_draft(
        &self,
        command: CreateCampaign,
    ) -> Result<Campaign, CampaignMutationError> {
        self.sql.create_draft(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn approve(
        &self,
        command: ApproveCampaign,
    ) -> Result<Campaign, CampaignMutationError> {
        self.sql.approve(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn cancel(
        &self,
        command: CancelCampaign,
    ) -> Result<Campaign, CampaignMutationError> {
        self.sql.cancel(conn, command, now).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn claim(
        &self,
        command: ClaimCampaign,
    ) -> Result<Option<Campaign>, CampaignMutationError> {
        self.sql.claim(conn, command).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn finish(
        &self,
        command: FinishCampaign,
    ) -> Result<Campaign, CampaignMutationError> {
        self.sql.finish(conn, command).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn renew_claim(
        &self,
        command: RenewCampaignClaim,
    ) -> Result<Campaign, CampaignMutationError> {
        self.sql.renew_claim(conn, command, now).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn quarantine_interrupted(
        &self,
        now: OffsetDateTime,
    ) -> Result<u64, CampaignMutationError> {
        self.sql.quarantine_interrupted(conn, now).await
    }

    pub(crate) async fn validate_all(&self) -> Result<(), CampaignLoadError> {
        self.sql.validate_all(self.db.readers()).await
    }
}

/// Subscriber consent, settings, and delivery attempts wired to the sole writer.
#[derive(Clone)]
pub(crate) struct SubscriberStore {
    db: DbHandle,
    sql: SubscriberSql,
}

impl SubscriberStore {
    fn new(db: DbHandle) -> Self {
        Self {
            db,
            sql: SubscriberSql,
        }
    }

    #[cfg(test)]
    pub(crate) fn read_only(readers: SqlitePool) -> Self {
        Self::new(DbHandle::read_only(readers))
    }

    pub(crate) async fn mail_settings(
        &self,
    ) -> Result<Option<StoredMailSettings>, SubscriberLoadError> {
        self.sql.mail_settings(self.db.readers()).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn update_mail_settings(
        &self,
        command: UpdateMailSettings,
    ) -> Result<u64, SubscriberMutationError> {
        self.sql.update_mail_settings(conn, command, now).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn initialize_controls(
        &self,
        binding: [u8; 32],
    ) -> Result<(), SubscriberMutationError> {
        self.sql.initialize_controls(conn, binding).await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn pause(&self) -> Result<(), SubscriberMutationError> {
        self.sql.pause(conn).await
    }

    pub(crate) async fn status(&self) -> Result<SubscriberStatus, SubscriberLoadError> {
        self.sql.status(self.db.readers()).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn set_policy(
        &self,
        policy: SubscriberPolicy,
    ) -> Result<(), SubscriberMutationError> {
        self.sql.set_policy(conn, policy, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn record_feedback_health(
        &self,
        binding: [u8; 32],
        health: FeedbackHealth,
    ) -> Result<(), SubscriberMutationError> {
        self.sql
            .record_feedback_health(conn, binding, health, now)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn record_feedback_integrity_failure(
        &self,
        binding: [u8; 32],
    ) -> Result<FeedbackHealth, SubscriberMutationError> {
        self.sql
            .record_feedback_integrity_failure(conn, binding)
            .await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn begin_feedback_run(
        &self,
        command: BeginFeedbackRun,
    ) -> Result<FeedbackRunAdmission, SubscriberMutationError> {
        self.sql.begin_feedback_run(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn record_feedback_observation(
        &self,
        command: RecordFeedbackObservation,
    ) -> Result<(), SubscriberMutationError> {
        self.sql
            .record_feedback_observation(conn, command, now)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn finish_feedback_run(
        &self,
        configuration_binding: [u8; 32],
        run_id: Uuid,
    ) -> Result<(), SubscriberMutationError> {
        self.sql
            .finish_feedback_run(conn, configuration_binding, run_id)
            .await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn begin_feedback_poll(
        &self,
        binding: [u8; 32],
        run_id: Uuid,
    ) -> Result<FeedbackPollAdmission, SubscriberMutationError> {
        self.sql
            .begin_feedback_poll(conn, binding, run_id, now)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn complete_feedback_poll(
        &self,
        binding: [u8; 32],
        run_id: Uuid,
        poll_id: Uuid,
    ) -> Result<(), SubscriberMutationError> {
        self.sql
            .complete_feedback_poll(conn, binding, run_id, poll_id)
            .await
    }

    #[sole_writer::write(conn)]
    pub(crate) async fn defer_feedback_poll(
        &self,
        binding: [u8; 32],
        run_id: Uuid,
        poll_id: Uuid,
    ) -> Result<(), SubscriberMutationError> {
        self.sql
            .defer_feedback_poll(conn, binding, run_id, poll_id)
            .await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn reset_consent(
        &self,
        command: ResetSubscriberConsent,
    ) -> Result<ResetSubscriberConsentResult, SubscriberMutationError> {
        self.sql.reset_consent(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn request_enrollment(
        &self,
        command: RequestEnrollment,
    ) -> Result<EnrollmentRequestResult, SubscriberMutationError> {
        self.sql.request_enrollment(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn confirm(
        &self,
        command: ConfirmEnrollment,
    ) -> Result<ControlOutcome, SubscriberMutationError> {
        self.sql.confirm(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn remove(
        &self,
        command: ManageEnrollment,
    ) -> Result<ControlOutcome, SubscriberMutationError> {
        self.sql.remove(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn claim_confirmation(
        &self,
        command: ClaimConfirmation,
    ) -> Result<DeliveryAdmission, SubscriberMutationError> {
        self.sql.claim_confirmation(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn admit_campaign_recipient(
        &self,
        command: AdmitCampaignRecipient,
    ) -> Result<DeliveryAdmission, SubscriberMutationError> {
        self.sql.admit_campaign_recipient(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn finish_attempt(
        &self,
        command: FinishAttempt,
    ) -> Result<AttemptOutcome, SubscriberMutationError> {
        self.sql.finish_attempt(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn apply_feedback(
        &self,
        command: ApplyFeedback,
    ) -> Result<ControlOutcome, SubscriberMutationError> {
        self.sql.apply_feedback(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn quarantine_interrupted(&self) -> Result<u64, SubscriberMutationError> {
        self.sql.quarantine_interrupted(conn, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn cleanup(&self) -> Result<SubscriberCleanup, SubscriberMutationError> {
        self.sql.cleanup(conn, now).await
    }

    pub(crate) async fn queued_confirmations(
        &self,
        configuration_binding: [u8; 32],
        limit: usize,
    ) -> Result<Vec<ConfirmationHandle>, SubscriberLoadError> {
        self.sql
            .queued_confirmations(self.db.readers(), configuration_binding, limit)
            .await
    }

    pub(crate) async fn recipients(
        &self,
        campaign: &Campaign,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<RecipientHandle>, SubscriberLoadError> {
        self.sql
            .recipients(self.db.readers(), campaign, after, limit)
            .await
    }

    pub(crate) async fn validate_all(&self) -> Result<(), SubscriberLoadError> {
        self.sql.validate_all(self.db.readers()).await
    }
}

/// Article-sharing persistence wired to query-only readers and the sole writer.
#[derive(Clone)]
pub(crate) struct SharingStore {
    db: DbHandle,
    sql: SharingSql,
}

impl SharingStore {
    fn new(db: DbHandle) -> Self {
        Self {
            db,
            sql: SharingSql,
        }
    }

    pub(crate) async fn substack(
        &self,
    ) -> Result<Option<StoredChannel<SubstackSettings>>, SharingLoadError> {
        self.sql.substack(self.db.readers()).await
    }

    pub(crate) async fn due(
        &self,
        channel: Channel,
        now: OffsetDateTime,
    ) -> Result<Option<DueDelivery>, SharingLoadError> {
        self.sql.due(self.db.readers(), channel, now).await
    }

    pub(crate) async fn recent(&self, limit: u32) -> Result<Vec<SharedTeaser>, SharingLoadError> {
        self.sql.recent(self.db.readers(), limit).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn update_substack(
        &self,
        command: UpdateSubstack,
    ) -> Result<(), SharingMutationError> {
        self.sql.update_substack(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn share(&self, command: ShareTeaser) -> Result<(), SharingMutationError> {
        self.sql.share(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn claim(&self, command: ClaimDelivery) -> Result<(), SharingMutationError> {
        self.sql.claim(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn finish(&self, command: FinishDelivery) -> Result<(), SharingMutationError> {
        self.sql.finish(conn, command, now).await
    }

    #[sole_writer::write(conn, now)]
    pub(crate) async fn fail_interrupted(&self) -> Result<u64, SharingMutationError> {
        self.sql.fail_interrupted(conn, now).await
    }
}
