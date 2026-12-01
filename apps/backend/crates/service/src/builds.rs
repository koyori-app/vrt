//! ビルドのライフサイクル管理。
//!
//! 状態遷移は [`transition`] に一本化し、不正な遷移は必ず [`AppError::Conflict`] にする。
//! 承認 ([`approve_build`]) はプロジェクト行を `SELECT ... FOR UPDATE` で直列化してから
//! baseline を作るため、同一プロジェクトの並行承認でも baseline が競合しない。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use chrono::Utc;
use futures::{StreamExt, TryStreamExt};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DbBackend, EntityTrait, Iterable, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    Statement, prelude::Uuid,
};

use common::db::with_transaction;
use common::error::AppError;
use common::validation::ScreenshotName;
use entity::{
    baseline_entries, baselines, builds, builds::BuildMode, builds::BuildStatus, comparisons,
    comparisons::ComparisonStatus, comparisons::ReviewStatus, projects, screenshots,
};

use crate::approval::{self, ApproveOptions, ComparisonFacts};
use crate::storage::StorageBackend;

/// エラーメッセージに並べる story 名の上限。超過分は件数だけ示す。
const MAX_REPORTED_NAMES: usize = 10;

/// request 内の storage read 数だけを抑える上限。decode メモリは request 数ではなく
/// screenshots のプロセス全体 weighted semaphore が decoded bytes 単位で制御する。
const BASELINE_STORAGE_READ_CONCURRENCY: usize = 8;

static APPROVAL_PREFLIGHT_LOCKS: LazyLock<Mutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 同じ build への並行 approve が同じ全 shot を重複 download/decode しないための
/// process-local single-flight。build lock を待たず、重い preflight より前に取得する。
fn approval_preflight_lock(build_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = APPROVAL_PREFLIGHT_LOCKS
        .lock()
        .expect("approval preflight lock registry poisoned");
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&build_id).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(build_id, Arc::downgrade(&lock));
    lock
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShotVerificationSnapshot {
    id: Uuid,
    storage_key: String,
    content_hash: Option<String>,
}

impl From<&screenshots::Model> for ShotVerificationSnapshot {
    fn from(shot: &screenshots::Model) -> Self {
        Self {
            id: shot.id,
            storage_key: shot.storage_key.clone(),
            content_hash: shot.content_hash.clone(),
        }
    }
}

fn shot_verification_snapshot(shots: &[screenshots::Model]) -> Vec<ShotVerificationSnapshot> {
    let mut snapshot: Vec<_> = shots.iter().map(ShotVerificationSnapshot::from).collect();
    snapshot.sort_by_key(|shot| shot.id);
    snapshot
}

/// 重い storage I/O・SHA-256・full decode は DB transaction の外で行う。
async fn verify_baseline_candidates(
    storage: &Arc<dyn StorageBackend>,
    shots: &[screenshots::Model],
) -> Result<HashMap<Uuid, String>, AppError> {
    futures::stream::iter(shots.iter().cloned().map(|shot| {
        let storage = Arc::clone(storage);
        async move {
            let verified = crate::screenshots::verify_baseline_candidate(
                &storage,
                &shot.storage_key,
                shot.content_hash.as_deref(),
            )
            .await
            .map_err(AppError::Internal)?;
            Ok::<_, AppError>((shot.id, verified))
        }
    }))
    .buffer_unordered(BASELINE_STORAGE_READ_CONCURRENCY)
    .try_collect()
    .await
}

/// ビルド一覧のデフォルト件数。
pub const DEFAULT_LIST_LIMIT: u64 = 30;
/// ビルド一覧の最大件数。
pub const MAX_LIST_LIMIT: u64 = 100;

/// 集計済みの比較結果カウント。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BuildCounts {
    pub total: i32,
    pub changed: i32,
    pub added: i32,
    pub removed: i32,
    pub unchanged: i32,
    pub content_hash_skipped: i32,
}

impl BuildCounts {
    /// 差分（changed / added / removed）が 1 件でもあるか。
    pub fn has_differences(self) -> bool {
        self.changed > 0 || self.added > 0 || self.removed > 0
    }
}

/// プロジェクト内で欠番のないビルド番号を払い出す。
///
/// task の `project_task_counters` と同じ upsert パターン。
/// `INSERT ... ON CONFLICT DO UPDATE SET counter = counter + 1 RETURNING counter` は
/// 1 ステートメントで行ロックまで完結するため、並行 INSERT でも番号が飛ばない。
pub async fn next_build_number<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
) -> Result<i64, AppError> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO project_build_counters (project_id, counter)
            VALUES ($1, 1)
            ON CONFLICT (project_id) DO UPDATE
                SET counter = project_build_counters.counter + 1
            RETURNING counter
            "#,
            vec![project_id.into()],
        ))
        .await?
        .ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("build counter upsert returned no row"))
        })?;

    Ok(row.try_get_by_index::<i64>(0)?)
}

/// 新しいビルドを `pending` で作成する。
///
/// `mode` は入力形式。`storybook` のときは screenshot のアップロードを受け付けず、
/// 代わりに `POST /v1/ci/builds/{id}/storybook` でバンドルを受け取る。
///
/// ## baseline はここでは固定しない
///
/// `baseline_id` は作成時には常に NULL のまま。作成時に固定すると、作成から
/// finalize まで時間の空いたビルド（例: 他ブランチの fallback baseline を使う
/// feature ビルド）が、その間に前進した最新 baseline と比較できなくなる。
/// 固定は部分撮影の計画が確定した時点——screenshots モードは
/// [`attach_capture_plan`]、storybook モードは finalize の `only_story_ids`——
/// でだけ行い、それ以外は従来どおり比較ジョブが比較時点の最新を解決する。
#[allow(clippy::too_many_arguments)]
pub async fn create_build<C: ConnectionTrait>(
    db: &C,
    project: &projects::Model,
    branch: String,
    commit_sha: String,
    commit_message: Option<String>,
    pull_request_number: Option<i32>,
    mode: BuildMode,
) -> Result<builds::Model, AppError> {
    if branch.trim().is_empty() {
        return Err(AppError::BadRequestDetail("branch is required".into()));
    }
    if commit_sha.trim().is_empty() {
        return Err(AppError::BadRequestDetail("commit_sha is required".into()));
    }

    let number = next_build_number(db, project.id).await?;

    Ok(builds::ActiveModel {
        id: Set(Uuid::new_v4()),
        project_id: Set(project.id),
        number: Set(number),
        branch: Set(branch),
        commit_sha: Set(commit_sha),
        commit_message: Set(commit_message),
        pull_request_number: Set(pull_request_number),
        status: Set(BuildStatus::Pending),
        mode: Set(mode),
        storybook_key: Set(None),
        baseline_id: Set(None),
        capture_plan: Set(None),
        total_count: Set(0),
        changed_count: Set(0),
        added_count: Set(0),
        removed_count: Set(0),
        unchanged_count: Set(0),
        content_hash_skipped_count: Set(0),
        error_message: Set(None),
        failure_origin: Set(None),
        failure_code: Set(None),
        approval_evidence: Set(None),
        approved_by: Set(None),
        approved_at: Set(None),
        created_at: Set(Utc::now().fixed_offset()),
        completed_at: Set(None),
        recompare_requested_at: Set(None),
        claimed_by: Set(None),
    }
    .insert(db)
    .await?)
}

/// ビルドを ID で取得する。
pub async fn get_build<C: ConnectionTrait>(
    db: &C,
    build_id: Uuid,
) -> Result<builds::Model, AppError> {
    builds::Entity::find_by_id(build_id)
        .one(db)
        .await?
        .ok_or(AppError::NotFound)
}

/// レンダリングを claim した runner 名を記録する。
pub async fn set_claimed_by<C: ConnectionTrait>(
    db: &C,
    build_id: Uuid,
    claimed_by: String,
) -> Result<(), AppError> {
    builds::Entity::update_many()
        .col_expr(
            builds::Column::ClaimedBy,
            sea_orm::sea_query::Expr::value(claimed_by),
        )
        .filter(builds::Column::Id.eq(build_id))
        .exec(db)
        .await?;
    Ok(())
}

/// プロジェクトのビルド一覧（新しい順）。
pub async fn list_builds<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
    limit: u64,
    offset: u64,
) -> Result<Vec<builds::Model>, AppError> {
    Ok(builds::Entity::find()
        .filter(builds::Column::ProjectId.eq(project_id))
        .order_by_desc(builds::Column::Number)
        .limit(limit.clamp(1, MAX_LIST_LIMIT))
        .offset(offset)
        .all(db)
        .await?)
}

/// ビルドが実際に比較した baseline の系譜。
///
/// `source_build_*` は保持期間によって昇格元ビルドが削除済みなら `None` だが、
/// baseline 自体の branch は残る。UI はこの情報だけを使い、Git の親子関係を
/// 推測せずに VRT 上の正確な派生元を描く。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildBaselineSource {
    pub branch: String,
    pub source_build_id: Option<Uuid>,
    pub source_build_number: Option<i64>,
}

/// 一覧に含まれる各ビルドの baseline 昇格元をまとめて解決する。
///
/// baseline と昇格元 build をそれぞれ一括取得し、ビルド数に比例した N+1 query を
/// 避ける。返り値のキーは baseline ではなく一覧側の build ID。
pub async fn baseline_sources_for_builds<C: ConnectionTrait>(
    db: &C,
    list: &[builds::Model],
) -> Result<HashMap<Uuid, BuildBaselineSource>, AppError> {
    let baseline_ids = list
        .iter()
        .filter_map(|build| build.baseline_id)
        .collect::<HashSet<_>>();
    if baseline_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let baseline_rows = baselines::Entity::find()
        .filter(baselines::Column::Id.is_in(baseline_ids))
        .all(db)
        .await?;
    let source_ids = baseline_rows
        .iter()
        .filter_map(|baseline| baseline.source_build_id)
        .collect::<HashSet<_>>();
    let source_builds = if source_ids.is_empty() {
        Vec::new()
    } else {
        builds::Entity::find()
            .filter(builds::Column::Id.is_in(source_ids))
            .all(db)
            .await?
    };
    let source_builds = source_builds
        .into_iter()
        .map(|build| (build.id, build))
        .collect::<HashMap<_, _>>();
    let baselines = baseline_rows
        .into_iter()
        .map(|baseline| (baseline.id, baseline))
        .collect::<HashMap<_, _>>();

    Ok(list
        .iter()
        .filter_map(|build| {
            let baseline = baselines.get(&build.baseline_id?)?;
            let source = baseline
                .source_build_id
                .and_then(|source_id| source_builds.get(&source_id));
            Some((
                build.id,
                BuildBaselineSource {
                    branch: baseline.branch.clone(),
                    source_build_id: source.map(|source| source.id),
                    source_build_number: source.map(|source| source.number),
                },
            ))
        })
        .collect())
}

