//! 外部 runner の本番運用（複数 replica・停止・障害復旧・HTTP runner）の統合テスト。
//!
//! 本物の Postgres / Valkey（testcontainers）+ ローカルストレージ + 本物の Chromium で、
//! TestApp の API と、テスト内で起動した runner（内部 apalis worker / 外部 HTTP runner）を
//! 組み合わせて確かめる。TestApp 自身の render worker は止めておき（`without_render_worker`）、
//! どの runner がどのビルドを処理したかをテスト側で制御する。

mod common;

use std::io::Write as _;
use std::time::Duration;

use backend::server::SpawnedWorker;
use common::{TestApp, TestAppOptions};
use entity::scopes::Scope;
use reqwest::StatusCode;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

const POLL_TIMEOUT: Duration = Duration::from_secs(120);

const INDEX_JSON: &str = r#"{
  "v": 5,
  "entries": {
    "demo-box--red": { "type": "story", "id": "demo-box--red", "title": "Demo/Box", "name": "Red", "importPath": "./Box.stories.tsx" },
    "demo-box--blue": { "type": "story", "id": "demo-box--blue", "title": "Demo/Box", "name": "Blue", "importPath": "./Box.stories.tsx" }
  }
}"#;

/// `delay_ms` 待ってから story ごとの色で塗り、`storyRendered` を出す iframe。
fn iframe_html(red: &str, delay_ms: u64) -> String {
    format!(
        r#"<!doctype html>
<html>
<head><meta charset="utf-8"><style>html,body{{margin:0;padding:0;background:#fff}}</style></head>
<body>
<div id="storybook-root"></div>
<script>
  var id = new URLSearchParams(location.search).get('id') || '';
  var listeners = {{}};
  var channel = {{
    on: function (event, cb) {{ (listeners[event] = listeners[event] || []).push(cb); }},
    emit: function (event, payload) {{
      (listeners[event] || []).forEach(function (cb) {{ cb(payload); }});
    }}
  }};
  var colors = {{ 'demo-box--red': '{red}', 'demo-box--blue': '#0000ff' }};
  // チャンネルはすぐに出し（SIGNAL_GRACE 内）、描画完了の通知だけを遅らせる。
  window.__STORYBOOK_ADDONS_CHANNEL__ = channel;
  setTimeout(function () {{
    var el = document.createElement('div');
    el.style.width = '100vw';
    el.style.height = '100vh';
    el.style.background = colors[id] || '#00ff00';
    document.getElementById('storybook-root').appendChild(el);
    channel.emit('storyRendered', id);
  }}, {delay_ms});
</script>
</body>
</html>"#
    )
}

fn bundle_zip(red: &str, delay_ms: u64) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, contents) in [
            ("index.json", INDEX_JSON.to_string()),
            ("iframe.html", iframe_html(red, delay_ms)),
        ] {
            writer.start_file(name, options).expect("start zip entry");
            writer
                .write_all(contents.as_bytes())
                .expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    buf.into_inner()
}

fn chromium_or_skip(test: &str) -> bool {
    if service::render::discover_chromium().is_some() {
        return true;
    }
    eprintln!("SKIP {test}: no chromium found.");
    false
}

fn build_id_of(build: &Value) -> Uuid {
    build["id"].as_str().expect("build id").parse().unwrap()
}

// ── セットアップ ────────────────────────────────────────────────────────

struct Project {
    tenant_id: Uuid,
    tenant_slug: String,
    project_slug: String,
}

struct Fixture {
    app: TestApp,
    token: String,
    project: Project,
}

async fn create_project(app: &TestApp, prefix: &str) -> Project {
    let suffix = &Uuid::new_v4().to_string()[..8];
    let tenant_slug = format!("{prefix}-{suffix}");
    let project_slug = format!("ui-{suffix}");
    let res = app
        .post_json(
            "/v1/tenants",
            json!({ "name": "Runner Co", "slug": tenant_slug }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::CREATED, "create tenant");
    let tenant: Value = res.json().await.unwrap();
    let tenant_id: Uuid = tenant["id"].as_str().unwrap().parse().unwrap();

    let res = app
        .post_json(
            &format!("/v1/tenants/{tenant_id}/projects"),
            json!({ "name": "UI", "slug": project_slug }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::CREATED, "create project");
    let project: Value = res.json().await.unwrap();
    let project_id = project["id"].as_str().unwrap();
    let res = app
        .patch_json(
            &format!("/v1/projects/{project_id}"),
            json!({ "viewport_width": 320, "viewport_height": 240 }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK, "set viewport");

    Project {
        tenant_id,
        tenant_slug,
        project_slug,
    }
}

async fn setup_with(options: TestAppOptions) -> Fixture {
    let app = TestApp::new_with(TestAppOptions {
        without_render_worker: true,
        ..options
    })
    .await;
    let user = app.login_as_new_user().await;
    let project = create_project(&app, "rn").await;
    let (token, _) = app
        .insert_personal_token(
            user.id,
            vec![Scope::WriteBuild, Scope::ReadBuild, Scope::ReadProject],
        )
        .await;
    Fixture {
        app,
        token,
        project,
    }
}

async fn setup() -> Fixture {
    setup_with(TestAppOptions::default()).await
}

impl Fixture {
    async fn try_create_build(&self, project: &Project, sha: &str) -> reqwest::Response {
        self.app
            .post_json_with_bearer(
                &format!(
                    "/v1/ci/projects/{}/{}/builds",
                    project.tenant_slug, project.project_slug
                ),
                &self.token,
                json!({ "branch": "main", "commit_sha": sha, "mode": "storybook" }),
            )
            .await
    }

    /// Storybook ビルドを作ってバンドルを上げ、finalize（= render ジョブ投入）まで進める。
    async fn queue_build_in(&self, project: &Project, sha: &str, zip: Vec<u8>) -> Uuid {
        let res = self.try_create_build(project, sha).await;
        assert_eq!(res.status(), StatusCode::CREATED, "create storybook build");
        let build_id = build_id_of(&res.json().await.unwrap());
        let res = self
            .app
            .upload_storybook_bundle(build_id, &self.token, zip)
            .await;
        assert_eq!(res.status(), StatusCode::CREATED, "upload bundle");
        let res = self
            .app
            .post_with_bearer(&format!("/v1/ci/builds/{build_id}/finalize"), &self.token)
            .await;
        assert_eq!(res.status(), StatusCode::OK, "finalize");
        build_id
    }

    async fn queue_build(&self, sha: &str, zip: Vec<u8>) -> Uuid {
        self.queue_build_in(&self.project, sha, zip).await
    }

    async fn build(&self, build_id: Uuid) -> entity::builds::Model {
        service::builds::get_build(&self.app.state.db, build_id)
            .await
            .expect("load build")
    }

    async fn wait_for_status(&self, build_id: Uuid, accept: &[&str]) -> Value {
        let deadline = std::time::Instant::now() + POLL_TIMEOUT;
        loop {
            let res = self
                .app
                .get_with_bearer(&format!("/v1/ci/builds/{build_id}"), &self.token)
                .await;
            assert_eq!(res.status(), StatusCode::OK);
            let build: Value = res.json().await.unwrap();
            let status = build["status"].as_str().unwrap_or_default().to_string();
            if accept.contains(&status.as_str()) {
                return build;
            }
            if std::time::Instant::now() >= deadline {
                panic!("build {build_id} stuck in {status} (wanted {accept:?}): {build}");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn wait_for_terminal(&self, build_id: Uuid) -> Value {
        self.wait_for_status(build_id, &["passed", "changes_detected", "failed"])
            .await
    }

    async fn logs(&self, build_id: Uuid) -> Vec<String> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
        entity::build_logs::Entity::find()
            .filter(entity::build_logs::Column::BuildId.eq(build_id))
            .order_by_asc(entity::build_logs::Column::Id)
            .all(&self.app.state.db)
            .await
            .unwrap()
            .into_iter()
            .map(|log| log.message)
            .collect()
    }

    async fn screenshots(&self, build_id: Uuid) -> Vec<entity::screenshots::Model> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
        entity::screenshots::Entity::find()
            .filter(entity::screenshots::Column::BuildId.eq(build_id))
            .order_by_asc(entity::screenshots::Column::Name)
            .all(&self.app.state.db)
            .await
            .unwrap()
    }

    fn render_queue(&self) -> String {
        self.app
            .state
            .render_build_storage
            .config()
            .queue()
            .to_string()
    }

    /// このビルドの render ジョブの行。
    async fn render_job(&self, build_id: Uuid) -> JobRow {
        JobRow::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT id, status, attempts, lock_by FROM apalis.jobs \
             WHERE job_type = $1 AND convert_from(job, 'UTF8')::jsonb ->> 'build_id' = $2",
            vec![self.render_queue().into(), build_id.to_string().into()],
        ))
        .one(&self.app.state.db)
        .await
        .unwrap()
        .expect("render job exists")
    }

    /// 内部 runner（apalis worker）を `name` で起動する。
    fn spawn_runner(&self, name: &str) -> (SpawnedWorker, watch::Sender<bool>) {
        let mut state = backend::server::render_job_state_from(&self.app.state)
            .expect("chromium is configured");
        state.runner_name = Some(name.to_string());
        let (tx, rx) = watch::channel(false);
        let worker = backend::server::spawn_render_build_worker_with_state(
            self.app.state.render_build_storage.clone(),
            state,
            rx,
        );
        (worker, tx)
    }
}

#[derive(Debug, FromQueryResult)]
struct JobRow {
    id: String,
    status: String,
    attempts: i32,
    lock_by: Option<String>,
}

// ── 複数 replica と停止 ─────────────────────────────────────────────────

/// 2 台の runner に 2 件を同時に投入すると、1 台 1 件ずつ並列に処理する。
///
/// 先行取得が apalis 既定の 10 件だと、1 台目が 2 件ともロックして直列に処理し、
/// 2 台目は遊休する（両ビルドの `claimed_by` が同じになる）。
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_render_two_builds_in_parallel() {
    if !chromium_or_skip("two_replicas_render_two_builds_in_parallel") {
        return;
    }
    let fx = setup().await;
    let first = fx.queue_build("par0001", bundle_zip("#ff0000", 1500)).await;
    let second = fx.queue_build("par0002", bundle_zip("#00ffff", 1500)).await;

    let (runner_a, _stop_a) = fx.spawn_runner("runner-a");
    let (runner_b, _stop_b) = fx.spawn_runner("runner-b");

    let first_build = fx.wait_for_terminal(first).await;
    let second_build = fx.wait_for_terminal(second).await;
    for build in [&first_build, &second_build] {
        assert_eq!(build["status"], "changes_detected", "{build}");
    }

    let claimed: Vec<Option<String>> = vec![
        fx.build(first).await.claimed_by,
        fx.build(second).await.claimed_by,
    ];
    let mut names: Vec<String> = claimed.into_iter().map(|c| c.expect("claimed")).collect();
    names.sort();
    assert_eq!(
        names,
        vec!["runner-a".to_string(), "runner-b".to_string()],
        "each replica must claim exactly one build"
    );

    // 成果物とログが混ざらない。
    let red = |shots: &[entity::screenshots::Model]| {
        shots
            .iter()
            .find(|s| s.name == "Demo/Box/Red")
            .and_then(|s| s.content_hash.clone())
            .expect("red screenshot")
    };
    let first_shots = fx.screenshots(first).await;
    let second_shots = fx.screenshots(second).await;
    assert_eq!(first_shots.len(), 2);
    assert_eq!(second_shots.len(), 2);
    assert_ne!(red(&first_shots), red(&second_shots));
    for build_id in [first, second] {
        let claimed_by = fx.build(build_id).await.claimed_by.unwrap();
        let claims: Vec<String> = fx
            .logs(build_id)
            .await
            .into_iter()
            .filter(|line| line.starts_with("render claimed by"))
            .collect();
        assert_eq!(claims, vec![format!("render claimed by {claimed_by}")]);
    }
    runner_a.handle.abort();
    runner_b.handle.abort();
}

/// SIGTERM では新しい claim を止め、処理中の 1 件を完走させて正常終了する。
/// 未着手のジョブは `Pending`（attempts 0）のまま残り、別の runner がすぐ処理できる。
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_finishes_the_running_build_and_leaves_the_rest_pending() {
    if !chromium_or_skip("shutdown_finishes_the_running_build_and_leaves_the_rest_pending") {
        return;
    }
    let fx = setup().await;
    let first = fx.queue_build("term001", bundle_zip("#ff0000", 2000)).await;
    let second = fx.queue_build("term002", bundle_zip("#00ffff", 1500)).await;

    let (runner_one, stop_one) = fx.spawn_runner("runner-one");
    fx.wait_for_status(first, &["rendering"]).await;
    stop_one.send(true).expect("send shutdown");
    let exit = tokio::time::timeout(POLL_TIMEOUT, runner_one.handle)
        .await
        .expect("runner exits after draining")
        .expect("runner task joins");
    assert!(exit.is_ok(), "graceful shutdown must succeed: {exit:?}");

    let first_build = fx.wait_for_terminal(first).await;
    assert_eq!(first_build["status"], "changes_detected", "{first_build}");

    let job = fx.render_job(second).await;
    assert_eq!(
        job.status, "Pending",
        "unstarted job stays pending: {job:?}"
    );
    assert_eq!(job.attempts, 0, "no attempt is consumed: {job:?}");
    assert_eq!(job.lock_by, None, "nobody holds the unstarted job: {job:?}");
    assert_eq!(
        fx.build(second).await.status,
        entity::builds::BuildStatus::Queued
    );

    let (runner_two, _stop_two) = fx.spawn_runner("runner-two");
    let second_build = fx.wait_for_terminal(second).await;
    assert_eq!(second_build["status"], "changes_detected", "{second_build}");
    assert_eq!(
        fx.build(second).await.claimed_by.as_deref(),
        Some("runner-two")
    );
    runner_two.handle.abort();
}

// ── 障害復旧 ────────────────────────────────────────────────────────────

/// 3 story のうち `demo-box--green` だけが遅い index（1 巡目 2 件の保存後に止められる）。
const SLOW_THIRD_INDEX_JSON: &str = r#"{
  "v": 5,
  "entries": {
    "demo-box--red": { "type": "story", "id": "demo-box--red", "title": "Demo/Box", "name": "Red", "importPath": "./Box.stories.tsx" },
    "demo-box--blue": { "type": "story", "id": "demo-box--blue", "title": "Demo/Box", "name": "Blue", "importPath": "./Box.stories.tsx" },
    "demo-box--green": { "type": "story", "id": "demo-box--green", "title": "Demo/Box", "name": "Green", "importPath": "./Box.stories.tsx" }
  }
}"#;

fn slow_third_bundle() -> Vec<u8> {
    let iframe = iframe_html("#ff0000", 0).replace(
        "}, 0);\n</script>",
        "}, id === 'demo-box--green' ? 20000 : 0);\n</script>",
    );
    assert!(iframe.contains("20000"), "slow story fixture");
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in [
            ("index.json", SLOW_THIRD_INDEX_JSON.to_string()),
            ("iframe.html", iframe),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    buf.into_inner()
}

async fn exec(app: &TestApp, sql: &str, values: Vec<sea_orm::Value>) -> u64 {
    app.state
        .db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect("execute sql")
        .rows_affected()
}

/// 撮影の途中で runner が強制終了しても、孤児回収のあと別の runner が同じビルドを
/// 最初から撮り直して完走する（途中の screenshots 行で UNIQUE 制約に当たらない）。
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_runner_build_is_finished_after_orphan_recovery() {
    if !chromium_or_skip("a_killed_runner_build_is_finished_after_orphan_recovery") {
        return;
    }
    let fx = setup().await;
    let build_id = fx.queue_build("kill001", slow_third_bundle()).await;

    let (runner_a, _stop_a) = fx.spawn_runner("runner-killed");
    let deadline = std::time::Instant::now() + POLL_TIMEOUT;
    while fx.screenshots(build_id).await.len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "first batch never stored"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        fx.build(build_id).await.status,
        entity::builds::BuildStatus::Rendering
    );
    runner_a.handle.abort();

    // 心拍が途絶えたことにして孤児回収を走らせる（本番は 300 秒後に apalis が行う）。
    exec(
        &fx.app,
        "UPDATE apalis.workers SET last_seen = NOW() - INTERVAL '1 hour' WHERE id = $1",
        vec![runner_a.worker_id.clone().into()],
    )
    .await;
    let recovered = job::runner_protocol::reenqueue_orphaned(
        &fx.app.state.db,
        &fx.render_queue(),
        Duration::from_secs(300),
    )
    .await
    .expect("reenqueue orphaned");
    assert_eq!(recovered, 1);
    let job = fx.render_job(build_id).await;
    assert_eq!(
        (job.status.as_str(), job.attempts),
        ("Pending", 1),
        "{job:?}"
    );

    let (runner_b, _stop_b) = fx.spawn_runner("runner-recovered");
    let build = fx.wait_for_terminal(build_id).await;
    assert_eq!(build["status"], "changes_detected", "{build}");
    assert_eq!(build["total_count"], 3);
    assert_eq!(fx.screenshots(build_id).await.len(), 3);
    assert_eq!(
        fx.build(build_id).await.claimed_by.as_deref(),
        Some("runner-recovered")
    );
    let claims: Vec<String> = fx
        .logs(build_id)
        .await
        .into_iter()
        .filter(|line| line.starts_with("render claimed by"))
        .collect();
    assert_eq!(
        claims,
        vec![
            "render claimed by runner-killed".to_string(),
            "render claimed by runner-recovered".to_string()
        ]
    );
    runner_b.handle.abort();
}

async fn compare_jobs_for(fx: &Fixture, build_id: Uuid) -> i64 {
    #[derive(FromQueryResult)]
    struct Count {
        count: i64,
    }
    Count::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT count(*) AS count FROM apalis.jobs \
         WHERE job_type = $1 AND convert_from(job, 'UTF8')::jsonb ->> 'build_id' = $2",
        vec![
            fx.app
                .state
                .compare_build_storage
                .config()
                .queue()
                .to_string()
                .into(),
            build_id.to_string().into(),
        ],
    ))
    .one(&fx.app.state.db)
    .await
    .unwrap()
    .unwrap()
    .count
}

