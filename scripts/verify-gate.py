#!/usr/bin/env python3
"""Anti-shortcut static lint + unified verification gate.

Enforces byte-level wire contract discipline and prevents test/architecture
shortcuts from landing in disguise providers (starting with `gw-kilo`):
  1. NO_SORTED_KEY_ASSERTIONS: bans `.sort*()` (including turbofish) inside
     `gw-kilo` tests and test items/modules (`#[cfg(test)]`, multiline
     `#[cfg(all(test, ...))]`, `#![cfg(test)]`, standalone `#[test]` /
     `#[tokio::test]`) using a stateful cross-line Rust lexer + token-level
     scope splitter.
  2. NO_BLACKLIST_REMOVE_PASSTHROUGH: bans `.remove()` / `.remove_entry()` /
     `.shift_remove()` / `.swap_remove()` / `.retain()` (including turbofish)
     in non-test `crates/gw-kilo/src/wire.rs` and requires typed
     `KiloResponsesRequest` outbound serialization in real non-comment code.
  3. NO_REQWEST_IN_GW_KILO: traverses the resolved `cargo metadata` graph to
     prove `gw-kilo` has zero direct or transitive normal `reqwest` deps.
  4. MANDATORY_GOLDEN_WIRE_COVERAGE: verifies shared `gw-core::wire_assert`,
     `crates/gw-kilo/tests/golden_wire.rs` (banning any `json ! (` macro), all
     6 golden fixture JSON files (duplicate-key rejected), and that every
     fixture is referenced by `golden_wire.rs`.
  5. REAL_FAIL_CLOSED_PROTOCOL_GUARD: verifies fail-closed `GuardBlocked`
     returns in `guard.rs`/`provider.rs` and `Resumption::disabled()` in
     non-comment non-test `tls.rs`.
  6. SITE_ISOLATION_SANITY: optional env-driven (`GW_FORBIDDEN_SITE_TOKENS`) check
     ensuring forbidden deployment tokens never leak into `gw-kilo`.

Modes:
  --lint-only        Static anti-shortcut lint + lint self-test (~1s)
  --self-test        Positive/negative tests proving lint catches all bypasses
  --fast             Pre-commit gate: lint + wire_diff --self-test + wire_assert + golden_wire
  --full             Full delivery gate (default): fast + clippy + Windows tests +
                     Linux x86_64 cross-check (fails if Linux toolchain missing
                     unless --allow-skip-linux is explicitly set)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

REPO_ROOT = Path(__file__).resolve().parent.parent

SORT_CALL_RE = re.compile(
    r"\.(?:sort|sort_unstable|sort_by|sort_by_key|sort_by_cached_key|sort_unstable_by|sort_unstable_by_key)\s*(?:::<[^>]*>)?\s*\("
)
MAP_REMOVE_RE = re.compile(
    r"\.(?:remove|remove_entry|shift_remove|swap_remove|retain)\s*(?:::<[^>]*>)?\s*\("
)
JSON_MACRO_RE = re.compile(r"\bjson\s*!\s*[\(\[\{]")
ATTR_CFG_PREFIX_RE = re.compile(r"^\s*cfg\s*\(")
ATTR_TEST_WORD_RE = re.compile(r"\btest\b")
ATTR_NOT_TEST_RE = re.compile(r"\bnot\s*\(\s*test\s*\)")
ATTR_FN_TEST_RE = re.compile(
    r"^\s*(?:[A-Za-z_][A-Za-z0-9_]*\s*::\s*)*test\s*(?:\(|$)"
)
CARGO_TEST_RESULT_RE = re.compile(
    r"test result:\s*ok\.\s*(\d+)\s+passed;\s*(\d+)\s+failed;"
)

REQUIRED_GOLDEN_FIXTURES = (
    "kilo_v790_tls_baseline.json",
    "kilo_v790_http_headers_baseline.json",
    "kilo_v790_responses_default_key_tree.json",
    "kilo_v790_responses_reasoning_tools_key_tree.json",
    "kilo_v790_responses_text_format_key_tree.json",
    "kilo_v790_responses_alias_key_tree.json",
)


def _strip_rust_lexical(text: str, *, mask_strings: bool) -> str:
    """Stateful cross-line Rust lexer preserving exact line numbers.

    Strips `//` line comments and nested `/* ... */` block comments.
    When `mask_strings=True`, replaces regular/byte/c/raw string literals and
    char/byte literals with spaces (keeping `\\n` line breaks) so braces, `//`,
    and `/*` inside literals can never confuse structural parsing.
    """
    out: List[str] = []
    i = 0
    n = len(text)
    block_comment_depth = 0

    while i < n:
        ch = text[i]

        if block_comment_depth > 0:
            if ch == "/" and i + 1 < n and text[i + 1] == "*":
                block_comment_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and i + 1 < n and text[i + 1] == "/":
                block_comment_depth -= 1
                out.append("  ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            block_comment_depth = 1
            out.append("  ")
            i += 2
            continue

        # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_prefix_len = 0
        if ch == "r":
            raw_prefix_len = 1
        elif ch in ("b", "c") and i + 1 < n and text[i + 1] == "r":
            raw_prefix_len = 2
        if raw_prefix_len > 0:
            prev_is_ident = i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")
            if not prev_is_ident:
                j = i + raw_prefix_len
                hashes = 0
                while j < n and text[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and text[j] == '"':
                    start = i
                    i = j + 1
                    end_marker = '"' + ("#" * hashes)
                    while i < n:
                        if text.startswith(end_marker, i):
                            i += len(end_marker)
                            break
                        i += 1
                    lit = text[start:i]
                    if mask_strings:
                        out.append("".join("\n" if c == "\n" else " " for c in lit))
                    else:
                        out.append(lit)
                    continue

        # Regular / byte / c string literal: "...", b"...", c"..."
        str_prefix_len = 0
        if ch == '"':
            str_prefix_len = 1
        elif ch in ("b", "c") and i + 1 < n and text[i + 1] == '"':
            prev_is_ident = i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")
            if not prev_is_ident:
                str_prefix_len = 2
        if str_prefix_len > 0:
            start = i
            i += str_prefix_len
            escaped = False
            while i < n:
                c = text[i]
                i += 1
                if escaped:
                    escaped = False
                elif c == "\\":
                    escaped = True
                elif c == '"':
                    break
            lit = text[start:i]
            if mask_strings:
                out.append("".join("\n" if c == "\n" else " " for c in lit))
            else:
                out.append(lit)
            continue

        # Char or byte char literal ('a', '\'', '\x7f', '\u{1234}', b'{') — distinguish from lifetimes
        char_start = None
        if ch == "'":
            char_start = i
        elif ch == "b" and i + 1 < n and text[i + 1] == "'":
            prev_is_ident = i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")
            if not prev_is_ident:
                char_start = i
        if char_start is not None:
            qpos = char_start + (1 if ch == "b" else 0)
            if qpos + 1 < n:
                k = qpos + 1
                if text[k] == "\\":
                    k += 2
                    while k < n and text[k] != "'" and text[k] != "\n":
                        k += 1
                    if k < n and text[k] == "'":
                        lit = text[char_start : k + 1]
                        out.append(" " * len(lit) if mask_strings else lit)
                        i = k + 1
                        continue
                elif k + 1 < n and text[k] != "\n" and text[k + 1] == "'":
                    lit = text[char_start : k + 2]
                    out.append(" " * len(lit) if mask_strings else lit)
                    i = k + 2
                    continue

        out.append(ch)
        i += 1

    return "".join(out)


def _split_non_test_and_test_lines(
    text: str,
) -> Tuple[List[Tuple[int, str]], List[Tuple[int, str]]]:
    """Character/token-level splitter into (non_test_lines, test_lines) with 1-based line numbers.

    Accurately handles:
      - Semicolon-terminated `#[cfg(test)]` items (`use ...;`, `mod ...;`, `const X: [u8; 2] = ...;`)
        without swallowing subsequent production code;
      - Multiline `#[cfg(\\n all(test, ...)\\n)]`, stacked attributes, standalone `#[test]` /
        `#[tokio::test]`, and file/module inner attributes `#![cfg(test)]`.
    """
    sanitized = _strip_rust_lexical(text, mask_strings=True)
    non_test: List[Tuple[int, str]] = []
    in_test: List[Tuple[int, str]] = []

    non_test_buf: List[str] = []
    test_buf: List[str] = []
    lineno = 1

    scope_depth = 0
    test_scope_stack: List[int] = []
    pending_test_item = False
    pending_paren_depth = 0
    pending_bracket_depth = 0

    def flush_line() -> None:
        nonlocal non_test_buf, test_buf
        nt = "".join(non_test_buf)
        tt = "".join(test_buf)
        if nt.strip():
            non_test.append((lineno, nt))
        if tt.strip():
            in_test.append((lineno, tt))
        non_test_buf = []
        test_buf = []

    def emit_span(span: str, is_test_span: bool) -> None:
        nonlocal lineno
        for c in span:
            if c == "\n":
                flush_line()
                lineno += 1
            else:
                if is_test_span:
                    test_buf.append(c)
                else:
                    non_test_buf.append(c)

    i = 0
    n = len(sanitized)
    while i < n:
        ch = sanitized[i]

        # Detect Rust outer `#[...]` or inner `#![...]` attributes (possibly multiline)
        if ch == "#":
            j = i + 1
            is_inner = False
            if j < n and sanitized[j] == "!":
                is_inner = True
                j += 1
            while j < n and sanitized[j] in (" ", "\t", "\r", "\n"):
                j += 1
            if j < n and sanitized[j] == "[":
                # Find balanced closing `]`
                k = j + 1
                b_depth = 1
                while k < n and b_depth > 0:
                    if sanitized[k] == "[":
                        b_depth += 1
                    elif sanitized[k] == "]":
                        b_depth -= 1
                    k += 1
                attr_span = sanitized[i:k]
                attr_body = sanitized[j + 1 : k - 1] if b_depth == 0 else sanitized[j + 1 : k]

                is_cfg_test = (
                    bool(ATTR_CFG_PREFIX_RE.match(attr_body))
                    and bool(ATTR_TEST_WORD_RE.search(attr_body))
                    and not bool(ATTR_NOT_TEST_RE.search(attr_body))
                )
                is_fn_test = (not is_inner) and bool(ATTR_FN_TEST_RE.match(attr_body))

                already_in_test = bool(test_scope_stack) or pending_test_item
                emit_span(attr_span, already_in_test or is_cfg_test or is_fn_test)

                if is_inner and is_cfg_test:
                    # Enclosing brace scope (or EOF if scope_depth == 0 -> -1) becomes test
                    test_scope_stack.append(scope_depth - 1)
                elif (not is_inner) and (is_cfg_test or is_fn_test):
                    if not test_scope_stack:
                        pending_test_item = True
                        pending_paren_depth = 0
                        pending_bracket_depth = 0

                i = k
                continue

        if ch == "\n":
            flush_line()
            lineno += 1
            i += 1
            continue

        char_is_test = bool(test_scope_stack) or pending_test_item
        if char_is_test:
            test_buf.append(ch)
        else:
            non_test_buf.append(ch)

        if pending_test_item:
            if ch == "(":
                pending_paren_depth += 1
            elif ch == ")":
                pending_paren_depth = max(0, pending_paren_depth - 1)
            elif ch == "[":
                pending_bracket_depth += 1
            elif ch == "]":
                pending_bracket_depth = max(0, pending_bracket_depth - 1)
            elif ch == ";" and pending_paren_depth == 0 and pending_bracket_depth == 0:
                pending_test_item = False
            elif ch == "{" and pending_paren_depth == 0 and pending_bracket_depth == 0:
                test_scope_stack.append(scope_depth)
                pending_test_item = False
                scope_depth += 1
            elif ch == "{":
                scope_depth += 1
            elif ch == "}":
                scope_depth = max(0, scope_depth - 1)
                while test_scope_stack and scope_depth <= test_scope_stack[-1]:
                    test_scope_stack.pop()
        else:
            if ch == "{":
                scope_depth += 1
            elif ch == "}":
                scope_depth = max(0, scope_depth - 1)
                while test_scope_stack and scope_depth <= test_scope_stack[-1]:
                    test_scope_stack.pop()

        i += 1

    flush_line()
    return non_test, in_test


def lint_sort_in_test_code(rel_path: str, test_lines: Sequence[Tuple[int, str]]) -> List[str]:
    violations: List[str] = []
    for lineno, code in test_lines:
        if SORT_CALL_RE.search(code):
            violations.append(
                f"[NO_SORTED_KEY_ASSERTIONS] {rel_path}:{lineno}: "
                f"forbidden `.sort*()` in test code (use ordered lexical assertions instead): {code.strip()}"
            )
    return violations


def lint_remove_in_wire_builder(
    rel_path: str, non_test_lines: Sequence[Tuple[int, str]]
) -> List[str]:
    violations: List[str] = []
    for lineno, code in non_test_lines:
        if MAP_REMOVE_RE.search(code):
            violations.append(
                f"[NO_BLACKLIST_REMOVE_PASSTHROUGH] {rel_path}:{lineno}: "
                f"forbidden blacklist map mutation (`.remove/.retain/...`) in outbound wire builder: {code.strip()}"
            )
    return violations


def _reject_duplicate_json_keys(pairs: List[Tuple[str, Any]]) -> Dict[str, Any]:
    out: Dict[str, Any] = {}
    for k, v in pairs:
        if k in out:
            raise ValueError(f"duplicate JSON key {k!r}")
        out[k] = v
    return out


def check_no_reqwest_in_gw_kilo(repo_root: Path) -> List[str]:
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        return [f"[NO_REQWEST_IN_GW_KILO] cargo metadata failed: {proc.stderr.strip()}"]
    meta = json.loads(proc.stdout)
    resolve = meta.get("resolve") or {}
    nodes = resolve.get("nodes") or []
    pkg_names: Dict[str, str] = {p["id"]: p["name"] for p in meta.get("packages", [])}
    node_map: Dict[str, dict] = {n["id"]: n for n in nodes}

    kilo_ids = [pid for pid, name in pkg_names.items() if name == "gw-kilo"]
    if not kilo_ids:
        return ["[NO_REQWEST_IN_GW_KILO] package `gw-kilo` not found in workspace metadata"]

    root_id = kilo_ids[0]
    visited: Set[str] = set()
    stack: List[Tuple[str, List[str]]] = [(root_id, ["gw-kilo"])]
    while stack:
        cur_id, trail = stack.pop()
        if cur_id in visited:
            continue
        visited.add(cur_id)
        node = node_map.get(cur_id)
        if not node:
            continue
        for dep in node.get("deps", []):
            dep_kinds = dep.get("dep_kinds") or []
            is_normal = any(dk.get("kind") is None for dk in dep_kinds) if dep_kinds else True
            if not is_normal:
                continue
            dep_id = dep["pkg"]
            dep_name = pkg_names.get(dep_id, dep_id)
            if dep_name == "reqwest":
                chain = " -> ".join(trail + [dep_name])
                return [
                    f"[NO_REQWEST_IN_GW_KILO] forbidden normal dependency on `reqwest` detected: {chain}"
                ]
            stack.append((dep_id, trail + [dep_name]))
    return []


def run_static_lint(repo_root: Path) -> List[str]:
    errors: List[str] = []
    kilo_dir = repo_root / "crates" / "gw-kilo"

    # 1. Ban .sort*() across all gw-kilo tests (recursive) and test scopes
    for rs_path in sorted((kilo_dir / "tests").rglob("*.rs")):
        rel = rs_path.relative_to(repo_root).as_posix()
        sanitized = _strip_rust_lexical(rs_path.read_text(encoding="utf-8"), mask_strings=True)
        lines = list(enumerate(sanitized.splitlines(), start=1))
        errors.extend(lint_sort_in_test_code(rel, lines))

    for rs_path in sorted((kilo_dir / "src").rglob("*.rs")):
        rel = rs_path.relative_to(repo_root).as_posix()
        text = rs_path.read_text(encoding="utf-8")
        non_test, in_test = _split_non_test_and_test_lines(text)
        errors.extend(lint_sort_in_test_code(rel, in_test))

        # 6. Optional env-driven site isolation sanity (scan full file including strings)
        forbidden_tokens = [
            tok.strip().lower()
            for tok in os.environ.get("GW_FORBIDDEN_SITE_TOKENS", "").split(",")
            if tok.strip()
        ]
        if forbidden_tokens:
            for lineno, raw_line in enumerate(text.splitlines(), start=1):
                low = raw_line.lower()
                if any(tok in low for tok in forbidden_tokens):
                    errors.append(
                        f"[SITE_ISOLATION_SANITY] {rel}:{lineno}: forbidden site identifier found in gw-kilo"
                    )

    # 2. Ban blacklist map mutations in wire.rs & verify typed outbound struct in real non-test code
    wire_path = kilo_dir / "src" / "wire.rs"
    if not wire_path.exists():
        errors.append("[NO_BLACKLIST_REMOVE_PASSTHROUGH] missing crates/gw-kilo/src/wire.rs")
    else:
        wire_text = wire_path.read_text(encoding="utf-8")
        non_test, _ = _split_non_test_and_test_lines(wire_text)
        errors.extend(lint_remove_in_wire_builder("crates/gw-kilo/src/wire.rs", non_test))
        wire_non_test_code = "\n".join(c for _, c in non_test)
        if "pub struct KiloResponsesRequest" not in wire_non_test_code:
            errors.append("[NO_BLACKLIST_REMOVE_PASSTHROUGH] KiloResponsesRequest struct missing")
        if "serde_json::to_string(&request)" not in wire_non_test_code:
            errors.append("[NO_BLACKLIST_REMOVE_PASSTHROUGH] typed request serialization missing")

    # 3. Zero normal reqwest dependency in gw-kilo
    errors.extend(check_no_reqwest_in_gw_kilo(repo_root))

    # 4. Mandatory golden wire assertions & fixtures (checked against comment-stripped code)
    wire_assert = repo_root / "crates" / "gw-core" / "src" / "wire_assert.rs"
    if not wire_assert.exists():
        errors.append("[MANDATORY_GOLDEN_WIRE_COVERAGE] missing crates/gw-core/src/wire_assert.rs")
    else:
        wa_non_test, _ = _split_non_test_and_test_lines(wire_assert.read_text(encoding="utf-8"))
        wa_code = "\n".join(c for _, c in wa_non_test)
        for sym in (
            "pub fn parse_ordered_json_keys",
            "pub fn assert_ordered_json_key_tree_eq",
            "pub fn assert_http1_wire_headers_exact",
        ):
            if sym not in wa_code:
                errors.append(f"[MANDATORY_GOLDEN_WIRE_COVERAGE] wire_assert.rs missing `{sym}`")

    golden_rs = kilo_dir / "tests" / "golden_wire.rs"
    if not golden_rs.exists():
        errors.append("[MANDATORY_GOLDEN_WIRE_COVERAGE] missing crates/gw-kilo/tests/golden_wire.rs")
    else:
        g_raw = golden_rs.read_text(encoding="utf-8")
        g_no_comments = _strip_rust_lexical(g_raw, mask_strings=False)
        g_masked = _strip_rust_lexical(g_raw, mask_strings=True)
        for sym in (
            "assert_ordered_json_key_tree_eq",
            "ordered_key_paths",
            "assert_http1_wire_headers_exact",
            "parse_client_hello_details",
        ):
            if f"{sym}(" not in g_masked:
                errors.append(
                    f"[MANDATORY_GOLDEN_WIRE_COVERAGE] golden_wire.rs does not call `{sym}(...)`"
                )
        if JSON_MACRO_RE.search(g_masked):
            errors.append(
                "[MANDATORY_GOLDEN_WIRE_COVERAGE] golden_wire.rs must not invoke `json!(...)` "
                "(BTreeMap pre-sorts input keys; use raw JSON literals or Value::String)"
            )
        for fname in REQUIRED_GOLDEN_FIXTURES:
            if fname not in g_no_comments:
                errors.append(
                    f"[MANDATORY_GOLDEN_WIRE_COVERAGE] golden_wire.rs does not reference fixture `{fname}`"
                )

    fixtures_dir = kilo_dir / "tests" / "fixtures"
    for fname in REQUIRED_GOLDEN_FIXTURES:
        fpath = fixtures_dir / fname
        if not fpath.exists():
            errors.append(f"[MANDATORY_GOLDEN_WIRE_COVERAGE] missing fixture {fpath.as_posix()}")
            continue
        try:
            content = fpath.read_text(encoding="utf-8")
            parsed = json.loads(content, object_pairs_hook=_reject_duplicate_json_keys)
            if not isinstance(parsed, dict) or not parsed:
                errors.append(f"[MANDATORY_GOLDEN_WIRE_COVERAGE] empty/non-object fixture {fname}")
        except Exception as exc:
            errors.append(f"[MANDATORY_GOLDEN_WIRE_COVERAGE] invalid JSON fixture {fname}: {exc}")

    # 5. Real fail-closed ProtocolGuard + TLS Resumption::disabled() in non-comment non-test code
    for path_rel, required_expr, label in (
        (
            "crates/gw-kilo/src/guard.rs",
            "UpstreamErrorKind::GuardBlocked",
            "guard.rs missing UpstreamErrorKind::GuardBlocked fail-closed path",
        ),
        (
            "crates/gw-kilo/src/provider.rs",
            "self.guard.check_account_before_send(",
            "provider.rs missing pre-execution guard check",
        ),
        (
            "crates/gw-kilo/src/tls.rs",
            "Resumption::disabled()",
            "tls.rs missing Resumption::disabled() in non-test code",
        ),
    ):
        p = repo_root / path_rel
        if not p.exists():
            errors.append(f"[REAL_FAIL_CLOSED_PROTOCOL_GUARD] missing {path_rel}")
            continue
        nt_lines, _ = _split_non_test_and_test_lines(p.read_text(encoding="utf-8"))
        nt_code = "\n".join(c for _, c in nt_lines)
        if required_expr not in nt_code:
            errors.append(f"[REAL_FAIL_CLOSED_PROTOCOL_GUARD] {label}")

    return errors


def run_lint_self_test() -> int:
    # 1. Multiline raw strings + multiline #[cfg(all(test, ...))] + standalone #[test] +
    #    #[tokio::test] + turbofish .sort_by::<_>() + semicolon #[cfg(test)] const (no false positive!)
    sample_rust = """
