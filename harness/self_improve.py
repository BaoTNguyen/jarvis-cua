#!/usr/bin/env python3
"""
Jarvis CUA self-improvement loop: test -> diagnose -> fix -> rebuild -> retest, keeping only patches that help.

Any agent (or a person) can drive it step by step from its own session, no headless mode needed:

  start    evaluate the baseline, snapshot the code, write feedback.md, print what to do next
  (fix)    edit the code however you like: an interactive agent, an IDE, by hand
  submit   gate the edits: reverted if they touch the grader, break `cargo test`/build, or lower the
           score; kept otherwise. Prints the next feedback.md, or ALL SCENARIOS PASSED
  status   where the active session stands
  finish   write proof_report.md (with cross-session regressions) and close the session

  run      the same loop unattended, calling `--fixer-cmd` between steps (legacy flags still work)

Every scenario runs `--repeats` times against on-screen ground truth read by the harness itself.
Held-out scenarios count toward success but their details never reach the fixer. Every evaluation
is appended to runs/self_improve_history.jsonl and compared with the previous session.

Each evaluation is appended to runs/self_improve_history.jsonl and compared with the previous session,
so a regression in pass rate or speed is flagged even across separate loop runs.
"""

import argparse
import hashlib
import json
import shlex
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HISTORY = ROOT / "runs" / "self_improve_history.jsonl"
# The fixer may change the agent, never the thing that grades it.
GUARDED = [ROOT / "harness", ROOT / "crates/live/src/harness.rs"]
# What a fixer patch can touch, and therefore what a rollback restores.
SNAPSHOT = ["crates", "harness", "Cargo.toml", "Cargo.lock"]


def find_jarvis_live() -> Path:
    candidates = [ROOT / "target/release/jarvis-live", ROOT / "target/debug/jarvis-live"]
    existing = [p for p in candidates if p.exists()]
    if existing:
        return max(existing, key=lambda p: p.stat().st_mtime)
    raise FileNotFoundError("jarvis-live binary not found; run `cargo build -p jarvis-live -p jarvis-mcp`")


def run_scenario(bin_path: Path, sc: dict, out_dir: Path) -> dict:
    out_dir.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(bin_path), "harness",
        "--task", sc["task"],
        "--out-dir", str(out_dir),
        "--max-turns", str(sc.get("max_turns", 6)),
        "--timeout-secs", str(sc.get("timeout_secs", 45)),
        "--min-screen-changes", str(sc.get("min_screen_changes", 1)),
    ]
    if sc.get("text_only", False):
        cmd.append("--text-only")
    else:
        cmd += ["--voice", str(sc.get("voice", "slt")), "--speech-profile", str(sc.get("speech_profile", "natural"))]
        if sc.get("tts_url"):
            cmd += ["--tts-url", str(sc["tts_url"])]
        cmd += ["--ambient-noise", str(sc.get("ambient_noise", 0.003))]
        if "max_wer" in sc:
            cmd += ["--max-wer", str(sc["max_wer"])]
    if sc.get("barge_in"):
        cmd += ["--barge-in", sc["barge_in"], "--barge-in-delay-secs", str(sc.get("barge_in_delay_secs", 6.0))]
    for key, flag in [
        ("verify_act_contains", "--verify-act-contains"),
        ("verify_file_exists", "--verify-file-exists"),
        ("verify_window_title", "--verify-window-title"),
        ("max_wall_ms", "--max-wall-ms"),
    ]:
        if sc.get(key):
            cmd += [flag, str(sc[key])]

    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    diag_path = out_dir / "diagnosis.json"
    if diag_path.exists():
        return json.loads(diag_path.read_text())
    return {
        "passed": False, "task": sc["task"], "run_dir": str(out_dir), "wall_ms": 0,
        "failures": [{
            "code": "HARNESS_CRASH", "severity": "critical",
            "summary": f"jarvis-live harness exited {proc.returncode}: {proc.stderr[-500:]}",
            "code_hint": "crates/live/src/harness.rs",
        }],
        "proof_artifacts": {},
    }


