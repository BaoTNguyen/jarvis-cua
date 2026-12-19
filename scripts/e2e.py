#!/usr/bin/env python3
"""Cross-platform end-to-end check (Linux, macOS, Windows). Replaces the bash-only e2e.sh.

  python scripts/e2e.py                 unit tests + dry-run MCP smoke test (safe everywhere)
  python scripts/e2e.py --live          also drive the LIVE backend: real screenshot + window list +
                                        harmless pointer move (never clicks or types)
  python scripts/e2e.py --background    isolated background session: start it, launch an app inside it,
                                        see its window + a real frame, stop it, confirm cleanup
  python scripts/e2e.py --live --open-app notepad
                                        also launch an app, prove it appears in the window list, and
                                        close the process this script launched
"""
import argparse, json, os, shutil, subprocess, sys, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXE = ".exe" if os.name == "nt" else ""


def run(cmd, **kw):
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=ROOT, check=True, **kw)


class Mcp:
    def __init__(self, args):
        self.p = subprocess.Popen(
            [str(ROOT / "target" / "debug" / f"jarvis-mcp{EXE}"), *args],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding="utf-8", cwd=ROOT)
        self.n = 0

    def call(self, method, params=None):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}}) + "\n")
        self.p.stdin.flush()
        resp = json.loads(self.p.stdout.readline())
        assert resp.get("id") == self.n, resp
        return resp

    def tool(self, name, **arguments):
        r = self.call("tools/call", {"name": name, "arguments": arguments})
        assert "error" not in r, r
        return r["result"]["content"]

    def close(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.p.kill()


def smoke_dry_run():
    m = Mcp([])
    try:
        assert m.call("initialize")["result"]["serverInfo"]["name"] == "jarvis-mcp"
        assert len(m.call("tools/list")["result"]["tools"]) >= 6
        assert "DISPLAYS:" in m.tool("desktop_context")[0]["text"]
        assert len(m.tool("desktop_look")[1]["data"]) > 4
        assert "DRY-RUN:" in m.tool("desktop_act", commands=["scroll 640 360 0 -360"])[0]["text"]
        bg = m.tool("desktop_background", action="reap")[0]["text"]
        assert json.loads(bg)["dry_run"] is True
    finally:
        m.close()
    print("[E2E] dry-run MCP smoke test passed")


def smoke_live(open_app):
    m = Mcp(["--live"])
    try:
        m.call("initialize")
        ctx = m.tool("desktop_context")[0]["text"]
        assert "MODE: Drive" in ctx, f"live backend did not engage:\n{ctx}"
        assert "Virtual Window" not in ctx, "still on fake backend"
        print("[E2E] live desktop_context ok; first lines:\n  " + "\n  ".join(ctx.splitlines()[:4]))

        look = m.tool("desktop_look")
        import base64
        jpeg = base64.b64decode(look[1]["data"])
        assert jpeg[:2] == b"\xff\xd8" and jpeg[-2:] == b"\xff\xd9" and len(jpeg) > 5000, f"bad frame ({len(jpeg)} B)"
        print(f"[E2E] live desktop_look ok ({len(jpeg)//1024} KB JPEG)")

        out = m.tool("desktop_act", commands=["move 640 360"])[0]["text"]
        assert "SENT" in out and "DRY-RUN" not in out, out
        print("[E2E] live desktop_act move ok")

        if open_app:
            before = {l for l in ctx.splitlines()}
            pids_before = pids_of(open_app)
            out = m.tool("desktop_act", commands=[f'open "{open_app}"', "wait 2500"])[0]["text"]
            assert "SENT" in out, out
            after = m.tool("desktop_context")[0]["text"]
            token = open_app.lower()
            hit = [l for l in after.splitlines() if token in l.lower() and l not in before]
            assert hit, f"'{open_app}' window never appeared:\n{after}"
            print(f"[E2E] launched '{open_app}': {hit[0].strip()}")
            close_new(open_app, pids_before)
    finally:
        m.close()
    print("[E2E] live MCP test passed")


def pids_of(name):
    """PIDs of processes whose image name is `name` (read-only)."""
    if os.name == "nt":
        out = subprocess.run(["tasklist", "/FI", f"IMAGENAME eq {name}.exe", "/FO", "CSV", "/NH"],
                             capture_output=True, text=True).stdout
        return {int(l.split('","')[1]) for l in out.splitlines() if l.startswith('"') and '","' in l}
    out = subprocess.run(["pgrep", "-x", name], capture_output=True, text=True).stdout
    return {int(x) for x in out.split()}


def close_new(name, before):
    """Terminate only processes this run started. Never touches the user's own instances; if the
    app reused an existing process (single-instance apps) nothing is closed and we say so."""
    new = pids_of(name) - before
    if not new:
        print(f"[E2E] note: '{name}' reused an existing process; leaving it open")
    for pid in new:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(pid), "/T"], capture_output=True)
        else:
            subprocess.run(["kill", str(pid)], capture_output=True)
        print(f"[E2E] closed '{name}' pid {pid}")


def smoke_background():
    """Isolated session through the MCP tools. Windows: private desktop (app: winver).
    Linux: Xvfb (needs xvfb + xterm). Never touches the real display."""
    app = "winver" if os.name == "nt" else "xterm"
    m = Mcp([])
    try:
        m.call("initialize")
        note = m.tool("desktop_background", action="start")[0]["text"]
        assert "not yet wired" not in note, f"no background backend on this OS: {note}"
        print(f"[E2E] background started: {note}")
        out = m.tool("desktop_act", commands=[f'open "{app}"', "wait 2500"])[0]["text"]
        assert "DRY-RUN" not in out and "error" not in out.lower(), out
        ctx = m.tool("desktop_context")[0]["text"]
        title = "about windows" if os.name == "nt" else app
        assert title in ctx.lower(), f"launched '{app}' not visible in the background session:\n{ctx}"
        import base64
        jpeg = base64.b64decode(m.tool("desktop_look")[1]["data"])
        assert jpeg[:2] == bytes([0xFF, 0xD8]) and len(jpeg) > 3000, f"bad background frame ({len(jpeg)} B)"
        print(f"[E2E] background desktop_context + desktop_look ok ({len(jpeg)//1024} KB frame)")
        m.tool("desktop_background", action="stop")
        # stop must tear everything down: the app we launched may not outlive the session.
        time.sleep(1.5)
        assert not pids_of(app), f"'{app}' survived background session teardown: {pids_of(app)}"
        print("[E2E] background teardown ok (no leftover app processes)")
    finally:
        m.close()
    print("[E2E] background MCP test passed")


def main():
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser()
    ap.add_argument("--live", action="store_true")
    ap.add_argument("--background", action="store_true", help="also test an isolated background session")
    ap.add_argument("--open-app", metavar="NAME")
    ap.add_argument("--skip-tests", action="store_true")
    a = ap.parse_args()
    if not shutil.which("cargo"):
        sys.exit("cargo not found (install rustup: https://rustup.rs)")
    if not a.skip_tests:
        run(["cargo", "test", "--workspace"])
    run(["cargo", "build", "-p", "jarvis-mcp"])
    smoke_dry_run()
    if a.background:
        smoke_background()
    if a.live:
        smoke_live(a.open_app)
    elif a.open_app:
        sys.exit("--open-app requires --live")


if __name__ == "__main__":
    main()