/// `Rendering → Processing` の直後（比較投入前・比較投入後 ack 前）で落ちても、
/// 同じ render ジョブの再実行は撮り直さず、比較ジョブを 1 件だけにして完走する。
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_right_after_processing_hands_off_exactly_one_compare_job() {
    if !chromium_or_skip("a_crash_right_after_processing_hands_off_exactly_one_compare_job") {
        return;
    }
    let fx = setup().await;
    // 比較 worker を止め、processing のまま観察できるようにする。
    fx.app.stop_workers();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // (a) 比較投入前に落ちた: 比較ジョブは誰も見ない専用キューへ逃がしておく。
    let before_enqueue = fx.queue_build("hand001", bundle_zip("#ff0000", 0)).await;
    let dummy_compare = backend::jobs::setup_compare_build_storage_with_queue(
        &fx.app.state.pg_pool,
        &format!("compare_lost_{}", Uuid::new_v4().simple()),
    )
    .await
    .unwrap();
    let mut state = backend::server::render_job_state_from(&fx.app.state).unwrap();
    state.compare_build_storage = dummy_compare;
    state.runner_name = Some("runner-crashed".into());
    let (tx, rx) = watch::channel(false);
    let crashed = backend::server::spawn_render_build_worker_with_state(
        fx.app.state.render_build_storage.clone(),
        state,
        rx,
    );
    fx.wait_for_status(before_enqueue, &["processing"]).await;

    // (b) 比較投入後・ack 前に落ちた: 本物のキューへ投入まで済ませる。
    let after_enqueue = fx.queue_build("hand002", bundle_zip("#00ffff", 0)).await;
    let (runner, stop_runner) = fx.spawn_runner("runner-crashed");
    fx.wait_for_status(after_enqueue, &["processing"]).await;
    for build_id in [before_enqueue, after_enqueue] {
        let deadline = std::time::Instant::now() + POLL_TIMEOUT;
        while fx.render_job(build_id).await.status != "Done" {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let _ = tx.send(true);
    let _ = stop_runner.send(true);
    crashed.handle.abort();
    runner.handle.abort();
    assert_eq!(compare_jobs_for(&fx, before_enqueue).await, 0);
    assert_eq!(compare_jobs_for(&fx, after_enqueue).await, 1);

    // ack 前に落ちたことにして、同じ task を再実行させる。
    let mut ids_before = Vec::new();
    for build_id in [before_enqueue, after_enqueue] {
        ids_before.push(
            fx.screenshots(build_id)
                .await
                .into_iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
        );
        let task = fx.render_job(build_id).await;
        exec(
            &fx.app,
            "UPDATE apalis.jobs SET status = 'Pending', lock_by = NULL, lock_at = NULL, done_at = NULL \
             WHERE id = $1",
            vec![task.id.into()],
        )
        .await;
    }

    let (retry, _stop_retry) = fx.spawn_runner("runner-retry");
    for build_id in [before_enqueue, after_enqueue] {
        let deadline = std::time::Instant::now() + POLL_TIMEOUT;
        while fx.render_job(build_id).await.status != "Done" {
            assert!(std::time::Instant::now() < deadline, "retry never acked");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            compare_jobs_for(&fx, build_id).await,
            1,
            "exactly one compare job after the handoff repair"
        );
    }

    let (_compare_tx, compare_rx) = watch::channel(false);
    let compare = backend::server::spawn_compare_build_worker(&fx.app.state, compare_rx);
    for (index, build_id) in [before_enqueue, after_enqueue].into_iter().enumerate() {
        let build = fx.wait_for_terminal(build_id).await;
        assert_eq!(build["status"], "changes_detected", "{build}");
        assert_eq!(build["total_count"], 2, "comparisons are not duplicated");
        let ids: Vec<Uuid> = fx
            .screenshots(build_id)
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            ids, ids_before[index],
            "the handoff repair must not re-render"
        );
    }
    retry.handle.abort();
    compare.handle.abort();
}

/// テスト用の TCP プロキシ。`cut` で全接続を切り、以後の接続も受けない。
struct TcpProxy {
    addr: std::net::SocketAddr,
    tasks: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl TcpProxy {
    async fn start(upstream: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tasks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let accept_tasks = tasks.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                let upstream = upstream.clone();
                let task = tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
                accept_tasks.lock().unwrap().push(task);
            }
        });
        Self {
            addr,
            tasks,
            accept,
        }
    }

    fn cut(&self) {
        self.accept.abort();
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// DB への接続が切れたら runner は異常終了し（restart policy に委ねる）、
/// 復旧後に起動した runner が滞留していたジョブを処理する。
#[tokio::test(flavor = "multi_thread")]
async fn a_database_outage_stops_the_runner_and_a_restarted_runner_recovers() {
    if !chromium_or_skip("a_database_outage_stops_the_runner_and_a_restarted_runner_recovers") {
        return;
    }
    let fx = setup().await;
    let url = url::Url::parse(&fx.app.state.settings.database_url).unwrap();
    let upstream = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(5432));
    let proxy = TcpProxy::start(upstream).await;
    let mut proxied = url.clone();
    proxied.set_host(Some("127.0.0.1")).unwrap();
    proxied.set_port(Some(proxy.addr.port())).unwrap();

    let pool = backend::jobs::setup_pool(proxied.as_str()).await.unwrap();
    let storage = std::sync::Arc::new(job::render_build::build_storage_for_queue(
        &pool,
        &fx.render_queue(),
    ));
    let mut state = backend::server::render_job_state_from(&fx.app.state).unwrap();
    state.runner_name = Some("runner-outage".into());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = backend::server::spawn_render_build_worker_with_state(storage, state, shutdown_rx);
    let supervised = tokio::spawn(backend::supervision::run_until_shutdown(
        vec![backend::supervision::SupervisedTask::new(
            "render build worker",
            worker.handle,
        )],
        shutdown_tx,
        std::future::pending(),
    ));

    // 接続が確立してから切る。
    tokio::time::sleep(Duration::from_secs(2)).await;
    proxy.cut();
    let outcome = tokio::time::timeout(Duration::from_secs(150), supervised)
        .await
        .expect("the runner must stop once the database is unreachable")
        .expect("supervisor joins");
    assert!(outcome.is_err(), "a lost database must be a non-zero exit");

    // 再起動した runner（新しい worker ID）が滞留ジョブを処理する。
    let build_id = fx.queue_build("db00001", bundle_zip("#ff0000", 0)).await;
    let (restarted, _stop) = fx.spawn_runner("runner-restarted");
    let build = fx.wait_for_terminal(build_id).await;
    assert_eq!(build["status"], "changes_detected", "{build}");
    restarted.handle.abort();
}

