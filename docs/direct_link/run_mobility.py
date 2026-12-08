#!/usr/bin/env python3
"""Run TLC on DirectPathMobility.tla (gap 4) per scenario.

    python3 docs/direct_link/run_mobility.py OUTDIR [--only REGEX]

Each scenario is one configuration of the established path: both NATs'
mapping and filtering, the wire, A's move, the gap-4 rules (Roam, RePunch),
the attacker, and the plants. TLC runs with -continue; every violated
invariant or action property is listed, and the outcome of each settled
state after the move (direct-roamed, repunch, relayed) is counted.
Results: OUTDIR/mobility.json and OUTDIR/mobility-matrix.md.

TLC: through the caller's scheduler wrapper; nice -n 19 ionice -c3,
-Xmx3g, -workers 2.
"""
import collections
import itertools
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
JAR = os.path.expanduser("~/.cache/ciris-kernel/tla2tools-1.7.4.jar")
CAP_SECS = 900

SAFETY = "InvProbe RecordOutcome"
BASE = dict(MAPA="EIM", MAPB="EIM", FILTA="APDF", FILTB="APDF", HELLOA="TRUE", HELLOB="TRUE",
            MOVE="rebind", ROAM="TRUE", REPUNCH="TRUE", ONPATH="FALSE", RAWPLANT="FALSE",
            NOVALPLANT="FALSE", MAXPORT="3", EVEBUDGET="2", INVS=SAFETY,
            PROPS="Settles")
TMPL = """CONSTANTS
    MapA = "@MAPA@"
    MapB = "@MAPB@"
    FiltA = "@FILTA@"
    FiltB = "@FILTB@"
    HelloA = @HELLOA@
    HelloB = @HELLOB@
    Move = "@MOVE@"
    Roam = @ROAM@
    RePunch = @REPUNCH@
    OnPath = @ONPATH@
    RoamRawPlant = @RAWPLANT@
    NoValidationPlant = @NOVALPLANT@
    MaxPort = @MAXPORT@
    EveBudget = @EVEBUDGET@
SPECIFICATION Spec
INVARIANTS @INVS@
ACTION_CONSTRAINT ActProbe
PROPERTIES @PROPS@
CHECK_DEADLOCK FALSE
"""
MAPS = ["EIM", "EDM"]
FILTS = ["EIF", "ADF", "APDF"]


def scenarios():
    # The matrix: every NAT pair, both moves, the gap-4 rules on the HMAC wire.
    for move in ["rebind", "netchange"]:
        for ma, fa, mb, fb in itertools.product(MAPS, FILTS, MAPS, FILTS):
            yield f"rules-{move}-{ma}-{fa}--{mb}-{fb}", dict(MOVE=move, MAPA=ma, FILTA=fa, MAPB=mb, FILTB=fb)
    # Today (1af9a23): no roaming, no re-punch, raw wire.
    today = dict(ROAM="FALSE", REPUNCH="FALSE", HELLOA="FALSE", HELLOB="FALSE")
    for move in ["rebind", "netchange"]:
        for fb in FILTS:
            yield f"today-{move}-EIM-APDF--EIM-{fb}", dict(today, MOVE=move, FILTB=fb)
        yield f"roam-only-{move}-EIM-APDF--EIM-APDF", dict(MOVE=move, REPUNCH="FALSE")
        yield f"repunch-only-{move}-EIM-APDF--EIM-EIF", dict(MOVE=move, ROAM="FALSE", FILTB="EIF")
    # The attacker on the path (safety only: it may starve liveness).
    atk = dict(ONPATH="TRUE", PROPS="")
    for move in ["none", "rebind"]:
        for fb in ["EIF", "APDF"]:
            yield f"attack-rules-mac-{move}-{fb}", dict(atk, MOVE=move, FILTB=fb)
            yield f"attack-today-raw-{move}-{fb}", dict(atk, **today, MOVE=move, FILTB=fb)
            # Plants: each must violate its property.
            yield f"plant-roam-raw-{move}-{fb}", dict(atk, MOVE=move, FILTB=fb, HELLOA="FALSE",
                                                      HELLOB="FALSE", RAWPLANT="TRUE")
            yield f"plant-no-validation-{move}-{fb}", dict(atk, MOVE=move, FILTB=fb, NOVALPLANT="TRUE")
    # The authenticated wire alone (no roaming): replay is closed.
    yield "attack-mac-noroam-rebind-APDF", dict(atk, MOVE="rebind", ROAM="FALSE", REPUNCH="FALSE")


