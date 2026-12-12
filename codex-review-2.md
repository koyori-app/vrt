# VRT-32 設計再レビュー

改稿した `docs/external-runners.md` を最初から読み直した。世代管理、handoff_pending、UUID による管理権限、公開 URL、PR 分割の方向は改善している。ただし、計画の保存項目、失敗時の状態遷移、再送時の認可、旧キューの切り替えには修正が必要。以下は草案の静的レビューであり、実装の不具合を実行確認した報告ではない。

草案の行番号は今回の読み取り時点。コードのパスはリポジトリルートからの相対パス。

## 前回 1〜12 の解消状況

1. **部分** — lease_id と行ロックで旧世代の排除は解消。ただしロック内のストレージ IO が heartbeat と回収を塞ぐ（R5）。
2. **部分** — compare 引き渡しの修復は handoff_pending で解消。依頼文にある finalize/retry と render_jobs 作成の同一トランザクション化は、草案本文には明記されていない（R4）。
3. **部分** — 旧 runner を止める手順は追加されたが、旧 API の投入停止境界と apalis の Queued の移送が欠ける（R2）。
4. **解消** — SERVICE_ADMIN_USER_IDS による既存 UUID の明示指定と再起動による付与・剥奪で、ユーザー名の曖昧さを排除している。
5. **部分** — plan の固定と受領照合は追加されたが、保存形式に screenshot_name と title がなく、保存処理で必要な値を取り出せない（R1）。
6. **部分** — PNG の同内容再送と通信タイムアウトは追加されたが、stories 再送が 409、終端 complete の再送が共通の running 必須規約と衝突する（R6）。
7. **解消** — 掃除タスクを専用 worker と JOB_WORKERS_ENABLED=true の API の双方から起動する設計になった。
8. **解消** — 公開 URL は APP_URL/api、compose 内は http://backend:3400 と分けられている。
9. **部分** — 入力上限は追加されたが、本文全体の上限とプロキシ上限の整合、同じリースによる並行転送の制限が残る（R8、R9）。
10. **部分** — running の runner_id 一意制約と bootstrap の取消維持は解消。claim 再開時の計画・途中結果維持とプロセス再起動後の扱いが不足する（R6）。
11. **解消** — A/B/C1/C2/C3/D の分割、protocol ヘッダ、タグ一致検査、Docker target の切り替えが追加された。C2 では旧 DB 接続経路を D まで残す、という D の記述を前提とする。
12. **部分** — pruning の維持と将来拡張の削除は解消。失敗したビルドでも流用済み画像を残す現行挙動は戻っておらず、不正名で他の story まで撮影しなくなる変更も入った（R7）。

## 指摘（重大度順）

### R1

**High / 「stories」「screenshots」「complete」「render_jobs」（草案:87、186〜195、220） / plan の保存形式では PNG の保存と baseline 流用を実装できず、成功確定の前提も不足 / 提案：必要な項目と成功条件を固定する。**

入力には title と screenshot_name がある一方、保存する plan は `[{ story_id, action }]` と明記されている。screenshots は「名前と title は plan から取る」としており、この形式では取得できない。reuse 対象の baseline エントリを名前で引く処理にも不足する。

保存する plan を少なくとも `[{ story_id, title, screenshot_name, action }]` とし、公開する応答を小さくしたければ応答形式だけ分ける。成功 complete は「plan が NULL でない・空でない」「stories での確定済み」「story_failures が空」「render 対象がすべて受領済み」を明記する。現状は plan 未作成や outcome=succeeded と失敗一覧の同時指定をどう扱うか未定義である。NULL を空計画扱いした場合に未撮影の成功となる点は、実装方法に依存する推測。

コードの根拠：`apps/backend/crates/job/src/render_build.rs:535` は screenshot_name で baseline を引き、同ファイル `:625` は title を metadata に保存する。

### R2

**High / 「切り替え手順（本番）」（草案:300〜310） / 移送後に旧 API が投入したジョブと、旧 fetcher が取得済みの Queued ジョブが取り残される / 提案：旧 producer の停止境界と移送対象の状態を確定する。**

旧 runner の停止は追加されたが、HTTP を動かしたまま旧 backend を新 backend に切り替えるため、移送トランザクションの終了後に旧 finalize/retry が apalis に投入する窓が残る。ローリング更新と進行中リクエストの drain をどう扱うかが必要である。

また、vendor の現行 fetcher は `apalis.get_jobs` で取得した時点では `Queued`、実処理開始時に `Running` にする。Running が無いことだけを確認し、Pending/Scheduled/Failed だけ移すと、停止時に取得済みの Queued を除外する。旧 render worker を止めると、そのキューの孤児回収に頼ることもできない。

