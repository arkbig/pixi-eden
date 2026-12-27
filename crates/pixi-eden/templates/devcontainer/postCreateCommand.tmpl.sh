#!/usr/bin/env bash
#
# Post-create command script for the DevContainer.
#
# If you want to change the Pixi environment, set the DEVCONTAINER_PIXI_ENV environment variable.

set -Eeuo pipefail
umask 022

workspace_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
local_script="$(dirname -- "${BASH_SOURCE[0]}")/postCreateCommand.local.sh"
if [ -f "$workspace_dir/pixi.toml" ]; then
    manifest_path="$workspace_dir/pixi.toml"
elif [ -f "$workspace_dir/pyproject.toml" ]; then
    manifest_path="$workspace_dir/pyproject.toml"
else
    manifest_path="$workspace_dir/pixi.toml"
fi

# @description Install the project Pixi environment and register its Bash hook.
# @set pixi_shell_hook The shell-safe Pixi activation command written to `.bashrc`.
# @stderr Pixi installation and sudo errors.
# @exitcode 0 The environment was installed and the Bash hook was registered.
install_pixi() {
    local pixi_env="${DEVCONTAINER_PIXI_ENV:-default}"
    local env_args=()
    if [ "$pixi_env" != "default" ]; then
        env_args=(-e "$pixi_env")
    fi
    local pixi_shell_hook quoted_manifest quoted_argument quoted_env_args="" argument
    printf -v quoted_manifest '%q' "$manifest_path"
    for argument in "${env_args[@]}"; do
        printf -v quoted_argument '%q' "$argument"
        quoted_env_args+=" ${quoted_argument}"
    done
    pixi_shell_hook="eval \"\$(pixi shell-hook${quoted_env_args} --manifest-path ${quoted_manifest} 2>/dev/null)\""

    sudo chown -R vscode:vscode "$workspace_dir/.pixi"
    pixi install "${env_args[@]}"

    touch "$HOME/.bashrc"
    if ! grep -Fqx "$pixi_shell_hook" "$HOME/.bashrc"; then
        printf '%s\n' "$pixi_shell_hook" >>"$HOME/.bashrc"
    fi
}

# @description Run the optional user-maintained post-create script.
# @stdout Output from the user-maintained script.
# @stderr Errors from the user-maintained script.
# @exitcode The user-maintained script's exit status, or 0 when it is absent.
run_local_script() {
    if [ -f "$local_script" ]; then
        /usr/bin/env bash "$local_script"
    fi
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    install_pixi
    run_local_script
    echo "Post-create commands completed. You may need to reload window for changes to take effect."
fi
