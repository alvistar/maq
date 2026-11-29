#!/bin/sh
# Check the models with tla-mc: one compile, then each scenario and each rule turned off.
#   ./check.sh            every row below; exit 1 when a row's verdict differs
# Needs quint (mise) and the formal-verification plugin of alvistar-skills, whose quint-modelling skill
# holds tlamc.sh (run its `install` once per machine). TLAMC_SH overrides the script's path.
set -u
here=$(cd "$(dirname "$0")" && pwd)
tlamc=${TLAMC_SH:-$(python3 -I -c '
import json, os, sys
path = os.path.expanduser("~/.claude/plugins/installed_plugins.json")
try:
    rows = json.load(open(path)).get("plugins", {}).get("formal-verification@alvistar-skills", [])
except (OSError, ValueError):
    rows = []
for row in rows:
    print(os.path.join(row["installPath"], "skills/quint-modelling/scripts/tlamc.sh"))
    break
')}
if [ ! -x "$tlamc" ]; then
    echo "check.sh: tlamc.sh not found; install the plugin: claude plugin install formal-verification@alvistar-skills" >&2
    exit 2
fi
work=$(mktemp -d "${TMPDIR:-/tmp}/maq-models-XXXXXX")
trap 'rm -rf "$work"' EXIT
"$tlamc" compile "$here" control.qnt "$work/control" initControl step safe "${QUINT_PORT:-18240}" || exit 1
failed=0
# invariant, rules off, expected verdict, why
while read -r inv off want why; do
    [ -z "$inv" ] && continue
    got=$("$tlamc" check "$work/control" "$work/run-$inv-$off" initControl step "$inv" "$off")
    states=$(grep -o '[0-9]* distinct states found' "$work/run-$inv-$off/out" | head -n 1)
    if [ "$got" = "$want" ]; then mark=ok; else mark=FAIL; failed=1; fi
    printf '%-4s %-13s off=%-12s %-6s (%s) %s\n' "$mark" "$inv" "$off" "$got" "$states" "$why"
    [ "$mark" = FAIL ] && tail -n 20 "$work/run-$inv-$off/out"
done <<'ROWS'
safe none holds the contract keeps reservations, the kill interval and progress
safe EXPIRY cex without expiry one paused client stalls the others
safe KILL_HOLD cex without the hold a late kill lands inside the kill interval
safe CLIENT_CHECK holds the client check is defence in depth, not needed for safe
noLateSignal none cex the residual window: a client paused after its check signals late
ROWS
exit "$failed"
