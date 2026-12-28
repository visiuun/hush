#!/usr/bin/env python3
"""Turns LibreHardwareMonitor's motherboard rules into assets/boards/lhm.json (header and sensor names).

    python scripts/lhm_boards.py [commit-or-branch]

LHM keeps its board knowledge in C# `switch` statements. This walks them once per board and
controller and keeps the names of fan headers and temperatures, and nothing else: no control,
pump or calibration rule is taken from LHM. Names that LHM gives differently for the tachometer
and the PWM output of one index are dropped and listed on stderr, and so are boards that the
last list had and this one doesn't. Only the Python standard library is needed.

Temperatures are stored under Hush's own sensor keys. LHM numbers them, and what a number means
depends on the controller: on Nuvoton chips it is looked up in LHM's source table (Nct677X.cs),
on the others the numbers are registers that Hush reads in the same order (see src/hw).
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
SLOTS = 32

# Hush's key for a Nuvoton temperature source (source_name in src/hw/nct.rs). The chipset
# sources are left out: Hush has one key for all four.
SOURCES = {
    "SYSTIN": "systin",
    "CPUTIN": "cputin",
    "AUXTIN0": "auxtin0",
    "AUXTIN1": "auxtin1",
    "AUXTIN2": "auxtin2",
    "AUXTIN3": "auxtin3",
    "AUXTIN4": "auxtin4",
    "SMBUSMASTER0": "tsi0",
    "SMBUSMASTER1": "tsi1",
    "TSENSOR": "tsensor",
    "PECI_0": "peci0",
    "PECI_1": "peci1",
    "BYTE_TEMP0": "byte0",
    "BYTE_TEMP1": "byte1",
}
# NCT6701D: Hush reads fixed registers (NCT6701D_TEMPS).
REGISTERS_6701 = {0x490: "systin", 0x491: "vrm", 0x409: "cpu_package", 0x4F4: "cpu_board"}
# NCT668x: seven registers from 0x100 on (EC_TEMPS).
EC_KEYS = ["cpu", "system", "mos", "pch", "socket", "pcie1", "m2_1"]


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


def slots(nct, chip):
    """Hush's sensor key for each of LHM's temperature numbers on this controller."""
    if chip.startswith("IT"):
        return {i: f"temp{i + 1}" for i in range(7)}
    if chip.startswith(("NCT668",)):
        return {i: k for i, k in enumerate(EC_KEYS)}
    # The switch that fills temperaturesSources: the group with this chip's label, or default.
    start = nct.index("switch (chip)", nct.index("new List<TemperatureSourceData>()"))
    p = Parser(nct)
    p.i = start
    groups = p.statement()[2]
    body = next((b for labels, b in groups if f"Chip.{chip}" in labels), None) or next(b for labels, b in groups if None in labels)
    text = next(s[1] for s in body if s[0] == "expr" and "AddRange" in s[1])
    rows = re.findall(r"new\((null|SourceNct67Xxd\.(\w+)), (0x[0-9A-Fa-f]+|0)", text)
    if len(rows) < 7:
        raise SystemExit(f"{chip}: can't read LHM's temperature sources")
    if chip == "NCT6701D":
        return {i: REGISTERS_6701[int(reg, 16)] for i, (_, _, reg) in enumerate(rows) if int(reg, 16) in REGISTERS_6701}
    return {i: SOURCES[src] for i, (_, src, _) in enumerate(rows) if src in SOURCES}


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
        self.fans, self.controls, self.temps = {}, {}, {}
        # Models that any rule on the way asked about. Every other model takes the same way.
        self.asked = set()

    def result(self):
        return self.fans, self.controls, self.temps

    def cond(self, c):
        self.asked.update(re.findall(r"Model\.(\w+)", c))
        if m := re.fullmatch(r"([\w.]+)\s+is\s+(not\s+)?(?:\(([^()]*)\)|([\w.]+))", c.strip()):
            value = str(self.loop) if m[1] == "i" and self.loop is not None else self.env.get(m[1])
            if value is None:
                raise Unknown(c)
            return (value in [x.strip() for x in re.split(r"\bor\b", m[3] or m[4])]) != bool(m[2])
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
        if m := re.fullmatch(r'([^?"]+)\?\s*("[^"]*")\s*:\s*("[^"]*")', e):
            return self.name(m[2] if self.cond(m[1].strip()) else m[3])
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
            # Runs past the real count; the extra headers and sensors are dropped later.
            for i in range(SLOTS):
                self.loop = i
                self.exec(s[2])
            self.loop = None
        elif kind == "switch":
            value = str(self.loop) if s[1] == "i" else self.env.get(s[1])
            if s[1] == "model":
                self.asked.update(re.findall(r"Model\.(\w+)", " ".join(x for labels, _ in s[2] for x in labels if x)))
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
        elif m := re.fullmatch(r"t\.Add\(new Temperature\((.*),\s*(\w+)\)\)", e, re.S):
            index = self.loop if m[2] == "i" else int(m[2])
            if n := self.name(m[1]):
                self.temps.setdefault(index, []).append(n)
        elif m := re.fullmatch(r"(?:string\[\] )?(\w+) = \[(.*)\]", e, re.S):
            self.arrays[m[1]] = re.findall(r'"([^"]*)"', m[2])
        elif m := re.match(r"(Get\w+Configurations?\w*)\(", e):
            self.call(m[1])
        elif re.match(r"[fct]\.", e):
            raise Unknown(e)


def tidy(name):
    name = re.sub(r"\s+", " ", (name or "").replace("#", "")).strip()
    generic = not name or name == "Unused" or re.fullmatch(r"Fan( Control)? ?\d+|.* (0|-\d+)", name)
    return None if generic else name


def tidy_temp(names):
    """A name that says more than a number or a pin, or None. Conflicting names count as none."""
    found = {re.sub(r"\s+", " ", n.replace("#", "").replace("_", " ")).strip() for n in names}
    if len(found) != 1:
        return None
    name = found.pop()
    if not name or re.fullmatch(r"(Unknown |Auxiliary )?(Temperature|Index)? ?\d*|(Aux|SMBus|PECI|Virtual|Agent|Device|Byte|Spare|T\d).*", name, re.I):
        return None
    # "CPU" alone is Hush's own reading from the processor; this one is the board's.
    return {"CPU": "CPU (Board)", "T Sensor": "T-Sensor"}.get(name, name)


def same(name):
    return name.lower().replace("system fan", "chassis fan")


def main():
    ref = sys.argv[1] if len(sys.argv) > 1 else "master"
    commit = json.loads(fetch(f"https://api.github.com/repos/{REPO}/commits/{ref}"))
    sha, updated = commit["sha"], commit["commit"]["committer"]["date"]
    raw = f"https://raw.githubusercontent.com/{REPO}/{sha}/{BASE}"
    ident, src, nct = (strip_comments(fetch(raw + f)) for f in ("Identification.cs", "SuperIOHardware.cs", "Lpc/Nct677X.cs"))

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
        unknown = {v: run(chip, v, "Unknown") for v in vendors}
        generic = {v: r.result() for v, r in unknown.items()}
        keys = slots(nct, chip)
        for board, model in boards.items():
            if model not in used:
                continue
            found = []
            for v in vendors:
                if model not in unknown[v].asked:
                    continue
                try:
                    r = run(chip, v, model)
                except Unknown as e:
                    notes.append(f"{board}: skipped, can't evaluate {e}")
                    continue
                if r.result() != generic[v]:
                    found.append((v, r))
            if not found:
                continue
            if any(r.result() != found[0][1].result() for _, r in found):
                notes.append(f"{board}: skipped, rules for several vendors")
                continue
            v, r = found[0]
            names = []
            own_fans = (r.fans, r.controls) != generic[v][:2]
            for i in range(HEADERS if own_fans else 0):
                fan, control = tidy(r.fans.get(i)), tidy(r.controls.get(i))
                if fan and control and same(fan) != same(control):
                    notes.append(f"{board} [{i}]: dropped, tachometer '{fan}' but PWM '{control}'")
                    fan = control = None
                names.append(fan or control)
            while names and names[-1] is None:
                names.pop()
            temps = {}
            if r.temps != generic[v][2]:
                temps = {k: n for i, k in keys.items() if (n := tidy_temp(r.temps.get(i, [])))}
                # One name for two sensors tells nobody which is which.
                twice = {n for n in temps.values() if list(temps.values()).count(n) > 1}
                for n in sorted(twice):
                    notes.append(f"{board}: temperature name '{n}' dropped, given to several sensors")
                temps = {k: n for k, n in sorted(temps.items()) if n not in twice}
            if names or temps:
                out.setdefault((board, tuple(names), tuple(temps.items())), []).append(chip)

    out = [
        {"board": b, "chips": chips, "fans": names} | ({"temps": dict(temps)} if temps else {})
        for (b, names, temps), chips in sorted(out.items(), key=lambda x: (x[0][0].lower(), x[1]))
    ]
    if OUT.exists():
        before = {b["board"] for b in json.loads(OUT.read_text(encoding="utf-8"))["boards"]}
        notes += [f"{b}: GONE, the last list had it" for b in before - {b["board"] for b in out}]
    print("\n".join(sorted(set(notes))), file=sys.stderr)
    print(f"{len(out)} layouts for {len({b['board'] for b in out})} boards from {sha}", file=sys.stderr)
    OUT.parent.mkdir(parents=True, exist_ok=True)
    head = {
        "notice": "Fan header and temperature names extracted by scripts/lhm_boards.py from LibreHardwareMonitor. "
        "This file is subject to the terms of the Mozilla Public License, v. 2.0 (http://mozilla.org/MPL/2.0/).",
        "source": f"https://github.com/{REPO}/tree/{sha}/{BASE}",
        # When LHM made that commit. Hush uses a downloaded copy only if it is newer than its own.
        "updated": updated,
    }
    rows = ",\n".join("    " + json.dumps(b, ensure_ascii=False) for b in out)
    OUT.write_text(json.dumps(head, indent=2)[:-2] + ',\n  "boards": [\n' + rows + "\n  ]\n}\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
