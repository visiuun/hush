#!/usr/bin/env python3
"""Turns LibreHardwareMonitor's motherboard rules into assets/boards/lhm.json (fan header names).

    python scripts/lhm_boards.py [commit-or-branch]

LHM keeps its board knowledge in C# `switch` statements. This walks them once per board and
controller and keeps the fan header names, and nothing else: no control, pump or calibration
rule is taken from LHM. Names that LHM gives differently for the tachometer and the PWM output
of one index are dropped and listed on stderr. Only the Python standard library is needed.
"""

import json
import re
import sys
import urllib.request
from pathlib import Path

REPO = "LibreHardwareMonitor/LibreHardwareMonitor"
BASE = "LibreHardwareMonitorLib/Hardware/Motherboard/"
OUT = Path(__file__).resolve().parent.parent / "assets" / "boards" / "lhm.json"

# Controllers Hush has a driver for. Their header order is the same as LHM's (see src/hw).
CHIPS = """
NCT6779D NCT6791D NCT6792D NCT6793D NCT6795D NCT6796D NCT6796DR NCT6797D NCT6798D NCT6799D NCT6701D
NCT6683D NCT6686D NCT6687D NCT6687DR
IT8613E IT8620E IT8625E IT8628E IT8631E IT8638E IT8655E IT8665E IT8686E IT8688E IT8689E IT8696E
IT8721F IT8728F IT8772E IT8792E IT87952E
""".split()
HEADERS = 8


def fetch(url):
    with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "python"})) as r:
        return r.read().decode("utf-8-sig")


def strip_comments(s):
    return re.sub(r'("(?:\\.|[^"\\])*")|//[^\n]*|/\*.*?\*/', lambda m: m.group(1) or "", s, flags=re.S)


class Parser:
    """Just enough C# for the configuration methods."""

    def __init__(self, s):
        self.s, self.i = s, 0

    def ws(self):
        while self.i < len(self.s) and self.s[self.i].isspace():
            self.i += 1

    def word(self, w):
        self.ws()
        if re.match(re.escape(w) + (r"\b" if w[-1].isalpha() else ""), self.s[self.i :]):
            self.i += len(w)
            return True
        return False

    def until(self, stops):
        """Text up to a top-level stop character, which is consumed."""
        start, depth = self.i, 0
        while True:
            c = self.s[self.i]
            if c == '"':
                self.i = re.compile(r'"(?:\\.|[^"\\])*"').match(self.s, self.i).end()
                continue
            if depth == 0 and c in stops:
                self.i += 1
                return self.s[start : self.i - 1].strip()
            depth += (c in "([{") - (c in ")]}")
            self.i += 1

    def parens(self):
        assert self.word("("), self.s[self.i : self.i + 60]
        return self.until(")")

    def block(self):
        out = []
        while not self.word("}"):
            out.append(self.statement())
        return out

    def statement(self):
        if self.word("{"):
            return ("block", self.block())
        if self.word("switch"):
            subject = self.parens()
            assert self.word("{")
            groups = []
            while not self.word("}"):
                labels = []
                while True:
                    if self.word("case"):
                        labels.append(self.until(":"))
                    elif self.word("default"):
                        self.until(":")
                        labels.append(None)
                    else:
                        break
                body = []
                while True:
                    self.ws()
                    if re.match(r"case\b|default\s*:|\}", self.s[self.i :]):
                        break
                    body.append(self.statement())
                groups.append((labels, body))
            return ("switch", subject, groups)
        if self.word("if"):
            cond, then = self.parens(), self.statement()
            return ("if", cond, then, self.statement() if self.word("else") else None)
        if self.word("for"):
            return ("for", self.parens(), self.statement())
        return ("expr", self.until(";"))


class Break(Exception):
    pass


class Unknown(Exception):
    """A rule this converter can't evaluate."""


def method(src, name):
    m = re.search(r"private static void " + name + r"\s*\(", src)
    p = Parser(src)
    p.i = m.end()
    params = [x.split()[-1] for x in p.until(")").split(",")]
    assert p.word("{")
    return params, p.block()


