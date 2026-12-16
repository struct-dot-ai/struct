"""Bounded, off-path CPython source proof. Never executes/imports application source.

Only original code enters this module; the code owner retains that identity across rewrites.
Source presence alone is insufficient: both code content and its location table must match.
"""

from __future__ import annotations

import ast
import dis
import hashlib
import io
import json
import os
import re
import stat
import struct
import sys
import tokenize
from dataclasses import dataclass
from importlib import import_module
from types import CodeType
from typing import Any

MAX_SOURCE_BYTES = 8 * 1024 * 1024
MAX_AST_NODES = 100_000
MAX_PROOF_BYTES = 1024 * 1024
MAX_DEPTH = 64
SOURCE_ENCODINGS = frozenset(
    {
        b"utf-8",
        b"utf8",
        b"ascii",
        b"us-ascii",
        b"latin-1",
        b"latin1",
        b"iso-8859-1",
        b"iso-latin-1",
    }
)
INTERIOR_EVENTS = frozenset({"except", "before", "after", "location"})


class Refusal(ValueError):
    """An interior candidate cannot be proved; never an application exception."""


@dataclass(frozen=True)
class Proof:
    original: CodeType
    source_digest: str
    code_digest: str
    mapping_digest: str
    offsets: tuple[int, ...]
    event: str


def _digest(value: bytes) -> str:
    return "sha256:" + hashlib.sha256(value).hexdigest()


def _encoding(value: Any, budget: list[int], depth: int = 0) -> bytes:
    if depth > MAX_DEPTH:
        raise Refusal("limit_exceeded")
    kind = type(value)
    tag: bytes
    payload: bytes
    # Reserve the framing before allocating any payload. Container children share one budget.
    budget[0] -= 9
    if budget[0] < 0:
        raise Refusal("limit_exceeded")
    if value is None or value is Ellipsis or kind is bool:
        tag = (
            b"N"
            if value is None
            else b"E"
            if value is Ellipsis
            else b"T"
            if value
            else b"F"
        )
        payload = b""
    elif kind is bytes:
        tag, payload = b"B", value
    elif kind is str:
        if len(value) > budget[0] // 4:
            raise Refusal("limit_exceeded")
        tag, payload = b"S", value.encode("utf-32-be", "surrogatepass")
    elif kind is int:
        # Decimal conversion is itself bounded before it allocates.
        if value.bit_length() > budget[0] * 3:
            raise Refusal("limit_exceeded")
        tag, payload = b"I", str(value).encode("ascii")
    elif kind is float:
        tag, payload = b"D", struct.pack(">d", value)
    elif kind is complex:
        tag, payload = b"X", struct.pack(">dd", value.real, value.imag)
    elif kind in (tuple, frozenset, CodeType):
        if kind is CodeType:
            tag = b"C"
            value = (
                value.co_name,
                value.co_qualname,
                value.co_argcount,
                value.co_posonlyargcount,
                value.co_kwonlyargcount,
                value.co_nlocals,
                value.co_stacksize,
                value.co_flags,
                value.co_code,
                value.co_consts,
                value.co_names,
                value.co_varnames,
                value.co_freevars,
                value.co_cellvars,
                value.co_exceptiontable,
            )
            payload = _encoding(value, budget, depth + 1)
        else:
            if len(value) > budget[0] // 9:
                raise Refusal("limit_exceeded")
            tag = b"Q" if kind is tuple else b"Z"
            parts = [_encoding(item, budget, depth + 1) for item in value]
            payload = b"".join(sorted(parts) if kind is frozenset else parts)
        return tag + len(payload).to_bytes(8, "big") + payload
    else:
        raise Refusal("source_unverifiable")
    budget[0] -= len(payload)
    if budget[0] < 0:
        raise Refusal("limit_exceeded")
    return tag + len(payload).to_bytes(8, "big") + payload


def fingerprints(code: CodeType) -> tuple[str, str]:
    budget = [MAX_PROOF_BYTES]
    header = _encoding(
        (
            "py-code/1",
            sys.implementation.name,
            tuple(sys.version_info[:3]),
            sys.implementation.cache_tag,
        ),
        budget,
    )
    encoded = _encoding(code, budget)
    content = _digest(header + encoded)
    mapping = _digest(
        _encoding(
            ("py-location/1", content, code.co_firstlineno, code.co_linetable),
            [MAX_PROOF_BYTES],
        )
    )
    return content, mapping


