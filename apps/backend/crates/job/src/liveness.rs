//! ワーカーのハートビート監視。
//!
//! apalis のワーカーは、ハートビートに失敗した時点で走行ループを抜ける。
//! そのため大半の停止は `JoinHandle` の完了として即座に分かる（一次検知）。
//! ここで見るのは、タスクが終了しないまま進まなくなる残りの経路である（二次検知）。
//!
//! 判定は**このプロセスが登録したワーカー ID** に対してだけ行う。
//! `apalis.workers` の行はワーカー ID ごとに INSERT され、削除する経路が無い。
//! ワーカー ID は起動のたびに新しくなるので、キュー名で引くと過去のプロセスが
//! 残した行が必ずヒットし、起動直後から常に「古い」と判定されてしまう。

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use apalis_core::backend::{Backend, BackendConfig, WireFormatBackend};
use apalis_core::worker::context::WorkerContext;
use apalis_core::worker::event::Event;
use apalis_postgres::PgPool;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

/// ハートビートが途切れたと見なすまでの既定時間。
///
/// apalis のハートビート間隔は 30 秒なので、6 回分の欠落にあたる。
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(180);

/// 起動直後と再接続直後に判定を待つ既定時間。
///
/// ワーカー行はワーカーが最初のハートビートを書くまで存在しない。
/// DB が落ちていた場合も、戻ってから 1 回書かれるまでは古いままに見える。
pub const DEFAULT_GRACE: Duration = Duration::from_secs(120);

/// ハートビートを読む間隔。
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// `WORKER_HEARTBEAT_STALE_SECS` に許す下限。
///
/// apalis のハートビート間隔は 30 秒なので、健全なワーカーの `last_seen` の齢も
/// 0〜30 秒台を行き来する。これを下回る閾値は健全なワーカーを「古い」と判定し、
/// 監視が Err を返してプロセスが落ち、再起動を繰り返すだけになる。
/// しかも `POLL_INTERVAL` と `DEFAULT_GRACE` は設定できないので、下げても検知は速くならない。
pub const MIN_STALE_AFTER_SECS: u64 = 60;

/// 監視対象の 1 本。
#[derive(Clone, Debug)]
pub struct WatchedWorker {
    pub queue: String,
    /// `apalis.workers.id`。プロセスごとに一意。
    pub worker_id: String,
}

/// 監視の設定。
#[derive(Clone, Debug)]
pub struct LivenessConfig {
    pub stale_after: Duration,
    pub grace: Duration,
    pub poll_interval: Duration,
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            stale_after: DEFAULT_STALE_AFTER,
            grace: DEFAULT_GRACE,
            poll_interval: POLL_INTERVAL,
        }
    }
}

impl LivenessConfig {
    /// 環境変数 `WORKER_HEARTBEAT_STALE_SECS` を検証して閾値を組み立てる。
    pub fn try_from_env() -> Result<Self, std::io::Error> {
        let stale_after = match std::env::var("WORKER_HEARTBEAT_STALE_SECS") {
            Ok(raw) => {
                let seconds = raw
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| *seconds >= MIN_STALE_AFTER_SECS)
                    .ok_or_else(|| {
                        std::io::Error::other(format!(
                            "WORKER_HEARTBEAT_STALE_SECS must be at least {MIN_STALE_AFTER_SECS} seconds (apalis heartbeats every 30s), got `{raw}`"
                        ))
                    })?;
                Duration::from_secs(seconds)
            }
            Err(std::env::VarError::NotPresent) => DEFAULT_STALE_AFTER,
            Err(std::env::VarError::NotUnicode(raw)) => {
                return Err(std::io::Error::other(format!(
                    "WORKER_HEARTBEAT_STALE_SECS must be at least {MIN_STALE_AFTER_SECS} seconds (apalis heartbeats every 30s), got {raw:?}"
                )));
            }
        };
        Ok(Self {
            stale_after,
            ..Self::default()
        })
    }
}

/// 1 回分の観測結果。行が無い場合は `None`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Observation<'a> {
    pub worker_id: &'a str,
    pub age: Option<Duration>,
}

/// 観測から異常を選び出す純関数。
///
/// 猶予中は何も返さない。行が無い状態も、猶予中なら「まだ書かれていない」
/// として扱う。猶予を過ぎても行が現れないのは、行が現れないままタスクだけが
/// 生き続ける未知の止まり方への保険として異常にする。
pub fn stale_workers<'a>(
    observations: &[Observation<'a>],
    stale_after: Duration,
    in_grace: bool,
) -> Vec<String> {
    if in_grace {
        return Vec::new();
    }
    observations
        .iter()
        .filter_map(|observation| match observation.age {
            None => Some(format!(
                "{}: no heartbeat row (worker never registered)",
                observation.worker_id
            )),
            Some(age) if age > stale_after => Some(format!(
                "{}: heartbeat is {}s old",
                observation.worker_id,
                age.as_secs()
            )),
            Some(_) => None,
        })
        .collect()
}

/// 観測がすべて新しいか（猶予を早く終わらせてよいか）。
pub fn all_fresh(observations: &[Observation<'_>], stale_after: Duration) -> bool {
    !observations.is_empty()
        && observations
            .iter()
            .all(|o| o.age.is_some_and(|age| age <= stale_after))
}

/// 自分のワーカーのハートビートの古さを DB から読む。
///
/// 古さは DB の `NOW()` との差で測る。アプリ側の時刻と比べると、コンテナと
/// DB の時計のずれがそのまま誤検知になる。
pub async fn observe(
    pool: &PgPool,
    workers: &[WatchedWorker],
) -> Result<Vec<(String, Option<Duration>)>, sqlx::Error> {
    let ids: Vec<String> = workers.iter().map(|w| w.worker_id.clone()).collect();
    let rows: Vec<(String, f64)> = sqlx::query_as(
        "SELECT id, EXTRACT(EPOCH FROM (NOW() - last_seen))::float8 \
         FROM apalis.workers WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;

    Ok(workers
        .iter()
        .map(|worker| {
            let age = rows
                .iter()
                .find(|(id, _)| id == &worker.worker_id)
                // 時計の逆転で負になった場合は 0 に丸める。
                .map(|(_, secs)| Duration::from_secs_f64(secs.max(0.0)));
            (worker.worker_id.clone(), age)
        })
        .collect())
}

/// ハートビート監視を回す。
///
/// 異常を見つけたら `Err` を返す。呼び出し元はプロセスを非ゼロ終了させ、
/// 復帰は restart policy に委ねる。停止要求中は何も異常と見なさない。
pub async fn watch_heartbeats(
    pool: PgPool,
    workers: Vec<WatchedWorker>,
    config: LivenessConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if workers.is_empty() {
        return Ok(());
    }

    let mut grace_until = Instant::now() + config.grace;

    loop {
        tokio::select! {
            () = tokio::time::sleep(config.poll_interval) => {}
            result = shutdown.changed() => {
                // 停止要求が来たら監視を終える。送信側が落ちた場合も同じ。
                if result.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
                continue;
            }
        }

        if *shutdown.borrow() {
            return Ok(());
        }

        let observed = match observe(&pool, &workers).await {
            Ok(observed) => observed,
            Err(error) => {
                // DB へ届かない間は判定できない。古いとは見なさず、戻ってから
                // 最初のハートビートが書かれるまで待つ。
                tracing::warn!(%error, "worker liveness: could not read heartbeats");
                grace_until = Instant::now() + config.grace;
                continue;
            }
        };

        let observations: Vec<Observation<'_>> = observed
            .iter()
            .map(|(id, age)| Observation {
                worker_id: id,
                age: *age,
            })
            .collect();

        let in_grace = Instant::now() < grace_until;
        if in_grace {
            if all_fresh(&observations, config.stale_after) {
                grace_until = Instant::now();
            }
            continue;
        }

        let stale = stale_workers(&observations, config.stale_after, false);
        if !stale.is_empty() {
            return Err(format!(
                "worker heartbeats went stale: {}",
                stale.join(", ")
            ));
        }
    }
}

/// 停止中のハートビート維持の設定。
#[derive(Clone, Debug)]
pub struct ShutdownHeartbeatConfig {
    pub queue: String,
    pub worker_id: String,
    pub heartbeat_interval: Duration,
    pub orphaned_duration: Duration,
}

impl ShutdownHeartbeatConfig {
    pub fn from_apalis_config(
        worker_id: impl Into<String>,
        config: &apalis_postgres::Config,
    ) -> Self {
        Self {
            queue: config.queue.to_string(),
            worker_id: worker_id.into(),
            heartbeat_interval: config.heartbeat_interval,
            orphaned_duration: config.orphaned_duration(),
        }
    }

    fn tick(&self) -> Duration {
        self.heartbeat_interval.max(Duration::from_millis(10))
    }

    /// 孤児回収より少なくとも 1 心拍分前に打ち切るための絶対上限。
    fn hard_budget(&self) -> Duration {
        self.orphaned_duration.saturating_sub(self.tick())
    }

    /// 失敗後に次の待機・再試行を諦める上限（`hard_budget` のさらに 1 間隔手前）。
    fn lease_budget(&self) -> Duration {
        self.orphaned_duration
            .saturating_sub(self.tick().saturating_mul(2))
    }

    /// 通常・再試行の心拍間隔。`missed_heartbeats == 2` 等で `hard_budget <= tick` の
    /// 場合も期限内に 1 回は試行できるよう `hard_budget / 2` で丸める。
    fn attempt_interval(&self) -> Duration {
        let tick = self.tick();
        let half_hard = self.hard_budget() / 2;
        if half_hard.is_zero() {
            tick
        } else {
            tick.min(half_hard)
        }
    }
}

#[derive(Debug, Default)]
struct HeartbeatOriginState {
    /// `Pending` をまたぐ進行中 `poll_ready` / `poll_close` の最初の入口時刻。
    /// `Event::HeartBeat` 消費時、`Poll::Ready` 返却時、または panic 時に `None` へ戻す。
    in_flight_since: Option<Instant>,
    /// 現在実行中の `poll_ready` / `poll_close` の入口時刻（同一 poll 内で複数回
    /// `Event::HeartBeat` が発火したときのフォールバック用）。
    current_poll_entered: Option<Instant>,
}

/// `ShutdownGateBackend` の poll 開始時刻と `HeartbeatTracker` の完了通知を結び付け、
/// DB の `last_seen` 以下であることが保証された単調時刻の下界を返す共有状態。
#[derive(Clone, Debug, Default)]
struct HeartbeatOrigin {
    state: Arc<Mutex<HeartbeatOriginState>>,
}

struct PollGuard<'a> {
    state: &'a Mutex<HeartbeatOriginState>,
    entered: Instant,
    completed: Option<bool>,
}

impl Drop for PollGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.current_poll_entered = None;
        match self.completed {
            Some(true) | None => state.in_flight_since = None,
            Some(false) => {
                state.in_flight_since.get_or_insert(self.entered);
            }
        }
    }
}

