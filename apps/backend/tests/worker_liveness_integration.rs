//! ワーカーの生存監視まわりの統合テスト。
//!
//! 判定そのものは純関数のユニットテストで固定してあるので、ここでは
//! 本物の Postgres に対して SQL が意図どおり動くことだけを見る。

mod common;

use std::time::Duration;

use common::TestApp;
use job::liveness::{
    DEFAULT_STALE_AFTER, QueueHealth, WatchedWorker, observe, queue_health, stale_workers,
};
use reqwest::StatusCode;

async fn wait_for_live_queue(app: &TestApp, queue: &str) -> QueueHealth {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let queues = queue_health(&app.state.pg_pool, DEFAULT_STALE_AFTER)
                .await
                .expect("read queue health");
            if let Some(health) = queues.into_iter().find(|health| {
                health.queue == queue
                    && health.live_workers >= 1
                    && health
                        .newest_heartbeat_age
                        .is_some_and(|age| age < DEFAULT_STALE_AFTER)
            }) {
                return health;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{queue} did not register a fresh heartbeat within 5 seconds"))
}

/// TestApp はワーカーを起動するので、そのキューは「消費者がいる」状態で見える。
#[tokio::test(flavor = "multi_thread")]
async fn queue_health_shows_the_running_workers() {
    let app = TestApp::new().await;
    let queue = app.state.compare_build_storage.config().queue.to_string();
    let compare = wait_for_live_queue(&app, &queue).await;

    assert!(
        compare.live_workers >= 1,
        "a running worker must be counted: {compare:?}"
    );
    let age = compare
        .newest_heartbeat_age
        .expect("a registered worker has a heartbeat");
    assert!(
        age < DEFAULT_STALE_AFTER,
        "a just-started worker must not look stale: {age:?}"
    );
}

/// 登録されていないワーカー ID は「行が無い」として観測され、猶予外では異常になる。
/// ここを取り違えると、起動に失敗したワーカーを永久に見逃す。
#[tokio::test(flavor = "multi_thread")]
async fn an_unregistered_worker_is_observed_as_missing() {
    let app = TestApp::new().await;

    let watched = vec![WatchedWorker {
        queue: "compare_build".to_string(),
        worker_id: "compare_build-worker-never-registered".to_string(),
    }];

    let observed = observe(&app.state.pg_pool, &watched)
        .await
        .expect("observe heartbeats");
    assert_eq!(observed.len(), 1);
    assert_eq!(
        observed[0].1, None,
        "an unknown worker has no heartbeat row"
    );

    let observations: Vec<_> = observed
        .iter()
        .map(|(id, age)| job::liveness::Observation {
            worker_id: id,
            age: *age,
        })
        .collect();
    assert!(stale_workers(&observations, DEFAULT_STALE_AFTER, true).is_empty());
    assert_eq!(
        stale_workers(&observations, DEFAULT_STALE_AFTER, false).len(),
        1
    );
}

/// `/v1/health/queues` は認証なしで読めて、集計値だけを返す。
#[tokio::test(flavor = "multi_thread")]
async fn queues_endpoint_is_public_and_hides_worker_ids() {
    let app = TestApp::new().await;
    let queue = app.state.compare_build_storage.config().queue.to_string();
    wait_for_live_queue(&app, &queue).await;

    let response = app.get("/v1/health/queues").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("queues json");

    let queues = body["queues"].as_array().expect("queues array");
    assert!(!queues.is_empty(), "the test app runs workers: {body}");

    for queue in queues {
        assert!(queue["queue"].is_string());
        assert!(queue["live_workers"].is_i64());
        assert!(queue["waiting_jobs"].is_i64());
    }

    // ワーカー ID（`<queue>-worker-<uuid>`）が漏れていないこと。
    let raw = body.to_string();
    assert!(
        !raw.contains("-worker-"),
        "worker ids must not be exposed: {raw}"
    );
}

/// 待ちジョブが無いキューでは待ち時間が null になる（0 と取り違えない）。
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_reports_no_wait() {
    let app = TestApp::new().await;
    let queue = app.state.compare_build_storage.config().queue.to_string();
    let compare = wait_for_live_queue(&app, &queue).await;

    assert_eq!(compare.waiting_jobs, 0);
    assert_eq!(compare.oldest_wait, None);
}

async fn exec(app: &TestApp, sql: &str, values: Vec<sea_orm::Value>) {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    app.state
        .db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect("execute sql");
}

async fn queue_entry(app: &TestApp, queue: &str) -> serde_json::Value {
    let response = app.get("/v1/health/queues").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("queues json");
    let raw = body.to_string();
    assert!(
        !raw.contains("-worker-"),
        "worker ids must not be exposed: {raw}"
    );
    body["queues"]
        .as_array()
        .expect("queues array")
        .iter()
        .find(|entry| entry["queue"] == queue)
        .cloned()
        .unwrap_or_else(|| panic!("{queue} is missing: {raw}"))
}

/// 実行中件数、孤児回収で戻った待ちジョブ、最古の待ち時間の超過を返す。
#[tokio::test(flavor = "multi_thread")]
async fn queue_health_counts_running_and_recovered_jobs_and_flags_old_waits() {
    let app = TestApp::new().await;
    let queue = format!("health_jobs_{}", uuid::Uuid::new_v4().simple());
    let worker = format!("{queue}-worker-live");
    exec(
        &app,
        "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen) \
         VALUES ($1, $2, 'test', '', NOW())",
        vec![worker.clone().into(), queue.clone().into()],
    )
    .await;
    for (status, attempts, lock_by, age_secs) in [
        // 孤児回収で Pending に戻ったジョブ（attempts >= 1）も待ちに数える。
        ("Pending", 1, None, 3_600.0),
        ("Pending", 0, None, 10.0),
        ("Running", 0, Some(worker.clone()), 5.0),
    ] {
        exec(
            &app,
            "INSERT INTO apalis.jobs (job, id, job_type, status, attempts, max_attempts, run_at, lock_by) \
             VALUES (convert_to('{}', 'UTF8'), $1, $2, $3, $4, 25, NOW() - $5 * INTERVAL '1 second', $6)",
            vec![
                uuid::Uuid::new_v4().to_string().into(),
                queue.clone().into(),
                status.into(),
                attempts.into(),
                age_secs.into(),
                lock_by.into(),
            ],
        )
        .await;
    }

    let entry = queue_entry(&app, &queue).await;
    assert_eq!(entry["waiting_jobs"], 2, "{entry}");
    assert_eq!(entry["running_jobs"], 1, "{entry}");
    assert_eq!(entry["live_workers"], 1, "{entry}");
    assert!(
        entry["oldest_wait_seconds"].as_u64().unwrap() >= 3_600,
        "{entry}"
    );
    assert_eq!(entry["alerts"], serde_json::json!(["oldest_wait_exceeded"]));
}

/// 窓内に起動を繰り返して死んだワーカーがいれば restart_loop、全台が健全な
/// 同時起動（3 replicas）なら出さない。
#[tokio::test(flavor = "multi_thread")]
async fn queue_health_flags_restart_loops_but_not_simultaneous_replicas() {
    let app = TestApp::new().await;
    let looping = format!("health_loop_{}", uuid::Uuid::new_v4().simple());
    let replicas = format!("health_replicas_{}", uuid::Uuid::new_v4().simple());
    // 1 分ごとに落ちては上がり、最後の 1 台だけが生きている。
    for (index, last_seen_secs) in [(0, 400.0), (1, 300.0), (2, 0.0)] {
        exec(
            &app,
            "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen, started_at) \
             VALUES ($1, $2, 'test', '', NOW() - $3 * INTERVAL '1 second', \
                     NOW() - $3 * INTERVAL '1 second' - INTERVAL '30 seconds')",
            vec![
                format!("{looping}-worker-{index}").into(),
                looping.clone().into(),
                last_seen_secs.into(),
            ],
        )
        .await;
    }
    for index in 0..3 {
        exec(
            &app,
            "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen, started_at) \
             VALUES ($1, $2, 'test', '', NOW(), NOW())",
            vec![
                format!("{replicas}-worker-{index}").into(),
                replicas.clone().into(),
            ],
        )
        .await;
    }

    let entry = queue_entry(&app, &looping).await;
    assert_eq!(entry["recent_worker_starts"], 3, "{entry}");
    assert_eq!(
        entry["alerts"],
        serde_json::json!(["restart_loop"]),
        "{entry}"
    );

    let entry = queue_entry(&app, &replicas).await;
    assert_eq!(entry["recent_worker_starts"], 3, "{entry}");
    assert_eq!(entry["live_workers"], 3, "{entry}");
    assert_eq!(entry["alerts"], serde_json::json!([]), "{entry}");
}

/// Storybook を受け付ける構成では、runner が一度も起動していなくても
/// render_build を「消費者 0 台」として出す。
#[tokio::test(flavor = "multi_thread")]
async fn an_expected_render_queue_without_runners_is_flagged() {
    let app = TestApp::new_with(common::TestAppOptions {
        storybook_render_enabled: Some(true),
        without_render_worker: true,
        ..common::TestAppOptions::default()
    })
    .await;
    let queue = app.state.render_build_storage.config().queue.to_string();
    let entry = queue_entry(&app, &queue).await;
    assert_eq!(entry["live_workers"], 0, "{entry}");
    assert_eq!(entry["waiting_jobs"], 0, "{entry}");
    assert_eq!(entry["running_jobs"], 0, "{entry}");
    assert_eq!(
        entry["alerts"],
        serde_json::json!(["no_live_workers"]),
        "{entry}"
    );
}

/// apalis の登録 SQL は `started_at` を埋めないので、既定値で起動時刻が入ること。
#[tokio::test(flavor = "multi_thread")]
async fn registered_workers_record_their_start_time() {
    let app = TestApp::new().await;
    let queue = app.state.compare_build_storage.config().queue.to_string();
    wait_for_live_queue(&app, &queue).await;
    let entry = queue_entry(&app, &queue).await;
    assert!(
        entry["recent_worker_starts"].as_i64().unwrap() >= 1,
        "{entry}"
    );
}

/// apalis-postgres 1.0 未満（`rc.8`）のマイグレーション履歴（version, checksum hex）。
const RC8_MIGRATIONS: [(&str, &str); 19] = [
    (
        "20220530084123",
        "0e2ae5fd117c32925d7ff4ba4f26368269fba7706bf1c3e9578a763a3e2acc5fd44c8edf2aa25e7c0ac1c6ebc8e95a9a",
    ),
    (
        "20220709210445",
        "14f906e53a627f1b27996e74e8e69dbc29ee70519e7af4f0032a27c75ed706a34af8bafecc8f8572855f314cbc5a7ba9",
    ),
    (
        "20230330210841",
        "d9b6e57e6de60db1647e2447cf36bf0eafbec266f1d482bd196affc97617efbc4c07bad826706c7b3a0b3960cf9f727b",
    ),
    (
        "20230408110421",
        "3656a91fe9c652ca23df775a601409a9252357f47088d6bcf2025fda2dd67e50c99ad94d1d2ca569c91c343189c58e33",
    ),
    (
        "20230408234928",
        "176c3acaf1097ff45da76d4c746af766640027b6721a056b3fc3fcc4ab8192344920b4415e8dae46f5136ee223ed5f6b",
    ),
    (
        "20240225141841",
        "c53560b7a312915d696ed6c7e18bda478d9bf1278c4d59e3c53b47c45d8a903f089c728a5ff2e131cd5b629cdfe7d4cb",
    ),
    (
        "20250210092135",
        "810786bd8f1007bf523bec8ed9de0a9ae789e634e5434a1a5cc9c1b766bd758b4d37912ef390dcf95e8de23910eeef55",
    ),
    (
        "20250223193249",
        "cfda3f3d62b4122b6321af0e45ba162fd3ad5d07f95e4eefe858600551167e31454ebd57d45b62e880336fcfef3ef2a7",
    ),
    (
        "20250307001101",
        "b5d318f2da5e909d66db190f58b76ae52f6808733d2a88d180555430d28518fee783fb0ff1e1c37ed1dc79627abd9694",
    ),
    (
        "20250404160441",
        "962242ef0971de54905cafbdefe26a3c1f32c1c52ef13b6937c2920445b1ce97cd2dcf7db9c293becc95dc55412e7a15",
    ),
    (
        "20250722071207",
        "b3a1f712f8fbdfe38004134d8f55e49857b764f3277f38dd9d13299d5e0afbc895005b62fa0355b8a0d8595a38be6db7",
    ),
    (
        "20251018164839",
        "e4e3d1efc77746e4db164b49017c90785613b35520da84f9a5a3f8981d60420d9dec3c94af9e8632ab711ffac7c1e199",
    ),
    (
        "20251018164912",
        "803a4510201392a36e20ef81c9b05230ffa734a292c875f87ea65bc73944642b1d260a38741c4bdb88c0096338c152c0",
    ),
    (
        "20251018165007",
        "dcbb8181c56cc4b9511ddc940f81f5bb9420436d0f4edf1bc9978011324e6b8d5437c50830b8651e2168608d04977272",
    ),
    (
        "20251018165033",
        "21b1264f3881a4cf4fb209ff2cc75c21946441691745d7cbc9ab1dd812a1e1c08648e47ea8b4de060784da581dab2246",
    ),
    (
        "20251018165056",
        "dd02b7e9c23a7da0f71bff73b469c51b7305d1830e7f4bd6de083c11315e8492801e242755d9981381760a5ace6d8fe7",
    ),
    (
        "20251018165121",
        "a99e6c60687ec15c1bf8132763db63a0d9d18e1ee814527254fc95ee733e65bdf2f0ae64ca86cae0d1f232654d189fda",
    ),
    (
        "20251225090252",
        "fd9f16bd772c5682ecb3f6b0a21efed5581a85316770ab8d620b38346e9319ae239ef784e8eb46735d6be735e7b3b5be",
    ),
    (
        "20260508093314",
        "f2686534e1abbba2fcde715c1ca724e7937a4e1f49d6a9a462ed4f1c2e8b83518f4f78868a111d6451afba770207c2d0",
    ),
];

const SQLX_MIGRATIONS_TABLE_DDL: &str = "CREATE TABLE IF NOT EXISTS {table} (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
    success BOOLEAN NOT NULL,
    checksum BYTEA NOT NULL,
    execution_time BIGINT NOT NULL
)";

