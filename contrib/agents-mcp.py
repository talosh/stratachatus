#!/usr/bin/env python3
"""agents-mcp: an MCP server (stdio) that lets chatus hand work to Codex and
see how much Claude / Codex usage is left.

Tools:
  agents_status  login, plan and usage-limit windows of Claude Code and Codex.
                 Codex: read from `codex app-server` (costs nothing).
                 Claude: one tiny Haiku call through `claude -p` (its stream
                 reports the limits); cached for 10 minutes.
  codex_task     run `codex exec` in the project folder, read-only by default.
  codex_reply    continue a codex_task session with a follow-up prompt.

Claude itself is reached through `claude mcp serve` (its `Agent` tool), a
separate entry in mcp.json. Python standard library only.
"""

import json
import os
import select
import subprocess
import sys
import tempfile
import time
from datetime import datetime

VERSION = "1.0.0"
CLAUDE_CACHE_SECS = 600
_claude_cache = {"at": 0.0, "data": None}

CHECK_FIRST = (
    "Claude and Codex run on the user's paid subscriptions with usage limits: call "
    "agents_status first and prefer the one with more room; avoid one whose window "
    "is above about 80% unless the user asks for it."
)


def log(msg):
    print(f"[agents-mcp] {msg}", file=sys.stderr, flush=True)


def when(ts):
    """Unix seconds -> 'Dec 09 14:30 (in 3h 12m)' in local time."""
    if not ts:
        return None
    left = int(ts - time.time())
    if left <= 0:
        rel = "now"
    elif left >= 86400:
        rel = f"in {left // 86400}d {left % 86400 // 3600}h"
    elif left >= 3600:
        rel = f"in {left // 3600}h {left % 3600 // 60:02d}m"
    else:
        rel = f"in {left // 60}m"
    return f"{datetime.fromtimestamp(ts).strftime('%b %d %H:%M')} ({rel})"


def run(cmd, timeout, cwd=None, stdin=None):
    return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                          cwd=cwd, input=stdin)


# ---------------------------------------------------------------- Claude

def claude_status(refresh):
    out = {}
    try:
        a = json.loads(run(["claude", "auth", "status"], 30).stdout)
        out["logged_in"] = bool(a.get("loggedIn"))
        out["plan"] = a.get("subscriptionType") or a.get("planTier")
        out["login_expires"] = a.get("loginExpiresAt")
    except Exception as e:  # noqa: BLE001
        return {"error": f"claude auth status failed: {e}"}
    if not out["logged_in"]:
        return out

    now = time.time()
    if refresh or not _claude_cache["data"] or now - _claude_cache["at"] > CLAUDE_CACHE_SECS:
        _claude_cache["data"] = claude_limits()
        _claude_cache["at"] = now
    limits = dict(_claude_cache["data"])
    limits["checked"] = f"{int(now - _claude_cache['at'])}s ago"
    out["usage"] = limits
    return out


def claude_limits():
    """One minimal Haiku request; its stream carries a rate_limit_event."""
    cmd = ["claude", "-p", "--model", "haiku", "--output-format", "stream-json",
           "--verbose", "--max-turns", "1", "--tools", "", "--no-session-persistence",
           "--setting-sources", "", "--strict-mcp-config", "Reply with just: ok"]
    try:
        r = run(cmd, 90, cwd=tempfile.gettempdir())
    except Exception as e:  # noqa: BLE001
        return {"error": f"claude probe failed: {e}"}
    info = None
    for line in r.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        if m.get("type") == "rate_limit_event":
            info = m.get("rate_limit_info") or {}
        elif m.get("type") == "result" and m.get("is_error"):
            return {"error": str(m.get("result"))[:300]}
    if info is None:
        return {"error": "no usage information in the reply", "stderr": r.stderr[-300:]}
    windows = {}
    for name, w in (info.get("unifiedWindows") or {}).items():
        windows[name] = {
            "used_percent": round(100 * float(w.get("utilization") or 0)),
            "status": w.get("status"),
            "resets": when(w.get("resetsAt")),
        }
    return {
        "status": info.get("status"),
        "windows": windows,
        # Pay-as-you-go beyond the plan: "rejected" means not available.
        "extra_usage_available": info.get("overageStatus") not in (None, "rejected"),
    }


