#!/usr/bin/env python3
"""agy-wire 离线差分回放:用 golden(真 agy 1.5.9 的 ACP 输入 + 发往 Google 的请求/回包)验证替身。

做法:
  - 起一个假 CONNECT 代理,TLS 终结(自签 CA,通过 SSL_CERT_FILE 让 agy-wire 信任),按 golden 顺序回放回包;
  - 起一个假 MCP 中转,tools/list 用网关真实清洗输出,tools/call 结果取自 golden 的 functionResponse;
  - 把 golden 的 ACP 输入逐条喂给 agy-wire(等到对应回复再发下一条,同网关),对 request_permission 回 allow;
  - 比对 agy-wire 发出的每个请求与 golden:头部名称与顺序、HTTP 版本、报文体(可变字段归一化后逐字节)。

用法: replay.py <golden_run_dir> <agy-wire 二进制> <bridge_cc.json> <bridge_oc.json> [--only 场景前缀]
"""
import base64
import json
import os
import re
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

RUN, BIN, BRIDGE_CC, BRIDGE_OC = sys.argv[1:5]
GOLD_HOME = "/tmp/ws-rt-1/s-8f3ede0dcb3f294d/home"

flows = [json.loads(l) for l in open(os.path.join(RUN, "flows.jsonl"))]
acp_in = sorted(f for f in os.listdir(os.path.join(RUN, "acp2")) if f.endswith(".in"))[0]
acp_lines = [json.loads(l) for l in open(os.path.join(RUN, "acp2", acp_in)) if l.strip()]
acp_out = [json.loads(l) for l in open(os.path.join(RUN, "acp2", acp_in[:-3] + ".out")) if l.strip()]
gold_new_sid = {json.dumps(m["id"]): m["result"]["sessionId"] for m in acp_out
                if "id" in m and "method" not in m and isinstance(m.get("result"), dict) and "modes" in m["result"]}


def req_type(f):
    if "streamGenerate" not in f["url"]:
        return "ctrl:" + f["url"].split("?")[0].split("/")[-1]
    b = json.loads(f["req_body"]["text"])
    sys_text = b["request"]["systemInstruction"]["parts"][0]["text"]
    if b["requestType"] == "checkpoint" and sys_text.startswith("You are a conversation title"):
        return "title"
    return "gen:" + b["requestType"]


gold_by_type = {}
gold_agent_by_cas = {}
for f in flows:
    gold_by_type.setdefault(req_type(f), []).append(f)
    if req_type(f) == "gen:agent":
        cas = json.loads(f["req_body"]["text"])["requestId"].split("/")[1]
        gold_agent_by_cas.setdefault(cas, []).append(f)
our_to_gold = {}

# ---------- 自签 CA 与服务端证书 ----------
tmp = tempfile.mkdtemp(prefix="agyreplay-")
hosts = ["daily-cloudcode-pa.googleapis.com", "www.googleapis.com", "aicode.googleapis.com",
         "lh3.googleusercontent.com", "oauth2.googleapis.com"]
san = ",".join("DNS:" + h for h in hosts)
subprocess.run(f"""cd {tmp} && openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 -subj /CN=replay-ca >/dev/null 2>&1 &&
openssl req -newkey rsa:2048 -nodes -keyout srv.key -out srv.csr -subj /CN=replay >/dev/null 2>&1 &&
printf 'subjectAltName={san}\\n' > ext.cnf &&
openssl x509 -req -in srv.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out srv.pem -days 2 -extfile ext.cnf >/dev/null 2>&1""",
               shell=True, check=True)
sctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
sctx.load_cert_chain(os.path.join(tmp, "srv.pem"), os.path.join(tmp, "srv.key"))
sctx.set_alpn_protocols(["http/1.1"])

captured = []  # (kind, headers, http_version, body)
cursor = {}
lock = threading.Lock()


