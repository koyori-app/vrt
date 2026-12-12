# 外部ランナー（VRT-32）設計草案

GitHub Actions の self-hosted runner と同じ形で、Storybook の撮影を行うランナーを
**プロジェクト単位**と**サービス全体**に登録できるようにする。登録は画面から行い、
ランナーは DB やストレージの資格情報を持たず、HTTP API だけでサービスとやり取りする。

現状の調査は `VRT-32-research.md`（未コミット）にまとめてある。要点は 3 つ。

- `vrt-runner` は Postgres の apalis キュー `render_build` と成果物ストレージへ直接つなぐ
- サービス全体の管理者は存在せず、権限はテナント内ロール `member < admin < owner` だけ
- 配布しているのは `vrt` CLI だけで、runner は API と同じ Docker イメージに同梱されている

## 範囲

やること:

- ランナーの登録・一覧・取り消し（プロジェクト設定、サービス管理画面）
- サービス全体の管理者の導入（サービス全体のランナーを扱う主体として必要）
- `render_build` の受け渡しを apalis 直結から HTTP に置き換える
- `vrt-runner` を HTTP クライアントに書き換え、単体の Docker イメージとして配布する

やらないこと:

- テナント単位のランナー
- ラベルによる振り分け、プロジェクトランナー優先などの振り分け制御、同時実行数の設定
- ロングポーリング、LISTEN/NOTIFY、汎用のレート制限
- `compare_build` / `github_status` / `github_webhook` の外部化（`vrt-worker` に残す）
- 私設ネットワーク内の専用ランナーでしか撮れないプロジェクト。FIFO ではサービスランナーも
  同じジョブを取るため保証できない

## 用語

| 語 | 意味 |
| --- | --- |
| ランナー | `render_jobs` を受け取り、ヘッドレス Chromium で撮影して結果を返す常駐プロセス |
| プロジェクトランナー | `runners.project_id` を持つランナー。そのプロジェクトのジョブだけを受け取る |
| サービスランナー | `project_id` が NULL のランナー。全プロジェクトのジョブを受け取る |
| サービス管理者 | 環境変数 `SERVICE_ADMIN_USER_IDS` に列挙されたユーザー。サービスランナーの管理ができる |
| ランナートークン | ランナーが API に示す長期の資格情報。`rnr_` 接頭辞。登録時に 1 回だけ表示する |
| リース | ランナーがジョブを保持できる期限と、その保持を識別する `lease_id`。ハートビートで期限を延長する |
| 計画 | `stories` でサーバーが固定する、ストーリーごとの扱い（撮る・baseline から流用・名前不正で失敗） |

## データモデル

### サービス管理者

列は足さない。環境変数 `SERVICE_ADMIN_USER_IDS`（カンマ区切りの `users.id`）を `Settings` に読み、
判定は `settings.service_admin_user_ids.contains(user_id)` で行う。`GET /v1/me` の応答に `is_service_admin` を加える。
自分の `id` は `/v1/me` で見られる（画面のユーザー設定にも表示する）。

ユーザー名を使わない理由: 本人識別は `(provider, provider_user_id)` で、ローカルの `users.username` は
初回登録時に正規化と衝突回避をした値であり、以後プロバイダ側と同期されない
（`crates/service/src/auth.rs` の `upsert_oauth_user`）。付与・剥奪は環境変数の変更と再起動で行い、
ログイン時の自動付与や DB 上の状態は持たない。

### `runners`

| 列 | 型 | 備考 |
| --- | --- | --- |
| `id` | uuid PK | |
| `project_id` | uuid NULL → `projects(id)` ON DELETE CASCADE | NULL はサービスランナー |
| `name` | text | 同じ範囲内で一意。`UNIQUE (project_id, name) NULLS NOT DISTINCT`（Postgres 15 以上。compose は 17） |
| `token_hash` | text UNIQUE | `HMAC-SHA256(PERSONAL_TOKEN_SECRET, token)`。PAT と同じ関数を使う |
| `token_last_four` | text | 一覧表示用 |
| `revoked_at` | timestamptz NULL | 取り消し。行は残す（ビルドログの参照先のため） |
| `last_seen_at` | timestamptz NULL | `/v1/runner/*` の認証のたびに更新 |
| `version` / `hostname` | text NULL | ランナーが自己申告する（claim の本文） |
| `created_by` | uuid NULL → `users(id)` ON DELETE SET NULL | |
| `created_at` / `updated_at` | timestamptz | |

