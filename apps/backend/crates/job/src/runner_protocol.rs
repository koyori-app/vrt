//! 外部 HTTP runner のプロトコル。
//!
//! DB やストレージへ直接つながない外部 runner は、API の `/v1/runner/*` を通して
//! `render_build` キューを消費する。サーバー側（この前半）は内部 runner と同じ
//! `apalis.jobs` / `apalis.workers` を使い、クライアント側（後半）は撮影手順を
//! [`crate::render_build::execute_render_pipeline`] で内部 runner と共有する。
//!
//! ## リースのフェンシング
//!
//! `/register` は `http-runner:{runner_id}:{uuid}` 形式の `worker_id` を発行する。
//! ジョブ操作はすべて次を検査し、満たさなければ `409 runner job lease lost` で拒否する。
//!
//! 1. `worker_id` が認証済み runner の接頭辞を持つ
//! 2. `apalis.jobs` の行が `status = 'Running' AND lock_by = worker_id`
//! 3. テナント専属 runner なら、ビルドの `projects.tenant_id` が runner と一致する
//!
//! 孤児回収や失効でリースを失った旧 runner（ゾンビ）の遅延リクエストはここで止まる。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, FromQueryResult,
    QueryFilter, Statement, TransactionTrait, prelude::Uuid,
};

use common::error::AppError;
use common::validation::ScreenshotName;
use entity::builds::{BuildFailureOrigin, BuildMode, BuildStatus};
use entity::{render_runners, screenshots};
use payload::runners::{
    ClaimedRenderJobResponse, RegisterRunnerSessionResponse, RunnerAppendLogsRequest,
    RunnerCompleteJobRequest, RunnerFailJobRequest, RunnerHeartbeatRequest, RunnerLogLevel,
    RunnerLogLineRequest, RunnerPollRequest, RunnerReuseScreenshotRequest,
};
use service::build_logs::LogLevel;

use crate::render_build::{RenderBuildJob, RenderPipelineInput, RenderSink};
use crate::{CompareBuildStorage, GithubStatusStorage};

/// 外部 runner の `worker_id` の接頭辞。
pub const HTTP_WORKER_PREFIX: &str = "http-runner:";
/// 外部 runner が `/heartbeat` を送る間隔。apalis のハートビートと揃える。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// 心拍が途絶えた外部 runner のジョブを再投入するまでの時間（apalis の既定と同じ）。
pub const REENQUEUE_ORPHANED_AFTER: Duration = Duration::from_secs(300);
/// リースを失ったリクエストへの応答。
pub const LEASE_LOST_MESSAGE: &str = "runner job lease lost";

fn lease_lost() -> AppError {
    AppError::ConflictDetail(LEASE_LOST_MESSAGE.into())
}

fn stmt(sql: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// この runner の `worker_id` が持つ接頭辞。
pub fn worker_prefix(runner_id: Uuid) -> String {
    format!("{HTTP_WORKER_PREFIX}{runner_id}:")
}

/// プロセス（セッション）ごとの `worker_id` を `apalis.workers` へ登録する。
pub async fn register_http_worker(
    db: &DatabaseConnection,
    queue: &str,
    runner: &render_runners::Model,
) -> Result<RegisterRunnerSessionResponse, AppError> {
    let worker_id = format!("{}{}", worker_prefix(runner.id), Uuid::new_v4());
    db.execute_raw(stmt(
        "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES ($1, $2, 'HttpRunner', '', NOW(), NOW())",
        vec![worker_id.clone().into(), queue.into()],
    ))
    .await?;
    service::runners::touch_runner_last_seen(db, runner.id).await?;
    Ok(RegisterRunnerSessionResponse {
        worker_id,
        runner_id: runner.id,
        runner_name: runner.name.clone(),
        tenant_id: runner.tenant_id,
        heartbeat_interval_secs: HEARTBEAT_INTERVAL.as_secs(),
    })
}

/// `worker_id` がこの runner のもので、登録済みであることを確かめて心拍を記録する。
async fn touch_worker<C: ConnectionTrait>(
    db: &C,
    runner: &render_runners::Model,
    worker_id: &str,
) -> Result<(), AppError> {
    if !worker_id.starts_with(&worker_prefix(runner.id)) {
        return Err(lease_lost());
    }
    let updated = db
        .execute_raw(stmt(
            "UPDATE apalis.workers SET last_seen = NOW() WHERE id = $1",
            vec![worker_id.into()],
        ))
        .await?;
    if updated.rows_affected() == 0 {
        return Err(lease_lost());
    }
    service::runners::touch_runner_last_seen(db, runner.id).await?;
    Ok(())
}

/// 心拍の途絶えたワーカーが掴んだジョブを `Pending` へ戻す。
///
/// apalis の `reenqueue_orphaned` と同じ条件。内部 runner が 0 台でも孤児回収が
/// 動くよう、外部 runner の `/poll` からも呼ぶ。
pub async fn reenqueue_orphaned<C: ConnectionTrait>(
    db: &C,
    queue: &str,
    dead_for: Duration,
) -> Result<u64, AppError> {
    let result = db
        .execute_raw(stmt(
            "UPDATE apalis.jobs SET status = 'Pending', done_at = NULL, lock_by = NULL, \
                 lock_at = NULL, attempts = attempts + 1, \
                 last_result = '{\"Err\": \"Re-enqueued due to worker heartbeat timeout.\"}' \
             WHERE id IN ( \
                 SELECT jobs.id FROM apalis.jobs \
                 INNER JOIN apalis.workers ON lock_by = workers.id \
                 WHERE (status = 'Running' OR status = 'Queued') \
                   AND NOW() - apalis.workers.last_seen >= $1 * INTERVAL '1 second' \
                   AND apalis.workers.worker_type = $2)",
            vec![dead_for.as_secs_f64().into(), queue.into()],
        ))
        .await?;
    Ok(result.rows_affected())
}

#[derive(FromQueryResult)]
struct JobRow {
    id: String,
    status: String,
    lock_by: Option<String>,
    job: Vec<u8>,
    attempts: i32,
    max_attempts: i32,
}

fn decode_job(row: &JobRow) -> Result<RenderBuildJob, AppError> {
    serde_json::from_slice(&row.job)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("decode render job {}: {e}", row.id)))
}

