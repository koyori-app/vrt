# 変更検出と部分撮影（`vrt stamp` / `vrt plan` / capture plan）

変更されたファイルから影響を受ける story だけを特定して撮影・比較するための仕組み（TurboSnap 相当）と、偽 PASS を防ぐための契約を定める。

- **`storybook` モード**: `vrt stamp` でビルドを束縛し、`vrt upload --only-changed` で対象 story だけをサーバー側レンダリングする
- **`screenshots` モード**: 撮影自体は CI 側テストランナーの仕事であるため、`vrt stamp` + `vrt plan` で「撮るべき story の集合」を JSON で算出し、capture plan API でビルドへ固定したうえで部分アップロードする

選択の中身は両モードとも同じ依存グラフ解析を使う。

---

## 成果物を生成元コミットへ束縛する（`vrt stamp -- <build command>`）

### なぜ必要か

絞り込み（`plan = "only"` / `--only-changed`）の前提となる worktree 検査は**追跡ファイルしか見ない**。ところが絞り込みの実入力である `preview-stats.json` / `index.json` は通常 untracked なので、worktree 検査だけでは「別コミットでビルドされた成果物」（古い CI キャッシュ、rebase 前のビルドなど）を掴んだまま絞り込んでしまう。その場合、変更の影響を受けた story が選別から漏れて偽 PASS になりうる。

そこで Storybook のビルドは `vrt stamp` に**実行させる**。

```bash
vrt stamp --dir ./storybook-static -- pnpm build-storybook --stats-json
```

`--` の後は argv としてそのまま起動される（シェル展開はしない。シェル機能が要るなら `sh -c '...'` を渡す）。

### 実行フロー

`vrt stamp` は次の順で動く。

1. build 開始前に HEAD を解決し、worktree が clean（追跡ファイルに未コミット変更なし）であることを検査する
2. **旧成果物を無効化する**——`<dir>/vrt-provenance.json` と stats / index を削除する。「コマンドが成功した」ことと「成果物がその build で生成された」ことは別であり（何も生成しない命令でも成功はする）、build 前の成果物が build を経ずに生き残る経路をここで断つ。**`--stats-json` / `--index-json` で指定したパスはその解決値のまま build 前に削除される**——タイポで無関係なファイルを指すと、そのファイルが消えるためカスタムパスを渡すときは指定先をよく確かめること
3. build コマンドを実行する。失敗したら何も stamp しない。旧 provenance は手順 2 で既に消えているため、**失敗した stamp が古い証明を残すこともない**
4. build 成功後、HEAD が動いていないこと・worktree が依然 clean であることを再検査する。build を跨いで HEAD が動いた・追跡ファイルが汚れたままの checkout はここで検出され、stamp は行われない（観測は build の前後 2 点だけなので、途中で往復して元に戻る操作までは検出しない——下の「保証しないこと」参照）
5. stats / index が存在することを確認し、その HEAD で `<dir>/vrt-provenance.json` を書く。両ファイルは手順 2 で削除済みなので、ここで存在する＝**build の実行中に再生成された**ことの証明になる。no-op な命令を渡すと stats 不在でここが失敗する

Storybook には HEAD に束縛された信頼できる build-time marker が無いため、「キャッシュ命中で成果物を書き直さない build」を証明付きで受け入れる形は取らず、実入力 2 ファイルの再生成を build に強制する。実際の Storybook build は常に stats / index を書き出すので、この強制で失敗するのは生成しない命令だけである。なお stats / index を git 追跡下に置く構成では手順 2 の削除が worktree を汚し手順 4 で拒否されるが、build 出力の追跡はそもそも本証明と両立しない。

### 記録内容と後追い stamp を行わない理由

`<dir>/vrt-provenance.json` に記録されるのは次の 3 つである。

- build の前後で vrt が観測した worktree の HEAD commit OID
- `preview-stats.json` / `index.json`（`--stats-json` / `--index-json` でパスを変えている場合はその解決後ファイル）の SHA-256
- vrt が実行した build コマンド（argv）