def evaluate(scenarios: list[dict], repeats: int, out_dir: Path) -> dict:
    """Run every scenario `repeats` times. Returns {scenario_id: aggregate}."""
    bin_path = find_jarvis_live()
    agg = {}
    for sc in scenarios:
        runs = []
        for r in range(1, repeats + 1):
            print(f"[self-improve] {sc['id']} run {r}/{repeats}{' (held-out)' if sc.get('holdout') else ''} ...", flush=True)
            runs.append(run_scenario(bin_path, sc, out_dir / sc["id"] / f"run_{r}"))
        passed = sum(1 for d in runs if d.get("passed"))
        codes: dict[str, int] = {}
        for d in runs:
            for f in d.get("failures", []):
                codes[f["code"]] = codes.get(f["code"], 0) + 1
        agg[sc["id"]] = {
            "pass_rate": passed / len(runs),
            "median_wall_ms": statistics.median(float(d.get("wall_ms") or 0) for d in runs),
            "failure_counts": codes,
            "holdout": bool(sc.get("holdout")),
            "runs": runs,
        }
    return agg


def score(agg: dict) -> tuple[float, float]:
    """Higher is better: total pass rate first, then speed as the tiebreak."""
    return (
        round(sum(a["pass_rate"] for a in agg.values()), 6),
        -sum(a["median_wall_ms"] for a in agg.values()),
    )


def all_pass(agg: dict, min_rate: float) -> bool:
    return all(a["pass_rate"] >= min_rate for a in agg.values())


def summary_line(agg: dict) -> str:
    return ", ".join(f"{k}={a['pass_rate']:.0%}/{a['median_wall_ms'] / 1000:.1f}s" for k, a in agg.items())


def build_feedback_packet(agg: dict, scenarios: list[dict], min_rate: float, note: str, out_path: Path) -> Path:
    by_id = {s["id"]: s for s in scenarios}
    lines = [
        "# Jarvis CUA Self-Improvement Feedback Packet",
        "",
        "Fix the real failures below with minimal, principled changes in `crates/`, then make sure `cargo test --workspace` passes.",
        "Do NOT edit `harness/` or `crates/live/src/harness.rs`: the loop reverts any patch that touches the grader.",
        "A patch is kept only if it raises the overall pass rate (or keeps it and is faster). Held-out scenarios count too.",
        "",
    ]
    if note:
        lines += ["## Previous attempt was rejected", note, ""]
    hidden = [k for k, a in agg.items() if a["holdout"] and a["pass_rate"] < min_rate]
    for sid, a in agg.items():
        if a["holdout"]:
            continue
        sc = by_id[sid]
        status = "PASS" if a["pass_rate"] >= min_rate else "FAIL"
        lines.append(f"## Scenario `{sid}`: {status} ({a['pass_rate']:.0%} of runs, median {a['median_wall_ms']:.0f} ms)")
        lines.append(f"- Task: `{sc['task']}`")
        if sc.get("max_wall_ms"):
            lines.append(f"- Latency budget: {sc['max_wall_ms']} ms")
        if status == "PASS":
            lines.append("")
            continue
        lines.append("### Failure codes across runs")
        lines += [f"- `{c}` x{n}" for c, n in sorted(a["failure_counts"].items(), key=lambda kv: -kv[1])]
        failing = next(d for d in a["runs"] if not d.get("passed"))
        lines.append("### One failing run in detail")
        if failing.get("voice"):
            lines.append(f"- Voice/STT: `{json.dumps(failing['voice'])}`")
        if failing.get("execution"):
            lines.append(f"- Execution: `{json.dumps(failing['execution'])}`")
        for f in failing.get("failures", []):
            lines.append(f"- **[{f['code']}]** ({f['severity']}): {f['summary']}  *(hint: `{f['code_hint']}`)*")
        stderr_p = Path(failing.get("run_dir", "")) / "duplex_stderr.log"
        if stderr_p.exists():
            tail = "\n".join(stderr_p.read_text(errors="replace").splitlines()[-25:])
            lines.append("#### Tail of `duplex_stderr.log`")
            lines.append("```text\n" + tail + "\n```")
        if failing.get("top_bottlenecks"):
            lines.append("#### Slowest stages")
            lines += [f"- `{b.get('lane')}` / `{b.get('name')}`: **{b.get('duration_ms')} ms**" for b in failing["top_bottlenecks"][:3]]
        lines.append("")
    if hidden:
        lines.append(
            f"## Held-out\n{len(hidden)} held-out scenario(s) are also failing. Their details are hidden so the fix "
            "generalizes instead of fitting to them."
        )
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(lines))
    return out_path


