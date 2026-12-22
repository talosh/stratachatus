#!/usr/bin/env python3
"""agents-mcp: an MCP server (stdio) that lets chatus hand work to Claude Code
and Codex, and see how much usage of each is left.

Tools:
  agents_status  login, plan and usage-limit windows of Claude Code and Codex.
                 Codex: read from `codex app-server` (costs nothing).
                 Claude: one tiny Haiku call through `claude -p` (its stream
                 reports the limits); cached for 10 minutes.
  claude_task    run `claude -p` in the project folder; by default it may edit
                 files and run any command (--permission-mode
                 bypassPermissions), or only look.
  claude_reply   continue a claude_task session with a follow-up prompt.
  codex_task     run `codex exec` in the project folder, workspace-write by
                 default (edits files in the folder), or read-only.
  codex_reply    continue a codex_task session with a follow-up prompt.

Calls run side by side, each in a thread of its own, so a Claude task, a
Codex task and agents_status do not wait for one another (chatus 0.5.65+ sends
them at once and runs the tasks in the background). A notifications/cancelled
for a call stops the claude or codex it started.

Every task and reply asks the agent to end with a short `## Handover`
section (what changed, what is left, how to check); chatus gives that section
back separately when the whole reply does not fit.

Why not `claude mcp serve`: its Agent tool asks for every file write, and an
MCP client cannot answer, so each write was refused ("you haven't granted
it yet"); project permission rules do not change that. `claude -p` honours
--permission-mode and the project's .claude/settings.json, whose deny rules
(e.g. Edit(/live/**)) still apply. Python standard library only.
"""

import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime

VERSION = "1.4.0"
CLAUDE_CACHE_SECS = 600
_claude_cache = {"at": 0.0, "data": None}

# Appended to every prompt: the caller may get the reply long after it
# asked, and shortened.
HANDOVER_ASK = (
    "\n\nEnd your reply with a short section headed exactly `## Handover`: the files you "
    "changed, what is left to do or did not work, and how to check the result. A few "
    "lines; nothing after it."
)


def with_handover(prompt):
    return prompt if "## Handover" in prompt else prompt + HANDOVER_ASK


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


# Calls in flight: JSON-RPC id -> the process it is waiting for, so that
# notifications/cancelled can stop it.
_procs = {}
_cancelled = set()
_procs_lock = threading.Lock()
_call = threading.local()  # .id: the request this thread is answering
_out_lock = threading.Lock()


