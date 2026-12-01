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
    let queue = app.state.compare_build_storage.config().queue().to_string();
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
    let queue = app.state.compare_build_storage.config().queue().to_string();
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
    let queue = app.state.compare_build_storage.config().queue().to_string();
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
    let queue = app.state.render_build_storage.config().queue().to_string();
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
    let queue = app.state.compare_build_storage.config().queue().to_string();
    wait_for_live_queue(&app, &queue).await;
    let entry = queue_entry(&app, &queue).await;
    assert!(
        entry["recent_worker_starts"].as_i64().unwrap() >= 1,
        "{entry}"
    );
}
