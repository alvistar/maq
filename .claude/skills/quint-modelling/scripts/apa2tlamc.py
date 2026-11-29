#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0 OR MIT
# Taken from N-AndGroup/nand-update-agent models/ at 37d11ee; its #n issue numbers refer to that repository.
r"""Rewrite Quint-generated TLA+ (Apalache dialect) into plain TLA+ that tla-mc accepts (#138).

tla-mc 0.3.0 rejects Apalache's infix `:=`, `ApaFoldSet` (a RECURSIVE operator with an operator
argument) and LET-defined lambdas seen from a LET RECURSIVE (ddalton/tla-mc#9). TLC needs none of
this: it runs the module as `quint compile --target tlaplus` prints it. Gate every tla-mc result on
TLC's verdict and distinct-state count: a fold whose result depends on the visiting order agrees
with TLC only while both choose elements in the same order.

Limit: a lambda's captured names come from a scan, not a scope analysis. A name bound anywhere in the
lambda's body (an inner operator's parameter, a LAMBDA's, an `x \in S`) counts as bound in the whole
body. That is exact for Quint's output, where every binder gets a unique suffix (acc_5549, r_5549), so
no name is bound in one place and free in another. Hand-written TLA+ that reuses a bound name as a
free one makes tla-mc stop on an undefined name; it never changes a result (#141 review).

Semantics-preserving, source to source:
  1. `x := e` (Apalache's user-defined infix, defined as `x = e`) -> `x = e`.
  2. EXTENDS Apalache, Variants dropped; the Apalache operators the module uses
     (SetAsFun) are defined in a prelude, with Apalache.tla's definition.
  3. Each `ApaFoldSet(__QUINT_LAMBDAn, v, S)` whose lambda is a LET definition
     becomes `Fold_n(c1, .., ck, v, S)`: a top-level RECURSIVE operator with
     Apalache.tla's ApaFoldSet body (CHOOSE order, as TLC evaluates it), whose
     step `Lam_n(c1, .., ck, acc, x)` is the lambda lifted to the top level;
     c1..ck are the identifiers the lambda captures from its enclosing scope.
     The lifted operators go right before the top-level definition that
     contains the fold, so every name they use is already defined.
Usage: apa2tlamc.py in.tla out.tla
"""
import re
import sys

KEYWORDS = set("""LET IN IF THEN ELSE CASE OTHER CHOOSE EXCEPT DOMAIN UNION SUBSET
TRUE FALSE ENABLED UNCHANGED BOOLEAN LAMBDA RECURSIVE Int Nat Seq Len Append Head Tail
SubSeq Cardinality IsFiniteSet STRING""".split())

src = open(sys.argv[1]).read()

# ---- helpers ----------------------------------------------------------------
def skip_comment(s, i):
    """i at '(*' -> index after the matching '*)' (nested)."""
    d = 0
    while i < len(s):
        if s.startswith("(*", i):
            d += 1; i += 2
        elif s.startswith("*)", i):
            d -= 1; i += 2
            if d == 0:
                return i
        else:
            i += 1
    raise ValueError("unterminated comment")

def string_end(s, i):
    """i at the opening '"' -> index after the closing one; a backslash escapes the next character."""
    i += 1
    while s[i] != '"':
        i += 2 if s[i] == "\\" else 1
    return i + 1

def strip_comments(s, strings=False):
    """s with comments (and, with strings=True, the inside of string literals) blanked; same offsets."""
    out, i = [], 0
    while i < len(s):
        if s.startswith("(*", i):
            j = skip_comment(s, i); out.append(" " * (j - i)); i = j
        elif s.startswith("\\*", i):
            j = s.find("\n", i); j = len(s) if j < 0 else j
            out.append(" " * (j - i)); i = j
        elif s[i] == '"':
            j = string_end(s, i)
            out.append('"' + " " * (j - i - 2) + '"' if strings else s[i:j]); i = j
        else:
            out.append(s[i]); i += 1
    return "".join(out)

def matching_in(s, i):
    """From i (inside a LET definition body), the index of the IN closing the LET."""
    d = 0
    for m in re.finditer(r"\b(LET|IN)\b", s[i:]):
        if m.group(1) == "LET":
            d += 1
        elif m.group(1) == "IN":
            if d == 0:
                return i + m.start()
            d -= 1
    raise ValueError("no IN")

def close_paren(s, i):
    """i just after '(' -> index of the matching ')'."""
    d = 1
    while d:
        c = s[i]
        if c == '"':
            i = string_end(s, i) - 1
        elif c in "([{":
            d += 1
        elif c in ")]}":
            d -= 1
        i += 1
    return i - 1

# ---- 1. := -> = ------------------------------------------------------------
# only the operator: not inside a string literal or a comment
code = strip_comments(src, strings=True)
spots = [m.start() for m in re.finditer(r":=", code)]
n_assign = len(spots)
for at in reversed(spots):
    src = src[:at] + "=" + src[at + 2:]

