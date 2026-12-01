use axum::Json;
use serde::Serialize;
use utoipa::ToSchema;

/// ヘルスチェック応答。
#[derive(Serialize, ToSchema)]
pub struct HealthResponse {
    #[schema(example = "ok")]
    pub status: String,
}

/// 死活監視用エンドポイント。認証不要。
#[utoipa::path(
    get,
    path = "/health",
    tag = "Health",
    responses(
        (status = 200, description = "サーバーは正常に稼働しています", body = HealthResponse),
    )
)]
pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
    })
}

/// キュー 1 本の状態（`/v1/health/queues`）。
#[derive(Serialize, ToSchema)]
pub struct QueueHealthResponse {
    /// キュー名（= `apalis.workers.worker_type`）。
    pub queue: String,
    /// 直近にハートビートを打ったワーカー数。0 なら誰も消費していない。
    pub live_workers: i64,
    /// 最新ハートビートの古さ（秒）。ワーカーの登録が無ければ null。
    #[schema(nullable)]
    pub newest_heartbeat_age_seconds: Option<u64>,
    /// 取得を待っているジョブ数（孤児回収で戻ったものと再試行待ちを含む）。
    pub waiting_jobs: i64,
    /// その最古の待ち時間（秒）。待ちが無ければ null。
    #[schema(nullable)]
    pub oldest_wait_seconds: Option<u64>,
    /// 実行中のジョブ数。
    pub running_jobs: i64,
    /// 直近 10 分に起動したワーカー数（再起動ループの目安）。
    pub recent_worker_starts: i64,
    /// 検知した異常（`no_live_workers` / `oldest_wait_exceeded` / `restart_loop`）。
    #[schema(value_type = Vec<String>)]
    pub alerts: Vec<job::liveness::QueueAlert>,
}

/// `/v1/health/queues` の応答。
#[derive(Serialize, ToSchema)]
pub struct QueuesHealthResponse {
    pub queues: Vec<QueueHealthResponse>,
}

/// ジョブキューの状態を返す。認証不要。
///
/// 外形監視はセッションを持てないので認証を要求しない。その代わり、
/// ワーカー ID や接続情報は出さず集計値だけを返す。
///
/// この値でプロセスを落とすことはしない。滞留は「ワーカーが詰まっている」
/// 場合と「単に混んでいる」場合を区別できず、混雑を障害と誤認して再起動すると
/// 孤児の再投入で `attempts` を消費して事態を悪化させる。判断は人に残す。
#[utoipa::path(
    get,
    path = "/health/queues",
    tag = "Health",
    responses(
        (status = 200, description = "キューごとのワーカーと待ちジョブの状態", body = QueuesHealthResponse),
        (status = 500, description = "キューの状態を読めませんでした", body = crate::error::ServerError),
    )
)]
pub async fn queues_health(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
) -> Result<Json<QueuesHealthResponse>, crate::error::AppError> {
    // Storybook を受け付ける構成では、runner が一度も起動していなくても
    // render_build を「消費者 0 台」として出す。
    let render_expected = state.settings.storybook_render_enabled()
        || service::runners::has_any_active_runner(&state.db).await?;
    let render_queue = state.render_build_storage.config().queue().to_string();
    let expected: Vec<&str> = if render_expected {
        vec![render_queue.as_str()]
    } else {
        Vec::new()
    };
    let config = job::liveness::QueueHealthConfig::new(
        state.liveness.stale_after,
        std::time::Duration::from_secs(state.settings.queue_alert_oldest_wait_secs),
    );
    let queues = job::liveness::queue_health_with_config(&state.pg_pool, &config, &expected)
        .await
        .map_err(|e| crate::error::AppError::Internal(anyhow::anyhow!("read queue health: {e}")))?;

    Ok(Json(QueuesHealthResponse {
        queues: queues
            .into_iter()
            .map(|q| QueueHealthResponse {
                queue: q.queue,
                live_workers: q.live_workers,
                newest_heartbeat_age_seconds: q.newest_heartbeat_age.map(|d| d.as_secs()),
                waiting_jobs: q.waiting_jobs,
                oldest_wait_seconds: q.oldest_wait.map(|d| d.as_secs()),
                running_jobs: q.running_jobs,
                recent_worker_starts: q.recent_worker_starts,
                alerts: q.alerts,
            })
            .collect(),
    }))
}