# ---------------------------------------------------------------- Codex

def codex_app_server(methods, timeout=20):
    """Send JSON-RPC requests to `codex app-server`; return {method: result}."""
    p = subprocess.Popen(["codex", "app-server"], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                         cwd=tempfile.gettempdir())
    try:
        def send(m):
            p.stdin.write(json.dumps(m) + "\n")
            p.stdin.flush()
        send({"id": 0, "method": "initialize",
              "params": {"clientInfo": {"name": "agents-mcp", "version": VERSION}}})
        send({"method": "initialized"})
        for i, (method, params) in enumerate(methods, 1):
            send({"id": i, "method": method, "params": params})
        results, deadline = {}, time.monotonic() + timeout
        pending = b""
        while len(results) < len(methods):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            ready, _, _ = select.select([p.stdout], [], [], remaining)
            if not ready:
                break
            # Read from the same descriptor that select watches. Buffered
            # readline can hold a second reply after the pipe is empty.
            chunk = os.read(p.stdout.fileno(), 65536)
            if not chunk:
                break
            lines = (pending + chunk).split(b"\n")
            pending = lines.pop()
            for line in lines:
                try:
                    m = json.loads(line)
                except ValueError:
                    continue
                i = m.get("id")
                if isinstance(i, int) and 1 <= i <= len(methods):
                    results[methods[i - 1][0]] = m.get("result", {"error": m.get("error")})
        return results
    finally:
        p.kill()
        p.wait()


def codex_status():
    out = {}
    try:
        r = run(["codex", "login", "status"], 30)
        text = (r.stdout + r.stderr).strip()
        out["logged_in"] = r.returncode == 0 and "Logged in" in text
        out["login"] = text.splitlines()[-1] if text else None
    except Exception as e:  # noqa: BLE001
        return {"error": f"codex login status failed: {e}"}
    if not out["logged_in"]:
        return out
    try:
        res = codex_app_server([("account/rateLimits/read", None)])
        rl = res.get("account/rateLimits/read") or {}
        if "error" in rl:
            out["usage"] = {"error": str(rl["error"])[:300]}
            return out
        lim = rl.get("rateLimits") or {}
        out["plan"] = lim.get("planType")
        windows = {}
        for key in ("primary", "secondary"):
            w = lim.get(key)
            if not w:
                continue
            mins = w.get("windowDurationMins") or 0
            name = {300: "five_hour", 10080: "seven_day"}.get(mins, f"{mins}_minutes")
            windows[name] = {"used_percent": w.get("usedPercent"), "resets": when(w.get("resetsAt"))}
        out["usage"] = {
            "allowed": rl.get("ordinaryUsageAllowed"),
            "limit_reached": lim.get("rateLimitReachedType"),
            "windows": windows,
            "credits": (lim.get("credits") or {}).get("balance"),
        }
    except Exception as e:  # noqa: BLE001
        out["usage"] = {"error": f"codex app-server failed: {e}"}
    return out


def codex_exec(prompt, cwd, sandbox, model, timeout, thread_id=None):
    with tempfile.NamedTemporaryFile("r", suffix=".txt", delete=False) as f:
        last = f.name
    cmd = ["codex", "exec"]
    if thread_id:
        cmd += ["resume", thread_id]
    cmd += ["--json", "--skip-git-repo-check", "-o", last]
    if not thread_id:
        cmd += ["-s", sandbox, "-C", cwd]
    if model:
        cmd += ["-m", model]
    cmd += ["-"]  # prompt from stdin
    started = time.time()
    try:
        r = run(cmd, timeout, cwd=cwd, stdin=prompt)
    except subprocess.TimeoutExpired:
        os.unlink(last)
        return f"codex did not finish within {timeout}s", False
    thread, usage, errors = thread_id, None, []
    for line in r.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        t = m.get("type")
        if t == "thread.started":
            thread = m.get("thread_id") or thread
        elif t == "turn.completed":
            usage = m.get("usage")
        elif t in ("error", "turn.failed"):
            errors.append(json.dumps(m)[:400])
    try:
        answer = open(last, encoding="utf-8").read().strip()
    finally:
        os.unlink(last)
    if r.returncode != 0 and not answer:
        tail = (r.stderr or "").strip()[-800:]
        return f"codex exited with {r.returncode}.\n{chr(10).join(errors)}\n{tail}".strip(), False
    meta = {"thread_id": thread, "seconds": round(time.time() - started), "usage": usage}
    return f"{answer or '(codex gave no final message)'}\n\n[codex_task] {json.dumps(meta)}", True