移送前に旧 finalize/retry の受付を一時停止して進行中リクエストを完了させ、旧 API 内 render worker も含めて旧 consumer がいないことを確認する。HTTP 全体は維持してよいが、受付停止中に queued を作るなら新テーブルへ原子的に投入する実装が先に必要。残行には Queued を含め、再試行可能な Failed の条件と build の状態で振り分ける。Queued の存在を許容して移すか、Pending に戻してから移すかを手順に書く。

コードの根拠：`apps/backend/vendor/apalis-postgres/migrations/20251018165056_queue_jobs.sql:12`、`apps/backend/vendor/apalis-postgres/queries/task/lock_by_id.sql:4`、`apps/backend/vendor/apalis-postgres/queries/backend/reenqueue_orphaned.sql:18`。API 同居 render worker の入口は `apps/backend/src/server.rs:373`。

### R3

**High / 「stories」「complete」「掃除タスク」（草案:186〜188、220〜225、248〜251） / エラー時に render_jobs と builds が片方だけ終端になり、手動再試行も自動回収もできない状態が残る / 提案：失敗確定の DB 更新を一つのトランザクションとして定義する。**

stories の不正入力と成功 complete の受領不足では「ジョブは failed」とだけ書かれ、build の failed 遷移がない。このままなら build は rendering のままで、掃除対象は running なので回復せず、retry は failed の build しか受け付けない。逆に failed complete には build の failed 遷移だけが記載され、render_jobs の終端更新が明記されていない。render_jobs が running のままなら部分 UNIQUE により新しい retry ジョブの作成を妨げる。

すべての失敗入口（stories 検証、受領不足、failed complete、試行上限）で、build と render_jobs の failed・エラー・終了時刻・リースの終了を同一トランザクションで確定する。そのコミット後に GitHub 通知と pruning を実行する。掃除タスクの「条件付きの 1 文」は render_jobs だけの更新で済む意味にせず、build も含む原子性とロック順を記載する。通知は既存同様 best effort でよい。

コードの根拠：`apps/backend/crates/service/src/builds.rs:1002` は failed 以外の retry を拒否する。現行 render は `apps/backend/crates/job/src/render_build.rs:205` で build を failed にし、`:216` と `:218` で通知・pruning を行う。

### R4

**Medium / 「実装の分割」「render_jobs」（草案:79、348） / finalize/retry と新規ジョブ作成の原子性が本文から抜けている / 提案：依頼文の方針を草案にも明記する。**

今回の依頼文には「render_jobs を build 遷移と同一トランザクションで作成」とあるが、草案本文で同一トランザクションと書かれているのは claim の処理である。C3 の「投入先を変更」だけでは、既存 handler の状態変更後に別接続で enqueue する構造をそのまま踏襲できてしまう。

finalize_storybook と Storybook 用 retry のそれぞれについて、build の queued 遷移、部分撮影情報、render_jobs の INSERT を同一 DB トランザクションで行い、失敗時は全体を rollback する、と明記する。実装が未作成なので、ここは方針の否定ではなく文書への反映漏れの指摘。

コードの根拠：`apps/backend/crates/handler/src/handlers/ci.rs:562`、`apps/backend/crates/handler/src/handlers/builds.rs:479` は、サービス側の状態変更完了後にジョブを投入する。

### R5

**Medium / 「screenshots」「権限」「heartbeat」（草案:106、203〜210、234） / ストレージ IO の間にジョブ行を保持すると heartbeat と孤児回収が停止する / 提案：先行保存と短い確定トランザクションに分ける。**

PNG 保存はジョブ行のロック内でストレージに書く規約になった。ストレージが遅延・停止すると同じ行を必要とする heartbeat と回収が待たされる。リースは5分なのに転送タイムアウトは10分で、ストレージ側の処理期限も規定されていない。条件次第では正常 runner がリース切れになり、繰り返し全撮影をやり直す。再現する時間と規模は環境に依存する推測だが、ロックによる相互待ちは設計から生じる。

リクエスト本文を制限・受信し、短い所有確認後に世代固有の新規キーへストレージ保存し、短いトランザクションで所有者・lease_id・有効期限を再確認して screenshot 行を確定する。拒否時は保存物を補償削除する。ストレージ IO は DB ロック外で期限を付ける。complete の baseline 流用にも同じ規約を適用する。

既存コードもこの問題を理由にストレージ保存をロック外にしている：`apps/backend/crates/service/src/screenshots.rs:378`。