build 後の後追い stamp（build コマンド無しの形）は提供しない。stamp と build の間に checkout が挟まると「その commit でビルドした」証明にならないためで、証明は生成時点の観測にしか作れない。

### 絞り込み時の検証挙動

`vrt plan` / `vrt upload --only-changed` は絞り込みの前に provenance を検証する。

| provenance の状態 | 挙動 | 理由 |
| --- | --- | --- |
| **無い** | 絞り込まず**全撮影へ倒す**（理由に stamp の導入手順を残す） | stamp 未導入の既存パイプラインはこの移行経路でそのまま動き続ける——全撮影は撮り逃しを作らないため安全側 |
| **version 1（build 所有なしの旧形式）** | 絞り込まず**全撮影へ倒す** | v1 は「stamp 時点の HEAD」しか証明せず、build と stamp の間の checkout を検出できない。コミットとハッシュが一致しても採用しない。旧 CLI で stamp 済みの CI キャッシュはこの経路で無害化される（絞り込みを取り戻すには `vrt stamp -- <build command>` へ載せ替えて作り直す） |
| **あるのにコミット不一致 / stats・index ハッシュ不一致 / 破損 / version 不明** | 全撮影へ倒さず**終了コード 2 で落ちる** | 別コミットの成果物や stamp 後の差し替えは設定ミスの積極的な証拠であり、黙って全撮影に読み替えると誤設定に永久に気づけない |

いずれの場合も「生成元を検証できないまま絞り込む」ことはない。

### provenance が保証すること・しないこと

#### 保証すること

- stats / index が **vrt が実行して成功した build の実行中に生成された**こと（build 開始前に両ファイルと旧 provenance は削除されるため、成功後に存在すること自体が再生成の証明になる。build 前から残っていた別ビルドの成果物に provenance が付くことはない）
- stats / index のバイト列が、その build の直後に成果物ディレクトリへ存在した内容と一致していること
- その build の開始前と成功後の両方で、worktree が同一 HEAD の clean な checkout だったこと
- build が失敗した stamp は何も stamp せず、**古い provenance も残さない**こと（失敗後の成果物ディレクトリは provenance 不在＝全撮影へ倒れる状態になる）
- 別コミットの成果物（キャッシュ復元・rebase 前のビルド）での絞り込みがエラーか全撮影へ倒れること

#### 保証しないこと（および運用側の緩和策）

- **build コマンドの意味論**: vrt が証明するのは「渡された argv が clean な HEAD で走って成功し、stats / index をその実行中に書いた」ことまで。argv が本物の Storybook build であるかは検証しない——build 前の無効化により「何も生成しない命令」は失敗するようになったが、**命令自身が古い内容を書き戻す**（退避先からのコピー等）場合は形式上有効な provenance ができてしまう。緩和として実行コマンドを provenance に記録し監査可能にしてある。build コマンドには実際に Storybook build を行うものを渡すこと
- **build プロセス内部の忠実性**: Storybook / webpack の incremental cache が古い内容の stats を出せば、正しい worktree でビルドしても stats の中身が古いことはありうる。絞り込みを使う CI job では Storybook のキャッシュを復元しない（キャッシュ無しでビルドする）ことを推奨する
- **依存の状態**: `node_modules` の中身が lockfile と一致しているかは見ない。同じ job 内で frozen lockfile インストールを行うこと
- **untracked な build 入力**: clean 検査は追跡ファイルのみ。untracked のローカルファイルが build に影響しても検出できない（CI の fresh checkout では実害になりにくいが、ローカル実行では注意）
- **build 中の一時的な checkout 往復**: worktree の観測は build の開始前と成功後の 2 点だけ。build の途中で別コミットへ checkout し、終了までに元の HEAD へ clean に戻す操作（A→B→A の往復）は 2 点観測では検出できない。build コマンドの中で checkout を行わないこと
- **改竄への防御**: provenance は無署名で、手で書けば偽装できる。脅威モデルは「事故（キャッシュ復元・rebase・手順ミス）」であり、悪意ある CI ランナーへの防御ではない

---

## `screenshots` モードで撮る story を絞る（`vrt plan`）

### CI からの利用例

