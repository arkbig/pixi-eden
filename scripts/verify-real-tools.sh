#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly PIXI_EDEN_CLI="$ROOT/dist/pixi-eden-$TARGET"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-real-tools.XXXXXX")
readonly WORK_ROOT
readonly ACCOUNT_HOME="$WORK_ROOT/home"
readonly PROJECT="$WORK_ROOT/project"
readonly IMAGE="pixi-eden-real-tools:$$"

# @description Remove the temporary workspace and image.
# @exitcode 0 Always.
real_tools_cleanup() {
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

[ -x "$PIXI_EDEN_CLI" ] ||
    real_tools_fail 'dist is missing; run scripts/package-release.sh first'
mkdir -p "$ACCOUNT_HOME"
real_tools_run "$PIXI_EDEN_CLI" install </dev/null >/dev/null
real_tools_check_shell
real_tools_check_dockerfile
printf '[real-tools] ALL REAL TOOL CHECKS PASSED\n'