### R6

**Medium / 「権限」「claim」「stories」「complete」「ランナー側の通信規約」（草案:106〜109、130〜131、152〜175、190、226） / 応答消失と再開の規約が互いに矛盾し、安全に再送できない / 提案：再開・再送を各操作の状態遷移として明記する。**

- stories が保存された後に応答を失うと、再送は必ず409になる。計画を取り直すAPIもなく、通信規約で処理が定義されている409は lease_lost だけである。同一リース・同一入力なら固定済み計画を200で返し、異なる入力だけを専用の競合として拒否する。
- complete 再送は終端ジョブでも200とする一方、共通認可は state=running 以外をすべて lease_lost とする。handoff_pending も含め、同じリースの同じ確定結果を読み取り専用で返す例外を、running/期限検査より前の状態分岐として定義する。別の retry ジョブや旧世代には作用させない。
- claim 再開で既存ジョブを返す場合に、初回 claim の screenshots 全削除を行うか不明である。再開では lease_id・plan・保存済み画像・集計を維持し、必要な計画と受領情報を取得できるようにする。期限切れの running を再開応答しないことも明記する。
- 「同じトークンの2つ目は何も撮れない」は現規約では保証できない。両方に同じ job_id と lease_id が返れば、両方とも撮影・送信できる。1トークン1プロセスを運用上の制約として説明するだけで十分であり、単一プロセスであるとサーバーが保証する説明は削る。

最後の重複プロセス防止を厳密に実装する必要は今回ない。同じ入力の再送が安全で、利用者へ制約を正確に説明できればよい。

### R7

**Medium / 「stories」「complete」（草案:186〜188、220〜225） / 不正名や一部失敗時に、既存では残った他の story の結果まで失う / 提案：失敗の粒度と部分結果の扱いを決める。**

現行は不正 screenshot 名を story 単位の非 retryable 失敗として記録し、他の story の撮影と baseline 流用を続け、最後に build を failed にする。改稿は名前が一つ不正でも stories の時点でジョブ全体を failed にするため、残りの画像は撮られない。また baseline 流用は succeeded 分岐だけなので、一部の render story が失敗したビルドには reuse 画像が残らない。

既存挙動を維持するなら、不正名を計画上の story 失敗として固定し、有効な story は処理する。story 単位の失敗 complete でも、計画の有効な reuse 対象を処理してから build を failed にする。意図的に変更するなら、「現行どおり」の説明から切り離し、失敗ビルドで確認できる画像が減る変更として明記する。pruning 維持は反映済み。

コードの根拠：`apps/backend/crates/job/src/render_build.rs:498`、`:535`、`:659`、`:925`。

### R8

**Medium / 「入力と転送の上限」（草案:273〜277） / 件数・文字数の上限とHTTP本文上限が一致せず、許容する入力を転送できない / 提案：JSONの総バイト上限と各経路の設定を揃える。**

stories は最大10,000件、各文字列512文字だが、backend側のJSON本文上限が書かれていない。axumの既定の2MBなら、件数上限内の通常の大規模な一覧でも先に拒否される。また文字数制限ではUTF-8やJSONエスケープのバイト数を抑え切れず、組み合わせによってfrontendの既定25MiB上限も超える。

stories と complete に総バイト上限を定義し、backend の抽出器・外側レイヤーと frontend プロキシの上限を整合させる。既定25MiBに収めるのが最小で、上限を超えたときの413を永久エラーとして扱う規約も書く。screenshot_name は表の512文字とは別に既存の255バイト規則が実効上限であることを示す。PNGについてもRequestBodyLimitLayerだけでなく、Bytes等の抽出器側上限を合わせる。

コードの根拠：`apps/backend/crates/handler/src/routes/ci.rs:17`、`apps/frontend/src/routes/api.$.ts:22`、`apps/backend/crates/common/src/validation.rs:88`。

### R9

**Medium / 「入力と転送の上限」（草案:278〜280） / リース単一性では並行転送や無期限の追記を制限できない / 提案：全面的なレート制限ではなく、資源を占有する操作に固定の制限を置く。**

「1リースに1ジョブ」でも、改変runnerは同じbundleの並行GETやログ付きheartbeatの連打を行える。bundle取得回数無制限とログ1回200行の組み合わせは、同時使用帯域やログ総量の上限にはならない。「runner数が少数」という仮定は、個々のrunnerの並行要求を制限しない。APIやストレージの資源枯渇が起きる規模は推測であり、実測はしていない。