class Run:
    def __init__(self, src, cache, chip, vendor, model):
        self.src, self.cache = src, cache
        self.env = {"superIO.Chip": "Chip." + chip, "manufacturer": "Manufacturer." + vendor, "model": "Model." + model}
        self.arrays, self.loop = {}, None
        self.fans, self.controls = {}, {}

    def cond(self, c):
        parts = [x.strip() for x in re.split(r"\|\|", c)]
        hits = []
        for p in parts:
            m = re.fullmatch(r"([\w.]+)\s*(==|!=)\s*([\w.]+)", p)
            if not m or m[1] not in self.env:
                raise Unknown(c)
            hits.append((self.env[m[1]] == m[3]) == (m[2] == "=="))
        return any(hits)

    def matches(self, label, value):
        pattern, _, when = label.partition(" when ")
        options = [p.strip() for p in pattern.split(" or ")]
        return value in options and (not when or self.cond(when))

    def name(self, e):
        i = self.loop
        e = e.strip()
        if m := re.fullmatch(r'"([^"]*)"', e):
            return m[1]
        if m := re.fullmatch(r"(\w+)\[i\]", e):
            a = self.arrays[m[1]]
            return a[i] if i < len(a) else None
        if m := re.fullmatch(r'"([^"]*)"\s*\+\s*\(?i(?:\s*\+\s*(\d+))?\)?', e):
            return m[1] + str(i + int(m[2] or 0))
        if m := re.fullmatch(r'\$"([^"{]*)\{i(?:\s*-\s*(\d+))?\}"', e):
            return m[1] + str(i - int(m[2] or 0))
        raise Unknown(e)

    def call(self, name):
        if name not in self.cache:
            self.cache[name] = method(self.src, name)
        self.body(self.cache[name][1])

    def body(self, stmts):
        for s in stmts:
            self.exec(s)

    def exec(self, s):
        kind = s[0]
        if kind == "block":
            self.body(s[1])
        elif kind == "if":
            if self.cond(s[1]):
                self.exec(s[2])
            elif s[3]:
                self.exec(s[3])
        elif kind == "for":
            for i in range(HEADERS):
                self.loop = i
                self.exec(s[2])
            self.loop = None
        elif kind == "switch":
            value = str(self.loop) if s[1] == "i" else self.env.get(s[1])
            if value is None:
                raise Unknown("switch " + s[1])
            hit = next((b for labels, b in s[2] if any(x is not None and self.matches(x, value) for x in labels)), None)
            if hit is None:
                hit = next((b for labels, b in s[2] if None in labels), [])
            try:
                self.body(hit)
            except Break:
                pass
        else:
            self.expr(s[1])

    def expr(self, e):
        if e == "break":
            raise Break
        if m := re.fullmatch(r"([fc])\.Add\(new (?:Fan|Control)\((.*),\s*(\w+)\)\)", e, re.S):
            index = self.loop if m[3] == "i" else int(m[3])
            if index < HEADERS and (n := self.name(m[2])):
                (self.fans if m[1] == "f" else self.controls)[index] = n
        elif m := re.fullmatch(r"(?:string\[\] )?(\w+) = \[(.*)\]", e, re.S):
            self.arrays[m[1]] = re.findall(r'"([^"]*)"', m[2])
        elif m := re.match(r"(Get\w+Configurations?\w*)\(", e):
            self.call(m[1])
        elif re.match(r"[fc]\.", e):
            raise Unknown(e)


def tidy(name):
    name = re.sub(r"\s+", " ", (name or "").replace("#", "")).strip()
    generic = not name or name == "Unused" or re.fullmatch(r"Fan( Control)? ?\d+|.* (0|-\d+)", name)
    return None if generic else name


def same(name):
    return name.lower().replace("system fan", "chassis fan")


def main():
    ref = sys.argv[1] if len(sys.argv) > 1 else "master"
    commit = json.loads(fetch(f"https://api.github.com/repos/{REPO}/commits/{ref}"))
    sha, updated = commit["sha"], commit["commit"]["committer"]["date"]
    raw = f"https://raw.githubusercontent.com/{REPO}/{sha}/{BASE}"
    ident, src = (strip_comments(fetch(raw + f)) for f in ("Identification.cs", "SuperIOHardware.cs"))

    # A board name can be listed more than once; the first one wins in C#.
    boards, pending = {}, []
    for m in re.finditer(r'name\.(\w+)\("([^"]+)"|return Model\.(\w+);', ident):
        if m[3]:
            for how, n in pending:
                if how == "Equals":
                    boards.setdefault(n, m[3])
            pending = []
        else:
            pending.append((m[1], m[2]))
    vendors = sorted(set(re.findall(r"Manufacturer\.(\w+)", src)))

    cache, out, notes = {}, {}, []

    def run(chip, vendor, model):
        r = Run(src, cache, chip, vendor, model)
        r.call("GetBoardSpecificConfiguration")
        return r

    used = set(re.findall(r"Model\.(\w+)", src))
    for chip in CHIPS:
        if f"Chip.{chip}" not in src:
            print(f"{chip}: not in LHM", file=sys.stderr)
            continue
        generic = {v: (lambda r: (r.fans, r.controls))(run(chip, v, "Unknown")) for v in vendors}
        for board, model in boards.items():
            if model not in used:
                continue
            found = []
            for v in vendors:
                try:
                    r = run(chip, v, model)
                except Unknown as e:
                    notes.append(f"{board}: skipped, can't evaluate {e}")
                    continue
                if (r.fans, r.controls) != generic[v]:
                    found.append((v, r))
            if not found:
                continue
            if len(found) > 1:
                notes.append(f"{board}: skipped, rules for several vendors")
                continue
            v, r = found[0]
            names = []
            for i in range(HEADERS):
                fan, control = tidy(r.fans.get(i)), tidy(r.controls.get(i))
                if fan and control and same(fan) != same(control):
                    notes.append(f"{board} [{i}]: dropped, tachometer '{fan}' but PWM '{control}'")
                    fan = control = None
                names.append(fan or control)
            while names and names[-1] is None:
                names.pop()
            if names:
                out.setdefault((board, tuple(names)), []).append(chip)

    out = [{"board": b, "chips": chips, "fans": names} for (b, names), chips in sorted(out.items(), key=lambda x: (x[0][0].lower(), x[1]))]
    print("\n".join(sorted(set(notes))), file=sys.stderr)
    print(f"{len(out)} layouts for {len({b['board'] for b in out})} boards from {sha}", file=sys.stderr)
    OUT.parent.mkdir(parents=True, exist_ok=True)
    head = {
        "notice": "Fan header names extracted by scripts/lhm_boards.py from LibreHardwareMonitor. "
        "This file is subject to the terms of the Mozilla Public License, v. 2.0 (http://mozilla.org/MPL/2.0/).",
        "source": f"https://github.com/{REPO}/tree/{sha}/{BASE}",
        # When LHM made that commit. Hush uses a downloaded copy only if it is newer than its own.
        "updated": updated,
    }
    rows = ",\n".join("    " + json.dumps(b, ensure_ascii=False) for b in out)
    OUT.write_text(json.dumps(head, indent=2)[:-2] + ',\n  "boards": [\n' + rows + "\n  ]\n}\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
