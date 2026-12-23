# Render runner の運用手順

Storybook ビルドの撮影（`render_build` キュー）を担う runner の導入・監視・障害対応・ロールバックをまとめる。
構成の全体像は [architecture.md](architecture.md) の「独立 runner」、ワーカー監視の設計は [worker-supervision.md](worker-supervision.md) を参照する。

## runner の種類

runner は 3 種類あり、どれも同じ `render_build` キューを取り合う。空いている runner が次のビルドを取る（協調消費）。
1 つのジョブを同時に持てる runner は 1 台だけで、1 台が同時に処理するビルドは 1 件である。

| 種類 | 起動 | 接続先 | 処理するビルド |
|---|---|---|---|
| 内部 runner | Dokploy / Compose の `runner` サービス（`/app/vrt-runner`、`VRT_RUNNER_TOKEN` なし） | Postgres と成果物ストレージへ直結 | 全テナント |
| サービス共有の外部 runner | `/settings/runners` で発行した `rnr_` トークン | API の `/v1/runner/*`（HTTPS）だけ | 全テナント |
| テナント専属の外部 runner | テナント設定の「Runner」で発行した `rnr_` トークン | API の `/v1/runner/*`（HTTPS）だけ | そのテナントだけ |

外部 runner は DB・ストレージ・他テナントの Storybook に触れない。
baseline の流用（`only_story_ids`）もサーバー側で複製し、baseline の PNG を runner へ送らない。

## Dokploy への段階的な導入（内部 runner）

1. backend と同じイメージから runner サービスを作り、Start Command を `/app/vrt-runner` にする。
2. runner に渡す環境変数は次だけにする。Redis・OAuth・GitHub の資格情報は渡さない。
   - `DATABASE_URL`
   - `CHROMIUM_PATH=/usr/bin/chromium`
   - `STORAGE_BACKEND` と選んだストレージの設定（`LOCAL_UPLOAD_DIR` または `S3_*`）
   - `STORAGE_MIN_RETENTION_DAYS`・`WORKER_HEARTBEAT_STALE_SECS`（backend と同じ値）
   - 任意: `RENDER_BUILD_TIMEOUT_SECS`（既定 1800）、`RUNNER_NAME`（ビルドに記録する名前）
3. ストレージを決める。
   - 単一ホストで `local` を使うなら、backend と runner で同じ `uploads` ボリュームを共有する。
   - runner を別ホストへ置くなら S3 互換ストレージへ切り替える（local ディレクトリは共有できない）。
4. 停止猶予（Dokploy の stop grace period / Compose の `stop_grace_period`）を **1 時間以上**にする。
5. runner を 1 replica で起動し、消費者が登録されたことを確かめる。

   ```sh
   curl -s https://vrt.example.com/api/v1/health/queues | jq '.queues[] | select(.queue == "render_build")'
   # live_workers が 1 以上で、alerts に no_live_workers が無いこと
   ```

6. 確認できてから backend を `STORYBOOK_RENDER_ENABLED=true` / `RENDER_WORKER_ENABLED=false` にして再デプロイする。
7. 並列数を増やすときは runner の replica 数を増やす。1 replica が 1 ビルドを処理する。

順序を逆にして backend の Render worker を先に止めると、その間 `render_build` の消費者が 0 台になる。
ビルドは `queued` のまま止まり、`/v1/health/queues` に `no_live_workers` が出る。

## 外部 runner を画面から追加する

- サービス共有: 環境変数 `ADMIN_USERS` に含まれるユーザーだけが、アカウントメニューの「共有 runner」（`/settings/runners`）から追加・失効できる。
  - カンマ区切りで、各要素は `プロバイダー:プロバイダーのユーザー ID`（`github:12345`・`gitlab:678`・`gitlab_selfhosted:9`）か、VRT のユーザー UUID（`users.id`）にする。
  - ユーザー名では指定できない。ユーザー名は別のプロバイダーや先に登録した人に取られうるため。
  - GitHub の数値 ID は `https://api.github.com/users/<login>` の `id`、GitLab はプロフィールの「User ID」で分かる。ログイン済みなら `SELECT id FROM users WHERE username = '...'` の UUID でもよい。
  - 形式が誤っていると backend は起動しない。