/// プロジェクト内のビルド番号でビルドを取得する。
///
/// `(project_id, number)` は一意。UI の `/builds/{number}` 表示が一覧を舐めずに済むように使う。
pub async fn get_build_by_number<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
    number: i64,
) -> Result<builds::Model, AppError> {
    builds::Entity::find()
        .filter(builds::Column::ProjectId.eq(project_id))
        .filter(builds::Column::Number.eq(number))
        .one(db)
        .await?
        .ok_or(AppError::NotFound)
}

/// プロジェクトのビルド総数（ページネーション用）。
pub async fn count_builds<C: ConnectionTrait>(db: &C, project_id: Uuid) -> Result<u64, AppError> {
    Ok(builds::Entity::find()
        .filter(builds::Column::ProjectId.eq(project_id))
        .count(db)
        .await?)
}

/// 状態遷移。許可されていない遷移は [`AppError::Conflict`]。
///
/// パイプラインが完走した状態（passed / changes_detected / failed）に入るときに
/// `completed_at` を打つ。承認・却下では触らない
/// （セマンティクスは [`BuildStatus::completes_pipeline`] 参照）。
pub async fn transition<C: ConnectionTrait>(
    db: &C,
    build: builds::Model,
    to: BuildStatus,
) -> Result<builds::Model, AppError> {
    if !build.status.can_transition_to(to) {
        return Err(AppError::Conflict);
    }

    let mut active: builds::ActiveModel = build.into();
    active.status = Set(to);
    if to.completes_pipeline() {
        active.completed_at = Set(Some(Utc::now().fixed_offset()));
        // 再比較の由来印はパイプラインが完走した時点で用済み。残しておくと
        // 次に queued へ入ったビルドが「再比較の取りこぼし」に見えてしまう。
        active.recompare_requested_at = Set(None);
    }
    Ok(active.update(db).await?)
}

/// finalize: `pending → queued`。ジョブ投入は呼び出し側（ハンドラ）が行い、
/// compare worker が取得した時点で `processing` へ進める。
pub async fn finalize<C: ConnectionTrait>(
    db: &C,
    build: builds::Model,
) -> Result<builds::Model, AppError> {
    transition(db, build, BuildStatus::Queued).await
}

/// screenshots モードの部分アップロード計画。
///
/// [`attach_capture_plan`] が撮影開始前に `builds.capture_plan` へ書き込む。
/// finalize と比較ジョブの「今回撮る集合」は必ずこの保存値から来る——
/// finalize 時の自己申告（`captured_names`）を出所にすると、撮影が全滅した
/// ときに空の申告と空のアップロードが循環一致して偽 PASS になるためである。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CapturePlan {
    /// 今回撮影（アップロード）するスクリーンショット名。
    pub selected_names: Vec<String>,
    /// 現時点で存在する全スクリーンショット名（現行 index の写し）。
    /// baseline にあってここに無い名前は「消滅した」とみなし、流用せず
    /// `removed` として報告する。
    pub manifest_names: Vec<String>,
}

impl CapturePlan {
    pub fn selected_set(&self) -> HashSet<&str> {
        self.selected_names.iter().map(String::as_str).collect()
    }

    pub fn manifest_set(&self) -> HashSet<&str> {
        self.manifest_names.iter().map(String::as_str).collect()
    }
}

/// ビルドに保存された部分アップロード計画を取り出す。
///
/// `None` は計画なし（全撮影）。サーバー自身が書いた値なので、壊れた形は
/// データ破損として即エラーにする（黙って全撮影に読み替えると、計画外の
/// baseline エントリが removed になり誤承認で消える）。
pub fn capture_plan(build: &builds::Model) -> Result<Option<CapturePlan>, AppError> {
    let Some(value) = &build.capture_plan else {
        return Ok(None);
    };
    let plan: CapturePlan = serde_json::from_value(value.clone()).map_err(|e| {
        AppError::Internal(anyhow::anyhow!(
            "build {} has a malformed capture_plan ({e})",
            build.id
        ))
    })?;
    Ok(Some(plan))
}

/// 部分アップロード計画をビルドへ保存し、比較 baseline を固定する。
///
/// 循環（撮影結果から計画を逆算する偽 PASS）を断つため、計画は
/// **スクリーンショットを 1 枚もアップロードしていない pending ビルド**にしか
/// 添付できない。また計画の起点にした baseline（`planned_baseline_commit_sha`）が
/// いまも最新であることを確認してから `baseline_id` に固定する。作成〜計画の間に
/// baseline が動いていた場合は 409 で拒否し、クライアントに再計画させる。
///
/// 「アップロード無し」「pending」「計画未添付」の検査と計画の書き込みは、
/// build 行ロック（[`crate::review_lock::build`]）を取ったトランザクション内で
/// 行う。ロック無しでは、検査と書き込みの間に並行アップロードが割り込み、
/// 「アップロード済みなら 409」の逆算防止が素通りしうる
/// （アップロード側も同じ行ロックで直列化される: [`crate::screenshots::store_ci_screenshot`]）。
pub async fn attach_capture_plan(
    db: &DatabaseConnection,
    build: builds::Model,
    project: &projects::Model,
    selected_names: Vec<ScreenshotName>,
    manifest_names: Vec<ScreenshotName>,
    planned_baseline_commit_sha: &str,
) -> Result<builds::Model, AppError> {
    // 名前の規則（空白拒否・255 バイト上限）は ScreenshotName に一本化してあり、
    // ここへは検証済みの型しか入らない。計画・アップロード・finalize は名前の
    // 文字列一致で突き合わせるため、計画側だけ規則が緩いと「計画には載るのに
    // アップロードできない名前」ができ、そのビルドは永久に finalize できない。
    //
    // DB 状態に依存しない検証はロックの外で済ませる。
    let selected: std::collections::BTreeSet<String> = selected_names
        .into_iter()
        .map(ScreenshotName::into_string)
        .collect();
    let manifest: std::collections::BTreeSet<String> = manifest_names
        .into_iter()
        .map(ScreenshotName::into_string)
        .collect();
    let outside: Vec<&String> = selected.difference(&manifest).take(10).collect();
    if !outside.is_empty() {
        return Err(AppError::BadRequestDetail(format!(
            "selected_names must be a subset of manifest_names \
             (selected but not in the manifest: {outside:?})"
        )));
    }

    let build_id = build.id;
    let planned_baseline_commit_sha = planned_baseline_commit_sha.to_string();
    // `project` 引数はロック外で読んだスナップショット。baseline 解決には後段で
    // FOR UPDATE し直した行を使うので、ここでは捨てて id 参照だけ残す。
    let _ = project;
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // ロック順 1（build）。ここで取り直した行の状態が正。
            let build = crate::review_lock::build(txn, build_id).await?;

            if build.mode != BuildMode::Screenshots {
                return Err(AppError::BadRequestDetail(
                    "a capture plan applies to screenshots-mode builds only; \
                     storybook-mode builds narrow the capture set via only_story_ids at finalize"
                        .into(),
                ));
            }
            if build.status != BuildStatus::Pending {
                return Err(AppError::Conflict);
            }
            if build.capture_plan.is_some() {
                return Err(AppError::ConflictDetail(
                    "a capture plan is already attached to this build".into(),
                ));
            }
            if !crate::screenshots::list_for_build(txn, build.id)
                .await?
                .is_empty()
            {
                return Err(AppError::ConflictDetail(
                    "screenshots were already uploaded; the capture plan must be attached \
                     before any upload so the selection cannot be derived from what happened \
                     to be captured"
                        .into(),
                ));
            }

            // ロック順 2（project）。承認経路（[`approve_build`]）と同じ
            // `build -> project` の順で FOR UPDATE する。これで「baseline を進める
            // 承認」との間に直列点ができ、下の baseline 読み取りと固定の間に
            // 別 build の承認が新しい baseline を作れなくなる（固定後に古い
            // baseline を掴んだまま契約を破る競合を断つ）。
            let project = crate::review_lock::project(txn, build.project_id).await?;

            // 計画の起点 baseline を検証してから固定する。ロックを取ったあとに
            // 読むので、並行承認との間に隙間は無い。
            let Some(baseline) = crate::baselines::latest_for(txn, &project, &build.branch).await?
            else {
                return Err(AppError::ConflictDetail(
                    "no baseline exists for this branch yet; there is nothing to carry forward. \
                     capture and upload all stories instead of attaching a plan"
                        .into(),
                ));
            };
            let current_sha = baseline_source_commit_sha(txn, &baseline).await?;
            if current_sha.as_deref() != Some(planned_baseline_commit_sha.as_str()) {
                return Err(AppError::ConflictDetail(format!(
                    "the baseline moved after this plan was computed \
                     (planned against {planned_baseline_commit_sha}, current {}). \
                     re-run the plan against the current baseline.",
                    current_sha.as_deref().unwrap_or("none")
                )));
            }

            // 命名規則の不一致検出: baseline が非空・manifest も非空なのに名前が
            // 1 件も重ならない計画は、「story が全部消えた」のではなく命名の付け方が
            // 変わった（例: PNG パス由来の `mobile/home` で育てた baseline に
            // story ID の manifest を当てた）とみなして拒否する。素通しすると
            // baseline の全エントリが removed になり、比較自体は成功扱いで進むため
            // 命名のずれに気づけない。
            //
            // 正当な「story を全部削除した」ケースは manifest_names が空になるので
            // このガードには当たらない（1 件でも story が残っていて命名が合っていれば
            // 交差は必ず 1 以上になる）。部分的な改名は removed + added として
            // 差分に見えるので、ここでは全滅だけを設定ミスとして扱う。
            let baseline_names: Vec<String> = crate::baselines::entries(txn, baseline.id)
                .await?
                .into_iter()
                .map(|e| e.name)
                .collect();
            if !baseline_names.is_empty()
                && !manifest.is_empty()
                && !baseline_names.iter().any(|n| manifest.contains(n))
            {
                return Err(AppError::BadRequestDetail(format!(
                    "none of the baseline's {} entries appear in manifest_names; \
                     this looks like a naming-scheme mismatch (e.g. a baseline built from \
                     PNG paths vs. a manifest of story IDs), not a deletion of every story. \
                     attaching this plan would silently mark every baseline entry as removed. \
                     if the naming scheme changed, rebuild the baseline once with a full \
                     capture (no plan) under the new names, then resume partial uploads",
                    baseline_names.len()
                )));
            }

            // 新規 story（manifest にあり baseline に無い）の選択漏れ検出:
            // 新規 story には流用元（carry-forward の引き継ぎ元）が無いため、
            // selected から漏れるとアップロードも流用もされず、比較結果の
            // どこにも現れない——CI の選択ロジックにバグがあると、新規 story が
            // `added` として報告されないままレビュー可視性ゼロで PASS しうる。
            // `selected ⊇ manifest ∖ baseline` を要求して 400 で気づかせる。
            // 正当な部分撮影（既存 story の絞り込み）はこの検査に当たらない——
            // 既存 story は baseline にあるので差集合に入らない。
            let baseline_set: HashSet<&str> = baseline_names.iter().map(String::as_str).collect();
            let unselected_new: Vec<&String> = manifest
                .iter()
                .filter(|name| !baseline_set.contains(name.as_str()) && !selected.contains(*name))
                .collect();
            if !unselected_new.is_empty() {
                let shown: Vec<&&String> = unselected_new.iter().take(MAX_REPORTED_NAMES).collect();
                return Err(AppError::BadRequestDetail(format!(
                    "{} new screenshot(s) exist in manifest_names but not in the baseline, \
                     yet are missing from selected_names: {shown:?}. a new screenshot has \
                     nothing to carry forward, so leaving it unselected would drop it from \
                     the comparison entirely (it would never be reported as added). \
                     select every name in manifest_names that the baseline does not have",
                    unselected_new.len()
                )));
            }

            let mut active: builds::ActiveModel = build.into();
            active.baseline_id = Set(Some(baseline.id));
            active.capture_plan = Set(Some(
                serde_json::to_value(CapturePlan {
                    selected_names: selected.into_iter().collect(),
                    manifest_names: manifest.into_iter().collect(),
                })
                .map_err(|e| AppError::Internal(anyhow::anyhow!("serialize capture plan: {e}")))?,
            ));
            Ok(active.update(txn).await?)
        })
    })
    .await
}

