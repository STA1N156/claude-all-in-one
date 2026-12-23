#!/usr/bin/env python3
"""Side-by-side live wire capture diff tool for disguise providers.

Compares two desensitized JSONL capture files (`official.jsonl` vs `proxy.jsonl`)
at the byte/lexical level without ever collapsing key order via unordered dicts:
  - Refuses empty (0-record) captures to prevent vacuous false passes.
  - Strict type-aware equality (never confuses Python `bool` with `int`).
  - TLS ClientHello: raw length (exact or SNI-delta normalized), versions,
    session_id_len, ALPN, supported_versions, unsorted cipher suites, unsorted
    extensions (including PSK 0x0029 absence), unsorted supported_groups,
    unsorted key_share_groups, unsorted signature_algorithms, and JA4.
  - HTTP/1.1 requests: exact request line (method/path/version), exact mixed-case
    header names and order, zero-Cookie invariant, invariant header values
    (including `x-kilocode-mode`), session/parent-session/machine ID regex
    invariants, exact raw URL-encoded form parameter order/values/length,
    recursive lexical ordered JSON key + node-type + array-length skeletons
    (rejecting duplicate keys and never excusing `null` mismatches), protocol
    invariant scalar checks, and DPoP JWT (raw or desensitized `dpop` object
    alongside `["DPoP", "<REDACTED>"]` header) header/jwk/payload ordered key
    trees, `jwk.crv == "P-256"`, `jwk.kty == "EC"`, mandatory lowercase UUIDv4
    `jti`, 64-byte P1363 signature length, and exact JWT byte length.

Usage:
  python scripts/wire_diff.py <official.jsonl> <proxy.jsonl> [--strict-len] [--ignore-host]
  python scripts/wire_diff.py --self-test
"""

from __future__ import annotations

import argparse
import base64
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, List, Optional, Sequence, Tuple

UUID_V4_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
)
KILO_SESSION_ID_RE = re.compile(r"^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$")

INVARIANT_HEADER_NAMES = {
    "User-Agent",
    "Content-Type",
    "Connection",
    "Accept",
    "Accept-Encoding",
    "X-KILOCODE-EDITORNAME",
    "X-KILOCODE-FEATURE",
    "X-KILOCODE-ORGANIZATIONID",
    "http-referer",
    "x-kilocode-mode",
    "x-title",
}

INVARIANT_FORM_KEYS = {
    "grant_type",
    "scope",
    "resource",
    "client_id",
    "token_type_hint",
}

SENTINEL_MISSING = object()


@dataclass(frozen=True)
class OrderedObject:
    pairs: Tuple[Tuple[str, Any], ...]

    def keys(self) -> List[str]:
        return [k for k, _ in self.pairs]

    def get(self, key: str, default: Any = None) -> Any:
        for k, v in self.pairs:
            if k == key:
                return v
        return default

    def has(self, key: str) -> bool:
        return any(k == key for k, _ in self.pairs)


def _strict_eq(a: Any, b: Any) -> bool:
    """Type-strict equality so Python bool (`True`/`False`) never equals int (`1`/`0`)."""
    if type(a) is not type(b):
        return False
    if isinstance(a, OrderedObject):
        if len(a.pairs) != len(b.pairs):
            return False
        return all(
            ak == bk and _strict_eq(av, bv)
            for (ak, av), (bk, bv) in zip(a.pairs, b.pairs)
        )
    if isinstance(a, (list, tuple)):
        if len(a) != len(b):
            return False
        return all(_strict_eq(x, y) for x, y in zip(a, b))
    return a == b


def _ordered_pairs_hook(pairs: List[Tuple[str, Any]]) -> OrderedObject:
    seen: set[str] = set()
    for k, _ in pairs:
        if k in seen:
            raise ValueError(f"Duplicate JSON object key detected: {k!r}")
        seen.add(k)
    return OrderedObject(tuple(pairs))


def parse_ordered_json(raw: str) -> Any:
    """Parse raw JSON preserving exact lexical key order and rejecting duplicates."""
    return json.loads(raw, object_pairs_hook=_ordered_pairs_hook)


def _node_kind(node: Any) -> str:
    if isinstance(node, OrderedObject):
        return "object"
    if isinstance(node, list):
        return f"array({len(node)})"
    if node is None:
        return "null"
    if isinstance(node, bool):
        return "bool"
    if isinstance(node, (int, float)):
        return "number"
    if isinstance(node, str):
        return "string"
    return type(node).__name__


def extract_ordered_key_paths(node: Any, path: str = "$") -> List[Tuple[str, List[str]]]:
    """Depth-first extraction of (json_path, ordered_keys) for every JSON object."""
    out: List[Tuple[str, List[str]]] = []
    if isinstance(node, OrderedObject):
        out.append((path, node.keys()))
        for k, v in node.pairs:
            out.extend(extract_ordered_key_paths(v, f"{path}.{k}"))
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            out.extend(extract_ordered_key_paths(item, f"{path}[{idx}]"))
    return out


def _normalize_key_tree(
    ctx: str, field: str, raw_tree: Any, diffs: List[str]
) -> Optional[List[Tuple[str, List[str]]]]:
    """Validate and normalize JSON list-of-lists or tuple key trees into List[Tuple[str, List[str]]]."""
    if not isinstance(raw_tree, list):
        diffs.append(f"[{ctx}] {field} must be a list of [path, [keys...]] entries, got {type(raw_tree).__name__}")
        return None
    out: List[Tuple[str, List[str]]] = []
    for idx, entry in enumerate(raw_tree):
        if not isinstance(entry, (list, tuple)) or len(entry) != 2:
            diffs.append(f"[{ctx}] {field}[{idx}] must be a 2-element [path, keys] pair")
            return None
        path_val, keys_val = entry[0], entry[1]
        if not isinstance(path_val, str) or not isinstance(keys_val, list):
            diffs.append(f"[{ctx}] {field}[{idx}] must be [str, list[str]]")
            return None
        if not all(isinstance(k, str) for k in keys_val):
            diffs.append(f"[{ctx}] {field}[{idx}] keys must all be strings")
            return None
        out.append((path_val, list(keys_val)))
    return out