/// テストごとに独立した DB を作り、apalis のスキーマ移行を本物の Postgres で試す。
struct ApalisUpgradeDb {
    admin: sea_orm::DatabaseConnection,
    name: String,
    db: sea_orm::DatabaseConnection,
    pool: job::PgPool,
}

impl ApalisUpgradeDb {
    async fn new(app: &TestApp) -> Self {
        use sea_orm::ConnectionTrait;
        let base = std::env::var("DATABASE_URL").expect("DATABASE_URL is set by the test harness");
        let mut parsed = url::Url::parse(&base).expect("valid DATABASE_URL");
        let name = format!("apalis_upgrade_{}", uuid::Uuid::new_v4().simple());
        parsed.set_path(&format!("/{name}"));
        let url = parsed.to_string();
        app.state
            .db
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .expect("create test database");
        let pool = job::setup_pool(&url).await.expect("connect apalis pool");
        let db = ::common::db::connect_database(&url)
            .await
            .expect("connect seaorm database");
        Self {
            admin: app.state.db.clone(),
            name,
            db,
            pool,
        }
    }

    async fn cleanup(self) {
        use sea_orm::ConnectionTrait;
        self.pool.close().await;
        let _ = self.db.close().await;
        self.admin
            .execute_unprepared(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
            .await
            .expect("drop test database");
    }

    async fn exec(&self, sql: &str) {
        use sea_orm::ConnectionTrait;
        self.db.execute_unprepared(sql).await.expect("execute sql");
    }

    async fn scalar<T>(&self, sql: &str) -> T
    where
        T: sea_orm::TryGetable,
    {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!("SELECT ({sql}) AS value"),
                vec![],
            ))
            .await
            .expect("query scalar")
            .expect("scalar row");
        row.try_get("", "value").expect("scalar value")
    }
}