#[cfg(test)]
const TEST_ONLY_ARR: [u8; 2] = [1, 2];

fn non_test_ja4() {
    let mut ciphers = vec![2, 1];
    ciphers.sort_unstable();
}
#[cfg(test)]
mod tests {
    #[test]
    fn sneaky_weak_test() {
        let _raw1 = r#"{
            "a": 1
        }"#;
        let _raw2 = r#"{
            "b": 2
        }"#;
        let mut keys = vec!["b", "a"];
        keys.sort();
    }
}
#[cfg(
    all(test, feature = "extra")
)]
#[allow(dead_code)]
mod extra_tests {
    fn sneaky_cached() {
        let mut k = vec!["b", "a"];
        k.sort_by_cached_key(|s| s.len());
    }
}
#[test]
fn standalone_test() {
    let mut k = vec!["b", "a"];
    k.sort_by::<_>(|a, b| a.cmp(b));
}
#[tokio::test(flavor = "current_thread")]
async fn standalone_async_test() {
    let mut k = vec!["b", "a"];
    k.sort();
}
"""
    non_test, in_test = _split_non_test_and_test_lines(sample_rust)
    assert any("sort_unstable" in c for _, c in non_test), (
        "#[cfg(test)] const; must NOT swallow following non_test_ja4()"
    )
    assert not any("sort_unstable" in c for _, c in in_test), (
        "non_test_ja4() leaked into test lines"
    )
    sort_hits = lint_sort_in_test_code("fake.rs", in_test)
    assert len(sort_hits) == 4, (
        f"must catch all 4 test sorts (raw-str, multiline cfg, standalone #[test] turbofish, #[tokio::test]): {sort_hits}"
    )

    # 2. Inner file-level `#![cfg(test)]` MUST mark entire file as test
    inner_attr_file = "#![cfg(test)]\nfn inner_weak() { let mut v = vec![2, 1]; v.sort(); }\n"
    _, inner_test_lines = _split_non_test_and_test_lines(inner_attr_file)
    assert len(lint_sort_in_test_code("inner.rs", inner_test_lines)) == 1, (
        "#![cfg(test)] file-level inner attribute must be linted as test code"
    )

    # 3. Semicolon `#[cfg(test)] use ...;` / `mod ...;` + block comment + raw string URL +
    #    turbofish `.remove::<str>()` + `.retain()` + `.remove_entry()` MUST ALL be caught in wire.rs
    wire_bypass = """
