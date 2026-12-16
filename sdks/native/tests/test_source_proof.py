"""Source-only proof contracts. No native extension or application execution in the prover."""

import hashlib
import sys
import types

import pytest
from struct_sdk_native import source_proof

pytestmark = pytest.mark.skipif(
    sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14))
    or ((3, 14) <= sys.version_info < (3, 14, 5)),
    reason="CPython 3.12, 3.13 and 3.14.5+ proof",
)

SOURCE = """\
async def run(request, error=None):
    try:
        body = await request.body()
    except ValueError as caught:
        body = b"fallback"
    return body
"""


def loaded(tmp_path, source=SOURCE):
    path = tmp_path / "app.py"
    path.write_text(source)
    module = compile(source, str(path), "exec", dont_inherit=True)
    return next(c for c in module.co_consts if type(c) is types.CodeType)


def point(event):
    return {
        "event": event,
        "operation": {
            "kind": "await_assignment",
            "call": "request.body",
            "assign_to": "body",
        },
    }


def test_await_before_and_after_have_distinct_verified_offsets(tmp_path):
    code = loaded(tmp_path)
    before = source_proof.prove(code, point("before"))
    after = source_proof.prove(code, point("after"))
    assert before.original is code
    assert len(before.offsets) == len(after.offsets) == 1
    assert before.offsets[0] < after.offsets[0]
    assert (
        before.source_digest == "sha256:" + hashlib.sha256(SOURCE.encode()).hexdigest()
    )


def test_handler_and_raw_location_point_to_body_start(tmp_path):
    code = loaded(tmp_path)
    handler = source_proof.prove(
        code, {"event": "except", "handler": {"source": "ValueError"}}
    )
    location = source_proof.prove(
        code,
        {
            "event": "location",
            "location": {
                "line": 5,
                "column": 8,
                "source_digest": "sha256:"
                + hashlib.sha256(SOURCE.encode()).hexdigest(),
            },
        },
    )
    assert handler.offsets == location.offsets


SAME_LINE = """\
async def run(request):
    body = await request.body(); copy = body
    return copy
"""


@pytest.mark.skipif(
    sys.version_info < (3, 13), reason="3.13 fuses same-line fast-local instructions"
)
def test_a_store_fused_with_the_next_statement_on_its_line_refuses(tmp_path):
    code = loaded(tmp_path, SAME_LINE)
    opnames = {i.opname for i in __import__("dis").get_instructions(code)}
    assert "STORE_FAST_LOAD_FAST" in opnames
    with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
        source_proof.prove(code, point("after"))
    # `copy = body` starts with the load fused into the store before it.
    with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
        source_proof.prove(
            code,
            {
                "event": "location",
                "location": {
                    "line": 2,
                    "column": SAME_LINE.splitlines()[1].index("copy"),
                    "source_digest": "sha256:"
                    + hashlib.sha256(SAME_LINE.encode()).hexdigest(),
                },
            },
        )