/// リースを確認できたジョブ。
pub struct Lease {
    pub task_id: String,
    pub job: RenderBuildJob,
    pub build: entity::builds::Model,
    pub project: entity::projects::Model,
}

enum LeaseState {
    Held(Box<Lease>),
    /// 同じ `worker_id` が既に完了させている（`/complete`・`/fail` の再送）。
    AlreadyDone,
}

async fn load_lease<C: ConnectionTrait>(
    db: &C,
    queue: &str,
    runner: &render_runners::Model,
    worker_id: &str,
    task_id: &str,
    lock: bool,
) -> Result<LeaseState, AppError> {
    if !worker_id.starts_with(&worker_prefix(runner.id)) {
        return Err(lease_lost());
    }
    let sql = if lock {
        "SELECT id, status, lock_by, job, attempts, max_attempts FROM apalis.jobs \
         WHERE id = $1 AND job_type = $2 FOR UPDATE"
    } else {
        "SELECT id, status, lock_by, job, attempts, max_attempts FROM apalis.jobs \
         WHERE id = $1 AND job_type = $2"
    };
    let row = JobRow::find_by_statement(stmt(sql, vec![task_id.into(), queue.into()]))
        .one(db)
        .await?
        .ok_or_else(lease_lost)?;
    if row.lock_by.as_deref() != Some(worker_id) {
        return Err(lease_lost());
    }
    match row.status.as_str() {
        "Running" => {}
        "Done" => return Ok(LeaseState::AlreadyDone),
        _ => return Err(lease_lost()),
    }
    let job = decode_job(&row)?;
    let build = service::builds::get_build(db, job.build_id).await?;
    let project = service::projects::get_project(db, build.project_id).await?;
    if let Some(tenant_id) = runner.tenant_id
        && project.tenant_id != tenant_id
    {
        return Err(lease_lost());
    }
    Ok(LeaseState::Held(Box::new(Lease {
        task_id: row.id,
        job,
        build,
        project,
    })))
}

/// リースを検証して返す（ログ・バンドル取得・スクリーンショット保存の前段）。
pub async fn verify_lease<C: ConnectionTrait>(
    db: &C,
    queue: &str,
    runner: &render_runners::Model,
    worker_id: &str,
    task_id: &str,
    lock: bool,
) -> Result<Lease, AppError> {
    match load_lease(db, queue, runner, worker_id, task_id, lock).await? {
        LeaseState::Held(lease) => Ok(*lease),
        LeaseState::AlreadyDone => Err(lease_lost()),
    }
}

/// リースを検証し、ワーカーと runner の心拍を記録する（`/heartbeat`）。
pub async fn verify_and_heartbeat_lease(
    db: &DatabaseConnection,
    queue: &str,
    runner: &render_runners::Model,
    request: &RunnerHeartbeatRequest,
    task_id: &str,
) -> Result<(), AppError> {
    verify_lease(db, queue, runner, &request.worker_id, task_id, false).await?;
    touch_worker(db, runner, &request.worker_id).await
}

fn compare_handoff_key(task_id: &str) -> String {
    // 内部 runner（`render_build::process`）と同じキー。どちらが完了させても
    // 比較ジョブは 1 件だけになる。
    format!("render-build:{task_id}:compare")
}