def _compare_ordered_nodes(
    ctx: str, official: Any, proxy: Any, path: str, diffs: List[str]
) -> None:
    if isinstance(official, OrderedObject) and isinstance(proxy, OrderedObject):
        off_keys = official.keys()
        prx_keys = proxy.keys()
        if off_keys != prx_keys:
            diffs.append(
                f"[{ctx}] {path} ordered JSON keys mismatch:\n"
                f"  official: {off_keys}\n"
                f"  proxy   : {prx_keys}"
            )
            return
        for (k, ov), (_, pv) in zip(official.pairs, proxy.pairs):
            _compare_ordered_nodes(ctx, ov, pv, f"{path}.{k}", diffs)
        return

    if isinstance(official, list) and isinstance(proxy, list):
        if len(official) != len(proxy):
            diffs.append(
                f"[{ctx}] {path} JSON array length mismatch: "
                f"official={len(official)}, proxy={len(proxy)}"
            )
        for idx, (ov, pv) in enumerate(zip(official, proxy)):
            _compare_ordered_nodes(ctx, ov, pv, f"{path}[{idx}]", diffs)
        return

    if _node_kind(official) != _node_kind(proxy):
        diffs.append(
            f"[{ctx}] {path} JSON node type mismatch: "
            f"official={_node_kind(official)}, proxy={_node_kind(proxy)}"
        )


def _compare_protocol_json_invariants(
    ctx: str, official: Any, proxy: Any, diffs: List[str]
) -> None:
    if not (isinstance(official, OrderedObject) and isinstance(proxy, OrderedObject)):
        return

    for inv_key in ("model", "store", "stream", "max_output_tokens", "include", "tool_choice"):
        if official.has(inv_key):
            ov = official.get(inv_key, SENTINEL_MISSING)
            pv = proxy.get(inv_key, SENTINEL_MISSING)
            if not _strict_eq(ov, pv):
                diffs.append(
                    f"[{ctx}] JSON invariant field {inv_key!r} mismatch: "
                    f"official={ov!r}, proxy={pv!r}"
                )

    off_r = official.get("reasoning")
    prx_r = proxy.get("reasoning")
    if isinstance(off_r, OrderedObject) and isinstance(prx_r, OrderedObject):
        if off_r.has("effort") and not _strict_eq(off_r.get("effort"), prx_r.get("effort", SENTINEL_MISSING)):
            diffs.append(
                f"[{ctx}] JSON reasoning.effort mismatch: "
                f"official={off_r.get('effort')!r}, proxy={prx_r.get('effort', SENTINEL_MISSING)!r}"
            )

    off_t = official.get("text")
    prx_t = proxy.get("text")
    if isinstance(off_t, OrderedObject) and isinstance(prx_t, OrderedObject):
        if off_t.has("verbosity") and not _strict_eq(
            off_t.get("verbosity"), prx_t.get("verbosity", SENTINEL_MISSING)
        ):
            diffs.append(
                f"[{ctx}] JSON text.verbosity mismatch: "
                f"official={off_t.get('verbosity')!r}, proxy={prx_t.get('verbosity', SENTINEL_MISSING)!r}"
            )
        off_f = off_t.get("format")
        prx_f = prx_t.get("format")
        if isinstance(off_f, OrderedObject) and isinstance(prx_f, OrderedObject):
            for fk in ("type", "strict", "name"):
                if off_f.has(fk) and not _strict_eq(off_f.get(fk), prx_f.get(fk, SENTINEL_MISSING)):
                    diffs.append(
                        f"[{ctx}] JSON text.format.{fk} mismatch: "
                        f"official={off_f.get(fk)!r}, proxy={prx_f.get(fk, SENTINEL_MISSING)!r}"
                    )

    off_in = official.get("input")
    prx_in = proxy.get("input")
    if isinstance(off_in, list) and isinstance(prx_in, list):
        for idx, (oi, pi) in enumerate(zip(off_in, prx_in)):
            if not (isinstance(oi, OrderedObject) and isinstance(pi, OrderedObject)):
                continue
            for ik in ("role", "type", "phase"):
                if oi.has(ik) and not _strict_eq(oi.get(ik), pi.get(ik, SENTINEL_MISSING)):
                    diffs.append(
                        f"[{ctx}] JSON input[{idx}].{ik} mismatch: "
                        f"official={oi.get(ik)!r}, proxy={pi.get(ik, SENTINEL_MISSING)!r}"
                    )
            oc = oi.get("content")
            pc = pi.get("content")
            if isinstance(oc, list) and isinstance(pc, list):
                for j, (op, pp) in enumerate(zip(oc, pc)):
                    if not (isinstance(op, OrderedObject) and isinstance(pp, OrderedObject)):
                        continue
                    if op.has("type") and not _strict_eq(op.get("type"), pp.get("type", SENTINEL_MISSING)):
                        diffs.append(
                            f"[{ctx}] JSON input[{idx}].content[{j}].type mismatch: "
                            f"official={op.get('type')!r}, proxy={pp.get('type', SENTINEL_MISSING)!r}"
                        )
                    obp = op.get("prompt_cache_breakpoint")
                    pbp = pp.get("prompt_cache_breakpoint")
                    if isinstance(obp, OrderedObject) and isinstance(pbp, OrderedObject):
                        if not _strict_eq(obp.get("mode"), pbp.get("mode", SENTINEL_MISSING)):
                            diffs.append(
                                f"[{ctx}] JSON input[{idx}].content[{j}].prompt_cache_breakpoint.mode mismatch: "
                                f"official={obp.get('mode')!r}, proxy={pbp.get('mode', SENTINEL_MISSING)!r}"
                            )


def _b64url_decode(segment: str) -> bytes:
    pad = "=" * ((4 - len(segment) % 4) % 4)
    return base64.urlsafe_b64decode(segment + pad)


def _norm_hex_u16(val: Any) -> str:
    if isinstance(val, bool):
        raise ValueError(f"boolean is not a valid hex u16: {val!r}")
    if isinstance(val, int):
        if not (0 <= val <= 0xFFFF):
            raise ValueError(f"u16 out of range: {val}")
        return f"0x{val:04x}"
    if isinstance(val, str):
        parsed = int(val.strip(), 16)
        if not (0 <= parsed <= 0xFFFF):
            raise ValueError(f"u16 out of range: {val!r}")
        return f"0x{parsed:04x}"
    raise ValueError(f"invalid hex u16 type: {type(val).__name__}")


def _norm_hex_list(ctx: str, field: str, values: Any, diffs: List[str]) -> Optional[List[str]]:
    if not isinstance(values, list):
        diffs.append(f"[{ctx}] TLS {field} must be a list, got {type(values).__name__}")
        return None
    out: List[str] = []
    for idx, v in enumerate(values):
        try:
            out.append(_norm_hex_u16(v))
        except ValueError as exc:
            diffs.append(f"[{ctx}] TLS {field}[{idx}] invalid hex: {exc}")
            return None
    return out