def test_the_same_statements_on_separate_lines_prove(tmp_path):
    source = SAME_LINE.replace("; copy", "\n    copy")
    code = loaded(tmp_path, source)
    assert len(source_proof.prove(code, point("after")).offsets) == 1
    assert source_proof.prove(
        code,
        {
            "event": "location",
            "location": {
                "line": 3,
                "column": 4,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
    ).offsets


FINALLY = """\
def run(x, f):
    try:
        y = f()
    finally:
        z = x + y
    return z
"""


def test_every_copy_of_a_finally_body_is_an_entry(tmp_path):
    # CPython compiles the finally body twice: the normal path and the exceptional one. On 3.13
    # their first instructions differ (`LOAD_FAST_LOAD_FAST` against `LOAD_FAST`), and both start.
    code = loaded(tmp_path, FINALLY)
    proof = source_proof.prove(
        code,
        {
            "event": "location",
            "location": {
                "line": 5,
                "column": 8,
                "source_digest": "sha256:"
                + hashlib.sha256(FINALLY.encode()).hexdigest(),
            },
        },
    )
    assert len(proof.offsets) == 2


MIXED_COPIES = """\
async def run(request, f):
    try:
        y = f()
    finally:
        body = await request.body(); copy = y
    return copy
"""


def test_an_after_point_refuses_when_one_finally_copy_fuses_its_store(tmp_path):
    # The normal copy knows `y` is bound and fuses `STORE_FAST_LOAD_FAST(body, y)`; the exceptional
    # copy loads `y` with `LOAD_FAST_CHECK`, which never fuses, so its store stays plain. Proving
    # the plain copy alone would miss every successful call, so the point refuses.
    code = loaded(tmp_path, MIXED_COPIES)
    stores = [
        i
        for i in __import__("dis").get_instructions(code)
        if i.opname in {"STORE_FAST", "STORE_FAST_LOAD_FAST"}
        and "body" in (i.argval if isinstance(i.argval, tuple) else (i.argval,))
    ]
    if sys.version_info >= (3, 13):
        assert sorted(i.opname for i in stores) == [
            "STORE_FAST",
            "STORE_FAST_LOAD_FAST",
        ]
        with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
            source_proof.prove(code, point("after"))
    else:
        assert [i.opname for i in stores] == ["STORE_FAST", "STORE_FAST"]
        assert len(source_proof.prove(code, point("after")).offsets) == 2


SWAP = """\
def run(x, y):
    x, y = y, x; z = 1
    return z
"""


@pytest.mark.skipif(
    sys.version_info < (3, 13), reason="3.13 fuses same-line fast-local instructions"
)
def test_a_statement_after_a_fused_pair_on_its_line_refuses_conservatively(tmp_path):
    # `STORE_FAST_STORE_FAST` lies wholly inside the swap, but its second half's position is
    # gone, so `z = 1` right after it on the same line refuses rather than guess.
    code = loaded(tmp_path, SWAP)
    assert "STORE_FAST_STORE_FAST" in {
        i.opname for i in __import__("dis").get_instructions(code)
    }
    with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
        source_proof.prove(
            code,
            {
                "event": "location",
                "location": {
                    "line": 2,
                    "column": SWAP.splitlines()[1].index("z = 1"),
                    "source_digest": "sha256:"
                    + hashlib.sha256(SWAP.encode()).hexdigest(),
                },
            },
        )


@pytest.mark.parametrize("change", ["source", "code", "locations", "missing", "digest"])
def test_source_or_loaded_mapping_mismatch_refuses(tmp_path, change):
    code = loaded(tmp_path)
    at = point("before")
    if change == "source":
        (tmp_path / "app.py").write_text(SOURCE.replace('b"fallback"', 'b"changed"'))
    elif change == "code":
        code = code.replace(co_consts=code.co_consts + ("foreign",))
    elif change == "locations":
        code = code.replace(co_firstlineno=99)
    elif change == "missing":
        (tmp_path / "app.py").unlink()
    else:
        at = {
            "event": "location",
            "location": {"line": 5, "column": 8, "source_digest": "sha256:" + "0" * 64},
        }
    with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
        source_proof.prove(code, at)


def test_duplicate_operations_are_ambiguous_and_nested_scope_is_not_selected(tmp_path):
    code = loaded(
        tmp_path,
        SOURCE.replace(
            "    return body", "    body = await request.body()\n    return body"
        ),
    )
    with pytest.raises(source_proof.Refusal, match="operation_ambiguous"):
        source_proof.prove(code, point("before"))
    code = loaded(
        tmp_path,
        "async def run(request):\n    async def inner():\n        body = await request.body()\n    return inner\n",
    )
    with pytest.raises(source_proof.Refusal, match="operation_not_found"):
        source_proof.prove(code, point("before"))


def test_unknown_code_constant_never_calls_host_methods(tmp_path):
    class Hostile:
        def __repr__(self):
            pytest.fail("repr called")

        def __eq__(self, other):
            pytest.fail("equality called")

    code = loaded(tmp_path)
    code = code.replace(co_consts=code.co_consts + (Hostile(),))
    with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
        source_proof.prove(code, point("before"))


def test_source_byte_guard_precedes_parser(tmp_path, monkeypatch):
    code = loaded(tmp_path)
    monkeypatch.setattr(source_proof, "MAX_SOURCE_BYTES", 10)
    monkeypatch.setattr(
        source_proof.ast,
        "parse",
        lambda *a, **kw: pytest.fail("parsed oversized source"),
    )
    with pytest.raises(source_proof.Refusal, match="limit_exceeded"):
        source_proof.prove(code, point("before"))


def test_code_encoding_is_bounded_before_large_literal_copy(tmp_path, monkeypatch):
    code = loaded(tmp_path)
    monkeypatch.setattr(source_proof, "MAX_PROOF_BYTES", 64)
    with pytest.raises(source_proof.Refusal, match="limit_exceeded"):
        source_proof.prove(code, point("before"))


def test_lexical_depth_guard_precedes_ast_construction(tmp_path, monkeypatch):
    code = loaded(
        tmp_path,
        "def run():\n    value = " + "(" * 65 + "1" + ")" * 65 + "\n    return value\n",
    )
    monkeypatch.setattr(
        source_proof.ast, "parse", lambda *a, **kw: pytest.fail("constructed deep AST")
    )
    with pytest.raises(source_proof.Refusal, match="limit_exceeded"):
        source_proof.prove(code, point("before"))


def test_lexical_count_guard_precedes_ast_construction(tmp_path, monkeypatch):
    code = loaded(tmp_path)
    monkeypatch.setattr(source_proof, "MAX_AST_NODES", 12)
    monkeypatch.setattr(
        source_proof.ast,
        "parse",
        lambda *a, **kw: pytest.fail("constructed oversized AST"),
    )
    with pytest.raises(source_proof.Refusal, match="limit_exceeded"):
        source_proof.prove(code, point("before"))


def test_recursive_constant_depth_refuses_without_unbounded_encoding(tmp_path):
    code = loaded(tmp_path)
    nested = None
    for _ in range(65):
        nested = (nested,)
    code = code.replace(co_consts=(nested,))
    with pytest.raises(source_proof.Refusal, match="limit_exceeded"):
        source_proof.fingerprints(code)


@pytest.mark.parametrize(
    "statement",
    [
        r'value = "\q"',
        r'value = b"\u1234"',
        r'value = "\400"',
        r'value = f"\q{request}"',
        r'value = f"\{request}"',
        "value = 0in [1]",
        "value = request is (1 + 2)",
        "assert (request, 1)",
        "value = (1 + 2)()",
        "value = 1[0]",
        'value = [1]["x"]',
        'value = f"{request}"()',
        "value = [x for x in request]()",
        "value = {x for x in request}()",
        "value = {x: x for x in request}()",
        "value = (x for x in request)()",
        "value = (lambda: request)[0]",
        'value = [x for x in request]["x"]',
    ],
)
def test_warning_prone_source_refuses_without_calling_host_warning_handler(
    tmp_path, statement
):
    import warnings

    source = SOURCE + "\n" + statement + "\n"
    # The host has already compiled this file; only proof must stay silent.
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        code = loaded(tmp_path, source)
    with warnings.catch_warnings(record=True) as seen:
        warnings.simplefilter("always")
        filters = list(warnings.filters)
        handler = warnings.showwarning
        with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
            source_proof.prove(code, point("before"))
        assert warnings.filters == filters
        assert warnings.showwarning is handler
        assert not seen
        warnings.warn("host warning still visible", UserWarning)
        assert len(seen) == 1


def test_valid_string_escapes_and_raw_regex_still_prove(tmp_path):
    source = SOURCE + "\n" + r'regex = r"\d+\s"' + "\n" + r'text = f"\n{1}\t"' + "\n"
    assert source_proof.prove(loaded(tmp_path, source), point("before")).offsets


TRY_FINALLY = "    try:\n        pass\n    finally:\n"


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.14 template strings and PEP 765"
)
@pytest.mark.parametrize(
    "statement",
    [
        r'value = t"\q{request}"',
        'value = t"{request}"()',
        'value = t"x"[0]',
        "def other():\n" + TRY_FINALLY + "        return 1",
        "def other():\n" + TRY_FINALLY + "        if other:\n            return",
        "for item in []:\n" + TRY_FINALLY + "        break",
        "for item in []:\n" + TRY_FINALLY + "        continue",
        "for item in []:\n"
        + TRY_FINALLY
        + "        for x in []:\n            pass\n        else:\n            break",
    ],
)
def test_warning_prone_314_source_refuses_without_calling_host_warning_handler(
    tmp_path, statement
):
    test_warning_prone_source_refuses_without_calling_host_warning_handler(
        tmp_path, statement
    )


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.14 template strings and PEP 765"
)
def test_a_class_body_return_under_finally_in_a_changed_file_refuses_silently(tmp_path):
    import warnings

    code = loaded(tmp_path)
    # The file changed after loading, to source CPython rejects but warns about first.
    changed = SOURCE + "\ntry:\n    pass\nfinally:\n    class Late:\n        return 1\n"
    (tmp_path / "app.py").write_text(changed)
    with warnings.catch_warnings(record=True) as seen:
        warnings.simplefilter("always")
        filters = list(warnings.filters)
        handler = warnings.showwarning
        with pytest.raises(source_proof.Refusal, match="source_unverifiable"):
            source_proof.prove(code, point("before"))
        assert warnings.filters == filters
        assert warnings.showwarning is handler
        assert not seen


