# VRT-32 調査報告：ランナーを外部に持てるようにする

パスはリポジトリルートからの相対パス。推測には「推測」と書く。

## 1. ランナー/ワーカーの現状

### (a) 各プロセスの役割

| プロセス | 消費するキュー | 役割 |
| --- | --- | --- |
| `backend`（API） | 既定では全キュー。設定で外せる | HTTP API。ジョブの投入と、設定次第でワーカーの同居 |
| `vrt-worker` | `compare_build` / `github_status` / `github_webhook` | 比較、GitHub commit status、webhook 処理。HTTP は持たない |
| `vrt-runner` | `render_build` のみ | Storybook zip を展開し、ヘッドレス Chromium で撮影する |

- runner は「`render_build` キューだけを消費する独立 Storybook runner」。HTTP・Redis・OAuth・GitHub の資格情報は不要（`apps/backend/src/bin/vrt-runner.rs:1-4`）
- worker は 3 キューを消費し、HTTP を持たない（`apps/backend/src/bin/vrt-worker.rs:1-9`, `:131-156`）
- API は `JOB_WORKERS_ENABLED` が true なら 3 ワーカーを、`RENDER_WORKER_ENABLED` が true で Chromium があれば render worker を同居させる（`apps/backend/src/server.rs:355-388`）
- 同時実行数は render 1、compare 2、github_status 4、github_webhook 4（`crates/job/src/render_build.rs:43`, `compare_build.rs:44`, `github_status.rs:39`, `github_webhook.rs:36`）。render は 1 プロセス 1 ビルドで、並列数はレプリカ数で決める（`docs/architecture.md:340-342`）
- 監視は `supervision.rs`。ワーカーかハートビート監視のタスクが停止要求より先に終わったら非ゼロで終了し、restart policy で復帰させる（`apps/backend/src/supervision.rs:1-9`, `run_until_shutdown` `:164`）。異常時の drain は 60 秒で打ち切る（`:69`）
- ハートビート監視は、自プロセスが登録した `apalis.workers` の行だけを見る。閾値は `WORKER_HEARTBEAT_STALE_SECS`（既定 180 秒、下限 60 秒）（`crates/job/src/liveness.rs:20-37`, `:67-93`, `docs/worker-supervision.md:120-147`）

### (b) 起動方法

- 単一の Dockerfile が `backend` / `vrt-runner` / `vrt-worker` / `vrt-storage-migrate` / `migration` を 1 つのイメージに入れる。target は `runtime`（debug）と `production`（release）（`apps/backend/Dockerfile:2-12`, `:37-66`, `:121-142`）。Chromium と CJK フォントは共通ベースに入っている（`:90-97`）
- 開発用の `docker-compose.yml` は `runner` サービスを `command: ["/app/vrt-runner"]` で起動する。API 側は `RENDER_WORKER_ENABLED=false` にしている（`docker-compose.yml:92-94`, `:139-157`）。このファイルには `worker` サービスが無いため、compare などは API 内で動く（`JOB_WORKERS_ENABLED` 未設定で既定 true）
- 本番用の `docker-compose.prod.yml` は `worker`（`/app/vrt-worker`、`stop_grace_period: 10m`）と `runner`（`/app/vrt-runner`、`1h`）を同じイメージで起動する。API 側は両方のフラグを false にしている（`docker-compose.prod.yml:145-152`, `:207-276`）
- Dokploy では、同じイメージの別サービスを Start Command `/app/vrt-runner` で起動し、レプリカ数で並列度を調整する（`docs/architecture.md:341-342`, `docker-compose.prod.yml:245-247`）
- CI（`.github/workflows/*`）は runner/worker を起動しない。docker build や push を行うワークフローも無い（ワークフローは clippy/fmt/test/e2e/frontend-build/typecheck/openapi-drift/release-cli の 8 本）

### (c) バックエンドとの繋がり方

- **runner も worker も Postgres に直接つなぐ。HTTP API は経由しない。** `DATABASE_URL` で SeaORM の接続と apalis の `PgPool` を作り、キューを直接読む（`vrt-runner.rs:33-41`, `vrt-worker.rs:93-103`）
- ジョブの取得は apalis-postgres（vendor 済み）が SQL 関数 `apalis.get_jobs` で行う（`apps/backend/vendor/apalis-postgres/queries/task/fetch_next.sql`）。ハートビートと孤児の再投入も apalis が行う（`vendor/apalis-postgres/src/shared.rs:183-190`）
- 成果物は API と同じストレージを直接読み書きする（local ディレクトリか S3 互換）。runner を別ホストに置く場合は S3 互換が必須（`docs/architecture.md:338-343`）
- runner は後続ジョブ（`compare_build`、失敗時の `github_status`）を自分でキューに積む（`crates/job/src/lib.rs:41-57`, `render_build.rs:9-17`）
- まとめると、runner を動かすには DB の資格情報とストレージの資格情報の両方が要る

