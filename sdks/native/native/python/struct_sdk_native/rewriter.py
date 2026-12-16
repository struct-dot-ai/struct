"""Physical insertion and exact-code undo, separate from logical lifecycle publication."""

from __future__ import annotations

import dis
import json
import sys
from collections.abc import Callable
from dataclasses import dataclass
from types import CodeType, FunctionType
from typing import Any, cast

from .monitoring import code_changed, rewriter_created
from .source_proof import Proof, Refusal, prove

# The reasons a target's proof, assembly or registration can refuse it with. Any other failure
# says nothing about the target, so it fails the whole change (and is never formatted: a host's
# exception can carry application data). Only a `Refusal` carries one: Python's own, or a native
# refusal turned into one where Struct's native call returns (`_native`). A host's exception with
# the same text (an audit hook on `__code__`, say) is never one.
TARGET_REASONS = frozenset(
    {
        "source_unverifiable",
        "code_changed",
        "code_ownership_lost",
        "limit_exceeded",
        "capacity_rejected",
        "unsupported_capability",
    }
)


def target_reason(error: BaseException) -> str | None:
    """The refusal reason `error` gives for a target, or None if it isn't one."""
    if type(error) is not Refusal or not error.args:
        return None
    reason = error.args[0]
    return reason if type(reason) is str and reason in TARGET_REASONS else None


def _native(call: Callable[..., Any], *args: Any) -> Any:
    """Calls one of Struct's native functions, in which no host code runs. Native refuses with a
    plain `ValueError` naming the reason; that one, and only that one, becomes a `Refusal`."""
    try:
        return call(*args)
    except ValueError as error:
        reason = error.args[0] if type(error) is ValueError and len(error.args) == 1 else None
        if type(reason) is str and reason in TARGET_REASONS:
            raise Refusal(reason) from None
        raise


# A refused target: its module, symbol and the code generation it was selected at, and why.
RefusedTarget = tuple[str, str, Any, str]


class TargetsRefused(Refusal):
    """Some functions can't be proved or rewritten. Nothing was assigned; every other function
    assembled. ``targets`` names each interior target of a refused function, with its reason."""

    def __init__(self, targets: list[RefusedTarget]) -> None:
        super().__init__("targets_refused")
        self.targets = targets


def insert(original: CodeType, points: dict[str, Proof], callback: Any) -> CodeType:
    """Assemble through bytecode's jump/exception-table and stack-size machinery."""
    from bytecode import Bytecode, Instr

    abstract = Bytecode.from_code(original)
    physical = [i for i in dis.get_instructions(original) if i.opname != "EXTENDED_ARG"]
    indexes = [
        i for i, instruction in enumerate(abstract) if isinstance(instruction, Instr)
    ]
    if len(physical) != len(indexes) or any(
        physical[n].opname != cast(Instr, abstract[i]).name
        for n, i in enumerate(indexes)
    ):
        raise Refusal("source_unverifiable")
    offsets = {instruction.offset: indexes[n] for n, instruction in enumerate(physical)}
    additions: dict[int, list[Instr]] = {}
    for selector, proof in points.items():
        if proof.original is not original:
            raise Refusal("code_changed")
        for offset in proof.offsets:
            instruction_index = offsets[offset]
            index = instruction_index + (proof.event == "after")
            instructions = additions.setdefault(index, [])
            location = cast(Instr, abstract[instruction_index]).location
            # `CALL` takes the callable and a NULL self below its arguments: NULL first on
            # 3.12 (`method, callable`), the callable first on 3.13 (`callable, self_or_null`).
            null = Instr("PUSH_NULL", location=location)
            target = Instr("LOAD_CONST", callback, location=location)
            instructions.extend(
                [
                    *((null, target) if sys.version_info < (3, 13) else (target, null)),
                    Instr("LOAD_CONST", cast(Any, original), location=location),
                    Instr("LOAD_CONST", proof.event, location=location),
                    Instr("LOAD_CONST", selector, location=location),
                    Instr("CALL", 3, location=location),
                    Instr("POP_TOP", location=location),
                ]
            )
    for index in sorted(additions, reverse=True):
        abstract[index:index] = additions[index]
    rewritten = _assemble(abstract, original)
    # Native prepared slots are valid only if assembly preserved their exact layout.
    for name in (
        "co_argcount",
        "co_posonlyargcount",
        "co_kwonlyargcount",
        "co_nlocals",
        "co_varnames",
        "co_cellvars",
        "co_freevars",
        "co_flags",
    ):
        if getattr(original, name) != getattr(rewritten, name):
            raise Refusal("source_unverifiable")
    return rewritten


