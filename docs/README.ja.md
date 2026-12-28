# PixiEden開発ドキュメント

開発者向けの入口である。要件と設計の文書は、責任範囲を分けた次の4階層で管理する。

```text
PRD（目的・背景）
  -> UC（システム境界・全体フロー）
    -> US/AC（価値の縦切り・検証条件）
      <-> ADR（採用理由・不採用案）
```

| 層 | 文書 | 責任範囲 |
| --- | --- | --- |
| PRD | [prd.ja.md](prd.ja.md) | 目的、背景、対象利用者、スコープ、成功定義 |
| UC | [use-cases.ja.md](use-cases.ja.md) | アクター、システム境界、主要ゴール、通常フロー |
| US/AC | [user-stories.ja.md](user-stories.ja.md) | ユーザー価値、UCとの紐付け、受入条件 |
| ADR | [adr.ja.md](adr.ja.md) | 意思決定の理由、代替案、不採用理由、トレードオフ |
| 運用 | [operations.md](operations.md) | 導入、更新、修復、削除、リリース前の検証 |

## 読み方

1. プロダクトの目的と対象範囲は[PRD](prd.ja.md)から確認する。
2. システムが誰に何を提供するかは[UC](use-cases.ja.md)で確認する。
3. 各UCをどの価値として実装・検証するかは[US/AC](user-stories.ja.md)で確認する。
4. なぜその方式を選び、何を不採用にしたかは[ADR](adr.ja.md)で確認する。

## IDルール

- `UC-xx`: ユースケースの識別子
- `US-xxx`: ユーザーストーリーと受入条件の識別子
- `ADR-xxx`: 意思決定記録の識別子

USは必ず関連UCのIDを持ち、設計判断が関係する場合は関連ADRのIDを持つ。受入条件の実装上の正はRustテストコードおよび検証スクリプトとし、この文書は要求から検証への追跡に使う。

## 実装の正とワークスペース構成

CLIパーサー、state形式、所有境界、lock、lease、atomic操作、失敗契約は`crates/`配下のCargo Workspace実装とテストを正とする。HELP文言は`clap`のパーサー定義を唯一のソースとして生成する。

| パス | 責務 |
| --- | --- |
| `crates/eden-core` | 共通エラー種別、安全FS検証（`safe_fs`）、単一・複数ファイルのatomic書込み（`atomic`）、version付きstate（`state`）、短時間lock（`lock`）、process識別（`process`）、lease（`lease`） |
| `crates/pixi-eden` | `pixi-eden` CLI本体: install/reinstall、uninstall、runtime（`run`・`shell`・`hook`）、プロジェクト連携生成（`generate`）、コマンド・Dockerプラグイン公開（`expose`・`unexpose`）、NFS共有リリース管理（`nfs`）、読み取り専用診断（`status`・`version`） |
| `crates/eden-home` | 独立した`eden-home` CLI本体: local home検証、8ファイルシード`init`、`chezmoi`プロセス境界、`--result-file`付き`apply`、読み取り専用`status` |
| `crates/eden-test-support` | 隔離された一時HOME・XDG・PATH・fake commandテスト基盤 |
| `install.sh` | 公開リリースインストーラー（SHA-256を検証し、2つのバイナリを両方とも導入・更新するか、何も変えない） |
| `scripts/` | パッケージング（`package-release.sh`）、タグ付け（`tag-release.sh`）、外部依存バージョン確認（`check-dependency-versions.sh`）、検証ゲート群（`verify-*.sh`） |

`eden-home`はPixiや`pixi-eden`に一切依存しない。`pixi-eden`から`eden-home`への連携はCLI子プロセスと`--result-file`のみで行う。

## 開発チェック

開発中は高速検証ゲートを実行する。

```bash
bash scripts/verify-release-gate.sh --mode fast
```

このゲートは次の項目を実行する。

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace < /dev/null
bash -n install.sh scripts/*.sh
shellcheck -x install.sh scripts/*.sh
shfmt -d -i 4 install.sh scripts/*.sh
bash scripts/package-release.sh
```

CIはCLI契約、導入から削除までの一連の動作、故障注入を加えたフルゲートを実行する。zsh、python3、ネットワーク接続が必要である。

```bash
bash scripts/verify-release-gate.sh --mode full
```

## NFSアーキテクチャと所有境界

- 共有account home側: `machines/<machine-id>/state.json`、`machines/<machine-id>/leases/`、`releases/<version>-<sha256>/`、`current.json`、および共有launcher（`~/.local/bin/pixi-eden`）のみを置く。launcherは自ホストのlocal payloadを実行する。
- host-local側: local payload（`bin/pixi-eden`）、`runtime.json`、専用`PIXI_HOME`、キャッシュ、および`eden-home`の`init.json` / `chezmoi`永続state / キャッシュを置く。
- peer stateの検査（`prune`や`uninstall`時）は`eden_core::state::load_peer`で行い、他ホストのlocal pathを自ホスト上でstatしない。
- NFSv4.1で`renameat2(..., RENAME_NOREPLACE)`が`EINVAL`を返す環境では、`eden-core::atomic`が`linkat` + inode再検証 + `unlinkat`へ自動フォールバックする。
- `expose`はNFSモードで`account_home`配下・symlink経由・NFSファイルシステム上の宛先を拒否し、host-localな代替先を案内する。
- `eden-home apply`は`--result-file`へ`applied` / `conflict` / `safety-failure` / `external-failure`をatomicに記録し、`pixi-eden`はその結果ファイルのみでdegraded継続か起動停止かを判定する。

## 固定する外部依存バージョン

リリース候補作成前に、最新安定版との差分を読み取り専用で確認する（自動上書きはしない）。

```bash
bash scripts/check-dependency-versions.sh
```

- Pixi: `0.87.0`
- direnv: `2.38.2`
- chezmoi: `v2.75.0`

## リリース手順

1. `Cargo.toml`の`[workspace.package].version`を更新し、`Cargo.lock`とともにコミットする。
2. [operations.md](operations.md#verification-before-a-release)の手順で、そのコミットをWSL2で検証する。`main`へのマージなどでSHAが変わっても、ファイルの内容が同じなら再検証は不要である。NFSv4.1の2クライアントでの検証はrelease workflowが行う。
3. 必要なら`bash scripts/tag-release.sh --push`でタグを作る。作らない場合はrelease workflowが作成する。
4. WSL2で検証したコミットの完全なSHAを指定し、`publish_release`を有効にして`.github/workflows/release.yml`を実行する。検証を通過した成果物をそのまま公開し、公開済みのリリースは置き換えない。
