use std::{fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt as _};

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
use maincopy_shared::auth::InstanceId;
use serde_json::json;
use sole_writer::WriteError;
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use url::Url;
use uuid::Uuid;

use super::*;
use crate::{
    config::{
        DatabaseBusyTimeout, DatabaseConfigurationView, DatabaseReadPoolSize,
        DatabaseWriterQueueCapacity,
    },
    database::{self, DatabaseStore, DatabaseWriter},
    domain::mail::{
        config::{MailConfiguration, MailConfigurationCandidate},
        feedback::{
            FeedbackConfiguration, FeedbackRejection,
            tests::{dead_attributes, source_attributes},
        },
        identity::EmailAddress,
        ses::SesCredentials,
        subscriber::{SubscriberMode, SubscriberPolicy},
    },
};

const BINDING: [u8; 32] = [7; 32];
const CONTROL_BINDING: [u8; 32] = [3; 32];

fn settings_fixture() -> EffectiveMailSettings {
    let candidate: MailConfigurationCandidate = toml::from_str(
        r#"
mode = "ses"
sender = "sender@example.com"
region = "us-east-1"
configuration_set = "maincopy-newsletter"
credential_file = "/unused/ses.json"
control_signing_key_file = "/unused/control.key"
"#,
    )
    .unwrap();
    let MailConfiguration::Ses(configuration) =
        candidate.validate(std::path::Path::new("/unused")).unwrap()
    else {
        panic!("SES fixture");
    };
    let credentials = SesCredentials::parse(
        br#"{"access_key_id":"AKIDEXAMPLE","secret_access_key":"1234567890123456"}"#,
    )
    .unwrap();
    let mut settings =
        EffectiveMailSettings::from_configuration(*configuration, Arc::new(credentials));
    settings.configuration_binding = BINDING;
    settings
}

const CAMPAIGN: &str = "11111111-1111-4111-8111-111111111111";
const EPOCH: &str = "44444444-4444-4444-8444-444444444444";
const ATTEMPT: &str = "22222222-2222-4222-8222-222222222222";
const ENROLLMENT: &str = "33333333-3333-4333-8333-333333333333";
const GENERATION: &str = "55555555-5555-4555-8555-555555555555";
const QUEUE: &str = "https://sqs.us-east-1.amazonaws.com/123456789012/maincopy-feedback";
const TOPIC: &str = "arn:aws:sns:us-east-1:123456789012:maincopy-feedback";

#[derive(Clone)]
struct PeerState {
    requests: mpsc::UnboundedSender<String>,
    receive: String,
    receive_gate: Option<Arc<Notify>>,
    preflight_gate: Option<Arc<Notify>>,
    invalid_policy: bool,
    source_messages: u32,
}

async fn respond(State(state): State<PeerState>, headers: HeaderMap, body: Bytes) -> String {
    let target = headers["x-amz-target"].to_str().unwrap();
    state.requests.send(target.into()).unwrap();
    match target {
        "AmazonSQS.ReceiveMessage" => {
            if let Some(gate) = state.receive_gate {
                gate.notified().await;
            }
            state.receive
        }
        "AmazonSQS.DeleteMessage" => String::new(),
        "AmazonSQS.GetQueueAttributes" => {
            if let Some(gate) = state.preflight_gate {
                gate.notified().await;
            }
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let source = request["QueueUrl"] == QUEUE;
            let mut value = if source {
                source_attributes()
            } else {
                dead_attributes()
            };
            if source {
                value["Attributes"]["ApproximateNumberOfMessages"] =
                    json!(state.source_messages.to_string());
            }
            if source && state.invalid_policy {
                value["Attributes"]["Policy"] = json!("{}");
            }
            value.to_string()
        }
        _ => panic!("unexpected queue operation"),
    }
}

