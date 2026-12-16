"""Target discovery against real modules loaded in this interpreter, including hostile ones.

Needs the compiled module. Skipped without it, unless CI says it must be there.
"""

import importlib
import inspect
import os
import subprocess
import sys
import textwrap
import types

import pytest

try:
    from struct_sdk_native import _native
except ImportError:
    _native = None

if _native is None or not hasattr(_native, "resolve_targets"):
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") or os.environ.get(
        "STRUCT_SDK_NATIVE_REQUIRE_COMPILED"
    ):
        raise RuntimeError("the compiled module with target discovery is required here")
    pytest.skip("needs the compiled module", allow_module_level=True)

BUDGET = 1_000_000

TARGETS = '''
import contextlib
import functools

from acme.other import helper, Declared


class Ran(AssertionError):
    pass


class Base:
    def inherited(self, x):
        return x


class Hostile(type):
    def __getattribute__(cls, name):
        raise Ran("metaclass getattribute")


class QueryService(Base):
    def count(self, limit, /, extra=1, *rest, flag=False, **more):
        total = limit
        def keep():
            return total
        return keep

    @staticmethod
    def build(a):
        return a

    @classmethod
    def make(cls, b):
        return b

    @property
    def prop(self):
        raise Ran("property getter")

    async def fetch(self, n):
        return n

    def items(self):
        yield 1

    class Inner:
        def deep(self, d):
            return d

        def one(self):
            return 1

        def two(self):
            return 2

        def three(self):
            return 3

    def uses_super(self):
        return super().inherited(1)


class Sub(Base):
    pass


class WithInner:
    class Inner:
        def deep(self, d):
            return d


class SubOfInner(WithInner):
    pass


class Shuffled(type):
    def mro(cls):
        return [Base, cls, object] if cls.__name__ == "Weird" else super().mro()


class Weird(metaclass=Shuffled):
    pass


class Guarded(metaclass=Hostile):
    def act(self, v):
        return v


def plain(a, b):
    c = a + b
    return c


def deco(f):
    @functools.wraps(f)
    def wrapper(*a, **k):
        return f(*a, **k)
    return wrapper


@deco
def decorated(z):
    return z


@contextlib.contextmanager
def scope(s):
    yield s


alias = plain
cached = functools.lru_cache(plain)
anonymous = lambda q: q
number = 3
Mapping = dict


def __getattr__(name):
    raise Ran(f"module __getattr__ for {name}")
'''

# Longer than the 4,096 bytes `identity.rs` keeps of a name.
LONG = "p" * 5000

TARGETS += f"""

@classmethod
def loose_class(cls, x):
    return x


@staticmethod
def loose_static(x):
    return x


def long_parameter({LONG}, short):
    return short


def long_local(short):
    {LONG} = short
    return {LONG}


def ordinary(short):
    kept = short
    return kept
"""

# More code slots than any budget these tests probe with.
SLOTS = 5000
TARGETS += "\n\ndef many_locals():\n" + "".join(f"    v{i} = {i}\n" for i in range(SLOTS))

# A name that isn't ASCII, beside two decoys of its UTF-8 length (5 bytes): one not ASCII, one
# ASCII. A scan looks ASCII keys up in place and copies the others.
TARGETS += """


def café(x):
    return x


cafè = 1
cafes = 2
"""

OTHER = '''
def helper(h):
    return h


class Declared:
    def method(self, m):
        return m
'''


@pytest.fixture(scope="module")
def acme(tmp_path_factory):
    root = tmp_path_factory.mktemp("targets")
    package = root / "acme"
    package.mkdir()
    (package / "__init__.py").write_text("")
    (package / "targets.py").write_text(textwrap.dedent(TARGETS))
    (package / "other.py").write_text(textwrap.dedent(OTHER))
    sys.path.insert(0, str(root))
    try:
        yield importlib.import_module("acme.targets")
    finally:
        sys.path.remove(str(root))
        for name in [name for name in sys.modules if name == "acme" or name.startswith("acme.")]:
            del sys.modules[name]


