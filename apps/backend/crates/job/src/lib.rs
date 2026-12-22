//! Apalis バックグラウンドジョブ

pub mod compare_build;
pub mod github_status;
pub mod github_webhook;
pub mod liveness;
pub mod render_build;
pub mod runner_protocol;

use std::sync::Arc;

pub use apalis_postgres::PgPool;

pub use compare_build::{CompareBuildJob, CompareBuildStorage};
pub use github_status::{GithubStatusJob, GithubStatusStorage};
pub use github_webhook::{GithubWebhookJob, GithubWebhookStorage};
pub use render_build::{RenderBuildJob, RenderBuildStorage};
use sea_orm::DatabaseConnection;

use common::settings::JobSettings;
use service::storage::StorageBackend;

/// ワーカーが必要とする依存の束。
/// AppState（handler クレート）を受け取ると job → handler の循環になるため、
/// ワーカーは実際に使う要素だけをここから受け取る。
#[derive(Clone)]
pub struct JobState {
    /// ワーカーが読む設定だけを持つ（`Settings` 全体は渡さない。理由は
    /// [`JobSettings`] の説明を参照）。
    pub settings: JobSettings,
    pub db: DatabaseConnection,
    pub redis_client: common::cache::redis::RedisConnection,
    pub storage: Arc<dyn StorageBackend>,
    /// 外部 API 呼び出し用の共有 HTTP クライアント（GitHub API）。
    pub http: reqwest::Client,
    /// `compare_build` の完了時に `GithubStatusJob` を投入するために持つ。
    pub github_status_storage: Arc<GithubStatusStorage>,
    /// `render_build` の完了時に `CompareBuildJob` を投入するために持つ。
    pub compare_build_storage: Arc<CompareBuildStorage>,
}

/// Storybook レンダリング worker が必要とする依存だけを束ねる。
///
/// 外部 runner は HTTP API 用の Redis・OAuth・GitHub 資格情報を必要としない。
/// `JobState` をそのまま共有せず、DB・成果物ストレージ・後続キューと Chromium
/// のパスだけを渡すことで、runner に配る設定と秘密情報を最小化する。
#[derive(Clone)]
pub struct RenderJobState {
    pub chromium_path: String,
    /// ビルド自動プルーニングの最低保持日数（`Settings::storage_min_retention_days` 相当）。
    pub storage_min_retention_days: u32,
    pub db: DatabaseConnection,
    pub storage: Arc<dyn StorageBackend>,
    /// レンダリング失敗時の GitHub status 更新を投入するキュー。
    pub github_status_storage: Arc<GithubStatusStorage>,
    /// レンダリング成功後に比較処理を投入するキュー。
    pub compare_build_storage: Arc<CompareBuildStorage>,
    /// 1 ビルドのレンダリング全体の上限（`RENDER_BUILD_TIMEOUT_SECS`）。
    pub render_build_timeout: std::time::Duration,
    /// `builds.claimed_by` とビルドログに残す runner 名。
    /// `None` なら worker 起動時に worker ID で埋める。
    pub runner_name: Option<String>,
}

/// apalis 用 Postgres プールの既定上限。
///
/// ワーカーが実際に使うのは「フェッチ + ack + keep_alive + 孤児再投入」程度で、
/// 同時に何本も要らない。既定(10)のままだと 1 プロセスで複数のアプリを立てる
/// 統合テストで Postgres の `max_connections` を食い潰す。
pub const DEFAULT_APALIS_MAX_CONNECTIONS: u32 = 5;