- テナント専属: テナントの admin 以上が、テナント設定の「Runner」から追加・失効できる。member は一覧だけ見られる。

追加するとトークン（`rnr_...`）と起動コマンドを一度だけ表示する。
`VRT_URL` には API のベース URL（フロントエンド経由なら `https://<host>/api`）を指定する。

```sh
docker run -d --name vrt-runner --restart unless-stopped --stop-timeout 3600 \
  -e VRT_URL=https://vrt.example.com/api \
  -e VRT_RUNNER_TOKEN=rnr_... \
  -e CHROMIUM_PATH=/usr/bin/chromium \
  vrt-backend:prod /app/vrt-runner
```

- サーバーと同じイメージを使う。フォントや Chromium の版が違うと、同じ Storybook でも差分が出る。
  - `vrt-backend:prod` は本番ホストで compose がビルドしたローカルのタグで、レジストリには無い。別のホストへは `docker save vrt-backend:prod | ssh <runner-host> docker load` で同じイメージを運ぶ（backend を更新したら runner 側も運び直す）。
  - 別の名前で運んだときは、起動コマンドの `vrt-backend:prod` をその名前に読み替える。
- `DATABASE_URL` と `VRT_RUNNER_TOKEN` は同時に指定できない（起動を拒否する）。
- 外部 runner だけの構成でも Storybook ビルドを受け付ける。サービス共有か、そのテナント専属の未失効 runner が 1 台でもあれば、ビルドの作成と再実行が通る。
- 失効するとトークンはすぐに 401 になり、その runner が処理中だったジョブはすぐキューへ戻って別の runner が処理する。
- 外部 runner は 30 秒ごとに心拍を送る。`/settings/runners` とテナント設定の「オンライン」は、最終心拍が `WORKER_HEARTBEAT_STALE_SECS`（既定 180 秒）以内かで決まる。
- 外部 runner は、トークンの失効（401）・リースの喪失（409）・API への通信失敗が 10 回続いたときに非ゼロで終了する。`--restart unless-stopped` などの restart policy で戻す。

## 実行時間と停止猶予

1 ビルドの撮影全体に `RENDER_BUILD_TIMEOUT_SECS`（既定 1800 秒 = 30 分）の上限がある。
超えたビルドは Chromium を閉じ、自動リトライせずに `failed`（`failure_origin = vrt`、`failure_code = render_timeout`）になる。
ビルドログに `render failed: render build timed out after ...` が残る。画面の Retry で手動再実行できる。

停止猶予は必ずこの上限より長くする。SIGTERM を受けた runner は新しい claim を止め、処理中の 1 ビルドを上限内に終えてから終了コード 0 で抜ける。
上限が猶予より長いと、通常のデプロイで撮影途中の SIGKILL が起き、孤児回収（300 秒）まで止まったうえで最初から撮り直しになる。

### 上限の決め方

撮影時間はおおよそ `ceil(story 数 / 2) × 1 story の撮影時間` である（1 ビルド内で 2 story ずつ並列に撮る）。
1 story が時間切れ（30 秒）になると、直列のリトライで最大 30 秒が加わる。

| story 数 | 目安の撮影時間（1 story 3 秒） | `RENDER_BUILD_TIMEOUT_SECS` | 停止猶予 |
|---|---|---|---|
| 〜300 | 〜8 分 | 1800（既定） | 1h（既定） |
| 〜1000 | 〜25 分 | 2700 | 1h |
| 〜2000 | 〜50 分 | 4500 | 1h30m 以上 |

- 実際の撮影時間は、ビルドログの `render started` と `render complete` の時刻差で測る。直近の最大値の 1.5 倍を目安に上限を決める。
- 上限を上げたら、runner の停止猶予（Compose の `stop_grace_period`、Dokploy の stop grace period、外部 runner の `--stop-timeout`）を「上限 + 10 分」以上にする。
- 上限を超え続ける project は、story の分割や部分撮影（`only_story_ids`）を検討する。