/// screenshots モードの finalize。
///
/// 部分アップロードの「今回撮る集合」は finalize の申告ではなく、撮影前に
/// [`attach_capture_plan`] で保存された計画から取る。`captured_names` は
/// 後方互換のための任意のクロスチェックで、渡された場合は保存済み計画と
/// 完全一致しなければ拒否する。計画なしのビルドに `captured_names` を渡すのも
/// 拒否する——申告だけの部分アップロードは、撮影が全滅したときに
/// 「空の申告 == 空のアップロード」が成立して偽 PASS になるためである。
///
/// 「計画 == アップロード」検査と `pending → queued` 遷移は build 行ロック
/// （[`crate::review_lock::build`]）を取ったトランザクション内で行う。
/// アップロード・計画添付も同じ行ロックを取るため、検査と遷移の間に
/// アップロードや計画の変更が割り込むことはない（比較ジョブ側の再検証は
/// 多重防御として残る）。
pub async fn finalize_screenshots(
    db: &DatabaseConnection,
    build: builds::Model,
    captured_names: Option<Vec<ScreenshotName>>,
) -> Result<builds::Model, AppError> {
    let build_id = build.id;
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // ロック順 1（build のみ）。計画・状態はこの取り直した行を正とする。
            let build = crate::review_lock::build(txn, build_id).await?;
            // pending 再確認（storybook 側の finalize と同じ位置づけ）。
            // 遷移表だけを頼りにすると、`changes_detected` / `passed` からも
            // queued へ戻れるようになった時点で **finalize の再送が
            // 事実上の再比較になってしまう**——CI トークン（Member）で、
            // 部分撮影の除外も baseline_id のリセットも通さずに。
            if build.status != BuildStatus::Pending {
                return Err(AppError::Conflict);
            }
            let plan = capture_plan(&build)?;
            match &plan {
                None => {
                    if captured_names.is_some() {
                        return Err(AppError::BadRequestDetail(
                            "captured_names requires a capture plan attached via \
                             POST /v1/ci/builds/{id}/plan before uploading; a partial upload \
                             declared only at finalize cannot be trusted (an empty declaration \
                             would match an empty upload even when every capture failed)"
                                .into(),
                        ));
                    }
                }
                Some(plan) => {
                    let selected: std::collections::BTreeSet<String> =
                        plan.selected_names.iter().cloned().collect();

                    // 任意のクロスチェック: 申告が来たら保存済み計画と一致すること。
                    if let Some(names) = captured_names {
                        let declared: std::collections::BTreeSet<String> = names
                            .into_iter()
                            .map(ScreenshotName::into_string)
                            .collect();
                        if declared != selected {
                            let missing: Vec<&String> =
                                selected.difference(&declared).take(10).collect();
                            let extra: Vec<&String> =
                                declared.difference(&selected).take(10).collect();
                            return Err(AppError::BadRequestDetail(format!(
                                "captured_names does not match the capture plan attached to this build \
                                 (planned but not declared: {missing:?}; declared but not planned: {extra:?})"
                            )));
                        }
                    }

                    // 計画した集合が 1 枚残らずアップロードされていること。欠けを黙って
                    // baseline 流用に回すと、撮影の失敗が「差分なし」に化ける。
                    let uploaded: std::collections::BTreeSet<String> =
                        crate::screenshots::list_for_build(txn, build.id)
                            .await?
                            .into_iter()
                            .map(|s| s.name)
                            .collect();
                    if uploaded != selected {
                        let missing: Vec<&String> =
                            selected.difference(&uploaded).take(10).collect();
                        let extra: Vec<&String> =
                            uploaded.difference(&selected).take(10).collect();
                        return Err(AppError::BadRequestDetail(format!(
                            "the uploaded screenshots do not match the capture plan \
                             (planned but not uploaded: {missing:?}; uploaded but not planned: {extra:?})"
                        )));
                    }
                }
            }
            transition(txn, build, BuildStatus::Queued).await
        })
    })
    .await
}

/// baseline の「昇格元ビルドのコミット SHA」を解決する。
///
/// 昇格元ビルドが記録されていない・削除済みなら `None`。
pub async fn baseline_source_commit_sha<C: ConnectionTrait>(
    db: &C,
    baseline: &baselines::Model,
) -> Result<Option<String>, AppError> {
    let Some(source_build_id) = baseline.source_build_id else {
        return Ok(None);
    };
    match get_build(db, source_build_id).await {
        Ok(source) => Ok(Some(source.commit_sha)),
        Err(AppError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// ビルドに固定された baseline の「昇格元ビルドのコミット SHA」を解決する。
///
/// baseline が固定されていない、または昇格元ビルドが削除済みなら `None`。
pub async fn pinned_baseline_commit_sha<C: ConnectionTrait>(
    db: &C,
    build: &builds::Model,
) -> Result<Option<String>, AppError> {
    let Some(baseline_id) = build.baseline_id else {
        return Ok(None);
    };
    let baseline = crate::baselines::get_baseline(db, baseline_id).await?;
    baseline_source_commit_sha(db, &baseline).await
}

/// このブランチの「いまの」baseline のコミット SHA（固定はしない）。
///
/// ビルド作成レスポンスの `baseline_commit_sha` 用。クライアントはこれを起点に
/// 撮り直し範囲を計画し、計画を固定するとき（capture plan の添付 /
/// storybook の only_story_ids finalize）に同じ値を渡して照合させる。
pub async fn current_baseline_commit_sha<C: ConnectionTrait>(
    db: &C,
    project: &projects::Model,
    branch: &str,
) -> Result<Option<String>, AppError> {
    let Some(baseline) = crate::baselines::latest_for(db, project, branch).await? else {
        return Ok(None);
    };
    baseline_source_commit_sha(db, &baseline).await
}

/// storybook モードの finalize: `pending → queued`。
///
/// バンドルが未アップロードなら 400（`RenderBuildJob` が拾うものが無いため）。
/// ジョブ投入は呼び出し側（ハンドラ）が行う。
///
/// 部分レンダリング（`only_story_ids`）のときは
/// `pin_expected_baseline_commit_sha` に、クライアントが差分計画の起点にした
/// baseline の昇格元コミット SHA を渡す。その baseline がいまも最新である
/// ことを確認してから `baseline_id` に固定する。ずれていれば拒否し、
/// 再計画させる（流用画像と比較対象が計画と別の baseline になるのを
/// finalize 時点で断つ）。baseline が無いのに部分レンダリングを要求された
/// 場合も拒否する（流用元が無い）。
///
/// 「pending 再確認 → SHA 照合 → pin → 遷移」は build 行ロック
/// （[`crate::review_lock::build`]）を取った 1 トランザクション内で行う。
/// pending 再確認を pin より先に置くことで、リトライで届いた 2 度目の
/// finalize は baseline_id に触れる前に 409 で弾かれる——ロック無しで
/// pin を先に単独コミットすると、その間に別ビルドの承認で baseline が
/// 前進していた場合、2 度目の finalize が SHA 照合を通過して baseline_id を
/// 新 baseline へ上書きし、本体は 409 でもレンダリング・比較ジョブは
/// 以後その新 baseline を読んでしまう（計画の根拠と比較相手のズレ）。
pub async fn finalize_storybook(
    db: &DatabaseConnection,
    build: builds::Model,
    project: &projects::Model,
    pin_expected_baseline_commit_sha: Option<String>,
) -> Result<builds::Model, AppError> {
    let build_id = build.id;
    // `project` 引数はロック外で読んだスナップショット。baseline 解決には後段で
    // FOR UPDATE し直した行を使うので、ここでは捨てて id 参照だけ残す。
    let _ = project;
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // ロック順 1（build）。状態はこの取り直した行を正とする。
            let build = crate::review_lock::build(txn, build_id).await?;

            if build.storybook_key.is_none() {
                return Err(AppError::BadRequestDetail(
                    "storybook bundle has not been uploaded for this build".into(),
                ));
            }
            // pending 再確認は pin より先。2 度目の finalize はここで止まり、
            // baseline_id を上書きできない。
            if build.status != BuildStatus::Pending {
                return Err(AppError::Conflict);
            }

            let build = match pin_expected_baseline_commit_sha {
                None => build,
                Some(expected) => {
                    // ロック順 2（project）。承認経路（[`approve_build`]）と同じ
                    // `build -> project` の順で FOR UPDATE する。baseline を読む前に
                    // ロックを取ることで、SHA 照合から baseline_id 固定までの間に
                    // 別 build の承認が新しい baseline を作れなくする（流用画像と
                    // 比較対象が計画と別の baseline になるのを断つ）。
                    let project = crate::review_lock::project(txn, build.project_id).await?;
                    let Some(baseline) =
                        crate::baselines::latest_for(txn, &project, &build.branch).await?
                    else {
                        return Err(AppError::BadRequestDetail(
                            "only_story_ids was provided but no baseline exists for this \
                             branch; there is nothing to reuse. finalize without \
                             only_story_ids to capture all stories"
                                .into(),
                        ));
                    };
                    let current_sha = baseline_source_commit_sha(txn, &baseline).await?;
                    if current_sha.as_deref() != Some(expected.as_str()) {
                        // 「baseline が動いた（再計画で解消）」は plan 添付
                        // （attach_capture_plan）と同じく 409 に揃える。
                        return Err(AppError::ConflictDetail(format!(
                            "expected_baseline_commit_sha does not match the current baseline \
                             (expected {expected}, current {}). \
                             re-plan against the current baseline.",
                            current_sha.as_deref().unwrap_or("none")
                        )));
                    }
                    let mut active: builds::ActiveModel = build.into();
                    active.baseline_id = Set(Some(baseline.id));
                    active.update(txn).await?
                }
            };

            transition(txn, build, BuildStatus::Queued).await
        })
    })
    .await
}

