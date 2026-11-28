# CI 連携・`vrt` CLI リファレンス

CI から VRT へビルドを送信するための `vrt` CLI リファレンスと、低レベル HTTP API の仕様をまとめる。
変更検出と部分撮影（`vrt stamp` / `vrt plan` / `--only-changed` / capture plan）の詳細は [docs/selective-capture.md](selective-capture.md)、Storybook レンダリング時の静止・検証仕様は [docs/storybook-rendering.md](storybook-rendering.md) を参照。

## ビルドモード

| mode | 誰が撮るか | CI が送るもの |
| --- | --- | --- |
| `screenshots`（既定） | CI | PNG を 1 枚ずつ |
| `storybook` | VRT のサーバー | ビルド済み Storybook の zip 1 本 |

どちらも finalize 以降（比較・レビュー・baseline 昇格）は同じ経路を通る。

## `vrt` CLI の入手

同梱の CLI（`apps/backend/crates/cli`、バイナリ名 `vrt`）を使うと、ビルド作成 → zip 化 → アップロード → finalize までを 1 コマンドで済ませられる。branch / commit は git から自動で拾う。

入手方法は 2 つあり、**リリース版のバイナリを取得するのが速い**（ソースビルドは初回 15〜20 分かかる）。

### リリースバイナリを取得（推奨）

`cli-v*` タグごとに配布している。配布ターゲットは `x86_64` / `aarch64` の Linux（`-unknown-linux-gnu`）と macOS（`-apple-darwin`）。

```bash
VRT_CLI_VERSION=cli-v0.1.0
VRT_CLI_TARGET=x86_64-unknown-linux-gnu
BASE="https://github.com/koyori-app/vrt/releases/download/${VRT_CLI_VERSION}"

# チェックサムはアーカイブ名込みで記録してあるので、配布時のファイル名のまま落とす
curl -fsSL -O "${BASE}/vrt-${VRT_CLI_TARGET}.tar.gz"
curl -fsSL -O "${BASE}/vrt-${VRT_CLI_TARGET}.tar.gz.sha256"

# 検証してから展開する（macOS は shasum、Linux は sha256sum -c でも同じ）
shasum -a 256 -c "vrt-${VRT_CLI_TARGET}.tar.gz.sha256"

tar xzf "vrt-${VRT_CLI_TARGET}.tar.gz" && chmod +x vrt
```

### ソースからビルド

Cargo ワークスペースは `apps/backend`（Linux は `mold` が必要）。

```bash
cd apps/backend
cargo build --release -p vrt-cli   # target/release/vrt が生成される
```

## `vrt upload`（`storybook` モード）

### 基本的な使い方

```bash
export VRT_URL=https://vrt.example.com
export VRT_TOKEN=...                              # write:build（--wait を使うなら read:build も）
export VRT_PROJECT=<tenant-slug>/<project-slug>   # CI usage タブに出る値

# 全ストーリーを撮る（storybook-static を丸ごと送る）
pnpm build-storybook
vrt upload --dir ./storybook-static

# 変更されたストーリーだけ撮り直す（TurboSnap 相当）
# build は vrt stamp に実行させる（後追いの stamp は受け付けない）
vrt stamp --dir ./storybook-static -- pnpm build-storybook --stats-json
vrt upload --dir ./storybook-static --only-changed --wait
```

`--url` / `--token` / `--project` はフラグでも環境変数（`VRT_URL` / `VRT_TOKEN` / `VRT_PROJECT`）でも渡せる。トークンはログに出さない。

### `--wait` と終了コード

`--wait` を付けるとビルドが決着するまでポーリングし、終了コードで結果を返す。CI のジョブをそのまま落とせる。

| 終了コード | 意味 |
| --- | --- |
| `0` | `passed`（または `--exit-zero-on-changes` が効いた `changes_detected`） |
| `1` | `changes_detected`（要レビュー） |
| `2` | `failed` / `rejected`、設定不備、通信失敗、タイムアウト等 |

### `--pull-request <番号>`

`--pull-request <番号>`（環境変数 `VRT_PULL_REQUEST`）を渡すと、そのビルドが PR に紐付き、レビュー UI へのリンクが PR コメントとして掲示される（同じ PR のコメントは 1 件に集約され、新しいビルドで更新される）。省略すると PR コメントは出ない。コミットステータスは PR 番号が無くても付く。

### `--exit-zero-on-changes`

`--exit-zero-on-changes` を付けると `changes_detected` の終了コードが 1 から 0 になる。差分の出たビルドは承認待ちであって壊れてはいないので、チェック一覧の赤を本物の失敗だけに絞れる。