def resolve(*targets, budget=BUDGET):
    return _native.resolve_targets(list(targets), budget)


def one(symbol, module="acme.targets", budget=BUDGET):
    (found,) = resolve((module, symbol), budget=budget)
    return found


class TestFunctions:
    def test_a_method_has_its_parameters_in_order_and_its_locals_sorted(self, acme):
        found = one("QueryService.count")

        assert (found.state, found.kind, found.qualname) == ("function", "function", "QueryService.count")
        assert found.parameters == ["self", "limit", "extra", "flag", "rest", "more"]
        assert found.locals == ["extra", "flag", "keep", "limit", "more", "rest", "self", "total"]
        assert found.filename == acme.__file__
        assert found.first_line == acme.QueryService.count.__code__.co_firstlineno
        assert found.flags == acme.QueryService.count.__code__.co_flags
        assert found.code_generation[0] == id(acme.QueryService.count.__code__)

    def test_static_and_class_methods_unwrap_to_their_function(self, acme):
        static, klass = resolve(("acme.targets", "QueryService.build"), ("acme.targets", "QueryService.make"))

        assert (static.state, static.kind, static.parameters) == ("function", "staticmethod", ["a"])
        assert (klass.state, klass.kind, klass.parameters) == ("function", "classmethod", ["cls", "b"])

    def test_nested_classes_module_functions_and_super_users_bind(self, acme):
        deep, plain, sup = resolve(
            ("acme.targets", "QueryService.Inner.deep"),
            ("acme.targets", "plain"),
            ("acme.targets", "QueryService.uses_super"),
        )

        assert (deep.state, deep.parameters) == ("function", ["self", "d"])
        assert (plain.state, plain.locals) == ("function", ["a", "b", "c"])
        assert (sup.state, "__class__" in sup.locals) == ("function", True)

    def test_a_class_with_a_custom_metaclass_is_refused_without_running_it(self, acme):
        found = one("Guarded.act")

        assert found.state == "unsupported"
        assert "__getattribute__" in found.detail

    def test_the_same_code_has_the_same_generation_until_a_reload_replaces_it(self, acme):
        before = one("plain").code_generation
        again = one("plain").code_generation
        importlib.reload(acme)
        after = one("plain").code_generation

        assert before == again
        assert after != before


class TestSuspending:
    """What the lifecycle engine's discovery reports. The standalone pass refuses all of these."""

    @staticmethod
    def one(symbol, budget=BUDGET):
        (found,) = _native.resolve_targets([("acme.targets", symbol)], budget, True)
        return found

    @pytest.mark.parametrize(
        ("symbol", "flag", "parameters"),
        [
            ("QueryService.fetch", inspect.CO_COROUTINE, ["self", "n"]),
            ("QueryService.items", inspect.CO_GENERATOR, ["self"]),
        ],
    )
    def test_a_coroutine_or_generator_is_a_function_with_its_flag(self, acme, symbol, flag, parameters):
        found = self.one(symbol)

        assert (found.state, found.qualname, found.parameters) == ("function", symbol, parameters)
        assert found.flags & flag

    def test_a_standard_context_manager_resolves_to_the_generator_it_wraps(self, acme):
        found = self.one("scope")
        wrapped = acme.scope.__wrapped__

        assert (found.state, found.qualname, found.parameters) == ("function", "scope", ["s"])
        assert found.flags & inspect.CO_GENERATOR
        assert found.code_generation[0] == id(wrapped.__code__)
        assert _native.selected_function("acme.targets", "scope", found.code_generation) is wrapped

    def test_verifying_contextlib_is_charged_to_the_pass(self, acme):
        budget = next(b for b in range(1, 8 * len(sys.modules)) if one("plain", budget=b).state == "function")

        # Alone and over budget, a target is refused rather than deferred on every pass.
        short = self.one("scope", budget)
        assert short.state == "unsupported"
        assert "than one discovery pass may inspect" in short.detail
        enough = next(b for b in range(budget, 16 * len(sys.modules)) if self.one("scope", b).state == "function")
        assert enough > budget