async fn mark_job_done<C: ConnectionTrait>(
    db: &C,
    task_id: &str,
    worker_id: &str,
) -> Result<bool, AppError> {
    let result = db
        .execute_raw(stmt(
            "UPDATE apalis.jobs SET status = 'Done', attempts = attempts + 1, done_at = NOW(), \
                 last_result = '{\"Ok\": null}' \
             WHERE id = $1 AND lock_by = $2 AND status = 'Running'",
            vec![task_id.into(), worker_id.into()],
        ))
        .await?;
    Ok(result.rows_affected() > 0)
}

/// 次のジョブを 1 件 claim する（`/poll`）。無ければ `None`。
///
/// テナント専属 runner は自テナントのビルドだけを、サービス共有 runner は全テナントの
/// ビルドを取る。内部 runner と同じ行を `FOR UPDATE OF j SKIP LOCKED` で取り合うので、
/// 1 つのジョブを複数の runner が同時に持つことはない。
#[allow(clippy::too_many_arguments)]
pub async fn claim_next_for_runner(
    db: &DatabaseConnection,
    storage: &Arc<dyn service::storage::StorageBackend>,
    github_status_storage: &GithubStatusStorage,
    storage_min_retention_days: u32,
    queue: &str,
    compare_build_storage: &CompareBuildStorage,
    runner: &render_runners::Model,
    request: &RunnerPollRequest,
) -> Result<Option<ClaimedRenderJobResponse>, AppError> {
    let worker_id = request.worker_id.as_str();
    touch_worker(db, runner, worker_id).await?;
    // runner は手が空いたときにしか /poll しないので、このセッションがまだ掴んでいる
    // ジョブは応答を受け取れなかった取りこぼしか、通信断で打ち切った撮影である。
    // 心拍は生きていて孤児回収に掛からないため、ここで `Pending` へ戻す（下の claim で
    // 取り直せる）。毎回失敗するジョブが撮り直し続けないよう、回数は数える。
    db.execute_raw(stmt(
        "UPDATE apalis.jobs SET status = 'Pending', lock_by = NULL, lock_at = NULL, \
             attempts = attempts + 1 \
         WHERE lock_by = $1 AND status IN ('Running', 'Queued')",
        vec![worker_id.into()],
    ))
    .await?;
    reenqueue_orphaned(db, queue, REENQUEUE_ORPHANED_AFTER).await?;

    // 終端済み・引き渡し修復だけのジョブは片付けて次を探す。無限に回らないよう上限を置く。
    for _ in 0..20 {
        let txn = db.begin().await?;
        let (sql, values): (&str, Vec<sea_orm::Value>) = match runner.tenant_id {
            Some(tenant_id) => (
                "SELECT j.id, j.status, j.lock_by, j.job, j.attempts, j.max_attempts \
                 FROM apalis.jobs j \
                 JOIN builds b ON b.id = (convert_from(j.job, 'UTF8')::jsonb ->> 'build_id')::uuid \
                 JOIN projects p ON p.id = b.project_id \
                 WHERE j.job_type = $1 \
                   AND (j.status = 'Pending' OR (j.status = 'Failed' AND j.attempts < j.max_attempts)) \
                   AND j.run_at <= NOW() AND p.tenant_id = $2 \
                 ORDER BY j.priority DESC, j.run_at ASC LIMIT 1 FOR UPDATE OF j SKIP LOCKED",
                vec![queue.into(), tenant_id.into()],
            ),
            None => (
                "SELECT j.id, j.status, j.lock_by, j.job, j.attempts, j.max_attempts \
                 FROM apalis.jobs j \
                 WHERE j.job_type = $1 \
                   AND (j.status = 'Pending' OR (j.status = 'Failed' AND j.attempts < j.max_attempts)) \
                   AND j.run_at <= NOW() \
                 ORDER BY j.priority DESC, j.run_at ASC LIMIT 1 FOR UPDATE OF j SKIP LOCKED",
                vec![queue.into()],
            ),
        };
        let Some(row) = JobRow::find_by_statement(stmt(sql, values))
            .one(&txn)
            .await?
        else {
            txn.commit().await?;
            return Ok(None);
        };
        txn.execute_raw(stmt(
            "UPDATE apalis.jobs SET status = 'Running', lock_by = $2, lock_at = NOW() WHERE id = $1",
            vec![row.id.clone().into(), worker_id.into()],
        ))
        .await?;

        let job = decode_job(&row)?;
        let build = match service::builds::get_build(&txn, job.build_id).await {
            Ok(build) => build,
            // ビルドが消えたジョブを残すと、毎回の /poll が同じ行で 404 を返し続ける。
            Err(AppError::NotFound) => {
                tracing::info!(build_id = %job.build_id, "dropping render job of a deleted build");
                mark_job_done(&txn, &row.id, worker_id).await?;
                txn.commit().await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let build = match (build.mode, build.status) {
            (BuildMode::Storybook, BuildStatus::Queued) => {
                service::builds::transition(&txn, build, BuildStatus::Rendering).await?
            }
            (BuildMode::Storybook, BuildStatus::Rendering) => build,
            (BuildMode::Storybook, BuildStatus::Processing) => {
                // 撮影済みで比較投入前に落ちた経路。引き渡しだけ修復して完了させる。
                txn.commit().await?;
                crate::compare_build::enqueue_idempotent(
                    compare_build_storage,
                    crate::CompareBuildJob::new(build.id),
                    &compare_handoff_key(&row.id),
                )
                .await
                .map_err(AppError::Internal)?;
                mark_job_done(db, &row.id, worker_id).await?;
                tracing::info!(build_id = %build.id, "recovered render-to-compare handoff via runner poll");
                continue;
            }
            (mode, status) => {
                tracing::info!(build_id = %build.id, ?mode, ?status, "skipping render job outside the queued/rendering phases");
                mark_job_done(&txn, &row.id, worker_id).await?;
                txn.commit().await?;
                continue;
            }
        };
        // 取りこぼし・通信断・孤児回収で戻され続けたジョブは、撮り直さず失敗で終える。
        if row.attempts >= row.max_attempts {
            crate::render_build::mark_render_failed(
                &txn,
                build.id,
                &format!(
                    "the render job was handed out {} times without finishing \
                     (the runner kept losing contact with the API)",
                    row.attempts
                ),
                BuildFailureOrigin::Vrt,
                "render_attempts_exhausted",
            )
            .await
            .map_err(AppError::Internal)?;
            mark_job_done(&txn, &row.id, worker_id).await?;
            txn.commit().await?;
            crate::render_build::after_render_failure(
                db,
                storage,
                github_status_storage,
                storage_min_retention_days,
                build.id,
            )
            .await;
            continue;
        }

        crate::render_build::record_claim(&txn, build.id, &runner.name)
            .await
            .map_err(AppError::Internal)?;
        // 再実行に備えて前回の途中結果を捨てる（内部 runner と同じ）。
        screenshots::Entity::delete_many()
            .filter(screenshots::Column::BuildId.eq(build.id))
            .exec(&txn)
            .await?;
        let baseline_names = if job.only_story_ids.is_some() {
            crate::render_build::baseline_names_for_build(&txn, &build)
                .await
                .map_err(AppError::Internal)?
        } else {
            HashSet::new()
        };
        let project = service::projects::get_project(&txn, build.project_id).await?;
        txn.commit().await?;

        let mut baseline_names: Vec<String> = baseline_names.into_iter().collect();
        baseline_names.sort();
        return Ok(Some(ClaimedRenderJobResponse {
            task_id: row.id,
            build_id: build.id,
            only_story_ids: job.only_story_ids,
            baseline_names,
            viewport_width: project.viewport_width.max(1) as u32,
            viewport_height: project.viewport_height.max(1) as u32,
            emulate_reduced_motion: project.emulate_reduced_motion,
        }));
    }
    Ok(None)
}

/// 撮影の完了（`/complete`）。
///
/// 内部 runner と同じく ① `Rendering → Processing` ② 比較ジョブの冪等投入
/// ③ ジョブを `Done` の順に確定する。どこで落ちても再送か再 claim で②だけ修復される。
pub async fn complete_leased_job(
    db: &DatabaseConnection,
    queue: &str,
    compare_build_storage: &CompareBuildStorage,
    runner: &render_runners::Model,
    request: &RunnerCompleteJobRequest,
    task_id: &str,
) -> Result<(), AppError> {
    let worker_id = request.worker_id.as_str();
    let txn = db.begin().await?;
    let lease = match load_lease(&txn, queue, runner, worker_id, task_id, true).await? {
        LeaseState::Held(lease) => lease,
        LeaseState::AlreadyDone => return Ok(()),
    };
    if lease.build.status == BuildStatus::Rendering {
        service::builds::transition(&txn, lease.build.clone(), BuildStatus::Processing).await?;
    }
    txn.commit().await?;

    crate::compare_build::enqueue_idempotent(
        compare_build_storage,
        crate::CompareBuildJob::new(lease.build.id),
        &compare_handoff_key(&lease.task_id),
    )
    .await
    .map_err(AppError::Internal)?;

    if !mark_job_done(db, &lease.task_id, worker_id).await? {
        return Err(lease_lost());
    }
    tracing::info!(build_id = %lease.build.id, runner = %runner.name, "external runner finished render; compare job enqueued");
    Ok(())
}

/// 撮影の失敗（`/fail`）。ビルドを `failed` に確定し、ジョブは `Done` にして
/// 自動リトライさせない（UI の Retry で手動再実行できる）。
#[allow(clippy::too_many_arguments)]
pub async fn fail_leased_job(
    db: &DatabaseConnection,
    storage: &Arc<dyn service::storage::StorageBackend>,
    github_status_storage: &GithubStatusStorage,
    storage_min_retention_days: u32,
    queue: &str,
    runner: &render_runners::Model,
    request: &RunnerFailJobRequest,
    task_id: &str,
) -> Result<(), AppError> {
    if !request
        .failure_code
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(AppError::BadRequestDetail(
            "failure_code must contain only lowercase letters, digits and `_`".into(),
        ));
    }
    let worker_id = request.worker_id.as_str();
    // リースの検証から `failed` 化・`Done` までをジョブ行のロック下で行う。ロックを
    // 外すと、検証の直後に孤児回収・再 claim された別 runner のビルドを壊せる。
    let txn = db.begin().await?;
    let lease = match load_lease(&txn, queue, runner, worker_id, task_id, true).await? {
        LeaseState::Held(lease) => lease,
        LeaseState::AlreadyDone => return Ok(()),
    };
    crate::render_build::mark_render_failed(
        &txn,
        lease.build.id,
        &format!("[{}] {}", runner.name, request.message),
        request.failure_origin,
        &request.failure_code,
    )
    .await
    .map_err(AppError::Internal)?;
    if !mark_job_done(&txn, &lease.task_id, worker_id).await? {
        return Err(lease_lost());
    }
    txn.commit().await?;
    crate::render_build::after_render_failure(
        db,
        storage,
        github_status_storage,
        storage_min_retention_days,
        lease.build.id,
    )
    .await;
    Ok(())
}

/// ログ行を追記する（`/logs`）。
pub async fn append_leased_logs(
    db: &DatabaseConnection,
    queue: &str,
    runner: &render_runners::Model,
    request: &RunnerAppendLogsRequest,
    task_id: &str,
) -> Result<(), AppError> {
    // 検証と追記を同じロック下で行い、回収後のゾンビのログを混ぜない。
    let txn = db.begin().await?;
    let lease = verify_lease(&txn, queue, runner, &request.worker_id, task_id, true).await?;
    for line in &request.lines {
        let level = match line.level {
            RunnerLogLevel::Info => LogLevel::Info,
            RunnerLogLevel::Warn => LogLevel::Warn,
            RunnerLogLevel::Error => LogLevel::Error,
        };
        service::build_logs::append(&txn, lease.build.id, level, line.message.clone()).await?;
    }
    txn.commit().await?;
    Ok(())
}

/// 保存のトランザクション内でリースを再検証するコールバックを作る。
pub fn lease_check(
    queue: String,
    runner: render_runners::Model,
    worker_id: String,
    task_id: String,
) -> service::screenshots::LeaseCheck {
    Box::new(move |txn| {
        Box::pin(async move {
            verify_lease(txn, &queue, &runner, &worker_id, &task_id, true).await?;
            Ok(())
        })
    })
}

/// baseline の同名スクリーンショットをサーバー側で複製する（`/reuse`）。
pub async fn reuse_leased_screenshot(
    db: &DatabaseConnection,
    storage: &Arc<dyn service::storage::StorageBackend>,
    queue: &str,
    runner: &render_runners::Model,
    request: &RunnerReuseScreenshotRequest,
    task_id: &str,
) -> Result<screenshots::Model, AppError> {
    let lease = verify_lease(db, queue, runner, &request.worker_id, task_id, false).await?;
    let name = ScreenshotName::parse(&request.name)
        .map_err(|e| AppError::BadRequestDetail(format!("invalid screenshot name: {e}")))?;
    let png =
        service::screenshots::read_baseline_png_for_build(db, storage, &lease.build, &name).await?;
    service::screenshots::store_runner_screenshot(
        db,
        storage,
        lease.project.tenant_id,
        lease.project.id,
        lease.build.id,
        name,
        png,
        Some(request.metadata.clone()),
        lease_check(
            queue.to_string(),
            runner.clone(),
            request.worker_id.clone(),
            task_id.to_string(),
        ),
    )
    .await
}

/// 失効した runner が掴んでいるジョブを即座に `Pending` へ戻し、心拍を失効させる。
pub async fn release_revoked_runner_jobs<C: ConnectionTrait>(
    db: &C,
    runner_id: Uuid,
) -> Result<u64, AppError> {
    let pattern = format!("{}%", worker_prefix(runner_id));
    let released = db
        .execute_raw(stmt(
            "UPDATE apalis.jobs SET status = 'Pending', lock_by = NULL, lock_at = NULL \
             WHERE lock_by LIKE $1 AND status IN ('Running', 'Queued')",
            vec![pattern.clone().into()],
        ))
        .await?;
    db.execute_raw(stmt(
        "UPDATE apalis.workers SET last_seen = NOW() - INTERVAL '1 day' WHERE id LIKE $1",
        vec![pattern.into()],
    ))
    .await?;
    Ok(released.rows_affected())
}

// ---------------------------------------------------------------------------
// クライアント側（外部 `vrt-runner` の HTTP モード）
// ---------------------------------------------------------------------------

/// 外部 runner の設定。
#[derive(Clone, Debug)]
pub struct HttpRunnerConfig {
    /// API のベース URL（`/v1/runner/*` の手前まで。例: `https://vrt.example.com/api`）。
    pub base_url: String,
    /// `rnr_` で始まる runner トークン。
    pub token: String,
    pub chromium_path: String,
    pub render_build_timeout: Duration,
    /// キューが空のときの `/poll` 間隔。
    pub poll_interval: Duration,
    /// 通信失敗がこの回数続いたら非ゼロ終了する（restart policy に委ねる）。
    pub max_consecutive_failures: u32,
}

impl HttpRunnerConfig {
    pub fn new(base_url: &str, token: &str, chromium_path: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            chromium_path: chromium_path.to_string(),
            render_build_timeout: Duration::from_secs(
                common::settings::DEFAULT_RENDER_BUILD_TIMEOUT_SECS,
            ),
            poll_interval: Duration::from_secs(5),
            max_consecutive_failures: 10,
        }
    }
}

