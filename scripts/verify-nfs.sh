#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly DIST="$ROOT/dist"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-nfs.XXXXXX")
readonly WORK_ROOT
readonly IMAGE="pixi-eden-nfs:$$"
readonly NETWORK="pixi-eden-nfs-$$"
readonly SERVER="pixi-eden-nfs-server-$$"
readonly CLIENT="pixi-eden-nfs-client-$$"
readonly SYSTEM_PATH=/usr/sbin:/usr/bin:/sbin:/bin
readonly RELEASES=/account/.local/state/pixi-eden-nfs/releases
readonly OPERATION_LOCK=/account/.local/state/.pixi-eden-nfs-operation.lock
readonly SOURCE=/account/.local/share/eden-home/source
readonly NFS_INSTALL=(pixi-eden install --home-mode nfs --local-home /local)
readonly REPAIR=(--reinstall-mode initialize --confirm-initialize)
SERVER_IP=

# @description Run a system command as root in a client without touching the NFS mount.
# @arg $1 string The client, `a` or `b`.
# @arg $@ string The command.
# @exitcode * The status of the command.
nfs_root() {
    local client=$1
    shift
    # Docker looks the command up in PATH, which would block while the client is offline.
    timeout -k 1 30 docker exec -u 0 -e PATH="$SYSTEM_PATH" -w / "$CLIENT-$client" "$@"
}

# @description Remove the containers, network, image, and temporary workspace.
# @exitcode 0 Always.
nfs_cleanup() {
    local client
    # A client whose mount cannot reach the server would keep its processes unkillable.
    for client in a b; do
        nfs_online "$client" >/dev/null 2>&1 || true
        nfs_root "$client" umount -f -l /account >/dev/null 2>&1 || true
    done
    docker rm -f "$CLIENT-a" "$CLIENT-b" "$SERVER" >/dev/null 2>&1 || true
    docker network rm "$NETWORK" >/dev/null 2>&1 || true
    docker image rm "$IMAGE" >/dev/null 2>&1 || true
    rm -rf -- "$WORK_ROOT"
}
trap nfs_cleanup EXIT