## 監視

`GET /v1/health/queues` は認証なしで読める。worker ID やトークンは含まず、キューごとの集計とアラートだけを返す。

| 項目 | 意味 |
|---|---|
| `live_workers` | 直近 `WORKER_HEARTBEAT_STALE_SECS` 以内に心拍を打った消費者数（内部・外部 runner の合計） |
| `newest_heartbeat_age_seconds` | 最も新しい心拍の古さ |
| `waiting_jobs` / `oldest_wait_seconds` | 取得待ちのジョブ数と最古の待ち時間（孤児回収で戻ったジョブを含む） |
| `running_jobs` | 実行中のジョブ数 |
| `recent_worker_starts` | 直近 10 分に起動した消費者数 |
| `alerts` | `no_live_workers` / `oldest_wait_exceeded` / `restart_loop` |

アラートの条件は次のとおり。

- `no_live_workers`: 生きている消費者が 0 台。Storybook を受け付ける構成では、runner が一度も起動していなくても `render_build` を出す。
- `oldest_wait_exceeded`: 最古の待ちが `QUEUE_ALERT_OLDEST_WAIT_SECS`（既定 300 秒）を超えた。
- `restart_loop`: 直近 10 分に 3 回以上起動し、その間に起動して死んだ消費者がいる（正常な 3 replicas の同時起動では出ない）。

外形監視は `alerts` が空でないことを通知条件にする。
混雑と停止は区別できないため、`oldest_wait_exceeded` だけでは再起動しない（孤児の再投入で `attempts` を消費して悪化する）。

どの runner が撮影したかは、ビルド詳細の「撮影: 〜」（`builds.claimed_by`）と、ビルドログの `render claimed by <name>` で分かる。
再実行や孤児回収で取り直した場合は、ログに claim の行が複数残る。

## 一次切り分け

| 症状 | 見る場所 | 対処 |
|---|---|---|
| `no_live_workers` | Dokploy の runner サービスのログと再起動回数 | 起動時のエラー（`... must be ...`、`... is required`）は環境変数の誤り。直して再デプロイする |
| `restart_loop` | runner のログの最後の行 | `stopped unexpectedly` / `heartbeats went stale` は DB への接続断。DB の状態を確認する。外部 runner の `401` は失効、`could not reach the API` は API への経路 |
| `oldest_wait_exceeded` だけ | `running_jobs` と `live_workers` | `running_jobs == live_workers` なら混雑。replica を増やす |
| ビルドが `failed`（`render_timeout`） | ビルドログ | 上限の見直し（上の表）か story の見直し |
| ビルドが `failed`（`render_attempts_exhausted`） | runner のログの `lost contact with the API` | 撮影中の通信断（接続失敗・タイムアウト・5xx）で、同じジョブが `max_attempts`（既定 25）回戻された。API とストレージのログで、そのビルドだけ 5xx になる原因を確認し、直してから再実行する |
| ビルドが `failed`（`chromium_launch` / `browser_protocol`） | runner のログ | Chromium の起動失敗。イメージと `CHROMIUM_PATH` を確認する |

Dokploy で見るログは、runner の `vrt-runner ready`（起動）、`render build job failed`（失敗の分類）、`shutting down; waiting for in-flight jobs`（停止要求）、worker の `stopped unexpectedly`（異常終了）である。

## 止まったビルドの確認と復旧

状態ごとの件数と古さ:

```sql
SELECT status, count(*), min(created_at)
FROM builds
WHERE mode = 'storybook' AND status IN ('queued', 'rendering', 'processing')
GROUP BY status;
```

ビルドに対応する render ジョブ:

```sql
SELECT j.id, j.status, j.attempts, j.lock_by, j.run_at, w.last_seen
FROM apalis.jobs j
LEFT JOIN apalis.workers w ON w.id = j.lock_by
WHERE j.job_type = 'render_build'
  AND convert_from(j.job, 'UTF8')::jsonb ->> 'build_id' = '<build_id>';
```