```bash
set -euo pipefail
export VRT_URL=https://vrt.example.com
export VRT_TOKEN=...                              # write:build
export VRT_PROJECT=<tenant-slug>/<project-slug>

# build は vrt が実行する。前後の HEAD を vrt 自身が観測して成果物を
# 生成元コミットへ束縛する（stamp 単独の後追い実行は無い）
vrt stamp --dir ./storybook-static -- pnpm build-storybook --stats-json
vrt plan --dir ./storybook-static --output plan.json

# build_id はキーがあるときだけ入る（--baseline-commit 経路では省略される）。
# 撮影後のアップロード先・finalize 先のビルド ID として後段で使う
BUILD=$(jq -r '.build_id // empty' plan.json)

# 契約 version を確認する。未知の値なら計画を捨てて全撮影へ倒す
PLAN_VERSION=$(jq -r '.version' plan.json)
PLAN_KIND=$(jq -r '.plan' plan.json)
if [ "$PLAN_VERSION" != "1" ]; then
  PLAN_KIND=capture_all
fi

# plan の値をセンチネルとして後段へ渡す（only+空 story_ids と capture_all の取り違え防止）
printf '%s\n' "$PLAN_KIND" > .vrt-plan-kind

case "$PLAN_KIND" in
  only)
    # 空配列なら「撮る story 無し」。capture_all とは別物
    jq -r '.story_ids[]?' plan.json > stories.txt
    ;;
  capture_all)
    # 後段は .vrt-plan-kind を見て全 story を撮ること（空 stories.txt だけでは判断しない）
    ;;
  *)
    printf '%s\n' capture_all > .vrt-plan-kind
    ;;
esac
```

### 失敗条件（終了コード 2）

`vrt plan` は環境の不備では計画を出さず、**終了コード 2 で落ちる**。全撮影へは倒さないので、呼び出し側で必ず失敗として扱うこと（黙って全撮影に読み替えると、設定ミスに気づけなくなる）。

- worktree の `HEAD` が `--commit`（省略時は `HEAD` 解決値）と一致していない
- 追跡ファイルに未コミットの変更がある（未追跡ファイルは対象外）
- サーバー解決経路で `plan = "only"` になり、`POST /v1/ci/builds/{build_id}/plan` による計画の固定に失敗した（束縛の無い部分撮影を始めさせないため、計画を stdout にも出力せず空のまま落ちる）
- provenance の不整合・破損
- `--baseline-commit` を明示した経路で、指定した rev が手元に無い・解決できない・`git diff` が取れない

計画の固定まで成功した場合、計画は stdout にも出るので、`--output` を使わずパイプで受けてもよい。ログは stderr へ出すため、stdout に出るのは計画の JSON だけである。

### 出力 JSON の契約

| フィールド | 意味 |
| --- | --- |
| `version` | 契約 version。未知の値なら計画を捨てて全撮影へ倒す |
| `plan` | `only`（列挙した story だけ撮る）か `capture_all`（全 story を撮る） |
| `story_ids` | 撮る story ID。`plan` が `only` のときだけ載る（空配列を含む） |
| `reason` | 全撮影へ倒した理由。`plan` が `only` では `null` |
| `baseline_commit_sha` / `head_commit_sha` | 計画が前提とした差分の起点と終点 |
| `build_id` | 計画のために作成した `screenshots` ビルド。撮影結果はこのビルドへ送る。ビルドを作らなかった場合はキーを省略する |
| `notes` | 判断の補足（レンダリングに無関係として無視したファイルなど） |

注意点:

- `story_ids` が空配列であることと `plan` が `capture_all` であることは別物である。前者は「影響のある既存 story は無い」という選択結果、後者は「選択を諦めた」である。撮らなかった story を差分なしとして扱ってはならない
- `baseline_commit_sha` と `head_commit_sha` は計画に焼き付けてある。計画を作ってから撮るまでにどちらかが変わった場合は、計画を捨てて全 story を撮る
- 部分アップロードのスクリーンショット名には計画の story ID をそのまま使うこと

### `plan = "capture_all"` へ倒れる条件

`--only-changed` と同じで、次を含む。

