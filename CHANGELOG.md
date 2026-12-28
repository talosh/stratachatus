# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- agents-mcp 1.4.0 runs write-enabled Claude tasks (`sandbox: "workspace-write"`, the default)
  with `--permission-mode bypassPermissions` instead of `acceptEdits`. They can now run any
  command, scripts included. Before, commands such as `python3 script.py` needed approval nobody
  could give, so tasks wrote scripts they could not run. Only the project's
  `.claude/settings.json` deny rules still apply. These rules stop Claude's own edits, but not a
  script or command that changes the same files. `read-only` still refuses edits and commands
  that change things.

## [0.5.85] - 2026-12-28

Help that is complete, and errors that say what to do. `/schedule stop` and `start` worked but no list of commands had them, nor
`/memory disable`, `/think budget`, `/remember --global` and others.

### Added

- `/help NAME` explains a command's subcommands and options, e.g. `/help schedule`. `/help` lists all keys.
- After a command and a space, the menu lists its subcommands. Tab or Enter fills one in; the next Enter
  runs it.
- `/memory list` takes `--global` and `--project`; `/forget` takes `#42` as well as `42`.

### Changed

- The menu, `/help` and the errors for a wrong subcommand come from one table. Tests check that each
  subcommand in it works and that the README lists every command.
- `/schedule resume` says so when continuous operation is still held.
- `/context` with an unknown word is an error; it used to show the normal report.
- Error messages say which file they are about, what there is instead, and what to do:
  - `/schedule start`, `stop` and `run` name the schedule files, the entries there are, an entry that is
    switched off, and the mistakes in the files. Mistakes name the setting (`pause: ...`).
  - A mistake in `config.toml` or `mcp.json` names the file at the start. Hints about them give the path.
  - Wrong tool arguments: the model is told which ones the tool takes.
  - A path that does not exist is answered with similar ones in `list_files` and `grep` too, and a
    failed write names the file.
  - Memory, saved chat, transcript log, `/server`, `/model`, `[[events]]`, `bg_cancel` and MCP server
    errors name the file, the server or the choices.

### Fixed

- `/checkpoint start` with something that is no number started a chat from the newest checkpoint.
- An MCP call whose arguments are broken JSON was sent without arguments. It is not sent now, and the
  model is told.
- A `SCHEDULE.md` that exists but cannot be read was passed over in silence. It is reported now.
- "Continuous operation held" named Ctrl+C also after `/stop` or Esc. The note at its start said that
  Ctrl+C holds it, but between cycles Ctrl+C quits.
- `/help` did not know `/effort` and `/checkpoints`.
- The README did not have `/events` and `/remember-this`, and showed a `/memory [limit]` that never was.

### Removed

- `/memory reindex` and `/memory accept`, which only said that they were not implemented.

## [0.5.84] - 2026-12-27

Random prompts can be combined. Also fixes for the errors that came up most in the trading loop's logs of
21 to 27 December.

### Added

- `depth` for `SCHEDULE.md` entries with `pick: random`, continuous operation included. With `- depth: 3`
  each message is one, two or three variants (each number equally often), dealt from the same shuffled deck
  and joined. No variant comes twice in a message, and each still comes once per round. The chat shows
  `↻ NAME (2+5+1/9) · cycle 7`, and `/schedule` shows `9 variants, random, 1 to 3 at a time`. Without
  `depth`, or with `depth: 1`, one variant is sent as before.

### Changed

- `shell` (also under `bg_run`) runs commands with `bash -c`, and with `sh -c` only where there is no
  bash. Models write bash (`${s//a/b}`, `[[ ]]`, `<(...)`), which dash refuses.
- `web_search`: when SearXNG has no web results, for example because its web engines are blocked
  (CAPTCHA, too many requests), its news engines are asked. The answer says that it is news only.
- `grep` returns what it has found when it is stopped after 30 s, and says that not all files were
  searched. Before, the matches were lost. In a directory it leaves out files over 100 MB (with `rg`);
  a file named as the path is searched whatever its size.
- `read_file` and `edit_file` name the missing file or directory and up to three similar paths, instead
  of only "No such file or directory (os error 2)".

### Fixed

- chatus's own tests no longer write to the user's MCP logs (`~/.cache/chatus/mcp`).

## [0.5.83] - 2026-12-27

On 27 Dec 2026 at 12:05 UTC the trading loop stood still for over an hour in a `web_fetch`. The site had
sent its page gzip-compressed without being asked. chatus took the compressed data for text, and the
search for a line break to cut it at (`max_chars: 12000`) began inside a character, which panics. The
tool's task was gone, and the turn went on waiting for its result.

### Fixed

- `web_fetch` cuts a page at a character, whatever the text and `max_chars`.
- `web_fetch` unpacks gzip, deflate, brotli and zstd pages, up to `fetch_max_bytes`. Data that is not
  readable although the server calls it text is an error, not a page.
- A tool that crashes ends with an error the model reads, and the turn goes on (`guard::caught`,
  `exec::run`). The same holds for the main and subagent requests and for summaries.
- Tools without a limit of their own have one: 120 s for the file tools, `grep` and `memory`,
  `[web] timeout_secs` x 5 + 30 s for `web_fetch` and `web_search`.
- A page with thousands of tags inside one another could end chatus (stack overflow in the converter)
  or keep it busy for minutes. Beyond 1,000 levels only its words are read.
- The heartbeat and the header say "stalled" after 10 minutes without progress. The status that chatus
  asks the server for every few seconds counted as progress, so they never did.

### Added

- `~/.cache/chatus/panics.log`: time, place and message of every internal crash. Before, one in a worker
  task left no trace.

## [0.5.82] - 2026-12-26

### Fixed

- The CPU limits reach local (stdio) MCP servers and all they start: Claude Code and Codex through
  agents-mcp, and the scripts those run. Before, `shell_cpus` and `shell_nice` held only for the
  `shell` tool, and two Codex scripts ran at normal priority on all 24 CPU threads. The thread counts
  (`OMP_NUM_THREADS` and its kin) are set for them too; a server's own `env` in mcp.json wins.

### Added

- `[tools] mcp_nice`: a nice value of their own for these servers and what they start. Unset, they
  get `shell_nice`. The line at the start of chatus names both.

### Documentation

- A nice value does not hold these programs back against an engine that systemd runs as a service: it
  only counts within one control group. `shell_cpus` is what keeps CPU threads free for the engine.

## [0.5.81] - 2026-12-26

The goal: an agent that never stops for the server, and reacts quickly to events. Figures are from the
trading chat of 26 Dec 2026, 02:47–05:00 UTC (119 requests).

### Fixed

- A running chatus follows the server's context size and model. Before, they were looked up only at the
  start and on `/model` or `/server`. At 147,456 tokens, the last resort started a summary of its own
  at 135,291, while the 196,608-token server compacts at 118,784 and lets the prompt grow to 178,913.
  - strata names its window on every reply (`X-Strata-Context`, `StreamEvent::ServerContext`). A new
    value is taken at once, for the next threshold check already, and the model's name and thinking
    levels are looked up again. The running turn goes on (`change_context_backend` is not used).
  - After a main request that found no server, got a 502/503 or broke off, `/health` is asked every
    2 s, for up to 30 minutes, and the server is looked up again once it answers. The periodic
    health check does the same when it sees the server come back.
  - A lookup forgets nothing while it runs, and one that got no answer changes nothing. Before, the
    window was unknown meanwhile, the threshold fell back to `compact_at_tokens` (92,000), and the
    seamless flags read as off.

### Changed

- Shorter tool results. 411 results held 1.19M characters, and the 17 over 12,000 characters each held
  39 % of that. A result of 34,000 characters was 12–18 s of reading before the first word.
  - `max_tool_output_tokens` is now 4,000 (was 12,000). Before, it never applied: the estimate allowed
    about 42,000 characters, and the largest result had 38,633.
  - `[context.tool_output]` gives single tools their own limit, by name or by an MCP tool's own name
    (`watch_list = 2000`).
  - Tool output is counted at 3 bytes a token at most (`compact::tool_char_budget`).
  - A JSON output loses whole entries of its longest list (`compact::cap_json_list`). The first
    entries and the last stay, a string in their place says which were left out, the rest keeps the
    server's own order and formatting, and the note gives a `jq` command for the entries left out.
  - A result is still cut once, before it is first sent, and never shortened after.
- `/tools` shows what stands in front of every request in tokens: the system messages, the tool
  definitions, and each MCP server's tools. Measured on 26 Dec: the three exchange servers' tools are
  about 22,900 tokens (RevolutX 32 tools ≈6,700, Kraken 38 ≈8,050, Coinbase 38 ≈8,130).
- Events that come together go out together: an idle chat waits until none has come for 0.3 s, at
  most 1 s after the first (`AppEvent::EventsDue`).
