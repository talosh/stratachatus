# Memory as a tree of contents (design, not built)

Status: phase 1 built in 0.5.50 (schema 3, `toc`, `open`, `search under`, `save parent`, `branch`, `move`; branches and notes are two tables, not one `nodes` table, and a branch has no text of its own yet). Phases 2 and 3 and the mirror are proposals. It replaces the flat list of notes
(`memories`: kind, content, FTS5, one vector each) by a table of contents whose entries are text,
or a table of contents of their own, to any depth, searchable, and usable by the model from the tool
description alone.

## 1. What the research says

| Source | What it shows | What we take from it |
|---|---|---|
| Letta, "Benchmarking AI agent memory" (2025) | A plain file the agent searches with ordinary file tools scored 74.0% on LoCoMo, above Mem0's reported 68.5% for its best graph variant. The benchmark is disputed (no knowledge-update scoring, methodological critiques). | Models are good at browsing and grepping files; do not assume a vector index is needed. Treat the number as weak evidence. |
| Anthropic memory tool (API docs) | Memory is a directory the model drives with `view`, `create`, `str_replace`, `insert`, `delete`, `rename`. Paths must be validated. | A path-addressed tree with a handful of verbs is the pattern models are trained on. |
| PageIndex (VectifyAI) | A tree index "like a table of contents", each node with title, id, summary; an LLM navigates it instead of vector search. No chunking. Vendor-reported 98.7% on FinanceBench. | Titles and summaries at every node, navigated by reasoning. |
| MemWalker (Chen et al., 2023) | A tree of summary nodes the model walks from the root to a leaf. Later work: slow (one LLM call per step), built once, needs large models. | Keep the tree shallow, and show a whole level in one call, so a walk is 1 to 3 calls. |
| RAPTOR, MemTree (ICLR 2025) | Recursive summaries; MemTree inserts and updates online from the root. Collapsed-tree retrieval mixes all levels in one index, so leaves and summaries compete for slots. | Summaries are maintained as children change. Search must not let branch summaries crowd out leaves. |
| A-MEM (NeurIPS 2025) | Zettelkasten: each note has context, keywords, tags and links to related notes; new notes can update old ones. | Links between notes (the "DAG" part), and keywords per node. |
| Zep / Graphiti | Facts get validity windows; a contradicted fact is invalidated, not deleted. | Superseded notes stay visible as history, out of search by default. Memory #25 (Codex limit) shows why. |
| Anthropic, context engineering | Context is an attention budget; fetch just in time; keep tool output token-efficient. | A small always-present top level, details on request. |
| Agent Skills spec | Three levels: name and description always loaded (about 100 tokens each), body on activation, references on demand. | The same three levels for memory nodes. |
| Anthropic, "Writing tools for agents" | Few, consolidated, namespaced tools; return what the model needs, in few tokens; error messages that tell what to do next; descriptions are onboarding text. | One tool with a few actions, written as instructions. |
| Hybrid retrieval (BM25 + vectors, RRF k=60; Oracle, vstash) | Keyword search finds identifiers, vectors find paraphrases; fusion by rank needs no score calibration. One experiment found hybrid worse than vectors on a small corpus. | Keep what we have (FTS5 + vectors); measure on our own notes before trusting it. |

## 2. Principles

1. **The tree is for browsing, search never depends on it.** A misfiled note must still be found by
   search. (Trees need upkeep; flat search does not.)
2. **Three levels**: the root table of contents is always in the prompt; `open` shows a node with its
   children's titles and one-line summaries; a leaf's body is read only when opened.
3. **Shallow and wide enough**: depth at most 4, at most about 12 children per node. A walk is 1 to 3 calls.
4. **A node is text, a table of contents, or both** (an introduction followed by children).
5. **Tree plus links.** Every node has one canonical parent (so it has one path); other parents and
   `see_also` links are edges. That is a DAG without ambiguity about "where is it".
6. **Nothing is deleted by the model.** A note is retired or superseded; the history stays.
7. **The prompt prefix stays still.** The always-present table of contents changes only at a
   compaction or `/clear`, not at every save (single-slot server: a changed prefix is a re-read).