/// 回復できない応答（再起動か設定の見直しが要る）。
#[derive(Debug)]
pub enum RunnerClientError {
    /// トークンが無効・失効した（401）。
    Unauthorized,
    /// リースを失った（409）。
    LeaseLost,
    /// 通信の失敗や 5xx（一時的かもしれない）。
    Transport(String),
    /// それ以外の 4xx（要求が誤っている）。
    Rejected(u16, String),
}

impl std::fmt::Display for RunnerClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("runner token was rejected (401); it may be revoked"),
            Self::LeaseLost => f.write_str(LEASE_LOST_MESSAGE),
            Self::Transport(message) => write!(f, "runner request failed: {message}"),
            Self::Rejected(status, message) => {
                write!(f, "runner request was rejected ({status}): {message}")
            }
        }
    }
}

impl std::error::Error for RunnerClientError {}

/// `/v1/runner/*` の薄いクライアント。
#[derive(Clone)]
pub struct HttpRunnerClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

impl HttpRunnerClient {
    pub fn new(config: &HttpRunnerConfig) -> Result<Self, anyhow::Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            http,
            base_url: config.base_url.clone(),
            token: config.token.clone(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/runner{path}", self.base_url)
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RunnerClientError> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| RunnerClientError::Transport(e.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        Err(match status.as_u16() {
            401 => RunnerClientError::Unauthorized,
            409 => RunnerClientError::LeaseLost,
            code if status.is_server_error() => {
                RunnerClientError::Transport(format!("{code}: {body}"))
            }
            code => RunnerClientError::Rejected(code, body),
        })
    }

    pub async fn register(&self) -> Result<RegisterRunnerSessionResponse, RunnerClientError> {
        self.send(self.http.post(self.url("/register")))
            .await?
            .json()
            .await
            .map_err(|e| RunnerClientError::Transport(e.to_string()))
    }

    pub async fn poll(
        &self,
        worker_id: &str,
    ) -> Result<Option<ClaimedRenderJobResponse>, RunnerClientError> {
        let response = self
            .send(self.http.post(self.url("/poll")).json(&RunnerPollRequest {
                worker_id: worker_id.to_string(),
            }))
            .await?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        response
            .json()
            .await
            .map(Some)
            .map_err(|e| RunnerClientError::Transport(e.to_string()))
    }

    pub async fn heartbeat(&self, worker_id: &str, task_id: &str) -> Result<(), RunnerClientError> {
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/heartbeat")))
                .json(&RunnerHeartbeatRequest {
                    worker_id: worker_id.to_string(),
                }),
        )
        .await?;
        Ok(())
    }