# ---- 2. EXTENDS and prelude -------------------------------------------------
ext = re.search(r"^EXTENDS (.*)$", src, re.M)
mods = [m.strip() for m in ext.group(1).split(",")]
dropped = [m for m in mods if m in ("Apalache", "Variants")]
kept = [m for m in mods if m not in ("Apalache", "Variants")]
prelude = """EXTENDS {}

\\* apa2tlamc prelude: Apalache.tla's definitions, for tla-mc
SetAsFun(__S) ==
    LET __Dom == {{ __p[1] : __p \\in __S }}
        __Rng == {{ __p[2] : __p \\in __S }}
    IN
    [ __x \\in __Dom |-> CHOOSE __y \\in __Rng: <<__x, __y>> \\in __S ]
""".format(", ".join(kept))
src = src[: ext.start()] + prelude + src[ext.end():]
code = strip_comments(src, strings=True)  # an operator named in a comment or a string is not used
for op in ("Gen(", "Guess(", "Skolem(", "Expand(", "MkSeq(", "FunAsSeq(", "ApaFoldSeqLeft(",
           "Repeat(", "ConstCardinality(", "Variant(", "VariantTag(", "VariantGetUnsafe(",
           "VariantGetOrElse(", "VariantFilter(", "UNIT"):
    # a whole name (UNIT, not UNIT_COST); an operator call may have spaces before its "("
    name_ = op.rstrip("(")
    after = r"\s*\(" if op.endswith("(") else r"(?![A-Za-z0-9_])"
    if re.search(r"(?<![A-Za-z0-9_])" + re.escape(name_) + after, code):
        sys.exit(f"unsupported Apalache operator in input: {op}")

clean = strip_comments(src, strings=True)  # same offsets as src; no LET, IN or name inside a string counts
toplevel = set(re.findall(r"^([A-Za-z_][A-Za-z0-9_]*)\s*(?:\([^)]*\))?\s*==", clean, re.M))
toplevel |= {"sys"}

# ---- 3. folds ---------------------------------------------------------------
lam_def = re.compile(r"(__QUINT_LAMBDA(\d+))\(([^)]*)\)\s*==")
lifted = []  # (insert_at, text, call_start, call_end, call_text)
for m in lam_def.finditer(clean):
    name, n = m.group(1), m.group(2)
    params = [p.strip() for p in m.group(3).split(",")]
    body_start = m.end()
    body_end = matching_in(clean, body_start)
    body = src[body_start:body_end]
    cbody = clean[body_start:body_end]
    # the fold that uses it: right after the IN
    call = re.compile(r"\s*ApaFoldSet\(" + name + r"\s*,").match(clean, body_end + 2)
    if not call:
        sys.exit(f"{name}: its LET is not followed by ApaFoldSet({name}, ..)")
    args_start = call.end()
    args_end = close_paren(clean, args_start)
    # captured identifiers
    # a free name of the body; not a record field (`x.f`, `f |-> e`) and not inside a string
    code_body = cbody
    idents = set(re.findall(r"(?<![A-Za-z0-9_\"\\.])([A-Za-z_][A-Za-z0-9_]*)\b(?!\s*\|->)", code_body))
    inner = set(re.findall(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*(?:\([^)]*\))?\s*==", cbody))
    inner |= set(re.findall(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\\in\b", cbody))
    # the parameters of an operator defined inside the body, and of a LAMBDA, are bound there
    for group in re.findall(r"\b[A-Za-z_][A-Za-z0-9_]*\s*\(([^)]*)\)\s*==", cbody) + \
                 re.findall(r"\bLAMBDA\s+([^:]*):", cbody):
        inner |= {q.strip() for q in group.split(",") if q.strip()}
    caps = sorted(idents - set(params) - toplevel - inner - KEYWORDS)
    for c in caps:  # a captured operator with parameters cannot be passed as a value
        if re.search(r"(?<![A-Za-z0-9_.])" + re.escape(c) + r"\s*\(", code_body):
            sys.exit(f"{name} captures the operator {c}: lift it by hand or extend apa2tlamc.py")
    # the enclosing top-level definition: last top-level def start before the lambda
    starts = [d.start() for d in re.finditer(r"^[A-Za-z_][A-Za-z0-9_]*\s*(?:\([^)]*\))?\s*==", clean[: m.start()], re.M)]
    insert_at = starts[-1]
    # keep the comment block (type annotation) above the definition together with it
    cb = clean.rfind("\n\n", 0, insert_at)
    insert_at = cb + 1 if cb >= 0 else insert_at
    col = body_start - (src.rfind("\n", 0, body_start) + 1)
    F, L = f"Fold_{n}", f"Lam_{n}"
    for taken in (F, L):
        if taken in toplevel:
            sys.exit(f"{taken} is already defined in the module: rename it, or the names apa2tlamc.py defines")
    cs = "".join(c + ", " for c in caps)
    text = (
        f"\\* apa2tlamc: {name} lifted (captures: {', '.join(caps) or 'none'})\n"
        f"{L}({cs}{params[0]}, {params[1]}) ==\n{' ' * col}{body.rstrip()}\n\n"
        f"RECURSIVE {F}({', '.join(['_'] * (len(caps) + 2))})\n"
        f"{F}({cs}__v{n}, __S{n}) ==\n"
        f"    IF __S{n} = {{}} THEN __v{n}\n"
        f"    ELSE LET __w{n} == CHOOSE __x{n} \\in __S{n}: TRUE IN\n"
        f"         {F}({cs}{L}({cs}__v{n}, __w{n}), __S{n} \\ {{__w{n}}})\n\n"
    )
    lifted.append((insert_at, text, call.start(), args_end + 1,
                   f" {F}({cs}{src[args_start:args_end]})"))
    print(f"{name}: params {params}, captures {caps}", file=sys.stderr)

# apply edits back to front
edits = []
for ins, text, cs_, ce, ct in lifted:
    edits.append((cs_, ce, ct))
    edits.append((ins, ins, text))
for a, b, t in sorted(edits, key=lambda e: (e[0], e[1]), reverse=True):
    src = src[:a] + t + src[b:]
if re.search(r"(?<![A-Za-z0-9_])ApaFoldSet(?![A-Za-z0-9_])", strip_comments(src, strings=True)):
    sys.exit("an ApaFoldSet was not rewritten")
open(sys.argv[2], "w").write(src)
print(f"rewrote {n_assign} ':=', dropped EXTENDS {dropped}, lifted {len(lifted)} folds", file=sys.stderr)