def read_http(f):
    line = f.readline()
    if not line:
        return None
    method, path, ver = line.decode().rstrip("\r\n").split(" ", 2)
    headers = []
    while True:
        l = f.readline().decode().rstrip("\r\n")
        if not l:
            break
        k, v = l.split(":", 1)
        headers.append([k, v.strip()])
    hd = {k.lower(): v for k, v in headers}
    body = b""
    if hd.get("transfer-encoding", "").lower() == "chunked":
        while True:
            n = int(f.readline().decode().strip().split(";")[0], 16)
            if n == 0:
                f.readline()
                break
            body += f.read(n)
            f.readline()
    elif "content-length" in hd:
        body = f.read(int(hd["content-length"]))
    return method, path, ver, headers, body


def pick_golden(kind):
    with lock:
        i = cursor.get(kind, 0)
        cursor[kind] = i + 1
        lst = gold_by_type.get(kind, [])
        return lst[i] if i < len(lst) else (lst[-1] if lst else None), i


def handle_tls(conn, host):
    tls = sctx.wrap_socket(conn, server_side=True)
    f = tls.makefile("rwb")
    while True:
        r = read_http(f)
        if r is None:
            return
        method, path, ver, headers, body = r
        url = f"https://{host}{path}"
        if "streamGenerate" in path:
            b = json.loads(body)
            st = b["request"]["systemInstruction"]["parts"][0]["text"]
            kind = "title" if (b["requestType"] == "checkpoint" and st.startswith("You are a conversation title")) else "gen:" + b["requestType"]
        else:
            kind = "ctrl:" + path.split("?")[0].split("/")[-1]
        gcas = None
        if kind == "gen:agent":
            ocas = json.loads(body)["requestId"].split("/")[1]
            gcas = our_to_gold.get(ocas)
            with lock:
                k = cursor.get(("cas", ocas), 0)
                cursor[("cas", ocas)] = k + 1
            lst = gold_agent_by_cas.get(gcas, [])
            g, idx = (lst[k] if k < len(lst) else None), k
        else:
            g, idx = pick_golden(kind)
        captured.append({"kind": kind, "idx": idx, "gold_cas": gcas, "url": url, "method": method, "ver": ver, "headers": headers, "body": body.decode("utf-8", "replace")})
        if g is None:
            resp_body, status, ctype = b"{}", 200, "application/json"
        else:
            rb = g.get("resp_body", {})
            resp_body = rb["text"].encode() if "text" in rb else base64.b64decode(rb.get("b64", ""))
            status = g.get("status", 200)
            ctype = dict((k.lower(), v) for k, v in g.get("resp_headers", [])).get("content-type", "application/json")
        f.write(f"HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {len(resp_body)}\r\n\r\n".encode() + resp_body)
        f.flush()


def proxy_conn(conn):
    f = conn.makefile("rb")
    line = f.readline().decode()
    while f.readline() not in (b"\r\n", b""):
        pass
    host = line.split()[1].split(":")[0]
    conn.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
    try:
        handle_tls(conn, host)
    except Exception as e:  # noqa: BLE001
        print("TLS 处理异常", host, repr(e), file=sys.stderr)


psock = socket.socket()
psock.bind(("127.0.0.1", 0))
psock.listen(64)
PPORT = psock.getsockname()[1]
threading.Thread(target=lambda: [threading.Thread(target=proxy_conn, args=(psock.accept()[0],), daemon=True).start() for _ in iter(int, 1)], daemon=True).start()

# ---------- 假 MCP 中转 ----------
bridge = {"cc": json.load(open(BRIDGE_CC)), "oc": json.load(open(BRIDGE_OC))}
# golden 里每个 functionCall id → 客户端回的结果
# 被 agy 截断过的输出(>10240 字节)无法从历史还原原文:run 目录可放 tool_outputs_full.json
# (原文列表),按预览开头匹配取回原文,让 agy-wire 自己再截一次。
TRUNC_PRE = "The tool's output was truncated due to being too long."
full_outputs = []
if os.path.exists(os.path.join(RUN, "tool_outputs_full.json")):
    full_outputs = json.load(open(os.path.join(RUN, "tool_outputs_full.json")))