状態（`offline` / `idle` / `busy` / `revoked`）は列に持たず、`revoked_at`・`last_seen_at`・`render_jobs` から導出する。

### `render_jobs`

apalis の `render_build` キューを置き換える。`compare_build` 以降は apalis のまま。

| 列 | 型 | 備考 |
| --- | --- | --- |
| `id` | uuid PK | |
| `build_id` | uuid → `builds(id)` ON DELETE CASCADE | `state IN ('queued','running','handoff_pending')` の行は build ごとに 1 つ（部分 UNIQUE） |
| `project_id` | uuid | claim の絞り込み用に非正規化。`builds.project_id` と同じ |
| `only_story_ids` | jsonb NULL | 現行 `RenderBuildJob.only_story_ids` と同じ意味 |
| `state` | enum `queued` / `running` / `handoff_pending` / `succeeded` / `failed` | `handoff_pending` は撮影済みで compare 投入待ち |
| `runner_id` | uuid NULL → `runners(id)` ON DELETE SET NULL | |
| `lease_id` | uuid NULL | claim ごとに新しく発行。終端後も消さない（`complete` 再送の識別に使う）。有効性は `state` と `lease_expires_at` で判定する |
| `lease_expires_at` | timestamptz NULL | `running` のときだけ |
| `attempts` | int NOT NULL DEFAULT 0 | 新規 claim の総回数（再開は数えない）。新経路の上限を 3 と定める（現行 `render_build::MAX_RETRIES = 2` の「初回 + 2 回」に倣う） |
| `plan` | jsonb NULL | 計画。`[{ story_id, title, screenshot_name, action: render \| reuse \| invalid, reason? }]`。claim のたびに NULL に戻す |
| `log_bytes` | int NOT NULL DEFAULT 0 | heartbeat で受け取ったログの累計バイト数（総量の上限用） |
| `outcome` | jsonb NULL | `complete` で受け取った本文。成功・失敗・「`succeeded` 申告をサーバーが `failed` にした」場合のいずれも保存し、再送時にそのまま返す。`complete` を受けずに失敗確定した場合は NULL |
| `error` | text NULL | 最後の失敗理由 |
| `created_at` / `started_at` / `finished_at` | timestamptz | |

`render_jobs` に `UNIQUE` な部分インデックス `(runner_id) WHERE state = 'running'` を張り、
1 ランナーが同時に 2 件を保持できないことを DB で保証する。

### 投入

`render_jobs` の行は、build を `queued` にする遷移と **同じ DB トランザクション** で作る。
対象は `service::builds::finalize_storybook` と Storybook モードの `retry` で、現行の
「サービス側で状態を変えたあとに handler が別接続で apalis に投入する」構造（`handlers/ci.rs`, `handlers/builds.rs`）は踏襲しない。
失敗したら全体を rollback する。これで「`queued` なのにジョブが無い」build は生じない。

## 権限

| 操作 | 必要な権限 | 認証 |
| --- | --- | --- |
| プロジェクトランナーの一覧 | テナント `member` 以上 | セッション |
| プロジェクトランナーの作成・取り消し | テナント `admin` 以上 | セッションのみ（PAT 不可。PAT 管理 API と同じ扱い） |
| サービスランナーの一覧・作成・取り消し | サービス管理者 | セッションのみ |
| `/v1/runner/*` | 有効なランナートークン | `Bearer rnr_…` |

- ランナートークンは `/v1/runner/*` 以外では無効。管理 API や CI API には使えない
- テナントロールの検査は既存の `service::tenants::require_role`。サービス管理者の検査は
  `AuthUser::require_service_admin()` を足す（`require_session` と同じ場所）