- A tool that only waits (a shell command of `sleep`, `echo`, `date`) is ended at once by an event at
  `interrupt` severity, with the result "ended early: an event is waiting". Tools that do work are
  never stopped.

### Added

- `[tools] shell_cpus` and `shell_nice`, off by default. `shell` commands (in the background too,
  and all they start) run on the CPU threads named and at the nice value given. That leaves the CPU
  to a local engine: on 26 Dec, eleven Python jobs took replies from 27 to 4–11 tokens a second. With
  `shell_cpus` set, the shell tool's description tells the model how many workers to start, and
  `OMP_NUM_THREADS`, `OPENBLAS_NUM_THREADS`, `MKL_NUM_THREADS` and `NUMEXPR_MAX_THREADS` are set to
  that number when not set already.

## [0.5.80] - 2026-12-26

### Fixed

- A seamless chat resumed on a server that does not hold its compaction no longer sends the
  whole history for the server to summarise from the start. The trading chat moved to the new
  NemoChonk server with `chatus -c` sent 9,829 messages (4.9M tokens). The server planned about
  30 passes of 140k tokens, about three hours of engine time, and the chat waited.
  - On 409 `strata_base_unknown`, the request now stops (`WireHistory::carry_on_lost`), and the
    app looks for the newest checkpoint of this conversation. That checkpoint's memory is sent in
    place of the messages it stands for, after the current system message, followed by the rest.
  - The chat itself is unchanged. The carried-over memory (`SavedCarry`) is saved with it, and
    bases learnt on top of it count the sent messages.
  - Each checkpoint now records the signature of the `k` messages it stands for, as sent
    (`chatus_prefix`), and the conversation index they end at (`chatus_from`). A checkpoint is
    carried over only when that signature still matches. Checkpoints saved by 0.5.79 are used
    when they are the lost base itself.
  - With no such checkpoint, the whole history goes out once, as before, with a note that this
    can take hours.
  - `/checkpoint start` takes the following messages by conversation index, so it stays right
    with carried-over memory. `/clear` drops the carried-over memory.

## [0.5.79] - 2026-12-25

### Added

- Checkpoints: each compaction the server makes of the chat is saved as a file. Files go in the
  project's chat folder (`checkpoints/<time>-n<N>-<key>.json` with a `.md` for reading), mode
  0600, and the newest `[seamless] keep_checkpoints` (200) are kept.
  - The record comes from `GET /v1/seamless/base/<key>`, which strata is asked to add. A 404
    means not asked again that session.
  - Until then, `[seamless] records_file` can name strata's `records.json` on the same machine.
  - A record not in the file yet is tried again after the next reply. A failure is reported once.
- `/checkpoint`:
  - `/checkpoint` lists the newest ten, marking this chat's and any that lost sections the one
    before had.
  - `/checkpoint save` asks again now.
  - `/checkpoint start [N]` begins a new chat from a checkpoint: the current system prompt, the
    checkpoint's memory and, when it is this chat's newest compaction, the messages that
    followed it (the server's view). The old chat stays saved. Not allowed during a turn.
- `[seamless]` config section: `checkpoints`, `keep_checkpoints`, `records_file`.

## [0.5.78] - 2026-12-25

### Added

- Only what follows the server's compacted part is sent (`strata_base`). This uses the patch the
  strata side wrote for 0.5.68, reviewed and applied on 0.5.77.
  - After a compaction the reply's `X-Strata-Seamless` header names `base=<key>` and `replaced=K`.
    Main-chat requests (turns and warm-ups) then send only messages K onwards, plus
    `"strata_base": {"key", "k"}`. The server's `/health` must say `"seamless_base": true`.
  - The full chat is still kept locally. A base is used only while its K messages are unchanged,
    checked by a signature of each message without thinking.
  - When the server no longer holds the base (409 `strata_base_unknown`), or a reply does not
    show that the base was taken, the whole chat is sent once.
  - The base is saved with the chat (`seamless_base` in `state.json`). After a restart,
    `chatus -c` sends only the tail if the restored messages still match. Signatures use FNV-1a,
    which gives the same value in every build. `/clear` forgets the base.
  - `/usage` shows "N of M messages sent". `CHATUS_SEAMLESS_BASE=0` turns the feature off.

## [0.5.77] - 2026-12-25

### Added

- Thinking levels follow the model. chatus reads `reasoning_efforts` and `thinking_off` from the
  server's `/v1/models` entry, or `[thinking] levels` in config.toml, which wins. This is for
  models such as Mistral NemoChonk nano, which has three levels and no off.
  - A level the model lacks is sent as the nearest one it has: the next level up, else the next
    one down. So `max` (and `ultrathink`) goes as the highest level and `off` as the lowest.
  - `/think`, Alt+T and Shift+arrows offer only the model's levels. The header and `/think` show
    the level that is sent.
  - Memory notes, filing and a summary with `summary_thinking = false` used to send
    `reasoning_effort: "none"` or `enable_thinking: false`. When the model cannot turn thinking
    off, they now send its lowest level.
  - When a server refuses a thinking level, a note after the error points to `/think` and
    `[thinking] levels`.
  - With no levels reported or set, nothing changes.
- When the server lists exactly one model under another name than the configured one, chatus
  shows the server's name in the header and in replies, and says so once.

## [0.5.76] - 2026-12-25

### Fixed

- On a seamless strata server chatus no longer changes messages it has already sent. On 25 Dec at
  about 04:00 the server's compaction failed: the model wrote a memory with 2 of its 5 sections, and
  strata had nothing to fall back on. chatus then started a summary of its own (refused: 3.65M
  tokens) and shortened old tool outputs to make room. strata knows a conversation by a hash of its
  messages, so all its compactions stopped matching. The next request was the whole 9.65M-token
  history, and the trading chat stayed stuck.
  - A server that compacts any size of conversation always gets the history as it is: no summary
    of our own, no dropped or shortened tool outputs (old thinking, which the hash leaves out, may
    still go).
  - When it refuses, the same history goes out again after 30 s, 2 min and 10 min. After that,
    continuous operation and scheduled messages are held, with the history unchanged.
  - When the conversation does not fit on any server, scheduled messages are now paused with
    continuous operation. Before, each one was sent and refused again.

### Added

- The seamless status reads two new fields, both optional: `emergencies` (compactions made
  without the model) and `last_failure` (why the last one failed). The header counts them. The
  chat is told once when `failed` or `emergencies` rises, with the reason when given.
- `/system reload` on a seamless server warns that the server compacts the whole history again.

## [0.5.75] - 2026-12-24

### Fixed

- A model that could not end its turn kept it going for ever. Since 17:12 today the trading model
  ended every reply with a tool call such as `echo "turn ended - c1862"`. A tool call always
  makes chatus send the result and ask for another reply, so each cycle ran for about 50 replies
  of the same summary and an echo, until a scheduled message broke in. chatus now counts the
  replies in a row whose tool calls only print (bare `echo`, `printf`, `true`, `:`) or whose
  text repeats an earlier reply of the same turn. After 2 the tool result tells the model how a
  turn ends. After 4 chatus ends the turn, and the next cycle tells the model why. A replay over
  today's transcript stopped only on such runs: echoes, plus a few repeated `get_book` and empty
  `todo` calls under the same summary.
- The cycle's closing instruction and the `next_cycle` tool now say how a turn ends: a reply with
  no tool call ends it; every tool call, echo included, continues it.
- In continuous operation the model drifted from the real time and cycle number. It headed each
  reply `Cycle N — … (HH:MM UTC)` by counting on from its previous reply, a minute and a cycle at a
  time. The time stamp at the top of the message, separated from the cycle line by recalled
  memory, went unread. With cycles seconds apart, by 13:19 it said 15:35 and was 56 cycles ahead.
  - The cycle header now carries the time to the second:
    `[Continuous operation "NAME" · cycle 1114 · Thu 2026-12-24 13:18:05 UTC]`, and so does a
    continued cycle's.
  - The closing instruction says to take both from the header, not from earlier replies.
- Background results carry the time they reached the model:
  `[Background task 'claude-3' (…) completed after 5m 12s · Thu 2026-12-24 13:18:05 UTC]`.

## [0.5.73] - 2026-12-24

### Changed

- Continuous operation no longer backs off after turns without a tool call, unless
  `[schedule] idle_backoff` in `config.toml` asks for it. The backoff doubled the wait after each
  text-only turn, up to 30 minutes (`next cycle 11:32:27 (6 turns without a tool call)`), which left
  gaps in a loop meant to keep watching. `idle_backoff = "2m"` (or any span) brings it back with
  that cap; `"off"` is the default. A value that is neither is reported at startup and treated as
  off.

## [0.5.72] - 2026-12-24

### Added

- Background tasks can be looked up across sessions:
  - each task's start and end go to `.chatus/handover/tasks.jsonl` (the newest 1000 tasks);
  - everything a task prints or reports goes to a log next to its record (up to 10 MiB).

  This follows MCP's tasks (a list with status and filters) and background job tools elsewhere:
  metadata, listing, and output kept in a file instead of the context. Results still come back
  on their own, so there is nothing to poll.
- `bg_status` queries:
  - without a label, it lists running tasks with their latest step, then the newest finished,
    filtered by `status` (`questions` for agents that stopped with some), `tag`, `query` (words in
    the label, command, tags, note or result) and `since` (`6h`, `3d`), up to `limit`;
  - with a label, it shows the task's command, status, start and loop cycle, tags, note, record,
    and its log: the last lines, the lines containing `grep`, or a page from `offset`;
  - tasks from earlier sessions are included, and one left running by a chatus that quit says so.
- `tags` on `bg_run` and on direct Claude/Codex calls, to find a task again. Like `handover`, they
  are not sent to the tool, and they go into the record.
- Claude and Codex task labels are numbered after the project's history, so `claude-8` follows
  yesterday's `claude-7` instead of starting again at `claude-1`.

### Changed

- The `shell` tool's default timeout is now 96 s, down from 120 (max 600 still). Long work is
  meant for `bg_run`, where the chat goes on and the result comes back on its own:
  - the `shell` and `bg_run` descriptions say that anything that may run past a minute and a half
    (backtests, scans over many files, builds, downloads) goes to `bg_run`;
  - a command that times out comes back with the advice to run it again under `bg_run`, and a
    larger `timeout_secs` only for something just over the limit.
- `bg_run`, `bg_status` and `bg_cancel` are no longer deferred by default (`[tools] deferred` is
  now `["subagent", "research"]`). The model sees their full definitions instead of only a name in
  `tool_info`. The prompt grows by about their size, and the server's cache rebuilds once after the
  update.

### Fixed

- An MCP progress report sent just before the call's result could be lost: chatus might take the
  result first. Reports now come first, and any already read with the result are still passed on.

## [0.5.71] - 2026-12-24

### Added

- The header shows a seamless server's background compaction as it goes, read from its
  `GET /v1/seamless` every 2 s (both the Python and the Rust server answer it; no server
  change). While a job runs, the line shows:
  - the job's number and stage (writing the memory, reading the compacted conversation,
    catching up) with a timer;
  - the memory tokens written so far, and how fast they come over the last 8 s;
  - the size of the conversation being compacted, and the engine's share for background work.

  Between jobs it shows where compaction starts and when it gets urgent, and how the last job
  went: `last #5 66.6k → 3.2k memory in 2m 05s, 12m ago`, or that it failed. It also counts
  completed and failed jobs. This replaces chatus's own thresholds on that line, which do not
  apply when the server compacts.