/// 環境変数 `APALIS_MAX_CONNECTIONS` から上限を読む（未設定/不正なら既定値）。
pub fn apalis_max_connections() -> u32 {
    std::env::var("APALIS_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_APALIS_MAX_CONNECTIONS)
}

/// apalis のジョブテーブル（`apalis` スキーマ）作成をプロセス内で 1 回に絞るためのゲート。
///
/// `PostgresStorage::setup` はキューごとではなく **DB 全体に対する** マイグレーションで、
/// 何度呼んでも結果は同じ。だがキューの数だけ（VRT では 3 本）呼ぶと、
/// 1 プロセスで多数のアプリを立てる統合テストでは
/// 「アプリ数 × キュー数」回のマイグレーションが同時に走って Postgres を詰まらせ、
/// 別のテストの `connect_database` が `PoolTimedOut` する。
///
/// プロセス内の全プールは同じ `DATABASE_URL` を指す前提なので、最初の 1 回だけ実行する。
static APALIS_SCHEMA_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// 事前移設（`relocate_legacy_apalis_migrations`）を直列化するアドバイザリロックのキー。
const LEGACY_MIGRATION_LOCK_KEY: i64 = 0x6170_616c_6973_3130;
/// apalis-postgres 1.0 で `public` から `apalis` スキーマへ移った最初のマイグレーション。
const INITIAL_APALIS_MIGRATION_VERSION: i64 = 20220530084123;

/// apalis-postgres 1.0 未満（`rc.8` 以前）の DB を 1.x のマイグレーション履歴へ移す。
///
/// 1.x は履歴テーブルを `apalis._sqlx_migrations` に置き、最初のマイグレーションの
/// チェックサムも変わる（`CREATE SCHEMA` に `IF NOT EXISTS` が付いた）。移設しないまま
/// `setup` を呼ぶと旧 DB で再適用・バージョン不一致になるため、1 トランザクションで
/// テーブル移設とチェックサム更新を原子的に行う。
async fn relocate_legacy_apalis_migrations(pool: &PgPool) -> Result<(), anyhow::Error> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| anyhow::anyhow!("begin apalis migration relocation: {e}"))?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LEGACY_MIGRATION_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow::anyhow!("lock apalis migration relocation: {e}"))?;

    let apalis_migrations_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('apalis._sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("check apalis._sqlx_migrations: {e}"))?;
    if apalis_migrations_exists {
        let already_relocated: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apalis._sqlx_migrations)")
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| anyhow::anyhow!("check apalis._sqlx_migrations rows: {e}"))?;
        if already_relocated {
            tx.commit()
                .await
                .map_err(|e| anyhow::anyhow!("commit apalis migration relocation: {e}"))?;
            return Ok(());
        }
    }

    let apalis_schema_exists: bool =
        sqlx::query_scalar("SELECT to_regnamespace('apalis') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("check apalis schema: {e}"))?;
    let public_migrations_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("check public._sqlx_migrations: {e}"))?;
    if !apalis_schema_exists || !public_migrations_exists {
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit apalis migration relocation: {e}"))?;
        return Ok(());
    }

    let has_legacy_initial: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public._sqlx_migrations WHERE version = $1)",
    )
    .bind(INITIAL_APALIS_MIGRATION_VERSION)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| anyhow::anyhow!("check legacy apalis migration row: {e}"))?;
    if !has_legacy_initial {
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit apalis migration relocation: {e}"))?;
        return Ok(());
    }

    // 1.x の `setup` を一度空の `apalis._sqlx_migrations` を作ったまま失敗した後遺症。
    // 旧履歴が残っているので、空テーブルを捨てて移設し直す。
    if apalis_migrations_exists {
        sqlx::query("DROP TABLE apalis._sqlx_migrations")
            .execute(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("drop empty apalis._sqlx_migrations: {e}"))?;
    }
    sqlx::query("ALTER TABLE public._sqlx_migrations SET SCHEMA apalis")
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow::anyhow!("move _sqlx_migrations into apalis schema: {e}"))?;
    let expected_checksum = apalis_postgres::PostgresStorage::migrations()
        .migrations
        .iter()
        .find(|m| m.version == INITIAL_APALIS_MIGRATION_VERSION)
        .map(|m| m.checksum.to_vec())
        .ok_or_else(|| {
            anyhow::anyhow!("apalis migration {INITIAL_APALIS_MIGRATION_VERSION} is missing")
        })?;
    sqlx::query("UPDATE apalis._sqlx_migrations SET checksum = $1 WHERE version = $2")
        .bind(expected_checksum)
        .bind(INITIAL_APALIS_MIGRATION_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow::anyhow!("update legacy apalis migration checksum: {e}"))?;
    tx.commit()
        .await
        .map_err(|e| anyhow::anyhow!("commit apalis migration relocation: {e}"))?;
    Ok(())
}

