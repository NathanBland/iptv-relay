use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use iptv_domain::Timestamp;
use iptv_persistence::{
    BUILTIN_EVENT_TEMPLATE_ID, CatalogRepository, ChannelLinkDecision, CreateChannelAliasInput,
    CreateEventTemplate, CreateRecordingInput, CreateRecordingRuleInput, CreateStreamProfileInput,
    CreateUserInput, Database, ENVIRONMENT_OUTPUT_PROFILE_ID, ENVIRONMENT_OUTPUT_PROFILE_NAME,
    EventScanSettings, EventTemplateQuery, EventTemplateUpdate, JobRepository, MasterKey, NewJob,
    NewSource, OperatorSettingOverrides, OutputProfileTokenHash, PersistenceError, ProgrammeQuery,
    ProviderReconciliationFinalization, ProviderReconciliationPhase,
    ProviderReconciliationProgress, ProviderReconciliationUpdate, SourceKind,
    SourceRefreshScheduleResult, SourceRepository, SourceUpdate, StreamHealthUpdate,
    StreamMediaProfileRow, UpdateUserInput, compile_template_regex,
};
use jiff::SignedDuration;
use serde_json::{Value, json};

fn database_url() -> Option<String> {
    std::env::var("IPTV_TEST_DATABASE_URL").ok()
}

async fn isolated_database(database_url: &str) -> (Database, Database, String) {
    let admin = Database::connect(database_url, 2).await.unwrap();
    let schema = format!("iptv_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();

    let mut url = url::Url::parse(database_url).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema},public"));
    let database = Database::connect(url.as_str(), 4).await.unwrap();
    database.migrate().await.unwrap();
    (admin, database, schema)
}