    pub async fn download_storybook(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> Result<Vec<u8>, RunnerClientError> {
        let response = self
            .send(
                // worker_id は `http-runner:{uuid}:{uuid}` でクエリにそのまま載せられる。
                self.http
                    .get(self.url(&format!("/jobs/{task_id}/storybook?worker_id={worker_id}"))),
            )
            .await?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|e| RunnerClientError::Transport(e.to_string()))
    }

    pub async fn append_logs(
        &self,
        worker_id: &str,
        task_id: &str,
        lines: Vec<RunnerLogLineRequest>,
    ) -> Result<(), RunnerClientError> {
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/logs")))
                .json(&RunnerAppendLogsRequest {
                    worker_id: worker_id.to_string(),
                    lines,
                }),
        )
        .await?;
        Ok(())
    }

    pub async fn upload_screenshot(
        &self,
        worker_id: &str,
        task_id: &str,
        name: &str,
        png: Vec<u8>,
        metadata: &serde_json::Value,
    ) -> Result<(), RunnerClientError> {
        let file = reqwest::multipart::Part::bytes(png)
            .file_name("screenshot.png")
            .mime_str("image/png")
            .map_err(|e| RunnerClientError::Transport(e.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .text("worker_id", worker_id.to_string())
            .text("name", name.to_string())
            .text("metadata", metadata.to_string())
            .part("file", file);
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/screenshots")))
                .multipart(form),
        )
        .await?;
        Ok(())
    }

    pub async fn reuse_screenshot(
        &self,
        worker_id: &str,
        task_id: &str,
        name: &str,
        metadata: serde_json::Value,
    ) -> Result<(), RunnerClientError> {
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/reuse")))
                .json(&RunnerReuseScreenshotRequest {
                    worker_id: worker_id.to_string(),
                    name: name.to_string(),
                    metadata,
                }),
        )
        .await?;
        Ok(())
    }

    pub async fn complete(&self, worker_id: &str, task_id: &str) -> Result<(), RunnerClientError> {
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/complete")))
                .json(&RunnerCompleteJobRequest {
                    worker_id: worker_id.to_string(),
                }),
        )
        .await?;
        Ok(())
    }

    pub async fn fail(
        &self,
        worker_id: &str,
        task_id: &str,
        message: String,
        failure_origin: BuildFailureOrigin,
        failure_code: &str,
    ) -> Result<(), RunnerClientError> {
        self.send(
            self.http
                .post(self.url(&format!("/jobs/{task_id}/fail")))
                .json(&RunnerFailJobRequest {
                    worker_id: worker_id.to_string(),
                    message,
                    failure_origin,
                    failure_code: failure_code.to_string(),
                }),
        )
        .await?;
        Ok(())
    }
}