### Changed

- Continuous operation no longer waits 2 minutes after a turn that answered your message
  (`↻ cycle 394 · waiting · next cycle … (after your message)`). That turn is followed by the
  loop's pause like any other, so with `pause: 0` the loop goes on at once. It still waits while
  the input line has text, and for a minute after your last key press.

## [0.5.70] - 2026-12-23

### Fixed

- Claude and Codex tasks were cut off while they worked. chatus waited for any call to the
  `agents` server for the server's `timeout` in `mcp.json`, 960 s here. Tasks the model had asked
  to run for 1500 s and 2400 s (`timeout_secs`) were cancelled at 16 minutes, which killed
  `claude` with nothing returned ("did not answer tools/call within 960 s"). A call now waits for
  its own `timeout_secs` plus 2 minutes when that is longer. Each progress report from the server
  extends the deadline by the server's timeout, up to 6 hours.

### Added

- MCP progress: a long call asks for progress (a `progressToken` in `_meta`), and the server's
  `notifications/progress` for it become the background task's output. The header shows the
  newest task's latest step (`⚙ claude-7 4m · Bash: python3 scripts/s077…`), and so does
  `bg_status`. The task record keeps the last 40 reports and is rewritten at most once a minute
  while the task runs.
- A result whose agent stopped with a `## Questions` section starts with those questions and how
  to answer them (`claude_reply` / `codex_reply` in the same session).
- agents-mcp 1.5.0:
  - Claude runs with `--output-format stream-json`. Each tool use and message is reported as
    progress (`Bash: …`, `Edit: …`, `says: …`), and so are Codex's `--json` events (commands,
    file changes, searches, messages).
  - A heartbeat goes out every 30 s while a step runs, and everything goes to the log too
    (`~/.cache/chatus/mcp/agents.log`).
  - Agents are asked to stop with `## Questions` instead of guessing, and Claude's
    `AskUserQuestion` is off, since nobody can answer it mid-run.
  - The `timeout_secs` description says that analyses over large data can need 1800 s or more.

## [0.5.69] - 2026-12-23

### Changed

- The header has three lines instead of four:
  - model and server;
  - the live request line;
  - context and compression together.

  The line with the last request's token counts and prefill and generation speeds is gone. The
  live line shows those speeds while a request runs, and in its summary afterwards. The server's
  own figures stay in `/usage`.
- Progress bars on the live line are dim grey, so they do not stand out while a request runs.
- The loop item on the first line shows only `↻ cycle N` while a cycle works: thinking, a tool,
  delegated work or compression are on the live line. It still shows states that need attention
  or say what comes next: held, paused, error, stalled, and waiting with the next cycle's time.

## [0.5.68] - 2026-12-22

### Added

- The header has a live line for the request in progress, warm-ups included, redrawn four times a
  second. It shows each stage with its own timer:
  - sending the request, with the upload counted in 1 MiB pieces (the server still gets an
    ordinary body with Content-Length);
  - the server preparing it (no response yet);
  - waiting for the engine (only keep-alives come);
  - held for compaction;
  - reading the prompt, with a progress bar, the speed over the last 3 s on the server's clock,
    time left and cached tokens;
  - thinking, answering or writing a named tool call, with tokens and speed.

  `last heard Ns ago` appears after 3 s of silence. When the request ends, the line shows where
  its time went: `Last request 52s: send 0.1s 75 MB · server 5.1s · read 19.6s 19.4k @ 1.0k t/s ·
  think 26s 2.7k @ 102 t/s`. Generated-token counts use the server's usage when it comes. Only
  what an OpenAI-compatible stream already carries is used.
- `docs/live-status-design.md`: a compatible design for what a server could add (request status
  in the stream, a background-activity feed for compaction and read-ahead), for the Rust server.

### Fixed

- A cache warm-up showed nothing while it ran: its prompt progress was read only after it ended.
  After a restart, a 46-second warm-up looked like a hang.

## [0.5.67] - 2026-12-22

### Fixed

- On a seamless server, chatus still said "The conversation (≈23.73M tokens) is larger than the
  model's context" and showed `Context: ≈6.90M / 147k (4682.5%)`. The server compacts its own
  copy and reads ~50k tokens, but chatus estimated the whole local history (28,000 messages)
  whenever it had no count from the server. That happened after a restart that restored a saved
  estimate, after a reply was cut short, or after thinking was left out. On a seamless server
  chatus no longer stores such estimates: the header shows `—` until the server counts. A saved
  estimate is no longer restored; a count still is. The warning appears only when the server's
  own count says the conversation is too large. Without one, the request goes to the server the
  same way, with no warning.

## [0.5.66] - 2026-12-22

### Added

- Saved chats are segmented logs. Each chat is a folder `<id>.chat/` with `state.json` (the
  commit point, replaced atomically), the conversation in `conv/` as JSON-lines segments of
  4 MiB, and the screen and ledger as zstd files. All but the two newest segments are compressed
  with zstd level 19, about 5.7x. A save compares message IDs with the disk: it appends new
  messages, patches edited ones in place, or cuts the log and writes from the first structural
  change. Only counted lines are read, so a line torn in a crash is ignored. On a 28,000-message
  chat a save used to clone the conversation on the UI thread (~170 ms) and write 90 MB every
  10-30 s. It now takes ~1.5 ms there and writes only what is new, and the chat takes 23 MB on
  disk. Chats saved as one `.json` file are converted on their first save.
- `[history] chats_keep` (20), `chats_keep_days` (90) and `chats_max_mb` (4096) limit closed
  chats per folder. The open chat is never deleted. `/history` shows the chat's size on disk.

- Background task handover. `bg_run`, and the Claude/Codex tools in the main chat, take an
  optional `handover` note. The model writes why it started the task and what to do with the
  result. The note is not passed to the tool and comes back with the result. Each task has a
  record, `.chatus/handover/<date>_<time>_<label>.md`, with the tool, arguments, note, times,
  status and the whole result. It is written when the task starts and again when it ends or is
  cancelled. The result message names the record. When the result is shortened, the message
  gives the agent's `## Handover` section in full.
