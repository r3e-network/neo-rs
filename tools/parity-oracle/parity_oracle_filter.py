"""Off-chain OracleService JSONPath filter, scheme, MIME/charset, redirect, and SSRF differential."""

from __future__ import annotations

import json
from typing import Any


def suite_oracle_filter(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    failures: list[dict[str, Any]],
) -> int:
    total = 0

    def check(name: str, req: dict[str, Any], ignore_error_text: bool = True) -> None:
        nonlocal total
        total += 1
        c = cs.call(req)
        r = rs.call(req)
        c_cmp = dict(c)
        r_cmp = dict(r)
        if ignore_error_text:
            c_cmp.pop("error", None)
            r_cmp.pop("error", None)
        diff = api["first_diff"](c_cmp, r_cmp)
        if diff is not None:
            failures.append({
                "suite": "oracle-filter",
                "name": name,
                "diff": diff,
                "request": req,
                "csharp": c,
                "rust": r,
            })

    # 1. URL schemes (https / neofs / http / ftp / file / malformed)
    for name, url in [
        ("scheme_https", "https://api.neo.org/v1"),
        ("scheme_neofs", "neofs://container/object"),
        ("scheme_http_rejected", "http://api.neo.org/v1"),
        ("scheme_ftp_rejected", "ftp://example.com/data.json"),
        ("scheme_file_rejected", "file:///etc/passwd"),
        ("scheme_ws_rejected", "ws://example.com/ws"),
        ("scheme_malformed", "not a url"),
    ]:
        check(name, {"op": "oracle_policy", "kind": "scheme", "url": url})

    # 2. HTTPS redirect policy
    for name, cur, loc in [
        ("redir_https_abs", "https://a.test/start", "https://b.test/end"),
        ("redir_https_rel", "https://a.test/dir/start", "next.json"),
        ("redir_https_root_rel", "https://a.test/dir/start", "/v2/data"),
        ("redir_downgrade_http", "https://a.test/start", "http://b.test/end"),
        ("redir_ftp", "https://a.test/start", "ftp://b.test/end"),
        ("redir_javascript", "https://a.test/start", "javascript:alert(1)"),
    ]:
        check(name, {"op": "oracle_policy", "kind": "redirect", "current": cur, "location": loc})

    # 3. MIME content-type & charset validation
    for name, hdr, allowed in [
        ("ct_json", "application/json", ["application/json"]),
        ("ct_json_upper", "APPLICATION/JSON", ["application/json"]),
        ("ct_json_utf8", "application/json; charset=utf-8", ["application/json"]),
        ("ct_json_utf8_quoted", 'application/json; CHARSET="UTF-8"', ["application/json"]),
        ("ct_json_latin1", "application/json; charset=latin1", ["application/json"]),
        ("ct_json_utf16", "application/json; charset=utf-16", ["application/json"]),
        ("ct_json_empty_charset", 'application/json; charset=""', ["application/json"]),
        ("ct_json_unknown_charset", "application/json; charset=nonexistent-99", ["application/json"]),
        ("ct_text_plain_rejected", "text/plain", ["application/json"]),
        ("ct_text_plain_allowed", "text/plain; charset=utf-8", ["application/json", "text/plain"]),
        ("ct_html_rejected", "text/html; charset=utf-8", ["application/json"]),
        ("ct_empty_rejected", "", ["application/json"]),
        ("ct_malformed_rejected", "not/a/valid/mime", ["application/json"]),
    ]:
        check(name, {"op": "oracle_policy", "kind": "content_type", "header": hdr, "allowed": allowed})

    # 4. SSRF Helper.IsInternal parity
    for ip in [
        "127.0.0.1", "127.255.255.254", "10.0.0.1", "172.16.0.1", "172.31.255.255",
        "172.32.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "100.127.255.255",
        "100.128.0.1", "0.0.0.0", "255.255.255.255", "8.8.8.8", "1.1.1.1",
        "::1", "::", "fc00::1", "fd12:3456::1", "fe80::1", "fec0::1",
        "::ffff:127.0.0.1", "::ffff:10.0.0.5", "::ffff:8.8.8.8",
        "2002:7f00:0001::", "2002:0808:0808::", "2606:4700:4700::1111",
    ]:
        check(f"ssrf_ip_{ip.replace(':', '_').replace('.', '_')}", {"op": "oracle_policy", "kind": "is_internal_ip", "ip": ip})

    # 5. JSONPath filter differential (complex expressions, unicode, escaping, empty, errors, 65535B limit)
    bookstore = json.dumps({
        "store": {
            "book": [
                {"category": "reference", "author": "Nigel Rees", "title": "Sayings", "price": 8.95},
                {"category": "fiction", "author": "Evelyn Waugh", "title": "Sword", "price": 12.99},
                {"category": "fiction", "author": "Herman Melville", "title": "Moby Dick", "isbn": "0-553-21311-3", "price": 8.99},
                {"category": "fiction", "author": "J. R. R. Tolkien", "title": "LOTR", "price": 22.99},
            ],
            "bicycle": {"color": "red", "price": 19.95, "note": "café \"ok\"\nline2"},
        },
        "nested": [[1, 2], [3, {"author": "Inner"}]],
        "emptyArr": [],
        "ints": [0, -0, 1, -1, 9007199254740991],
        "flag": True,
        "nil": None,
    })

    jpath_cases: list[tuple[str, str, str | None]] = [
        ("jp_none", '{"a": 1, "b": 2}', None),
        ("jp_empty_filter", '{"a": 1, "b": 2}', ""),
        ("jp_root", bookstore, "$"),
        ("jp_authors_desc", bookstore, "$..author"),
        ("jp_prices_desc", bookstore, "$..price"),
        ("jp_book_0_2_title", bookstore, "$.store.book[0,2].title"),
        ("jp_book_neg1_slice", bookstore, "$.store.book[-1:]"),
        ("jp_book_slice_0_2", bookstore, "$.store.book[0:2]"),
        ("jp_book_slice_1_3", bookstore, "$.store.book[1:3].price"),
        ("jp_book_wildcard", bookstore, "$.store.book[*]"),
        ("jp_book_wildcard_price", bookstore, "$.store.book[*].price"),
        ("jp_store_wildcard", bookstore, "$.store.*"),
        ("jp_single_quote_key", bookstore, "$.store['bicycle']['note']"),
        ("jp_missing_field", bookstore, "$.store.doesNotExist"),
        ("jp_empty_arr_wildcard", bookstore, "$.emptyArr[*]"),
        ("jp_nested_wildcard", bookstore, "$.nested[*][*]"),
        ("jp_ints", bookstore, "$.ints[*]"),
        ("jp_bool_null", bookstore, "$.flag"),
        ("jp_null_val", bookstore, "$.nil"),
        ("jp_null_root_err", "null", "$.x"),
        ("jp_invalid_json_err", "{bad json", "$.x"),
        ("jp_syntax_err_open", bookstore, "$.store.book["),
        ("jp_syntax_err_bad", bookstore, "$.[bad"),
        ("jp_syntax_err_no_root", bookstore, "store.book[0]"),
        ("jp_max_depth_err", "[[[[[[[[[[0]]]]]]]]]]", "$" + "[0,0,0,0]" * 10),
        # Exact MAX_RESULT_SIZE = 65535 bytes boundary
        ("jp_exact_65535_no_filter", "A" * 65535, ""),
        ("jp_exact_65536_no_filter", "A" * 65536, ""),
        ("jp_exact_65535_filtered", json.dumps({"s": "B" * 65531}), "$.s"),   # ["BBB..."] => 65531 + 4 = 65535
        ("jp_exact_65536_filtered", json.dumps({"s": "B" * 65532}), "$.s"),   # ["BBB..."] => 65532 + 4 = 65536
        # UTF-8 multi-byte boundary
        ("jp_unicode_ok", json.dumps({"s": "你好😀"}), "$.s"),
    ]
    for name, inp, flt in jpath_cases:
        req: dict[str, Any] = {"op": "oracle_filter", "input": inp}
        if flt is not None:
            req["filter"] = flt
        check(name, req)

    return total
