# Live status: what the server could tell the client

Status: design, for the Rust server. Nothing here is implemented on the
server yet; chatus 0.5.68 shows what it can measure today (see "What chatus
already shows").

## Goal

The header should show what is going on, as it happens: for the request in
progress, and for the work the server does on its own (seamless compaction,
read-ahead). Today the client sees a request only through what an
OpenAI-compatible stream carries, and the server's own work not at all.

## What chatus already shows (no server change)

From the stream alone, per request:

| Stage | Seen through |
|---|---|
| Sending | the upload, counted in 1 MiB pieces (Content-Length kept) |
| Server preparing | body sent, no response headers yet |
| Waiting for the engine | headers received, only keep-alive comments |
| Compacting first | strata's `: strata-seamless waiting N` comment |
| Reading prompt | llama.cpp/strata `prompt_progress` (`return_progress`) |
| Thinking / answering / tool call | the streamed deltas |

Speeds are taken over the last 3 s (the server's `time_ms` while reading),
and a finished request leaves a summary: `Last request 52s: send 0.1s 75 MB ·
server 5.1s · read 19.6s 19.4k @ 1.0k t/s · think 26s 2.7k @ 102 t/s`.

What it cannot see:
- why a request waits (queued behind what, how far that is);
- what "preparing" is (parsing, matching the conversation);
- the server's background work: a compaction in progress, its stage, how
  much of the engine it gets, when it will be done, what it will save;
- a read-ahead the next request will benefit from;
- anything between requests.

## Principles

1. **Additive only.** Every addition is a field a client may ignore or an
   endpoint it may not call. A client that knows nothing of it works as
   today; a server that sends nothing of it leaves chatus as it is now.
2. **Asked for.** Like llama.cpp's `return_progress`: the server sends
   status only when the request asks (`return_status: true`), so strict
   clients never see unknown chunks.
3. **Discoverable.** `GET /props` (llama.cpp's endpoint, which chatus
   already reads) gains `"status": {"version": 1, "activity": true}`.
4. **No content.** Status carries counts, stages and times, never message
   text: it may be shown anywhere and logged freely.
5. **Bounded.** At most ~4 updates a second per stream; a client that
   reads slowly gets the latest state, not a backlog.

## 1. Request status in the stream

With `"return_status": true`, the server sends chunks with an empty
`choices` (valid OpenAI, as the usage chunk) and a `status` object whenever
the request's stage changes, and at most every 250 ms while it moves:

```json
{"id":"chatcmpl-…","object":"chat.completion.chunk","choices":[],
 "status":{
   "stage":"queued",
   "since_ms":3120,
   "behind":[{"kind":"compaction","id":66,"done":0.63,"eta_ms":41000}],
   "position":1
 }}
```

`stage` is one of:

| stage | meaning | fields |
|---|---|---|
| `received` | body read | `bytes` |
| `parsing` | JSON and templates | |
| `matching` | finding the conversation (prefix hashes, compacted form) | `messages`, `matched` |
| `queued` | waiting for the engine | `position`, `behind[]` |
| `compacting` | held until this conversation is compacted | `job` (an activity id, below) |
| `reading` | prompt prefill | the `prompt_progress` fields, plus `rate` (tokens/s, recent) |
| `generating` | tokens out | `phase` (`thinking`/`answering`/`tool_call`), `tokens`, `rate`, `budget` |

`prompt_progress` stays as it is for llama.cpp clients; `status` adds to it.
`behind[]` names what the request waits for, with the same ids as the
activity feed, so the client can show "queued behind compaction #66 (63%,
~41 s)".

## 2. Server activity: background work

A server-wide view of work that is not a client's request:

- `GET /v1/activity`: a snapshot.
- `GET /v1/activity?stream=1`: SSE, one event per change (≤ 4/s), and a
  keep-alive every 10 s.

```json
{"engine":{"busy":"compaction","share":0.75,"slots":1,"queue":1,
           "vram_free_mb":612},
 "jobs":[
  {"id":66,"kind":"compaction","conversation":"9f3a…",
   "stage":"summarizing","started_ms":108500,
   "tokens":{"in":66085,"done":41200,"out":2345},
   "rate":24.0,"share":0.75,"eta_ms":41000,
   "expect":{"before":66085,"after":37606}},
  {"id":67,"kind":"read_ahead","conversation":"9f3a…",
   "stage":"reading","tokens":{"total":14626,"done":9000},"rate":1100}
 ],
 "recent":[
  {"id":65,"kind":"compaction","outcome":"done","took_ms":125300,
   "before":66085,"after":37606,"ended_ms_ago":420000},
  {"id":64,"kind":"compaction","outcome":"failed",
   "reason":"vram: 412 MiB free, needs 492 MiB","ended_ms_ago":86400000}
 ]}
```

Compaction `stage` values: `planning` (choosing what to compact), `waiting`
(its pacing gives way to requests: `share`), `summarizing` (generating the
summary: `tokens.done`/`rate`), `rebuilding` (the new memory),
`reading_back` (reading the compacted conversation into the cache),
`switching` (the next request uses it).

`conversation` is an opaque id. The server sends the same id in a response
header to each request (`X-Conversation-Id`), so a client shows only the
jobs of its own chat, and others' as "other work".

## 3. Compatibility and rollout

- Old clients: never ask, never see a status chunk, never call
  `/v1/activity`.
- chatus with an old server: `/props` has no `status`; it keeps today's
  measurement.
- Versioned: `status.version`; fields only added within a version.
- The `strata-seamless waiting N` comment and `X-Strata-Seamless` header stay
  until clients have moved over.

## What chatus would show

```
◐ Reading prompt 12s ▕██████▉         ▏ 40.0k / 76.0k 43% · 1.25k t/s · ~28s left · 13.0k cached
Server: compaction #66 summarizing ▕█████▏ 63% · 24 t/s · engine 75% · ~41s · 66.1k → ~37.6k
```

and between requests:

```
Last request 52s: send 0.1s 75 MB · match 1.3s · queue 2.0s (behind read-ahead) · read 19.6s 19.4k @ 1.0k t/s · think 26s 2.7k @ 102 t/s
Server: idle · last compaction 7m ago: 66.1k → 37.6k in 2m 05s · VRAM 612 MiB free
```

## Related: the request-size protocol change

The per-request cost of sending and matching the whole history (~75 MB,
~3 s of hashing on the Python server) is a separate change: the server
returns a reference to the conversation prefix it holds, and the client
sends only what came after it. The `matching` stage above is what would
show its effect.