def untruncate(out):
    if not out.startswith(TRUNC_PRE):
        return out.split("\n", 2)[2] if out.startswith("Created At:") else out
    preview = out.split("Here is a preview with the middle of the output truncated:\n", 1)[1]
    stamp_lines = "\n".join(preview.split("\n", 2)[:2]) + "\n"
    head = preview.split("\n", 2)[2][:300]
    total = int(re.search(r"<truncated \d+ of (\d+) bytes from the middle of the output>", out).group(1))
    for full in full_outputs:
        if full.startswith(head) and len((stamp_lines + full).encode()) == total:
            return full
    raise SystemExit("golden 输出被截断但 tool_outputs_full.json 里找不到原文")


call_results = {}
for f in flows:
    if "streamGenerate" not in f["url"]:
        continue
    b = json.loads(f["req_body"]["text"])
    for c in b["request"]["contents"]:
        for p in c["parts"]:
            fr = p.get("functionResponse")
            if fr and fr["name"].startswith("mcp_"):
                r = fr["response"]
                if "output" in r:
                    txt = untruncate(r["output"])
                    call_results[fr["id"]] = {"content": [{"type": "text", "text": txt}], "isError": False}
                else:
                    call_results[fr["id"]] = {"content": [{"type": "text", "text": r["error"].replace("Encountered error in tool execution: ", "", 1)}], "isError": True}
# 每个 golden 会话:工具种类(cc/oc)与按出现顺序的工具结果队列
sess_kind, sess_results = {}, {}
for f in flows:
    if "streamGenerate" not in f["url"]:
        continue
    b = json.loads(f["req_body"]["text"])
    if b["requestType"] != "agent":
        continue
    cas = b["requestId"].split("/")[1]
    names = [fd["name"] for t in b["request"].get("tools", []) for fd in t["functionDeclarations"] if fd["name"].startswith("mcp_")]
    if names:
        sess_kind[cas] = "oc" if names[0].split("_")[-1].islower() else "cc"
    ids_in_order = [p["functionResponse"]["id"] for c in b["request"]["contents"] for p in c["parts"] if "functionResponse" in p]
    if len(ids_in_order) >= len(sess_results.get(cas, [])):
        sess_results[cas] = ids_in_order
mcp_kind, mcp_queue = {}, {}


class MCP(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        token = self.path.rsplit("/", 1)[-1]
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "id" not in req:
            self.send_response(202)
            self.end_headers()
            return
        m = req["method"]
        if m == "initialize":
            res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mcp-tools", "version": "1.0.0"}}
        elif m == "tools/list":
            res = {"tools": bridge[mcp_kind.get(token, "cc")]}
        elif m == "tools/call":
            q = mcp_queue.get(token, [])
            cid = q.pop(0) if q else None
            res = call_results.get(cid, {"content": [{"type": "text", "text": "ok"}], "isError": False})
        else:
            res = {}
        out = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


msrv = ThreadingHTTPServer(("127.0.0.1", 0), MCP)
MPORT = msrv.server_address[1]
threading.Thread(target=msrv.serve_forever, daemon=True).start()

# 网关会先把 PDF 附件落盘再让模型 read_file;回放时按 golden 的 functionResponse 内容预先写好
for f in flows:
    if "streamGenerate" not in f["url"]:
        continue
    b = json.loads(f["req_body"]["text"])
    calls = {}
    for c in b["request"]["contents"]:
        for p in c["parts"]:
            if "functionCall" in p and p["functionCall"]["name"] == "read_file":
                calls[p["functionCall"]["id"]] = p["functionCall"]["args"].get("Path")
            fr = p.get("functionResponse")
            if fr and fr["name"] == "read_file" and fr.get("parts") and calls.get(fr["id"]):
                path = calls[fr["id"]]
                os.makedirs(os.path.dirname(path), exist_ok=True)
                open(path, "wb").write(base64.b64decode(fr["parts"][0]["inlineData"]["data"]))

# ---------- 跑 agy-wire ----------
os.makedirs(GOLD_HOME + "/.gemini/antigravity-cli", exist_ok=True)
exp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 3600))
open(GOLD_HOME + "/.gemini/antigravity-cli/antigravity-oauth-token", "w").write(json.dumps(
    {"token": {"access_token": "ya29.REPLAY", "token_type": "Bearer", "refresh_token": "x", "expiry": exp}}))