### (d) 必要な設定

- runner: `DATABASE_URL`、`CHROMIUM_PATH`（必須）、`STORAGE_BACKEND` と選んだストレージの設定（`LOCAL_UPLOAD_DIR` か `S3_*`）、任意で `STORAGE_MIN_RETENTION_DAYS` と `WORKER_HEARTBEAT_STALE_SECS`（`vrt-runner.rs:33-52`, `docker-compose.prod.yml:253-266`）。`common::settings::Settings` は使わず、環境変数を直接読む
- worker: `DATABASE_URL`、`REDIS_URL`、`APP_URL`（必須・検証あり）、ストレージ設定、任意で `GITHUB_APP_ID` / `GITHUB_APP_PRIVATE_KEY_PEM` / `GITHUB_API_BASE_URL` / `STORAGE_MIN_RETENTION_DAYS` / `WORKER_HEARTBEAT_STALE_SECS`。これらを `JobSettings` に詰める（`vrt-worker.rs:38-80`, `crates/common/src/settings.rs:125-153`）
- API 側の切り替え項目（`crates/common/src/settings.rs`）
  - `render_worker_enabled`（既定 true）：`:90-95`
  - `storybook_render_enabled_override`（env `STORYBOOK_RENDER_ENABLED`）：`:96-101`
  - `job_workers_enabled`（既定 true）：`:102-110`
  - `chromium_path`：`:85-89`
- apalis 用プールの上限は `APALIS_MAX_CONNECTIONS`（既定 5）（`crates/job/src/lib.rs:64-73`）

### (e) ジョブの種類と担当プロセス

| ジョブ | キュー名 | 中身 | 担当 | 根拠 |
| --- | --- | --- | --- | --- |
| `RenderBuildJob` | `render_build` | `build_id`, `only_story_ids` | vrt-runner（または API 同居） | `crates/job/src/render_build.rs:40`, `:119-129` |
| `CompareBuildJob` | `compare_build` | `build_id` ほか（`new` / `recompare`） | vrt-worker（または API 同居） | `compare_build.rs:41`, `:74-98` |
| `GithubStatusJob` | `github_status` | — | vrt-worker（または API 同居） | `github_status.rs:36`, `:42` |
| `GithubWebhookJob` | `github_webhook` | — | vrt-worker（または API 同居） | `github_webhook.rs:34`, `:40` |

- キューはサービス全体で 1 本ずつで、テナントやプロジェクトごとの振り分けは無い。`RenderBuildJob` にテナントの情報は入っていない（`render_build.rs:119-129`）
- キューの状態は `GET /v1/health/queues` で見られる。認証は不要で、集計値だけを返す（`crates/handler/src/handlers/health.rs:58-64`, `crates/job/src/liveness.rs:262`, `docs/worker-supervision.md:167-176`）

## 2. バイナリ配布の有無

- GitHub Release で配布しているのは **`vrt` CLI（crate `vrt-cli`、バイナリ名 `vrt`）だけ**。トリガは `cli-v*` タグで、対象は linux x86_64/aarch64 と macOS x86_64/aarch64 の 4 ターゲット。成果物は tar.gz と sha256（`.github/workflows/release-cli.yml:3-8`, `:22-38`, `:63-79`, `:111-117`, `apps/backend/crates/cli/Cargo.toml:2-9`）
- `vrt-runner` / `vrt-worker` / `backend` のバイナリ配布は無い。ビルドしているのは Dockerfile の中だけ（`apps/backend/Dockerfile:41`, `:57`）
- Docker イメージを公開する手段もリポジトリ内に無い（docker build/push や ghcr を使うワークフローは無い）。compose はローカルビルドで `vrt-backend:prod` / `vrt-frontend:prod` を作る（`docker-compose.prod.yml:65-70`, `:278-286`）
- Dockerfile の target は次のとおり
  - backend: `runtime`（開発用・debug）と `production`（配布用・release、省略時の既定）（`apps/backend/Dockerfile:2-5`, `:121`, `:133`）
  - frontend: `builder` / `runtime` / `production`（`apps/frontend/Dockerfile:15`, `:36`, `:57`）
