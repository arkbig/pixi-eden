# PixiEden

| Language | [English](./README.md) ｜ **日本語** |
| --- | --- |

PixiEdenは、x86_64 Linux、WSL2、およびNFS共有ホームの非特権サーバー向けにRustで実装された[Pixi](https://github.com/prefix-dev/pixi/)開発runtime管理ツールです。

役割を分離した2つの実行ファイルを提供します。

- `pixi-eden`（`pixi eden`としても呼び出し可能）: 既存のPixi環境へ触れずに専用Pixi runtimeを構築・管理し、プロジェクト連携（`direnv`、`devcontainer`、`dockerfile`）の生成、検証済みPixi Globalコマンドの公開、NFS共有リリースの管理を行います。
- `eden-home`: NFSホスト上のマシンローカルなホームディレクトリを管理し、dotfiles管理を`chezmoi`へ委譲しつつ、永続stateとキャッシュをNFS外へ隔離します。

初回対応環境: x86_64 Ubuntu 24.04 LTS、WSL2 Ubuntu 24.04、NFSv4.1。

## 主な機能

- 既存の`PIXI_HOME`やPixi Global環境から分離された専用Pixi runtime
  + 対話Bashシェル（`pixi-eden shell`）および単発コマンド実行（`pixi-eden run <command...>`）
  + Bash / zsh 起動フック（`pixi-eden hook bash|zsh`）
  + 読み取り専用診断（`pixi-eden status`、`pixi-eden version`）
- 非特権ユーザー向けNFS共有ホーム対応
  + host-localなpayload、`PIXI_HOME`、キャッシュを共有アカウントregistryから分離し、machine別lease registryはpeer操作保護のため共有
  + immutableな共有リリース、atomicな`current`切替、host-localのdrift通知
  + `eden-home` + `chezmoi`によるdotfiles管理
- バイナリ埋め込みテンプレートによるプロジェクト連携生成
  + direnvネイティブの`layout pixi`連携（`pixi-eden generate direnv`）
  + マルチステージ`Dockerfile`と`.dockerignore`（`pixi-eden generate dockerfile`）
  + DevContainer定義一式（`pixi-eden generate devcontainer`）
- 安全なコマンド公開
  + 汎用symlink公開およびDocker CLIプラグイン公開（`pixi-eden expose` / `pixi-eden unexpose`）
- 所有境界・ハッシュ・lease検証とquarantineによる安全な`uninstall`

## クイックスタート

### GitHub Releaseからインストールする

```bash
curl -fsSL https://raw.githubusercontent.com/arkbig/pixied/main/install.sh | bash
```

`install.sh`は`x86_64-unknown-linux-gnu`向けの`pixi-eden`と`eden-home`を取得し、SHA-256チェックサムを検証したうえで`${XDG_BIN_HOME:-$HOME/.local/bin}`へatomicに配置します。チェックサムは転送破損の検出であり、暗号学的署名ではありません。

### ソースからビルドしてインストールする

```bash
bash scripts/package-release.sh
PIXI_EDEN_RELEASE_BASE="file://$PWD/dist" bash ./install.sh
```

### 専用runtimeを導入する（ローカル / WSL2）

```bash
pixi-eden install
pixi-eden status
pixi-eden run pixi --version
```

ローカルモードでは`eden-home`は不要です。

### シェル起動フックを設定する（任意）

PixiEdenはシェル設定ファイルを自動編集しません。必要に応じて`~/.bashrc`（zshは`~/.zshrc`で`hook zsh`）へ手動追加してください。

```bash
if [ -x "${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" ]; then
    eval "$("${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" hook bash)"
fi
```

専用runtimeでは管理binディレクトリがaccount側およびlocal側の`~/.local/bin`より優先されます。hook評価後に`$HOME/.local/bin`をPATH先頭へ追加する記述がある場合は、`PIXI_EDEN_ACTIVE_RUNTIME`でガードしてください。

```bash
if [ -z "${PIXI_EDEN_ACTIVE_RUNTIME:-}" ] && [ -d "$HOME/.local/bin" ]; then
    PATH="$HOME/.local/bin:$PATH"
fi
```

## NFS共有ホームモード

`$HOME`がNFS上にあるホストでは、非対話インストールの前にマシンローカルなファイルシステム上へ所有ディレクトリを作成してください。

```bash
mkdir -p "/scratch/$USER"
pixi-eden install --home-mode nfs --local-home "/scratch/$USER"
```

続いて`eden-home`を初期化します（`PATH`に`chezmoi` v2.75.0が必要です）。

```bash
eden-home init --local-home "/scratch/$USER"
eden-home status --local-home "/scratch/$USER"
```

- `eden-home init`はaccount homeに存在する8つのシェル設定ファイル（`.bashrc`、`.bash_profile`、`.profile`、`.bash_logout`、`.zshrc`、`.zprofile`、`.zlogin`、`.zlogout`）だけを`$XDG_DATA_HOME/eden-home/source`へシードし、`init.json`、`chezmoi`永続state、キャッシュはすべてマシンローカルホーム配下へ配置します。
- `pixi-eden shell`および`pixi-eden run`は起動時に`eden-home apply`を一度実行します。dotfiles競合時は警告を出して前回適用済み状態で継続し、安全性エラーや`chezmoi`異常終了時は起動を停止します。
- `pixi-eden hook`および`pixi-eden install`は`eden-home apply`を実行しません。

### 複数NFSホストでのリリース運用

1. ホストAでインストールを実行すると、`~/.local/state/pixi-eden-nfs`へ検証済みimmutableリリースがpublishされ、`current.json`と共有dispatcher（`~/.local/bin/pixi-eden`）およびホストAのlocal payloadが作成されます。
2. ホストBでは自身のlocal homeを作成し、`pixi-eden install --home-mode nfs --local-home /local-b/$USER`を実行します。共有リリースを再利用するため、PixiEden本体の再ダウンロードは発生しません。
3. 新しい共有リリースがpublishされると、`pixi-eden version`と`pixi-eden status`がdriftを表示します。`pixi-eden shell` / `run`は標準エラーへ一度警告しつつ、自動更新せず検証済みlocal payloadで継続します。
4. 各ホストを更新したいタイミングで`pixi-eden install --home-mode nfs --local-home <path> --reinstall-mode initialize --confirm-initialize`を実行します。
5. 不要になった旧共有リリースは`pixi-eden prune --keep 1 --yes`で整理します（`current`、保持数、live peer leaseは常に保護されます）。

## コマンド一覧

正確なオプションと使い方は`pixi-eden help`、`pixi-eden <command> --help`、`eden-home help`を参照してください。

| コマンド | 目的 |
| --- | --- |
| `pixi-eden install` | 専用Pixi（`0.87.0`）とdirenv（`2.38.2`）runtimeの導入・再構築 |
| `pixi-eden uninstall` | 検証済み管理資源をquarantine経由で安全に削除 |
| `pixi-eden shell` | 専用runtimeで対話Bashを開始（サブコマンド省略時の既定） |
| `pixi-eden run <cmd...>` | シェル再解釈なしで専用runtime上のコマンドを一度実行 |
| `pixi-eden hook bash\|zsh` | state・artifact検証後にシェル有効化コードを出力 |
| `pixi-eden generate direnv\|devcontainer\|dockerfile` | プロジェクト連携ファイルを生成 |
| `pixi-eden expose` / `unexpose` | 検証済みPixi Globalコマンド・Docker CLIプラグインの公開と解除 |
| `pixi-eden status` / `version` | 読み取り専用診断とCLI / shared / localバージョン表示 |
| `pixi-eden prune` | 未使用のNFS共有リリースを整理（NFSモード専用） |
| `eden-home init\|apply\|status\|version\|help` | `chezmoi`経由のマシンローカルホーム管理 |

## 移行と復旧

旧Bashプロトタイプ（`pixied`）を利用していた環境からの切替・復旧・ロールバック手順は[docs/rust-migration.md](docs/rust-migration.md)を参照してください。

## 開発者向け情報

設計・アーキテクチャ・テスト手順は[docs/README.ja.md](docs/README.ja.md)（[English](docs/README.md)）を参照してください。

```bash
bash scripts/verify-release-gate.sh --mode fast
```
