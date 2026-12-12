# VRT-32 外部ランナー設計・最終レビュー

`docs/external-runners.md` を全文読み直した。前回 R1〜R9 は **6件解消、3件部分解消**。試行上限の定義と部分インデックスの対象表も反映されている。残る重要な問題は、complete 内の baseline 流用を確定する際の世代確認・冪等性と、継続取り込みが過去の終端ジョブを新しい retry と同一視する点。設計の大枠や PR 分割を再検討する必要はなく、以下の処理規約を補えばよい。

リポジトリ内は編集していない。行番号は今回読んだ草案のもの。コードのパスはリポジトリルートからの相対パス。推測は明記する。

## R1〜R9 の解消状況

- **R1：解消** — plan に title/screenshot_name/action/reason が入り、固定済み計画・invalid 不在・失敗一覧なし・render 全件受領という成功条件が定義された（草案:88、257〜259）。
- **R2：部分** — 継続取り込みと Queued 対応で旧 API の遅延投入の窓は閉じたが、「同じ build の render_jobs が既にあれば捨てる」が過去の終端行まで含む（F2）。
- **R3：解消** — 全失敗入口についてジョブと build を同じトランザクションで failed にし、通知・pruning をコミット後に行う規約になった（草案:268〜278）。
- **R4：解消** — finalize_storybook と Storybook retry の queued 遷移・ジョブ作成を同一トランザクションにする旨が「投入」節に明記された（草案:97〜102）。
- **R5：部分** — PNG のストレージ先行保存と短い確定トランザクションは反映済み。ただし complete 内の reuse の保存には、IO 後の世代再確認と途中失敗からの再開規約がない（F1）。
- **R6：部分** — stories の同入力再送・claim 再開・運用制約の説明は解消。failed 確定時に lease_id を NULL にするため、failed complete の再送確認が通らない（F3）。
- **R7：解消** — 不正名は invalid として他の story を処理し、failed complete でも reuse を保存する方針になった（草案:216〜218、254〜255）。保存処理自体の競合と再送は F1 で別途指摘する。
- **R8：解消** — JSON の総バイト上限、プロキシ内への収容、抽出器と外側レイヤーの二段制限、255バイト規則、413 時の扱いが明記された（草案:285、318〜331）。
- **R9：解消** — API プロセス単位の bundle 1本・PNG 4本という固定制限と、heartbeat ログ総量の上限が追加された。レプリカ間の厳密な制限を求めない範囲も明示されている（草案:205〜206、237、245〜247、331）。

補足2件：

- **試行上限：解消** — attempts を新規 claim の総回数、上限3と定義した。再開 claim は加算せず、取り込み時は新経路の0から数える方針も明確（草案:87、170〜181、299〜300、357）。移行で旧経路の試行履歴をリセットする仕様として理解する。
- **部分インデックスの対象表：解消** — `render_jobs` 上の `(runner_id) WHERE state = 'running'` と修正された（草案:94〜95）。

## 指摘（重大度順）

### F1

**High / 「complete」「ジョブ API の所有確認」（草案:119〜127、254〜261） / baseline 流用の途中失敗で再送が進まなくなり、失効した旧実行が新しい実行へ結果を書き込む余地が残る / 提案：reuse にも PNG と同じ「先行保存→世代再確認→冪等な確定」を適用する。**

complete の共通前処理は、所有確認の後にロック外で reuse を「現行 Reused 分岐」で書く。現行分岐は画像を保存して screenshots 行を挿入するため、単なるストレージへの先行保存ではない。次の2経路が未定義のまま残っている。

1. reuse を何件か保存した後にストレージ障害や DB エラーで中断し、complete が5xxになる。再送は同じ共通前処理に戻るが、現行保存関数は既存の同名画像に Conflict を返すため、途中まで保存済みの画像に毎回衝突する。終端の outcome 再送規約だけでは、まだ running のこの経路を回復できない。
2. 所有確認後の baseline 読み出し・保存が遅れ、リース切れ→回収→新 runner の claim が先に進む。旧 complete があとから screenshots 行を書けば、新世代の撮影・流用結果と混ざる。長時間の IO や heartbeat 障害が発生する条件は運用環境に依存する推測だが、IO 後の世代再確認が必要な構造は screenshots API と同じである。