### ジョブ API の所有確認

`/v1/runner/jobs/{id}/*` は、ジョブ行を `FOR UPDATE` でロックし、次の順で判定する。

1. `runner_id` が認証したランナーでなければ 409 `lease_lost`
2. `lease_id` がヘッダ `X-VRT-Lease` と一致しなければ 409 `lease_lost`（同じランナーが期限切れ後に再取得した場合の旧実行もここで弾く）
3. `state` が終端（`handoff_pending` / `succeeded` / `failed`）なら、**`complete` の再送だけ** 保存済みの `outcome` と同じ本文に 200 を返す。
   それ以外の操作と、違う本文の `complete` は 409 `lease_lost`
4. `state = 'running'` かつ `lease_expires_at > now()` でなければ 409 `lease_lost`

ロックはこの判定と DB の更新の間だけ持ち、ストレージの読み書きはロックの外で行う（後述）。

## 登録の流れ

1. 画面で「ランナーを追加」を押し、名前を入れる
2. `POST /v1/projects/{project_id}/runners`（または `POST /v1/service/runners`）が行を作り、
   平文トークンを **この応答でだけ** 返す（PAT の発行と同じ）
3. 画面はトークンと起動コマンドを 1 回だけ表示する。API の URL は CI の `VRT_URL` と同じ規約で
   `${APP_URL}/api`（frontend の `/api/*` プロキシ経由。backend は直接公開しない）

   ```bash
   docker run -d --restart unless-stopped \
     -e VRT_API_URL=https://vrt.example.com/api \
     -e VRT_RUNNER_TOKEN=rnr_… \
     ghcr.io/koyori-app/vrt-runner:<version>
   ```

4. ランナーは起動後すぐ claim のポーリングを始める。初回の認証で `last_seen_at` が入り、
   画面上の状態が `offline` から `idle` に変わる

ランナーに要るのは API への outbound HTTPS だけで、inbound は開けない。プロキシや TLS の条件は CI と同じ。
**トークンは 1 プロセスに 1 つ**で、これは運用上の制約として画面と文書に書く。同じトークンを複数プロセスに渡すと
同じジョブとリースが両方に返り、両方が撮影・送信してしまう。サーバーはこれを検出しない。

## ランナー向け API

すべて `Bearer rnr_…`。新しい extractor `RunnerAuth` が `runners` を `token_hash` で引き、
`revoked_at IS NULL` を確認し、`last_seen_at` を更新する。失効・不明なトークンは 401 で、ランナーはプロセスを終了する。

プロトコル版をヘッダ `X-VRT-Runner-Protocol: 1` で送る。サーバーが知らない版は 426 を返し、ランナーは終了する。
`version`（`CARGO_PKG_VERSION`）は表示用の自己申告で、互換判定には使わない。

| メソッドとパス | 役割 |
| --- | --- |
| `POST /v1/runner/jobs/claim` | 受け取れるジョブを 1 件取る。無ければ 204。本文に `version` / `hostname` |
| `GET /v1/runner/jobs/{id}/bundle` | Storybook zip をストレージから流す |
| `POST /v1/runner/jobs/{id}/stories` | 展開して見つかったストーリー一覧を送り、計画を受け取る |
| `PUT /v1/runner/jobs/{id}/screenshots/{story_id}` | 撮影した PNG を 1 枚送る。本文は `image/png` |
| `POST /v1/runner/jobs/{id}/heartbeat` | リースを延長する。本文に任意でビルドログの行の配列 |
| `POST /v1/runner/jobs/{id}/complete` | 結果を報告する |

### claim

まず、このランナーが `running` かつ `lease_expires_at > now()` で持つジョブがあればそれを返す
（応答消失やプロセス再起動後の再開）。このとき `lease_id` は変えず、`screenshots` の削除も行わず、
応答に `plan`（固定済みなら）と受領済み `story_id` の一覧を含める。ランナーは受領済みを飛ばして続きを撮る。
期限切れの `running` は再開させず、掃除タスクに任せる。