/// アップロードされた Storybook バンドルのストレージキーを記録する。
///
/// 1 ビルドにつき 1 本だけ。既に記録済みなら [`AppError::Conflict`]。
pub async fn attach_storybook_bundle<C: ConnectionTrait>(
    db: &C,
    build: builds::Model,
    key: String,
) -> Result<builds::Model, AppError> {
    if build.mode != BuildMode::Storybook {
        return Err(AppError::Conflict);
    }
    if build.status != BuildStatus::Pending {
        return Err(AppError::Conflict);
    }
    if build.storybook_key.is_some() {
        return Err(AppError::Conflict);
    }

    let mut active: builds::ActiveModel = build.into();
    active.storybook_key = Set(Some(key));
    Ok(active.update(db).await?)
}

/// 比較結果のカウントを集計して build に書き戻す。
///
/// 失敗情報（`error_message` / `failure_origin` / `failure_code`）もここで消す。
/// 比較を最後まで走らせたビルドに前回の失敗が残っていると、結果が
/// `changes_detected` なのに失敗として表示される。これは机上の話ではない:
/// 同じビルドに比較ジョブが二重に入ると、後着が `(build_id, name)` の UNIQUE で
/// 落ちて失敗情報を書き、その後に先着が完走してこの関数へ来る。
pub async fn apply_counts<C: ConnectionTrait>(
    db: &C,
    build: builds::Model,
    counts: BuildCounts,
    baseline_id: Option<Uuid>,
) -> Result<builds::Model, AppError> {
    let mut active: builds::ActiveModel = build.into();
    active.error_message = Set(None);
    active.failure_origin = Set(None);
    active.failure_code = Set(None);
    active.total_count = Set(counts.total);
    active.changed_count = Set(counts.changed);
    active.added_count = Set(counts.added);
    active.removed_count = Set(counts.removed);
    active.unchanged_count = Set(counts.unchanged);
    active.content_hash_skipped_count = Set(counts.content_hash_skipped);
    active.baseline_id = Set(baseline_id);
    Ok(active.update(db).await?)
}

/// `mark_failed` が上書きしてよい進行中の状態。
///
/// 列挙を手で持たず「終端でもパイプライン完走でもない」から導く。状態を増やしたとき
/// 既定で書ける側に入れるため——手で足す形だと足し忘れがそのまま `mark_failed` の
/// 黙った no-op になり、進行中のまま残ったビルドを [`retry_failed`] でも回収できない。
fn failable_statuses() -> Vec<BuildStatus> {
    BuildStatus::iter()
        .filter(|status| !status.is_terminal() && !status.completes_pipeline())
        .collect()
}

/// ジョブが回復不能なエラーで落ちたときの終着点。
///
/// 既にパイプラインが完走した状態（終端 + `changes_detected`）なら何もしない。
/// 終端の除外はリトライ時の二重書き込み防止で、`changes_detected` の除外は
/// **完走した結果を後から来たジョブの失敗で潰さない**ため——同じビルドに比較
/// ジョブが二重に入ると、後着が `(build_id, name)` の UNIQUE で落ちる。ここを
/// 素通しすると、先着が確定させたレビュー待ちの結果が `failed` に化ける。
///
/// 逆に `queued` / `rendering` / `processing` には従来どおり書く。ここまで
/// no-op にすると、状態遷移の書き込み自体が失敗したジョブがビルドを進行中の
/// まま残し、`failed` を入口とする [`retry_failed`] でも回収できなくなる。
///
/// この判定は呼び出し側のスナップショットではなく `UPDATE` の `WHERE` に埋める。
/// 重複した比較ジョブは先着のトランザクションが COMMIT する前に読んだ行——つまり
/// まだ `queued` の行——を持って落ちてくるので、読みで判定すると先着が確定させた
/// 結果を後着の `failed` が上書きしてしまう。
///
/// 再比較の由来印もここで消す。失敗経路は [`transition`] を通らないため、
/// 残したままだと [`retry_failed`] を経た `queued` が「再比較の取りこぼし」に
/// 見え、描画待ちのビルドへ比較ジョブが撃ち込まれる。
pub async fn mark_failed<C: ConnectionTrait>(
    db: &C,
    build: builds::Model,
    message: String,
    failure_origin: builds::BuildFailureOrigin,
    failure_code: impl Into<String>,
) -> Result<builds::Model, AppError> {
    let build_id = build.id;
    let result = builds::Entity::update_many()
        .col_expr(
            builds::Column::Status,
            sea_orm::sea_query::Expr::value(BuildStatus::Failed),
        )
        .col_expr(
            builds::Column::ErrorMessage,
            sea_orm::sea_query::Expr::value(message.clone()),
        )
        .col_expr(
            builds::Column::FailureOrigin,
            sea_orm::sea_query::Expr::value(failure_origin),
        )
        .col_expr(
            builds::Column::FailureCode,
            sea_orm::sea_query::Expr::value(failure_code.into()),
        )
        .col_expr(
            builds::Column::CompletedAt,
            sea_orm::sea_query::Expr::value(Utc::now().fixed_offset()),
        )
        .col_expr(
            builds::Column::RecompareRequestedAt,
            sea_orm::sea_query::Expr::value(None::<chrono::DateTime<chrono::FixedOffset>>),
        )
        .filter(builds::Column::Id.eq(build_id))
        .filter(builds::Column::Status.is_in(failable_statuses()))
        .exec(db)
        .await?;

    if result.rows_affected == 0 {
        tracing::warn!(
            build_id = %build_id,
            status = ?build.status,
            %message,
            "skipped marking a build failed: its pipeline already finished"
        );
    }
    get_build(db, build_id).await
}

/// 失敗ビルドの再実行でパイプラインのどこからやり直すか。
///
/// ジョブ投入はハンドラ側の責務（finalize と同じ分担）なので、遷移だけ行い
/// 「どのジョブを投入すべきか」をこの型で返す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryTarget {
    /// storybook モード: バンドルの再レンダリングから（`RenderBuildJob`）。
    Render,
    /// screenshots モード: アップロード済みスクリーンショットの比較から
    /// （`CompareBuildJob`）。
    Compare,
}