def _source(filename: str) -> bytes:
    if not filename.endswith(".py"):
        raise Refusal("source_unverifiable")
    # A FIFO/device must not block a configuration worker. No loader/source getter runs.
    descriptor = os.open(filename, os.O_RDONLY | os.O_NONBLOCK)
    try:
        stream = os.fdopen(descriptor, "rb")
    except BaseException:
        os.close(descriptor)
        raise
    with stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise Refusal("source_unverifiable")
        if info.st_size > MAX_SOURCE_BYTES:
            raise Refusal("limit_exceeded")
        raw = stream.read(MAX_SOURCE_BYTES + 1)
    if len(raw) > MAX_SOURCE_BYTES:
        raise Refusal("limit_exceeded")
    return raw


def _check_escapes(text: str, *, binary: bool = False) -> None:
    # Validate before CPython decodes strings: decoding can call the host warning handler.
    for match in re.finditer(r"\\(?:[0-7]{1,3}|.)", text, re.DOTALL):
        escaped = match[0][1:]
        if escaped[0] in "01234567":
            if int(escaped, 8) > 255:
                raise Refusal("source_unverifiable")
        elif escaped not in "\\\"'abfnrtv\n\rx" + ("" if binary else "uUN"):
            raise Refusal("source_unverifiable")


def _constant_candidate(node: ast.AST) -> bool:
    # Conservative candidates for CPython's constant folding; never evaluate an expression.
    if isinstance(node, ast.Subscript):
        return _constant_candidate(node.value)
    return isinstance(
        node,
        (ast.Constant, ast.Tuple, ast.List, ast.Set, ast.Dict, ast.UnaryOp, ast.BinOp),
    )


_TRY_STAR = tuple(filter(None, [getattr(ast, "TryStar", None)]))
# 3.14 template strings; compile warns for calling or subscripting them like an f-string.
_TEMPLATE_STRINGS = tuple(
    filter(None, [getattr(ast, "TemplateStr", None), getattr(ast, "Interpolation", None)])
)


def _check_finally_exits(body: list[ast.stmt]) -> None:
    # PEP 765: 3.14's compiler warns for a return, or a break or continue that leaves the
    # block, inside a finally. Exits that stay in a nested function or loop are fine. A class
    # body is walked: a `return` there warns before CPython rejects it, and a loop outside the
    # class doesn't contain its `break`.
    pending: list[tuple[ast.AST, bool]] = [(statement, False) for statement in body]
    while pending:
        node, in_loop = pending.pop()
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)):
            continue
        if isinstance(node, ast.ClassDef):
            pending.extend((child, False) for child in ast.iter_child_nodes(node))
            continue
        if isinstance(node, ast.Return) or (
            isinstance(node, (ast.Break, ast.Continue)) and not in_loop
        ):
            raise Refusal("source_unverifiable")
        if isinstance(node, (ast.For, ast.AsyncFor, ast.While)):
            pending.extend((child, True) for child in node.body)
            pending.extend((child, in_loop) for child in node.orelse)
            continue
        pending.extend((child, in_loop) for child in ast.iter_child_nodes(node))


def _check_compile_warning(node: ast.AST) -> None:
    # CPython 3.12 compile.c warns for literal identity comparisons, tuple assertions,
    # literal calls and invalid literal subscripts. Refuse candidates before compilation.
    if isinstance(node, ast.Compare) and any(
        isinstance(op, (ast.Is, ast.IsNot)) for op in node.ops
    ):
        for value in (node.left, *node.comparators):
            if isinstance(value, ast.Constant) and (
                value.value is None
                or value.value is Ellipsis
                or type(value.value) is bool
            ):
                continue
            if _constant_candidate(value):
                raise Refusal("source_unverifiable")
    if isinstance(node, (ast.Try, *_TRY_STAR)) and node.finalbody and sys.version_info >= (3, 14):
        _check_finally_exits(node.finalbody)
    known_types = (
        ast.JoinedStr,
        ast.FormattedValue,
        *_TEMPLATE_STRINGS,
        ast.ListComp,
        ast.SetComp,
        ast.DictComp,
        ast.GeneratorExp,
    )
    if (
        isinstance(node, ast.Assert)
        and _constant_candidate(node.test)
        or isinstance(node, ast.Call)
        and (_constant_candidate(node.func) or isinstance(node.func, known_types))
        or isinstance(node, ast.Subscript)
        and (
            _constant_candidate(node.value)
            or isinstance(node.value, (*known_types, ast.Lambda))
        )
    ):
        raise Refusal("source_unverifiable")


