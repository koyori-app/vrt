HTTP 専用化と専用トークンの方向は妥当です。ただし、リースの世代管理、状態遷移と投入の原子性、旧キューの切り替え手順は実装前に具体化が必要です。ファイル編集・コミットは行っていません。

以下、コードのパスはリポジトリルートからの相対パスです。

1. **High / 「権限」「claim」「heartbeat」「孤児回収」 / ランナー ID だけでは古い実行を排除できない / 提案：リースの世代を持つ。**  
   同じランナーが期限切れジョブを再取得すると、旧実行も `runner_id` が一致します。また、期限切れ直後でも掃除前なら heartbeat で復活でき、所有確認後の PNG 保存中に回収が走る競合も残ります。claim ごとに `lease_id` を発行し、全ジョブ API で `running`・所有者・世代・未失効を確認してください。DB への結果確定と回収は同じロック規約で直列化し、ストレージへ先行保存する場合は、確定時の再確認と拒否時の補償削除が必要です。既存の参考は `apps/backend/crates/service/src/screenshots.rs:369`。

2. **High / 「complete」「実装の分割」 / 状態更新とジョブ投入の間で停止すると永久に進まない / 提案：投入の原子性か永続的な修復経路を定義する。**  
   `finalize/retry → render_jobs 作成`、`processing → compare 投入` の両方が対象です。現行 finalize と retry は状態変更後に投入しており、その構造のまま投入先だけ変更すると取りこぼしを継承します。新しい render 行は build 遷移と同一トランザクションで作成できます。compare への冪等キーは重複を防ぐだけで、未投入を修復しません。現行には `processing` から引き渡しを修復する分岐がありますが、草案には相当する経路がありません。  
   根拠：`apps/backend/crates/handler/src/handlers/ci.rs:562`、`apps/backend/crates/handler/src/handlers/builds.rs:479`、`apps/backend/crates/job/src/render_build.rs:260`、`apps/backend/crates/job/src/compare_build.rs:176`。compare 投入も同一トランザクションに含めるか、未引き渡しを再処理する永続状態を設けてください。

3. **High / 「既存ランナーと API 同居モードの扱い」 / マイグレーションだけでは旧ジョブの消失・二重処理を防げない / 提案：切り替え時の停止境界を明示する。**  
   コピー後に旧 API が apalis へ投入したジョブは新経路から見えません。取得済みの旧 runner は、行を `Killed` にしても実行を続け、新 runner と同じ screenshots を削除・保存し得ます。  
   旧 producer の停止、旧 consumer の drain または停止確認、残行の移送、新経路の開始という手順が必要です。移送対象の apalis 状態、重複 build、残り試行回数、`only_story_ids`、既に `processing` の build をどう扱うかも定義してください。後者は再撮影せず compare 引き渡しを修復する必要があります。根拠：`apps/backend/crates/job/src/render_build.rs:253`、`:290`、`apps/backend/src/supervision.rs:60`。「止めずに切り替えられる」という記述は現状の手順では成立しません。

4. **High / 「users.is_service_admin」 / ユーザー名が管理者の本人識別として曖昧 / 提案：既存ユーザー UUID を指定する。**  
   現行の本人識別は `(provider, provider_user_id)` で、ローカル username は初回登録時に正規化・衝突回避されます。既存ログインでは provider の username を同期しません。したがって「名前変更に環境変数を追従」という説明はローカル username とは整合せず、外部 username の意味なら provider 間の同名も区別できません。別アカウントへの誤付与は設定と登録順に依存する推測ですが、全テナントの bundle を取得できる資格情報の発行権限としては避けるべきです。  
   根拠：`apps/backend/crates/service/src/auth.rs:181`、`:218`、`:228`、`:240`。最小構成は UUID を指定した SQL による付与・剥奪です。環境変数方式を残すなら UUID を使い、既存ユーザーにも適用されること、剥奪後のログインで再付与される条件を明示してください。

5. **High / 「stories」「screenshots」「complete」「render_jobs」 / 撮影計画と受領結果を照合する永続状態がない / 提案：ジョブ世代ごとのストーリー計画を保存する。**  
   screenshots API は `story_id` しか受け取らず、名前・title・撮影／流用の判定を後で復元する保存先が定義されていません。complete が申告だけで成功すると、未送信や不正名のストーリーを欠いたまま比較へ進めます。現行は空 bundle を拒否し、ストーリーが一つでも最終失敗すると fail-closed です。  
   根拠：`apps/backend/crates/job/src/render_build.rs:315`、`:625`、`:925`。重複 ID・重複 screenshot 名・空一覧を検証し、受理した計画を固定してください。PNG は撮影対象の ID だけ受け取り、成功確定時に全対象の受領を検査します。流用元は現行どおり `build.baseline_id` に固定してください（同ファイル `:332`）。

6. **Medium / 「ランナー向け API」「screenshots」「complete」 / 通信再試行の契約がなく、正常な応答消失で失敗する / 提案：操作ごとの再送規約を定義する。**  
   現行 PNG 保存関数は同名再送に 409 を返します。保存成功後に応答だけ失われると、再送した runner は草案の規約どおり作業を捨ててしまいます。根拠：`apps/backend/crates/service/src/screenshots.rs:339`。同じリース・story・内容の PUT と同じ complete は成功として再応答し、所有権喪失とは異なるエラーにしてください。claim 応答消失時の取得回復、接続／転送タイムアウト、429・5xx のバックオフ、401 時の停止も必要です。heartbeat は bundle 転送や撮影と独立して継続させます。