- サーバー解決経路で baseline がまだ無い（初回や新規ブランチ）
- サーバー解決経路で baseline コミットが手元に無く `git diff` が取れない（`fetch-depth: 0` で clone する）
- `preview-stats.json` が無い、または壊れている
- `index.json` が壊れている
- `package.json` や lockfile、`.storybook/` 配下の変更
- 依存グラフに載っていない変更ファイル（`*.md` などレンダリングに無関係なファイルは無視）

### `--baseline-commit` 経路とサーバー解決経路の違い

- **`--baseline-commit <sha>` 指定時**: baseline を自分で決めている場合はこちらを渡せる。ビルドを作らないためネットワークにも触らず、`build_id` キーも省略される。指定した rev が手元に無い・解決できない・`git diff` が取れないときは `capture_all` へ倒さず**終了コード 2** で落ちる
- **サーバー解決経路（`--baseline-commit` 省略時）**: 計画用の `screenshots` ビルドが作成され、`plan = "only"` の場合は計画をそのビルドへ自動固定する。撮影結果をその `build_id` に送らず放置するとビルドは `pending` のまま残る。計画だけ欲しい場合でも、不要ならビルドの破棄運用を別途検討するか、`--baseline-commit` でビルド作成を回避する（計画専用エンドポイント等の根本対応は今後の検討事項）

---

## 部分アップロードは撮影前に計画を固定する（capture plan）

計画に従って一部の story だけを撮った場合、そのままアップロードして finalize すると、撮らなかった名前の baseline エントリがすべて `removed` になってしまう。サーバーは「アップロードされなかった」と「削除された」を区別できないからである。

そこで部分アップロードでは、**撮影を始める前に**計画をビルドへ固定する。`vrt plan` のサーバー解決経路（`build_id` が出る経路）は `plan = "only"` の計画を出力する前にこれを自動で行う。API を直接叩く場合は `POST /v1/ci/builds/{build_id}/plan` を呼ぶ。

```bash
# vrt plan を使わず API を直接叩く場合のみ必要（vrt plan は自動で添付する）
curl -sS -X POST "$VRT_URL/v1/ci/builds/$BUILD/plan" \
  -H "Authorization: Bearer $VRT_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
        "selected_names": ["home-page", "pricing"],
        "manifest_names": ["home-page", "pricing", "about"],
        "baseline_commit_sha": "<ビルド作成レスポンスの baseline_commit_sha>"
      }'
```

### 計画添付時の検証ルール

