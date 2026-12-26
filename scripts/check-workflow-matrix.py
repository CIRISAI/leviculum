#!/usr/bin/env python3
"""Every `matrix.KEY` a GitHub workflow job reads is a key of its matrix.

GitHub evaluates a key that is not there to nothing, and says nothing:
`punch-probe.yml` read `matrix.attempts`, which no row had, so an override
that looked wired never applied (leviculum#123).

The files are read as text, without a YAML parser, which a runner may not
have. A computed matrix (`matrix: ${{ fromJSON(...) }}`) is not judged.

Exit 0 = every read has its key.
Exit 1 = one has not, or the fixture below did not behave.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FIXTURE = """\
jobs:
  rows:
    strategy:
      matrix:
        include:
          - { os: a, target: b }
    env:
      OS: ${{ matrix.os }}
      LOST: ${{ matrix.attempts }}
  lists:
    strategy:
      matrix:
        os: [a, b]
        include:
          - os: a
            extra: c
    steps:  # ${{ matrix.comment }}
      - run: scripts/check-matrix.py ${{ matrix.os }} ${{ matrix.extra }} ${{ matrix.target }}
      - if: matrix.os == 'b' && matrix.arch != 'arm'
  computed:
    strategy:
      matrix: ${{ fromJSON(needs.x.outputs.rows) }}
    runs-on: ${{ matrix.anything }}
"""
FIXTURE_LOST = [(9, "attempts"), (18, "target"), (19, "arch")]


def indent(line):
    return len(line) - len(line.lstrip())


def undefined(text):
    """`(line number, key)` of every read that has no key in its job."""
    lost, keys, reads, block, in_jobs = [], set(), [], None, False

    def end_of_job():
        lost.extend(r for r in reads if keys is not None and r[1] not in keys)

    for number, line in enumerate(text.splitlines(), 1):
        line = re.sub(r"(^|\s)#.*", "", line)
        if not line.strip():
            continue
        if indent(line) == 0:
            in_jobs = line.startswith("jobs:")
        elif in_jobs and indent(line) == 2:
            end_of_job()
            keys, reads, block = set(), [], None
        if block is not None and indent(line) <= block:
            block = None
        if block is not None and keys is not None:
            keys.update(re.findall(r"(?:^\s*(?:- )?|[{,]\s*)([\w-]+):(?=\s|$)", line))
        elif match := re.match(r"\s+matrix:\s*(.*)", line):
            block = indent(line)
            keys = None if match[1] else keys
        expressions = re.findall(r"\$\{\{.*?\}\}|\bif:.*", line)
        for key in re.findall(r"\bmatrix\.([\w-]+)", " ".join(expressions)):
            reads.append((number, key))
    end_of_job()
    return lost


def main():
    if undefined(FIXTURE) != FIXTURE_LOST:
        print(f"check-workflow-matrix: fixture gives {undefined(FIXTURE)}, not {FIXTURE_LOST}")
        return 1
    files = sorted((ROOT / ".github" / "workflows").glob("*.y*ml"))
    lost = [(f, *r) for f in files for r in undefined(f.read_text(encoding="utf-8"))]
    for path, number, key in lost:
        print(f"{path.relative_to(ROOT)}:{number}: matrix.{key} is read, but this job's matrix has no {key}")
    return 1 if lost or not files else 0


if __name__ == "__main__":
    sys.exit(main())
