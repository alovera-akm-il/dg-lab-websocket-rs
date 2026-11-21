#!/usr/bin/env bash
# Tests for install.sh and uninstall.sh. They run in a temporary home with a fake systemctl, so nothing on this machine's
# systemd, home directory or ports is touched.
#
#   scripts/service/test_service.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PASS=0
FAIL=0
T="$(mktemp -d)"
trap 'rm -rf "$T"; [ -z "${LISTENER:-}" ] || kill "$LISTENER" 2>/dev/null' EXIT

ok() { PASS=$((PASS + 1)); printf 'PASS %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf 'FAIL %s\n' "$1"; [ -z "${2:-}" ] || printf '     %s\n' "$2"; }
check() { if eval "$2"; then ok "$1"; else bad "$1" "${3:-}"; fi; }

# a fresh home with a fake systemctl that logs what it is asked and answers like a systemd with the service installed
fresh() {
    H="$T/home$RANDOM"
    mkdir -p "$H/bin"
    mkdir -p "$H/run"
    export HOME="$H" XDG_CONFIG_HOME="" XDG_RUNTIME_DIR="$H/run"
    unset DGLAB_CONFIG_DIR DGLAB_LOG_DIR
    LOG="$H/systemctl.log"
    cat > "$H/bin/systemctl" <<FAKE
#!/bin/sh
echo "\$*" >> "$LOG"
case "\$*" in
    *"list-unit-files"*) [ -e "$H/.config/systemd/user/dg-lab-websocket.service" ] && echo "dg-lab-websocket.service enabled" ;;
    *"show -p MainPID"*) echo 0 ;;
esac
exit 0
FAKE
    chmod +x "$H/bin/systemctl"
    printf '#!/bin/sh\necho fake program\n' > "$H/fake-binary"
    chmod +x "$H/fake-binary"
    export SYSTEMCTL="$H/bin/systemctl"
    unset UNIT_DIR
    UNIT="$H/.config/systemd/user/dg-lab-websocket.service"
}
install() { "$HERE/install.sh" --binary "$H/fake-binary" --port 47991 "$@" 2>&1; }
calls() { cat "$LOG" 2>/dev/null; }

# ---- a dry run changes nothing and shows the unit
fresh
out="$("$HERE/install.sh" --dry-run --binary "$H/fake-binary" --port 47991 2>&1)"
check "a dry run writes nothing" '[ ! -e "$H/.local" ] && [ ! -e "$UNIT" ] && [ ! -e "$LOG" ]'
check "a dry run shows the unit" 'grep -q "ExecStart=.*dg-lab-websocket-rs --port 47991" <<<"$out" && grep -q "Dry run" <<<"$out"'

# ---- a normal install
fresh
out="$(install)"
check "the program is installed, executable" '[ -x "$H/.local/bin/dg-lab-websocket-rs" ]'
check "the wait helper is installed" '[ -x "$H/.local/bin/dg-lab-websocket-wait-for-wifi" ]'
check "the unit is written" '[ -f "$UNIT" ]'
check "the unit starts the installed program on the port" 'grep -q "^ExecStart=$H/.local/bin/dg-lab-websocket-rs --port 47991$" "$UNIT"'
check "the unit waits for the Wi-Fi first" 'grep -q "^ExecStartPre=$H/.local/bin/dg-lab-websocket-wait-for-wifi 60$" "$UNIT"'
check "the unit pins the settings folder" 'grep -q "^Environment=DGLAB_CONFIG_DIR=$H/.config/dg-lab-websocket$" "$UNIT"'
check "the unit restarts on failure, but not forever" 'grep -q "^Restart=on-failure" "$UNIT" && grep -q "^StartLimitBurst=" "$UNIT"'
check "the unit starts at login" 'grep -q "^WantedBy=default.target" "$UNIT"'
check "systemd is told in the right order" '[ "$(calls | sed -n 1p)" = "--user daemon-reload" ] && [ "$(calls | sed -n 2p)" = "--user enable dg-lab-websocket.service" ] && calls | grep -q "^--user restart dg-lab-websocket.service$"' "$(calls)"
check "it does not touch the settings folder" '[ ! -e "$H/.config/dg-lab-websocket" ]'
if command -v systemd-analyze >/dev/null 2>&1; then
    v="$(systemd-analyze --user verify "$UNIT" 2>&1 | grep -F -e "$UNIT" -e "dg-lab-websocket" || true)"    # other units on this machine may warn; only ours counts
    check "systemd-analyze accepts the unit" '[ -z "$v" ]' "$v"
fi

# ---- running it again updates in place
before="$(md5sum < "$UNIT")"
printf '#!/bin/sh\necho newer program\n' > "$H/fake-binary"
out="$(install)"
check "running it again keeps the unit the same" '[ "$(md5sum < "$UNIT")" = "$before" ]'
check "and replaces the program" 'grep -q "newer program" "$H/.local/bin/dg-lab-websocket-rs"'
check "and restarts the service" '[ "$(calls | grep -c "^--user restart")" = 2 ]'
check "no half-written files are left behind" '[ -z "$(find "$H/.local" "$H/.config/systemd" -name "*.new.*")" ]'