/// 成果物を API へ送る [`RenderSink`]。
struct HttpRenderSink<'a> {
    client: &'a HttpRunnerClient,
    worker_id: &'a str,
    task_id: &'a str,
}

impl RenderSink for HttpRenderSink<'_> {
    async fn log(&self, level: LogLevel, line: String) -> Result<(), anyhow::Error> {
        let level = match level {
            LogLevel::Info => RunnerLogLevel::Info,
            LogLevel::Warn => RunnerLogLevel::Warn,
            LogLevel::Error => RunnerLogLevel::Error,
        };
        self.client
            .append_logs(
                self.worker_id,
                self.task_id,
                vec![RunnerLogLineRequest {
                    level,
                    message: line,
                }],
            )
            .await?;
        Ok(())
    }

    async fn store_screenshot(
        &self,
        name: ScreenshotName,
        png: Vec<u8>,
        metadata: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        self.client
            .upload_screenshot(self.worker_id, self.task_id, name.as_str(), png, &metadata)
            .await?;
        Ok(())
    }

    async fn reuse_screenshot(
        &self,
        name: ScreenshotName,
        metadata: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        self.client
            .reuse_screenshot(self.worker_id, self.task_id, name.as_str(), metadata)
            .await?;
        Ok(())
    }
}

/// 原因の連鎖にある [`RunnerClientError`]。
fn client_error(error: &anyhow::Error) -> Option<&RunnerClientError> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RunnerClientError>())
}

