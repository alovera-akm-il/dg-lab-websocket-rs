#!/bin/sh
# Waits (up to N seconds, default 60) until a wireless interface has an IPv4 address, then exits 0. Exits 0 straight away
# on a machine with no wireless interface, and exits 0 when the time is up, so it never stops the service from starting.
#
# Why: the console reads the Wi-Fi address once, when it starts, and puts it in the pairing code. Started at login or boot,
# before the Wi-Fi is up, it would show an address the phone cannot reach until it is restarted.

limit="${1:-60}"

wireless_ifaces() {
    for d in /sys/class/net/*; do
        [ -e "$d/wireless" ] || [ -e "$d/phy80211" ] || continue
        echo "${d##*/}"
    done
}

has_address() {
    for i in $(wireless_ifaces); do
        ip -4 -o addr show dev "$i" 2>/dev/null | grep -q ' inet ' && return 0
    done
    return 1
}

[ -n "$(wireless_ifaces)" ] || exit 0
command -v ip >/dev/null 2>&1 || exit 0

n=0
while [ "$n" -lt "$limit" ]; do
    has_address && exit 0
    n=$((n + 1))
    sleep 1
done
echo "no Wi-Fi address after $limit s; starting anyway" >&2
exit 0