/// `rc.8` の DDL と 19 本の履歴行を持つ、1.0 未満の DB 状態を作る。
async fn seed_rc8_database(db: &ApalisUpgradeDb) {
    db.exec(include_str!("fixtures/apalis_rc8_schema.sql"))
        .await;
    db.exec(&SQLX_MIGRATIONS_TABLE_DDL.replace("{table}", "public._sqlx_migrations"))
        .await;
    for (version, checksum) in RC8_MIGRATIONS {
        db.exec(&format!(
            "INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES ({version}, 'legacy', true, decode('{checksum}', 'hex'), 0)"
        ))
        .await;
    }
    db.exec(
        "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES ('rc8-worker', 'compare_build', 'PgStorage', '', now() - interval '1 minute', NULL)",
    )
    .await;
    db.exec(
        "INSERT INTO apalis.jobs (job, id, job_type, status, metadata) VALUES \
         (convert_to('{}', 'UTF8'), 'rc8-job-null', 'compare_build', 'Done', NULL), \
         (convert_to('{}', 'UTF8'), 'rc8-job-empty', 'compare_build', 'Done', '{}'::jsonb), \
         (convert_to('{}', 'UTF8'), 'rc8-job-value', 'compare_build', 'Done', '{\"k\":\"v\"}'::jsonb)",
    )
    .await;
}