def tree_hash(paths: list[Path]) -> str:
    h = hashlib.sha256()
    for root in paths:
        files = [root] if root.is_file() else sorted(p for p in root.rglob("*") if p.is_file() and "__pycache__" not in p.parts)
        for f in files:
            h.update(str(f.relative_to(ROOT)).encode())
            h.update(f.read_bytes())
    return h.hexdigest()


def take_snapshot(dest: Path) -> Path:
    for name in SNAPSHOT:
        src = ROOT / name
        if src.is_dir():
            shutil.copytree(src, dest / name, ignore=shutil.ignore_patterns("__pycache__"))
        elif src.exists():
            dest.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dest / name)
    return dest


def restore_snapshot(snap: Path) -> None:
    for name in SNAPSHOT:
        src, dst = snap / name, ROOT / name
        if src.is_dir():
            shutil.rmtree(dst, ignore_errors=True)
            shutil.copytree(src, dst)
        elif src.exists():
            shutil.copy2(src, dst)


def write_patch(snap: Path, out: Path) -> str:
    """Unified diff of what the fixer changed (empty when `diff` is unavailable)."""
    chunks = []
    for name in SNAPSHOT:
        try:
            p = subprocess.run(["diff", "-ruN", "-x", "__pycache__", str(snap / name), str(ROOT / name)], capture_output=True, text=True)
            chunks.append(p.stdout)
        except FileNotFoundError:
            return ""
    patch = "".join(chunks)
    out.write_text(patch)
    return patch


def rebuild_and_test(release: bool) -> tuple[bool, str]:
    test_proc = subprocess.run(["cargo", "test", "--workspace"], cwd=ROOT, capture_output=True, text=True)
    if test_proc.returncode != 0:
        return False, f"cargo test failed:\n{(test_proc.stdout + test_proc.stderr)[-1500:]}"
    build_cmd = ["cargo", "build", "-p", "jarvis-live", "-p", "jarvis-mcp"] + (["--release"] if release else [])
    build_proc = subprocess.run(build_cmd, cwd=ROOT, capture_output=True, text=True)
    if build_proc.returncode != 0:
        return False, f"cargo build failed:\n{build_proc.stderr[-1500:]}"
    return True, "ok"


def record_history(session: str, label: str, agg: dict) -> None:
    HISTORY.parent.mkdir(parents=True, exist_ok=True)
    with HISTORY.open("a") as fh:
        for sid, a in agg.items():
            fh.write(json.dumps({
                "ts": time.strftime("%Y-%m-%dT%H:%M:%S"), "session": session, "eval": label, "scenario": sid,
                "pass_rate": a["pass_rate"], "median_wall_ms": a["median_wall_ms"], "failure_counts": a["failure_counts"],
            }) + "\n")


def previous_session_results(session: str) -> dict:
    """Last recorded result per scenario from any earlier session."""
    last = {}
    if HISTORY.exists():
        for line in HISTORY.read_text().splitlines():
            try:
                r = json.loads(line)
            except json.JSONDecodeError:
                continue
            if r.get("session") != session:
                last[r["scenario"]] = r
    return last


def regressions(prev: dict, agg: dict, slower: float = 1.2) -> list[str]:
    out = []
    for sid, a in agg.items():
        p = prev.get(sid)
        if not p:
            continue
        if a["pass_rate"] < p["pass_rate"]:
            out.append(f"`{sid}` pass rate {p['pass_rate']:.0%} -> {a['pass_rate']:.0%} (vs session {p['session']})")
        if p["median_wall_ms"] > 0 and a["median_wall_ms"] > p["median_wall_ms"] * slower:
            out.append(f"`{sid}` median {p['median_wall_ms']:.0f} -> {a['median_wall_ms']:.0f} ms (vs session {p['session']})")
    return out


def write_proof_report(session_dir: Path, evals: list[tuple[str, dict]], events: list[str], regs: list[str]) -> Path:
    report = session_dir / "proof_report.md"
    lines = ["# Jarvis CUA Self-Improvement Proof Report", "", f"Generated: `{time.strftime('%Y-%m-%d %H:%M:%S')}`", ""]
    if regs:
        lines += ["## Regressions vs previous session"] + [f"- {r}" for r in regs] + [""]
    if events:
        lines += ["## Loop events"] + [f"- {e}" for e in events] + [""]
    for label, agg in evals:
        lines.append(f"## Evaluation `{label}`")
        for sid, a in agg.items():
            lines.append(f"### `{sid}`{' (held-out)' if a['holdout'] else ''}: {a['pass_rate']:.0%} pass, median {a['median_wall_ms']:.0f} ms")
            for c, n in a["failure_counts"].items():
                lines.append(f"- `{c}` x{n}")
            arts = next((d.get("proof_artifacts", {}) for d in a["runs"] if d.get("proof_artifacts")), {})
            for key, name in [("contact_sheet_png", "Contact sheet"), ("task_replay_mp4", "Replay"), ("flamegraph_html", "Flame graph")]:
                if arts.get(key):
                    lines.append(f"- {name}: `{arts[key]}`")
        lines.append("")
    report.write_text("\n".join(lines))
    return report