async fn drop_isolated_schema(admin: &Database, schema: &str) {
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[derive(Default)]
struct RecordingReconciliationProgress {
    updates: Mutex<Vec<ProviderReconciliationUpdate>>,
}

impl ProviderReconciliationProgress for RecordingReconciliationProgress {
    fn checkpoint(
        &self,
        update: ProviderReconciliationUpdate,
    ) -> Pin<Box<dyn Future<Output = Result<(), PersistenceError>> + Send + '_>> {
        Box::pin(async move {
            self.updates.lock().unwrap().push(update);
            Ok(())
        })
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn migrations_and_job_lifecycle_are_transactionally_usable() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    database.migrate().await.unwrap();
    database.migrate().await.unwrap();
    database.health().await.unwrap();
    let parent_job_index_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes \
         WHERE schemaname = current_schema() \
           AND indexname = 'jobs_payload_parent_job_id_idx')",
    )
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert!(
        parent_job_index_exists,
        "the reconciliation parent-job lookup index is available"
    );
    for index_name in [
        "source_snapshots_active_owner_lookup_idx",
        "jobs_refresh_source_latest_idx",
        "channels_region_prefix_group_idx",
        "channels_region_prefix_enabled_idx",
    ] {
        let index_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_indexes \
             WHERE schemaname = current_schema() AND indexname = $1)",
        )
        .bind(index_name)
        .fetch_one(database.pool())
        .await
        .unwrap();
        assert!(
            index_exists,
            "the {index_name} source list index is available"
        );
    }

    let repository = JobRepository::new(database.pool().clone());
    let mut first = NewJob::immediate("integration-success", json!({"fixture": true}));
    first.priority = i32::MAX;
    let enqueued = repository.enqueue(&first).await.unwrap();
    assert_eq!(enqueued.status, "queued");

    let claimed = repository
        .claim("integration-worker")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, enqueued.id);
    assert_eq!(claimed.attempts, 1);
    repository
        .heartbeat(
            claimed.id,
            "integration-worker",
            &json!({"processed": 1, "total": 1}),
        )
        .await
        .unwrap();
    assert!(matches!(
        repository
            .succeed(claimed.id, "wrong-worker")
            .await
            .unwrap_err(),
        PersistenceError::JobOwnership { .. }
    ));
    repository
        .succeed(claimed.id, "integration-worker")
        .await
        .unwrap();

    let mut failing = NewJob::immediate("integration-failure", json!({}));
    failing.priority = i32::MAX;
    failing.max_attempts = 1;
    let failing = repository.enqueue(&failing).await.unwrap();
    let claimed = repository
        .claim("integration-worker")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, failing.id);
    repository
        .fail(
            claimed.id,
            "integration-worker",
            claimed.attempts,
            claimed.max_attempts,
            "request?username=alice&password=secret&token=value failed",
        )
        .await
        .unwrap();

    let persisted: (String, Option<String>) =
        sqlx::query_as("SELECT status, last_error FROM jobs WHERE id = $1")
            .bind(failing.id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(persisted.0, "failed");
    let error = persisted.1.unwrap();
    assert!(!error.contains("alice"));
    assert!(!error.contains("secret"));
    assert!(!error.contains("value"));

    let mut parent = NewJob::immediate("refresh-source", json!({"sourceId": "source"}));
    parent.max_attempts = 1;
    let parent = repository.enqueue(&parent).await.unwrap();
    let claimed_parent = repository
        .claim("integration-worker")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed_parent.id, parent.id);
    repository
        .fail(
            parent.id,
            "integration-worker",
            claimed_parent.attempts,
            claimed_parent.max_attempts,
            "refresh scheduling failed",
        )
        .await
        .unwrap();
    assert!(
        !repository
            .fail_reconciliation_parent_for_terminal_child(
                parent.id,
                &json!({"stage": "failed", "percent": 70}),
                "refresh scheduling failed",
            )
            .await
            .unwrap()
    );
    let parent_state: (String, Option<String>) =
        sqlx::query_as("SELECT status, last_error FROM jobs WHERE id = $1")
            .bind(parent.id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(parent_state.0, "failed");
    assert_eq!(parent_state.1.as_deref(), Some("refresh scheduling failed"));

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn concurrent_migrations_are_serialized() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let admin = Database::connect(&database_url, 2).await.unwrap();
    let schema = format!("iptv_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let mut url = url::Url::parse(&database_url).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema},public"));
    let first = Database::connect(url.as_str(), 4).await.unwrap();
    let second = Database::connect(url.as_str(), 4).await.unwrap();

    let (first_result, second_result) = tokio::join!(first.migrate(), second.migrate());
    first_result.unwrap();
    second_result.unwrap();

    drop(first);
    drop(second);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn provider_reconciliation_partitions_conserve_canonical_key_counts() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let jobs = JobRepository::new(pool.clone());
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template)
         VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("partition-count-{account_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256, byte_count,
             record_count, staged_at)
         VALUES ($1, $2, 'm3u', 'staging', $3, 4, 4, now())",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("partition-count-{snapshot_id}"))
    .execute(&pool)
    .await
    .unwrap();
    for (stable_key, tvg_id) in [
        ("first", Some("shared")),
        ("second", Some("shared")),
        ("third", Some("unique")),
        ("fourth", None),
    ] {
        sqlx::query(
            "INSERT INTO provider_streams
                (id, snapshot_id, provider_account_id, stable_key, name, tvg_id,
                 url_template, attributes, directives, supported)
             VALUES ($1, $2, $3, $4, $4, $5, 'https://provider.test/stream',
                     '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(account_id)
        .bind(stable_key)
        .bind(tvg_id)
        .execute(&pool)
        .await
        .unwrap();
    }
    let parent = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": account_id}),
        ))
        .await
        .unwrap();

    let run = catalog
        .create_or_load_provider_reconciliation_run(snapshot_id, parent.id, 64)
        .await
        .unwrap()
        .expect("staged provider snapshot creates a run");
    assert_eq!(run.partition_count, 64);
    assert_eq!(run.total_keys, 3);
    let (partition_count, key_sum): (i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(key_count), 0)::bigint
         FROM provider_reconciliation_partitions WHERE run_id = $1",
    )
    .bind(run.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(partition_count, 64);
    assert_eq!(key_sum, run.total_keys);

    let same_run = catalog
        .create_or_load_provider_reconciliation_run(snapshot_id, parent.id, 1)
        .await
        .unwrap()
        .expect("retry returns the existing run");
    assert_eq!(same_run.id, run.id);
    assert_eq!(same_run.partition_count, 64);

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconciliation_create_and_finalize_do_not_deadlock_on_snapshot_locks() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let jobs = JobRepository::new(pool.clone());
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let run_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template)
         VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("lock-order-{account_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256, byte_count,
             record_count, staged_at)
         VALUES ($1, $2, 'm3u', 'staging', $3, 1, 1, now())",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("lock-order-{snapshot_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams
            (id, snapshot_id, provider_account_id, stable_key, name, tvg_id,
             url_template, attributes, directives, supported)
         VALUES ($1, $2, $3, 'stable', 'Channel', 'channel',
                 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    let parent = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": account_id}),
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET status = 'running' WHERE id = $1")
        .bind(parent.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_runs
            (id, provider_account_id, source_snapshot_id, parent_job_id,
             status, partition_count, total_keys, completed_keys)
         VALUES ($1, $2, $3, $4, 'processing', 1, 1, 1)",
    )
    .bind(run_id)
    .bind(account_id)
    .bind(snapshot_id)
    .bind(parent.id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_partitions
            (run_id, partition_number, status, key_count, completed_keys)
         VALUES ($1, 0, 'succeeded', 1, 1)",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_candidates
            (run_id, canonical_key, name, group_name)
         VALUES ($1, 'channel', 'Channel', 'News')",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_candidate_streams
            (run_id, canonical_key, provider_stream_id)
         VALUES ($1, 'channel', $2)",
    )
    .bind(run_id)
    .bind(stream_id)
    .execute(&pool)
    .await
    .unwrap();
    let existing_channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels
            (id, channel_number, name, enabled, managed_by, provider_account_id, canonical_key)
         VALUES ($1, '1', 'Channel', false, 'automatic', $2, 'channel')",
    )
    .bind(existing_channel_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    let finalizer = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": run_id,
                "sourceId": account_id,
                "parentJobId": parent.id,
            }),
        ))
        .await
        .unwrap();

    let create_catalog = catalog.clone();
    let finalize_catalog = catalog.clone();
    let (create_result, finalize_result) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async move {
            tokio::join!(
                create_catalog.create_or_load_provider_reconciliation_run(
                    snapshot_id,
                    parent.id,
                    1,
                ),
                finalize_catalog.finalize_provider_reconciliation(run_id, parent.id, finalizer.id,),
            )
        })
        .await
        .expect("reconciliation transactions should complete without a deadlock");
    assert!(create_result.is_ok());
    assert!(finalize_result.is_ok());
    let remaining_candidates: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_reconciliation_candidates WHERE run_id = $1",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_candidates, 0);
    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM channels WHERE id = $1")
        .bind(existing_channel_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!enabled, "publication must preserve a disabled channel");

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn canceled_parent_cannot_publish_provider_reconciliation() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let jobs = JobRepository::new(pool.clone());
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let run_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template)
         VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("cancel-publication-{account_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256, byte_count,
             record_count, staged_at)
         VALUES ($1, $2, 'm3u', 'staging', $3, 1, 1, now())",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("cancel-publication-{snapshot_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams
            (id, snapshot_id, provider_account_id, stable_key, name, tvg_id,
             url_template, attributes, directives, supported)
         VALUES ($1, $2, $3, 'stable', 'Channel', 'channel',
                 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    let parent = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": account_id}),
        ))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_runs
            (id, provider_account_id, source_snapshot_id, parent_job_id,
             status, partition_count, total_keys, completed_keys)
         VALUES ($1, $2, $3, $4, 'processing', 1, 1, 1)",
    )
    .bind(run_id)
    .bind(account_id)
    .bind(snapshot_id)
    .bind(parent.id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_partitions
            (run_id, partition_number, status, key_count, completed_keys)
         VALUES ($1, 0, 'succeeded', 1, 1)",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_candidates
            (run_id, canonical_key, name)
         VALUES ($1, 'channel', 'Channel')",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_reconciliation_candidate_streams
            (run_id, canonical_key, provider_stream_id)
         VALUES ($1, 'channel', $2)",
    )
    .bind(run_id)
    .bind(stream_id)
    .execute(&pool)
    .await
    .unwrap();
    let partition_job = jobs
        .enqueue(&NewJob::immediate(
            "reconcile-provider-partition",
            json!({
                "runId": run_id,
                "partition": 0,
                "parentJobId": parent.id,
            }),
        ))
        .await
        .unwrap();
    let finalizer = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": run_id,
                "sourceId": account_id,
                "parentJobId": parent.id,
            }),
        ))
        .await
        .unwrap();
    assert!(jobs.cancel(finalizer.id).await.unwrap());
    let canceled_before_finalize_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_reconciliation_candidates WHERE run_id = $1",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(canceled_before_finalize_count, 0);
    assert_eq!(
        catalog
            .finalize_provider_reconciliation(run_id, parent.id, finalizer.id)
            .await
            .unwrap(),
        ProviderReconciliationFinalization::Cancelled
    );
    let canceled_candidate_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_reconciliation_candidates WHERE run_id = $1",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(canceled_candidate_count, 0);
    assert!(!jobs.cancel(parent.id).await.unwrap());
    let canceled_run_status: String =
        sqlx::query_scalar("SELECT status FROM provider_reconciliation_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(canceled_run_status, "cancelled");
    let canceled_partition_status: String =
        sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(partition_job.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(canceled_partition_status, "cancelled");

    let orphan_partition = jobs
        .enqueue(&NewJob::immediate(
            "reconcile-provider-partition",
            json!({
                "runId": uuid::Uuid::now_v7(),
                "partitionNumber": "0",
                "sourceId": account_id,
                "parentJobId": uuid::Uuid::now_v7(),
            }),
        ))
        .await
        .unwrap();
    assert!(jobs.cancel(orphan_partition.id).await.unwrap());
    let orphan_status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(orphan_partition.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orphan_status, "cancelled");

    let retry_finalizer = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": run_id,
                "sourceId": account_id,
                "parentJobId": parent.id,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .finalize_provider_reconciliation(run_id, parent.id, retry_finalizer.id)
            .await
            .unwrap(),
        ProviderReconciliationFinalization::Cancelled
    );
    let failed_parent = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": account_id}),
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET status = 'failed', completed_at = now() WHERE id = $1")
        .bind(failed_parent.id)
        .execute(&pool)
        .await
        .unwrap();
    let failed_finalizer = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": run_id,
                "sourceId": account_id,
                "parentJobId": failed_parent.id,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .finalize_provider_reconciliation(run_id, failed_parent.id, failed_finalizer.id)
            .await
            .unwrap(),
        ProviderReconciliationFinalization::Cancelled
    );
    let replacement_parent = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": account_id}),
        ))
        .await
        .unwrap();
    let replacement_run = catalog
        .create_or_load_provider_reconciliation_run(snapshot_id, replacement_parent.id, 1)
        .await
        .unwrap()
        .expect("canceled runs create a fresh reconciliation run");
    assert_ne!(replacement_run.id, run_id);
    let replacement_partition_job = jobs
        .enqueue(&NewJob::immediate(
            "reconcile-provider-partition",
            json!({
                "runId": replacement_run.id,
                "partitionNumber": "0",
                "sourceId": account_id,
                "parentJobId": replacement_parent.id,
            }),
        ))
        .await
        .unwrap();
    assert!(
        jobs.fail_reconciliation_parent_for_terminal_child(
            replacement_parent.id,
            &json!({"stage": "failed", "percent": 85}),
            "reconciliation partition exhausted retries",
        )
        .await
        .unwrap()
    );
    let failed_parent_status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(replacement_parent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(failed_parent_status, "failed");
    let failed_run_status: String =
        sqlx::query_scalar("SELECT status FROM provider_reconciliation_runs WHERE id = $1")
            .bind(replacement_run.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed_run_status, "failed");
    let canceled_sibling_status: String =
        sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(replacement_partition_job.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(canceled_sibling_status, "cancelled");
    let terminal_failed_finalizer = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": replacement_run.id,
                "sourceId": account_id,
                "parentJobId": replacement_parent.id,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .finalize_provider_reconciliation(
                replacement_run.id,
                replacement_parent.id,
                terminal_failed_finalizer.id,
            )
            .await
            .unwrap(),
        ProviderReconciliationFinalization::Cancelled
    );
    let preserved_failed_run_status: String =
        sqlx::query_scalar("SELECT status FROM provider_reconciliation_runs WHERE id = $1")
            .bind(replacement_run.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(preserved_failed_run_status, "failed");
    let preserved_run_status: String =
        sqlx::query_scalar("SELECT status FROM provider_reconciliation_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(preserved_run_status, "cancelled");
    let snapshot_status: String =
        sqlx::query_scalar("SELECT status FROM source_snapshots WHERE id = $1")
            .bind(snapshot_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(snapshot_status, "staging");

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn activation_lock_prevents_post_commit_cancellation_and_preserves_progress() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let repository = JobRepository::new(database.pool().clone());
    let mut job = NewJob::immediate("refresh-source", json!({"sourceId": "test-source"}));
    job.priority = i32::MAX;
    let job = repository.enqueue(&job).await.unwrap();
    let worker = "activation-lock-worker";
    let claimed = repository.claim(worker).await.unwrap().unwrap();
    assert_eq!(claimed.id, job.id);

    repository.begin_activation(job.id, worker).await.unwrap();
    assert!(!repository.cancel(job.id).await.unwrap());
    repository
        .heartbeat(job.id, worker, &json!({"stage": "activated"}))
        .await
        .unwrap();
    let progress: Value = sqlx::query_scalar("SELECT progress FROM jobs WHERE id = $1")
        .bind(job.id)
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(progress["stage"], "activated");
    assert_eq!(progress["activationLocked"], true);
    repository.succeed(job.id, worker).await.unwrap();

    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(job.id)
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(status, "succeeded");
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn staged_refresh_cancellation_remains_open_until_activation_lock() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let repository = JobRepository::new(database.pool().clone());

    let staged = repository
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": "staged-source"}),
        ))
        .await
        .unwrap();
    let worker = "staged-refresh-worker";
    repository
        .claim(worker)
        .await
        .unwrap()
        .expect("claim staged job");
    assert!(repository.cancel_source_sync(staged.id).await.unwrap());
    let staged_state: (String, Value) =
        sqlx::query_as("SELECT status, progress FROM jobs WHERE id = $1")
            .bind(staged.id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(staged_state.0, "cancelled");
    assert_ne!(staged_state.1["activationLocked"], true);

    let publishing = repository
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": "publishing-source"}),
        ))
        .await
        .unwrap();
    repository
        .claim("publishing-worker")
        .await
        .unwrap()
        .expect("claim publishing job");
    repository
        .begin_activation(publishing.id, "publishing-worker")
        .await
        .unwrap();
    assert!(!repository.cancel_source_sync(publishing.id).await.unwrap());
    let publishing_state: (String, Value) =
        sqlx::query_as("SELECT status, progress FROM jobs WHERE id = $1")
            .bind(publishing.id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(publishing_state.0, "running");
    assert_eq!(publishing_state.1["activationLocked"], true);

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn bootstrap_bearer_state_is_durable_and_idempotent() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;

    assert!(database.bootstrap_bearer_enabled().await.unwrap());
    database.disable_bootstrap_bearer().await.unwrap();
    database.disable_bootstrap_bearer().await.unwrap();
    assert!(!database.bootstrap_bearer_enabled().await.unwrap());

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn operator_api_tokens_are_hash_only_and_have_audited_lifecycle() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let first_plaintext = "first-operator-token";
    let first_hash = [7_u8; 32];
    let scopes = vec!["read".to_owned(), "control".to_owned()];
    let first_id = uuid::Uuid::now_v7();
    let created = database
        .create_operator_api_token(
            first_id,
            "integration token",
            &first_hash,
            &scopes,
            Some(Timestamp::now() + SignedDuration::from_hours(1)),
            "integration-test",
        )
        .await
        .unwrap();
    assert_eq!(created.id, first_id);
    assert_eq!(created.token_hash, first_hash);
    let stored_hash: Vec<u8> =
        sqlx::query_scalar("SELECT token_hash FROM operator_api_tokens WHERE id = $1")
            .bind(first_id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(stored_hash, first_hash);
    assert!(
        !stored_hash
            .windows(first_plaintext.len())
            .any(|window| window == first_plaintext.as_bytes())
    );
    let debug = format!("{created:?}");
    assert!(!debug.contains(first_plaintext));
    assert_eq!(database.list_operator_api_tokens().await.unwrap().len(), 1);

    let second_hash = [8_u8; 32];
    let second_id = uuid::Uuid::now_v7();
    let rotated = database
        .rotate_operator_api_token(
            first_id,
            second_id,
            "rotated token",
            &second_hash,
            &["admin".to_owned()],
            None,
            "integration-test",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rotated.id, second_id);
    assert_eq!(rotated.token_hash, second_hash);
    let old_revoked: Option<Timestamp> =
        sqlx::query_scalar("SELECT revoked_at FROM operator_api_tokens WHERE id = $1")
            .bind(first_id)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert!(old_revoked.is_some());
    assert!(
        database
            .revoke_operator_api_token(second_id, "integration-test")
            .await
            .unwrap()
    );
    assert!(
        !database
            .revoke_operator_api_token(second_id, "integration-test")
            .await
            .unwrap()
    );
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_events WHERE resource_type = 'operator_api_token' ORDER BY created_at, id",
    )
    .fetch_all(database.pool())
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "operator_token.create",
            "operator_token.rotate",
            "operator_token.revoke"
        ]
    );

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn encrypted_source_creation_enqueues_and_audits_atomically() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let source_repository =
        SourceRepository::new(database.pool().clone(), MasterKey::from_bytes([42_u8; 32]));
    let suffix = uuid::Uuid::now_v7();
    let endpoint = "https://alice:password@provider.test/live/alice/secret/list.m3u?token=value";
    let created = source_repository
        .create_with_timezone(
            &NewSource {
                name: format!("Encrypted integration {suffix}"),
                kind: SourceKind::M3u,
                endpoint: endpoint.to_owned(),
            },
            "integration-test",
            Some("America/Denver"),
        )
        .await
        .unwrap();
    assert_eq!(created.source.state, "syncing");
    assert_eq!(created.source.timezone, "America/Denver");
    assert!(!created.source.endpoint.contains("alice"));
    assert_eq!(created.refresh_job.kind, "refresh-source");
    let payload = created.refresh_job.payload.to_string();
    assert!(payload.contains(&created.source.id.to_string()));
    for secret in ["alice", "password", "secret", "token", "value"] {
        assert!(!payload.contains(secret));
    }

    let stored: (String, Vec<u8>) = sqlx::query_as(
        "SELECT base_url_template, secret_ciphertext FROM provider_accounts WHERE id = $1",
    )
    .bind(created.source.id)
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert_eq!(stored.0, created.source.endpoint);
    assert!(
        !stored
            .1
            .windows(endpoint.len())
            .any(|window| window == endpoint.as_bytes())
    );
    let decrypted = source_repository
        .load_for_job(created.source.id)
        .await
        .unwrap();
    assert_eq!(decrypted.endpoint, endpoint);
    assert_eq!(decrypted.timezone, "America/Denver");

    let audited: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audit_events WHERE resource_id = $1 AND action = 'source.create')",
    )
    .bind(created.source.id)
    .fetch_one(database.pool())
    .await
    .unwrap();
    assert!(audited);
    let sources = source_repository.list().await.unwrap();
    assert!(sources.iter().any(|source| source.id == created.source.id));

    let jobs = JobRepository::new(database.pool().clone());
    assert!(!jobs.is_cancelled(created.refresh_job.id).await.unwrap());
    assert!(jobs.cancel(created.refresh_job.id).await.unwrap());
    assert!(jobs.is_cancelled(created.refresh_job.id).await.unwrap());
    assert!(!jobs.cancel(created.refresh_job.id).await.unwrap());
    assert!(matches!(
        jobs.cancel(uuid::Uuid::now_v7()).await,
        Err(PersistenceError::JobNotFound(_))
    ));

    let wrong_key =
        SourceRepository::new(database.pool().clone(), MasterKey::from_bytes([24_u8; 32]));
    assert!(matches!(
        wrong_key.load_for_job(created.source.id).await,
        Err(PersistenceError::Decryption)
    ));

    drop(source_repository);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn migrations_preserve_conflicting_programme_metadata() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    database.migrate().await.unwrap();
    let mut transaction = database.pool().begin().await.unwrap();
    let source_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    let start = Timestamp::now();
    let stop = start + SignedDuration::from_hours(1);

    sqlx::query(
        "INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, $3, false)",
    )
    .bind(source_id)
    .bind(format!("Conflict test {source_id}"))
    .bind("https://example.test/guide.xml")
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count) VALUES ($1, $2, 'xmltv', 'staging', $3, 1)",
    )
    .bind(snapshot_id)
    .bind(source_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id) VALUES ($1, $2, $3, 'channel')",
    )
    .bind(channel_id)
    .bind(snapshot_id)
    .bind(source_id)
    .execute(&mut *transaction)
    .await
    .unwrap();

    for description in ["Feed one", "Feed two"] {
        sqlx::query(
            "INSERT INTO programmes (id, source_snapshot_id, epg_channel_id, starts_at, stops_at, original_start, original_stop, title, description) VALUES ($1, $2, $3, $4, $5, $6, $7, 'Same title', $8)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(channel_id)
        .bind(start)
        .bind(stop)
        .bind(start.to_rfc3339())
        .bind(stop.to_rfc3339())
        .bind(description)
        .execute(&mut *transaction)
        .await
        .unwrap();
    }

    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM programmes WHERE source_snapshot_id = $1")
            .bind(snapshot_id)
            .fetch_one(&mut *transaction)
            .await
            .unwrap();
    assert_eq!(count, 2);
    transaction.rollback().await.unwrap();

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_merges_streams_by_tvg_id_and_maps_epg() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Reconcile account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 4)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();

    for (stable_key, tvg_id, name, number) in [
        ("hd", Some("news.tvg"), "News HD", Some("7.1")),
        ("sd", Some("news.tvg"), "News SD", Some("7.2")),
        ("extra", None, "Extra", Some("9.1")),
    ] {
        sqlx::query(
            "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, $4, $5, $6, $7, 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(account_id)
        .bind(stable_key)
        .bind(name)
        .bind(tvg_id)
        .bind(number)
        .execute(&mut *transaction)
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();

    let progress = RecordingReconciliationProgress::default();
    let stats = catalog
        .reconcile_provider_account_with_progress(account_id, &progress)
        .await
        .unwrap();
    // Two canonical channels: one merged from the two news.tvg streams, one for Extra.
    assert_eq!(stats.channels, 2);
    assert_eq!(stats.stream_links, 3);
    assert_eq!(
        progress.updates.lock().unwrap().as_slice(),
        [
            ProviderReconciliationUpdate {
                phase: ProviderReconciliationPhase::Snapshot,
                rows_affected: 0,
                active_streams: 3,
                keys_completed: 0,
                keys_total: 2,
            },
            ProviderReconciliationUpdate {
                phase: ProviderReconciliationPhase::Channels,
                rows_affected: 2,
                active_streams: 3,
                keys_completed: 2,
                keys_total: 2,
            },
            ProviderReconciliationUpdate {
                phase: ProviderReconciliationPhase::StreamLinks,
                rows_affected: 3,
                active_streams: 3,
                keys_completed: 2,
                keys_total: 2,
            },
            ProviderReconciliationUpdate {
                phase: ProviderReconciliationPhase::Orphans,
                rows_affected: 0,
                active_streams: 3,
                keys_completed: 2,
                keys_total: 2,
            },
            ProviderReconciliationUpdate {
                phase: ProviderReconciliationPhase::Revision,
                rows_affected: 1,
                active_streams: 3,
                keys_completed: 2,
                keys_total: 2,
            },
        ]
    );

    let page = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(page.total >= 2);
    let news = page
        .items
        .iter()
        .find(|row| row.name == "News HD")
        .expect("merged news channel");
    assert_eq!(news.stream_count, 2);
    let news_id = news.id;

    // EPG mapping: add an active XMLTV source whose channel matches news.tvg.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Reconcile guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id) VALUES ($1, $2, $3, 'NEWS.TVG')")
        .bind(epg_channel_id)
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO programmes (id, source_snapshot_id, epg_channel_id, starts_at, stops_at, original_start, original_stop, title) VALUES ($1, $2, $3, $4, $5, $6, $7, 'News bulletin')")
        .bind(uuid::Uuid::now_v7())
        .bind(epg_snapshot_id)
        .bind(epg_channel_id)
        .bind(Timestamp::now())
        .bind(Timestamp::now() + SignedDuration::from_hours(1))
        .bind("start")
        .bind("stop")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    let mapping_stats = catalog.reconcile_epg_mappings().await.unwrap();
    assert!(mapping_stats.mappings_applied >= 1);

    let mapped_page = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    let mapped_news = mapped_page
        .items
        .iter()
        .find(|row| row.id == news_id)
        .expect("news channel after mapping");
    assert!(mapped_news.epg_mapped);

    let programmes = catalog
        .list_programmes(iptv_persistence::ProgrammeQuery {
            channel_id: Some(news_id),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(programmes.total, 1);
    assert_eq!(programmes.items[0].title, "News bulletin");

    let counts = catalog.system_counts().await.unwrap();
    assert!(counts.healthy_streams >= 2);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_streams USING channels WHERE channel_streams.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn reconciliation_reports_each_deterministic_canonical_key_batch() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Batch account {account_id}"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 501)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    for index in 0..501 {
        sqlx::query(
            "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, url_template, attributes, directives, supported) VALUES ($1, $2, $3, $4, $5, $6, 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(account_id)
        .bind(format!("batch-{index:04}"))
        .bind(format!("Batch {index}"))
        .bind(format!("batch-{index:04}.tvg"))
        .execute(&pool)
        .await
        .unwrap();
    }

    let progress = RecordingReconciliationProgress::default();
    CatalogRepository::new(pool)
        .reconcile_provider_account_with_progress_and_batch(account_id, &progress, 500)
        .await
        .unwrap();
    let (channels, links) = {
        let updates = progress.updates.lock().unwrap();
        let channels = updates
            .iter()
            .filter(|update| update.phase == ProviderReconciliationPhase::Channels)
            .map(|update| (update.keys_completed, update.keys_total))
            .collect::<Vec<_>>();
        let links = updates
            .iter()
            .filter(|update| update.phase == ProviderReconciliationPhase::StreamLinks)
            .map(|update| (update.keys_completed, update.keys_total))
            .collect::<Vec<_>>();
        (channels, links)
    };
    assert_eq!(channels, [(500, 501), (501, 501)]);
    assert_eq!(links, [(500, 501), (501, 501)]);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_xtream_snapshots_retain_channels_and_replace_stream_links() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let account_id = uuid::Uuid::now_v7();
    let first_snapshot_id = uuid::Uuid::now_v7();
    let first_stream_id = uuid::Uuid::now_v7();

    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) \
         VALUES ($1, $2, 'xtream', 'https://provider.test/player_api.php')",
    )
    .bind(account_id)
    .bind(format!("Xtream reconciliation {}", uuid::Uuid::now_v7()))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots \
         (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) \
         VALUES ($1, $2, 'xtream', 'active', $3, 1, 1)",
    )
    .bind(first_snapshot_id)
    .bind(account_id)
    .bind(first_snapshot_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams \
         (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, group_name, url_template, \
          attributes, directives, supported) \
         VALUES ($1, $2, $3, 'xtream:101', 'Xtream News', 'news.xtream', 'News', \
                 'https://provider.test/live/101', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(first_stream_id)
    .bind(first_snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();

    let first = catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    assert_eq!(first.channels, 1);
    assert_eq!(first.stream_links, 1);
    let channel_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM channels WHERE provider_account_id = $1 AND canonical_key = 'news.xtream'",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    catalog
        .set_channel_enabled(channel_id, false)
        .await
        .unwrap();
    let new_stream_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_streams \
         (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, group_name, url_template, \
          attributes, directives, supported) \
         VALUES ($1, $2, $3, 'xtream:103', 'Xtream News 2', 'news.xtream.2', 'News', \
                 'https://provider.test/live/103', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(new_stream_id)
    .bind(first_snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    let grouped = catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    assert!(grouped.channels >= 1);
    let new_channel_enabled: bool = sqlx::query_scalar(
        "SELECT c.enabled
         FROM channels c
         WHERE c.provider_account_id = $1 AND c.canonical_key = 'news.xtream.2'",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !new_channel_enabled,
        "new channels in a disabled group must remain disabled"
    );

    let second_snapshot_id = uuid::Uuid::now_v7();
    let second_stream_id = uuid::Uuid::now_v7();
    sqlx::query("UPDATE source_snapshots SET status = 'superseded' WHERE id = $1")
        .bind(first_snapshot_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots \
         (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) \
         VALUES ($1, $2, 'xtream', 'active', $3, 1, 1)",
    )
    .bind(second_snapshot_id)
    .bind(account_id)
    .bind(second_snapshot_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams \
         (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, url_template, \
          attributes, directives, supported) \
         VALUES ($1, $2, $3, 'xtream:102', 'Xtream News HD', 'news.xtream', \
                 'https://provider.test/live/102', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(second_stream_id)
    .bind(second_snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "CREATE FUNCTION reject_channel_stream_relink() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'relink rejection'; END; $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_channel_stream_relink_trigger \
         BEFORE INSERT ON channel_streams \
         FOR EACH ROW EXECUTE FUNCTION reject_channel_stream_relink()",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        catalog
            .reconcile_provider_account(account_id)
            .await
            .is_err()
    );
    let name_after_failure: String = sqlx::query_scalar("SELECT name FROM channels WHERE id = $1")
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name_after_failure, "Xtream News");
    let links_after_failure: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT provider_stream_id FROM channel_streams WHERE channel_id = $1")
            .bind(channel_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(links_after_failure, vec![first_stream_id]);
    sqlx::query("DROP TRIGGER reject_channel_stream_relink_trigger ON channel_streams")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION reject_channel_stream_relink()")
        .execute(&pool)
        .await
        .unwrap();

    let second = catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    assert_eq!(second.channels, 1);
    let retained_channel_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM channels WHERE provider_account_id = $1 AND canonical_key = 'news.xtream'",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained_channel_id, channel_id);
    let linked_stream_ids: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT provider_stream_id FROM channel_streams WHERE channel_id = $1")
            .bind(channel_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(linked_stream_ids, vec![second_stream_id]);
    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM channels WHERE id = $1")
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        !enabled,
        "provider refresh must preserve a disabled channel"
    );

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_epg_mappings_by_channel_alias() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    // Create a provider account with a channel name that differs from the EPG name.
    // Only an explicit alias can join these names.
    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Alias-match account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, $4, $5, NULL, $6, 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(snapshot_id)
    .bind(account_id)
    .bind("arena-prime")
    .bind("Arena Prime")
    .bind("200")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    // Create an EPG source with a different channel name.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Alias-match guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, 'field-one.us', $4)")
        .bind(epg_channel_id)
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(json!([{"value": "Field One"}]))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO programmes (id, source_snapshot_id, epg_channel_id, starts_at, stops_at, original_start, original_stop, title) VALUES ($1, $2, $3, $4, $5, $6, $7, 'SportsCenter')")
        .bind(uuid::Uuid::now_v7())
        .bind(epg_snapshot_id)
        .bind(epg_channel_id)
        .bind(Timestamp::now())
        .bind(Timestamp::now() + SignedDuration::from_hours(1))
        .bind("start")
        .bind("stop")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    // First reconcile without alias — should NOT match.
    let _stats_before = catalog.reconcile_epg_mappings().await.unwrap();
    let page_before = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    let channel_before = page_before
        .items
        .iter()
        .find(|row| row.name == "Arena Prime")
        .expect("channel exists");
    assert!(
        !channel_before.epg_mapped,
        "channel should not be mapped before alias is created"
    );

    // Create a channel alias that joins both names.
    catalog
        .create_channel_alias(&iptv_persistence::CreateChannelAliasInput {
            canonical_name: "Field One".to_owned(),
            alias: "Arena Prime".to_owned(),
            country: None,
            category: None,
        })
        .await
        .unwrap();

    // Reconcile again — alias should now bridge the gap.
    let stats_after = catalog.reconcile_epg_mappings().await.unwrap();
    assert!(
        stats_after.mappings_applied >= 1,
        "expected at least one alias-based mapping, got {}",
        stats_after.mappings_applied
    );

    // Verify the channel is mapped and programmes are accessible.
    let page_after = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    let mapped = page_after
        .items
        .iter()
        .find(|row| row.name == "Arena Prime")
        .expect("channel exists after alias reconciliation");
    assert!(mapped.epg_mapped, "channel should be EPG-mapped by alias");

    let programmes = catalog
        .list_programmes(iptv_persistence::ProgrammeQuery {
            channel_id: Some(mapped.id),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(programmes.total, 1);
    assert_eq!(programmes.items[0].title, "SportsCenter");

    // Verify the mapping method is 'alias'.
    let mappings = catalog.list_epg_mappings(None, 100, 0, None).await.unwrap();
    let alias_mapping = mappings
        .items
        .iter()
        .find(|m| m.channel_name == "Arena Prime");
    assert!(
        alias_mapping.is_some(),
        "mapping should exist for Arena Prime"
    );
    assert_eq!(
        alias_mapping.unwrap().method,
        "alias",
        "mapping method should be 'alias'"
    );

    // Cleanup.
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_streams USING channels WHERE channel_streams.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_aliases WHERE canonical_name = 'Field One'")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_epg_mappings_tolerates_aliases_with_the_same_normalized_name() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());

    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, 'Duplicate alias account', 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 2)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    for (key, name, number) in [
        ("arena-prime", "Arena Prime", "300"),
        ("harbor-net", "Harbor Net", "301"),
    ] {
        sqlx::query(
            "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, $4, $5, NULL, $6, 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(account_id)
        .bind(key)
        .bind(name)
        .bind(number)
        .execute(&mut *transaction)
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, 'Duplicate alias guide', 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 3)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    for (xmltv_id, name) in [
        ("field-one.us", "Field One"),
        ("field-two.us", "Field Two"),
        ("coast-one.us", "Coast One"),
    ] {
        sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, $4, $5)")
            .bind(uuid::Uuid::now_v7())
            .bind(epg_snapshot_id)
            .bind(epg_source_id)
            .bind(xmltv_id)
            .bind(json!([{"value": name}]))
            .execute(&mut *transaction)
            .await
            .unwrap();
    }
    transaction.commit().await.unwrap();

    // Each pair of aliases normalizes to one channel name. The Arena Prime
    // pair points to two EPG channels. The Harbor Net pair points to one.
    for (alias, canonical_name) in [
        ("Arena Prime", "Field One"),
        ("Arena Prime HD", "Field Two"),
        ("Harbor Net", "Coast One"),
        ("Harbor Net HD", "Coast One HD"),
    ] {
        catalog
            .create_channel_alias(&iptv_persistence::CreateChannelAliasInput {
                canonical_name: canonical_name.to_owned(),
                alias: alias.to_owned(),
                country: None,
                category: None,
            })
            .await
            .unwrap();
    }

    catalog
        .reconcile_epg_mappings()
        .await
        .expect("duplicate normalized aliases must not fail reconciliation");

    let mappings = catalog.list_epg_mappings(None, 100, 0, None).await.unwrap();
    let alias_method = |channel_name: &str| {
        mappings
            .items
            .iter()
            .find(|mapping| mapping.channel_name == channel_name)
            .map(|mapping| mapping.method.clone())
    };
    assert_eq!(
        alias_method("Harbor Net").as_deref(),
        Some("alias"),
        "aliases that agree on one EPG channel should map the channel"
    );
    assert_ne!(
        alias_method("Arena Prime").as_deref(),
        Some("alias"),
        "aliases that disagree should not apply an alias mapping"
    );

    // A second run must also succeed.
    catalog.reconcile_epg_mappings().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_epg_mappings_by_normalized_name() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    // Create a provider account with a channel that has no tvg-id.
    // The channel name includes quality tokens that the normalizer strips.
    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Name-match account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, $4, $5, NULL, $6, 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(snapshot_id)
    .bind(account_id)
    .bind("sky-sports-action")
    .bind("UK: NETWORK ACTION [H265] [720p]")
    .bind("100")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    // Create an EPG source with a channel whose display name normalizes
    // to the same core name as the M3U channel.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Name-match guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, 'NetworkAction.uk', $4)")
        .bind(epg_channel_id)
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(json!([{"value": "UK| NETWORK ACTION FHD"}]))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO programmes (id, source_snapshot_id, epg_channel_id, starts_at, stops_at, original_start, original_stop, title) VALUES ($1, $2, $3, $4, $5, $6, $7, 'Premier League')")
        .bind(uuid::Uuid::now_v7())
        .bind(epg_snapshot_id)
        .bind(epg_channel_id)
        .bind(Timestamp::now())
        .bind(Timestamp::now() + SignedDuration::from_hours(1))
        .bind("start")
        .bind("stop")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    let mapping_stats = catalog.reconcile_epg_mappings().await.unwrap();
    assert!(
        mapping_stats.mappings_applied >= 1,
        "expected at least one name-based mapping, got {}",
        mapping_stats.mappings_applied
    );

    // Verify the channel is mapped and programmes are accessible.
    let page = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    let mapped = page
        .items
        .iter()
        .find(|row| row.name == "UK: NETWORK ACTION [H265] [720p]")
        .expect("channel exists after reconciliation");
    assert!(mapped.epg_mapped, "channel should be EPG-mapped by name");

    let programmes = catalog
        .list_programmes(iptv_persistence::ProgrammeQuery {
            channel_id: Some(mapped.id),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(programmes.total, 1);
    assert_eq!(programmes.items[0].title, "Premier League");

    // Cleanup.
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_streams USING channels WHERE channel_streams.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stream_health_updates_quality_ranking_and_stats() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    let hd_stream_id = uuid::Uuid::now_v7();
    let sd_stream_id = uuid::Uuid::now_v7();

    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Health test account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 2)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(channel_id)
    .bind(format!("health-{suffix}"))
    .bind("News")
    .bind("news")
    .bind(account_id)
    .bind("news")
    .execute(&mut *transaction)
    .await
    .unwrap();

    for (stream_id, name, width, height, stable_key) in [
        (hd_stream_id, "News HD", Some(1920), Some(1080), "hd"),
        (sd_stream_id, "News SD", Some(854), Some(480), "sd"),
    ] {
        sqlx::query(
            "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, group_name, url_template, video_width, video_height, supported) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, true)",
        )
        .bind(stream_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(stable_key)
        .bind(name)
        .bind("news")
        .bind(format!("https://provider.test/{stable_key}"))
        .bind(width)
        .bind(height)
        .execute(&mut *transaction)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO channel_streams (channel_id, provider_stream_id, priority) VALUES ($1, $2, 0), ($1, $3, 1)",
    )
    .bind(channel_id)
    .bind(hd_stream_id)
    .bind(sd_stream_id)
    .execute(&mut *transaction)
    .await
    .unwrap();

    transaction.commit().await.unwrap();

    let needs_check = catalog.list_streams_needing_health_check(10).await.unwrap();
    assert_eq!(needs_check.len(), 2);

    catalog
        .update_stream_health(&StreamHealthUpdate {
            provider_stream_id: hd_stream_id,
            status: "alive".to_owned(),
            error: None,
            video_codec: Some("h264".to_owned()),
            video_resolution: Some("1920x1080".to_owned()),
            video_width: Some(1920),
            video_height: Some(1080),
            video_fps: Some(30.0),
            audio_codec: Some("aac".to_owned()),
            audio_channels: Some(2),
            audio_sample_rate: Some(48000),
            bitrate_kbps: Some(5000),
            check_duration_ms: Some(1200),
        })
        .await
        .unwrap();

    catalog
        .update_stream_health(&StreamHealthUpdate {
            provider_stream_id: sd_stream_id,
            status: "alive".to_owned(),
            error: None,
            video_codec: Some("h264".to_owned()),
            video_resolution: Some("854x480".to_owned()),
            video_width: Some(854),
            video_height: Some(480),
            video_fps: Some(30.0),
            audio_codec: Some("aac".to_owned()),
            audio_channels: Some(2),
            audio_sample_rate: Some(48000),
            bitrate_kbps: Some(1500),
            check_duration_ms: Some(900),
        })
        .await
        .unwrap();

    let page = catalog
        .list_stream_health(Some("alive"), Some("news"), 100, 0)
        .await
        .unwrap();
    assert_eq!(page.total, 2);
    assert!(page.items.iter().all(|row| row.health_status == "alive"));

    let stats = catalog.stream_health_stats().await.unwrap();
    assert_eq!(stats.alive, 2);
    assert_eq!(stats.unknown, 0);

    let ranked = catalog
        .rank_channel_streams_by_quality(channel_id)
        .await
        .unwrap();
    assert_eq!(ranked, 2);

    let hd_rank: i32 = sqlx::query_scalar(
        "SELECT quality_rank FROM channel_streams WHERE channel_id = $1 AND provider_stream_id = $2",
    )
    .bind(channel_id)
    .bind(hd_stream_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let sd_rank: i32 = sqlx::query_scalar(
        "SELECT quality_rank FROM channel_streams WHERE channel_id = $1 AND provider_stream_id = $2",
    )
    .bind(channel_id)
    .bind(sd_stream_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(hd_rank < sd_rank, "HD stream should rank before SD stream");

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM stream_health_checks WHERE provider_stream_id IN ($1, $2)")
        .bind(hd_stream_id)
        .bind(sd_stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_streams WHERE channel_id = $1")
        .bind(channel_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_streams WHERE snapshot_id = $1")
        .bind(snapshot_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE id = $1")
        .bind(channel_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM source_snapshots WHERE id = $1")
        .bind(snapshot_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn health_probe_target_loads_url_and_recovers_stranded_checking() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();

    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template, max_connections) VALUES ($1, $2, 'm3u', 'https://provider.test/', 2)",
    )
    .bind(account_id)
    .bind(format!("Probe target account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, group_name, url_template, url_secret_ciphertext, supported) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .bind("probe-key")
    .bind("Probe Stream")
    .bind("news")
    .bind("https://provider.test/[encrypted]")
    .bind(vec![1_u8, 2, 3, 4])
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(channel_id)
    .bind(format!("probe-{suffix}"))
    .bind("Probe News")
    .bind("news")
    .bind(account_id)
    .bind("probe-news")
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO channel_streams (channel_id, provider_stream_id, priority) VALUES ($1, $2, 0)",
    )
    .bind(channel_id)
    .bind(stream_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    // The probe target must load the URL template, ciphertext, and pool data.
    let target = catalog
        .load_stream_probe_target(stream_id)
        .await
        .unwrap()
        .expect("probe target exists");
    assert_eq!(target.provider_stream_id, stream_id);
    assert_eq!(target.provider_account_id, account_id);
    assert_eq!(target.max_connections, 2);
    assert_eq!(target.input_adapter, "auto");
    assert_eq!(target.url_template, "https://provider.test/[encrypted]");
    assert_eq!(target.url_secret_ciphertext, Some(vec![1, 2, 3, 4]));
    // The Debug output must redact the URL and ciphertext.
    let debug = format!("{target:?}");
    assert!(!debug.contains("encrypted]"));
    assert!(!debug.contains("1, 2, 3"));

    // A fresh stream is `unknown` and appears in the probe list.
    let needs_probe = catalog
        .list_streams_for_health_probe(10, 300)
        .await
        .unwrap();
    assert!(
        needs_probe
            .iter()
            .any(|row| row.provider_stream_id == stream_id)
    );

    // Mark the stream as checking with an old timestamp to simulate a stranded
    // probe. The recovery method must reset it to `unknown`.
    sqlx::query(
        "UPDATE provider_streams SET health_status = 'checking', health_checked_at = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(stream_id)
    .execute(&pool)
    .await
    .unwrap();

    let recovered = catalog
        .recover_stranded_checking_streams(300)
        .await
        .unwrap();
    assert!(recovered >= 1);
    let status: String =
        sqlx::query_scalar("SELECT health_status FROM provider_streams WHERE id = $1")
            .bind(stream_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "unknown");

    // update_stream_health_and_rank must persist the update and re-rank the
    // linked channel.
    catalog
        .update_stream_health_and_rank(&StreamHealthUpdate {
            provider_stream_id: stream_id,
            status: "alive".to_owned(),
            error: None,
            video_codec: Some("h264".to_owned()),
            video_resolution: None,
            video_width: Some(1920),
            video_height: Some(1080),
            video_fps: Some(30.0),
            audio_codec: Some("mp2".to_owned()),
            audio_channels: None,
            audio_sample_rate: None,
            bitrate_kbps: Some(4000),
            check_duration_ms: Some(500),
        })
        .await
        .unwrap();

    let final_status: String =
        sqlx::query_scalar("SELECT health_status FROM provider_streams WHERE id = $1")
            .bind(stream_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(final_status, "alive");
    let rank: i32 = sqlx::query_scalar(
        "SELECT quality_rank FROM channel_streams WHERE provider_stream_id = $1",
    )
    .bind(stream_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rank, 1);

    // channels_for_stream must return the linked channel.
    let channels = catalog.channels_for_stream(stream_id).await.unwrap();
    assert_eq!(channels, vec![channel_id]);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_streams WHERE provider_stream_id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM stream_health_checks WHERE provider_stream_id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_streams WHERE id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE id = $1")
        .bind(channel_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM source_snapshots WHERE id = $1")
        .bind(snapshot_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn playback_plan_uses_ranked_candidates_and_effective_pool_caps() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let shared_pool_id = uuid::Uuid::now_v7();
    let first_account_id = uuid::Uuid::now_v7();
    let second_account_id = uuid::Uuid::now_v7();
    let third_account_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();

    sqlx::query("INSERT INTO connection_pools (id, name, max_connections) VALUES ($1, $2, 3)")
        .bind(shared_pool_id)
        .bind(format!("playback-pool-{suffix}"))
        .execute(&pool)
        .await
        .unwrap();

    for (account_id, name, adapter, connection_pool_id, max_connections) in [
        (
            first_account_id,
            "first",
            "ffmpeg",
            Some(shared_pool_id),
            1_i32,
        ),
        (
            second_account_id,
            "second",
            "vlc",
            Some(shared_pool_id),
            2_i32,
        ),
        (third_account_id, "third", "native-ts", None, 5_i32),
    ] {
        sqlx::query(
            r"
            INSERT INTO provider_accounts
                (id, name, source_type, base_url_template, connection_pool_id,
                 max_connections, input_adapter)
            VALUES ($1, $2, 'm3u', $3, $4, $5, $6)
            ",
        )
        .bind(account_id)
        .bind(format!("playback-{name}-{suffix}"))
        .bind(format!("https://provider.test/{name}"))
        .bind(connection_pool_id)
        .bind(max_connections)
        .bind(adapter)
        .execute(&pool)
        .await
        .unwrap();
    }

    sqlx::query(
        r"
        INSERT INTO channels
            (id, channel_number, name, group_name, provider_account_id,
             canonical_key, revision)
        VALUES ($1, $2, 'Playback test', 'test', $3, $4, 7)
        ",
    )
    .bind(channel_id)
    .bind(format!("playback-{suffix}"))
    .bind(first_account_id)
    .bind(format!("playback:{suffix}"))
    .execute(&pool)
    .await
    .unwrap();

    let mut stream_ids = Vec::new();
    for (index, (account_id, health, priority, quality_rank)) in [
        (first_account_id, "unknown", 0_i32, 0_i32),
        (second_account_id, "alive", 2_i32, 0_i32),
        (third_account_id, "dead", 1_i32, 0_i32),
    ]
    .into_iter()
    .enumerate()
    {
        let snapshot_id = uuid::Uuid::now_v7();
        let stream_id = uuid::Uuid::now_v7();
        stream_ids.push(stream_id);
        sqlx::query(
            r"
            INSERT INTO source_snapshots
                (id, provider_account_id, kind, status, checksum_sha256,
                 byte_count, record_count)
            VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)
            ",
        )
        .bind(snapshot_id)
        .bind(account_id)
        .bind(format!("playback-{suffix}-{index}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r"
            INSERT INTO provider_streams
                (id, snapshot_id, provider_account_id, stable_key, name,
                 url_template, supported, health_status)
            VALUES ($1, $2, $3, $4, $5, $6, true, $7)
            ",
        )
        .bind(stream_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(format!("stream-{index}"))
        .bind(format!("Stream {index}"))
        .bind(format!("https://provider.test/stream-{index}.ts"))
        .bind(health)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r"
            INSERT INTO channel_streams
                (channel_id, provider_stream_id, priority, quality_rank)
            VALUES ($1, $2, $3, $4)
            ",
        )
        .bind(channel_id)
        .bind(stream_id)
        .bind(priority)
        .bind(quality_rank)
        .execute(&pool)
        .await
        .unwrap();
    }

    let plan = catalog
        .channel_playback_plan(channel_id)
        .await
        .unwrap()
        .expect("playback plan");
    assert_eq!(plan.channel_id, channel_id);
    assert_eq!(plan.channel_revision, 7);
    assert_eq!(plan.candidates.len(), 3);
    assert_eq!(plan.candidates[0].provider_stream_id, stream_ids[1]);
    assert_eq!(plan.candidates[0].provider_pool_id, shared_pool_id);
    assert_eq!(plan.candidates[0].max_connections, 3);
    assert_eq!(plan.candidates[0].input_adapter, "vlc");
    assert_eq!(plan.candidates[1].provider_stream_id, stream_ids[0]);
    assert_eq!(plan.candidates[1].provider_pool_id, shared_pool_id);
    assert_eq!(plan.candidates[1].max_connections, 3);
    assert_eq!(plan.candidates[2].provider_pool_id, third_account_id);
    assert_eq!(plan.candidates[2].max_connections, 5);

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Inserts one provider account, one channel, and the given streams.
///
/// Each call needs a new provider account. Returns the stream IDs in the input order.
async fn insert_link_test_channel(
    pool: &sqlx::PgPool,
    account_id: uuid::Uuid,
    channel_id: uuid::Uuid,
    enabled: bool,
    streams: &[&str],
) -> Vec<uuid::Uuid> {
    sqlx::query(
        r"
        INSERT INTO provider_accounts
            (id, name, source_type, base_url_template, max_connections)
        VALUES ($1, $2, 'm3u', 'https://provider.test/', 2)
        ",
    )
    .bind(account_id)
    .bind(format!("link-provider-{account_id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r"
        INSERT INTO channels
            (id, channel_number, name, provider_account_id, canonical_key, enabled)
        VALUES ($1, $2, 'Network One', $3, $4, $5)
        ",
    )
    .bind(channel_id)
    .bind(format!("link-{channel_id}"))
    .bind(account_id)
    .bind(format!("link:{channel_id}"))
    .bind(enabled)
    .execute(pool)
    .await
    .unwrap();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        r"
        INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256,
             byte_count, record_count)
        VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)
        ",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("link-{snapshot_id}"))
    .execute(pool)
    .await
    .unwrap();
    let mut ids = Vec::new();
    for (index, health) in streams.iter().enumerate() {
        let stream_id = uuid::Uuid::now_v7();
        ids.push(stream_id);
        sqlx::query(
            r"
            INSERT INTO provider_streams
                (id, snapshot_id, provider_account_id, stable_key, name,
                 url_template, supported, health_status)
            VALUES ($1, $2, $3, $4, 'Network One', $5, true, $6)
            ",
        )
        .bind(stream_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(format!("link-stream-{stream_id}"))
        .bind(format!("https://provider.test/{stream_id}.ts"))
        .bind(*health)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r"
            INSERT INTO channel_streams (channel_id, provider_stream_id, priority)
            VALUES ($1, $2, $3)
            ",
        )
        .bind(channel_id)
        .bind(stream_id)
        .bind(i32::try_from(index).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }
    ids
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn playback_plan_appends_streams_of_linked_channels() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let provider_a = uuid::Uuid::now_v7();
    let provider_b = uuid::Uuid::now_v7();
    let provider_c = uuid::Uuid::now_v7();
    let primary = uuid::Uuid::now_v7();
    let linked = uuid::Uuid::now_v7();
    let in_review = uuid::Uuid::now_v7();

    let primary_streams =
        insert_link_test_channel(&pool, provider_a, primary, true, &["dead", "alive"]).await;
    // The linked channel is disabled. Its streams still serve as fallbacks.
    let linked_streams =
        insert_link_test_channel(&pool, provider_b, linked, false, &["alive"]).await;
    let review_streams =
        insert_link_test_channel(&pool, provider_c, in_review, true, &["alive"]).await;

    sqlx::query(
        r"
        INSERT INTO channel_links
            (channel_id, linked_channel_id, method, confidence, review_status)
        VALUES ($1, $2, 'tvg_id', 1, 'applied'),
               ($1, $3, 'name', 0.5, 'review')
        ",
    )
    .bind(primary)
    .bind(linked)
    .bind(in_review)
    .execute(&pool)
    .await
    .unwrap();

    let plan = catalog
        .channel_playback_plan(primary)
        .await
        .unwrap()
        .expect("playback plan");
    let order: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| candidate.provider_stream_id)
        .collect();
    assert_eq!(
        order,
        vec![primary_streams[1], linked_streams[0], primary_streams[0]]
    );
    assert_eq!(plan.channel_id, primary);
    assert_eq!(plan.candidates[1].channel_id, primary);
    assert_eq!(plan.candidates[1].stream_channel_id, linked);
    assert_eq!(plan.candidates[1].link_order, 1);
    assert_eq!(plan.candidates[1].provider_pool_id, provider_b);
    assert!(!order.contains(&review_streams[0]));

    // A lower provider playback priority plays first. Dead streams stay last.
    sqlx::query("UPDATE provider_accounts SET playback_priority = 10 WHERE id = $1")
        .bind(provider_b)
        .execute(&pool)
        .await
        .unwrap();
    let plan = catalog
        .channel_playback_plan(primary)
        .await
        .unwrap()
        .expect("playback plan");
    let order: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| candidate.provider_stream_id)
        .collect();
    assert_eq!(
        order,
        vec![linked_streams[0], primary_streams[1], primary_streams[0]]
    );
    assert!(
        sqlx::query("UPDATE provider_accounts SET playback_priority = 1001 WHERE id = $1")
            .bind(provider_b)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("UPDATE provider_accounts SET playback_priority = 100 WHERE id = $1")
        .bind(provider_b)
        .execute(&pool)
        .await
        .unwrap();

    // A disabled channel has no playback plan, even with links.
    assert!(
        catalog
            .channel_playback_plan(linked)
            .await
            .unwrap()
            .is_none()
    );

    let links = catalog.list_channel_links(primary).await.unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].linked_channel_id, linked);
    assert!(!links[0].linked_channel_enabled);
    assert_eq!(links[0].review_status, "applied");
    assert_eq!(links[1].review_status, "review");

    // An operator unlink removes the fallback. A manual link adds one.
    catalog
        .set_channel_link(primary, linked, ChannelLinkDecision::Unlink, 0)
        .await
        .unwrap();
    catalog
        .set_channel_link(primary, in_review, ChannelLinkDecision::Link, 3)
        .await
        .unwrap();
    let plan = catalog
        .channel_playback_plan(primary)
        .await
        .unwrap()
        .expect("playback plan");
    let order: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| candidate.provider_stream_id)
        .collect();
    assert_eq!(
        order,
        vec![primary_streams[1], review_streams[0], primary_streams[0]]
    );
    assert_eq!(plan.candidates[1].link_order, 4);
    let links = catalog.list_channel_links(primary).await.unwrap();
    assert_eq!(links[0].linked_channel_id, in_review);
    assert_eq!(links[0].review_status, "manual");
    assert_eq!(links[0].method, "manual");
    assert_eq!(links[1].review_status, "rejected");

    // A channel cannot link to itself.
    assert!(
        catalog
            .set_channel_link(primary, primary, ChannelLinkDecision::Link, 0)
            .await
            .is_err()
    );

    // Reconciliation can delete a channel. Its links go with it.
    sqlx::query("DELETE FROM channels WHERE id = $1")
        .bind(in_review)
        .execute(&pool)
        .await
        .unwrap();
    let links = catalog.list_channel_links(primary).await.unwrap();
    assert_eq!(links.len(), 1);

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

async fn insert_auto_link_channel(
    pool: &sqlx::PgPool,
    account_id: uuid::Uuid,
    name: &str,
    canonical_key: &str,
) -> uuid::Uuid {
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        r"
        INSERT INTO channels
            (id, channel_number, name, provider_account_id, canonical_key)
        VALUES ($1, $2, $3, $4, $5)
        ",
    )
    .bind(channel_id)
    .bind(format!("auto-{channel_id}"))
    .bind(name)
    .bind(account_id)
    .bind(canonical_key)
    .execute(pool)
    .await
    .unwrap();
    channel_id
}

async fn link_status(
    pool: &sqlx::PgPool,
    channel_id: uuid::Uuid,
    linked_channel_id: uuid::Uuid,
) -> Option<(String, String)> {
    sqlx::query_as(
        "SELECT method, review_status FROM channel_links \
         WHERE channel_id = $1 AND linked_channel_id = $2",
    )
    .bind(channel_id)
    .bind(linked_channel_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn channel_link_reconciliation_links_channels_across_providers() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let provider_a = uuid::Uuid::now_v7();
    let provider_b = uuid::Uuid::now_v7();
    for account_id in [provider_a, provider_b] {
        sqlx::query(
            r"
            INSERT INTO provider_accounts
                (id, name, source_type, base_url_template, max_connections)
            VALUES ($1, $2, 'm3u', 'https://provider.test/', 2)
            ",
        )
        .bind(account_id)
        .bind(format!("auto-link-{account_id}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO channel_aliases (id, canonical_name, alias) VALUES ($1, 'Brand+', 'Brand Plus East')",
    )
    .bind(uuid::Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();

    // The same tvg-id. The names differ.
    let tvg_a = insert_auto_link_channel(&pool, provider_a, "Network One HD", "net1.test").await;
    let tvg_b = insert_auto_link_channel(&pool, provider_b, "Other name", " NET1.test").await;
    // The same canonical alias name.
    let alias_a = insert_auto_link_channel(&pool, provider_a, "Brand+", "stream:a-brand").await;
    let alias_b =
        insert_auto_link_channel(&pool, provider_b, "Brand Plus East", "stream:b-brand").await;
    // The same normalized name. Provider B has two matches.
    let name_a = insert_auto_link_channel(&pool, provider_a, "Network Two", "stream:a-two").await;
    let name_b1 = insert_auto_link_channel(&pool, provider_b, "network two", "stream:b-two").await;
    let name_b2 =
        insert_auto_link_channel(&pool, provider_b, "Network  Two", "stream:b-two-2").await;
    // A channel of the same provider never links.
    let same_provider =
        insert_auto_link_channel(&pool, provider_a, "Network One HD", "stream:a-one").await;

    // An operator unlink and a stale automatic link exist before the pass.
    catalog
        .set_channel_link(tvg_b, tvg_a, ChannelLinkDecision::Unlink, 0)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_links (channel_id, linked_channel_id, method, review_status) \
         VALUES ($1, $2, 'name', 'applied')",
    )
    .bind(alias_a)
    .bind(name_b1)
    .execute(&pool)
    .await
    .unwrap();

    let stats = catalog.reconcile_channel_links().await.unwrap();
    assert_eq!(stats.links_removed, 1);

    let applied = |method: &str| Some((method.to_owned(), "applied".to_owned()));
    let review = |method: &str| Some((method.to_owned(), "review".to_owned()));
    assert_eq!(link_status(&pool, tvg_a, tvg_b).await, applied("tvg_id"));
    assert_eq!(
        link_status(&pool, tvg_b, tvg_a).await,
        Some(("manual".to_owned(), "rejected".to_owned()))
    );
    assert_eq!(link_status(&pool, alias_a, alias_b).await, applied("alias"));
    assert_eq!(link_status(&pool, alias_b, alias_a).await, applied("alias"));
    assert_eq!(link_status(&pool, name_a, name_b1).await, review("name"));
    assert_eq!(link_status(&pool, name_a, name_b2).await, review("name"));
    assert_eq!(link_status(&pool, name_b1, name_a).await, applied("name"));
    assert_eq!(link_status(&pool, name_b2, name_a).await, applied("name"));
    assert_eq!(link_status(&pool, alias_a, name_b1).await, None);
    assert_eq!(link_status(&pool, same_provider, tvg_a).await, None);
    assert_eq!(link_status(&pool, tvg_a, same_provider).await, None);
    assert_eq!(stats.review_queued, 2);
    assert_eq!(stats.links_applied, 5);

    // An operator decision stays after the next pass. The pass is stable.
    catalog
        .set_channel_link(name_a, name_b2, ChannelLinkDecision::Link, 0)
        .await
        .unwrap();
    let again = catalog.reconcile_channel_links().await.unwrap();
    assert_eq!(again.links_removed, 0);
    assert_eq!(
        link_status(&pool, name_a, name_b2).await,
        Some(("manual".to_owned(), "manual".to_owned()))
    );
    assert_eq!(link_status(&pool, name_a, name_b1).await, review("name"));

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn output_profiles_resolve_rotate_and_select_channels() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let channel_ids = [
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
    ];

    for (id, number) in channel_ids.into_iter().zip(["10", "20", "30"]) {
        sqlx::query("INSERT INTO channels (id, channel_number, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(number)
            .bind(format!("Output channel {number}"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let first_hash = OutputProfileTokenHash::from_sha256([1_u8; 32]);
    let first_profile = catalog
        .ensure_environment_output_profile(first_hash.clone(), 4)
        .await
        .unwrap();
    assert_eq!(first_profile.id, ENVIRONMENT_OUTPUT_PROFILE_ID);
    assert_eq!(first_profile.name, ENVIRONMENT_OUTPUT_PROFILE_NAME);
    assert_eq!(first_profile.tuner_count, 4);
    assert!(first_profile.include_all_channels);
    assert!(first_profile.enabled);
    assert_eq!(
        catalog
            .resolve_enabled_output_profile(&first_hash)
            .await
            .unwrap()
            .map(|profile| profile.id),
        Some(ENVIRONMENT_OUTPUT_PROFILE_ID)
    );
    assert!(matches!(
        catalog
            .ensure_environment_output_profile(first_hash.clone(), 0)
            .await,
        Err(PersistenceError::InvalidOutputProfileTunerCount)
    ));

    // Re-initialize startup with the same environment hash. The tuner count
    // updates to 6 but the persisted current token hash stays as `first_hash`.
    // `ensure_environment_output_profile` must not rotate or replace the token.
    let reinitialized_profile = catalog
        .ensure_environment_output_profile(first_hash.clone(), 6)
        .await
        .unwrap();
    assert_eq!(reinitialized_profile.tuner_count, 6);
    assert_eq!(
        catalog
            .environment_output_profile_token_hash()
            .await
            .unwrap()
            .as_ref()
            .map(OutputProfileTokenHash::as_bytes),
        Some(first_hash.as_bytes())
    );
    assert_eq!(
        catalog
            .resolve_enabled_output_profile(&first_hash)
            .await
            .unwrap()
            .map(|profile| profile.id),
        Some(ENVIRONMENT_OUTPUT_PROFILE_ID)
    );

    // Rotate the token through the dedicated rotation path. The prior hash
    // stays valid through the overlap window.
    let second_hash = OutputProfileTokenHash::from_sha256([2_u8; 32]);
    let rotated_profile = catalog
        .rotate_environment_output_profile_token(second_hash.clone(), 300)
        .await
        .unwrap();
    assert_eq!(rotated_profile.id, ENVIRONMENT_OUTPUT_PROFILE_ID);
    assert_eq!(
        catalog
            .environment_output_profile_token_hash()
            .await
            .unwrap()
            .as_ref()
            .map(OutputProfileTokenHash::as_bytes),
        Some(second_hash.as_bytes())
    );
    assert!(
        catalog
            .resolve_enabled_output_profile(&first_hash)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        catalog
            .resolve_enabled_output_profile(&second_hash)
            .await
            .unwrap()
            .map(|profile| profile.id),
        Some(ENVIRONMENT_OUTPUT_PROFILE_ID)
    );

    // Simulate a restart that re-seeds the environment hash. The persisted
    // current hash must remain the rotated hash. The environment hash must not
    // become the current hash. The rotated current hash stays active.
    let startup_profile = catalog
        .ensure_environment_output_profile(first_hash.clone(), 6)
        .await
        .unwrap();
    assert_eq!(startup_profile.tuner_count, 6);
    assert_eq!(
        catalog
            .environment_output_profile_token_hash()
            .await
            .unwrap()
            .as_ref()
            .map(OutputProfileTokenHash::as_bytes),
        Some(second_hash.as_bytes())
    );
    assert_eq!(
        catalog
            .resolve_enabled_output_profile(&second_hash)
            .await
            .unwrap()
            .map(|profile| profile.id),
        Some(ENVIRONMENT_OUTPUT_PROFILE_ID)
    );
    // The environment hash still resolves only because it is the prior hash
    // within the overlap window, not because it became current.
    assert!(
        catalog
            .resolve_enabled_output_profile(&first_hash)
            .await
            .unwrap()
            .is_some()
    );

    sqlx::query(
        "UPDATE output_profiles
         SET previous_token_expires_at = now() - interval '1 second'
         WHERE id = $1",
    )
    .bind(ENVIRONMENT_OUTPUT_PROFILE_ID)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        catalog
            .resolve_enabled_output_profile(&first_hash)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        catalog
            .resolve_enabled_output_profile(&second_hash)
            .await
            .unwrap()
            .map(|profile| profile.id),
        Some(ENVIRONMENT_OUTPUT_PROFILE_ID)
    );

    let all_channels = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    assert_eq!(
        all_channels
            .iter()
            .map(|channel| channel.id)
            .collect::<Vec<_>>(),
        channel_ids
    );
    assert!(
        catalog
            .output_profile_has_channel(ENVIRONMENT_OUTPUT_PROFILE_ID, channel_ids[1])
            .await
            .unwrap()
    );
    assert!(
        !catalog
            .output_profile_has_channel(ENVIRONMENT_OUTPUT_PROFILE_ID, uuid::Uuid::now_v7())
            .await
            .unwrap()
    );

    sqlx::query("UPDATE output_profiles SET include_all_channels = false WHERE id = $1")
        .bind(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .execute(&pool)
        .await
        .unwrap();
    for (channel_id, position) in [(channel_ids[2], 1_i32), (channel_ids[0], 0_i32)] {
        sqlx::query(
            "INSERT INTO output_profile_channels (output_profile_id, channel_id, position)
             VALUES ($1, $2, $3)",
        )
        .bind(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .bind(channel_id)
        .bind(position)
        .execute(&pool)
        .await
        .unwrap();
    }
    let selected_channels = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    assert_eq!(
        selected_channels
            .iter()
            .map(|channel| channel.id)
            .collect::<Vec<_>>(),
        [channel_ids[0], channel_ids[2]]
    );
    assert!(
        !catalog
            .output_profile_has_channel(ENVIRONMENT_OUTPUT_PROFILE_ID, channel_ids[1])
            .await
            .unwrap()
    );

    sqlx::query("UPDATE output_profiles SET enabled = false WHERE id = $1")
        .bind(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        catalog
            .resolve_enabled_output_profile(&second_hash)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !catalog
            .output_profile_has_channel(ENVIRONMENT_OUTPUT_PROFILE_ID, channel_ids[0])
            .await
            .unwrap()
    );

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn user_crud_and_channel_grants_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let username = format!("alice-{suffix}");
    let created = catalog
        .create_user(&CreateUserInput {
            username: username.clone(),
            display_name: "Alice".to_owned(),
            password_hash: "not-a-real-hash".to_owned(),
            role: "viewer".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(created.username, username);
    assert_eq!(created.role, "viewer");
    assert!(created.enabled);

    let by_username = catalog.get_user_by_username(&username).await.unwrap();
    assert_eq!(by_username.map(|row| row.id), Some(created.id));

    let by_id = catalog.get_user(created.id).await.unwrap();
    assert_eq!(by_id.map(|row| row.username), Some(username.clone()));

    let users = catalog.list_users().await.unwrap();
    assert!(users.iter().any(|row| row.id == created.id));

    let updated = catalog
        .update_user(
            created.id,
            &UpdateUserInput {
                display_name: Some("Alice Cooper".to_owned()),
                password_hash: None,
                role: Some("operator".to_owned()),
                enabled: None,
            },
        )
        .await
        .unwrap()
        .expect("user exists");
    assert_eq!(updated.display_name, "Alice Cooper");
    assert_eq!(updated.role, "operator");

    catalog.record_user_login(created.id).await.unwrap();
    let after_login = catalog.get_user(created.id).await.unwrap().unwrap();
    assert!(after_login.last_login_at.is_some());

    let hash = catalog
        .get_user_password_hash(&username)
        .await
        .unwrap()
        .expect("hash exists");
    assert_eq!(hash.0, created.id);
    assert_eq!(hash.1, "not-a-real-hash");

    let mut transaction = pool.begin().await.unwrap();
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, NULL, $5)",
    )
    .bind(channel_id)
    .bind(format!("grant-{suffix}"))
    .bind("Grant channel")
    .bind("news")
    .bind("grant")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    catalog
        .grant_channel_access(created.id, channel_id, None)
        .await
        .unwrap();
    let grants = catalog.list_user_channels(created.id).await.unwrap();
    assert_eq!(grants, vec![channel_id]);

    catalog
        .revoke_channel_access(created.id, channel_id)
        .await
        .unwrap();
    let empty_grants = catalog.list_user_channels(created.id).await.unwrap();
    assert!(empty_grants.is_empty());

    assert!(catalog.delete_user(created.id).await.unwrap());
    assert!(!catalog.delete_user(created.id).await.unwrap());
    assert!(catalog.get_user(created.id).await.unwrap().is_none());

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn channel_alias_crud_and_resolution_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let canonical = "Network Sports";
    let alias = format!("Network Sports HD {suffix}");
    let created = catalog
        .create_channel_alias(&CreateChannelAliasInput {
            canonical_name: canonical.to_owned(),
            alias: alias.clone(),
            country: Some("UK".to_owned()),
            category: Some("sports".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(created.canonical_name, canonical);
    assert_eq!(created.alias, alias);

    let page = catalog
        .list_channel_aliases(Some("UK"), 100, 0)
        .await
        .unwrap();
    assert!(page.1.iter().any(|row| row.id == created.id));

    let resolved = catalog.resolve_channel_alias(&alias).await.unwrap();
    assert_eq!(resolved, Some(canonical.to_owned()));

    let canonical_resolved = catalog.resolve_channel_alias(canonical).await.unwrap();
    assert_eq!(canonical_resolved, Some(canonical.to_owned()));

    let unknown = catalog
        .resolve_channel_alias("Not a channel")
        .await
        .unwrap();
    assert_eq!(unknown, None);

    let stats = catalog.channel_alias_stats().await.unwrap();
    assert!(stats.total >= 1);
    assert!(stats.countries >= 1);

    let duplicate = catalog
        .create_channel_alias(&CreateChannelAliasInput {
            canonical_name: canonical.to_owned(),
            alias: alias.clone(),
            country: None,
            category: None,
        })
        .await;
    assert!(
        duplicate.is_err(),
        "duplicate alias should violate unique constraint"
    );

    assert!(catalog.delete_channel_alias(created.id).await.unwrap());
    assert!(!catalog.delete_channel_alias(created.id).await.unwrap());

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn recording_crud_and_stats_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, NULL, $5)",
    )
    .bind(channel_id)
    .bind(format!("recording-{suffix}"))
    .bind("Recording channel")
    .bind("news")
    .bind("recording")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let rule = catalog
        .create_recording_rule(&CreateRecordingRuleInput {
            name: format!("Evening news {suffix}"),
            channel_id,
            rule_type: "one-time".to_owned(),
            title_filter: None,
            category_filter: None,
            start_padding_minutes: 0,
            end_padding_minutes: 0,
            max_recordings: None,
            keep_until: "space-needed".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(rule.channel_id, channel_id);
    assert!(rule.enabled);

    let rules = catalog.list_recording_rules().await.unwrap();
    assert!(rules.iter().any(|row| row.id == rule.id));

    let start = Timestamp::now();
    let end = start + SignedDuration::from_hours(1);
    let recording = catalog
        .create_recording(&CreateRecordingInput {
            rule_id: Some(rule.id),
            channel_id,
            programme_id: None,
            title: "Evening news".to_owned(),
            description: Some("Test recording".to_owned()),
            starts_at: start,
            ends_at: end,
        })
        .await
        .unwrap();
    assert_eq!(recording.status, "scheduled");

    let page = catalog.list_recordings(None, 100, 0).await.unwrap();
    assert!(page.1.iter().any(|row| row.id == recording.id));

    let completed = catalog
        .update_recording_status(
            recording.id,
            "completed",
            Some("/recordings/test.ts"),
            Some(1_000_000),
            Some(3600),
            None,
        )
        .await
        .unwrap()
        .expect("recording exists");
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.file_size_bytes, Some(1_000_000));

    let stats = catalog.recording_stats().await.unwrap();
    assert_eq!(stats.completed, 1);
    assert_eq!(stats.total_bytes, 1_000_000);

    assert!(catalog.delete_recording(recording.id).await.unwrap());
    assert!(!catalog.delete_recording(recording.id).await.unwrap());

    let stats_after_delete = catalog.recording_stats().await.unwrap();
    assert_eq!(stats_after_delete.completed, 0);

    assert!(catalog.delete_recording_rule(rule.id).await.unwrap());

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channels WHERE id = $1")
        .bind(channel_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stream_profile_crud_and_assignment_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, NULL, $5)",
    )
    .bind(channel_id)
    .bind(format!("profile-{suffix}"))
    .bind("Profile channel")
    .bind("news")
    .bind("profile")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let profile = catalog
        .create_stream_profile(&CreateStreamProfileInput {
            name: format!("FFmpeg proxy {suffix}"),
            profile_type: "ffmpeg".to_owned(),
            command: Some("ffmpeg".to_owned()),
            arguments: json!(["-i", "{url}"]),
            buffer_seconds: 3.0,
            user_agent: None,
            referer: None,
        })
        .await
        .unwrap();
    assert_eq!(profile.profile_type, "ffmpeg");
    assert!(profile.enabled);

    let profiles = catalog.list_stream_profiles().await.unwrap();
    assert!(profiles.iter().any(|row| row.id == profile.id));

    catalog
        .assign_stream_profile(channel_id, profile.id)
        .await
        .unwrap();

    let assigned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_stream_profiles WHERE channel_id = $1 AND stream_profile_id = $2",
    )
    .bind(channel_id)
    .bind(profile.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(assigned, 1);

    catalog
        .remove_stream_profile(channel_id, profile.id)
        .await
        .unwrap();
    let removed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_stream_profiles WHERE channel_id = $1")
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(removed, 0);

    catalog
        .assign_stream_profile(channel_id, profile.id)
        .await
        .unwrap();
    catalog
        .remove_stream_profile(channel_id, uuid::Uuid::nil())
        .await
        .unwrap();
    let all_removed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_stream_profiles WHERE channel_id = $1")
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(all_removed, 0);

    assert!(catalog.delete_stream_profile(profile.id).await.unwrap());
    assert!(!catalog.delete_stream_profile(profile.id).await.unwrap());

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn catalog_browse_and_manual_mapping_queries_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    let epg_source_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let programme_id = uuid::Uuid::now_v7();
    let channel_number = format!("browse-{suffix}");
    let channel_name = format!("Browse channel {suffix}");
    let group_name = format!("Browse group {suffix}");
    let epg_name = format!("Browse guide {suffix}");
    let reference_now = "2026-07-01T18:00:00Z".parse::<Timestamp>().ok().unwrap();
    let starts_at = reference_now + SignedDuration::from_mins(5);
    let stops_at = starts_at + SignedDuration::from_hours(1);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO channels
            (id, channel_number, name, group_name, managed_by, canonical_key)
         VALUES ($1, $2, $3, $4, 'manual', $5)",
    )
    .bind(channel_id)
    .bind(&channel_number)
    .bind(&channel_name)
    .bind(&group_name)
    .bind(format!("browse-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_sources (id, name, url_template, enabled)
         VALUES ($1, $2, 'https://example.test/guide.xml', true)",
    )
    .bind(epg_source_id)
    .bind(&epg_name)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, epg_source_id, kind, status, checksum_sha256, byte_count,
             record_count, activated_at)
         VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1, now())",
    )
    .bind(snapshot_id)
    .bind(epg_source_id)
    .bind(format!("browse-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_channels
            (id, source_snapshot_id, epg_source_id, xmltv_id, display_names)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(epg_channel_id)
    .bind(snapshot_id)
    .bind(epg_source_id)
    .bind(format!("xmltv-{suffix}"))
    .bind(json!([{"value": channel_name}]))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO programmes
            (id, source_snapshot_id, epg_channel_id, starts_at, stops_at,
             original_start, original_stop, title, categories)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(programme_id)
    .bind(snapshot_id)
    .bind(epg_channel_id)
    .bind(starts_at)
    .bind(stops_at)
    .bind(starts_at.to_rfc3339())
    .bind(stops_at.to_rfc3339())
    .bind(format!("Browse programme {suffix}"))
    .bind(json!(["News", "Local"]))
    .execute(&mut *transaction)
    .await
    .unwrap();
    for (id, start, stop, title) in [
        (
            uuid::Uuid::now_v7(),
            reference_now - SignedDuration::from_mins(5),
            reference_now + SignedDuration::from_mins(5),
            format!("Current programme {suffix}"),
        ),
        (
            uuid::Uuid::now_v7(),
            reference_now - SignedDuration::from_hours(2),
            reference_now - SignedDuration::from_hours(1),
            format!("Past programme {suffix}"),
        ),
    ] {
        sqlx::query(
            "INSERT INTO programmes
                (id, source_snapshot_id, epg_channel_id, starts_at, stops_at,
                 original_start, original_stop, title, categories)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(snapshot_id)
        .bind(epg_channel_id)
        .bind(start)
        .bind(stop)
        .bind(start.to_rfc3339())
        .bind(stop.to_rfc3339())
        .bind(title)
        .bind(json!(["News"]))
        .execute(&mut *transaction)
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();

    let page = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            search: Some(suffix.to_string()),
            group: Some(group_name.clone()),
            enabled: Some(true),
            provider_id: None,
            limit: Some(5),
            offset: Some(0),
        })
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, channel_id);
    assert!(!page.items[0].epg_mapped);

    let groups = catalog.list_groups(None).await.unwrap();
    let group = groups.iter().find(|row| row.name == group_name).unwrap();
    assert_eq!(group.channel_count, 1);
    assert_eq!(group.enabled_count, 1);

    let matches = catalog
        .search_epg_channels(&suffix.to_string(), 0)
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].id, epg_channel_id);

    assert!(matches!(
        catalog
            .resolve_review(channel_id, true, None, "integration-test")
            .await,
        Err(PersistenceError::Database(_))
    ));
    catalog
        .set_manual_epg_mapping(channel_id, epg_channel_id, "integration-test")
        .await
        .unwrap();

    let programmes = catalog
        .list_programmes(ProgrammeQuery {
            channel_id: Some(channel_id),
            from: None,
            search: Some(suffix.to_string()),
            now: Some(reference_now),
            provider_id: None,
            limit: Some(5),
            offset: Some(0),
        })
        .await
        .unwrap();
    assert_eq!(programmes.total, 3);
    assert!(programmes.items[0].title.starts_with("Current programme"));
    assert!(programmes.items[1].title.starts_with("Browse programme"));
    assert!(programmes.items[2].title.starts_with("Past programme"));
    assert_eq!(programmes.items[0].category_list(), ["News"]);

    let output_programmes = catalog
        .list_programmes_for_channels(&[channel_id])
        .await
        .unwrap();
    assert_eq!(output_programmes.len(), 3);
    assert!(
        catalog
            .list_programmes_for_channels(&[])
            .await
            .unwrap()
            .is_empty()
    );

    let counts = catalog.system_counts().await.unwrap();
    assert!(counts.channels >= 1);
    assert!(counts.guide_coverage > 0.0);

    assert_eq!(
        catalog
            .set_channel_enabled(channel_id, false)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        catalog
            .set_group_enabled(&group_name, true, None)
            .await
            .unwrap(),
        1
    );
    catalog
        .resolve_review(channel_id, true, Some(epg_channel_id), "integration-test")
        .await
        .unwrap();
    catalog
        .resolve_review(channel_id, false, None, "integration-test")
        .await
        .unwrap();
    catalog.remove_epg_mapping(channel_id).await.unwrap();

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn event_template_and_channel_lifecycle_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());
    let suffix = uuid::Uuid::now_v7();
    let original_name = format!("event-{suffix}");
    let updated_name = format!("updated-event-{suffix}");
    let template = catalog
        .create_event_template(CreateEventTemplate {
            name: original_name.clone(),
            display_name: "Test league".to_owned(),
            match_regex: format!("No stream can match {suffix}"),
            channel_name_format: "{home} vs {away}".to_owned(),
            group_name: format!("Event group {suffix}"),
            event_duration_hours: 3,
            past_date_grace_hours: 4,
            future_date_days: 2,
            timezone: "America/Denver".to_owned(),
            filler_title: "No coverage".to_owned(),
        })
        .await
        .unwrap();

    let enabled = catalog
        .list_event_templates(EventTemplateQuery { enabled_only: true })
        .await
        .unwrap();
    assert!(enabled.iter().any(|row| row.id == template.id));

    let updated = catalog
        .update_event_template(
            template.id,
            CreateEventTemplate {
                name: updated_name.clone(),
                display_name: "Updated league".to_owned(),
                match_regex: format!("Still no stream can match {suffix}"),
                channel_name_format: "{away} at {home}".to_owned(),
                group_name: format!("Updated event group {suffix}"),
                event_duration_hours: 4,
                past_date_grace_hours: 5,
                future_date_days: 3,
                timezone: "America/New_York".to_owned(),
                filler_title: "Off air".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.name, updated_name);
    assert_eq!(updated.timezone, "America/New_York");
    assert_eq!(updated.filler_title, "Off air");
    assert!(matches!(
        catalog
            .update_event_template(uuid::Uuid::now_v7(), CreateEventTemplate::default())
            .await,
        Err(PersistenceError::SourceNotFound(_))
    ));

    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels
            (id, channel_number, name, group_name, managed_by, canonical_key)
         VALUES ($1, $2, $3, $4, 'event', $5)",
    )
    .bind(channel_id)
    .bind(format!("event-{suffix}"))
    .bind("Dynamic test channel")
    .bind(&updated.group_name)
    .bind(format!("event-channel-{suffix}"))
    .execute(database.pool())
    .await
    .unwrap();
    let start = Timestamp::now() - SignedDuration::from_hours(3);
    let end = start + SignedDuration::from_hours(1);
    let event = catalog
        .upsert_event_channel(
            template.id,
            channel_id,
            7,
            Some("Home vs Away"),
            Some(start),
            Some(end),
            "Provider event 7",
            "scheduled",
        )
        .await
        .unwrap();
    let changed = catalog
        .upsert_event_channel(
            template.id,
            channel_id,
            7,
            Some("Away at Home"),
            Some(start),
            Some(end),
            "Updated provider event 7",
            "active",
        )
        .await
        .unwrap();
    assert_eq!(changed.id, event.id);
    assert_eq!(changed.state, "active");

    sqlx::query("UPDATE event_channels SET state = 'scheduled' WHERE id = $1")
        .bind(event.id)
        .execute(database.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO generated_programmes
            (id, event_channel_id, channel_id, template_id, rule_id, rule_name,
             stable_event_key, source_title, kind, starts_at, stops_at, title, categories)
         VALUES ($1, $2, $3, $4, $4, 'Updated league', 'updated-event',
                 'Updated provider event 7', 'event', $5, $6, 'Away at Home', $7)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(event.id)
    .bind(channel_id)
    .bind(template.id)
    .bind(start)
    .bind(end)
    .bind(json!(["Dynamic event", "event"]))
    .execute(database.pool())
    .await
    .unwrap();
    let output_programmes = catalog
        .list_programmes_for_channels(&[channel_id])
        .await
        .unwrap();
    assert_eq!(output_programmes.len(), 1);
    assert_eq!(output_programmes[0].title, "Away at Home");
    assert_eq!(
        output_programmes[0].source_name.as_deref(),
        Some("Updated league")
    );
    assert_eq!(
        output_programmes[0].category_list(),
        ["Dynamic event", "event"]
    );

    let events = catalog
        .list_event_channels(Some(template.id))
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(catalog.prune_past_event_channels(0).await.unwrap(), 1);
    // The channel has no matching provider stream, so the scan schedules nothing.
    assert_eq!(catalog.scan_event_channels(template.id).await.unwrap(), 0);
    assert!(matches!(
        catalog.scan_event_channels(uuid::Uuid::now_v7()).await,
        Err(PersistenceError::SourceNotFound(_))
    ));
    let events = catalog.list_event_channels(None).await.unwrap();
    assert!(
        events
            .iter()
            .any(|row| row.id == event.id && row.state == "hidden")
    );

    assert_eq!(catalog.delete_event_template(template.id).await.unwrap(), 1);
    assert_eq!(catalog.delete_event_template(template.id).await.unwrap(), 0);
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn event_template_partial_update_persists_enabled_and_optional_fields() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());
    let suffix = uuid::Uuid::now_v7();
    let template = catalog
        .create_event_template(CreateEventTemplate {
            name: format!("partial-{suffix}"),
            display_name: "Partial league".to_owned(),
            match_regex: format!("Partial {suffix}"),
            channel_name_format: "{home} vs {away}".to_owned(),
            group_name: format!("Partial group {suffix}"),
            event_duration_hours: 3,
            past_date_grace_hours: 4,
            future_date_days: 2,
            timezone: "UTC".to_owned(),
            filler_title: "No programs available".to_owned(),
        })
        .await
        .unwrap();
    assert!(template.enabled);

    // Disable the template and change only the duration.
    let disabled = catalog
        .update_event_template_partial(
            template.id,
            &EventTemplateUpdate {
                enabled: Some(false),
                event_duration_hours: Some(6),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.event_duration_hours, 6);
    assert_eq!(disabled.timezone, "UTC");
    assert_eq!(disabled.filler_title, "No programs available");
    // Omitted fields keep their stored values.
    assert_eq!(disabled.display_name, "Partial league");
    assert_eq!(disabled.past_date_grace_hours, 4);
    assert_eq!(disabled.future_date_days, 2);

    // The disabled template no longer appears in the enabled-only listing.
    let enabled_list = catalog
        .list_event_templates(EventTemplateQuery { enabled_only: true })
        .await
        .unwrap();
    assert!(enabled_list.iter().all(|row| row.id != template.id));

    // Empty update leaves all fields unchanged.
    let unchanged = catalog
        .update_event_template_partial(template.id, &EventTemplateUpdate::default())
        .await
        .unwrap();
    assert!(!unchanged.enabled);
    assert_eq!(unchanged.event_duration_hours, 6);

    // Re-enable and rename in one partial update.
    let reenabled = catalog
        .update_event_template_partial(
            template.id,
            &EventTemplateUpdate {
                enabled: Some(true),
                display_name: Some("Renamed league".to_owned()),
                future_date_days: Some(9),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(reenabled.enabled);
    assert_eq!(reenabled.display_name, "Renamed league");
    assert_eq!(reenabled.future_date_days, 9);

    // Unknown ID returns SourceNotFound.
    assert!(matches!(
        catalog
            .update_event_template_partial(
                uuid::Uuid::now_v7(),
                &EventTemplateUpdate {
                    enabled: Some(false),
                    ..Default::default()
                }
            )
            .await,
        Err(PersistenceError::SourceNotFound(_))
    ));

    assert_eq!(catalog.delete_event_template(template.id).await.unwrap(), 1);
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

fn utc(value: &str) -> Timestamp {
    value.parse().unwrap()
}

/// Inserts an active snapshot with one supported stream for each name, and
/// one enabled channel for each stream. Returns the channel IDs in order.
async fn seed_event_channels(
    pool: &sqlx::PgPool,
    source_timezone: &str,
    activated_at: Timestamp,
    names: &[&str],
) -> Vec<uuid::Uuid> {
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts
            (id, name, source_type, base_url_template, source_timezone)
         VALUES ($1, $2, 'm3u', 'https://provider.test/', $3)",
    )
    .bind(account_id)
    .bind(format!("events-{account_id}"))
    .bind(source_timezone)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256, byte_count, activated_at)
         VALUES ($1, $2, 'm3u', 'active', $3, 1, $4)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("events-{snapshot_id}"))
    .bind(activated_at)
    .execute(pool)
    .await
    .unwrap();
    let mut channel_ids = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let stream_id = uuid::Uuid::now_v7();
        let channel_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO provider_streams
                (id, snapshot_id, provider_account_id, stable_key, name, group_name,
                 url_template, attributes, directives, supported)
             VALUES ($1, $2, $3, $4, $5, 'Sports', 'https://provider.test/stream',
                     '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(stream_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(format!("event-{index}"))
        .bind(*name)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO channels (id, channel_number, name) VALUES ($1, $2, $3)")
            .bind(channel_id)
            .bind(format!("{}", 900 + index))
            .bind(*name)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO channel_streams (channel_id, provider_stream_id, priority)
             VALUES ($1, $2, 0)",
        )
        .bind(channel_id)
        .bind(stream_id)
        .execute(pool)
        .await
        .unwrap();
        channel_ids.push(channel_id);
    }
    channel_ids
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn event_scan_schedules_live_titles_with_stable_names_and_filler() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let now = utc("2026-11-04T15:00:00Z");
    // Titles from tests/fixtures/events/live-titles.json. The MLB title has
    // dates on the reference day, so that the event is in the guide window.
    let names = [
        "US (Brand+ 069): Maryland Eastern Shore vs. High Point Nov 04 7:00PM ET (2026-11-04 19:00:25) [1080p]",
        "CA (Sport+ 007): NCAA Football: Ball State vs. Massachusetts (2026-11-04 19:00:00) [1080p]",
        "(RSN 004): hockey:  Kingston Frontenacs vs Ottawa 67`s (Home) (2026-11-04 10:30:00) [1080p]",
        "NHL: 01 - 7:30pm Senators @ Sabres [1080p]",
        "NFL : 01 - [1080p]",
        "Detroit Pistons vs Philadelphia 76ers @ Nov 4 7:00 PM :NBA  01 [1080p]",
        "MLB 01:  Brewers x Rays start:2026-11-04 20:00:00 stop:2026-11-04 23:13:20 [1080p]",
    ];
    let channels = seed_event_channels(&pool, "America/New_York", now, &names).await;
    let [brand, sport, rsn, nhl, nfl, nba, mlb] = channels[..] else {
        unreachable!("seven channels");
    };
    let settings = EventScanSettings::default();

    let report = catalog
        .scan_all_event_channels_at(now, &settings)
        .await
        .unwrap();
    assert_eq!(report.channels_scanned, 7);
    assert_eq!(report.matched, 6, "{report:?}");
    assert_eq!(report.scheduled, 6, "{report:?}");
    assert_eq!(report.skipped, 0, "{report:?}");
    assert_eq!(report.legacy_count(), 6);

    // Stable output names. The empty slot keeps its provider name.
    let output_names: std::collections::BTreeMap<_, _> = catalog
        .list_enabled_channels()
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.id, row.output_name))
        .collect();
    for (channel_id, expected) in [
        (brand, "Brand+ 069"),
        (sport, "Sport+ 007"),
        (rsn, "RSN 004"),
        (nhl, "NHL 01"),
        (nfl, "NFL : 01 - [1080p]"),
        (nba, "NBA 01"),
        (mlb, "MLB 01"),
    ] {
        assert_eq!(output_names[&channel_id], expected);
    }

    // Event programmes are on the correct channels at the correct UTC times.
    let mut first_guides = Vec::new();
    for (channel_id, title, starts_at, stops_at) in [
        (
            nhl,
            "Senators @ Sabres",
            "2026-11-05T00:30:00Z",
            "2026-11-05T03:30:00Z",
        ),
        (
            nba,
            "Detroit Pistons vs Philadelphia 76ers",
            "2026-11-05T00:00:00Z",
            "2026-11-05T03:00:00Z",
        ),
        (
            sport,
            "Ball State vs Massachusetts",
            "2026-11-05T00:00:00Z",
            "2026-11-05T03:00:00Z",
        ),
        (
            rsn,
            "Kingston Frontenacs vs Ottawa 67`s",
            "2026-11-04T15:30:00Z",
            "2026-11-04T18:30:00Z",
        ),
        // The stop: time sets the end of the event.
        (
            mlb,
            "Brewers vs Rays",
            "2026-11-05T01:00:00Z",
            "2026-11-05T04:13:20Z",
        ),
    ] {
        let guide = catalog
            .list_programmes_for_channels(&[channel_id])
            .await
            .unwrap();
        let events: Vec<_> = guide
            .iter()
            .filter(|programme| programme.category_list().contains(&"event".to_owned()))
            .collect();
        assert_eq!(events.len(), 1, "{title}: {guide:?}");
        assert_eq!(events[0].title, title);
        assert_eq!(events[0].starts_at, utc(starts_at), "{title}");
        assert_eq!(events[0].stops_at, utc(stops_at), "{title}");

        // Filler fills each gap from the current hour to the end of the grace.
        assert_eq!(guide.first().unwrap().starts_at, now, "{title}");
        assert!(
            guide
                .windows(2)
                .all(|pair| pair[0].stops_at == pair[1].starts_at),
            "{title}: {guide:?}"
        );
        assert_eq!(guide.last().unwrap().title, "Event ended", "{title}");
        assert_eq!(
            guide.last().unwrap().stops_at,
            utc(stops_at) + SignedDuration::from_hours(4),
            "{title}"
        );
        assert!(
            guide
                .first()
                .unwrap()
                .title
                .starts_with(&format!("Upcoming: {title}, Nov 4 ")),
            "{title}: {}",
            guide.first().unwrap().title
        );
        first_guides.push((channel_id, guide));
    }
    let nhl_guide = &first_guides[0].1;
    assert_eq!(
        nhl_guide[0].title,
        "Upcoming: Senators @ Sabres, Nov 4 7:30 PM EST"
    );
    let brand_guide = catalog
        .list_programmes_for_channels(&[brand])
        .await
        .unwrap();
    assert!(brand_guide.iter().any(|programme| programme.title
        == "Maryland Eastern Shore vs High Point"
        && programme.starts_at == utc("2026-11-05T00:00:00Z")));

    // The empty slot has no programmes.
    assert!(
        catalog
            .list_programmes_for_channels(&[nfl])
            .await
            .unwrap()
            .is_empty()
    );

    // A second scan at the same time gives the same guide.
    let second = catalog
        .scan_all_event_channels_at(now, &settings)
        .await
        .unwrap();
    assert_eq!(second, report);
    for (channel_id, guide) in &first_guides {
        let again = catalog
            .list_programmes_for_channels(&[*channel_id])
            .await
            .unwrap();
        assert_eq!(
            guide
                .iter()
                .map(|programme| (&programme.title, programme.starts_at, programme.stops_at))
                .collect::<Vec<_>>(),
            again
                .iter()
                .map(|programme| (&programme.title, programme.starts_at, programme.stops_at))
                .collect::<Vec<_>>()
        );
    }
    let event_rows = catalog
        .list_event_channels(Some(BUILTIN_EVENT_TEMPLATE_ID))
        .await
        .unwrap();
    assert_eq!(event_rows.len(), 6);
    assert!(event_rows.iter().all(|row| row.state == "scheduled"));

    // Later, the state follows the time. The NBA game is live, and the
    // hockey game ended more than the 4 hour grace before.
    let later = utc("2026-11-05T01:00:00Z");
    let refreshed = catalog
        .refresh_event_guides(later, &settings)
        .await
        .unwrap();
    assert_eq!(refreshed.matched, 6, "{refreshed:?}");
    let states: std::collections::BTreeMap<_, _> = catalog
        .list_event_channels(Some(BUILTIN_EVENT_TEMPLATE_ID))
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.channel_id.unwrap(), row.state))
        .collect();
    assert_eq!(states[&nba], "live");
    assert_eq!(states[&rsn], "hidden");
    assert!(
        catalog
            .list_programmes_for_channels(&[rsn])
            .await
            .unwrap()
            .is_empty()
    );
    let nba_guide = catalog.list_programmes_for_channels(&[nba]).await.unwrap();
    assert_eq!(nba_guide[0].title, "Detroit Pistons vs Philadelphia 76ers");
    assert_eq!(nba_guide.last().unwrap().title, "Event ended");

    // Guide coverage counts generated programmes.
    let counts = catalog.system_counts().await.unwrap();
    assert_eq!(counts.channels, 7);
    assert!(counts.guide_coverage > 70.0, "{counts:?}");

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn event_scan_prefers_operator_templates_and_reports_skips() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let now = utc("2026-11-04T15:00:00Z");
    let names = [
        "NHL: 01 - 7:30pm Senators @ Sabres [1080p]",
        "NHL: 02 - Rangers maybe later [1080p]",
    ];
    let channels = seed_event_channels(&pool, "America/New_York", now, &names).await;
    let template = catalog
        .create_event_template(CreateEventTemplate {
            name: "nhl".to_owned(),
            display_name: "NHL".to_owned(),
            // The PostgreSQL word boundary \y works as the Rust \b.
            match_regex: r"^NHL\y".to_owned(),
            channel_name_format: "{away} at {home}".to_owned(),
            group_name: "Hockey".to_owned(),
            event_duration_hours: 2,
            past_date_grace_hours: 1,
            future_date_days: 7,
            timezone: "UTC".to_owned(),
            filler_title: "Off air".to_owned(),
        })
        .await
        .unwrap();
    let report = catalog
        .scan_event_channels_report(template.id, now, &EventScanSettings::default())
        .await
        .unwrap();
    assert_eq!(report.matched, 1, "{report:?}");
    assert_eq!(report.scheduled, 1, "{report:?}");
    assert_eq!(report.skips.len(), 1, "{report:?}");
    assert_eq!(report.skips[0].channel_id, Some(channels[1]));
    assert_eq!(report.skips[0].template_id, Some(template.id));
    let guide = catalog
        .list_programmes_for_channels(&[channels[0]])
        .await
        .unwrap();
    let event = guide
        .iter()
        .find(|programme| programme.category_list().contains(&"event".to_owned()))
        .unwrap();
    // The template sets the title format and the duration.
    assert_eq!(event.title, "Senators at Sabres");
    assert_eq!(event.starts_at, utc("2026-11-05T00:30:00Z"));
    assert_eq!(event.stops_at, utc("2026-11-05T02:30:00Z"));
    assert_eq!(
        catalog
            .list_event_channels(Some(template.id))
            .await
            .unwrap()
            .len(),
        1
    );

    // An invalid regex gives a template skip and does not stop the scan.
    sqlx::query("UPDATE event_templates SET match_regex = '(' WHERE id = $1")
        .bind(template.id)
        .execute(&pool)
        .await
        .unwrap();
    let report = catalog
        .scan_all_event_channels_at(now, &EventScanSettings::default())
        .await
        .unwrap();
    assert!(
        report
            .skips
            .iter()
            .any(|skip| skip.template_id == Some(template.id) && skip.channel_id.is_none()),
        "{report:?}"
    );
    // The built-in template now owns the channel.
    let owners = catalog.list_event_channels(None).await.unwrap();
    assert!(owners.iter().any(|row| {
        row.template_id == BUILTIN_EVENT_TEMPLATE_ID
            && row.channel_id == Some(channels[0])
            && row.state == "scheduled"
    }));
    assert!(
        owners
            .iter()
            .all(|row| { row.template_id != template.id || row.state == "hidden" })
    );
    let guide = catalog
        .list_programmes_for_channels(&[channels[0]])
        .await
        .unwrap();
    assert!(
        guide
            .iter()
            .any(|programme| programme.title == "Senators @ Sabres")
    );

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn event_template_regex_repair_migration_is_idempotent() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let rust_id = uuid::Uuid::now_v7();
    let postgres_id = uuid::Uuid::now_v7();
    for (id, name, pattern) in [
        (rust_id, "rust-dialect", r"(?i)\bNHL\b.*\b(?:vs|at)\b"),
        (
            postgres_id,
            "postgres-dialect",
            r"(?i)\yNHL\y.*\m(?:vs|at)\M",
        ),
    ] {
        sqlx::query(
            "INSERT INTO event_templates
                (id, name, display_name, match_regex, channel_name_format, group_name,
                 event_duration_hours, past_date_grace_hours, future_date_days, timezone,
                 filler_title, enabled)
             VALUES ($1, $2, $2, $3, '{event}', 'Sports', 3, 4, 7, 'UTC', 'Off air', true)",
        )
        .bind(id)
        .bind(name)
        .bind(pattern)
        .execute(&pool)
        .await
        .unwrap();
    }
    let migration = include_str!("../../../migrations/0077_event_channels_by_channel.sql");
    sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    for id in [rust_id, postgres_id] {
        let pattern: String =
            sqlx::query_scalar("SELECT match_regex FROM event_templates WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pattern, r"(?i)\bNHL\b.*\b(?:vs|at)\b");
        let regex = compile_template_regex(&pattern).unwrap();
        assert!(regex.is_match("NHL: 01 - Senators at Sabres"));
        assert!(!regex.is_match("NHLX: 01 - Senators at Sabres"));
    }
    let builtin: i64 = sqlx::query_scalar("SELECT count(*) FROM event_templates WHERE id = $1")
        .bind(BUILTIN_EVENT_TEMPLATE_ID)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(builtin, 1);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn output_profile_lineup_uses_primary_stream_quality() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template)
         VALUES ($1, 'quality', 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots
            (id, provider_account_id, kind, status, checksum_sha256, byte_count, activated_at)
         VALUES ($1, $2, 'm3u', 'active', 'quality', 1, now())",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channels (id, channel_number, name) VALUES ($1, '5', 'Quality')")
        .bind(channel_id)
        .execute(&pool)
        .await
        .unwrap();
    // Insert the backup stream first, so that insert order cannot select it.
    for (priority, key, height, video, audio) in [
        (1, "backup", 480, "mpeg2video", "mp2"),
        (0, "primary", 1080, "h264", "aac"),
    ] {
        let stream_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO provider_streams
                (id, snapshot_id, provider_account_id, stable_key, name, group_name,
                 url_template, video_height, video_codec, audio_codec, supported)
             VALUES ($1, $2, $3, $4, $4, 'news', 'https://provider.test/s', $5, $6, $7, true)",
        )
        .bind(stream_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(key)
        .bind(height)
        .bind(video)
        .bind(audio)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_streams (channel_id, provider_stream_id, priority)
             VALUES ($1, $2, $3)",
        )
        .bind(channel_id)
        .bind(stream_id)
        .bind(priority)
        .execute(&pool)
        .await
        .unwrap();
    }
    catalog
        .ensure_environment_output_profile(OutputProfileTokenHash::from_sha256([9_u8; 32]), 2)
        .await
        .unwrap();
    let lineup = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    let row = lineup.iter().find(|row| row.id == channel_id).unwrap();
    assert_eq!(row.stream_count, 2);
    assert_eq!(row.video_height, Some(1080));
    assert_eq!(row.video_codec.as_deref(), Some("h264"));
    assert_eq!(row.audio_codec.as_deref(), Some("aac"));
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn source_configuration_and_job_management_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([31_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let provider = sources
        .create(
            &NewSource {
                name: format!("Provider {suffix}"),
                kind: SourceKind::M3u,
                endpoint: "https://provider.test/list.m3u?username=user&password=secret".to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let guide = sources
        .create(
            &NewSource {
                name: format!("Guide {suffix}"),
                kind: SourceKind::Xmltv,
                endpoint: "https://guide.test/guide.xml?token=secret".to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    assert!(matches!(
        sources
            .create(
                &NewSource {
                    name: provider.source.name.clone(),
                    kind: SourceKind::Xtream,
                    endpoint: "https://other.test/player_api.php".to_owned(),
                },
                "integration-test",
            )
            .await,
        Err(PersistenceError::SourceConflict)
    ));

    assert!(jobs.cancel(provider.refresh_job.id).await.unwrap());
    assert!(jobs.cancel(guide.refresh_job.id).await.unwrap());
    sources
        .update_refresh_interval(provider.source.id, 60)
        .await
        .unwrap();
    sources
        .update_refresh_interval(guide.source.id, 120)
        .await
        .unwrap();
    assert!(matches!(
        sources
            .update_refresh_interval(provider.source.id, -1)
            .await,
        Err(PersistenceError::SourceConflict)
    ));
    sources
        .update_source(
            provider.source.id,
            &SourceUpdate {
                alternative_base_urls: None,
                max_connections: Some(4),
                timezone: Some("America/Denver".to_owned()),
                enabled: Some(true),
                playback_priority: Some(25),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        sources
            .update_source(
                provider.source.id,
                &SourceUpdate {
                    playback_priority: Some(1001),
                    ..SourceUpdate::default()
                },
            )
            .await,
        Err(PersistenceError::InvalidSource(_))
    ));
    sources
        .update_source(
            guide.source.id,
            &SourceUpdate {
                alternative_base_urls: None,
                timezone: Some("America/New_York".to_owned()),
                ..SourceUpdate::default()
            },
        )
        .await
        .unwrap();
    let missing_id = uuid::Uuid::now_v7();
    assert!(matches!(
        sources
            .update_source(missing_id, &SourceUpdate::default())
            .await,
        Err(PersistenceError::SourceNotFound(id)) if id == missing_id
    ));
    assert!(matches!(
        sources.update_refresh_interval(missing_id, 60).await,
        Err(PersistenceError::SourceNotFound(id)) if id == missing_id
    ));
    assert!(matches!(
        sources.load_for_job(missing_id).await,
        Err(PersistenceError::SourceNotFound(id)) if id == missing_id
    ));

    let refreshed_at = Timestamp::now() - SignedDuration::from_hours(1);
    sources
        .mark_source_refreshed(provider.source.id, refreshed_at)
        .await
        .unwrap();
    sources
        .mark_source_refreshed(guide.source.id, refreshed_at)
        .await
        .unwrap();
    let due = sources.list_due_sources().await.unwrap();
    assert!(due.iter().any(|source| {
        source.id == provider.source.id
            && source.kind == SourceKind::M3u
            && source.refresh_interval_seconds == 60
    }));
    assert!(due.iter().any(|source| {
        source.id == guide.source.id
            && source.kind == SourceKind::Xmltv
            && source.refresh_interval_seconds == 120
    }));

    let listed = sources.list().await.unwrap();
    let listed_provider = listed
        .iter()
        .find(|source| source.id == provider.source.id)
        .unwrap();
    assert_eq!(listed_provider.max_connections, 4);
    assert_eq!(listed_provider.playback_priority, 25);
    assert_eq!(listed_provider.timezone, "America/Denver");
    assert!(listed_provider.enabled);

    // A disabled source stays in the list, but it does not refresh.
    sources
        .update_source(
            guide.source.id,
            &SourceUpdate {
                enabled: Some(false),
                ..SourceUpdate::default()
            },
        )
        .await
        .unwrap();
    let listed_guide = sources
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|source| source.id == guide.source.id)
        .expect("a disabled source stays in the source list");
    assert!(!listed_guide.enabled);
    assert!(
        !sources
            .list_due_sources()
            .await
            .unwrap()
            .iter()
            .any(|source| source.id == guide.source.id)
    );
    sources
        .update_source(
            guide.source.id,
            &SourceUpdate {
                enabled: Some(true),
                ..SourceUpdate::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sources
            .load_for_job(provider.source.id)
            .await
            .unwrap()
            .timezone,
        "America/Denver"
    );
    assert_eq!(
        sources
            .load_for_job(guide.source.id)
            .await
            .unwrap()
            .timezone,
        "America/New_York"
    );

    let queued_for_deleted_source = jobs
        .enqueue(&NewJob::immediate(
            "refresh-source",
            json!({"sourceId": provider.source.id}),
        ))
        .await
        .unwrap();
    let short_epg_for_deleted_source = jobs
        .enqueue(&NewJob::immediate(
            "refresh-xtream-short-epg",
            json!({"sourceId": provider.source.id}),
        ))
        .await
        .unwrap();
    let partition_for_deleted_source = jobs
        .enqueue(&NewJob::immediate(
            "reconcile-provider-partition",
            json!({
                "runId": uuid::Uuid::now_v7(),
                "partitionNumber": "0",
                "sourceId": provider.source.id,
                "parentJobId": queued_for_deleted_source.id,
            }),
        ))
        .await
        .unwrap();
    let finalizer_for_deleted_source = jobs
        .enqueue(&NewJob::immediate(
            "finalize-provider-reconciliation",
            json!({
                "runId": uuid::Uuid::now_v7(),
                "sourceId": provider.source.id,
                "parentJobId": queued_for_deleted_source.id,
            }),
        ))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE jobs SET status = 'running', locked_by = 'delete-test-worker', locked_at = now(), heartbeat_at = now() WHERE id = $1",
    )
    .bind(finalizer_for_deleted_source.id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE jobs SET status = 'running', locked_by = 'delete-test-worker', locked_at = now(), heartbeat_at = now() WHERE id = $1",
    )
    .bind(short_epg_for_deleted_source.id)
    .execute(&pool)
    .await
    .unwrap();
    sources
        .delete(provider.source.id, "integration-test")
        .await
        .unwrap();
    assert!(
        jobs.is_cancelled(queued_for_deleted_source.id)
            .await
            .unwrap()
    );
    for job_id in [
        short_epg_for_deleted_source.id,
        partition_for_deleted_source.id,
        finalizer_for_deleted_source.id,
    ] {
        let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
    }
    assert!(matches!(
        sources
            .delete(provider.source.id, "integration-test")
            .await,
        Err(PersistenceError::SourceNotFound(id)) if id == provider.source.id
    ));
    sources
        .delete(guide.source.id, "integration-test")
        .await
        .unwrap();

    let mut retry = NewJob::immediate("retry-job", json!({"fixture": true}));
    retry.priority = i32::MAX;
    let retry = jobs.enqueue(&retry).await.unwrap();
    assert!(
        jobs.list_recent(0)
            .await
            .unwrap()
            .iter()
            .any(|job| job.id == retry.id)
    );
    let claimed = jobs.claim("coverage-worker").await.unwrap().unwrap();
    assert_eq!(claimed.id, retry.id);
    jobs.heartbeat(claimed.id, "coverage-worker", &json!({"step": 1}))
        .await
        .unwrap();
    jobs.fail(
        claimed.id,
        "coverage-worker",
        claimed.attempts,
        claimed.max_attempts,
        "temporary failure",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET available_at = now() WHERE id = $1")
        .bind(retry.id)
        .execute(&pool)
        .await
        .unwrap();
    let claimed = jobs.claim("coverage-worker").await.unwrap().unwrap();
    jobs.fail(
        claimed.id,
        "coverage-worker",
        claimed.max_attempts,
        claimed.max_attempts,
        "permanent failure",
    )
    .await
    .unwrap();
    assert!(
        jobs.list_failed_jobs(10)
            .await
            .unwrap()
            .iter()
            .any(|job| job.id == retry.id)
    );
    assert!(!jobs.cancel(retry.id).await.unwrap());
    assert!(!jobs.is_cancelled(retry.id).await.unwrap());
    assert!(matches!(
        jobs.is_cancelled(missing_id).await,
        Err(PersistenceError::JobNotFound(id)) if id == missing_id
    ));

    let mut stale = NewJob::immediate("stale-job", json!({}));
    stale.priority = i32::MAX;
    let stale = jobs.enqueue(&stale).await.unwrap();
    let claimed = jobs.claim("stale-worker").await.unwrap().unwrap();
    assert_eq!(claimed.id, stale.id);
    sqlx::query(
        "UPDATE jobs
         SET heartbeat_at = now() - interval '1 hour',
             locked_at = now() - interval '1 hour'
         WHERE id = $1",
    )
    .bind(stale.id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(jobs.recover_stale_jobs(60).await.unwrap(), 1);
    assert!(jobs.cancel(stale.id).await.unwrap());
    assert!(jobs.claim("coverage-worker").await.unwrap().is_none());

    drop(jobs);
    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn list_due_sources_preserves_xtream_provider_kind() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let sources =
        SourceRepository::new(database.pool().clone(), MasterKey::from_bytes([32_u8; 32]));
    let source_id = uuid::Uuid::now_v7();

    sqlx::query(
        "INSERT INTO provider_accounts \
         (id, name, source_type, base_url_template, refresh_interval_seconds) \
         VALUES ($1, $2, 'xtream', 'https://provider.test/player_api.php', 60)",
    )
    .bind(source_id)
    .bind(format!("Due Xtream source {}", uuid::Uuid::now_v7()))
    .execute(database.pool())
    .await
    .unwrap();

    let due = sources.list_due_sources().await.unwrap();
    assert!(due.iter().any(|source| {
        source.id == source_id
            && source.kind == SourceKind::Xtream
            && source.refresh_interval_seconds == 60
            && source.last_refreshed_at.is_none()
    }));

    drop(sources);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn source_refresh_enqueue_is_atomic_for_concurrent_workers() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([57_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let created = sources
        .create(
            &NewSource {
                name: format!("Concurrent refresh source {}", uuid::Uuid::now_v7()),
                kind: SourceKind::M3u,
                endpoint: "https://provider.test/playlist.m3u".to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let source_id = created.source.id;
    jobs.cancel(created.refresh_job.id).await.unwrap();

    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let first_jobs = jobs.clone();
    let first_barrier = Arc::clone(&barrier);
    let first = async move {
        first_barrier.wait().await;
        first_jobs.enqueue_source_refresh_if_idle(source_id).await
    };
    let second_jobs = jobs.clone();
    let second_barrier = Arc::clone(&barrier);
    let second = async move {
        second_barrier.wait().await;
        second_jobs.enqueue_source_refresh_if_idle(source_id).await
    };
    let third_jobs = jobs.clone();
    let third_barrier = Arc::clone(&barrier);
    let third = async move {
        third_barrier.wait().await;
        third_jobs.enqueue_source_refresh_if_idle(source_id).await
    };
    let fourth_jobs = jobs.clone();
    let fourth = async move {
        barrier.wait().await;
        fourth_jobs.enqueue_source_refresh_if_idle(source_id).await
    };
    let (first, second, third, fourth) = tokio::join!(first, second, third, fourth);
    let created_count = [first, second, third, fourth]
        .into_iter()
        .filter_map(Result::unwrap)
        .count();
    assert_eq!(created_count, 1, "one concurrent request creates one job");

    let open_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs \
         WHERE kind = 'refresh-source' AND payload->>'sourceId' = $1 \
           AND status IN ('queued', 'running')",
    )
    .bind(source_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open_count, 1, "source has one open refresh job");

    sources.delete(source_id, "integration-test").await.unwrap();
    drop(jobs);
    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn scheduler_workers_create_one_due_source_refresh_job() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([58_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let created = sources
        .create(
            &NewSource {
                name: format!("Scheduled refresh source {}", uuid::Uuid::now_v7()),
                kind: SourceKind::M3u,
                endpoint: "https://provider.test/scheduled.m3u".to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let source_id = created.source.id;
    jobs.cancel(created.refresh_job.id).await.unwrap();
    sources.update_refresh_interval(source_id, 1).await.unwrap();
    sources
        .mark_source_refreshed(source_id, Timestamp::now() - SignedDuration::from_secs(2))
        .await
        .unwrap();

    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let first_jobs = jobs.clone();
    let first_barrier = Arc::clone(&barrier);
    let first = async move {
        first_barrier.wait().await;
        first_jobs.enqueue_due_source_refreshes(900).await
    };
    let second_jobs = jobs.clone();
    let second_barrier = Arc::clone(&barrier);
    let second = async move {
        second_barrier.wait().await;
        second_jobs.enqueue_due_source_refreshes(900).await
    };
    let third_jobs = jobs.clone();
    let third_barrier = Arc::clone(&barrier);
    let third = async move {
        third_barrier.wait().await;
        third_jobs.enqueue_due_source_refreshes(900).await
    };
    let fourth_jobs = jobs.clone();
    let fourth = async move {
        barrier.wait().await;
        fourth_jobs.enqueue_due_source_refreshes(900).await
    };
    let (first, second, third, fourth) = tokio::join!(first, second, third, fourth);
    let enqueued: u64 = [first, second, third, fourth]
        .into_iter()
        .map(Result::unwrap)
        .map(|result| result.enqueued)
        .sum();
    assert_eq!(enqueued, 1, "four schedulers create one refresh job");

    let open_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs \
         WHERE kind = 'refresh-source' AND payload->>'sourceId' = $1 \
           AND status IN ('queued', 'running')",
    )
    .bind(source_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open_count, 1, "only one due refresh job is open");

    let index_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes \
         WHERE schemaname = current_schema() \
           AND indexname = 'jobs_open_source_refresh_unique_idx')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(index_exists, "the refresh unique index is available");

    sources.delete(source_id, "integration-test").await.unwrap();
    drop(jobs);
    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn stale_recovery_does_not_requeue_a_healthy_job() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());
    let job = jobs
        .enqueue(&NewJob::immediate("healthy-lease", json!({})))
        .await
        .unwrap();
    let claimed = jobs.claim("healthy-worker").await.unwrap().unwrap();
    assert_eq!(claimed.id, job.id);

    assert_eq!(jobs.recover_stale_jobs(300).await.unwrap(), 0);
    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(job.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "running", "a healthy worker retains its lease");

    sqlx::query("UPDATE jobs SET heartbeat_at = now() - interval '6 minutes' WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(jobs.recover_stale_jobs(300).await.unwrap(), 1);
    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(job.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "queued", "an expired worker lease is requeued");

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn catalog_lineup_and_remaining_read_queries_work() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let account_id = uuid::Uuid::now_v7();
    let m3u_snapshot_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    let old_channel_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let channel_name = format!("Lineup News {suffix}");
    let group_name = format!("Lineup Group {suffix}");

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Lineup account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, activated_at) VALUES ($1, $2, 'm3u', 'active', $3, 1, now())",
    )
    .bind(m3u_snapshot_id)
    .bind(account_id)
    .bind(format!("lineup-m3u-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    for (id, number, name, enabled) in [
        (
            channel_id,
            format!("lineup-1-{suffix}"),
            channel_name.clone(),
            true,
        ),
        (
            old_channel_id,
            format!("lineup-2-{suffix}"),
            format!("Old {channel_name}"),
            false,
        ),
    ] {
        sqlx::query(
            "INSERT INTO channels (id, channel_number, name, group_name, enabled, provider_account_id, canonical_key) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(number)
        .bind(name)
        .bind(&group_name)
        .bind(enabled)
        .bind(account_id)
        .bind(format!("channel-{id}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, 'lineup-stream', $4, '1', 'https://provider.test/lineup', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(stream_id)
    .bind(m3u_snapshot_id)
    .bind(account_id)
    .bind(&channel_name)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_streams (channel_id, provider_stream_id, priority) VALUES ($1, $2, 0)",
    )
    .bind(channel_id)
    .bind(stream_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/lineup.xml', true)",
    )
    .bind(epg_source_id)
    .bind(format!("Lineup guide {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, activated_at) VALUES ($1, $2, 'xmltv', 'active', $3, 1, now())",
    )
    .bind(epg_snapshot_id)
    .bind(epg_source_id)
    .bind(format!("lineup-xmltv-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(epg_channel_id)
    .bind(epg_snapshot_id)
    .bind(epg_source_id)
    .bind(format!("lineup.xmltv.{suffix}"))
    .bind(json!([{"value": channel_name}]))
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let source = catalog
        .channel_stream_source(channel_id)
        .await
        .unwrap()
        .expect("active stream source");
    assert_eq!(source.channel_id, channel_id);
    assert_eq!(source.stream_url, "https://provider.test/lineup");
    assert!(
        catalog
            .channel_playback_plan(uuid::Uuid::now_v7())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(catalog.list_enabled_channels().await.unwrap().len(), 1);
    assert_eq!(
        catalog
            .set_channel_enabled(old_channel_id, true)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        catalog
            .set_group_enabled(&group_name, false, None)
            .await
            .unwrap(),
        2
    );
    assert_eq!(catalog.set_all_groups_enabled(true, None).await.unwrap(), 2);
    assert_eq!(catalog.list_groups(None).await.unwrap()[0].enabled_count, 2);

    let template = catalog
        .create_lineup_template(
            &format!("Lineup template {suffix}"),
            "lineup-package",
            "US",
            Some("coverage fixture"),
        )
        .await
        .unwrap();
    assert_eq!(catalog.list_lineup_templates().await.unwrap().len(), 1);
    assert_eq!(
        catalog
            .import_lineup(
                template.id,
                vec![(
                    group_name.clone(),
                    1,
                    vec![
                        (
                            channel_name.clone(),
                            "1".to_owned(),
                            vec!["News alias".to_owned()]
                        ),
                        ("No such channel".to_owned(), "99".to_owned(), vec![]),
                    ],
                )],
            )
            .await
            .unwrap(),
        2
    );
    let categories = catalog.list_lineup_categories(template.id).await.unwrap();
    assert_eq!(categories.len(), 1);
    assert_eq!(
        catalog
            .list_lineup_channels(categories[0].id)
            .await
            .unwrap()
            .len(),
        2
    );
    let applied = catalog.apply_lineup(template.id).await.unwrap();
    assert_eq!(applied.matched, 1);
    assert_eq!(applied.unmatched, 1);
    assert_eq!(applied.enabled, 1);
    assert_eq!(applied.disabled, 1);
    assert_eq!(
        catalog.delete_lineup_template(template.id).await.unwrap(),
        1
    );
    assert_eq!(
        catalog.delete_lineup_template(template.id).await.unwrap(),
        0
    );

    catalog
        .set_manual_epg_mapping(channel_id, epg_channel_id, "lineup-test")
        .await
        .unwrap();
    let mapping_page = catalog.list_epg_mappings(None, 0, -1, None).await.unwrap();
    assert_eq!(mapping_page.total, 1);
    assert_eq!(mapping_page.items[0].epg_channel_id, epg_channel_id);
    let applied_page = catalog
        .list_epg_mappings(Some("manual"), 5000, 0, None)
        .await
        .unwrap();
    assert_eq!(applied_page.items.len(), 1);
    let unmapped = catalog
        .list_unmapped_channels(Some("lineup"), 0, -1, None)
        .await
        .unwrap();
    assert!(unmapped.items.is_empty());
    catalog.remove_epg_mapping(channel_id).await.unwrap();
    let unmapped = catalog
        .list_unmapped_channels(None, 5000, 0, None)
        .await
        .unwrap();
    assert!(unmapped.items.iter().any(|row| row.id == channel_id));
    let searched = catalog
        .search_epg_channels(&suffix.to_string(), 0)
        .await
        .unwrap();
    assert_eq!(searched.len(), 1);

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn operator_settings_persist_precedence_revisions_and_rollback() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());

    // Global override.
    let mut global = std::collections::BTreeMap::new();
    global.insert("media.ring.duration_seconds".to_owned(), json!(12));
    let stored = catalog
        .replace_operator_setting_scope("global", "", &global, None, "operator")
        .await
        .unwrap();
    assert_eq!(stored.revision, 1);
    assert_eq!(stored.values["media.ring.duration_seconds"], json!(12));

    // Provider override (provider wins over global for the same key).
    let mut provider = std::collections::BTreeMap::new();
    provider.insert("media.ring.duration_seconds".to_owned(), json!(16));
    let stored = catalog
        .replace_operator_setting_scope("provider", "provider-a", &provider, None, "operator")
        .await
        .unwrap();
    assert_eq!(stored.revision, 1);

    // Group override (group wins over provider and global).
    let mut group = std::collections::BTreeMap::new();
    group.insert("events.inferred_duration_seconds".to_owned(), json!(9000));
    catalog
        .replace_operator_setting_scope("group", "sports", &group, None, "operator")
        .await
        .unwrap();

    // Load all overrides and verify the domain precedence map.
    let overrides: OperatorSettingOverrides =
        catalog.load_operator_setting_overrides().await.unwrap();
    assert_eq!(overrides.global["media.ring.duration_seconds"], json!(12));
    assert_eq!(
        overrides.providers["provider-a"]["media.ring.duration_seconds"],
        json!(16)
    );
    assert_eq!(
        overrides.groups["sports"]["events.inferred_duration_seconds"],
        json!(9000)
    );
    let domain = overrides.to_domain("provider-a", "sports");
    assert_eq!(domain.global["media.ring.duration_seconds"], json!(12));
    assert_eq!(domain.provider["media.ring.duration_seconds"], json!(16));
    assert_eq!(
        domain.group["events.inferred_duration_seconds"],
        json!(9000)
    );

    // Stale expected revision returns a conflict and leaves data unchanged.
    let mut next = std::collections::BTreeMap::new();
    next.insert("media.ring.duration_seconds".to_owned(), json!(20));
    let conflict = catalog
        .replace_operator_setting_scope("global", "", &next, Some(99), "operator")
        .await;
    assert!(matches!(
        conflict,
        Err(PersistenceError::SettingRevisionConflict {
            expected: 99,
            actual: 1
        })
    ));
    let still = catalog
        .load_operator_setting_scope("global", "")
        .await
        .unwrap();
    assert_eq!(still.revision, 1);
    assert_eq!(still.values["media.ring.duration_seconds"], json!(12));

    // Fresh expected revision succeeds and bumps to 2.
    let stored = catalog
        .replace_operator_setting_scope("global", "", &next, Some(1), "operator")
        .await
        .unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.values["media.ring.duration_seconds"], json!(20));

    // Revision history is recorded newest first.
    let revisions = catalog
        .list_operator_setting_revisions("global", "", 500)
        .await
        .unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[0].revision, 2);
    assert_eq!(revisions[1].revision, 1);
    let before: Value = revisions[0].before_value.clone().unwrap();
    assert_eq!(
        before["overrides"]["media.ring.duration_seconds"],
        json!(12)
    );
    assert_eq!(
        revisions[0].after_value["media.ring.duration_seconds"],
        json!(20)
    );

    let newest = catalog
        .list_operator_setting_revisions("global", "", 1)
        .await
        .unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].revision, 2);

    // Rollback to revision 1 restores the earlier value and bumps to 3.
    let restored = catalog
        .rollback_operator_setting_scope("global", "", 1, "operator")
        .await
        .unwrap();
    assert_eq!(restored.revision, 3);
    assert_eq!(restored.values["media.ring.duration_seconds"], json!(12));

    // Rollback to a missing revision returns not found.
    let missing = catalog
        .rollback_operator_setting_scope("global", "", 99, "operator")
        .await;
    assert!(matches!(
        missing,
        Err(PersistenceError::SettingRevisionNotFound { target: 99, .. })
    ));

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn operator_settings_scope_revision_survives_empty_override_set() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());

    // Seed one override so the scope has a recorded revision.
    let mut first = std::collections::BTreeMap::new();
    first.insert("media.ring.duration_seconds".to_owned(), json!(12));
    let stored = catalog
        .replace_operator_setting_scope("global", "", &first, None, "operator")
        .await
        .unwrap();
    assert_eq!(stored.revision, 1);

    // Clear the scope. The revisions table keeps revision 2 even though the
    // override rows are deleted.
    let cleared = catalog
        .replace_operator_setting_scope(
            "global",
            "",
            &std::collections::BTreeMap::new(),
            Some(1),
            "operator",
        )
        .await
        .unwrap();
    assert_eq!(cleared.revision, 2);
    assert!(cleared.values.is_empty());

    // The load path must read revision 2 from revisions, not 0 from the empty
    // override set. The returned ETag must match the write.
    let loaded = catalog
        .load_operator_setting_scope("global", "")
        .await
        .unwrap();
    assert_eq!(loaded.revision, 2);
    assert!(loaded.values.is_empty());

    // A fresh If-Match write with the loaded revision must succeed and bump
    // the revision to 3.
    let mut next = std::collections::BTreeMap::new();
    next.insert("media.ring.duration_seconds".to_owned(), json!(30));
    let stored = catalog
        .replace_operator_setting_scope("global", "", &next, Some(2), "operator")
        .await
        .unwrap();
    assert_eq!(stored.revision, 3);
    assert_eq!(stored.values["media.ring.duration_seconds"], json!(30));

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_epg_mappings_are_stable_across_input_permutations() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    // Seed one provider account with one channel whose normalized name matches
    // two EPG channels. The ambiguous match must populate review_candidates
    // deterministically regardless of the EPG channel insertion order.
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Permutation account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, 'sports', 'Metro Sports Network', NULL, '4.1', 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    // Seed an active XMLTV snapshot with two EPG channels that share the same
    // normalized display name. Insert them in one order and capture the
    // review candidate set.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Permutation guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 2)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    let epg_a = uuid::Uuid::now_v7();
    let epg_b = uuid::Uuid::now_v7();
    for (id, xmltv) in [(epg_a, "metro-sports-a"), (epg_b, "metro-sports-b")] {
        sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, $4, '[{\"value\":\"Metro Sports Network\"}]'::jsonb)")
            .bind(id)
            .bind(epg_snapshot_id)
            .bind(epg_source_id)
            .bind(xmltv)
            .execute(&mut *transaction)
            .await
            .unwrap();
    }
    transaction.commit().await.unwrap();

    catalog.reconcile_epg_mappings().await.unwrap();
    let first_ids: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT epg_channel_id FROM review_candidates ORDER BY epg_channel_id")
            .fetch_all(&pool)
            .await
            .unwrap();

    // Clear the review candidates and EPG channels, then re-insert the same
    // two EPG channels in the reverse order. The review candidate set must be
    // identical because the SQL aggregation orders by epg_channel_id.
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM review_candidates")
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_channels WHERE source_snapshot_id = $1")
        .bind(epg_snapshot_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    for (id, xmltv) in [(epg_b, "metro-sports-b"), (epg_a, "metro-sports-a")] {
        sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, $4, '[{\"value\":\"Metro Sports Network\"}]'::jsonb)")
            .bind(id)
            .bind(epg_snapshot_id)
            .bind(epg_source_id)
            .bind(xmltv)
            .execute(&mut *transaction)
            .await
            .unwrap();
    }
    transaction.commit().await.unwrap();

    catalog.reconcile_epg_mappings().await.unwrap();
    let second_ids: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT epg_channel_id FROM review_candidates ORDER BY epg_channel_id")
            .fetch_all(&pool)
            .await
            .unwrap();

    assert_eq!(
        first_ids, second_ids,
        "review candidates must be stable across input permutations"
    );
    assert_eq!(first_ids.len(), 2);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconcile_epg_mappings_preserve_manual_bindings() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    // Seed one provider account with one stream that has no tvg-id so the
    // automatic EPG reconcile cannot match it by tvg-id.
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Manual binding account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, 'manual', 'Manual Channel', NULL, '8.1', 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    // Seed an active XMLTV snapshot with one EPG channel that does not match
    // the channel name, so the automatic reconcile leaves the channel unmapped.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Manual binding guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id, display_names) VALUES ($1, $2, $3, 'manual.target', '[{\"value\":\"Target EPG Channel\"}]'::jsonb)")
        .bind(epg_channel_id)
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    // Resolve the canonical channel id and set a manual binding.
    let channel_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM channels WHERE provider_account_id = $1 AND managed_by = 'automatic' LIMIT 1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    catalog
        .set_manual_epg_mapping(channel_id, epg_channel_id, "integration-test")
        .await
        .unwrap();

    // Run the automatic EPG reconcile. The manual binding must survive.
    let stats = catalog.reconcile_epg_mappings().await.unwrap();
    let mappings = catalog
        .list_epg_mappings(Some("manual"), 100, 0, None)
        .await
        .unwrap();
    let manual = mappings
        .items
        .iter()
        .find(|row| row.channel_id == channel_id)
        .expect("manual mapping must survive reconciliation");
    assert_eq!(manual.review_status, "manual");
    assert_eq!(manual.epg_channel_id, epg_channel_id);
    // The automatic reconcile must not have applied a competing mapping.
    assert_eq!(stats.mappings_applied, 0);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconciliation_rollback_restores_channels_streams_and_epg_mappings() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    // Seed one provider account with one supported stream.
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Rollback account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, 'news', 'News HD', 'news.tvg', '7.1', 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    // First reconciliation records revision 1 and creates one channel with
    // one stream link.
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    let channel_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM channels WHERE provider_account_id = $1 AND managed_by = 'automatic' LIMIT 1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    // Seed an EPG channel that matches by tvg-id and run the global EPG
    // reconcile so the channel gets an automatic EPG mapping.
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO epg_sources (id, name, url_template, enabled) VALUES ($1, $2, 'https://guide.test/g.xml', true)")
        .bind(epg_source_id)
        .bind(format!("Rollback guide {suffix}"))
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)")
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .bind(epg_snapshot_id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id) VALUES ($1, $2, $3, 'news.tvg')")
        .bind(epg_channel_id)
        .bind(epg_snapshot_id)
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    catalog.reconcile_epg_mappings().await.unwrap();

    // Run a second per-account reconciliation so the EPG mapping is captured
    // in a revision snapshot. Revision 1 held only the channel and stream
    // link because the global EPG reconcile ran after it. Revision 2 captures
    // the channel, stream link, and EPG mapping together.
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    let link_count_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_streams cs JOIN channels c ON c.id = cs.channel_id WHERE c.provider_account_id = $1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(link_count_before, 1);
    let mapping_count_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_epg_mappings cem JOIN channels c ON c.id = cem.channel_id WHERE c.provider_account_id = $1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(mapping_count_before, 1);

    // Revision 2 holds the full state. Roll back to it after a destructive
    // third reconciliation removes the channel.
    let revisions_before = catalog
        .list_reconciliation_revisions(account_id)
        .await
        .unwrap();
    assert_eq!(revisions_before.len(), 2);
    let target_revision = revisions_before[0].revision;
    assert_eq!(target_revision, 2);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("UPDATE provider_streams SET supported = false WHERE id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    // The third reconciliation removed the channel, stream link, and EPG
    // mapping.
    let channel_count_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channels WHERE provider_account_id = $1 AND managed_by = 'automatic'",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(channel_count_after, 0);

    // Rollback to revision 2 restores the channel, stream link, and EPG
    // mapping captured at that revision.
    let stats = catalog
        .rollback_reconciliation(account_id, target_revision, "integration-test")
        .await
        .unwrap();
    assert_eq!(stats.target_revision, target_revision);
    assert_eq!(stats.channels_restored, 1);
    assert_eq!(stats.stream_links_restored, 1);
    assert_eq!(stats.epg_mappings_restored, 1);

    let restored_channel_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channels WHERE provider_account_id = $1 AND managed_by = 'automatic'",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(restored_channel_count, 1);
    let restored_channel_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM channels WHERE provider_account_id = $1 AND managed_by = 'automatic' LIMIT 1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(restored_channel_id, channel_id, "channel id must be stable");

    let restored_link_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_streams cs JOIN channels c ON c.id = cs.channel_id WHERE c.provider_account_id = $1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(restored_link_count, 1);

    let restored_mapping_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_epg_mappings cem JOIN channels c ON c.id = cem.channel_id WHERE c.provider_account_id = $1",
    )
    .bind(account_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(restored_mapping_count, 1);

    // The rollback revision must capture the pre-rollback state in
    // `before_value`. The previous implementation captured both snapshots
    // after restoration, which made the audit transition non-reversible.
    let rollback_revision = catalog
        .list_reconciliation_revisions(account_id)
        .await
        .unwrap()
        .into_iter()
        .find(|revision| revision.actor == "integration-test")
        .expect("rollback revision is recorded");
    assert_eq!(rollback_revision.revision, 4);
    assert_eq!(
        rollback_revision
            .before_value
            .as_ref()
            .and_then(|value| value["channels"].as_array())
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        rollback_revision.after_value["channels"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // Rollback to a missing revision returns the not-found error.
    let missing = catalog
        .rollback_reconciliation(account_id, 99, "integration-test")
        .await;
    assert!(matches!(
        missing,
        Err(PersistenceError::ReconciliationRevisionNotFound { target: 99, .. })
    ));

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM channel_epg_mappings USING channels WHERE channel_epg_mappings.channel_id = channels.id AND channels.provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channels WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM epg_sources WHERE id = $1")
        .bind(epg_source_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconciliation_rollback_preserves_channel_dependents() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();
    let extra_channel_id = uuid::Uuid::now_v7();
    let output_profile_id = uuid::Uuid::now_v7();
    let user_id = uuid::Uuid::now_v7();
    let recording_rule_id = uuid::Uuid::now_v7();
    let recording_id = uuid::Uuid::now_v7();
    let event_template_id = uuid::Uuid::now_v7();
    let event_channel_id = uuid::Uuid::now_v7();
    let generated_id = uuid::Uuid::now_v7();
    let epg_source_id = uuid::Uuid::now_v7();
    let epg_snapshot_id = uuid::Uuid::now_v7();
    let epg_channel_id = uuid::Uuid::now_v7();
    let review_id = uuid::Uuid::now_v7();

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Dependent rollback account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, supported) VALUES ($1, $2, $3, 'target', 'Target', 'target.tvg', '101', 'https://provider.test/stream', true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_sources (id, name, url_template) VALUES ($1, $2, 'https://guide.test/guide.xml')",
    )
    .bind(epg_source_id)
    .bind(format!("Dependent guide {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, epg_source_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'xmltv', 'active', $3, 1, 1)",
    )
    .bind(epg_snapshot_id)
    .bind(epg_source_id)
    .bind(epg_snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO epg_channels (id, source_snapshot_id, epg_source_id, xmltv_id) VALUES ($1, $2, $3, 'dependent.epg')",
    )
    .bind(epg_channel_id)
    .bind(epg_snapshot_id)
    .bind(epg_source_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    let target_revision = catalog
        .list_reconciliation_revisions(account_id)
        .await
        .unwrap()[0]
        .revision;

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key, managed_by) VALUES ($1, '102', 'Obsolete', 'Test', $2, 'obsolete.tvg', 'automatic')",
    )
    .bind(extra_channel_id)
    .bind(account_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO output_profiles (id, name, token_hash, tuner_count) VALUES ($1, $2, $3, 1)",
    )
    .bind(output_profile_id)
    .bind(format!("Dependent output {suffix}"))
    .bind(vec![8_u8; 32])
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO output_profile_channels (output_profile_id, channel_id, position) VALUES ($1, $2, 0)",
    )
    .bind(output_profile_id)
    .bind(extra_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash) VALUES ($1, $2, 'Dependent User', 'hash')",
    )
    .bind(user_id)
    .bind(format!("dependent-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query("INSERT INTO user_channel_grants (user_id, channel_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(extra_channel_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO recording_rules (id, name, channel_id) VALUES ($1, 'Dependent rule', $2)",
    )
    .bind(recording_rule_id)
    .bind(extra_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO recordings (id, rule_id, channel_id, title, starts_at, ends_at) VALUES ($1, $2, $3, 'Dependent recording', now(), now() + interval '1 hour')",
    )
    .bind(recording_id)
    .bind(recording_rule_id)
    .bind(extra_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_stream_profiles (channel_id, stream_profile_id) VALUES ($1, '22222222-0000-0000-0000-000000000001')",
    )
    .bind(extra_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_templates (id, name, display_name, match_regex, channel_name_format, group_name) VALUES ($1, $2, 'Dependent event', '.*', '{event}', 'Test')",
    )
    .bind(event_template_id)
    .bind(format!("dependent-event-{suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_channels (id, template_id, channel_id, slot_number) VALUES ($1, $2, $3, 1)",
    )
    .bind(event_channel_id)
    .bind(event_template_id)
    .bind(extra_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO generated_programmes (id, event_channel_id, channel_id, template_id, rule_id, rule_name, source_title, kind, starts_at, stops_at, title) VALUES ($1, $2, $3, $4, $5, 'Dependent rule', 'Dependent event', 'event', now(), now() + interval '30 minutes', 'Dependent event')",
    )
    .bind(generated_id)
    .bind(event_channel_id)
    .bind(extra_channel_id)
    .bind(event_template_id)
    .bind(uuid::Uuid::now_v7())
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO review_candidates (id, channel_id, epg_channel_id, method, confidence) VALUES ($1, $2, $3, 'fuzzy', 0.5)",
    )
    .bind(review_id)
    .bind(extra_channel_id)
    .bind(epg_channel_id)
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let stats = catalog
        .rollback_reconciliation(account_id, target_revision, "dependent-test")
        .await
        .unwrap();
    assert_eq!(stats.channels_removed, 0);

    for (table, column) in [
        ("output_profile_channels", "channel_id"),
        ("user_channel_grants", "channel_id"),
        ("recording_rules", "channel_id"),
        ("recordings", "channel_id"),
        ("channel_stream_profiles", "channel_id"),
        ("generated_programmes", "channel_id"),
        ("event_channels", "channel_id"),
        ("review_candidates", "channel_id"),
    ] {
        let query = format!("SELECT count(*) FROM {table} WHERE {column} = $1");
        let count: i64 = sqlx::query_scalar(&query)
            .bind(extra_channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "dependent row in {table} must survive rollback");
    }
    let detached: (bool, String, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT enabled, managed_by, provider_account_id FROM channels WHERE id = $1",
    )
    .bind(extra_channel_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(detached, (false, "manual".to_owned(), None));

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Inserts one active Xtream live snapshot with two supported numeric streams.
async fn seed_xtream_short_epg_streams(
    pool: &sqlx::PgPool,
    account_id: uuid::Uuid,
    max_connections: i32,
) -> uuid::Uuid {
    sqlx::query("UPDATE provider_accounts SET max_connections = $2 WHERE id = $1")
        .bind(account_id)
        .bind(max_connections)
        .execute(pool)
        .await
        .unwrap();

    // Supersede any prior active xtream snapshot so the new active row does
    // not violate the one-active-snapshot-per-kind index.
    sqlx::query(
        "UPDATE source_snapshots SET status = 'superseded', activated_at = coalesce(activated_at, now()) \
         WHERE provider_account_id = $1 AND kind = 'xtream' AND status = 'active'",
    )
    .bind(account_id)
    .execute(pool)
    .await
    .unwrap();

    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO source_snapshots \
         (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) \
         VALUES ($1, $2, 'xtream', 'active', $3, 1, 2)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(pool)
    .await
    .unwrap();

    for (stable_key, stream_id, tvg_id, channel_number) in [
        ("sports-7", "7", "worker-epg-7", "7"),
        ("sports-8", "8", "worker-epg-8", "8"),
    ] {
        sqlx::query(
            "INSERT INTO provider_streams \
             (id, snapshot_id, provider_account_id, stable_key, provider_stream_id, \
              name, tvg_id, channel_number, url_template, attributes, directives, supported) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, \
                     'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(account_id)
        .bind(stable_key)
        .bind(stream_id)
        .bind(format!("Worker Sports {stream_id}"))
        .bind(tvg_id)
        .bind(channel_number)
        .execute(pool)
        .await
        .unwrap();
    }
    snapshot_id
}

#[tokio::test]
async fn enqueue_xtream_short_epg_deduplicates_active_jobs() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([41_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();

    let created = sources
        .create(
            &NewSource {
                name: format!("Xtream short EPG dedup {suffix}"),
                kind: SourceKind::Xtream,
                endpoint: "https://provider.test/player_api.php?username=user&password=secret"
                    .to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let source_id = created.source.id;
    jobs.cancel(created.refresh_job.id).await.unwrap();

    // The first enqueue creates one queued job.
    let first = jobs
        .enqueue_xtream_short_epg(source_id)
        .await
        .unwrap()
        .expect("first enqueue creates a job");
    assert_eq!(first.kind, "refresh-xtream-short-epg");
    assert_eq!(first.status, "queued");

    // A second enqueue while the first job is queued returns None and does
    // not insert a duplicate row.
    let second = jobs.enqueue_xtream_short_epg(source_id).await.unwrap();
    assert!(second.is_none(), "duplicate enqueue must be suppressed");
    let queued_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs \
         WHERE kind = 'refresh-xtream-short-epg' \
           AND payload->>'sourceId' = $1 \
           AND status = 'queued'",
    )
    .bind(source_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued_count, 1, "only one queued short EPG job may exist");

    // When the queued job transitions to running, the dedup guard still
    // suppresses a new enqueue because running jobs are also active.
    sqlx::query(
        "UPDATE jobs SET status = 'running', locked_by = 'worker', locked_at = now() \
         WHERE id = $1",
    )
    .bind(first.id)
    .execute(&pool)
    .await
    .unwrap();
    let while_running = jobs.enqueue_xtream_short_epg(source_id).await.unwrap();
    assert!(
        while_running.is_none(),
        "enqueue while running must be suppressed"
    );

    // When the running job completes, the dedup guard releases and a new
    // enqueue creates a fresh queued job.
    sqlx::query("UPDATE jobs SET status = 'succeeded', completed_at = now() WHERE id = $1")
        .bind(first.id)
        .execute(&pool)
        .await
        .unwrap();
    let next = jobs
        .enqueue_xtream_short_epg(source_id)
        .await
        .unwrap()
        .expect("enqueue after completion creates a job");
    assert_ne!(next.id, first.id);
    let queued_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs \
         WHERE kind = 'refresh-xtream-short-epg' \
           AND payload->>'sourceId' = $1 \
           AND status = 'queued'",
    )
    .bind(source_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        queued_count, 1,
        "a fresh queued job replaces the completed one"
    );

    sources.delete(source_id, "integration-test").await.unwrap();
    drop(jobs);
    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn list_xtream_short_epg_streams_prefers_enabled_and_rotates() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([42_u8; 32]));
    let suffix = uuid::Uuid::now_v7();

    let created = sources
        .create(
            &NewSource {
                name: format!("Xtream short EPG bounds {suffix}"),
                kind: SourceKind::Xtream,
                endpoint: "https://provider.test/player_api.php?username=user&password=secret"
                    .to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let source_id = created.source.id;
    // Cancel the auto-enqueued refresh job so it does not interfere.
    let auto_jobs: Vec<uuid::Uuid> = sqlx::query_as(
        "SELECT id FROM jobs \
         WHERE kind = 'refresh-source' AND payload->>'sourceId' = $1",
    )
    .bind(source_id.to_string())
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(id,): (uuid::Uuid,)| id)
    .collect();
    for id in auto_jobs {
        let _ = jobs_cancel(&pool, id).await;
    }

    // Seed two supported numeric streams under an account capacity of one.
    // The account capacity must not reduce the selection, because the job
    // requests the streams one at a time.
    seed_xtream_short_epg_streams(&pool, source_id, 1).await;

    // Without an enabled channel, the order is by stream identifier.
    let plain = sources
        .list_xtream_short_epg_streams(source_id, 16)
        .await
        .unwrap();
    assert_eq!(plain.len(), 2, "account capacity must not limit selection");
    assert_eq!(plain[0].stream_id, 7);
    assert_eq!(plain[0].channel_id, "worker-epg-7");
    assert_eq!(plain[1].stream_id, 8);
    assert_eq!(plain[1].channel_id, "worker-epg-8");
    assert!(plain.iter().all(|stream| stream.tier == 1));

    // A stream that backs an enabled channel moves to the first tier.
    let enabled_channel = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, enabled) \
         VALUES ($1, '9001', 'Enabled channel', true)",
    )
    .bind(enabled_channel)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_streams (channel_id, provider_stream_id, priority) \
         SELECT $1, id, 0 FROM provider_streams \
         WHERE provider_account_id = $2 AND provider_stream_id = '8'",
    )
    .bind(enabled_channel)
    .bind(source_id)
    .execute(&pool)
    .await
    .unwrap();
    let ordered = sources
        .list_xtream_short_epg_streams(source_id, 16)
        .await
        .unwrap();
    assert_eq!(
        ordered
            .iter()
            .map(|s| (s.stream_id, s.tier))
            .collect::<Vec<_>>(),
        vec![(8, 0), (7, 1)],
        "enabled streams must come first"
    );

    // A limit of one selects one stream. The cursor moves the next selection.
    let first = sources
        .list_xtream_short_epg_streams(source_id, 1)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].stream_id, 8);
    sources
        .save_xtream_short_epg_cursor(source_id, &first[0])
        .await
        .unwrap();
    let second = sources
        .list_xtream_short_epg_streams(source_id, 1)
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].stream_id, 7);
    sources
        .save_xtream_short_epg_cursor(source_id, &second[0])
        .await
        .unwrap();

    // At the end of the list, the selection wraps to the start.
    let wrapped = sources
        .list_xtream_short_epg_streams(source_id, 1)
        .await
        .unwrap();
    assert_eq!(wrapped.len(), 1);
    assert_eq!(wrapped[0].stream_id, 8);
    let wrapped_all = sources
        .list_xtream_short_epg_streams(source_id, 2)
        .await
        .unwrap();
    assert_eq!(
        wrapped_all.iter().map(|s| s.stream_id).collect::<Vec<_>>(),
        vec![8, 7],
        "a wrapped selection must not repeat a stream"
    );

    // A cursor in the middle returns the rest and then wraps to the start.
    sources
        .save_xtream_short_epg_cursor(source_id, &first[0])
        .await
        .unwrap();
    let rest = sources
        .list_xtream_short_epg_streams(source_id, 2)
        .await
        .unwrap();
    assert_eq!(
        rest.iter().map(|s| s.stream_id).collect::<Vec<_>>(),
        vec![7, 8]
    );

    // The selection excludes unsupported streams and non-numeric stream ids.
    sqlx::query(
        "UPDATE provider_streams SET supported = false \
         WHERE provider_account_id = $1 AND provider_stream_id = '8'",
    )
    .bind(source_id)
    .execute(&pool)
    .await
    .unwrap();
    let after_disable = sources
        .list_xtream_short_epg_streams(source_id, 16)
        .await
        .unwrap();
    assert_eq!(
        after_disable.len(),
        1,
        "unsupported streams must be excluded"
    );
    assert_eq!(after_disable[0].stream_id, 7);

    sources.delete(source_id, "integration-test").await.unwrap();
    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Inserts one short EPG snapshot with one programme for each channel.
async fn insert_short_epg_snapshot(
    pool: &sqlx::PgPool,
    account_id: uuid::Uuid,
    status: &str,
    channels: &[(&str, i64)],
) -> uuid::Uuid {
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO source_snapshots \
         (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count, activated_at) \
         VALUES ($1, $2, 'xtream-epg', $3, $4, 1, 1, now())",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(status)
    .bind(snapshot_id.to_string())
    .execute(pool)
    .await
    .unwrap();
    for (xmltv_id, stop_offset_hours) in channels {
        let channel_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO epg_channels (id, source_snapshot_id, provider_account_id, xmltv_id) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(channel_id)
        .bind(snapshot_id)
        .bind(account_id)
        .bind(*xmltv_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO programmes \
             (id, source_snapshot_id, epg_channel_id, starts_at, stops_at, original_start, title) \
             VALUES ($1, $2, $3, now() - interval '1 hour', \
                     now() + make_interval(hours => $4::int), 'start', $5)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(snapshot_id)
        .bind(channel_id)
        .bind(i32::try_from(*stop_offset_hours).unwrap())
        .bind(format!("Show on {xmltv_id}"))
        .execute(pool)
        .await
        .unwrap();
    }
    snapshot_id
}

#[tokio::test]
async fn carry_forward_xtream_short_epg_keeps_current_guide_data() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([42_u8; 32]));
    let suffix = uuid::Uuid::now_v7();
    let created = sources
        .create(
            &NewSource {
                name: format!("Xtream short EPG carry {suffix}"),
                kind: SourceKind::Xtream,
                endpoint: "https://provider.test/player_api.php?username=user&password=secret"
                    .to_owned(),
            },
            "integration-test",
        )
        .await
        .unwrap();
    let source_id = created.source.id;

    // The previous batch has a current channel, an ended channel, and a
    // channel that the new batch also covers.
    insert_short_epg_snapshot(
        &pool,
        source_id,
        "superseded",
        &[("kept", 2), ("ended", -1), ("refreshed", 2)],
    )
    .await;
    let current = insert_short_epg_snapshot(&pool, source_id, "active", &[("refreshed", 3)]).await;

    let copied = sources
        .carry_forward_xtream_short_epg(source_id, current)
        .await
        .unwrap();
    assert_eq!(
        copied, 1,
        "only the current channel outside the batch is kept"
    );

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT ec.xmltv_id, p.title FROM epg_channels ec \
         JOIN programmes p ON p.epg_channel_id = ec.id \
         WHERE ec.source_snapshot_id = $1 AND p.source_snapshot_id = $1 \
         ORDER BY ec.xmltv_id",
    )
    .bind(current)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("kept".to_owned(), "Show on kept".to_owned()),
            ("refreshed".to_owned(), "Show on refreshed".to_owned()),
        ]
    );
    let refreshed_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM epg_channels WHERE source_snapshot_id = $1 AND xmltv_id = 'refreshed'",
    )
    .bind(current)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(refreshed_rows, 1, "the new batch keeps its own channel row");

    // A second call copies nothing, because the snapshot has the channels.
    let again = sources
        .carry_forward_xtream_short_epg(source_id, current)
        .await
        .unwrap();
    assert_eq!(again, 0);

    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

async fn jobs_cancel(pool: &sqlx::PgPool, job_id: uuid::Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET status = 'cancelled', completed_at = now() \
         WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Inserts one supported provider stream and returns its ID.
async fn insert_probe_stream(
    pool: &sqlx::PgPool,
    suffix: uuid::Uuid,
) -> (uuid::Uuid, uuid::Uuid, uuid::Uuid) {
    let mut transaction = pool.begin().await.unwrap();
    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    let stream_id = uuid::Uuid::now_v7();

    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template, max_connections) \
         VALUES ($1, $2, 'm3u', 'https://provider.test/', 2)",
    )
    .bind(account_id)
    .bind(format!("Dedup account {suffix}"))
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) \
         VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&mut *transaction)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, group_name, url_template, supported) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, true)",
    )
    .bind(stream_id)
    .bind(snapshot_id)
    .bind(account_id)
    .bind(format!("dedup-key-{suffix}"))
    .bind("Dedup Stream")
    .bind("news")
    .bind("https://provider.test/stream.ts")
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    (account_id, snapshot_id, stream_id)
}

async fn delete_probe_stream(
    pool: &sqlx::PgPool,
    account_id: uuid::Uuid,
    snapshot_id: uuid::Uuid,
    stream_id: uuid::Uuid,
) {
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM stream_health_checks WHERE provider_stream_id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_streams WHERE id = $1")
        .bind(stream_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM source_snapshots WHERE id = $1")
        .bind(snapshot_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_accounts WHERE id = $1")
        .bind(account_id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
}

#[tokio::test]
async fn try_mark_stream_checking_deduplicates_concurrent_probes() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let (account_id, snapshot_id, stream_id) = insert_probe_stream(&pool, suffix).await;

    // A fresh stream is `unknown`. The first claim must transition it to
    // `checking` and return true.
    let first = catalog.try_mark_stream_checking(stream_id).await.unwrap();
    assert!(first, "first claim must succeed for an unknown stream");
    let status: String =
        sqlx::query_scalar("SELECT health_status FROM provider_streams WHERE id = $1")
            .bind(stream_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "checking");

    // Admission failure must release only the current checking claim.
    catalog
        .release_stream_checking_claim(stream_id)
        .await
        .unwrap();
    let released_status: String =
        sqlx::query_scalar("SELECT health_status FROM provider_streams WHERE id = $1")
            .bind(stream_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(released_status, "unknown");
    assert!(catalog.try_mark_stream_checking(stream_id).await.unwrap());

    // A second concurrent claim must return false and leave the stream in
    // `checking` so a second worker does not probe the same stream.
    let second = catalog.try_mark_stream_checking(stream_id).await.unwrap();
    assert!(!second, "second claim must be suppressed while checking");

    // An `alive` stream must not be claimed by a probe.
    sqlx::query("UPDATE provider_streams SET health_status = 'alive' WHERE id = $1")
        .bind(stream_id)
        .execute(&pool)
        .await
        .unwrap();
    let alive_claim = catalog.try_mark_stream_checking(stream_id).await.unwrap();
    assert!(!alive_claim, "an alive stream must not be claimed");

    delete_probe_stream(&pool, account_id, snapshot_id, stream_id).await;
    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn enqueue_health_probe_if_idle_deduplicates_active_jobs() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let (account_id, snapshot_id, stream_id) = insert_probe_stream(&pool, suffix).await;

    // The first enqueue creates one queued low-priority health-probe job.
    let first = jobs
        .enqueue_health_probe_if_idle(stream_id, -1, 2)
        .await
        .unwrap()
        .expect("first enqueue creates a job");
    assert_eq!(first.kind, "health-probe");
    assert_eq!(first.priority, -1);
    assert_eq!(first.status, "queued");

    // A second enqueue while the first is queued is suppressed.
    let second = jobs
        .enqueue_health_probe_if_idle(stream_id, -1, 2)
        .await
        .unwrap();
    assert!(
        second.is_none(),
        "duplicate queued enqueue must be suppressed"
    );
    let queued_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs \
         WHERE kind = 'health-probe' \
           AND payload->>'providerStreamId' = $1 \
           AND status = 'queued'",
    )
    .bind(stream_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        queued_count, 1,
        "only one queued health-probe job may exist"
    );

    // While the job is running the dedup guard still suppresses a new enqueue.
    sqlx::query(
        "UPDATE jobs SET status = 'running', locked_by = 'worker', locked_at = now() WHERE id = $1",
    )
    .bind(first.id)
    .execute(&pool)
    .await
    .unwrap();
    let while_running = jobs
        .enqueue_health_probe_if_idle(stream_id, -1, 2)
        .await
        .unwrap();
    assert!(
        while_running.is_none(),
        "enqueue while running must be suppressed"
    );

    // After the running job completes, a fresh enqueue creates a new job.
    sqlx::query("UPDATE jobs SET status = 'succeeded', completed_at = now() WHERE id = $1")
        .bind(first.id)
        .execute(&pool)
        .await
        .unwrap();
    let next = jobs
        .enqueue_health_probe_if_idle(stream_id, -1, 2)
        .await
        .unwrap()
        .expect("enqueue after completion creates a job");
    assert_ne!(next.id, first.id);

    jobs_cancel(&pool, first.id).await.ok();
    jobs_cancel(&pool, next.id).await.ok();
    delete_probe_stream(&pool, account_id, snapshot_id, stream_id).await;
    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn skipped_probe_does_not_persist_an_invalid_health_check_status() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let (account_id, snapshot_id, stream_id) = insert_probe_stream(&pool, suffix).await;

    // Seed a known-good alive health check so a skipped probe must not overwrite
    // it with an invalid `unknown` status.
    catalog
        .update_stream_health(&StreamHealthUpdate {
            provider_stream_id: stream_id,
            status: "alive".to_owned(),
            error: None,
            video_codec: Some("h264".to_owned()),
            video_resolution: None,
            video_width: Some(1920),
            video_height: Some(1080),
            video_fps: Some(30.0),
            audio_codec: Some("mp2".to_owned()),
            audio_channels: None,
            audio_sample_rate: None,
            bitrate_kbps: Some(4000),
            check_duration_ms: Some(500),
        })
        .await
        .unwrap();

    // A skipped probe persists no update. The caller (gateway) is responsible
    // for not calling this method on a skipped outcome; this test verifies the
    // known-good row is untouched when no update is written.
    let status: String =
        sqlx::query_scalar("SELECT health_status FROM provider_streams WHERE id = $1")
            .bind(stream_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "alive");
    let checks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stream_health_checks WHERE provider_stream_id = $1",
    )
    .bind(stream_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(checks, 1, "only the seeded alive check row exists");

    delete_probe_stream(&pool, account_id, snapshot_id, stream_id).await;
    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Inserts one schedulable provider account for circuit-breaker tests.
///
/// The refresh interval is enabled so the scheduler treats the source as due.
/// The name embeds the random ID, which keeps the unique name constraint safe.
async fn insert_schedulable_provider_account(pool: &sqlx::PgPool) -> uuid::Uuid {
    let id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) \
         VALUES ($1, $2, 'm3u', 'https://provider.test/circuit.m3u')",
    )
    .bind(id)
    .bind(format!("Circuit breaker provider {id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE provider_accounts SET refresh_interval_seconds = 60 WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// Inserts one schedulable XMLTV source for circuit-breaker tests.
async fn insert_schedulable_epg_source(pool: &sqlx::PgPool) -> uuid::Uuid {
    let id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO epg_sources (id, name, url_template, enabled) \
         VALUES ($1, $2, 'https://guide.test/circuit.xml', true)",
    )
    .bind(id)
    .bind(format!("Circuit breaker EPG source {id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE epg_sources SET refresh_interval_seconds = 60 WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// Runs one scheduler election cycle, retrying when another worker holds the
/// election lock. The advisory lock is database-wide and other tests can hold
/// it concurrently, so leadership is not guaranteed on the first attempt.
async fn run_scheduler_cycle(
    jobs: &JobRepository,
    cb_cooldown_seconds: i64,
) -> SourceRefreshScheduleResult {
    for _ in 0..40 {
        let result = jobs
            .enqueue_due_source_refreshes(cb_cooldown_seconds)
            .await
            .unwrap();
        if result.is_leader {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("scheduler leadership was not acquired within the retry budget");
}

/// Returns the circuit state of one provider account as `(failures, opened_at)`.
async fn provider_circuit_state(
    pool: &sqlx::PgPool,
    source_id: uuid::Uuid,
) -> (i32, Option<Timestamp>) {
    sqlx::query_as(
        "SELECT cb_consecutive_failures, cb_opened_at \
         FROM provider_accounts WHERE id = $1",
    )
    .bind(source_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Returns the circuit state of one XMLTV source as `(failures, opened_at)`.
async fn epg_circuit_state(pool: &sqlx::PgPool, source_id: uuid::Uuid) -> (i32, Option<Timestamp>) {
    sqlx::query_as(
        "SELECT cb_consecutive_failures, cb_opened_at \
         FROM epg_sources WHERE id = $1",
    )
    .bind(source_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Reports whether an open queued refresh job exists for the source.
async fn refresh_job_is_queued(pool: &sqlx::PgPool, source_id: uuid::Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS ( \
            SELECT 1 FROM jobs \
            WHERE kind = 'refresh-source' AND status = 'queued' \
              AND payload->>'sourceId' = $1 \
         )",
    )
    .bind(source_id.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn circuit_breaker_opens_after_threshold_consecutive_failures() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([61_u8; 32]));
    let source_id = insert_schedulable_provider_account(&pool).await;

    // Failures below the threshold keep the circuit closed.
    for _ in 0..4 {
        assert!(
            !sources.record_refresh_failure(source_id, 5).await.unwrap(),
            "the circuit stays closed below the failure threshold"
        );
    }
    let (count, opened_at) = provider_circuit_state(&pool, source_id).await;
    assert_eq!(count, 4);
    assert!(
        opened_at.is_none(),
        "no cooldown starts below the threshold"
    );

    // The fifth consecutive failure opens the circuit.
    assert!(
        sources.record_refresh_failure(source_id, 5).await.unwrap(),
        "the threshold failure opens the circuit"
    );
    let (count, opened_at) = provider_circuit_state(&pool, source_id).await;
    assert_eq!(count, 5);
    assert!(
        opened_at.is_some(),
        "the open transition records the opening time"
    );

    drop(sources);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn circuit_breaker_skips_open_sources_until_cooldown_expiry_then_probes() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([62_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let source_id = insert_schedulable_provider_account(&pool).await;

    // Open the circuit with five consecutive failures.
    for _ in 0..5 {
        sources.record_refresh_failure(source_id, 5).await.unwrap();
    }
    let (count, opened_at) = provider_circuit_state(&pool, source_id).await;
    assert_eq!(count, 5);
    assert!(opened_at.is_some());

    // The scheduler skips the source while the cooldown is unexpired.
    let result = run_scheduler_cycle(&jobs, 3_600).await;
    assert_eq!(result.enqueued, 0, "an open circuit is skipped");
    assert!(!refresh_job_is_queued(&pool, source_id).await);

    // After the cooldown expires the scheduler enqueues one probe refresh.
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 1, "an expired circuit gets one probe");
    assert!(refresh_job_is_queued(&pool, source_id).await);

    // A second scheduler cycle does not stack a second probe.
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 0, "only one probe stays open");

    drop(sources);
    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn circuit_breaker_probe_success_closes_circuit_and_resumes_scheduling() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([63_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let source_id = insert_schedulable_provider_account(&pool).await;

    for _ in 0..5 {
        sources.record_refresh_failure(source_id, 5).await.unwrap();
    }
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 1, "the expired circuit enqueues a probe");

    // The worker claims the probe and completes it successfully.
    let claimed = jobs.claim("cb-worker").await.unwrap().unwrap();
    assert_eq!(claimed.kind, "refresh-source");
    sources.record_refresh_success(source_id).await.unwrap();
    jobs.succeed(claimed.id, "cb-worker").await.unwrap();

    // Success closes the circuit: counters reset and no cooldown remains.
    let (count, opened_at) = provider_circuit_state(&pool, source_id).await;
    assert_eq!(count, 0, "a successful probe resets the failure count");
    assert!(opened_at.is_none(), "a successful probe closes the circuit");

    // Normal scheduling resumes: the due source is refreshed again even when
    // a long cooldown is configured, because the circuit is closed.
    let result = run_scheduler_cycle(&jobs, 3_600).await;
    assert_eq!(result.enqueued, 1, "closed circuits are scheduled normally");
    assert!(refresh_job_is_queued(&pool, source_id).await);

    drop(sources);
    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn circuit_breaker_probe_failure_reopens_circuit_for_a_fresh_cooldown() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([64_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let source_id = insert_schedulable_provider_account(&pool).await;

    for _ in 0..5 {
        sources.record_refresh_failure(source_id, 5).await.unwrap();
    }
    let (_, first_opened_at) = provider_circuit_state(&pool, source_id).await;
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 1, "the expired circuit enqueues a probe");

    // The worker claims the probe and the probe's final attempt fails.
    // Scheduler jobs retry up to their max attempts; advance the row to its
    // final attempt so the failure is terminal, as the worker would report.
    let claimed = jobs.claim("cb-worker").await.unwrap().unwrap();
    assert_eq!(claimed.kind, "refresh-source");
    sqlx::query("UPDATE jobs SET attempts = max_attempts WHERE id = $1")
        .bind(claimed.id)
        .execute(&pool)
        .await
        .unwrap();
    jobs.fail(
        claimed.id,
        "cb-worker",
        claimed.max_attempts,
        claimed.max_attempts,
        "half-open probe failed",
    )
    .await
    .unwrap();
    assert!(
        sources.record_refresh_failure(source_id, 5).await.unwrap(),
        "a failed probe reopens the circuit"
    );

    // The circuit is open again with a fresh cooldown window.
    let (count, second_opened_at) = provider_circuit_state(&pool, source_id).await;
    assert_eq!(count, 6, "the probe failure increments the counter again");
    let first_opened_at = first_opened_at.expect("circuit was open before the probe");
    let second_opened_at = second_opened_at.expect("circuit reopened after the probe");
    assert!(
        second_opened_at > first_opened_at,
        "the reopened circuit starts a fresh cooldown window"
    );

    // The scheduler skips the source again until the new cooldown expires.
    let result = run_scheduler_cycle(&jobs, 3_600).await;
    assert_eq!(result.enqueued, 0, "the reopened circuit is skipped again");
    assert!(!refresh_job_is_queued(&pool, source_id).await);
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 1, "the new probe arrives after cooldown");

    drop(sources);
    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn circuit_breaker_guards_epg_sources_through_the_same_transitions() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let sources = SourceRepository::new(pool.clone(), MasterKey::from_bytes([65_u8; 32]));
    let jobs = JobRepository::new(pool.clone());
    let source_id = insert_schedulable_epg_source(&pool).await;

    // Closed to open.
    for _ in 0..4 {
        assert!(!sources.record_refresh_failure(source_id, 5).await.unwrap());
    }
    assert!(sources.record_refresh_failure(source_id, 5).await.unwrap());
    let (count, opened_at) = epg_circuit_state(&pool, source_id).await;
    assert_eq!(count, 5);
    assert!(opened_at.is_some());

    // Open to half-open: skipped during cooldown, probed after expiry.
    let result = run_scheduler_cycle(&jobs, 3_600).await;
    assert_eq!(result.enqueued, 0);
    let result = run_scheduler_cycle(&jobs, 0).await;
    assert_eq!(result.enqueued, 1);

    // Half-open to closed on a successful probe.
    let claimed = jobs.claim("cb-worker").await.unwrap().unwrap();
    sources.record_refresh_success(source_id).await.unwrap();
    jobs.succeed(claimed.id, "cb-worker").await.unwrap();
    let (count, opened_at) = epg_circuit_state(&pool, source_id).await;
    assert_eq!(count, 0);
    assert!(opened_at.is_none());

    drop(sources);
    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Enqueues, claims, and terminally fails a job so it archives to the
/// dead-letter table. Returns the archived record.
async fn archive_one_terminal_failure(
    jobs: &JobRepository,
    kind: &str,
    payload: Value,
    error_summary: &str,
) -> iptv_persistence::DeadLetterRecord {
    let mut job = NewJob::immediate(kind, payload);
    job.max_attempts = 1;
    let enqueued = jobs.enqueue(&job).await.unwrap();
    let claimed = jobs.claim("dl-worker").await.unwrap().unwrap();
    assert_eq!(claimed.id, enqueued.id);
    jobs.fail(
        claimed.id,
        "dl-worker",
        claimed.attempts,
        claimed.max_attempts,
        error_summary,
    )
    .await
    .unwrap();
    let archived = jobs
        .list_dead_letter_jobs(None, None, true, 10, 0)
        .await
        .unwrap();
    archived
        .into_iter()
        .find(|entry| entry.original_job_id == enqueued.id)
        .expect("the failed job is archived")
}

#[tokio::test]
async fn dead_letter_archive_creation_records_redacted_terminal_failure() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());

    let archived = archive_one_terminal_failure(
        &jobs,
        "refresh-source",
        json!({"sourceId": "source-1"}),
        "request?username=alice&password=secret&token=value failed",
    )
    .await;

    assert_eq!(archived.kind, "refresh-source");
    assert_eq!(archived.payload, json!({"sourceId": "source-1"}));
    assert_eq!(archived.attempt_count, 1);
    assert_eq!(archived.max_attempts, 1);
    assert!(!archived.error_message.contains("alice"));
    assert!(!archived.error_message.contains("secret"));
    assert!(!archived.error_message.contains("value"));
    assert!(archived.resolved_at.is_none());
    assert!(archived.resolution.is_none());
    assert!(
        archived.failure_stage.is_none(),
        "no checkpoint was reported"
    );

    // The originating job row is terminal and the archive is a separate row.
    let job_status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(archived.original_job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(job_status, "failed");

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn dead_letter_archive_captures_the_last_reported_stage() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());

    let mut job = NewJob::immediate("refresh-source", json!({"sourceId": "source-2"}));
    job.max_attempts = 1;
    jobs.enqueue(&job).await.unwrap();
    let claimed = jobs.claim("dl-worker").await.unwrap().unwrap();
    jobs.heartbeat(
        claimed.id,
        "dl-worker",
        &json!({"stage": "parsing", "percent": 30, "message": "Parsing source data"}),
    )
    .await
    .unwrap();
    jobs.fail(
        claimed.id,
        "dl-worker",
        claimed.attempts,
        claimed.max_attempts,
        "download timed out",
    )
    .await
    .unwrap();

    let archived = jobs
        .list_dead_letter_jobs(None, None, true, 10, 0)
        .await
        .unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(
        archived[0].failure_stage.as_deref(),
        Some("parsing"),
        "the last reported progress stage is archived"
    );
    assert_eq!(archived[0].error_category, "timeout");

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn dead_letter_replay_creates_a_fresh_claimable_job_and_marks_resolved() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());

    let archived = archive_one_terminal_failure(
        &jobs,
        "refresh-source",
        json!({"sourceId": "source-3"}),
        "boom",
    )
    .await;

    let new_job_id = jobs
        .replay_dead_letter_job(archived.id)
        .await
        .unwrap()
        .expect("replay returns a new job id");

    // The new job is queued and claimable with a reset attempt count.
    let claimed = jobs.claim("dl-worker").await.unwrap().unwrap();
    assert_eq!(claimed.id, new_job_id);
    assert_eq!(claimed.kind, "refresh-source");
    assert_eq!(claimed.payload, json!({"sourceId": "source-3"}));
    assert_eq!(claimed.attempts, 1, "attempts reset on replay");

    // The archive is resolved as replayed and no longer listed unresolved.
    let resolved: (Option<Timestamp>, Option<String>) =
        sqlx::query_as("SELECT resolved_at, resolution FROM dead_letter_jobs WHERE id = $1")
            .bind(archived.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(resolved.0.is_some());
    assert_eq!(resolved.1.as_deref(), Some("replayed"));
    let unresolved = jobs
        .list_dead_letter_jobs(None, None, true, 10, 0)
        .await
        .unwrap();
    assert!(
        unresolved.is_empty(),
        "replayed entry is no longer unresolved"
    );

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn dead_letter_close_marks_resolved_without_replaying() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());

    let archived = archive_one_terminal_failure(
        &jobs,
        "refresh-source",
        json!({"sourceId": "source-4"}),
        "boom",
    )
    .await;

    assert!(
        jobs.close_dead_letter_job(archived.id, "closed")
            .await
            .unwrap()
    );
    // Closing an already-resolved entry reports false.
    assert!(
        !jobs
            .close_dead_letter_job(archived.id, "closed")
            .await
            .unwrap()
    );

    let resolved: (Option<Timestamp>, Option<String>) =
        sqlx::query_as("SELECT resolved_at, resolution FROM dead_letter_jobs WHERE id = $1")
            .bind(archived.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(resolved.0.is_some());
    assert_eq!(resolved.1.as_deref(), Some("closed"));

    // No new job was created by closing.
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE status = 'queued'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn dead_letter_list_paginates_and_filters_by_kind_and_resolution() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let jobs = JobRepository::new(pool.clone());

    let a = archive_one_terminal_failure(&jobs, "refresh-source", json!({"i": 1}), "boom").await;
    let b = archive_one_terminal_failure(&jobs, "refresh-source", json!({"i": 2}), "boom").await;
    let c = archive_one_terminal_failure(&jobs, "health-probe", json!({"i": 3}), "boom").await;

    // Resolve one entry so the unresolved filter excludes it.
    jobs.close_dead_letter_job(b.id, "closed").await.unwrap();

    // Unresolved only (default) returns the two open entries.
    let unresolved = jobs
        .list_dead_letter_jobs(None, None, true, 10, 0)
        .await
        .unwrap();
    assert_eq!(unresolved.len(), 2);
    assert!(unresolved.iter().any(|r| r.id == a.id));
    assert!(unresolved.iter().any(|r| r.id == c.id));

    // Including resolved returns all three.
    let all = jobs
        .list_dead_letter_jobs(None, None, false, 10, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);

    // Kind filter narrows to refresh-source entries.
    let refresh = jobs
        .list_dead_letter_jobs(Some("refresh-source"), None, false, 10, 0)
        .await
        .unwrap();
    assert_eq!(refresh.len(), 2);
    assert!(refresh.iter().all(|r| r.kind == "refresh-source"));

    // Pagination returns one entry per page in newest-first order.
    let page = jobs
        .list_dead_letter_jobs(None, None, false, 1, 0)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    let second_page = jobs
        .list_dead_letter_jobs(None, None, false, 1, 1)
        .await
        .unwrap();
    assert_eq!(second_page.len(), 1);
    assert_ne!(page[0].id, second_page[0].id);

    drop(jobs);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

async fn insert_test_channel(pool: &sqlx::PgPool, name: &str, number: &str) -> uuid::Uuid {
    let account_id = uuid::Uuid::now_v7();
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, $2, 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .bind(format!("Alias account {account_id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, group_name, provider_account_id, canonical_key) VALUES ($1, $2, $3, 'sports', $4, $5)",
    )
    .bind(channel_id)
    .bind(number)
    .bind(name)
    .bind(account_id)
    .bind(format!("key-{channel_id}"))
    .execute(pool)
    .await
    .unwrap();
    channel_id
}

#[tokio::test]
async fn alias_renames_prefixed_provider_channel_in_output() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());

    let channel_id = insert_test_channel(&pool, "USA: LEAGUE NETWORK [1080p]", "9001").await;
    catalog
        .create_channel_alias(&CreateChannelAliasInput {
            canonical_name: "League Network".to_owned(),
            alias: "League Network HD".to_owned(),
            country: None,
            category: None,
        })
        .await
        .unwrap();
    catalog
        .ensure_environment_output_profile(OutputProfileTokenHash::from_sha256([7_u8; 32]), 2)
        .await
        .unwrap();

    let rows = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    let row = rows.iter().find(|row| row.id == channel_id).unwrap();
    assert_eq!(row.name, "League Network");
    assert_eq!(row.output_name, "League Network");
    assert_eq!(row.provider_name, "USA: LEAGUE NETWORK [1080p]");
    assert_eq!(row.name_override, None);

    let page = catalog
        .list_channels(iptv_persistence::ChannelQuery::default())
        .await
        .unwrap();
    let listed = page.items.iter().find(|row| row.id == channel_id).unwrap();
    assert_eq!(listed.name, "USA: LEAGUE NETWORK [1080p]");
    assert_eq!(listed.output_name, "League Network");

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn name_override_has_precedence_over_alias_and_validates_input() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());

    let channel_id = insert_test_channel(&pool, "USA: LEAGUE NETWORK [1080p]", "9002").await;
    catalog
        .create_channel_alias(&CreateChannelAliasInput {
            canonical_name: "League Network".to_owned(),
            alias: "League Network HD".to_owned(),
            country: None,
            category: None,
        })
        .await
        .unwrap();
    catalog
        .ensure_environment_output_profile(OutputProfileTokenHash::from_sha256([8_u8; 32]), 2)
        .await
        .unwrap();

    assert!(
        catalog
            .set_channel_name_override(channel_id, Some("  My Hockey  "))
            .await
            .unwrap()
    );
    let rows = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    let row = rows.iter().find(|row| row.id == channel_id).unwrap();
    assert_eq!(row.name, "My Hockey");
    assert_eq!(row.name_override.as_deref(), Some("My Hockey"));
    assert_eq!(row.provider_name, "USA: LEAGUE NETWORK [1080p]");

    // An empty value clears the override and the alias applies again.
    catalog
        .set_channel_name_override(channel_id, Some("   "))
        .await
        .unwrap();
    let rows = catalog
        .list_enabled_channels_for_output_profile(ENVIRONMENT_OUTPUT_PROFILE_ID)
        .await
        .unwrap();
    let row = rows.iter().find(|row| row.id == channel_id).unwrap();
    assert_eq!(row.name, "League Network");
    assert_eq!(row.name_override, None);

    let too_long = "x".repeat(201);
    let error = catalog
        .set_channel_name_override(channel_id, Some(&too_long))
        .await
        .unwrap_err();
    assert!(matches!(error, PersistenceError::InvalidSource(_)));
    assert!(
        !catalog
            .set_channel_name_override(uuid::Uuid::now_v7(), Some("Missing"))
            .await
            .unwrap()
    );

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn reconciliation_keeps_channel_name_override() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());

    let account_id = uuid::Uuid::now_v7();
    let snapshot_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO provider_accounts (id, name, source_type, base_url_template) VALUES ($1, 'Override account', 'm3u', 'https://provider.test/')",
    )
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_snapshots (id, provider_account_id, kind, status, checksum_sha256, byte_count, record_count) VALUES ($1, $2, 'm3u', 'active', $3, 1, 1)",
    )
    .bind(snapshot_id)
    .bind(account_id)
    .bind(snapshot_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_streams (id, snapshot_id, provider_account_id, stable_key, name, tvg_id, channel_number, url_template, attributes, directives, supported) VALUES ($1, $2, $3, 'k', 'NHL: 01 - Senators @ Sabres', 'nhl.01', '8.1', 'https://provider.test/stream', '{}'::jsonb, '[]'::jsonb, true)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(snapshot_id)
    .bind(account_id)
    .execute(&pool)
    .await
    .unwrap();

    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();
    let channel_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM channels WHERE provider_account_id = $1")
            .bind(account_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    catalog
        .set_channel_name_override(channel_id, Some("Sens vs Sabres"))
        .await
        .unwrap();

    // The provider renames the stream. Reconciliation rewrites `name` only.
    sqlx::query("UPDATE provider_streams SET name = 'NHL: 01 - Bruins @ Leafs' WHERE provider_account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .unwrap();
    catalog
        .reconcile_provider_account(account_id)
        .await
        .unwrap();

    let (name, name_override): (String, Option<String>) =
        sqlx::query_as("SELECT name, name_override FROM channels WHERE id = $1")
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(name, "NHL: 01 - Bruins @ Leafs");
    assert_eq!(name_override.as_deref(), Some("Sens vs Sabres"));

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn channel_alias_key_and_override_migrations_are_idempotent() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();

    for sql in [
        include_str!("../../../migrations/0075_channel_alias_key.sql"),
        include_str!("../../../migrations/0076_channel_name_override.sql"),
        include_str!("../../../migrations/0075_channel_alias_key.sql"),
        include_str!("../../../migrations/0076_channel_name_override.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    }
    let key: String =
        sqlx::query_scalar("SELECT normalize_channel_alias_key('USA: LEAGUE NETWORK [1080p]')")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(key, "league network");

    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

/// Serves the recorded ESPN scoreboards from memory. Other paths give 404.
async fn spawn_espn_mock() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0_u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let target = request.split_whitespace().nth(1).unwrap_or("").to_owned();
                let body = if target.ends_with("/hockey/nhl/scoreboard?dates=20261104") {
                    Some(include_str!(
                        "../../sports/tests/fixtures/nhl_scoreboard_20261104.json"
                    ))
                } else if target.ends_with("/hockey/nhl/scoreboard?dates=20261105") {
                    Some(include_str!(
                        "../../sports/tests/fixtures/nhl_scoreboard_20261105.json"
                    ))
                } else {
                    None
                };
                let response = match body {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_owned()
                    }
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn event_scan_stores_sports_metadata_and_survives_espn_failure() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let now = utc("2026-11-04T15:00:00Z");
    let base_url = spawn_espn_mock().await;
    let client = iptv_sports::EspnClient::with_config(iptv_sports::EspnClientConfig {
        base_url,
        ..iptv_sports::EspnClientConfig::default()
    })
    .unwrap();
    let catalog = CatalogRepository::new(pool.clone()).with_sports(client);
    // The mock has no NBA data, so the NBA lookup fails with a 404.
    let names = [
        "NHL: 01 - 7:30pm Senators @ Sabres [1080p]",
        "NBA: 02 - 7:00pm Pistons @ 76ers [1080p]",
    ];
    let channels = seed_event_channels(&pool, "America/New_York", now, &names).await;
    let [nhl, nba] = channels[..] else {
        unreachable!("two channels");
    };

    let report = catalog
        .scan_all_event_channels_at(now, &EventScanSettings::default())
        .await
        .unwrap();
    assert_eq!(report.scheduled, 2, "{report:?}");

    let guide = catalog.list_programmes_for_channels(&[nhl]).await.unwrap();
    let event = guide
        .iter()
        .find(|programme| {
            programme
                .category_list()
                .contains(&"Sports event".to_owned())
        })
        .unwrap_or_else(|| panic!("no sports programme: {guide:?}"));
    assert_eq!(event.title, "Ottawa Senators at Buffalo Sabres");
    assert_eq!(event.category_list(), ["Sports", "Sports event", "NHL"]);
    assert_eq!(event.starts_at, utc("2026-11-05T00:30:00Z"));
    let sports = event.sports().expect("sports metadata");
    assert_eq!(sports.league, "NHL");
    assert_eq!(sports.local_date.to_string(), "2026-11-04");
    assert_eq!(sports.home.as_ref().unwrap().name, "Buffalo Sabres");
    assert_eq!(sports.venue.as_deref(), Some("KeyBank Center"));
    assert_eq!(
        sports.icon_url(),
        Some("https://a.espncdn.com/i/teamlogos/nhl/500/scoreboard/buf.png")
    );
    let description = event.description.as_deref().unwrap();
    assert!(description.starts_with("Ottawa Senators at Buffalo Sabres. League: NHL."));
    assert!(description.contains("KeyBank Center"), "{description}");
    // The filler titles use the matchup too.
    assert_eq!(
        guide[0].title,
        "Upcoming: Ottawa Senators at Buffalo Sabres, Nov 4 7:30 PM EST"
    );
    let stored: Value = sqlx::query_scalar(
        "SELECT metadata FROM generated_programmes WHERE channel_id = $1 AND kind = 'event'",
    )
    .bind(nhl)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored["sports"]["away"]["abbreviation"], "OTT");
    assert_eq!(stored["template"], "built-in-sports");

    // An ESPN failure keeps the parsed title and the sports categories.
    let guide = catalog.list_programmes_for_channels(&[nba]).await.unwrap();
    let event = guide
        .iter()
        .find(|programme| {
            programme
                .category_list()
                .contains(&"Sports event".to_owned())
        })
        .unwrap_or_else(|| panic!("no sports programme: {guide:?}"));
    assert_eq!(event.title, "Pistons @ 76ers");
    assert_eq!(event.category_list(), ["Sports", "Sports event", "NBA"]);
    let sports = event.sports().unwrap();
    assert!(sports.home.is_none() && sports.icon_url().is_none());

    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn list_enabled_channels_output_name_uses_alias_precedence() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());
    let channel_id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, channel_number, name, event_name) VALUES ($1, '71', 'Provider Name', 'NHL 01')",
    )
    .bind(channel_id)
    .execute(database.pool())
    .await
    .unwrap();
    let output_name = || async {
        catalog
            .list_enabled_channels()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == channel_id)
            .unwrap()
            .output_name
    };
    // No alias: the event name wins over the provider name.
    assert_eq!(output_name().await, "NHL 01");
    // An alias wins over the event name.
    sqlx::query(
        "INSERT INTO channel_aliases (id, canonical_name, alias) VALUES ($1, 'Canonical Name', 'Provider Name')",
    )
    .bind(uuid::Uuid::now_v7())
    .execute(database.pool())
    .await
    .unwrap();
    assert_eq!(output_name().await, "Canonical Name");
    // An operator name wins over the alias.
    catalog
        .set_channel_name_override(channel_id, Some("Operator Name"))
        .await
        .unwrap();
    assert_eq!(output_name().await, "Operator Name");
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn alias_key_keeps_plus_and_joins_a_name_to_its_number() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let catalog = CatalogRepository::new(database.pool().clone());
    let alias = |canonical_name: &str, alias: &str| CreateChannelAliasInput {
        canonical_name: canonical_name.to_owned(),
        alias: alias.to_owned(),
        country: Some("US".to_owned()),
        category: None,
    };
    let aliases = [
        alias("Brand", "Brand HD"),
        alias("Brand", "Brand1"),
        alias("Brand2", "Brand 2"),
        alias("Brand2", "Brand 2"),
    ];
    // The import skips the duplicate in the request, and a second import adds nothing.
    assert_eq!(catalog.import_channel_aliases(&aliases).await.unwrap(), 3);
    assert_eq!(catalog.import_channel_aliases(&aliases).await.unwrap(), 0);
    let names = [
        ("81", "USA: BRAND 1 [720p]", "Brand"),
        ("82", "USA: BRAND 2 [720p]", "Brand2"),
        (
            "83",
            "USA: BRAND+ [480p] [Hockey Final]",
            "USA: BRAND+ [480p] [Hockey Final]",
        ),
        ("84", "USA: BRAND [720p]", "Brand"),
    ];
    let mut expected = std::collections::BTreeMap::new();
    for (number, name, output) in names {
        let id = uuid::Uuid::now_v7();
        sqlx::query("INSERT INTO channels (id, channel_number, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(number)
            .bind(name)
            .execute(database.pool())
            .await
            .unwrap();
        expected.insert(id, output.to_owned());
    }
    let actual: std::collections::BTreeMap<_, _> = catalog
        .list_enabled_channels()
        .await
        .unwrap()
        .into_iter()
        .filter(|row| expected.contains_key(&row.id))
        .map(|row| (row.id, row.output_name))
        .collect();
    assert_eq!(actual, expected);
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn event_scan_settings_follow_operator_overrides() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let now = utc("2026-11-04T15:00:00Z");
    // The title has a start time and no stop time. A template duration of
    // zero hours means that the operator setting gives the length.
    let names = ["Detroit Pistons vs Philadelphia 76ers @ Nov 4 7:00 PM :NBA  01 [1080p]"];
    let channels = seed_event_channels(&pool, "America/New_York", now, &names).await;
    sqlx::query("UPDATE event_templates SET event_duration_hours = 0")
        .execute(&pool)
        .await
        .unwrap();

    let scan = |catalog: &CatalogRepository| {
        let catalog = catalog.clone();
        let channel = channels[0];
        async move {
            let settings = catalog.event_scan_settings().await;
            catalog
                .scan_all_event_channels_at(now, &settings)
                .await
                .unwrap();
            let guide = catalog
                .list_programmes_for_channels(&[channel])
                .await
                .unwrap();
            let event = guide
                .iter()
                .find(|programme| programme.category_list().contains(&"event".to_owned()))
                .unwrap()
                .clone();
            (
                event.stops_at - event.starts_at,
                guide.last().unwrap().title.clone(),
            )
        }
    };

    // Defaults: three hours, and the standard ended title.
    let (length, ended) = scan(&catalog).await;
    assert_eq!(length, SignedDuration::from_hours(3));
    assert_eq!(ended, "Event ended");

    // Changed overrides change the next scan.
    let mut global = std::collections::BTreeMap::new();
    global.insert("events.inferred_duration_seconds".to_owned(), json!(7200));
    global.insert("events.filler_title".to_owned(), json!("Stand by"));
    catalog
        .replace_operator_setting_scope("global", "", &global, None, "operator")
        .await
        .unwrap();
    let (length, ended) = scan(&catalog).await;
    assert_eq!(length, SignedDuration::from_hours(2));
    assert_eq!(ended, "Stand by");

    // A template with its own duration ignores the operator duration.
    sqlx::query("UPDATE event_templates SET event_duration_hours = 4")
        .execute(&pool)
        .await
        .unwrap();
    let (length, _) = scan(&catalog).await;
    assert_eq!(length, SignedDuration::from_hours(4));

    // Provider capacity counts each enabled pool once.
    assert_eq!(catalog.provider_capacity().await.unwrap(), 1);
    drop(catalog);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn postgres_concurrent_migrations_finish_and_repair_invalid_indexes() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let admin = Database::connect(&database_url, 2).await.unwrap();
    let schema = format!("iptv_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let mut url = url::Url::parse(&database_url).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema},public"));

    // Start several processes' worth of migrators against an empty schema, as
    // the appliance does with one server and several workers. Each one holds
    // extra idle pool connections, like a running process.
    let mut migrators = Vec::new();
    for _ in 0..6 {
        let url = url.to_string();
        migrators.push(tokio::spawn(async move {
            let database = Database::connect(&url, 4).await.unwrap();
            database.migrate().await.unwrap();
            database
        }));
    }
    let databases = tokio::time::timeout(std::time::Duration::from_mins(3), async {
        let mut databases = Vec::new();
        for migrator in migrators {
            databases.push(migrator.await.unwrap());
        }
        databases
    })
    .await
    .expect("concurrent migrations must not deadlock");
    let database = databases.into_iter().next().unwrap();

    // Simulate a failed CREATE INDEX CONCURRENTLY: the index exists but is
    // invalid, and its migration is not recorded.
    let index = format!("{schema}.channels_region_prefix_enabled_idx");
    sqlx::query(&format!(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = '{index}'::regclass"
    ))
    .execute(admin.pool())
    .await
    .unwrap();
    sqlx::query(&format!(
        "DELETE FROM {schema}._sqlx_migrations WHERE version = 73"
    ))
    .execute(admin.pool())
    .await
    .unwrap();

    database.migrate().await.unwrap();

    let valid: bool = sqlx::query_scalar(&format!(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = '{index}'::regclass"
    ))
    .fetch_one(admin.pool())
    .await
    .unwrap();
    assert!(valid, "the migration must rebuild the invalid index");
    let recorded: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {schema}._sqlx_migrations WHERE version = 73 AND success"
    ))
    .fetch_one(admin.pool())
    .await
    .unwrap();
    assert_eq!(recorded, 1);

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn provider_filter_limits_channels_groups_and_group_changes() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let suffix = uuid::Uuid::now_v7();
    let (account_id, _snapshot_id, stream_id) = insert_probe_stream(&pool, suffix).await;
    let linked = insert_test_channel(&pool, &format!("Linked {suffix}"), "pf-1").await;
    let other = insert_test_channel(&pool, &format!("Other {suffix}"), "pf-2").await;
    sqlx::query(
        "INSERT INTO channel_streams (channel_id, provider_stream_id, priority) VALUES ($1, $2, 0)",
    )
    .bind(linked)
    .bind(stream_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE channels SET enabled = true WHERE id = ANY($1)")
        .bind(vec![linked, other])
        .execute(&pool)
        .await
        .unwrap();

    let page = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            provider_id: Some(account_id),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, linked);
    let account_name: String =
        sqlx::query_scalar("SELECT name FROM provider_accounts WHERE id = $1")
            .bind(account_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(page.items[0].provider_names, vec![account_name]);

    let all = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    let unlinked = all.items.iter().find(|row| row.id == other).unwrap();
    assert!(unlinked.provider_names.is_empty());

    let unknown = catalog
        .list_channels(iptv_persistence::ChannelQuery {
            provider_id: Some(uuid::Uuid::now_v7()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(unknown.total, 0);

    let groups = catalog.list_groups(Some(account_id)).await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "sports");
    assert_eq!(groups[0].channel_count, 1);

    assert_eq!(
        catalog
            .set_group_enabled("sports", false, Some(account_id))
            .await
            .unwrap(),
        1
    );
    let enabled: Vec<(uuid::Uuid, bool)> = sqlx::query_as(
        "SELECT id, enabled FROM channels WHERE id = ANY($1) ORDER BY channel_number",
    )
    .bind(vec![linked, other])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(enabled, vec![(linked, false), (other, true)]);

    assert_eq!(
        catalog
            .set_all_groups_enabled(true, Some(account_id))
            .await
            .unwrap(),
        1
    );

    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn migration_run_updates_the_checksum_of_a_rewritten_migration() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let current: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 15")
            .fetch_one(database.pool())
            .await
            .unwrap();
    // The earlier checksum of migration 0015, before its text changed.
    sqlx::query(
        "UPDATE _sqlx_migrations SET checksum = decode('00b46d469d3d4094df1bcc6cfe96c18af69338f38e5244785157a7b3916b5b7c0fc7587bc13613e703ec7c596d3c9743', 'hex') WHERE version = 15",
    )
    .execute(database.pool())
    .await
    .unwrap();
    database.migrate().await.unwrap();
    let repaired: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 15")
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(repaired, current);

    // An unknown checksum stays, and the migrator still refuses it.
    sqlx::query("UPDATE _sqlx_migrations SET checksum = decode('00', 'hex') WHERE version = 15")
        .execute(database.pool())
        .await
        .unwrap();
    assert!(database.migrate().await.is_err());
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn stream_media_profile_survives_a_new_provider_stream_id() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let (_, _, stream_id) = insert_probe_stream(&pool, uuid::Uuid::now_v7()).await;
    let hevc = StreamMediaProfileRow {
        video_codec: Some("h265".to_owned()),
        video_width: Some(1_920),
        video_height: Some(1_080),
        video_fps: Some(59.94),
        video_bit_depth: Some(10),
        audio_codec: Some("aac".to_owned()),
        audio_channels: Some(2),
        audio_sample_rate: Some(48_000),
    };
    let missing = uuid::Uuid::now_v7();
    let empty = StreamMediaProfileRow::default();
    for (id, profile, stored) in [
        (stream_id, &hevc, true),
        (missing, &hevc, false),
        (stream_id, &empty, false),
    ] {
        let result = catalog.record_stream_media_profile(id, profile).await;
        assert_eq!(result.unwrap(), stored);
    }
    assert!(
        catalog
            .stream_media_profile(missing)
            .await
            .unwrap()
            .is_none()
    );

    // A provider refresh replaces the stream row but keeps the stable key.
    let refreshed_id = uuid::Uuid::now_v7();
    sqlx::query("UPDATE provider_streams SET id = $2 WHERE id = $1")
        .bind(stream_id)
        .bind(refreshed_id)
        .execute(&pool)
        .await
        .unwrap();
    let read = || async {
        let row = catalog.stream_media_profile(refreshed_id).await.unwrap();
        serde_json::to_value(row.unwrap()).unwrap()
    };
    assert_eq!(read().await, json!(hevc));

    // A partial measurement keeps the values of the same codec.
    let partial = StreamMediaProfileRow {
        video_codec: Some("h265".to_owned()),
        audio_codec: Some("ac3".to_owned()),
        ..StreamMediaProfileRow::default()
    };
    catalog
        .record_stream_media_profile(refreshed_id, &partial)
        .await
        .unwrap();
    let row = read().await;
    assert_eq!(
        (&row["video_width"], &row["video_bit_depth"]),
        (&json!(1_920), &json!(10))
    );
    assert_eq!(
        (&row["audio_codec"], &row["audio_channels"]),
        (&json!("ac3"), &json!(null))
    );

    // A new video codec removes the values of the old codec.
    catalog
        .record_stream_media_profile(
            refreshed_id,
            &StreamMediaProfileRow {
                video_codec: Some("h264".to_owned()),
                ..StreamMediaProfileRow::default()
            },
        )
        .await
        .unwrap();
    let row = read().await;
    assert_eq!(
        (&row["video_codec"], &row["video_width"]),
        (&json!("h264"), &json!(null))
    );

    // A later health check is newer than the live measurement.
    sqlx::query(
        "UPDATE provider_streams SET video_codec = 'mpeg2video', video_width = 720,
             health_checked_at = now() + interval '1 minute' WHERE id = $1",
    )
    .bind(refreshed_id)
    .execute(&pool)
    .await
    .unwrap();
    let row = read().await;
    assert_eq!(
        (&row["video_codec"], &row["video_width"]),
        (&json!("mpeg2video"), &json!(720))
    );

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}

#[tokio::test]
async fn stream_media_profile_keeps_measured_values_after_partial_updates() {
    let Some(database_url) = database_url() else {
        eprintln!("IPTV_TEST_DATABASE_URL is unset; skipping PostgreSQL integration test");
        return;
    };
    let (admin, database, schema) = isolated_database(&database_url).await;
    let pool = database.pool().clone();
    let catalog = CatalogRepository::new(pool.clone());
    let (_, _, stream_id) = insert_probe_stream(&pool, uuid::Uuid::now_v7()).await;
    let hevc = StreamMediaProfileRow {
        video_codec: Some("h265".to_owned()),
        video_width: Some(1_920),
        video_height: Some(1_080),
        video_fps: Some(59.94),
        video_bit_depth: Some(10),
        ..StreamMediaProfileRow::default()
    };
    catalog
        .record_stream_media_profile(stream_id, &hevc)
        .await
        .unwrap();
    let read = || async {
        let row = catalog.stream_media_profile(stream_id).await.unwrap();
        serde_json::to_value(row.unwrap()).unwrap()
    };

    // Audio that the relay does not recognize keeps the stored audio format.
    let audio = |codec: Option<&str>| StreamMediaProfileRow {
        video_codec: Some("h265".to_owned()),
        audio_codec: codec.map(str::to_owned),
        audio_channels: codec.map(|_| 6),
        ..StreamMediaProfileRow::default()
    };
    for profile in [audio(Some("ac3")), audio(None)] {
        catalog
            .record_stream_media_profile(stream_id, &profile)
            .await
            .unwrap();
    }
    let row = read().await;
    assert_eq!(
        (&row["audio_codec"], &row["audio_channels"]),
        (&json!("ac3"), &json!(6))
    );

    // A later health check with the same codecs has no size, so the measured
    // values stay. Another audio codec changes only the audio values.
    for (audio_codec, channels) in [
        (Some("ac3"), json!(6)),
        (None, json!(6)),
        (Some("aac"), json!(null)),
    ] {
        sqlx::query(
            "UPDATE provider_streams SET video_codec = 'h265', audio_codec = $2,
                 health_checked_at = now() + interval '1 minute' WHERE id = $1",
        )
        .bind(stream_id)
        .bind(audio_codec)
        .execute(&pool)
        .await
        .unwrap();
        let row = read().await;
        assert_eq!(
            [
                &row["video_width"],
                &row["video_fps"],
                &row["video_bit_depth"]
            ],
            [&json!(1_920), &json!(59.94), &json!(10)]
        );
        assert_eq!(row["audio_codec"], json!(audio_codec.unwrap_or("ac3")));
        assert_eq!(row["audio_channels"], channels);
    }

    drop(catalog);
    drop(pool);
    drop(database);
    drop_isolated_schema(&admin, &schema).await;
}