def _compare_ordered_key_trees(
    ctx: str,
    off_paths: List[Tuple[str, List[str]]],
    prx_paths: List[Tuple[str, List[str]]],
    diffs: List[str],
) -> None:
    if off_paths == prx_paths:
        return
    max_len = max(len(off_paths), len(prx_paths))
    for i in range(max_len):
        a = off_paths[i] if i < len(off_paths) else None
        b = prx_paths[i] if i < len(prx_paths) else None
        if a != b:
            diffs.append(
                f"[{ctx}] ordered JSON key tree mismatch #{i}:\n"
                f"  official: {a!r}\n"
                f"  proxy   : {b!r}"
            )


def _compare_tls_record(
    ctx: str,
    official: dict[str, Any],
    proxy: dict[str, Any],
    strict_len: bool,
    diffs: List[str],
) -> None:
    if "raw_len" in official or "raw_len" in proxy:
        off_len = official.get("raw_len")
        prx_len = proxy.get("raw_len")
        off_sni = official.get("sni") or official.get("target_sample")
        prx_sni = proxy.get("sni") or proxy.get("target_sample")
        if (
            off_len is None
            or prx_len is None
            or isinstance(off_len, bool)
            or isinstance(prx_len, bool)
            or not isinstance(off_len, int)
            or not isinstance(prx_len, int)
        ):
            diffs.append(f"[{ctx}] TLS raw_len missing or non-int (official={off_len!r}, proxy={prx_len!r})")
        elif strict_len or not off_sni or not prx_sni or off_sni == prx_sni:
            if off_len != prx_len:
                diffs.append(
                    f"[{ctx}] TLS raw_len mismatch: official={off_len}B, proxy={prx_len}B"
                )
        else:
            off_norm = off_len - len(str(off_sni).encode("utf-8"))
            prx_norm = prx_len - len(str(prx_sni).encode("utf-8"))
            if off_norm != prx_norm:
                diffs.append(
                    f"[{ctx}] TLS SNI-normalized raw_len mismatch: "
                    f"official={off_len}B (sni={off_sni}, base={off_norm}B), "
                    f"proxy={prx_len}B (sni={prx_sni}, base={prx_norm}B)"
                )

    for ver_field in ("record_version", "client_hello_version"):
        if ver_field in official or ver_field in proxy:
            try:
                ov = _norm_hex_u16(official[ver_field]) if ver_field in official else None
                pv = _norm_hex_u16(proxy[ver_field]) if ver_field in proxy else None
            except ValueError as exc:
                diffs.append(f"[{ctx}] TLS {ver_field} invalid hex: {exc}")
                continue
            if not _strict_eq(ov, pv):
                diffs.append(f"[{ctx}] TLS {ver_field} mismatch: official={ov}, proxy={pv}")

    for scalar_field in ("session_id_len", "alpn", "ja4"):
        if scalar_field in official or scalar_field in proxy:
            if not _strict_eq(official.get(scalar_field), proxy.get(scalar_field)):
                diffs.append(
                    f"[{ctx}] TLS {scalar_field} mismatch: "
                    f"official={official.get(scalar_field)!r}, proxy={proxy.get(scalar_field)!r}"
                )

    prx_exts: Optional[List[str]] = None
    off_exts: Optional[List[str]] = None
    for hex_list_field in (
        "supported_versions",
        "ciphers_hex",
        "extensions_hex",
        "supported_groups_hex",
        "key_share_groups_hex",
        "signature_algorithms_hex",
    ):
        if hex_list_field in official or hex_list_field in proxy:
            ol = _norm_hex_list(f"{ctx}/official", hex_list_field, official.get(hex_list_field), diffs)
            pl = _norm_hex_list(f"{ctx}/proxy", hex_list_field, proxy.get(hex_list_field), diffs)
            if hex_list_field == "extensions_hex":
                off_exts, prx_exts = ol, pl
            if ol is not None and pl is not None and ol != pl:
                diffs.append(
                    f"[{ctx}] TLS {hex_list_field} mismatch (unsorted order enforced):\n"
                    f"  official: {ol}\n"
                    f"  proxy   : {pl}"
                )

    if prx_exts is not None and off_exts is not None:
        if "0x0029" in prx_exts and "0x0029" not in off_exts:
            diffs.append(f"[{ctx}] TLS proxy unexpectedly emitted 0x0029 (pre_shared_key) extension")