env = dict(os.environ, HOME=GOLD_HOME, HTTPS_PROXY=f"http://127.0.0.1:{PPORT}", https_proxy=f"http://127.0.0.1:{PPORT}",
           NO_PROXY="127.0.0.1,localhost,::1", no_proxy="127.0.0.1,localhost,::1", SSL_CERT_FILE=os.path.join(tmp, "ca.pem"))
# golden 里 MCP 服务名后缀的出现顺序(进程内第一个是裸 c)
_seen = []
for f in flows:
    for m in re.findall(r'"name":"mcp_(c(?:_[0-9a-f]{8})?)_', f["req_body"].get("text", "")):
        if m not in _seen:
            _seen.append(m)
env["AGY_WIRE_TEST_MCP_SUFFIXES"] = ",".join(x[2:] for x in _seen if x != "c")
env.pop("ALL_PROXY", None)
env.pop("all_proxy", None)
proc = subprocess.Popen([BIN, "acp", "--include-default-customizations=false", "--disable-telemetry"],
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(os.path.join(tmp, "stderr.log"), "w"), env=env)
responses = {}
resp_cv = threading.Condition()


def reader():
    for line in proc.stdout:
        m = json.loads(line)
        if m.get("method") == "session/request_permission":
            proc.stdin.write((json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}}) + "\n").encode())
            proc.stdin.flush()
        elif "id" in m and "method" not in m:
            with resp_cv:
                responses[json.dumps(m["id"])] = m
                resp_cv.notify_all()


threading.Thread(target=reader, daemon=True).start()

# golden ACP session id → 我们的 session id;golden 会话的工具种类
sid_map = {}
gold_sessions = []
for msg in acp_lines:
    if "method" not in msg:
        continue  # golden 里网关对 agy 反向请求的回复,由我们自动回
    m = json.loads(json.dumps(msg))
    p = m.get("params", {})
    tok = None
    if m["method"] == "session/new":
        gsid = gold_new_sid.get(json.dumps(m["id"]))
        if p.get("mcpServers"):
            tok = "t%d" % len(sid_map)
            p["mcpServers"][0]["url"] = f"http://127.0.0.1:{MPORT}/mcp/{tok}"
            mcp_kind[tok] = sess_kind.get(gsid, "cc")
            mcp_queue[tok] = list(sess_results.get(gsid, []))
    if "sessionId" in p and p["sessionId"] in sid_map:
        p["sessionId"] = sid_map[p["sessionId"]]
    if m["method"] == "session/prompt":
        # 预先把这一轮 golden 里用到的工具结果按顺序排好
        pass
    proc.stdin.write((json.dumps(m, ensure_ascii=False) + "\n").encode())
    proc.stdin.flush()
    if "id" not in m or m["method"] == "session/cancel":
        continue  # agy 对 cancel 不回复(golden 一致)
    key = json.dumps(m["id"])
    with resp_cv:
        resp_cv.wait_for(lambda: key in responses, timeout=600)
    r = responses.get(key)
    if m["method"] == "session/new" and r and "result" in r:
        sid_map[gsid] = r["result"]["sessionId"]
        our_to_gold[r["result"]["sessionId"]] = gsid
    print(m["method"], "→", "ok" if r and "result" in r else ("ERR " + json.dumps(r.get("error")) if r else "TIMEOUT"), flush=True)

print("CAPTURED", len(captured))
json.dump(captured, open(os.path.join(tmp, "captured.json"), "w"))
print("TMP", tmp)
proc.stdin.close()