class TestRefusals:
    @pytest.mark.parametrize(
        ("symbol", "state", "detail"),
        [
            ("QueryService.prop", "unsupported", "`QueryService.prop` is a `property`, not a Python function"),
            ("QueryService.fetch", "unsupported", "an async function or a generator"),
            ("QueryService.items", "unsupported", "an async function or a generator"),
            ("decorated", "unsupported", "holds `deco.<locals>.wrapper`"),
            # A verified context manager resolves to its generator, which only the lifecycle captures.
            ("scope", "unsupported", "an async function or a generator"),
            ("cached", "unsupported", "is a `functools._lru_cache_wrapper`, not a Python function"),
            ("anonymous", "unsupported", "holds `<lambda>`"),
            ("number", "unsupported", "is an `int`, not a Python function"),
            ("alias", "ambiguous", "`alias` is the function declared as `plain`; target that name"),
            ("helper", "ambiguous", "declared in another module"),
            ("Declared.method", "ambiguous", "declared in another module"),
            ("QueryService.inherited", "ambiguous", "inherited from `Base`"),
            ("QueryService.__init__", "ambiguous", "inherited from `object`"),
            ("Sub.inherited", "ambiguous", "`Sub.inherited` is inherited from `Base`"),
            ("SubOfInner.Inner.deep", "ambiguous", "inherited from `WithInner`"),
            ("Weird.inherited", "unsupported", "MRO does not start with itself"),
            ("Mapping.get", "unsupported", "is a builtin type, not a Python class"),
            ("plain.attribute", "unsupported", "is a `function`, not a class"),
            ("functools.partial", "unsupported", "is a `module`, not a class"),
            ("missing", "not_defined", "`missing` isn't defined yet"),
            ("QueryService.missing", "not_defined", "`missing` isn't defined yet"),
        ],
    )
    def test_what_isnt_one_plain_declaration_says_why(self, acme, symbol, state, detail):
        found = one(symbol)

        assert (found.state, found.parameters, found.code_generation) == (state, [], None)
        assert detail in found.detail

    def test_a_module_not_imported_is_not_loaded(self, acme):
        assert one("f", module="acme.never_imported").state == "module_not_loaded"

    def test_a_module_object_of_another_type_is_refused(self, acme):
        class Lazy(types.ModuleType):
            pass

        sys.modules["acme.lazy"] = Lazy("acme.lazy")
        try:
            found = one("f", module="acme.lazy")
        finally:
            del sys.modules["acme.lazy"]

        assert found.state == "unsupported"
        assert "not a plain module" in found.detail

    def test_a_name_that_isnt_ascii_is_found_beside_keys_of_its_length(self, acme):
        found, decoy = resolve(("acme.targets", "café"), ("acme.targets", "cafès"))

        assert (found.state, found.kind, found.qualname) == ("function", "function", "café")
        assert found.first_line == vars(acme)["café"].__code__.co_firstlineno
        assert decoy.state == "not_defined"

    def test_a_custom_key_in_a_namespace_makes_every_name_in_it_ambiguous(self, acme):
        class Key(str):
            pass

        vars(acme)[Key("other")] = 1
        try:
            absent, present = resolve(("acme.targets", "absent"), ("acme.targets", "plain"))
            elsewhere = one("helper", module="acme.other")
        finally:
            del vars(acme)["other"]

        assert (absent.state, present.state) == ("ambiguous", "ambiguous")
        assert "isn't a plain string" in present.detail
        assert elsewhere.state == "function"

    def test_a_custom_key_in_sys_modules_makes_every_module_ambiguous(self, acme):
        class Key(str):
            pass

        sys.modules[Key("acme.ghost")] = types.ModuleType("acme.ghost")
        try:
            loaded, absent = resolve(("acme.targets", "plain"), ("acme.never_imported", "f"))
        finally:
            del sys.modules["acme.ghost"]

        assert (loaded.state, absent.state) == ("ambiguous", "ambiguous")
        assert one("plain").state == "function"

    def test_a_static_method_around_something_else_is_refused(self, acme):
        acme.QueryService.odd = staticmethod(len)
        acme.QueryService.empty = staticmethod.__new__(staticmethod)
        try:
            odd, empty = resolve(("acme.targets", "QueryService.odd"), ("acme.targets", "QueryService.empty"))
        finally:
            del acme.QueryService.odd, acme.QueryService.empty

        assert (odd.state, empty.state) == ("unsupported", "unsupported")
        assert "around something other than a plain function" in odd.detail


