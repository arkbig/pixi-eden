# 意思決定記録（ADR）

この文書は、PixiEden（`pixi-eden`および`eden-home`）の要件を実現するために採用した方針と、検討した不採用案を記録する。受入条件は[US/AC](user-stories.ja.md)、システム境界は[UC](use-cases.ja.md)、目的とスコープは[PRD](prd.ja.md)を参照する。

## ADR-001

PixiEden専用のPixi環境を別管理する

**Status**: Accepted

### Context

利用者は既存のPixi、`PIXI_HOME`、Pixi Global環境を持つ可能性がある。NFS modeでは高I/OなPixi dataをmachine-localへ置く必要もある。

### Decision

Pixi binary（`0.87.0`）、direnv（`2.38.2`）、`PIXI_HOME`、cache、Global環境をPixiEden専用の管理領域に配置し、既存のPixi環境から完全に分離する。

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

**Status**: Accepted

### Context

NFSではshell設定ファイルを各machineのlocal homeへ反映する必要がある。その所有権、差分、競合の扱いはPixi runtimeの管理とは独立した関心事である。

### Decision

NFSのlocal home初期化とdotfiles管理をPixi非依存の別バイナリ`eden-home`へ分離し、dotfiles適用を`chezmoi`（`v2.75.0`）へ委譲する。`eden-home init`はaccount homeの8シェル設定ファイルだけを`$XDG_DATA_HOME/eden-home/source`へ初回シードし、永続stateとキャッシュはlocal home配下に置く。`pixi-eden`とはCLI子プロセスとreserved `--result-file PATH`のみで連携し、`applied` / `conflict` / `safety-failure` / `external-failure`の構造化結果でdegraded継続と厳格停止を判定する。

`chezmoi`の`--error-on-conflict`は、`chezmoi`が以前書いたファイルの変更だけを競合とみなす。初回に既存ファイルを上書きしないよう、適用前に`chezmoi`の報告と実ファイルを照合し、`eden-home`が管理していない既存ファイルも競合として止める。`chezmoi`がディレクトリごと置換・削除する場合は、中のすべてのファイルが`chezmoi`の書いたままであることを確かめる。権限だけの違いは競合としない。`--force`だけが上書きを許可する。

### Rejected alternatives

- `pixi-eden`内に独自のdotfiles同期ロジックを持つ案: 競合解決・状態管理が肥大化し、Pixiとhome管理の責務が分離できない。
- stderr文字列マッチだけでconflictを判定する案: 実`chezmoi` v2.75.0は`--error-on-conflict=true`時に無出力でexit 1を返すため判定不能になる。