最低限、runner単位のbundle同時転送数を1、PNG転送も小さい固定数にし、超過時は429または待ち受け上限付きで制限する。ログにはジョブ単位の総バイト上限または保存側の打ち切りを設け、リース更新そのものはログの打ち切り後も継続できるようにする。複雑な汎用レート制限基盤は不要。

## 既存コードとの整合の補足

- 管理者をUUID指定にした説明は、`upsert_oauth_user` が既存ユーザーのusernameを同期しない現行コードと整合する。
- API同居構成の掃除タスク追加、公開URLへの /api 追加、bootstrapの取消維持、protocol版による互換判定は妥当。
- compare引き渡しを別接続として扱い、handoff_pendingから同じキーで再投入する方式は、現行の `enqueue_idempotent` の使い方と整合する。
- 「現行 apalis と同じ試行上限」は依然として数値・数え方が曖昧。renderのMAX_RETRIESと、apalis.jobsのmax_attempts・孤児回収によるattempts加算は別の仕組みなので、実装時は総claim回数の上限を明示する。今回は新たな重大指摘には数えない。
- 草案:91の「runners(id)に部分インデックス」は対象表の書き間違い。runner_idとstateを持つrender_jobsに作成する。

## 「決めていないこと」への推奨

改稿版にはこの節がないため、前回の4項目に対する推奨を記載する。

- **管理者付与：SERVICE_ADMIN_USER_IDSを推奨。** 今回のUUID指定を採用する。初回ユーザー方式やユーザー名の照合へ戻す必要はない。
- **取り合い：FIFOを推奨。** 専用ネットワーク必須の用途を今回の範囲外と明記したので、プロジェクト優先などの制御は追加しない。
- **ログ：heartbeat同梱を推奨。** 重複追記を許容する方針で十分。ただし1回の上限に加えて総量を制限し、ログ処理がheartbeatを止めないようにする。
- **同時実行：1プロセス1資格情報1ジョブを維持。** プロセス同一性の厳密な保証は不要だが、claim再開の挙動を確定し、同じ資格情報の複数利用を防げるという説明はしない。

## 確認範囲

今回読み直したファイル（コードは該当箇所の抜粋を確認）：

- docs/external-runners.md（全文）
- apps/backend/crates/job/src/render_build.rs
- apps/backend/crates/job/src/compare_build.rs
- apps/backend/crates/service/src/screenshots.rs
- apps/backend/crates/service/src/builds.rs
- apps/backend/crates/service/src/auth.rs
- apps/backend/crates/service/src/build_logs.rs（検索）
- apps/backend/crates/service/src/storage/*.rs（タイムアウト等の検索）
- apps/backend/crates/handler/src/handlers/ci.rs
- apps/backend/crates/handler/src/handlers/builds.rs
- apps/backend/crates/handler/src/routes/ci.rs
- apps/backend/crates/handler/src/extractors.rs
- apps/backend/crates/common/src/db.rs
- apps/backend/crates/common/src/validation.rs
- apps/backend/src/server.rs
- apps/backend/vendor/apalis-postgres/migrations/20251018165056_queue_jobs.sql
- apps/backend/vendor/apalis-postgres/queries/task/lock_by_id.sql
- apps/backend/vendor/apalis-postgres/queries/task/ack.sql
- apps/backend/vendor/apalis-postgres/queries/backend/reenqueue_orphaned.sql
- apps/backend/vendor/apalis-postgres/src/ack.rs
- apps/backend/vendor/apalis-postgres/src/ 配下（Queued・Running・孤児回収の検索）
- apps/frontend/src/routes/api.$.ts
- docker-compose.prod.yml
- apps/backend/Cargo.toml

前回レビューで読んだ調査メモ・supervision・liveness・Dockerfile等の内容も照合に利用したが、今回全文を再読したものとしては数えていない。リポジトリ内のファイルは変更していない。テスト、実通信、移行の実行、障害再現は行っていない。

SUPERSET_WORKER_DONE
task: VRT-32-design-review
summary: 前回12件は4件解消・8件部分解消。計画形式、移行境界、失敗時の状態整合にHigh、再送と転送制御等にMediumが残る。
files: リポジトリ内はnone。指定のscratchpad/codex-review-2.mdのみ作成。
checks: 上記「確認範囲」の静的確認。実行検証は未実施。
handoff: High: R1計画の保存項目、R2旧APIとQueuedを含む移行、R3失敗状態の原子的な確定。Medium: R4原子的な投入の明記、R5ロック内IO、R6再送と再開、R7部分結果の後退、R8本文上限、R9並行転送とログ総量。未対応ではジョブ停止・移送漏れ・リース切れ再処理のリスクが残る。