ACTIVE = ROOT / "runs" / "self_improve_active"  # holds the active session's folder name


def preflight(scenarios: list[dict]) -> str | None:
    """A broken model service would fail every run and send the fixer after a code bug that isn't
    there. `jarvis-live doctor` checks every configured slot (STT with a real test transcription,
    whatever model or app it is). Returns a problem description, or None when ready."""
    if all(s.get("text_only") for s in scenarios):
        return None  # text-only runs need only the brain; their own diagnosis covers it
    p = subprocess.run([str(find_jarvis_live()), "doctor"], cwd=ROOT, capture_output=True, text=True)
    if p.returncode == 0:
        return None
    failing = [l.strip() for l in p.stdout.splitlines() if "[FAIL" in l] or [p.stdout.strip()[-300:]]
    return "`jarvis-live doctor` failed: " + " | ".join(failing)


def ready_or_explain(scenarios: list[dict], skip: bool) -> bool:
    problem = None if skip else preflight(scenarios)
    if problem:
        print(f"[self-improve] environment not ready: {problem}", file=sys.stderr)
        print("[self-improve] nothing was evaluated or changed (bypass with --skip-preflight)", file=sys.stderr)
    return problem is None


def resolve_scenarios(args) -> list[dict]:
    if args.task:
        return [{
            "id": "adhoc_task", "task": args.task, "text_only": args.text_only, "max_turns": 6,
            "timeout_secs": 45, "min_screen_changes": 1, "max_wer": 0.45,
            "verify_window_title": args.verify_window_title,
        }]
    scenarios = json.loads(Path(args.scenarios).read_text())["scenarios"]
    if args.scenario_id:
        unknown = set(args.scenario_id) - {s["id"] for s in scenarios}
        if unknown:
            raise SystemExit(f"No scenario with id(s): {', '.join(sorted(unknown))}")
        scenarios = [s for s in scenarios if s["id"] in args.scenario_id or (s.get("holdout") and not args.no_holdout)]
    if args.no_holdout:
        scenarios = [s for s in scenarios if not s.get("holdout")]
    return scenarios


def save(state: dict) -> None:
    (ROOT / "runs" / state["session"] / "state.json").write_text(json.dumps(state))


def load_active() -> dict:
    if not ACTIVE.exists():
        raise SystemExit("No active self-improve session. Start one with: python3 harness/self_improve.py start")
    return json.loads((ROOT / "runs" / ACTIVE.read_text().strip() / "state.json").read_text())


def session_dir(state: dict) -> Path:
    return ROOT / "runs" / state["session"]


def run_eval(state: dict, label: str) -> dict:
    agg = evaluate(state["scenarios"], state["repeats"], session_dir(state) / label)
    record_history(state["session"], label, agg)
    state["evals"].append([label, agg])
    print(f"[self-improve] {label}: {summary_line(agg)}", flush=True)
    return agg


def open_attempt(state: dict) -> Path:
    """Snapshot the code and write the feedback packet for the next fix attempt."""
    state["fix_n"] += 1
    d = session_dir(state) / f"fix_{state['fix_n']}"
    if (d / "snapshot").exists():
        shutil.rmtree(d / "snapshot")
    take_snapshot(d / "snapshot")
    state["grader_hash"] = tree_hash(GUARDED)
    fb = build_feedback_packet(state["best"], state["scenarios"], state["min_pass_rate"], state["note"], d / "feedback.md")
    save(state)
    return fb


