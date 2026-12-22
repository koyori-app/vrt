//! アップロードされた Storybook バンドルをヘッドレス Chromium で撮影するジョブ。
//!
//! `POST /v1/ci/builds/{id}/finalize`（`mode = storybook`）が
//! `pending → queued` の遷移と同時に投入し、worker が取得した時点で
//! `queued → rendering` へ進める。
//!
//! 処理の流れ:
//!
//! 1. build / project をロードし、`queued → rendering` へ進める
//!    （既に `rendering` の旧ジョブは後方互換で継続、それ以外は重複投入としてスキップ）
//! 2. `builds.storybook_key` の zip をストレージから読み、一時ディレクトリへ安全に展開
//!    （[`service::render::bundle`] が zip-slip / zip bomb / symlink を弾く）
//! 3. `index.json` からストーリー一覧を作り、ループバックの静的サーバーを立てる
//! 4. ストーリーを同じ Chromium 内で**最大 2 件ずつ並列**レンダリングして
//!    PNG を `screenshots` に保存
//!    （name は `{title}/{name}`、metadata に `{story_id, title}`）
//! 5. `rendering → processing` に遷移し、`CompareBuildJob` を投入して既存の比較経路へ繋ぐ
//!
//! リトライ安全性: 開始時にそのビルドのスクリーンショット行を全削除するため、
//! 途中で落ちて再実行されても `(build_id, name)` の UNIQUE 制約にぶつからない。

use apalis::prelude::{BoxDynError, Data, TaskSink};
use apalis_postgres::{Config, PgPool, PgTaskId, PostgresStorage};
use sea_orm::prelude::Uuid;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

use entity::{
    baseline_entries,
    builds::{BuildFailureOrigin, BuildMode, BuildStatus},
    screenshots,
};
use service::build_logs::LogLevel;
use service::render::{BundleError, RenderError, RenderOptions, StaticServer, StoryRenderer};

use crate::RenderJobState;

pub const QUEUE_NAME: &str = "render_build";
pub const MAX_RETRIES: usize = 2;
/// ワーカーの同時実行数。1 ジョブがブラウザ 1 個を丸ごと持つので控えめにする。
pub const WORKER_CONCURRENCY: usize = 1;
/// 1 ビルド内で同時にレンダリングする story 数。
///
/// Chromium 自体はジョブごとに 1 個のまま、独立した page を 2 枚まで開く。
/// 本番の 4 CPU 環境で CPU / メモリのスパイクを抑えながら逐次処理を短縮するため、
/// 固定値 2 とする。
pub const STORY_RENDER_CONCURRENCY: usize = 2;

/// 利用者が直せる入力・Story 側の失敗を `anyhow` の chain 内に保持する印。
///
/// それ以外のエラーは安全側に VRT 起因として扱う。文字列を解析して分類すると
/// Chromium や Storybook の文言変更で判定が壊れるため、型として運ぶ。
#[derive(Debug)]
struct ClassifiedRenderFailure {
    origin: BuildFailureOrigin,
    code: &'static str,
    message: String,
}

impl std::fmt::Display for ClassifiedRenderFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ClassifiedRenderFailure {}

fn classified_render_failure(
    origin: BuildFailureOrigin,
    code: &'static str,
    message: impl Into<String>,
) -> anyhow::Error {
    ClassifiedRenderFailure {
        origin,
        code,
        message: message.into(),
    }
    .into()
}

/// 永続化する失敗分類を、型付き原因から決める。
fn classify_render_failure(error: &anyhow::Error) -> (BuildFailureOrigin, &'static str) {
    if let Some(classified) = error.downcast_ref::<ClassifiedRenderFailure>() {
        return (classified.origin, classified.code);
    }

    if let Some(render) = error.downcast_ref::<RenderError>() {
        return match render {
            RenderError::Story { .. } => (BuildFailureOrigin::Test, "story_failure"),
            RenderError::Timeout { .. } => (BuildFailureOrigin::Test, "story_timeout"),
            RenderError::Launch { .. } => (BuildFailureOrigin::Vrt, "chromium_launch"),
            RenderError::Server(_) => (BuildFailureOrigin::Vrt, "static_server"),
            RenderError::Cdp { .. } => (BuildFailureOrigin::Vrt, "browser_protocol"),
        };
    }

    (BuildFailureOrigin::Vrt, "render_internal")
}