7. **Medium / 「孤児回収」 / API 同居構成では回収タスクが動かない / 提案：`JOB_WORKERS_ENABLED` の起動経路にも配置する。**  
   開発用 compose には専用 worker がなく、compare 等は API 内で起動します。回収を `vrt-worker` だけに追加すると期限切れ render が残ります。根拠：`docker-compose.yml:72`、`apps/backend/src/server.rs:355`。共通の起動処理を API 同居・専用 worker の両方から使い、複数プロセスで掃除しても安全な更新条件を定めてください。`SupervisedTask` による終了監視は妥当です。

8. **Medium / 「登録の流れ」「配布」 / 表示する URL では標準構成の API に届かない / 提案：公開 API のベース URL を明示する。**  
   compose の外部入口は frontend で、API は `/api/v1/*` です。`APP_URL` にそのまま `/v1/runner/*` を追加すると経路が合いません。根拠：`docker-compose.prod.yml:26`、`apps/frontend/src/routes/api.$.ts:144`。公開コマンドは通常 `${APP_URL}/api`、compose 内 runner は `http://backend:3400` としてください。外部から必要なのは API への outbound 接続であること、TLS・プロキシ経由の転送条件も記載すると運用可能になります。

9. **Medium / 「ランナー向け API」「heartbeat」 / PNG 以外の入力と転送量の上限がない / 提案：各入力に小さな固定上限を設ける。**  
   PNG の既存上限流用は妥当ですが、stories 件数・各文字列、ログ件数／文字数、失敗一覧、警告ヘッダ、並行アップロードと bundle 取得の制限がありません。runner 自身は改変可能なので「1 プロセス 1 ジョブ」は API の負荷制限にはなりません。件数・本文・頻度を制限し、bundle は現在の有効リースに結び付くサーバー側キーから配信してください。PNG は検証関数だけでなくルートの body limit も必要です。根拠：`apps/backend/crates/handler/src/routes/ci.rs:14`。展開側では既存の zip 安全検証を維持してください（`apps/backend/crates/service/src/render/bundle.rs:3`）。

10. **Medium / 「claim」「既存ランナーと API 同居モードの扱い」 / レプリカと runner 行の対応が未定義 / 提案：まず資格情報ごとに 1 プロセスとする。**  
    bootstrap の同じトークンを複数レプリカへ渡すと、一つの runner 行が複数ジョブを保持でき、単数の `current_build` や所有者の意味が崩れます。claim SQL にも既存の running ジョブ確認がありません。最初は runner ごとに異なる資格情報を使い、claim を runner 単位でも直列化してください。また、bootstrap の起動時 upsert が取り消しを解除するか、既存トークンを上書きするかを明示すべきです。取消済み行の自動復活は避けます。

11. **Medium / 「配布」「実装の分割」 / C に切り替えリスクが集中し、バージョン互換も未定義 / 提案：追加・接続・切り替え・削除を分ける。**  
    サーバーと runner は片方だけで利用可能でなくても、既存経路を残した追加 PR として分割できます。推奨順は、A：管理権限、B：登録管理、C1：新テーブル・API・回収、C2：HTTP runner とローカル検証用 Docker target、C3：移行・投入先切り替え、D：旧経路削除と公開配布です。C3 は通し検証済みの C1/C2 に依存させます。  
    `version` は自己申告するだけなので、非互換 runner が claim して失敗を繰り返すことも防げません。最初は固定の protocol version を claim 前に検査する程度で十分です。画面に埋めるイメージタグは、`CARGO_PKG_VERSION` と公開タグが一致するリリース規約を設けてください。Chromium を API イメージから外す変更と compose の runner target 変更も同時に必要です。

12. **Low / 「screenshots」「complete」「範囲」 / 既存挙動の一部が落ち、不要な拡張余地も混ざっている / 提案：保持する挙動を明記し、将来設計は削る。**  
    現行は他の story が失敗しても流用対象を保存し、render 失敗時には保持数超過の build を掃除します。草案では流用を成功 complete に寄せ、失敗時の pruning がありません。部分結果を維持するかを明記し、pruning は引き継いでください。根拠：`apps/backend/crates/job/src/render_build.rs:218`、`:659`。一方、「将来 tenant_id を足す形」「後で二段階登録を足す形」は今回の実装要件から外せます。ラベル・並列度設定・ロングポーリングの見送りは妥当です。

「決めていないこと」への推奨は次のとおりです。

- **管理者付与：初回ユーザー方式より、明示指定を推奨。** ただしユーザー名ではなく既存 UUID を使います。初回アクセスの順序にサービス管理権限を依存させずに済みます。
- **取り合い：FIFO を推奨。** 両種類を同じ信頼範囲の runner と扱うなら優先制御は不要です。私設ネットワークなどで専用 runner が必須の用途は FIFO では保証できないため、今回の対象外と明記してください。
- **ログ：heartbeat 同梱を推奨。** 件数・バイト上限、分割送信、再送時の重複規約を決めれば十分です。ログ転送がリース更新を妨げない構造にします。
- **同時実行：1 プロセス 1 ジョブを維持。** 既存の story 内並列度 2 も維持できます。プロセスごとの資格情報を分ければ、容量設定を追加せず運用できます。