- 値にブランチ名を渡すと（`--exit-zero-on-changes=main`）PR 以外でそのブランチのときだけ緑にでき、main は緑・PR は赤という運用ができる
- PR の実行では `--pull-request <番号>` または `VRT_PULL_REQUEST` を必ず渡す。これにより PR の head ブランチを `main` と名付けても、保護対象の main として扱われない
- `true` / `false` も書ける（値なしは `true` と同じ）。`true` は PR を含めて常に有効
- ブランチ名は完全一致で、`failed` / `rejected`（終了コード 2）には効かない——壊れたビルドまで隠すと、この旗が本物の失敗を見えなくするため
- 値は `--exit-zero-on-changes=main` のように `=` で繋ぐ。空白区切り（`--exit-zero-on-changes main`）は受け付けない（値を省いたときに後ろの語を値として飲み込み、書き間違いがエラーにならないまま旗だけ無効になるのを防ぐため）
- `true` / `false` 以外はすべてブランチ名として扱うので、`TRUE` のような綴り違いは「一致しないブランチ名」になる。差分が出たのに旗が効かなかったときは、解釈した値と実際のブランチを警告ログに出す

### `--json` の出力契約

`--json` を付けると、build ID・build 番号・slug・最終ステータス・終了コードを stdout へ JSON で 1 行だけ出す。GitHub Action など呼び出し元がパースしやすいよう、このときログはすべて stderr に回る。

```json
{"build_id":"…","build_number":123,"tenant_slug":"koyori","project_slug":"task","status":"changes_detected","exit_code":1}
```

エラー時の出力契約は次のとおり。

- **finalize 到達前の失敗**: 設定不備、ネットワークエラー、stats JSON の解析失敗など、ビルドを作成して finalize まで到達できなかった場合は stdout は空のまま stderr にエラーを出して終了コード 2 で終わる。呼び出し元は「stdout が空で非ゼロ終了」を必ず処理すること
- **`--wait` のポーリング失敗・タイムアウト（既定 30 分）**: finalize には成功しているため JSON は 1 行出る。finalize 時点の既知情報（`build_id` / `build_number` / `tenant_slug` / `project_slug` / finalize 直後の `status`）に `exit_code: 2` と失敗理由の `error` フィールドを添えて出す。呼び出し元は少なくとも `build_id` を取り出して結果 URL の組み立てや再ポーリングに使える
  ```json
  {"build_id":"…","build_number":123,"tenant_slug":"koyori","project_slug":"task","status":"processing","exit_code":2,"error":"timed out after 1800s …"}
  ```
- **ビルド自体が `failed` / `rejected` で終端した場合**: サーバーが失敗理由（`error_message`、どのストーリーで落ちたか等）を返した場合も、その理由が `exit_code: 2` とともに `error` に載る
- **成功時**: `error_message` が無い成功時は `error` キーが出ない契約は変わらない

### `--only-changed`

