//! 外部 HTTP runner の管理 API と runner プロトコル。
//!
//! - サービス共有 runner（`/v1/runners`）: セッション＋`ADMIN_USERS` のサービス管理者だけ。
//! - テナント専属 runner（`/v1/tenants/{tenant_id}/runners`）: 一覧は member、作成と失効は admin 以上。
//! - runner プロトコル（`/v1/runner/*`）: `Bearer rnr_...` の [`RunnerAuth`] だけ。

use axum::{
    Json,
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::{StatusCode, header},
    response::Response,
};
use bytes::BytesMut;
use sea_orm::TransactionTrait;
use sea_orm::prelude::Uuid;
use validator::Validate;

use common::validation::ScreenshotName;
use entity::tenant_members::TenantRole;
use payload::builds::ScreenshotResponse;
use payload::runners::*;
use service::runners as runner_service;
use service::screenshots::MAX_UPLOAD_BYTES;
use service::tenants as tenant_service;

use crate::AppState;
use crate::error::{AppError, ServerError};
use crate::extractors::{AuthUser, RunnerAuth};
use crate::openapi::{CrudErrors, SessionAuthErrors};

fn to_response(item: runner_service::RunnerWithStatus) -> RunnerResponse {
    let runner = item.runner;
    RunnerResponse {
        id: runner.id,
        tenant_id: runner.tenant_id,
        name: runner.name,
        token_last_four: runner.token_last_four,
        revoked: runner.revoked,
        revoked_at: runner.revoked_at.map(|t| t.to_utc()),
        online: item.online,
        last_seen_at: runner.last_seen_at.map(|t| t.to_utc()),
        created_at: runner.created_at.to_utc(),
    }
}

/// セッションで、かつ `ADMIN_USERS` に含まれるユーザーだけを通す。
async fn require_service_admin(state: &AppState, auth: &AuthUser) -> Result<(), AppError> {
    auth.require_session()?;
    if !service::users::is_service_admin(&state.db, &state.settings, auth.user_id).await? {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

async fn list_scoped(
    state: &AppState,
    tenant_id: Option<Uuid>,
) -> Result<Json<RunnerListResponse>, AppError> {
    let runners =
        runner_service::list_runners(&state.db, tenant_id, state.liveness.stale_after).await?;
    Ok(Json(RunnerListResponse {
        runners: runners.into_iter().map(to_response).collect(),
    }))
}

async fn create_scoped(
    state: &AppState,
    tenant_id: Option<Uuid>,
    created_by: Uuid,
    request: CreateRunnerRequest,
) -> Result<(StatusCode, Json<CreateRunnerResponse>), AppError> {
    request
        .validate()
        .map_err(|e| AppError::BadRequestDetail(e.to_string()))?;
    let (runner, token) = runner_service::create_runner(
        &state.db,
        &state.settings.personal_token_secret,
        tenant_id,
        Some(created_by),
        &request.name,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateRunnerResponse {
            runner: to_response(runner_service::RunnerWithStatus {
                runner,
                online: false,
            }),
            token,
        }),
    ))
}

/// 失効と、その runner が掴んでいたジョブの解放を 1 つのトランザクションで行う。
async fn revoke_scoped(
    state: &AppState,
    tenant_id: Option<Uuid>,
    runner_id: Uuid,
) -> Result<StatusCode, AppError> {
    let txn = state.db.begin().await?;
    runner_service::revoke_runner(&txn, tenant_id, runner_id).await?;
    let released = job::runner_protocol::release_revoked_runner_jobs(&txn, runner_id).await?;
    txn.commit().await?;
    if released > 0 {
        tracing::info!(%runner_id, released, "released jobs held by a revoked runner");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ── サービス共有 runner ─────────────────────────────────────────────────────

#[axum::debug_handler]
#[utoipa::path(
    get,
    path = "/",
    tag = "Runners",
    summary = "サービス共有 runner の一覧",
    description = "`ADMIN_USERS` に含まれるサービス管理者のセッションだけが使える。",
    responses(
        (status = 200, description = "runner 一覧", body = RunnerListResponse),
        SessionAuthErrors,
    )
)]
pub async fn list_service_runners(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<RunnerListResponse>, AppError> {
    require_service_admin(&state, &auth).await?;
    list_scoped(&state, None).await
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/",
    tag = "Runners",
    summary = "サービス共有 runner を追加",
    description = "全テナントのビルドを処理する runner を登録する。平文トークンはこの応答でのみ返す。",
    request_body = CreateRunnerRequest,
    responses(
        (status = 201, description = "追加した runner とトークン", body = CreateRunnerResponse),
        (status = 400, description = "名前が不正です", body = ServerError),
        SessionAuthErrors,
    )
)]
pub async fn create_service_runner(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(request): Json<CreateRunnerRequest>,
) -> Result<(StatusCode, Json<CreateRunnerResponse>), AppError> {
    require_service_admin(&state, &auth).await?;
    create_scoped(&state, None, auth.user_id, request).await
}