- runner 専用のイメージは無い。API と同じイメージを Start Command だけ変えて使う

## 3. 管理者の有無

- **サービス全体の管理者は無い。** `users` テーブルにロールや権限のカラムは無い（`crates/entity/src/_generated/users.rs:8-31`）。`superuser` / `is_admin` / `site_admin` / 管理者を指定する環境変数 / 初回ユーザーを管理者にする処理は、`apps` と `docs` を rg で探して 1 件も見つからなかった
- 権限はテナント単位のメンバーシップだけで決まる
  - `tenant_members(tenant_id, user_id, role)`（`crates/entity/src/_generated/tenant_members.rs:8-33`）
  - `TenantRole` は `owner` / `admin` / `member` の 3 段階で、強さは `member < admin < owner`（`crates/entity/src/tenant_members.rs:7-36`）
- handler 側の検査は `service::tenants::require_role` に集約されている。非メンバーには一律 403 を返す（`crates/service/src/tenants.rs:40-54`, `crates/handler/src/handlers/tenants.rs:6`, `docs/architecture.md:147-148`）
  - テナントの参照とメンバー一覧は member 以上（`handlers/tenants.rs:118`, `:203`）
  - テナントの更新とメンバーの追加・変更は admin 以上。owner の付与・変更は owner だけ（`:147`, `:232-234`, `:276-284`）
  - テナントの削除は owner（`:178`）
  - プロジェクトの作成・更新は admin 以上、削除は owner（`handlers/projects.rs:103`, `:170`, `:221`）
  - CI のビルド作成は member 以上（`handlers/ci.rs:104-110`）
- **テナントはログイン済みなら誰でも作れる。** `POST /v1/tenants` は `require_session()` だけを検査し、作成者を owner にする。PAT からは作れない（`handlers/tenants.rs:60-96`, `crates/service/src/tenants.rs:97-127`）
- フロントでは `apps/frontend/src/components/create-tenant-dialog.tsx`（ファイル名は kebab-case）が `$api.useMutation("post", "/v1/tenants")` を呼ぶ（`:35-46`）。入口は 3 か所
  - 認証済みレイアウト（`routes/_authed.tsx:39`）
  - ホーム（`routes/_authed/index.tsx:41`）
  - ナビのテナントメニュー「新しいテナント」（`components/top-nav.tsx:75-81`）
- e2e 専用の `TEST_LOGIN_ENABLED` は管理者機能ではない。release ビルドでは有効にすると起動を拒否する（`crates/common/src/settings.rs:112-119`）

## 4. 機械向け認証の現状

- **モデル**：`personal_tokens` テーブル（`crates/entity/src/_generated/personal_tokens.rs:8-29`）
  - カラムは `name`, `token_last_four`, `token_hash`, `expires_at`, `last_used_at`, `revoked`, `user_id`, `scopes`（JSONB）
  - 所有者はユーザー。テナントやプロジェクトには紐づかない
- **スコープ**：`read:project` / `write:build` / `read:build` の 3 種類だけ。`write:build` は `read:build` を含む（`crates/entity/src/scopes.rs:1-61`）
- **発行と検証**（`crates/service/src/auth.rs`）
  - 平文は `pat_` + 32 バイト乱数の base64url（`:97-106`）
  - DB には `HMAC-SHA256(PERSONAL_TOKEN_SECRET, token)` だけを保存する（`:110-116`）
  - 検証はハッシュで行を引き、`revoked` と期限切れを弾く（`:127-151`）
  - 認証のたびに `last_used_at` を更新する（`:154-167`）
- **抽出**：`Authorization: Bearer` があれば PAT 認証、無ければセッション認証（`crates/handler/src/extractors.rs:57-66`, `:104-146`）
  - スコープ検査は `require_scope`。セッションは常に通す（`:89-101`）
  - PAT の管理 API は `require_session` で PAT からの操作を禁じる（`:81-87`, `handlers/personal_tokens.rs:1-3`, `:52`, `:89`, `:136`）