async fn assert_migrated_to_1x(db: &ApalisUpgradeDb) {
    let count: i64 = db
        .scalar("SELECT count(*) FROM apalis._sqlx_migrations")
        .await;
    assert_eq!(count, 24, "all 1.x migrations must be recorded");
    let public_exists: bool = db
        .scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
        .await;
    assert!(!public_exists, "legacy history table must move to apalis");
    let jobs: i64 = db.scalar("SELECT count(*) FROM apalis.jobs").await;
    assert_eq!(jobs, 3, "existing jobs must be preserved");
}

/// `rc.8` の DB を `apply_apalis_schema` で 1.x へ移行すると、履歴移設・
/// チェックサム更新・新規 5 本の適用（metadata の hstore 変換を含む）が完了し、
/// 既存ジョブとワーカー行を失わずに新しいジョブを投入・取得できる。
#[tokio::test(flavor = "multi_thread")]
async fn apalis_schema_upgrade_from_rc8_relocates_history_and_preserves_jobs() {
    let app = TestApp::new().await;
    let db = ApalisUpgradeDb::new(&app).await;
    seed_rc8_database(&db).await;

    job::apply_apalis_schema(&db.pool)
        .await
        .expect("upgrade rc.8 database to 1.x");
    assert_migrated_to_1x(&db).await;

    let udt: String = db
        .scalar(
            "SELECT udt_name FROM information_schema.columns \
             WHERE table_schema = 'apalis' AND table_name = 'jobs' AND column_name = 'metadata'",
        )
        .await;
    assert_eq!(udt, "hstore", "metadata must be converted to hstore");
    let null_metadata: bool = db
        .scalar("SELECT metadata IS NULL FROM apalis.jobs WHERE id = 'rc8-job-null'")
        .await;
    assert!(null_metadata, "NULL metadata must stay NULL");
    // 上流の移行 SQL は `jsonb_each_text('{}')` が 0 行だと `hstore(NULL, NULL)` を書き、
    // 空オブジェクトは NULL になる。行そのものは残る。
    let empty_metadata: bool = db
        .scalar("SELECT metadata IS NULL FROM apalis.jobs WHERE id = 'rc8-job-empty'")
        .await;
    assert!(empty_metadata, "empty jsonb object becomes NULL hstore");
    let value: Option<String> = db
        .scalar("SELECT metadata -> 'k' FROM apalis.jobs WHERE id = 'rc8-job-value'")
        .await;
    assert_eq!(value.as_deref(), Some("v"));

    let started_at_set: bool = db
        .scalar("SELECT started_at IS NOT NULL FROM apalis.workers WHERE id = 'rc8-worker'")
        .await;
    assert!(started_at_set, "NULL started_at must be backfilled");
    let default: Option<String> = db
        .scalar(
            "SELECT column_default FROM information_schema.columns \
             WHERE table_schema = 'apalis' AND table_name = 'workers' AND column_name = 'started_at'",
        )
        .await;
    assert!(
        default
            .as_deref()
            .is_some_and(|value| value.to_lowercase().contains("now()")),
        "started_at default must be now(): {default:?}"
    );

    let storage = job::compare_build::build_storage_for_queue(&db.pool, "compare_build");
    job::compare_build::enqueue(&storage, job::CompareBuildJob::new(uuid::Uuid::new_v4()))
        .await
        .expect("enqueue compare build job after upgrade");
    let fetchable: i64 = db
        .scalar("SELECT count(*) FROM apalis.get_jobs('rc8-worker', 'compare_build', 5)")
        .await;
    assert_eq!(fetchable, 1, "new job must be fetchable through apalis");

    db.cleanup().await;
}