再開対象が無ければ新しいジョブを取る。

```sql
UPDATE render_jobs
   SET state = 'running', runner_id = $runner, lease_id = gen_random_uuid(),
       attempts = attempts + 1, plan = NULL, log_bytes = 0,
       started_at = now(), lease_expires_at = now() + $lease
 WHERE id = (
   SELECT id FROM render_jobs
    WHERE state = 'queued' AND ($project IS NULL OR project_id = $project)
    ORDER BY created_at
    LIMIT 1
    FOR UPDATE SKIP LOCKED)
RETURNING *;
```

`$project` はランナーの `project_id`。サービスランナーは NULL で全プロジェクトから取る。
プロジェクトランナーとサービスランナーは同じジョブを FIFO で取り合う（GitHub と同じ）。

新規 claim に成功したら、同じトランザクションで現行 `render_build::run` の前半を行う。

- build が `queued` なら `rendering` へ遷移。`rendering` のまま（再試行）ならそのまま
- 前回の途中結果 `screenshots` の行を `build_id` で削除する（現行と同じ再試行安全性）。ストレージ側のオブジェクトはコミット後にベストエフォートで消す
- 応答: `job_id`, `lease_id`, `lease_seconds`, `build_id`, `only_story_ids`, `plan: null`, `received: []`,
  プロジェクトの `viewport_width` / `viewport_height` / `emulate_reduced_motion`（現行 `render_options_for_project` の入力）

ポーリングは即時応答で、ランナー側が 3 秒間隔（ジッタ付き）で叩く。

### bundle

所有確認のあと、ロックを解いてからストレージから流す。同じランナーの同時転送は 1 本（超過は 429）。
API プロセスごとのセマフォで数え、レプリカをまたいだ厳密さは求めない。

### stories

展開と索引はランナーで行う（CPU と一時ディレクトリの都合。zip の安全検証は現行 `service::render::extract_and_index` のまま）。
「どのストーリーをどう扱うか」はサーバーが決め、`render_jobs.plan` に固定する。

- 入力: `[{ story_id, title, screenshot_name }]`
- ジョブ全体の失敗（計画を作らず、後述の失敗確定を行う）: 空の一覧（現行どおり `storybook_bundle_empty`）、
  `story_id` の重複、件数や本文サイズの上限超過
- ストーリー単位の失敗（計画に `action: invalid` と理由を入れ、他のストーリーは処理を続ける）:
  名前規則違反（現行 `parse_screenshot_name`。255 **バイト**上限を含む）、`screenshot_name` の重複。
  現行の「非 retryable なストーリー失敗」と同じ扱いで、ビルドは最後に `failed` になるが残りは撮る
- 残りは現行 `decide_story_action`（`only_story_ids` と `build.baseline_id` の baseline 名一覧）で `render` / `reuse` を決める
- 応答は `plan` そのもの。現行どおり `render started: N stories` のログ行を残す
- 再送: 同じリースで既に `plan` があり、入力が固定時と同じなら 200 で同じ `plan` を返す。違う入力は 409 `plan_conflict`

### screenshots

`plan` で `render` のストーリーだけ受け付ける（それ以外は 400）。名前と title は `plan` から取る。

手順は現行 `store_ci_screenshot`（`service/screenshots.rs`）と同じく「ストレージに先に書き、DB は短いトランザクションで確定し、採用されなかった保存物は補償削除する」にする。

1. 本文を上限まで受信し、PNG を検証する（現行 `validate_png`）
2. 短いトランザクションで所有確認。`plan` の該当エントリと、同じ `story_id` の既存行の `content_hash` を読む。
   既存行があり `content_hash` が同じなら 200（応答消失の再送）。違えば 409 `screenshot_conflict`
3. ロック外でストレージに書く。キーは現行 `screenshot_key` と同じく新しい `screenshot_id` を含むので世代ごとに別になる。
   転送の期限は 10 分
