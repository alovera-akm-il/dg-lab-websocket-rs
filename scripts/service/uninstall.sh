#!/usr/bin/env bash
# Removes the Coyote console systemd user service: stops it, disables it, deletes the unit and the installed program.
# Your settings, playlists, sessions and logs are KEPT unless you give --purge (which asks first).
#
#   scripts/service/uninstall.sh [--name NAME] [--prefix DIR] [--keep-program] [--purge] [--dry-run]
set -euo pipefail

NAME=dg-lab-websocket
PREFIX="${HOME}/.local/bin"
KEEP_PROGRAM=0
PURGE=0
DRY=0
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
UNIT_DIR="${UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"
CONFIG_DIR="${DGLAB_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/dg-lab-websocket}"
LOG_DIR="${DGLAB_LOG_DIR:-$HOME/.logs/dg-lab-websocket}"

usage() {
    cat <<USAGE
Remove the Coyote console systemd user service.

Usage: scripts/service/uninstall.sh [options]

  --name NAME       service name (default $NAME)
  --prefix DIR      where the program was installed (default $PREFIX)
  --keep-program    leave the installed program in place
  --purge           ALSO delete your settings, playlists, sessions and logs (asks you to type DELETE first):
                      $CONFIG_DIR
                      $LOG_DIR
  --dry-run         say what would be done, and do nothing
  -h, --help        this text
USAGE
}
say() { printf '%s\n' "$*"; }
die() { printf 'uninstall.sh: %s\n' "$*" >&2; exit 1; }
run() { if [ "$DRY" = 1 ]; then printf '  would run: %s\n' "$*"; else "$@"; fi; }

while [ $# -gt 0 ]; do
    case "$1" in
        --name) NAME="${2:?--name needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a directory}"; shift 2 ;;
        --keep-program) KEEP_PROGRAM=1; shift ;;
        --purge) PURGE=1; shift ;;
        --dry-run) DRY=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option $1 (see --help)" ;;
    esac
done
case "$NAME" in *[!A-Za-z0-9_.@-]*|"") die "the service name may only have letters, digits and - _ . @" ;; esac
[ "$(id -u)" != 0 ] || die "run this as yourself, not root: it removes a user service"

# a purge is asked about before anything is removed, so saying no leaves everything as it was
if [ "$PURGE" = 1 ] && [ "$DRY" != 1 ]; then
    [ -t 0 ] || die "--purge deletes your data and needs you to answer a question, but there is no terminal to ask on."
    say "This will DELETE, with everything inside them:"
    say "  $CONFIG_DIR   (settings, saved playlists, sessions, override presets, where you left off)"
    say "  $LOG_DIR"
    printf 'Type DELETE to go ahead: '
    read -r answer
    [ "$answer" = DELETE ] || { say "Nothing was removed."; exit 1; }
fi

UNIT="$UNIT_DIR/$NAME.service"
say "Removing $NAME"
if [ "$DRY" = 1 ] || $SYSTEMCTL --user list-unit-files "$NAME.service" 2>/dev/null | grep -q "$NAME.service"; then
    run $SYSTEMCTL --user disable --now "$NAME.service" || true
else
    say "  (not known to systemd; removing any files left behind)"
fi
if [ -e "$UNIT" ] || [ "$DRY" = 1 ]; then run rm -f "$UNIT"; fi
run $SYSTEMCTL --user daemon-reload
{ run $SYSTEMCTL --user reset-failed "$NAME.service"; } 2>/dev/null || true

if [ "$KEEP_PROGRAM" = 0 ]; then
    for f in "$PREFIX/dg-lab-websocket-rs" "$PREFIX/$NAME-wait-for-wifi"; do
        if [ -e "$f" ] || [ "$DRY" = 1 ]; then run rm -f "$f"; fi
    done
fi
if [ "$PURGE" = 1 ]; then
    run rm -rf "$CONFIG_DIR" "$LOG_DIR"
else
    say "  your settings and saved files are kept in $CONFIG_DIR"
fi
say ""
if [ "$DRY" = 1 ]; then say "Dry run: nothing was changed."; else say "Done."; fi
