#!/bin/bash
# ==============================================================================
# Script Name: bgpicker.sh
# Description: Compatibility CLI wrapper for bgpicker-daemon / bgpickerctl and
#              the native bgpicker-picker overlay (with optional legacy qs).
# ==============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

use_qs_picker() {
    [[ "${BGPICKER_USE_QS:-}" == "1" ]] &&
        [[ "$(cat "${XDG_STATE_HOME:-$HOME/.local/state}/bgpicker/engine" 2>/dev/null || true)" != layered ]]
}

resolve_bgpickerctl() {
    local dir="${1:-$SCRIPT_DIR}"
    if [[ -n "${BGPICKERCTL:-}" ]]; then
        printf '%s\n' "$BGPICKERCTL"
        return 0
    fi
    local found
    if found="$(command -v bgpickerctl 2>/dev/null)"; then
        printf '%s\n' "$found"
        return 0
    fi
    if [[ -x "$dir/target/release/bgpickerctl" ]]; then
        printf '%s\n' "$dir/target/release/bgpickerctl"
        return 0
    fi
    if [[ -x "$dir/target/debug/bgpickerctl" ]]; then
        printf '%s\n' "$dir/target/debug/bgpickerctl"
        return 0
    fi
    if command -v cargo >/dev/null 2>&1 && [[ -f "$dir/Cargo.toml" ]]; then
        echo "BgPicker: building bgpickerctl, bgpicker-picker, and bgpicker-splash (release)..." >&2
        cargo build --release -p bgpicker-daemon -p bgpicker-picker -p bgpicker-splash --manifest-path "$dir/Cargo.toml" >&2
        if [[ -x "$dir/target/release/bgpickerctl" ]]; then
            printf '%s\n' "$dir/target/release/bgpickerctl"
            return 0
        fi
    fi
    echo "BgPicker: bgpickerctl not found" >&2
    return 1
}

is_qs_running() {
    command -v qs >/dev/null 2>&1 && qs ipc -p "$SCRIPT_DIR" show &>/dev/null
}

start_qs() {
    if is_qs_running; then
        return 0
    fi
    qs -p "$SCRIPT_DIR" -n -d >/dev/null 2>&1 &
    disown 2>/dev/null || true
    for _ in $(seq 1 50); do
        if is_qs_running; then
            return 0
        fi
        sleep 0.1
    done
    echo "Warning: Quickshell picker may not have started in time." >&2
    return 1
}

stop_qs() {
    if is_qs_running; then
        qs kill -p "$SCRIPT_DIR" >/dev/null 2>&1 || true
        for _ in $(seq 1 50); do
            is_qs_running || return 0
            sleep 0.1
        done
        echo "bgpicker picker has not stopped yet." >&2
        return 1
    fi
    return 0
}

