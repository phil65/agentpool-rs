#!/usr/bin/env bash
# Capture offscreen PNG screenshots of `agentpool-rs --demo=<scene>` using Xvfb + Mesa Lavapipe.
# Runs completely offscreen without disturbing the active desktop session.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

SCENE="full"
THEME="dark"
WINDOW_SIZE="1080x740"
OUT_FILE=""
OUT_DIR="$REPO_ROOT/target/ui-snapshots"
CAPTURE_ALL=0
DO_BUILD=1
WAIT_SECS="0.5"
MAX_WAIT_SECS="15"

usage() {
    cat <<'EOF'
Usage: scripts/ui-snapshot.sh [OPTIONS]

Options:
  --scene <name>     Scene: full, overlays, subagent, palette, agents, setup, settings, disconnected
                     (default: full)
  --all              Capture all scenes into --out-dir
  --theme <mode>     Theme: dark or light (default: dark)
  --size <WxH>       Window size, e.g. 820x620, 1080x740, 1400x860 (default: 1080x740)
  --out <file.png>   Explicit output PNG path (single-scene mode)
  --out-dir <dir>    Output directory (default: target/ui-snapshots)
  --no-build         Skip `cargo build` and use existing target/debug/agentpool-rs
  --wait <secs>      Settle time after first paint (default: 0.5)
  -h, --help         Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --scene)
            SCENE="${2:?missing value for --scene}"
            shift 2
            ;;
        --scene=*)
            SCENE="${1#*=}"
            shift
            ;;
        --all)
            CAPTURE_ALL=1
            shift
            ;;
        --theme)
            THEME="${2:?missing value for --theme}"
            shift 2
            ;;
        --theme=*)
            THEME="${1#*=}"
            shift
            ;;
        --size)
            WINDOW_SIZE="${2:?missing value for --size}"
            shift 2
            ;;
        --size=*)
            WINDOW_SIZE="${1#*=}"
            shift
            ;;
        --out)
            OUT_FILE="${2:?missing value for --out}"
            shift 2
            ;;
        --out=*)
            OUT_FILE="${1#*=}"
            shift
            ;;
        --out-dir)
            OUT_DIR="${2:?missing value for --out-dir}"
            shift 2
            ;;
        --out-dir=*)
            OUT_DIR="${1#*=}"
            shift
            ;;
        --no-build)
            DO_BUILD=0
            shift
            ;;
        --wait)
            WAIT_SECS="${2:?missing value for --wait}"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

for dep in xvfb-run xdotool; do
    if ! command -v "$dep" >/dev/null 2>&1; then
        echo "Error: required dependency '$dep' not found in PATH." >&2
        exit 1
    fi
done

# Prefer system /usr/bin/import (compiled with X11 delegate) over Homebrew's X11-less import.
IMPORT_BIN=""
if [[ -x /usr/bin/import ]]; then
    IMPORT_BIN="/usr/bin/import"
elif command -v import >/dev/null 2>&1; then
    IMPORT_BIN="$(command -v import)"
else
    echo "Error: ImageMagick 'import' not found (install imagemagick)." >&2
    exit 1
fi

if [[ "$DO_BUILD" -eq 1 ]]; then
    (cd "$REPO_ROOT" && cargo build --quiet)
fi

BIN="$REPO_ROOT/target/debug/agentpool-rs"
if [[ ! -x "$BIN" ]]; then
    echo "Error: binary not found at $BIN (run without --no-build)." >&2
    exit 1
fi

ICD_ENV=()
if [[ -z "${VK_ICD_FILENAMES:-}" && -f /usr/share/vulkan/icd.d/lvp_icd.json ]]; then
    ICD_ENV=(VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json)
fi

capture_one() {
    local scene="$1"
    local theme="$2"
    local dest="$3"

    mkdir -p "$(dirname "$dest")"
    rm -f "$dest"

    local win_w="${WINDOW_SIZE%x*}"
    local win_h="${WINDOW_SIZE#*x}"
    local screen_w=$(( win_w + 160 ))
    local screen_h=$(( win_h + 160 ))
    (( screen_w < 1440 )) && screen_w=1440
    (( screen_h < 900 )) && screen_h=900

    env WAYLAND_DISPLAY="" "${ICD_ENV[@]}" xvfb-run -a -s "-screen 0 ${screen_w}x${screen_h}x24" \
        bash -c '
            set -euo pipefail
            bin="$1"; scene="$2"; theme="$3"; dest="$4"; wait_secs="$5"; import_bin="$6"; max_secs="$7"; win_size="$8"
            "$bin" "--demo=$scene" "--theme=$theme" "--window-size=$win_size" >/dev/null 2>&1 &
            pid=$!
            trap "kill $pid 2>/dev/null || true; wait $pid 2>/dev/null || true" EXIT

            wid=""
            for _ in $(seq 1 60); do
                wid="$(xdotool search --pid "$pid" 2>/dev/null | head -n 1 || true)"
                if [[ -n "$wid" ]]; then
                    break
                fi
                sleep 0.15
            done

            if [[ -z "$wid" ]]; then
                echo "Error: agentpool-rs window did not appear for scene=$scene" >&2
                exit 1
            fi

            # Poll until the first non-black GPUI frame has painted (handles slow debug Mermaid renders),
            # nudging X11 with a harmless pointer move inside the window body so Lavapipe presents immediately.
            deadline=$(( $(date +%s) + max_secs ))
            painted=0
            tick=0
            while [[ $(date +%s) -le $deadline ]]; do
                if ! kill -0 "$pid" 2>/dev/null; then
                    echo "Error: agentpool-rs exited before painting scene=$scene" >&2
                    exit 1
                fi
                tick=$(( (tick + 1) % 2 ))
                xdotool mousemove --window "$wid" $(( 400 + tick )) 120 2>/dev/null || true
                "$import_bin" -window "$wid" "$dest" 2>/dev/null || true
                if [[ -s "$dest" ]]; then
                    size=$(stat -c%s "$dest" 2>/dev/null || echo 0)
                    # A solid black PNG compresses to ~235-3000 bytes; any rendered UI frame is > 8 KB.
                    if [[ "$size" -gt 8000 ]]; then
                        painted=1
                        break
                    fi
                fi
                sleep 0.3
            done

            if [[ "$painted" -eq 1 ]]; then
                sleep "$wait_secs"
                "$import_bin" -window "$wid" "$dest"
            fi
        ' _ "$BIN" "$scene" "$theme" "$dest" "$WAIT_SECS" "$IMPORT_BIN" "$MAX_WAIT_SECS" "$WINDOW_SIZE"

    echo "$dest"
}

if [[ "$CAPTURE_ALL" -eq 1 ]]; then
    SCENES=(full overlays subagent palette agents setup settings disconnected)
    for s in "${SCENES[@]}"; do
        capture_one "$s" "$THEME" "$OUT_DIR/${s}-${THEME}.png"
    done
else
    DEST="${OUT_FILE:-$OUT_DIR/${SCENE}-${THEME}.png}"
    capture_one "$SCENE" "$THEME" "$DEST"
fi
