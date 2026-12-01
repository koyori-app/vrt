//! Storybook のレンダリングだけを行う独立 runner。
//!
//! 起動モードは環境変数で決まる。
//!
//! - **DB 直結モード**（`VRT_RUNNER_TOKEN` 未設定）: Postgres の `render_build` キューを
//!   直接消費する。API と同じ DATABASE_URL と STORAGE_BACKEND 設定、CHROMIUM_PATH を使う。
//! - **HTTP モード**（`VRT_RUNNER_TOKEN` 設定時）: 画面から発行した `rnr_` トークンで
//!   API の `/v1/runner/*` を通してジョブを受け取る。DB とストレージには接続しない。

use std::env;
use std::time::Duration;

use backend::server::spawn_render_build_worker_with_state;
use backend::supervision::{SupervisedTask, run_until_shutdown};
use common::settings::{DEFAULT_RENDER_BUILD_TIMEOUT_SECS, parse_positive_u64_env};
use job::RenderJobState;
use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

fn required_env(name: &str) -> Result<String, std::io::Error> {
    optional_env(name)
        .ok_or_else(|| std::io::Error::other(format!("{name} is required for vrt-runner")))
}

fn optional_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn render_build_timeout() -> Result<Duration, std::io::Error> {
    parse_positive_u64_env(
        "RENDER_BUILD_TIMEOUT_SECS",
        DEFAULT_RENDER_BUILD_TIMEOUT_SECS,
    )
    .map(Duration::from_secs)
}

fn storage_min_retention_days() -> Result<u32, std::io::Error> {
    match optional_env("STORAGE_MIN_RETENTION_DAYS") {
        Some(raw) => raw.parse::<u32>().map_err(|_| {
            std::io::Error::other(format!(
                "STORAGE_MIN_RETENTION_DAYS must be a number, got `{raw}`"
            ))
        }),
        None => Ok(0),
    }
}

/// 接続より前に検証する起動設定。
enum Mode {
    Database {
        database_url: String,
        chromium_path: String,
        storage_min_retention_days: u32,
    },
    Http(job::runner_protocol::HttpRunnerConfig),
}

fn mode_from_env() -> Result<(Mode, Duration, job::liveness::LivenessConfig), std::io::Error> {
    let timeout = render_build_timeout()?;
    let liveness_config = job::liveness::LivenessConfig::try_from_env()?;

    let mode = match optional_env("VRT_RUNNER_TOKEN") {
        Some(token) => {
            if optional_env("DATABASE_URL").is_some() {
                return Err(std::io::Error::other(
                    "DATABASE_URL and VRT_RUNNER_TOKEN cannot be set together; \
                     unset DATABASE_URL to run as an external HTTP runner",
                ));
            }
            let url = required_env("VRT_URL")?;
            common::settings::validate_app_url(&url).map_err(|_| {
                std::io::Error::other(format!(
                    "VRT_URL must be an absolute http(s) URL, got `{url}`"
                ))
            })?;
            let chromium_path = optional_env("CHROMIUM_PATH")
                .or_else(service::render::discover_chromium)
                .ok_or_else(|| std::io::Error::other("CHROMIUM_PATH is required for vrt-runner"))?;
            let mut config =
                job::runner_protocol::HttpRunnerConfig::new(&url, &token, &chromium_path);
            config.render_build_timeout = timeout;
            Mode::Http(config)
        }
        None => Mode::Database {
            storage_min_retention_days: storage_min_retention_days()?,
            database_url: required_env("DATABASE_URL")?,
            chromium_path: required_env("CHROMIUM_PATH")?,
        },
    };
    Ok((mode, timeout, liveness_config))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            env::var("RUST_LOG").unwrap_or_else(|_| "info,sqlx=warn".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let (mode, render_build_timeout, liveness_config) = mode_from_env()?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let tasks = match mode {
        Mode::Http(config) => {
            info!(url = %config.base_url, chromium_path = %config.chromium_path, "vrt-runner ready; polling the VRT API");
            vec![SupervisedTask::new(
                "external render runner",
                tokio::spawn(async move {
                    job::runner_protocol::run_http_runner(config, shutdown_rx)
                        .await
                        .map_err(|error| format!("{error:#}"))
                }),
            )]
        }
        Mode::Database {
            database_url,
            chromium_path,
            storage_min_retention_days,
        } => {
            let db = common::db::connect_database(&database_url).await?;
            let pg_pool = backend::jobs::setup_pool(&database_url).await?;
            let compare_build_storage =
                backend::jobs::setup_compare_build_storage(&pg_pool).await?;
            let github_status_storage =
                backend::jobs::setup_github_status_storage(&pg_pool).await?;
            let render_build_storage = backend::jobs::setup_render_build_storage(&pg_pool).await?;
            let storage = backend::utils::storage::setup_storage()
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("runner storage initialization failed: {error}"))
                })?;

            let state = RenderJobState {
                chromium_path: chromium_path.clone(),
                storage_min_retention_days,
                db,
                storage,
                github_status_storage,
                compare_build_storage,
                render_build_timeout,
                runner_name: optional_env("RUNNER_NAME"),
            };

            let worker = spawn_render_build_worker_with_state(
                render_build_storage,
                state,
                shutdown_rx.clone(),
            );

            // ハートビートが止まるだけの経路にも備える（ワーカー ID は自分の分だけ見る）。
            let watched = vec![job::liveness::WatchedWorker {
                queue: worker.queue.clone(),
                worker_id: worker.worker_id.clone(),
            }];
            let monitor_shutdown = shutdown_rx.clone();
            info!(%chromium_path, "vrt-runner ready; polling render_build queue");
            vec![
                SupervisedTask::new("render build worker", worker.handle),
                SupervisedTask::new(
                    "worker heartbeat monitor",
                    tokio::spawn(async move {
                        job::liveness::watch_heartbeats(
                            pg_pool,
                            watched,
                            liveness_config,
                            monitor_shutdown,
                        )
                        .await
                    }),
                ),
            ]
        }
    };

    run_until_shutdown(tasks, shutdown_tx, shutdown_signal()).await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ワーカーが停止要求より先に終わったら、runner はプロセスごと落ちる。
    /// PID だけ残すと restart policy が発火せず、キューが永久に止まる。
    #[tokio::test]
    async fn worker_exit_before_shutdown_is_an_error() {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let tasks = vec![SupervisedTask::new(
            "render build worker",
            tokio::spawn(async { Ok::<(), std::io::Error>(()) }),
        )];

        let error = run_until_shutdown(tasks, shutdown_tx, std::future::pending())
            .await
            .expect_err("a runner must not outlive its worker");

        assert!(
            error.to_string().contains("stopped unexpectedly"),
            "{error}"
        );
    }

    /// 停止要求が先なら、在庫を捌き終えてから 0 で終わる。
    #[tokio::test]
    async fn shutdown_signal_stops_the_worker_gracefully() {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let tasks = vec![SupervisedTask::new(
            "render build worker",
            tokio::spawn(async move {
                shutdown_rx.changed().await.expect("shutdown sender");
                assert!(*shutdown_rx.borrow());
                Ok::<(), std::io::Error>(())
            }),
        )];

        run_until_shutdown(tasks, shutdown_tx, std::future::ready(()))
            .await
            .expect("signal-driven shutdown is successful");
    }
}