send_ipc() {
    local cmd="$1"
    start_qs || return 1
    qs ipc -p "$SCRIPT_DIR" call wallpaperCarousel "$cmd"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    if [[ "${1:-}" == "layered" ]]; then
        shift
        layered_bin="${BGPICKER_LAYERED:-$SCRIPT_DIR/target/release/bgpicker-layered}"
        if [[ -z "${BGPICKER_LAYERED:-}" && ! -x "$layered_bin" ]]; then
            cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml" -p bgpicker-gfx --bin bgpicker-layered
        fi
        exec "$layered_bin" "$@"
    fi
    CTL="$(resolve_bgpickerctl "$SCRIPT_DIR")"
    case "${1:-toggle}" in
        apply-layered)
            exec "$CTL" "$@"
            ;;
        engine)
            shift
            exec "$SCRIPT_DIR/wallpaper_engine.sh" "${1:-status}" "${@:2}"
            ;;
        video)
            case "${2:-status}" in
                status)
                    exec "$CTL" video status
                    ;;
                normal|parallax)
                    [[ $# -le 3 ]] || { echo "Usage: $0 video [status|normal|parallax [file]|next]" >&2; exit 1; }
                    if [[ -n "${3:-}" ]]; then
                        "$CTL" apply-video "$2" "$3"
                    else
                        "$CTL" apply-video "$2"
                    fi
                    if use_qs_picker; then
                        start_qs >/dev/null 2>&1 || true
                    fi
                    ;;
                next)
                    "$CTL" video next
                    if use_qs_picker; then
                        start_qs >/dev/null 2>&1 || true
                    fi
                    ;;
                *)
                    echo "Usage: $0 video [status|normal|parallax [file]|next]" >&2
                    exit 1
                    ;;
            esac
            ;;
        start)
            "$CTL" start
            if use_qs_picker; then
                start_qs
            fi
            ;;
        stop)
            if is_qs_running; then
                stop_qs || true
            fi
            exec "$CTL" stop
            ;;
        toggle)
            if use_qs_picker; then
                "$CTL" start >/dev/null 2>&1 || true
                send_ipc "toggle"
            else
                exec "$CTL" picker toggle
            fi
            ;;
        open)
            if use_qs_picker; then
                "$CTL" start >/dev/null 2>&1 || true
                send_ipc "open"
            else
                exec "$CTL" picker open
            fi
            ;;
        close)
            if use_qs_picker; then
                send_ipc "close"
            else
                exec "$CTL" picker close
            fi
            ;;
        next)
            if use_qs_picker; then
                "$CTL" start >/dev/null 2>&1 || true
                send_ipc "cycleNext"
            else
                exec "$CTL" picker next
            fi
            ;;
        prev)
            if use_qs_picker; then
                "$CTL" start >/dev/null 2>&1 || true
                send_ipc "cyclePrevious"
            else
                exec "$CTL" picker prev
            fi
            ;;
        mode)
            if [[ $# -eq 1 ]]; then
                exec "$CTL" mode
            elif [[ $# -eq 2 && ( "$2" == awww || "$2" == parallax || "$2" == toggle ) ]]; then
                exec "$CTL" mode "$2"
            else
                echo "Usage: $0 mode [awww|parallax|toggle]" >&2
                exit 1
            fi
            ;;
        backdrop-parallax)
            if [[ $# -eq 1 ]]; then
                exec "$CTL" backdrop-parallax
            elif [[ $# -eq 2 && ( "$2" == on || "$2" == off || "$2" == toggle ) ]]; then
                exec "$CTL" backdrop-parallax "$2"
            else
                echo "Usage: $0 backdrop-parallax [on|off|toggle]" >&2
                exit 1
            fi
            ;;
        startup-placeholder|placeholder)
            if [[ $# -eq 1 ]]; then
                exec "$CTL" startup-placeholder
            elif [[ $# -eq 2 && ( "$2" == on || "$2" == off || "$2" == toggle ) ]]; then
                exec "$CTL" startup-placeholder "$2"
            else
                echo "Usage: $0 startup-placeholder [on|off|toggle]" >&2
                exit 1
            fi
            ;;
        placeholder-cache)
            if [[ $# -eq 1 ]]; then
                exec "$CTL" placeholder-cache
            elif [[ $# -eq 2 && ( "$2" == on || "$2" == off || "$2" == toggle ) ]]; then
                exec "$CTL" placeholder-cache "$2"
            else
                echo "Usage: $0 placeholder-cache [on|off|toggle]" >&2
                exit 1
            fi
            ;;
        transition)
            if [[ $# -eq 1 ]]; then
                exec "$CTL" transition
            elif [[ $# -eq 2 ]]; then
                exec "$CTL" transition "$2"
            else
                echo "Usage: $0 transition [fade|wipe|wave|grow|outer|random|none]" >&2
                exit 1
            fi
            ;;
        clear-cache|trim)
            shift
            exec "$CTL" clear-cache "$@"
            ;;
        *)
            echo "Usage: $0 {start|stop|toggle|open|close|next|prev|mode [awww|parallax|toggle]|backdrop-parallax [on|off|toggle]|startup-placeholder [on|off|toggle]|placeholder-cache [on|off|toggle]|transition [type]|engine [status|simple|full|video|layered|toggle|startup]|apply-layered <scene>|video [status|normal|parallax [file]|next]|layered [options] <scene>|clear-cache [--deep] [--picker] [--disk] [--all]}" >&2
            exit 1
            ;;
    esac
fi