/// `/fail` を送らずに打ち切る失敗か。リースの喪失・トークンの無効化に加え、通信の
/// 失敗（API の再起動など一時的なもの）もビルドを `failed` に確定させない。ジョブは
/// 次の `/poll` で `Pending` へ戻り、撮影し直される。
fn skips_fail_report(error: &anyhow::Error) -> bool {
    matches!(
        client_error(error),
        Some(
            RunnerClientError::Unauthorized
                | RunnerClientError::LeaseLost
                | RunnerClientError::Transport(_)
        )
    )
}

/// 1 件のジョブを撮影して `/complete` か `/fail` まで送る。
async fn run_claimed_job(
    config: &HttpRunnerConfig,
    client: &HttpRunnerClient,
    worker_id: &str,
    job: ClaimedRenderJobResponse,
) -> Result<(), anyhow::Error> {
    let task_id = job.task_id.as_str();

    // 撮影中もリースを保つ。応答できなくなったら撮影を打ち切る。
    let (lost_tx, mut lost_rx) = tokio::sync::oneshot::channel::<RunnerClientError>();
    let heartbeat = {
        let client = client.clone();
        let worker_id = worker_id.to_string();
        let task_id = task_id.to_string();
        tokio::spawn(async move {
            let mut failures = 0u32;
            loop {
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
                match client.heartbeat(&worker_id, &task_id).await {
                    Ok(()) => failures = 0,
                    Err(
                        error @ (RunnerClientError::Unauthorized | RunnerClientError::LeaseLost),
                    ) => {
                        let _ = lost_tx.send(error);
                        return;
                    }
                    Err(error) => {
                        failures += 1;
                        tracing::warn!(%error, failures, "runner heartbeat failed");
                        // 孤児回収（300 秒）に掛かる前に諦める。
                        if failures >= 8 {
                            let _ = lost_tx.send(error);
                            return;
                        }
                    }
                }
            }
        })
    };

    // ビルド全体の上限は claim から数え、バンドルの取得も含める。
    let started_at = tokio::time::Instant::now();
    let render = async {
        let bundle = tokio::time::timeout_at(
            started_at + config.render_build_timeout,
            client.download_storybook(worker_id, task_id),
        )
        .await
        .map_err(|_| crate::render_build::render_timeout_failure(config.render_build_timeout))??;
        let mut options = service::render::RenderOptions::new(
            config.chromium_path.clone(),
            job.viewport_width,
            job.viewport_height,
        );
        options.emulate_reduced_motion = job.emulate_reduced_motion;
        let sink = HttpRenderSink {
            client,
            worker_id,
            task_id,
        };
        crate::render_build::execute_render_pipeline(
            &sink,
            RenderPipelineInput {
                build_id: job.build_id,
                bundle,
                options,
                only_story_ids: job.only_story_ids.clone(),
                baseline_names: job.baseline_names.iter().cloned().collect(),
                timeout: config.render_build_timeout,
                started_at,
            },
        )
        .await
    };

    let outcome = tokio::select! {
        outcome = render => outcome,
        lost = &mut lost_rx => {
            let error = lost.unwrap_or(RunnerClientError::LeaseLost);
            heartbeat.abort();
            return Err(anyhow::Error::new(error).context(format!("lost the lease of task {task_id}")));
        }
    };
    heartbeat.abort();

    match outcome {
        Ok(()) => client.complete(worker_id, task_id).await?,
        Err(error) if skips_fail_report(&error) => return Err(error),
        Err(error) => {
            let (origin, code) = crate::render_build::render_failure_classification(&error);
            tracing::error!(build_id = %job.build_id, %error, ?origin, code, "render build failed");
            client
                .fail(worker_id, task_id, error.to_string(), origin, code)
                .await?;
        }
    }
    Ok(())
}