#[axum::debug_handler]
#[utoipa::path(
    delete,
    path = "/{runner_id}",
    tag = "Runners",
    summary = "サービス共有 runner を失効",
    description = "トークンを即座に無効にし、その runner が処理中のジョブをキューへ戻す。",
    params(("runner_id" = Uuid, Path, description = "runner ID")),
    responses(
        (status = 204, description = "失効しました"),
        CrudErrors,
    )
)]
pub async fn revoke_service_runner(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(runner_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    require_service_admin(&state, &auth).await?;
    revoke_scoped(&state, None, runner_id).await
}

// ── テナント専属 runner ─────────────────────────────────────────────────────

#[axum::debug_handler]
#[utoipa::path(
    get,
    path = "/",
    tag = "Runners",
    summary = "テナント専属 runner の一覧",
    params(("tenant_id" = Uuid, Path, description = "テナントID")),
    responses(
        (status = 200, description = "runner 一覧", body = RunnerListResponse),
        CrudErrors,
    )
)]
pub async fn list_tenant_runners(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(tenant_id): Path<Uuid>,
) -> Result<Json<RunnerListResponse>, AppError> {
    auth.require_session()?;
    tenant_service::require_role(&state.db, tenant_id, auth.user_id, TenantRole::Member).await?;
    list_scoped(&state, Some(tenant_id)).await
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/",
    tag = "Runners",
    summary = "テナント専属 runner を追加",
    description = "admin 以上が必要。このテナントのビルドだけを処理する。平文トークンはこの応答でのみ返す。",
    params(("tenant_id" = Uuid, Path, description = "テナントID")),
    request_body = CreateRunnerRequest,
    responses(
        (status = 201, description = "追加した runner とトークン", body = CreateRunnerResponse),
        (status = 400, description = "名前が不正です", body = ServerError),
        CrudErrors,
    )
)]
pub async fn create_tenant_runner(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(tenant_id): Path<Uuid>,
    Json(request): Json<CreateRunnerRequest>,
) -> Result<(StatusCode, Json<CreateRunnerResponse>), AppError> {
    auth.require_session()?;
    tenant_service::require_role(&state.db, tenant_id, auth.user_id, TenantRole::Admin).await?;
    create_scoped(&state, Some(tenant_id), auth.user_id, request).await
}