`--only-changed` を使う場合の前提条件（`--stats-json`、`vrt stamp` による provenance、git 履歴、全撮影へフォールバックする条件、`--commit` の扱い）は [docs/selective-capture.md](selective-capture.md#storybook-モードでの---only-changed) を参照。

## 低レベル CI API（`curl` で直接叩く）

CLI を使わず HTTP API を直接叩く場合の手順。PAT は UI の **Settings → Personal access tokens** で発行する（`write:build` と、ポーリング用に `read:build`）。同じスニペットはプロジェクト画面の **CI usage** タブにもテナント / プロジェクトの slug 入りで表示される。

### `screenshots` モード（既定）

```bash
export VRT_URL=https://vrt.example.com
export VRT_TOKEN=...        # CI のシークレットから

# 1. ビルドを作る（PAT に write:build が必要）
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

# 3. finalize。ここで比較ジョブが積まれる
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/finalize" \
  -H "Authorization: Bearer $VRT_TOKEN"

# 4. queued / processing を抜けるまでポーリングする
curl -sS "$VRT_URL/v1/ci/builds/$BUILD" -H "Authorization: Bearer $VRT_TOKEN"
```

最終ステータスは `passed`（差分なし）か `changes_detected`（要レビュー）か `failed`。`changes_detected` で CI を落としたい場合は 4 のレスポンスの `status` を見て終了コードを決める。

部分アップロードを行う場合は、撮影開始前に `POST /v1/ci/builds/{build_id}/plan` で計画を固定する（[docs/selective-capture.md](selective-capture.md#部分アップロードは撮影前に計画を固定するcapture-plan)）。

### `storybook` モード

```bash
# 1. mode を指定してビルドを作る
BUILD=$(curl -sS -X POST \
  "$VRT_URL/v1/ci/projects/<tenant-slug>/<project-slug>/builds" \
  -H "Authorization: Bearer $VRT_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"branch":"'"$GIT_BRANCH"'","commit_sha":"'"$GIT_SHA"'","mode":"storybook"}' | jq -r .id)

# 2. storybook-static を固めて 1 本だけ上げる（zip は 200MB まで）
pnpm build-storybook
(cd storybook-static && zip -qr ../storybook-static.zip .)
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/storybook" \
  -H "Authorization: Bearer $VRT_TOKEN" \
  -F "file=@./storybook-static.zip"

# 3. finalize。ここでレンダリングジョブが積まれる
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/finalize" \
  -H "Authorization: Bearer $VRT_TOKEN"
# 撮り直しを絞りたいときは only_story_ids を渡す（下の補足を参照）

# 4. queued / rendering / processing を抜けるまでポーリングする
curl -sS "$VRT_URL/v1/ci/builds/$BUILD" -H "Authorization: Bearer $VRT_TOKEN"
```

### `storybook` モード API の補足

- **部分撮影（`only_story_ids`）**: finalize のボディは任意。`{"only_story_ids": ["button--primary", …], "expected_baseline_commit_sha": "…"}` を渡すと、そのストーリー ID だけを撮影し、残りは baseline のスクリーンショットを流用する（baseline に無い新規ストーリーは指定に無くても撮影される）。ボディ無し・空・`only_story_ids: null` は全撮影。`screenshots` モードで渡すと 400（部分アップロードは `POST /v1/ci/builds/{id}/plan` を使う）。どのストーリーを渡すべきかは `vrt upload --only-changed` が自動で決める
- **`expected_baseline_commit_sha`（`only_story_ids` 指定時は必須）**: 差分計画の起点にした baseline のコミット SHA（ビルド作成レスポンスの `baseline_commit_sha`）。サーバーは現在の baseline と照合してから流用と比較の対象として固定する。ずれていれば 409 で拒否されるので再計画する。全撮影ビルドは固定されず、比較時点の最新 baseline と比較される
- **エンドポイント競合（409）**: `storybook` モードのビルドに `POST .../screenshots` すると 409。バンドルは 1 ビルドにつき 1 本だけで、2 回目のアップロードも 409
- **ステータス遷移と失敗**: finalize 後は `pending → queued → rendering → processing → …` と進む。`rendering` 中に 1 ストーリーでも撮れなければビルドは `failed` になり、`error_message` にどのストーリーで落ちたかが入る
- **再実行（Retry）**: `failed` のビルドは UI の **Retry build**（`POST /v1/builds/{build_id}/retry`、admin 以上）で再実行できる。`storybook` モードはアップロード済みバンドルの再レンダリングから、`screenshots` モードは比較からやり直す（一時的なレンダリング不調など環境起因の失敗を CI の再プッシュ無しで拾い直す用途）
- **撮影サイズ（Viewport）**: プロジェクト設定の **Storybook viewport**（既定 1280x720）。UI の **Settings** タブか `PATCH /v1/projects/{id}` の `viewport_width` / `viewport_height` で変更できる
- **実行構成**: 内蔵 worker 構成ではサーバー側に Chromium が必要（`CHROMIUM_PATH`）。外部 runner 構成は API に `STORYBOOK_RENDER_ENABLED=true` / `RENDER_WORKER_ENABLED=false` を設定し、`CHROMIUM_PATH` は `/app/vrt-runner` を動かすサービス側へ設定する。同梱の Docker イメージには両バイナリと Chromium が入っている（詳細は [docs/architecture.md](architecture.md#独立-runner)）

## スクリーンショット名の規則（全経路共通）

スクリーンショット名の規則は全経路——capture plan、PNG アップロード、finalize の `captured_names`、`storybook` モードのレンダリング（サーバーが `{title}/{name}` から生成する名前）——で共通である。

- 空でないこと
- 前後に空白が無いこと
- 制御文字（NUL・エスケープ・改行等）を含まないこと
- **Unicode NFC 正規化後**に **255 バイト**（文字数ではなく UTF-8 バイト長）以内であること

規則に合わない名前は入口（計画・アップロード・レンダリング）で拒否される。

- **空白付きの名前は trim せず拒否する**: サーバーが名前を黙って書き換えると、計画に載せた名前や絞り込み判定に使う名前と、保存された名前がずれて突き合わせが成立しない（`storybook` モードでの破壊的変更の背景は [docs/storybook-rendering.md](storybook-rendering.md#ストーリー名規則と破壊的変更)）
- **NFC 正規化**: 非 ASCII の名前は受理時に Unicode NFC へ正規化して保存・比較する。OS によって同じ見た目の名前が NFC / NFD で割れ（macOS の APFS は NFD を返す）、バイト一致の突き合わせが `removed` + `added` に化けるのを防ぐためである

## CLI 開発者向け: 配布ソース（`.git` 無し）での検証

`vrt-cli` のテストは、`.git` の無い配布ソース（`git archive` の展開結果）でも自己完結で通ることを保証する。CI は git checkout（`.git` あり）で走るため、この性質は CI の緑だけでは確認できない。確認は archive 展開下での実測で行う。

```bash
tmp=$(mktemp -d)
git archive HEAD | tar -x -C "$tmp"
cd "$tmp/apps/backend"
cargo test -p vrt-cli
```

テストを追加するときは、開発リポジトリの HEAD や `.git` のメタデータに依存させず、`vrt_cli::test_support::init_test_repo` の一時リポジトリで自己完結させること。
