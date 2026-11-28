# Storybook サーバーサイドレンダリング仕様

`storybook` モードでは、CI 側にブラウザを用意せず**ビルド済み Storybook の zip をアップロードするだけ**で、VRT の Render worker がバンドルを展開してローカル配信し、ヘッドレス Chromium で全ストーリーを `iframe.html?id=<storyId>&viewMode=story` から撮影する。

スクリーンショット名は `{title}/{name}`（例: `Components/Button/Primary`）になり、`index.json` の `docs` エントリは撮らない。

ジョブのライフサイクルや独立 runner 構成は [docs/architecture.md](architecture.md#レンダリングジョブstorybook-モード) を参照。

---

## ストーリー名規則と破壊的変更

`{title}/{name}` から生成されたスクリーンショット名には、全経路共通のスクリーンショット名規則（空不可・前後空白不可・制御文字不可・Unicode NFC 正規化後に 255 バイト以内。詳細は [docs/ci-and-cli.md](ci-and-cli.md#スクリーンショット名の規則全経路共通)）がそのまま適用される。規則に合わない story が 1 件でもあるとレンダリング時にビルドが `failed` になり、`error_message` にどの story かが入る。

> **破壊的変更**: 従来はサーバーが保存時に名前の前後空白を黙って落としていたため、`title` / story 名の先頭・末尾に空白があってもビルドは通っていた。現行版からそうした story を含む storybook ビルドは**失敗する**。直し方は、CSF の `title`（`export default { title }`）と story 名（named export の `storyName` / `name`）から前後の空白を取り除くこと。
>
> trim して受け付ける形をやめたのは、撮る story を絞る判定が trim **前**の名前で baseline を引いていたためである。trim されて保存された baseline 名とは永久に一致せず、空白付きの story は絞り込みが効かず毎回撮り直しになっていた。名前を黙って加工する経路としない経路の不整合は同種の突き合わせずれを生み続けるので、加工はせず入口で拒否する側に一本化した。

---

## 撮影の決定化（キャレット・アニメーションの静止）

レンダラは撮影の直前に、ページを時刻に依存しない静止状態へ固定してから撮る。利用者側の Storybook や preview に設定を足す必要はない。

- 入力キャレットは `caret-color: transparent` で不可視にする（明滅の位相で差分が出ることがなくなる）
- 有限の CSS アニメーション・transition・Web Animations は**終端**へシークして止める
- 無限アニメーション（スピナー等）は**先頭（進行度 0）**へ巻き戻して止める

いずれも「いつ撮ったか」に依存しない一意な座標へ固定するので、同じ story は何度撮っても同じ PNG になる（paused にするだけでは止まる位置がタイミング依存のままなので、そうはしていない）。

静止用の CSS は document だけでなく **open shadow root のそれぞれ**にも constructed stylesheet（`new CSSStyleSheet()` + `adoptedStyleSheets`）として注入する。`caret-color` の継承値は shadow 内で明示された宣言に負け、`transition-duration` はそもそも継承しないため、document への注入だけでは shadow の中に届かないからである。同一オリジンの iframe（shadow 内に置かれたものを含む）にも root 単位で再帰し、同じ注入とアニメーション静止を行う。CSSOM 経由の注入は CSP `style-src` の管轄外なので、`style-src 'self'` のような厳しい CSP を持つページでもそのまま効く（CSP 側の設定変更は不要）。

### 移行手順

この決定化が入った版へ更新した直後の最初のビルドでは、アニメーションやキャレットを含む story が `changes_detected` になりうる（baseline は静止前の絵のままだから）。これは想定どおりの一度きりの差分で、UI でレビューして承認すれば静止後の絵が新しい baseline になり、以降は安定する。

### 失敗の扱いと opt-out を設けない理由

従来は「揺れる絵のまま成功」していた story——静止しきれないアニメーション連鎖を持つもの、静止処理を時間内に終えられないもの、静止 CSS の適用を検証できなかったもの——は、**エラーとして表面化する**。緑だったビルドが更新後に失敗へ転じたら、まずビルドログの `story failed ...` 行を見ること。

失敗は story 単位で報告され、**残りの story の撮影は最後まで続行される**（Storybook の title / name から生成したスクリーンショット名が名前規則に合わない場合も同じく story 単位で報告される）。エラーメッセージとログには失敗した story が一度に列挙されるので、1 ビルドごとに 1 件ずつしか発見できない形にはならない（ただし失敗が 1 件でもあればビルド自体は `failed` になる。撮れなかった story を欠いたまま比較へ進めると、差分ゼロに見える偽の成功を作るためである）。

なお、静止を story 単位で無効化する opt-out の口は意図的に設けていない。静止できない story は「揺れる絵を黙って baseline に混ぜる」のではなくエラーとして表面化させ、Storybook 側で動きを止めた状態の story を用意するのが正しい対処である——opt-out はその場しのぎに使われた瞬間から、差分が出ても不思議でない絵を緑として通し続ける偽 PASS の口になる。

### 届かない範囲と制約

次のものは静止できない。そうした story は動きを止めた状態を Storybook 側で用意すること（動画はポスターフレーム、GIF は静止画への差し替え、SMIL は `<svg>` 側で `animate` を外した story を使う、等）。

- **closed shadow root・クロスオリジン iframe の中**
- **JS 駆動の毎フレーム描画**: canvas / `requestAnimationFrame` など JS が毎フレーム描き直すアニメーション（Worker からの `OffscreenCanvas` 描画・WebGL / WebGPU を含む——メインスレッドの外で進むものは rAF の差し替えにも掛からない）
- **Web Animations のタイムライン外でブラウザが進める時間変化**: 静止処理は running なアニメーションを `getAnimations()` で数えてシーク・pause するが、次のものはそこに**載らない**（Chromium 実測で `document.getAnimations()` が返さないことを確認済み）ため、シークも pause もできず、**残っていても検知できない**（静止は成功と報告されるが、撮った絵はタイミング依存でありうる）:
  - アニメーション画像（GIF / APNG / アニメーション WebP・AVIF）のフレーム送り
  - `<video>` / `<audio>` の再生（自動再生の映像フレーム、ネイティブコントロールの進行表示を含む）
  - SVG SMIL アニメーション（`<animate>` / `<animateTransform>` / `<animateMotion>`）
  - 進行中の smooth scroll（`scroll-behavior: smooth` や `scrollTo({ behavior: 'smooth' })` によるスクロール位置の遷移）
  - `<marquee>` のスクロール
  - UA シャドウ内の組み込みアニメーション（不確定状態の `<progress>` 等——closed shadow root と同じく外から列挙する口が無い）
- **読み込み・描画に伴う一度きりの見た目変化**: 遅延読み込み画像（`loading="lazy"`）・画像のデコード完了・`content-visibility: auto` の遅延描画。アニメーションではないので静止の対象にならず、描画完了シグナル後の settle 待ちが吸収する best-effort
- **利用者側スタイルが要素セレクタ等で `!important` 明示した `caret-color` / `transition`**: 注入 CSS も `!important` だが `*` セレクタ＝specificity 0 なので、`!important` 同士の比較では specificity の高い利用者側の宣言が勝つ（best-effort であり、個別要素の上書きまでは検出しない）
- **静止処理より後から JS で生成される shadow root や iframe**

逆に、`@property` で登録したカスタムプロパティの animation / transition と、同一 document の View Transitions（`::view-transition-*` 擬似要素の `CSSAnimation`）は `getAnimations()` に**載る**（Chromium 実測）ので、通常のアニメーションと同じく静止の対象になる。

### Web Font の適用待ち（`document.fonts.ready`）と既知の限界

Web Font の適用（FOUT / FOIT）は best-effort の settle 待ちから外れ、撮影前に `document.fonts.ready` を条件待ちし、期限内に解決しなければその story は失敗になる（fail-closed）。

- **走査範囲**: 到達可能な**同一オリジン iframe の中まで再帰**する（静止処理と同じ範囲。open shadow root の中へも潜り、`<iframe>` と `<frame>` の両方を見る——`<frame>` は frameset document の中でのみ現れ、story の top document にはなれないが、iframe が frameset を読む形で撮影対象に入りうる。`srcdoc` / `about:blank` の iframe も同一オリジンであり、走査上は通常の同一オリジン iframe と区別なく同じ扱いになる。クロスオリジン iframe の中は `contentDocument` が読めず観測できない）
- **切り離された document**: browsing context から切り離された document（DOM から外された iframe・`location.replace` で置き換えられた旧 document 等）は描画されず、静止処理と同じく対象外。待ちの最中に切り離された場合も、その document は待ちからも判定からも外れる（外れた document のフォントのために story は失敗しない）
- **検証〜撮影間の document 入れ替わり**: 検証と撮影の間に document が入れ替わった（story が自分を reload した・`document.open()` で書き換えた）場合や新たな読み込みが始まった場合は、撮影直前の再確認が検知して検証を**描画完了待ちから**やり直す（reload 後の document では story がまだ描画されていない時点で `document.fonts.ready` が解決しうるため、フォント待ちだけをやり直すと未描画の絵を撮ってしまう）。検知できないのは、再確認から撮影までの最後の一往復に始まる変化と、**同一 document 内の DOM 全面置換**（`body.replaceChildren` 等——document 自体は入れ替わらないため、新しいフォント読み込みを伴う場合にしか検知に掛からない）である。素の XML document（`feed.xml` を読む同一オリジン iframe 等）は検証済みの印を刻む口（`dataset`）を持たないため、その document の入れ替わりも印では検知できない（フォント状態の検査は行う）
- **読み込みに失敗したフォント（意図した fail-open）**: 404・接続断・`local()` 不在等で読み込みに**失敗**したフォントは story を失敗に**しない**——代替字形のまま撮り、警告（フォント名と、外部依存の応答が run ごとに変われば同一ビルドから異なる絵が生じうる旨、および対処: フォントファイルをビルドへ同梱するか `@font-face` 参照を外す）を**ビルドログ（warn 行）に残す**。原因の `@font-face`（`preview-head` 等）は project 全体で共有されるため、失敗判定にするとそのフォントを一切表示しない story まで全滅するからである。同文の警告はビルドにつき初出の 1 行と、件数・初出 story・family 名を運ぶ集計の 1 行に畳む（畳みの代償として **2 件目以降の story ID はビルドログに残らない**——意図した割り切り）。このため「同じビルドから同じ絵」の保証が成り立つのは**同じビルド、かつ外部依存（外部 CDN のフォント等）の応答が同じ場合**である。断続的にしか届かない外部フォントは run ごとに違う絵を作りうるため、恒久対処はフォントの同梱か参照の除去
- **既知の限界（無応答フォントの費用）**: 読み込みが error へ確定せず `ready` が解決しないフォント（無応答の CDN 等）は、story ごとに最大 `story_timeout`（既定 30 秒）を丸ごと消費してから失敗し、原因の `@font-face` が project 全体で共有されるため費用は story 数に比例して累積する。フォント待ちに独立の短い上限を持たせるのは未着手である
- **既知の限界（load イベントの門）**: `document.fonts.ready` は仕様上「document の load イベント完了＋読み込み中フォント無し」で解決する——つまりこの待ちはフォントだけでなく **load イベントにも門を掛けられている**。フォントが全て揃っていても、到達不能なホストへの `<script src>` / `<img>` / analytics beacon が 1 本あるだけで `ready` は解決せず、全 story が `story_timeout` ずつ消費して失敗する。走査が降りる同一オリジン iframe では **iframe 側の load イベント**も同じ門になる（`/slow-endpoint` を読む iframe 1 つで top のフォントが揃っていても待ちが返らない）。`ready` を独立の短い上限に載せて診断可能に分けるのは未着手である

### 収束判定・時間予算・検証層

- **静止失敗のエラー**: 最終巡回後に running な animation が残っていれば撮影せず、`freeze failed: N animation(s) still running after M sweep(s): [...]` の形式でエラーを返す（既存の `storyErrored` / `storyThrewException` と同じ `RenderError::Story` 経路）
- **収束の反復（上限 10 巡）**: 静止処理は安定状態まで最大 10 巡反復し、有限の `animationend` 連鎖であれば収束して成功する。収束判定は running な animation が**ゼロになったか**で行う（identity による早期停止は行わない——proxy では要素の同一性を表せず、同一 keyframes が異なる要素へ順移動する連鎖 `el1→el2→el3→el4` を誤判定するため）。無限に連鎖し続けるアニメーションは上限を超えて失敗になるため、Storybook 側で止めた状態の story を用意すること
- **progress-based timeline**: `animation-timeline: scroll()` 等の `endTime` は `CSSNumericValue`（percent）であり、型を保って `currentTime` に渡すことで正しく静止する。無限（`infinite`）の progress-based アニメーションの巻き戻し先も `CSSUnitValue(0, "percent")` として型を保って渡す（数値 0 の代入は `TypeError` になるため）
- **時間上限**: 静止は `requestAnimationFrame` を待って収束を確かめるため、rAF が発火しないページでは終わらないがハングはしない。描画完了待ちと静止処理は **story ごとの時間予算（`story_timeout`）を分け合う**。予算を使い切ると `did not complete within ...: the freeze did not finish ...` のタイムアウトエラーを返す
- **注入 CSS の適用検証**: constructed stylesheet の adopt 成功とカスケード反映は別であるため、`getComputedStyle` で静止 CSS 専用のプローブ（`--vrt-frozen`、既定値なし）が root ごとに効いていることを実測し、効いていなければ fail-closed で失敗を返す。検証対象は「注入 sheet が root に効いているか」であり、利用者側の `!important` による個別要素の上書きでは落とさない。また CSP を `Page.setBypassCSP` で迂回すると本番と異なる絵を撮ることになるため迂回は行わない
- **検証層自身の fail-closed と脅威モデル**: `getComputedStyle` が throw する等、静止処理のどの層でも内部エラーが 1 件でもあれば撮影せず失敗を返す。これは**セキュリティ境界ではない**——脅威モデルは一貫して「事故」（polyfill や計測コードの事故・壊れた環境の沈黙を防ぐこと）であり、悪意あるページへの防御ではない（成功の応答そのものを偽造するページは原理的に検出できない）。各層の失敗経路の一覧は `apps/backend/crates/service/src/render/browser.rs` の「層ごとの失敗経路」を参照

### 静止後に始まる transition のイベントが届かない割り切り

静止は `transition-duration: 0s` / `transition-delay: 0s` の注入で行う。CSS Transitions の仕様では duration と delay の合計（combined duration）が 0s より大きいときにだけ transition が開始されるため、静止後にスタイルが変わっても transition は生成されず、プロパティ値だけが即座に終値へ変わる。そのため `transitionrun` / `transitionstart` / `transitionend` は発火しない。

静止の時点で**すでに走っていた** transition は別で、終端へシークされて完了し、その `transitionend` は発火する。ゆえに **静止よりあとに始まる transition の `transitionend` を合図に見た目を変えるコンポーネント**（完了を待ってクラスを付け替える、要素を取り除く、次の状態へ進める等）は、その更新が起きる前の絵で撮られる。厳密に最終状態を撮りたい場合は、イベント待ちを経ずに最終状態を直接描く story を用意すること。

これは次の 2 つの理由による意図した割り切りであり、イベント互換性より撮影の決定性を優先している。

1. 目的は決定的な静止画であり、ページは静止の直後に撮られてそれ以降の相互作用は無い。イベントを合図に進む先の状態は撮影対象ではない
2. 仮に transition を生成させて `transitionend` を発火させると、それに依存する状態更新がいつ描画へ反映されるかが撮影タイミングに依存してしまい、「時刻に依存しない絵を撮る」という目的そのものに反する

> **補足**: この決定化が効くのは **`storybook` モードだけ**である。`screenshots` モード（既定）では撮影は CI 側のテストランナーの仕事であり、VRT は受け取った PNG を比較するだけなので、キャレット隠蔽やアニメーション静止は撮影側で行うこと（Playwright なら `caret: 'hide'` / `animations: 'disabled'` に相当）。

---

## `prefers-reduced-motion` のエミュレーション（プロジェクト単位・既定 OFF）

プロジェクト設定の `emulate_reduced_motion`（`PATCH /v1/projects/{id}`、または Web UI のプロジェクト **Settings** タブのチェックボックス）を有効にすると、`storybook` モードの撮影を `prefers-reduced-motion: reduce` をエミュレートした状態で行う。

ページのナビゲーション前に `Emulation.setEmulatedMedia` で一度設定するので、CSS メディアクエリにも、初期化時に `matchMedia` を読む JS にも、実利用者が OS で reduce を設定したときと同じ条件で見える。

### 効く範囲と効かない範囲

効く範囲は狭い。上の静止機構が `getAnimations()` に載るもの（CSS animation / transition / Web Animations）を実装の行儀に依存せず止めるのに対し、reduced-motion が動きを止められるのは **canvas / `requestAnimationFrame` など JS が毎フレーム描き直す実装のうち、`prefers-reduced-motion` を自分で尊重するものだけ**である。

- **効くもの**: rAF / canvas 駆動で、かつメディアクエリ（CSS）や `matchMedia`（JS）を見て動きを抑える実装
- **効かないもの**:
  - メディアクエリを見ない rAF / canvas 実装（尊重しない実装にブラウザ側から強制する手段は無い）
  - アニメーション画像（GIF / APNG）・`<video>`・SMIL（ブラウザ自身が進めるもので、そもそも「行儀」の概念が無い）
  - `getAnimations()` に載るアニメーション（reduce の尊重に関係なく上の静止機構が既に止めている）

これを入れても flaky が消えるわけではないが、自前コンポーネントに `prefers-reduced-motion` の尊重を規約として課せる場合に最も価値がある。

### 既定 OFF の理由と移行手順

既定が OFF なのは、有効化すると撮る絵が変わるからである。reduce を尊重する story の絵が変わり、**そのプロジェクトの baseline が一度入れ替わる**。有効化後の最初のビルドで出る差分をレビューして承認すること。

### fail-closed 検証

有効にしたプロジェクトでは、撮影直前に「エミュレーションが実際に効いているか」を CSS カスケード（constructed stylesheet の `@media` プローブ）と `matchMedia` の両面で実測し、**効いていると確かめられなければその story は撮らずにエラーにする**（`reduced-motion emulation was requested but could not be verified as applied`）。`matchMedia` を reduce を返さないモックへ差し替えるページ（polyfill やテストダブルの事故）はここで落ちる。ページが両方の観測を偽装する場合は原理的に検出できない（脅威モデルが事故であり悪意でないのは静止機構の検証と同じ。失敗経路の全数は `apps/backend/crates/service/src/render/browser.rs` の「層ごとの失敗経路」を参照）。