/// 本番では複数プロセスが同時に起動して同じ移設を呼ぶ。直列化され、全員成功し、
/// 再呼び出しも冪等に通る。
#[tokio::test(flavor = "multi_thread")]
async fn apalis_schema_upgrade_is_safe_under_concurrent_startups() {
    let app = TestApp::new().await;
    let db = ApalisUpgradeDb::new(&app).await;
    seed_rc8_database(&db).await;

    tokio::try_join!(
        job::apply_apalis_schema(&db.pool),
        job::apply_apalis_schema(&db.pool),
        job::apply_apalis_schema(&db.pool),
    )
    .expect("concurrent startups must all succeed");
    job::apply_apalis_schema(&db.pool)
        .await
        .expect("re-applying the schema must be idempotent");
    assert_migrated_to_1x(&db).await;

    db.cleanup().await;
}

/// 1.x の `setup` を空の `apalis._sqlx_migrations` を作ったまま失敗した後遺症から、
/// 旧履歴が残っていれば復旧できる。
#[tokio::test(flavor = "multi_thread")]
async fn apalis_schema_upgrade_recovers_from_empty_apalis_migrations_table() {
    let app = TestApp::new().await;
    let db = ApalisUpgradeDb::new(&app).await;
    seed_rc8_database(&db).await;
    db.exec(&SQLX_MIGRATIONS_TABLE_DDL.replace("{table}", "apalis._sqlx_migrations"))
        .await;

    job::apply_apalis_schema(&db.pool)
        .await
        .expect("recover from empty apalis migration table");
    assert_migrated_to_1x(&db).await;

    db.cleanup().await;
}