# ---------------------------------------------------------------- MCP

TOOLS = [
    {
        "name": "agents_status",
        "description": (
            "Login, plan and remaining usage of Claude (Claude Code) and Codex: for each, "
            "the used percent of its 5-hour and 7-day windows and when they reset. "
            + CHECK_FIRST + " Claude's numbers are cached for 10 minutes; refresh=true "
            "checks again (one tiny Claude request)."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "refresh": {"type": "boolean", "description": "Check Claude again now"},
            },
        },
    },
    {
        "name": "codex_task",
        "description": (
            "Hand a task to OpenAI Codex (a strong coding agent) and get its final answer. "
            "It works in the project folder (or `cwd`): reads files and runs commands in a "
            "sandbox; read-only unless sandbox is \"workspace-write\". Takes 1-10 minutes. "
            "Give it a self-contained prompt: it does not see this conversation. "
            + CHECK_FIRST + " The reply ends with a thread_id for codex_reply."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The complete task"},
                "sandbox": {"type": "string", "enum": ["read-only", "workspace-write"],
                            "description": "Default read-only. workspace-write lets it edit files in cwd"},
                "cwd": {"type": "string", "description": "Folder to work in (default: the project)"},
                "model": {"type": "string", "description": "Codex model override (normally omit)"},
                "timeout_secs": {"type": "integer", "description": "Default 900"},
            },
            "required": ["prompt"],
        },
    },
    {
        "name": "codex_reply",
        "description": "Send a follow-up to an earlier codex_task session (same sandbox and folder).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "prompt": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 900"},
            },
            "required": ["thread_id", "prompt"],
        },
    },
]


def call_tool(name, args):
    if name == "agents_status":
        data = {
            "claude": claude_status(bool(args.get("refresh"))),
            "codex": codex_status(),
            "note": CHECK_FIRST,
        }
        return json.dumps(data, indent=1), True
    if name == "codex_task":
        prompt = (args.get("prompt") or "").strip()
        if not prompt:
            return "prompt is empty", False
        sandbox = args.get("sandbox") or "read-only"
        if sandbox not in ("read-only", "workspace-write"):
            return f"unknown sandbox {sandbox!r}", False
        cwd = os.path.abspath(os.path.expanduser(args.get("cwd") or os.getcwd()))
        if not os.path.isdir(cwd):
            return f"no such folder: {cwd}", False
        return codex_exec(prompt, cwd, sandbox, args.get("model"),
                          int(args.get("timeout_secs") or 900))
    if name == "codex_reply":
        tid, prompt = args.get("thread_id"), (args.get("prompt") or "").strip()
        if not tid or not prompt:
            return "thread_id and prompt are required", False
        return codex_exec(prompt, os.getcwd(), None, None,
                          int(args.get("timeout_secs") or 900), thread_id=tid)
    return f"unknown tool {name}", False


def main():
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        mid, method = msg.get("id"), msg.get("method")
        if mid is None:
            continue  # notification
        if method == "initialize":
            ver = (msg.get("params") or {}).get("protocolVersion") or "2025-06-18"
            result = {"protocolVersion": ver, "capabilities": {"tools": {}},
                      "serverInfo": {"name": "agents-mcp", "version": VERSION}}
        elif method == "tools/list":
            result = {"tools": TOOLS}
        elif method == "tools/call":
            p = msg.get("params") or {}
            try:
                text, ok = call_tool(p.get("name"), p.get("arguments") or {})
            except Exception as e:  # noqa: BLE001
                text, ok = f"{type(e).__name__}: {e}", False
            result = {"content": [{"type": "text", "text": text}], "isError": not ok}
        elif method == "ping":
            result = {}
        else:
            reply = {"jsonrpc": "2.0", "id": mid,
                     "error": {"code": -32601, "message": f"unknown method {method}"}}
            print(json.dumps(reply), flush=True)
            continue
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)


if __name__ == "__main__":
    main()