@pytest.mark.parametrize("patch", [0, 4])
def test_cpython_314_before_314_5_refuses_before_reading_source(tmp_path, monkeypatch, patch):
    code = loaded(tmp_path)
    monkeypatch.setattr(source_proof.sys, "version_info", (3, 14, patch, "final", 0))
    monkeypatch.setattr(
        source_proof, "_source", lambda *a: pytest.fail("read the source on an early 3.14")
    )
    with pytest.raises(source_proof.Refusal, match="unsupported_capability"):
        source_proof.prove(code, point("before"))


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.14 template strings and PEP 765"
)
def test_finally_exits_that_stay_inside_and_template_strings_still_prove(tmp_path):
    import warnings

    other = (
        "def other():\n"
        + TRY_FINALLY
        + "        def inner():\n            return 1\n"
        + "        lambda: 1\n"
        + "        for item in []:\n"
        + "            if item:\n                break\n            continue\n"
        + "        while False:\n            break\n"
        + "    return 2\n"
    )
    source = SOURCE + "\n" + other + r'text = t"\n{1}\t"' + "\n"
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        compile(source, "check", "exec")
    assert source_proof.prove(loaded(tmp_path, source), point("before")).offsets


@pytest.mark.parametrize(
    "cookie,encoding,bom",
    [
        ("UTF_8", "utf-8", False),
        ("latin-1", "latin-1", False),
        ("ascii", "ascii", False),
        (None, "utf-8", True),
    ],
)
def test_supported_source_encoding_and_bom_prove(tmp_path, cookie, encoding, bom):
    source = SOURCE if encoding == "ascii" else SOURCE.replace('b"fallback"', '"café"')
    raw = (("# coding: " + cookie + "\n" if cookie else "") + source).encode(encoding)
    if bom:
        raw = b"\xef\xbb\xbf" + raw
    path = tmp_path / "app.py"
    path.write_bytes(raw)
    code = next(
        c
        for c in compile(raw, str(path), "exec", dont_inherit=True).co_consts
        if type(c) is types.CodeType
    )
    assert source_proof.prove(code, point("before")).offsets