def _parse(raw: bytes, filename: str) -> ast.Module:
    # Bound lexical work/nesting before creating an AST. These conservative checks may refuse
    # a source that would have fewer AST nodes; refusing proof never changes host execution.
    nesting = 0
    # Inspect the raw PEP 263 cookie before any codec lookup. Escape codecs can warn even
    # on comments; application-registered codecs can run arbitrary Python during decoding.
    # CPython also accepts CR-only physical lines; BytesIO.readline only splits LF.
    lines = re.finditer(rb"[^\r\n]*(?:\r\n?|\n|$)", raw.removeprefix(b"\xef\xbb\xbf"))
    for _ in range(2):
        line = next(lines, None)
        if line is None:
            break
        cookie = re.match(rb"^[ \t\f]*\#.*?coding[:=][ \t]*([-_.a-zA-Z0-9]+)", line[0])
        if (
            cookie is not None
            and cookie[1].lower().replace(b"_", b"-") not in SOURCE_ENCODINGS
        ):
            raise Refusal("source_unverifiable")
    encoding, _ = tokenize.detect_encoding(io.BytesIO(raw).readline)
    text = raw.decode(encoding)
    # The 3.12 tokenizer itself warns on escaped braces inside non-raw f-strings.
    # Refuse this spelling conservatively (including comments/raw literals), before tokenizing.
    if "\\{" in text or "\\}" in text:
        raise Refusal("source_unverifiable")
    previous = None
    fstrings: list[bool] = []
    for count, token in enumerate(tokenize.tokenize(io.BytesIO(raw).readline), 1):
        if count > MAX_AST_NODES:
            raise Refusal("limit_exceeded")
        if token.type == tokenize.OP:
            nesting += (token.string in ("(", "[", "{")) - (
                token.string in (")", "]", "}")
            )
        if nesting > MAX_DEPTH:
            raise Refusal("limit_exceeded")
        kind = tokenize.tok_name[token.type]
        if kind in ("FSTRING_START", "TSTRING_START"):
            fstrings.append("r" in token.string.lower())
        elif kind in ("FSTRING_END", "TSTRING_END"):
            fstrings.pop()
        elif kind in ("FSTRING_MIDDLE", "TSTRING_MIDDLE") and not fstrings[-1]:
            _check_escapes(token.string)
        elif token.type == tokenize.STRING:
            prefix = token.string[
                : min(i for i, char in enumerate(token.string) if char in "\"'")
            ].lower()
            if "r" not in prefix:
                _check_escapes(token.string, binary="b" in prefix)
        if (
            previous is not None
            and previous.type == tokenize.NUMBER
            and token.type == tokenize.NAME
            and previous.end == token.start
        ):
            raise Refusal("source_unverifiable")
        previous = token
    tree = ast.parse(raw, filename=filename)
    pending: list[tuple[ast.AST, int]] = [(tree, 0)]
    count = 0
    while pending:
        node, depth = pending.pop()
        count += 1
        if count > MAX_AST_NODES or depth > MAX_DEPTH:
            raise Refusal("limit_exceeded")
        _check_compile_warning(node)
        pending.extend((child, depth + 1) for child in ast.iter_child_nodes(node))
    return tree


def _own_nodes(node: ast.AST) -> list[ast.AST]:
    pending = list(ast.iter_child_nodes(node))
    result = []
    while pending:
        child = pending.pop()
        result.append(child)
        if not isinstance(
            child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef, ast.Lambda)
        ):
            pending.extend(ast.iter_child_nodes(child))
    return result


def _dotted(node: ast.AST) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _dotted(node.value)
        return None if parent is None else parent + "." + node.attr
    return None


