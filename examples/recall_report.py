#!/usr/bin/env python3
"""Compare ways of choosing memories, from recall_bench's output.

    recall_report.py <results.jsonl> [<tuning half: 0|1>]

A way is a score and a cutoff. found: the right text is among those added.
noise: share of messages nothing saved answers that still get something.
With a half given, only that half of the queries counts (tune on 0, check on 1).
"""
import collections, json, sys, zlib

rows = [json.loads(l) for l in open(sys.argv[1])]
rows.sort(key=lambda r: (r["query"], r["group"], r.get("id", "")))
if len(sys.argv) > 2:
    rows = [r for r in rows if zlib.crc32(r["query"].encode()) % 2 == int(sys.argv[2])]


def right(q, label):
    return label in q["want"] if "want" in q else label is not None


# Not scored: questions whose answer the chat does not hold
yes = [q for q in rows if q["group"] != "none" and (q.get("want") or q.get("answers"))]
no = [q for q in rows if q["group"] == "none"]


def old(q):  # ranks fused, best 8, whatever they are
    r = q["rows"]
    vec = sorted(range(len(r)), key=lambda i: -(r[i]["sim"] or 0))[:20]
    s = collections.Counter()
    for k, i in enumerate(vec):
        s[i] += 1 / (61 + k)
    for i, x in enumerate(r):
        if x["bm25"] is not None:
            s[i] += 1 / (61 + x["bm25"])
    return [(v, r[i]) for i, v in s.most_common()]


def by(f):
    return lambda q: sorted(((f(x), x) for x in q["rows"]), key=lambda p: -p[0])


def bm25(q):
    return sorted(((-x["bm25"], x) for x in q["rows"] if x["bm25"] is not None), key=lambda p: -p[0])


WAYS = {"words": by(lambda x: x["words"]), "vectors": by(lambda x: x["sim"] or 0),
        "vectors+prefix": by(lambda x: x["sim_p"] or 0)}
for w in (0.05, 0.1, 0.15, 0.2, 0.3, 0.5):
    WAYS[f"both {w}"] = by(lambda x, w=w: (x["sim"] or 0) + w * x["words"])
    WAYS[f"both+prefix {w}"] = by(lambda x, w=w: (x["sim_p"] or 0) + w * x["words"])


def measure(ranked, cut, n):
    hit = chars = 0
    groups = collections.defaultdict(list)
    for q, r in ranked["yes"]:
        got = [x for s, x in r[:n] if s >= cut]
        ok = any(right(q, x["label"]) for x in got)
        groups[q["group"]].append(ok)
        hit += ok
    noisy = 0
    for q, r in ranked["no"]:
        got = [x for s, x in r[:n] if s >= cut]
        noisy += bool(got)
        chars += sum(x["chars"] for x in got)
    return hit / max(1, len(yes)), noisy / max(1, len(no)), chars / max(1, len(no)), groups


def rank(way):
    return {"yes": [(q, way(q)) for q in yes], "no": [(q, way(q)) for q in no]}


print(f"{len(yes)} answerable, {len(no)} not")
h, n, c, _ = measure(rank(old), -9, 8)
print(f"before (best 8)     found {h:.0%}  noise {n:.0%}  {c:.0f} characters of noise")
h, n, c, _ = measure(rank(bm25), -99, 3)
print(f"plain FTS (best 3)  found {h:.0%}  noise {n:.0%}")
print("way, best 3:        no cutoff | found at noise <= 5%   10%   20%   30% (cutoff)")
for name, way in WAYS.items():
    rk = rank(way)
    line = f"{name:18}  {measure(rk, -9, 3)[0]:8.0%}  |"
    cuts = sorted({round(s, 3) for k in rk for _, r in rk[k] for s, _ in r[:1]})
    for limit in (.05, .1, .2, .3):
        for cut in cuts:
            h, n, c, g = measure(rk, cut, 3)
            if n <= limit:
                line += f"  {h:4.0%} ({cut:.3f})"
                break
    print(line)
used = lambda q: q["used"]
print(f"llama-chat itself: found {sum(any(right(q, u) for u in used(q)) for q in yes) / max(1, len(yes)):.0%}"
      f"  noise {sum(bool(used(q)) for q in no) / max(1, len(no)):.0%}")
g = collections.defaultdict(list)
for q in yes:
    g[q["group"]].append(any(right(q, u) for u in used(q)))
print("  " + ", ".join(f"{k} {sum(v)}/{len(v)}" for k, v in sorted(g.items())))
st = [q for q in yes if q.get("stale")]
print("  updated facts, new one above the old:", sum(
    next((u for u in q["used"] if u in q["want"] + q["stale"]), None) in q["want"] for q in st), "/", len(st))
for k in ("embed_ms", "search_ms", "recall_ms"):
    t = sorted(q[k] for q in rows)
    print(f"  {k} median {t[len(t)//2]:.1f}, worst {t[-1]:.1f}")