- agents-mcp 1.3.0 asks Claude and Codex to end each reply with a short `## Handover` section:
  files changed, what is left, how to check.

### Changed

- A background result that arrives while the model is working joins its next request. It no
  longer waits for the turn to end.
- The header lists running background tasks by label and age (`⚙ claude-1 4m, codex-1 52s`).
- Requests are built from a cache of each message's wire JSON, keyed by its ID, with pictures
  already expanded. On a 28,000-message chat, every request used to clone the conversation,
  build a `serde_json::Value` tree, re-read and base64-encode every picture in the history,
  and serialize 74 MB. That took ~450 ms before a byte went out. It now takes ~8 ms, plus
  ~60 ms assembling the body off the UI thread. A warm-up request gets the same speed-up.
- On a seamless server, edited messages no longer re-plan local idle compaction at the end of
  every turn. That compaction never runs there, and on a long chat the planning held the screen
  for ~0.9 s.

- Before the server reports any prompt progress, the waiting line counts up after 3 seconds:
  `Waiting for the server · 12s`. A request queued behind background compaction, or behind
  another chat, used to show a bare "Thinking".

### Fixed

- A reply cut short (by queued input, an event or Ctrl+C) reached no token count from the server.
  chatus then estimated the whole local conversation and dropped the server's count. On a
  seamless server the local history keeps every message (28,000 in one chat), so a 50k prompt was
  called 23M tokens. The next request then said "larger than the model's context: the server
  compacts it first. This can take a few minutes." The server's last count now stands, with what
  came after it estimated on top.
- While a background task ran and the model was idle, chatus started a model turn every 30
  seconds to say so. A 10-minute Claude task cost some 20 turns, each one re-reading the prompt.
  Those turns are gone, and `[background] poll_interval` is no longer used.
- A scheduled message, an event or the next continuous cycle could go ahead of messages sent
  with Alt+Enter, or with Enter on an empty line, when the reply ended without another request.
  The scheduled text was sent first and the user's messages were added after it. They now go
  first, as their own turn.

## [0.5.65] - 2026-12-20

### Changed

- Claude Code and Codex tasks (agents-mcp `claude_task`, `codex_task`, `claude_reply`,
  `codex_reply`) run in the background in the main chat, even when the model calls them
  directly rather than through `bg_run`. The call returns at once with a label such as
  `claude-1`, and the result starts a turn of its own. Their tool descriptions say so. `[tools]
  delegate_background = false` turns this off.
- Several calls to one stdio MCP server can be in flight at once. A reader task matches each
  reply to its request, and the server is no longer locked for the length of a call. A long
  Claude task no longer holds up a Codex task or `agents_status`.
- A stdio MCP request that is given up on (timeout, `bg_cancel`) sends
  `notifications/cancelled` to the server.
- agents-mcp 1.2.0 answers each tool call in a thread of its own, and a cancellation stops the
  `claude` or `codex` it started, along with the processes that one started. Its child
  processes no longer inherit the JSON-RPC stdin. Install the new `contrib/agents-mcp.py` to
  run Claude and Codex at the same time.

## [0.5.64] - 2026-12-17

### Changed

- Continuous operation starts the next cycle as soon as the last one ends. `pause` defaults to
  `0s` and may be set that low, and a due cycle no longer waits for the 10-second tick. Turns
  that call no tool still back off.

## [0.5.63] - 2026-12-17

### Fixed

- Control characters in a message or a tool's output were printed to the terminal as they were.
  A single SO (`\x0e`) or `ESC ( 0` switched the terminal to the line-drawing charset and turned
  all text into symbols. They are now drawn as spaces.
- A long chat on a seamless strata server kept being called larger than the model's context. The
  server sends the token count after the end of the reply, and until it arrived chatus counted
  the whole uncompacted history; a request sent in between was taken for an oversized one. A
  reply now ends once its count is in, or after 2 seconds without one.
- A connection lost while the server was compacting an oversized conversation was taken for
  "the server cannot compact this", and chatus went on to drop history itself. A lost connection
  no longer counts as that; an error from the server still does.
- A picture marker in a tool result or message made chatus open whatever path it named before
  checking the path. Only marker lines naming a file in the media cache are read now, and other
  text that looks like a marker is no longer cut out.
- Saved tool pictures were never deleted. They now follow `cache_keep_days`.
- Tool pictures were left out of the context estimate. Each counts as 1,000 tokens.

## [0.5.62] - 2026-12-16

### Fixed

- A model that called a deferred tool by its own name (`get_book` instead of
  `use_tool(name="mcp_venue_get_book", ...)`) got nothing: the server returns a call to a tool
  that was not offered as text, so the turn just ended, with the raw `<tool_call>` in the chat.
  A reply that ends with such calls now runs them through `use_tool`, with the usual permission
  checks, when each name belongs to exactly one deferred tool. Calls quoted in a reply stay text.

### Changed

- A conversation that is already larger than the context window is sent as it is to a strata
  server that can summarise such a history (`"seamless_oversize"` in /health), before anything
  is summarised or dropped here. If the server cannot, chatus makes room as before.

## [0.5.61] - 2026-12-16

### Changed

- On a strata server that waits for its own compaction (`"seamless_wait"` in /health), chatus
  leaves compacting to the server: it summarises by itself only when the prompt no longer fits
  the context window, whatever `compact_at_tokens` says. While the server holds a request, the
  chat shows "Waiting for compaction" and the seconds so far. Other servers are unaffected.

## [0.5.60] - 2026-12-16

### Fixed

- A long run could stop with "does not fit the model's context" while most of its context was
  old thinking: `keep_thoughts` trimmed only after a summary had succeeded, and the emergency
  path left the recent messages alone. At the compaction threshold the older thoughts now go
  first, and no summary is made if that frees enough. A request that still does not fit gives
  up the remaining thinking and then the length of large recent tool outputs before it is held.
- A summary answered with a tool call failed the compaction. It is now asked for once more,
  with `tool_choice: "none"`.

## [0.5.59] - 2026-12-16

### Fixed

- A `compact_at_tokens` above the room a reply needs (e.g. 92000 in a 98k window) meant no summary
  was ever made: old tool outputs were dropped instead, and a long run ended with "does not fit".
  The threshold is now kept below that point.
- With seamless compaction, a summary request was sized by the server's compacted prompt, though
  it is sent with the whole history. It is now sized by what it sends.
- `keep_thoughts` trimmed before every request, which made the server read the conversation again
  at every step of a tool loop. Older thoughts now go when a compaction is applied.

## [0.5.58] - 2026-12-16

### Changed

- With seamless compaction, requests carry `X-Strata-Keep-Thoughts` with `[context] keep_thoughts`,
  so the strata server leaves out the same thinking as chatus and the number is set in one place.

## [0.5.57] - 2026-12-16

### Added

- `[context] keep_thoughts` (default 2): only the thinking of the most recent replies is sent
  to the model, also between tool calls of a turn that is still running, and older thinking
  goes before a compaction. While it is on it takes the place of `keep_thinking`; 0 turns it
  off. The chat and the transcript keep all of it.

## [0.5.56] - 2026-12-16

### Added

