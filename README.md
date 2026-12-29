# stratachatus

**`chatus`** is a terminal chat and coding agent for local and networked LLMs, in the style of Claude Code, speaking the OpenAI-compatible API. Built in Rust with ratatui.

It started as a fork of [quinnjr/llama-chat](https://github.com/quinnjr/llama-chat) and is tuned for slow-prefill local hardware served by [Strata](https://github.com/Niko1221/Strata) or [stratarustus](https://github.com/talosh/stratarustus): the prompt prefix stays stable so the server's cache is reused, and context, thinking and memory work are budgeted. llama.cpp, Ollama and other OpenAI-compatible servers work too.

[Quick start](#quick-start) · [Memory](#memory) · [Configuration](#configuration) · [Usage](#usage) · [Coming from llama-chat](#coming-from-llama-chat) · [References](#references) · [Changelog](CHANGELOG.md)

```
chatus                                             [gemma4:latest] [Spark] [5 tools]
────────────────────────────────────────────────────────────────────────────────────
you: What files are in the current directory?

Reasoning [-] ─
  │ Let me check the current directory contents.
  │ I'll use the list_files tool to see what's there.
  └──────────

⚙ list_files {"path":"."} ✓ allowed
Cargo.toml  src/  tests/  README.md

gemma4:latest: You have 4 entries in the current directory: Cargo.toml, src/,
tests/, and README.md.

you: Create a hello world at /tmp/hello.rs

⚙ write_file {"path":"/tmp/hello.rs","content":"fn main() ..."} ✓ allowed
Wrote 42 bytes to /tmp/hello.rs

gemma4:latest: Done — wrote a hello world program to /tmp/hello.rs.
────────────────────────────────────────────────────────────────────────────────────
▸ Type a message...                              /help · /model · /server
```

## Features

- **Multi-server** — configure multiple Ollama/llama.cpp backends, switch with `/server`
- **Streaming** — token-by-token response rendering, live shell output line-by-line
- **Tool calling** — shell, read_file, write_file, edit_file, list_files, grep, web tools, todo, subagents, background jobs (see Tools)
- **MCP support** — stdio, SSE, and streamable HTTP transports with auto-detection
- **Thinking mode** — parses `<think>` tags with pretty-printed, collapsible blocks and distinct visual styling
- **Permissions** — one policy for every caller (see Tools); allow/deny/save-always/pattern prompts; `--yolo` or `yolo = true` in `[defaults]` to skip all prompts
- **Skills** — Agent Skills format (`<name>/SKILL.md` plus scripts), project (`.agents/skills/`) and global (`~/.config/chatus/skills/`); the model uses them and can write new ones
- **Project context** — loads CLAUDE.md, AGENTS.md, Cursor `.cursor/rules/*.mdc`, and `.chatus/context.md` as system prompts
- **Themes** — dark/light presets with per-color hex overrides including thinking-specific colors
- **Memory** — long-term memory with automatic conversation archival, hybrid FTS + vector search, and LLM-based extraction

## Quick start

You need Rust 1.85+ (edition 2024), a Unix-like system (developed on Linux) and a server with an OpenAI-compatible API.

```sh
git clone https://github.com/talosh/stratachatus
cd stratachatus
cargo install --path .     # installs ~/.cargo/bin/chatus
```

For a system-wide install instead:

```sh
cargo build --release
sudo install -m 755 target/release/chatus /usr/local/bin/chatus
```

Name a server and model in `~/.config/chatus/config.toml` (see [Configuration](#configuration)), then run `chatus` in your project folder:

```toml
[servers.local]
name = "Local Ollama"
url = "http://localhost:11434/v1"

[defaults]
server = "local"
model = "llama3:8b"
```

## Memory

chatus includes an optional long-term memory system that maintains two databases:

- **Global** (`~/.config/chatus/memory.db`, or `memory.global_db`) — user preferences, feedback, cross-project facts
- **Project** (`.chatus/memory.db`) — project-specific context, conversation archives

### Configuration

```toml
# config.toml
[memory]
enabled = true
embedding_model = "nomic-embed-text"  # model name for embeddings
embedding_server = "local"            # server from [servers] to use
top_n = 3                             # most memories added to a message
min_score = 0.57                      # how well a memory must fit to be added
min_score_chunks = 0.74               # the same for passages of earlier conversations
# put before a message to embed it; bge models want:
# embedding_query_prefix = "Represent this sentence for searching relevant passages: "
decay_half_life_days = 90             # time decay for curated memories
extraction_on_clear = true            # run extraction on /clear
extract_every_minutes = 180           # extraction during a long session (0 = only at its end)
archive_keep_days = 180               # conversation passages kept (0 = forever)
memory_keep_days = 0                  # remove memories unused this long (0 = never)
backup_keep = 7                       # compressed backups kept per DB (0 = none)
backup_every_hours = 24

[servers.local]
url = "http://localhost:11434/v1"
```

### Age limits and backups

Once a day, and at the start, each memory DB is first backed up: a
consistent copy (`VACUUM INTO`) compressed with zstd, as
`~/.local/state/chatus/backups/<db>/YYYYMMDD-HHMMSS.db.zst`, where `<db>` is
`global` or the project's folder name. The newest `backup_keep` stay. To
restore one, stop chatus and run `zstd -d FILE -o memory.db` in place of the
DB.

Then archived conversation passages older than `archive_keep_days`, and
memories not used for `memory_keep_days` (if set), are written to
`~/.local/state/chatus/logs/memory/<db>/*.jsonl.zst`, a log rotated and
purged like the transcript log (`[history]`), and deleted with their vectors
and search entries. Sessions left with no passages go too. If the log
cannot be written, nothing is deleted.

End-of-session extraction reads only what is new since the last one, at most
the newest 120,000 characters, so a chat that runs for months is extracted a
part at a time.

Run a server that provides the OpenAI-compatible `/embeddings` endpoint at the configured address. chatus sends requests to that server and leaves its lifecycle to the operator. If the startup probe fails, the chat log shows an error with the server address and model. Memory still saves and archives text, and recall uses SQLite full-text search whenever embeddings are unavailable.

### Slash Commands

`/remember`, `/remember-this`, `/forget` and `/memory`: see [Usage](#usage).
`/remember` saves for this folder; with `--global` for all folders, and with
`--kind=user|feedback|project|reference` it says what the note is about (else
`project`). `/forget` takes `--global` too, for the id of a global memory.

### The memory tool and the table of contents

Notes hang in a tree, like a table of contents. There are two memories, `/project`
(this folder) and `/global`, and in each a top level of four branches: `user`,
`feedback`, `project`, `reference`. A branch holds notes and further branches
(`/project/feedback/trading`), at most four levels deep, about a dozen entries each.
A note is named by its memory and number, `project#24`, and has a title, its text
and a path. A note's kind is that of the top branch it hangs under.

The model has one `memory` tool, which needs no approval:

| action | does |
|---|---|
| `toc` | the table of contents: `path` (none: the top of both memories), `depth` levels of branches (default 2), each with its summary and count; for the named branch also its notes |
| `open` | a note in full (`path: "project#24"`) |
| `search` | notes and earlier conversation passages for a `query`, dated, with each note's branch; `under` limits it to a branch. It never depends on the tree: a note filed in the wrong place is still found |
| `save` | one note (`content`, at most 2,000 characters, `title`) under `parent`; without it, under the top branch of its `kind` (the memory follows `scope`, or the kind: user and feedback are global). A note that says the same as an earlier one is merged with it |
| `branch` | a new branch (`parent`, `name`, `summary`) |
| `move` | re-files a note (`path`) under another branch (`parent`) of the same memory |
| `edit` | rewrites a note in place (`path`, new `content`, optional `title`): same number, same branch, new search vector |
| `forget` | deletes notes (`path`: one or several, `project#309 project#323`) or an empty branch; the top four branches stay. Final: the model is told to open a note and be sure first |

The `<memory>` block in a message gives each recalled note with its path, and names the
top branches that hold notes. Older databases are upgraded when first opened: every note
goes under the branch of its kind, with its number unchanged. A chatus older than this
version cannot open an upgraded database (it says so and runs without memory).

**Filing.** Notes that still hang directly under a top branch (all of them after the
upgrade, and new extracted ones) are filed under topic branches by the model: `/memory organize`
runs it now, in batches of 40 notes per memory until nothing more can be filed, and after each
memory checkpoint (every `memory.extract_every_minutes`, only while the chat is idle) one batch
is filed in the background. It changes where a note is filed and its title, never its text, and a
batch is applied only when the model's reply is whole.

**Files for people.** `memory.mirror = true` (the default) keeps a copy of the notes as files in
`memory-tree/` next to each memory DB (`<project>/.chatus/memory-tree/`,
`~/.config/chatus/memory-tree/`): a directory per branch with an `INDEX.md`, a file per note. A
background thread of the lowest priority looks at the databases every 20 seconds and, once they
have changed and settled, writes only the files that differ and removes those no longer wanted.
No model calls. Editing the files changes nothing. `/memory export` writes them now.

Design, research and what comes next (replaced notes kept as history): [docs/memory-tree-design.md](docs/memory-tree-design.md).

### How It Works

1. **Automatic archival**: Each conversation turn is chunked (500 tokens, 50-token overlap), embedded, and stored in the project database
2. **Hybrid retrieval**: User messages trigger both full-text search (FTS5) and vector search (an exact comparison with every stored vector; milliseconds). A match below its cutoff, or already in the conversation, is left out. So are the scheduled messages and cycle prompts chatus sent itself: each one would mostly match its own earlier copies. If the embedding server is down, full-text search works alone and missing vectors are added at the next start; the same happens after a change of `embedding_model`
3. **Injection**: The best `top_n` matches go in front of your message as a dated `<memory>` block, which also names the memory tool
4. **End-of-session extraction**: On `/clear` or `/exit`, the LLM reviews the conversation and extracts key facts to save as curated memories (thinking off, at most 2048 tokens, no strata conversation checkpoint). After `/clear` it runs in the background; `/exit` returns at once and leaves it to a detached `chatus --extract-session` process that survives closing the terminal or ssh, logging to `~/.cache/chatus/extract.log`
5. **During long sessions**: every `extract_every_minutes` (3 hours by default), when there are at least 4,000 new characters, the same extraction runs on what was said since the last one, while chatus is idle. The session stays open. A continuous loop never ends its session, so before this, nothing it learned was saved until `/exit`. A turn, from you or the loop, stops the extraction, and it tries again 20 minutes later. A due cycle waits for it up to three minutes, as it does for compression. The header shows `saving memories` meanwhile, and afterwards the prompt cache is warmed again
6. **Orphan recovery**: Sessions that crashed, or whose extraction failed or timed out, are extracted on a later startup in the same directory (once they are over an hour old; given up after 3 unparseable model replies)

Memories are scoped: global memories appear in all projects, project memories only in their project.

## Configuration

Config lives at `~/.config/chatus/`:

```toml
# config.toml
[servers.local]
name = "Local Ollama"
url = "http://localhost:11434/v1"

[servers.remote]
name = "GPU Box"
url = "http://gpu-box:8080/v1"
api_key = "sk-your-token-here"

[defaults]
server = "local"
model = "llama3:8b"
show_thinking = true  # show/hide thinking blocks (default: true)
timestamp_messages = false  # put the day and UTC time before each message the model gets (yours, scheduled, events)
yolo = false  # run every tool without asking, like --yolo (--ask overrides)

[theme]
preset = "auto"  # or "dark" / "light" / "ansi"

[theme.colors]  # optional overrides
# accent = "#b1b9f9"
# tool_ok = "#34d399"
# thinking_header = "#fbbf24"
# thinking_text = "#b4b4b4"
# thinking_border = "#fbbf24"
# queued = "#7dd3fc"  # messages waiting to be sent (queued / Alt+Enter)
```

Every preset uses the terminal profile's foreground for ordinary text and its
background for the chat. Set `fg` or `bg` under `[theme.colors]` to override them
on a terminal with 256-color or truecolor support. The default `auto` preset
chooses contrasting accents when the terminal reports its background or provides
a `COLORFGBG` hint. Without a background hint, `auto` uses the terminal's default
colors. Choose `ansi` to use the profile's ANSI colors for accents, or `dark` or
`light` to select an accent palette. Set `NO_COLOR` to a nonempty value to use
terminal defaults in every preset.

### Tools

| Tool | Notes |
|---|---|
| `shell` | `bash -c` (`sh -c` if there is no bash) in the project dir, stdin closed, `timeout_secs` (default 96, max 600; longer work belongs under `bg_run`); output streams live and the full output (also of failing commands) goes to the model, with hints for timeouts, prompts for input and a bare `cd` |
| `read_file` | numbered lines, `offset`/`limit` (2000 lines by default), refuses binary files; for a missing file it names similar ones |
| `write_file`, `edit_file` | `edit_file` needs a unique match or `replace_all`; on a miss it says why (line-number prefixes, whitespace) |
| `list_files`, `grep` | glob patterns incl. `**`; `grep` uses `rg` if installed, else `grep -rnIE`; `.git`, `target`, `node_modules` skipped, and with `rg` files over 100 MB unless named as the path; results capped; after 30 s it stops and returns what it has found |
| `web_search`, `web_fetch`, `research` | see Web tools |
| `todo` | Updates the task list. The bottom row shows progress, and `/tasks` shows the full list. |
| `subagent`, `bg_run`, `bg_status`, `bg_cancel` | parallel agents, background jobs |

**Long commands go to the background.** A plain `shell` call is killed after
96 s unless it passes a `timeout_secs` (up to 600). That is short on purpose:
while it runs, the chat waits and the model can do nothing else. Anything
that may take longer, such as a backtest, a scan over many files, a build or a
download, belongs under `bg_run` with `shell` (6 hours by default, up to 12):
the model keeps working and the result comes back on its own. The `shell`
and `bg_run` descriptions say so, and a command that times out comes back
with the advice to run it again under `bg_run`. `bg_run`, `bg_status` and
`bg_cancel` are always offered in full, not deferred.

**Permissions** (the same rules for the main conversation, subagents and
background jobs):

- run without asking: reading tools, web search/fetch, todo, starting subagents,
  and `write_file`/`edit_file` **inside the project** (symlinks resolved);
- ask: `shell`, `research`, writes outside the project, MCP tools of servers
  without `"trust": true`; `bg_run` asks about the tool it starts;
- background subagents cannot ask, so anything that would ask is refused there
  with an explanation.

Saved rules live in `<config>/chatus/permissions.json`, per project path. A
`.chatus/permissions.json` inside a project is ignored: a project must not
approve its own commands. At a prompt, `Enter` on an empty line or
`/always` allows and saves exactly this command (for other tools
`<tool> <arguments>`), `/allow` allows it once, `/deny` refuses, and
`/always <pattern>` saves a pattern. In a pattern, `*` is a wildcard that, for shell
commands, does not match `; & | < > $`, backticks or newlines, so `echo *` does
not allow `echo hi; rm x`.

Writing to `.git/` or `.chatus/` inside the project asks, too.

**Deferred tools.** The tool list is part of the prompt prefix the server
caches, so it never changes mid-session. Rarely used tools are listed in
`tool_info` by name and parameter names, such as
`mcp_agents_codex_task(prompt, cwd?, sandbox?, timeout_secs?)`. The model reads
a full definition with `tool_info` and calls the tool with
`use_tool(name, arguments)`. A `tool_info` call wrapped in `use_tool` is
answered as `tool_info`:

```toml
[tools]
deferred = ["subagent", "research"]
defer_mcp = true      # MCP tools too, unless the server has "alwaysLoadTools": true
subagents = "auto"    # "on", "off"; auto: off on a server that runs one request at a time
delegate_background = true  # Claude Code / Codex tasks (agents-mcp) run in the background
shell_cpus = ""       # CPU threads for shell commands and local MCP servers, as taskset writes them: "0-3,12-15" (empty: all)
shell_nice = 0        # nice value of shell commands, 1-19 (0: as chatus)
# mcp_nice = 8        # nice value of local MCP servers and what they start (unset: as shell_nice)
```

`/tools` lists everything and what is deferred. It also shows what stands in
front of every request: the system messages, the tool definitions, and each
MCP server's tools in tokens. That part is cached, but the server reads it
again after a restart or for a new chat, and a change to it in the middle of a
chat makes it read the whole conversation again. So a change to the tool list
(`alwaysLoadTools`, `defer_mcp`) takes effect when chatus starts.

**Shell commands and a local model.** An engine that does part of its work on
the CPU slows down when the agent's scripts take every core: on 26 Dec 2026
eleven Python jobs took replies from 27 to 4–11 tokens a second. `shell_cpus`
keeps `shell` commands (in the background too, and all they start) on the CPU
threads named. With it set, the shell tool's description tells the model how
many workers to start, and `OMP_NUM_THREADS` and its kin are set to that
number.

Local (stdio) MCP servers get the same CPU threads, and so does all they
start: Claude Code and Codex through agents-mcp, and the scripts those run.
`mcp_nice` is their own nice value, so that a delegated job gives way to the
chat's own commands. MCP servers reached over HTTP are not affected.

The nice values only count among programs of one login session. An engine
that systemd runs as a service is in another control group, and shares a CPU
equally with them whatever their nice value: `shell_cpus` is what keeps the
other CPU threads free for it.

### MCP Servers

```json
// ~/.config/chatus/mcp.json
{
  "mcpServers": {
    "searxng": {
      "command": "/usr/bin/node",
      "args": ["/usr/lib/node_modules/mcp-searxng/dist/cli.js"],
      "env": {"SEARXNG_URL": "http://127.0.0.1:8888"},
      "timeout": 60000,
      "includeTools": ["searxng_web_search", "web_url_read"],
      "alwaysLoadTools": true
    },
    "remote": {
      "url": "http://mcp-server:3001/mcp",
      "headers": {"Authorization": "Bearer ..."}
    }
  }
}
```

Keys follow Claude Code / Qwen Code, so their blocks can be pasted unchanged
(unknown keys are ignored): `command`, `args`, `env`, `cwd` (stdio); `url`,
`headers`, `transport` (`"sse"` for legacy HTTP+SSE servers, otherwise
streamable HTTP); `timeout` (ms per request); `includeTools` / `excludeTools`;
`trust` (no permission prompts); `alwaysLoadTools` (never deferred);
`disabled`.

Servers connect in parallel at startup and chatus waits up to 10 s for
them, so the tool list is complete before the first request. Tools appear as
`mcp_<server>_<tool>`. A stdio server's stderr and log notifications go to
`~/.cache/chatus/mcp/<server>.log`.

A project's `.mcp.json` is **not** started (a cloned repository could run any
command that way); chatus lists its servers so you can copy them into the
global file.

**Handing work to Claude Code and Codex.** `contrib/agents-mcp.py` (install it
as e.g. `/usr/local/bin/chatus-agents-mcp` and add it as a stdio server)
offers `claude_task` / `claude_reply` (`claude -p`), `codex_task` /
`codex_reply` (`codex exec`) and `agents_status` (usage left on each). Both
agents work in the project folder and may edit files there unless the call
passes `sandbox: "read-only"`. Claude (agents-mcp 1.4.0 and later) then runs
with `--permission-mode bypassPermissions`: it edits files and runs any
command, scripts included, without asking, since nobody is there to approve.
Only the project's `.claude/settings.json` deny rules still apply, e.g.
`"deny": ["Edit(/live/**)", "Write(/live/**)"]` stops its own edits in
`live/`. With `sandbox: "read-only"` it may only look, and commands that
change things are refused.

> **Warning:** deny rules on `Edit` and `Write` stop only Claude's file
> tools. A script or shell command it runs can still change those files, so
> a write-enabled task can reach anything the user running chatus can. Use
> `read-only` for tasks that should not change anything.

Claude Code's
own `claude mcp serve` is no substitute: its `Agent` tool asks before each
file write, and an MCP client cannot answer, so every write is refused.

The tasks take minutes, so in the main chat a call to `claude_task`,
`codex_task`, `claude_reply` or `codex_reply` runs in the background, as
`bg_run` would run it, even when the model calls the tool directly. The call
returns at once with a label (`claude-1`, `codex-1`, ...) and the chat goes
on. `bg_status` shows the tasks and `bg_cancel` stops one; the `claude` or
`codex` process stops with it. Claude, Codex and `agents_status` can run at
the same time: chatus sends several calls to a stdio MCP server at once, and
agents-mcp (1.2.0 and later) answers each in a thread of its own. Subagents
still wait for the result. `[tools] delegate_background = false` runs direct
calls in the foreground again. agents-mcp 1.3.0 asks each agent to end its
reply with a short `## Handover` section: files changed, what is left, how
to check.

**Watching a Claude or Codex task.** agents-mcp 1.5.0 reports each step an
agent takes, as it takes it (`Bash: python3 scripts/s077.py`, `Edit:
src/a.rs`, `says: …`), and a heartbeat every 30 s while a long step runs.
They come as MCP progress notifications and show in three places:
- the header, after the task: `⚙ claude-7 4m · Bash: python3 scripts/s077…`;
- `bg_status`, and the task's record (rewritten at most once a minute while
  it runs; `cat .chatus/handover/*_claude-7.md`);
- `~/.cache/chatus/mcp/agents.log` (`tail -f`).

How long chatus waits for a call: the server's `timeout` from `mcp.json`, or
the call's own `timeout_secs` plus 2 minutes, whichever is longer. Each
progress report extends the deadline by the server's `timeout` again, up to
6 hours. Before 0.5.70, the server's `timeout` alone applied, so a Claude
task asked to run for 25 minutes was cut off at 16 while it worked.

**Questions.** `claude -p` and `codex exec` have nobody to ask while they
work: Claude's `AskUserQuestion` is turned off. Instead, both are asked to
stop when they need a decision they cannot make, and to list it under `##
Questions`. The result then starts with those questions and how to answer
them: `claude_reply` with the `session_id`, or `codex_reply` with the
`thread_id`, in the same session. The model may also ask you.

**When a background task ends.** Every `bg_run` task, Claude and Codex
included, comes back on its own; the model does not poll. A result that
arrives while the model is working joins its next request; when it is idle,
the result starts a turn. The header lists running tasks with their age
(`⚙ claude-1 4m, codex-1 52s`); there are no "still running" turns.

- **Note to itself.** `bg_run`, and the Claude/Codex tools in the main chat,
  take an optional `handover`: why the model started the task and what to do
  with the result. It is not sent to the tool. It comes back with the result,
  which may be after the chat was compacted.
- **Tags.** They also take `tags`, short words to find the task by later
  (`["s077", "btc-gbp"]`), likewise not sent to the tool.
- **Record.** Each task has a file `.chatus/handover/<date>_<time>_<label>.md`
  in the project: tool, arguments (the prompt), the note, start and end,
  status, the last 40 progress reports, and the whole result (with Claude's
  `session_id` or Codex's `thread_id` for a follow-up). It is written when
  the task starts, at most once a minute while it reports progress, and when
  it ends or is cancelled. One still at `status: running` and not changing
  belongs to a task that chatus quit before it finished.
- **The message.** `[Background task 'claude-1' (mcp_agents_claude_task)
  completed after 5m 12s]`, the agent's questions if it stopped with any,
  the note, the record's path, and the result, shortened to fit the context.
  When it is shortened, the agent's `## Handover` section is given in full
  first.
- **Output.** Everything the task prints or reports goes to a log next to
  its record (`<date>_<time>_<label>.log`, up to 10 MiB), not into the
  context.

**Looking tasks up.** Each task's start and end also go to
`.chatus/handover/tasks.jsonl` (the newest 1000 tasks), so `bg_status` knows
this project's tasks from earlier sessions too, not only the running ones:

| `bg_status` | shows |
|---|---|
| `{}` | running tasks with their latest step, then the newest finished (15) |
| `{"tag": "s077"}`, `{"query": "spread btc"}` | tasks with that tag; with all these words in the label, command, tags, note or result |
| `{"status": "failed", "since": "24h"}` | `running`, `completed`, `failed`, `cancelled`, `finished`, `questions` (agents that stopped with some); started in the last `90s`, `30m`, `6h`, `3d`, `2w` |
| `{"label": "claude-7"}` | one task: what it ran, status, start (and loop cycle), tags, note, record, the last 40 lines of its log, the start of its result |
| `{"label": "claude-7", "grep": "error"}` | the log's lines containing the text, numbered; `tail: N` the last N; `offset: N` a page from line N (`limit` lines) |

```
2 of 37 tasks that match:
[claude-9] running · 12-24 04:12 · 4m 10s · mcp_agents_claude_task: Scan book_uk for… #s077 · now: Bash: python3 scripts/s077.py
[claude-7] completed, asks questions · 12-23 22:53 · 25m 03s · mcp_agents_claude_task: Contingent spread… #s077 #btc-gbp
```

A task left at running by a chatus that quit shows as `not running here
(chatus quit while it ran?)`. Claude and Codex tasks are numbered after the
project's history (`claude-8` follows `claude-7` from yesterday), so a label
names one task; with `bg_run`'s own labels, the newest task with that label
is shown, and its id (the record's name) picks an older one.

## Usage

```sh
chatus          # normal mode
chatus --continue   # (-c) go on with the last chat in this folder
chatus --yolo   # skip all permission prompts
chatus --ask    # ask before running tools, even with yolo = true in the config
chatus --version    # (-V); --help (-h) lists the options
```

To skip the prompts every time, set `yolo = true` under `[defaults]` in
`~/.config/chatus/config.toml`.

The header shows the model and server, then the request in progress, then
the context in use and compression:

```
Model: qwen4  Server: strata  Status: ● Online  ⚙ claude-1 4m  ↻ cycle 14
◐ Reading prompt 12s ▕██████▉         ▏ 40.0k / 76.0k 43% · 1.25k t/s · ~28s left · 13.0k cached
Context: 62.3k / 98.3k (63.3%) · Compression: idle from 34.4k, full at 78.6k · compressing segment 31 · 2 staged −9.8k
```

The second line follows each request (and each cache warm-up) stage by stage,
four times a second, each stage with its own timer:

- `Sending the request ▕███▏ 34 / 75 MB`: the upload, counted as it goes.
- `Server is preparing the request`: the body is out and the server has not
  answered yet (it parses it and matches the conversation).
- `Waiting for the engine`: the server answered and sends only keep-alives.
  The request is queued (behind background compaction, a read-ahead or
  another chat) or read from the cache.
- `Server compacts the conversation first`: strata holds the request.
- `Reading prompt`: progress bar, the speed over the last 3 s, time left.
- `Thinking`, `Answering`, `Writing a call to <tool>`: tokens and speed.

On a seamless strata server, the third line shows the server's background
compaction instead of chatus's own thresholds, read from its `GET
/v1/seamless` every 2 s (the Python and the Rust server both answer it):

```
Context: 50.1k / 147k (34.0%) · ◐ Compaction #5 writing memory 1m 32s · memory 3.0k tokens · 33 t/s · from a 66.6k view · engine 25% · 4 done
Context: 50.1k / 147k (34.0%) · Compaction: idle · starts at 65.5k · urgent at 110k · last #5 66.6k → 3.2k memory in 2m 05s, 12m ago · 5 done
```

While a job writes its memory, the speed is taken over its last 8 s on the
server's clock; then it reads the compacted conversation, and the next
request switches over. A failed job is shown in red.

A failed job, and one the server had to make without the model (its
`emergencies` counter, where it has one), is also said in the chat once,
with the reason when the server gives one (`last_failure`).

**The server owns the history.** A server that compacts a conversation of
any size knows the chat by a hash of its messages (role, content, tool
calls; not thinking), and its compactions apply only while the history it
is sent starts with the messages it compacted. On such a server chatus
never changes a message it has sent: no summary of its own, no dropped or
shortened tool outputs, whatever the size (only old thinking may be left
out). On 25 Dec 2026 a strata compaction failed, chatus shortened one old
tool output to make room, every compaction stopped matching, and the next
request was the whole 9.65M-token history.

When the server refuses the conversation, chatus sends the same history
again after 30 s, 2 min and 10 min (its compaction may finish meanwhile),
and says so. After the last try, continuous operation and scheduled
messages are held, nothing in the history has changed, and `/schedule
start` goes on once the server can compact again; a new chat is the other
way out. `/system reload` warns that a new system prompt makes the server
compact the whole history again.

**Only what follows the compacted part is sent.** After a compaction the
server answers `X-Strata-Seamless: compacted; replaced=K; …; base=<key>`.
When its `/health` says `"seamless_base": true`, the next requests send only
the messages from K on, plus `"strata_base": {"key", "k"}`. That makes the
request the size of the server's view instead of the whole chat (75 MB and
28k messages in the trading chat).

chatus still keeps the whole chat. A base is used only while the K messages
it stands for are unchanged, checked by a signature of each message that
leaves thinking out. These cases fall back to the whole chat once:

- the server no longer holds the base: it answers 409 `strata_base_unknown`
  (unless a checkpoint can stand in, see below);
- the reply does not show the base was taken: no `base=` and no
  `job=waiting`.

The base is saved with the chat, so `chatus -c` after a restart sends only
the tail too. `/usage` shows "N of M messages sent". `CHATUS_SEAMLESS_BASE=0`
turns it off. Summaries, `/btw`, memory and subagents always send their own
whole requests.

**Checkpoints.** Each compaction the server makes of the chat is saved as a
file, after the reply that first names its base. Files go in the project's
chat folder, `~/.local/state/chatus/chats/<project>/checkpoints/`, readable by
you only:

- `<time>-n<N>-<key>.json`: the server's record (its memory messages, `k`,
  the compaction number, token counts);
- a `.md` next to it, for reading.

chatus gets the record from `GET /v1/seamless/base/<key>`. A server without
that endpoint is asked once a session. For a strata server on this machine,
the records file can be named instead:

```toml
[seamless]
checkpoints = true        # save them (default)
keep_checkpoints = 200    # per project folder; the oldest go first
records_file = "/path/to/strata/home/seamless/records.json"   # when the server has no endpoint
```

`/checkpoint` lists the newest ten. It marks the ones from this chat, and a
memory that lost sections the one before it had. `/checkpoint save` asks
again now. `/checkpoint start [N]` begins a new chat from checkpoint N (the
newest by default):

- the new chat has the current system prompt and the checkpoint's memory;
- when the checkpoint is this chat's newest compaction, the messages that
  followed it come too, which is exactly what the server's model was reading;
- the old chat is saved as it was.

`/checkpoint start` is never automatic: a memory can come out short, so
starting a new chat from one is your choice.

**A new or restarted server.** A server that does not hold the chat's
compaction (another model, a restart that lost its records) would get the
whole chat and summarise it from the start: on 26 Dec 2026 that was 9,800
messages and 4.9M tokens, about three hours of engine time. Instead, chatus
sends the newest checkpoint of this very chat in place of the messages it
stands for, followed by the rest. That is the same thing the old server's
model was reading. The chat itself is not changed, and the carried-over
memory is saved with it, so `chatus -c` keeps sending it. A checkpoint is
used only when the messages it stands for are still the ones the chat sent:
each checkpoint keeps their signature. With no such checkpoint, the whole
chat goes out once, and chatus says that this can take hours.

**Another context size or model on the same port.** strata names its context
window on every reply (`X-Strata-Context`). A new value is taken at once, for
the next threshold check already, and the model's name and thinking levels
are looked up again. The running turn goes on. With a server that does not
send the header, chatus looks it up again once its `/health` answers after a
request that found no server (or a 502/503), and when the periodic health
check sees it come back. Nothing known is forgotten while a lookup runs: until
it answers, the old size stands, not `compact_at_tokens`.

`last heard 8s ago` appears when the server has been quiet for 3 s. When
the request is over, the line says where its time went:

```
Last request 52s: send 0.1s 75 MB · server 5.1s · queue 2.0s · read 19.6s 19.4k @ 1.0k t/s · think 26s 2.7k @ 102 t/s
```

Only what an OpenAI-compatible stream already carries is used.
[docs/live-status-design.md](docs/live-status-design.md) describes what a
server could add, compatibly, to show why a request waits and the server's
background work (compaction stage, progress, engine share, time left).

A continuous loop shows its cycle on the first line, and its state only
when it needs attention or says what comes next (`held · /schedule start`,
`stalled`, `waiting · next cycle 14:05:00`); what a running cycle does is
on the second line.

`/usage` has the server's own numbers for the last request: tokens, cached
tokens, and prefill and generation speed from its `timings` (llama.cpp,
strata). Prefill there counts only the tokens read, not those served from the
prompt cache. Servers without `timings` are timed by chatus and marked `≈`.
The compression part shows where idle work and full compaction start, what
runs now, summaries staged and the tokens they will free, the tokens already
recovered, and the last summary. `waits for a reply` means idle work starts
once the server has read this context. Parts that do not fit the terminal
width are left off from the end.

Chats are saved as they go, in `~/.local/state/chatus/chats/<folder>/`, one
folder per chat (readable by you only; see "Saved chats" under History for
the layout and limits). `--continue` reopens the last one
with everything the model had: messages, tool calls and results, model,
thinking level and to-do list. Commands still running when it closed are not
restarted. After `/clear` the next message starts a new saved chat.

### Slash Commands

| Command | Action |
|---------|--------|
| `/model [name]` | Switch model or list available |
| `/server [name]` | Switch server or list configured |
| `/tools` | List active tools and their size in the prompt |
| `/skills` | List skills |
| `/tasks` | Show the full task list in the chat |
| `/thinking` | Toggle thinking display |
| `/prompt` | Toggle the prompt view (see below) |
| `/mouse` | Toggle mouse-wheel scrolling |
| `/init` | Generate AGENTS.md for the project |
| `/remember <text>` | Save a memory (if memory enabled) |
| `/remember-this` | Save the last reply as a memory |
| `/forget <id>` | Delete a memory by ID |
| `/memory [list [--global\|--project]\|organize\|export\|disable]` | List the newest memories; file them under topics; write them as files; no memory until a restart |
| `/clear` | Clear conversation (runs extraction if enabled) |
| `/context [summary\|log]` | Context window breakdown (grid by category, auto-compact threshold); the last summary; what compaction did |
| `/compact [focus]` | Summarise older context now; optional focus instructions for the summary |
| `/history` | What is kept: entries on screen, the saved chat, the compression ledger, the transcript log |
| `/btw <question>` | Side question about the conversation, answered in a panel below the chat while the model keeps working; not added to the conversation (Esc closes it) |
| `/checkpoint [list\|save\|start [N]]` | The server's compactions, saved as checkpoints; start a new chat from one |
| `/think [default\|off\|low\|medium\|high\|max\|budget <tokens\|off>]` | Show or set the thinking level (sent as `reasoning_effort`; only the model's own levels when the server reports them), or a hard cap on thinking tokens (`reasoning_budget_tokens`). Also `/effort` |
| `/system [show\|reload]` | Which `SYSTEM.md` is in use; print it; re-read it |
| `/schedule [list\|start\|stop\|pause\|resume\|run NAME\|reload]` | Scheduled messages and continuous operation from `SCHEDULE.md`: `stop` holds and `start` goes on with continuous operation, `pause` and `resume` are for everything scheduled |
| `/events` | Event sources (`[[events]]`): state and counts |
| `/usage` | Token numbers: window size, in use, free, last turn, cached prompt tokens, last speed |
| `/live [on\|off]` | Live voice (branch `ikuri`): open or close the microphone |
| `/stop` | Stop the model and its tools, or a compaction. Stopping a turn also holds continuous operation (`/schedule start` goes on) |
| `/always [pattern]`, `/allow`, `/deny` | Answer a permission prompt (see Tools) |
| `/rules [remove N]` | What is always allowed in this folder; remove a rule |
| `/help [command]` | Show all commands and keys, or one command with its subcommands |
| `/exit`, `/quit` | Quit (runs extraction if enabled) |

After a command and a space, the menu lists its subcommands: `↑` `↓` choose, `Tab`
or `Enter` fills one in, and the next `Enter` runs it.

Skills are invoked by name: `/review`, `/explain`, etc.

### Keybindings

| Key | Action |
|-----|--------|
| `Enter` | Send message |
| `Alt+Enter` / `Shift+Enter` / `Ctrl+J` | Insert a newline (Alt+Enter only while the model is idle) |
| `↑` / `↓` | Previous/next line of a multi-line input, else input history (`<config>/chatus/history.jsonl`) |
| `←` `→`, `Ctrl/Alt+←→`, `Home` `End` | Move by character, word, line start/end (also `Ctrl+B/F/A/E`, `Alt+B/F`) |
| `Backspace` `Delete`, `Ctrl+W`, `Alt+D`, `Ctrl+U` `Ctrl+K` | Delete char, word back/forward, to line start/end |
| Paste | Inserted as one block at the cursor (bracketed paste); newlines kept |
| `Shift+→` / `Shift+←` | Raise / lower the thinking level (`default`, `off`, `low`, `medium`, `high`, `max`; stops at the ends) |
| `Alt+T` | Cycle the thinking level |
| `Alt+P` | Toggle the prompt view |
| Mouse wheel, `PgUp` / `PgDn` | Scroll the chat log; it stays put while new output arrives, until you scroll back to the bottom |
| `Home` / `End` (empty input) | Top / bottom of the chat log |
| `ultrathink` (in a message) | Max thinking for that turn, including its tool calls |
| `Ctrl+C` | Cancel a running compaction / Stop the model and its tools (when busy) / Quit (when idle) |
| `Ctrl+T` | Toggle thinking display |
| `Ctrl+L` | Repaint the screen (clears anything another program wrote over it) |
| `Esc` `Esc` `Esc` (quickly) | Stop (when busy) / Quit (when idle); at a permission prompt: deny |
| `Enter` while the model works | Queues the message; it is sent when the model is done |
| `Alt+Enter` while the model works | Sends the message now: it goes into the very next request, right after the current tool results, and the model carries on with it in mind |
| `Ctrl+X Ctrl+S` or `Ctrl+Enter` | Interrupt foreground work and send queued messages immediately, with any chat draft last. Background tasks continue. Ctrl+Enter requires a terminal that reports it separately from Enter. |
| `Enter` on an empty line while messages are queued | Sends them now, like Alt+Enter — for terminals where Option+Enter arrives as plain Enter (macOS Terminal unless "Use Option as Meta key" is on; Cmd+Enter never reaches the terminal) |
| `Enter` on an empty line, at a permission prompt | Always allow this command (not within a second of the prompt appearing, or of typing) |
| `/` | List of commands: type to filter, `↑` `↓` choose, `Tab` fills in, `Enter` runs |

### Prompt view

`/prompt` or `Alt+P` shows what the model actually receives. The top of the
log lists every system message at the start of the request (SYSTEM.md, project
rules, the skills list), each with its size, and then every tool definition
with its parameters. Further down, parts of messages that the chat normally
hides are marked with `⇢`: recalled memories and skill notes sent with your
message, full tool results when the chat shows only their first 30 lines,
and the text of a skill you run with `/name`. Turning it on jumps to the top;
`End` goes back to the bottom.

To start with it on:

```toml
[defaults]
show_prompt = true
```

The mouse wheel scrolls the log (`[defaults] mouse_scroll = true`, the
default). While the mouse is captured, select text with Fn+drag in macOS
Terminal, Option+drag in iTerm2, or Shift+drag in most Linux terminals; or turn
capture off with `/mouse` (or `mouse_scroll = false`) to select with a plain drag.
When tasks are active, the bottom row shows progress such as `Task 2/5`.
Run `/tasks` to see every task with its status in the chat.

### Context compaction

Chatus checks for idle inference capacity after processing foreground events.
Above the soft threshold it summarises eligible older messages in independent
segments of roughly 2K–4K estimated tokens, at most 250 words each. A tool
call with its results stays one segment however large, as long as its request
fits the window. Leftovers of 1K–2K tokens are summarised too. Idle work
starts during a tool call once the call has run for 10 s. Most calls end
sooner, and cancelling a segment delays the next turn. A permission wait can
accommodate several segments. Foreground inference cancels unfinished idle
work.

A segment request is the conversation as last sent plus an instruction that
quotes the segment. It uses the same tools and thinking level as a turn, so a
prompt-caching server reads only the instruction. Thinking is capped at 512
tokens (`reasoning_budget_tokens`). Idle work starts only after the server has
read the current context in this session, through a reply or a warm-up.
Without that, strata would read the whole conversation again for each segment
and keep nothing the next turn could reuse. An empty, overlong, truncated or
ineffective summary is retried once. After a second failure idle work skips
that segment; full compaction still covers it.

Summaries are staged first. When idle work has nothing left to summarise and
the staged summaries free at least `compact_min_tokens`, Chatus activates them
together. Activation changes early messages, so the server reads the rest of
the conversation again (51 s for 59K tokens on strata). With
`warm_after_idle_compact`, prefills the shorter conversation in the
background. The chat save file includes staged summaries and an `archive` of
the original messages with tool calls and results.

Each saved chat has a compression ledger. A segment records its stable ID,
ordered source message IDs, SHA-256 source hash, estimated token counts,
compression depth, archive references and parent segments. Restarting returns
interrupted attempts to Pending. Staged summaries survive a restart with the
foreground prompt intact. Activation checks the whole batch before replacing
any messages. Full compaction links the replacement to the superseded records.
The original message payloads are accessible by ID in `ledger.archive`.

`/context` reports maintenance activity and six message-token estimates.
**Original** expands active summaries to their original messages. **Active**
counts the messages currently sent. **Staged** counts prepared replacement
tokens. **Pending** counts eligible source tokens still awaiting a summary,
including work in progress. **Protected** counts verbatim material excluded
from the current idle plan. **Recovered** is the prompt capacity already
reclaimed by activation. `/context log` shows recent transitions, segment IDs,
token counts and depth. Older saves with evidence of compression retain their
legacy archives and summaries. Their imported history stays protected from
idle compression because those saves lack stable source IDs.

At the hard threshold Chatus activates the staged summaries if that brings the
context below the soft threshold. Otherwise it runs full compaction over the
unchanged conversation, which reuses the cached prompt. The staged summaries
are then superseded, and their text is appended to the compacted summary: a
single summary tends to drop exact values that the segment summaries kept.
The recent tail, current instructions and open tool
exchanges stay verbatim. `/compact [focus]` requests full compaction manually.
Backend cancellation latency and cache reuse depend on the inference server;
[docs/context-compression-benchmark.md](docs/context-compression-benchmark.md)
has measurements on strata.

When the context outgrows the window, Chatus avoids requests the server
would refuse:

- **The summary request is fitted to the window.** A full summary request
  normally reuses the cached prompt. When the conversation plus room for
  the summary (`summary_max_tokens`) would not fit, Chatus builds a shorter
  request and the server reads it from scratch. First it leaves out the
  thinking of the replies being replaced. If that is not enough, it leaves
  out the recent messages, which stay verbatim anyway. After that it cuts
  long outputs to a common length.
- **A summary cut off at its cap is kept.** The summary may run past its
  output cap. If at least 1,000 characters were written, the text up to the
  last complete line is used, with a note that it was cut off. The next
  attempt would read the same conversation and stop at the same cap.
- **Old thoughts go first.** When the context reaches the threshold, Chatus
  leaves out the thinking of all but the `keep_thoughts` newest replies, the
  recent messages' included. If that brings the context to 85% of the
  threshold or less, work goes on without a summary. Otherwise the summary
  is made of the trimmed history.
- **A summary answered with a tool call is asked for again,** once, with
  `tool_choice: "none"`. In the middle of a task the model tends to take its
  next step instead of summarising.
- **A request is never sent past the window.** If the summary fails and a
  reply would still not fit, Chatus frees space without the model, in this
  order, until it does: the thinking of all but the newest replies; the
  thinking of older replies and the largest older tool outputs, replaced by
  a short note saying what they were; the thinking that is left; and last,
  the largest remaining tool outputs, recent ones included, are cut to their
  start and end, with the full text saved for the model to read. If even
  that is not enough, the request is not sent, and continuous operation is
  held.
- **A refused request is retried once.** If the server still refuses a
  request as too long, Chatus takes the prompt size the server reports and
  makes room. Then it sends the request again, once per reply. Chatus
  understands the wording of strata, llama.cpp, vLLM and OpenAI.

```toml
[context]
auto_compact = true
soft_compact_threshold = 0.35
soft_compact_at_tokens = 0   # positive values override the soft fraction
compact_threshold = 0.8
compact_at_tokens = 0        # positive values override the hard fraction
keep_recent_tokens = 8192    # minimum retained recent estimate
warm_after_idle_compact = true
summary_max_tokens = 8192    # full summary: half for thinking, ≤1500 words of answer
summary_thinking = true      # summaries keep the turn's thinking level
keep_thoughts = 2            # the server sends the model the 2 latest thoughts (strata with STRATA_SEAMLESS_PREWARM=1: on every request, else from a compaction on); 0: keep_thinking decides
keep_thinking = "all"        # "turn": only the current turn's thinking; "compact": see below
thinking_reread_tokens = 6000  # with "compact": the most the server may read again to drop it
warm_after_turn = true       # "turn"/"compact": drop a finished turn's thinking at once and have the server read the result while idle
```

**Old thinking.** With `keep_thinking = "all"`, every reply's thinking is
sent back to the model for as long as the reply stays in the context. In the
trading chat that was most of the context (36–75%), so it reached the
threshold about every 13 minutes. With `"turn"`, a reply's thinking is sent
only until the next user message (yours, a cycle or a scheduled message), as
Qwen templates do with `preserve_thinking=false`. The chat and the
transcript keep it. The server then has to read the previous
turn again without its thinking, at every new message. That is cheap when
turns are short, and costly when one turn is a long run of tool calls, as in
continuous operation: measured on the trading chat with the older server, a
read of the whole context (25 to 70 seconds) at most new messages.

Two things make `"turn"` cheap now. A server with checkpoint ring (strata-wm
Q6F-I2) rewinds to the start of the turn instead of reading everything: the
median read fell from 46K to 13K tokens. And with `warm_after_turn = true`
chatus drops a finished turn's thinking as soon as the reply ends and nothing
else is going on, and has the server read the result at once, in the idle
time: the model sees exactly what it would have seen at the next message, the
waiting just moves. A new message or event stops the reading and the server
keeps what it read. On a server without the ring the early read is a full
read; leave `warm_after_turn` off there, or use `"compact"`.

`"compact"` is the middle way: old thinking is dropped only when that costs
(almost) nothing. A compaction changes the prompt from its summary on anyway,
so the thinking of what stays leaves with it; and after a short stretch (at
most `thinking_reread_tokens` for the server to read again) it goes at once.
After a long turn it stays until the next compaction. The chat and the
transcript keep all thinking in every mode.

**What a full summary looks like.** It has eight sections with fixed
headings: `## 1. Instructions`, `## 2. Facts and decisions`, then files and
code, errors and fixes, done so far, pending work, current state and next
step. When the conversation already starts with a summary, the model is told
to build on it: copy its instructions and decisions over, changing only what
later messages superseded or completed. It shortens its done items to one line
each and summarises in full only what came after. Instructions it still drops
are put back: every line of the earlier first section that no line of the new
summary matches (70% of its words) is added at the end of the new first section,
marked as carried over (at most 6,000 characters, newest kept). The
compaction note says how many.

**A project's checklist.** `.chatus/compact.md`, if present, is added to every
summary request, full and segment, before any `/compact` focus. It lists what
this project's summaries must keep, e.g. open orders with their ids. It is
read at each compaction, so edits apply at once.

The context window size is read from the server (`/v1/models`, then `/props`).
On slow-prefill hardware prefer `compact_at_tokens` over a fraction of a very
large window.

### Prompt-cache warm-up

The tool list and the system messages make up the first ~1.4k tokens of every
request. At startup (after MCP servers connect), after `/clear`, and after a
`/system reload`, `/think` or `/model` change on an empty conversation,
chatus sends a 1-token request with just those messages and the tools, in
the background while you type. The server keeps a saved point at its end, so
the first reply only reads your message (strata: ~1 s instead of ~15 s; it can
only resume from such saved points, not from a shared start of a different
conversation). Disable with `[context] warm_on_start = false`.

For this to work every request starts the same way: the first message is
always the system-prompt slot (empty when there is no SYSTEM.md, so the model
still gets no instructions), and recalled memories are placed in the user
turn, labelled as notes from earlier sessions, instead of as a system message
that could end up above the tool list.

### Side questions (/btw)

`/btw <question>` asks about the conversation without interrupting the work.
The request is the conversation as it stands (complete tool rounds only) plus
the question, built like a normal turn so the prompt cache is reused; the
answer streams into a panel at the bottom and is not kept. Thinking is capped
at 1024 tokens. On strata it is sent with `strata_checkpoint: false`, so it
does not take a conversation-cache slot from the main chat. A server that runs
one request at a time (strata) answers it between the main work's requests,
and the main work waits for it meanwhile. Esc closes the panel (cancels it if
still running); a new `/btw` replaces it.

### Subagents and one-slot servers

A server that runs one request at a time (strata; llama.cpp without
`--parallel`) keeps one conversation loaded. Subagents there take turns,
and each turn re-reads the agent's whole prompt, because the other agent's
conversation replaced it. In one trading session two agents re-read about
433,000 tokens (about 6 minutes of reading) where one after the other would
have read about 80,000, and the main chat re-read its 62,000 tokens
afterwards. So with `[tools] subagents = "auto"` (the default), chatus asks
the server's `/props` for `total_slots` at the start, before the first
request, and on `/server` and `/model` changes. With 1:

- If Claude Code or Codex is connected through `contrib/agents-mcp.py`
  (`*_claude_task`, `*_codex_task`), the `subagent` tool stays listed, but
  its description, and the answer to a call, point there. The model is told
  to check usage with `agents_status` first. The task runs in the
  background (see "Handing work to Claude Code and Codex"), so the chat
  goes on and the result starts a turn of its own. Claude and Codex can work
  at the same time. The agent does not see the conversation or `SYSTEM.md`, so
  its prompt must carry the rules. With no usage left, or for a small task,
  the model does the work itself.
- If neither is connected, there is no `subagent` tool.
- `bg_run` with `subagent` is refused the same way.

The start of the chat says which applies. `subagents = "on"` or `"off"`
decides regardless of the server.

### Subagents on screen

Each subagent's reasoning streams into the log as `[agent-N] Reasoning` (hidden
with the rest of the thinking by `/thinking`), and while they run a status line
per agent stays at the bottom: waiting for the server, reading the prompt (with
progress), thinking (time and ~tokens), writing, or running tools. Subagents
use the main chat's thinking level and budget.

### Prompt reading progress

While the server reads the prompt, chatus shows how far it is instead of
"Thinking": `Reading prompt 13.5k / 48.0k (25%, 2.0k cached) · ~4m 36s left`.
It asks for this with llama.cpp's `return_progress` (strata supports it too);
servers without it ignore the field and the plain indicator stays. It is not
sent to api.openai.com, which rejects unknown fields.

### Plain marks and emoji

The chat draws colour emoji as plain text. Check and cross marks become ✓ and
✗ (✅ ☑ ✔ as ✓, ❌ ❎ ✖ as ✗). Every other emoji becomes a word in brackets:
colour circles and squares by colour (`[red]`, `[green]`), common signs by what
they say (`[alert]` for 🚨, `[warning]` for ⚠️, `[star]`, `[up]`, `[down]`,
`[fast]`, `[time]`, `[money]` and so on), anything else `[icon]`; the same one
repeated is `[red x2]`, and selectors, skin tones and joined sequences count as
one. Terminals disagree on how wide such sequences are, and the pictures add
nothing to a log. Only the screen changes: what the model wrote is sent and
saved as it was, and what you type is shown as typed.

### Thinking

Reasoning streamed in `reasoning_content` (strata, llama.cpp, vLLM) or
`reasoning` (Ollama, OpenRouter) is shown as a thinking block (`t` toggles it)
and sent back in `reasoning_content`, so templates that keep reasoning across
tool-loop steps see it. Inline `<think>` tags keep working as before.

**Thinking that goes in circles** is cut while it streams. Two kinds were
seen in chats that run for months:

- *Loops*: the model means to act but only says so, over and over ("OK." /
  "Let me do it." / "I'll call the shell tool."), sometimes for 100k
  characters. When at most 20 of the last 40 lines differ (compared without
  case and punctuation) for 2,000 characters, the reply is cut. Shorter
  stutters, which models often get out of by themselves, are left alone.
- *Too long*: thinking past `max_chars` in one reply.

The cut reply's thinking stays on screen but not in the conversation; the
model is sent a note that quotes the repeated lines (or the end of its
thinking) and tells it to act now, and the request starts again; in
continuous operation the note names the cycle. After `max_cuts` cuts in a
row the turn ends as failed (the loop's next cycle follows after its error
pause). Subagents are cut the same way. `/think` shows the settings.

```toml
[thinking]
loop_guard = true   # cut loops
max_chars = 50000   # cut thinking longer than this (about 4 per token; 0 = no limit)
max_cuts = 2        # cuts in a row before the turn stops
```

**A turn that cannot end.** A turn ends only with a reply that has no tool
call. A model that believes every reply needs one writes its summary, adds
`echo "turn ended"`, gets the echo back, and is asked for another reply. In
one trading chat this went on for about 50 replies a cycle. chatus counts the
replies in a row that go nowhere: their tool calls only print (a bare `echo`,
`printf`, `true` or `:`, with no redirect, pipe or `&&`), or their text says
again what an earlier reply of the same turn said (8 words or more, 80% of
them shared). A new user message, scheduled message, event or background
result starts the count again.

- After 2 such replies the last tool result gets a note: a tool call never
  ends a turn; if the work is done, reply with text and no tool call.
- After 4, chatus ends the turn itself and says so. In continuous operation
  the next cycle tells the model that its last turn was ended for this.

The cycle's closing instruction and the `next_cycle` tool also say how a turn
ends: a reply with no tool call ends it; every tool call, echo included,
continues it.

Where the server supports it, `/think budget <tokens>` ends long thinking
more gently: the server closes it and the model answers with what it has.

Start-up defaults: `[defaults] reasoning_effort = "medium"` and
`reasoning_budget_tokens = 4096`. On Qwen-style templates the level is written
into the prompt, so changing it makes the next request re-read the context once
(the prompt cache cannot be reused); the budget does not affect the prompt.

**Models with fewer levels.** Not every model has every level. Some always
think and have no off, and some top out at high. A server can say which levels
its model has in its `/v1/models` entry:

```json
{"id": "nemochonk-nano", "context_length": 131072,
 "reasoning_efforts": ["low", "medium", "high"], "thinking_off": false}
```

chatus then:

- **Sends the nearest level the model has.** That is the next level up, else
  the next one down. `max` and `ultrathink` go as the highest level and `off`
  as the lowest. The header and `/think` show what is sent.
- **Limits the controls.** `/think`, Alt+T and Shift+arrows offer only the
  model's levels. Asking for a missing level says so and sets the nearest one.
- **Uses the lowest level for quiet side jobs.** Memory notes, filing and a
  summary with `summary_thinking = false` would otherwise ask for no thinking.

For a server that does not report levels, name them yourself. This setting
also wins over what the server says:

```toml
[thinking]
levels = ["low", "medium", "high"]
```

If neither the server nor the setting names any levels, every level is
offered and sent as it is. When a server refuses a level, the error is
followed by a note pointing to `/think` and this setting.

When the server lists exactly one model and its name is not the configured
one, chatus shows the server's name. Such a server serves its one model
whatever name it is sent.

### Large tool outputs

A tool output larger than `[context] max_tool_output_tokens` (default 4000,
and at most a quarter of the compaction threshold) is cut before it is first
sent. It is never shortened after that: the server would have to read
everything behind it again. The full output is saved to
`~/.cache/chatus/tool-output/` (newest 200 kept), and the model is told how to
read the rest.

- Tool output is counted at 3 bytes a token at most (digits at 1 each). It is
  mostly JSON and numbers, which the tokenizer splits finer than prose.
- A JSON output loses whole entries of its longest list, not parts of them:
  the first entries and the last stay, a string in their place says which were
  left out, the rest stays as the server wrote it, and the note gives a `jq`
  command for the others.
- Other output keeps its first and last lines.
- Single tools can have their own limit, by name, or by an MCP tool's own name:

```toml
[context.tool_output]
watch_list = 2000
read_file = 8000
```

The better fix is in the MCP server: a short form of its answers (only what is
active, a `limit`, chosen fields).

### Tools that crash or hang

Every tool call ends with a result, so a turn never waits for one that is
gone. A tool that crashes returns an error the model reads, and the crash is
kept in `~/.cache/chatus/panics.log`. `shell`, MCP tools and `research` have
their own time limits; the file tools, `grep` and `memory` are given up after
120 s, `web_fetch` and `web_search` after five times `[web] timeout_secs` plus
30 s. After 10 minutes without progress the header and the heartbeat file say
`stalled`.

### Web tools

Three built-in tools, offered to the model automatically:

| Tool | What it does | Permission |
|---|---|---|
| `web_search` | Search; returns titles, URLs, snippets | runs without asking |
| `web_fetch` | Read a page as markdown: main article extracted (readability), converted with htmd, returned in chunks of `fetch_chunk_chars` with a `start=` to continue; pages cached for an hour | runs without asking |
| `research` | Hand a hard question to an external agent CLI (Claude Code or Codex) that searches and reads the web itself and returns a sourced report (1–10 min) | asks every time; max calls per session |

Fetched text and reports are wrapped in `<web_page>` / `<research_report>`
tags marked as untrusted data. Reports are saved in
`~/.cache/chatus/research/`, pages in `~/.cache/chatus/web/`.
Test a tool without the model: `cargo run --example webtool -- web_search '{"query":"ratatui"}'`.

**Search backends**, tried in order until one returns results:

- `searxng`: a local [SearXNG](https://docs.searxng.org/) instance (free, no key;
  needs `search.formats: [html, json]` in its settings).
- `exa`, `tavily`, `brave`: used only when a key is configured (or
  `EXA_API_KEY` / `TAVILY_API_KEY` / `BRAVE_API_KEY` is set).

**Page fallback:** `fetch_fallback = "jina"` sends pages that extract to almost
nothing (JavaScript-only sites) and PDFs to [Jina Reader](https://jina.ai/reader)
(keyless: 20 requests/min; the URL leaves your machine). Off by default.

**Research backends**, both run from an empty scratch directory with no project
files:

- `claude`: `claude -p` limited to WebSearch/WebFetch, no MCP servers, no user
  or project settings, no saved session. Uses your Claude subscription.
- `codex`: `codex --search exec` with its shell, apps/connectors, plugins, image,
  browser and computer tools disabled, read-only, user config ignored. Uses your
  ChatGPT subscription. (On Linux Codex warns when bubblewrap cannot create user
  namespaces; its shell is disabled here, so that sandbox is not relied on.)

```toml
[web]
enabled = true
search_backends = ["searxng", "exa", "tavily", "brave"]
searxng_url = "http://127.0.0.1:8888"
# exa_api_key = "..."   tavily_api_key = "..."   brave_api_key = "..."
max_results = 8
fetch_chunk_chars = 20000
fetch_max_bytes = 5000000
timeout_secs = 20
cache_ttl_secs = 3600
fetch_fallback = "none"   # or "jina"

[research]
backends = ["claude", "codex"]   # first one installed is the default
# claude_model = "sonnet"   codex_model = "..."
timeout_secs = 600
max_calls_per_session = 10
```

`/tools` lists the active tools, backends, and the size of the tool definitions.

### Events from other programs

A program can tell the chat when something happens, as the schedule does at a
set time. The paper exchange of dzambala does it for a market: the model asks
for a watch (`watch_add`: "XRP/USD up 2% in 5 minutes", "above 0.65", "out of
its 30-minute range", "trend turned up"), and when it fires, the chat gets a
message.

```toml
[[events]]
name = "market"
mcp  = "dzambala"      # the address and token of this server in mcp.json
# or: url = "http://127.0.0.1:8765", token_file = "~/.config/dzambala/mcp_token"
# min_severity = "WARNING"   # INFO (default), WARNING, ACTION_REQUIRED, CRITICAL
# max_age_minutes = 30       # older events, e.g. from while chatus was not running, are skipped
# note = "..."               # replaces the line that ends each message
# interrupt = "WARNING"      # from this severity an event stops the reply being written ("off": it waits)
# react_thinking = 1500      # thinking tokens for the first reply to an event (0: as the level says)
```

The source serves `GET /events` (one JSON object per line; see
`src/events.rs`). chatus keeps the connection, tries again with a growing
pause when it fails, and asks again after the last event it saw, so none is
read twice, and none is lost across a restart (the last ids are in
`~/.local/state/chatus/events-state.json`).

An event reaches the model as a message that begins
`[Event · market · WARNING · 14:02] XRP/USD up 2.31% in 5 min`, followed by
the details and a line saying it is information from the monitor, not an
instruction from you:

- the model is not working: it starts a turn, like a scheduled `interrupt`
  message. Continuous operation goes on after it as usual;
- the model is working: the event goes into its very next request, after the
  tool results that are in. It never causes a request of its own, so on a
  one-slot server the context is not read again for it;
- the model is only writing (thinking, answering, writing a tool call) and the
  event is at `interrupt` severity (WARNING by default): the reply is stopped and
  the event read at once, so a long reply does not make it wait. A tool that
  runs, such as an order being placed, is never stopped, and a stopped reply
  happens at most once in 30 seconds;
- a tool that only waits (a shell command that only sleeps) is ended at once
  by an event at `interrupt` severity, with the result "ended early: an event
  is waiting". Tools that do work are never stopped;
- events that come together go out together: an idle chat waits until none has
  come for 0.3 s (at most 1 s after the first), so a burst costs one request;
- the first reply to an event thinks at most `react_thinking` tokens (1500 by
  default): react fast, and think more only when acting;
- Ctrl+C on continuous operation or `/schedule pause` holds events too: they
  wait, and are dropped if they are older than `max_age_minutes` when you
  go on;
- `/events` shows each source, whether it is connected, the last event, and the
  counts.

### Scheduled messages

`SCHEDULE.md` (in `~/.config/chatus/` and/or the project root; both are
read) holds messages that are sent to the model on a schedule. Each `##`
heading is one entry, the `- key: value` lines under it are its settings, and
the rest is the message:

```markdown
## Morning check
- when: 0 9 * * 1-5
- mode: queue
- missed: once

Check CI and summarise any failures.

## Still on track?
- when: every 30m
- mode: interrupt

Re-read the todo list and say in one line whether you are on track.
```

| Key | Values |
|---|---|
| `when` | cron `minute hour day month weekday` in local time (`*`, `1-5`, `1,15`, `*/10`, `mon`..`sun`, `jan`..`dec`, `@hourly` `@daily` `@weekly` `@monthly`), or `every 30m` / `every 2h` / `every 1d`, `at 14:30` (daily), `at 2026-12-01 09:00` (once), or `continuous` (below) |
| `mode` | `queue` (default): sent when the model is idle and the input line is empty. `interrupt`: sent right away when idle; while the model is working, it goes into the very next request, after the current tool results, instead of waiting for the task to finish |
| `missed` | `skip` (default) or `once`: a run missed while chatus was not running is sent once at startup |
| `enabled` | `true` (default) / `false` |
| `pick` | `cycle` or `random`: the message is several variants separated by `---` lines (below) |
| `depth` | with `pick: random`: up to this many variants combined in one message (default `1`; below) |

With `pick`, an entry holds several messages. Put a `---` line between them.
A `---` inside a code fence is not a separator.

```markdown
## Operational watchdog
- when: every 1h
- pick: random

Review price moves since your last check.

---

Pick one recent paper trade and evaluate how it played out.

---

Delegate one research question you have been putting off.
```

`cycle` sends the variants in order: 1, 2, 3, 1, … `random` deals them from
a shuffled deck, so each variant comes once per round. A new round never
starts with the variant that just ran: plain random repeats itself more
often than it seems to. The variant is chosen when the message is queued. A
queued message keeps its variant through edits, as long as that variant
still exists. The position in the cycle or deck survives restarts. Without
`pick`, the text is one message as before, `---` lines included. This works
for `when: continuous` too, where it varies what each cycle focuses on. The
chat shows which variant was sent (`◷ NAME (2/3)`, `↻ NAME (2/3) · cycle 7`),
and `/schedule` shows how many variants each entry has.

`depth` combines variants at random. With `depth: 3`, each message is made of
one, two or three variants, each number equally often, joined with an empty
line between them:

```markdown
## Autonomous operation
- when: continuous
- pick: random
- depth: 3
```

They come from the same deck, so each variant is still sent once per round. No
variant is in a message twice, or in two messages in a row while there are
others. The chat shows which were combined: `↻ NAME (2+5+1/9) · cycle 7`.
chatus before 0.5.84 does not know `depth` and takes the line, and all below
it, as message text: update first.

The model sees `[Scheduled message "NAME" (when)]` before the text; the chat
shows `◷ NAME`. A message that is still waiting is not queued twice. Files are
re-read when they change, no restart needed (checked every 10 s, which is also
the timing resolution); a message still waiting is sent as edited, or not at all
if removed or disabled. Last runs and variant positions are kept in
`~/.local/state/chatus/schedule-state.json`. Several chatus instances share
that file, and each one saves only its own entries.

`/schedule` lists entries with next and last run; `/schedule run NAME` sends
one now; `/schedule pause` / `resume`; `/schedule reload`.

#### Continuous operation

An entry with `when: continuous` keeps the model working: whenever it has
finished, it gets the entry's message again after a pause, instead of
waiting for you.

```markdown
## Autonomous operation
- when: continuous
- max: 30 per hour

Review your current operational state, select the next highest-value
activity and continue pursuing your permanent objective.
```

| Key | Values |
|---|---|
| `pause` | time between cycles: `0` or `0s` (default: at once), `30s`, `2m`, `1h` |
| `max` | cycles per hour: `30` (default), `0` for no limit |
| `wait` | the longest the model may put off a cycle with `next_cycle`: `1m` to `12h`. Leave it out and `next_cycle` is not offered: each cycle follows the last after `pause` |

Anything that needs the model goes first: your messages, scheduled messages
and finished background tasks start turns of their own. The next cycle
starts when all of these are true:

- the model is idle, the input line is empty and no key was pressed for a
  minute;
- the pause has passed. It grows after a failed request (1, 2, 4…
  minutes). A turn that answered a message of yours is followed by the same
  pause as any other. With `[schedule] idle_backoff` set (below), it also
  doubles after each turn that called no tool;
- fewer than `max` cycles started in the last hour;
- no context compression is running (it gets up to 3 minutes to finish).

**Idle backoff** (`config.toml`, off by default):

```toml
[schedule]
idle_backoff = "2m"   # "off" (default), or the longest wait, e.g. "2m", "30m"
```

When it is set, the second turn in a row without a tool call waits twice the
pause (at least 20 s), the next four times, and so on, up to `idle_backoff`.
A tool call, a `next_cycle` wait or a message of yours resets it. It saves
engine time when a model only answers in text, but it also leaves gaps in a
loop meant to keep watching, so it is off unless asked for. The header then
says `next cycle 11:32:27 (6 turns without a tool call)`.

The model sees `[Continuous operation "NAME" · cycle N · Thu 2026-12-24
13:18:05 UTC]`, the message, any running background tasks ("do not start them
again") and how the last cycle failed, if it did. The closing instruction
tells it to take the time and cycle number from that header, not to work them
out from its earlier replies: a model that heads each reply with them
otherwise counts on from its last one, a minute and a cycle at a time, and
drifts by hours when cycles come seconds apart. The chat shows each cycle as `↻ NAME · cycle N` followed
by the message. The closing instruction is the same every cycle, so only
the prompt view (`/prompt`) shows it. With `wait` set it can call `next_cycle(minutes, reason)`
(up to `wait`) when nothing useful can be done; a scheduled message, you or a
finished background task can still start a turn sooner, and such a turn ends
the wait unless it calls `next_cycle` again. Work handed to `bg_run` or
subagents is no reason to wait: its result starts a turn. Shell commands under
`bg_run` may run up to 12 hours (6 by default), so long jobs such as `codex
exec` need no `nohup … &`, which chatus cannot follow. The chat is saved before each
cycle. The header shows the cycle and what is going on, e.g. `↻ cycle 14 ·
waiting · next cycle 14:32:10 (pause)`.

Ctrl+C while the model works stops the turn and holds the loop (between cycles
it quits); `/schedule stop` holds it and lets a running turn end; `/schedule start` goes on at
once, and `/schedule pause` stops it with the other messages. The first cycle
comes a minute after chatus starts, so `chatus -c` picks the loop up again
after a restart.

A heartbeat file, `~/.local/state/chatus/heartbeat/<project path>.json`, says
what this chatus is doing: `thinking`, `tool`, `delegated` (subagents,
background tasks), `compressing`, `waiting` (with `next_cycle_at` and any
`wait_reason`), `held`, `paused`, `error` (`last_error`), `stalled` (busy, no
stream, tool or compression event for 10 minutes), `idle` or `stopped` (on
exit). It is rewritten every 10 s (`updated_at`): an older one means chatus is
gone. It is also a lock. While a chatus whose heartbeat is current runs the
loop, a second one in the same project leaves the loop alone. After a crash,
the next chatus tells the model what the last heartbeat showed, so work that
may have been half done is checked before it is repeated. A `next_cycle` wait
carries over a restart (held to the entry's `wait`), and so does a hold.

### Long-running chats

chatus is built to run one chat for months. Everything that grows with time
is kept to a fixed size; what it lets go of goes to a compressed transcript
log.

- **The screen** keeps the last `scrollback` entries (default 1000). Older
  ones move to the log in steps of a tenth, not while you are scrolled back
  (up to twice the limit). A line at the top says how many and where.
- **Drawing** lays out each entry once and keeps it; a frame draws only
  what is in view. It costs the same after an hour or a month.
- **The saved chat** (`--continue`) holds the screen's entries, the
  conversation and the ledger. A save writes only what changed, on a thread
  of its own, so the screen never waits for the disk (see below).
- **The compression ledger** keeps what the live prompt needs. Superseded
  records and the originals behind committed summaries go to the log.
- **Background tasks**: the 32 newest finished ones are kept for
  `bg_status`, each with its last 100 output chunks.
- **Housekeeping**, at the start and once a day: log files past their age
  or size limit, saved tool outputs and research files older than
  `cache_keep_days`, and chatus's own logs (MCP servers' stderr,
  `extract.log`) cut back past 8 MiB.

The log is `~/.local/state/chatus/logs/<folder>/YYYYMMDD-HHMMSS.jsonl.zst`:
JSON lines, one zstd frame per batch, a new file past `log_rotate_mb`.

```sh
zstdcat ~/.local/state/chatus/logs/-home-me-project/*.zst | jq -c 'select(.kind == "entry") | .data'
```

Each line is `{"t": time, "chat": chat file name, "kind": "entry" | "ledger", "data": …}`.
An `entry` is a chat entry as the screen had it (`User`, `Assistant`,
`Thinking`, `ToolCall`, `ToolOutput`, …). A `ledger` line is a compression
record (`record`) or an original message (`message_id`, `message`).

```toml
[history]
scrollback = 1000      # entries on screen and in the saved chat; 0 = all
log = true             # keep what leaves in the transcript log
log_rotate_mb = 16     # new log file past this size (compressed)
log_keep_days = 180    # delete log files older than this (0 = by size only)
log_max_mb = 2048      # at most this much log per folder (0 = by age only)
cache_keep_days = 30   # saved tool outputs and research files (0 = keep)
chats_keep = 20        # saved chats per folder for --continue
chats_keep_days = 90   # delete closed chats unchanged this long (0 = by count and size)
chats_max_mb = 4096    # at most this much saved chat per folder (0 = no limit)
```

#### Saved chats

On a seamless server nothing leaves the conversation: the server compacts
its own copy and needs every original message to recognise the chat. A chat
that runs for weeks reaches tens of thousands of messages, so it is kept as
a segmented log rather than one file:

```
<id>.chat/
  state.json               # small parts, and which files hold the rest
  conv/000000000000-000003.jsonl.zst   # cold segments: zstd level 19
  conv/000000024911-000019.jsonl       # the two newest: plain, appended to
  screen-000412.json.zst   # the screen's entries
  ledger-000408.json.zst   # the compression ledger
<id>.lock                  # held while the chat is open
```

- One message per line, `{"id": …, "m": …}`. A segment rolls past 4 MiB;
  all but the two newest are compressed (about 5.7x; read them with
  `zstdcat`).
- A save compares message IDs with what is on disk: new messages are
  appended, a few edited ones are patched in their segment, and a history
  that changed in its structure is cut and written from there. On a
  28,000-message chat a save took ~170 ms of the screen's time and wrote
  90 MB; now it takes ~1.5 ms and writes what is new.
- Crash safety: replaced files get new names and are synced before
  `state.json`, the commit point, names them; `state.json` is replaced
  atomically. Only the lines it counts are read, so a line half-written in
  a crash is ignored.
- Closed chats are deleted past `chats_keep` per folder, after
  `chats_keep_days` unchanged, and the oldest first while the folder holds
  more than `chats_max_mb`. The open chat is never deleted.
- A chat saved as one `.json` file by an older chatus is converted on its
  first save; converting a 90 MB chat takes about a minute on the writer
  thread.

### System prompt

The system prompt is a markdown file, `SYSTEM.md`. The first one found is used:

1. `<project>/SYSTEM.md` (project root)
2. `~/.config/chatus/SYSTEM.md`

With neither, no system prompt is sent and the model starts clean. Project
rules (`CLAUDE.md`, `AGENTS.md`, `.chatus/context.md`, `.cursor/rules`)
are still added as separate system messages.

Placeholders: `{{cwd}}`, `{{date}}` and `{{time}}` (UTC, when the session
started), `{{os}}`, `{{shell}}`. Nothing else about the environment is sent
unless the file asks for it.

For the current time on every turn, `[defaults] timestamp_messages = true`
puts `[Wed 2026-12-09 10:51 UTC]` on a line before each user message (off by
default): the ones you type, Alt+Enter messages, scheduled and cycle messages
and loop-guard notes. An event from a monitor carries the same stamp in its
header (`[Event · market · WARNING · Tue 2026-12-15 08:53 UTC]`, the time it
happened); the chat shows only the clock time. It goes into the message, not
the system prompt, so the prompt cache stays valid. Cycle headers and
background results carry the time to the second whether this is on or not.

`/system` shows which file is in use, `/system show` prints it, and
`/system reload` re-reads it into the running session. The server's prompt
cache starts at the system prompt, so a reload in a long conversation costs
one full re-read.

### Skills

A skill is a folder with a `SKILL.md`, in the
[Agent Skills](https://agentskills.io) format used by Claude Code, Codex and
others, plus any scripts or reference files it needs:

```markdown
---
name: line-count
description: Count lines in the .txt files in this project.
---
Run `python3 .agents/skills/line-count/scripts/count.py` and report its output.
```

Folders, later ones winning when two skills share a name:

| Folder | Use |
|---|---|
| `~/.agents/skills/` | shared with other agent tools |
| `~/.config/chatus/skills/` | all projects |
| `.chatus/skills/` | older location (flat `<name>.md` files still work) |
| `.claude/skills/` | skills written for Claude Code |
| `.agents/skills/` | this project |

The model gets a short system message listing each skill's name,
description and path, plus where to write new ones. When a task matches, it
reads the `SKILL.md` with `read_file` and runs the scripts with `shell`, which
asks as usual. It can add or change a skill by writing the files. Edits are
picked up within seconds. A change mid-conversation is announced with the
next tool result or message, and the list itself is rebuilt at `/clear` and
at the next session, so the cached prompt start stays the same.

You can also run a skill yourself with `/name`. In the frontmatter,
`disable-model-invocation: true` keeps a skill out of the model's list, and
`user-invocable: false` hides it from `/name`. `/skills` lists skills and
folders. To leave the model's prompt without the list:

```toml
[skills]
list_in_prompt = false
```

### Per-Project Config

```
SYSTEM.md              # system prompt (overrides ~/.config/chatus/SYSTEM.md)
.agents/skills/        # project skills: <name>/SKILL.md (+ scripts)
.chatus/
└── context.md         # project rules (extra system message)
```

The app also reads `CLAUDE.md`, `AGENTS.md`, and `.cursor/rules/*.mdc` from the project root for compatibility with other AI tools.

## Architecture

Event-driven async app with tokio. Three input sources feed a central mpsc channel:

```
Terminal input (crossterm) ──┐
API stream (reqwest SSE)   ──┼──▸ Event Channel ──▸ App State Machine ──▸ ratatui render
MCP clients (stdio/http)   ──┘
```

## Coming from llama-chat

The command is `chatus`, the crate is `stratachatus`, and the folders follow:

| What | Before | Now |
|---|---|---|
| Config, `SYSTEM.md`, `mcp.json`, skills, permissions, global memory | `~/.config/llama-chat/` | `~/.config/chatus/` |
| Logs and caches | `~/.cache/llama-chat/` | `~/.cache/chatus/` |
| Saved chats, schedule state | `~/.local/state/llama-chat/` | `~/.local/state/chatus/` |
| Project memory, context and skills | `<project>/.llama-chat/` | `<project>/.chatus/` |

(Linux paths; other systems use their own config, cache and state directories.)

At startup `chatus` moves an old folder to its new name (a project's on first run in that project) and says so in the chat. It never moves onto a folder that already exists. This takes the folders away from an installed `llama-chat`, so don't run both. If a project tracks `.llama-chat/` in git, commit the rename.

Update scripts, aliases and `.gitignore` entries that name `llama-chat`, then remove the old binary (`cargo uninstall llama-chat`, or delete it from where you installed it).

## Optional: embedding service

[`contrib/llama-embed.service.d/`](contrib/llama-embed.service.d) holds a systemd drop-in for a llama.cpp embedding server, as used by [Memory](#memory). It is an example from one machine: check the port and model against your own unit.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

Memory tests that need a real embedding server are skipped unless `CHATUS_EMBED_URL` is set. See [CONTRIBUTING.md](CONTRIBUTING.md).

## References

- [quinnjr/llama-chat](https://github.com/quinnjr/llama-chat): the project this was forked from, by Joseph R. Quinn
- [Strata](https://github.com/Niko1221/Strata): the inference engine chatus is tuned for
- [stratarustus](https://github.com/talosh/stratarustus): a Strata-derived engine in Rust
- [llama.cpp](https://github.com/ggml-org/llama.cpp), [Ollama](https://github.com/ollama/ollama): other supported servers
- [Model Context Protocol](https://modelcontextprotocol.io), [Agent Skills](https://agentskills.io): the tool and skill formats
- [ratatui](https://ratatui.rs): the terminal UI library

## License

MIT, see [LICENSE](LICENSE). Original work © Joseph R. Quinn; changes in this fork © Andriy Toloshnyy.