/// 失敗（`failed`）ビルドをパイプラインの先頭へ戻す。ジョブ投入は
/// 呼び出し側（ハンドラ）が戻り値の [`RetryTarget`] に従って行う。
///
/// - storybook モード → `queued`（worker が取得後 `rendering` へ進み、
///   バンドルから全ストーリーを撮り直す。
///   部分撮影計画（capture plan）付きのビルドでも再実行は全撮影——計画の
///   story ID はビルドに保存されておらず復元できないため。計画が固定した
///   baseline と manifest は残るので、比較の正しさ（removed 判定・比較先）は
///   保たれる。流用のはずだった story も撮り直すだけで、決定的レンダリングの
///   前提では同じ絵になる）
/// - screenshots モード → `queued`（worker が取得後 `processing` へ進む。
///   PNG はアップロード済みなので、比較だけやり直す）
///
/// 前回の結果はクリアする: `error_message` / 失敗分類 / `completed_at` / 差分カウント。
/// comparisons / screenshots の途中結果は各ジョブが開始時に自分で捨てる
/// （リトライ安全性の既存設計）ので、ここでは触らない。
///
/// `failed` 以外は 409（再実行の入口は failed だけ——進行中の二重投入も、
/// レビュー済み結果の破壊もこの一点で防ぐ）。storybook モードでバンドルが
/// 未アップロード（`storybook_key` 無し）の failed ビルドも 409。
///
/// 検査と遷移は build 行ロック（[`crate::review_lock::build`]）を取った
/// 1 トランザクション内で行う（finalize / plan 添付と同じ流儀）。呼び出し側の
/// スナップショットで検査すると retry の併走が両方 200 になり、同じビルドへ
/// ジョブが二重投入される——2 本目はロック下の再読込で `queued` を見て
/// 409 に倒れる。
pub async fn retry_failed(
    db: &DatabaseConnection,
    build_id: Uuid,
) -> Result<(builds::Model, RetryTarget), AppError> {
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // ロック順 1（build のみ）。状態はこの取り直した行を正とする。
            let build = crate::review_lock::build(txn, build_id).await?;
            if build.status != BuildStatus::Failed {
                return Err(AppError::ConflictDetail(format!(
                    "only failed builds can be retried (build is {})",
                    serde_json::to_value(build.status)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("{:?}", build.status))
                )));
            }
            let target = match build.mode {
                BuildMode::Storybook => {
                    if build.storybook_key.is_none() {
                        return Err(AppError::ConflictDetail(
                            "this build has no storybook bundle to re-render \
                             (it failed before the bundle was uploaded)"
                                .into(),
                        ));
                    }
                    RetryTarget::Render
                }
                BuildMode::Screenshots => RetryTarget::Compare,
            };
            // 遷移表（`can_transition_to`）にもこの向きが載っていることを、
            // 一本化の規約どおり release でも検査する。
            if !build.status.can_transition_to(BuildStatus::Queued) {
                return Err(AppError::Conflict);
            }

            let mut active: builds::ActiveModel = build.into();
            active.status = Set(BuildStatus::Queued);
            active.error_message = Set(None);
            active.failure_origin = Set(None);
            active.failure_code = Set(None);
            active.completed_at = Set(None);
            // 再比較の由来印は queued を出るときに消えるのが原則だが、失敗経路は
            // `transition` を通らないので retry のここでも消す。残すと、比較が
            // 失敗した再比較ビルドが由来印付きの queued に戻り、描画待ちのまま
            // 回収経路の比較ジョブを受け入れてしまう。
            active.recompare_requested_at = Set(None);
            // 再実行は別の runner が claim し直すので、前回の記録を消す。
            active.claimed_by = Set(None);
            active.total_count = Set(0);
            active.changed_count = Set(0);
            active.added_count = Set(0);
            active.removed_count = Set(0);
            active.unchanged_count = Set(0);
            active.content_hash_skipped_count = Set(0);
            Ok((active.update(txn).await?, target))
        })
    })
    .await
}

/// 再比較で `queued` へ戻したビルドが、ジョブの再投入を受け付けない期間（秒）。
///
/// 再投入の受け付け（[`recompare`] の `queued` 経路）は、ジョブ投入の失敗や
/// ワーカーの入れ替えで `queued` のまま止まったビルドを救うためのもので、
/// 連打の受け皿ではない。この期間を置くことで、普通に処理待ちしている
/// ビルドへ比較ジョブが二重に積まれるのを防ぐ。
const RECOMPARE_REQUEUE_COOLDOWN_SECS: i64 = 60;

/// 比較が済んだビルドを、現行 baseline と突き合わせ直す。ジョブ投入は
/// 呼び出し側（ハンドラ）が行う（finalize / retry と同じ分担）。
///
/// ## なぜ要るか
///
/// ビルドがレビューを待っている間に別のビルドが承認されると baseline が動く。
/// 動いた後の承認は「baseline moved」で 409 になる（[`approve_build`]）ので
/// 事故は起きないが、そのビルドを救う手立てが **CI からの作り直し** しか無かった。
/// 撮影済みのスクリーンショットは残っているので、比較だけやり直せば足りる。
///
/// ## 対象
///
/// - `changes_detected` / `passed`: 比較が完走したビルド。ここから `queued` へ戻す
/// - `queued` かつ再比較の由来印付き: 再投入だけ行う（下記の回収経路）
/// - それ以外は 409。`approved` / `rejected` を含めないのは、確定したレビュー結果を
///   破壊しないため（再比較は比較行を作り直すので、承認・却下の記録が消える）
///
/// ## 部分撮影ビルドを弾く理由
///
/// 部分撮影（storybook の `only_story_ids` / screenshots の capture plan）は、
/// 撮らなかった story を**旧 baseline の PNG の複製**で埋める。この複製を新しい
/// baseline と比較すると、撮ってもいない story に差分が出る。さらにそれを承認すると
/// 全スクリーンショットが baseline へ昇格するため、**旧 baseline の絵が新しい
/// baseline へ焼き付く**（誰もレビューしていない巻き戻し）。複製を捨てて撮り直す
/// こともできない——選択集合は旧 baseline との差分から決めた計画の産物で、
/// baseline が動いた時点でその前提が崩れているためである（計画の添付が
/// [`attach_capture_plan`] で 409 になるのと同じ理屈）。
///
/// ## baseline が動いていないときは 409
///
/// 再比較は比較行を作り直す＝**進行中のレビューを捨てる**操作なので、結果が
/// 変わらないと分かっている場合は実行しない。
///
/// ## 回収経路（`queued` の受け付け）
///
/// ジョブ投入の失敗や、再比較を知らない旧ワーカーがジョブを取りこぼした場合、
/// ビルドは `queued` のまま止まる。`failed` ではないので [`retry_failed`] では
/// 拾えない。そこで、**再比較が付けた由来印
/// （`recompare_requested_at`）がある `queued`** に限って再投入を受け付ける。
/// 由来印なしの `queued`（finalize 直後・retry 直後）を受け付けてはならない——
/// storybook のレンダリング待ちに比較ジョブを撃ち込むと、
/// 「screenshots 0 枚 vs baseline = 全 removed」を確定させてしまう。
pub async fn recompare(db: &DatabaseConnection, build_id: Uuid) -> Result<builds::Model, AppError> {
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // ロック順 1（build のみ）。状態はこの取り直した行を正とする。
            // 承認・却下・別の再比較との併走は、この行ロックで直列化される。
            let build = crate::review_lock::build(txn, build_id).await?;

            // 回収経路: 既に再比較で queued にしてあるビルドは、遷移もリセットも
            // せずジョブだけ積み直す。
            if build.status == BuildStatus::Queued {
                let Some(requested_at) = build.recompare_requested_at else {
                    return Err(AppError::ConflictDetail(format!(
                        "cannot recompare: build #{} is queued and has not been compared yet; \
                         wait for the current run to finish.",
                        build.number
                    )));
                };
                let waited = Utc::now().fixed_offset() - requested_at;
                if waited < chrono::Duration::seconds(RECOMPARE_REQUEUE_COOLDOWN_SECS) {
                    return Err(AppError::ConflictDetail(format!(
                        "cannot recompare: build #{} was already queued for recomparison \
                         {}s ago; wait at least {}s before requeueing it.",
                        build.number,
                        waited.num_seconds().max(0),
                        RECOMPARE_REQUEUE_COOLDOWN_SECS
                    )));
                }
                tracing::warn!(
                    build_id = %build.id,
                    number = build.number,
                    waited_secs = waited.num_seconds(),
                    "requeueing a recompare job for a build stuck in queued"
                );
                // 由来印を打ち直して、次の再投入までまた待たせる。据え置くと
                // 一度期限が切れたビルドは叩くたびにジョブが積まれてしまう。
                let mut active: builds::ActiveModel = build.into();
                active.recompare_requested_at = Set(Some(Utc::now().fixed_offset()));
                return Ok(active.update(txn).await?);
            }

            if !matches!(
                build.status,
                BuildStatus::ChangesDetected | BuildStatus::Passed
            ) {
                return Err(AppError::ConflictDetail(format!(
                    "cannot recompare: build #{} has status {:?}; only builds whose comparison \
                     already finished (changes_detected / passed) can be compared again.",
                    build.number, build.status
                )));
            }

            // 部分撮影ビルドの除外。判定は「旧 baseline から複製した
            // スクリーンショットが混ざっているか」そのもの。
            let shots = crate::screenshots::list_for_build(txn, build.id).await?;
            if shots.iter().any(crate::screenshots::is_reused) {
                return Err(AppError::ConflictDetail(format!(
                    "cannot recompare: build #{} carries screenshots copied from the baseline \
                     it was planned against (partial capture). comparing those copies with a \
                     different baseline would report changes for stories this build never \
                     captured; create a new build planned against the current baseline instead.",
                    build.number
                )));
            }

            // baseline が動いていないなら、やり直しても同じ結果になる。
            let project = crate::projects::get_project(txn, build.project_id).await?;
            let current = crate::baselines::latest_for(txn, &project, &build.branch).await?;
            let current_id = current.as_ref().map(|baseline| baseline.id);
            if build.baseline_id == current_id {
                return Err(AppError::ConflictDetail(format!(
                    "cannot recompare: build #{} was already compared against the current \
                     baseline, so nothing would change. recomparing would only discard the \
                     reviews recorded on this build.",
                    build.number
                )));
            }

            // 遷移表（`can_transition_to`）にもこの向きが載っていることを、
            // 一本化の規約どおり release でも検査する。
            if !build.status.can_transition_to(BuildStatus::Queued) {
                return Err(AppError::Conflict);
            }

            let mut active: builds::ActiveModel = build.into();
            active.status = Set(BuildStatus::Queued);
            // 由来印。回収経路（上）がこれを見て、finalize 直後の queued と区別する。
            active.recompare_requested_at = Set(Some(Utc::now().fixed_offset()));
            // 比較ジョブは `baseline_id` が埋まっているとそれを使う。前回の比較で
            // 書き戻された値を消さないと、同じ baseline と比べ直すだけになる。
            active.baseline_id = Set(None);
            active.error_message = Set(None);
            active.failure_origin = Set(None);
            active.failure_code = Set(None);
            active.completed_at = Set(None);
            active.total_count = Set(0);
            active.changed_count = Set(0);
            active.added_count = Set(0);
            active.removed_count = Set(0);
            active.unchanged_count = Set(0);
            active.content_hash_skipped_count = Set(0);
            Ok(active.update(txn).await?)
        })
    })
    .await
}

