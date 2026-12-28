#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly PIXI_EDEN_CLI="$ROOT/dist/pixi-eden-$TARGET"
readonly EDEN_HOME_CLI="$ROOT/dist/eden-home-$TARGET"
readonly CHEZMOI_URL='https://github.com/twpayne/chezmoi/releases/download/v2.75.0/chezmoi-linux-amd64'
readonly CHEZMOI_SHA256=939c4014ba174d7cc8af9080d6f140746454775605fab551badf2877fc09e98a
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-real-tools.XXXXXX")
readonly WORK_ROOT
readonly ACCOUNT_HOME="$WORK_ROOT/home"
readonly PROJECT="$WORK_ROOT/project"
readonly IMAGE="pixi-eden-real-tools:$$"
# Names the DevContainer workspace and its Compose project, so that cleanup finds what they create.
readonly DEVCONTAINER_NAME="pixi-eden-real-tools-$$"
readonly DEVCONTAINERS_CLI='@devcontainers/cli@0.93.0'

# @description Remove the temporary workspace and every Docker object of the checks.
# @exitcode 0 Always.
real_tools_cleanup() {
    local label="label=com.docker.compose.project=$DEVCONTAINER_NAME"
    docker ps -aq --filter "$label" | xargs -r docker rm -f -v >/dev/null 2>&1 || true
    docker volume ls -q --filter "$label" | xargs -r docker volume rm -f >/dev/null 2>&1 || true
    docker network ls -q --filter "$label" | xargs -r docker network rm >/dev/null 2>&1 || true
    # The CLI names a second image after the workspace, to give its user the UID of the caller.
    docker images -q --filter "reference=$DEVCONTAINER_NAME-app" \
        --filter "reference=vsc-$DEVCONTAINER_NAME-*" |
        xargs -r docker image rm -f >/dev/null 2>&1 || true
    docker image rm -f "$IMAGE" >/dev/null 2>&1 || true
    rm -rf -- "$WORK_ROOT"
}
trap real_tools_cleanup EXIT

