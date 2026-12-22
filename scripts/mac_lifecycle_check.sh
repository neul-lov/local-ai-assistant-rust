#!/usr/bin/env bash
# Lifecycle checks of an INSTALLED packaged app on this Mac (Phase 9). Run after installing the DMG
# and starting the app once (so the LaunchAgent is registered and allowed).
#
#   scripts/mac_lifecycle_check.sh [--app /Applications/LocalAIAssistant.app]
#   scripts/mac_lifecycle_check.sh --after-wake     # run right after waking the Mac from sleep
#
# Checks, in order:
#   1. launchd runs the core from the bundle (launchctl print), and it answers (lai-core health)
#   2. crash: SIGKILL the core → launchd starts a new one within 20 s, healthy, no orphan worker
#   3. clean stop: SIGTERM → exit 0, launchd does NOT restart it; then kickstart brings it back
#   4. restart of the whole agent (launchctl kickstart -k) → healthy
#   5. --after-wake: the core is the same process as before sleep (or restarted cleanly), healthy,
#      and core.log shows the sleep and wake events the app forwarded
#
# It only touches the core's LaunchAgent; your data folder is left as it is.
set -euo pipefail

app="/Applications/LocalAIAssistant.app"
after_wake=0
while [ $# -gt 0 ]; do
    case "$1" in
        --app) shift; app="${1:?--app needs a path}" ;;
        --after-wake) after_wake=1 ;;
        -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done
[ "$(uname -s)" = Darwin ] || { echo "macOS only" >&2; exit 1; }

label="com.localaiassistant.core"
target="gui/$(id -u)/$label"
core="$app/Contents/MacOS/lai-core"
base="${LAI_BASE_DIR:-$HOME/Library/Application Support/LocalAIAssistant}"
state_file="$base/run/lifecycle-check.pid"
pass=0 fail=0
ok() { echo "  pass  $*"; pass=$((pass + 1)); }
bad() { echo "  FAIL  $*"; fail=$((fail + 1)); }

core_pid() { launchctl print "$target" 2>/dev/null | awk '/^\tpid = /{print $3; exit}'; }
healthy() {
    # Not `... | grep -q`: under `set -o pipefail` grep -q exits at the first match and the
    # writer's SIGPIPE (141) would turn a healthy core into a failure.
    local out
    out="$("$core" health --timeout 10 2>/dev/null)" || return 1
    grep -q '"status": *"ok"' <<<"$out"
}
wait_pid() {  # wait for a running core whose pid differs from $1
    local old="$1" deadline=$((SECONDS + ${2:-20})) pid
    while [ $SECONDS -lt $deadline ]; do
        pid="$(core_pid || true)"
        if [ -n "$pid" ] && [ "$pid" != "$old" ] && healthy; then echo "$pid"; return 0; fi
        sleep 0.5
    done
    return 1
}
orphans() { pgrep -f 'lai_engines.worker' | while read -r p; do [ "$(ps -o ppid= -p "$p" | tr -d ' ')" = 1 ] && echo "$p"; done; }

[ -x "$core" ] || { echo "no core at $core (install the app or pass --app)" >&2; exit 1; }
launchctl print "$target" >/dev/null 2>&1 || {
    echo "the LaunchAgent is not loaded: start the app once and allow it in Login Items" >&2; exit 1; }

if [ "$after_wake" = 1 ]; then
    echo "after wake"
    pid="$(core_pid || true)"
    if [ -n "$pid" ] && healthy; then ok "core $pid answers after wake"; else bad "core not healthy after wake"; fi
    if [ -f "$state_file" ] && [ "$(cat "$state_file")" = "$pid" ]; then ok "same core process as before sleep"
    else echo "  note  the core process changed across sleep (launchd restarted it); check core.log"; fi
    if grep -q 'core.power' "$base/logs/core.log" 2>/dev/null; then ok "sleep / wake events reached the core"
    else bad "no core.power line in core.log (is the app running?)"; fi
    [ -z "$(orphans)" ] && ok "no orphaned engine worker" || bad "orphaned engine workers: $(orphans | tr '\n' ' ')"
    echo "$pass passed, $fail failed"; exit $((fail > 0))
fi

echo "1. running under launchd"
pid="$(core_pid || true)"
# The file the process really runs: for an agent registered from a bundle launchctl prints only
# `program identifier`, relative to the app.
program=""
[ -z "$pid" ] || program="$(lsof -a -p "$pid" -d txt -Fn 2>/dev/null | awk '/^n.*\/lai-core$/ && !p {p = substr($0, 2)} END {print p}' || true)"
[ -n "$pid" ] && ok "core pid $pid" || bad "launchd shows no running core"
case "$program" in "$app"/*) ok "program is the bundled core ($program)" ;; *) bad "program is ${program:-unknown}" ;; esac
healthy && ok "health ok" || bad "health not ok"

echo "2. crash (SIGKILL) → launchd restarts it"
kill -KILL "$pid"
if new="$(wait_pid "$pid" 30)"; then ok "restarted as $new"; pid="$new"; else bad "not restarted within 30 s"; fi
sleep 2
[ -z "$(orphans)" ] && ok "no orphaned engine worker" || bad "orphaned engine workers: $(orphans | tr '\n' ' ')"

echo "3. clean stop (SIGTERM) → stays stopped"
launchctl kill TERM "$target"
sleep 5
if [ -z "$(core_pid || true)" ]; then ok "stopped and not restarted"; else bad "launchd restarted a cleanly stopped core"; fi
[ ! -e "$base/run/core.sock" ] && ok "socket removed" || bad "socket left behind"
launchctl kickstart "$target"
if pid="$(wait_pid "" 30)"; then ok "kickstart brought it back as $pid"; else bad "kickstart failed"; fi

echo "4. restart (kickstart -k)"
launchctl kickstart -k "$target"
if new="$(wait_pid "$pid" 30)"; then ok "restarted as $new"; pid="$new"; else bad "not restarted"; fi

echo "$pid" > "$state_file"
echo
echo "$pass passed, $fail failed"
echo "Now put the Mac to sleep (Apple menu › Sleep) with the app running, wake it, and run:"
echo "  $0 --after-wake"
exit $((fail > 0))