def test_every_fast_local_superinstruction_is_known():
    # A new fused pair in a later CPython must be added to the proof's list before that version
    # is supported, or a statement could start inside one unnoticed.
    import dis
    import re

    fused = {
        name
        for name in dis.opmap
        if re.fullmatch(r"(LOAD|STORE)_FAST(_BORROW)?_(LOAD|STORE)_FAST(_BORROW)?", name)
    }
    assert fused <= source_proof.SUPERINSTRUCTIONS


OWN_PAIR = """\
def run(x, y, f):
    f(x); x.a = y
    return x
"""


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.14 fuses two borrowed fast-local loads"
)
def test_a_statement_that_starts_with_its_own_borrowed_pair_proves(tmp_path):
    # `x.a = y` starts with LOAD_FAST_BORROW_LOAD_FAST_BORROW (y, x) at its own position; the
    # instruction before it on the line is the call's POP_TOP, so nothing straddles.
    code = loaded(tmp_path, OWN_PAIR)
    assert "LOAD_FAST_BORROW_LOAD_FAST_BORROW" in {
        i.opname for i in __import__("dis").get_instructions(code)
    }
    proof = source_proof.prove(
        code,
        {
            "event": "location",
            "location": {
                "line": 2,
                "column": OWN_PAIR.splitlines()[1].index("x.a"),
                "source_digest": "sha256:" + hashlib.sha256(OWN_PAIR.encode()).hexdigest(),
            },
        },
    )
    assert len(proof.offsets) == 1