/// レビュー待ち（`review_status = pending` かつ人手判断が要る）の比較件数。
pub async fn pending_review_count<C: ConnectionTrait>(
    db: &C,
    build_id: Uuid,
) -> Result<u64, AppError> {
    Ok(comparisons::Entity::find()
        .filter(comparisons::Column::BuildId.eq(build_id))
        .filter(comparisons::Column::ReviewStatus.eq(ReviewStatus::Pending))
        .filter(comparisons::Column::Status.is_not_in([ComparisonStatus::Unchanged]))
        .count(db)
        .await?)
}

/// ビルドを承認し、そのビルドの全スクリーンショットを新しい baseline に昇格する。
///
/// 承認ガード（すべて [`AppError::ConflictDetail`] で 409 を返す）:
///
/// 1. **却下の焼き付き防止**: 却下された比較が 1 件でも残っていれば承認しない。
///    却下したスクリーンショットを baseline に昇格させると、以降そのズレが「正」になる
/// 2. **baseline の巻き戻り防止**: 比較に使った baseline がいまも最新であることを確認する。
///    古いビルドを後追いで承認すると、新しい baseline が古い画像で上書きされる。
///    意図的な巻き戻しだけは `accept_revert` で別経路として許可し、証跡を残す
/// 3. **消滅の一括承認防止**: `force` は `removed` を巻き込まない。story の消滅は
///    `accept_removals` を明示したときだけ通し、さらに現行 baseline の
///    manifest と今回のスクリーンショットを突き合わせて、説明のつかない欠落を止める
/// 4. **比較失敗の焼き付き防止**: `force` は `failed` を巻き込まない。画像破損などで
///    比較できなかった結果は `accept_failures` を明示したときだけ通す
///
/// `options.force` が無いときは、レビュー待ちの比較が残っているだけで 409。
///
/// トランザクション内でプロジェクト行を `SELECT ... FOR UPDATE` してから baseline を作る。
/// これにより同一プロジェクトの並行承認が直列化され、`baselines` の
/// `(project_id, branch, created_at DESC)` 先頭が確定する。
pub async fn approve_build(
    db: &DatabaseConnection,
    storage: &Arc<dyn StorageBackend>,
    build: builds::Model,
    reviewer_id: Uuid,
    options: ApproveOptions,
) -> Result<builds::Model, AppError> {
    if !(build.status.can_transition_to(BuildStatus::Approved)
        || options.accept_revert && build.status == BuildStatus::Approved)
    {
        return Err(AppError::ConflictDetail(format!(
            "cannot approve: build #{} has status {:?}, which cannot transition to approved; \
             an already approved older build may be restored with accept_revert; otherwise wait \
             for processing to finish or create a new build.",
            build.number, build.status
        )));
    }

    let preflight_lock = approval_preflight_lock(build.id);
    let _single_flight = preflight_lock.lock().await;

    // storage I/O・SHA-256・full decode は、build/project の排他ロックを取る前に
    // bounded parallel で済ませる。後続 transaction では、この検証が依存した
    // build 状態・baseline ID・shot の ID/key/hash 集合を読み直して TOCTOU を閉じる。
    let preflight_build = get_build(db, build.id).await?;
    if !(preflight_build
        .status
        .can_transition_to(BuildStatus::Approved)
        || options.accept_revert && preflight_build.status == BuildStatus::Approved)
    {
        return Err(AppError::Conflict);
    }
    let preflight_project = projects::Entity::find_by_id(preflight_build.project_id)
        .one(db)
        .await?
        .ok_or(AppError::NotFound)?;
    let preflight_current =
        crate::baselines::latest_for(db, &preflight_project, &preflight_build.branch).await?;
    let preflight_current_id = preflight_current.as_ref().map(|baseline| baseline.id);
    let preflight_shots = screenshots::Entity::find()
        .filter(screenshots::Column::BuildId.eq(preflight_build.id))
        .order_by_asc(screenshots::Column::Name)
        .all(db)
        .await?;
    let preflight_shot_snapshot = shot_verification_snapshot(&preflight_shots);
    let verified_by_shot = verify_baseline_candidates(storage, &preflight_shots).await?;

    with_transaction(db, move |txn| {
        Box::pin(async move {
            // 三つのレビュー判断経路で共通の順序（build -> project）を使う。
            // build は同一 build の比較レビュー/承認/却下を直列化し、project は異なる
            // build の baseline 昇格だけを直列化する。規約は review_lock に集約してある。
            let build = crate::review_lock::build(txn, build.id).await?;
            if build.status != preflight_build.status
                || !(build.status.can_transition_to(BuildStatus::Approved)
                    || options.accept_revert && build.status == BuildStatus::Approved)
            {
                return Err(AppError::ConflictDetail(format!(
                    "cannot approve: build #{} now has status {:?}, which cannot transition to \
                     approved; refresh the build before retrying.",
                    build.number, build.status
                )));
            }
            // 状態の等値だけでは、preflight の最中に再比較が一巡したケースを
            // 捕まえられない（`changes_detected` → 再比較 → `changes_detected`）。
            // 比較行はすべて作り直され、レビューは pending に戻っているので、
            // ここを素通しすると `force` 承認が**画面に出ていなかった比較**を
            // まとめて承認してしまう。完走のたびに必ず動く `completed_at` で塞ぐ。
            if build.completed_at != preflight_build.completed_at {
                return Err(AppError::ConflictDetail(format!(
                    "cannot approve: build #{} was compared again while its screenshots were \
                     being verified; review the new comparisons before approving.",
                    build.number
                )));
            }
            let project = crate::review_lock::project(txn, build.project_id).await?;

            // 現行 baseline より古いビルドの承認を拒否する。
            // 比較ジョブが使ったのと同じ解決規則（同一ブランチ → デフォルトブランチ）で
            // 「いまの baseline」を引き直し、比較時点のものと一致するか確かめる。
            // ロックを取ったあとに読むので、並行承認との間に隙間は無い。
            let current = crate::baselines::latest_for(txn, &project, &build.branch).await?;

            if current.as_ref().map(|baseline| baseline.id) != preflight_current_id {
                return Err(AppError::ConflictDetail(
                    "cannot approve: the baseline moved while screenshot integrity was being \
                     verified. retry approval against the current baseline."
                        .to_string(),
                ));
            }

            let mut reverted_from_build = None;
            let mut baseline_source_missing = false;
            if let Some(baseline) = &current
                && baseline.branch == build.branch
            {
                if let Some(source_build_id) = baseline.source_build_id {
                    if source_build_id != build.id {
                        let source_number = match get_build(txn, source_build_id).await {
                            Ok(source) => Some(source.number),
                            Err(AppError::NotFound) => {
                                baseline_source_missing = true;
                                None
                            }
                            Err(error) => return Err(error),
                        };
                        if let Some(source_number) = source_number
                            && approval::is_older_than_baseline_source(
                                build.number,
                                Some(source_number),
                            )
                        {
                            if options.accept_revert {
                                reverted_from_build = Some(source_number);
                            } else {
                                return Err(AppError::ConflictDetail(format!(
                                    "cannot approve: build #{} is older than the current baseline \
                                     (created from build #{}); to intentionally restore this build, \
                                     retry with accept_revert; otherwise re-run it against the current \
                                     baseline.",
                                    build.number, source_number
                                )));
                            }
                        }
                    }
                } else {
                    // Retention や旧データで source が無い baseline は、通常承認には使えるが
                    // 世代の前後関係を証明できないため revert 判定には使わない。
                    baseline_source_missing = true;
                }
            }

            if options.accept_revert && reverted_from_build.is_none() {
                if baseline_source_missing {
                    return Err(AppError::ConflictDetail(
                        "cannot approve: accept_revert was provided, but the current baseline \
                         source build is no longer retained, so the revert cannot be verified; \
                         re-run this build against the current baseline."
                            .to_string(),
                    ));
                }
                return Err(AppError::ConflictDetail(
                    "cannot approve: accept_revert was provided, but this approval is not a \
                     revert to an older build; retry without accept_revert."
                        .to_string(),
                ));
            }

            if reverted_from_build.is_none()
                && !approval::baseline_is_current(
                    build.baseline_id,
                    current.as_ref().map(|b| b.id),
                )
            {
                if baseline_source_missing {
                    return Err(AppError::ConflictDetail(
                        "cannot approve: the baseline moved and its source build is no longer \
                         retained, so the build ordering cannot be verified; re-run this build \
                         against the current baseline."
                            .to_string(),
                    ));
                }
                return Err(AppError::ConflictDetail(
                    "cannot approve: the baseline moved after this build was compared; \
                     re-run the build so it is compared against the current baseline."
                        .to_string(),
                ));
            }

            let mut facts = load_comparison_facts(txn, build.id).await?;

            let accepted_removals = if options.force && options.accept_removals {
                approval::pending_names_with_status(&facts, ComparisonStatus::Removed)
            } else {
                Vec::new()
            };
            let accepted_failures = if options.force && options.accept_failures {
                approval::pending_names_with_status(&facts, ComparisonStatus::Failed)
            } else {
                Vec::new()
            };

            // 却下された比較があれば baseline を更新しない。
            let rejected = approval::rejected_names(&facts);
            if !rejected.is_empty() {
                return Err(AppError::ConflictDetail(format!(
                    "cannot approve: {} comparison(s) are rejected: {}; \
                     reject the build, or re-review these comparisons as approved.",
                    rejected.len(),
                    approval::summarize_names(&rejected, MAX_REPORTED_NAMES)
                )));
            }

            // 未レビューの削除・比較失敗を一括承認の対象から除く。
            let blocking = approval::blocking_pending_names(&facts, options);
            if !blocking.is_empty() {
                let hint = if options.force {
                    "story removals require accept_removals; failed comparisons require accept_failures"
                } else {
                    "review them, or set force to bulk-approve"
                };
                return Err(AppError::ConflictDetail(format!(
                    "cannot approve: {} comparison(s) are still awaiting review: {}; {hint}.",
                    blocking.len(),
                    approval::summarize_names(&blocking, MAX_REPORTED_NAMES)
                )));
            }

            if options.force {
                approve_all_pending(txn, build.id, reviewer_id, options).await?;
                facts = load_comparison_facts(txn, build.id).await?;
            }

            let now = Utc::now().fixed_offset();

            // このビルドの全スクリーンショットを新 baseline のエントリにする。
            let shots = screenshots::Entity::find()
                .filter(screenshots::Column::BuildId.eq(build.id))
                .order_by_asc(screenshots::Column::Name)
                .all(txn)
                .await?;

            if shot_verification_snapshot(&shots) != preflight_shot_snapshot {
                return Err(AppError::ConflictDetail(
                    "cannot approve: the screenshot set changed while its stored objects were \
                     being verified. retry approval."
                        .to_string(),
                ));
            }

            // 現行 baseline から予期せず欠落した story を検出する。
            // 「消えてよい」と承認された story 以外が今回のビルドから欠けていたら、
            // 撮影漏れ・アップロード失敗と区別がつかないので承認しない。
            let mut removed_by_revert = Vec::new();
            if let Some(baseline) = &current {
                let baseline_names: Vec<String> = crate::baselines::entries(txn, baseline.id)
                    .await?
                    .into_iter()
                    .map(|entry| entry.name)
                    .collect();
                let shot_names: HashSet<String> =
                    shots.iter().map(|shot| shot.name.clone()).collect();

                // 実際の世代巻き戻しに限り、新しい baseline で追加された story は
                // 古い build の比較に removal として存在し得ないため、専用の証跡で許可する。
                if reverted_from_build.is_some() {
                    removed_by_revert = baseline_names
                        .iter()
                        .filter(|name| !shot_names.contains(*name))
                        .cloned()
                        .collect();
                    removed_by_revert.sort();
                }
                let mut allowed_missing = approval::approved_missing_names(&facts);
                allowed_missing.extend(removed_by_revert.iter().cloned());
                let missing = approval::unexpected_missing_names(
                    &baseline_names,
                    &shot_names,
                    &allowed_missing,
                );
                if !missing.is_empty() {
                    return Err(AppError::ConflictDetail(format!(
                        "cannot approve: {} story/stories in the current baseline are missing \
                         from this build without an approved removal: {}; \
                         re-run the build, review the removals explicitly, or use force with \
                         accept_removals after confirming every removal.",
                        missing.len(),
                        approval::summarize_names(&missing, MAX_REPORTED_NAMES)
                    )));
                }
            }

            let baseline = baselines::ActiveModel {
                id: Set(Uuid::new_v4()),
                project_id: Set(build.project_id),
                branch: Set(build.branch.clone()),
                source_build_id: Set(Some(build.id)),
                created_at: Set(now),
            }
            .insert(txn)
            .await?;

            for shot in shots {
                // marker は transaction 外で検証した時点の健全性だけを示す。
                // 上の snapshot 再確認により、検証対象と挿入対象の取り違えを防ぐ。
                // marker 後の欠損・破損は比較時の実体 hash 再照合で検出する。
                let verified_content_hash = verified_by_shot.get(&shot.id).cloned().ok_or_else(
                    || {
                        AppError::Internal(anyhow::anyhow!(
                            "verified baseline candidate missing for screenshot {}",
                            shot.id
                        ))
                    },
                )?;
                baseline_entries::ActiveModel {
                    id: Set(Uuid::new_v4()),
                    baseline_id: Set(baseline.id),
                    name: Set(shot.name),
                    storage_key: Set(shot.storage_key),
                    width: Set(shot.width),
                    height: Set(shot.height),
                    // pre-migration screenshot の NULL を新 baseline へ伝播させない。
                    // full decode 済み実体から得た hash と marker を同じ値で保存する。
                    content_hash: Set(Some(verified_content_hash.clone())),
                    verified_content_hash: Set(Some(verified_content_hash)),
                }
                .insert(txn)
                .await?;
            }

            // 承認時刻は `approved_at`。`completed_at`（自動処理が終わった時刻）は
            // 比較フェーズで打ったものを保持する。未設定の古い行だけ埋める。
            let backfill = build.completed_at.is_none();
            let build_number = build.number;
            let previous_approval_evidence = build.approval_evidence.clone();
            let superseded_approved_by = build.approved_by;
            let superseded_approved_at = build.approved_at;
            let mut active: builds::ActiveModel = build.into();
            active.status = Set(BuildStatus::Approved);
            active.approved_by = Set(Some(reviewer_id));
            active.approved_at = Set(Some(now));
            // 通常承認は専用列だけを更新し、evidence を作らない。明示的な例外操作
            // （revert/removal/failure の受容）だけを監査履歴へ追記する。
            if reverted_from_build.is_some()
                || !accepted_removals.is_empty()
                || !accepted_failures.is_empty()
            {
                let mut evidence = serde_json::json!({
                    "accepted_removals": accepted_removals,
                    "accepted_failures": accepted_failures,
                    "removed_by_revert": removed_by_revert,
                    "reverted_from_build": reverted_from_build,
                    // 対象番号は巻き戻し時だけ意味を持つ。map で暗黙に流用しない。
                    "reverted_to_build": if reverted_from_build.is_some() {
                        Some(build_number)
                    } else {
                        None
                    },
                });
                if reverted_from_build.is_some()
                    && let Some(fields) = evidence.as_object_mut()
                {
                    // Approved build の再承認で上書きされる元の承認情報を、同じ
                    // revert イベントから復元できるようにする。
                    fields.insert(
                        "superseded_approved_by".to_string(),
                        serde_json::json!(superseded_approved_by),
                    );
                    fields.insert(
                        "superseded_approved_at".to_string(),
                        serde_json::json!(superseded_approved_at),
                    );
                }
                active.approval_evidence = Set(Some(append_approval_evidence(
                    previous_approval_evidence,
                    evidence,
                )));
            }
            if backfill {
                active.completed_at = Set(Some(now));
            }
            Ok(active.update(txn).await?)
        })
    })
    .await
}