fn bundle_failure(error: BundleError) -> anyhow::Error {
    match error {
        // zip の内容ではなく、一時ディスクへの読み書きに失敗した経路。
        BundleError::Io(error) => classified_render_failure(
            BuildFailureOrigin::Vrt,
            "storybook_bundle_io",
            format!("io error while extracting storybook bundle: {error}"),
        ),
        error => classified_render_failure(
            BuildFailureOrigin::Test,
            "storybook_bundle_invalid",
            error.to_string(),
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderBuildJob {
    pub build_id: Uuid,
    /// 撮影が必要なストーリー ID のリスト（TurboSnap 相当のスキップ制御）。
    ///
    /// `None` のときは全ストーリーを撮影する（従来どおり）。`Some` のときは
    /// ここに無いストーリーを baseline から流用する。
    /// `#[serde(default)]` はキューに残る旧ジョブ（このフィールドを持たない
    /// JSON）との後方互換のため必須。
    #[serde(default)]
    pub only_story_ids: Option<Vec<String>>,
}

/// `RenderBuildJob` のストレージ。
///
/// フェッチャの選択理由は [`crate::compare_build::CompareBuildStorage`] と同じ
/// （通知型は起動前に投入されたジョブを取りこぼすためポーリング型を使う）。
pub type RenderBuildStorage = PostgresStorage<RenderBuildJob>;

/// 先行取得（`buffer_size`）は同時実行数と同じ 1 件に絞る。
///
/// apalis の既定（10 件）だと 1 台が複数のジョブを `Queued` でロックしてプロセス内に
/// 溜め込む。2 台目の runner は遊休し、SIGTERM で溜め込んだ未着手ジョブが孤児回収
/// （300 秒）まで止まったうえ `attempts` を消費する。
pub fn build_storage_for_queue(pool: &PgPool, queue: &str) -> RenderBuildStorage {
    PostgresStorage::new(pool).with_config(
        Config::default()
            .queue(queue)
            // 同時実行数を上げても 1 件固定にする（複数件を取るとバッファに残る間
            // ハートビートと ack が止まる）。
            .batch_size(1),
    )
}

pub fn build_storage(pool: &PgPool) -> RenderBuildStorage {
    build_storage_for_queue(pool, QUEUE_NAME)
}

pub async fn setup(pool: &PgPool) -> Result<Arc<RenderBuildStorage>, anyhow::Error> {
    setup_with_queue(pool, QUEUE_NAME).await
}

/// キュー名を指定してセットアップする（統合テスト用）。
pub async fn setup_with_queue(
    pool: &PgPool,
    queue: &str,
) -> Result<Arc<RenderBuildStorage>, anyhow::Error> {
    crate::ensure_apalis_schema(pool).await?;
    Ok(Arc::new(build_storage_for_queue(pool, queue)))
}

pub async fn enqueue(
    storage: &RenderBuildStorage,
    job: RenderBuildJob,
) -> Result<(), anyhow::Error> {
    let mut storage = storage.clone();
    storage
        .push(job)
        .await
        .map_err(|e| anyhow::anyhow!("push render build job: {e}"))?;
    Ok(())
}

/// ワーカーのエントリポイント。
///
/// 回復不能なエラーはビルドを `failed` に落として `Ok(())` を返す（無限リトライ回避）。
/// `Err` を返すのはビルド行にすら書き戻せなかったケースだけ。
pub async fn process(
    job: RenderBuildJob,
    state: Data<RenderJobState>,
    task_id: PgTaskId,
) -> Result<(), BoxDynError> {
    let build_id = job.build_id;
    let compare_handoff_key = format!("render-build:{task_id}:compare");

    match run(build_id, job.only_story_ids, &compare_handoff_key, &state).await {
        Ok(()) => Ok(()),
        Err(err) => {
            let (failure_origin, failure_code) = classify_render_failure(&err);
            tracing::error!(
                %build_id,
                error = %err,
                ?failure_origin,
                failure_code,
                "render build job failed"
            );
            record_render_failure(
                &state.db,
                &state.storage,
                &state.github_status_storage,
                state.storage_min_retention_days,
                build_id,
                &err.to_string(),
                failure_origin,
                failure_code,
            )
            .await
            .map_err(|e| -> BoxDynError { e.to_string().into() })?;
            Ok(())
        }
    }
}

/// レンダリングの失敗をビルドへ確定させる（内部 worker と外部 runner の `/fail` 共通）。
///
/// 失敗理由をビルドログへ 1 行残し、ビルドを `failed` に落とし、GitHub status の
/// 更新を投入し、保持数超過分を掃除する。自動リトライはしない。
#[allow(clippy::too_many_arguments)]
pub async fn record_render_failure(
    db: &sea_orm::DatabaseConnection,
    storage: &Arc<dyn service::storage::StorageBackend>,
    github_status_storage: &crate::GithubStatusStorage,
    storage_min_retention_days: u32,
    build_id: Uuid,
    message: &str,
    failure_origin: BuildFailureOrigin,
    failure_code: &str,
) -> Result<(), anyhow::Error> {
    mark_render_failed(db, build_id, message, failure_origin, failure_code).await?;
    after_render_failure(
        db,
        storage,
        github_status_storage,
        storage_min_retention_days,
        build_id,
    )
    .await;
    Ok(())
}

/// 失敗ログの 1 行とビルドの `failed` 化（外部 runner の `/fail` はリースと同じトランザクションで行う）。
pub async fn mark_render_failed<C: sea_orm::ConnectionTrait>(
    db: &C,
    build_id: Uuid,
    message: &str,
    failure_origin: BuildFailureOrigin,
    failure_code: &str,
) -> Result<(), anyhow::Error> {
    // 失敗理由を成果物のログにも 1 行残す（UI/CI から追える）。
    service::build_logs::append(
        db,
        build_id,
        LogLevel::Error,
        format!("render failed: {}", truncate(message, 2000)),
    )
    .await
    .map_err(|e| anyhow::anyhow!("append render failure log: {e}"))?;
    let build = service::builds::get_build(db, build_id)
        .await
        .map_err(|e| anyhow::anyhow!("reload build {build_id}: {e}"))?;
    service::builds::mark_failed(
        db,
        build,
        truncate(message, 2000),
        failure_origin,
        failure_code,
    )
    .await
    .map_err(|e| anyhow::anyhow!("mark build {build_id} failed: {e}"))?;
    Ok(())
}

/// `failed` 確定後の後始末（GitHub status の投入と保持数超過分の掃除。どちらもベストエフォート）。
pub async fn after_render_failure(
    db: &sea_orm::DatabaseConnection,
    storage: &Arc<dyn service::storage::StorageBackend>,
    github_status_storage: &crate::GithubStatusStorage,
    storage_min_retention_days: u32,
    build_id: Uuid,
) {
    // レンダリング失敗もビルドの終端なので GitHub にステータスを返す。
    crate::github_status::enqueue_best_effort(github_status_storage, build_id).await;

    // 終端（failed）に落ちたので保持数超過分を掃除する（ベストエフォート）。
    if let Ok(build) = service::builds::get_build(db, build_id).await {
        service::builds::prune_project_builds_best_effort(
            db,
            storage,
            build.project_id,
            storage_min_retention_days,
        )
        .await;
    }
}

/// 失敗の分類（外部 runner が `/fail` で送る値）。
pub fn render_failure_classification(error: &anyhow::Error) -> (BuildFailureOrigin, &'static str) {
    classify_render_failure(error)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

async fn run(
    build_id: Uuid,
    only_story_ids: Option<Vec<String>>,
    compare_handoff_key: &str,
    state: &RenderJobState,
) -> Result<(), anyhow::Error> {
    let db = &state.db;

    let build = service::builds::get_build(db, build_id).await?;
    if build.mode != BuildMode::Storybook {
        tracing::info!(%build_id, mode = ?build.mode, "skipping render job for non-storybook build");
        return Ok(());
    }
    let build = match build.status {
        BuildStatus::Queued => {
            service::builds::transition(db, build, BuildStatus::Rendering).await?
        }
        // Jobs queued by an older deployment already entered Rendering before
        // enqueue. Let them finish across a rolling deploy.
        BuildStatus::Rendering => build,
        // レンダリング完了後、比較ジョブ投入前にプロセスが落ちた経路。
        // 同じ render task の冪等キーで引き渡しだけを修復し、撮影はやり直さない。
        BuildStatus::Processing => {
            crate::compare_build::enqueue_idempotent(
                &state.compare_build_storage,
                crate::CompareBuildJob::new(build_id),
                compare_handoff_key,
            )
            .await?;
            tracing::info!(%build_id, "recovered render-to-compare handoff");
            return Ok(());
        }
        status => {
            tracing::info!(%build_id, ?status, "skipping render job outside the queued/rendering phases");
            return Ok(());
        }
    };

    // ビルド全体の上限はここ（claim）から数える。
    let started_at = tokio::time::Instant::now();
    // どの runner が claim したかを残す（UI とログから追跡する）。
    if let Some(runner_name) = &state.runner_name {
        record_claim(db, build_id, runner_name).await?;
    }

    let storybook_key = build.storybook_key.clone().ok_or_else(|| {
        classified_render_failure(
            BuildFailureOrigin::Vrt,
            "storybook_bundle_missing",
            format!("build {build_id} has no storybook bundle"),
        )
    })?;

    let project = service::projects::get_project(db, build.project_id).await?;

    // リトライ安全性: 前回の途中結果を捨ててからやり直す。
    // （`(build_id, name)` の UNIQUE にぶつかると 2 回目以降が必ず落ちる。）
    screenshots::Entity::delete_many()
        .filter(screenshots::Column::BuildId.eq(build_id))
        .exec(db)
        .await?;

    let bytes = tokio::time::timeout_at(
        started_at + state.render_build_timeout,
        service::render::download_bundle(&state.storage, &storybook_key),
    )
    .await
    .map_err(|_| render_timeout_failure(state.render_build_timeout))??;

    // `only_story_ids` が来ているときだけ baseline の名前を流用候補にする。
    // baseline は finalize が照合のうえ固定したもの（`builds.baseline_id`）を使う。
    // ここで最新を引き直すと、finalize〜レンダリングの間に別ビルドが承認された場合に
    // クライアントが差分計画の起点にした baseline と違うものを流用してしまう
    // （compare_build と同じ理由）。固定が無ければ空になり、結果的に全撮影になる。
    let baseline_names = if only_story_ids.is_some() {
        baseline_names_for_build(db, &build).await?
    } else {
        HashSet::new()
    };

    let sink = DbRenderSink {
        state,
        tenant_id: project.tenant_id,
        project_id: project.id,
        build_id,
    };
    execute_render_pipeline(
        &sink,
        RenderPipelineInput {
            build_id,
            bundle: bytes,
            options: render_options_for_project(state.chromium_path.clone(), &project),
            only_story_ids,
            baseline_names,
            timeout: state.render_build_timeout,
            started_at,
        },
    )
    .await?;

    let build = service::builds::get_build(db, build_id).await?;
    let build = service::builds::transition(db, build, BuildStatus::Processing).await?;

    // レンダリングが済んだので既存の比較パイプラインへ引き渡す。
    // `github_status` を compare_build が投入するのと同じチェーンパターン。
    crate::compare_build::enqueue_idempotent(
        &state.compare_build_storage,
        crate::CompareBuildJob::new(build_id),
        compare_handoff_key,
    )
    .await?;

    tracing::info!(%build_id, number = build.number, "storybook render finished; compare job enqueued");

    Ok(())
}

/// claim した runner をビルドとビルドログへ記録する（内部・外部 runner 共通）。
pub async fn record_claim<C: sea_orm::ConnectionTrait>(
    db: &C,
    build_id: Uuid,
    runner_name: &str,
) -> Result<(), anyhow::Error> {
    service::builds::set_claimed_by(db, build_id, runner_name.to_string()).await?;
    service::build_logs::append(
        db,
        build_id,
        LogLevel::Info,
        format!("render claimed by {runner_name}"),
    )
    .await?;
    Ok(())
}

/// ビルドに固定された baseline のスクリーンショット名（流用候補）。
pub async fn baseline_names_for_build<C: sea_orm::ConnectionTrait>(
    db: &C,
    build: &entity::builds::Model,
) -> Result<HashSet<String>, anyhow::Error> {
    let Some(baseline_id) = build.baseline_id else {
        return Ok(HashSet::new());
    };
    Ok(baseline_entries::Entity::find()
        .filter(baseline_entries::Column::BaselineId.eq(baseline_id))
        .all(db)
        .await?
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

/// レンダリングの成果物（ログ・スクリーンショット）の書き込み先。
///
/// 内部 runner は DB とストレージへ直接書き、外部 HTTP runner は API へ送る。
/// 撮影の手順（[`execute_render_pipeline`]）は両者で共通にする。
pub trait RenderSink: Sync {
    fn log(
        &self,
        level: LogLevel,
        line: String,
    ) -> impl std::future::Future<Output = Result<(), anyhow::Error>> + Send;

    fn store_screenshot(
        &self,
        name: common::validation::ScreenshotName,
        png: Vec<u8>,
        metadata: serde_json::Value,
    ) -> impl std::future::Future<Output = Result<(), anyhow::Error>> + Send;

    /// baseline の同名スクリーンショットを流用する（複製はサーバー側で行う）。
    fn reuse_screenshot(
        &self,
        name: common::validation::ScreenshotName,
        metadata: serde_json::Value,
    ) -> impl std::future::Future<Output = Result<(), anyhow::Error>> + Send;
}

/// DB とストレージへ直接書く内部 runner 用の [`RenderSink`]。
struct DbRenderSink<'a> {
    state: &'a RenderJobState,
    tenant_id: Uuid,
    project_id: Uuid,
    build_id: Uuid,
}

impl RenderSink for DbRenderSink<'_> {
    async fn log(&self, level: LogLevel, line: String) -> Result<(), anyhow::Error> {
        service::build_logs::append(&self.state.db, self.build_id, level, line).await?;
        Ok(())
    }

    async fn store_screenshot(
        &self,
        name: common::validation::ScreenshotName,
        png: Vec<u8>,
        metadata: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        service::screenshots::store_screenshot_with_metadata(
            &self.state.db,
            &self.state.storage,
            self.tenant_id,
            self.project_id,
            self.build_id,
            name,
            bytes::Bytes::from(png),
            Some(metadata),
        )
        .await?;
        Ok(())
    }

    async fn reuse_screenshot(
        &self,
        name: common::validation::ScreenshotName,
        metadata: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        service::screenshots::reuse_baseline_screenshot_for_build(
            &self.state.db,
            &self.state.storage,
            self.build_id,
            name,
            metadata,
        )
        .await?;
        Ok(())
    }
}

/// [`execute_render_pipeline`] の入力。
pub struct RenderPipelineInput {
    pub build_id: Uuid,
    /// Storybook バンドル（zip）のバイト列。
    pub bundle: Vec<u8>,
    pub options: RenderOptions,
    pub only_story_ids: Option<Vec<String>>,
    /// 流用候補となる baseline のスクリーンショット名。
    pub baseline_names: HashSet<String>,
    /// 1 ビルドの上限（`RENDER_BUILD_TIMEOUT_SECS`）。`started_at` から数える。
    pub timeout: std::time::Duration,
    /// claim した時刻。バンドルの取得もこの上限に含める（呼び出し側が
    /// `started_at + timeout` で取得を打ち切る）。
    pub started_at: tokio::time::Instant,
}

pub(crate) fn render_timeout_failure(timeout: std::time::Duration) -> anyhow::Error {
    classified_render_failure(
        BuildFailureOrigin::Vrt,
        "render_timeout",
        format!(
            "render build timed out after {}s (RENDER_BUILD_TIMEOUT_SECS)",
            timeout.as_secs()
        ),
    )
}

/// バンドルを展開して全 story を撮影し、成果物を `sink` へ書く。
///
/// 全体を `input.timeout` で打ち切る。成功・失敗・期限切れのいずれでも Chromium を
/// [`StoryRenderer::close_bounded`] で回収し、静的サーバーと一時ディレクトリを破棄する。
/// 期限切れは `Vrt` / `render_timeout` の分類済み失敗として返し、呼び出し側は
/// 自動リトライせずビルドを `failed` に確定させる。
pub async fn execute_render_pipeline<S: RenderSink>(
    sink: &S,
    input: RenderPipelineInput,
) -> Result<(), anyhow::Error> {
    let RenderPipelineInput {
        build_id,
        bundle: bytes,
        options,
        only_story_ids,
        baseline_names,
        timeout,
        started_at,
    } = input;
    let deadline = started_at + timeout;

    // 一時ディレクトリは TempDir が drop されるときに必ず消える
    // （成功・失敗・panic のいずれでも）。
    let workdir = tempfile::Builder::new()
        .prefix("vrt-storybook-")
        .tempdir()
        .map_err(|e| anyhow::anyhow!("create temp dir: {e}"))?;

    let bundle = {
        let dest = workdir.path().to_path_buf();
        // 展開は同期 IO + 解凍で CPU バウンド。ワーカーのランタイムを塞がない。
        let extraction =
            tokio::task::spawn_blocking(move || service::render::extract_and_index(&bytes, &dest));
        tokio::time::timeout_at(deadline, extraction)
            .await
            .map_err(|_| render_timeout_failure(timeout))?
            .map_err(|e| anyhow::anyhow!("bundle extraction task join: {e}"))?
            .map_err(bundle_failure)?
    };

    if bundle.stories.is_empty() {
        return Err(classified_render_failure(
            BuildFailureOrigin::Test,
            "storybook_bundle_empty",
            "storybook bundle contains no stories (only docs entries?)",
        ));
    }

    // バンドル展開が終わり、撮影対象のストーリー数が確定した時点で開始行を残す。
    tokio::time::timeout_at(
        deadline,
        sink.log(
            LogLevel::Info,
            format!("render started: {} stories", bundle.stories.len()),
        ),
    )
    .await
    .map_err(|_| render_timeout_failure(timeout))??;

    tracing::info!(
        %build_id,
        stories = bundle.stories.len(),
        skip_mode = only_story_ids.is_some(),
        baseline_entries = baseline_names.len(),
        "rendering storybook bundle"
    );

    let server = StaticServer::start(&bundle.root).await?;
    let base_url = server.base_url();

    let renderer = tokio::time::timeout_at(deadline, StoryRenderer::launch(options))
        .await
        .map_err(|_| render_timeout_failure(timeout))??;

    // ブラウザは成功・失敗・期限切れのどれでも必ず閉じる（`?` で早期 return しない）。
    let outcome = tokio::time::timeout_at(
        deadline,
        render_all(
            sink,
            build_id,
            &renderer,
            &base_url,
            &bundle,
            only_story_ids.as_deref(),
            &baseline_names,
        ),
    )
    .await;
    renderer
        .close_bounded(service::render::browser::CLOSE_TIMEOUT)
        .await;
    drop(server);
    drop(workdir);
    outcome.map_err(|_| render_timeout_failure(timeout))?
}

/// project 設定から [`RenderOptions`] を組む。
///
/// ここが project 列とレンダラをつなぐ**唯一の配線**である。
/// `emulate_reduced_motion` の「設定が有効な project なのに呼び出し自体が
/// 漏れる」経路は実行時には検知できない（検知器の不在そのものがこの失敗）
/// ため、配線を 1 箇所に寄せて単体テストで固定する
/// （`service::render::browser` モジュール先頭の失敗経路表を参照）。
fn render_options_for_project(
    chromium_path: String,
    project: &entity::projects::Model,
) -> RenderOptions {
    let mut options = RenderOptions::new(
        chromium_path,
        project.viewport_width.max(1) as u32,
        project.viewport_height.max(1) as u32,
    );
    options.emulate_reduced_motion = project.emulate_reduced_motion;
    options
}

/// ストーリー 1 件をどう処理するか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoryAction {
    /// Chromium で撮影する。
    Render,
    /// baseline のスクリーンショットを流用する。
    Reuse,
}

/// `only_story_ids` モードでの 1 ストーリーの処理方針を決める純関数。
///
/// - `only_story_ids` に含まれる → 撮影（変更があったと分かっているもの）
/// - 含まれず、baseline に同名エントリがある → 流用
/// - 含まれず、baseline にも無い（新規ストーリー） → 撮影（見逃し防止）
///
/// baseline が存在しないケースは `baseline_names` が空になるので、
/// すべて「新規扱い」で撮影に倒れる（= 全撮影）。
fn decide_story_action(
    story_id: &str,
    screenshot_name: &str,
    only_story_ids: &HashSet<&str>,
    baseline_names: &HashSet<&str>,
) -> StoryAction {
    if only_story_ids.contains(story_id) {
        StoryAction::Render
    } else if baseline_names.contains(screenshot_name) {
        StoryAction::Reuse
    } else {
        StoryAction::Render
    }
}

/// 並列レンダリングから返す story 単位の成果物。
///
/// Chromium を使う処理と baseline の読み出しだけを並列化し、DB / object storage
/// への保存と build log の追記は呼び出し側で 1 件ずつ行う。これにより、重い描画は
/// 重ねつつ、保存失敗の扱いと集計更新を同期プリミティブ無しで一箇所に保てる。
enum StoryTaskResult {
    Rendered {
        position: usize,
        story_id: String,
        title: String,
        screenshot_name: common::validation::ScreenshotName,
        png: Vec<u8>,
        font_warning: Option<String>,
    },
    Reused {
        position: usize,
        story_id: String,
        title: String,
        screenshot_name: common::validation::ScreenshotName,
    },
    Failed {
        position: usize,
        failure: StoryFailure,
        /// 直列リトライ（2 巡目）の対象にしてよいか。描画の失敗（[`is_story_scoped`]）は
        /// 撮影ホストの負荷起因で単独実行なら通ることがあるため `true`。
        /// スクリーンショット名の規則違反は story の title / name に起因する決定的な
        /// 失敗で、撮り直しても結果が変わらないため `false`。
        retryable: bool,
    },
}

/// 1 story をレンダリングするか、baseline からの流用に回す。
///
/// この関数自体は build の集計行や screenshot 行を書かないため、
/// 呼び出し側の [`tokio::try_join!`] で安全に 2 件まで並列実行できる。
async fn process_story(
    renderer: &StoryRenderer,
    base_url: &str,
    story: &service::render::Story,
    position: usize,
    only_set: Option<&HashSet<&str>>,
    baseline_names: &HashSet<&str>,
) -> Result<StoryTaskResult, anyhow::Error> {
    let screenshot_name = match parse_screenshot_name(&story.id, &story.screenshot_name()) {
        Ok(name) => name,
        Err(failure) => {
            return Ok(StoryTaskResult::Failed {
                position,
                failure,
                retryable: false,
            });
        }
    };
    let screenshot_name_str = screenshot_name.as_str().to_string();

    let action = match only_set {
        Some(ids) => decide_story_action(&story.id, &screenshot_name_str, ids, baseline_names),
        None => StoryAction::Render,
    };

    match action {
        StoryAction::Render => match renderer.render_story(base_url, &story.id).await {
            Ok(rendered_story) => Ok(StoryTaskResult::Rendered {
                position,
                story_id: story.id.clone(),
                title: story.title.clone(),
                screenshot_name,
                png: rendered_story.png,
                font_warning: rendered_story.font_warning,
            }),
            Err(error) if is_story_scoped(&error) => Ok(StoryTaskResult::Failed {
                position,
                failure: StoryFailure {
                    story_id: story.id.clone(),
                    message: error.to_string(),
                },
                retryable: true,
            }),
            Err(error) => Err(anyhow::anyhow!("render story `{}`: {error}", story.id)),
        },
        StoryAction::Reuse => Ok(StoryTaskResult::Reused {
            position,
            story_id: story.id.clone(),
            title: story.title.clone(),
            screenshot_name,
        }),
    }
}

/// [`render_all`] のループ間で持ち回る集計。1 巡目（並列）と 2 巡目（直列リトライ）が
/// 同じ [`persist_story_result`] を通るため、可変参照 1 つに束ねる。
#[derive(Default)]
struct RenderTallies {
    rendered: usize,
    reused: usize,
    /// 並列処理の完了順にかかわらず位置を保持し、最後に index 順へ戻して
    /// error_message を決定的にする。
    story_failures: Vec<(usize, StoryFailure)>,
    /// フォント警告の畳み込み: 警告文 → (件数, 初出 story)。
    /// 原因の `@font-face` は preview-head 等で project 全体に共有されるのが
    /// 典型で、全 story が**同文**の警告を出す——`story failed` 行は行ごとに
    /// 「どの story か」という異なる情報を運ぶのに対し、こちらは全行が同じ
    /// 内容になる。ゆえに同文は初出の 1 行だけ即時に永続化し、残りは数えて
    /// ループ後の集計行（件数と初出 story）に畳む——300 story の project で
    /// 約 90KB・300 INSERT が 2 行に収まり、story の識別は「初出行＋件数」で
    /// 失われない。
    font_warning_counts: std::collections::BTreeMap<String, (usize, String)>,
}

/// 1 story の処理結果を build へ永続化する（screenshot 保存・build log・集計）。
///
/// `retry_queue` が `Some` のとき（1 巡目）は、リトライ対象の失敗を確定させず
/// position を積んで警告ログだけ残す。`None`（2 巡目）では失敗として確定する。
async fn persist_story_result<S: RenderSink>(
    sink: &S,
    mark_reused_flag: bool,
    total: usize,
    result: StoryTaskResult,
    tallies: &mut RenderTallies,
    retry_queue: Option<&mut Vec<usize>>,
) -> Result<(), anyhow::Error> {
    match result {
        StoryTaskResult::Rendered {
            position,
            story_id,
            title,
            screenshot_name,
            png,
            font_warning,
        } => {
            // フォント読み込み失敗の警告（失敗経路①の意図した fail-open）は
            // ここで build log に永続化して利用者へ届ける——`tracing::warn`
            // だけではサーバー運用ログ止まりで、`passed` を受け取った
            // 利用者は代替字形で撮られたことを知りようがない（C）。
            if let Some(warning) = &font_warning {
                // 同文の警告は初出だけ永続化し、二件目からは数えるだけ
                // （集計はループ後。宣言と理由は font_warning_counts を参照）。
                let entry = tallies
                    .font_warning_counts
                    .entry(warning.clone())
                    .or_insert((0usize, story_id.clone()));
                entry.0 += 1;
                if entry.0 == 1 {
                    sink.log(
                        LogLevel::Warn,
                        font_warning_log_line(position, total, &story_id, warning),
                    )
                    .await?;
                }
            }

            // `only_story_ids` モードのときだけ reused を明示する
            // （`None` の従来経路は metadata を変えない）。
            let metadata = if mark_reused_flag {
                serde_json::json!({
                    "story_id": &story_id,
                    "title": &title,
                    "reused": false,
                })
            } else {
                serde_json::json!({
                    "story_id": &story_id,
                    "title": &title,
                })
            };

            sink.store_screenshot(screenshot_name, png, metadata)
                .await
                // 利用者に見せるのは `Display` なので、原因も文に含める。元の型は連鎖に残す
                // （外部 runner が通信の失敗を見分ける）。
                .map_err(|e| {
                    let message = format!("store screenshot for story `{story_id}`: {e}");
                    e.context(message)
                })?;
            tallies.rendered += 1;
            sink.log(
                LogLevel::Info,
                format!("rendered {position}/{total} {story_id}"),
            )
            .await?;
        }
        StoryTaskResult::Reused {
            position,
            story_id,
            title,
            screenshot_name,
        } => {
            let metadata = serde_json::json!({
                "story_id": &story_id,
                "title": &title,
                "reused": true,
            });

            sink.reuse_screenshot(screenshot_name, metadata)
                .await
                .map_err(|e| {
                    let message = format!("store reused screenshot for story `{story_id}`: {e}");
                    e.context(message)
                })?;
            tallies.reused += 1;
            sink.log(
                LogLevel::Info,
                format!("reused {position}/{total} {story_id}"),
            )
            .await?;
        }
        StoryTaskResult::Failed {
            position,
            failure,
            retryable,
        } => {
            if retryable && let Some(queue) = retry_queue {
                // 失敗として確定させず、2 巡目（直列リトライ）へ回す。
                // 撮影ホストの負荷で play・描画が時間内に進まなかった失敗は、
                // 並走ページの居ない直列実行なら通ることがある。
                sink.log(
                    LogLevel::Warn,
                    format!(
                        "story failed {position}/{total} {} (will retry serially): {}",
                        failure.story_id, failure.message
                    ),
                )
                .await?;
                queue.push(position);
            } else {
                sink.log(
                    LogLevel::Error,
                    format!(
                        "story failed {position}/{total} {}: {}",
                        failure.story_id, failure.message
                    ),
                )
                .await?;
                tallies.story_failures.push((position, failure));
            }
        }
    }
    Ok(())
}

/// 全ストーリーを最大 2 件ずつ並列レンダリングして保存する。
///
/// `only_story_ids` が `None` のときは全ストーリーを撮影する（従来どおり。
/// metadata に `reused` は付けない）。`Some` のときは [`decide_story_action`]
/// に従い、撮影対象外のストーリーを baseline のスクリーンショットで流用する。
///
/// ## 失敗の粒度（story 単位の隔離）
///
/// story に固有の失敗では**その story だけをエラーとし、残りの story は
/// 撮り続ける**。全 story を処理し終えてから、失敗した story を列挙して
/// ビルドを失敗させる。最初の 1 件で `?` 中断すると、静止できない story が
/// 1 つあるだけで他の全 story のスクリーンショットとログまで巻き添えで
/// 失われ、利用者は「1 回のビルドで 1 件ずつ」しか失敗を発見できない。
/// story に固有の失敗のうち描画のもの（下記 [`is_story_scoped`]）は、確定させる前に
/// **2 巡目の直列リトライ**で 1 回だけ撮り直す。撮影ホストの CPU が逼迫していると、
/// 並走する story に押されて Storybook の play（オーバーレイ遷移・Testing Library の
/// ポーリング）が時間内に進まず、story 側に欠陥が無くても失敗する——単独実行は
/// その競合を取り除く（koyori/task の `pages-taskdetail--delete-cancel` で実発生）。
/// 2 回目も失敗した story だけを失敗として確定する。スクリーンショット名の
/// 規則違反は決定的な失敗のためリトライしない。
///
/// story 固有と分類するのは:
///
/// - レンダリングの失敗（[`is_story_scoped`] — `storyErrored` 等の
///   [`RenderError::Story`] と、静止不能・READY 不達・freeze evaluate の
///   CDP エラー期限切れの [`RenderError::Timeout`]）
/// - スクリーンショット名の規則違反（[`parse_screenshot_name`] — story の
///   title / name に起因し、他の story の名前とは独立）
///
/// ビルド自体は fail-closed のまま `failed` に落とす——失敗した story の
/// スクリーンショットが欠けたまま `processing` へ進めると、比較結果が
/// 「全 story 緑」に見えて偽 PASS の口になる（撮れなかった story を
/// `comparisons` の error 行としてレビュー UI に出す形は後続で扱う）。
///
/// 環境・インフラ側の失敗（Chromium/CDP の異常 [`RenderError::Cdp`]、
/// ストレージ・DB の失敗）は従来どおり即中断する——次の story も同じ理由で
/// 落ちる公算が大きく、続行は同じエラーの羅列に story_timeout×N の時間を
/// 費やすだけである。分類の全経路は `service::render::browser` モジュール
/// 先頭の「story 固有の失敗と環境の失敗」表を参照。
///
/// 停止性: story ごとの `story_timeout` は変えず、同時実行数だけを
/// [`STORY_RENDER_CONCURRENCY`] に制限する。1 story の停止性を維持しながら、
/// 全体のレンダリング時間を概ね `ceil(stories / 2) × story_timeout` に抑える。
/// 直列リトライはリトライ対象 1 件につき最大 `story_timeout` を上乗せする
/// （各 story 高々 1 回で、全滅時も `stories × story_timeout` が上限）。
async fn render_all<S: RenderSink>(
    sink: &S,
    build_id: Uuid,
    renderer: &StoryRenderer,
    base_url: &str,
    bundle: &service::render::ExtractedBundle,
    only_story_ids: Option<&[String]>,
    baseline_names: &HashSet<String>,
) -> Result<(), anyhow::Error> {
    // 撮影対象 ID と baseline 名を借用のハッシュ集合にしておく（ループ内で使い回す）。
    let only_set: Option<HashSet<&str>> =
        only_story_ids.map(|ids| ids.iter().map(String::as_str).collect());
    let baseline_names: HashSet<&str> = baseline_names.iter().map(String::as_str).collect();

    let mut tallies = RenderTallies::default();
    // 1 巡目で story 固有の描画失敗になった story の position（1 始まり）。
    // 2 巡目（直列リトライ）の対象。
    let mut retry_positions: Vec<usize> = Vec::new();
    let total = bundle.stories.len();

    // 2 story ずつ同じタスク上で poll する。`tokio::spawn` を使わないので参照を
    // `'static` 化する必要がなく、worker が要求する Send 境界も維持できる。
    // 描画結果は元の index 順で永続化するため、build log と警告代表も決定的な
    // まま。保持する PNG は最大 2 story 分に限られる。
    let mut stories = bundle.stories.iter().enumerate();
    while let Some((idx, story)) = stories.next() {
        let first = process_story(
            renderer,
            base_url,
            story,
            idx + 1,
            only_set.as_ref(),
            &baseline_names,
        );

        let batch = if let Some((second_idx, second_story)) = stories.next() {
            let second = process_story(
                renderer,
                base_url,
                second_story,
                second_idx + 1,
                only_set.as_ref(),
                &baseline_names,
            );
            let (first, second) = tokio::try_join!(first, second)?;
            vec![first, second]
        } else {
            vec![first.await?]
        };

        for result in batch {
            persist_story_result(
                sink,
                only_set.is_some(),
                total,
                result,
                &mut tallies,
                Some(&mut retry_positions),
            )
            .await?;
        }
    }

    // 2 巡目: 1 巡目で story 固有の描画失敗になった story を、並走ページの居ない
    // 直列実行で 1 回だけ撮り直す。撮影ホストの CPU が逼迫していると、並走する
    // 重い story に押されて Storybook の play（オーバーレイ遷移・Testing Library の
    // ポーリング）が時間内に進まず、story 側に欠陥が無くても失敗する——単独実行は
    // その競合を取り除く。2 回目も失敗した story だけを失敗として確定する
    // （恒久的に壊れた story は 2 回目も落ち、ビルドは従来どおり fail-closed）。
    for position in std::mem::take(&mut retry_positions) {
        let story = &bundle.stories[position - 1];
        let result = process_story(
            renderer,
            base_url,
            story,
            position,
            only_set.as_ref(),
            &baseline_names,
        )
        .await?;
        persist_story_result(sink, only_set.is_some(), total, result, &mut tallies, None).await?;
    }

    tallies
        .story_failures
        .sort_by_key(|(position, _)| *position);
    let story_failures: Vec<StoryFailure> = tallies
        .story_failures
        .into_iter()
        .map(|(_, failure)| failure)
        .collect();

    // 畳んだ同文フォント警告の集計行（初出行と対。1 story だけなら初出行が
    // 全てを言い尽くしており、集計行は出さない）。
    for (warning, (count, first_story)) in &tallies.font_warning_counts {
        if *count > 1 {
            sink.log(
                LogLevel::Warn,
                font_warning_summary_line(*count, first_story, warning),
            )
            .await?;
        }
    }

    let rendered = tallies.rendered;
    let reused = tallies.reused;

    // 完了サマリ。撮影・流用・失敗の内訳を 1 行で残す。
    sink.log(
        LogLevel::Info,
        format!(
            "render complete: rendered {rendered} reused {reused} failed {}",
            story_failures.len()
        ),
    )
    .await?;

    tracing::info!(
        %build_id,
        rendered,
        reused,
        failed = story_failures.len(),
        "storybook stories processed"
    );

    // 失敗した story があればビルドは fail-closed で失敗させる。ここまで
    // 残りの story は撮り終えているので、error_message とログには全失敗
    // story が一度に列挙される——「1 回のビルドで 1 件ずつ」にならない。
    if !story_failures.is_empty() {
        return Err(classified_render_failure(
            BuildFailureOrigin::Test,
            "story_failure",
            summarize_story_failures(&story_failures, total),
        ));
    }

    Ok(())
}

/// 撮影に失敗した 1 story の記録。
struct StoryFailure {
    story_id: String,
    message: String,
}

/// フォント警告の build log 行（`render_all` が `LogLevel::Warn` で永続化
/// する）。`story failed {n}/{total}` 行と同じ並びで story を特定できる形。
///
/// この関数は「render_story が返した警告 → build log の行」の整形だけを
/// 担い、単体テストで固定する。「`render_all` が実際に `build_logs::append`
/// （warn）で永続化する」結線は、実 DB＋実ブラウザの統合試験
/// `a_failing_font_load_leaves_a_warning_in_the_build_logs`
/// （tests/render_flow_integration.rs）が一気通貫で固定する。
fn font_warning_log_line(position: usize, total: usize, story_id: &str, warning: &str) -> String {
    format!("story warning {position}/{total} {story_id}: {warning}")
}

/// 同文フォント警告の集計行（`render_all` がループ後に `LogLevel::Warn` で
/// 1 回だけ永続化する）。
///
/// `story failed` 行を story ごとに残すのは行ごとに「どの story が落ちたか」
/// という異なる情報があるからだが、フォント警告は原因（`@font-face`）が
/// project 全体に共有されて**全行が同文**になる——だから story ごとではなく
/// ビルドにつき「初出の 1 行＋この集計行」に畳む。**この畳みで
/// 2 件目以降の story ID は build log から失われる**（意図した割り切り。
/// ——残るのは件数・初出 story・この行の要旨のみで、README にも
/// 明記してある）。警告の対処説明の全文は初出行が既に運んでいるので、ここでは
/// 先頭節（` — ` の前＝件数・要旨・family 一覧）だけを引く——family 名まで
/// 載せるのは、集計行単独でも「どのフォントの話か」が分かるようにするため
/// （`;` で切ると件数しか残らず、初出行まで遡らないと family が分からない）。
fn font_warning_summary_line(count: usize, first_story_id: &str, warning: &str) -> String {
    let head = warning.split(" — ").next().unwrap_or(warning);
    format!(
        "story warning: {count} stories captured with the same font warning \
         ({head}); first reported at {first_story_id}"
    )
}

/// storybook の title / name から生成したスクリーンショット名を検証する。
///
/// 違反は story の内容（title / name）に起因する **story 固有の失敗**として
/// [`StoryFailure`] で返す——呼び出し側（`render_all`）はレンダリング失敗と
/// 同じく隔離して残りの story を処理し続け、ループ後にまとめてビルドを
/// 失敗させる。修正前はここの `?` 相当の即中断が「1 ビルドで違反 1 件ずつ」
/// しか報告できなかった。
fn parse_screenshot_name(
    story_id: &str,
    raw: &str,
) -> Result<common::validation::ScreenshotName, StoryFailure> {
    common::validation::ScreenshotName::parse(raw).map_err(|e| StoryFailure {
        story_id: story_id.to_string(),
        message: format!("screenshot name {raw:?} is invalid: {e}"),
    })
}

/// この失敗は story に固有か（= 他の story は撮り続けてよいか）。
///
/// - [`RenderError::Story`]: Storybook 自身のエラー通知（`storyErrored` 等）、
///   静止の失敗・静止結果の解析不能——いずれもその story の内容に起因する
/// - [`RenderError::Timeout`]: その story の描画・静止が時間予算内に
///   終わらなかった——これも story の内容に起因する。freeze evaluate の
///   CDP エラー（story 側の navigation / reload・rAF コールバック捨てによる
///   pending promise の GC 回収）もレンダラが deadline までリトライした上で
///   この分類に倒れてくる
/// - [`RenderError::Cdp`] / [`RenderError::Launch`] / [`RenderError::Server`]:
///   ブラウザ・配信側の異常。次の story も同じ理由で落ちる公算が大きく、
///   隔離せず即中断する（Cdp がここへ届くのは `new_page` / hook 注入 /
///   `goto` / スクリーンショットの、story のスクリプトを待たない CDP 往復
///   だけ——分類の全経路は `service::render::browser` モジュール先頭の表）
fn is_story_scoped(err: &RenderError) -> bool {
    matches!(err, RenderError::Story { .. } | RenderError::Timeout { .. })
}

/// 失敗 story の一覧をビルドの `error_message` 用に 1 行へまとめる。
///
/// 呼び出し側（`process`）が 2000 文字へ truncate するため、詳細は先頭
/// 10 件までにして残りは件数だけ伝える（10 件を超える失敗で先頭が
/// 切り落とされて「何件失敗したか」まで消えるのを防ぐ）。
fn summarize_story_failures(failures: &[StoryFailure], total: usize) -> String {
    const DETAIL_LIMIT: usize = 10;
    let details = failures
        .iter()
        .take(DETAIL_LIMIT)
        .map(|f| format!("story `{}`: {}", f.story_id, f.message))
        .collect::<Vec<_>>()
        .join("; ");
    let more = if failures.len() > DETAIL_LIMIT {
        format!(
            " (and {} more, see the build log)",
            failures.len() - DETAIL_LIMIT
        )
    } else {
        String::new()
    };
    format!(
        "{} of {} stories failed to render; the remaining stories were captured: {details}{more}",
        failures.len(),
        total
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_limits_error_messages() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate(&"x".repeat(50), 10).len(), 10);
    }

    fn project_fixture(emulate_reduced_motion: bool) -> entity::projects::Model {
        let now = chrono::Utc::now().fixed_offset();
        entity::projects::Model {
            id: Uuid::new_v4(),
            tenant_id: Uuid::new_v4(),
            name: "p".into(),
            slug: "p".into(),
            default_branch: "main".into(),
            diff_threshold: 0.1,
            diff_ratio_fail: 0.0,
            viewport_width: 1280,
            viewport_height: 720,
            build_retention_limit: None,
            emulate_reduced_motion,
            github_installation_id: None,
            github_repo: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// **project 列 `emulate_reduced_motion` がレンダラのオプションへ届く**こと。
    ///
    /// 「設定が有効な project なのに呼び出し自体が漏れる」経路は実行時には
    /// 検知できないため、唯一の配線であるこの関数をテストで固定する。
    /// 両方向を見る——ON が届くことだけでなく、OFF の project が ON に
    /// 化けないことも（既定 OFF の契約）。
    #[test]
    fn reduced_motion_setting_reaches_the_render_options() {
        let on = render_options_for_project("chromium".into(), &project_fixture(true));
        assert!(on.emulate_reduced_motion);
        let off = render_options_for_project("chromium".into(), &project_fixture(false));
        assert!(!off.emulate_reduced_motion);
        // 既存の配線が壊れていないこと（viewport・freeze / fonts 既定）。
        // `wait_for_fonts` の `false` はテスト専用の裏口で、本番既定 ON を
        // 主張する非ブラウザ試験はここだけ——実ブラウザ試験群は chromium と
        // フォントを欠く環境で SKIP し、既定の反転を検知できない。
        assert_eq!((on.viewport_width, on.viewport_height), (1280, 720));
        assert!(on.freeze_before_capture);
        assert!(on.wait_for_fonts);
    }

    /// フォント警告の build log 行の整形の固定（C）。
    ///
    /// 証明する: `render_story` が返した警告が、`story failed` 行と同じ並びの
    /// 「story warning {n}/{total} {id}: ...」で build log の 1 行になる。
    /// 証明しない: `render_all` が実際に `build_logs::append`
    /// （`LogLevel::Warn`）を呼ぶ結線——それは実 DB＋実ブラウザの統合試験
    /// `a_failing_font_load_leaves_a_warning_in_the_build_logs`
    /// （tests/render_flow_integration.rs）が、警告の**内容**は browser.rs の
    /// `a_failing_font_load_captures_with_a_warning_and_stays_deterministic`
    /// が固定する。
    #[test]
    fn font_warnings_format_into_a_build_log_line() {
        assert_eq!(
            font_warning_log_line(3, 40, "demo-font--text", "2 font(s) failed to load"),
            "story warning 3/40 demo-font--text: 2 font(s) failed to load"
        );
    }

    /// 同文フォント警告の集計行の整形の固定。
    ///
    /// 証明する: 件数・初出 story・警告の先頭節（` — ` の前＝件数・要旨・
    /// family 一覧）が 1 行に載る——集計行単独で「何件・どのフォント・初出は
    /// どこ」が分かる。**畳みで 2 件目以降の story ID は失われる**（この行が
    /// 運ぶ story は初出のみ。意図した割り切りで、対応する統合試験の assert も
    /// 同じ前提を言明する）。
    /// 証明しない: `render_all` が同文を初出 1 行に抑止する結線——それは
    /// 統合試験 `a_failing_font_load_leaves_a_warning_in_the_build_logs`
    /// （tests/render_flow_integration.rs）が二 story の bundle で固定する。
    #[test]
    fn font_warning_summary_carries_count_and_representative() {
        assert_eq!(
            font_warning_summary_line(
                12,
                "demo-font--text",
                "2 font(s) failed to load; captured with fallback glyphs: A, B — \
                 if the failing font is an external dependency the pictures may vary"
            ),
            "story warning: 12 stories captured with the same font warning \
             (2 font(s) failed to load; captured with fallback glyphs: A, B); \
             first reported at demo-font--text",
            "the head must keep the family list so the summary line alone says \
             which fonts failed"
        );
        // ` — ` を含まない警告文は全文が先頭節。
        assert_eq!(
            font_warning_summary_line(2, "s--a", "plain warning"),
            "story warning: 2 stories captured with the same font warning \
             (plain warning); first reported at s--a"
        );
    }

    #[test]
    fn queue_name_is_stable() {
        // ワーカー名は `{queue}-worker-{uuid}` で組み立てられる（server.rs 参照）。
        assert_eq!(QUEUE_NAME, "render_build");
    }

    fn set<'a>(items: &[&'a str]) -> HashSet<&'a str> {
        items.iter().copied().collect()
    }

    #[test]
    fn requested_story_is_rendered() {
        let only = set(&["button--primary"]);
        let baseline = set(&["Button/Primary"]);
        // 撮影対象に入っていれば baseline にあっても撮影する。
        assert_eq!(
            decide_story_action("button--primary", "Button/Primary", &only, &baseline),
            StoryAction::Render
        );
    }

    #[test]
    fn unrequested_story_with_baseline_is_reused() {
        let only = set(&["button--primary"]);
        let baseline = set(&["Card/Default"]);
        // 撮影対象外だが baseline に同名がある → 流用。
        assert_eq!(
            decide_story_action("card--default", "Card/Default", &only, &baseline),
            StoryAction::Reuse
        );
    }

    #[test]
    fn new_story_without_baseline_is_rendered() {
        let only = set(&["button--primary"]);
        let baseline = set(&["Card/Default"]);
        // 撮影対象外で baseline にも無い（新規） → 見逃さず撮影。
        assert_eq!(
            decide_story_action("badge--new", "Badge/New", &only, &baseline),
            StoryAction::Render
        );
    }

    #[test]
    fn empty_baseline_falls_back_to_render() {
        let only = set(&["button--primary"]);
        let baseline: HashSet<&str> = HashSet::new();
        // baseline が無ければ撮影対象外でも撮影に倒れる（= 全撮影）。
        assert_eq!(
            decide_story_action("card--default", "Card/Default", &only, &baseline),
            StoryAction::Render
        );
    }

    /// story 固有の失敗（Story / Timeout）だけが隔離され、環境側の失敗
    /// （Launch / Server / Cdp）は即中断のままであること。
    ///
    /// 証明する: [`is_story_scoped`] の分類のみ。証明しない: render_all の
    /// ループが実際に continue すること（DB を要する統合経路。分類を通る
    /// 分岐は match の構造で保証される）。
    #[test]
    fn story_scoped_failures_are_isolated_and_infrastructure_failures_are_not() {
        use std::time::Duration;

        let story = RenderError::Story {
            story_id: "a--b".into(),
            message: "freeze failed: 1 animation(s) still running".into(),
            play_trace: None,
        };
        assert!(is_story_scoped(&story));

        let timeout = RenderError::Timeout {
            story_id: "a--b".into(),
            timeout: Duration::from_secs(30),
            phase: "the freeze did not finish",
        };
        assert!(is_story_scoped(&timeout));

        let server = RenderError::Server("bind failed".into());
        assert!(!is_story_scoped(&server));
        // Launch / Cdp は chromiumoxide のエラー値が要るためここでは構築しない。
        // is_story_scoped は Story / Timeout を列挙するホワイトリストなので、
        // 新しい variant が増えても既定は「中断」側へ倒れる（fail-closed）。
    }

    #[test]
    fn persisted_failure_classification_keeps_test_and_vrt_errors_distinct() {
        let story = anyhow::Error::new(RenderError::Story {
            story_id: "button--primary".into(),
            message: "play function failed".into(),
            play_trace: None,
        });
        assert_eq!(
            classify_render_failure(&story),
            (BuildFailureOrigin::Test, "story_failure")
        );

        let server = anyhow::Error::new(RenderError::Server("bind failed".into()));
        assert_eq!(
            classify_render_failure(&server),
            (BuildFailureOrigin::Vrt, "static_server")
        );

        let bundle = classified_render_failure(
            BuildFailureOrigin::Test,
            "storybook_bundle_invalid",
            "bad zip",
        );
        assert_eq!(
            classify_render_failure(&bundle),
            (BuildFailureOrigin::Test, "storybook_bundle_invalid")
        );

        let bundle_io = bundle_failure(BundleError::Io(std::io::Error::other("disk full")));
        assert_eq!(
            classify_render_failure(&bundle_io),
            (BuildFailureOrigin::Vrt, "storybook_bundle_io")
        );

        assert_eq!(
            classify_render_failure(&anyhow::anyhow!("database unavailable")),
            (BuildFailureOrigin::Vrt, "render_internal")
        );
    }

    /// 名前規則違反が story 固有の失敗（[`StoryFailure`]）として返り、
    /// 正当な名前は通ること。
    #[test]
    fn screenshot_name_violation_becomes_a_story_failure() {
        let ok = parse_screenshot_name("button--primary", "Button/Primary");
        assert!(ok.is_ok(), "a rule-abiding name must parse");

        let failure = parse_screenshot_name("button--primary", "Button/Primary ")
            .expect_err("a name with trailing whitespace violates the rule");
        assert_eq!(failure.story_id, "button--primary");
        assert!(
            failure.message.contains("invalid") && failure.message.contains("Button/Primary "),
            "the failure must name the offending screenshot name and say it is \
             invalid, got {:?}",
            failure.message
        );
    }

    /// **複数の名前規則違反が 1 回のビルドで全件報告される**こと。
    ///
    /// 修正前は最初の違反で `?` 即中断し（`anyhow!("screenshot name for story
    /// `{}` is invalid: ...")` を return）、違反が 3 件あっても利用者は
    /// 「直しては次の 1 件」を 3 ビルド繰り返すしかなかった。修正後は
    /// [`parse_screenshot_name`] が違反を [`StoryFailure`] として返し、
    /// `render_all` がレンダリング失敗と同じ経路で収集する——ここでは
    /// その収集と要約の合成を、違反 2 件 + 正当 1 件で固定する。
    ///
    /// 証明する: 違反の全件が [`StoryFailure`] として集まり、要約に両方の
    /// story と理由が載ること。証明しない: `render_all` のループが実際に
    /// continue すること（DB を要する統合経路。分岐は match の構造で保証——
    /// 上の `story_scoped_failures_are_isolated_...` の但し書きと同じ）。
    #[test]
    fn multiple_name_violations_are_all_reported_in_one_build() {
        let stories = [
            ("a--bad-tail", "Bad/Tail "),
            ("b--good", "Good/Name"),
            ("c--bad-control", "Bad/Con\ttrol"),
        ];
        let mut failures = Vec::new();
        let mut parsed = 0usize;
        for (story_id, raw) in stories {
            match parse_screenshot_name(story_id, raw) {
                Ok(_) => parsed += 1,
                Err(failure) => failures.push(failure),
            }
        }
        assert_eq!(parsed, 1, "the valid story must still be processed");
        assert_eq!(
            failures.len(),
            2,
            "every violation must be collected instead of stopping at the first"
        );
        let summary = summarize_story_failures(&failures, stories.len());
        assert!(
            summary.contains("2 of 3 stories failed")
                && summary.contains("a--bad-tail")
                && summary.contains("c--bad-control"),
            "one build must report every violating story at once, got {summary:?}"
        );
    }

    /// 失敗一覧の要約が「何件中何件か」「残りは撮れたこと」「各 story の理由」を
    /// 含み、11 件以上では先頭 10 件 + 残数へ丸められること。
    #[test]
    fn story_failure_summary_names_each_story_and_caps_the_details() {
        let failures = vec![
            StoryFailure {
                story_id: "a--x".into(),
                message: "freeze failed: 2 animation(s) still running".into(),
            },
            StoryFailure {
                story_id: "b--y".into(),
                message: "storyErrored: kaboom".into(),
            },
        ];
        let summary = summarize_story_failures(&failures, 40);
        assert!(
            summary.contains("2 of 40 stories failed")
                && summary.contains("the remaining stories were captured")
                && summary.contains("story `a--x`: freeze failed")
                && summary.contains("story `b--y`: storyErrored"),
            "summary must name every failed story with its reason, got {summary:?}"
        );

        let many: Vec<StoryFailure> = (0..12)
            .map(|i| StoryFailure {
                story_id: format!("s--{i}"),
                message: "freeze failed".into(),
            })
            .collect();
        let summary = summarize_story_failures(&many, 50);
        assert!(
            summary.contains("12 of 50 stories failed")
                && summary.contains("s--9")
                && !summary.contains("s--10")
                && summary.contains("and 2 more"),
            "past 10 failures the summary must keep the count and drop the tail, got {summary:?}"
        );
    }
}