struct Harness {
    root: tempfile::TempDir,
    store: DatabaseStore,
    writer: Option<DatabaseWriter>,
    worker: FeedbackWorker,
    requests: mpsc::UnboundedReceiver<String>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with_response(None).await
    }

    async fn start_with_response(response: Option<&str>) -> Self {
        Self::start_with_gates(response, None, None, false, 2).await
    }

    async fn start_with_contract(
        response: Option<&str>,
        receive_gate: Option<Arc<Notify>>,
        invalid_policy: bool,
        source_messages: u32,
    ) -> Self {
        Self::start_with_gates(
            response,
            receive_gate,
            None,
            invalid_policy,
            source_messages,
        )
        .await
    }

    async fn start_with_gates(
        response: Option<&str>,
        receive_gate: Option<Arc<Notify>>,
        preflight_gate: Option<Arc<Notify>>,
        invalid_policy: bool,
        source_messages: u32,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let key_path = root.path().join("control.key");
        let mut key = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key_path)
            .unwrap();
        key.write_all("ab".repeat(32).as_bytes()).unwrap();
        drop(key);
        let controls =
            Arc::new(MailControls::load(&key_path, InstanceId::from_uuid(Uuid::new_v4())).unwrap());
        let configuration =
            FeedbackConfiguration::new(QUEUE, TOPIC, "us-east-1", "newsletter").unwrap();
        let credentials = SesCredentials::parse(
            br#"{"access_key_id":"AKIDEXAMPLE","secret_access_key":"protected-fixture-secret"}"#,
        )
        .unwrap();
        let mut client = FeedbackClient::new(configuration, credentials.into()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        client.endpoint =
            Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        client.http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let (requests, received) = mpsc::unbounded_channel();
        let now = OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let event = json!({
            "eventType":"Complaint", "mail": {
                "sendingAccountId":"123456789012",
                "sourceArn":"arn:aws:ses:us-east-1:123456789012:identity/sender@example.com",
                "timestamp":now, "messageId":"010001-feedback-fixture", "destination":["reader@example.com"],
                "tags":{"ses:configuration-set":["newsletter"],"maincopy-campaign":[CAMPAIGN],"maincopy-attempt":[ATTEMPT],"maincopy-epoch":[EPOCH]}
            },
            "complaint":{"timestamp":now,"complainedRecipients":[{"emailAddress":"reader@example.com"}],"complaintFeedbackType":"abuse"}
        });
        let envelope = json!({"Type":"Notification","TopicArn":TOPIC,"MessageId":Uuid::new_v4(),"Timestamp":now,"Message":event.to_string()});
        let receive = json!({"Messages":[{"Body":envelope.to_string(),"ReceiptHandle":"protected-fixture-receipt","Attributes":{"ApproximateReceiveCount":"1"}}]}).to_string();
        let receive = response.map(str::to_owned).unwrap_or(receive);
        let router = Router::new()
            .route("/", post(respond))
            .with_state(PeerState {
                requests,
                receive,
                receive_gate,
                preflight_gate,
                invalid_policy,
                source_messages,
            });
        let stop = CancellationToken::new();
        let stopping = stop.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(stopping.cancelled_owned())
                .await
                .unwrap();
        });

        let db_path = root.path().join("state/maincopy.db");
        let (store, writer) = database::open(DatabaseConfigurationView {
            path: &db_path,
            busy_timeout: DatabaseBusyTimeout::from_milliseconds(1_000).unwrap(),
            writer_queue_capacity: DatabaseWriterQueueCapacity::new(1).unwrap(),
            read_pool_size: DatabaseReadPoolSize::new(2).unwrap(),
        })
        .await
        .unwrap();
        store
            .subscribers
            .initialize_controls(CONTROL_BINDING)
            .await
            .unwrap();
        store
            .subscribers
            .set_policy(SubscriberPolicy {
                configuration_binding: BINDING,
                mode: SubscriberMode::Enabled,
            })
            .await
            .unwrap();
        let epoch = Uuid::parse_str(EPOCH).unwrap();
        store
            .sole_writer()
            .write::<_, WriteError, _>(move |conn, _now| {
                Box::pin(async move {
                    sqlx::query("UPDATE mail_control_state SET mail_epoch = ? WHERE singleton = 1")
                        .bind(epoch.as_bytes().as_slice())
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();

        let worker = FeedbackWorker::new(
            client,
            controls,
            store.subscribers.clone(),
            settings_fixture(),
        );
        Self {
            root,
            store,
            writer: Some(writer),
            worker,
            requests: received,
            stop,
            task,
        }
    }

    async fn seed_active_enrollment(&self) {
        let recipient = EmailAddress::parse("reader@example.com").unwrap();
        let digest = self.worker.controls.mailbox_digest(&recipient);
        let enrollment = Uuid::parse_str(ENROLLMENT).unwrap();
        let generation = Uuid::parse_str(GENERATION).unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.store
            .sole_writer()
            .write::<_, WriteError, _>(move |conn, _now| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO mail_enrollments (\
                            enrollment_id, generation, mailbox_digest, address, state, \
                            nonce_digest, nonce_expires_at, pending_expires_at, created_at, \
                            confirmed_at, confirmed_sequence, confirmation_requested_at, retire_at\
                         ) VALUES (?, ?, ?, 'reader@example.com', 'active', NULL, NULL, NULL, ?, ?, 1, ?, NULL)",
                    )
                    .bind(enrollment.as_bytes().as_slice())
                    .bind(generation.as_bytes().as_slice())
                    .bind(digest.as_slice())
                    .bind(now)
                    .bind(now)
                    .bind(now)
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query("UPDATE mail_control_state SET enrollment_sequence = 1 WHERE singleton = 1")
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    async fn seed_correlated_attempt(&self) {
        self.seed_active_enrollment().await;
        let recipient = EmailAddress::parse("reader@example.com").unwrap();
        let digest = self.worker.controls.mailbox_digest(&recipient);
        let attempt = Uuid::parse_str(ATTEMPT).unwrap();
        let campaign = Uuid::parse_str(CAMPAIGN).unwrap();
        let epoch = Uuid::parse_str(EPOCH).unwrap();
        let enrollment = Uuid::parse_str(ENROLLMENT).unwrap();
        let generation = Uuid::parse_str(GENERATION).unwrap();
        let source_binding = self.worker.client.configuration.source_binding();
        let recipient_binding = compute_recipient_binding(attempt, &digest);
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.store
            .sole_writer()
            .write::<_, WriteError, _>(move |conn, _now| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO mail_campaigns (campaign_id, version, state, record) \
                         VALUES (?, 1, 'completed', '{\"version\":1,\"state\":{\"kind\":\"completed\"}}')",
                    )
                    .bind(campaign.as_bytes().as_slice())
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO mail_attempts (\
                            feedback_source, mail_epoch, attempt_id, attempt_fence, \
                            enrollment_id, generation, kind, campaign_id, campaign_fence, \
                            recipient_binding, configuration_binding, instance_version, \
                            outcome, provider_message_id, budget_day, created_at, \
                            admitted_at, finished_at, retire_at, retry_after\
                         ) VALUES (?, ?, ?, ?, ?, ?, 'campaign', ?, ?, ?, ?, 1, 'accepted', \
                            '010001-feedback-fixture', ?, ?, ?, ?, ?, 0)",
                    )
                    .bind(source_binding.as_slice())
                    .bind(epoch.as_bytes().as_slice())
                    .bind(attempt.as_bytes().as_slice())
                    .bind(Uuid::new_v4().as_bytes().as_slice())
                    .bind(enrollment.as_bytes().as_slice())
                    .bind(generation.as_bytes().as_slice())
                    .bind(campaign.as_bytes().as_slice())
                    .bind(Uuid::new_v4().as_bytes().as_slice())
                    .bind(recipient_binding.as_slice())
                    .bind(BINDING.as_slice())
                    .bind(now / 86_400)
                    .bind(now)
                    .bind(now)
                    .bind(now)
                    .bind(now + 86_400)
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    async fn begin_run(&self, drained: bool) -> ConsumerRun {
        let source_binding = self.worker.client.configuration.source_binding();
        let now = provider_now();
        let admission = self
            .store
            .subscribers
            .begin_feedback_run(BeginFeedbackRun {
                configuration_binding: BINDING,
                source_binding,
                retention_seconds: 86_400,
                provider_now: now,
            })
            .await
            .unwrap();
        ConsumerRun {
            run_id: admission.run_id,
            source_binding,
            retention_seconds: 86_400,
            preflight_at: Instant::now() + PREFLIGHT_INTERVAL,
            drained,
            provider_now: now,
            recover_after: admission.recover_after,
            reconciliation_required: admission.health == FeedbackHealth::ReconciliationRequired,
        }
    }

    async fn wait_for_queued_write(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.store.health.metrics.queue_depth.get() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected a write to be queued behind the writer hold");
    }

    async fn feedback_gap(&self) -> i64 {
        sqlx::query_scalar("SELECT feedback_gap FROM mail_control_state WHERE singleton = 1")
            .fetch_one(self.store.readers())
            .await
            .unwrap()
    }

    async fn suppression_reason(&self) -> Option<String> {
        let recipient = EmailAddress::parse("reader@example.com").unwrap();
        let digest = self.worker.controls.mailbox_digest(&recipient);
        sqlx::query_scalar("SELECT reason FROM mail_suppressions WHERE mailbox_digest = ?")
            .bind(digest.as_slice())
            .fetch_optional(self.store.readers())
            .await
            .unwrap()
    }

    async fn enrollment_state(&self) -> String {
        let enrollment = Uuid::parse_str(ENROLLMENT).unwrap();
        sqlx::query_scalar("SELECT state FROM mail_enrollments WHERE enrollment_id = ?")
            .bind(enrollment.as_bytes().as_slice())
            .fetch_one(self.store.readers())
            .await
            .unwrap()
    }

    async fn delivery(&mut self) -> FeedbackDelivery {
        let delivery = self
            .worker
            .client
            .receive(OffsetDateTime::now_utc())
            .await
            .unwrap()
            .delivery
            .unwrap();
        assert_eq!(
            self.requests.recv().await.unwrap(),
            "AmazonSQS.ReceiveMessage"
        );
        delivery
    }

    async fn finish(mut self) {
        drop(self.worker);
        if let Some(writer) = self.writer.take() {
            writer.close().await.unwrap();
        }
        drop(self.store);
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
        drop(self.root);
    }
}

fn compute_recipient_binding(attempt: Uuid, digest: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("maincopy mail attempt recipient binding v1");
    hasher.update(attempt.as_bytes());
    hasher.update(digest);
    *hasher.finalize().as_bytes()
}

fn provider_now() -> OffsetDateTime {
    OffsetDateTime::now_utc().replace_nanosecond(0).unwrap()
}

async fn apply_empty_poll(harness: &mut Harness, run: &mut ConsumerRun) -> PollObservation {
    let FeedbackPollAdmission::Ready(intent) = harness
        .store
        .subscribers
        .begin_feedback_poll(BINDING, run.run_id)
        .await
        .unwrap()
    else {
        panic!("expected poll admission")
    };
    let poll = harness
        .worker
        .client
        .receive(intent.signed_at)
        .await
        .unwrap();
    assert!(poll.delivery.is_none());
    assert_eq!(
        harness.requests.recv().await.unwrap(),
        "AmazonSQS.ReceiveMessage"
    );
    let observation = harness.worker.apply_poll(run, intent, poll).await.unwrap();
    let open_poll: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT feedback_poll FROM mail_control_state WHERE singleton = 1")
            .fetch_one(harness.store.readers())
            .await
            .unwrap();
    assert!(open_poll.is_none());
    observation
}

#[tokio::test]
async fn feedback_acknowledgement_waits_for_the_correlated_writer_commit() {
    let mut harness = Harness::start().await;
    harness.seed_correlated_attempt().await;
    let delivery = harness.delivery().await;
    {
        let (started, release) = harness.store.sole_writer().mutations().hold();
        started.await.unwrap();
        let applying = harness.worker.apply_delivery(delivery);
        tokio::pin!(applying);
        tokio::select! {
            biased;
            _ = &mut applying => panic!("feedback cannot finish before the writer replies"),
            () = harness.wait_for_queued_write() => {}
        }
        assert!(harness.requests.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(applying.await.unwrap(), DeliveryOutcome::Acknowledged);
    }
    assert_eq!(
        harness.requests.recv().await.unwrap(),
        "AmazonSQS.DeleteMessage"
    );
    assert_eq!(
        harness.suppression_reason().await.as_deref(),
        Some("complaint")
    );
    assert_eq!(harness.enrollment_state().await, "removed");
    harness.finish().await;
}

#[tokio::test]
async fn lost_writer_reply_and_poison_feedback_never_acknowledge_the_queue() {
    let mut harness = Harness::start().await;
    harness.seed_correlated_attempt().await;
    let delivery = harness.delivery().await;
    harness
        .store
        .sole_writer()
        .mutations()
        .fail_commit_after(0)
        .await;
    assert!(matches!(
        harness.worker.apply_delivery(delivery).await,
        Err(WriterFailure::Fatal(
            FeedbackWorkerError::DatabaseUnavailable
        ))
    ));
    assert!(harness.requests.try_recv().is_err());
    assert!(harness.suppression_reason().await.is_none());
    assert_eq!(harness.enrollment_state().await, "active");

    let mut delivery = harness.delivery().await;
    delivery.event = Err(FeedbackRejection::Correlation);
    assert_eq!(
        harness.worker.apply_delivery(delivery).await.unwrap(),
        DeliveryOutcome::Poison
    );
    assert!(harness.requests.try_recv().is_err());
    assert!(harness.suppression_reason().await.is_none());
    harness.finish().await;
}

#[tokio::test]
async fn writer_backpressure_cannot_refresh_old_health_or_discard_pending_reconciliation() {
    let mut harness = Harness::start().await;
    let run = harness.begin_run(false).await;
    for (observation, expected, expected_gap) in [
        (
            FeedbackObservation::Observed {
                provider_now: provider_now(),
                drained: true,
            },
            FeedbackObservation::Unavailable,
            0_i64,
        ),
        (
            FeedbackObservation::ReconciliationRequired,
            FeedbackObservation::ReconciliationRequired,
            1_i64,
        ),
    ] {
        let full = harness.store.sole_writer().mutations().fill_queue().await;
        // Pause only across the synchronous QueueFull admission rejection and
        // local retry timer; resume before running real SQLite I/O.
        tokio::time::pause();
        let publishing = harness.worker.publish_health(&run, observation);
        tokio::pin!(publishing);
        tokio::select! {
            biased;
            _ = &mut publishing => panic!("a full writer queue cannot record feedback health"),
            () = tokio::task::yield_now() => {},
        }
        drop(full);
        tokio::time::advance(INITIAL_BACKOFF).await;
        tokio::time::resume();
        assert_eq!(publishing.await.unwrap(), expected);
        let (last_ok, gap): (Option<i64>, i64) = sqlx::query_as(
            "SELECT last_feedback_ok_at, feedback_gap FROM mail_control_state WHERE singleton = 1",
        )
        .fetch_one(harness.store.readers())
        .await
        .unwrap();
        assert!(last_ok.is_none());
        assert_eq!(gap, expected_gap);
    }
    assert!(harness.requests.try_recv().is_err());
    harness.finish().await;
}

#[tokio::test]
async fn cancellation_waits_for_admitted_health_and_stops_before_any_receive() {
    let harness = Harness::start().await;
    let Harness {
        worker,
        store,
        writer,
        mut requests,
        stop,
        task,
        root,
    } = harness;
    let (started, release) = store.sole_writer().mutations().hold();
    started.await.unwrap();

    let shutdown = CancellationToken::new();
    let stopped = shutdown.clone();
    let mut running = tokio::spawn(worker.run(stopped));
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.health.metrics.queue_depth.get() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup must admit its initial unavailable health write");

    shutdown.cancel();
    tokio::select! {
        biased;
        _ = &mut running => panic!("cancellation must not discard an admitted writer reply"),
        () = tokio::task::yield_now() => {},
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(requests.try_recv().is_err());
    let last_ok: Option<i64> = sqlx::query_scalar(
        "SELECT last_feedback_ok_at FROM mail_control_state WHERE singleton = 1",
    )
    .fetch_one(store.readers())
    .await
    .unwrap();
    assert!(last_ok.is_none());
    writer.unwrap().close().await.unwrap();
    drop(store);
    stop.cancel();
    task.await.unwrap();
    drop(root);
}

#[tokio::test]
async fn empty_receive_cannot_clear_known_backlog_or_reconciliation() {
    let mut harness = Harness::start_with_response(Some("{}")).await;
    let mut run = harness.begin_run(false).await;
    for (queued, in_flight, delayed) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
        assert!(run.observe_queue(FeedbackQueueStatus {
            provider_now: provider_now(),
            queued,
            in_flight,
            delayed,
            dead_lettered: 0,
            source_retention_seconds: 86_400
        }));
        assert!(matches!(
            apply_empty_poll(&mut harness, &mut run).await,
            PollObservation::Observed(FeedbackObservation::Observed { drained: false, .. })
        ));
    }
    assert!(run.observe_queue(FeedbackQueueStatus {
        provider_now: provider_now(),
        queued: 0,
        in_flight: 0,
        delayed: 0,
        dead_lettered: 0,
        source_retention_seconds: 86_400
    }));
    assert!(matches!(
        apply_empty_poll(&mut harness, &mut run).await,
        PollObservation::Observed(FeedbackObservation::Observed { drained: true, .. })
    ));
    assert_eq!(
        run.preserve_reconciliation(FeedbackObservation::ReconciliationRequired),
        FeedbackObservation::ReconciliationRequired
    );
    assert_eq!(
        run.preserve_reconciliation(FeedbackObservation::Observed {
            provider_now: provider_now(),
            drained: true
        }),
        FeedbackObservation::ReconciliationRequired
    );
    harness.finish().await;
}

#[tokio::test]
async fn malformed_receive_retains_a_recovery_lease_without_discarding_consent() {
    let mut harness = Harness::start_with_response(Some("{incomplete")).await;
    let shutdown = CancellationToken::new();
    let mut run = harness.begin_run(true).await;

    assert_eq!(
        harness.worker.cycle(&mut run, &shutdown).await.unwrap(),
        Some(PollObservation::Retry(FeedbackObservation::Unavailable))
    );
    let recover_after = run
        .recover_after
        .expect("lost reply must leave a recovery bound");
    assert!(!run.reconciliation_required);
    let (open_poll, stored_recover_after, gap): (Option<Vec<u8>>, Option<i64>, i64) =
        sqlx::query_as(
            "SELECT feedback_poll, feedback_recover_after, feedback_gap \
             FROM mail_control_state WHERE singleton = 1",
        )
        .fetch_one(harness.store.readers())
        .await
        .unwrap();
    assert!(open_poll.is_none());
    assert_eq!(stored_recover_after, Some(recover_after.unix_timestamp()));
    assert_eq!(gap, 0);
    assert_eq!(
        harness.requests.recv().await.unwrap(),
        "AmazonSQS.ReceiveMessage"
    );
    assert_eq!(
        harness.worker.cycle(&mut run, &shutdown).await.unwrap(),
        Some(PollObservation::Retry(FeedbackObservation::Unavailable))
    );
    assert!(harness.requests.try_recv().is_err());
    harness.finish().await;
}

#[tokio::test]
async fn regressing_provider_preflight_cannot_release_a_pending_receive_lease() {
    let mut harness = Harness::start_with_response(Some("{}")).await;
    let mut run = harness.begin_run(true).await;
    // The last trusted provider observation precedes a provider clock rollback.
    // Socket I/O still uses real time; the fresh Date is older than that record.
    run.provider_now += time::Duration::days(1);
    let last_observed = run.provider_now;
    let deadline = last_observed + time::Duration::seconds(1042);
    run.recover_after = Some(deadline);
    run.preflight_at = Instant::now();
    assert_eq!(
        harness
            .worker
            .cycle(&mut run, &CancellationToken::new())
            .await
            .unwrap(),
        Some(PollObservation::Retry(FeedbackObservation::Unavailable))
    );
    assert_eq!(run.provider_now, last_observed);
    assert_eq!(run.recover_after, Some(deadline));
    assert!(!run.drained);
    assert!(!run.reconciliation_required);
    for _ in 0..2 {
        assert_eq!(
            harness.requests.try_recv().unwrap(),
            "AmazonSQS.GetQueueAttributes"
        );
    }
    assert!(harness.requests.try_recv().is_err());
    harness.finish().await;
}

#[tokio::test]
async fn empty_preflight_cannot_override_the_writers_pending_receive_lease() {
    let mut harness = Harness::start_with_contract(Some("{}"), None, false, 0).await;
    let mut run = harness.begin_run(false).await;
    let future_deadline = (OffsetDateTime::now_utc() + time::Duration::hours(1)).unix_timestamp();
    harness
        .store
        .sole_writer()
        .write::<_, WriteError, _>(move |conn, _now| {
            Box::pin(async move {
                sqlx::query(
                    "UPDATE mail_control_state SET feedback_recover_after = ? WHERE singleton = 1",
                )
                .bind(future_deadline)
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    // Keep the previous observation older than HTTP Date's second precision.
    run.provider_now -= time::Duration::seconds(30);
    run.preflight_at = Instant::now();
    let shutdown = CancellationToken::new();
    assert_eq!(
        harness.worker.cycle(&mut run, &shutdown).await.unwrap(),
        Some(PollObservation::Retry(FeedbackObservation::Unavailable))
    );
    for _ in 0..2 {
        assert_eq!(
            harness.requests.try_recv().unwrap(),
            "AmazonSQS.GetQueueAttributes"
        );
    }
    assert!(harness.requests.try_recv().is_err());
    assert!(!run.reconciliation_required);
    assert_eq!(harness.feedback_gap().await, 0);
    harness.finish().await;
}

#[tokio::test]
async fn changed_queue_policy_during_a_run_commits_reconciliation_before_another_receive() {
    let mut harness = Harness::start_with_contract(None, None, true, 2).await;
    harness.seed_active_enrollment().await;
    let mut run = harness.begin_run(true).await;
    run.preflight_at = Instant::now();
    let shutdown = CancellationToken::new();
    {
        let (started, release) = harness.store.sole_writer().mutations().hold();
        started.await.unwrap();
        let cycling = harness.worker.cycle(&mut run, &shutdown);
        tokio::pin!(cycling);
        tokio::select! {
            biased;
            _ = &mut cycling => panic!("an observed policy breach must reach the writer"),
            () = harness.wait_for_queued_write() => {}
        }
        assert_eq!(
            harness.requests.try_recv().unwrap(),
            "AmazonSQS.GetQueueAttributes"
        );
        assert!(harness.requests.try_recv().is_err());
        // Shutdown cannot abandon the observed breach while its write is admitted.
        shutdown.cancel();
        tokio::select! {
            biased;
            _ = &mut cycling => panic!("the admitted reconciliation write must drain"),
            () = tokio::task::yield_now() => {},
        }
        release.send(()).unwrap();
        assert_eq!(
            cycling.await.unwrap(),
            Some(PollObservation::Retry(
                FeedbackObservation::ReconciliationRequired
            ))
        );
    }
    assert!(!run.drained);
    assert!(harness.requests.try_recv().is_err());
    assert_eq!(harness.feedback_gap().await, 1);
    harness.finish().await;
}

#[tokio::test]
async fn writer_backpressure_retains_received_feedback_until_admission_succeeds() {
    let mut harness = Harness::start().await;
    harness.seed_correlated_attempt().await;
    let delivery = harness.delivery().await;
    let full = harness.store.sole_writer().mutations().fill_queue().await;
    // Pause only across the synchronous QueueFull admission rejection and
    // local retry timer; resume before holding/running real SQLite I/O.
    tokio::time::pause();
    {
        let applying = harness.worker.apply_delivery(delivery);
        tokio::pin!(applying);
        tokio::select! {
            biased;
            _ = &mut applying => panic!("a full writer queue must retain its received feedback"),
            () = tokio::task::yield_now() => {},
        }
        assert!(harness.requests.try_recv().is_err());
        drop(full);
        tokio::time::advance(INITIAL_BACKOFF).await;
        tokio::time::resume();
        let (started, release) = harness.store.sole_writer().mutations().hold();
        started.await.unwrap();
        tokio::select! {
            biased;
            _ = &mut applying => panic!("feedback needs a confirmed writer commit"),
            () = harness.wait_for_queued_write() => {}
        }
        assert!(harness.requests.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(applying.await.unwrap(), DeliveryOutcome::Acknowledged);
    }
    assert_eq!(
        harness.requests.recv().await.unwrap(),
        "AmazonSQS.DeleteMessage"
    );
    assert_eq!(
        harness.suppression_reason().await.as_deref(),
        Some("complaint")
    );
    assert_eq!(harness.enrollment_state().await, "removed");
    harness.finish().await;
}

#[tokio::test]
async fn shutdown_drains_an_accepted_receive_before_clearing_the_consumer_marker() {
    let gate = Arc::new(Notify::new());
    let harness = Harness::start_with_contract(None, Some(gate.clone()), false, 2).await;
    harness.seed_correlated_attempt().await;
    let Harness {
        worker,
        store,
        writer,
        mut requests,
        stop,
        task,
        root,
    } = harness;
    let shutdown = CancellationToken::new();
    let mut running = tokio::spawn(worker.run(shutdown.clone()));
    loop {
        let target = requests.recv().await.unwrap();
        if target == "AmazonSQS.ReceiveMessage" {
            break;
        }
        assert_eq!(target, "AmazonSQS.GetQueueAttributes");
    }

    let (active_run, active_poll): (Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT feedback_run, feedback_poll FROM mail_control_state WHERE singleton = 1",
    )
    .fetch_one(store.readers())
    .await
    .unwrap();
    assert!(active_run.is_some());
    assert!(active_poll.is_some());

    // The peer accepted the receive but has not replied. Cancellation must
    // not lose that visibility lease or clear the run marker behind it.
    shutdown.cancel();
    tokio::select! {
        biased;
        _ = &mut running => panic!("an accepted receive must drain"),
        () = tokio::task::yield_now() => {},
    }
    let (started, release) = store.sole_writer().mutations().hold();
    started.await.unwrap();
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.health.metrics.queue_depth.get() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("received feedback must reach the writer");
    assert!(requests.try_recv().is_err());
    release.send(()).unwrap();

    assert_eq!(requests.recv().await.unwrap(), "AmazonSQS.DeleteMessage");
    tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(requests.try_recv().is_err());

    let (finished_run, finished_poll, last_ok): (Option<Vec<u8>>, Option<Vec<u8>>, Option<i64>) =
        sqlx::query_as(
            "SELECT feedback_run, feedback_poll, last_feedback_ok_at \
             FROM mail_control_state WHERE singleton = 1",
        )
        .fetch_one(store.readers())
        .await
        .unwrap();
    assert!(finished_run.is_none());
    assert!(finished_poll.is_none());
    assert!(last_ok.is_none());
    let enrollment = Uuid::parse_str(ENROLLMENT).unwrap();
    let state: String =
        sqlx::query_scalar("SELECT state FROM mail_enrollments WHERE enrollment_id = ?")
            .bind(enrollment.as_bytes().as_slice())
            .fetch_one(store.readers())
            .await
            .unwrap();
    assert_eq!(state, "removed");

    writer.unwrap().close().await.unwrap();
    drop(store);
    stop.cancel();
    task.await.unwrap();
    drop(root);
}

#[tokio::test]
async fn observed_queue_contract_failure_commits_the_gap_before_startup_can_stop() {
    let preflight_gate = Arc::new(Notify::new());
    let harness =
        Harness::start_with_gates(None, None, Some(preflight_gate.clone()), true, 2).await;
    harness.seed_active_enrollment().await;
    let Harness {
        worker,
        store,
        writer,
        mut requests,
        stop,
        task,
        root,
    } = harness;
    let shutdown = CancellationToken::new();
    let stopped = shutdown.clone();
    let mut running = tokio::spawn(async move { worker.start_run(&stopped).await });
    assert_eq!(
        requests.recv().await.unwrap(),
        "AmazonSQS.GetQueueAttributes"
    );
    let (started, release) = store.sole_writer().mutations().hold();
    started.await.unwrap();
    preflight_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.health.metrics.queue_depth.get() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("an observed invalid resource policy must reach the writer");

    shutdown.cancel();
    tokio::select! {
        biased;
        _ = &mut running => panic!("shutdown cannot discard the admitted integrity transition"),
        () = tokio::task::yield_now() => {},
    }
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(requests.try_recv().is_err());
    let gap: i64 =
        sqlx::query_scalar("SELECT feedback_gap FROM mail_control_state WHERE singleton = 1")
            .fetch_one(store.readers())
            .await
            .unwrap();
    assert_eq!(gap, 1);
    writer.unwrap().close().await.unwrap();
    drop(store);
    stop.cancel();
    task.await.unwrap();
    drop(root);
}

#[tokio::test]
async fn transient_preflight_failure_does_not_invent_a_breach_and_empty_setup_stays_unavailable() {
    let mut harness = Harness::start().await;
    for error in [
        FeedbackError::Transport,
        FeedbackError::AccessDenied,
        FeedbackError::Throttled,
        FeedbackError::InvalidResponse,
        FeedbackError::ServiceFailure,
    ] {
        assert_eq!(
            harness.worker.preflight_failure(error).await.unwrap(),
            FeedbackObservation::Unavailable
        );
        assert_eq!(harness.feedback_gap().await, 0);
    }
    for error in [
        FeedbackError::QueuePolicy,
        FeedbackError::QueueBounds,
        FeedbackError::DeadLetterPolicy,
    ] {
        assert_eq!(
            harness.worker.preflight_failure(error).await.unwrap(),
            FeedbackObservation::Unavailable
        );
        assert_eq!(harness.feedback_gap().await, 0);
    }
    harness.seed_active_enrollment().await;
    assert_eq!(
        harness
            .worker
            .preflight_failure(FeedbackError::QueuePolicy)
            .await
            .unwrap(),
        FeedbackObservation::ReconciliationRequired
    );
    assert_eq!(harness.feedback_gap().await, 1);
    assert!(harness.requests.try_recv().is_err());
    harness.finish().await;
}