/// apalis のジョブテーブルを整える（旧履歴の移設 → マイグレーション → `started_at` 既定値）。
///
/// `OnceCell` を介さずに実行するので、独立 DB に対する移行の検証に使える。
pub async fn apply_apalis_schema(pool: &PgPool) -> Result<(), anyhow::Error> {
    relocate_legacy_apalis_migrations(pool).await?;
    apalis_postgres::PostgresStorage::<()>::setup(pool)
        .await
        .map_err(|e| anyhow::anyhow!("setup apalis schema: {e}"))?;
    // apalis の登録 SQL は `started_at` を埋めない。再起動ループを
    // `/v1/health/queues` で数えられるよう、行の作成時刻を既定値で入れる。
    sqlx::query("ALTER TABLE apalis.workers ALTER COLUMN started_at SET DEFAULT NOW()")
        .execute(pool)
        .await
        .map_err(|e| anyhow::anyhow!("set apalis.workers.started_at default: {e}"))?;
    sqlx::query("UPDATE apalis.workers SET started_at = last_seen WHERE started_at IS NULL")
        .execute(pool)
        .await
        .map_err(|e| anyhow::anyhow!("backfill apalis.workers.started_at: {e}"))?;
    Ok(())
}

/// apalis のジョブテーブルを（プロセス内で 1 回だけ）作成する。
pub async fn ensure_apalis_schema(pool: &PgPool) -> Result<(), anyhow::Error> {
    APALIS_SCHEMA_READY
        .get_or_try_init(|| apply_apalis_schema(pool))
        .await?;
    Ok(())
}

/// 上限を明示した apalis 用プールを作る。
pub async fn setup_pool(database_url: &str) -> Result<PgPool, anyhow::Error> {
    Ok(sqlx::postgres::PgPoolOptions::new()
        .max_connections(apalis_max_connections())
        .min_connections(0)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(database_url)
        .await?)
}

/// `CompareBuildJob` のストレージ（apalis-postgres のマイグレーションもここで走る）。
pub async fn setup_compare_build_storage(
    pool: &PgPool,
) -> Result<Arc<CompareBuildStorage>, anyhow::Error> {
    compare_build::setup(pool).await
}

/// キュー名を指定して `CompareBuildJob` のストレージを作る（統合テスト用）。
pub async fn setup_compare_build_storage_with_queue(
    pool: &PgPool,
    queue: &str,
) -> Result<Arc<CompareBuildStorage>, anyhow::Error> {
    compare_build::setup_with_queue(pool, queue).await
}

/// `GithubStatusJob` のストレージ。
pub async fn setup_github_status_storage(
    pool: &PgPool,
) -> Result<Arc<GithubStatusStorage>, anyhow::Error> {
    github_status::setup(pool).await
}

/// キュー名を指定して `GithubStatusJob` のストレージを作る（統合テスト用）。
pub async fn setup_github_status_storage_with_queue(
    pool: &PgPool,
    queue: &str,
) -> Result<Arc<GithubStatusStorage>, anyhow::Error> {
    github_status::setup_with_queue(pool, queue).await
}

/// `GithubWebhookJob` のストレージ。
pub async fn setup_github_webhook_storage(
    pool: &PgPool,
) -> Result<Arc<GithubWebhookStorage>, anyhow::Error> {
    github_webhook::setup(pool).await
}

/// キュー名を指定して `GithubWebhookJob` のストレージを作る（統合テスト用）。
pub async fn setup_github_webhook_storage_with_queue(
    pool: &PgPool,
    queue: &str,
) -> Result<Arc<GithubWebhookStorage>, anyhow::Error> {
    github_webhook::setup_with_queue(pool, queue).await
}

/// `RenderBuildJob` のストレージ。
pub async fn setup_render_build_storage(
    pool: &PgPool,
) -> Result<Arc<RenderBuildStorage>, anyhow::Error> {
    render_build::setup(pool).await
}

/// キュー名を指定して `RenderBuildJob` のストレージを作る（統合テスト用）。
pub async fn setup_render_build_storage_with_queue(
    pool: &PgPool,
    queue: &str,
) -> Result<Arc<RenderBuildStorage>, anyhow::Error> {
    render_build::setup_with_queue(pool, queue).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取得件数は 1 件固定。複数件をまとめて取ると、バッファに残る間
    /// ハートビートと ack が止まる。
    #[tokio::test]
    async fn every_queue_fetches_one_job_at_a_time() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/vrt")
            .expect("lazy pool");
        assert_eq!(
            compare_build::build_storage_for_queue(&pool, "q")
                .config()
                .batch_size,
            1
        );
        assert_eq!(
            github_status::build_storage_for_queue(&pool, "q")
                .config()
                .batch_size,
            1
        );
        assert_eq!(
            github_webhook::build_storage_for_queue(&pool, "q")
                .config()
                .batch_size,
            1
        );
        assert_eq!(
            render_build::build_storage_for_queue(&pool, "q")
                .config()
                .batch_size,
            1
        );
    }
}