def _function(
    tree: ast.Module, qualname: str
) -> ast.FunctionDef | ast.AsyncFunctionDef:
    parent: ast.AST = tree
    for part in qualname.split("."):
        matches = [
            n
            for n in _own_nodes(parent)
            if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))
            and n.name == part
        ]
        if len(matches) != 1:
            raise Refusal("operation_ambiguous")
        parent = matches[0]
    if not isinstance(parent, (ast.FunctionDef, ast.AsyncFunctionDef)):
        raise Refusal("source_unverifiable")
    return parent


def _start(instructions: list[dis.Instruction], node: ast.stmt) -> tuple[int, ...]:
    if (
        sys.version_info < (3, 12)
        or node.end_lineno is None
        or node.end_col_offset is None
    ):
        raise Refusal("unsupported_capability")
    # Position containment, not co_lines' nearest preceding line. Missing column data refuses.
    matches = [
        i.offset
        for i in instructions
        if i.positions is not None
        and i.positions.lineno is not None
        and i.positions.col_offset is not None
        and i.positions.end_lineno is not None
        and i.positions.end_col_offset is not None
        and (node.lineno, node.col_offset)
        <= (i.positions.lineno, i.positions.col_offset)
        and (i.positions.end_lineno, i.positions.end_col_offset)
        <= (node.end_lineno, node.end_col_offset)
        and i.opname
        not in {"CACHE", "EXTENDED_ARG", "RESUME", "COPY_FREE_VARS", "MAKE_CELL"}
    ]
    if not matches:
        raise Refusal("source_unverifiable")
    first = next(i for i in instructions if i.offset == min(matches))
    # CPython duplicates finally bodies, and every copy must fire: selecting just the lowest byte
    # offset would silently miss exceptional paths. A copy is a run of the statement's own
    # instructions, adjacent in code order, that starts at the statement's first source position.
    # Its first instruction can differ between copies (3.13 fuses `x + y`'s loads in the normal
    # copy, but not in the exceptional one, whose second load is checked), so runs are matched by
    # that position, not by opcode. A run that starts elsewhere continues a copy the compiler
    # split (an await's cleanup, a cold block), and starts nothing.
    contained = set(matches)
    starts = []
    inside = False
    for instruction in instructions:
        here = instruction.offset in contained
        # Padding outside the statement neither ends nor starts a run; a statement's own `NOP`
        # (a `pass`) is its code.
        if instruction.opname in _TRANSPARENT and not here:
            continue
        if here and not inside and instruction.positions == first.positions:
            starts.append(instruction)
        inside = here
    if not starts:
        raise Refusal("source_unverifiable")
    for start in starts:
        _refuse_split_superinstruction(instructions, start, node)
    return tuple(start.offset for start in starts)


# Instructions that, outside the statement's own positions, neither end nor start a run of its
# code: padding, and the `RESUME` inside an await's loop.
_TRANSPARENT = frozenset({"CACHE", "EXTENDED_ARG", "NOP", "RESUME"})


# The CPython versions whose compiler shapes this prover knows. 3.13 adds the superinstructions
# below, and 3.14 the borrowed-load one; `dis` names each as one instruction, and `bytecode`
# keeps each as one `Instr`.
SUPPORTED_VERSIONS = ((3, 12), (3, 13), (3, 14))
SUPERINSTRUCTIONS = frozenset(
    {
        "LOAD_FAST_LOAD_FAST",
        "STORE_FAST_LOAD_FAST",
        "STORE_FAST_STORE_FAST",
        "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
    }
)


# The superinstructions that store, and how many of their two names they store into.
_FUSED_STORES = {"STORE_FAST_LOAD_FAST": 1, "STORE_FAST_STORE_FAST": 2}


def _fused_store(instruction: dis.Instruction, name: str, line: int) -> bool:
    """Whether `instruction` is a 3.13 superinstruction on `line` that stores into `name`."""
    if sys.version_info < (3, 13):
        return False
    stored = _FUSED_STORES.get(instruction.opname)
    if stored is None:
        return False
    positions = instruction.positions
    return (
        positions is not None
        and positions.lineno == line
        and name in tuple(instruction.argval)[:stored]
    )


