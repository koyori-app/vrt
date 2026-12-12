# VRT-32 外部ランナー設計レビュー（4回目）

F1・F3・F4は解消。F2の「終端履歴があるretryを捨てる」問題は解消したが、取り込みの分岐に補完が必要。所有確認の判定順と終端後のlease_id保持は整合している。以下は設計と既存コードの静的確認であり、実行して再現した不具合の報告ではない。

## F1〜F4の解消状況

- **F1：解消** — reuseのロック外保存、確定時の世代・既存行の再確認、未採用物の補償削除、最終遷移の所有再確認が明記された（草案:257〜269）。
- **F2：部分** — 終端履歴と有効行の区別、同一トランザクション化、D前の確認は反映済み。ただし再比較待ちのqueuedと履歴0件の扱いが不足する（N1・N2）。
- **F3：解消** — 終端後もlease_idと受信outcomeを残すため、同じfailed completeは手順2を通り、手順3で200を返せる（草案:85〜90、121〜125、281）。
- **F4：解消** — PNG確定時にもcontent_hashを照合し、同内容は二重集計せず200、異内容は409。未採用物すべてを補償削除する（草案:234〜238）。

補足のstore_ci_screenshotへの名称訂正と、attemptsを新経路の総claim回数・上限3とする説明も反映済み。

## 指摘（重大度順）

### N1

**High / 「切り替え（C3）」「claim」（草案:195〜197、367〜371） / 再比較待ちのqueuedを撮影待ちと誤認し、比較対象の画像を削除・再撮影し得る / 提案：queuedの分類にrecompare_requested_atを含める。**

現行ではStorybookのqueuedは撮影待ちだけを意味しない。service::builds::recompareは撮影済み画像を保持したままstatusをqueuedにし、recompare_requested_atを設定する（apps/backend/crates/service/src/builds.rs:1186〜1192）。compare workerもこのqueuedから直接processingへ進む（apps/backend/crates/job/src/compare_build.rs:415付近）。

具体的には、過去のrenderに由来する取り込み対象のapalis行が残り、build自体は比較を終えて再比較待ちになっている場合。草案の新しい振り分けではqueuedなので新しい撮影ジョブを作り、claim時に保存済みscreenshotsを全削除する。再比較workerと競合すると、元の撮影結果を失い、空または撮り直した画像で比較する。古い対象行が残る条件は障害や遅延に依存するが、旧apalisの孤児回収はRunning/QueuedをPendingへ戻すため、現在のbuild状態と古いキュー行が一致する保証はない（vendor/apalis-postgres/queries/backend/reenqueue_orphaned.sql）。これは実行未確認の競合シナリオ。

queuedかつrecompare_requested_atありは比較の経路に残し、古いrender行だけをKilledにする。撮影ジョブを作るのはStorybookの撮影待ちqueuedまたはrenderingに限定する。この分類をbuild行のロック下で行い、再比較への遷移と直列化する。既存の由来印を使えば、新しい状態や列は不要。

### N2

**Medium / 「切り替え（C3）」（草案:367〜369） / 新テーブルに履歴がない通常の初回取り込みが未定義 / 提案：「有効な行がなければ、履歴0件を含めて新規作成」とする。**

新規作成条件は「終端の履歴行しか無ければ」とだけ書かれている。C3の初回には、旧APIが作ったqueued/renderingのbuildにrender_jobsが1行も無いのが通常であり、有効行あり・終端履歴ありのどちらにも明示的には入らない。

その場合の作成を省く実装なら旧ジョブが移送されず、apalis側だけKilledにすればqueuedのbuildを取り残す。これは実装済みの不具合の断定ではなく、中心となる移行経路の仕様漏れ。条件を「有効な行があれば統合、なければ履歴の有無にかかわらず作成」に変更すれば足りる。

### N3

**Low / 「失敗確定」（草案:281〜282） / 失敗理由と終了時刻がNULLになり、errorに理由を残す規約と矛盾する / 提案：errorとfinished_atを設定し、lease_expires_atだけをNULLにする。**