# ---- options
fresh; install --no-start >/dev/null
check "--no-start enables but does not start" 'calls | grep -q "^--user enable" && ! calls | grep -q "^--user restart"'
fresh; install --no-enable >/dev/null
check "--no-enable starts but does not enable" '! calls | grep -q "^--user enable" && calls | grep -q "^--user restart"'
fresh; install --no-wait >/dev/null
check "--no-wait leaves out the wait" '! grep -q ExecStartPre "$UNIT" && [ ! -e "$H/.local/bin/dg-lab-websocket-wait-for-wifi" ]'
fresh; "$HERE/install.sh" --binary "$H/fake-binary" --prefix "$H/apps" --name coyote >/dev/null 2>&1
check "--prefix and --name are honoured" '[ -x "$H/apps/dg-lab-websocket-rs" ] && [ -f "$H/.config/systemd/user/coyote.service" ] && calls | grep -q "enable coyote.service"'
fresh; install -- --max-intensity 100 --public-host "my host" --relay-url 'wss://x/v4?a=1&b=$2%' >/dev/null
check "extra program arguments are passed, quoted for systemd" 'grep -q "^ExecStart=.*--max-intensity 100 --public-host \"my host\" --relay-url \"wss://x/v4?a=1&b=\$\$2%%\"$" "$UNIT"' "$(grep ExecStart= "$UNIT")"
fresh; mkdir -p "$H/.config/dg-lab-websocket"; echo '{ "port": 47992 }' > "$H/.config/dg-lab-websocket/config.json"
out="$("$HERE/install.sh" --binary "$H/fake-binary" 2>&1)"
check "the port from config.json is the one reported" 'grep -q "localhost:47992" <<<"$out"' "$out"

# ---- refusals
fresh
for args in "--port abc" "--port 70000" "--name bad/name" "--bogus" "--binary"; do
    "$HERE/install.sh" $args >/dev/null 2>&1
    check "refuses: install.sh $args" '[ $? -ne 0 ]'
done
check "a refusal changes nothing" '[ ! -e "$H/.local" ] && [ ! -e "$LOG" ]'
fresh
mkdir -p "$T/repo/scripts/service" && cp "$HERE"/*.sh "$T/repo/scripts/service/"     # a checkout with nothing built in it
out="$("$T/repo/scripts/service/install.sh" --no-build --prefix "$H/apps" 2>&1)"; rc=$?
check "no program and --no-build is an error that says what to do" '[ "$rc" -ne 0 ] && grep -q "cargo build --release" <<<"$out"' "rc=$rc $out"
check "and installs nothing" '[ ! -e "$H/apps" ] && [ ! -e "$UNIT" ]' 

# ---- something else is on the port: installed, not started
fresh
python3 -c "import socket,time; s=socket.socket(); s.bind(('0.0.0.0',47993)); s.listen(1); time.sleep(60)" &
LISTENER=$!
sleep 0.5
out="$("$HERE/install.sh" --binary "$H/fake-binary" --port 47993 2>&1)"
check "a busy port is reported and the service is not started" 'grep -q "Port 47993 is already in use" <<<"$out" && ! calls | grep -q "^--user restart"' "$out"
check "but it is still installed and enabled" '[ -f "$UNIT" ] && calls | grep -q "^--user enable"'
kill "$LISTENER" 2>/dev/null; wait "$LISTENER" 2>/dev/null; LISTENER=""

# ---- uninstall
fresh; install >/dev/null; mkdir -p "$H/.config/dg-lab-websocket/sessions"; echo keep > "$H/.config/dg-lab-websocket/sessions/a.json"
: > "$LOG"
out="$("$HERE/uninstall.sh" 2>&1)"
check "uninstall stops and disables the service" 'calls | grep -q "^--user disable --now dg-lab-websocket.service"' "$(calls)"
check "uninstall removes the unit and the program" '[ ! -e "$UNIT" ] && [ ! -e "$H/.local/bin/dg-lab-websocket-rs" ] && [ ! -e "$H/.local/bin/dg-lab-websocket-wait-for-wifi" ]'
check "uninstall keeps your settings and sessions" '[ "$(cat "$H/.config/dg-lab-websocket/sessions/a.json")" = keep ] && grep -q "are kept" <<<"$out"'
check "uninstall reloads systemd" 'calls | grep -q "^--user daemon-reload"'
out="$("$HERE/uninstall.sh" 2>&1)"
check "uninstall twice is harmless" '[ $? -eq 0 ]' "$out"

fresh; install >/dev/null
out="$("$HERE/uninstall.sh" --keep-program 2>&1)"
check "--keep-program leaves the program" '[ -x "$H/.local/bin/dg-lab-websocket-rs" ] && [ ! -e "$UNIT" ]'

fresh; install >/dev/null; mkdir -p "$H/.config/dg-lab-websocket/sessions"; echo keep > "$H/.config/dg-lab-websocket/sessions/a.json"
out="$("$HERE/uninstall.sh" --purge </dev/null 2>&1)"
check "--purge with no terminal to ask on deletes nothing, not even the service" '[ $? -ne 0 ] || [ -e "$UNIT" ]' "$out"
check "and says why" 'grep -q "no terminal" <<<"$out" && [ -e "$UNIT" ] && [ -e "$H/.config/dg-lab-websocket/sessions/a.json" ]' "$out"
out="$("$HERE/uninstall.sh" --dry-run --purge 2>&1)"
check "a dry-run purge lists what it would delete and deletes nothing" 'grep -q "would run: rm -rf" <<<"$out" && [ -e "$H/.config/dg-lab-websocket/sessions/a.json" ]'

# ---- the Wi-Fi wait never blocks a start
out="$(sh "$HERE/wait-for-wifi.sh" 0 2>&1)"
check "the wait helper always exits 0, even when time is up" '[ $? -eq 0 ]' "$out"
start=$(date +%s); sh "$HERE/wait-for-wifi.sh" 2 >/dev/null 2>&1; rc=$?; took=$(( $(date +%s) - start ))
check "and never takes longer than it was given" '[ "$rc" = 0 ] && [ "$took" -le 3 ]' "rc=$rc took=$took"

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" = 0 ]