4. 短いトランザクションで所有確認をやり直し、同じ `story_id` の既存行と `content_hash` も再確認する（2 と重なった要求が両方とも 3 まで進むため）。
   既存行が同内容なら集計せず 200、異なれば 409 `screenshot_conflict`。どちらも無ければ `screenshots` 行と集計、
   フォント警告（ヘッダ `X-VRT-Font-Warning`）のログを書く
5. 3 で書いたオブジェクトが採用されなかった場合（所有確認の失敗、同内容の重複、内容の競合、INSERT の失敗のすべて）は
   ベストエフォートで消す。プロセスが落ちた場合の回収は作らない

PNG の同時送信は同じランナーで 4 本まで（超過は 429）。

### heartbeat

`lease_expires_at = now() + lease` に延長する。間隔は 30 秒、リースは 5 分（現行のハートビート間隔 30 秒と
`WORKER_HEARTBEAT_STALE_SECS` の既定 180 秒に揃え、余裕を持たせる）。
ランナー側では bundle 取得や撮影とは別のタスクで送り続ける。

本文に任意でログ行 `[{ level, message }]` を同梱する。1 回あたり 200 行、1 行 2 KB、ジョブ全体で 1 MiB
（`log_bytes` で数える）。総量を超えたら以後の行は捨てて「log truncated」を 1 行だけ残し、リースの延長は続ける。
ログは追記のみで、再送による重複は許容する（現行ログも冪等ではない）。

### complete

本文: `{ outcome: succeeded | failed, failure?: { origin, code, message }, story_failures: [{ story_id, message }] }`。
ストーリー単位の失敗を直列でやり直す 2 巡目（現行の `retryable`）はランナー側に残す。

共通の前処理: 所有確認のあと、`plan` の `reuse` 対象を `build.baseline_id` から書く（現行 `Reused` 分岐の意味を維持し、
失敗ビルドにも流用画像を残す）。保存の手順は PNG と同じで、1 件ずつ「baseline の読み出しと新しいキーへの保存をロック外で行い、
短いトランザクションで所有確認と既存行を再確認して行を確定する」。同じ `story_id` の行が既にあれば（前回の `complete` が途中で落ちた再送）
保存を飛ばし、集計とログを二重に足さない。採用されなかった保存物は補償削除する。現行 `store_screenshot_with_metadata` は
同名を 409 にするだけなので、そのままは使わない。
流用がすべて揃ったあと、`render` 対象の受領と突き合わせる。最後の遷移（`processing` / `handoff_pending`、または失敗確定）でも
IO 前の判定を使わず所有確認をやり直す。

- `succeeded` と認める条件: `plan` が固定済み、`plan` に `invalid` が無い、`story_failures` が空、
  `render` 対象すべてに `screenshots` 行がある。1 つでも外れたら `failed` として扱い、理由を `error` に残す
  （現行の fail-closed を維持）
- `succeeded`: 1 トランザクションで集計を確定し、build を `processing` へ、ジョブを `handoff_pending` にし、`outcome` を保存してコミット。
  その後 `compare_build` を `render_jobs.id` を冪等キーにして投入し、成功したら `succeeded` にする
- `failed`: 後述の失敗確定を行う。分類は現行 `classified_render_failure` と同じ

`handoff_pending` を挟む理由: apalis への投入は別接続で、build の遷移と同じトランザクションに入らない。
現行は `processing` の build を render ジョブが再取得したときに引き渡しを修復しているが、新経路では
ジョブが `running` でなくなるので、修復は掃除タスクが `handoff_pending` の行を再投入する形で行う。

### 失敗確定

失敗の入口は 4 つある: `stories` のジョブ全体の失敗、`complete` の `failed`（および `succeeded` と認められない場合）、
掃除タスクの試行上限、ランナー不在のまま build が消えた等の整合崩れ。すべて同じ関数で処理する。