def _extract_dpop_info(
    ctx: str, record: dict[str, Any], headers: List[Tuple[str, str]], diffs: List[str]
) -> Optional[dict[str, Any]]:
    hdr_dpop: Optional[str] = None
    for k, v in headers:
        if k == "DPoP":
            hdr_dpop = v
            break
    raw_jwt: Optional[str] = None
    if hdr_dpop is not None and len(hdr_dpop.split(".")) == 3:
        raw_jwt = hdr_dpop
    elif isinstance(record.get("dpop_jwt"), str):
        raw_jwt = record["dpop_jwt"]

    if raw_jwt is not None:
        parts = raw_jwt.split(".")
        if len(parts) != 3:
            diffs.append(f"[{ctx}] malformed DPoP JWT (expected 3 segments, got {len(parts)})")
            return None
        try:
            hdr_str = _b64url_decode(parts[0]).decode("utf-8")
            pld_str = _b64url_decode(parts[1]).decode("utf-8")
            sig_bytes = _b64url_decode(parts[2])
        except Exception as exc:
            diffs.append(f"[{ctx}] failed to decode DPoP JWT: {exc}")
            return None
        try:
            hdr_obj = parse_ordered_json(hdr_str)
            pld_obj = parse_ordered_json(pld_str)
        except ValueError as exc:
            diffs.append(f"[{ctx}] invalid DPoP JSON: {exc}")
            return None
        jwk_obj = hdr_obj.get("jwk") if isinstance(hdr_obj, OrderedObject) else None
        return {
            "length": len(raw_jwt),
            "sig_len": len(sig_bytes),
            "header_paths": extract_ordered_key_paths(hdr_obj),
            "payload_paths": extract_ordered_key_paths(pld_obj),
            "jti": pld_obj.get("jti") if isinstance(pld_obj, OrderedObject) else None,
            "htm": pld_obj.get("htm") if isinstance(pld_obj, OrderedObject) else None,
            "htu": pld_obj.get("htu") if isinstance(pld_obj, OrderedObject) else None,
            "typ": hdr_obj.get("typ") if isinstance(hdr_obj, OrderedObject) else None,
            "alg": hdr_obj.get("alg") if isinstance(hdr_obj, OrderedObject) else None,
            "jwk_crv": jwk_obj.get("crv") if isinstance(jwk_obj, OrderedObject) else None,
            "jwk_kty": jwk_obj.get("kty") if isinstance(jwk_obj, OrderedObject) else None,
        }

    # Structured desensitized `dpop` object (coexists cleanly with `["DPoP", "<REDACTED>"]` header!)
    if "dpop" in record and record["dpop"] is not None:
        d = record["dpop"]
        if not isinstance(d, dict):
            diffs.append(f"[{ctx}] desensitized dpop field must be an object")
            return None
        hdr_raw = d.get("header_json")
        pld_raw = d.get("payload_json")
        try:
            hdr_obj = parse_ordered_json(hdr_raw) if isinstance(hdr_raw, str) else None
            pld_obj = parse_ordered_json(pld_raw) if isinstance(pld_raw, str) else None
        except ValueError as exc:
            diffs.append(f"[{ctx}] invalid desensitized DPoP JSON: {exc}")
            return None

        if hdr_obj is not None:
            header_paths: Optional[List[Tuple[str, List[str]]]] = extract_ordered_key_paths(hdr_obj)
        elif "header_paths" in d:
            header_paths = _normalize_key_tree(ctx, "dpop.header_paths", d["header_paths"], diffs)
        else:
            header_paths = None

        if pld_obj is not None:
            payload_paths: Optional[List[Tuple[str, List[str]]]] = extract_ordered_key_paths(pld_obj)
        elif "payload_paths" in d:
            payload_paths = _normalize_key_tree(ctx, "dpop.payload_paths", d["payload_paths"], diffs)
        else:
            payload_paths = None

        if not header_paths or not payload_paths:
            diffs.append(f"[{ctx}] desensitized dpop missing required header_paths/payload_paths")
            return None

        jwk_obj = hdr_obj.get("jwk") if isinstance(hdr_obj, OrderedObject) else None
        jti_val = d["jti"] if "jti" in d else (pld_obj.get("jti") if isinstance(pld_obj, OrderedObject) else None)
        htm_val = d["htm"] if "htm" in d else (pld_obj.get("htm") if isinstance(pld_obj, OrderedObject) else None)
        htu_val = d["htu"] if "htu" in d else (pld_obj.get("htu") if isinstance(pld_obj, OrderedObject) else None)
        typ_val = hdr_obj.get("typ") if isinstance(hdr_obj, OrderedObject) else d.get("typ")
        alg_val = hdr_obj.get("alg") if isinstance(hdr_obj, OrderedObject) else d.get("alg")
        jwk_crv = jwk_obj.get("crv") if isinstance(jwk_obj, OrderedObject) else d.get("jwk_crv")
        jwk_kty = jwk_obj.get("kty") if isinstance(jwk_obj, OrderedObject) else d.get("jwk_kty")
        return {
            "length": d.get("length"),
            "sig_len": d.get("sig_len"),
            "header_paths": header_paths,
            "payload_paths": payload_paths,
            "jti": jti_val,
            "htm": htm_val,
            "htu": htu_val,
            "typ": typ_val,
            "alg": alg_val,
            "jwk_crv": jwk_crv,
            "jwk_kty": jwk_kty,
        }

    # If a `DPoP` header was present with non-3-segment value and NO structured `dpop` fallback exists, fail!
    if hdr_dpop is not None:
        diffs.append(
            f"[{ctx}] malformed DPoP header value (not 3-segment JWT and no structured `dpop` object provided)"
        )
    return None


def _parse_header_list(
    ctx: str, record: dict[str, Any], diffs: List[str]
) -> Tuple[List[Tuple[str, str]], List[str]]:
    raw_hdrs = record.get("headers")
    hdrs: List[Tuple[str, str]] = []
    if raw_hdrs is not None:
        if not isinstance(raw_hdrs, list):
            diffs.append(f"[{ctx}] headers must be a list, got {type(raw_hdrs).__name__}")
            return [], []
        for idx, pair in enumerate(raw_hdrs):
            if not isinstance(pair, (list, tuple)) or len(pair) != 2:
                diffs.append(f"[{ctx}] headers[{idx}] must be a [name, value] pair")
                return [], []
            hdrs.append((str(pair[0]), str(pair[1])))
        return hdrs, [k for k, _ in hdrs]

    raw_names = record.get("header_names")
    if raw_names is not None:
        if not isinstance(raw_names, list):
            diffs.append(f"[{ctx}] header_names must be a list, got {type(raw_names).__name__}")
            return [], []
        return [], [str(n) for n in raw_names]
    return [], []