/// 承認証跡は操作ごとの配列として保持し、再承認で過去の判断を失わない。
/// 単一 object で保存済みの行も、次回更新時に履歴の先頭要素として移行する。
fn append_approval_evidence(
    previous: Option<serde_json::Value>,
    evidence: serde_json::Value,
) -> serde_json::Value {
    match previous {
        None => serde_json::Value::Array(vec![evidence]),
        Some(serde_json::Value::Array(mut entries)) => {
            entries.push(evidence);
            serde_json::Value::Array(entries)
        }
        Some(legacy) => serde_json::Value::Array(vec![legacy, evidence]),
    }
}

/// 承認判定に使う比較の情報を読み込む。
async fn load_comparison_facts<C: ConnectionTrait>(
    db: &C,
    build_id: Uuid,
) -> Result<Vec<ComparisonFacts>, AppError> {
    Ok(crate::comparisons::list_for_build(db, build_id)
        .await?
        .iter()
        .map(ComparisonFacts::from)
        .collect())
}

/// 未レビューの比較をまとめて approved にする（一括承認）。
///
/// `removed` / `failed` は各専用フラグを明示したときだけ対象に含める。
async fn approve_all_pending<C: ConnectionTrait>(
    db: &C,
    build_id: Uuid,
    reviewer_id: Uuid,
    options: ApproveOptions,
) -> Result<(), AppError> {
    let bulk_statuses: Vec<ComparisonStatus> = [
        ComparisonStatus::Changed,
        ComparisonStatus::Added,
        ComparisonStatus::Removed,
        ComparisonStatus::Failed,
    ]
    .into_iter()
    .filter(|status| approval::is_bulk_approvable(*status, options))
    .collect();
    if bulk_statuses.is_empty() {
        return Ok(());
    }

    let now = Utc::now().fixed_offset();
    comparisons::Entity::update_many()
        .filter(comparisons::Column::Status.is_in(bulk_statuses))
        .col_expr(
            comparisons::Column::ReviewStatus,
            sea_orm::sea_query::Expr::value(ReviewStatus::Approved),
        )
        .col_expr(
            comparisons::Column::ReviewedBy,
            sea_orm::sea_query::Expr::value(reviewer_id),
        )
        .col_expr(
            comparisons::Column::ReviewedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .col_expr(
            comparisons::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(comparisons::Column::BuildId.eq(build_id))
        .filter(comparisons::Column::ReviewStatus.eq(ReviewStatus::Pending))
        .exec(db)
        .await?;
    Ok(())
}

/// ビルドを却下する（baseline は更新しない）。
pub async fn reject_build(
    db: &DatabaseConnection,
    build: builds::Model,
    reviewer_id: Uuid,
) -> Result<builds::Model, AppError> {
    if !build.status.can_transition_to(BuildStatus::Rejected) {
        return Err(AppError::ConflictDetail(format!(
            "cannot reject: build #{} has status {:?}, which cannot transition to rejected. \
             Only a build with detected changes can be rejected.",
            build.number, build.status
        )));
    }
    with_transaction(db, move |txn| {
        Box::pin(async move {
            // comparison review / approve と同じ build 行を最初にロックし、状態を読み直す。
            let build = crate::review_lock::build(txn, build.id).await?;
            if !build.status.can_transition_to(BuildStatus::Rejected) {
                return Err(AppError::Conflict);
            }

            let now = Utc::now().fixed_offset();
            let build_id = build.id;

            // 却下は比較フェーズの完了時刻を動かさない（承認と同じ方針）。
            // 却下の時刻は比較ごとの `reviewed_at` に残る。
            let backfill = build.completed_at.is_none();
            let mut active: builds::ActiveModel = build.into();
            active.status = Set(BuildStatus::Rejected);
            if backfill {
                active.completed_at = Set(Some(now));
            }
            let updated = active.update(txn).await?;

            // 未レビューの比較は同じ transaction 内で rejected に倒す。
            comparisons::Entity::update_many()
                .col_expr(
                    comparisons::Column::ReviewStatus,
                    sea_orm::sea_query::Expr::value(ReviewStatus::Rejected),
                )
                .col_expr(
                    comparisons::Column::ReviewedBy,
                    sea_orm::sea_query::Expr::value(reviewer_id),
                )
                .col_expr(
                    comparisons::Column::ReviewedAt,
                    sea_orm::sea_query::Expr::value(now),
                )
                .col_expr(
                    comparisons::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(now),
                )
                .filter(comparisons::Column::BuildId.eq(build_id))
                .filter(comparisons::Column::ReviewStatus.eq(ReviewStatus::Pending))
                .exec(txn)
                .await?;

            Ok(updated)
        })
    })
    .await
}

/// 保持数の設定に従って古い完了ビルドを掃除する（ベストエフォート）。
///
/// プロジェクトの `build_retention_limit` が NULL（無制限）なら何もしない。
/// `min_retention_days` は作成からの最低保持日数で、これより新しいビルドは
/// 件数超過していても削除しない（Wasabi 等の最低保存期間課金への対策。0 で無効）。
/// エラーはログに残すだけで呼び出し側の処理は失敗させないため、ビルド完了処理や
/// 設定更新の後処理からそのまま呼べる。
pub async fn prune_project_builds_best_effort(
    db: &DatabaseConnection,
    storage: &Arc<dyn StorageBackend>,
    project_id: Uuid,
    min_retention_days: u32,
) {
    let project = match projects::Entity::find_by_id(project_id).one(db).await {
        Ok(Some(project)) => project,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%project_id, error = %e, "build pruning: failed to load project");
            return;
        }
    };
    let Some(limit) = project.build_retention_limit else {
        return;
    };
    match prune_old_builds(db, storage, project_id, limit, min_retention_days).await {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(%project_id, deleted, "pruned old builds"),
        Err(e) => tracing::warn!(%project_id, error = %e, "build pruning failed"),
    }
}

