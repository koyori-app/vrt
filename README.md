# VRT

Visual regression testing as a service. CI が撮ったスクリーンショットを受け取り、
承認済みの baseline と 1 枚ずつ突き合わせ、差分を人間がレビューして承認すると
その結果が次の baseline になる — という一周を回すための SaaS。

- **マルチテナント**: テナント（組織）> プロジェクト > ビルド > スクリーンショット
- **CI からは PAT ひとつ**: ビルド作成 → PNG / Storybook アップロード → finalize → ポーリング
- **レビュー UI**: 差分のサイドバイサイド / オーバーレイ / スワイプ表示、キーボード操作
- **GitHub App 連携**: PR にレビュー結果を commit status とビルドリンクのコメントで返す（任意）

## 構成

| ディレクトリ | 中身 |
| --- | --- |
| `apps/backend` | Rust / axum / SeaORM / apalis（`backend`・`vrt-worker`・`vrt-runner`・`vrt` CLI） |
| `apps/frontend` | TanStack Start (React 19) + Tailwind。SSR + `/api/*` プロキシ |
| `e2e` | Playwright。独立した pnpm ルート |
| `docs` | アーキテクチャ・CI / CLI リファレンス・各種仕様書 |

データストアは Postgres（本体 + ジョブキュー）と Valkey（セッション / OAuth state）。
スクリーンショットの実体はローカルディレクトリか S3 互換ストレージ。

## クイックスタート

```bash
docker compose up --build -d
```

- frontend: <http://localhost:3000>
- backend: <http://localhost:3500>（OpenAPI ビューアは `/scalar`）

マイグレーションは `migration` サービスが one-shot で適用する（冪等）。
止めるときは `docker compose down`、DB ごと捨てるなら `docker compose down -v`。

> compose の環境変数はすべて開発用のダミー。**本番では使わないこと。**
> OAuth ログインを実際に試すには、自分の GitHub / GitLab OAuth アプリの
> クライアント ID / シークレットを `docker-compose.yml` に入れる。

## 開発

Postgres と Valkey だけ compose から借りて、アプリはホストで動かすのが速い。

```bash
docker compose up -d db redis migration
```

### backend

```bash
cd apps/backend
cargo run --bin backend          # :3400 で待ち受け
cargo test --workspace           # 統合テストは testcontainers で DB を自前起動
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

- `.env` かシェルの環境変数で `DATABASE_URL` / `REDIS_URL` などを渡す。必須項目は `crates/common/src/settings.rs` を参照（不足していれば起動時に落ちる）
- Linux では `.cargo/config.toml` が `mold` リンカを要求するため、`mold` を入れておく
- `storybook` モードのレンダリングには Chromium が必要（`CHROMIUM_PATH` で指定。未設定時は storybook モードのみ無効化）。`cargo test` のレンダリング系テストは `CHROMIUM_PATH` → `PATH` → Playwright キャッシュ（`~/.cache/ms-playwright`）の順に探し、無ければスキップする
- Render worker やジョブワーカーは `cargo run --bin vrt-runner` / `vrt-worker` として API から分離して起動できる（構成とデプロイ手順は [docs/architecture.md](docs/architecture.md)）
- 別ホストの外部 runner は、画面（`/settings/runners` またはテナント設定）で発行したトークンを `VRT_RUNNER_TOKEN` に渡して起動する（導入・監視・ロールバックは [docs/runner-operations.md](docs/runner-operations.md)）

### frontend

```bash
cd apps/frontend
pnpm install
pnpm openapi     # backend から openapi.json を書き出し → api.d.ts を生成
pnpm dev         # :3000。/api は vite プロキシで backend へ
pnpm test        # i18n 辞書・言語解決の単体テスト
pnpm typecheck
pnpm build
```

`src/generated/api.d.ts` は gitignore。**`openapi.json` はコミットする** —
これが frontend にとって唯一の契約ファイルで、CI の `openapi-drift-check` が
backend からの再エクスポートと突き合わせて守っている。

バックエンドの API を変えたら:

```bash
cd apps/frontend && pnpm openapi && git add openapi.json
```

画面文言（i18n）は `apps/frontend/src/lib/i18n/resources/`（`en.ts` → `ja.ts`）で管理している。詳細は [apps/frontend/README.md](apps/frontend/README.md) と [docs/architecture.md](docs/architecture.md#表示言語i18n)。

### e2e

```bash
docker compose up -d db redis
cd e2e && pnpm install
pnpm exec playwright install chromium --with-deps   # 初回のみ
pnpm exec playwright test
```

backend と frontend は Playwright の `webServer` が自前で起動する。
詳細とテスト専用ログイン口の仕組みは [e2e/README.md](e2e/README.md)。

## CI からスクリーンショットを送る

ビルドには 2 つのモードがある。どちらも finalize 以降（比較・レビュー・baseline 昇格）は同じ経路を通る。

| mode | 誰が撮るか | CI が送るもの |
| --- | --- | --- |
| `screenshots`（既定） | CI | PNG を 1 枚ずつ |
| `storybook` | **VRT のサーバー** | ビルド済み Storybook の zip 1 本 |

事前に UI の **Settings → Personal access tokens** で `write:build`（ポーリングもするなら `read:build`）を持つ PAT を発行し、`VRT_TOKEN` として CI のシークレットに入れておく。同じスニペットはプロジェクト画面の **CI usage** タブからも確認できる。

### `storybook` モード（`vrt` CLI・推奨）

CI 側にブラウザを用意せず、ビルド済み Storybook をサーバー側でヘッドレス Chromium 撮影する方式。
同梱の `vrt` CLI（`cli-v*` の GitHub Releases から取得、または `cargo build --release -p vrt-cli`）で 1 コマンド実行できる。

```bash
export VRT_URL=https://vrt.example.com
export VRT_TOKEN=...
export VRT_PROJECT=<tenant-slug>/<project-slug>

