#!/usr/bin/env bash
# Installs the Coyote console as a systemd USER service: builds it, puts the program in ~/.local/bin, writes the unit,
# enables it (starts at login, or at boot with --linger) and starts it. Safe to run again to update: it replaces the program
# and restarts the service. Nothing needs root.
#
#   scripts/service/install.sh [options] [-- extra arguments for the program]
set -euo pipefail

NAME=dg-lab-websocket
PREFIX="${HOME}/.local/bin"
PORT=""
BUILD=auto          # auto: build when there is no release binary; always: --build; never: --no-build
BINARY=""
ENABLE=1
START=1
LINGER=0
WAIT=1
DRY=0
EXTRA=()
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
UNIT_DIR="${UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HERE="$ROOT/scripts/service"
CONFIG_DIR="${DGLAB_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/dg-lab-websocket}"

usage() {
    cat <<USAGE
Install the Coyote console as a systemd user service.

Usage: scripts/service/install.sh [options] [-- program arguments]

  --name NAME      service name (default $NAME)
  --prefix DIR     where the program goes (default $PREFIX)
  --port N         listen on this port (default: the one in config.json, else 4000)
  --build          rebuild even if a release binary exists
  --no-build       never build; use target/release as it is (error if it is missing)
  --binary PATH    install this program instead of building one
  --no-enable      do not start it at login
  --no-start       install and enable it, but do not start it now
  --linger         let it run without you being logged in, and start it at boot (loginctl enable-linger)
  --no-wait        do not wait for the Wi-Fi to have an address before starting
  --dry-run        say what would be done, and do nothing
  -h, --help       this text

Anything after -- is passed to the program, for example:  install.sh -- --max-intensity 100 --bind wifi

Settings are kept where the program keeps them (\$CONFIG_DIR), so this changes nothing there:
  $CONFIG_DIR
USAGE
}

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
run() {
    if [ "$DRY" = 1 ]; then printf '  would run: %s\n' "$*"; else "$@"; fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --name) NAME="${2:?--name needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a directory}"; shift 2 ;;
        --port) PORT="${2:?--port needs a number}"; shift 2 ;;
        --build) BUILD=always; shift ;;
        --no-build) BUILD=never; shift ;;
        --binary) BINARY="${2:?--binary needs a path}"; shift 2 ;;
        --no-enable) ENABLE=0; shift ;;
        --no-start) START=0; shift ;;
        --linger) LINGER=1; shift ;;
        --no-wait) WAIT=0; shift ;;
        --dry-run) DRY=1; shift ;;
        -h|--help) usage; exit 0 ;;
        --) shift; EXTRA=("$@"); break ;;
        *) die "unknown option $1 (see --help)" ;;
    esac
done

case "$NAME" in *[!A-Za-z0-9_.@-]*|"") die "the service name may only have letters, digits and - _ . @" ;; esac
if [ -n "$PORT" ]; then
    case "$PORT" in *[!0-9]*|"") die "--port must be a number" ;; esac
    { [ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ]; } || die "--port must be 1 to 65535"
fi
[ "$(id -u)" != 0 ] || die "run this as yourself, not root: it installs a user service"
command -v "${SYSTEMCTL%% *}" >/dev/null 2>&1 || die "systemctl was not found; is this a systemd machine?"
if [ "$DRY" != 1 ] && [ "$SYSTEMCTL" = systemctl ]; then
    systemctl --user show-environment >/dev/null 2>&1 || die "cannot reach your systemd user manager (systemctl --user failed). Log in on the machine, or set XDG_RUNTIME_DIR."
fi
ctl() { run $SYSTEMCTL --user "$@"; }

# the port, for the check below: given, else config.json's, else the default
if [ -z "$PORT" ] && [ -r "$CONFIG_DIR/config.json" ]; then
    PORT="$(grep -o '"port"[[:space:]]*:[[:space:]]*[0-9]*' "$CONFIG_DIR/config.json" | grep -o '[0-9]*$' | head -1 || true)"