**Related**: [US-106](user-stories.ja.md#us-106)、[ADR-013](#adr-013)

## ADR-004

`pixi-eden shell`は専用runtime内で対話Bashを直接起動する

**Status**: Accepted

### Context

hookの評価は呼び出し元shellの環境設定に限定し、対話shellの開始は明示的な`pixi-eden shell`に限定する必要がある。`pixi-eden run <command...>`は非対話環境でもchild commandを引数配列のまま直接実行する。

### Decision

`hook`と`run` / `shell`は共通のPATH優先順位・dedup構築ロジックを使う。優先順位は、有効なPixiプロジェクト環境、管理bin（専用Pixi・direnv・Pixi Globalツール）、`~/.local/bin`、継承したPATHの順とする。`shell`はTTYを要求してネストを拒否し、`run`は引数をシェル再解釈せず実行する。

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

child commandをforegroundで待機し、終了後にleaseを解放してから終了statusを返却する。child実行中はshort lockを保持しない。端末からのSIGINTとSIGQUITはchildにも届くため、自身は受け流してchildの終了を待つ。SIGTERMとSIGHUPはchildへ転送する。起動時に無視されていたsignalは無視したままにする。leaseを必要としないlauncherからpayloadへの切替とDocker CLIプラグインの委譲は、`exec`でprocessを置き換える。

### Rejected alternatives

- childを直接`exec`する案: 終了時のlease解放処理を実行できない。

**Related**: [US-104](user-stories.ja.md#us-104)、[ADR-011](#adr-011)

## ADR-006

stateと実ファイルを照合し、検証できたファイルだけをuninstallする

**Status**: Accepted

### Context

同じpathに利用者が作成・変更した資源が存在する可能性があり、NFSでは複数machineが共有resourceを参照する。削除中の電源断やkillにも備える必要がある。

### Decision

version付きJSON state、owner UID、SHA-256、generation、lease、Pixi Global exposureを検証し、1つでも一致しなければ何も削除しない。すべて一致した場合だけ、削除対象とhashをmanifest（`uninstall.json`）へ記録してから、各ファイルを再検証しながら直接削除する。中断後の再実行はmanifestに従い、残りを削除する。NFSでは他ホストのpeer stateを`load_peer`で検証し、peerが存在する限り共有resourceを保持する。Pixiが作ったpackageやcacheは削除せず、残した場所を表示する。

### Rejected alternatives

- 既定path配下を無条件に再帰削除する案: 利用者の既存環境や管理外ファイルを破壊する。
- 隔離用の別名へ移してから削除する案: 事前の全件検証とmanifestで中断から再開できるため、残骸の回収手順だけが増える。
- peer stateの検証にローカルファイルのstatを含む通常の`load`を使う案: 別ホストのlocal homeは自ホストに存在せず、2ホスト環境で必ず失敗する。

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

Cargo Workspaceの`Cargo.toml`を両バイナリの単一versionソースとし、`scripts/package-release.sh`と`scripts/tag-release.sh`はそこからversionと`v<version>`タグを導出する。`install.sh`はversionを持たず、既定では最新リリースを取得する。`.github/workflows/release.yml`は、フルゲート、実ツール（端末・Docker）、NFSv4.1の2クライアントの検証がすべて成功した場合だけ、検証した成果物そのものを公開する。公開済みのリリースは置き換えない。

### Rejected alternatives

- バイナリ別バージョンや手動タグ付けを許す案: バージョン不整合や未検証タグの誤公開を招く。
- 公開時に成果物を再ビルドする案: 検証したバイナリと配布するバイナリが一致する保証がない。

**Related**: [US-110](user-stories.ja.md#us-110)

## ADR-009

アクティブruntimeのidentityは`PIXI_EDEN_STATE_FILE`をsource of truthとする

**Status**: Accepted

### Context

NFS modeではruntime有効化後に`$HOME`がmachine-local homeへ切り替わるため、`$HOME`からaccount側のNFS stateを再発見しようとすると失敗する。

### Decision

hookおよびruntime環境は`PIXI_EDEN_ACTIVE_RUNTIME=1`と絶対パス`PIXI_EDEN_STATE_FILE`を設定する。state解決は`PIXI_EDEN_STATE_FILE`を検証付きで優先し、`status` / `version`などの読み取り操作をruntime内でも安定動作させる。一方、アクティブruntime内からの`install`と`uninstall`は、自身が使用中のファイルを変更するため拒否する。

### Rejected alternatives

- runtime起動後も`$HOME`からstateを推測し直す案: NFS modeでlocal home側にstateが存在せず発見に失敗する。

**Related**: [US-103](user-stories.ja.md#us-103)、[US-107](user-stories.ja.md#us-107)

## ADR-010

NFSの共有registryとhost-local payloadを分離し`load_peer`と`linkat`フォールバックを用いる

**Status**: Accepted

### Context

NFS共有account homeには複数ホストが同時アクセスし、各ホストは異なるlocal homeパスを持つ。またLinux NFSv4.1クライアントでは`renameat2(..., RENAME_NOREPLACE)`が`EINVAL`を返す。

### Decision

共有領域（`~/.local/state/pixi-eden-nfs`）にはmachine別state、lease、immutable release、`current.json`と共有launcherだけを置き、payload・`PIXI_HOME`・キャッシュ・`eden-home`永続stateはhost-localへ分離する。peer state検査にはpeerのlocal pathを自ホストでstatしない`load_peer`を使う。また`eden-core::atomic`は`RENAME_NOREPLACE`が`EINVAL` / `ENOSYS` / `EOPNOTSUPP`を返した場合に`linkat` + inode再検証 + `unlinkat`へフォールバックし、NFSv4.1でも無上書きの原子移動を保証する。

### Rejected alternatives

- `renameat2(..., RENAME_NOREPLACE)`のみに依存する案: 実NFSv4.1で常に`EINVAL`になり動作しない。
- `rename(2)`による無条件上書きへ後退する案: 既存ファイル・バックアップの上書き保護を失う。

**Related**: [US-106](user-stories.ja.md#us-106)、[US-110](user-stories.ja.md#us-110)

## ADR-011

終了を証明できるleaseだけを自動回収する

**Status**: Accepted

### Context

PIDだけの生存判定は、PIDの再利用、共有homeを使う別ホスト、PID namespaceの異なるcontainerを区別できず、稼働中runtimeのファイルを削除する危険がある。一方、再起動やkillのたびに手動復旧を求めると、通常の利用でuninstallや更新ができなくなる。

### Decision

leaseにhost ID、boot ID、PID namespace、PID、processのstart time、generationを記録し、3つに分類する。

- `live`: 同じhost・boot・namespaceでprocessが存在し、start timeも一致する。
- `stale`: 同じhostで、bootが変わった、processが存在しない、またはstart timeが異なる。終了を証明できるため自動回収する。
- `unknown`: 別のhostまたはnamespaceに属し、ここからは判定できない。containerやWSL2 distroだけを再起動した場合も、kernelのbootは変わらずnamespaceだけが変わるため、再起動前のleaseはこれに当たる。利用者が終了を確認し、leaseを1件ずつ`--force-stale-lease LEASE_ID`（複数指定可、非対話時は`--yes`併用）で名指しして回収する。

`live`のleaseは、どの指定でも回収しない。

### Rejected alternatives

- `--force`で全leaseを一括無視する案: 稼働中runtimeや他ホストの資産を破壊する。
- 終了を証明できるleaseにも明示操作を求める案: PC再起動やkillのたびに手作業が必要になり、確認が形骸化する。
- 期限切れで回収する案: 長時間動くshellを使用中のまま削除する。

**Related**: [US-107](user-stories.ja.md#us-107)

## ADR-012

version付きimmutableなNFS Release、atomic `current.json`、およびpayloadへ切り替えるlauncherを採用する

**Status**: Accepted

### Context

NFS共有ホームでホストAが新リリースをpublishしても、ホストBは自動更新せず検証済みlocal payloadで稼働を継続できる必要がある。一方、共有launcherは1つしかなく、どのホストの更新でも置き換わる。

### Decision

共有root外のoperation lockでinstall・uninstall・pruneを直列化し、`releases/<version>-<sha256>/`へimmutable releaseをpromoteして`current.json`をatomic更新する。account側の`~/.local/bin/pixi-eden`は、`install`、`uninstall`、`--version`を除くcommandを自ホストの検証済みlocal payloadへ`exec`で引き渡す。このためlauncherのhashはruntimeの検証対象に含めず、launcherだけが新しくなっても既存ホストは動作を続ける。`install`は共有releaseの方が新しければ、そのreleaseのバイナリへ処理を引き継いでlocal payloadを作成・更新する。

### Rejected alternatives

- launcherのhashを各ホストのstateで検証する案: 1台の更新で、未更新の全ホストが停止する。
- launcherを更新しない案: 最初に導入したversionの不具合が残り続ける。
- publish専用のlockを別に持つ案: operation lockの内側でしか使われず、lock順序の誤りだけが増える。

**Related**: [US-110](user-stories.ja.md#us-110)

## ADR-013

2つのRustバイナリを単一Cargo Workspaceで開発する

**Status**: Accepted

### Context

`pixi-eden`と`eden-home`は責務も依存関係も異なるが、path検証、atomic書込み、lockの規則がずれると一方の安全性が崩れる。排他制御、signal、所有境界の検証は、失敗を型と戻り値で扱える実装を必要とする。

### Decision

両者をRustで実装し、単一Cargo Workspace内の別crate・別バイナリとする。安全性に関わる共通処理は`eden-core`へ置く。`eden-home`は`pixi-eden`に依存せず、連携はCLI子プロセスに限る。シェルスクリプトは、バイナリを取得する`install.sh`と開発用の`scripts/`に限る。

### Rejected alternatives

- 1つのバイナリに統合する案: Pixiを使わない利用者がhome管理だけを導入できず、障害の影響範囲も分離できない。
- リポジトリを分ける案: 共通の安全規則と`--result-file`の契約を別々に更新することになり、不整合が起きる。
- シェルスクリプトで実装する案: 検証と使用の間の差し替え、部分的な失敗、並行実行を確実に扱えない。

**Related**: [US-101](user-stories.ja.md#us-101)、[US-106](user-stories.ja.md#us-106)