/// apalis と無関係な `public._sqlx_migrations` には触れず、apalis 側を独立に作る。
#[tokio::test(flavor = "multi_thread")]
async fn apalis_schema_setup_leaves_unrelated_public_sqlx_migrations_alone() {
    let app = TestApp::new().await;
    let db = ApalisUpgradeDb::new(&app).await;
    db.exec(&SQLX_MIGRATIONS_TABLE_DDL.replace("{table}", "public._sqlx_migrations"))
        .await;
    db.exec(
        "INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (1, 'app migration', true, decode('abcd', 'hex'), 0)",
    )
    .await;

    job::apply_apalis_schema(&db.pool)
        .await
        .expect("set up apalis schema next to unrelated app migrations");

    let public_exists: bool = db
        .scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
        .await;
    assert!(public_exists, "unrelated public._sqlx_migrations must stay");
    let rows: i64 = db
        .scalar("SELECT count(*) FROM public._sqlx_migrations WHERE version = 1")
        .await;
    assert_eq!(rows, 1);
    let checksum: String = db
        .scalar("SELECT encode(checksum, 'hex') FROM public._sqlx_migrations WHERE version = 1")
        .await;
    assert_eq!(checksum, "abcd");
    let apalis_rows: i64 = db
        .scalar("SELECT count(*) FROM apalis._sqlx_migrations")
        .await;
    assert_eq!(apalis_rows, 24);

    db.cleanup().await;
}