# @description Print a failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
nfs_fail() {
    printf '[nfs] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Print the name of a verified step.
# @arg $1 string The step name.
# @stdout The step name.
# @exitcode 0 Always.
nfs_pass() {
    printf '[nfs] PASS %s\n' "$1"
}

# @description Run a command in a client as the user who owns the account home.
# @arg $1 string The client, `a` or `b`.
# @arg $@ string The command.
# @exitcode * The status of the command.
nfs_run() {
    local client=$1
    shift
    docker exec -u 1000 -w / "$CLIENT-$client" timeout -k 1 90 "$@" </dev/null
}

# @description Assert that a command succeeds in a client and prints a fixed string.
# @arg $1 string The client.
# @arg $2 string The expected string.
# @arg $@ string The command.
# @exitcode 0 When the command succeeds and prints the string.
# @exitcode 1 Otherwise.
nfs_expect() {
    local client=$1 expected=$2 output
    shift 2
    output=$(nfs_run "$client" "$@" 2>&1) || nfs_fail "'$*' failed on $client: $output"
    [[ $output = *"$expected"* ]] ||
        nfs_fail "'$*' on $client did not print '$expected': $output"
}

# @description Drop every packet between a client and the server.
# @arg $1 string The client.
# @exitcode 0 When the client is offline.
nfs_offline() {
    nfs_root "$1" sh -c "iptables -I OUTPUT -d $SERVER_IP -j DROP && iptables -I INPUT -s $SERVER_IP -j DROP"
}

# @description Undo nfs_offline.
# @arg $1 string The client.
# @exitcode 0 When the client is online.
nfs_online() {
    nfs_root "$1" iptables -F
}

# @description Print the names of the shared releases, one per line.
# @stdout The names, including hidden leftovers.
# @exitcode 0 When the releases can be listed.
nfs_releases() {
    nfs_run a ls -A "$RELEASES"
}

# @description Install the launcher of a release into the account home from client a.
# @arg $1 string The release directory below the workspace.
# @exitcode 0 When the installer succeeds.
nfs_install_launcher() {
    nfs_expect a 'Installed pixi-eden and eden-home' \
        env PIXI_EDEN_RELEASE_BASE="file:///releases/$1" bash /releases/install.sh
}

# @description Create releases that differ only in the version that they report.
# @exitcode 0 When every release is complete.
nfs_prepare_releases() {
    local version name number directory
    version=$("$DIST/pixi-eden-$TARGET" --version | cut -d ' ' -f 2)
    mkdir "$WORK_ROOT/releases"
    cp "$ROOT/install.sh" "$WORK_ROOT/releases/"
    for number in 0 1 2 3; do
        directory="$WORK_ROOT/releases/$number"
        cp -r -- "$DIST" "$directory"
        # A replacement of the same length keeps the executables intact.
        VERSIONS[number]="$((${version:0:1} + number))${version:1}"
        [ "${#VERSIONS[number]}" = "${#version}" ] ||
            nfs_fail "cannot derive later versions from $version"
        for name in pixi-eden eden-home; do
            LC_ALL=C sed -i "s/${version//./\\.}/${VERSIONS[number]}/g" "$directory/$name-$TARGET"
            (cd "$directory" && sha256sum "$name-$TARGET" >"$name-$TARGET.sha256")
        done
        [ "$("$directory/pixi-eden-$TARGET" --version)" = "pixi-eden ${VERSIONS[number]}" ] ||
            nfs_fail "could not prepare version ${VERSIONS[number]}"
    done
}

# @description Build the image that serves as NFS server and client.
# @exitcode 0 When the image is built.
nfs_build_image() {
    local chezmoi
    chezmoi=$(sed -n 's/^.*const EXPECTED_VERSION: &str = "\(.*\)";$/\1/p' \
        "$ROOT/crates/eden-home/src/chezmoi.rs")
    [ -n "$chezmoi" ] || nfs_fail 'the chezmoi version is missing in the sources'
    mkdir "$WORK_ROOT/image"
    cat >"$WORK_ROOT/image/ganesha.conf" <<'CONF'
NFS_CORE_PARAM { Protocols = 4; Enable_RQUOTA = false; }
NFSV4 { Graceless = true; Only_Numeric_Owners = true; Minor_Versions = 1; }
EXPORT {
    Export_Id = 1;
    Path = /export;
    Pseudo = /export;
    Protocols = 4;
    Access_Type = RW;
    Squash = No_Root_Squash;
    SecType = sys;
    FSAL { Name = VFS; }
}
CONF
    cat >"$WORK_ROOT/image/Dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates curl iptables nfs-common nfs-ganesha nfs-ganesha-vfs rpcbind && \
    rm -rf /var/lib/apt/lists/*
ARG CHEZMOI
RUN base="https://github.com/twpayne/chezmoi/releases/download/v$CHEZMOI" && \
    cd /tmp && \
    curl -fsSLO "$base/chezmoi-linux-amd64" && \
    curl -fsSL "$base/chezmoi_${CHEZMOI}_checksums.txt" | grep ' chezmoi-linux-amd64$' | sha256sum -c - && \
    install -m 0755 chezmoi-linux-amd64 /usr/local/bin/chezmoi && \
    rm chezmoi-linux-amd64
COPY ganesha.conf /etc/ganesha/ganesha.conf
DOCKERFILE
    docker build --quiet --build-arg CHEZMOI="$chezmoi" -t "$IMAGE" "$WORK_ROOT/image" >/dev/null ||
        nfs_fail 'the server and client image does not build'
}

# @description Start the NFSv4.1 server and mount one account home on both clients.
# @exitcode 0 When both clients can write to the account home.
# @exitcode 1 When the server does not start or cannot be mounted.
nfs_start() {
    local client
    docker network create "$NETWORK" >/dev/null
    docker run -d --name "$SERVER" --network "$NETWORK" --tmpfs /export:mode=755 \
        --cap-add SYS_ADMIN --cap-add DAC_READ_SEARCH --cap-add SYS_RESOURCE \
        "$IMAGE" sh -c 'mkdir -p /export/account /run/rpcbind /run/ganesha &&
            chown 1000:1000 /export/account && chmod 0700 /export/account && rpcbind -w &&
            exec ganesha.nfsd -F -L /dev/stdout -f /etc/ganesha/ganesha.conf' >/dev/null
    SERVER_IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$SERVER")
    # 0801 is the NFS port 2049; mounting before it listens would block.
    # shellcheck disable=SC2016 # The container expands it.
    docker exec "$SERVER" timeout 30 sh -c \
        'until grep -qi ":0801 " /proc/net/tcp /proc/net/tcp6; do sleep 0.2; done' ||
        nfs_fail "the NFS server does not start: $(docker logs "$SERVER" 2>&1 | tail -n 5)"
    for client in a b; do
        # Docker's AppArmor profile, where the host uses one, forbids mount.
        docker run -d --init --name "$CLIENT-$client" --hostname "host-$client" --network "$NETWORK" \
            --cap-add SYS_ADMIN --cap-add NET_ADMIN --security-opt apparmor=unconfined \
            --tmpfs /local:mode=700,uid=1000,gid=1000,exec \
            -v "$WORK_ROOT/releases:/releases:ro" \
            -e HOME=/account -e PIXI_EDEN_MACHINE_ID="host-$client" \
            -e PATH="/account/.local/bin:/usr/local/bin:$SYSTEM_PATH" \
            "$IMAGE" sleep 1800 >/dev/null
        nfs_root "$client" mkdir /account
        nfs_root "$client" mount -t nfs4 -o nfsvers=4.1,sec=sys,timeo=50,retrans=2 \
            "$SERVER_IP:/export/account" /account ||
            nfs_fail 'NFSv4.1 cannot be mounted; the kernel needs the nfs module'
        nfs_root "$client" grep -q ' /account nfs4 .*vers=4\.1' /proc/mounts ||
            nfs_fail "client $client does not use NFSv4.1"
    done
}

# @description Install both clients and check where files are placed.
# @exitcode 0 When both run and the account home holds only shared files.
nfs_check_install() {
    local client unexpected
    nfs_run a sh -c 'echo "# account" >/account/.bashrc'
    nfs_install_launcher 0
    nfs_check_shared_local_home
    for client in a b; do
        nfs_expect "$client" "Installed PixiEden ${VERSIONS[0]}" "${NFS_INSTALL[@]}"
        nfs_expect "$client" 'eden-home initialized' eden-home init --local-home /local
        nfs_expect "$client" 'pixi 0.' pixi-eden run pixi --version
    done
    [ "$(nfs_releases | wc -l)" = 1 ] || nfs_fail 'the clients do not share one release'
    unexpected=$(nfs_run a find /account -not -type d \
        -not -path '/account/.bashrc' \
        -not -path '/account/.local/bin/*' \
        -not -path '/account/.local/share/eden-home/source/*' \
        -not -path '/account/.local/state/pixi-eden-nfs/*')
    [ -z "$unexpected" ] || nfs_fail "unexpected files in the account home: $unexpected"
    nfs_expect a 'install --home-mode nfs --local-home PATH --reinstall-mode merge' \
        env PIXI_EDEN_RELEASE_BASE=file:///releases/0 bash /releases/install.sh
    nfs_pass 'two clients share one release and keep their own payload'
}

# @description Refuse a machine-local home that is itself on NFS.
# @exitcode 0 When both programs refuse it and leave it empty.
# @exitcode 1 Otherwise.
nfs_check_shared_local_home() {
    local program output
    nfs_run a mkdir -m 0700 /account/shared
    for program in 'eden-home init' 'pixi-eden install --home-mode nfs'; do
        # shellcheck disable=SC2086 # The words of the program are its arguments.
        if output=$(nfs_run a $program --local-home /account/shared 2>&1); then
            nfs_fail "'$program' accepted a local home on NFS: $output"
        fi
        [[ $output = *'not on a supported local filesystem: /account/shared'* ]] ||
            nfs_fail "'$program' did not name the filesystem of the local home: $output"
    done
    # This fails when anything was written.
    nfs_run a rmdir /account/shared || nfs_fail 'a refused local home was changed'
    nfs_pass 'a local home on NFS is refused'
}

# @description Assert that a file in a client has exactly the expected line.
# @arg $1 string The client.
# @arg $2 string The file.
# @arg $3 string The expected contents without the final newline.
# @exitcode 0 When the contents match.
# @exitcode 1 When the file is missing or differs.
nfs_expect_contents() {
    local client=$1 file=$2 expected=$3 output
    output=$(nfs_run "$client" cat "$file" 2>&1) ||
        nfs_fail "$file is missing on $client: $output"
    [ "$output" = "$expected" ] ||
        nfs_fail "$file on $client is '$output' instead of '$expected'"
}

# @description Apply edits of the shared source to the machine-local home of each client.
# @exitcode 0 When both local homes follow the source and unmanaged files survive.
# @exitcode 1 Otherwise.
nfs_check_dotfiles() {
    local client output
    # shellcheck disable=SC2016 # The client expands it.
    nfs_run a sh -c 'echo first >"$0/dot_eden-check"' "$SOURCE"
    nfs_expect a works pixi-eden run echo works
    nfs_expect b 'eden-home apply completed' eden-home apply --local-home /local
    for client in a b; do
        nfs_expect_contents "$client" /local/.eden-check first
    done
    # shellcheck disable=SC2016 # The client expands it.
    nfs_run b sh -c 'echo second >"$0/dot_eden-check"' "$SOURCE"
    nfs_expect a 'eden-home apply completed' eden-home apply --local-home /local
    nfs_expect b works pixi-eden run echo works
    for client in a b; do
        nfs_expect_contents "$client" /local/.eden-check second
    done

    nfs_run a rm -rf /local/.cache
    nfs_expect a works pixi-eden run echo works

    nfs_run a sh -c 'echo mine >/local/.eden-conflict'
    # shellcheck disable=SC2016 # The client expands it.
    nfs_run a sh -c 'echo shared >"$0/dot_eden-conflict"' "$SOURCE"
    output=$(nfs_run a pixi-eden run echo works 2>&1) ||
        nfs_fail "'pixi-eden run' failed on a with a conflicting local file: $output"
    [[ $output = *'WARN continuing with the dotfiles that were applied last'* &&
        $output = *works* ]] ||
        nfs_fail "'pixi-eden run' on a did not warn about the conflict and run: $output"
    if output=$(nfs_run a eden-home apply --local-home /local 2>&1); then
        nfs_fail "eden-home apply on a ignored a conflicting local file: $output"
    fi
    [[ $output = *'were not written by eden-home: .eden-conflict'* ]] ||
        nfs_fail "eden-home apply on a did not name the conflicting file: $output"
    nfs_expect_contents a /local/.eden-conflict mine
    nfs_expect b 'eden-home apply completed' eden-home apply --local-home /local
    nfs_expect_contents b /local/.eden-conflict shared
    nfs_expect a 'eden-home apply completed' eden-home apply --local-home /local --force
    nfs_expect_contents a /local/.eden-conflict shared
    nfs_pass 'edits of the shared source reach both local homes and keep unmanaged files'
}

# @description Update from a while b uses the old release and loses its connection.
# @exitcode 0 When b keeps its release and recovers.
nfs_check_update_in_use() {
    nfs_run b sh -c 'pixi-eden run sleep 600 >/dev/null 2>&1 & echo "$!" >/tmp/in-use'
    timeout 30 docker exec -u 1000 "$CLIENT-b" sh -c \
        'until pixi-eden status | grep -q "^  run .*(live)"; do sleep 0.2; done' ||
        nfs_fail 'the running command is not registered on b'
    nfs_install_launcher 1
    nfs_expect a "Installed PixiEden ${VERSIONS[1]}" "${NFS_INSTALL[@]}" --reinstall-mode merge
    nfs_expect b "differs from the local payload ${VERSIONS[0]}" pixi-eden run true
    nfs_offline b
    nfs_expect a 'No shared release was removed' pixi-eden prune --keep 0 --yes
    nfs_online b
    nfs_expect b still-works pixi-eden run echo still-works
    [ "$(nfs_releases | wc -l)" = 2 ] || nfs_fail 'prune removed the release that b uses'
    # shellcheck disable=SC2016 # The client expands it.
    nfs_run b sh -c 'kill "$(cat /tmp/in-use)" && while kill -0 "$(cat /tmp/in-use)" 2>/dev/null; do sleep 0.1; done'
    nfs_pass 'a release in use survives an update, a prune, and a lost connection'
}

# @description Update both clients at the same time.
# @exitcode 0 When both succeed every time and the old releases can be pruned.
nfs_check_concurrent_updates() {
    local number client
    for number in 2 3; do
        nfs_install_launcher "$number"
        for client in a b; do
            nfs_run "$client" "${NFS_INSTALL[@]}" --reinstall-mode merge \
                >"$WORK_ROOT/$client.log" 2>&1 &
        done
        wait
        for client in a b; do
            grep -q "Installed PixiEden ${VERSIONS[number]}" "$WORK_ROOT/$client.log" ||
                nfs_fail "a simultaneous update failed on $client: $(cat "$WORK_ROOT/$client.log")"
            nfs_expect "$client" works pixi-eden run echo works
        done
    done
    nfs_pass 'simultaneous updates succeed'
}

# @description Print the type, mode, path, and checksum of every shared and local file.
# @stdout The listing of the account home and of the local home of each client.
# @exitcode 0 When both homes can be listed on both clients.
nfs_snapshot() {
    local client
    for client in a b; do
        printf 'client %s\n' "$client"
        # shellcheck disable=SC2016 # The client expands it.
        nfs_run "$client" bash -c 'set -o pipefail
            find /account /local -printf "%y %m %p %l\n" | LC_ALL=C sort &&
            find /account /local -type f -exec sha256sum {} + | LC_ALL=C sort'
    done
}

# @description Hold the shared operation lock as a third host while both clients change releases.
#
# The record is fresh and names a host that no client can inspect, so the lock stays valid for an
# hour. The operations run at the same time and therefore share one lock wait.
# @exitcode 0 When each operation is refused without a change and works after the lock is gone.
# @exitcode 1 Otherwise.
nfs_check_operation_lock() {
    local index before after
    local -a clients=(a a b) pids=() statuses=()
    local -a operations=(
        'pixi-eden prune --keep 0 --yes'
        "${NFS_INSTALL[*]} ${REPAIR[*]}"
        'pixi-eden uninstall --yes'
    )
    # shellcheck disable=SC2016 # The client expands it.
    nfs_run a sh -c 'printf "%s%s%s" \
        "{\"kind\":\"operation\",\"process\":{\"host\":\"host-c\",\"boot_id\":\"boot-c\"," \
        "\"pid_namespace\":\"pid:[1]\",\"pid\":1,\"start_ticks\":1}," \
        "\"acquired_unix_ms\":$(date +%s%3N)}" >"$0" && chmod 0600 "$0"' "$OPERATION_LOCK"
    before=$(nfs_snapshot) || nfs_fail 'the homes cannot be listed'
    for index in "${!operations[@]}"; do
        # shellcheck disable=SC2086 # The words of the operation are its arguments.
        nfs_run "${clients[index]}" ${operations[index]} >"$WORK_ROOT/locked-$index.log" 2>&1 &
        pids[index]=$!
    done
    # Failing while an operation still runs would unmount its account home under it.
    for index in "${!operations[@]}"; do
        statuses[index]=0
        wait "${pids[index]}" || statuses[index]=$?
    done
    for index in "${!operations[@]}"; do
        [ "${statuses[index]}" != 0 ] ||
            nfs_fail "'${operations[index]}' on ${clients[index]} ignored the NFS operation lock of another host: $(cat "$WORK_ROOT/locked-$index.log")"
        grep -qF "timed out waiting for $OPERATION_LOCK; it is held by process 1 on another host or container (host-c)" \
            "$WORK_ROOT/locked-$index.log" ||
            nfs_fail "'${operations[index]}' on ${clients[index]} did not fail on the NFS operation lock: $(cat "$WORK_ROOT/locked-$index.log")"
    done
    after=$(nfs_snapshot) || nfs_fail 'the homes cannot be listed'
    [ "$before" = "$after" ] ||
        nfs_fail "a refused operation changed files: $(diff <(echo "$before") <(echo "$after"))"

    nfs_run a rm "$OPERATION_LOCK"
    nfs_expect a 'Removed shared releases' pixi-eden prune --keep 0 --yes
    [ "$(nfs_releases | wc -l)" = 1 ] || nfs_fail 'prune left releases that nobody uses'
    nfs_expect a 'Installed PixiEden' "${NFS_INSTALL[@]}" "${REPAIR[@]}"
    nfs_pass 'the operation lock of another host stops install, prune, and uninstall'
}

# @description Interrupt installs by a lost connection and by SIGKILL at different moments.
# @exitcode 0 When the same command recovers every time.
nfs_check_interruptions() {
    local delay
    for delay in 0.03 0.1 0.2; do
        nfs_run a "${NFS_INSTALL[@]}" "${REPAIR[@]}" >"$WORK_ROOT/a.log" 2>&1 &
        sleep "$delay"
        nfs_offline a
        sleep 2
        nfs_online a
        wait "$!" || nfs_fail "an install did not survive a lost connection: $(cat "$WORK_ROOT/a.log")"
        nfs_expect a works pixi-eden run echo works
    done
    for delay in 0.02 0.05 0.1 0.2 0.3; do
        # shellcheck disable=SC2016 # The client expands it.
        nfs_run b sh -c '"$@" >/dev/null 2>&1 & sleep "$0"; kill -KILL "$!" 2>/dev/null; :' \
            "$delay" "${NFS_INSTALL[@]}" "${REPAIR[@]}"
        nfs_expect b 'Installed PixiEden' "${NFS_INSTALL[@]}" "${REPAIR[@]}"
        nfs_expect b works pixi-eden run echo works
        nfs_expect a works pixi-eden run echo works
    done
    nfs_pass 'installs recover from lost connections and SIGKILL'
}

# @description Uninstall one client after the other.
# @exitcode 0 When a keeps working without b and nothing shared remains after both.
nfs_check_uninstall() {
    local left
    nfs_expect b 'Uninstalled PixiEden' pixi-eden uninstall --yes
    nfs_expect a still-works pixi-eden run echo still-works
    nfs_expect a 'Uninstalled PixiEden' pixi-eden uninstall --yes
    left=$(nfs_run a find /account/.local/state -mindepth 1 -maxdepth 1 -name '*pixi-eden*')
    [ -z "$left" ] || nfs_fail "shared state remains after the last uninstall: $left"
    nfs_expect a '# account' cat /account/.bashrc
    nfs_pass 'the last uninstall removes the shared state'
}

[ -x "$DIST/pixi-eden-$TARGET" ] ||
    nfs_fail 'dist is missing; run scripts/package-release.sh first'
declare -a VERSIONS=()
nfs_prepare_releases
nfs_build_image
nfs_start
nfs_check_install
nfs_check_dotfiles
nfs_check_update_in_use
nfs_check_concurrent_updates
nfs_check_operation_lock
nfs_check_interruptions
nfs_check_uninstall
printf '[nfs] ALL NFS CHECKS PASSED\n'