def close_session(state: dict) -> int:
    best = state["best"]
    regs = regressions(state["prev"], best)
    for r in regs:
        print(f"[self-improve] REGRESSION: {r}", file=sys.stderr)
    report = write_proof_report(session_dir(state), [tuple(e) for e in state["evals"]], state["events"], regs)
    if ACTIVE.exists() and ACTIVE.read_text().strip() == state["session"]:
        ACTIVE.unlink()
    passed = all_pass(best, state["min_pass_rate"])
    print(f"[self-improve] {'ALL SCENARIOS PASSED' if passed else 'finished with failures'}. Report -> {report}")
    return 0 if passed else 1


def print_next(fb: Path) -> None:
    print(f"[self-improve] NEXT: read {fb}, fix the code (never `harness/` or `crates/live/src/harness.rs`),")
    print("[self-improve]       then run: python3 harness/self_improve.py submit")


def cmd_start(args) -> int:
    if ACTIVE.exists() and not args.force:
        print(f"[self-improve] session {ACTIVE.read_text().strip()} is still active. "
              "Continue it with `submit`/`status`, close it with `finish`, or pass --force.", file=sys.stderr)
        return 2
    scenarios = resolve_scenarios(args)
    if not ready_or_explain(scenarios, args.skip_preflight):
        return 3
    # Seconds prefix: runs_store parses it as the run's timestamp. Wait out a same-second collision.
    while (ROOT / "runs" / f"{int(time.time())}_self_improve").exists():
        time.sleep(0.2)
    session = f"{int(time.time())}_self_improve"
    (ROOT / "runs" / session).mkdir(parents=True, exist_ok=True)
    state = {
        "session": session, "scenarios": scenarios, "repeats": args.repeats,
        "min_pass_rate": args.min_pass_rate, "prev": previous_session_results(session),
        "evals": [], "events": [], "note": "", "fix_n": 0, "best": None, "grader_hash": "",
    }
    ACTIVE.write_text(session)
    state["best"] = run_eval(state, "baseline")
    save(state)
    if all_pass(state["best"], state["min_pass_rate"]):
        return close_session(state)
    print_next(open_attempt(state))
    return 1


def submit_step(state: dict, release: bool) -> str:
    """Gate the edits made since the last snapshot. Returns 'kept', 'rejected' or 'empty'."""
    d = session_dir(state) / f"fix_{state['fix_n']}"
    snap = d / "snapshot"
    patch = write_patch(snap, d / "fixer.patch")
    if not patch.strip():
        return "empty"

    def reject(reason: str) -> str:
        restore_snapshot(snap)
        ok, msg = rebuild_and_test(release)
        if not ok:
            print(f"[self-improve] WARNING: snapshot itself fails to build: {msg}", file=sys.stderr)
        state["note"] = f"{reason}\n\nThe rejected patch (reverted):\n```diff\n{patch[-4000:]}\n```"
        state["events"].append(f"fix {state['fix_n']}: rejected. {reason.splitlines()[0]}")
        print(f"[self-improve] REJECTED (changes reverted): {reason.splitlines()[0]}", file=sys.stderr)
        return "rejected"

    if tree_hash(GUARDED) != state["grader_hash"]:
        return reject("The patch modified the grader (`harness/` or `crates/live/src/harness.rs`).")
    ok, msg = rebuild_and_test(release)
    if not ok:
        return reject(f"The patch broke the build or tests.\n{msg}")
    new = run_eval(state, f"fix_{state['fix_n']}")
    if score(new) < score(state["best"]):
        return reject(f"The patch made results worse: {summary_line(state['best'])} -> {summary_line(new)}.")
    state["events"].append(f"fix {state['fix_n']}: kept. {summary_line(state['best'])} -> {summary_line(new)}")
    print(f"[self-improve] KEPT: {summary_line(state['best'])} -> {summary_line(new)}")
    state["best"], state["note"] = new, ""
    return "kept"


def cmd_submit(args) -> int:
    state = load_active()
    if not ready_or_explain(state["scenarios"], args.skip_preflight):
        return 3  # edits and snapshot untouched: fix the service, then submit again
    outcome = submit_step(state, args.release)
    if outcome == "empty":
        print("[self-improve] nothing to submit: no changes since the last snapshot.", file=sys.stderr)
        return 2
    save(state)
    if all_pass(state["best"], state["min_pass_rate"]):
        return close_session(state)
    print_next(open_attempt(state))
    return 1


def cmd_status(_args) -> int:
    state = load_active()
    print(f"[self-improve] session {state['session']}, attempt {state['fix_n']}: {summary_line(state['best'])}")
    for e in state["events"]:
        print(f"  - {e}")
    fb = session_dir(state) / f"fix_{state['fix_n']}" / "feedback.md"
    print(f"[self-improve] feedback: {fb}")
    return 0