def _compare_http_record(
    ctx: str,
    official: dict[str, Any],
    proxy: dict[str, Any],
    strict_len: bool,
    ignore_host: bool,
    diffs: List[str],
) -> None:
    for field in ("method", "path"):
        if not _strict_eq(official.get(field), proxy.get(field)):
            diffs.append(
                f"[{ctx}] HTTP {field} mismatch: official={official.get(field)!r}, proxy={proxy.get(field)!r}"
            )
    if not _strict_eq(official.get("http_version", "HTTP/1.1"), proxy.get("http_version", "HTTP/1.1")):
        diffs.append(
            f"[{ctx}] HTTP version mismatch: "
            f"official={official.get('http_version', 'HTTP/1.1')!r}, "
            f"proxy={proxy.get('http_version', 'HTTP/1.1')!r}"
        )
    if not ignore_host and not _strict_eq(official.get("host"), proxy.get("host")):
        diffs.append(
            f"[{ctx}] HTTP host mismatch: official={official.get('host')!r}, proxy={proxy.get('host')!r}"
        )

    off_hdrs, off_names = _parse_header_list(f"{ctx}/official", official, diffs)
    prx_hdrs, prx_names = _parse_header_list(f"{ctx}/proxy", proxy, diffs)

    if off_names != prx_names:
        diffs.append(
            f"[{ctx}] HTTP header order/casing mismatch:\n"
            f"  official: {off_names}\n"
            f"  proxy   : {prx_names}"
        )

    if any(n.lower() == "cookie" for n in prx_names) and not any(
        n.lower() == "cookie" for n in off_names
    ):
        diffs.append(f"[{ctx}] HTTP proxy emitted forbidden Cookie header")

    off_map = dict(off_hdrs)
    prx_map = dict(prx_hdrs)
    for name in INVARIANT_HEADER_NAMES:
        if name in off_map and name in prx_map and off_map[name] != prx_map[name]:
            diffs.append(
                f"[{ctx}] HTTP invariant header {name!r} value mismatch:\n"
                f"  official: {off_map[name]!r}\n"
                f"  proxy   : {prx_map[name]!r}"
            )

    if "x-kilocode-machineid" in prx_map:
        mid = prx_map["x-kilocode-machineid"]
        if not UUID_V4_RE.match(mid):
            diffs.append(f"[{ctx}] proxy x-kilocode-machineid is not lowercase UUIDv4: {mid!r}")

    sess_hdrs = [
        prx_map[h]
        for h in ("x-kilocode-taskid", "x-session-affinity", "x-session-id")
        if h in prx_map
    ]
    for s_val in sess_hdrs:
        if not KILO_SESSION_ID_RE.match(s_val):
            diffs.append(
                f"[{ctx}] proxy session header does not match ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$: {s_val!r}"
            )
    if len(sess_hdrs) >= 2 and len(set(sess_hdrs)) != 1:
        diffs.append(
            f"[{ctx}] proxy session headers (taskid/affinity/session-id) diverge: {sess_hdrs!r}"
        )

    parent_hdrs = [
        prx_map[h]
        for h in ("x-kilocode-parent-taskid", "x-parent-session-id")
        if h in prx_map
    ]
    for p_val in parent_hdrs:
        if not KILO_SESSION_ID_RE.match(p_val):
            diffs.append(
                f"[{ctx}] proxy parent session header does not match ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$: {p_val!r}"
            )
    if len(parent_hdrs) == 2 and parent_hdrs[0] != parent_hdrs[1]:
        diffs.append(
            f"[{ctx}] proxy x-kilocode-parent-taskid and x-parent-session-id diverge: {parent_hdrs!r}"
        )

    # DPoP JWT deep comparison
    off_dpop = _extract_dpop_info(f"{ctx}/official-dpop", official, off_hdrs, diffs)
    prx_dpop = _extract_dpop_info(f"{ctx}/proxy-dpop", proxy, prx_hdrs, diffs)
    if (off_dpop is None) != (prx_dpop is None):
        diffs.append(
            f"[{ctx}] DPoP presence mismatch: official={'present' if off_dpop else 'absent'}, "
            f"proxy={'present' if prx_dpop else 'absent'}"
        )
    elif off_dpop is not None and prx_dpop is not None:
        if off_dpop["header_paths"] != prx_dpop["header_paths"]:
            diffs.append(
                f"[{ctx}] DPoP header/jwk ordered key tree mismatch:\n"
                f"  official: {off_dpop['header_paths']!r}\n"
                f"  proxy   : {prx_dpop['header_paths']!r}"
            )
        if off_dpop["payload_paths"] != prx_dpop["payload_paths"]:
            diffs.append(
                f"[{ctx}] DPoP payload ordered key tree mismatch:\n"
                f"  official: {off_dpop['payload_paths']!r}\n"
                f"  proxy   : {prx_dpop['payload_paths']!r}"
            )
        for claim in ("typ", "alg", "htm", "jwk_crv", "jwk_kty"):
            if not _strict_eq(off_dpop.get(claim), prx_dpop.get(claim)):
                diffs.append(
                    f"[{ctx}] DPoP {claim} mismatch: official={off_dpop.get(claim)!r}, proxy={prx_dpop.get(claim)!r}"
                )
        if not _strict_eq(prx_dpop.get("jwk_crv"), "P-256"):
            diffs.append(f"[{ctx}] proxy DPoP jwk.crv must be 'P-256', got {prx_dpop.get('jwk_crv')!r}")
        if not _strict_eq(prx_dpop.get("jwk_kty"), "EC"):
            diffs.append(f"[{ctx}] proxy DPoP jwk.kty must be 'EC', got {prx_dpop.get('jwk_kty')!r}")
        if not ignore_host and not _strict_eq(off_dpop.get("htu"), prx_dpop.get("htu")):
            diffs.append(
                f"[{ctx}] DPoP htu mismatch: official={off_dpop.get('htu')!r}, proxy={prx_dpop.get('htu')!r}"
            )
        if not _strict_eq(prx_dpop.get("sig_len"), 64):
            diffs.append(
                f"[{ctx}] DPoP ES256 signature length must be 64B (P1363), got {prx_dpop.get('sig_len')!r}"
            )
        jti = prx_dpop.get("jti")
        if not isinstance(jti, str) or not UUID_V4_RE.match(jti):
            diffs.append(f"[{ctx}] proxy DPoP jti must be a lowercase UUIDv4 string, got {jti!r}")
        if (
            off_dpop.get("length") is not None
            and prx_dpop.get("length") is not None
            and (not ignore_host or strict_len)
            and not _strict_eq(off_dpop["length"], prx_dpop["length"])
        ):
            diffs.append(
                f"[{ctx}] DPoP JWT exact byte length mismatch: "
                f"official={off_dpop['length']}B, proxy={prx_dpop['length']}B"
            )

    # Form body exact parameter order, raw percent-encoded invariant values & byte length
    if "body_form" in official or "body_form" in proxy:
        off_form = official.get("body_form")
        prx_form = proxy.get("body_form")
        if not isinstance(off_form, str) or not isinstance(prx_form, str):
            diffs.append(f"[{ctx}] body_form missing or non-string on one side")
        else:
            off_pairs = [
                tuple(seg.split("=", 1)) if "=" in seg else (seg, "")
                for seg in off_form.split("&")
                if seg
            ]
            prx_pairs = [
                tuple(seg.split("=", 1)) if "=" in seg else (seg, "")
                for seg in prx_form.split("&")
                if seg
            ]
            off_keys = [k for k, _ in off_pairs]
            prx_keys = [k for k, _ in prx_pairs]
            if off_keys != prx_keys:
                diffs.append(
                    f"[{ctx}] form parameter key order mismatch:\n"
                    f"  official: {off_keys}\n"
                    f"  proxy   : {prx_keys}"
                )
            else:
                for (k, ov), (_, pv) in zip(off_pairs, prx_pairs):
                    if k in INVARIANT_FORM_KEYS and ov != pv:
                        diffs.append(
                            f"[{ctx}] form invariant param {k!r} raw wire value mismatch: "
                            f"official={ov!r}, proxy={pv!r}"
                        )
            if len(off_form.encode("utf-8")) != len(prx_form.encode("utf-8")):
                diffs.append(
                    f"[{ctx}] form body byte length mismatch: "
                    f"official={len(off_form.encode('utf-8'))}B, proxy={len(prx_form.encode('utf-8'))}B"
                )

    # JSON body lexical ordered key + node-type skeleton + protocol invariants
    has_off_json = "body_json" in official
    has_prx_json = "body_json" in proxy
    has_off_tree = "body_json_key_tree" in official
    has_prx_tree = "body_json_key_tree" in proxy
    if has_off_json and has_prx_json:
        off_raw = official.get("body_json")
        prx_raw = proxy.get("body_json")
        if not isinstance(off_raw, str) or not isinstance(prx_raw, str):
            diffs.append(f"[{ctx}] body_json must be a string on both sides")
        else:
            try:
                off_node = parse_ordered_json(off_raw)
            except ValueError as exc:
                diffs.append(f"[{ctx}] official body_json parse error: {exc}")
                return
            try:
                prx_node = parse_ordered_json(prx_raw)
            except ValueError as exc:
                diffs.append(f"[{ctx}] proxy body_json parse error: {exc}")
                return
            _compare_ordered_nodes(ctx, off_node, prx_node, "$", diffs)
            _compare_protocol_json_invariants(ctx, off_node, prx_node, diffs)
    elif has_off_json or has_prx_json or has_off_tree or has_prx_tree:
        off_tree: Optional[List[Tuple[str, List[str]]]] = None
        prx_tree: Optional[List[Tuple[str, List[str]]]] = None
        try:
            if has_off_json:
                if isinstance(official.get("body_json"), str):
                    off_tree = extract_ordered_key_paths(parse_ordered_json(official["body_json"]))
                else:
                    diffs.append(f"[{ctx}] official body_json must be a string")
                    return
            elif has_off_tree:
                off_tree = _normalize_key_tree(
                    f"{ctx}/official", "body_json_key_tree", official.get("body_json_key_tree"), diffs
                )
            if has_prx_json:
                if isinstance(proxy.get("body_json"), str):
                    prx_tree = extract_ordered_key_paths(parse_ordered_json(proxy["body_json"]))
                else:
                    diffs.append(f"[{ctx}] proxy body_json must be a string")
                    return
            elif has_prx_tree:
                prx_tree = _normalize_key_tree(
                    f"{ctx}/proxy", "body_json_key_tree", proxy.get("body_json_key_tree"), diffs
                )
        except ValueError as exc:
            diffs.append(f"[{ctx}] JSON parse error: {exc}")
            return
        if off_tree is None or prx_tree is None:
            if off_tree is None and not has_off_tree:
                diffs.append(f"[{ctx}] official JSON body / key tree missing")
            if prx_tree is None and not has_prx_tree:
                diffs.append(f"[{ctx}] proxy JSON body / key tree missing")
            return
        _compare_ordered_key_trees(ctx, off_tree, prx_tree, diffs)

    if strict_len and "content_length" in official and "content_length" in proxy:
        if not _strict_eq(official["content_length"], proxy["content_length"]):
            diffs.append(
                f"[{ctx}] content_length mismatch: "
                f"official={official['content_length']!r}B, proxy={proxy['content_length']!r}B"
            )