- `selected_names` は今回撮ってアップロードする名前、`manifest_names` は現時点で存在する**全**名前（現行 story index の写し）。部分アップロードではスクリーンショット名として計画の story ID をそのまま使うこと（サーバーは名前でしか突き合わせられない）
- **baseline 一致（409）**: 計画の起点 `baseline_commit_sha` が現在の baseline と一致しなければ 409。計画を作り直す（ずれたまま撮ると、比較対象が計画と別物になる）
- **アップロード前限定（409）**: 計画は**スクリーンショットのアップロード前**にしか添付できない（409）。撮れた結果から後出しで計画を作る抜け道を断つためである
- **新規名の必須選択（400）**: **新規の名前（manifest にあり baseline に無いもの）は必ず `selected_names` に含める**（漏れると 400）。新規の名前には流用元が無いため、選択から漏れるとアップロードも流用もされず、`added` として報告されないまま比較から消える——選択ロジックのバグを黙って通さないための検査である。既存の名前の絞り込み（selected から外して流用に回す）は自由
- **名前規則（400）**: [docs/ci-and-cli.md](ci-and-cli.md#スクリーンショット名の規則全経路共通) と同じ規則が計画の時点で適用される。計画だけが緩いと「計画には載るのにアップロードできない名前」ができ、finalize は計画とアップロードの完全一致を要求するため、そのビルドは永久に finalize できなくなる
- **命名規則ずれのガード（400）**: baseline が非空で `manifest_names` も非空なのに、baseline のエントリ名と `manifest_names` が 1 件も重ならない計画は 400 で拒否される。これは story の全削除ではなく命名規則の変更（例: PNG のパスから導出した `mobile/home` 形の名前で育てた baseline に、story ID の manifest を当てた）とみなされる。素通しすると baseline の全エントリが `removed` になり、比較自体は成功扱いで進むため命名のずれに気づけない。**既存 baseline を別の命名で育てていた場合は、計画を使わず一度全撮影で baseline を作り直してから部分アップロードへ移行すること**（story を本当に全部削除した場合は `manifest_names` が空になるので、このガードには当たらない）

### 計画が固定されたビルドでの振る舞い

- **アップロード**: `selected_names` 内の名前だけ受理する（計画外は 400）
- **finalize の完全一致検証**: **計画 == 実際にアップロードされた名前**を検証し、一致しなければ 400 で拒否する。計画したのにアップロードが欠けた名前を黙って流用に回すと、撮影の失敗が「差分なし」に化けるためである。**撮影が全滅して 0 枚のまま finalize しても通らない**——「撮る集合」は finalize 時の自己申告ではなく保存済み計画から来るので、空の申告で偽 PASS を作ることはできない（finalize の `captured_names` は保存済み計画との任意のクロスチェックで、計画なしのビルドに渡すと 400）
- **非選択エントリの流用**: 計画外かつ `manifest_names` に残っている baseline エントリは `removed` にせず、前回 baseline の画像をこのビルドのスクリーンショットとして流用する（比較は `unchanged` になり、承認しても baseline から消えない）。`storybook` モードの `only_story_ids` と同じ帰結になる
- **削除の検出**: baseline にあって `manifest_names` に無い名前（= 削除された story）は流用せず `removed` として報告する。**部分アップロードでも削除は隠れない**
- **空計画**: `selected_names: []`（何も撮らない計画）は全エントリ流用として有効。撮影前に固定された「変更なし」の宣言なので、偽 PASS ではない
- **baseline の固定**: `expected_baseline_commit_sha` を finalize に添えると、計画添付時に固定された baseline との一致を最後にもう一度検証できる（不一致は 400）。比較は固定値に対して走るので、計画添付後に別ビルドが承認されて最新 baseline が動いても、このビルドの比較はずれない。なお計画を固定しない全撮影ビルドの baseline は従来どおり比較時点の最新が使われる（作成が古くても、他ブランチの fallback を含めて最新と比較される）

---

## `storybook` モードでの `--only-changed`

`vrt upload --dir ./storybook-static --only-changed` を使う場合の前提条件:

- **`--stats-json` が必要**: `storybook build --stats-json` で `preview-stats.json` を出す（既定の探索先は `<dir>/preview-stats.json`、`--stats-json` で変更可）。無い場合は警告して全撮影にフォールバックする
- **provenance（`vrt stamp -- <build command>`）が必要**: 上述のとおり build を vrt に実行させて成果物を生成元コミットへ束縛する。無い場合と version 1 の場合は警告して全撮影にフォールバックする（移行期）。**あるのにコミットや内容ハッシュが合わない場合はエラー（終了コード 2）**
- **git 履歴が baseline コミットまで必要**: 差分は `git diff <baseline> <commit>` で取る（`<commit>` は `--commit` 解決値、未指定なら worktree の `HEAD`）。shallow clone で baseline が手元に無いと全撮影に倒れる。CI では `fetch-depth: 0`（または baseline に届く深さ）で clone する
- **自動で全撮影に倒れるケース**: サーバーから返った baseline がまだ無い（初回・新規ブランチ）、`package.json` / lockfile（`pnpm-lock.yaml` / `yarn.lock` / `package-lock.json`）の変更、`.storybook/` 配下の変更、依存グラフに載っていない変更ファイル（拾い漏れを避けるため安全側に倒す）。`*.md` などレンダリングに無関係なグラフ外ファイルは無視する
- **`--commit`**: ビルド記録と差分終点の両方に使う。絞り込み時は worktree がこの SHA と一致していること（`HEAD` 一致・追跡ファイル clean）が前提条件で、満たさなければ全撮影へ倒さずエラー（終了コード 2）で落ちる。stats / index は worktree から読むため、worktree が別コミットだと選別が別内容に対する計画になる