## 3. Data model (SQLite, additive migration)

```
nodes(
  id            INTEGER PRIMARY KEY,         -- existing memory ids are kept: #25 stays #25
  scope         TEXT,                        -- global | project (a root each)
  slug          TEXT,                        -- path segment, unique among siblings
  title         TEXT NOT NULL,               -- <= 80 chars
  summary       TEXT NOT NULL,               -- one line, <= 200 chars: what is below, or the gist of the note
  body          TEXT,                        -- NULL for a pure branch
  kind          TEXT,                        -- user | feedback | project | reference (as now)
  status        TEXT DEFAULT 'active',       -- active | superseded | retired
  valid_from, valid_until INTEGER,           -- when it was true (not when it was stored)
  superseded_by INTEGER REFERENCES nodes(id),
  pinned        INTEGER DEFAULT 0,           -- always in the root table of contents
  source, created_at, updated_at, last_used_at, use_count, dirty INTEGER)   -- dirty: summary needs a refresh
edges(parent INTEGER, child INTEGER, rel TEXT, position INTEGER,
      PRIMARY KEY(parent, child, rel))       -- rel: contains | see_also ; one 'contains' is canonical
nodes_fts(title, summary, body)             -- FTS5, as now
node_vectors(id, model, vector)             -- title + summary + start of body; branches: summary + child titles
```
A cycle check runs on every `contains` edge. Branch summaries are rewritten by the librarian
(section 6) when a child changes (`dirty`), never by the foreground turn.

## 4. The tool (one tool, `memory`)

Actions, all addressed by path (`/feedback/trading/maker-exits`) or id (`#24`):

| action | does | returns |
|---|---|---|
| `toc` `path="/" depth=2` | the table of contents under a path | indented lines `path  title: summary  [n children]` or `[note, ~120 tokens]`; stale marks; capped at about 1,500 tokens with "N more under <path>: open it" |
| `open` `path` | a node | breadcrumb, summary, body, its children (titles and summaries), `see_also` links |
| `search` `query` `under?` `limit=8` `history=false` | hybrid search (FTS5 + vectors, RRF), leaves first | per hit: path, summary, matching snippet; branch hits collapsed to "also in <branch> (n notes)"; `history=true` includes superseded |
| `save` `parent` `title` `summary` `body` `kind` | a new leaf under an existing branch (or `/inbox`) | the path; and similar notes if any ("merge into #24?"); an unknown parent is answered with the nearest branches |
| `update` `path` `old` `new` or `body` | edit a note (`str_replace` style) | the node |
| `move` / `link` `path` `to` | re-file, or add a second parent / `see_also` | the new paths |
| `retire` `path` `reason` `superseded_by?` | out of search and the table of contents, kept as history | confirmation |

The description (draft, to be tuned with real use):

> Your long-term notes, kept as a table of contents. The top level is shown in your context. To find
> something: `search` first when you know what you are after; otherwise `toc` (add a path to go
> deeper) then `open`. A note has a one-line summary: judge from it before opening. To keep
> something, `save` it under the branch where you would look for it later (`toc` shows the branches);
> use `/inbox` only if nothing fits. Save decisions, lessons and facts that will be needed again and
> cannot be read from the files; not progress reports. One note, one idea, with its reason. If a note
> is out of date, `update` it, or `retire` it with the note that replaces it: do not save a second,
> contradicting note. Notes may be wrong or old: check what you rely on, and look at the date.

Errors teach: "no branch /feedback/tradin: did you mean /feedback/trading?"

## 5. What is always in the prompt

The root table of contents: pinned nodes and the top two levels (about 400 to 600 tokens), written
once into the system part and rewritten only at a compaction or `/clear`. The per-message recall of
related notes stays, but each recalled note carries its path, so the model knows where it lives.

## 6. Upkeep: the librarian

Runs where the memory checkpoint runs now (every 180 minutes, at idle), with the same background
request machinery:

1. files what was extracted or saved to `/inbox`: given the table of contents, picks the parent;
2. refreshes `dirty` branch summaries from their children (RAPTOR / MemTree style, one level up);
3. proposes splits (a branch over 12 children) and merges (near-duplicates), applying only the
   clear ones and listing the rest for `/memory review`;
4. marks notes whose text names a condition that has changed (not guessed: only on explicit
   `superseded_by`, or on a user command).

Cost: a few short requests per run. It never runs during a turn.

## 7. Migration

Schema version +1, additive: every memory becomes a leaf under `/<kind>/` (user, feedback, project,
reference), keeping its id; the librarian then proposes topic branches. `/memory list`, `/forget`,
`/remember` keep working (`/forget` retires). Vectors are reused; branch vectors are new.

## 8. Plan

1. Schema, migration, `toc`, `open`, `search under`, `save parent`, root table of contents in the prompt. No model calls.
2. Librarian: inbox filing, branch summaries.
3. Validity: `retire`, `superseded_by`, `history`.
4. Evaluation (below), then tune the description.

## 9. How we will know it works

Take the trading chat's notes (80 today) and 30 questions of the kind the model asks ("what is the
rule for maker exits?", "may I use subagents?"). Compare flat search (today) with `search` and with
`toc` + `open` on: found in the first 8 hits; calls to the answer; tokens read. Also test with a
note filed in the wrong branch (search must still find it) and with a superseded note.

## 10. Open questions

- At 80 notes a flat list of titles is about 2,000 tokens: the tree pays off from perhaps 150 to 200 notes.
  Build it now for growth, or when the list stops fitting?
- Should the model be allowed to `move` and `link`, or only the librarian? (Proposal: both; moves are logged.)
- Shared project trees between chats on the same project, as now (the project database is shared).

## Sources

- Letta, [Benchmarking AI agent memory](https://www.letta.com/blog/benchmarking-ai-agent-memory); [Agent memory and architecture](https://docs.letta.com/guides/agents/architectures/memgpt)
- Anthropic, [Memory tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool); [Writing tools for agents](https://anthropic.com/engineering/writing-tools-for-agents); [Effective context engineering](https://anthropic.com/engineering/effective-context-engineering-for-ai-agents); [Seeing like an agent](https://www.claude.com/blog/seeing-like-an-agent)
- [PageIndex](https://github.com/VectifyAI/PageIndex)
- Chen et al., [Walking Down the Memory Maze (MemWalker)](https://arxiv.org/abs/2310.05029)
- Rezazadeh et al., [MemTree](https://arxiv.org/html/2410.14052v3); Sarthi et al., RAPTOR (2024)
- Xu et al., [A-Mem](https://arxiv.org/abs/2502.12110) (NeurIPS 2025)
- Rasmussen et al., [Zep: a temporal knowledge graph architecture for agent memory](https://arxiv.org/abs/2501.13956)
- [Agent Skills specification](https://agentskills.io/specification)
- Oracle, [Hybrid retrieval for agent memory](https://blogs.oracle.com/developers/hybrid-retrieval-for-agent-memory-vector-lexical-and-metadata-together); vstash, [arXiv 2604.15484](https://arxiv.org/pdf/2604.15484)

## 11. A mirror as files, for people (proposal)

The database stays the truth; the files are a read-only view, made lazily so that nothing
runs while the model works. One directory per memory: `<project>/.chatus/memory/` and
`~/.config/chatus/memory/`. A branch is a directory with an `INDEX.md` (title, summary,
the list of its notes and sub-branches); a note is `<id>-<slug>.md` with a small header
(kind, dates, id) and its text. Written by `/memory export`, and again at exit and at the
memory checkpoint only for branches whose notes changed (a `dirty` mark and a hash per
file; nothing is rewritten when it is the same). Edits made by hand are not read back at
first; later `/memory import` could read a changed file as an update, asking before it
overwrites. Start with the top three levels (scope, kind, topic) as directories and the
deepest level as files inside, which is what the tool's four levels give; a very large
branch gets its notes as one file per note, not one file for the branch.