reuse 各件について、固定 baseline からの読み出しと新規オブジェクト保存をロック外で行い、短いトランザクションで runner_id・lease_id・状態・期限と既存受領を再確認してから行を確定する。同じ計画の保存済み reuse はスキップし、ログや集計も二重加算しない。確定されなかった保存物は補償削除する。最後の processing/handoff_pending 遷移でも、IO 前の検査結果を使わず所有確認をやり直す。baseline 流用にだけ別の信頼規約を設ける必要はない。

コードの根拠：`apps/backend/crates/job/src/render_build.rs:672` は Reused で `store_screenshot_with_metadata` を呼び、`apps/backend/crates/service/src/screenshots.rs:339` は同名を Conflict にする。同ファイル `:354` で行を挿入する。IO 後に短い確定トランザクションを置く既存例は `:402`。

### F2

**High / 「切り替え（C3）」（草案:354〜360） / 過去の終端 render_jobs がある build の新しい retry を取り込みが捨て、queued のまま停止させる / 提案：build の現状態と有効なジョブを基準に取り込みを判定する。**

「同じ build の render_jobs が既にあれば apalis 側を Killed にするだけ」は、queued/running/handoff_pending の有効な行と、failed/succeeded の履歴行を区別していない。build は同じIDのまま再試行できるので、過去の行が存在しても新たな render job が必要な場合がある。

具体例：C3 のローリング中に新経路の render が failed になり、その後旧 API が同じ build の retry を処理する。旧 API は build を queued にして apalis へ投入する。取り込みは過去の failed 行を見て apalis ジョブだけを Killed にし、新しい行を作らない。結果として queued の build に有効なジョブがなく、retry は failed 以外を拒否するため救えない。これは記載された手順から成立する経路であり、再現実験はしていない。

取り込みは、対象 apalis 行と build の現状態を確認し、queued/rendering なら有効な render_jobs がある場合だけ統合し、終端履歴しかなければ新しいジョブを作る。processing の build は queued の render job にせず、必要な compare 引き渡しへ分類する。failed や既に比較・承認済み等の build に古い apalis 行が届いた場合は再撮影しない。render_jobs の作成・統合判定と apalis 側の Killed 更新は、同じ DB トランザクションで確定することも明記する。D で取り込みを削除する前には、旧 producer と進行中リクエストがなく、取り込み対象の残行がないことを確認する。

コードの根拠：`apps/backend/crates/service/src/builds.rs:1030` は同じ build の status を queued に戻す。`apps/backend/crates/handler/src/handlers/builds.rs:479`、`:496` は状態変更後に旧 apalis へ投入する。`apps/backend/crates/service/src/builds.rs:1002` は failed 以外の retry を拒否する。processing で再撮影せず compare に引き渡す現行規約は `apps/backend/crates/job/src/render_build.rs:260`。

### F3

**Medium / 「ジョブ API の所有確認」「失敗確定」（草案:121〜125、273〜275） / failed complete の正常な再送が lease_lost になり、文書の200保証が成立しない / 提案：終端後の再送識別子を保持し、受け取った complete 本文を失敗時にも保存する。**

所有確認は state を見るより先に X-VRT-Lease と lease_id を比較する。一方、失敗確定は lease_id を NULL にする。したがって failed complete がコミットされ、応答だけが失われた場合、同じ complete の再送でも手順2で拒否され、手順3の保存済み outcome と比較する分岐には到達しない。また、失敗確定の更新項目には outcome 保存が明記されていない。

最小の修正は、リースの有効性を state と期限で判断し、lease_id は終端後も再送の識別用に残すこと。終端状態では一致する complete の読み取り専用再送以外を拒否する。失敗 complete、および succeeded 申告をサーバー側で failed にした場合も、受信本文を outcome に保存する規約を統一する。計画検証・期限切れ等、complete を受け取らずに失敗確定した場合は outcome=NULL でよい。

## F4

**Low / 「screenshots」（草案:230〜235） / 先行保存中に同じ PNG が確定すると、再送側の最終 INSERT が重複し、不要オブジェクトも残る / 提案：確定トランザクションでも重複を再検査し、未採用オブジェクトをすべて補償削除する。**

content_hash の比較は手順2にしかない。応答待ちのタイムアウトなどで要求が重なると、両方が「既存行なし」を確認して別キーへ先行保存できる。その後、片方が確定してからもう片方が手順4へ来た場合、所有確認は両方とも通る。最終 INSERT は同名 UNIQUE に衝突するが、補償削除は現在「所有確認に落ちたら」だけに限定されている。

