#!/bin/sh
# Start probes only on request so a background tmux window never probes another tab.
set -eu
cd "$(dirname "$0")/.."
case "${1:-system}" in
    system) set -- --demo ;;
    activity) set -- --activity --demo ;;
    *) echo "Usage: $0 [system|activity]" >&2; exit 2 ;;
esac
while :; do
    printf '\n  Systemscape   %s\n\n' "$*"
    printf '  Enter   Try TGK with automatic ANSI fallback\n  a       Run the original half-block renderer\n  q       Close this trial\n\n'
    printf '  In the demo, f switches views and q returns here.\n  Check the bottom line for the active renderer in TGK mode.\n\n  Choice > '
    read -r choice || exit 0
    case "$choice" in
        '') renderer=tgk ;;
        a) renderer=ansi ;;
        q) exit 0 ;;
        *) continue ;;
    esac
    SYSTEMSCAPE_RENDERER=$renderer target/release/systemscape "$@"
done
