# Context compression benchmark

Measured on 2026-12-13 against strata serving qwen4-35b-a3b (UD-Q6_K_XL) on two
Quadro P5000 GPUs. The server had a 96K window, one live session and no
conversation parking. Long-context prefill ran at about 1,140 tokens/s and
decode at about 92 tokens/s.

## Method

`src/bench_context.rs` drives the app headlessly against the live server:

```sh
CHATUS_BENCH_OUT=/tmp/run.json cargo test --bin chatus bench_context -- --ignored --nocapture
```

The workload is deterministic. A system prompt and 43 exchanges make up
about 66K tokens. Each exchange is a user request, a `read_file` call, a
60-line tool result and a reply. Ten facts sit in the oldest 75% of the
history, half in user messages and half in tool results. Eight turns follow.
Each sends a build log of about 3K tokens and asks for a one-word reply. Each
reply is followed by a 30 s gap. A final question then asks for all ten facts.
Thinking is off, context settings are the defaults, and the window size comes
from the server.

**Foreground wait** is the time from sending a turn to the end of its reply,
including any compaction before it. **Total** also includes the gaps.

## Results at 96K

Times are in seconds. "Fixed" is this release. Run 1 discarded staged
summaries at full compaction; runs 2 and 3 carry them into the compacted
message. Reuse counts every prompt token the server read, idle requests
included.

| | 0.5.14 | 0.5.15 | 0.5.15, segments off | Fixed, run 1 | Fixed, run 2 | Fixed, run 3 |
|---|---|---|---|---|---|---|
| Turn 1 (cold 70K) | 62.2 | 62.2 | 62.4 | 62.2 | 62.1 | 62.3 |
| Turns 2–3 | 3.4, 3.4 | 64.6, 67.5 | 3.4, 3.4 | 4.8, 4.4 | 3.4, 4.8 | 4.3, 3.4 |
| Turn 4 (hard threshold) | 18.2 | 84.5 | 22.6 | 18.3 | 36.1 | 23.3 |
| Turns 5–8 | 3.1–3.2 | 3.1–3.2 | 3.1–3.2 | 3.1–3.2 | 3.2 | 3.1–3.2 |
| Foreground wait | 101 | 292 | 106 | 103 | 120 | 108 |
| Total | 341 | 532 | 346 | 343 | 360 | 348 |
| Prompt tokens reused | 74% | 24% | 75% | 91% | 91% | 95% |
| Facts in compacted context | 10/10 | 7/10 | 8/10 | 0/10 | 10/10 | 10/10 |
| Facts in final answer | 10/10 | "OK" | 8/10 | "OK" | "OK" | 10/10 |

Turn 4 in run 2 includes a 2,235-token full summary (21.8 s; other runs
483–908 tokens). Carrying the staged summaries adds about 4.5K tokens to the
first prompt after compaction, about 4 s once.

## Findings

### Why 0.5.15 was slower

0.5.15 sent each idle segment request as a standalone prompt: no system
prompt, no tools, the excerpt as JSON and thinking forced off. Strata keeps
one live conversation. Each segment request replaced it, so the next turn
read 70K+ tokens again (about 65 s instead of 3 s). Three of five summaries
also hit the 640-token cap and were discarded, and idle work did not retry
until the next turn.

### What Strata reuses

Strata reuses a prompt that continues its held stream, or one that agrees
with the last checkpointed prompt up to its checkpoint (`serve/server.py`,
`_slot_prefix`). A request sent with `strata_checkpoint: false` takes no
checkpoint of its own. Measured on a 16K chat:

| Sequence | Reused |
|---|---|
| Turn, then three segment requests (each extends the conversation) | 16,340 of 17,693 each, 1.6 s |
| Turn after those segments | 16,340 of 16,363, 0.4 s |
| Segment request with no turn before it | 0, and the next turn 0 as well |
| Warm-up (`ckpt=0`), then two segment requests | 16,322 each |
| Unrelated 3K side request between two turns of a 49K chat | next turn 0 (42.5 s) |

The Qwen4 template writes the thinking level into the first system line
(`Reasoning effort is set to …`). A summary request at another level than the
turns therefore shares no prefix with them. Segment requests keep the turns'
level and cap thinking with `reasoning_budget_tokens` instead.

### Cancellation latency

Preempting a segment during decode released the server in 37–67 ms
(`live_strata_stage_preempt_and_activate`). During prefill Strata finishes
its current prefill work first. A stream closed after 1.0 s stopped at
2.9 s, and turns that preempted a segment mid-prefill finished 1.2–1.6 s
later than the same turn without one.

### Fact retention

In the first fixed run the full summary at turn 4 kept none of the ten
facts, while the staged segment summaries it superseded kept all ten. The
full summary prompt was the same 79,688 tokens 0.5.14 sent, and its outputs
across runs kept 10, 8, 7 and 0 facts. Full compaction now appends the staged
summaries to the compacted message. In both later runs that message held all
ten facts, at a cost of about 4.5K tokens of context.

### The "OK" answers

Three runs answered the final question with only "OK". Replays of the same
final prompts never did, over 17 samples. Replays used chatus's own request,
rebuilt the turns one by one, or followed a cancelled request. Run 2's
context recalled 10/10 every time and run 1's 0/10, matching what their
compacted context held. Run 3 used the same code as run 2 and answered 10/10,
and three replays straight after it, against the state it left, also gave
10/10. The cause was not found. Treat the final answer as one noisy sample;
the facts present in the compacted context are the steadier measure.

## Not measured

The spec asked for 16K, 32K, 64K and 128K as well. The shared server ran a
96K window throughout, and changing it would have meant restarting it while
other sessions used it. Summary fidelity was measured on one fixed fact set,
one run per configuration, so differences of one or two facts are within
sampling noise.