手順4のロック内でも同じ story の既存行と content_hash を再確認し、同内容なら集計せず200、異なる内容なら screenshot_conflict にする。自分の先行保存物が採用されなかった場合は、所有確認の失敗に限らず、同内容の重複・内容競合・DB挿入失敗でも補償削除する。プロセスクラッシュ時まで完全回収する新機構は今回不要。

コードの根拠：`apps/backend/crates/service/src/screenshots.rs:428` は確定トランザクション内で重複を確認し、`:454` は挿入失敗全般で先行保存物を補償削除する。

## 既存コードとの整合と補足

- plan に必要な値を保持すること、名前不正を story 単位で扱うこと、failed ビルドにも reuse 画像を残す方針は現行 `render_build` の意味に合っている。実際の流用保存の安全性は F1 に示したとおり、現行関数をそのまま呼ぶだけでは満たせない。
- 草案:227 の「現行 store_screenshot と同じく、DB は短いトランザクション」は関数名の取り違え。`store_screenshot` / `store_screenshot_with_metadata` 自体はそのトランザクションを作らず、該当する参考実装は `store_ci_screenshot`（`apps/backend/crates/service/src/screenshots.rs:382`）。設計する手順自体は妥当なので、名称の訂正でよい。
- claim総回数3という新仕様は明確になった。ただし `MAX_RETRIES=2` だけから、現行 apalis の孤児回収も含めた総実行回数が常に3とまではいえない。移行時に attempts=0 とする点も含め、「新経路の上限を3に定める」と説明すれば十分。現行値との厳密な同一性を受け入れ条件にする必要はない。
- queued/running/handoff_pending の build 単位 UNIQUE と、running の runner_id 単位 UNIQUE の対象表は正しい。UUID による管理者指定、公開 URL、API 同居時の掃除起動、protocol 版、本文上限、固定の同時転送制限について今回新たな不整合は見つからなかった。
- PR の A/B/C1/C2/C3/D という順序は維持してよい。C2 では D まで旧 DB 接続モードを残し、D の削除は F2 の取り込み完了確認後に行う前提。

## 判断事項

今回の草案には「決めていないこと」節はない。前回までの推奨は維持する：管理者はUUIDの明示指定、ジョブの取り合いはFIFO、ログは上限付きのheartbeat同梱、同時実行は運用上の1プロセス1資格情報1ジョブ。追加の抽象化や汎用レート制限基盤は不要。

## 確認範囲

今回の確認：

- docs/external-runners.md（全文）
- apps/backend/crates/service/src/screenshots.rs（保存・重複検査・補償削除）
- apps/backend/crates/service/src/builds.rs（retryの状態条件と遷移）
- apps/backend/crates/handler/src/handlers/builds.rs（旧retryのapalis投入）
- apps/backend/crates/job/src/render_build.rs（状態別処理、流用保存、失敗、MAX_RETRIES）
- apps/backend/crates/job/src/compare_build.rs（冪等な投入）
- apps/backend/vendor/apalis-postgres/queries/task/sink.sql
- apps/backend/vendor/apalis-postgres/src/ack.rs
- apps/backend/vendor/apalis-postgres/migrations/20251018165056_queue_jobs.sql
- git status --short（リポジトリ内の対象文書2件は未追跡のまま）

その他の認証・プロキシ・compose・監視等は前回までに読んだ根拠と照合し、今回全文を再読したものとしては数えていない。テスト・実通信・移行実行・障害再現は未実施。指定の scratchpad のみ作成し、リポジトリ内のファイル編集・コミットは行っていない。

SUPERSET_WORKER_DONE
task: VRT-32-design-review
summary: R1〜R9は6件解消・3件部分解消、補足2件は解消。残る指摘はHigh 2件、Medium 1件、Low 1件。
files: リポジトリ内はnone。指定のscratchpad/codex-review-3.mdのみ作成。
checks: 上記ファイルの静的確認。テスト・実通信・移行実行・障害再現は未実施。
handoff: High: F1 completeのreuse確定にも世代再確認と冪等性を適用、F2継続取り込みで終端履歴と有効ジョブを区別。Medium: F3失敗時のcomplete再送識別を保持。Low: F4PNG最終確定時の重複再検査と補償削除。未対応では旧世代の結果混入・retryの取りこぼし・再送失敗のリスクが残る。