impl HeartbeatOrigin {
    /// `poll` の前後で入口時刻を記録・解放する。
    ///
    /// ロックは `poll()` 実行前に必ず解放するため、`poll()` 内で同期的に呼ばれる
    /// `take_heartbeat_origin`（`Event::HeartBeat`）とデッドロックしない。
    fn track_poll<T>(&self, poll: impl FnOnce() -> Poll<T>) -> Poll<T> {
        let entered = Instant::now();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.current_poll_entered = Some(entered);
            state.in_flight_since.get_or_insert(entered);
        }
        let mut guard = PollGuard {
            state: &self.state,
            entered,
            completed: None,
        };
        let result = poll();
        guard.completed = Some(result.is_ready());
        result
    }

    /// `Event::HeartBeat` 確認時に、その操作開始前の下界時刻を取り出して消費する。
    fn take_heartbeat_origin(&self) -> Instant {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .in_flight_since
            .take()
            .or(state.current_poll_entered)
            .unwrap_or_else(Instant::now)
    }
}

/// apalis 本体が完了させた最新のハートビート時刻を記録するハンドル。
///
/// `WorkerBuilder::on_event` に接続し、停止引き継ぎ時のリース起点として使う。
#[must_use = "connect HeartbeatTracker to WorkerBuilder::on_event so shutdown deadlines track pre-shutdown heartbeats"]
#[derive(Clone, Debug)]
pub struct HeartbeatTracker {
    last_heartbeat: watch::Sender<Option<Instant>>,
    origin: HeartbeatOrigin,
}

impl HeartbeatTracker {
    /// `Event::HeartBeat` を受けたときに操作開始前の下界時刻を記録する。
    pub fn record_event(&self, event: &Event) {
        if matches!(event, Event::HeartBeat) {
            self.record_heartbeat();
        }
    }

    /// ハートビート成功の確認で、操作開始前の下界時刻を記録する。
    pub fn record_heartbeat(&self) {
        let origin = self.origin.take_heartbeat_origin();
        self.last_heartbeat.send_modify(|current| {
            *current = Some(current.map_or(origin, |prev| prev.max(origin)));
        });
    }
}

/// 停止中のハートビートが孤児回収の猶予を越え続けたため、ワーカーを打ち切る。
#[derive(Debug, Clone)]
pub struct ShutdownHeartbeatError {
    pub queue: String,
    pub worker_id: String,
    pub consecutive_failures: u32,
    pub elapsed: Duration,
    pub last_error: Option<String>,
}

impl fmt::Display for ShutdownHeartbeatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.consecutive_failures == 0 {
            write!(
                f,
                "shutdown heartbeat lease for {} ({}) already expired after {}s without a fresh heartbeat; aborting worker before orphan recovery",
                self.queue,
                self.worker_id,
                self.elapsed.as_secs()
            )
        } else {
            write!(
                f,
                "shutdown heartbeat for {} ({}) failed {} times over {}s; aborting worker before orphan recovery",
                self.queue,
                self.worker_id,
                self.consecutive_failures,
                self.elapsed.as_secs()
            )
        }
    }
}

impl std::error::Error for ShutdownHeartbeatError {}

fn is_shutdown(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

/// apalis 1.5 の `CallAll` は停止中 `poll_ready` を呼ばないため、進行中の
/// `poll_ready` が終わってから VRT 側の停止中ハートビートへ引き継ぐためのラッパー。
pub struct ShutdownGateBackend<B> {
    inner: B,
    shutdown: watch::Receiver<bool>,
    ready_idle: watch::Sender<bool>,
    origin: HeartbeatOrigin,
}

impl<B: Backend> Backend for ShutdownGateBackend<B> {
    type Task = B::Task;
    type Error = B::Error;

    fn poll_ready(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        let result = self.origin.track_poll(|| self.inner.poll_ready(cx, worker));
        let idle = result.is_ready();
        self.ready_idle.send_if_modified(|current| {
            if *current != idle {
                *current = idle;
                true
            } else {
                false
            }
        });
        result
    }

    fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
        if is_shutdown(&self.shutdown) {
            return Poll::Pending;
        }
        self.inner.poll_next(cx, worker)
    }

    fn poll_close(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        self.origin.track_poll(|| self.inner.poll_close(cx, worker))
    }
}

impl<B: BackendConfig> BackendConfig for ShutdownGateBackend<B> {
    type Args = B::Args;
    type Id = B::Id;
    type Kind = B::Kind;
    type Config = B::Config;
    type Layer = B::Layer;

    fn config(&self) -> &Self::Config {
        self.inner.config()
    }

    fn middleware(&mut self, worker: &mut WorkerContext) -> Self::Layer {
        self.inner.middleware(worker)
    }
}

impl<B: WireFormatBackend> WireFormatBackend for ShutdownGateBackend<B> {
    type Codec = B::Codec;
    type Compact = B::Compact;

    fn codec(&self) -> &Self::Codec {
        self.inner.codec()
    }
}

/// バックエンドを停止ゲートで包み、心拍トラッカー・停止シグナル・停止中ハートビートの Future を返す。
pub fn wrap_with_shutdown_heartbeat<B>(
    backend: B,
    pool: PgPool,
    config: ShutdownHeartbeatConfig,
    shutdown: watch::Receiver<bool>,
) -> (
    ShutdownGateBackend<B>,
    HeartbeatTracker,
    impl Future<Output = Result<(), std::io::Error>> + Send + 'static,
    impl Future<Output = ShutdownHeartbeatError> + Send + 'static,
) {
    let (ready_idle_tx, ready_idle_rx) = watch::channel(true);
    let (last_hb_tx, last_hb_rx) = watch::channel(None);
    let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
    let origin = HeartbeatOrigin::default();
    let gate = ShutdownGateBackend {
        inner: backend,
        shutdown: shutdown.clone(),
        ready_idle: ready_idle_tx,
        origin: origin.clone(),
    };
    let tracker = HeartbeatTracker {
        last_heartbeat: last_hb_tx,
        origin,
    };
    let shutdown_signal = wait_for_quiesced_shutdown(
        shutdown,
        ready_idle_rx,
        last_hb_rx,
        quiesced_tx,
        config.clone(),
    );
    let heartbeat = maintain_shutdown_heartbeat(pool, config, quiesced_rx);
    (gate, tracker, shutdown_signal, heartbeat)
}