/// 外部 runner のメインループ。
///
/// `/register` で `worker_id` を得てから `/poll` を繰り返し、ジョブを 1 件ずつ処理する。
/// `shutdown` が立ったら新しい `/poll` を止め、処理中の 1 件を `/complete` か `/fail` まで
/// 送ってから `Ok(())` で返す。トークンの失効（401）・リースの喪失（409）・通信失敗の
/// 連続は `Err` で返し、プロセスを非ゼロ終了させて restart policy に委ねる。
pub async fn run_http_runner(
    config: HttpRunnerConfig,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), anyhow::Error> {
    let client = HttpRunnerClient::new(&config)?;
    let session = client.register().await?;
    tracing::info!(
        runner = %session.runner_name,
        worker_id = %session.worker_id,
        shared = session.tenant_id.is_none(),
        "registered external runner session"
    );

    let mut failures = 0u32;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let claimed = match client.poll(&session.worker_id).await {
            Ok(claimed) => {
                // ジョブを受け取っただけでは数え直さない（撮影中の通信失敗が続くなら止める）。
                if claimed.is_none() {
                    failures = 0;
                }
                claimed
            }
            Err(error @ (RunnerClientError::Unauthorized | RunnerClientError::LeaseLost)) => {
                return Err(error.into());
            }
            Err(error) => {
                failures += 1;
                tracing::warn!(%error, failures, "runner poll failed");
                if failures >= config.max_consecutive_failures {
                    return Err(anyhow::Error::new(error)
                        .context("runner could not reach the API repeatedly"));
                }
                None
            }
        };

        let wait = match claimed {
            Some(job) => {
                tracing::info!(build_id = %job.build_id, task_id = %job.task_id, "claimed render job");
                // SIGTERM を受けても処理中の 1 件は最後まで送る。
                match run_claimed_job(&config, &client, &session.worker_id, job).await {
                    Ok(()) => {
                        failures = 0;
                        false
                    }
                    Err(error)
                        if matches!(
                            client_error(&error),
                            Some(RunnerClientError::Transport(_))
                        ) =>
                    {
                        failures += 1;
                        tracing::warn!(error = %format!("{error:#}"), failures, "runner lost contact with the API during a job; it will be released on the next poll");
                        if failures >= config.max_consecutive_failures {
                            return Err(error.context("runner could not reach the API repeatedly"));
                        }
                        // 待たずに取り直すと、一瞬の不調で上限まで使い切る。
                        true
                    }
                    Err(error) => return Err(error),
                }
            }
            None => true,
        };
        if wait {
            tokio::select! {
                () = tokio::time::sleep(config.poll_interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
}