- Seamless compaction on strata servers that have it: when the server's `/health` reports
  `"seamless"` (`opt-in` or `all`), chat requests carry `X-Strata-Seamless: 1`. The server then
  writes a working memory of the older messages and reads the compacted conversation into the
  model in the background, while the conversation goes on, and switches at the next request
  without a pause. chatus keeps and sends the whole conversation as before; the usage the server
  reports is the compacted size, so the threshold compaction here stays the safety net. Idle
  compaction is left to the server. `/usage` shows the server's last report (`compacted;
  replaced=N; prompt=M`). `CHATUS_SEAMLESS=0` turns it off; other servers are not affected.

## [0.5.55] - 2026-12-15

### Added

- The memory tool can now correct and clean up: `edit` rewrites a note in place (same number and
  branch, search vector made again) and `forget` deletes notes (several at once) or an empty
  branch. Before, the model could only add and move notes, and said it could not remove stale
  ones. The tool text tells it to open a note before forgetting it, keep the better of two
  duplicates, and not keep changing state (open orders, prices) as notes. `/forget` for you is
  unchanged.

## [0.5.54] - 2026-12-15

### Changed

- The chat draws every colour emoji as a word in brackets instead of a picture: coloured
  circles and squares by colour (`[red]`), common signs by meaning (`[alert]`, `[warning]`,
  `[star]`, `[up]`, `[down]`, `[fast]`, `[time]`...), anything else `[icon]`, a repeat as
  `[red x2]`; selectors, skin tones and joined sequences count as one. Check and cross
  marks (✅ ☑ ✔, ❌ ❎ ✖) are drawn as ✓ and ✗ as before. Display only: what is sent and
  saved is unchanged.

## [0.5.53] - 2026-12-15

### Changed

- With `[defaults] timestamp_messages = true`, an event from a monitor now carries the day
  and zone in its header for the model (`[Event · market · WARNING · Tue 2026-12-15 08:53 UTC]`,
  the time it happened, not the time it was read). Typed, Alt+Enter, scheduled and cycle
  messages and loop-guard notes were stamped already. The chat shows events with the clock
  time only, as before.

## [0.5.52] - 2026-12-15

### Added

- `[context] warm_after_turn` (on by default; with `keep_thinking` "turn" or "compact"): when
  a reply ends and nothing else is going on, the finished turn's thinking is dropped at once,
  as the next message would drop it, and the server is asked to read the conversation in the
  idle time. The next message then waits for its own text only (end-to-end on strata with the
  checkpoint ring: 1.82 s without, 0.37 s with, at 9K tokens; the read moves to the idle gap).
  What the model sees is unchanged. A new message or event stops the read.

## [0.5.51] - 2026-12-15

### Added

- The librarian: the model files notes that hang loose under a top branch under topic
  branches (new branches where three or more share a topic) and titles them. `/memory
  organize` runs it until done; after each memory checkpoint one batch of 40 per memory
  runs in the background. A batch is applied only when the reply is whole; notes stay under
  their own kind; the text of a note is never changed.
- The notes as files for people: `memory-tree/` next to each memory DB, a directory per
  branch with `INDEX.md`, a file per note, written by a background thread at the lowest
  priority when the databases have changed and settled (`memory.mirror`, on by default;
  `/memory export` writes them now). Read-only copy; no model calls.

### Changed

- `/memory list` header without decoration.

## [0.5.50] - 2026-12-15

### Changed

- Memory is a table of contents. Notes hang under branches (`/project/feedback/trading`),
  branches under branches, up to four deep, in each of the two memories. The `memory` tool
  has new actions: `toc` (browse), `open` (read a note), `branch` (make one), `move`
  (re-file), and `save` takes a `parent` and a `title`; `search` takes `under` and shows
  where each note is filed. The tool description teaches the model to browse or search,
  and to file under the branch it would look in later. The `<memory>` block shows each
  note's path and the top branches.
- Database upgrade (schema 3): every existing note goes under the branch of its kind with
  its number unchanged; checked on copies of the real databases. A chatus older than this
  cannot open an upgraded database.
- The text index is updated only when a note's text changes (it was rewritten for every
  use count update).

## [0.5.49] - 2026-12-15

### Fixed

- `/memory list`, `/remember`, `/remember-this` and `/forget` printed their ordinary
  results with "Error:" in front of every line (they used the error channel for
  notices). Only real failures say Error now.

## [0.5.48] - 2026-12-15

### Added

- `[[events]] interrupt = "WARNING"` (default; "off" for none): an event at that
  severity or above stops the reply the model is writing and is read at once,
  instead of waiting for the end of a reply that may run a minute. Only while the
  model is writing: a running tool, a tool waiting to run or for permission, or a
  compaction is never stopped. At most one stopped reply in 30 seconds, so a flurry
  of events costs one. A held loop or a paused schedule is not interrupted.
- `[[events]] react_thinking = 1500` (0: none): the first reply to an event thinks
  at most this many tokens, as ikuri's `quick_thinking` does for what it hears.
  Later requests of the turn think as the level says.

## [0.5.47] - 2026-12-15

### Added

- `[context] keep_thinking = "compact"`: old thinking is dropped when that costs
  (almost) nothing: with every compaction, full or staged (the prompt changes from
  the summary on anyway), and when what the server would read again is at most
  `thinking_reread_tokens` (default 6000, about 5 s). After a long turn it stays
  until the next compaction. A middle way between `"all"` (old thinking piles up,
  and can feed loops) and `"turn"` (a read of the whole context at every new
  message after a long turn).

## [0.5.46] - 2026-12-15

### Changed

- Documented what `keep_thinking = "turn"` costs: every new user message (a
  cycle, an event, a scheduled message) changes how the previous turn is
  rendered, so the server reads that turn again. In the trading chat that was a
  read of the whole context, 25 to 70 s, 24 times an hour against 8.7 with
  `"all"`; the time spent on long reads rose from about 290 s to 850 s an hour.
  The default stays `"all"`.

## [0.5.45] - 2026-12-15

### Changed

- Events in the chat are drawn in the blue of waiting messages (`theme.queued`),
  the one ikuri uses for what it hears.

## [0.5.44] - 2026-12-15

### Changed

- Events in the chat are shown as plain text, without a symbol in front.

## [0.5.43] - 2026-12-15

### Added

- `[[events]]`: a program tells the chat when something happens. A source
  (`mcp = "dzambala"` takes the address and token of that server in mcp.json,
  or `url` and `token_file`) serves `GET /events`, one JSON object per line.
  chatus keeps the connection, asks again after the last event it saw (the ids
  are in `~/.local/state/chatus/events-state.json`: none is read twice, none is
  lost across a restart), and skips events older than `max_age_minutes` or
  below `min_severity`.
- An event reaches the model as `[Event · market · WARNING · 14:02] XRP/USD up
  2.31% in 5 min` with the details and a closing line that it is information,
  not an instruction. When the model is idle it starts a turn like a scheduled
  `interrupt` message; when it works, the event goes into its very next request
  and never causes a request of its own. A held continuous loop or a paused
  schedule gets none until it goes on.
- `/events`: state, last event and counts of each source.
- Recall of memories skips event messages, as it skips cycle prompts.

## [0.5.42] - 2026-12-15

### Added

- `[context] keep_thinking = "turn"` sends a reply's thinking back only until
  the next user message, as Qwen templates do with `preserve_thinking=false`.
  The default `"all"` keeps it as before. In the trading chat, old thinking
  was 36–75% of the context, and full compaction ran about every 13 minutes.
  The server's token count is reduced by what is left out, rather than
  replaced by an estimate.
- `.chatus/compact.md`: a project's checklist of what summaries must keep,
  added to every full and segment summary request (before `/compact`'s
  focus) and read at each compaction.

### Changed

- The full summary has fixed section headings (`## 1. Instructions`,
  `## 2. Facts and decisions`, …). When the conversation already starts with a
  summary, the model builds on it instead of condensing it again: it copies
  sections 1 and 2 over, changing only what later messages superseded or
  completed, shortens done items to one line, and summarises in full only
  what came after. Before, each of 11 compactions in a session condensed the
  previous summary a little more.
- Standing instructions a new summary drops are put back. Each line of the
  earlier first section that no line of the new summary matches (70% of its
  words) is added at the end of the new first section, marked as carried
  over. The compaction note says how many.

## [0.5.41] - 2026-12-15

### Changed

- No subagents on a server that runs one request at a time (`/props`
  `total_slots` = 1, as strata says). There, two agents take turns, and
  each turn re-reads its whole prompt. In the trading chat that came to
  433k tokens re-read (about 6 minutes) where one after the other would
  have read about 80k, plus 62k for the main chat afterwards.
  - If Claude Code or Codex is connected (agents-mcp), the `subagent` tool's
    description, and the answer to a call, point to `claude_task` /
    `codex_task` instead: check usage with `agents_status`, start the task
    with `bg_run` so the chat is not blocked, give it a self-contained
    prompt, and do small tasks or ones with no usage left in the chat.
  - If neither is connected, the tool is gone.
  - `bg_run` with `subagent` is refused the same way.
  - `[tools] subagents = "auto"` (the default), `"on"` or `"off"`. The
    slot count is read at the start, before the first request, and on
    `/server` and `/model` changes.

## [0.5.40] - 2026-12-14

### Added

- A `memory` tool for the model: `save` keeps a note (kind project,
  reference, feedback or user; project or global scope) and merges it with
  an earlier note that says the same; `search` returns dated notes and
  earlier conversation passages for a query. The tool needs no approval and
  is listed only when memory is on. The `<memory>` block names it. Without
  it, the trading chat's model looked for `.chatus/memory.db` and inserted
  two notes by hand, without embeddings.
- Memory extraction during a session: every `memory.extract_every_minutes`
  (180 by default; 0 = only at the end), while chatus is idle and at least
  4,000 new characters were said, the session's new passages are extracted
  as at `/exit`, and the session stays open. A continuous loop never ended
  its session, so a 13-hour trading session saved nothing until it ended. A
  turn stops the extraction, and it tries again 20 minutes later. A due
  cycle waits for it as it does for compression. The header shows `saving
  memories`, and the prompt cache is warmed again afterwards.

## [0.5.39] - 2026-12-14

### Added

