# SPDX-License-Identifier: Apache-2.0 OR MIT
# Turn the TLA+ module that `quint compile --target tlaplus` prints into one TLC can start from any init (#124).
# Taken from N-AndGroup/nand-update-agent models/ at 37d11ee; its #n issue numbers refer to that repository.
#   awk -f unprime-inits.awk compiled.out >main.tla
# Apalache prints every init* operator but the one given to --init as an action, `sys' := e`; TLC wants an
# initial predicate, `sys = e`. A definition is a paragraph (its type comment, then `name == body`) and the
# indented paragraphs after it, so in every definition of an init* this rewrites `sys' :=` to `sys =`. Text
# before the module header (Quint and Apalache log lines) is dropped. Exit 1, and no output, when:
#   - there is no module header;
#   - an init* definition still holds a prime after the rewrite;
#   - an operator other than an init* or q_init names an init* operator: a step that calls an init would
#     lose its primes.
BEGIN { RS = ""; ORS = "\n\n" }
!started {
  i = index($0, "---- MODULE")
  if (i == 0) next
  started = 1
  $0 = substr($0, i)
}
# an indented paragraph continues the definition before it
n > 0 && /^[ \t]/ { out[n] = out[n] "\n\n" $0; next }
{ out[++n] = $0 }
END {
  if (!started) { print "unprime-inits: no module header" >"/dev/stderr"; exit 1 }
  for (k = 1; k <= n; k++) {
    name = ""
    if (match(out[k], /(^|\n)[A-Za-z_][A-Za-z0-9_]*(\([^)]*\))? ==/)) {
      name = substr(out[k], RSTART, RLENGTH)
      sub(/^\n/, "", name); sub(/[( ].*$/, "", name)
    }
    if (name ~ /^init/) {
      gsub(/sys'[[:space:]]*:=/, "sys =", out[k])
      if (index(out[k], "sys'") > 0) { print "unprime-inits: " name " still holds a prime" >"/dev/stderr"; bad = 1 }
    } else if (name != "q_init") {
      code = out[k]
      gsub(/"[^"]*"/, "", code)                  # string literals such as "init"
      gsub(/\(\*[^*]*\*\)/, "", code)            # type comments
      if (match(code, /(^|[^A-Za-z0-9_])init[A-Za-z0-9_]*([^A-Za-z0-9_]|$)/)) {
        print "unprime-inits: " name " names an init operator" >"/dev/stderr"; bad = 1
      }
    }
  }
  if (bad) exit 1
  for (k = 1; k <= n; k++) print out[k]
}
