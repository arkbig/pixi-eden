# 意思決定記録（ADR）

この文書は、PixiEden（Rust版: `pixi-eden`および`eden-home`）の要件を実現するために採用した方針と、検討した不採用案を記録する。受入条件は[US/AC](user-stories.ja.md)、システム境界は[UC](use-cases.ja.md)、目的とスコープは[PRD](prd.ja.md)を参照する。

## ADR-001

PixiEden専用のPixi環境を別管理する

**Status**: Accepted

### Context

利用者は既存のPixi、`PIXI_HOME`、Pixi Global環境を持つ可能性がある。NFS modeでは高I/OなPixi dataをmachine-localへ置く必要もある。

### Decision

Pixi binary（`0.87.0`）、direnv（`2.38.2`）、`PIXI_HOME`、cache、Global環境をPixiEden専用の管理領域に配置し、既存のPixi環境および旧Bash版（`pixied`）領域から完全に分離する。

### Rejected alternatives

- システム全体へ共有インストールする案: 管理者権限と全ユーザーへの影響が必要で、非特権ホストに適さない。
- 既存の`PIXI_HOME`へ統合する案: 利用者の環境を上書きする境界を安全に検証できない。

**Related**: [US-101](user-stories.ja.md#us-101)

## ADR-002

Bash/zsh hookの追加を利用者の明示操作に限定する

**Status**: Accepted

### Context

shell起動時の自動有効化は便利だが、PixiEdenが既存のshell設定を無断で編集すると利用者の設定を壊す可能性がある。

### Decision

`pixi-eden hook bash`および`pixi-eden hook zsh`は子プロセス内でstateとartifactを検証し、成功時のみ安全にquoteされたshell activation codeをstdoutへ出力する。設定ファイルへの追加は利用者が明示的に行う。

### Rejected alternatives

- shell設定ファイルを自動編集する案: 既存設定の破壊や意図しない起動処理の追加を避けられない。
- 検証前に親shellへ部分的なexportを出力する案: 障害時に親shellの環境変数が不整合な状態に残る。

**Related**: [US-102](user-stories.ja.md#us-102)、[US-103](user-stories.ja.md#us-103)

## ADR-003

NFSのdotfiles管理を独立バイナリ`eden-home`と`chezmoi`へ分離委譲する

**Status**: Accepted (Supersedes legacy Bash sync)

### Context

旧Bashプロトタイプでは8ファイルの簡易一方向コピーを自前実装していたが、dotfilesの所有権・差分管理・競合処理とPixi runtime管理が密結合していた。

### Decision

NFSのlocal home初期化とdotfiles管理をPixi非依存の別バイナリ`eden-home`へ分離し、dotfiles適用を`chezmoi`（`v2.75.0`）へ委譲する。`eden-home init`はaccount homeの8シェル設定ファイルだけを`$XDG_DATA_HOME/eden-home/source`へ初回シードし、永続stateとキャッシュはlocal home配下に置く。`pixi-eden`とはCLI子プロセスとreserved `--result-file PATH`のみで連携し、`applied` / `conflict` / `safety-failure` / `external-failure`の構造化結果でdegraded継続と厳格停止を判定する。

### Rejected alternatives

- `pixi-eden`内に独自dotfiles同期ロジックを持ち続ける案: 競合解決・状態管理が肥大化し、Pixiとhome管理の責務が分離できない。
- stderr文字列マッチだけでconflictを判定する案: 実`chezmoi` v2.75.0は`--error-on-conflict=true`時に無出力でexit 1を返すため判定不能になる。

**Related**: [US-106](user-stories.ja.md#us-106)、[ADR-013](#adr-013)

## ADR-004

`pixi-eden shell`は専用runtime内で対話Bashを直接起動する

**Status**: Accepted

### Context

hookの評価は呼び出し元shellの環境設定に限定し、対話shellの開始は明示的な`pixi-eden shell`に限定する必要がある。`pixi-eden run <command...>`は非対話環境でもchild commandを引数配列のまま直接実行する。

### Decision

`hook`と`run` / `shell`は共通のPATH優先順位・dedup構築ロジックを使う。`shell`はTTYを要求してネストを拒否し、`run`は引数をシェル再解釈せず実行する。

### Rejected alternatives

- hookの評価時に対話shellを起動する案: CIや非対話shellの起動を妨げる。
- `sh -c`でコマンド文字列を組み立てて実行する案: 空白・引用符・空引数の破損やシェルインジェクションの危険がある。

**Related**: [US-103](user-stories.ja.md#us-103)、[US-104](user-stories.ja.md#us-104)、[US-105](user-stories.ja.md#us-105)

## ADR-005

child commandを待機してlease解放と終了status返却を行う

**Status**: Accepted

### Context

実行中のruntimeを管理操作から保護するにはleaseの取得・解放が必要であり、同時にchildの終了コードとsignal終了（`128 + signal`）を呼び出し元へ正確に返す必要がある。

### Decision

child commandをforegroundで待機し、終了後にleaseを解放してから終了statusを返却する。child実行中はshort lockを保持しない。

### Rejected alternatives

- childを直接`exec`する案: 終了時のlease解放処理を実行できない。

**Related**: [US-104](user-stories.ja.md#us-104)、[ADR-011](#adr-011)

## ADR-006

state・所有境界・ハッシュ検証とquarantineを基準にuninstallする

**Status**: Accepted

### Context

複数machineが共有resourceを参照する可能性があり、同じpathに利用者や旧Bash版が作成した資源が存在する可能性もある。

### Decision

current machineのversion付きJSON state、canonical path、owner UID、SHA-256、generation、lease、Pixi Global exposureを検証し、所有が証明されたファイルだけをquarantine経由で削除する。NFSでは他ホストのvalidなpeer stateを`load_peer`で検証し、peerが存在する限り共有資源を保持する。`.install.lock`解放→空`machines/<host>`削除→last-host共有削除→operation lock解放の順で処理する。

### Rejected alternatives

- 既定path配下を無条件に再帰削除する案: 利用者の既存環境や管理外ファイルを破壊する。
- peer stateの検証にローカルファイルstatを含む通常`load`を使う案: 別ホストのlocal homeが自ホストに存在せず2ホスト環境で必ず失敗する。

**Related**: [US-107](user-stories.ja.md#us-107)、[US-109](user-stories.ja.md#us-109)

## ADR-007

バイナリ埋め込みテンプレートとnative `layout pixi`でプロジェクト連携を生成する

**Status**: Accepted

### Context

外部テンプレートディレクトリへの依存は単一バイナリ配布と相性が悪く、また独自の`pixi shell-hook`評価ラッパーはdirenv標準のキャッシュ・監視機構から乖離する。

### Decision

テンプレートをRustバイナリへ埋め込み、`direnv`はnative `layout pixi`と`watch_file`（manifestおよび`pixi.lock`）を標準経路とする。`generate direnv`は未管理既存`.envrc`を保護して変更せず、`--force`はusage error（終了コード2）とする。`dockerfile` / `devcontainer`は複数ファイルを事前検証後にatomic commitし、既存ファイル変更時はエラー停止、`--force`で一世代`.bak`作成、既存`.bak`衝突時は上書きせず停止する。

### Rejected alternatives

- 実行時に外部テンプレートディレクトリを要求する案: 単一バイナリ配置やNFS共有リリースで配布ミスが起きやすい。
- `pixi shell-hook`独自評価を通常経路として残す案: direnvのnative `layout pixi`の承認境界と二重管理になる。

**Related**: [US-108](user-stories.ja.md#us-108)

## ADR-008

Release versionを`Cargo.toml`の単一ソースから導出し全ゲート通過を必須とする

**Status**: Accepted

### Context

`pixi-eden`と`eden-home`のバージョンやGitタグがずれると、インストーラーのartifact解決とchecksum検証が破綻する。

### Decision

Cargo Workspaceの`Cargo.toml`を両バイナリの単一versionソースとし、`scripts/package-release.sh`と`scripts/tag-release.sh`はそこからversionと`v<version>`タグを導出する。`.github/workflows/release.yml`はfast gate、contract/cutover/rollback/fault-injection、Docker/PTY、実NFSv4.1 attestation、WSL2 attestationの全jobがskipなしで成功した場合のみリリースを許可する。

### Rejected alternatives

- バイナリ別バージョンや手動タグ付けを許す案: バージョン不整合や未検証タグの誤公開を招く。

**Related**: [US-110](user-stories.ja.md#us-110)

## ADR-009

アクティブruntimeのidentityは`PIXI_EDEN_STATE_FILE`をsource of truthとする

**Status**: Accepted

### Context

NFS modeではruntime有効化後に`$HOME`がmachine-local homeへ切り替わるため、`$HOME`からaccount側のNFS stateを再発見しようとすると失敗する。

### Decision

hookおよびruntime環境は`PIXI_EDEN_ACTIVE_RUNTIME=1`と絶対パス`PIXI_EDEN_STATE_FILE`を設定する。state解決は`PIXI_EDEN_STATE_FILE`を検証付きで優先し、`status` / `version`などの読み取り操作をruntime内でも安定動作させる。一方、アクティブruntime内からの破壊的管理操作（`uninstall`、`install --reinstall-mode initialize`）は拒否する。

### Rejected alternatives

- runtime起動後も`$HOME`からstateを推測し直す案: NFS modeでlocal home側にstateが存在せず発見に失敗する。

**Related**: [US-103](user-stories.ja.md#us-103)、[US-107](user-stories.ja.md#us-107)

## ADR-010

NFSの共有registryとhost-local payloadを分離し`load_peer`と`linkat`フォールバックを用いる

**Status**: Accepted

### Context

NFS共有account homeには複数ホストが同時アクセスし、各ホストは異なるlocal homeパスを持つ。またLinux NFSv4.1クライアントでは`renameat2(..., RENAME_NOREPLACE)`が`EINVAL`を返す。

### Decision

共有領域（`~/.local/state/pixi-eden-nfs`）にはmachine別state、lease、immutable release、`current.json`と共有dispatcherだけを置き、payload・`PIXI_HOME`・キャッシュ・`eden-home`永続stateはhost-localへ分離する。peer state検査にはpeerのlocal pathを自ホストでstatしない`load_peer`を使う。また`eden-core::atomic`は`RENAME_NOREPLACE`が`EINVAL` / `ENOSYS` / `EOPNOTSUPP`を返した場合に`linkat` + inode再検証 + `unlinkat`へフォールバックし、NFSv4.1でも無上書きの原子移動を保証する。

### Rejected alternatives

- `renameat2(..., RENAME_NOREPLACE)`のみに依存する案: 実NFSv4.1で常に`EINVAL`になり動作しない。
- `rename(2)`による無条件上書きへ後退する案: 既存ファイル・バックアップの上書き保護を失う。

**Related**: [US-106](user-stories.ja.md#us-106)、[US-110](user-stories.ja.md#us-110)

## ADR-011

PID・boot ID・process start timeによるlease分類と単一stale lease明示復旧を採用する

**Status**: Accepted

### Context

PIDのみの生存判定はPID再利用や他ホスト（別boot ID）のleaseを誤ってstale扱いし、稼働中runtimeのファイルを削除する危険がある。

### Decision

leaseにmachine ID、PID、Linux boot ID、`/proc/$pid/stat`のstart time、generationを記録し、`live` / `stale` / `unknown` / `pid-reuse-suspected`へ分類する。自動回収せず、`--force-stale-lease LEASE_ID`（確認または非対話`--yes`併用）でverified `stale` leaseを1件だけ明示復旧できる契約とする。`unknown`や`pid-reuse-suspected`は回収を拒否する。

### Rejected alternatives

- `--force`で全leaseを一括無視して削除する案: 稼働中runtimeや他ホストの資産を破壊する。

**Related**: [US-107](user-stories.ja.md#us-107)

## ADR-012

version付きimmutableなNFS Release、atomic `current.json`、およびstable dispatcherを採用する

**Status**: Accepted

### Context

NFS共有ホームでホストAが新リリースをpublishしても、ホストBは自動更新せず自身の検証済みlocal payloadで稼働を継続でき、かつホストBのdispatcher検証が壊れてはならない。

### Decision

shared root外のoperation lockとpublish lockで直列化し、`releases/<version>-<sha256>/`へimmutable releaseをpromoteして`current.json`をatomic更新する。account側の`~/.local/bin/pixi-eden`はstable dispatcherとして既存verifiedバイナリを維持し、他ホストのstateハッシュを壊さない。2台目以降の`install`は`current.json`のverified releaseを再利用してlocal payloadを作成・更新する。

### Rejected alternatives

- リリース更新のたびに共有launcherを別ハッシュで上書きする案: 未更新ピアの`state.launcher`ハッシュ検証が失敗し全ピアのruntimeが即座に停止する。

**Related**: [US-110](user-stories.ja.md#us-110)

## ADR-013

Rust単一Cargo Workspaceへ完全移行し旧Bashプロトタイプを撤去する

**Status**: Accepted

### Context

Rust実装（`pixi-eden`および`eden-home`）がlocal / WSL2 / Docker / PTY / 実NFSv4.1 2-client E2E / cutover・rollback / fault-injectionの全検証ゲートを通過した。旧Bash版（`bin/pixied`, `lib/*.sh`, `install-local.sh`, 旧`release.yml`）をリポジトリ内に残すと、インストーラー・ドキュメント・CIが2系統並存して利用者と開発者の混乱およびリリース誤発火の原因となる。

### Decision

旧Bash本体・テスト・旧インストーラー・旧リリースワークフローをリポジトリから撤去し、`install.sh`、`scripts/`、`.github/workflows/{ci,release}.yml`、`README*`、`docs/*`をRust版へ完全一本化する。旧Bash導入済み環境からの安全な切替・ロールバック保護（旧`pixied` namespaceの非変更検出）はRust本体と`scripts/verify-cutover-rollback.sh`で継続保証し、過去のBash版コード自体はGit履歴および過去タグで参照可能とする。

### Rejected alternatives

- 旧Bash実装とRust実装を`main`上に長期並存させる案: `install.sh` / `install-rust.sh`やドキュメントの二重管理が続き、利用者と開発者がどちらを使うべきか判別できない。

**Related**: [US-101](user-stories.ja.md#us-101)、[US-106](user-stories.ja.md#us-106)