class TestNoCodeRuns:
    def test_no_python_runs_and_no_audit_event_fires_during_a_pass(self, acme):
        targets = [
            ("acme.targets", symbol)
            for symbol in [
                "QueryService.count",
                "QueryService.prop",
                "Guarded.act",
                "missing",
                "QueryService.inherited",
                "decorated",
            ]
        ] + [("acme.never_imported", "f")]
        calls, events = [], []

        def profile(frame, event, arg):
            if event == "call":
                calls.append(frame.f_code.co_qualname)

        def audit(event, args):
            if recording:
                events.append(event)

        recording = False
        sys.addaudithook(audit)
        sys.setprofile(profile)
        try:
            recording = True
            found = _native.resolve_targets(targets, BUDGET)
            recording = False
        finally:
            sys.setprofile(None)

        assert calls == []
        assert events == []
        assert [result.state for result in found] == [
            "function",
            "unsupported",
            "unsupported",
            "not_defined",
            "ambiguous",
            "unsupported",
            "module_not_loaded",
        ]

    def test_a_pass_leaves_reference_counts_and_namespaces_as_they_were(self, acme):
        function = acme.QueryService.__dict__["count"]
        code = function.__code__
        namespace = dict(vars(acme))
        counts = (sys.getrefcount(function), sys.getrefcount(code), sys.getrefcount(acme.QueryService))

        resolve(("acme.targets", "QueryService.count"), ("acme.targets", "QueryService.build"))

        assert (sys.getrefcount(function), sys.getrefcount(code), sys.getrefcount(acme.QueryService)) == counts
        assert dict(vars(acme)) == namespace