# @description Print a failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
real_tools_fail() {
    printf '[real-tools] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Run a command with only the isolated home in its environment.
# @arg $@ string The command.
# @exitcode * The status of the command.
real_tools_run() {
    env -i \
        HOME="$ACCOUNT_HOME" \
        TERM=dumb \
        PATH="$ACCOUNT_HOME/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
        "$@"
}

# @description Type a command into `pixi-eden shell` on a real terminal and check its result.
# @exitcode 0 When the shell runs the managed Pixi and returns the shell's status.
# @exitcode 1 Otherwise.
real_tools_check_shell() {
    real_tools_run python3 - <<'PY' || real_tools_fail 'pixi-eden shell did not work on a terminal'
import os, pty, select, sys, time

pid, terminal = pty.fork()
if pid == 0:
    os.execvp("pixi-eden", ["pixi-eden", "shell"])
# The terminal echoes the input, so only the expanded text proves that it was executed.
os.write(terminal, b'echo "result-$((40 + 2)) $(command -v pixi)"; exit 7\n')
output = b""
deadline = time.monotonic() + 60
while time.monotonic() < deadline and select.select([terminal], [], [], 60)[0]:
    try:
        output += os.read(terminal, 4096)
    except OSError:
        break
status = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
expected = f"result-42 {os.environ['HOME']}/.local/share/pixi-eden/pixi/bin/pixi"
if status != 7 or expected.encode() not in output:
    sys.exit(f"status={status} output={output!r}")
PY
    printf '[real-tools] PASS pixi-eden shell on a terminal\n'
}

# @description Run `eden-home` for an isolated account home with the downloaded chezmoi.
# @arg $@ string The `eden-home` arguments.
# @exitcode * The status of `eden-home`.
real_tools_eden_home() {
    env -i \
        HOME="$WORK_ROOT/dotfiles-home" \
        TERM=dumb \
        PATH="$WORK_ROOT/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
        "$EDEN_HOME_CLI" "$@" </dev/null
}

# @description Write a source script that records each of its runs in the local home.
# @arg $1 string The source path of the script.
# @arg $2 string The name of the record.
# @arg $3 string The revision that distinguishes the script contents.
real_tools_write_script() {
    printf '#!/bin/sh\n# revision %s\necho run >>"$HOME/%s"\n' "$3" "$2" >"$1"
}

# @description Apply the source and check how often each kind of script has run in total.
# @arg $1 number The expected runs of the `run_` script.
# @arg $2 number The expected runs of the `run_once_` script.
# @arg $3 number The expected runs of the `run_onchange_` script.
# @exitcode 0 When the apply succeeds and the counts match.
# @exitcode 1 Otherwise.
real_tools_check_apply() {
    local local_home="$WORK_ROOT/dotfiles-local" name actual
    real_tools_eden_home apply --local-home "$local_home" >/dev/null ||
        real_tools_fail "eden-home apply failed while expecting script runs $*"
    for name in always once onchange; do
        actual=$(wc -l <"$local_home/$name")
        [ "$actual" -eq "$1" ] ||
            real_tools_fail "the $name script ran $actual times instead of $1"
        shift
    done
}

# @description Apply scripts and a conflicting file with the real chezmoi.
#
# Fake commands cannot show how chezmoi treats scripts that it has run before.
# @exitcode 0 When every apply runs the expected scripts and keeps unmanaged files.
# @exitcode 1 Otherwise.
real_tools_check_dotfiles() {
    local local_home="$WORK_ROOT/dotfiles-local"
    local source="$WORK_ROOT/dotfiles-home/.local/share/eden-home/source"
    mkdir -p "$WORK_ROOT/bin" "$WORK_ROOT/dotfiles-home"
    mkdir -m 0700 "$local_home"
    curl -fsSL --retry 3 -o "$WORK_ROOT/bin/chezmoi" "$CHEZMOI_URL" ||
        real_tools_fail 'could not download chezmoi'
    printf '%s  %s\n' "$CHEZMOI_SHA256" "$WORK_ROOT/bin/chezmoi" | sha256sum -c --quiet - ||
        real_tools_fail 'the downloaded chezmoi has an unexpected checksum'
    chmod 0755 "$WORK_ROOT/bin/chezmoi"

    real_tools_eden_home init --local-home "$local_home" >/dev/null ||
        real_tools_fail 'eden-home init failed'
    real_tools_write_script "$source/run_always.sh" always 1
    real_tools_write_script "$source/run_once_once.sh" once 1
    real_tools_write_script "$source/run_onchange_onchange.sh" onchange 1
    real_tools_check_apply 1 1 1
    real_tools_check_apply 2 1 1
    # People clear this directory, and chezmoi must work without its former contents.
    rm -rf -- "$local_home/.cache"
    real_tools_check_apply 3 1 1
    real_tools_write_script "$source/run_once_once.sh" once 2
    real_tools_write_script "$source/run_onchange_onchange.sh" onchange 2
    real_tools_check_apply 4 2 2
    real_tools_check_apply 5 2 2

    printf 'mine\n' >"$local_home/.unmanaged"
    printf 'source\n' >"$source/dot_unmanaged"
    if real_tools_eden_home apply --local-home "$local_home" >/dev/null 2>&1; then
        real_tools_fail 'eden-home apply succeeded over an unmanaged file'
    fi
    [ "$(cat "$local_home/.unmanaged")" = mine ] ||
        real_tools_fail 'eden-home apply changed an unmanaged file'
    printf '[real-tools] PASS eden-home apply with chezmoi scripts\n'
}

# @description Enter and leave a project with the generated `.envrc` and the managed direnv.
#
# Pixi Global has the same tool as the project, so the tool that runs shows which environment is
# active. direnv acts before each prompt, so the check types into an interactive Bash.
# @exitcode 0 When the project tool wins inside the project and nothing remains after leaving it.
# @exitcode 1 Otherwise.
real_tools_check_direnv() {
    local project="$WORK_ROOT/activation" global="$ACCOUNT_HOME/.local/share/pixi-eden/pixi/bin"
    local outside inside expected output
    mkdir -p "$project"
    cat >"$project/pixi.toml" <<'TOML'
[workspace]
name = "activation"
channels = ["conda-forge"]
platforms = ["linux-64"]

[dependencies]
jq = "*"
TOML
    (
        cd "$project"
        real_tools_run pixi-eden run pixi lock </dev/null
        real_tools_run pixi-eden run pixi global install jq </dev/null
        real_tools_run pixi-eden generate direnv </dev/null
    ) >"$WORK_ROOT/direnv.log" 2>&1 || {
        cat "$WORK_ROOT/direnv.log" >&2
        real_tools_fail 'could not prepare the direnv project'
    }

    # The second `direnv allow` approves the manifest and the lock file for `layout pixi`.
    output=$(
        cd "$WORK_ROOT"
        real_tools_run env PATH="$global:$ACCOUNT_HOME/.local/bin:/usr/bin:/bin" \
            bash --noprofile --norc -i 2>"$WORK_ROOT/direnv.log" <<'BASH'
eval "$("$HOME/.local/share/pixi-eden/bin/direnv" hook bash)"
show() { printf '%s %s %s %s %s\n' "$1" "$(command -v jq)" "${CONDA_PREFIX-unset}" "${PIXI_EDEN_ACTIVE_RUNTIME-unset}" "$PATH"; }
original=$PATH
show before
cd activation
"$HOME/.local/share/pixi-eden/bin/direnv" allow >&2
"$HOME/.local/share/pixi-eden/bin/direnv" allow >&2
show inside | cut -d ' ' -f 1-4
cd ..
[ "$PATH" = "$original" ] && show after
exit 0
BASH
    ) || output="status=$? $output"
    outside="$global/jq unset unset $global:$ACCOUNT_HOME/.local/bin:/usr/bin:/bin"
    inside="$project/.pixi/envs/default/bin/jq $project/.pixi/envs/default 1"
    expected="before $outside"$'\n'"inside $inside"$'\n'"after $outside"
    [ "$output" = "$expected" ] || {
        cat "$WORK_ROOT/direnv.log" >&2
        real_tools_fail "unexpected direnv activation: $output"
    }
    printf '[real-tools] PASS generated direnv activation\n'
}

# @description Run the pinned DevContainers CLI on the host.
# @arg $@ string The CLI arguments.
# @exitcode * The status of the CLI.
real_tools_devcontainer() {
    COMPOSE_PROJECT_NAME="$DEVCONTAINER_NAME" TMPDIR="$WORK_ROOT" npm_config_cache="$WORK_ROOT/npm" \
        npx --yes "$DEVCONTAINERS_CLI" "$@" </dev/null
}

# @description Start the generated DevContainer of a fresh clone and use its project environment.
# @exitcode 0 When the container starts and its shell runs the project tool.
# @exitcode 1 Otherwise.
real_tools_check_devcontainer() {
    local workspace="$WORK_ROOT/$DEVCONTAINER_NAME" output
    command -v npx >/dev/null 2>&1 || real_tools_fail 'npx is required'
    mkdir -p "$workspace"
    cp "$WORK_ROOT/activation/pixi.toml" "$WORK_ROOT/activation/pixi.lock" "$workspace/"
    (cd "$workspace" && real_tools_run pixi-eden generate devcontainer >/dev/null)
    real_tools_devcontainer up --workspace-folder "$workspace" >"$WORK_ROOT/devcontainer.log" 2>&1 || {
        tail -n 100 "$WORK_ROOT/devcontainer.log" >&2
        real_tools_fail 'the generated DevContainer does not start'
    }
    # An interactive shell reads the hook that the post-create command registered.
    output=$(real_tools_devcontainer exec --workspace-folder "$workspace" \
        bash -ic 'command -v jq' 2>"$WORK_ROOT/devcontainer.log") || {
        tail -n 100 "$WORK_ROOT/devcontainer.log" >&2
        real_tools_fail 'the DevContainer shell does not find the project tool'
    }
    [ "$output" = /workspace/.pixi/envs/default/bin/jq ] ||
        real_tools_fail "the DevContainer shell runs the wrong tool: $output"
    [ -O "$workspace/.pixi" ] || real_tools_fail 'the DevContainer took .pixi away from the caller'
    printf '[real-tools] PASS generated DevContainer\n'
}

# @description Build the generated Dockerfile and run a project task in the image.
#
# The image is built both for the calling user and for another one, because `--user` may name a user
# that the image does not know.
# @exitcode 0 When the task runs as the calling user on the mounted project in both images.
# @exitcode 1 Otherwise.
real_tools_check_dockerfile() {
    local output app_uid
    mkdir -p "$PROJECT"
    cat >"$PROJECT/pixi.toml" <<'TOML'
[workspace]
name = "real-tools"
channels = ["conda-forge"]
platforms = ["linux-64"]

[dependencies]
jq = "*"

[tasks]
smoke = "jq -n '40 + 2' > result && cat result"
TOML
    (cd "$PROJECT" && real_tools_run pixi-eden generate dockerfile)
    for app_uid in "$(id -u)" "$(($(id -u) + 1))"; do
        docker build --quiet --build-arg APP_UID="$app_uid" -t "$IMAGE" "$PROJECT" >/dev/null ||
            real_tools_fail 'the generated Dockerfile does not build'
        output=$(docker run --rm --user "$(id -u):$(id -g)" -v "$PROJECT:/workspace" \
            "$IMAGE" pixi run smoke) ||
            real_tools_fail "the project task failed in the image built for UID $app_uid"
        [ "$output" = 42 ] || real_tools_fail "unexpected task output: $output"
        [ -O "$PROJECT/result" ] || real_tools_fail 'the task did not write as the calling user'
    done
    printf '[real-tools] PASS generated Dockerfile\n'
}

{ [ -x "$PIXI_EDEN_CLI" ] && [ -x "$EDEN_HOME_CLI" ]; } ||
    real_tools_fail 'dist is missing; run scripts/package-release.sh first'
mkdir -p "$ACCOUNT_HOME"
real_tools_check_dotfiles
real_tools_run "$PIXI_EDEN_CLI" install </dev/null >/dev/null
real_tools_check_shell
real_tools_check_direnv
real_tools_check_dockerfile
real_tools_check_devcontainer
printf '[real-tools] ALL REAL TOOL CHECKS PASSED\n'