現文は「error, finished_at, lease_expires_atをNULL」と明記する。一方、成功申告を失敗扱いにした理由はerrorに残す（草案:266）としており、試行上限の失敗では受信completeもなくoutcome=NULLなので、ジョブ側の失敗理由まで空になる。終端ジョブの終了時刻も記録されない。

「errorに失敗理由、finished_atに確定時刻、lease_expires_atにNULLを設定する。lease_idと受信outcomeは保持する」と書き分ける。終端後のlease_idを保持する修正自体は正しい。

## 所有確認と既存コードとの整合

- runner_id → lease_id → 終端の同本文complete再送 → runningと期限、の順序は維持してよい。終端では期限がNULLでも手順3で返せる。heartbeat・PNG・storiesや異本文completeは手順3で拒否され、残ったlease_idだけで実行を再開することはできない。
- 回収後にqueuedへ戻す場合はrunner_id/lease_idを消し、新規claimでlease_idを再発行するので、同じrunnerによる再取得でも旧世代は拒否される。上限到達のfailedはoutcome=NULLなので、未受領completeを再送として承認しない。手順3の200は読み取り専用で終了し、reuseやbuild遷移を再実行しないという規約として読める。
- PNGとreuseの確定時に同じジョブ行をロックすることで、並行した要求の既存行再確認が直列化される。F1/F4のために別のロック基盤は不要。
- store_ci_screenshotは短い確定トランザクションと補償削除の参考箇所であり、同内容再送を200にする既存関数ではない。草案は独自の再確認手順を記しているので、この点は矛盾しない。
- 現行retry_failedは同じbuildをqueuedに戻し、旧handlerはonly_story_ids=Noneでrenderを投入する。履歴と新しい実行を分けた今回の修正はその挙動に合う。
- N3は今回確認した文書内の矛盾。前回版で導入されたか、今回の反映で新たに生じたかは、旧草案本文がないため断定していない。

## 確認範囲

全文：docs/external-runners.md、codex-review.md、codex-review-2.md、codex-review-3.md、VRT-32-research.md。前回レビューと調査報告はdocs内ではなくリポジトリルートにあった。

関連箇所：

- apps/backend/crates/job/src/render_build.rs（失敗処理、状態別処理、reuse保存、MAX_RETRIES）
- apps/backend/crates/job/src/compare_build.rs（冪等投入、比較の直列化、再比較queuedの受け付け）
- apps/backend/crates/service/src/builds.rs（retry_failed、recompare）
- apps/backend/crates/service/src/screenshots.rs（保存、重複確認、補償削除）
- apps/backend/crates/handler/src/handlers/builds.rs（旧retryの投入）
- apps/backend/crates/entity/src/builds.rs（状態と再比較の規約）
- apps/backend/crates/entity/src/_generated/builds.rs（関連フィールドの検索）
- apps/backend/vendor/apalis-postgres/queries/task/sink.sql
- apps/backend/vendor/apalis-postgres/src/ack.rs
- apps/backend/vendor/apalis-postgres/migrations/20251018165056_queue_jobs.sql
- apps/backend/vendor/apalis-postgres/queries/backend/reenqueue_orphaned.sql

指定のscratchpadに本報告のみ作成。リポジトリ内の編集・コミットなし。テスト、実通信、移行実行、障害再現は未実施。残る主なリスクはC3の取り込みが再比較の画像を壊すことと、初回取り込みの作成条件が実装者の解釈に依存すること。

SUPERSET_WORKER_DONE
task: VRT-32-design-review-4
summary: F1・F3・F4は解消、F2は部分。追加指摘はHigh 1件、Medium 1件、Low 1件。所有確認の判定順とlease_id保持は整合。
files: none
checks: docs/external-runners.md、codex-review.md、codex-review-2.md、codex-review-3.md、VRT-32-research.md全文、および上記関連コードの静的確認。実行検証なし。
handoff: High: N1 再比較待ちqueuedを取り込みで再撮影しない。Medium: N2 履歴0件の初回取り込みを明示。Low: N3 失敗時のerrorとfinished_atをNULLにしない。
