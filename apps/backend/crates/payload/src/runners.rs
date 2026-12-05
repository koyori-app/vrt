//! 外部 HTTP runner の管理 API と runner プロトコルの DTO。

use chrono::{DateTime, Utc};
use sea_orm::prelude::Uuid;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use validator::Validate;

use entity::builds::BuildFailureOrigin;

/// 1 回の `/logs` で送れる行数の上限。
pub const MAX_RUNNER_LOG_LINES: usize = 200;

/// 外部 runner のメタデータ（トークンの平文・ハッシュは含まない）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerResponse {
    #[schema(value_type = String, format = "uuid")]
    pub id: Uuid,
    /// `null` はサービス全体で共有する runner、値があればそのテナント専属。
    #[schema(value_type = Option<String>, format = "uuid", nullable)]
    pub tenant_id: Option<Uuid>,
    pub name: String,
    pub token_last_four: String,
    pub revoked: bool,
    #[schema(value_type = Option<String>, format = "date-time", nullable)]
    pub revoked_at: Option<DateTime<Utc>>,
    /// 最終心拍がハートビート閾値以内か（DB の時刻で判定）。
    pub online: bool,
    #[schema(value_type = Option<String>, format = "date-time", nullable)]
    pub last_seen_at: Option<DateTime<Utc>>,
    #[schema(value_type = String, format = "date-time")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerListResponse {
    pub runners: Vec<RunnerResponse>,
}

#[derive(Validate, Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateRunnerRequest {
    #[validate(length(min = 1, max = 100))]
    pub name: String,
}

/// runner 作成時のレスポンス。平文トークンはこの応答でのみ返す。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateRunnerResponse {
    pub runner: RunnerResponse,
    /// `rnr_` で始まる平文トークン。以後は取得できない。
    pub token: String,
}

/// `/v1/runner/register` の応答。以後のジョブ操作はこの `worker_id` で行う。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RegisterRunnerSessionResponse {
    pub worker_id: String,
    #[schema(value_type = String, format = "uuid")]
    pub runner_id: Uuid,
    pub runner_name: String,
    #[schema(value_type = Option<String>, format = "uuid", nullable)]
    pub tenant_id: Option<Uuid>,
    /// `/heartbeat` を送る間隔（秒）。
    pub heartbeat_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerPollRequest {
    pub worker_id: String,
}

/// `/poll` が返す、claim したレンダリングジョブ。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClaimedRenderJobResponse {
    /// `apalis.jobs.id`。以後のジョブ操作の URL に使う。
    pub task_id: String,
    #[schema(value_type = String, format = "uuid")]
    pub build_id: Uuid,
    /// 撮影が必要な story ID。`null` なら全 story を撮影する。
    #[schema(nullable)]
    pub only_story_ids: Option<Vec<String>>,
    /// 流用できる baseline のスクリーンショット名（PNG 本体は送らない）。
    pub baseline_names: Vec<String>,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub emulate_reduced_motion: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerHeartbeatRequest {
    pub worker_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunnerLogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Validate, Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerLogLineRequest {
    pub level: RunnerLogLevel,
    #[validate(length(max = 10000))]
    pub message: String,
}

#[derive(Validate, Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerAppendLogsRequest {
    pub worker_id: String,
    #[validate(length(min = 1, max = 200), nested)]
    pub lines: Vec<RunnerLogLineRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerReuseScreenshotRequest {
    pub worker_id: String,
    /// 流用する baseline のスクリーンショット名。
    pub name: String,
    /// 保存するスクリーンショットの metadata（`story_id` / `title` / `reused`）。
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerCompleteJobRequest {
    pub worker_id: String,
}

#[derive(Validate, Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerFailJobRequest {
    pub worker_id: String,
    #[validate(length(max = 10000))]
    pub message: String,
    pub failure_origin: BuildFailureOrigin,
    /// `render_timeout` などの機械可読な詳細コード（英小文字と `_` のみ）。
    #[validate(length(min = 1, max = 64))]
    pub failure_code: String,
}

/// `GET /v1/runner/jobs/{task_id}/storybook` のクエリ。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RunnerWorkerQuery {
    pub worker_id: String,
}