- `contrib/agents-mcp.py` 1.1.0: `claude_task` and `claude_reply` hand work
  to Claude Code through `claude -p`. By default it may edit files in the
  project folder (`--permission-mode acceptEdits`); `sandbox: "read-only"`
  only looks. The project's `.claude/settings.json` deny rules still apply.
  This replaces `claude mcp serve`, whose `Agent` tool asks before every file
  write: an MCP client cannot answer, so the trading chat's Claude review
  could not save its report.

### Changed

- `codex_task` edits files in the folder by default (`workspace-write`), as
  the installed copy already did; `sandbox: "read-only"` only looks.

## [0.5.38] - 2026-12-14

### Changed

- Colour emoji check marks are drawn as plain ones: ✅ and ☑ as ✓, ❌ and
  ❎ as ✗. The emoji presentation selector (U+FE0F) is dropped too, so ⚠️
  is drawn as ⚠; terminals disagree on how wide such sequences are. This
  covers the whole chat: replies, reasoning, tool output, the prompt view
  and the live reply. Only the screen changes: what the model wrote is
  sent and saved as it was.

## [0.5.37] - 2026-12-14

### Changed

- Each continuous cycle now shows its message under the `↻ NAME (2/3) ·
  cycle N` line in the chat. The closing instruction is the same every
  cycle, so only the prompt view (`/prompt`) shows it.

### Fixed