async fn wait_for_quiesced_shutdown(
    mut shutdown: watch::Receiver<bool>,
    mut ready_idle: watch::Receiver<bool>,
    last_heartbeat: watch::Receiver<Option<Instant>>,
    quiesced_tx: oneshot::Sender<Instant>,
    config: ShutdownHeartbeatConfig,
) -> Result<(), std::io::Error> {
    while !is_shutdown(&shutdown) {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
    let shutdown_started = Instant::now();
    let base_quiesce = config
        .heartbeat_interval
        .clamp(Duration::from_millis(50), Duration::from_secs(15));
    let initial_anchor = (*last_heartbeat.borrow()).unwrap_or(shutdown_started);
    let initial_remaining =
        (initial_anchor + config.hard_budget()).saturating_duration_since(shutdown_started);
    let quiesce_budget = base_quiesce.min(initial_remaining / 2);

    if !*ready_idle.borrow() {
        let timed_out = if quiesce_budget.is_zero() {
            true
        } else {
            tokio::time::timeout(quiesce_budget, ready_idle.wait_for(|idle| *idle))
                .await
                .is_err()
        };
        if timed_out {
            tracing::warn!(
                queue = %config.queue,
                worker = %config.worker_id,
                timeout_ms = quiesce_budget.as_millis() as u64,
                "shutdown: poll_ready did not become idle before deadline budget; proceeding"
            );
        }
    }
    // 静止待ち中に進行中の HeartBeat が完了していればその最新時刻を使う。
    let lease_start = (*last_heartbeat.borrow()).unwrap_or(shutdown_started);
    let _ = quiesced_tx.send(lease_start);
    Ok(())
}

async fn maintain_shutdown_heartbeat(
    pool: PgPool,
    config: ShutdownHeartbeatConfig,
    quiesced_rx: oneshot::Receiver<Instant>,
) -> ShutdownHeartbeatError {
    let worker_id = config.worker_id.clone();
    let queue = config.queue.clone();
    maintain_shutdown_heartbeat_after_quiesce(config, quiesced_rx, move || {
        let pool = pool.clone();
        let worker_id = worker_id.clone();
        let queue = queue.clone();
        async move { touch_worker_heartbeat(&pool, &worker_id, &queue).await }
    })
    .await
}

async fn maintain_shutdown_heartbeat_after_quiesce<F, Fut>(
    config: ShutdownHeartbeatConfig,
    quiesced_rx: oneshot::Receiver<Instant>,
    touch: F,
) -> ShutdownHeartbeatError
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<u64, sqlx::Error>>,
{
    let Ok(last_ok) = quiesced_rx.await else {
        std::future::pending::<()>().await;
        unreachable!()
    };
    maintain_shutdown_heartbeat_loop(&config, last_ok, touch).await
}

async fn touch_worker_heartbeat(
    pool: &PgPool,
    worker_id: &str,
    queue: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE apalis.workers SET last_seen = NOW() WHERE id = $1 AND worker_type = $2",
    )
    .bind(worker_id)
    .bind(queue)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

async fn maintain_shutdown_heartbeat_loop<F, Fut>(
    config: &ShutdownHeartbeatConfig,
    mut last_ok: Instant,
    mut touch: F,
) -> ShutdownHeartbeatError
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<u64, sqlx::Error>>,
{
    let interval = config.attempt_interval();
    let hard_budget = config.hard_budget();
    let lease_budget = config.lease_budget();
    let mut next_attempt_at = last_ok + interval;
    let mut consecutive_failures = 0u32;

    // `try_join!` が `c.stop()` を呼んだ直後の同一 poll で即終了・即書き込みせず、
    // 次の poll で `biased; select!` がアイドルワーカーの `poll_close` を先に完走できるようにする。
    tokio::task::yield_now().await;

    loop {
        let hard_deadline = last_ok + hard_budget;
        let lease_deadline = last_ok + lease_budget;

        let now = Instant::now();
        if now >= hard_deadline {
            let elapsed = now.saturating_duration_since(last_ok);
            tracing::error!(
                queue = %config.queue,
                worker = %config.worker_id,
                consecutive_failures,
                elapsed_secs = elapsed.as_secs(),
                "shutdown heartbeat lease already expired; aborting worker"
            );
            return ShutdownHeartbeatError {
                queue: config.queue.clone(),
                worker_id: config.worker_id.clone(),
                consecutive_failures,
                elapsed,
                last_error: None,
            };
        }

        if next_attempt_at > now {
            tokio::time::sleep_until(next_attempt_at.min(hard_deadline)).await;
        }

        let attempt_started = Instant::now();
        let remaining = hard_deadline.saturating_duration_since(attempt_started);
        if remaining.is_zero() {
            let elapsed = attempt_started.saturating_duration_since(last_ok);
            tracing::error!(
                queue = %config.queue,
                worker = %config.worker_id,
                consecutive_failures,
                elapsed_secs = elapsed.as_secs(),
                "shutdown heartbeat lease reached hard deadline; aborting worker"
            );
            return ShutdownHeartbeatError {
                queue: config.queue.clone(),
                worker_id: config.worker_id.clone(),
                consecutive_failures,
                elapsed,
                last_error: None,
            };
        }

        let query_timeout = interval.min(remaining);
        let failed = match tokio::time::timeout(query_timeout, touch()).await {
            Ok(Ok(rows)) => {
                if rows == 0 {
                    tracing::debug!(
                        queue = %config.queue,
                        worker = %config.worker_id,
                        "shutdown heartbeat: worker row not found"
                    );
                }
                last_ok = attempt_started;
                next_attempt_at = last_ok + interval;
                consecutive_failures = 0;
                None
            }
            Ok(Err(err)) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let message = err.to_string();
                tracing::warn!(
                    queue = %config.queue,
                    worker = %config.worker_id,
                    consecutive_failures,
                    elapsed_secs = Instant::now()
                        .saturating_duration_since(last_ok)
                        .as_secs(),
                    %err,
                    "shutdown heartbeat failed"
                );
                Some(message)
            }
            Err(_) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let message = format!("timed out after {}ms", query_timeout.as_millis());
                tracing::warn!(
                    queue = %config.queue,
                    worker = %config.worker_id,
                    consecutive_failures,
                    elapsed_secs = Instant::now()
                        .saturating_duration_since(last_ok)
                        .as_secs(),
                    timeout_ms = query_timeout.as_millis() as u64,
                    "shutdown heartbeat failed"
                );
                Some(message)
            }
        };

        if let Some(message) = failed {
            let now = Instant::now();
            if now >= lease_deadline {
                let elapsed = now.saturating_duration_since(last_ok);
                tracing::error!(
                    queue = %config.queue,
                    worker = %config.worker_id,
                    consecutive_failures,
                    elapsed_secs = elapsed.as_secs(),
                    "shutdown heartbeat lease expired; aborting worker"
                );
                return ShutdownHeartbeatError {
                    queue: config.queue.clone(),
                    worker_id: config.worker_id.clone(),
                    consecutive_failures,
                    elapsed,
                    last_error: Some(message),
                };
            }
            next_attempt_at = now + interval;
        }
    }
}

/// キューの異常の種類（`/v1/health/queues` の `alerts`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueAlert {
    /// 生きている消費者が 1 台もいない。
    NoLiveWorkers,
    /// 最古の待ちジョブが閾値を超えて待っている。
    OldestWaitExceeded,
    /// 直近の窓で起動を繰り返し、その間に死んだワーカーがいる。
    RestartLoop,
}

/// 再起動ループと判定する既定の窓。
pub const DEFAULT_RESTART_WINDOW: Duration = Duration::from_secs(600);
/// 窓内の起動回数がこれ以上なら再起動ループを疑う。
pub const DEFAULT_RESTART_LOOP_THRESHOLD: i64 = 3;

/// [`queue_health_with_config`] の判定設定。
#[derive(Clone, Debug)]
pub struct QueueHealthConfig {
    pub stale_after: Duration,
    pub oldest_wait_alert_after: Duration,
    pub restart_window: Duration,
    pub restart_loop_threshold: i64,
}

impl QueueHealthConfig {
    pub fn new(stale_after: Duration, oldest_wait_alert_after: Duration) -> Self {
        Self {
            stale_after,
            oldest_wait_alert_after,
            restart_window: DEFAULT_RESTART_WINDOW,
            restart_loop_threshold: DEFAULT_RESTART_LOOP_THRESHOLD,
        }
    }
}

/// 監視向けに外へ出すキュー 1 本の状態。
#[derive(Clone, Debug, PartialEq)]
pub struct QueueHealth {
    pub queue: String,
    /// 直近 [`LivenessConfig::stale_after`] 以内にハートビートを打ったワーカー数。
    ///
    /// `apalis.workers` の行は消えないので、単純な行数はいつまでも増える。
    /// 「いま動いている数」を出すにはこの絞り込みが要る。
    pub live_workers: i64,
    /// 最新ハートビートの古さ。行が 1 つも無ければ `None`。
    pub newest_heartbeat_age: Option<Duration>,
    /// 取得を待っているジョブ数（孤児回収で `Pending` に戻ったものと、
    /// 再試行待ちの `Failed` を含む）。
    pub waiting_jobs: i64,
    /// その最古の待ち時間。待ちが無ければ `None`。
    pub oldest_wait: Option<Duration>,
    /// 実行中（`Running`）のジョブ数。
    pub running_jobs: i64,
    /// 直近の窓（既定 10 分）に起動したワーカー数。
    pub recent_worker_starts: i64,
    pub alerts: Vec<QueueAlert>,
}