1. 1 トランザクションで、ジョブを `failed` にする（`error` に失敗理由、`finished_at` に確定時刻を入れ、`lease_expires_at` は NULL。
   `lease_id` と、受け取っていれば `outcome` は残す）。続けて
   build を `failed` に遷移（`error_message`, `failure_origin`, `failure_code`）する。ロック順はジョブ行 → build 行
2. コミット後にベストエフォートで `github_status` を投入し、`prune_project_builds_best_effort` で保持数超過分を掃除する（現行と同じ）

ジョブだけ、build だけが終端になる状態を作らない。`retry` は `failed` の build しか受け付けず（`service::builds`）、
部分 UNIQUE は `running` の行が残ると新しいジョブの作成を妨げるため。

### ランナー側の通信規約

- 接続 10 秒、応答 60 秒のタイムアウト。bundle の取得と PNG の送信は転送なので 10 分
- 429 と 5xx、ネットワークエラーは指数バックオフ（上限 60 秒、ジッタ付き）で再送。
  claim の応答消失は次の claim が同じジョブを返すので特別扱いしない
- 413 は再送しても通らないので、`complete` を `failed`（`code = request_too_large`）で送る
- 401 と 426 はプロセスを終了（restart policy で再起動しても同じ結果なので、ログに理由を出す）
- 409 `lease_lost` はジョブを捨てて claim に戻る。409 `plan_conflict` / `screenshot_conflict` はランナーのバグなので
  `complete` を `failed` で送る

## 掃除タスク

30 秒間隔のタスクを `job` クレートに置き、`compare_build` ワーカーを起動する場所（`vrt-worker` と、
`JOB_WORKERS_ENABLED=true` の API）から同じ関数で起動する。開発用 compose には専用 worker が無いため、
`vrt-worker` だけに置くと動かない。`SupervisedTask` で監視する。

複数プロセスで同時に走っても安全なように、各行を `FOR UPDATE SKIP LOCKED` で 1 件ずつ取り、
その行のロック内で判定と更新を行う。

- `running` かつ `lease_expires_at < now()`: `attempts` が上限未満なら `queued` に戻し、`runner_id` / `lease_id` / `plan` を NULL にする。
  上限に達していれば失敗確定（`failure_code = render_lease_expired`）
- `handoff_pending`: `compare_build` を冪等キーで再投入し、成功したら `succeeded` にする
- （C3 のあいだだけ）apalis の `render_build` キューからの取り込み（後述）

古さの判定は現行 liveness と同じく DB の `now()` で行う。

## オンライン判定と一覧

一覧 API（`GET /v1/projects/{project_id}/runners`, `GET /v1/service/runners`）は行に導出値を足して返す。

- `status`: `revoked_at` があれば `revoked`。`last_seen_at` が NULL か `WORKER_HEARTBEAT_STALE_SECS` より古ければ `offline`。
  `running` の `render_jobs` を持てば `busy`。それ以外は `idle`
- `current_build`: `busy` のときのビルド（番号とリンク）。サービスランナーの一覧はテナントをまたぐが、
  見られるのはサービス管理者だけなので可とする

`GET /v1/health/queues` の `render_build` 行は、深さを `render_jobs` の `queued` 件数、
`live_workers` をオンラインのランナー数に置き換える。

## 入力と転送の上限

ランナーは改変できるので、各入力と同時転送に固定の上限を置く。HTTP 本文の上限は frontend プロキシの既定 25 MiB
（`routes/api.$.ts`）の内側に収め、backend 側はルートの `RequestBodyLimitLayer` と抽出器（`DefaultBodyLimit` / `Bytes`）の
両方に同じ値を設定する（`routes/ci.rs` と同じ 2 段構え）。

| 入力 | 上限 |
| --- | --- |
| `stories` 本文 | 8 MiB。10,000 件。`story_id` / `title` は各 512 バイト、`screenshot_name` は既存規則の 255 バイト |
| PNG | CI アップロードと同じサイズ上限 |
| heartbeat 本文 | 1 MiB。ログ 200 行、1 行 2 KB、ジョブ全体 1 MiB |
| `complete` 本文 | 8 MiB。`story_failures` 10,000 件、`message` 2 KB |
| `version` / `hostname` / フォント警告ヘッダ | 256 バイト |
| 同時転送 | 同じランナーで bundle 1 本、PNG 4 本（API プロセス単位。超過は 429） |