fi
SHOWN_PORT="${PORT:-4000}"
# an explicit --port in the extra arguments wins over everything
for ((i = 0; i < ${#EXTRA[@]}; i++)); do
    case "${EXTRA[$i]}" in --port) SHOWN_PORT="${EXTRA[$((i + 1))]:-$SHOWN_PORT}" ;; --port=*) SHOWN_PORT="${EXTRA[$i]#--port=}" ;; esac
done

# ---- the program
SRC="$BINARY"
if [ -z "$SRC" ]; then
    SRC="$ROOT/target/release/dg-lab-websocket-rs"
    if [ "$BUILD" = always ] || { [ "$BUILD" = auto ] && [ ! -x "$SRC" ]; }; then
        CARGO="$(command -v cargo || true)"
        [ -n "$CARGO" ] || CARGO="$HOME/.cargo/bin/cargo"
        [ -x "$CARGO" ] || die "cargo was not found, so the program cannot be built. Install Rust (https://rustup.rs) or give --binary PATH."
        say "Building the release program (this takes a minute the first time)..."
        if [ "$DRY" = 1 ]; then say "  would run: (cd $ROOT && cargo build --release)"; else (cd "$ROOT" && "$CARGO" build --release); fi
    fi
fi
if [ "$DRY" != 1 ]; then
    [ -x "$SRC" ] || die "no program at $SRC. Build it with: cargo build --release   (or give --binary PATH)"
fi

DEST="$PREFIX/dg-lab-websocket-rs"
WAIT_DEST="$PREFIX/$NAME-wait-for-wifi"
UNIT="$UNIT_DIR/$NAME.service"

say "Installing $NAME"
say "  program   $DEST"
say "  unit      $UNIT"
say "  settings  $CONFIG_DIR (not touched)"
run mkdir -p "$PREFIX" "$UNIT_DIR"

# replace the files by renaming, so a running service is never written into ("text file busy")
install_file() {  # mode source dest
    if [ "$DRY" = 1 ]; then printf '  would install: %s -> %s\n' "$2" "$3"; return; fi
    local tmp="$3.new.$$"
    install -m "$1" "$2" "$tmp"
    mv -f "$tmp" "$3"
}
install_file 0755 "$SRC" "$DEST"
[ "$WAIT" = 0 ] || install_file 0755 "$HERE/wait-for-wifi.sh" "$WAIT_DEST"

# ---- the unit
# systemd reads the line itself: it expands % and $, and splits on spaces, with double quotes and backslashes as in a shell
unit_word() {
    local w="$1"
    w="${w//%/%%}"
    w="${w//\$/\$\$}"
    case "$w" in
        *[!A-Za-z0-9_./:=,@%+\$-]*) w="${w//\\/\\\\}"; w="${w//\"/\\\"}"; w="\"$w\"" ;;
    esac
    printf '%s' "$w"
}
args=""
[ -z "$PORT" ] || args=" --port $PORT"
for a in "${EXTRA[@]+"${EXTRA[@]}"}"; do args="$args $(unit_word "$a")"; done
make_unit() {
    cat <<UNITFILE
[Unit]
Description=Coyote console (DG-LAB Coyote web console and V4 relay)
Documentation=file://$ROOT/README.md
# a failing start (a busy port, say) is retried a few times and then left alone, not hammered forever
StartLimitIntervalSec=120
StartLimitBurst=5

[Service]
Type=simple
Environment=DGLAB_CONFIG_DIR=$CONFIG_DIR
UNITFILE
    if [ "$WAIT" = 1 ]; then printf 'ExecStartPre=%s 60\n' "$WAIT_DEST"; fi
    cat <<UNITFILE
ExecStart=$DEST$args
Restart=on-failure
RestartSec=5
# stopping it lets the program save where you left off; this is how long it may take
TimeoutStopSec=10
NoNewPrivileges=yes

[Install]
WantedBy=default.target
UNITFILE
}
if [ "$DRY" = 1 ]; then
    say "  would write $UNIT:"
    make_unit | sed 's/^/    | /'
else
    tmp="$UNIT.new.$$"
    make_unit > "$tmp"
    mv -f "$tmp" "$UNIT"
    chmod 0644 "$UNIT"
fi

ctl daemon-reload
[ "$ENABLE" = 0 ] || ctl enable "$NAME.service"
[ "$LINGER" = 0 ] || { say "  allowing it to run without you logged in (loginctl enable-linger)"; run loginctl enable-linger "$USER"; }

# ---- start (or restart, when updating), unless something else is already on the port
port_holder() {  # prints the pids listening on the port, if ss can tell
    command -v ss >/dev/null 2>&1 || return 0
    ss -H -ltnp "sport = :$SHOWN_PORT" 2>/dev/null | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u || true
}
if [ "$START" = 1 ]; then
    own=""
    [ "$DRY" = 1 ] || own="$($SYSTEMCTL --user show -p MainPID --value "$NAME.service" 2>/dev/null || true)"
    other=""
    for p in $(port_holder); do [ "$p" = "$own" ] || other="$other $p"; done
    if [ -n "$other" ] && [ "$DRY" != 1 ]; then
        say ""
        say "Port $SHOWN_PORT is already in use by:$(for p in $other; do printf ' %s (%s)' "$p" "$(ps -o comm= -p "$p" 2>/dev/null || echo '?')"; done)."
        say "So the service was installed but NOT started. Stop that program (a terminal running the console, for"
        say "example), then start it with:   systemctl --user start $NAME"
        START=0
    else
        ctl restart "$NAME.service"
    fi
fi

say ""
if [ "$DRY" = 1 ]; then say "Dry run: nothing was changed."; exit 0; fi
say "Done."
if [ "$START" = 1 ]; then
    sleep 1
    $SYSTEMCTL --user --no-pager --lines=0 status "$NAME.service" 2>/dev/null | sed -n '1,4p' || true
    say ""
    say "Open the page on  http://localhost:$SHOWN_PORT/  (the address for your phone is shown on it)."
fi
cat <<HELP

Useful commands:
  systemctl --user status $NAME        is it running?
  systemctl --user restart $NAME       restart it
  systemctl --user stop $NAME          stop it
  journalctl --user -u $NAME -f        follow what it prints
  tail -f ~/.logs/dg-lab-websocket/*.log   its own rotating log files
  scripts/service/install.sh           run again after pulling changes, to update
  scripts/service/uninstall.sh         remove the service
HELP
if [ "$LINGER" = 0 ] && [ "$ENABLE" = 1 ]; then
    state="$(loginctl show-user "$USER" -p Linger --value 2>/dev/null || true)"
    [ "$state" = yes ] || say "
It starts when you log in. To have it start at boot and keep running when you are logged out, run this again with --linger."
fi