/// 集計値からアラートを選ぶ純関数。
///
/// 再起動ループは「窓内の起動回数が閾値以上」かつ「窓内に起動して既に死んだ行がある、
/// または起動回数が生存数 + 1 を超える」ときだけ立てる。正常な複数 replica の
/// 同時起動（3 台起動で生存 3・起動 3）は誤検知しない。
pub fn queue_alerts(
    config: &QueueHealthConfig,
    live_workers: i64,
    oldest_wait: Option<Duration>,
    recent_worker_starts: i64,
    recent_dead_workers: i64,
) -> Vec<QueueAlert> {
    let mut alerts = Vec::new();
    if live_workers == 0 {
        alerts.push(QueueAlert::NoLiveWorkers);
    }
    if oldest_wait.is_some_and(|wait| wait > config.oldest_wait_alert_after) {
        alerts.push(QueueAlert::OldestWaitExceeded);
    }
    if recent_worker_starts >= config.restart_loop_threshold
        && (recent_dead_workers > 0 || recent_worker_starts > live_workers + 1)
    {
        alerts.push(QueueAlert::RestartLoop);
    }
    alerts
}

/// キューごとの状態を読む（既定の判定設定）。
pub async fn queue_health(
    pool: &PgPool,
    stale_after: Duration,
) -> Result<Vec<QueueHealth>, sqlx::Error> {
    queue_health_with_config(
        pool,
        &QueueHealthConfig::new(
            stale_after,
            Duration::from_secs(common::settings::DEFAULT_QUEUE_ALERT_OLDEST_WAIT_SECS),
        ),
        &[],
    )
    .await
}

