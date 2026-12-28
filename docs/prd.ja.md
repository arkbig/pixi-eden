# PixiEdenプロダクト要求仕様（PRD）

## 目的

PixiEdenは、共有または低速なhomeを使う非特権ユーザーでも、Pixiベースの開発runtimeを安全に利用できるようにする。

利用者の既存Pixi環境を変更せず、PixiEden専用のruntimeを用意することで、ローカルLinux、WSL2、NFSホストで同じ設定からruntimeを再構築できるようにする。

## 背景と課題

- NFSなどの共有home上でPixiのデータを扱うと、高いI/O負荷によって開発環境が遅くなったり不安定になったりする。
- SSHやWSL2など接続方法が変わっても、同じプロジェクト定義と専用runtime設定を利用したい。
- 非特権ホストでは、システム全体へのインストールや管理者権限を前提にできない。
- homeのdotfiles管理とPixi runtime管理を混在させると、所有境界と失敗時の影響範囲が曖昧になる。

## 対象利用者と環境

- x86_64 Linux（Ubuntu 24.04 LTS）またはWSL2を使う開発者
- homeがNFSv4.1などの共有ストレージ上にある非特権の開発者
- Pixi環境を専用領域で管理し、既存のPixi環境を保護したい利用者
- Bashを対話shellとして利用する利用者（hookはBashおよびzshに対応）

## スコープ

### 対象

- Rust製バイナリ2本（`pixi-eden`と`eden-home`）による責務分離
  + `pixi-eden`（`pixi eden`としても呼び出し可能）: 専用Pixi（`0.87.0`）・direnv（`2.38.2`）runtimeの導入・診断・実行・公開・プロジェクト連携生成・NFS共有リリース管理・安全なuninstall
  + `eden-home`: NFSホスト上のmachine-local home初期化および`chezmoi`（`v2.75.0`）へのdotfiles管理委譲
- `local`と`nfs`のhome mode
- Bash/zsh起動時のruntime hook（state/artifact検証成功時のみ出力）
- 専用環境での対話shell（`pixi-eden shell`）と単発コマンド実行（`pixi-eden run`）
- バイナリ埋め込みテンプレートによるプロジェクト連携生成（`direnv`、`devcontainer`、`dockerfile`）
- 検証済みPixi GlobalコマンドおよびDocker CLIプラグインの公開・解除（`expose` / `unexpose`）
- 読み取り専用診断（`status`、`version`）およびNFS共有リリース整理（`prune`）
- 所有境界・ハッシュ・lease検証とquarantineによる安全な`uninstall`

### 対象外

- macOSおよびWindows（OS境界のみ分離し、初回対応範囲に含めない）
- システム全体へのPixiや開発ツールの導入
- Bash/zsh以外のshell hook
- 既存のPixi、`PIXI_HOME`、Pixi Global環境、shell設定、旧Bash版（`pixied`）資源の自動変更・削除
- home全体、credential、`.config`全体、Pixi cache、machine-local payload、短時間lock、実行中leaseの共有
- `pixi-eden status`のJSON出力およびcondaパッケージ配布（初回スコープ外）

## 成功定義と指標

以下は、実行時の利用統計ではなく、要件を満たしたかを確認するための目標指標とする。

- 対応するx86_64 Linux環境で、非特権ユーザーの権限だけで専用runtimeをインストールして利用できる。
- Bashまたはzsh hookの評価後、専用の`HOME`、`PIXI_HOME`、`PIXI_CACHE_DIR`、`PIXI_NO_PATH_UPDATE=1`、`PATH`が有効になり、既存Pixi環境を参照しない。
- `pixi-eden run <command...>`をTTYの有無にかかわらず引数配列のまま実行でき、終了status（signal終了は`128 + signal`）を呼び出し元へ返す。
- NFS modeのdotfiles管理は`eden-home`と`chezmoi`へ委譲し、account homeに存在する8つのshell設定ファイルだけを初回シードし、永続stateとキャッシュはmachine-local home配下に限定する。`shell` / `run`は`eden-home apply --result-file`の結果に基づき、conflictは警告継続、安全性異常や`chezmoi`異常終了は起動停止とする。
- `pixi-eden generate direnv`で、direnvネイティブの`layout pixi`を使う`.envrc`を生成できる。未管理の既存`.envrc`は変更せず保護し、管理済み`.envrc`のmanaged blockのみidempotentに更新する。`generate direnv --force`はusage error（終了コード2）とする。`pixi.toml` / `pyproject.toml`および`pixi.lock`の更新時は手動の`direnv allow`を要求する。
- `pixi-eden generate devcontainer`および`dockerfile`で、バイナリ埋め込みテンプレートから再現可能なコンテナ定義とルート`.dockerignore`を生成できる。既存ファイルに変更がある場合は既定でエラー停止し、`--force`で一世代`.bak`バックアップを作成し、既存`.bak`衝突時は上書きせず停止する。
- `pixi-eden expose`はNFS modeで共有account home・symlink経由・NFSファイルシステム上の宛先を拒否し、host-localな代替先を案内する。`unexpose`は管理済みかつ未変更のexposureだけを削除し、Pixiパッケージは削除しない。
- `pixi-eden uninstall`はstate・path・owner・hash・generation・leaseを検証し、所有資源だけをquarantine経由で削除する。NFSでは他ホストのvalidなpeer stateが存在する限り共有資源を保持し、最後のvalidホストだけが共有リリースを整理する。

## 再現範囲

machine間で共有または再現されるのは、PixiEdenの共有リリース・registry・stable dispatcher、固定外部ツールversion、プロジェクトの`pixi.toml` / `pyproject.toml`・`pixi.lock`、生成した連携ファイル、および`eden-home`の`$XDG_DATA_HOME/eden-home/source`である。machine-local payload、専用`PIXI_HOME`、キャッシュ、`chezmoi`永続stateとキャッシュ、実行中leaseは各machineのlocal領域へ分離する。

## 動作モードと権限

| home mode | 専用runtime | eden-home | 必要な条件・権限 |
| --- | --- | --- | --- |
| `local` | 通常home上の専用領域で利用 | 不要 | 昇格権限不要。 |
| `nfs` | machine-local homeと専用`PIXI_HOME`で利用 | `shell` / `run`で必須（`install`時は未導入でもpartial install可） | machine-local homeの作成・書込み権限と`chezmoi` v2.75.0が必要。昇格権限不要。 |

## アクティブruntime内の管理操作（受入条件）

専用環境を有効化したshell（`PIXI_EDEN_ACTIVE_RUNTIME=1`かつ`PIXI_EDEN_STATE_FILE`が設定された状態）からの管理操作では次を満たす。

- AC-1: `PIXI_EDEN_STATE_FILE`が指す検証済みstate fileをidentityのsource of truthとし、`$HOME`（NFSではlocal homeへ切替済み）から再計算しない。
- AC-2: アクティブruntime内からの破壊的管理操作（`uninstall`および`install --reinstall-mode initialize`）は拒否し、`--force-stale-lease`でも回避できない。
- AC-3: 読み取り専用操作（`status`、`version`）はアクティブruntime内でも`PIXI_EDEN_STATE_FILE`経由で検証済みstateを正しく参照できる。

## トレーサビリティ

目的とスコープは[ユースケース（UC）](use-cases.ja.md)でシステム境界と主要フローに分解する。各UCの価値と検証条件は[ユーザーストーリーと受入条件（US/AC）](user-stories.ja.md)で管理し、選択理由と不採用案は[意思決定記録（ADR）](adr.ja.md)から参照する。