def _record_key(rec: dict[str, Any], counters: dict[str, int]) -> str:
    kind = rec.get("kind", "unknown")
    label = rec.get("label")
    if label:
        base = f"{kind}:{label}"
    elif kind == "tls":
        base = f"tls:{rec.get('sni') or rec.get('target_sample') or 'default'}"
    elif kind == "http":
        base = f"http:{rec.get('method', '')}:{rec.get('path', '')}"
    else:
        base = f"{kind}:record"
    idx = counters.get(base, 0)
    counters[base] = idx + 1
    return f"{base}#{idx}"


def compare_records(
    official_records: Sequence[dict[str, Any]],
    proxy_records: Sequence[dict[str, Any]],
    *,
    strict_len: bool = False,
    ignore_host: bool = False,
) -> List[str]:
    if not official_records and not proxy_records:
        return ["empty capture: 0 records to compare (refusing vacuous pass)"]

    diffs: List[str] = []
    off_counters: dict[str, int] = {}
    prx_counters: dict[str, int] = {}
    off_map = {_record_key(r, off_counters): r for r in official_records}
    prx_map = {_record_key(r, prx_counters): r for r in proxy_records}

    for key in off_map:
        if key not in prx_map:
            diffs.append(f"[{key}] present in official capture but missing in proxy capture")
    for key in prx_map:
        if key not in off_map:
            diffs.append(f"[{key}] unexpected extra record in proxy capture")

    for key, off_rec in off_map.items():
        if key not in prx_map:
            continue
        prx_rec = prx_map[key]
        kind = off_rec.get("kind")
        if kind != prx_rec.get("kind"):
            diffs.append(f"[{key}] kind mismatch: official={kind!r}, proxy={prx_rec.get('kind')!r}")
            continue
        if kind == "tls":
            _compare_tls_record(key, off_rec, prx_rec, strict_len, diffs)
        elif kind == "http":
            _compare_http_record(key, off_rec, prx_rec, strict_len, ignore_host, diffs)
        else:
            diffs.append(f"[{key}] unsupported record kind: {kind!r}")
    return diffs


def load_jsonl(path: Path) -> List[dict[str, Any]]:
    records: List[dict[str, Any]] = []
    for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        obj = json.loads(stripped)
        if not isinstance(obj, dict):
            raise ValueError(f"{path}:{lineno}: expected JSON object")
        records.append(obj)
    return records


def _make_fake_dpop_jwt(header_json: str, payload_json: str, sig_len: int = 64) -> str:
    h = base64.urlsafe_b64encode(header_json.encode("utf-8")).decode("ascii").rstrip("=")
    p = base64.urlsafe_b64encode(payload_json.encode("utf-8")).decode("ascii").rstrip("=")
    s = base64.urlsafe_b64encode(b"\x11" * sig_len).decode("ascii").rstrip("=")
    return f"{h}.{p}.{s}"