# A bounded convergence guard: refusal is safe if a large transform cannot settle.
MAX_JUMP_PASSES = 64


def _assemble(abstract: Any, original: CodeType) -> CodeType:
    """`abstract.to_code()`, with the original's local-variable order kept.

    `bytecode` numbers locals by their first use in its block order. On CPython 3.13 that can differ
    from the compiler's order: a `finally` body compiled twice (`try: y = f()`, then a
    `finally` with `body = await g()` and `copy = y` on separate lines) comes back as
    `copy, body, y` instead of `y, body, copy`. A renumbered layout invalidates native's prepared
    slots, so the check in `insert` would refuse. Seeding the converter with `co_varnames` keeps every local index; the
    tested separate-lines `finally` function also reassembles byte for byte, which is not a general
    guarantee (the converter still rebuilds constants and names). The converter is `bytecode`'s own
    (the version is pinned exactly); `insert` still compares the layout afterwards.
    """
    from bytecode import ControlFlowGraph
    from bytecode.concrete import _ConvertBytecodeToConcrete

    try:
        cfg = ControlFlowGraph.from_bytecode(abstract)
        stacksize = cfg.compute_stacksize(
            check_pre_and_post=True, compute_exception_stack_depths=True
        )
        converter = _ConvertBytecodeToConcrete(cfg.to_bytecode())
        for name in original.co_varnames:
            converter.add_varname(name)
        concrete = converter.to_concrete_bytecode(
            compute_jumps_passes=MAX_JUMP_PASSES, compute_exception_stack_depths=False
        )
    except RecursionError:
        raise
    except (RuntimeError, ValueError, TypeError, IndexError, KeyError) as error:
        # `bytecode`'s own validation and convergence failures (jumps that don't settle within
        # `MAX_JUMP_PASSES`, a stack that can't be sized), in pure computation where no host code
        # runs: this function can't be rewritten. An allocation failure (`MemoryError`) or a
        # recursion limit says nothing lasting and fails the whole change, which is retried.
        raise Refusal("source_unverifiable") from error
    # Building the code object runs the host's `code.__new__` audit hooks: what they (or a failed
    # allocation) raise fails the whole change, which is retried, never a refusal of this function.
    return concrete.to_code(stacksize=stacksize, compute_exception_stack_depths=False)


@dataclass
class Patch:
    function: FunctionType
    original: CodeType
    previous: CodeType
    rewritten: CodeType
    selectors: frozenset[str]

    def undo(self) -> bool:
        """Preserve foreign edits visible before undo; see the documented setter audit limitation."""
        if self.function.__code__ is self.rewritten:
            # Before, for an assignment that is interrupted; after, because the setter's audit
            # hooks run first and one of them may drain another lifecycle against the old code.
            code_changed()
            try:
                self.function.__code__ = self.previous
            finally:
                code_changed()
        return self.function.__code__ is not self.rewritten