class TestBudget:
    def test_a_pass_that_runs_out_defers_what_it_didnt_reach(self, acme):
        # The first target fits on its own; the second, in a larger module, then doesn't.
        targets = [("acme.other", "helper"), ("acme.targets", "plain")]
        outcomes = set()
        for budget in range(len(sys.modules), 8 * len(sys.modules) + 4 * len(vars(acme))):
            first, second = _native.resolve_targets(targets, budget)
            outcomes.add((first.state, second.state))
            if (first.state, second.state) == ("function", "deferred"):
                break

        assert ("function", "deferred") in outcomes

    def test_a_first_target_that_cannot_fit_is_refused_not_deferred_forever(self, acme):
        # Enough for `sys.modules`, never enough for the module after it.
        for budget in range(len(sys.modules), 4 * len(sys.modules)):
            found = one("plain", budget=budget)
            if "this target needs more" in (found.detail or ""):
                break

        assert found.state == "unsupported"
        assert "than one discovery pass may inspect" in found.detail

    def test_a_namespace_bigger_than_any_pass_may_scan_is_refused(self, acme):
        found = one("plain", budget=1)

        assert found.state == "unsupported"
        assert "more than one discovery pass may scan (1)" in found.detail

    def smallest_budget_for_plain(self, acme):
        for budget in range(1, 8 * len(sys.modules) + 4 * len(vars(acme))):
            if one("plain", budget=budget).state == "function":
                return budget
        raise AssertionError("no budget found `plain`")

    def test_targets_in_one_module_share_its_scans(self, acme):
        # The budget that resolves one module function, plus only the other functions' code slots,
        # resolves all of them, since they share `sys.modules` and the module's scan.
        budget = self.smallest_budget_for_plain(acme)
        # A context manager also pays for verifying `contextlib`, which its own test covers.
        functions = {
            name: value
            for name, value in vars(acme).items()
            if type(value) is types.FunctionType and value.__code__.co_name != "helper"
        }
        slots = sum(
            len(code.co_varnames) + len(code.co_cellvars) + len(code.co_freevars)
            for code in (function.__code__ for function in functions.values())
        )
        names = ["plain", *(name for name in functions if name != "plain")]

        found = resolve(*[("acme.targets", name) for name in names], budget=budget + slots)

        assert "deferred" not in {result.state for result in found}

    def test_a_function_with_more_slots_than_a_pass_may_inspect_is_refused(self, acme):
        budget = self.smallest_budget_for_plain(acme)
        assert budget < SLOTS

        found = one("many_locals", budget=budget)

        assert found.state == "unsupported"
        assert f"has {SLOTS} parameter and local slots" in found.detail

    def test_code_slots_are_charged_and_defer_what_does_not_fit(self, acme):
        scans = self.smallest_budget_for_plain(acme)
        # Over the function's slots, so it isn't refused, but short of them once the scans are paid.
        budget = SLOTS + scans // 2
        targets = [("acme.targets", "plain"), ("acme.targets", "many_locals")]

        short = _native.resolve_targets(targets, budget)
        enough = _native.resolve_targets(targets, SLOTS + 2 * scans)

        assert [result.state for result in short] == ["function", "deferred"]
        assert [result.state for result in enough] == ["function", "function"]

    def test_one_functions_slots_use_up_the_budget_for_the_next(self, acme):
        scans = self.smallest_budget_for_plain(acme)
        target = ("acme.targets", "many_locals")

        once = _native.resolve_targets([target, target], SLOTS + scans)
        twice = _native.resolve_targets([target, target], 2 * SLOTS + scans)

        assert [result.state for result in once] == ["function", "deferred"]
        assert [result.state for result in twice] == ["function", "function"]

    def test_a_first_target_deferred_behind_others_is_looked_up_again_alone(self, acme):
        # A missing sibling's search of `Base` runs before the walk reaches the nested class, whose
        # lookup includes its metaclass proof. The missing sibling finishes but spends enough
        # budget to defer the nested target, which only the first-target retry can resolve.
        first = ("acme.targets", "QueryService.Inner.deep")
        for budget in range(1, 8 * len(sys.modules) + 4 * len(vars(acme))):
            if one(first[1], budget=budget).state == "function":
                break

        sibling = ("acme.targets", "QueryService.missing")
        found, after = resolve(first, sibling, budget=budget)
        # The same walk with the target second, where nothing looks again: it is deferred.
        _, second = resolve(sibling, first, budget=budget)

        assert (found.state, after.state) == ("function", "not_defined")
        assert second.state == "deferred"