/// 完了（terminal 状態）ビルドを新しい順に `limit` 件残し、超過した古いものを削除する。
///
/// 削除対象からの除外:
///
/// - 現行 baseline の参照元ビルド（`baselines.source_build_id`）。baseline エントリは
///   ビルドのスクリーンショットと**同じストレージキーを共有**するため、参照元を消すと
///   baseline の実体まで失われる
/// - 進行中（非 terminal）のビルド。数えも消しもしない。再比較
///   （[`recompare`]）で `queued` に戻ったビルドと、その結果 `changes_detected` に
///   なったビルドもここに入る——保持数の枠を空けたければレビューを進めること
/// - 作成から `min_retention_days` 日経っていないビルド。Wasabi 等は削除後も最低保存
///   期間分を課金するため、期間内の削除はコスト削減にならない（0 で無効）
///
/// 削除順序は「先に DB 行 → その後ストレージ」。DB は builds を消せば screenshots /
/// comparisons / build_logs が FK cascade で消える。ストレージ削除はベストエフォートで、
/// 失敗しても警告ログを残して続行する（既存の削除方針に合わせる）。
///
/// 戻り値は削除したビルド数。
pub async fn prune_old_builds(
    db: &DatabaseConnection,
    storage: &Arc<dyn StorageBackend>,
    project_id: Uuid,
    limit: i32,
    min_retention_days: u32,
) -> Result<u64, AppError> {
    if limit < 1 {
        return Ok(0);
    }

    // これより新しいビルドは件数超過でも削除しない（min_retention_days = 0 なら全許可）。
    let retention_cutoff =
        Utc::now().fixed_offset() - chrono::Duration::days(i64::from(min_retention_days));

    // terminal 状態のビルドを新しい順に取得する。changes_detected は含めない
    // （レビュー待ちでパイプラインは終わっていないため、is_terminal と揃える）。
    let terminal: Vec<BuildStatus> = BuildStatus::iter().filter(|s| s.is_terminal()).collect();
    let builds = builds::Entity::find()
        .filter(builds::Column::ProjectId.eq(project_id))
        .filter(builds::Column::Status.is_in(terminal))
        .order_by_desc(builds::Column::Number)
        .all(db)
        .await?;

    if builds.len() <= limit as usize {
        return Ok(0);
    }

    // baseline に参照されているビルドは保護する。
    let protected: HashSet<Uuid> = baselines::Entity::find()
        .filter(baselines::Column::ProjectId.eq(project_id))
        .filter(baselines::Column::SourceBuildId.is_not_null())
        .all(db)
        .await?
        .into_iter()
        .filter_map(|baseline| baseline.source_build_id)
        .collect();

    let mut deleted = 0u64;
    for build in builds.into_iter().skip(limit as usize) {
        if protected.contains(&build.id) {
            continue;
        }
        if build.created_at > retention_cutoff {
            continue;
        }

        // DB 行の削除は候補ごとのトランザクションで行い、最初に build 行を
        // `FOR UPDATE` してから状態と baseline 参照を読み直す（承認経路と同じ
        // ロック規約——[`crate::review_lock`]）。
        //
        // 条件付き DELETE 一発では足りない。Postgres の READ COMMITTED では、
        // 行ロック待ちで再開した DELETE は**その行の最新版**で WHERE を評価し直す
        // 一方、別テーブルを引く副問い合わせは文の開始時スナップショットのままになる。
        // 承認が先にロックを取っていると、再開した DELETE には「approved へ変わった
        // build 行」は見えるのに「その承認が作った baseline 行」は見えず、現行
        // baseline の参照元を消せてしまう。baseline エントリはスクリーンショットと
        // ストレージキーを共有しているので、続くストレージ削除で**現行 baseline の
        // 実体ごと消える**。
        //
        // ロックを取ってから別の文で読み直せば、承認が先なら新しい baseline が見えて
        // 中止でき、プルーニングが先なら承認側が `NotFound` で中止する。
        let build_id = build.id;
        let keys = with_transaction(db, move |txn| {
            Box::pin(async move {
                let locked = match crate::review_lock::build(txn, build_id).await {
                    Ok(locked) => locked,
                    // 並行する削除に先を越された。
                    Err(AppError::NotFound) => return Ok(None),
                    Err(e) => return Err(e),
                };
                if !locked.status.is_terminal() {
                    return Ok(None);
                }
                if baselines::Entity::find()
                    .filter(baselines::Column::SourceBuildId.eq(build_id))
                    .one(txn)
                    .await?
                    .is_some()
                {
                    return Ok(None);
                }

                // ストレージキーは DB 削除で cascade 消去される前に集めておく。
                let shot_keys: Vec<String> = screenshots::Entity::find()
                    .filter(screenshots::Column::BuildId.eq(build_id))
                    .all(txn)
                    .await?
                    .into_iter()
                    .map(|shot| shot.storage_key)
                    .collect();
                let diff_keys: Vec<String> = comparisons::Entity::find()
                    .filter(comparisons::Column::BuildId.eq(build_id))
                    .all(txn)
                    .await?
                    .into_iter()
                    .filter_map(|comparison| comparison.diff_storage_key)
                    .collect();

                // screenshots / comparisons / build_logs は FK cascade で消える。
                builds::Entity::delete_by_id(build_id).exec(txn).await?;

                Ok(Some((shot_keys, diff_keys, locked.storybook_key)))
            })
        })
        .await?;

        // ストレージ削除は COMMIT 済みの候補にだけ行う。
        let Some((shot_keys, diff_keys, storybook_key)) = keys else {
            tracing::info!(
                build_id = %build_id,
                "skipped pruning a build that stopped being prunable while pruning ran"
            );
            continue;
        };

        // ストレージ削除はベストエフォート。失敗は警告ログのみで無視する。
        for key in shot_keys.iter().chain(&diff_keys).chain(&storybook_key) {
            if let Err(e) = storage.delete(key).await {
                tracing::warn!(
                    build_id = %build_id,
                    key = %key,
                    error = %e,
                    "failed to delete pruned object"
                );
            }
        }

        deleted += 1;
    }

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_detect_differences() {
        assert!(!BuildCounts::default().has_differences());
        assert!(
            !BuildCounts {
                total: 3,
                unchanged: 3,
                ..Default::default()
            }
            .has_differences()
        );
        assert!(
            BuildCounts {
                total: 3,
                changed: 1,
                unchanged: 2,
                ..Default::default()
            }
            .has_differences()
        );
        assert!(
            BuildCounts {
                total: 1,
                added: 1,
                ..Default::default()
            }
            .has_differences()
        );
        assert!(
            BuildCounts {
                total: 1,
                removed: 1,
                ..Default::default()
            }
            .has_differences()
        );
    }

    #[test]
    fn failable_statuses_cover_in_progress_builds_only() {
        let failable = failable_statuses();
        for status in [
            BuildStatus::Pending,
            BuildStatus::Queued,
            BuildStatus::Rendering,
            BuildStatus::Processing,
        ] {
            assert!(
                failable.contains(&status),
                "{status:?} には失敗を書けるべき"
            );
        }
        for status in [
            BuildStatus::Passed,
            BuildStatus::ChangesDetected,
            BuildStatus::Failed,
            BuildStatus::Approved,
            BuildStatus::Rejected,
        ] {
            assert!(
                !failable.contains(&status),
                "{status:?} を mark_failed で潰してはいけない"
            );
        }
    }

    #[test]
    fn approval_evidence_appends_without_losing_existing_entries() {
        let first = serde_json::json!({ "accepted_removals": ["old"] });
        let second = serde_json::json!({ "removed_by_revert": ["new"] });
        let third = serde_json::json!({ "accepted_failures": ["broken"] });

        let history = append_approval_evidence(None, first.clone());
        let history = append_approval_evidence(Some(history), second.clone());
        assert_eq!(history, serde_json::json!([first, second]));

        let migrated =
            append_approval_evidence(Some(serde_json::json!({ "legacy": true })), third.clone());
        assert_eq!(migrated, serde_json::json!([{ "legacy": true }, third]));
    }
}