def _refuse_split_superinstruction(
    instructions: list[dis.Instruction], first: dis.Instruction, node: ast.stmt
) -> None:
    """3.13's compiler fuses two adjacent fast-local instructions on the same line into one,
    keeping the first one's position. When the first half belongs to an earlier statement on this
    line (`x = 1; y = x`), this statement's first instruction ran inside it, so no offset starts it.
    The second half's position is gone, so any fused instruction on this line right before the
    statement refuses, including one wholly inside the earlier statement (`x, y = y, x; z = 1`):
    conservative, and only for statements sharing a line. Separate lines never fuse."""
    if sys.version_info < (3, 13):
        return  # 3.12 fuses nothing, and `dis.Instruction` has `positions` only from 3.11.
    index = next(n for n, i in enumerate(instructions) if i.offset == first.offset)
    logical = [
        i for i in instructions[:index] if i.opname not in {"CACHE", "EXTENDED_ARG"}
    ]
    if not logical or logical[-1].opname not in SUPERINSTRUCTIONS:
        return
    previous = logical[-1].positions
    if previous is None or previous.lineno is None or previous.lineno == node.lineno:
        raise Refusal("source_unverifiable")


def _handler_entry(
    instructions: list[dis.Instruction], handler: ast.ExceptHandler
) -> tuple[int, ...]:
    if sys.version_info < (3, 12):
        raise Refusal("unsupported_capability")
    # In compiler-proven code the handler's full span identifies CHECK_EXC_MATCH. Enter after
    # its successful branch and exception binding, before any body evaluation. Matching
    # first-body positions instead is too late for decorators and repeats on a compiler-duplicated
    # while condition. Header copies in duplicated finally paths all bind. 3.14 follows every
    # conditional jump with NOT_TAKEN, a marker for branch monitoring that runs nothing.
    logical = [
        instruction
        for instruction in instructions
        if instruction.opname not in {"EXTENDED_ARG", "NOT_TAKEN"}
    ]
    offsets = []
    span = (
        handler.lineno,
        handler.end_lineno,
        handler.col_offset,
        handler.end_col_offset,
    )
    for index, instruction in enumerate(logical):
        if (
            instruction.opname != "CHECK_EXC_MATCH"
            or instruction.positions != span
            or index + 3 >= len(logical)
        ):
            continue
        branch, binding, entry = logical[index + 1 : index + 4]
        if branch.opname != "POP_JUMP_IF_FALSE":
            raise Refusal("source_unverifiable")
        if handler.name is None:
            valid = binding.opname == "POP_TOP"
        else:
            valid = (
                binding.opname in {"STORE_FAST", "STORE_DEREF"}
                and binding.argval == handler.name
            )
        if not valid:
            raise Refusal("source_unverifiable")
        # 3.14 no longer copies a loop's condition, so a handler that starts with a `while` can
        # share its entry with the loop's back edge, and a probe there would fire on every pass.
        # A jump lands on the entry's first EXTENDED_ARG prefix when it has one, so check those too.
        if any(
            instruction.is_jump_target
            for instruction in instructions
            if binding.offset < instruction.offset <= entry.offset
        ):
            raise Refusal("source_unverifiable")
        offsets.append(entry.offset)
    if not offsets:
        raise Refusal("source_unverifiable")
    return tuple(offsets)


