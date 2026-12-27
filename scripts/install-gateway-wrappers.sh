#!/usr/bin/env bash
set -euo pipefail

bin_dir="${HOME:?HOME is required}/.local/bin"
mkdir -p "$bin_dir"

cat >"$bin_dir/claude-omniroute" <<'WRAPPER'
#!/usr/bin/env bash
set -euo pipefail
eval "$(augmentagent gateway env --claude)"

args=()
while (($#)); do
    case "$1" in
        --model)
            args+=("$1")
            shift
            if (($# == 0)); then
                break
            fi
            if [[ "$1" == claude-* ]]; then
                args+=("cc/$1")
            else
                args+=("$1")
            fi
            shift
            continue
            ;;
        --model=claude-*)
            args+=("--model=cc/${1#--model=}")
            ;;
        *)
            args+=("$1")
            ;;
    esac
    shift
done
exec claude "${args[@]}"
WRAPPER

cat >"$bin_dir/codex-omniroute" <<'WRAPPER'
#!/usr/bin/env bash
set -euo pipefail
eval "$(augmentagent gateway env --codex)"
exec codex "${gateway_args[@]}" "$@"
WRAPPER

chmod 0755 "$bin_dir/claude-omniroute" "$bin_dir/codex-omniroute"
