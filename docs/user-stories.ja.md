# ユーザーストーリーと受入条件（US/AC）

この文書は、[UC](use-cases.ja.md)の各ゴールを利用者価値の単位へ分解し、実装を確認できる受入条件（AC）を定義する。設計上の採用理由や不採用案は各ストーリーから[ADR](adr.ja.md)へリンクする。

## US-101

### 専用PixiEden環境をインストールする

### User Story

非特権の開発者として、ローカルLinux、WSL2、NFSホストのどこでも既存Pixi環境を壊さずに専用のPixiEden環境を使いたい。

**関連UC**: [UC-01](use-cases.ja.md#uc-01)

**関連ADR**: [ADR-001](adr.ja.md#adr-001)、[ADR-013](adr.ja.md#adr-013)

### Acceptance Criteria

1. **Given** x86_64 Linux環境と非特権ユーザー権限がある
   **When** `install.sh`の後に`pixi-eden install`を実行する
   **Then** SHA-256検証済みの専用Pixi（`0.87.0`）、direnv（`2.38.2`）、runtime artifact、stateがatomic transactionで導入される。
2. **Given** 利用者が既存のPixi環境を持っている
   **When** `pixi-eden install`を実行する
   **Then** 既存Pixi環境は変更されない。
3. **Given** 既に導入済みである
   **When** 非対話で再installを実行する
   **Then** `--reinstall-mode merge|initialize`の明示指定が必要であり、`--yes`単独では`initialize`されず、`initialize`には別途`--confirm-initialize`を要する。
4. **Given** 導入済みの環境がある
   **When** 新しい`install.sh`を実行し、`pixi-eden install --reinstall-mode merge`を実行する
   **Then** `merge`までは従来のpayloadで動作し、`merge`後は新しいpayloadになる。変更された管理ファイルがある場合`merge`は停止し、`initialize`はすべての管理ファイルを置き換える。

## US-102

### Bash/zsh起動時のhookを設定する

### User Story

開発者として、`pixi-eden hook bash`または`pixi-eden hook zsh`の出力を自分のshell設定へ追加し、次回以降のshell起動で専用環境を使いたい。

**関連UC**: [UC-02](use-cases.ja.md#uc-02)

**関連ADR**: [ADR-002](adr.ja.md#adr-002)

### Acceptance Criteria

1. **Given** 検証済みstateとartifactがある
   **When** `pixi-eden hook bash`または`pixi-eden hook zsh`を実行する
   **Then** 安全にquoteされた環境変数exportと対話時direnv hook評価コードだけがstdoutへ出力される。
2. **Given** 利用者が既存のshell設定を持っている
   **When** `hook`を生成または評価する
   **Then** PixiEdenはshell設定ファイルを自動編集せず、NFS modeでも`eden-home apply`を実行しない。

## US-103

### 起動時に専用環境を有効化する

### User Story

開発者として、シェル起動時に専用のhomeとtoolを使い、対話shellではプロジェクト用のdirenv hookも使いたい。

**関連UC**: [UC-03](use-cases.ja.md#uc-03)

**関連ADR**: [ADR-002](adr.ja.md#adr-002)、[ADR-004](adr.ja.md#adr-004)、[ADR-009](adr.ja.md#adr-009)

### Acceptance Criteria

1. **Given** 有効なstateとartifactがある
   **When** hook出力をBashまたはzshで評価する
   **Then** `HOME`、`PIXI_HOME`、`PIXI_CACHE_DIR`、`PIXI_NO_PATH_UPDATE=1`、`PATH`、`PIXI_EDEN_ACTIVE_RUNTIME=1`、`PIXI_EDEN_STATE_FILE`が`pixi-eden run`と同一規則で設定される。
2. **Given** stateまたはartifactが不正・破損している
   **When** `pixi-eden hook bash|zsh`を実行する
   **Then** stdoutへ何も出力せず非0で終了し、親shellを部分変更しない。
3. **Given** hookを評価したshellが動作している
   **When** そのshellの内外から`pixi-eden uninstall`または`install`を実行する
   **Then** 使用中として拒否し、shellの終了後は追加の操作なしで実行できる。

## US-104

### 専用環境でcommandを実行する

### User Story

開発者またはCIとして、`pixi-eden run <command...>`を実行し、引数の再解釈なしに専用環境での終了結果をそのまま受け取りたい。

**関連UC**: [UC-04](use-cases.ja.md#uc-04)

**関連ADR**: [ADR-004](adr.ja.md#adr-004)、[ADR-005](adr.ja.md#adr-005)

### Acceptance Criteria

1. **Given** PixiEdenがインストール済みである
   **When** 空白・空文字・引用符を含む引数で`pixi-eden run`を実行する
   **Then** 引数配列がそのまま渡され、TTYなしでも実行でき、子プロセスの終了コードまたは`128 + signal`が返される。SIGTERMとSIGHUPは子プロセスへ転送される。
2. **Given** `pixi-eden run`が実行中である
   **When** leaseディレクトリを確認する
   **Then** 実行中のみlive leaseが登録され、終了時に解放される。複数の`run`を同時に実行できる。

## US-105

### 対話shellを開始する

### User Story

開発者として、`pixi-eden shell`で専用runtimeの対話Bashを開始したい。

**関連UC**: [UC-05](use-cases.ja.md#uc-05)

**関連ADR**: [ADR-004](adr.ja.md#adr-004)

### Acceptance Criteria

1. **Given** 対話TTY上かつ非アクティブ状態である
   **When** `pixi-eden shell`（または引数なし`pixi-eden`）を実行する
   **Then** 専用runtimeの対話Bashが起動する。
2. **Given** 非TTYまたは既に`PIXI_EDEN_ACTIVE_RUNTIME=1`である
   **When** `pixi-eden shell`を実行する
   **Then** 起動を拒否し非0終了する。

## US-106

### NFSホームと`eden-home`で開発する

### User Story

NFSホームを使う開発者として、高I/Oデータをhost-localへ隔離し、dotfilesは`eden-home`と`chezmoi`で安全に適用したい。

**関連UC**: [UC-06](use-cases.ja.md#uc-06)

**関連ADR**: [ADR-003](adr.ja.md#adr-003)、[ADR-010](adr.ja.md#adr-010)、[ADR-013](adr.ja.md#adr-013)

### Acceptance Criteria

1. **Given** NFS modeで`eden-home`が未導入である
   **When** `pixi-eden install --home-mode nfs --local-home <PATH>`を実行する
   **Then** installは成功して導入手順を表示するが、`shell` / `run`は`eden-home`導入・初期化まで失敗する。
2. **Given** `eden-home init --local-home <PATH>`を実行する
   **When** account homeにシェル設定ファイルが存在する
   **Then** 8対象ファイルのみが`$XDG_DATA_HOME/eden-home/source`へシードされ、`init.json`、`chezmoi`永続state、キャッシュはlocal home外（NFS側）へ配置されない。symlinkやspecial fileは拒否される。
3. **Given** `pixi-eden run` / `shell`をNFS modeで実行する
   **When** `eden-home apply --result-file`が`conflict`を返す
   **Then** 既存ファイルを残し、警告を出してruntimeを継続する。一方`safety-failure`や`chezmoi`破損（`external-failure`）ではruntimeを開始せず停止する。

## US-107

### 管理資源を安全にアンインストールする

### User Story

環境を廃止する利用者として、PixiEdenが管理した資源だけを確実に削除し、既存Pixi・他ホスト共有資源・改変済みファイルを守りたい。

**関連UC**: [UC-07](use-cases.ja.md#uc-07)

**関連ADR**: [ADR-006](adr.ja.md#adr-006)、[ADR-009](adr.ja.md#adr-009)、[ADR-011](adr.ja.md#adr-011)

### Acceptance Criteria

1. **Given** 改変済みartifact、live lease、unknown lease、またはアクティブruntimeがある
   **When** `pixi-eden uninstall --yes`を実行する
   **Then** 削除を拒否し、対象ファイルを変更しない。同じmachineで終了を証明できるleaseは自動回収する。別hostや別containerのleaseは、利用者がprocessの終了を確認したうえで`--force-stale-lease LEASE_ID`（複数指定可、非対話時は`--yes`併用）で名指しして回収できる。live leaseは回収できない。
2. **Given** NFSにvalidなpeerホストが残っている
   **When** 1台目で`pixi-eden uninstall --yes`を実行する
   **Then** 自ホストのlocal payloadと`machines/<host>`だけを削除し、共有launcher・リリース・peerの稼働を保持する。
3. **Given** 最後のvalidなNFSホストである
   **When** `pixi-eden uninstall --yes`を実行する
   **Then** local payload、共有launcher、および検証済み`pixi-eden-nfs`をすべて安全に整理する。

## US-108

### プロジェクト連携ファイルを生成する

### User Story

開発者として、Pixiプロジェクトの`direnv`、DevContainer、Dockerfileを安全に生成し、ホストPixiを汚さずに再現したい。

**関連UC**: [UC-08](use-cases.ja.md#uc-08)

**関連ADR**: [ADR-007](adr.ja.md#adr-007)

### Acceptance Criteria

1. **Given** `pixi.toml`または`pyproject.toml`がある
   **When** `pixi-eden generate direnv`を実行する
   **Then** native `layout pixi`と`watch_file`を含む`.envrc`を生成し、`pixi.lock`欠落時は`pixi lock`と手動`direnv allow`手順をstderrへ案内する。`.envrc`の前提を満たさない場合、`direnv exec`はcommandを実行せず失敗する。未管理既存`.envrc`は変更せず拒否し、`--force`は終了コード2とする。
2. **Given** `generate dockerfile`または`generate devcontainer`を実行する
   **When** 既存ファイルが変更されている
   **Then** `--force`なしではエラー停止し、`--force`で一世代`.bak`を作成し、既存`.bak`がある場合は上書きせず停止する。複数ファイル生成の途中失敗時は全ファイルをrollbackする。
3. **Given** 生成されたDockerfileまたはDevContainerがある
   **When** 実Dockerでビルド・実行する
   **Then** プロジェクトタスクが実行でき、生成スクリプトは`bash -n`、`shellcheck`、`shfmt`を通過する。

## US-109

### Pixi Globalコマンドを公開・解除する

### User Story

開発者として、専用Pixi Globalに導入したコマンドやDocker CLIプラグインを安全に公開し、不要時に未変更分だけを解除したい。

**関連UC**: [UC-09](use-cases.ja.md#uc-09)

**関連ADR**: [ADR-006](adr.ja.md#adr-006)

### Acceptance Criteria

1. **Given** 検証済みPixi Globalコマンドがある
   **When** `pixi-eden expose`を実行する
   **Then** 既存ファイルを上書きせずsymlinkと所有権レコードを作成する。Docker CLIプラグインでは`docker-cli-plugin-metadata`の`Version`とversion応答をPixiパッケージversionへ整合させる。
2. **Given** NFS modeである
   **When** account home配下、symlink経由のaccount home、または共有`DOCKER_CONFIG`（NFS上）へ`expose`しようとする
   **Then** 既存ファイルを変更せず拒否し、当該ホストの`local_home`配下を使うよう案内する。
3. **Given** `pixi-eden unexpose`を実行する
   **When** symlink先・target hash・所有権レコードが未変更である
   **Then** exposureとレコードだけを削除し、Pixiパッケージは保持する。改変済みや未管理ファイルは残す。

## US-110

### 状態診断とNFS共有リリース管理を行う

### User Story

NFS共有ホームを使う開発者として、2台目以降が共有リリースを再利用してlocal payloadを作り、drift把握と安全な`prune`を行いたい。

**関連UC**: [UC-10](use-cases.ja.md#uc-10)

**関連ADR**: [ADR-008](adr.ja.md#adr-008)、[ADR-010](adr.ja.md#adr-010)、[ADR-012](adr.ja.md#adr-012)

### Acceptance Criteria

1. **Given** ホストAがNFS共有リリースをpublish済みである
   **When** ホストBが異なる`local_home`で共有launcherから`install`を実行する
   **Then** 検証済みimmutableリリースを再利用してlocal payloadを構築し、共有launcherを壊さない。
2. **Given** shared `current`が新しいversionへ更新されている
   **When** 未更新ホストで`version`、`status`、`run`を実行する
   **Then** shared/localの不一致を表示・警告し、自動更新せず検証済みlocal payloadで稼働を続ける。
3. **Given** 別ホストが旧リリースでlive leaseを保持している
   **When** `pixi-eden prune --keep 0 --yes`を実行する
   **Then** peerのlocal pathを自ホストでstatせずにpeer stateを検証し、live lease使用中のリリースを保護する。lease解放後は削除できる。
4. **Given** クロスホストlock競合またはNFS通信断が発生している
   **When** `prune`や`uninstall`を実行する
   **Then** fail-closedで停止し、共有・ローカル資源を誤削除しない。
