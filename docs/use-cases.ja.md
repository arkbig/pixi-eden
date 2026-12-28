# ユースケース（UC）

この文書は、PixiEden（`pixi-eden`および`eden-home`）のシステム境界、アクター、主要ゴール、通常利用時のフローを定義する。背景と成功定義は[PRD](prd.ja.md)、価値と検証条件は[US/AC](user-stories.ja.md)、設計判断は[ADR](adr.ja.md)を参照する。

## システム境界

```mermaid
flowchart LR
    user((利用者))
    shell((Bash/zshシェル))

    subgraph pixieden["PixiEden (pixi-eden + eden-home)"]
        uc01(["UC-01 環境をインストールする"])
        uc02(["UC-02 Bash/zsh hookを設定する"])
        uc03(["UC-03 起動時に専用環境を有効化する"])
        uc04(["UC-04 専用環境でcommandを実行する"])
        uc05(["UC-05 対話shellを開始する"])
        uc06(["UC-06 NFSホームとeden-homeで開発する"])
        uc07(["UC-07 環境をアンインストールする"])
        uc08(["UC-08 プロジェクト連携を生成する"])
        uc09(["UC-09 Pixi Globalコマンドを公開・解除する"])
        uc10(["UC-10 状態診断とNFS共有リリース管理を行う"])
    end

    user --> uc01
    user --> uc02
    user --> uc04
    user --> uc05
    user --> uc06
    user --> uc07
    user --> uc08
    user --> uc09
    user --> uc10
    shell --> uc03

    uc06 -.->|"NFS mode"| uc04
    uc06 -.->|"NFS mode"| uc05
```

## 主要ユースケース