- **API**：`/v1/personal_tokens` の一覧・発行・取り消し。平文は発行時の応答で 1 回だけ返す（`handlers/personal_tokens.rs:37-148`, `routes/mod.rs:31`）
- **発行 UI**：`/settings/tokens`（`apps/frontend/src/routes/_authed/settings.tokens.tsx:34-109`）
  - スコープはチェックボックスで選ぶ（`:38-42`）
  - 発行後のダイアログで平文を 1 回だけ見せてコピーさせる（`:202-259`）
  - ユーザーメニューから辿れる（`components/top-nav.tsx:122-127`）
- **CI の認証**：利用者の CI が PAT（`write:build` + `read:build`）を `VRT_TOKEN` に入れ、`vrt` CLI か curl で `/v1/ci/*` を Bearer で叩く（`README.md:188-215`, `crates/cli/src/main.rs:60`, `crates/cli/src/api.rs:3`, `:122`）。各 handler は `require_scope` とテナントロールの両方を検査する（`handlers/ci.rs:59`, `:92-110`, `:603`）。このリポジトリ自身の GitHub Actions は VRT の PAT を使っていない
- **ランナーへの流用**
  - そのまま使えるもの：発行（平文を 1 回だけ返す）、HMAC ハッシュでの保存と照合、`revoked` / `expires_at` / `last_used_at`、Bearer の抽出、発行 UI のダイアログ
  - そのままでは合わないもの：PAT は**ユーザーに属し**、権限はそのユーザーのテナントロールで決まる。ランナー用のスコープも無い。ランナーを PAT で認証すると「特定のユーザーとして動く」形になり、ユーザーがテナントから外れたり削除されたりするとランナーも止まる（`extractors.rs:119-127`）。この影響範囲は推測
  - 現状のランナーは PAT も HTTP も使わず、DB の資格情報で動いている（1(c)）

## 5. フロントエンドの設定画面の構成

- **ルート**（TanStack Router のファイルベース、`apps/frontend/src/routes/_authed/`）

  | パス | 内容 | 根拠 |
  | --- | --- | --- |
  | `/settings/tokens` | ユーザー単位の PAT | `settings.tokens.tsx:34` |
  | `/settings/language` | 表示言語 | `settings.language.tsx` |
  | `/t/$tenantSlug/settings` | テナント設定（`MembersCard` / `InstallationsCard` / owner だけに出す `DangerZone` のカード縦並び） | `t.$tenantSlug.settings.tsx:31`, `:62-75` |
  | `/t/$tenantSlug/p/$projectSlug` の `settings` タブ | プロジェクト設定 + GitHub 連携 | `t.$tenantSlug.p.$projectSlug.index.tsx:101-129` |
  | 同 `ci` タブ | CI の設定例 | 同 `:131-133`, `:728-772` |

  - テナント設定への入口はテナントトップのリンク（`t.$tenantSlug.index.tsx:59`）
- **API クライアント**：`openapi-fetch` と `openapi-react-query` の `$api`（`src/lib/api.ts:37-52`）
  - 型は、コミット済みの `apps/frontend/openapi.json` から `src/generated/api.d.ts` を生成して使う（`docs/architecture.md:95-116`）
  - backend の変更後は `pnpm openapi` で再生成する。CI の drift check で差分を検出する
  - 型の別名は `api.ts:61-76` に並べる
- **CRUD の実装パターン**（例：`t.$tenantSlug.settings.tsx:78-130`）
  - `$api.useQuery("get", path)` で取得し、`$api.useMutation(method, path)` で更新する
  - 成功時は `queryClient.invalidateQueries({ queryKey: ["get", path] })` で一覧を取り直し、`toast`（sonner）を出す
  - 失敗時は `errorMessage(error, t("..."))` を `toast.error` に渡す
  - フォームは `useState` と `onSubmit(FormEvent)`。部品は `components/ui/`（card / table / dialog / input / label / select / checkbox / tabs など）
  - 権限による表示切り替えは `useMyRole` と `roleAtLeast(role, "admin")`（`src/lib/queries.ts:60-73`）
  - 削除の確認は `confirm()` / `prompt()`（`t.$tenantSlug.settings.tsx:216`, `:412`）
- **i18n**：`src/lib/i18n/resources/en.ts` が型の出どころ（`export type Resources = typeof en` `:363`）。`ja.ts` は `Resources` を満たす必要がある（`ja.ts:1-4`）
  - 名前空間の例：`tenantSettings` `:145`、`tokens` `:208`、`projectSettings` `:87`
  - `resources.test.ts` がキーの一致と空文字が無いことを検査する（`:23-30`）