#[axum::debug_handler]
#[utoipa::path(
    delete,
    path = "/{runner_id}",
    tag = "Runners",
    summary = "テナント専属 runner を失効",
    description = "admin 以上が必要。トークンを即座に無効にし、処理中のジョブをキューへ戻す。",
    params(
        ("tenant_id" = Uuid, Path, description = "テナントID"),
        ("runner_id" = Uuid, Path, description = "runner ID"),
    ),
    responses(
        (status = 204, description = "失効しました"),
        CrudErrors,
    )
)]
pub async fn revoke_tenant_runner(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((tenant_id, runner_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AppError> {
    auth.require_session()?;
    tenant_service::require_role(&state.db, tenant_id, auth.user_id, TenantRole::Admin).await?;
    revoke_scoped(&state, Some(tenant_id), runner_id).await
}

// ── runner プロトコル ───────────────────────────────────────────────────────

fn render_queue(state: &AppState) -> String {
    state.render_build_storage.config().queue().to_string()
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/register",
    tag = "Runner Protocol",
    summary = "runner のセッションを登録",
    description = "プロセスごとに呼ぶ。以後のジョブ操作は返した `worker_id` で行う。",
    security(("bearerAuth" = [])),
    responses(
        (status = 200, description = "登録したセッション", body = RegisterRunnerSessionResponse),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
    )
)]
pub async fn register(
    State(state): State<AppState>,
    auth: RunnerAuth,
) -> Result<Json<RegisterRunnerSessionResponse>, AppError> {
    Ok(Json(
        job::runner_protocol::register_http_worker(&state.db, &render_queue(&state), &auth.runner)
            .await?,
    ))
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/poll",
    tag = "Runner Protocol",
    summary = "次のレンダリングジョブを取得",
    description = "ジョブが無ければ 204。テナント専属 runner は自テナントのビルドだけを受け取る。",
    security(("bearerAuth" = [])),
    request_body = RunnerPollRequest,
    responses(
        (status = 200, description = "claim したジョブ", body = ClaimedRenderJobResponse),
        (status = 204, description = "待ちジョブがありません"),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "worker_id がこの runner のものではありません", body = ServerError),
    )
)]
pub async fn poll(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Json(request): Json<RunnerPollRequest>,
) -> Result<Response, AppError> {
    let claimed = job::runner_protocol::claim_next_for_runner(
        &state.db,
        &state.storage,
        &state.github_status_storage,
        state.settings.storage_min_retention_days,
        &render_queue(&state),
        &state.compare_build_storage,
        &auth.runner,
        &request,
    )
    .await?;
    Ok(match claimed {
        Some(job) => axum::response::IntoResponse::into_response(Json(job)),
        None => axum::response::IntoResponse::into_response(StatusCode::NO_CONTENT),
    })
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/heartbeat",
    tag = "Runner Protocol",
    summary = "ジョブのリースを延長",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    request_body = RunnerHeartbeatRequest,
    responses(
        (status = 204, description = "延長しました"),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn heartbeat(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Json(request): Json<RunnerHeartbeatRequest>,
) -> Result<StatusCode, AppError> {
    job::runner_protocol::verify_and_heartbeat_lease(
        &state.db,
        &render_queue(&state),
        &auth.runner,
        &request,
        &task_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[axum::debug_handler]
#[utoipa::path(
    get,
    path = "/jobs/{task_id}/storybook",
    tag = "Runner Protocol",
    summary = "ジョブの Storybook バンドルを取得",
    security(("bearerAuth" = [])),
    params(
        ("task_id" = String, Path, description = "ジョブ ID"),
        ("worker_id" = String, Query, description = "`/register` が返した worker_id"),
    ),
    responses(
        (status = 200, description = "Storybook の zip", content_type = "application/zip"),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn download_storybook(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Query(query): Query<RunnerWorkerQuery>,
) -> Result<Response, AppError> {
    let lease = job::runner_protocol::verify_lease(
        &state.db,
        &render_queue(&state),
        &auth.runner,
        &query.worker_id,
        &task_id,
        false,
    )
    .await?;
    let key = lease.build.storybook_key.ok_or_else(|| {
        AppError::ConflictDetail("this build has no uploaded storybook bundle".into())
    })?;
    let stream = service::screenshots::open_stream(&state.storage, &key).await?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::Internal(anyhow::anyhow!("storybook response: {e}")))
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/logs",
    tag = "Runner Protocol",
    summary = "ビルドログを追記",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    request_body = RunnerAppendLogsRequest,
    responses(
        (status = 204, description = "追記しました"),
        (status = 400, description = "ログが不正です", body = ServerError),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn append_logs(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Json(request): Json<RunnerAppendLogsRequest>,
) -> Result<StatusCode, AppError> {
    request
        .validate()
        .map_err(|e| AppError::BadRequestDetail(e.to_string()))?;
    job::runner_protocol::append_leased_logs(
        &state.db,
        &render_queue(&state),
        &auth.runner,
        &request,
        &task_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/screenshots",
    tag = "Runner Protocol",
    summary = "撮影したスクリーンショットを保存",
    description = "multipart で `worker_id`・`name`・`metadata`（JSON）・`file`（PNG）を送る。\
                   同名・同内容の再送は冪等に成功する。リースを失っていれば保存した PNG を消して 409。",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    responses(
        (status = 201, description = "保存しました", body = ScreenshotResponse),
        (status = 400, description = "入力が不正です", body = ServerError),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っているか、同名の別画像があります", body = ServerError),
    )
)]
pub async fn upload_screenshot(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<ScreenshotResponse>), AppError> {
    let mut worker_id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut metadata: Option<serde_json::Value> = None;
    let mut file: Option<bytes::Bytes> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequestDetail(format!("invalid multipart body: {e}")))?
    {
        let field_name = field.name().map(str::to_string);
        match field_name.as_deref() {
            Some("worker_id" | "name" | "metadata") => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| AppError::BadRequestDetail(format!("invalid text field: {e}")))?;
                match field_name.as_deref() {
                    Some("worker_id") => worker_id = Some(text),
                    Some("name") => name = Some(text),
                    _ => {
                        metadata = Some(serde_json::from_str(&text).map_err(|e| {
                            AppError::BadRequestDetail(format!("metadata must be JSON: {e}"))
                        })?)
                    }
                }
            }
            Some("file") => {
                let mut buf = BytesMut::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|e| AppError::BadRequestDetail(format!("invalid file field: {e}")))?
                {
                    if buf.len() + chunk.len() > MAX_UPLOAD_BYTES {
                        return Err(AppError::ContentTooLarge);
                    }
                    buf.extend_from_slice(&chunk);
                }
                file = Some(buf.freeze());
            }
            _ => {}
        }
    }

    let worker_id = worker_id
        .ok_or_else(|| AppError::BadRequestDetail("worker_id field is required".into()))?;
    let name = name.ok_or_else(|| AppError::BadRequestDetail("name field is required".into()))?;
    let name = ScreenshotName::parse(name)
        .map_err(|e| AppError::BadRequestDetail(format!("name: {e}")))?;
    let file = file.ok_or_else(|| AppError::BadRequestDetail("file field is required".into()))?;

    let queue = render_queue(&state);
    // 速い失敗（ストレージへ書く前）。正とするのは保存トランザクション内の再検査。
    let lease = job::runner_protocol::verify_lease(
        &state.db,
        &queue,
        &auth.runner,
        &worker_id,
        &task_id,
        false,
    )
    .await?;
    let screenshot = service::screenshots::store_runner_screenshot(
        &state.db,
        &state.storage,
        lease.project.tenant_id,
        lease.project.id,
        lease.build.id,
        name,
        file,
        metadata,
        job::runner_protocol::lease_check(queue, auth.runner.clone(), worker_id, task_id),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(ScreenshotResponse::from(screenshot)),
    ))
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/reuse",
    tag = "Runner Protocol",
    summary = "baseline のスクリーンショットを流用",
    description = "ビルドに固定された baseline の同名スクリーンショットをサーバー側で複製する。\
                   baseline の PNG は runner へ送らない。",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    request_body = RunnerReuseScreenshotRequest,
    responses(
        (status = 200, description = "流用しました", body = ScreenshotResponse),
        (status = 400, description = "流用元がありません", body = ServerError),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn reuse_screenshot(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Json(request): Json<RunnerReuseScreenshotRequest>,
) -> Result<Json<ScreenshotResponse>, AppError> {
    let screenshot = job::runner_protocol::reuse_leased_screenshot(
        &state.db,
        &state.storage,
        &render_queue(&state),
        &auth.runner,
        &request,
        &task_id,
    )
    .await?;
    Ok(Json(ScreenshotResponse::from(screenshot)))
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/complete",
    tag = "Runner Protocol",
    summary = "撮影の完了を報告",
    description = "ビルドを processing に進めて比較ジョブを投入し、ジョブを完了にする。再送は冪等。",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    request_body = RunnerCompleteJobRequest,
    responses(
        (status = 204, description = "完了しました"),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn complete_job(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Json(request): Json<RunnerCompleteJobRequest>,
) -> Result<StatusCode, AppError> {
    job::runner_protocol::complete_leased_job(
        &state.db,
        &render_queue(&state),
        &state.compare_build_storage,
        &auth.runner,
        &request,
        &task_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[axum::debug_handler]
#[utoipa::path(
    post,
    path = "/jobs/{task_id}/fail",
    tag = "Runner Protocol",
    summary = "撮影の失敗を報告",
    description = "ビルドを failed に確定し、ジョブを完了にする（自動リトライしない）。再送は冪等。",
    security(("bearerAuth" = [])),
    params(("task_id" = String, Path, description = "ジョブ ID")),
    request_body = RunnerFailJobRequest,
    responses(
        (status = 204, description = "記録しました"),
        (status = 400, description = "入力が不正です", body = ServerError),
        (status = 401, description = "runner トークンが無効です", body = ServerError),
        (status = 409, description = "リースを失っています", body = ServerError),
    )
)]
pub async fn fail_job(
    State(state): State<AppState>,
    auth: RunnerAuth,
    Path(task_id): Path<String>,
    Json(request): Json<RunnerFailJobRequest>,
) -> Result<StatusCode, AppError> {
    request
        .validate()
        .map_err(|e| AppError::BadRequestDetail(e.to_string()))?;
    job::runner_protocol::fail_leased_job(
        &state.db,
        &state.storage,
        &state.github_status_storage,
        state.settings.storage_min_retention_days,
        &render_queue(&state),
        &auth.runner,
        &request,
        &task_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