def prove(code: CodeType, point: dict[str, Any]) -> Proof:
    """Verify one original loaded code and a compiler-validated interior selector."""
    try:
        if (
            sys.implementation.name != "cpython"
            or sys.version_info[:2] not in SUPPORTED_VERSIONS
            # 3.14.0's `ast.parse` itself warns for PEP 765 exits (3.14.1 moved that to the
            # compiler), and capture needs 3.14.5 anyway.
            or (sys.version_info[:2] == (3, 14) and sys.version_info < (3, 14, 5))
        ):
            raise Refusal("unsupported_capability")
        raw = _source(code.co_filename)
        digest = _digest(raw)
        tree = _parse(raw, code.co_filename)
        function = _function(tree, code.co_qualname)
        module = compile(
            raw,
            code.co_filename,
            "exec",
            dont_inherit=True,
            optimize=sys.flags.optimize,
        )
        pending = [module]
        candidates = []
        while pending:
            current = pending.pop()
            if current.co_qualname == code.co_qualname:
                candidates.append(current)
            pending.extend(c for c in current.co_consts if type(c) is CodeType)
        identity = fingerprints(code)
        if len(candidates) != 1 or fingerprints(candidates[0]) != identity:
            raise Refusal("source_unverifiable")
        event = point["event"]
        nodes = _own_nodes(function)
        if event == "except":
            matches = [
                n
                for n in nodes
                if isinstance(n, ast.ExceptHandler)
                and n.type is not None
                and _dotted(n.type) == point["handler"]["source"]
            ]
            # except* has different semantics and is an explicit unsupported capability.
            if any(isinstance(n, ast.TryStar) for n in nodes):
                raise Refusal("unsupported_capability")
        elif event in ("before", "after"):
            operation = point["operation"]
            matches = [
                n
                for n in nodes
                if isinstance(n, ast.Assign)
                and len(n.targets) == 1
                and isinstance(n.targets[0], ast.Name)
                and n.targets[0].id == operation["assign_to"]
                and isinstance(n.value, ast.Await)
                and isinstance(n.value.value, ast.Call)
                and _dotted(n.value.value.func) == operation["call"]
            ]
        elif event == "location":
            location = point["location"]
            if location["source_digest"] != digest:
                raise Refusal("source_unverifiable")
            matches = [
                n
                for n in nodes
                if isinstance(
                    n,
                    (
                        ast.Assign,
                        ast.AnnAssign,
                        ast.AugAssign,
                        ast.Expr,
                        ast.Return,
                        ast.Raise,
                        ast.Assert,
                        ast.Pass,
                    ),
                )
                and (n.lineno, n.col_offset) == (location["line"], location["column"])
            ]
        else:
            raise Refusal("unsupported_capability")
        if len(matches) != 1:
            raise Refusal("operation_ambiguous" if matches else "operation_not_found")
        selected = matches[0]
        instructions = list(dis.get_instructions(code))
        if event == "after":
            name = point["operation"]["assign_to"]
            target = selected.targets[0]
            stores = [
                i
                for i, instruction in enumerate(instructions)
                if instruction.opname in {"STORE_FAST", "STORE_DEREF"}
                and instruction.argval == name
                and instruction.positions.lineno == target.lineno
                and instruction.positions.col_offset == target.col_offset
            ]
            # A store 3.13 fused with the next statement's first instruction on the same line
            # (`STORE_FAST_LOAD_FAST` in `x = await f(); y = x`) has no offset between the
            # assignment and that statement. Any fused copy refuses the whole point: a `finally`
            # body is compiled twice, and one copy can fuse while the other stays plain (a load
            # that may find the local unbound is `LOAD_FAST_CHECK`, which never fuses), so the
            # plain copies alone would miss every call down the fused path.
            if (
                not stores
                or any(i + 1 >= len(instructions) for i in stores)
                or any(
                    _fused_store(instruction, name, target.lineno)
                    for instruction in instructions
                )
            ):
                raise Refusal("source_unverifiable")
            # After attaches to the store edge, before any following jump label.
            offsets = tuple(instructions[i].offset for i in stores)
        elif event == "except":
            offsets = _handler_entry(instructions, selected)
        else:
            offsets = _start(instructions, selected)
        return Proof(code, digest, *identity, offsets, event)
    except Refusal:
        raise
    except (
        OSError,
        ValueError,
        SyntaxError,
        TypeError,
        KeyError,
        RecursionError,
        tokenize.TokenError,
    ):
        raise Refusal("source_unverifiable") from None


def prove_target(
    module: str, symbol: str, code_generation: tuple[int, int], at: str
) -> str | None:
    """Prove an interior point (`at`, the definition's selector as JSON) on the function native
    discovery found at `module`.`symbol`, by its code generation. `None` when proved, the reason
    when refused. Raises when nothing lasting was learned: the code changed since the look, or
    proving failed for another reason (out of memory, a host audit hook refusing a compile), so
    native selection selects again."""
    native = import_module("struct_sdk_native._native")
    function = native.selected_function(module, symbol, code_generation)
    original = native.original_code(function.__code__)
    try:
        prove(original, json.loads(at))
    except Refusal as error:
        return str(error.args[0])
    return None
