#!/usr/bin/env python3
"""比对 replay.py 抓到的 agy-wire 请求与 golden(真 agy)请求。

可变字段归一化后要求逐字节一致:UUID、时间戳、MCP 服务名哈希后缀、上传文件毫秒名、requestId 时间。
用法: compare.py <golden_run_dir> <captured.json>
"""
import json
import os
import re
import sys

RUN, CAP = sys.argv[1], sys.argv[2]
flows = [json.loads(l) for l in open(os.path.join(RUN, "flows.jsonl"))]
captured = json.load(open(CAP))

UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
TS = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ")


def norm(s):
    s = UUID.sub("<UUID>", s)
    s = TS.sub("<TS>", s)
    s = re.sub(r"(?<![0-9a-z])c_[0-9a-f]{8}(?![0-9a-f])", "c_<H>", s)
    s = re.sub(r"uploaded_media_\d+", "uploaded_media_<MS>", s)
    s = re.sub(r"agent/<UUID>/\d+/", "agent/<UUID>/<MS>/", s)
    return s


def req_kind(f):
    if "streamGenerate" not in f["url"]:
        return "ctrl:" + f["url"].split("?")[0].split("/")[-1]
    b = json.loads(f["req_body"]["text"])
    st = b["request"]["systemInstruction"]["parts"][0]["text"]
    if b["requestType"] == "checkpoint" and st.startswith("You are a conversation title"):
        return "title"
    return "gen:" + b["requestType"]


gold = {}
gold_cas = {}
for f in flows:
    gold.setdefault(req_kind(f), []).append(f)
    if req_kind(f) == "gen:agent":
        gold_cas.setdefault(json.loads(f["req_body"]["text"])["requestId"].split("/")[1], []).append(f)

ok = bad = 0
for c in captured:
    g_list = gold_cas.get(c.get("gold_cas"), []) if c["kind"] == "gen:agent" else gold.get(c["kind"], [])
    if c["idx"] >= len(g_list):
        print(f"[多出] {c['kind']}#{c['idx']} cas={c.get('gold_cas')} golden 里没有对应请求")
        bad += 1
        continue
    g = g_list[c["idx"]]
    problems = []
    gh = [h[0] for h in g["req_headers"]]
    ch = [h[0] for h in c["headers"]]
    if gh != ch:
        problems.append(f"头部顺序 golden={gh} ours={ch}")
    for (gk, gv), (ck, cv) in zip(g["req_headers"], c["headers"]):
        if gk == ck and gk.lower() not in ("authorization", "content-length", "host") and gv != cv:
            problems.append(f"头 {gk} 值不同: {gv!r} vs {cv!r}")
    if g["http_version"] != c["ver"]:
        problems.append(f"HTTP 版本 {g['http_version']} vs {c['ver']}")
    gb, cb = norm(g["req_body"].get("text", "")), norm(c["body"])
    if gb != cb:
        i = next((k for k in range(min(len(gb), len(cb))) if gb[k] != cb[k]), min(len(gb), len(cb)))
        problems.append(f"报文体不同 @{i}: golden=…{gb[max(0, i - 120):i + 160]!r}\n          ours=…{cb[max(0, i - 120):i + 160]!r}")
    if problems:
        bad += 1
        print(f"[不一致] {c['kind']}#{c['idx']} {c['url'][:80]}")
        for p in problems:
            print("   ", p[:900])
    else:
        ok += 1
missing = {k: len(v) - sum(1 for c in captured if c["kind"] == k and (k != "gen:agent" or c["idx"] < len(gold_cas.get(c.get("gold_cas"), [])))) for k, v in gold.items()}
print(f"\n一致 {ok}  不一致 {bad}  golden 未覆盖: { {k: n for k, n in missing.items() if n > 0} }")