- Memory recall no longer returns the scheduled messages and cycle prompts
  chatus sent itself. Each cycle prompt was used as the search and found its
  own earlier copies. In the trading chat, about 1,600 of a 2,200-character
  cycle message were three old prompts from cycles 9, 11 and 16, and they
  brought back the text the new variants replaced. Copies already saved
  are skipped too (38 of the trading DB's 749 chunks).

## [0.5.36] - 2026-12-14

### Tests

- Continuous operation with `pick: cycle`: each cycle sends its own variant
  in turn, and the cycle line shows it (`↻ Loop (2/2) · cycle 2`).

## [0.5.35] - 2026-12-14

### Added

- Scheduled messages can have several variants. With `- pick: cycle` or
  `- pick: random`, an entry's text is split at `---` lines outside code
  fences. `cycle` sends the variants in order. `random` deals them from a
  shuffled deck: each once per round, and a round never starts with the
  variant that just ran. A variant is chosen when the message is queued
  (and for each continuous cycle). A queued message keeps its variant
  through edits. The position survives restarts in the schedule state file.
  The chat shows `◷ NAME (2/3)` and `/schedule` shows `3 variants, random`.
  Without `pick`, the text is one message as before.

### Fixed

- The schedule state file is shared by every chatus. Each instance now
  replaces only its own entries when it saves, and writes the file whole
  (to a temporary file, then renamed). Before, the last instance to save
  overwrote the others' last runs.

## [0.5.34] - 2026-12-14

### Fixed

- A chat that outgrew the model's context no longer stays stuck. In the
  trading chat, a summary ran into its output cap (4,096 tokens of thinking,
  then 4,096 of answer) and was discarded. The turn then went out at full
  size, and its tool results took the conversation past the 98,304-token
  window. From then on every summary request and every turn was refused (20
  in a row). Four changes:
  - A full summary request that would not fit the window is rebuilt from
    less. It leaves out the thinking of the replies being replaced, then the
    recent messages, then cuts long outputs. On the stuck chat, 109K tokens
    became 40K, and strata wrote a complete summary in 100 s.
  - A summary that reached its cap is kept up to its last complete line,
    with a note that it was cut off, if at least 1,000 characters were
    written.
  - A request that would leave no room to answer is not sent. Chatus first
    leaves out the thinking of older replies, then the largest older tool
    outputs, until it is below the threshold. On the stuck chat, dropping
    one reply's thinking (a 34.7K-token loop) brought 106.9K down to 75.6K.
    If that is not enough, the request is not sent and continuous operation
    is held.
  - When the server refuses a request as too long, Chatus takes the size
    the server reports, makes room and sends the request again, once per
    reply.

## [0.5.33] - 2026-12-13

### Added

- Thinking that goes in circles is cut while it streams, and the model is
  asked to act. A loop (at most 20 different lines among the last 40, for
  2,000 characters: "OK." / "Let me do it." / "I'll call the shell tool.")
  or thinking past `[thinking] max_chars` (50,000) ends the request; the
  thinking stays on screen but not in the conversation, and a note quoting
  the repeated lines (or the thinking's end) is sent instead, naming the
  cycle in continuous operation. After `max_cuts` (2) cuts in a row the
  turn ends as failed. Subagents too. Checked on 545 replies of the trading
  chats: the four runaway loops (60k to 150k characters) would have been cut
  at 20k to 50k, and one 60k deliberation at 50k; nothing else.
  `[thinking] loop_guard = false` turns loop detection off; `/think` shows
  the settings.

## [0.5.32] - 2026-12-13

### Added

- Memory DB backups: once a day (and at the start) each memory DB is
  copied with `VACUUM INTO`, compressed with zstd, to
  `~/.local/state/chatus/backups/<db>/YYYYMMDD-HHMMSS.db.zst`; the newest
  `[memory] backup_keep` (7) stay, every `backup_every_hours` (24).
- Memory age limits, after the backup: archived conversation passages
  older than `archive_keep_days` (180), and memories unused for
  `memory_keep_days` (0 = never), go to a compressed log
  (`logs/memory/<db>/`, rotated and purged like the transcript log), then
  are deleted with their vectors and search entries; sessions left empty
  too. If the log cannot be written, nothing is deleted. The chat says when
  something was moved. `/history` shows the settings.

### Fixed

- End-of-session extraction of a chat that runs for months: it sent the
  whole session in one request, which could not fit. It now reads what is
  new since the last extraction, at most the newest 120,000 characters.
- A memory DB's WAL file is cut back to 16 MiB after checkpoints instead of
  staying at its largest size.

## [0.5.31] - 2026-12-13

### Fixed

- The chat no longer goes blank once it is very tall. ratatui's paragraph
  counts rows in a u16; when a chat passed about 65,500 rows (6 hours of
  continuous operation with reasoning shown), that count wrapped around
  and nothing was drawn while the model kept working. Since 0.5.30 the
  paragraph gets only what is in view; now whole lines above the view are
  left out too, so even one entry taller than 65,535 rows scrolls.

### Added

- `/quit`, the same as `/exit`, in the command menu (it already worked
  when typed out); like `/exit` it is only filled in from a half-typed name.

## [0.5.30] - 2026-12-13

### Fixed

- Long chats no longer get slow. Every frame used to lay out and wrap the
  whole history three times, so it cost more each hour: 108 ms a frame
  after 6 hours of continuous operation (294 ms with reasoning shown).
  Entries are now laid out once and kept, and a frame draws only what is
  in view: 2 ms, however long the chat has run.
- Saving the chat no longer stalls the screen: it was cloned, serialized,
  written and synced on the UI thread after every change (65 ms for that
  chat's 8.6 MB). A thread writes it now, one write at a time.

### Added

- A transcript log for chats that run for months, and `[history]` settings.
  The screen keeps the last `scrollback` entries (default 1000); older ones
  go to `~/.local/state/chatus/logs/<folder>/*.jsonl.zst` (zstd-compressed
  JSON lines, rotated every `log_rotate_mb`, deleted after `log_keep_days`
  or past `log_max_mb`). A line at the top of the chat says how many and
  where.
- The compression ledger lets go of what only provenance needs, into the
  same log: superseded records and the originals behind committed
  summaries. In the chat above, 346 records and 1,142 archived messages
  became 11 and 32; with the scrollback, its saved file went from 8.6 MB
  to 2.8 MB.
- `/history`: what is kept on screen, in the saved chat, in the ledger and
  in the log.
- Housekeeping at the start and daily: old log files, saved tool outputs
  and research files past `cache_keep_days` (default 30), and chatus's own
  logs (MCP servers' stderr, `extract.log`) cut back past 8 MiB.

### Changed

- Background tasks: the 32 newest finished ones are kept for `bg_status`,
  each with only its last 100 output chunks (the ones ever shown).

## [0.5.29] - 2026-12-13

### Fixed

- Stray text on the screen that stayed while you typed. Messages from
  background work were printed to the terminal behind the screen's back:
  "recovered N orphan session(s)" (after each restart whose memory
  extraction had not run) and memory archive errors. They are notes in the
  chat now. MCP servers and research runs, and whatever they start (claude,
  codex), run in their own session without the terminal, so they cannot
  open /dev/tty and write over the screen either.

### Added

- `Ctrl+L` repaints the whole screen.

## [0.5.28] - 2026-12-13

### Changed

- Continuous operation runs on by itself: after each turn the next cycle
  follows `pause` later. `next_cycle` is offered only when the entry sets
  the new `wait:` key (`1m` to `12h`), and a wait is held to it. Without
  `wait:` the model cannot park the loop; a wait left from before is
  dropped. The cycle message says when the next cycle comes, and that work
  handed to `bg_run` or subagents reports back with a turn of its own.
- Shell commands under `bg_run` may run for hours: 6 by default, up to 12
  (`timeout_secs`). Before, they had the foreground limit of 10 minutes, so
  long jobs were started with `nohup … &`, whose end chatus never sees.
- A shell command that leaves a process running on its own (`nohup`,
  `setsid`, `disown`, a lone `&`) gets a hint to use `bg_run` instead.

## [0.5.27] - 2026-12-13

### Fixed

- A `next_cycle` wait no longer outlives a turn that ends without asking
  again. When a scheduled message, your message or a background result
  starts a turn and the model does not call `next_cycle`, the loop goes on
  after the usual pause, instead of sitting idle until the old time. A turn
  whose request failed keeps the wait.
- Memory extraction at `/exit` starts again after chatus was reinstalled
  while it ran. It used to fail with "No such file or directory", because
  the running binary's path then reads "… (deleted)"; it now runs the
  binary installed at that path.

### Changed

- Queued messages look like this, with the label under the text:
  `⎿  Queued · ctrl+x ctrl+s to send now`. The hint shows only when
  something is queued, not for messages already going into the next request.

## [0.5.26] - 2026-12-13

### Changed

- Queued messages have a quiet italic hint under them: "Ctrl+X Ctrl+S to
  send now". The footer no longer repeats it.

## [0.5.25] - 2026-12-13

### Added

- Continuous operation: a `SCHEDULE.md` entry with `when: continuous` is sent
  again whenever the model has finished, after `pause` (default 30s), so it
  keeps working toward a standing objective. Your messages, scheduled
  messages and finished background tasks go first, and it waits while you
  type. Turns without a tool call back off up to 30 minutes, failed requests
  are retried 1, 2, 4… minutes later, and `max` (default 30 per hour) caps
  the cycles. Compression in progress gets up to 3 minutes to finish.
- `next_cycle(minutes, reason)`: the model waits when nothing useful can be
  done (offered only while the loop runs).
- Ctrl+C or `/schedule stop` holds the loop; `/schedule start` goes on.
- A heartbeat file in `~/.local/state/chatus/heartbeat/` (thinking, tool,
  delegated, compressing, waiting, held, paused, error, stalled, idle,
  stopped) for other programs to watch. It is also a lock, so one chatus per
  project runs the loop. After a crash, the first cycle tells the model what
  was going on, so half-done work is checked before it is repeated.
- The header shows the cycle and the loop's state.

## [0.5.24] - 2026-12-13

### Changed

- Tool calls that ran show a muted ✓ (the usual console tick) instead of √,
  also in /tasks. Scheduled messages show a plain ◷ instead of the ⏰ emoji.

## [0.5.23] - 2026-12-13

### Fixed

- Full compaction could fail at the hard threshold with "summary ended
  without a normal stop". The prompt set no length, and a second compaction
  re-summarised the first summary at length: 3.4K tokens of thinking and
  4.8K of summary reached the 8192-token cap after 84 s. The prompt now asks
  for at most 1500 words (less for smaller `summary_max_tokens`), and
  thinking is capped at half of `summary_max_tokens`.
- A summary that does not end normally says why: it reached the output cap,
  or the model called a tool.

## [0.5.22] - 2026-12-13

### Changed

- A tool call that ran is marked with a muted `√` instead of a green `✓`,
  and so are done tasks in `/tasks`. A pending call shows a muted `…`
  instead of `⏳`. Denied calls keep the red `✗`.

## [0.5.21] - 2026-12-13

### Fixed

- `use_tool(name="tool_info", ...)` is answered as `tool_info` instead of an
  error. A model given the refusal decided `tool_info` was unavailable and
  guessed a deferred tool's arguments.
- The `tool_info` and `use_tool` descriptions say which to call directly.
  The old wording ("then call it with use_tool") read as calling `tool_info`
  through `use_tool`.
- The deferred-tool listing shows parameter names, required first and
  optional marked `?`, so a model that skips `tool_info` still knows them.

## [0.5.20] - 2026-12-13

### Fixed

- Idle compression skipped every segment outside 2K–4K tokens. A tool call
  whose results are larger is one segment, so the biggest parts of a context
  were never compressed (a chat with 27K pending tokens had none eligible).
  Such segments are compressed now if their request fits the window, and so
  are leftovers of 1K–2K tokens.
- Idle work starts during a tool call only after the call has run 10 s. One
  segment was cancelled 12 times by tool calls ending, and each cancellation
  delays the next turn by up to ~1.5 s on strata.
- Idle activation waits until staged summaries free at least
  `compact_min_tokens`. Activation makes the server read the rest of the
  conversation again: one that freed 1.8K tokens cost a 51 s warm-up.

## [0.5.19] - 2026-12-13

### Added

- The header shows the last request's prefill and generation speed, from the
  server's `timings` (llama.cpp, strata) or timed by chatus (`≈`). `/usage`
  shows the token counts behind them.
- A third header line shows compression: where idle work and full
  compaction start, what runs now, staged summaries and their savings,
  tokens recovered, and the last summary's size and time.

### Fixed

- After idle activation or compaction the header showed `Context: —` until
  the next reply. It shows an estimate at once, and the exact count from the
  warm-up.

## [0.5.18] - 2026-12-13

### Added

- `yolo = true` under `[defaults]` runs every tool without asking, as
  `--yolo` does. `--ask` brings the prompts back for one run.

## [0.5.17] - 2026-12-13

### Fixed

- Idle segment summaries no longer replace the server's cached conversation.
  Each request extends the conversation with the same tools and thinking
  level, with thinking capped at 512 tokens. In a 96K benchmark on strata the
  foreground wait fell from 292 s to 103–120 s (0.5.14: 101 s).
- Idle compression starts only after the server has read the current context.
  A rejected summary is retried once, and then idle work skips that segment
  instead of stalling until the next turn.
- At the hard threshold, staged summaries are activated only when that brings
  the context below the soft threshold. Otherwise full compaction reuses the
  cached prompt and appends the staged summaries to the compacted message: in
  the benchmark it kept all 10 recorded facts, where a single summary kept
  0–10.

### Added

- An opt-in benchmark against a live server (`bench_context`), with results in
  `docs/context-compression-benchmark.md`.

## [0.5.16] - 2026-12-13

### Fixed

- Streamable HTTP MCP servers: when a server answers 404 to a request that
  carried a session id (it restarted, or expired an idle session), start a new
  session and send the request once more, as the MCP spec requires. Before,
  every call failed with `Session not found` until chatus was restarted.

## [0.5.15] - 2026-12-13

### Added

- Preemptible incremental context compression during idle inference periods,
  with configurable soft and hard thresholds.
- A persistent compression ledger with archived messages, staged summaries,
  segment ancestry, token accounting and a transition log under `/context log`.

### Fixed

- Preserve current instructions and tool exchanges during compaction. Ignore
  stale inference and maintenance events when requests or backends change.

## [0.5.14] - 2026-12-12

### Added

- Ctrl+X Ctrl+S and Ctrl+Enter send queued messages and the current chat draft
  immediately, interrupting foreground work.

## [0.5.13] - 2026-12-12

### Added

- Live tool argument previews and byte counts, elapsed time for running tools,
  and shell output updates before the next newline.
- Live compaction status during prompt processing, reasoning, and summary
  generation, including when compaction overlaps tool execution.

## [0.5.12] - 2026-12-11

### Changed

- The slash menu uses Claude Code's suggestion blue for the selected row and
  muted text for other commands. The version header uses the terminal foreground
  for the product name and a muted version number.

## [0.5.11] - 2026-12-11

### Changed

- Light and dark presets use the terminal profile for the chat background and main
  text. Tool output and status labels inherit the text color, with success and
  failure colors on the status icons. Explicit color overrides take precedence.
- Updated status, border, and secondary text colors using Claude Code's light and
  dark palettes as a reference. Apple Terminal supports indexed accents with
  either `TERM=xterm` or `TERM=xterm-256color`.

## [0.5.10] - 2026-12-11

### Added

- `chatus --version` prints the installed version.
- Optional `contrib/agents-mcp.py` server for checking Claude Code and Codex
  usage and delegating tasks to Codex.

### Changed

- Manual and threshold-based context compaction can run while tools are
  working. Active tool calls and their results are kept verbatim.
- Terminal bells are muted. Light themes use a deeper green for success
  indicators. The automatic theme uses the terminal profile's foreground and
  background for ordinary text, and an ANSI preset uses its accent colors.

### Fixed

- Long tab-indented lines retain their indentation when wrapped in the
  composer, chat messages, and tool output.

## [0.5.9] - 2026-12-11

### Added

- `/tasks` shows the full task list and each item's status in the chat.

### Changed

- Task progress shares the bottom row with the input hints and uses a compact
  label such as `Task 2/5`.
- The default theme follows the terminal's background when it can detect it.
  The UI uses indexed colors on 256-color terminals and terminal defaults
  where extended colors are unavailable.

## [0.5.8] - 2026-12-11

### Added
- **Shift+→ / Shift+←** raise or lower the thinking level, stopping at
  `max` and `default`. Alt+T still cycles.

## [0.5.7] - 2026-12-11

### Changed
- Folders are now named after the program: `~/.config/chatus`,
  `~/.cache/chatus`, `~/.local/state/chatus` and `<project>/.chatus`.
- At startup an old `llama-chat` folder (and the project's `.llama-chat`) is
  moved to the new name, unless the new one already exists.

## [0.5.6] - 2026-12-11

### Changed
- The project is now **stratachatus** (<https://github.com/talosh/stratachatus>),
  forked from [quinnjr/llama-chat](https://github.com/quinnjr/llama-chat), and
  the command is **`chatus`**. Config, cache, state and `.llama-chat/` project
  directories keep their names, so nothing needs moving.
- The test variables `LLAMA_CHAT_EMBED_*` are now `CHATUS_EMBED_*`.
- Development happens on `main`.

### Fixed
- Clippy warnings from current stable Rust, so CI passes.

## [0.5.5] - 2026-12-11

### Added

- The chat log reports a startup error if the configured embedding endpoint
  fails to return a vector. Memory still saves and archives text, and recall
  uses SQLite full-text search while embeddings are unavailable.

## [0.5.4] - 2026-12-09

### Changed
- `/exit` no longer waits for memory extraction: a detached process does it
  (its own session, so closing the terminal or ssh does not stop it) and logs
  to `~/.cache/llama-chat/extract.log`. An extraction still running from
  `/clear` goes along with it.

### Fixed
- Memory extraction asked for no thinking limit, so strata thought with its
  default budget (~190k tokens at ~9 tok/s) and quitting took minutes. It now
  sends thinking off, at most 2048 reply tokens, and no conversation
  checkpoint (the user's cached chats stay).

## [0.5.3] - 2026-12-09

### Added
- **Enter on an empty line sends queued messages now** (like Alt+Enter), for
  terminals where Option+Enter arrives as plain Enter.
- `{{time}}` placeholder in SYSTEM.md (UTC, session start).
- `[defaults] timestamp_messages` (off by default): the current UTC time on a
  line before each user message.

## [0.5.2] - 2026-12-09

### Changed
- The task list moved from the right-hand sidebar to a strip between the chat
  and the input, so the chat keeps the full width. Tasks read left to right in
  order, numbered from 1 and joined by `→`: `✓` done, `▸` the current one. The
  strip takes 1–3 rows depending on screen height; when it is full, finished
  tasks fold into `✓ 1–k done` and the rest end in `+N more`.

## [0.5.1] - 2026-12-09

### Added
- **`/btw <question>`**: a side question about the conversation, answered in a
  panel at the bottom while the main work carries on; never added to the
  conversation. Esc closes it.
- **Alt+Enter sends now** while the model works: the message goes into the next
  request instead of waiting for the turn to end. Ctrl+J inserts a newline.
- **Subagents on screen**: each agent's reasoning streams live as an
  `[agent-N] Reasoning` block, with a status line per running agent (waiting,
  reading the prompt, thinking, writing, tools). Agents use the chat's thinking
  level and budget.

### Changed
- Messages from the model, you and subagents keep one text column: wrapped rows
  are indented under the text instead of starting at column 0, and wrapped list
  items hang under the item's text.
- Queued and send-now messages are shown in their own colour, pinned below the
  chat.

### Fixed
- `/clear` also drops send-now messages and an open `/btw` panel.

## [0.5.0] - 2026-12-09

### Added
- **Prompt reading progress**: while the server reads the prompt, the chat shows
  `Reading prompt 13.5k / 48.0k (25%, 2.0k cached) · ~4m 36s left` instead of
  "Thinking". Requested with llama.cpp's `return_progress` (strata supports it);
  not sent to api.openai.com.

### Changed
- The todo sidebar appears only while there are tasks, and not below 90 columns.
- Reasoning blocks are word-wrapped inside their `│` gutter, so wrapped lines no
  longer run into the reply; streaming and finished blocks look the same.
- README: text selection keys while the mouse is captured (Fn+drag in macOS
  Terminal, Option+drag in iTerm2).

### Fixed
- A server error chunk is still reported now that progress-only chunks without
  `id`/`choices` are accepted.

## [0.4.0] - 2026-04-14

### Added

#### Background Task Monitor
- **`bg_run` tool** — run any tool (shell, file ops, MCP, subagents) in the background with a user-assigned label
- **`bg_status` tool** — poll one task for detailed status and partial output, or get a summary of all tasks
- **`bg_cancel` tool** — abort a running background task with graceful SIGTERM → SIGKILL shutdown
- **Completion queuing** — background results are queued and injected as system messages when the LLM is idle
- **Timer-based polling** — configurable interval (default 30s) nudges the LLM with status updates on running tasks
- **Permission checking** — inner tool permissions are enforced at launch time
- **Recursive backgrounding prevention** — bg_run/bg_status/bg_cancel cannot be backgrounded

#### Background Subagent Runner
- **Self-contained async runner** for executing subagents in the background
- Full agent lifecycle (stream → tool calls → results → stream) runs inside the spawned task
- Completely independent of the foreground subagent state machine
- Tool calls auto-allowed (user approved at bg_run invocation)
- Concurrent execution of multiple agents within a single background task

#### Configuration
- New `[background]` section in config.toml:
  - `poll_interval` — seconds between automatic status nudges (default: 30)

#### UI Enhancements
- **Background task counter** in header: gear icon with active count (e.g., "⚙ 2 bg")
- Background tasks cleared on `/clear` command

### Dependencies Added
- `libc` 0.2 for SIGTERM signal delivery during task cancellation

## [0.3.0] - 2026-04-13

### Added

#### Memory System
- **Persistent long-term memory** with two-layer architecture (global user preferences + per-project knowledge)
- **Hybrid retrieval** combining FTS5 (BM25) full-text search with HNSW vector search
- **Reciprocal Rank Fusion (RRF)** for combining multiple ranking sources with k=60
- **Time decay** for curated memories based on last_used_at with configurable half-life
- **LLM-based extraction** pipeline that mines durable facts from conversation transcripts
- **Automatic context injection** - relevant memories injected before each user turn (no model tool calls required)
- **Rolling-window chunker** - 500-token windows with 50-token overlap for conversation archival
- **Session management** - tracks conversations with begin/end timestamps and automatic archival
- **Orphan recovery** - recovers incomplete sessions from crashes on next startup

#### Slash Commands
- `/remember [--global|--project] [--kind=K] <text>` - Save a memory manually
- `/remember-this [--global|--project] [--kind=K]` - Save the last assistant response
- `/forget [--global|--project] <id>` - Delete a memory by ID
- `/memory list [--scope=global|project]` - List stored memories
- `/memory disable` - Disable memory for the current session

#### Configuration
- New `[memory]` section in config.toml:
  - `enabled` - Enable/disable memory system
  - `embedding_model` - Model name for embeddings endpoint
  - `embedding_server` - Which server config to use
  - `top_n` - Number of memories to retrieve (default: 8)
  - `decay_half_life_days` - Time decay rate (default: 90)
  - `extraction_on_clear` - Extract memories on `/clear` (default: true)

#### UI Enhancements
- **Memory status indicator** in header: `[mem]` when active, `[mem:off]` when disabled
- Extraction progress feedback on `/clear` and `/exit`

#### Infrastructure
- SQLite with FTS5 full-text search and sqlite-vector-rs for HNSW vector index
- Graceful degradation when embeddings endpoint unavailable
- Comprehensive test suite (300+ tests) with deterministic test harness
- Integration tests for schema, FTS5, HNSW, and CASCADE behavior
- Property tests for chunker losslessness

### Changed
- Bumped version from 0.2.0 to 0.3.0
- Updated README.md with memory system documentation

### Technical Details
- **Database schema v1** with migrations framework for future upgrades
- **Transactional writes** for atomicity (memories + vectors inserted together)
- **Deduplication** via cosine similarity threshold (0.92) during extraction
- **Kind routing**: user/feedback → global DB, project/reference → project DB
- **Soft-fail embedding client** returns None on network errors for graceful degradation
- **Async/spawn_blocking** pattern for non-blocking SQLite operations

### Dependencies Added
- `rusqlite` 0.39 with bundled SQLite and FTS5
- `sqlite-vector-rs` 0.2 for HNSW vector index
- `tempfile` 3 for test isolation

## [0.2.0] - [Previous Release]

(Previous changelog entries would go here)

## [0.1.0] - [Initial Release]

(Initial release notes would go here)