## 既存ランナーと API 同居モードの扱い

ジョブの経路を 1 本にするため、最終的に次を外す。

- API 内の render worker（`RENDER_WORKER_ENABLED`, `CHROMIUM_PATH`, `STORYBOOK_RENDER_ENABLED`）。
  API イメージから Chromium と CJK フォントを外す。Storybook ビルドの受け付けは常に有効にする
- `vrt-runner` の DB 直結モード。`DATABASE_URL` / `STORAGE_*` は読まなくなり、
  `VRT_API_URL` / `VRT_RUNNER_TOKEN` / `CHROMIUM_PATH` だけになる
- apalis の `render_build` キュー（`RenderBuildJob`, `RenderJobState`）

開発用 compose を画面操作なしで動かすために、環境変数 `RUNNER_BOOTSTRAP_TOKEN` を backend に足す。
設定されていれば起動時にサービスランナー `bootstrap` を 1 つ用意する（無ければ作る。あれば `token_hash` を
環境変数の値で上書きする。`revoked_at` が入っていれば復活させず、警告ログを出して何もしない）。
compose は backend と runner の両方に同じ値を渡し、runner の `VRT_API_URL` は `http://backend:3400`。
レプリカは 1 つだけ（1 トークン 1 プロセス）。本番の複数ランナーは画面から 1 つずつ登録する。

### 切り替え（C3）

apalis の `render_build` キューと新経路は互いに見えない。ローリング更新のあいだは旧 API が apalis に投入し続けるので、
一度きりのマイグレーションで写すのではなく、C3 の掃除タスクに **取り込み** を持たせて窓を閉じる。

取り込みの内容（30 秒ごと、他の掃除と同じ関数内）:

- `apalis.jobs` の `render_build` のうち、状態が `Pending` / `Scheduled` / `Queued`（取得されたが開始していない）/
  再試行待ちの `Failed` の行を 1 件ずつ取り、**build の現状態** で振り分ける。判定、`render_jobs` の作成または統合、
  apalis 側の `Killed` 更新は同じ DB トランザクションで確定する
  - build が Storybook モードで `rendering`、または `queued` かつ `recompare_requested_at` が NULL（撮影待ち）:
    有効な行（`queued` / `running` / `handoff_pending`）があればそれに統合して apalis 側だけ `Killed`。
    有効な行が無ければ、終端の履歴行（`failed` / `succeeded`）の有無にかかわらず **新しい** `render_jobs`
    （`queued`。`only_story_ids` を引き継ぎ、`attempts` は 0）を作る。C3 の初回は履歴 0 件がふつうで、
    履歴行の存在を理由に捨てると、ローリング中に旧 API が処理した retry が `queued` のまま止まる
  - build が `queued` かつ `recompare_requested_at` あり（再比較待ち。`service::builds::recompare` が撮影済み画像を残したまま置く由来印）:
    撮影ジョブを作らず apalis 側を `Killed` にするだけ。ここで撮影ジョブを作ると claim が保存済み `screenshots` を消し、再比較と競合する。
    この判定は build 行をロックして行い、再比較への遷移と直列化する
  - build が `processing`: 再撮影せず、`comparisons` が無く apalis の `compare_build` にも行が無ければ `handoff_pending` の行を作る（現行の修復経路に相当）
  - それ以外（`failed` や比較・承認済みなど）: 再撮影せず apalis 側を `Killed` にするだけ

本番の手順:

1. 旧 runner サービスのレプリカを 0 にする。`stop_grace_period: 1h` が実行中ジョブの完了を待つ。
   旧 API は compose どおり `RENDER_WORKER_ENABLED=false` で、render の consumer が他に無いことを確認する。
   `apalis.jobs` の `render_build` に `Running` が無いことを確認する（`Queued` は取り込みが拾うので残ってよい）