class CodeOwner:
    """One lifecycle owns a target's physical rewrite. Observation owners share that rewrite.

    The staged journal exists before setters/audit hooks can run. A failed undo remains retryable.
    Different lifecycle engines must not silently replace each other's callback constants.
    """

    def __init__(self, native: Any, monitor: Any, budget: int) -> None:
        self.native = native
        self.monitor = monitor
        self.budget = budget
        self.active: dict[FunctionType, Patch] = {}
        self.staged: list[Patch] = []
        rewriter_created(self)

    def stage(
        self, observations: Any, allowed: Callable[[], bool] = lambda: True
    ) -> None:
        """Assemble every desired function's rewrite, then assign them all.

        A function that can't be proved, assembled or registered (`TARGET_REASONS`) is refused on
        its own: the others still assemble, and then `TargetsRefused` names each interior target
        of a refused function, so the installer can install the rest without them. No setter runs
        unless every function assembled. Anything else fails the whole change.
        """
        if not self.rollback():
            raise Refusal("cleanup_pending")
        desired: dict[FunctionType, tuple[CodeType, CodeType, dict[str, Proof]]] = {}
        # Each function's interior targets, in the order first seen, and the functions refused.
        targets: dict[FunctionType, list[tuple[str, str, Any]]] = {}
        refused: dict[FunctionType, str] = {}
        unresolved: list[RefusedTarget] = []
        for observation in observations:
            selector = observation.plan.interior
            if selector is None or not observation.enabled:
                continue
            target = (
                observation.plan.module,
                observation.plan.symbol,
                observation.code_generation,
            )
            try:
                function = _native(self.native.selected_function, *target)
            except Refusal as error:
                reason = target_reason(error)
                if reason is None:
                    raise
                if (*target, reason) not in unresolved:
                    unresolved.append((*target, reason))
                continue
            named = targets.setdefault(function, [])
            if target not in named:
                named.append(target)
            if function in refused:
                continue
            try:
                current = function.__code__
                original = _native(self.native.original_code, current)
                known = self.active.get(function)
                if current is not original and (
                    known is None or current is not known.rewritten
                ):
                    raise Refusal("code_ownership_lost")
                if known is not None and current is not known.rewritten:
                    raise Refusal("code_changed")
                _, previous, points = desired.setdefault(
                    function, (original, current, {})
                )
                if current is not previous:
                    raise Refusal("code_changed")
                if selector not in points:
                    points[selector] = prove(original, json.loads(selector))
            except Refusal as error:
                reason = target_reason(error)
                if reason is None:
                    raise
                refused[function] = reason
                desired.pop(function, None)
        # Assemble everything first. No setter runs unless every function assembled.
        for function, (original, previous, points) in desired.items():
            if not allowed():
                raise Refusal("code_changed")
            known = self.active.get(function)
            try:
                if function.__code__ is not previous:
                    raise Refusal("code_changed")
                if known is not None and known.selectors == frozenset(points):
                    continue
                rewritten = insert(original, points, self.monitor.on_point)
                charge = code_bytes(original) + code_bytes(rewritten)
                _native(
                    self.native.register_rewrite, original, rewritten, charge, self.budget
                )
            except Refusal as error:
                reason = target_reason(error)
                if reason is None:
                    raise
                refused[function] = reason
                continue
            self.staged.append(
                Patch(function, original, previous, rewritten, frozenset(points))
            )
        if refused or unresolved:
            raise TargetsRefused(
                unresolved
                + [
                    (*target, reason)
                    for function, reason in refused.items()
                    for target in targets[function]
                ]
            )
        self._desired = set(desired)
        for patch in self.staged:
            if not allowed() or patch.function.__code__ is not patch.previous:
                raise Refusal("code_changed")
            code_changed()
            try:
                patch.function.__code__ = patch.rewritten
            finally:
                code_changed()
            if patch.function.__code__ is not patch.rewritten:
                raise Refusal("code_changed")

    def expected_codes(self) -> list[tuple[CodeType, CodeType]]:
        patches = dict(self.active)
        patches.update((patch.function, patch) for patch in self.staged)
        return [(patches[f].original, patches[f].rewritten) for f in self._desired]

    def committed_codes(self) -> list[CodeType]:
        """Keep these monitoring masks until replacement publication can no longer roll back."""
        return [patch.rewritten for patch in self.active.values()]

    def commit(self) -> None:
        for patch in self.staged:
            patch.previous = patch.original
            self.active[patch.function] = patch
        self.staged.clear()
        for function, patch in list(self.active.items()):
            if function not in self._desired:
                # Retirement restores the actual original, not an older Struct generation.
                patch.previous = patch.original
                if patch.undo():
                    del self.active[function]
        self.native.prune_rewrites()

    def rollback(self) -> bool:
        remaining = []
        for patch in reversed(self.staged):
            try:
                if not patch.undo():
                    remaining.append(patch)
            except BaseException:  # noqa: BLE001 — host audit failures must leave retryable inert cleanup
                remaining.append(patch)
        self.staged = list(reversed(remaining))
        self.native.prune_rewrites()
        return not self.staged

    def close(self) -> bool:
        complete = self.rollback()
        for function, patch in list(self.active.items()):
            try:
                patch.previous = patch.original
                if patch.undo():
                    del self.active[function]
                else:
                    complete = False
            except BaseException:  # noqa: BLE001 — host audit failures must leave retryable inert cleanup
                complete = False
        self.native.prune_rewrites()
        if complete:
            self._desired = set()
        return complete


def code_bytes(code: CodeType) -> int:
    """Conservative retained-code charge, including owned constants and source tables."""
    seen: set[int] = set()
    pending: list[Any] = [code]
    total = 0
    while pending:
        value = pending.pop()
        if id(value) in seen:
            continue
        seen.add(id(value))
        total += sys.getsizeof(value)
        if type(value) is CodeType:
            pending.extend(
                getattr(value, name)
                for name in (
                    "co_code",
                    "co_consts",
                    "co_linetable",
                    "co_exceptiontable",
                    "co_names",
                    "co_varnames",
                    "co_cellvars",
                    "co_freevars",
                    "co_name",
                    "co_qualname",
                    "co_filename",
                )
            )
        elif type(value) in (tuple, frozenset):
            pending.extend(value)
    return total