# 全ストーリーを撮る
pnpm build-storybook
vrt upload --dir ./storybook-static --wait

# 変更されたストーリーだけ撮り直す（TurboSnap 相当）
vrt stamp --dir ./storybook-static -- pnpm build-storybook --stats-json
vrt upload --dir ./storybook-static --only-changed --wait
```

`--wait` は決着まで待機して終了コード（`passed`=0 / `changes_detected`=1 / `failed`=2）を返す。
バイナリのチェックサム検証、`--pull-request` / `--exit-zero-on-changes` / `--json` などのオプション、低レベル API は [docs/ci-and-cli.md](docs/ci-and-cli.md) を参照。

### `screenshots` モード（既定）

CI 側で撮った PNG をそのまま送る方式。

```bash
export VRT_URL=https://vrt.example.com
export VRT_TOKEN=...

# 1. ビルドを作る
BUILD=$(curl -sS -X POST \
  "$VRT_URL/v1/ci/projects/<tenant-slug>/<project-slug>/builds" \
  -H "Authorization: Bearer $VRT_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"branch":"'"$GIT_BRANCH"'","commit_sha":"'"$GIT_SHA"'"}' | jq -r .id)

# 2. スクリーンショットを 1 枚ずつ上げる（1 枚 25MB まで）
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/screenshots" \
  -H "Authorization: Bearer $VRT_TOKEN" \
  -F "name=home-page" \
  -F "file=@./screenshots/home-page.png"

# 3. finalize（比較ジョブを投入）
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/finalize" \
  -H "Authorization: Bearer $VRT_TOKEN"

# 4. queued / processing を抜けるまでポーリング
curl -sS "$VRT_URL/v1/ci/builds/$BUILD" -H "Authorization: Bearer $VRT_TOKEN"
```

最終ステータスは `passed` / `changes_detected` / `failed`。
`vrt plan` による対象ストーリーの絞り込みや部分アップロード（capture plan）の手順は [docs/selective-capture.md](docs/selective-capture.md) を参照。

GitHub App を設定してあれば、承認 / 却下の結果は PR の commit status とコメントに返る（[docs/github-app.md](docs/github-app.md)）。

## ドキュメント

| ドキュメント | 内容 |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | 全体構成・クレート依存・認証・状態機械・独立ワーカー / runner・ストレージ・content hash 比較・i18n |
| [docs/runner-operations.md](docs/runner-operations.md) | Render runner の導入・外部 runner の追加・実行時間の上限・監視・障害対応・ロールバック |
| [docs/ci-and-cli.md](docs/ci-and-cli.md) | `vrt` CLI の入手・全オプション（`--exit-zero-on-changes` / `--json` 等）・低レベル CI API・名前規則 |
| [docs/selective-capture.md](docs/selective-capture.md) | 変更検出と部分撮影（`vrt stamp` / provenance・`vrt plan`・capture plan API・`--only-changed`） |
| [docs/storybook-rendering.md](docs/storybook-rendering.md) | Storybook レンダリング仕様（アニメーション / キャレット静止・Web Font 待ち・fail-closed 検証・`prefers-reduced-motion`） |
| [docs/github-app.md](docs/github-app.md) | GitHub App の作成・環境変数・権限・PR ステータス / コメント連携 |
| [docs/worker-supervision.md](docs/worker-supervision.md) | ジョブワーカーの分離と停止検知の設計 |
| [docs/saas-change-detection-and-performance.md](docs/saas-change-detection-and-performance.md) | 変更検出と比較性能の現状および最適化方針 |
| [docs/content-hash-upload-reuse.md](docs/content-hash-upload-reuse.md) | content hash による送信省略の要否見積もりと設計 |
| [docs/dom-hash-relaxed-threshold.md](docs/dom-hash-relaxed-threshold.md) | DOM と CSSOM の一致で画素比較の閾値を緩める仕組みの設計 |
| [docs/dom-hash-normalization-measurement.md](docs/dom-hash-normalization-measurement.md) | DOM と CSSOM 正規化の実測結果 |