class TestDiscoveryOnRealModules:
    def test_discovery_selects_through_the_compiled_module(self, acme):
        from struct_sdk_native._native import Discovery

        def definition(symbol, name):
            return {
                "target": {"module": "acme.targets", "symbol": symbol},
                "at": {"event": "enter"},
                "capture": {"v": {"read": {"root": "args", "steps": [["key", name]]}, "type": "int"}},
                "emit": {"event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}},
            }

        offered = [
            ("count", True, [definition("QueryService.count", "nope"), definition("QueryService.count", "limit")]),
            ("alias", True, [definition("alias", "a")]),
            ("later", True, [definition("not_yet", "a")]),
        ]

        count, alias, later = Discovery().run(offered)

        assert (count.outcome, count.selected_index) == ("selected", 1)
        assert count.target.code_generation[0] == id(acme.QueryService.count.__code__)
        assert (alias.outcome, alias.code) == ("unavailable", "operation_ambiguous")
        assert (later.outcome, later.code) == ("pending", "pending_import")


def test_a_finalizer_during_shutdown_gets_a_refusal_not_an_abort(tmp_path):
    script = tmp_path / "shutdown.py"
    script.write_text(
        textwrap.dedent(
            """
            import os
            from struct_sdk_native._native import resolve_targets

            class Late:
                def __init__(self):
                    self.me = self
                def __del__(self, resolve=resolve_targets, write=os.write):
                    found = resolve([("os", "getcwd")], 1000)
                    # Builtins are gone by now, so no `str()`.
                    write(2, (found[0].state + ":" + found[0].detail).encode())

            class First:
                def __init__(self):
                    self.me = self
                def __del__(self, Late=Late):
                    Late()

            first = First()
            del first
            import gc
            gc.disable()
            """
        )
    )

    finished = subprocess.run(
        [sys.executable, str(script)], check=False, capture_output=True, text=True, timeout=60
    )

    assert finished.returncode == 0, finished.stderr
    assert "unsupported:the interpreter is shutting down" in finished.stderr


class TestModuleLevelDescriptors:
    def test_a_classmethod_in_a_module_is_refused_and_a_staticmethod_binds(self, acme):
        loose_class, loose_static = resolve(
            ("acme.targets", "loose_class"), ("acme.targets", "loose_static")
        )

        assert loose_class.state == "unsupported"
        assert "`classmethod` outside a class" in loose_class.detail
        assert (loose_static.state, loose_static.kind) == ("function", "staticmethod")


class TestUnreadableNames:
    def test_a_name_too_long_to_read_is_flagged_not_silently_absent(self, acme):
        parameter, local, ordinary = resolve(
            ("acme.targets", "long_parameter"),
            ("acme.targets", "long_local"),
            ("acme.targets", "ordinary"),
        )

        assert (parameter.state, parameter.parameters) == ("function", ["short"])
        assert (parameter.unreadable_parameters, parameter.unreadable_locals) == (True, True)
        assert (local.unreadable_parameters, local.unreadable_locals) == (False, True)
        assert (ordinary.unreadable_parameters, ordinary.unreadable_locals) == (False, False)

    def test_discovery_refuses_what_it_cannot_prove_and_binds_what_it_can(self, acme):
        from struct_sdk_native._native import Discovery

        def reading(name):
            return {
                "target": {"module": "acme.targets", "symbol": "long_parameter"},
                "at": {"event": "enter"},
                "capture": {"v": {"read": {"root": "args", "steps": [["key", name]]}, "type": "int"}},
                "emit": {"event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}},
            }

        long, other, short = Discovery().run(
            [
                ("long", True, [reading(LONG)]),
                ("other", True, [reading("absent")]),
                ("short", True, [reading("short")]),
            ]
        )

        assert (long.outcome, long.code) == ("unavailable", "unsupported_capability")
        assert (other.outcome, other.code) == ("unavailable", "unsupported_capability")
        assert short.outcome == "selected"


class TestInheritance:
    def test_an_mro_too_long_to_search_refuses_a_missing_name(self, acme):
        bases = [type(f"Empty{i}", (), {}) for i in range(64)]
        last = type("Last", (), {"act": lambda self: 1})
        acme.Child = type("Child", (*bases, last), {})
        try:
            found = one("Child.act")
        finally:
            del acme.Child

        assert found.state == "unsupported"
        assert "more than 64 classes in its MRO" in found.detail

    def test_many_inherited_names_share_one_scan_of_each_base(self, acme):
        methods = {f"m{i}": (lambda self: None) for i in range(2000)}
        acme.Big = type("Big", (), methods)
        acme.Small = type("Small", (acme.Big,), {})
        try:
            found = resolve(*[("acme.targets", f"Small.m{i}") for i in range(1000)], budget=100_000)
        finally:
            del acme.Small, acme.Big

        assert {result.state for result in found} == {"ambiguous"}
        assert "inherited from `Big`" in found[999].detail


def test_symbols_with_too_many_or_empty_parts_are_refused():
    deep, empty, huge = resolve(
        ("acme.targets", ".".join("abcdefghi")),
        ("acme.targets", "a..b"),
        ("acme.targets", ".".join(["a"] * 8192)),
    )

    assert (deep.state, empty.state, huge.state) == ("unsupported",) * 3