- **「ランナーを追加する」画面を置く場所**（推測）
  - テナントで所有するなら、`/t/$tenantSlug/settings` に admin 以上が操作できるカードを足すのが既存の形に最も近い。`InstallationsCard`（外部の主体をテナントに紐づける一覧）と同じ形になる
  - 登録トークンを見せるダイアログは PAT の発行ダイアログ（`settings.tokens.tsx:202-259`）を流用できる
  - サービス全体で共有するランナーにする場合、置く場所が無い（3 節のとおり管理者画面が無い）

## 6. VRT-32 に向けたギャップ

### 現状に無いもの

1. **ランナーのエンティティ**：ランナーを表すテーブルが無い（`crates/entity/src/` に該当なし）。名前、所属（テナントかサービス全体か）、状態、最終接続時刻、ラベルや能力を持つ場所が無い
2. **登録トークンとランナー用の資格情報**：登録用トークンも、登録後に使うランナー専用の資格情報も無い。PAT はユーザーに属し、ランナー用のスコープも無い（4 節）
3. **DB を渡さずに済むジョブの受け渡し**：runner は Postgres と成果物ストレージへ直接つなぐ（1(c)）。外部に置くと DB とストレージの資格情報を渡すことになる。HTTP でジョブの取得・ハートビート・結果のアップロード（スクリーンショットとビルドログ）・完了報告を行う API が無い
4. **ジョブの振り分け**：キューはサービス全体で 1 本で、ジョブにテナントの情報が無い（1(e)）。「このテナントのランナーにだけ渡す」仕組みが無い
5. **ランナーから見えるハートビートと一覧**：生死の情報は `apalis.workers` の行（ワーカー ID 単位で、削除されない）と、認証不要の集計 `/v1/health/queues` しか無い。ランナー単位の「オンライン / オフライン」を返す API と画面が無い
6. **ランナーのバイナリ配布**：Release で配布しているのは `vrt` CLI だけ。runner の単体バイナリも、公開された Docker イメージも無い（2 節）。runner は Chromium と CJK フォントに依存し、フォントの増減は baseline を全て差分にする（`apps/backend/Dockerfile:79-88`）。外部ランナーの実行環境を揃える仕組みも無い
7. **画面と権限の置き場**：ランナー管理の画面が無い。サービス全体の管理者が無いので、共有ランナーを誰が登録できるかが決まっていない（3 節）

### 流用できる既存の部品

- **PAT の仕組み**：トークンの生成、HMAC 保存、照合、取り消し、期限、`last_used_at` の更新（`crates/service/src/auth.rs:97-167`）、Bearer の抽出（`extractors.rs:57-146`）、平文を 1 回だけ見せる UI（`settings.tokens.tsx:202-259`）
- **one-time state の発行**：GitHub インストールをテナントに紐づける導線で、admin 以上が発行する one-time state を Redis に置いている（`handlers/github.rs:12`, `:337-363`、フロントは `t.$tenantSlug.settings.tsx:297-314`）。登録トークンの使い捨ての扱いに近い
- **apalis**：サーバー側では従来どおりキューを持ち、HTTP の取得 API の裏側で使える。リトライ、孤児の再投入、ハートビートが揃っている（`vendor/apalis-postgres/src/shared.rs:183-190`）。runner は `build_storage_for_queue` でキュー名を変えられる（`render_build.rs:137-139`）。キューを分けて振り分ける場合の足がかりになる（推測）
- **supervision と liveness**：`SupervisedTask` / `run_until_shutdown`（`apps/backend/src/supervision.rs:22`, `:164`）は外部ランナーの常駐プロセスにもそのまま使える。`LivenessConfig` の閾値と「DB の `NOW()` との差で古さを測る」考え方（`crates/job/src/liveness.rs`）は、ランナーのオンライン判定に転用できる
- **RenderJobState**：runner に渡す依存を、DB・ストレージ・後続キュー・Chromium に絞ってある（`crates/job/src/lib.rs:41-57`）。HTTP 経由に置き換える場合も、境界はこの束になる（推測）
- **撮影ロジック**：`service::render`（バンドルの安全な展開、静的配信、`StoryRenderer`）は I/O の入口と分かれている（`render_build.rs:1-20`, `:36`）
- **CLI の配布経路**：`release-cli.yml` の 4 ターゲットのマトリクス、スモークテスト、sha256 は、runner バイナリを配布する場合にも同じ形で使える