| ID | ゴール | 主アクター | 代表的な操作 | 関連US |
| --- | --- | --- | --- | --- |
| UC-01 | 専用runtimeを準備する | 利用者 | `install.sh`、`pixi-eden install` | [US-101](user-stories.ja.md#us-101) |
| UC-02 | Bash/zsh起動時のhookを設定する | 利用者 | `pixi-eden hook bash` / `hook zsh` | [US-102](user-stories.ja.md#us-102) |
| UC-03 | 起動時に専用環境を有効化する | Bash/zshシェル | shell起動時にhook出力を評価 | [US-103](user-stories.ja.md#us-103) |
| UC-04 | 専用環境でcommandを実行する | 利用者 | `pixi-eden run <command...>` | [US-104](user-stories.ja.md#us-104) |
| UC-05 | 対話shellを開始する | 利用者 | `pixi-eden shell`（または引数なし） | [US-105](user-stories.ja.md#us-105) |
| UC-06 | NFSホームと`eden-home`で開発する | 利用者 | `pixi-eden install --home-mode nfs --local-home ...`、`eden-home init` | [US-106](user-stories.ja.md#us-106) |
| UC-07 | 管理資源を安全にアンインストールする | 利用者 | `pixi-eden uninstall` | [US-107](user-stories.ja.md#us-107) |
| UC-08 | プロジェクト連携ファイルを生成する | 利用者 | `pixi-eden generate direnv\|devcontainer\|dockerfile` | [US-108](user-stories.ja.md#us-108) |
| UC-09 | Pixi Globalコマンドを公開・解除する | 利用者 | `pixi-eden expose` / `pixi-eden unexpose` | [US-109](user-stories.ja.md#us-109) |
| UC-10 | 状態診断とNFS共有リリース管理を行う | 利用者 | `pixi-eden status`、`pixi-eden version`、`pixi-eden prune` | [US-110](user-stories.ja.md#us-110) |

## 通常フロー

### UC-01

環境をインストールする。

1. 利用者が`install.sh`でSHA-256検証済みの`pixi-eden`と`eden-home`を配置する。
2. 利用者が`pixi-eden install`を実行する。
3. PixiEdenが専用Pixi（`0.87.0`）とdirenv（`2.38.2`）をSHA-256検証付きで導入し、runtime artifactとversion付き`state.json`をatomic transactionで確定する。
4. 更新時は、利用者が`install.sh`を再実行した後に`pixi-eden install --reinstall-mode merge`を実行する。それまでは従来のpayloadで動作を続ける。
5. 管理ファイルが変更または削除された場合は、`pixi-eden install --reinstall-mode initialize`で修復する。

### UC-02

Bash/zsh起動時のhookを設定する。

1. 利用者が`pixi-eden hook bash`または`pixi-eden hook zsh`を実行する。
2. PixiEdenがstateと全artifactを検証し、成功時のみ環境変数exportと対話時direnv hook評価コードをstdoutへ出力する。
3. 利用者が自身の`~/.bashrc`または`~/.zshrc`へ明示的に追加する。

### UC-03

起動時に専用環境を有効化する。

1. シェルがhook出力を評価する。
2. `HOME`、`PIXI_HOME`、`PIXI_CACHE_DIR`、`PIXI_NO_PATH_UPDATE=1`、`PATH`、`PIXI_EDEN_ACTIVE_RUNTIME=1`、`PIXI_EDEN_STATE_FILE`が設定される。
3. 対話シェルかつ`direnv`が利用可能な場合、`direnv hook bash|zsh`が評価される。
4. 評価したシェルが終了するまで、runtimeを使用中とするleaseを保持する。
5. state検証に失敗した場合はstdoutへ何も出さず非0終了する。評価時にleaseを取得できない場合は警告だけを出す。どちらも親シェルを部分変更しない。

### UC-04

専用環境でcommandを実行する。

1. 利用者が`pixi-eden run <command...>`を実行する。
2. NFS modeでは`eden-home apply --result-file`を一度実行し、結果ファイルで継続可否を判定する。
3. runtime leaseを登録したうえで、引数をシェル再解釈せず直接実行し、終了status（signal終了は`128 + signal`）を返してleaseを解放する。

### UC-05

対話shellを開始する。

1. 利用者がTTY上で`pixi-eden shell`（または引数なし`pixi-eden`）を実行する。
2. TTY不在または既にアクティブruntime（`PIXI_EDEN_ACTIVE_RUNTIME=1`）の場合はネストを拒否する。
3. NFS modeの`eden-home apply`とlease登録後に、専用環境で対話Bashを起動する。

### UC-06

NFSホームと`eden-home`で開発する。

1. 利用者がmachine-localディレクトリを事前作成し、`pixi-eden install --home-mode nfs --local-home <PATH>`を実行する。
2. PixiEdenがhost-local payload・`PIXI_HOME`・キャッシュをlocal home側へ、machine state・shared immutable release・`current.json`・共有launcherをaccount home側へ分離配置する。
3. 利用者が`eden-home init --local-home <PATH>`を実行し、account homeの既存シェル設定8ファイルを`$XDG_DATA_HOME/eden-home/source`へ初回シードする。`init.json`、`chezmoi`永続state、キャッシュはlocal home配下に置く。
4. `pixi-eden shell` / `run`開始時に`eden-home apply`が実行され、dotfilesがlocal homeへ反映される。

### UC-07

環境をアンインストールする。

1. 利用者が`pixi-eden uninstall`を実行する（アクティブruntime内からは拒否）。
2. PixiEdenがstate・canonical path・owner・hash・generation・lease・Pixi Global exposureを検証する。
3. すべてのファイルを検証してから、削除対象をmanifestへ記録し、検証済みファイルだけを削除する。中断しても再実行で再開できる。Pixiが作ったpackageやcacheは残し、その場所を表示する。
4. NFS modeでは`load_peer`で他ホストのpeer stateを検証し、peerが残る場合は共有資源を保持し、最後のvalidホストだけが共有launcherと`pixi-eden-nfs`を整理する。

### UC-08

プロジェクト連携ファイルを生成する。

1. 利用者がPixiプロジェクト（`pixi.toml`優先、なければ`pyproject.toml`）で`pixi-eden generate <direnv|devcontainer|dockerfile>`を実行する。
2. `direnv`はnative `layout pixi`と`watch_file`を含む`.envrc`を生成し、未管理既存`.envrc`は変更せず保護する。`--force`はusage error（終了コード2）。
3. `devcontainer` / `dockerfile`はバイナリ埋め込みテンプレートから一括検証・atomic commitする。既存ファイル変更時はエラー停止、`--force`で一世代`.bak`作成、既存`.bak`衝突時は上書きせず停止する。

### UC-09

Pixi Globalコマンドを公開・解除する。

1. 利用者が`pixi-eden expose <cmd> --to <PATH>`または`--docker`を実行する。
2. PixiEdenが`pixi global list --json`で検証済み実行ファイルを解決し、NFS modeではaccount home・symlink経由・NFS上の宛先を拒否してhost-local代替先を案内する。
3. symlinkと所有権レコード（`.NAME.pixi-eden-exposure`）をatomicに作成する。
4. `pixi-eden unexpose <PATH>`は所有権・target hash・symlink先が未変更のexposureだけを削除し、Pixiパッケージは残す。

### UC-10

状態診断とNFS共有リリース管理を行う。

1. 利用者が`pixi-eden status`および`pixi-eden version`でstate健全性、artifactハッシュ、外部ツールversion、lease分類、shared/localリリースとdrift、および`eden-home`状態を読み取り専用で確認する。
2. 2台目のNFSホストは`pixi-eden install`で検証済みshared `current`を再利用してlocal payloadを構築する。
3. shared release更新後、未更新ホストは自動更新せずdrift警告付きで検証済みlocal payloadを継続利用し、明示的な`install`で更新する。
4. 利用者が`pixi-eden prune --keep N --yes`を実行すると、`current`、保持数、live peer leaseを保護したうえで未使用のimmutableリリースを削除する。
