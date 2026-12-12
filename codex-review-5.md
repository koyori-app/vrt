# VRT-32 外部ランナー設計レビュー（5回目）

N1〜N3はすべて解消。今回の反映による新たな問題、および反映箇所と既存コードとの不整合は見つからなかった。設計の静的確認であり、実装・移行の実行検証は行っていない。

## N1〜N3の解消状況

- **N1：解消** — 撮影待ちと再比較待ちをrecompare_requested_atで区別し、再比較待ちは撮影ジョブを作らず旧apalis行だけKilledにする。build行ロックによる再比較遷移との直列化も明記された（草案:368〜377）。
- **N2：解消** — 有効行が無ければ履歴の有無にかかわらず作成し、初回の履歴0件を明示したため、通常の初回取り込みも対象になる（草案:369〜373）。
- **N3：解消** — errorに失敗理由、finished_atに確定時刻を設定し、lease_expires_atだけをNULLにする記述になった。lease_idと受信outcomeの保持も維持されている（草案:281〜284）。

## 指摘

findings: none

## 既存コードとの照合

- service::builds::recompareはbuild行をロックし、撮影済み画像を残したままqueuedに戻してrecompare_requested_atを設定する（apps/backend/crates/service/src/builds.rs:1103以降、1186〜1192）。新しい取り込みの判定は、この由来印と直列化の規約に合う。
- retry_failedはqueuedへ戻す際にrecompare_requested_atをNULLにする（同:1037〜1041）。したがってStorybookの通常retryは撮影対象に入り、再比較待ちだけを除外できる。
- compare workerはStorybookの再比較ジョブをqueuedから直接processingへ進める（apps/backend/crates/job/src/compare_build.rs:411〜429）。再比較待ちの旧render行だけをKilledにする方針は、この比較経路を維持する。
- mark_failedは失敗理由・分類と完了時刻を保存する（apps/backend/crates/service/src/builds.rs:906以降）。今回のrender_jobs側の失敗理由・終了時刻の保存は、この意味と整合する。
- lease_idの保持は再送識別用であり、実行権限はstateと期限で検査する。終端の同本文completeのみ読み取り専用で200にし、その他を拒否する判定順との矛盾も再発していない。

## 確認範囲と制約

今回読んだファイル：

- docs/external-runners.md（全文）
- apps/backend/crates/service/src/builds.rs（retry_failed、recompare、mark_failed）
- apps/backend/crates/job/src/compare_build.rs（状態別の受け付け）
- apps/backend/crates/job/src/render_build.rs（既存の状態別処理と失敗分類）

前回のN1〜N3と比較した。git status --shortも確認した。指定のscratchpadに本報告のみ作成し、リポジトリ内のファイル編集・コミットは行っていない。

テスト、実通信、移行実行、障害再現は未実施。今回の確認で追加の設計リスクは見つからなかったが、実装時の競合・障害時の動作を実証したものではない。

SUPERSET_WORKER_DONE
task: VRT-32-design-review-5
summary: N1〜N3はすべて解消。今回の反映による追加指摘・既存コードとの不整合なし。
files: none
checks: docs/external-runners.md全文、apps/backend/crates/service/src/builds.rs、apps/backend/crates/job/src/compare_build.rs、apps/backend/crates/job/src/render_build.rsの関連箇所。実行検証なし。
handoff: none
