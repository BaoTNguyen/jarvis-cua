#!/usr/bin/env python3
"""Self-check for the loop's gates. Runs a copy of self_improve.py in a temp tree with a fake
jarvis-live, a fake cargo and a scripted fixer, so it needs no models, Xephyr or audio.

Fixer attempts, in order: tamper with the grader, break the build, make results worse, real fix.
Only the last may survive. Run: python3 harness/test_self_improve.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent

FAKE_JARVIS = r'''#!/usr/bin/env python3
import json, sys
from pathlib import Path
a = sys.argv
task, out = a[a.index("--task") + 1], Path(a[a.index("--out-dir") + 1])
state = (Path(__file__).resolve().parents[2] / "crates" / "state.txt").read_text()
ok = task.lower() in state
out.mkdir(parents=True, exist_ok=True)
fails = [] if ok else [{"code": "GROUND_TRUTH_WINDOW_MISSING", "severity": "critical", "summary": f"secret-{task}", "code_hint": "x"}]
(out / "diagnosis.json").write_text(json.dumps({"passed": ok, "task": task, "wall_ms": 1000, "run_dir": str(out), "failures": fails}))
'''

FAKE_CARGO = '#!/bin/sh\n[ -e crates/broken ] && exit 1\nexit 0\n'

FIXER = r'''#!/bin/sh
n=$(cat fix_count 2>/dev/null || echo 0); n=$((n+1)); echo $n > fix_count
case $n in
  1) echo abh > crates/state.txt; echo '// weakened' >> crates/live/src/harness.rs ;;
  2) echo abh > crates/state.txt; touch crates/broken ;;
  3) echo '' > crates/state.txt ;;
  4) echo abh > crates/state.txt ;;
esac
'''


def write(p: Path, text: str, exe: bool = False) -> None:
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)
    if exe:
        p.chmod(0o755)


def make_tree(root: Path) -> dict:
    (root / "harness").mkdir()
    shutil.copy(HERE / "self_improve.py", root / "harness" / "self_improve.py")
    write(root / "harness" / "scenarios.json", json.dumps({"scenarios": [
        {"id": "sc_a", "task": "A", "text_only": True},
        {"id": "sc_b", "task": "B", "text_only": True},
        {"id": "sc_h", "task": "H", "text_only": True, "holdout": True},
    ]}))
    write(root / "crates" / "state.txt", "b")  # baseline: only sc_b passes
    write(root / "crates" / "live" / "src" / "harness.rs", "// grader\n")
    write(root / "Cargo.toml", "")
    write(root / "target" / "debug" / "jarvis-live", FAKE_JARVIS, exe=True)
    write(root / "bin" / "cargo", FAKE_CARGO, exe=True)
    write(root / "fixer.sh", FIXER, exe=True)

    return dict(os.environ, PATH=f"{root / 'bin'}:{os.environ['PATH']}")


def unattended() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        env = make_tree(root)
        p = subprocess.run(
            [sys.executable, "harness/self_improve.py", "--repeats", "1", "--max-iters", "4", "--fixer-cmd", "./fixer.sh"],
            cwd=root, env=env, capture_output=True, text=True,
        )
        out = p.stdout + p.stderr
        assert p.returncode == 0, out
        assert out.count("REJECTED (changes reverted)") == 3, out
        assert "The patch modified the grader" in out, out
        assert "The patch broke the build" in out, out
        assert "The patch made results worse" in out, out
        assert "ALL SCENARIOS PASSED" in out, out

        # Rollbacks restored the grader and removed the build breaker; the real fix stuck.
        assert (root / "crates/live/src/harness.rs").read_text() == "// grader\n"
        assert not (root / "crates/broken").exists()
        assert (root / "crates/state.txt").read_text().strip() == "abh"

        session = next((root / "runs").glob("*_self_improve"))
        fb1 = (session / "fix_1" / "feedback.md").read_text()
        assert "secret-A" in fb1, "training failures must be shown to the fixer"
        assert "secret-H" not in fb1 and "held-out scenario(s) are also failing" in fb1, "held-out details must stay hidden"
        assert "modified the grader" in (session / "fix_2" / "feedback.md").read_text(), "rejection reason must reach the fixer"

        hist = [json.loads(line) for line in (root / "runs" / "self_improve_history.jsonl").read_text().splitlines()]
        assert {h["eval"] for h in hist} == {"baseline", "fix_3", "fix_4"}, hist

        # A second session that does worse is flagged as a regression.
        write(root / "crates" / "state.txt", "b")
        p2 = subprocess.run([sys.executable, "harness/self_improve.py", "--repeats", "1", "--max-iters", "0"],
                            cwd=root, env=env, capture_output=True, text=True)
        assert p2.returncode == 1 and "REGRESSION: `sc_h` pass rate 100% -> 0%" in p2.stderr, p2.stdout + p2.stderr
    print("unattended run (legacy flags): OK")


def interactive() -> None:
    """An agent in its own session: start, edit by hand, submit, repeat."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        env = make_tree(root)

        def si(*a: str) -> subprocess.CompletedProcess:
            return subprocess.run([sys.executable, "harness/self_improve.py", *a], cwd=root, env=env, capture_output=True, text=True)

        p = si("start", "--repeats", "1")
        assert p.returncode == 1 and "NEXT: read" in p.stdout and "submit" in p.stdout, p.stdout + p.stderr
        assert si("start").returncode == 2, "a second start must not clobber the active session"
        assert si("submit").returncode == 2, "submitting nothing must not consume an attempt"

        # Edits the grader alongside a real fix: the whole patch is reverted.
        (root / "crates/state.txt").write_text("abh")
        with (root / "harness/scenarios.json").open("a") as fh:
            fh.write(" ")
        p = si("submit")
        assert p.returncode == 1 and "REJECTED" in p.stderr, p.stdout + p.stderr
        assert (root / "crates/state.txt").read_text() == "b"
        assert "rejected" in si("status").stdout

        (root / "crates/state.txt").write_text("abh")
        p = si("submit")
        assert p.returncode == 0 and "KEPT" in p.stdout and "ALL SCENARIOS PASSED" in p.stdout, p.stdout + p.stderr
        assert si("status").returncode != 0, "session closes once everything passes"
        assert next((root / "runs").glob("*_self_improve/proof_report.md")).exists()

        # finish closes a session early, even with failures.
        assert si("start", "--repeats", "1").returncode == 0  # already passing -> closes itself
        (root / "crates/state.txt").write_text("b")
        assert si("start", "--repeats", "1").returncode == 1
        assert si("finish").returncode == 1 and si("status").returncode != 0
    print("interactive start/submit/finish: OK")


def main() -> None:
    unattended()
    interactive()


if __name__ == "__main__":
    main()