2. 新しい backend / worker をデプロイする。新 API は `render_jobs` に投入し、ローリング中に旧 API が apalis に投入した分は取り込みが拾う
3. 新 runner を画面から登録して起動する。撮影が止まるのは 1 から 3 までの間だけで、HTTP は止めない

旧 runner が動いたまま 2 に進むと、新旧の runner が同じ build の `screenshots` を消し合う。1 の確認が前提。
取り込みは D で外す。外す前に、旧 API のプロセスが残っていないこと、`apalis.jobs` の `render_build` に取り込み対象の行が無いことを確認する。

## 配布

- Dockerfile に target `runner` を足す。`runtime-base`（Chromium と CJK フォント入り）に `vrt-runner` だけを置き、
  `CMD ["/app/vrt-runner"]`。API 用 target からは Chromium を外し、compose の runner サービスは target `runner` を使う
- ワークフロー `release-runner.yml` を足し、タグ `runner-v*` で `ghcr.io/koyori-app/vrt-runner` に
  `linux/amd64` と `linux/arm64` を push する。`release-cli.yml` と同じく pin 済み action、クリーンビルド。
  タグの `<version>` は `apps/backend/Cargo.toml` の `version` と一致させ、ワークフローで検査する
- 単体バイナリは配布しない。フォントの差が baseline の全差分になるため（Dockerfile の注記のとおり）、
  実行環境ごと揃えるイメージを唯一の配布形態にする

画面の起動コマンドは、`${APP_URL}/api` とサーバーの `CARGO_PKG_VERSION` を埋めたものを表示する。

## 画面

- プロジェクト設定（`/t/$tenantSlug/p/$projectSlug` の `settings` / `ci` タブ）に `runners` タブを足す。
  一覧（名前、状態、最終接続、バージョン、処理中のビルド）、`admin` 以上に「追加」「取り消し」
- サービス管理ページ `/admin/runners`（`routes/_authed/admin.runners.tsx`）。`me.is_service_admin` のときだけ
  ユーザーメニューにリンクを出す。中身はプロジェクトのタブと同じ部品
- 追加ダイアログはトークン発行ダイアログ（`settings.tokens.tsx`）を流用し、トークンと起動コマンド、
  「1 トークン 1 プロセス」の注意を 1 回だけ見せる
- ユーザー設定に自分の `id` を表示する（`SERVICE_ADMIN_USER_IDS` に書く値）
- 権限の出し分けは `useMyRole` + `roleAtLeast`、i18n は `en.ts` → `ja.ts`

## 実装の分割

既存の経路を残したまま足していき、切り替えと削除を最後に分ける。

| PR | 内容 | 依存 |
| --- | --- | --- |
| A | `SERVICE_ADMIN_USER_IDS`、`/v1/me` の `is_service_admin` と `id` の表示、`require_service_admin` | なし |
| B | `runners` テーブル、管理 API（一覧・作成・取り消し）、画面（プロジェクトのタブ、`/admin/runners`）。状態は常に `offline` | A |
| C1 | `render_jobs`、`/v1/runner/*`、完了処理と失敗確定、掃除タスク（取り込み以外）。投入元はまだ apalis のまま | B |
| C2 | `vrt-runner` の HTTP 化、Dockerfile target `runner`、`RUNNER_BOOTSTRAP_TOKEN`。compose で C1 と通しで動くことを確認する | C1 |
| C3 | finalize / retry の投入を `render_jobs` に変更（同一トランザクション）、取り込み、切り替え手順の文書化 | C2 |
| D | API 同居モード・DB 直結モード・apalis `render_build`・取り込みの削除、API イメージから Chromium を外す、`release-runner.yml` | C3 |

C1 と C2 は片方だけでは利用者に見えないが、既存の経路を壊さないので独立にマージできる。
切り替えのリスクは C3 に集まり、C1 / C2 の通し検証を前提にする。