def cfg_text(params):
    p = dict(BASE, **params)
    text = TMPL
    for k, v in p.items():
        text = text.replace(f"@{k}@", v)
    assert "@" not in text, text
    return text


def run(out, name, params):
    cfg = os.path.join(out, name + ".cfg")
    open(cfg, "w").write(cfg_text(params))
    log = os.path.join(out, name + ".log")
    meta = os.path.join(out, "st_" + name)
    cmd = ["timeout", str(CAP_SECS), "nice", "-n", "19", "ionice", "-c3", "java", "-Xmx3g",
           "-XX:+UseParallelGC", "-cp", JAR, "tlc2.TLC", "-workers", "2",
           "-metadir", meta, "-config", cfg, "MobilityMatrix.tla"]
    counts = collections.Counter()
    viol = set()
    with open(log, "w") as fh:
        proc = subprocess.Popen(cmd, cwd=out, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        for line in proc.stdout:
            m = re.search(r'<<"OUTCOME", "([^"]+)">>', line)
            v = re.search(r'<<"VIOLATED", "([^"]+)">>', line)
            if m:
                counts[m.group(1)] += 1
            elif v:
                viol.add(v.group(1))
            else:
                fh.write(line)
        proc.wait()
        fh.write("OUTCOME_COUNTS " + json.dumps(counts) + "\n")
    shutil.rmtree(meta, ignore_errors=True)
    text = open(log).read()
    viol |= set(re.findall(r"Invariant (\w+) is violated", text))
    viol |= set(re.findall(r"Action property (\w+) is violated", text))
    if "Temporal properties were violated" in text:
        viol.add("Settles")
    m = re.findall(r"([\d,]+) states generated, ([\d,]+) distinct states found", text)
    depth = re.findall(r"depth of the complete state graph search is (\d+)", text)
    errors = re.findall(r"^Error: (?!Invariant|Action property|The behavior|The error|Temporal|The following)(.*)$",
                        text, re.M)
    return dict(params=params, violated=sorted(viol),
                generated=int(m[-1][0].replace(",", "")) if m else None,
                distinct=int(m[-1][1].replace(",", "")) if m else None,
                depth=int(depth[-1]) if depth else None,
                complete=("Model checking completed" in text or "0 states left on queue" in text) and not errors, outcomes=dict(counts), errors=errors[:3])


def table(results):
    lines = ["| scenario | outcomes after the move (settled states) | violated | states (distinct) | depth | run |",
             "|---|---|---|---|---|---|"]
    for name, r in results.items():
        oc = ", ".join(f"{k} x{v}" for k, v in sorted(r["outcomes"].items())) or "-"
        lines.append(f"| {name} | {oc} | {', '.join(r['violated']) or 'none'} | "
                     f"{r['generated']} ({r['distinct']}) | {r['depth']} | "
                     f"{'complete' if r['complete'] else 'PARTIAL ' + str(r['errors'][:1])} |")
    return "\n".join(lines) + "\n"


def main():
    out = sys.argv[1]
    only = sys.argv[sys.argv.index("--only") + 1] if "--only" in sys.argv else None
    os.makedirs(out, exist_ok=True)
    for f in ("DirectPathMobility.tla", "MobilityMatrix.tla"):
        shutil.copy(os.path.join(HERE, f), out)
    path = os.path.join(out, "mobility.json")
    results = json.load(open(path)) if os.path.exists(path) else {}
    for name, params in scenarios():
        if only and not re.search(only, name):
            continue
        results[name] = run(out, name, params)
        r = results[name]
        print(name, r["distinct"], r["depth"], r["outcomes"], r["violated"], r["errors"][:1], flush=True)
        json.dump(results, open(path, "w"), indent=1)
    open(os.path.join(out, "mobility-matrix.md"), "w").write(table(results))


if __name__ == "__main__":
    main()