#[cfg(test)]
use some_helper::Foo;
#[cfg(test)]
mod external_tests;
/* #[cfg(test)] mod fake { */
pub fn sneaky(map: &mut serde_json::Map<String, serde_json::Value>) {
    let _url = r#"{"u":"https://a.b"}"#; map.remove("temperature");
    map.remove::<str>("top_p");
    map.retain(|k, _| k != "logprobs");
    map.remove_entry("metadata");
}
"""
    wire_nt, _ = _split_non_test_and_test_lines(wire_bypass)
    rem_hits = lint_remove_in_wire_builder("wire.rs", wire_nt)
    assert len(rem_hits) == 4, (
        f"must catch all 4 blacklist mutations despite #[cfg(test)] use;/mod;/block-comment/turbofish: {rem_hits}"
    )

    # 4. Imported `json!(...)` AND spaced `serde_json::json ! (...)` must be caught while comments ignored
    assert JSON_MACRO_RE.search(_strip_rust_lexical("use serde_json::json;\nlet x = json!({\"a\":1});", mask_strings=True))
    assert JSON_MACRO_RE.search(_strip_rust_lexical("let x = serde_json::json ! ({\"a\":1});", mask_strings=True))
    assert not JSON_MACRO_RE.search(_strip_rust_lexical("// never use json ! ({})", mask_strings=True))

    # 5. Commented-out `Resumption::disabled()` must NOT satisfy non-comment check
    commented_tls = "/* config.resumption = Resumption::disabled(); */\n// Resumption::disabled()\nfn f() {}"
    tls_nt, _ = _split_non_test_and_test_lines(commented_tls)
    assert "Resumption::disabled()" not in "\n".join(c for _, c in tls_nt)

    # 6. Duplicate key in fixture JSON must be rejected
    dup_failed = False
    try:
        json.loads('{"a": 1, "a": 2}', object_pairs_hook=_reject_duplicate_json_keys)
    except ValueError:
        dup_failed = True
    assert dup_failed, "duplicate JSON key in fixture must raise ValueError"

    print("verify-gate.py lint self-test: PASS (6/6 positive + adversarial bypass suites verified)")
    return 0


def _run_cmd(
    label: str,
    cmd: Sequence[str],
    *,
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    min_passed_tests: Optional[int] = None,
) -> None:
    print(f"\n==> [{label}] {' '.join(cmd)}", flush=True)
    if min_passed_tests is None:
        proc = subprocess.run(cmd, cwd=cwd, env=env, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"Step [{label}] failed with exit code {proc.returncode}")
        return

    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    print(proc.stdout, end="", flush=True)
    if proc.returncode != 0:
        raise RuntimeError(f"Step [{label}] failed with exit code {proc.returncode}")
    total_passed = 0
    for m in CARGO_TEST_RESULT_RE.finditer(proc.stdout):
        total_passed += int(m.group(1))
        if int(m.group(2)) != 0:
            raise RuntimeError(f"Step [{label}] reported failed tests")
    if total_passed < min_passed_tests:
        raise RuntimeError(
            f"Step [{label}] executed only {total_passed} passed tests "
            f"(minimum required: {min_passed_tests}; refusing 0-test false pass)"
        )
    print(f"    [{label}] verified passed_tests={total_passed} (>= {min_passed_tests})", flush=True)


def _build_linux_cross_env(zig_wrap_dir: Optional[Path]) -> Optional[Dict[str, str]]:
    env = os.environ.copy()
    if sys.platform.startswith("linux"):
        return env
    if zig_wrap_dir is None:
        env_dir = os.environ.get("GW_ZIG_WRAP_DIR", "").strip()
        if env_dir:
            zig_wrap_dir = Path(env_dir)
    if zig_wrap_dir is not None:
        cc = zig_wrap_dir / "zig-cc.cmd"
        cxx = zig_wrap_dir / "zig-cxx.cmd"
        ar = zig_wrap_dir / "zig-ar.cmd"
        ranlib = zig_wrap_dir / "zig-ranlib.cmd"
        missing = [p.name for p in (cc, cxx, ar, ranlib) if not p.exists()]
        if missing:
            raise RuntimeError(
                f"Zig wrapper dir {zig_wrap_dir} is missing: {', '.join(missing)}"
            )
        env["RUSTC_WRAPPER"] = ""
        env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER"] = str(cc)
        env["CC_x86_64_unknown_linux_gnu"] = str(cc)
        env["CXX_x86_64_unknown_linux_gnu"] = str(cxx)
        env["AR_x86_64_unknown_linux_gnu"] = str(ar)
        env["RANLIB_x86_64_unknown_linux_gnu"] = str(ranlib)
        return env
    if shutil.which("x86_64-linux-gnu-gcc"):
        env["RUSTC_WRAPPER"] = ""
        env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER"] = "x86_64-linux-gnu-gcc"
        return env
    return None


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Anti-shortcut static lint + unified verification gate"
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--lint-only", action="store_true", help="Run static lint + lint self-test only")
    mode.add_argument("--self-test", action="store_true", help="Run lint self-test only")
    mode.add_argument("--fast", action="store_true", help="Fast pre-commit gate")
    mode.add_argument("--full", action="store_true", help="Full delivery gate (default)")
    parser.add_argument(
        "--zig-wrap-dir",
        type=Path,
        default=None,
        help="Directory containing zig-cc.cmd / zig-cxx.cmd / zig-ar.cmd / zig-ranlib.cmd",
    )
    parser.add_argument(
        "--require-linux",
        action="store_true",
        help="Explicitly require Linux x86_64 cross-check (incompatible with --fast/--lint-only/--self-test)",
    )
    parser.add_argument(
        "--allow-skip-linux",
        action="store_true",
        help="Allow --full to skip Linux cross-check when no Linux linker/Zig wrapper is configured",
    )
    args = parser.parse_args(argv)

    if args.require_linux and (args.fast or args.lint_only or args.self_test):
        parser.error("--require-linux cannot be combined with --fast, --lint-only, or --self-test")
    if args.require_linux and args.allow_skip_linux:
        parser.error("--require-linux cannot be combined with --allow-skip-linux")

    if args.self_test:
        return run_lint_self_test()

    try:
        run_lint_self_test()
        print("\n==> [static-anti-shortcut-lint] scanning gw-kilo & gw-core...", flush=True)
        lint_errors = run_static_lint(REPO_ROOT)
        if lint_errors:
            print(f"\nSTATIC LINT FAILED ({len(lint_errors)} violations):", file=sys.stderr)
            for err in lint_errors:
                print(f"  - {err}", file=sys.stderr)
            return 1
        print("static-anti-shortcut-lint: PASS (0 violations)", flush=True)

        if args.lint_only:
            return 0

        _run_cmd(
            "wire-diff-self-test",
            [sys.executable, "-B", str(REPO_ROOT / "scripts" / "wire_diff.py"), "--self-test"],
            cwd=REPO_ROOT,
        )

        _run_cmd(
            "gw-core-wire-assert",
            ["cargo", "test", "-p", "gw-core", "wire_assert"],
            cwd=REPO_ROOT,
            min_passed_tests=7,
        )
        _run_cmd(
            "gw-kilo-golden-wire",
            ["cargo", "test", "-p", "gw-kilo", "--test", "golden_wire"],
            cwd=REPO_ROOT,
            min_passed_tests=5,
        )

        if args.fast:
            print("\nVERIFY GATE (--fast): ALL PASSED")
            return 0

        _run_cmd(
            "gw-kilo-clippy",
            [
                "cargo",
                "clippy",
                "-p",
                "gw-kilo",
                "--no-deps",
                "--all-targets",
                "--",
                "-D",
                "warnings",
                "-A",
                "clippy::result_large_err",
            ],
            cwd=REPO_ROOT,
        )
        print("\n==> [gw-core-wire-assert-clippy] cargo clippy -p gw-core --no-deps --all-targets", flush=True)
        core_clippy = subprocess.run(
            ["cargo", "clippy", "-p", "gw-core", "--no-deps", "--all-targets"],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        if core_clippy.returncode != 0:
            print(core_clippy.stdout, end="", flush=True)
            raise RuntimeError(f"Step [gw-core-wire-assert-clippy] failed with exit code {core_clippy.returncode}")
        if "wire_assert.rs" in core_clippy.stdout:
            print(core_clippy.stdout, end="", flush=True)
            raise RuntimeError("Step [gw-core-wire-assert-clippy] reported clippy warnings in wire_assert.rs")
        print("    [gw-core-wire-assert-clippy] PASS (0 warnings in wire_assert.rs)", flush=True)

        _run_cmd(
            "windows-native-tests",
            [
                "cargo",
                "test",
                "-p",
                "gw-core",
                "-p",
                "gw-kilo",
                "-p",
                "gw-store",
                "-p",
                "gw-google-plan",
            ],
            cwd=REPO_ROOT,
            min_passed_tests=300,
        )

        linux_env = _build_linux_cross_env(args.zig_wrap_dir)
        if linux_env is None:
            if not args.allow_skip_linux:
                raise RuntimeError(
                    "Linux x86_64 cross-check toolchain not found (--zig-wrap-dir / GW_ZIG_WRAP_DIR / "
                    "x86_64-linux-gnu-gcc). Pass --zig-wrap-dir or explicitly opt out with --allow-skip-linux."
                )
            print(
                "\nVERIFY GATE (--full, LINUX CROSS-CHECK SKIPPED BY --allow-skip-linux): PASSED"
            )
            return 0

        _run_cmd(
            "linux-x86_64-check-default",
            [
                "cargo",
                "check",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-p",
                "gw-app",
            ],
            cwd=REPO_ROOT,
            env=linux_env,
        )
        _run_cmd(
            "linux-x86_64-check-codex",
            [
                "cargo",
                "check",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-p",
                "gw-app",
                "--features",
                "codex",
            ],
            cwd=REPO_ROOT,
            env=linux_env,
        )
        _run_cmd(
            "linux-x86_64-test-norun-codex",
            [
                "cargo",
                "test",
                "--no-run",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-p",
                "gw-kilo",
                "-p",
                "gw-app",
                "--features",
                "codex",
            ],
            cwd=REPO_ROOT,
            env=linux_env,
        )

        print("\nVERIFY GATE (--full): ALL PASSED")
        return 0
    except Exception as exc:
        print(f"\nVERIFY GATE FAILED: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