def run_self_test() -> int:
    valid_uuid = "11111111-2222-4333-8444-555555555555"
    valid_sid = "ses_d67716a1bffe3tcS76VfKuFene"
    x_b64 = "A" * 43
    y_b64 = "B" * 43
    dpop_hdr_ok = (
        f'{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"crv":"P-256","kty":"EC","x":"{x_b64}","y":"{y_b64}"}}}}'
    )
    dpop_pld_ok = (
        f'{{"htu":"https://uts.kiloapps.io/token","htm":"POST","iat":1797854335,"jti":"{valid_uuid}"}}'
    )
    dpop_ok = _make_fake_dpop_jwt(dpop_hdr_ok, dpop_pld_ok)
    assert len(dpop_ok) == 460, f"expected 460B DPoP, got {len(dpop_ok)}"

    base_tls = {
        "kind": "tls",
        "label": "uts",
        "sni": "uts.kiloapps.io",
        "raw_len": 1506,
        "record_version": "0x0301",
        "client_hello_version": "0x0303",
        "session_id_len": 32,
        "alpn": ["http/1.1"],
        "supported_versions": ["0x0304", "0x0303"],
        "ciphers_hex": ["0x1301", "0x1302", "0x1303"],
        "extensions_hex": ["0x0000", "0x0017", "0x0033", "0x002b"],
        "supported_groups_hex": ["0x11ec", "0x001d", "0x0017", "0x0018"],
        "key_share_groups_hex": ["0x11ec", "0x001d"],
        "signature_algorithms_hex": ["0x0403", "0x0804"],
        "ja4": "t13d1713h1_5b57614c22b0_7f527383e249",
    }
    base_token = {
        "kind": "http",
        "label": "uts_token",
        "method": "POST",
        "host": "uts.kiloapps.io",
        "path": "/token",
        "headers": [
            ["DPoP", dpop_ok],
            ["Content-Type", "application/x-www-form-urlencoded;charset=UTF-8"],
            ["Connection", "keep-alive"],
            ["User-Agent", "kilo/7.9.0"],
            ["Accept", "*/*"],
            ["Host", "uts.kiloapps.io"],
            ["Accept-Encoding", "gzip, deflate, br, zstd"],
            ["Content-Length", "211"],
        ],
        "body_form": "grant_type=urn%3Aietf&device_code=abc&scope=s&resource=r&client_id=kilo-cli",
    }
    base_resp = {
        "kind": "http",
        "label": "responses_reasoning",
        "method": "POST",
        "host": "ai-gateway.kilo.ai",
        "path": "/api/v1/responses",
        "headers": [
            ["Authorization", "Bearer REDACTED"],
            ["Content-Type", "application/json"],
            ["User-Agent", "Kilo-Code/7.9.0 ai-sdk/provider-utils/4.0.40 runtime/bun/1.4.4"],
            ["X-KILOCODE-EDITORNAME", "Kilo CLI 7.9.0"],
            ["X-KILOCODE-FEATURE", "cli"],
            ["http-referer", "https://kilocode.ai"],
            ["x-kilocode-machineid", valid_uuid],
            ["x-kilocode-mode", "code"],
            ["x-kilocode-taskid", valid_sid],
            ["x-session-affinity", valid_sid],
            ["x-session-id", valid_sid],
            ["x-title", "Kilo Code"],
            ["Connection", "keep-alive"],
            ["Accept", "*/*"],
            ["Host", "ai-gateway.kilo.ai"],
            ["Accept-Encoding", "gzip, deflate, br, zstd"],
            ["Content-Length", "123"],
        ],
        "body_json": (
            '{"model":"openai/gpt-6.3-astra","input":[{"role":"user","content":"hi"}],'
            '"max_output_tokens":32000,"text":{"format":{"type":"json_schema","strict":true,'
            '"name":"res","schema":{"type":"object"}},"verbosity":"low"},"store":false,'
            '"include":["reasoning.encrypted_content"],"reasoning":{"effort":"high"},'
            '"tools":[],"tool_choice":"auto","stream":true}'
        ),
    }

    # 1. Identical baseline must pass
    diffs = compare_records([base_tls, base_token, base_resp], [base_tls, base_token, base_resp])
    assert diffs == [], f"self-test #1 failed: {diffs}"

    # 1b. Desensitized `["DPoP", "<REDACTED>"]` + `dpop` object (including JSON list-of-lists header_paths)
    #     compared against raw JWT must PASS cleanly!
    desens_redacted = dict(base_token)
    desens_redacted["headers"] = [
        (["DPoP", "<REDACTED>"] if k == "DPoP" else [k, v]) for k, v in base_token["headers"]
    ]
    desens_redacted["dpop"] = {
        "header_paths": [["$", ["typ", "alg", "jwk"]], ["$.jwk", ["crv", "kty", "x", "y"]]],
        "payload_paths": [["$", ["htu", "htm", "iat", "jti"]]],
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk_crv": "P-256",
        "jwk_kty": "EC",
        "htm": "POST",
        "htu": "https://uts.kiloapps.io/token",
        "jti": valid_uuid,
        "length": 460,
        "sig_len": 64,
    }
    diffs_desens = compare_records([base_token], [desens_redacted])
    assert diffs_desens == [], f"self-test #1b failed: {diffs_desens}"

    # 2. Empty captures must fail
    assert compare_records([], []), "self-test #2 must reject 0-record empty capture"

    # 3. Swapped top-level JSON key must fail
    bad_top = dict(base_resp)
    bad_top["body_json"] = (
        '{"model":"openai/gpt-6.3-astra","input":[{"role":"user","content":"hi"}],'
        '"max_output_tokens":32000,"store":false,"text":{"format":{"type":"json_schema","strict":true,'
        '"name":"res","schema":{"type":"object"}},"verbosity":"low"},'
        '"include":["reasoning.encrypted_content"],"reasoning":{"effort":"high"},'
        '"tools":[],"tool_choice":"auto","stream":true}'
    )
    assert compare_records([base_resp], [bad_top]), "self-test #3 must catch swapped top-level key"

    # 4. Swapped nested JSON key must fail
    bad_nested = dict(base_resp)
    bad_nested["body_json"] = (
        '{"model":"openai/gpt-6.3-astra","input":[{"role":"user","content":"hi"}],'
        '"max_output_tokens":32000,"text":{"verbosity":"low","format":{"type":"json_schema","strict":true,'
        '"name":"res","schema":{"type":"object"}}},"store":false,'
        '"include":["reasoning.encrypted_content"],"reasoning":{"effort":"high"},'
        '"tools":[],"tool_choice":"auto","stream":true}'
    )
    assert compare_records([base_resp], [bad_nested]), "self-test #4 must catch swapped nested key"

    # 5. `store: null` & `content: []` vs `"hi"` must fail
    bad_null = dict(base_resp)
    bad_null["body_json"] = base_resp["body_json"].replace('"store":false', '"store":null')
    assert compare_records([base_resp], [bad_null]), "self-test #5a must catch store: null"
    bad_shape = dict(base_resp)
    bad_shape["body_json"] = base_resp["body_json"].replace('"content":"hi"', '"content":[]')
    assert compare_records([base_resp], [bad_shape]), "self-test #5b must catch string vs empty array"

    # 6. Duplicate JSON key & malformed `body_json_key_tree: [123]` (no crash!)
    bad_dup = dict(base_resp)
    bad_dup["body_json"] = '{"model":"a","model":"b"}'
    assert compare_records([base_resp], [bad_dup]), "self-test #6a must catch duplicate JSON key"
    bad_tree = dict(base_resp)
    bad_tree.pop("body_json")
    bad_tree["body_json_key_tree"] = [123]
    assert compare_records([base_resp], [bad_tree]), "self-test #6b must fail cleanly on malformed key_tree"

    # 7. Header casing flip & `x-kilocode-mode` value mismatch must fail
    bad_hdr = dict(base_resp)
    bad_hdr["headers"] = [
        (["X-Title", v] if k == "x-title" else [k, v]) for k, v in base_resp["headers"]
    ]
    assert compare_records([base_resp], [bad_hdr]), "self-test #7a must catch header casing flip"
    bad_mode = dict(base_resp)
    bad_mode["headers"] = [
        ([k, "ask"] if k == "x-kilocode-mode" else [k, v]) for k, v in base_resp["headers"]
    ]
    assert compare_records([base_resp], [bad_mode]), "self-test #7b must catch x-kilocode-mode mismatch"

    # 8. Injected Cookie header must fail
    bad_cookie = dict(base_resp)
    bad_cookie["headers"] = list(base_resp["headers"]) + [["Cookie", "_vcrr=1"]]
    assert compare_records([base_resp], [bad_cookie]), "self-test #8 must catch injected Cookie"

    # 9. TLS ext swap, PSK 0x0029, null list, and bool-vs-int (`True` vs `1`)
    bad_tls_swap = dict(base_tls)
    bad_tls_swap["extensions_hex"] = ["0x0000", "0x0033", "0x0017", "0x002b"]
    assert compare_records([base_tls], [bad_tls_swap]), "self-test #9a must catch swapped TLS ext"
    bad_tls_psk = dict(base_tls)
    bad_tls_psk["extensions_hex"] = list(base_tls["extensions_hex"]) + ["0x0029"]
    assert compare_records([base_tls], [bad_tls_psk]), "self-test #9b must catch PSK 0x0029"
    bad_tls_null = dict(base_tls)
    bad_tls_null["extensions_hex"] = None
    assert compare_records([base_tls], [bad_tls_null]), "self-test #9c must fail cleanly on null list"
    tls_one = dict(base_tls, session_id_len=1)
    tls_bool = dict(base_tls, session_id_len=True)
    assert compare_records([tls_one], [tls_bool]), "self-test #9d must catch bool True vs int 1"

    # 10. DPoP JWK swap, jwk.crv drift, jti: null under --ignore-host, length/jti mismatch, missing sig_len
    bad_dpop_hdr = (
        f'{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"kty":"EC","crv":"P-256","x":"{x_b64}","y":"{y_b64}"}}}}'
    )
    bad_dpop_tok = dict(base_token)
    bad_dpop_tok["headers"] = [
        (["DPoP", _make_fake_dpop_jwt(bad_dpop_hdr, dpop_pld_ok)] if k == "DPoP" else [k, v])
        for k, v in base_token["headers"]
    ]
    assert compare_records([base_token], [bad_dpop_tok]), "self-test #10a must catch DPoP JWK swap"

    bad_crv_hdr = (
        f'{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"crv":"P-384","kty":"OK","x":"{x_b64}","y":"{y_b64}"}}}}'
    )
    bad_crv_tok = dict(base_token)
    bad_crv_tok["headers"] = [
        (["DPoP", _make_fake_dpop_jwt(bad_crv_hdr, dpop_pld_ok)] if k == "DPoP" else [k, v])
        for k, v in base_token["headers"]
    ]
    assert compare_records([base_token], [bad_crv_tok]), "self-test #10b must catch DPoP jwk.crv/kty drift"

    null_jti_pld = '{"htu":"https://uts.kiloapps.io/token","htm":"POST","iat":1797854335,"jti":null}'
    bad_null_jti = dict(base_token)
    bad_null_jti["headers"] = [
        (["DPoP", _make_fake_dpop_jwt(dpop_hdr_ok, null_jti_pld)] if k == "DPoP" else [k, v])
        for k, v in base_token["headers"]
    ]
    assert compare_records([base_token], [bad_null_jti], ignore_host=True), (
        "self-test #10c must catch jti: null even with --ignore-host"
    )

    desens_no_sig = dict(desens_redacted)
    desens_no_sig["dpop"] = {k: v for k, v in desens_redacted["dpop"].items() if k != "sig_len"}
    assert compare_records([base_token], [desens_no_sig]), "self-test #10d must reject missing sig_len"

    # 11. Swapped form param order & lowercase percent-encoding `%3a` vs `%3A` drift
    bad_form = dict(base_token)
    bad_form["body_form"] = "device_code=abc&grant_type=urn%3Aietf&scope=s&resource=r&client_id=kilo-cli"
    assert compare_records([base_token], [bad_form]), "self-test #11a must catch swapped form params"
    bad_form_case = dict(base_token)
    bad_form_case["body_form"] = "grant_type=urn%3aietf&device_code=abc&scope=s&resource=r&client_id=kilo-cli"
    assert compare_records([base_token], [bad_form_case]), "self-test #11b must catch %3a vs %3A wire drift"

    # 12. Bad ses_* hex prefix & mismatched parent session headers
    bad_sid = dict(base_resp)
    bad_sid_val = "ses_D67716a1bffe3tcS76VfKuFene"
    bad_sid["headers"] = [
        ([k, bad_sid_val] if k in ("x-kilocode-taskid", "x-session-affinity", "x-session-id") else [k, v])
        for k, v in base_resp["headers"]
    ]
    assert compare_records([base_resp], [bad_sid]), "self-test #12a must catch non-hex ses_* prefix"

    bad_parent = dict(base_resp)
    bad_parent["headers"] = list(base_resp["headers"]) + [
        ["x-kilocode-parent-taskid", valid_sid],
        ["x-parent-session-id", "ses_0000000000003tcS76VfKuFene"],
    ]
    assert compare_records([bad_parent], [bad_parent]), "self-test #12b must catch diverging parent session headers"

    print("wire_diff.py self-test: PASS (13/13 positive + adversarial mutation suites verified)")
    return 0


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Byte/lexical side-by-side live wire capture diff tool"
    )
    parser.add_argument("official", nargs="?", type=Path, help="Official CLI capture JSONL")
    parser.add_argument("proxy", nargs="?", type=Path, help="Proxy capture JSONL")
    parser.add_argument(
        "--strict-len",
        action="store_true",
        help="Require exact raw_len and content_length even when host/SNI differs",
    )
    parser.add_argument(
        "--ignore-host",
        action="store_true",
        help="Ignore host/htu domain differences (useful for local staging proxies)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in positive and negative mutation self-tests",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    if args.official is None or args.proxy is None:
        parser.error("provide <official.jsonl> <proxy.jsonl> or --self-test")

    official_records = load_jsonl(args.official)
    proxy_records = load_jsonl(args.proxy)
    diffs = compare_records(
        official_records,
        proxy_records,
        strict_len=args.strict_len,
        ignore_host=args.ignore_host,
    )
    if diffs:
        print(f"WIRE DIFF FAILED ({len(diffs)} discrepancies):", file=sys.stderr)
        for idx, msg in enumerate(diffs, start=1):
            print(f"\n--- Diff #{idx} ---\n{msg}", file=sys.stderr)
        return 1

    print(
        f"WIRE DIFF PASSED: {len(official_records)} records matched byte/lexical contract 100%"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