- `queued`:
  - ジョブが `Pending` なら消費者を待っている。`no_live_workers` を解消すれば進む。
  - ジョブが見つからないなら、finalize の後で投入が失われている。ビルドを `failed` にしてから Retry で積み直す。

    ```sql
    UPDATE builds
    SET status = 'failed', failure_origin = 'vrt', failure_code = 'render_job_lost',
        error_message = 'render job was lost; retried manually', completed_at = NOW()
    WHERE id = '<build_id>' AND status = 'queued';
    ```

    続けて画面の Retry か `POST /v1/builds/{id}/retry`（admin 以上）を実行する。
  - 再比較（`POST /v1/builds/{id}/recompare`）で `queued` に戻したビルドだけは、1 分後以降に同じエンドポイントでジョブを積み直せる。
- `rendering`:
  - ジョブが `Running` で `last_seen` が古いなら、runner が落ちている。300 秒後に孤児回収で `Pending` に戻り、別の runner が最初から撮り直す。孤児回収は内部 runner の心拍か外部 runner の `/poll` が走らせるので、消費者が 1 台以上必要である。
  - 外部 runner を失効させたなら、ジョブは即座に `Pending` に戻っている。
  - ジョブが `Done` なのに `rendering` のままなら、`render_timeout` を超えても終わらない異常である。ビルドログを確認し、必要なら runner を再起動する。
- `processing`:
  - 撮影は済んでいる。render ジョブが `Done` なら比較ジョブ（`compare_build`）を確認する。
  - render ジョブが `Pending` / `Running` のままなら、次の実行が比較ジョブを冪等に 1 件だけ投入して完了させる（撮り直さない）。
- `failed`: 画面の Retry か `POST /v1/builds/{id}/retry` で再実行する。

## デプロイとロールバックの順序

消費者が 0 台になる順序は取らない。

- **通常のデプロイ**: runner を先に入れ替える（停止猶予内に処理中のビルドを完走させる）。続いて backend を入れ替える。
- **外部 runner へ寄せる**: 外部 runner を追加して「オンライン」になったことを確かめてから、内部 runner を減らす。
- **外部 runner をやめる**: 内部 runner（または backend の Render worker）が `live_workers` に数えられてから、外部 runner を失効させる。

### apalis-postgres 1.x への移行時（この版だけ）

新しいプロセスの起動時に `public._sqlx_migrations` を `apalis._sqlx_migrations` へ移し、`apalis.jobs.metadata` を `jsonb` から `hstore` に変える。旧 rc.8 以前のイメージは `jsonb` として投入するため、移行後に旧イメージが残っているとジョブ投入が型エラーになる。

- runner / worker / backend をすべて止め、停止猶予内に処理中のビルドを完走させてから、新しいイメージで起動する。新旧のイメージを混在させない。
- 移行後に旧イメージへ戻すと起動できない。戻す必要があるなら移行前に DB のバックアップを取るか、履歴テーブルを `public` へ戻し、`metadata` 列の型とチェックサムを手で戻す。

### 外部 runner から backend 内の Render worker へ戻す

1. backend のイメージに Chromium があることを確かめる（同梱イメージなら `CHROMIUM_PATH=/usr/bin/chromium`）。
2. backend を `RENDER_WORKER_ENABLED=true` にして再デプロイする。
3. `/v1/health/queues` の `render_build` で `live_workers` が増えたことを確かめる。
4. runner サービスを 0 replica にする（停止猶予内に処理中のビルドは完走する）。外部 runner は画面から失効させる。
5. `STORYBOOK_RENDER_ENABLED` は `true` のままにする。`false` にすると、未失効の外部 runner が 1 台も無いテナントでは Storybook ビルドの作成と再実行が 400 になる。

戻した後に止まったビルドがあれば、上の「止まったビルドの確認と復旧」で回収する。