/// 最初の `get_stream` で止まるテスト用ストレージ。
struct GatedStorage {
    inner: std::sync::Arc<dyn service::storage::StorageBackend>,
    started: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
    released: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl service::storage::StorageBackend for GatedStorage {
    async fn upload(
        &self,
        key: &str,
        stream: service::storage::ByteStream,
        content_length: u64,
        mime: &str,
    ) -> Result<(), service::storage::StorageError> {
        self.inner.upload(key, stream, content_length, mime).await
    }

    async fn delete(&self, key: &str) -> Result<(), service::storage::StorageError> {
        self.inner.delete(key).await
    }

    async fn object_size(&self, key: &str) -> Result<Option<u64>, service::storage::StorageError> {
        self.inner.object_size(key).await
    }

    async fn get_stream(
        &self,
        key: &str,
    ) -> Result<service::storage::ByteStream, service::storage::StorageError> {
        if !self
            .released
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.started.notify_one();
            self.release.notified().await;
        }
        self.inner.get_stream(key).await
    }
}

async fn scalar<T: sea_orm::TryGetable>(
    app: &TestApp,
    sql: &str,
    values: Vec<sea_orm::Value>,
) -> T {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let row = app
        .state
        .db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect("query scalar")
        .expect("scalar row");
    row.try_get("", "value").expect("scalar value")
}