def cmd_finish(_args) -> int:
    state = load_active()
    d = session_dir(state) / f"fix_{state['fix_n']}"
    if (d / "snapshot").exists() and write_patch(d / "snapshot", d / "unsubmitted.patch").strip():
        print(f"[self-improve] note: un-submitted edits remain in the tree (diff: {d / 'unsubmitted.patch'})", file=sys.stderr)
    return close_session(state)


def cmd_run(args) -> int:
    """Unattended: start, then fixer -> submit until everything passes or --max-iters attempts."""
    args.force = True
    if cmd_start(args) == 0:
        return 0
    state = load_active()
    if not args.fixer_cmd:
        return close_session(state)  # diagnose-only
    for _ in range(args.max_iters):
        fb = session_dir(state) / f"fix_{state['fix_n']}" / "feedback.md"
        cmdline = args.fixer_cmd.replace("{prompt_file}", shlex.quote(str(fb)))
        print(f"[self-improve] fix {state['fix_n']}/{args.max_iters}: {cmdline}", flush=True)
        subprocess.run(cmdline, shell=True, cwd=ROOT)
        if submit_step(state, args.release) == "empty":
            state["events"].append(f"fix {state['fix_n']}: fixer made no changes")
            state["note"] = "The previous attempt made no code changes."
        save(state)
        if all_pass(state["best"], state["min_pass_rate"]):
            break
        open_attempt(state)
    return close_session(state)


def main() -> int:
    argv = sys.argv[1:]
    commands = {"start", "submit", "status", "finish", "run"}
    if not argv or (argv[0] not in commands and argv[0] not in ("-h", "--help")):
        argv = ["run", *argv]  # legacy: flags only = unattended run

    ap = argparse.ArgumentParser(description="Jarvis CUA self-improvement loop")
    sub = ap.add_subparsers(dest="cmd", required=True)
    eval_opts = argparse.ArgumentParser(add_help=False)
    eval_opts.add_argument("--scenarios", default=str(ROOT / "harness" / "scenarios.json"))
    eval_opts.add_argument("--scenario-id", action="append", default=[], help="Only these scenario IDs (repeatable). Held-out scenarios still run unless --no-holdout.")
    eval_opts.add_argument("--no-holdout", action="store_true", help="Skip held-out scenarios (faster, but no overfitting check)")
    eval_opts.add_argument("--task", default="", help="Ad-hoc single task (overrides --scenarios)")
    eval_opts.add_argument("--text-only", action="store_true", help="Run the ad-hoc task in stdin mode instead of silent voice")
    eval_opts.add_argument("--verify-window-title", default="", help="Ground truth for the ad-hoc task, e.g. 'rust && wikipedia'")
    eval_opts.add_argument("--repeats", type=int, default=3, help="Runs per scenario per evaluation")
    eval_opts.add_argument("--min-pass-rate", type=float, default=1.0, help="Pass rate every scenario must reach")
    build_opts = argparse.ArgumentParser(add_help=False)
    build_opts.add_argument("--release", action="store_true", help="Rebuild in --release mode")
    build_opts.add_argument("--skip-preflight", action="store_true", help="Don't test the model services before evaluating")

    p = sub.add_parser("start", parents=[eval_opts, build_opts], help="Evaluate the baseline and write the first feedback packet")
    p.add_argument("--force", action="store_true", help="Replace an active session")
    p.set_defaults(fn=cmd_start)
    sub.add_parser("submit", parents=[build_opts], help="Gate your edits: keep or revert, then re-evaluate").set_defaults(fn=cmd_submit)
    sub.add_parser("status", help="Show the active session").set_defaults(fn=cmd_status)
    sub.add_parser("finish", help="Write the proof report and close the session").set_defaults(fn=cmd_finish)
    p = sub.add_parser("run", parents=[eval_opts, build_opts], help="Unattended loop with --fixer-cmd")
    p.add_argument("--max-iters", type=int, default=3, help="Max fix attempts")
    p.add_argument("--fixer-cmd", default="", help="Agent command; `{prompt_file}` becomes the feedback path. Empty = diagnose only.")
    p.set_defaults(fn=cmd_run)
    args = ap.parse_args(argv)
    return args.fn(args)


if __name__ == "__main__":
    raise SystemExit(main())