// ── 管理 API とスコープ ─────────────────────────────────────────────────

/// サービス共有 runner（`tenant_id IS NULL`）は DB 全体で効く。並列に走る試験どうしで
/// 互いの共有 runner が見えないよう、共有 runner を作る試験はこのロックで直列化する。
static SHARED_RUNNERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn create_runner(app: &TestApp, path: &str, name: &str) -> (Uuid, String, Value) {
    let res = app.post_json(path, json!({ "name": name })).await;
    assert_eq!(res.status(), StatusCode::CREATED, "create runner at {path}");
    let body: Value = res.json().await.unwrap();
    let token = body["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("rnr_"), "{token}");
    let id = body["runner"]["id"].as_str().unwrap().parse().unwrap();
    (id, token, body["runner"].clone())
}

fn runner_client(app: &TestApp, token: &str) -> job::runner_protocol::HttpRunnerClient {
    job::runner_protocol::HttpRunnerClient::new(&job::runner_protocol::HttpRunnerConfig::new(
        app.base_url(),
        token,
        "unused",
    ))
    .unwrap()
}

async fn runner_ids(app: &TestApp, path: &str) -> Vec<String> {
    let res = app.get(path).await;
    assert_eq!(res.status(), StatusCode::OK, "list {path}");
    let body: Value = res.json().await.unwrap();
    body["runners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// サービス共有 runner は ADMIN_USERS のセッションだけが扱え、
/// テナント専属 runner の一覧・失効とは互いに混ざらない。
#[tokio::test(flavor = "multi_thread")]
async fn service_runners_are_admin_only_and_scoped_apart_from_tenant_runners() {
    let _shared = SHARED_RUNNERS.lock().await;
    let fx = setup_with(TestAppOptions {
        oauth_user_is_service_admin: true,
        ..TestAppOptions::default()
    })
    .await;
    let app = &fx.app;
    let me: Value = app.get("/v1/users/me").await.json().await.unwrap();
    assert_eq!(me["is_service_admin"], true);

    let (service_id, service_token, service_runner) =
        create_runner(app, "/v1/runners", "shared-1").await;
    assert!(service_runner["tenant_id"].is_null());
    assert_eq!(service_runner["online"], false);
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (tenant_id, _tenant_token, tenant_runner) =
        create_runner(app, &tenant_path, "tenant-1").await;
    assert_eq!(
        tenant_runner["tenant_id"].as_str(),
        Some(fx.project.tenant_id.to_string().as_str())
    );

    // 共有一覧は DB 全体の共有 runner を返す（他の試験の分も含む）。専属は混ざらない。
    let shared_ids = runner_ids(app, "/v1/runners").await;
    assert!(shared_ids.contains(&service_id.to_string()));
    assert!(!shared_ids.contains(&tenant_id.to_string()));
    assert_eq!(
        runner_ids(app, &tenant_path).await,
        vec![tenant_id.to_string()]
    );
    assert_eq!(
        app.delete(&format!("/v1/runners/{tenant_id}"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.delete(&format!("{tenant_path}/{service_id}"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for path in ["/v1/runners", tenant_path.as_str()] {
        assert_eq!(
            app.post_json(path, json!({ "name": "" })).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    // 登録すると online になる（判定は DB の時刻）。
    runner_client(app, &service_token).register().await.unwrap();
    let res: Value = app.get("/v1/runners").await.json().await.unwrap();
    let listed = res["runners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == service_id.to_string())
        .unwrap();
    assert_eq!(listed["online"], true, "{res}");

    // PAT は 403、runner トークンと未認証は 401。
    assert_eq!(
        app.get_with_bearer("/v1/runners", &fx.token).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.get_with_bearer("/v1/runners", &service_token)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let anonymous = reqwest::get(format!("{}/v1/runners", app.base_url()))
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    // PAT は runner プロトコルを通らない。
    let res = reqwest::Client::new()
        .post(format!("{}/v1/runner/register", app.base_url()))
        .bearer_auth(&fx.token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 失効は冪等で、トークンは即座に使えなくなる。
    for _ in 0..2 {
        assert_eq!(
            app.delete(&format!("/v1/runners/{service_id}"))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    assert!(matches!(
        runner_client(app, &service_token).register().await,
        Err(job::runner_protocol::RunnerClientError::Unauthorized)
    ));

    // 管理者でないユーザーは共有 runner を一切扱えない。
    let other = TestApp::new().await;
    other.login_as_new_user().await;
    let me: Value = other.get("/v1/users/me").await.json().await.unwrap();
    assert_eq!(me["is_service_admin"], false);
    assert_eq!(
        other.get("/v1/runners").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        other
            .post_json("/v1/runners", json!({ "name": "x" }))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        other
            .delete(&format!("/v1/runners/{service_id}"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    // 他テナントの専属 runner も見えない。
    assert_eq!(
        other.get(&tenant_path).await.status(),
        StatusCode::FORBIDDEN
    );
}

// ── HTTP runner ─────────────────────────────────────────────────────────

/// 外部 runner だけで Storybook を受け付ける構成（API に Chromium も render worker も無い）。
async fn external_only() -> Fixture {
    setup_with(TestAppOptions {
        storybook_render_enabled: Some(false),
        oauth_user_is_service_admin: true,
        ..TestAppOptions::default()
    })
    .await
}

fn spawn_http_runner(
    app: &TestApp,
    token: &str,
) -> (
    tokio::task::JoinHandle<Result<(), anyhow::Error>>,
    watch::Sender<bool>,
) {
    let chromium = service::render::discover_chromium().expect("chromium");
    let mut config = job::runner_protocol::HttpRunnerConfig::new(app.base_url(), token, &chromium);
    config.poll_interval = Duration::from_millis(200);
    let (tx, rx) = watch::channel(false);
    (
        tokio::spawn(job::runner_protocol::run_http_runner(config, rx)),
        tx,
    )
}

/// 共有 runner は全テナント、専属 runner は自テナントだけの Storybook 受付を開く。
#[tokio::test(flavor = "multi_thread")]
async fn registered_runners_open_storybook_builds_per_scope() {
    let _shared = SHARED_RUNNERS.lock().await;
    let fx = external_only().await;
    // 先に走った試験が残した共有 runner を失効させ、「runner なし」から始める。
    exec(
        &fx.app,
        "UPDATE render_runners SET revoked = TRUE, revoked_at = NOW() WHERE tenant_id IS NULL",
        vec![],
    )
    .await;
    let tenant_b = create_project(&fx.app, "rb").await;
    for project in [&fx.project, &tenant_b] {
        assert_eq!(
            fx.try_create_build(project, "gate001").await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (tenant_runner, _, _) = create_runner(&fx.app, &tenant_path, "tenant-a").await;
    assert_eq!(
        fx.try_create_build(&fx.project, "gate002").await.status(),
        StatusCode::CREATED
    );
    assert_eq!(
        fx.try_create_build(&tenant_b, "gate002").await.status(),
        StatusCode::BAD_REQUEST
    );

    let (service_runner, _, _) = create_runner(&fx.app, "/v1/runners", "shared").await;
    assert_eq!(
        fx.try_create_build(&tenant_b, "gate003").await.status(),
        StatusCode::CREATED
    );

    fx.app
        .delete(&format!("{tenant_path}/{tenant_runner}"))
        .await;
    fx.app
        .delete(&format!("/v1/runners/{service_runner}"))
        .await;
    assert_eq!(
        fx.try_create_build(&fx.project, "gate004").await.status(),
        StatusCode::BAD_REQUEST
    );
}

fn red_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 0, 255]));
    service::screenshots::encode_png(&image).unwrap().to_vec()
}

fn uploaded_pngs(fx: &Fixture, project: &Project, build_id: Uuid) -> usize {
    let project_dir = std::path::Path::new(&fx.app.state.settings.local_upload_dir)
        .join("tenants")
        .join(project.tenant_id.to_string())
        .join("projects");
    let Ok(projects) = std::fs::read_dir(project_dir) else {
        return 0;
    };
    projects
        .flatten()
        .map(|entry| entry.path().join("builds").join(build_id.to_string()))
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "png"))
        .count()
}

/// 専属 runner には他テナントのビルドが渡らず、リースを持たない worker_id
/// （他 runner・孤児回収後のゾンビ）の操作は 409 で拒否され、先行保存した PNG も残らない。
#[tokio::test(flavor = "multi_thread")]
async fn tenant_runners_are_isolated_and_stale_leases_are_fenced() {
    use job::runner_protocol::RunnerClientError;

    let _shared = SHARED_RUNNERS.lock().await;
    let fx = external_only().await;
    let tenant_b = create_project(&fx.app, "rb").await;
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (_, tenant_token, _) = create_runner(&fx.app, &tenant_path, "tenant-a").await;
    let (_, shared_token, _) = create_runner(&fx.app, "/v1/runners", "shared").await;
    let build_id = fx
        .queue_build_in(&tenant_b, "fence01", bundle_zip("#ff0000", 0))
        .await;

    let tenant = runner_client(&fx.app, &tenant_token);
    let tenant_session = tenant.register().await.unwrap();
    assert!(
        tenant
            .poll(&tenant_session.worker_id)
            .await
            .unwrap()
            .is_none()
    );

    let shared = runner_client(&fx.app, &shared_token);
    let zombie = shared.register().await.unwrap();
    let job = shared
        .poll(&zombie.worker_id)
        .await
        .unwrap()
        .expect("the shared runner sees every tenant");
    assert_eq!(job.build_id, build_id);
    assert_eq!(
        fx.build(build_id).await.claimed_by.as_deref(),
        Some("shared")
    );

    // 他テナントの task も、他 runner の worker_id の詐称も通らない。
    for (client, worker_id) in [
        (&tenant, tenant_session.worker_id.as_str()),
        (&tenant, zombie.worker_id.as_str()),
    ] {
        assert!(matches!(
            client.heartbeat(worker_id, &job.task_id).await,
            Err(RunnerClientError::LeaseLost)
        ));
    }
    assert!(matches!(
        tenant
            .upload_screenshot(
                &tenant_session.worker_id,
                &job.task_id,
                "Demo/Box/Red",
                red_png(),
                &json!({})
            )
            .await,
        Err(RunnerClientError::LeaseLost)
    ));
    shared
        .heartbeat(&zombie.worker_id, &job.task_id)
        .await
        .unwrap();
    assert!(
        !shared
            .download_storybook(&zombie.worker_id, &job.task_id)
            .await
            .unwrap()
            .is_empty()
    );

    // 心拍が途絶えたゾンビのジョブは、次の /poll の孤児回収で別セッションが取る。
    exec(
        &fx.app,
        "UPDATE apalis.workers SET last_seen = NOW() - INTERVAL '1 hour' WHERE id = $1",
        vec![zombie.worker_id.clone().into()],
    )
    .await;
    let live = shared.register().await.unwrap();
    let reclaimed = shared
        .poll(&live.worker_id)
        .await
        .unwrap()
        .expect("reclaimed");
    assert_eq!(reclaimed.task_id, job.task_id);

    let metadata = json!({ "story_id": "demo-box--red", "title": "Demo/Box" });
    assert!(matches!(
        shared
            .upload_screenshot(
                &zombie.worker_id,
                &job.task_id,
                "Demo/Box/Red",
                red_png(),
                &metadata
            )
            .await,
        Err(RunnerClientError::LeaseLost)
    ));
    assert!(matches!(
        shared.complete(&zombie.worker_id, &job.task_id).await,
        Err(RunnerClientError::LeaseLost)
    ));
    assert!(matches!(
        shared
            .fail(
                &zombie.worker_id,
                &job.task_id,
                "late".into(),
                entity::builds::BuildFailureOrigin::Vrt,
                "render_internal"
            )
            .await,
        Err(RunnerClientError::LeaseLost)
    ));
    assert!(fx.screenshots(build_id).await.is_empty());
    assert_eq!(
        uploaded_pngs(&fx, &tenant_b, build_id),
        0,
        "rejected PNGs are deleted"
    );

    // 正しいリースの保存と完了は通り、再送は冪等。
    for _ in 0..2 {
        shared
            .upload_screenshot(
                &live.worker_id,
                &job.task_id,
                "Demo/Box/Red",
                red_png(),
                &metadata,
            )
            .await
            .unwrap();
    }
    assert_eq!(fx.screenshots(build_id).await.len(), 1);
    assert_eq!(uploaded_pngs(&fx, &tenant_b, build_id), 1);
    shared
        .complete(&live.worker_id, &job.task_id)
        .await
        .unwrap();
    shared
        .complete(&live.worker_id, &job.task_id)
        .await
        .unwrap();
    assert_eq!(compare_jobs_for(&fx, build_id).await, 1);
    let build = fx.wait_for_terminal(build_id).await;
    assert_eq!(build["status"], "changes_detected", "{build}");
}

/// runner を失効させるとトークンは即 401 になり、掴んでいたジョブはすぐ別の runner が処理する。
#[tokio::test(flavor = "multi_thread")]
async fn revoking_a_runner_releases_its_job_to_another_runner() {
    if !chromium_or_skip("revoking_a_runner_releases_its_job_to_another_runner") {
        return;
    }
    let _shared = SHARED_RUNNERS.lock().await;
    let fx = external_only().await;
    let (revoked_id, revoked_token, _) = create_runner(&fx.app, "/v1/runners", "doomed").await;
    let (_, live_token, _) = create_runner(&fx.app, "/v1/runners", "survivor").await;
    let build_id = fx.queue_build("revoke1", bundle_zip("#ff0000", 0)).await;

    let doomed = runner_client(&fx.app, &revoked_token);
    let session = doomed.register().await.unwrap();
    let job = doomed.poll(&session.worker_id).await.unwrap().expect("job");
    assert_eq!(fx.render_job(build_id).await.status, "Running");

    assert_eq!(
        fx.app
            .delete(&format!("/v1/runners/{revoked_id}"))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(matches!(
        doomed.heartbeat(&session.worker_id, &job.task_id).await,
        Err(job::runner_protocol::RunnerClientError::Unauthorized)
    ));
    let released = fx.render_job(build_id).await;
    assert_eq!(
        (released.status.as_str(), released.lock_by),
        ("Pending", None)
    );

    let (runner, stop) = spawn_http_runner(&fx.app, &live_token);
    let build = fx.wait_for_terminal(build_id).await;
    assert_eq!(build["status"], "changes_detected", "{build}");
    assert_eq!(build["claimed_by"], "survivor");
    let _ = stop.send(true);
    runner.await.unwrap().unwrap();
}

/// 内部 runner・共有 HTTP runner・専属 HTTP runner が同じキューを重複なく分け合い、
/// 専属 runner を止めても残りが引き継ぐ。部分撮影（only_story_ids）の流用も HTTP で通る。
#[tokio::test(flavor = "multi_thread")]
async fn internal_shared_and_tenant_runners_share_one_queue() {
    if !chromium_or_skip("internal_shared_and_tenant_runners_share_one_queue") {
        return;
    }
    let _shared = SHARED_RUNNERS.lock().await;
    let fx = external_only().await;
    let tenant_b = create_project(&fx.app, "rb").await;
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (_, tenant_token, _) = create_runner(&fx.app, &tenant_path, "tenant-a").await;
    let (_, shared_token, _) = create_runner(&fx.app, "/v1/runners", "shared").await;

    let mut builds = Vec::new();
    for index in 0..3 {
        builds.push((
            true,
            fx.queue_build(&format!("coop00{index}"), bundle_zip("#ff0000", 800))
                .await,
        ));
    }
    for index in 0..2 {
        builds.push((
            false,
            fx.queue_build_in(
                &tenant_b,
                &format!("coopb0{index}"),
                bundle_zip("#ff0000", 800),
            )
            .await,
        ));
    }

    let (tenant_runner, stop_tenant) = spawn_http_runner(&fx.app, &tenant_token);
    let (shared_runner, stop_shared) = spawn_http_runner(&fx.app, &shared_token);
    let (internal, _stop_internal) = fx.spawn_runner("internal");

    for (in_tenant_a, build_id) in &builds {
        let build = fx.wait_for_terminal(*build_id).await;
        assert_eq!(build["status"], "changes_detected", "{build}");
        let claims: Vec<String> = fx
            .logs(*build_id)
            .await
            .into_iter()
            .filter(|line| line.starts_with("render claimed by"))
            .collect();
        assert_eq!(claims.len(), 1, "claimed exactly once: {claims:?}");
        if !in_tenant_a {
            assert_ne!(claims[0], "render claimed by tenant-a");
        }
    }

    // 専属 runner を止めても、そのテナントのビルドは共有・内部 runner が処理する。
    let _ = stop_tenant.send(true);
    tenant_runner.await.unwrap().unwrap();
    let base = builds[0].1;
    let res = fx
        .app
        .post_json(
            &format!("/v1/builds/{base}/approve"),
            json!({ "force": true }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK, "approve the base build");
    internal.handle.abort();

    // 部分撮影: Red だけ撮り、Blue は baseline からサーバー側で流用する。
    let res = fx.try_create_build(&fx.project, "coop100").await;
    let partial = build_id_of(&res.json().await.unwrap());
    fx.app
        .upload_storybook_bundle(partial, &fx.token, bundle_zip("#ff0000", 0))
        .await;
    let res = fx
        .app
        .post_json_with_bearer(
            &format!("/v1/ci/builds/{partial}/finalize"),
            &fx.token,
            json!({ "only_story_ids": ["demo-box--red"], "expected_baseline_commit_sha": "coop000" }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK, "finalize with only_story_ids");
    let build = fx.wait_for_terminal(partial).await;
    assert_eq!(build["status"], "passed", "{build}");
    assert_eq!(build["claimed_by"], "shared");
    let reused: Vec<(String, Option<bool>)> = fx
        .screenshots(partial)
        .await
        .into_iter()
        .map(|s| {
            let reused = s
                .metadata
                .as_ref()
                .and_then(|m| m.get("reused"))
                .and_then(Value::as_bool);
            (s.name, reused)
        })
        .collect();
    assert_eq!(
        reused,
        vec![
            ("Demo/Box/Blue".to_string(), Some(true)),
            ("Demo/Box/Red".to_string(), Some(false)),
        ]
    );
    assert!(
        fx.logs(partial)
            .await
            .contains(&"render claimed by shared".to_string())
    );

    let _ = stop_shared.send(true);
    shared_runner.await.unwrap().unwrap();
}

// ── 取りこぼし・競合・通信断 ─────────────────────────────────────────────

/// `/poll` の応答を受け取れなかったジョブは、同じセッションの次の `/poll` で取り直せる
/// （心拍が生きていて孤児回収に掛からないため、放っておくと `Running` のまま止まる）。
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_whose_poll_response_was_lost_is_handed_out_again() {
    let fx = external_only().await;
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (_, token, _) = create_runner(&fx.app, &tenant_path, "lossy").await;
    let build_id = fx.queue_build("lost001", bundle_zip("#ff0000", 0)).await;

    let client = runner_client(&fx.app, &token);
    let session = client.register().await.unwrap();
    let lost = client.poll(&session.worker_id).await.unwrap().expect("job");
    assert_eq!(fx.render_job(build_id).await.status, "Running");

    let again = client
        .poll(&session.worker_id)
        .await
        .unwrap()
        .expect("the lost claim is handed out again");
    assert_eq!(again.task_id, lost.task_id);
    let job = fx.render_job(build_id).await;
    assert_eq!(
        (job.status.as_str(), job.lock_by.as_deref()),
        ("Running", Some(session.worker_id.as_str()))
    );
}

/// 戻されるたびに回数を数え、`max_attempts` に達したジョブは撮り直さずビルドを
/// `failed` にする（毎回 5xx になるビルドがキューの先頭に居座らない）。
#[tokio::test(flavor = "multi_thread")]
async fn a_job_released_too_many_times_fails_the_build() {
    let fx = external_only().await;
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (_, token, _) = create_runner(&fx.app, &tenant_path, "flaky").await;
    let build_id = fx.queue_build("exh001", bundle_zip("#ff0000", 0)).await;
    let task_id = fx.render_job(build_id).await.id;
    exec(
        &fx.app,
        "UPDATE apalis.jobs SET max_attempts = 2 WHERE id = $1",
        vec![task_id.into()],
    )
    .await;

    let client = runner_client(&fx.app, &token);
    let session = client.register().await.unwrap();
    assert!(client.poll(&session.worker_id).await.unwrap().is_some());
    assert!(
        client.poll(&session.worker_id).await.unwrap().is_some(),
        "one release is still within max_attempts"
    );
    assert!(client.poll(&session.worker_id).await.unwrap().is_none());

    let build = fx.build(build_id).await;
    assert_eq!(build.status, entity::builds::BuildStatus::Failed);
    assert_eq!(
        build.failure_code.as_deref(),
        Some("render_attempts_exhausted")
    );
    assert_eq!(fx.render_job(build_id).await.status, "Done");
}

/// 消えたビルドのジョブは片付け、共有 runner の `/poll` を塞がない。
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_runner_skips_jobs_of_deleted_builds() {
    let _shared = SHARED_RUNNERS.lock().await;
    let fx = external_only().await;
    let (_, token, _) = create_runner(&fx.app, "/v1/runners", "sweeper").await;
    let deleted = fx.queue_build("gone001", bundle_zip("#ff0000", 0)).await;
    let task_id = fx.render_job(deleted).await.id;
    exec(
        &fx.app,
        "DELETE FROM builds WHERE id = $1",
        vec![deleted.into()],
    )
    .await;
    let kept = fx.queue_build("gone002", bundle_zip("#00ffff", 0)).await;

    let client = runner_client(&fx.app, &token);
    let session = client.register().await.unwrap();
    let job = client
        .poll(&session.worker_id)
        .await
        .unwrap()
        .expect("the next job is claimed");
    assert_eq!(job.build_id, kept);
    let status: String = fx
        .app
        .state
        .db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT status FROM apalis.jobs WHERE id = $1",
            vec![task_id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "status")
        .unwrap();
    assert_eq!(status, "Done");
}

/// `/fail` のリース検証と `failed` 化の間に孤児回収・再 claim が割り込んでも、
/// 新しい runner のビルドは壊れない（ジョブ行のロック下で検証する）。
#[tokio::test(flavor = "multi_thread")]
async fn a_late_fail_racing_a_reclaim_leaves_the_new_lease_alone() {
    use job::runner_protocol::RunnerClientError;
    use sea_orm::TransactionTrait;

    let fx = external_only().await;
    let tenant_path = format!("/v1/tenants/{}/runners", fx.project.tenant_id);
    let (_, token, _) = create_runner(&fx.app, &tenant_path, "racer").await;
    let build_id = fx.queue_build("race001", bundle_zip("#ff0000", 0)).await;
    let client = runner_client(&fx.app, &token);
    let zombie = client.register().await.unwrap();
    let job = client.poll(&zombie.worker_id).await.unwrap().expect("job");
    let live = client.register().await.unwrap();

    // 孤児回収→再 claim と同じ書き換えを、ジョブ行を掴んだまま行う。
    let txn = fx.app.state.db.begin().await.unwrap();
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT id FROM apalis.jobs WHERE id = $1 FOR UPDATE",
        vec![job.task_id.clone().into()],
    ))
    .await
    .unwrap();
    let late_fail = tokio::spawn({
        let client = client.clone();
        let worker_id = zombie.worker_id.clone();
        let task_id = job.task_id.clone();
        async move {
            client
                .fail(
                    &worker_id,
                    &task_id,
                    "late".into(),
                    entity::builds::BuildFailureOrigin::Vrt,
                    "render_internal",
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE apalis.jobs SET lock_by = $2 WHERE id = $1",
        vec![job.task_id.clone().into(), live.worker_id.clone().into()],
    ))
    .await
    .unwrap();
    txn.commit().await.unwrap();

    assert!(matches!(
        late_fail.await.unwrap(),
        Err(RunnerClientError::LeaseLost)
    ));
    let build = fx.build(build_id).await;
    assert_eq!(build.status, entity::builds::BuildStatus::Rendering);
    assert!(
        !fx.logs(build_id)
            .await
            .iter()
            .any(|line| line.contains("late")),
        "the zombie's failure must not be recorded"
    );
}

/// 1 件のジョブだけを渡す偽の API（wiremock）。`storybook` が `/storybook` の応答。
async fn fake_runner_api(storybook: wiremock::ResponseTemplate) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/runner/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "worker_id": "http-runner:fake",
            "runner_id": Uuid::new_v4(),
            "runner_name": "fake",
            "tenant_id": null,
            "heartbeat_interval_secs": 30,
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/runner/poll"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": "task-1",
            "build_id": Uuid::new_v4(),
            "only_story_ids": null,
            "baseline_names": [],
            "viewport_width": 320,
            "viewport_height": 240,
            "emulate_reduced_motion": false,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/runner/poll"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/runner/jobs/task-1/storybook"))
        .respond_with(storybook)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// 偽の API に runner を `run_for` だけ繋ぎ、送られた `/fail` の本文を返す。
async fn fail_reports_from(
    server: &wiremock::MockServer,
    timeout: Duration,
    run_for: Duration,
) -> (Vec<Value>, usize) {
    let mut config =
        job::runner_protocol::HttpRunnerConfig::new(&server.uri(), "rnr_fake", "unused");
    config.poll_interval = Duration::from_millis(100);
    config.render_build_timeout = timeout;
    let (stop, rx) = watch::channel(false);
    let runner = tokio::spawn(job::runner_protocol::run_http_runner(config, rx));
    tokio::time::sleep(run_for).await;
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(10), runner)
        .await
        .expect("the runner stops")
        .unwrap()
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let fails = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/runner/jobs/task-1/fail")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let polls = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/runner/poll")
        .count();
    (fails, polls)
}

/// API の一時的な不調（5xx・通信断）でビルドを `failed` に確定させない。
/// `/fail` は送らず `/poll` に戻り、ジョブはサーバー側で `Pending` へ戻る。
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_api_error_does_not_fail_the_build() {
    let server = fake_runner_api(wiremock::ResponseTemplate::new(502)).await;
    let (fails, polls) =
        fail_reports_from(&server, Duration::from_secs(60), Duration::from_millis(800)).await;
    assert!(fails.is_empty(), "{fails:?}");
    assert!(polls >= 2, "the runner keeps polling ({polls})");
}

/// スクリーンショットの保存・流用の API が 502 を返しても `/fail` を送らず、取り直す。
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_error_while_storing_screenshots_does_not_fail_the_build() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let Some(chromium) = service::render::discover_chromium() else {
        eprintln!("SKIP storing screenshots over a failing API: no chromium found.");
        return;
    };
    for (endpoint, only_story_ids) in [("screenshots", Value::Null), ("reuse", json!([]))] {
        let server =
            fake_runner_api(ResponseTemplate::new(200).set_body_bytes(bundle_zip("#ff0000", 0)))
                .await;
        // 実サーバーと同じく、戻されたジョブを毎回の /poll で渡し直す。
        Mock::given(method("POST"))
            .and(path("/v1/runner/poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "task_id": "task-1",
                "build_id": Uuid::new_v4(),
                "only_story_ids": only_story_ids,
                "baseline_names": ["Demo/Box/Red", "Demo/Box/Blue"],
                "viewport_width": 320,
                "viewport_height": 240,
                "emulate_reduced_motion": false,
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let endpoint_path = format!("/v1/runner/jobs/task-1/{endpoint}");
        Mock::given(method("POST"))
            .and(path(endpoint_path.clone()))
            .respond_with(ResponseTemplate::new(502))
            .with_priority(1)
            .mount(&server)
            .await;

        let mut config =
            job::runner_protocol::HttpRunnerConfig::new(&server.uri(), "rnr_fake", &chromium);
        config.poll_interval = Duration::from_millis(100);
        let (stop, rx) = watch::channel(false);
        let runner = tokio::spawn(job::runner_protocol::run_http_runner(config, rx));

        let count = |requests: &[wiremock::Request], path: &str| {
            requests.iter().filter(|r| r.url.path() == path).count()
        };
        // ジョブは 1 件ずつ処理するので、2 回目の /poll は最初のジョブを終えた後になる。
        tokio::time::timeout(POLL_TIMEOUT, async {
            while count(
                &server.received_requests().await.unwrap(),
                "/v1/runner/poll",
            ) < 2
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the runner polls again");
        let _ = stop.send(true);
        tokio::time::timeout(POLL_TIMEOUT, runner)
            .await
            .expect("the runner stops")
            .unwrap()
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(count(&requests, &endpoint_path) >= 1, "{endpoint}");
        assert_eq!(
            count(&requests, "/v1/runner/jobs/task-1/fail"),
            0,
            "{endpoint}"
        );
    }
}

/// 撮影中の通信断のあとも `poll_interval` を待ってから取り直す。待たないと、
/// サーバーが同じジョブを渡し続ける間に一瞬で連続失敗の上限に達して落ちる。
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_waits_before_retrying_a_job_it_lost_contact_on() {
    use wiremock::matchers::{method, path};

    let server = fake_runner_api(wiremock::ResponseTemplate::new(502)).await;
    // 実サーバーと同じく、戻されたジョブを毎回の /poll で渡し直す。
    wiremock::Mock::given(method("POST"))
        .and(path("/v1/runner/poll"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "task_id": "task-1",
            "build_id": Uuid::new_v4(),
            "only_story_ids": null,
            "baseline_names": [],
            "viewport_width": 320,
            "viewport_height": 240,
            "emulate_reduced_motion": false,
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    // fail_reports_from は runner が正常に止まることも確かめる（上限で落ちたら panic）。
    let (fails, polls) =
        fail_reports_from(&server, Duration::from_secs(60), Duration::from_millis(500)).await;
    assert!(fails.is_empty(), "{fails:?}");
    assert!((2..=7).contains(&polls), "polls are paced ({polls})");
}

/// ビルド全体の上限はバンドルの取得も含めて claim から数える。
#[tokio::test(flavor = "multi_thread")]
async fn the_render_timeout_covers_the_bundle_download() {
    let server = fake_runner_api(
        wiremock::ResponseTemplate::new(200)
            .set_body_bytes(b"not a zip".to_vec())
            .set_delay(Duration::from_secs(3)),
    )
    .await;
    let (fails, _) =
        fail_reports_from(&server, Duration::from_secs(1), Duration::from_millis(2000)).await;
    assert_eq!(fails.len(), 1, "{fails:?}");
    assert_eq!(fails[0]["failure_code"], "render_timeout", "{fails:?}");
}

/// サービス管理者は OAuth 連携の不変 ID で照合する。同じユーザー名で先に登録した
/// 別人は管理者にならず、本人はユーザー名がずれても管理者のままになる。
#[tokio::test(flavor = "multi_thread")]
async fn a_lookalike_username_does_not_make_a_service_admin() {
    let app = TestApp::new_with(TestAppOptions {
        test_login: true,
        oauth_user_is_service_admin: true,
        ..TestAppOptions::default()
    })
    .await;
    let res = app
        .post_json(
            "/v1/auth/test-login",
            json!({ "username": app.provider.username }),
        )
        .await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let me: Value = app.get("/v1/users/me").await.json().await.unwrap();
    assert_eq!(me["username"], app.provider.username.as_str());
    assert_eq!(me["is_service_admin"], false, "{me}");
    assert_eq!(app.get("/v1/runners").await.status(), StatusCode::FORBIDDEN);

    assert!(app.login_via_oauth().await.status().is_redirection());
    let me: Value = app.get("/v1/users/me").await.json().await.unwrap();
    assert_ne!(me["username"], app.provider.username.as_str(), "{me}");
    assert_eq!(me["is_service_admin"], true, "{me}");
    assert_eq!(app.get("/v1/runners").await.status(), StatusCode::OK);
}