/// 停止要求後、実行中ジョブの完走を待つ間もハートビートを維持し、
/// 孤児回収で別ワーカーに取り直されないこと。
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_keeps_heartbeat_fresh_and_prevents_orphan_recovery_while_draining() {
    use sea_orm::ConnectionTrait;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::{Notify, watch};

    let app = TestApp::new().await;
    let db = &app.state.db;

    app.login_as_new_user().await;
    let tenant_slug = format!("hb-{}", uuid::Uuid::new_v4().simple());
    let response = app
        .post_json(
            "/v1/tenants",
            serde_json::json!({ "name": "HB", "slug": tenant_slug }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "create tenant");
    let tenant: serde_json::Value = response.json().await.expect("tenant json");
    let tenant_id: uuid::Uuid = tenant["id"].as_str().expect("tenant id").parse().unwrap();

    let project_slug = format!("hb-{}", uuid::Uuid::new_v4().simple());
    let response = app
        .post_json(
            &format!("/v1/tenants/{tenant_id}/projects"),
            serde_json::json!({ "name": "HB", "slug": project_slug }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "create project");
    let project_json: serde_json::Value = response.json().await.expect("project json");
    let project_id: uuid::Uuid = project_json["id"]
        .as_str()
        .expect("project id")
        .parse()
        .unwrap();

    let project = service::projects::get_project(db, project_id)
        .await
        .expect("load project");
    let build = service::builds::create_build(
        db,
        &project,
        "main".to_string(),
        "sha".to_string(),
        None,
        None,
        entity::builds::BuildMode::Screenshots,
    )
    .await
    .expect("create build");
    let build_id = build.id;
    service::builds::transition(db, build, entity::builds::BuildStatus::Queued)
        .await
        .expect("queue build");
    let baseline_id = uuid::Uuid::new_v4();
    db.execute_unprepared(&format!(
        "INSERT INTO baselines (id, project_id, branch, created_at) \
         VALUES ('{baseline_id}', '{project_id}', 'main', NOW())"
    ))
    .await
    .expect("insert baseline");

    let png = service::screenshots::encode_png(&image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba([10, 20, 30, 255]),
    ))
    .expect("encode png");
    service::screenshots::store_screenshot(
        db,
        &app.state.storage,
        tenant_id,
        project_id,
        build_id,
        ::common::validation::ScreenshotName::parse("home").expect("screenshot name"),
        png.clone(),
    )
    .await
    .expect("store screenshot");
    let baseline_key = format!("baseline/{baseline_id}/home.png");
    service::screenshots::upload_png(&app.state.storage, &baseline_key, png)
        .await
        .expect("upload baseline png");
    db.execute_unprepared(&format!(
        "INSERT INTO baseline_entries (id, baseline_id, name, storage_key, width, height) \
         VALUES ('{}', '{baseline_id}', 'home', '{baseline_key}', 2, 2)",
        uuid::Uuid::new_v4()
    ))
    .await
    .expect("insert baseline entry");

    let queue = format!("compare_shutdown_hb_{}", uuid::Uuid::new_v4().simple());
    let storage = job::compare_build::build_storage_for_queue(&app.state.pg_pool, &queue);
    let mut config = storage.config().clone();
    config.heartbeat_interval = Duration::from_secs(1);
    config.missed_heartbeats = 3;
    let storage = Arc::new(storage.with_config(config));
    job::compare_build::enqueue(&storage, job::CompareBuildJob::new(build_id))
        .await
        .expect("enqueue compare job");

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut job_state = backend::server::job_state_from(&app.state);
    job_state.storage = Arc::new(GatedStorage {
        inner: app.state.storage.clone(),
        started: started.clone(),
        release: release.clone(),
        released: AtomicBool::new(false),
    });
    job_state.compare_build_storage = storage.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = backend::server::spawn_compare_build_worker_with_state(
        storage.clone(),
        job_state,
        shutdown_rx,
    );
    let worker_id = worker.worker_id.clone();

    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("compare job reached the storage gate");
    let status: String = scalar(
        &app,
        "SELECT status AS value FROM apalis.jobs WHERE job_type = $1",
        vec![queue.clone().into()],
    )
    .await;
    assert_eq!(status, "Running");

    let last_seen_at_shutdown: f64 = scalar(
        &app,
        "SELECT EXTRACT(EPOCH FROM last_seen)::float8 AS value FROM apalis.workers WHERE id = $1",
        vec![worker_id.clone().into()],
    )
    .await;
    shutdown_tx.send(true).expect("send shutdown");
    tokio::time::sleep(Duration::from_millis(3500)).await;

    let last_seen_after: f64 = scalar(
        &app,
        "SELECT EXTRACT(EPOCH FROM last_seen)::float8 AS value FROM apalis.workers WHERE id = $1",
        vec![worker_id.clone().into()],
    )
    .await;
    assert!(
        last_seen_after > last_seen_at_shutdown,
        "shutdown heartbeat must advance last_seen: {last_seen_at_shutdown} -> {last_seen_after}"
    );
    let requeued =
        job::runner_protocol::reenqueue_orphaned(&app.state.db, &queue, Duration::from_secs(3))
            .await
            .expect("reenqueue orphaned");
    assert_eq!(
        requeued, 0,
        "the in-flight job must not be re-enqueued while draining"
    );
    let status: String = scalar(
        &app,
        "SELECT status AS value FROM apalis.jobs WHERE job_type = $1",
        vec![queue.clone().into()],
    )
    .await;
    assert_eq!(status, "Running");

    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), worker.handle)
        .await
        .expect("worker exits after draining")
        .expect("join worker");
    assert!(result.is_ok(), "worker must exit cleanly: {result:?}");

    let status: String = scalar(
        &app,
        "SELECT status AS value FROM apalis.jobs WHERE job_type = $1",
        vec![queue.clone().into()],
    )
    .await;
    assert_eq!(status, "Done");
    let build_status: String = scalar(
        &app,
        "SELECT status AS value FROM builds WHERE id = $1",
        vec![build_id.into()],
    )
    .await;
    assert_eq!(build_status, "passed");

    // 終了直前に発行済みのハートビートがドロップ後にコミットし得るので 1 間隔待ってから基準を取る。
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let last_seen_after_exit: f64 = scalar(
        &app,
        "SELECT EXTRACT(EPOCH FROM last_seen)::float8 AS value FROM apalis.workers WHERE id = $1",
        vec![worker_id.clone().into()],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let last_seen_later: f64 = scalar(
        &app,
        "SELECT EXTRACT(EPOCH FROM last_seen)::float8 AS value FROM apalis.workers WHERE id = $1",
        vec![worker_id.into()],
    )
    .await;
    assert_eq!(
        last_seen_later, last_seen_after_exit,
        "shutdown heartbeat must stop with the worker"
    );
}