def stop(p):
    """Stop a process started by run() and whatever it started."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(p.pid, sig)
        except (ProcessLookupError, PermissionError):
            return
        try:
            p.wait(timeout=5)
            return
        except subprocess.TimeoutExpired:
            continue


def run(cmd, timeout, cwd=None, stdin=None):
    # Its own process group, so stop() reaches the tools it runs too; stdin
    # is never ours (that is the JSON-RPC pipe).
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                         cwd=cwd, start_new_session=True)
    rid = getattr(_call, "id", None)
    with _procs_lock:
        if rid is not None:
            _procs[rid] = p
        cancelled = rid in _cancelled
    if cancelled:
        stop(p)
    try:
        out, err = p.communicate(stdin, timeout=timeout)
    except subprocess.TimeoutExpired:
        stop(p)
        p.communicate()
        raise
    finally:
        with _procs_lock:
            _procs.pop(rid, None)
    return subprocess.CompletedProcess(cmd, p.returncode, out, err)


def cancel(rid):
    with _procs_lock:
        _cancelled.add(rid)
        p = _procs.get(rid)
    if p is not None:
        log(f"call {rid} cancelled: stopping {p.args[0]} (pid {p.pid})")
        threading.Thread(target=stop, args=(p,), daemon=True).start()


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
        r = run(cmd, timeout, cwd=cwd, stdin=with_handover(prompt))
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


# workspace-write runs everything without asking (nobody is there to approve):
# edits, scripts, any shell command. Only the project's .claude/settings.json
# deny rules still apply. read-only still refuses edits and commands that
# change things; read-only commands (ls, cat, grep, git log) run.
CLAUDE_MODES = {
    "workspace-write": ["--permission-mode", "bypassPermissions"],
    "read-only": ["--permission-mode", "default",
                  "--disallowedTools", "Edit", "Write", "NotebookEdit"],
}


def claude_exec(prompt, cwd, sandbox, model, timeout, session_id=None):
    cmd = ["claude", "-p", "--output-format", "json"]
    cmd += CLAUDE_MODES[sandbox]
    if session_id:
        cmd += ["--resume", session_id]
    if model:
        cmd += ["--model", model]
    started = time.time()
    try:
        # The prompt goes on stdin: a long one would not fit in argv.
        r = run(cmd, timeout, cwd=cwd, stdin=with_handover(prompt))
    except subprocess.TimeoutExpired:
        return f"claude did not finish within {timeout}s", False
    try:
        out = json.loads(r.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        tail = ((r.stderr or "") + (r.stdout or "")).strip()[-800:]
        return f"claude exited with {r.returncode}.\n{tail}".strip(), False
    answer = (out.get("result") or "").strip()
    meta = {
        "session_id": out.get("session_id"),
        "sandbox": sandbox,
        "seconds": round(time.time() - started),
        "turns": out.get("num_turns"),
        "cost_usd": out.get("total_cost_usd"),
        "denied": [d.get("tool_name") for d in out.get("permission_denials") or []],
    }
    ok = r.returncode == 0 and not out.get("is_error")
    return f"{answer or '(claude gave no final message)'}\n\n[claude_task] {json.dumps(meta)}", ok


# Sessions this server started: claude_reply keeps their sandbox and folder.
_claude_sessions = {}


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
        "name": "claude_task",
        "description": (
            "Hand a task to Claude Code (a strong coding agent) and get its final answer. "
            "It works in the project folder (or `cwd`). With sandbox \"workspace-write\" "
            "(the default) it creates and edits files and runs any command, scripts "
            "included, without asking; the project's .claude/settings.json deny rules "
            "still apply. Pass sandbox \"read-only\" for look-only tasks: it reads files "
            "and runs read-only commands, and commands that change things are refused "
            "only there. Takes 1-10 minutes. Give it a self-contained prompt: it "
            "does not see this conversation. " + CHECK_FIRST + " The reply ends with a "
            "session_id for claude_reply, and lists any tool use that was refused. Claude is "
            "asked to end with a `## Handover` section."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The complete task"},
                "sandbox": {"type": "string", "enum": ["read-only", "workspace-write"],
                            "description": "Default workspace-write (can edit files in cwd); read-only to only look"},
                "cwd": {"type": "string", "description": "Folder to work in (default: the project)"},
                "model": {"type": "string", "description": "Claude model, e.g. opus or sonnet (normally omit)"},
                "timeout_secs": {"type": "integer", "description": "Default 900"},
            },
            "required": ["prompt"],
        },
    },
    {
        "name": "claude_reply",
        "description": "Send a follow-up to an earlier claude_task session (same sandbox and folder).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "session_id": {"type": "string"},
                "prompt": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 900"},
            },
            "required": ["session_id", "prompt"],
        },
    },
    {
        "name": "codex_task",
        "description": (
            "Hand a task to OpenAI Codex (a strong coding agent) and get its final answer. "
            "It works in the project folder (or `cwd`): reads files and runs commands in a "
            "sandbox that can edit files in the folder (\"workspace-write\", the default); pass sandbox \"read-only\" for look-only tasks. Takes 1-10 minutes. "
            "Give it a self-contained prompt: it does not see this conversation. "
            + CHECK_FIRST + " The reply ends with a thread_id for codex_reply. Codex is asked to "
            "end with a `## Handover` section."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The complete task"},
                "sandbox": {"type": "string", "enum": ["read-only", "workspace-write"],
                            "description": "Default workspace-write (can edit files in cwd); read-only to only look"},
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
    if name == "claude_task":
        prompt = (args.get("prompt") or "").strip()
        if not prompt:
            return "prompt is empty", False
        sandbox = args.get("sandbox") or "workspace-write"
        if sandbox not in CLAUDE_MODES:
            return f"unknown sandbox {sandbox!r}", False
        cwd = os.path.abspath(os.path.expanduser(args.get("cwd") or os.getcwd()))
        if not os.path.isdir(cwd):
            return f"no such folder: {cwd}", False
        text, ok = claude_exec(prompt, cwd, sandbox, args.get("model"),
                               int(args.get("timeout_secs") or 900))
        sid = _session_of(text)
        if sid:
            _claude_sessions[sid] = (cwd, sandbox, args.get("model"))
        return text, ok
    if name == "claude_reply":
        sid, prompt = args.get("session_id"), (args.get("prompt") or "").strip()
        if not sid or not prompt:
            return "session_id and prompt are required", False
        # A session from before a restart: the project folder, look-only.
        cwd, sandbox, model = _claude_sessions.get(sid, (os.getcwd(), "read-only", None))
        text, ok = claude_exec(prompt, cwd, sandbox, model,
                               int(args.get("timeout_secs") or 900), session_id=sid)
        new = _session_of(text)
        if new:
            _claude_sessions[new] = (cwd, sandbox, model)
        return text, ok
    if name == "codex_task":
        prompt = (args.get("prompt") or "").strip()
        if not prompt:
            return "prompt is empty", False
        sandbox = args.get("sandbox") or "workspace-write"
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


def _session_of(text):
    """The session_id in a claude_task reply's closing line, if any."""
    _, _, meta = text.rpartition("[claude_task] ")
    try:
        return json.loads(meta).get("session_id")
    except ValueError:
        return None


def send(msg):
    with _out_lock:
        print(json.dumps(msg), flush=True)


def answer_call(mid, params):
    _call.id = mid
    try:
        text, ok = call_tool(params.get("name"), params.get("arguments") or {})
    except Exception as e:  # noqa: BLE001
        text, ok = f"{type(e).__name__}: {e}", False
    finally:
        with _procs_lock:
            _cancelled.discard(mid)
    send({"jsonrpc": "2.0", "id": mid,
          "result": {"content": [{"type": "text", "text": text}], "isError": not ok}})


def main():
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        mid, method = msg.get("id"), msg.get("method")
        if mid is None:
            if method == "notifications/cancelled":
                rid = (msg.get("params") or {}).get("requestId")
                if rid is not None:
                    cancel(rid)
            continue  # other notifications
        if method == "tools/call":
            # Each call in a thread of its own: tasks take minutes.
            threading.Thread(target=answer_call, args=(mid, msg.get("params") or {}),
                             daemon=True).start()
            continue
        if method == "initialize":
            ver = (msg.get("params") or {}).get("protocolVersion") or "2025-06-18"
            result = {"protocolVersion": ver, "capabilities": {"tools": {}},
                      "serverInfo": {"name": "agents-mcp", "version": VERSION}}
        elif method == "tools/list":
            result = {"tools": TOOLS}
        elif method == "ping":
            result = {}
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32601, "message": f"unknown method {method}"}})
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": result})
    # The client is gone: stop what is still running.
    with _procs_lock:
        live = list(_procs.values())
    for p in live:
        stop(p)


if __name__ == "__main__":
    main()