/// キューごとの状態とアラートを読む。
///
/// `expected_queues` に渡したキューは、ワーカーもジョブも 1 件も無くても
/// `live_workers = 0`（`no_live_workers`）として返す。runner が一度も起動していない
/// 初期状態を「行が無いので表示されない」で見逃さないため。
///
/// 詰まりへの対処はこの値を見る人と外形監視に任せる。滞留は「ワーカーが詰まって
/// いる」場合と「単に混んでいる」場合を区別できず、混雑を障害と誤認して
/// 再起動すると、孤児の再投入で `attempts` を消費して事態を悪化させる。
pub async fn queue_health_with_config(
    pool: &PgPool,
    config: &QueueHealthConfig,
    expected_queues: &[&str],
) -> Result<Vec<QueueHealth>, sqlx::Error> {
    let stale_secs = config.stale_after.as_secs_f64();
    let window_secs = config.restart_window.as_secs_f64();

    // (queue, live, newest age, recent starts, recent dead)
    type WorkerRow = (String, i64, Option<f64>, i64, i64);
    let workers: Vec<WorkerRow> = sqlx::query_as(
        "SELECT worker_type, \
                count(*) FILTER (WHERE EXTRACT(EPOCH FROM (NOW() - last_seen)) <= $1), \
                EXTRACT(EPOCH FROM (NOW() - max(last_seen)))::float8, \
                count(*) FILTER (WHERE EXTRACT(EPOCH FROM (NOW() - started_at)) <= $2), \
                count(*) FILTER (WHERE EXTRACT(EPOCH FROM (NOW() - started_at)) <= $2 \
                                   AND EXTRACT(EPOCH FROM (NOW() - last_seen)) > $1) \
         FROM apalis.workers GROUP BY worker_type",
    )
    .bind(stale_secs)
    .bind(window_secs)
    .fetch_all(pool)
    .await?;

    // (queue, waiting, oldest wait, running)
    type JobRow = (String, i64, Option<f64>, i64);
    let jobs: Vec<JobRow> = sqlx::query_as(
        "SELECT job_type, \
                count(*) FILTER (WHERE (status = 'Pending' \
                                        OR (status = 'Failed' AND attempts < max_attempts)) \
                                   AND run_at <= NOW()), \
                EXTRACT(EPOCH FROM (NOW() - min(run_at) FILTER (WHERE (status = 'Pending' \
                                        OR (status = 'Failed' AND attempts < max_attempts)) \
                                   AND run_at <= NOW())))::float8, \
                count(*) FILTER (WHERE status = 'Running') \
         FROM apalis.jobs \
         WHERE status IN ('Pending', 'Failed', 'Running') \
         GROUP BY job_type",
    )
    .fetch_all(pool)
    .await?;

    let mut queues: Vec<String> = workers.iter().map(|row| row.0.clone()).collect();
    for name in jobs
        .iter()
        .map(|row| row.0.as_str())
        .chain(expected_queues.iter().copied())
    {
        if !queues.iter().any(|queue| queue == name) {
            queues.push(name.to_string());
        }
    }
    queues.sort();

    let age = |secs: Option<f64>| secs.map(|secs| Duration::from_secs_f64(secs.max(0.0)));

    Ok(queues
        .into_iter()
        .map(|queue| {
            let worker = workers.iter().find(|row| row.0 == queue);
            let job = jobs.iter().find(|row| row.0 == queue);
            let live_workers = worker.map_or(0, |row| row.1);
            let recent_worker_starts = worker.map_or(0, |row| row.3);
            let recent_dead = worker.map_or(0, |row| row.4);
            let waiting_jobs = job.map_or(0, |row| row.1);
            let oldest_wait = if waiting_jobs > 0 {
                age(job.and_then(|row| row.2))
            } else {
                None
            };
            QueueHealth {
                alerts: queue_alerts(
                    config,
                    live_workers,
                    oldest_wait,
                    recent_worker_starts,
                    recent_dead,
                ),
                live_workers,
                newest_heartbeat_age: age(worker.and_then(|row| row.2)),
                waiting_jobs,
                oldest_wait,
                running_jobs: job.map_or(0, |row| row.3),
                recent_worker_starts,
                queue,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Waker;

    use super::*;

    fn observation<'a>(id: &'a str, age_secs: Option<u64>) -> Observation<'a> {
        Observation {
            worker_id: id,
            age: age_secs.map(Duration::from_secs),
        }
    }

    /// 猶予中は、古くても行が無くても異常にしない。
    /// 起動直後とDB復旧直後はどちらもこの形になる。
    #[test]
    fn grace_suppresses_every_finding() {
        let observations = [
            observation("compare-1", Some(9_999)),
            observation("status-1", None),
        ];
        assert!(stale_workers(&observations, DEFAULT_STALE_AFTER, true).is_empty());
    }

    /// 閾値の境界そのものは異常にしない。境界を明確に跨いだときだけ異常。
    #[test]
    fn staleness_is_decided_strictly_past_the_threshold() {
        let stale_after = Duration::from_secs(180);
        for age in [0, 30, 179, 180] {
            let observations = [observation("compare-1", Some(age))];
            assert!(
                stale_workers(&observations, stale_after, false).is_empty(),
                "{age}s must be treated as alive"
            );
        }
        for age in [181, 600, 86_400] {
            let observations = [observation("compare-1", Some(age))];
            assert_eq!(
                stale_workers(&observations, stale_after, false).len(),
                1,
                "{age}s must be treated as stale"
            );
        }
    }

    /// 3 本のうち 1 本でも古ければ異常。残り 2 本が健全でも見逃さない。
    #[test]
    fn one_stale_worker_among_healthy_ones_is_reported() {
        let observations = [
            observation("compare-1", Some(10)),
            observation("status-1", Some(600)),
            observation("webhook-1", Some(20)),
        ];
        let stale = stale_workers(&observations, DEFAULT_STALE_AFTER, false);
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("status-1"), "{stale:?}");
    }

    /// 猶予を過ぎても行が現れないのは異常として扱う。
    #[test]
    fn a_missing_row_past_the_grace_is_reported() {
        let observations = [observation("compare-1", None)];
        let stale = stale_workers(&observations, DEFAULT_STALE_AFTER, false);
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("never registered"), "{stale:?}");
    }

    /// 全部が新しいときだけ猶予を早く切り上げてよい。
    #[test]
    fn all_fresh_requires_every_worker_to_have_a_recent_row() {
        let stale_after = Duration::from_secs(180);
        assert!(all_fresh(
            &[observation("a", Some(10)), observation("b", Some(20))],
            stale_after
        ));
        assert!(!all_fresh(
            &[observation("a", Some(10)), observation("b", None)],
            stale_after
        ));
        assert!(!all_fresh(
            &[observation("a", Some(10)), observation("b", Some(600))],
            stale_after
        ));
        // 監視対象が無い状態を「全部新しい」と誤解しない。
        assert!(!all_fresh(&[], stale_after));
    }

    fn alert_config() -> QueueHealthConfig {
        QueueHealthConfig::new(Duration::from_secs(180), Duration::from_secs(300))
    }

    /// 消費者 0 台と待ち時間の超過は、それぞれ独立に立つ。
    #[test]
    fn no_live_workers_and_oldest_wait_are_reported_independently() {
        let config = alert_config();
        assert_eq!(
            queue_alerts(&config, 0, None, 0, 0),
            vec![QueueAlert::NoLiveWorkers]
        );
        assert!(queue_alerts(&config, 1, Some(Duration::from_secs(300)), 1, 0).is_empty());
        assert_eq!(
            queue_alerts(&config, 1, Some(Duration::from_secs(301)), 1, 0),
            vec![QueueAlert::OldestWaitExceeded]
        );
    }

    /// 正常な複数 replica の同時起動は再起動ループと見なさない。
    #[test]
    fn simultaneous_replica_starts_are_not_a_restart_loop() {
        let config = alert_config();
        assert!(queue_alerts(&config, 3, None, 3, 0).is_empty());
        assert!(queue_alerts(&config, 2, None, 3, 0).is_empty());
    }

    /// 窓内に起動を繰り返し、死んだ行があるか生存数を大きく超えたら再起動ループ。
    #[test]
    fn repeated_starts_with_dead_workers_are_a_restart_loop() {
        let config = alert_config();
        assert_eq!(
            queue_alerts(&config, 1, None, 3, 2),
            vec![QueueAlert::RestartLoop]
        );
        assert_eq!(
            queue_alerts(&config, 1, None, 3, 0),
            vec![QueueAlert::RestartLoop]
        );
        // 起動回数が閾値未満なら、死んだ行があってもループとは言えない。
        assert!(queue_alerts(&config, 1, None, 2, 1).is_empty());
    }

    /// 閾値は環境変数で上書きできる。検証付きの入口では不正値を拒否する。
    #[test]
    fn stale_threshold_comes_from_the_environment() {
        assert_eq!(LivenessConfig::default().stale_after, DEFAULT_STALE_AFTER);

        // SAFETY: テスト内でのみ環境変数を触る。
        unsafe {
            std::env::set_var("WORKER_HEARTBEAT_STALE_SECS", "600");
        }
        assert_eq!(
            LivenessConfig::try_from_env().unwrap().stale_after,
            Duration::from_secs(600)
        );

        // 下限は apalis のハートビート間隔（30 秒）の 2 倍。1〜59 は健全なワーカーを
        // 古いと誤判定してクラッシュループになるので拒否する。
        unsafe {
            std::env::set_var("WORKER_HEARTBEAT_STALE_SECS", "60");
        }
        assert_eq!(
            LivenessConfig::try_from_env().unwrap().stale_after,
            Duration::from_secs(MIN_STALE_AFTER_SECS)
        );

        for invalid in [
            "0",
            "-1",
            "1",
            "29",
            "59",
            "180s",
            "3m",
            "",
            "18446744073709551616",
        ] {
            unsafe {
                std::env::set_var("WORKER_HEARTBEAT_STALE_SECS", invalid);
            }
            let error = LivenessConfig::try_from_env().unwrap_err();
            assert!(
                error.to_string().contains(invalid),
                "`{invalid}` must be reported: {error}"
            );
        }
        unsafe {
            std::env::remove_var("WORKER_HEARTBEAT_STALE_SECS");
        }
        assert_eq!(
            LivenessConfig::try_from_env().unwrap().stale_after,
            DEFAULT_STALE_AFTER
        );
    }

    struct MockBackendState {
        blocked: AtomicBool,
        waker: Mutex<Option<Waker>>,
        next_calls: AtomicUsize,
    }

    struct MockBackend {
        state: Arc<MockBackendState>,
    }

    impl MockBackend {
        fn new(blocked: bool) -> (Self, Arc<MockBackendState>) {
            let state = Arc::new(MockBackendState {
                blocked: AtomicBool::new(blocked),
                waker: Mutex::new(None),
                next_calls: AtomicUsize::new(0),
            });
            (
                Self {
                    state: state.clone(),
                },
                state,
            )
        }
    }

    impl Backend for MockBackend {
        type Task = ();
        type Error = std::io::Error;

        fn poll_ready(
            &mut self,
            cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            if self.state.blocked.load(Ordering::SeqCst) {
                *self.state.waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_next(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Option<Result<(), Self::Error>>> {
            self.state.next_calls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Some(Ok(())))
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// `poll_ready` のたびに apalis の `Event::HeartBeat` を発火するバックエンド。
    struct HeartbeatBackend;

    impl Backend for HeartbeatBackend {
        type Task = apalis_core::task::Task<()>;
        type Error = std::io::Error;

        fn poll_ready(
            &mut self,
            cx: &mut Context<'_>,
            worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            worker.heartbeat(cx);
            Poll::Ready(Ok(()))
        }

        fn poll_next(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl BackendConfig for HeartbeatBackend {
        type Args = ();
        type Id = ();
        type Kind = apalis_core::backend::finalize::Ephemeral;
        type Config = ();
        type Layer = ();

        fn config(&self) -> &Self::Config {
            &()
        }

        fn middleware(&mut self, _worker: &mut WorkerContext) -> Self::Layer {}
    }

    /// 最初の `poll_ready` で `Pending` のまま止まり（`BEGIN` で `last_seen` が
    /// 確定した状態を模擬）、外部トリガー後に `Event::HeartBeat` と `Ready(Ok)` を返す。
    struct DelayedHeartbeatBackend {
        state: Arc<DelayedHeartbeatState>,
    }

    struct DelayedHeartbeatState {
        pending: AtomicBool,
        completed: AtomicBool,
        waker: Mutex<Option<Waker>>,
        entered: watch::Sender<Option<Instant>>,
    }

    impl DelayedHeartbeatBackend {
        fn new() -> (
            Self,
            Arc<DelayedHeartbeatState>,
            watch::Receiver<Option<Instant>>,
        ) {
            let (entered_tx, entered_rx) = watch::channel(None);
            let state = Arc::new(DelayedHeartbeatState {
                pending: AtomicBool::new(true),
                completed: AtomicBool::new(false),
                waker: Mutex::new(None),
                entered: entered_tx,
            });
            (
                Self {
                    state: state.clone(),
                },
                state,
                entered_rx,
            )
        }
    }

    impl DelayedHeartbeatState {
        fn release(&self) {
            self.pending.store(false, Ordering::SeqCst);
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    impl Backend for DelayedHeartbeatBackend {
        type Task = apalis_core::task::Task<()>;
        type Error = std::io::Error;

        fn poll_ready(
            &mut self,
            cx: &mut Context<'_>,
            worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            if self.state.pending.load(Ordering::SeqCst) {
                self.state.entered.send_if_modified(|entered| {
                    if entered.is_none() {
                        *entered = Some(Instant::now());
                        true
                    } else {
                        false
                    }
                });
                *self.state.waker.lock().unwrap() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            if !self.state.completed.swap(true, Ordering::SeqCst) {
                worker.heartbeat(cx);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_next(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl BackendConfig for DelayedHeartbeatBackend {
        type Args = ();
        type Id = ();
        type Kind = apalis_core::backend::finalize::Ephemeral;
        type Config = ();
        type Layer = ();

        fn config(&self) -> &Self::Config {
            &()
        }

        fn middleware(&mut self, _worker: &mut WorkerContext) -> Self::Layer {}
    }

    #[derive(Clone, Copy)]
    struct PollAction {
        heartbeat: bool,
        pending: bool,
    }

    fn action(heartbeat: bool, pending: bool) -> PollAction {
        PollAction { heartbeat, pending }
    }

    struct ScriptedBackend {
        ready: std::collections::VecDeque<PollAction>,
        close: PollAction,
        /// `WorkerBuilder::on_event` で接続する代わりに、発火と同時に記録する。
        tracker: HeartbeatTracker,
    }

    impl ScriptedBackend {
        fn new(
            ready: impl IntoIterator<Item = PollAction>,
            close: PollAction,
            tracker: HeartbeatTracker,
        ) -> Self {
            Self {
                ready: ready.into_iter().collect(),
                close,
                tracker,
            }
        }

        fn next_action(actions: &mut std::collections::VecDeque<PollAction>) -> PollAction {
            actions.pop_front().unwrap_or_else(|| action(false, false))
        }

        fn emit_heartbeat(&self, cx: &mut Context<'_>, worker: &WorkerContext) {
            worker.heartbeat(cx);
            self.tracker.record_event(&Event::HeartBeat);
        }
    }

    impl Backend for ScriptedBackend {
        type Task = apalis_core::task::Task<()>;
        type Error = std::io::Error;

        fn poll_ready(
            &mut self,
            cx: &mut Context<'_>,
            worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            let action = Self::next_action(&mut self.ready);
            if action.heartbeat {
                self.emit_heartbeat(cx, worker);
            }
            if action.pending {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_next(
            &mut self,
            _cx: &mut Context<'_>,
            _worker: &WorkerContext,
        ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            cx: &mut Context<'_>,
            worker: &WorkerContext,
        ) -> Poll<Result<(), Self::Error>> {
            if self.close.heartbeat {
                self.emit_heartbeat(cx, worker);
            }
            if self.close.pending {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }

    fn lazy_pool() -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/vrt")
            .expect("lazy pool")
    }

    fn shutdown_config(
        heartbeat_interval: Duration,
        orphaned_duration: Duration,
    ) -> ShutdownHeartbeatConfig {
        ShutdownHeartbeatConfig {
            queue: "test_queue".into(),
            worker_id: "test-worker".into(),
            heartbeat_interval,
            orphaned_duration,
        }
    }

    fn production_config() -> ShutdownHeartbeatConfig {
        shutdown_config(Duration::from_secs(30), Duration::from_secs(300))
    }

    fn shutdown_channels(
        ready_idle: bool,
    ) -> (
        watch::Sender<bool>,
        watch::Receiver<bool>,
        HeartbeatTracker,
        watch::Receiver<Option<Instant>>,
    ) {
        let (ready_tx, ready_rx) = watch::channel(ready_idle);
        let (last_hb_tx, last_hb_rx) = watch::channel(None);
        let tracker = HeartbeatTracker {
            last_heartbeat: last_hb_tx,
            origin: HeartbeatOrigin::default(),
        };
        (ready_tx, ready_rx, tracker, last_hb_rx)
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_gate_waits_for_in_flight_poll_ready_and_blocks_poll_next() {
        let (backend, state) = MockBackend::new(true);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let config = production_config();
        let (mut gate, _tracker, shutdown_signal, _heartbeat) =
            wrap_with_shutdown_heartbeat(backend, lazy_pool(), config, shutdown_rx);
        tokio::pin!(shutdown_signal);
        let worker = WorkerContext::new("test-worker");
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        shutdown_tx.send(true).expect("send shutdown");
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut shutdown_signal)
                .await
                .is_err(),
            "shutdown must wait for the in-flight poll_ready"
        );
        assert!(gate.poll_next(&mut cx, &worker).is_pending());
        assert_eq!(
            state.next_calls.load(Ordering::SeqCst),
            0,
            "poll_next must not start a fetch after shutdown"
        );

        state.blocked.store(false, Ordering::SeqCst);
        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        let result = tokio::time::timeout(Duration::from_secs(30), &mut shutdown_signal)
            .await
            .expect("shutdown resolves once poll_ready is idle");
        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_gate_proceeds_when_poll_ready_stays_wedged() {
        let (backend, _state) = MockBackend::new(true);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let config = shutdown_config(Duration::from_millis(50), Duration::from_millis(500));
        let (mut gate, _tracker, shutdown_signal, _heartbeat) =
            wrap_with_shutdown_heartbeat(backend, lazy_pool(), config, shutdown_rx);
        tokio::pin!(shutdown_signal);
        let worker = WorkerContext::new("test-worker");
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        shutdown_tx.send(true).expect("send shutdown");
        let result = tokio::time::timeout(Duration::from_secs(1), &mut shutdown_signal)
            .await
            .expect("shutdown must not deadlock on a wedged poll_ready");
        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_before_orphan_timeout_when_pre_shutdown_heartbeat_is_stale_and_touch_hangs()
     {
        let config = production_config();

        // A: poll_ready はアイドルだが最後の心拍が 250 秒前（State::Fetch 等で詰まった状態）。
        let start = Instant::now();
        let (_ready_tx, ready_rx, tracker, hb_rx) = shutdown_channels(true);
        tracker.record_event(&Event::HeartBeat);
        tokio::time::advance(Duration::from_secs(250)).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let signal =
            wait_for_quiesced_shutdown(shutdown_rx, ready_rx, hb_rx, quiesced_tx, config.clone());
        tokio::pin!(signal);
        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(30), &mut signal)
            .await
            .expect("idle shutdown resolves without waiting")
            .expect("shutdown signal");
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), quiesced_rx, || {
                std::future::pending::<Result<u64, sqlx::Error>>()
            });
        let error = tokio::time::timeout(Duration::from_secs(400), heartbeat)
            .await
            .expect("a hanging heartbeat must abort before orphan timeout");
        assert_eq!(error.elapsed, Duration::from_secs(270));
        assert!(error.elapsed < config.orphaned_duration);
        assert!(
            error
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("timed out"))
        );
        assert_eq!(start.elapsed(), Duration::from_secs(270));

        // B: poll_ready もハング（State::HeartBeat 等）。静止待ちを残り時間の半分に抑える。
        let start = Instant::now();
        let (_ready_tx, ready_rx, tracker, hb_rx) = shutdown_channels(false);
        tracker.record_event(&Event::HeartBeat);
        tokio::time::advance(Duration::from_secs(250)).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let signal =
            wait_for_quiesced_shutdown(shutdown_rx, ready_rx, hb_rx, quiesced_tx, config.clone());
        tokio::pin!(signal);
        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(30), &mut signal)
            .await
            .expect("quiesce budget bounds the wait")
            .expect("shutdown signal");
        assert_eq!(
            Instant::now().duration_since(start),
            Duration::from_secs(260)
        );
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), quiesced_rx, || {
                std::future::pending::<Result<u64, sqlx::Error>>()
            });
        let error = tokio::time::timeout(Duration::from_secs(400), heartbeat)
            .await
            .expect("a hanging heartbeat must abort before orphan timeout");
        assert_eq!(error.elapsed, Duration::from_secs(270));
        assert!(error.elapsed < config.orphaned_duration);
        assert_eq!(
            Instant::now().duration_since(start),
            Duration::from_secs(270)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_immediately_when_hard_deadline_already_elapsed() {
        let config = production_config();
        let start = Instant::now();
        let (_ready_tx, ready_rx, tracker, hb_rx) = shutdown_channels(false);
        tracker.record_event(&Event::HeartBeat);
        tokio::time::advance(Duration::from_secs(280)).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let signal =
            wait_for_quiesced_shutdown(shutdown_rx, ready_rx, hb_rx, quiesced_tx, config.clone());
        tokio::pin!(signal);
        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(30), &mut signal)
            .await
            .expect("shutdown resolves immediately when the hard deadline elapsed")
            .expect("shutdown signal");
        assert_eq!(
            Instant::now().duration_since(start),
            Duration::from_secs(280)
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_touch = calls.clone();
        let touch = move || {
            calls_for_touch.fetch_add(1, Ordering::SeqCst);
            async { Ok::<u64, sqlx::Error>(1) }
        };
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), quiesced_rx, touch);
        let error = tokio::time::timeout(Duration::from_secs(1), heartbeat)
            .await
            .expect("expired lease aborts immediately");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(error.consecutive_failures, 0);
        assert_eq!(error.elapsed, Duration::from_secs(280));
        assert!(error.elapsed < config.orphaned_duration);
        assert!(error.last_error.is_none());
        let message = error.to_string();
        assert!(message.contains("already expired"), "{message}");
        assert!(!message.contains("failed 0 times"), "{message}");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_recovers_when_stale_heartbeat_succeeds_before_hard_deadline() {
        let config = production_config();
        let start = Instant::now();
        let (_ready_tx, ready_rx, tracker, hb_rx) = shutdown_channels(true);
        tracker.record_event(&Event::HeartBeat);
        tokio::time::advance(Duration::from_secs(250)).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let signal =
            wait_for_quiesced_shutdown(shutdown_rx, ready_rx, hb_rx, quiesced_tx, config.clone());
        tokio::pin!(signal);
        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(30), &mut signal)
            .await
            .expect("shutdown resolves")
            .expect("shutdown signal");
        let calls = Arc::new(AtomicUsize::new(0));
        let started_at = Arc::new(Mutex::new(Vec::new()));
        let touch = {
            let calls = calls.clone();
            let started_at = started_at.clone();
            move || {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                started_at.lock().unwrap().push(Instant::now());
                async move {
                    if index == 0 {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    Ok::<u64, sqlx::Error>(1)
                }
            }
        };
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), quiesced_rx, touch);
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(Duration::from_secs(395), &mut heartbeat)
                .await
                .is_err(),
            "a successful touch before the deadline must keep the worker alive"
        );
        let started_at = started_at.lock().unwrap();
        assert_eq!(
            started_at[0].duration_since(start),
            Duration::from_secs(250),
            "the first touch must run immediately without an initial sleep"
        );
        assert!(started_at.len() >= 5);
        assert_eq!(calls.load(Ordering::SeqCst), started_at.len());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_quiesce_uses_heartbeat_committed_during_quiesce() {
        let config = production_config();
        let (ready_tx, ready_rx, tracker, hb_rx) = shutdown_channels(false);
        tracker.record_event(&Event::HeartBeat);
        tokio::time::advance(Duration::from_secs(250)).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let signal = tokio::spawn(wait_for_quiesced_shutdown(
            shutdown_rx,
            ready_rx,
            hb_rx,
            quiesced_tx,
            config.clone(),
        ));
        shutdown_tx.send(true).expect("send shutdown");
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(3)).await;
        let committed_at = Instant::now();
        tracker.record_event(&Event::HeartBeat);
        ready_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(30), signal)
            .await
            .expect("shutdown resolves after poll_ready becomes idle")
            .expect("join shutdown signal")
            .expect("shutdown signal");
        let lease_start = quiesced_rx.await.expect("quiesced lease start");
        assert_eq!(
            lease_start, committed_at,
            "lease must start at the heartbeat committed during quiesce"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_heartbeat_does_nothing_before_shutdown_and_after_drop() {
        let config = production_config();

        let (backend, _state) = MockBackend::new(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_gate, _tracker, shutdown_signal, _heartbeat) =
            wrap_with_shutdown_heartbeat(backend, lazy_pool(), config.clone(), shutdown_rx);
        tokio::pin!(shutdown_signal);
        assert!(
            tokio::time::timeout(config.heartbeat_interval * 3, &mut shutdown_signal)
                .await
                .is_err(),
            "shutdown signal must stay pending before shutdown"
        );
        drop(shutdown_tx);

        let calls = Arc::new(AtomicUsize::new(0));
        let touch = |calls: Arc<AtomicUsize>| {
            move || {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(1u64)
                }
            }
        };
        let (_quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(
            config.clone(),
            quiesced_rx,
            touch(calls.clone()),
        );
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(config.heartbeat_interval * 3, &mut heartbeat)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        drop(quiesced_tx);
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(
            config.clone(),
            quiesced_rx,
            touch(calls.clone()),
        );
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(config.heartbeat_interval * 3, &mut heartbeat)
                .await
                .is_err(),
            "a dropped quiesced sender must not resolve the heartbeat future"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_heartbeat_tolerates_transient_errors_and_aborts_before_orphan_timeout() {
        let config = production_config();

        // 一時エラー 2 回のあと成功すれば last_ok がリセットされ、打ち切らない。
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_touch = calls.clone();
        let touch = move || {
            let call = calls_for_touch.fetch_add(1, Ordering::SeqCst);
            async move {
                if call < 2 {
                    Err(sqlx::Error::RowNotFound)
                } else {
                    Ok(1u64)
                }
            }
        };
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config.clone(), rx, touch);
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(Duration::from_secs(400), &mut heartbeat)
                .await
                .is_err(),
            "transient errors must not abort the worker"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 13);

        // 未登録行（rows == 0）でも打ち切らず、ビジーループもしない。
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_touch = calls.clone();
        let touch = move || {
            let calls = calls_for_touch.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(0u64)
            }
        };
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config.clone(), rx, touch);
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(Duration::from_secs(400), &mut heartbeat)
                .await
                .is_err(),
            "Ok(0) must not abort the worker"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 13);

        // 連続エラーは孤児回収より前に打ち切る。
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let touch = || async { Err(sqlx::Error::RowNotFound) };
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config.clone(), rx, touch);
        let error = tokio::time::timeout(Duration::from_secs(400), heartbeat)
            .await
            .expect("consecutive errors must abort");
        assert_eq!(error.elapsed, Duration::from_secs(240));
        assert!(error.elapsed < config.orphaned_duration);
        assert_eq!(error.consecutive_failures, 8);

        // ハングもタイムアウトして打ち切る。
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let touch = || std::future::pending::<Result<u64, sqlx::Error>>();
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config.clone(), rx, touch);
        let error = tokio::time::timeout(Duration::from_secs(400), heartbeat)
            .await
            .expect("a hanging heartbeat must abort");
        assert_eq!(error.elapsed, Duration::from_secs(240));
        assert!(error.elapsed < config.orphaned_duration);
        assert!(
            error
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("timed out")),
            "last_error must explain the timeout: {:?}",
            error.last_error
        );

        // missed_heartbeats == 2（30s / 60s）でも健全なら偽打ち切りせず、ハングは 30s で打ち切る。
        let short = shutdown_config(Duration::from_secs(30), Duration::from_secs(60));
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_touch = calls.clone();
        let touch = move || {
            let calls = calls_for_touch.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(1u64)
            }
        };
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(short.clone(), rx, touch);
        tokio::pin!(heartbeat);
        assert!(
            tokio::time::timeout(Duration::from_secs(89), &mut heartbeat)
                .await
                .is_err(),
            "a healthy short-grace worker must not abort"
        );
        assert!(calls.load(Ordering::SeqCst) >= 4);

        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        let touch = || std::future::pending::<Result<u64, sqlx::Error>>();
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(short.clone(), rx, touch);
        let error = tokio::time::timeout(Duration::from_secs(120), heartbeat)
            .await
            .expect("a hanging short-grace heartbeat must abort");
        assert_eq!(error.elapsed, Duration::from_secs(30));
        assert!(error.elapsed < short.orphaned_duration);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_heartbeat_tracks_worker_builder_events_end_to_end() {
        use apalis::prelude::{EventListenerExt, WorkerBuilder};

        async fn noop(_: ()) {}

        let config = production_config();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (gate, tracker, shutdown_signal, _heartbeat) = wrap_with_shutdown_heartbeat(
            HeartbeatBackend,
            lazy_pool(),
            config.clone(),
            shutdown_rx.clone(),
        );
        let hb_rx = tracker.last_heartbeat.subscribe();
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let (_ready_tx, ready_rx) = watch::channel(true);
        let worker = WorkerBuilder::new("test-worker")
            .backend(gate)
            .on_event({
                let tracker = tracker.clone();
                move |_, event| tracker.record_event(event)
            })
            .build(noop);
        let handle = tokio::spawn(worker.run_until(shutdown_signal));
        let mut hb_wait = tracker.last_heartbeat.subscribe();
        let recorded_at = tokio::time::timeout(
            Duration::from_secs(1),
            hb_wait.wait_for(|last| last.is_some()),
        )
        .await
        .expect("worker heartbeat event recorded")
        .expect("heartbeat tracker alive")
        .unwrap();

        tokio::time::advance(Duration::from_secs(250)).await;
        let signal = tokio::spawn(wait_for_quiesced_shutdown(
            shutdown_rx,
            ready_rx,
            hb_rx,
            quiesced_tx,
            config.clone(),
        ));
        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(30), signal)
            .await
            .expect("shutdown resolves")
            .expect("join shutdown signal")
            .expect("shutdown signal");
        let lease_start = quiesced_rx.await.expect("quiesced lease start");
        assert_eq!(lease_start, recorded_at);
        let worker_result = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("worker exits after shutdown")
            .expect("join worker");
        assert!(
            worker_result.is_ok(),
            "worker must exit cleanly: {worker_result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_worker_completes_before_an_expired_shutdown_heartbeat() {
        let config = production_config();
        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(Instant::now()).expect("send quiesced");
        tokio::time::advance(Duration::from_secs(280)).await;
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config, rx, || {
            std::future::pending::<Result<u64, sqlx::Error>>()
        });
        let worker_polls = Arc::new(AtomicUsize::new(0));
        let polls = worker_polls.clone();
        let worker_future = std::future::poll_fn(move |cx| {
            if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(Ok::<(), std::io::Error>(()))
            }
        });
        tokio::pin!(worker_future);
        tokio::pin!(heartbeat);
        let result = tokio::select! {
            biased;
            result = &mut worker_future => Ok(result),
            error = &mut heartbeat => Err(error),
        };
        assert!(
            result.is_ok(),
            "an idle worker must finish before an already-expired heartbeat aborts it"
        );
        assert_eq!(worker_polls.load(Ordering::SeqCst), 2);
    }

    struct DelayedWorkerHarness {
        shutdown_tx: watch::Sender<bool>,
        state: Arc<DelayedHeartbeatState>,
        tracker: HeartbeatTracker,
        quiesced_rx: oneshot::Receiver<Instant>,
        handle: tokio::task::JoinHandle<Result<(), apalis_core::error::WorkerError>>,
    }

    /// `poll_ready` が `Pending` に入った（`last_seen` が確定した）状態でワーカーを起動する。
    async fn spawn_delayed_heartbeat_worker(
        config: ShutdownHeartbeatConfig,
    ) -> DelayedWorkerHarness {
        use apalis::prelude::{EventListenerExt, WorkerBuilder};

        async fn noop(_: ()) {}

        let (backend, state, mut entered_rx) = DelayedHeartbeatBackend::new();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_idle_tx, ready_idle_rx) = watch::channel(true);
        let (last_hb_tx, last_hb_rx) = watch::channel(None);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let origin = HeartbeatOrigin::default();
        let gate = ShutdownGateBackend {
            inner: backend,
            shutdown: shutdown_rx.clone(),
            ready_idle: ready_idle_tx,
            origin: origin.clone(),
        };
        let tracker = HeartbeatTracker {
            last_heartbeat: last_hb_tx,
            origin,
        };
        let worker = WorkerBuilder::new("test-worker")
            .backend(gate)
            .on_event({
                let tracker = tracker.clone();
                move |_, event| tracker.record_event(event)
            })
            .build(noop);
        let signal =
            wait_for_quiesced_shutdown(shutdown_rx, ready_idle_rx, last_hb_rx, quiesced_tx, config);
        let handle = tokio::spawn(worker.run_until(signal));
        tokio::time::timeout(
            Duration::from_secs(1),
            entered_rx.wait_for(|entered| entered.is_some()),
        )
        .await
        .expect("poll_ready enters pending")
        .expect("entered sender alive");
        DelayedWorkerHarness {
            shutdown_tx,
            state,
            tracker,
            quiesced_rx,
            handle,
        }
    }

    async fn release_delayed_heartbeat(harness: &DelayedWorkerHarness, expected: Instant) {
        let mut hb_wait = harness.tracker.last_heartbeat.subscribe();
        harness.state.release();
        tokio::time::timeout(
            Duration::from_secs(1),
            hb_wait.wait_for(|last| last.is_some()),
        )
        .await
        .expect("delayed heartbeat commit observed")
        .expect("heartbeat tracker alive");
        assert_eq!(*hb_wait.borrow(), Some(expected));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_before_orphan_timeout_when_heartbeat_commit_notification_is_delayed() {
        let config = production_config();
        let tx_started = Instant::now();
        let harness = spawn_delayed_heartbeat_worker(config.clone()).await;

        tokio::time::advance(Duration::from_secs(100)).await;
        release_delayed_heartbeat(&harness, tx_started).await;

        tokio::time::advance(Duration::from_secs(10)).await;
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), harness.quiesced_rx, || {
                std::future::pending::<Result<u64, sqlx::Error>>()
            });
        tokio::pin!(heartbeat);
        harness.shutdown_tx.send(true).expect("send shutdown");
        let error = tokio::time::timeout(Duration::from_secs(400), &mut heartbeat)
            .await
            .expect("a delayed heartbeat must still abort before orphan timeout");
        assert_eq!(
            Instant::now().duration_since(tx_started),
            Duration::from_secs(260)
        );
        assert_eq!(error.elapsed, Duration::from_secs(260));
        assert!(error.elapsed < config.orphaned_duration);
        let _ = tokio::time::timeout(Duration::from_secs(10), harness.handle).await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_immediately_when_delayed_heartbeat_commit_already_exceeded_hard_budget()
     {
        let config = production_config();
        let tx_started = Instant::now();
        let harness = spawn_delayed_heartbeat_worker(config.clone()).await;

        tokio::time::advance(Duration::from_secs(275)).await;
        release_delayed_heartbeat(&harness, tx_started).await;

        tokio::time::advance(Duration::from_secs(5)).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_touch = calls.clone();
        let touch = move || {
            calls_for_touch.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<Result<u64, sqlx::Error>>()
        };
        let heartbeat =
            maintain_shutdown_heartbeat_after_quiesce(config.clone(), harness.quiesced_rx, touch);
        tokio::pin!(heartbeat);
        harness.shutdown_tx.send(true).expect("send shutdown");
        let error = tokio::time::timeout(Duration::from_secs(1), &mut heartbeat)
            .await
            .expect("an already-expired delayed heartbeat must abort immediately");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(error.consecutive_failures, 0);
        assert_eq!(error.elapsed, Duration::from_secs(280));
        assert_eq!(
            Instant::now().duration_since(tx_started),
            Duration::from_secs(280)
        );
        assert!(error.elapsed < config.orphaned_duration);
        let _ = tokio::time::timeout(Duration::from_secs(10), harness.handle).await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_quiesce_anchors_delayed_heartbeat_completed_during_quiesce_at_start_time() {
        let config = production_config();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_idle_tx, ready_idle_rx) = watch::channel(true);
        let (last_hb_tx, last_hb_rx) = watch::channel(None);
        let (quiesced_tx, quiesced_rx) = oneshot::channel::<Instant>();
        let origin = HeartbeatOrigin::default();
        let tracker = HeartbeatTracker {
            last_heartbeat: last_hb_tx,
            origin: origin.clone(),
        };
        let mut gate = ShutdownGateBackend {
            inner: ScriptedBackend::new(
                [
                    action(true, false),
                    action(false, true),
                    action(true, false),
                ],
                action(false, false),
                tracker.clone(),
            ),
            shutdown: shutdown_rx.clone(),
            ready_idle: ready_idle_tx,
            origin,
        };
        let worker = WorkerContext::new("test-worker");
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        tokio::time::advance(Duration::from_secs(30)).await;
        let tx1_started = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        tokio::time::advance(Duration::from_secs(100)).await;

        let signal = tokio::spawn(wait_for_quiesced_shutdown(
            shutdown_rx,
            ready_idle_rx,
            last_hb_rx,
            quiesced_tx,
            config.clone(),
        ));
        shutdown_tx.send(true).expect("send shutdown");
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(30), signal)
            .await
            .expect("shutdown resolves after poll_ready becomes idle")
            .expect("join shutdown signal")
            .expect("shutdown signal");
        let lease_start = quiesced_rx.await.expect("quiesced lease start");
        assert_eq!(lease_start, tx1_started);
        assert_eq!(*tracker.last_heartbeat.borrow(), Some(tx1_started));

        let (tx, rx) = oneshot::channel::<Instant>();
        tx.send(lease_start).expect("send lease start");
        let heartbeat = maintain_shutdown_heartbeat_after_quiesce(config.clone(), rx, || {
            std::future::pending::<Result<u64, sqlx::Error>>()
        });
        let error = tokio::time::timeout(Duration::from_secs(400), heartbeat)
            .await
            .expect("a delayed heartbeat completed during quiesce must still abort before orphan timeout");
        assert_eq!(error.elapsed, Duration::from_secs(255));
        assert!(error.elapsed < config.orphaned_duration);
        assert_eq!(
            Instant::now().duration_since(tx1_started),
            Duration::from_secs(255)
        );
        assert!(
            Instant::now().duration_since(tx1_started) < config.orphaned_duration,
            "must abort before real last_seen + orphaned_duration"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_origin_tracks_non_heartbeat_pending_chained_pending_and_poll_close() {
        let worker = WorkerContext::new("test-worker");
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        fn origin_harness(
            ready: impl IntoIterator<Item = PollAction>,
            close: PollAction,
        ) -> (
            ShutdownGateBackend<ScriptedBackend>,
            HeartbeatTracker,
            watch::Receiver<Option<Instant>>,
        ) {
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let (ready_tx, _ready_rx) = watch::channel(true);
            let (hb_tx, hb_rx) = watch::channel(None);
            let origin = HeartbeatOrigin::default();
            let tracker = HeartbeatTracker {
                last_heartbeat: hb_tx,
                origin: origin.clone(),
            };
            let gate = ShutdownGateBackend {
                inner: ScriptedBackend::new(ready, close, tracker.clone()),
                shutdown: shutdown_rx,
                ready_idle: ready_tx,
                origin,
            };
            (gate, tracker, hb_rx)
        }

        // A: 非心拍の Pending は Ready でクリアされ、次の心拍は新しい poll の入口時刻を使う。
        let (mut gate, _tracker, hb_rx) = origin_harness(
            [
                action(false, true),
                action(false, false),
                action(false, true),
                action(true, false),
            ],
            action(false, false),
        );
        let t0 = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        tokio::time::advance(Duration::from_secs(50)).await;
        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        tokio::time::advance(Duration::from_secs(10)).await;
        let t60 = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(*hb_rx.borrow(), Some(t60));
        assert_ne!(t60, t0);

        // B: 同一 poll 内で心拍発火直後に Pending を返しても、次はその poll の入口時刻を使う。
        let (mut gate, _tracker, hb_rx) = origin_harness(
            [action(false, true), action(true, true), action(true, false)],
            action(false, false),
        );
        let t0 = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        tokio::time::advance(Duration::from_secs(40)).await;
        let t40 = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        assert_eq!(*hb_rx.borrow(), Some(t0));
        tokio::time::advance(Duration::from_secs(40)).await;
        assert!(matches!(
            gate.poll_ready(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(*hb_rx.borrow(), Some(t40));

        // C: poll_ready で Pending のまま poll_close へ引き継いだ心拍も元の入口時刻を使う。
        let (mut gate, _tracker, hb_rx) =
            origin_harness([action(false, true)], action(true, false));
        let t0 = Instant::now();
        assert!(gate.poll_ready(&mut cx, &worker).is_pending());
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(matches!(
            gate.poll_close(&mut cx, &worker),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(*hb_rx.borrow(), Some(t0));
    }
}
