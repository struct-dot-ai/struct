"""`Discovery.changed` against real CPython 3.12 watchers.

Each way a found or pending target can change under a settled pass is announced by a dict, type
or function watcher, and the next call says so without looking at any other target. The cases
CPython announces nothing for are pinned here too, as the accepted limits the selection page
lists.

Needs the compiled module. Skipped without it, unless CI says it must be there.
"""

import gc
import importlib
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

if _native is None or not hasattr(_native, "TargetWatch"):
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") or os.environ.get(
        "STRUCT_SDK_NATIVE_REQUIRE_COMPILED"
    ):
        raise RuntimeError("the compiled module with target watching is required here")
    pytest.skip("needs the compiled module", allow_module_level=True)

from typing import Any, NamedTuple

from struct_sdk_native._native import Discovery


class OfferedObservation(NamedTuple):
    """`(id, enabled, versions)`, as native discovery takes an offered Observation."""

    id: str
    enabled: bool
    versions: list[Any]

SOURCE = """
import functools
from contextlib import contextmanager


def logged(function):
    @functools.wraps(function)
    def wrapper(*args, **kwargs):
        return function(*args, **kwargs)

    return wrapper


def run(value):
    return value


class Base:
    def inherited(self, value):
        return value


class Other:
    pass


class Service(Base):
    def count(self, limit):
        return limit

    @staticmethod
    def build(value):
        return value


def decorated(value):
    return value


@contextmanager
def scope(value):
    yield value
"""


def offered(module: str, *symbols: str) -> list[OfferedObservation]:
    return [
        OfferedObservation(
            symbol,
            True,
            [
                {
                    "target": {"module": module, "symbol": symbol},
                    "at": {"event": "enter"},
                    "capture": {},
                    "emit": {
                        "event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}
                    },
                }
            ],
        )
        for symbol in symbols
    ]


@pytest.fixture
def app(tmp_path, monkeypatch):
    """A real module on disk, so it can be reloaded, imported under a name no other test uses."""
    name = f"_watched_{tmp_path.name.replace('-', '_')}"
    (tmp_path / f"{name}.py").write_text(SOURCE)
    monkeypatch.syspath_prepend(str(tmp_path))
    module = importlib.import_module(name)
    yield module
    sys.modules.pop(name, None)


class Looked(list):
    """Every target each native look is asked about, across the discoveries made since."""

    def __init__(self) -> None:
        super().__init__()
        self.discoveries: list[Any] = []

    def drain(self) -> "Looked":
        for discovery in self.discoveries:
            super().extend(discovery.looks())
        return self

    def clear(self) -> None:
        self.drain()
        super().clear()

    def __eq__(self, other: object) -> bool:
        return list(self.drain()) == other

    def __len__(self) -> int:
        self.drain()
        return super().__len__()

    def __iter__(self):
        self.drain()
        return super().__iter__()


@pytest.fixture
def looked(monkeypatch):
    """Every target each native look is asked about."""
    seen = Looked()
    native = Discovery

    def recording(*args: Any, **kwargs: Any) -> Any:
        discovery = native(*args, record_looks=True, **kwargs)
        seen.discoveries.append(discovery)
        return discovery

    monkeypatch.setitem(globals(), "Discovery", recording)
    return seen


def settled(module_name: str, *symbols: str) -> tuple[Discovery, list[OfferedObservation]]:
    discovery = Discovery()
    observations = offered(module_name, *symbols)
    discovery.run(observations)
    assert not discovery.changed()
    return discovery, observations


def outcome(discovery: Discovery, observations, symbol: str) -> str:
    reports = discovery.run(observations)
    return next(report for report in reports if report.observation_id == symbol).outcome


class TestAnnounced:
    """Each change is seen by the first call after it, and only its own target is looked at."""

    def test_module_function_rebound(self, app, looked):
        discovery, _ = settled(app.__name__, "run", "Service.count")
        looked.clear()

        exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        assert discovery.changed()
        assert looked == [[(app.__name__, "run")]]  # Only the target that looked `run` up.

    def test_code_object_replaced(self, app, looked):
        discovery, _ = settled(app.__name__, "run", "Service.count")
        looked.clear()

        def run(value):
            return value + 1

        app.run.__code__ = run.__code__
        assert discovery.changed()
        assert looked == [[(app.__name__, "run")]]

    def test_module_reloaded(self, app):
        discovery, observations = settled(app.__name__, "run", "Service.count")
        before = discovery.facts(app.__name__, "Service.count").code_generation

        importlib.reload(app)
        assert discovery.changed()
        discovery.run(observations)
        assert discovery.facts(app.__name__, "Service.count").code_generation != before
        assert not discovery.changed()

    def test_class_method_rebound(self, app, looked):
        discovery, _ = settled(app.__name__, "run", "Service.count")
        looked.clear()

        # Declared with the module's globals, so it is the module's own function, without
        # binding anything in the module itself.
        scope: dict = {}
        exec(  # noqa: S102
            "def count(self, limit):\n    return limit + 1\n", app.__dict__, scope
        )
        scope["count"].__qualname__ = "Service.count"
        app.Service.count = scope["count"]
        assert discovery.changed()
        assert looked == [[(app.__name__, "Service.count")]]

    def test_decorated_target_decorated_again(self, app, looked):
        discovery, observations = settled(app.__name__, "decorated", "run")
        assert outcome(discovery, observations, "decorated") == "selected"
        original = app.decorated

        app.decorated = app.logged(original)  # Wrapped by a patch: no longer bindable.
        assert discovery.changed()
        assert outcome(discovery, observations, "decorated") == "unavailable"
        assert not discovery.changed()

        # Decorated again: announced and looked at; still a wrapper, so no pass.
        looked.clear()
        app.decorated = app.logged(original)
        assert not discovery.changed()
        assert looked == [[(app.__name__, "decorated")]]
        app.decorated = original  # Unwrapped: bindable again.
        assert discovery.changed()
        assert outcome(discovery, observations, "decorated") == "selected"

    def test_module_imported_later_and_replaced_in_sys_modules(self, app, looked):
        name = app.__name__
        sys.modules.pop(name)
        discovery, observations = settled(name, "run")
        assert outcome(discovery, observations, "run") == "pending"
        looked.clear()

        assert not discovery.changed()
        sys.modules["_watched_unrelated"] = types.ModuleType("_watched_unrelated")
        try:
            assert not discovery.changed()  # Another module: the look is skipped entirely.
        finally:
            del sys.modules["_watched_unrelated"]
        assert looked == []

        sys.modules[name] = app
        assert discovery.changed()
        assert outcome(discovery, observations, "run") == "selected"
        assert not discovery.changed()

        replacement = types.ModuleType(name)
        exec(SOURCE, replacement.__dict__)  # noqa: S102
        sys.modules[name] = replacement
        assert discovery.changed()

    def test_name_defined_later_in_a_loaded_module(self, app):
        discovery, observations = settled(app.__name__, "late")
        assert outcome(discovery, observations, "late") == "pending"
        assert not discovery.changed()

        exec("def late(value):\n    return value\n", app.__dict__)  # noqa: S102
        assert discovery.changed()

    def test_bases_assigned_on_a_class_on_the_way(self, app):
        discovery, observations = settled(app.__name__, "Service.inherited")
        assert discovery.run(observations)[0].code == "operation_ambiguous"
        assert not discovery.changed()

        app.Service.__bases__ = (app.Other,)
        assert discovery.changed()
        assert discovery.run(observations)[0].code == "pending_import"
        assert not discovery.changed()
        # The type watcher is armed again by each look, so a second assignment is seen too.
        app.Service.__bases__ = (app.Base,)
        assert discovery.changed()

    def test_a_base_class_defining_the_name(self, app):
        discovery, observations = settled(app.__name__, "Service.missing")
        assert discovery.run(observations)[0].code == "pending_import"

        app.Base.missing = lambda self: None
        assert discovery.changed()

    def test_context_manager_wrapped_generator_given_other_code(self, app, looked):
        """`__wrapped__` reaches the generator a `contextlib` wrapper runs; its code is the
        target's, so assigning it is announced like the target's own `__code__`."""
        discovery, observations = settled(app.__name__, "scope", "run")
        assert outcome(discovery, observations, "scope") == "selected"
        before = discovery.facts(app.__name__, "scope")
        assert before.scope
        looked.clear()

        replacement: dict = {}
        exec(  # noqa: S102
            "def scope(value):\n    yield value + 0\n", app.__dict__, replacement
        )
        app.scope.__wrapped__.__code__ = replacement["scope"].__code__
        assert discovery.changed()
        assert looked == [[(app.__name__, "scope")]]
        discovery.run(observations)
        after = discovery.facts(app.__name__, "scope")
        assert after.scope and after.code_generation != before.code_generation
        assert not discovery.changed()

    def test_context_manager_rebound_to_its_bare_generator(self, app, looked):
        """The code generation stays the same; only `scope` tells the two apart."""
        discovery, observations = settled(app.__name__, "scope", "run")
        before = discovery.facts(app.__name__, "scope")
        looked.clear()

        app.scope = app.scope.__wrapped__
        assert discovery.changed()
        assert looked == [[(app.__name__, "scope")]]
        discovery.run(observations)
        after = discovery.facts(app.__name__, "scope")
        assert after.code_generation == before.code_generation and not after.scope
        assert not discovery.changed()

    def test_contextlib_driver_patched_under_a_context_manager_target(self, app, looked):
        """What verifying `contextlib` read is watched for the targets that relied on it."""
        import contextlib

        discovery, observations = settled(app.__name__, "scope", "run")
        driver = contextlib._GeneratorContextManager
        enter = driver.__dict__["__enter__"]
        looked.clear()
        try:
            driver.__enter__ = lambda self: enter(self)
            assert discovery.changed()
            assert looked == [[(app.__name__, "scope")]]
            assert outcome(discovery, observations, "scope") == "unavailable"
        finally:
            driver.__enter__ = enter
        assert discovery.changed()
        assert outcome(discovery, observations, "scope") == "selected"
        assert not discovery.changed()

    def test_every_discovery_hears_the_same_change(self, app):
        first, _ = settled(app.__name__, "run")
        second, _ = settled(app.__name__, "run")

        app.run = lambda value: value
        assert first.changed() and second.changed()


class TestReviewRound:
    """Cases the review bot found on 2026-11-14 (PR #5427)."""

    def test_bases_assigned_after_an_unrelated_class_attribute_is_seen(self, app):
        """The attribute set spends CPython's type notification; the next call arms it again and
        compares the MRO, so the later `__bases__` assignment is not missed."""
        discovery, observations = settled(app.__name__, "Service.missing")
        assert discovery.run(observations)[0].code == "pending_import"
        assert not discovery.changed()

        app.Service.cache = 1  # No target looked `cache` up; CPython's type notice is spent.
        app.Service.__bases__ = (app.Other,)  # CPython sends no type notice for this.
        app.Other.missing = lambda self: None  # A dictionary no look had read.
        assert discovery.changed()
        assert discovery.run(observations)[0].code == "operation_ambiguous"

    def test_a_refused_function_made_bindable_by_code_assignment_is_seen(self, app):
        original = app.run.__code__
        exec("run = lambda value: value", app.__dict__)  # noqa: S102 - the module's own lambda
        discovery, observations = settled(app.__name__, "run")
        assert outcome(discovery, observations, "run") == "unavailable"

        app.run.__code__ = original
        assert discovery.changed()
        assert outcome(discovery, observations, "run") == "selected"

    def test_names_no_target_looks_up_any_more_free_their_slots(self, app):
        discovery = Discovery()
        for round_ in range(30):
            discovery.run(
                offered(app.__name__, "run", *(f"missing{round_}_{i}" for i in range(100)))
            )
        targets, _, names, slots, _ = discovery.watch.stats()
        assert targets == 101
        assert names == 101 and slots <= 2 * 101  # Not 3,001 names ever looked up.

    def test_close_releases_what_discovery_kept_alive(self, tmp_path, monkeypatch):
        import gc
        import weakref

        name = "_watched_closed"
        module = types.ModuleType(name)
        sys.modules[name] = module
        discovery, _ = settled(name, "late")  # Pending: it reads the module dictionary.
        held = weakref.ref(module)
        del sys.modules[name], module
        gc.collect()
        assert held() is not None  # The watch holds the module and its dictionary.
        discovery.close()
        gc.collect()
        assert held() is None
        assert discovery.watch is None and not discovery.changed()
        discovery.run(offered(name, "late"))  # A pass after close watches nothing.
        assert discovery.watch is None


DESCRIPTORS = """
class Descriptor:
    def __get__(self, instance, owner=None):
        return None


class Meta(type):
    run = Descriptor()


class Guarded(metaclass=Meta):
    def run(self, value):
        return value


class NestMeta(type):
    pass


class Outer:
    class Inner(metaclass=NestMeta):
        def run(self, value):
            return value


class LookupMeta(type):
    def __getattribute__(cls, name):
        return type.__getattribute__(cls, name)


class Looked(metaclass=LookupMeta):
    def run(self, value):
        return value
"""


class TestReviewRoundSix:
    """Cases the review bot found on 2026-11-15 (PR #5427), each against real CPython."""

    @pytest.fixture
    def classes(self, app):
        exec(DESCRIPTORS, app.__dict__)  # noqa: S102
        return app

    def test_a_metaclass_descriptor_gaining_and_losing_set_is_seen(self, classes):
        discovery, observations = settled(classes.__name__, "Guarded.run")
        assert outcome(discovery, observations, "Guarded.run") == "selected"

        classes.Descriptor.__set__ = lambda self, instance, value: None
        assert discovery.changed()
        assert outcome(discovery, observations, "Guarded.run") == "unavailable"
        assert not discovery.changed() and not discovery.changed()
        del classes.Descriptor.__set__
        assert discovery.changed()
        assert outcome(discovery, observations, "Guarded.run") == "selected"

    def test_a_nested_class_metaclass_gaining_get_is_seen(self, classes):
        discovery, observations = settled(classes.__name__, "Outer.Inner.run")
        assert outcome(discovery, observations, "Outer.Inner.run") == "selected"

        classes.NestMeta.__get__ = lambda self, instance, owner=None: self
        assert discovery.changed()
        assert outcome(discovery, observations, "Outer.Inner.run") == "unavailable"

    def test_a_custom_metaclass_lookup_removed_after_a_refusal_is_seen(self, classes):
        classes.Looked.run  # noqa: B018 - exercises the custom lookup once.
        discovery, observations = settled(classes.__name__, "Looked.run")
        assert outcome(discovery, observations, "Looked.run") == "unavailable"

        del classes.LookupMeta.__getattribute__
        assert discovery.changed()
        assert outcome(discovery, observations, "Looked.run") == "selected"

    def test_recovery_from_a_registry_wide_refusal_is_seen(self, app):
        class Key(str):
            pass

        key = Key("_watched_custom_key")
        sys.modules[key] = types.ModuleType("_watched_custom_key")
        try:
            discovery, observations = settled(app.__name__, "run")
            assert discovery.run(observations)[0].code == "operation_ambiguous"
        finally:
            del sys.modules[key]
        assert discovery.changed()
        assert outcome(discovery, observations, "run") == "selected"

    def test_mro_changes_after_a_spent_type_notice_are_seen_however_many(self, app):
        """The recorded MRO tuple is held, so no later tuple can take its address however
        many `__bases__` assignments happen before the next call."""
        discovery, observations = settled(app.__name__, "Service.missing")
        app.Service.cache = 1
        for index in range(41):
            app.Service.__bases__ = (app.Other,) if index % 2 == 0 else (app.Base,)
        app.Other.missing = lambda self: None
        assert discovery.changed()
        assert discovery.run(observations)[0].code == "operation_ambiguous"


LAZY_SOURCE = "def run(value):\n    return value\n"


class TestReviewRoundSeven:
    """Findings of the adversarial review and the review bot on 2026-11-15 (PR #5427)."""

    @pytest.fixture
    def classes(self, app):
        exec(DESCRIPTORS, app.__dict__)  # noqa: S102
        return app

    def test_a_lazily_loaded_module_binds_once_its_body_runs(self, tmp_path, monkeypatch):
        import importlib.util
        import threading  # noqa: F401 - loaded already, as in a warmed-up process

        name = f"_watched_lazy_{tmp_path.name.replace('-', '_')}"
        (tmp_path / f"{name}.py").write_text(LAZY_SOURCE)
        monkeypatch.syspath_prepend(str(tmp_path))
        spec = importlib.util.find_spec(name)
        loader = importlib.util.LazyLoader(spec.loader)
        spec.loader = loader
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        try:
            loader.exec_module(module)
            discovery, observations = settled(name, "run")
            assert outcome(discovery, observations, "run") == "unavailable"
            assert module.run(1) == 1  # The first attribute runs the body: no `sys.modules` write.
            assert discovery.changed() or discovery.changed()
            assert outcome(discovery, observations, "run") == "selected"
        finally:
            sys.modules.pop(name, None)

    def test_a_counter_beside_many_refused_wrappers_costs_no_look(self, app, looked):
        """The ADR's promise: a counter or cache in a module global costs no look, also beside
        targets refused for what they are (here 300 `functools.lru_cache` wrappers)."""
        import functools

        for index in range(300):
            setattr(app, f"cached{index}", functools.lru_cache(lambda value: value))
        discovery, _ = settled(
            app.__name__, "run", *(f"cached{index}" for index in range(300))
        )
        looked.clear()
        for value in range(100):
            app.counter = value
        assert not discovery.changed()
        assert looked == []
        app.run = lambda value: value
        assert discovery.changed()

    def test_a_repaired_refused_target_is_seen_while_others_are_reported_every_pass(self, app):
        """The review's starvation probe: a refused target becomes a plain function while 256
        found targets get identical `__code__` assignments before every pass."""
        names = [f"f{index}" for index in range(256)]
        for name in names:
            exec(f"def {name}(value):\n    return value\n", app.__dict__)  # noqa: S102
        app.broken = 1  # Not a function: refused.
        discovery, _ = settled(app.__name__, *names, "broken")
        exec("def broken(value):\n    return value\n", app.__dict__)  # noqa: S102
        seen = []
        for _ in range(4):
            for name in names:
                function = getattr(app, name)
                function.__code__ = function.__code__.replace()  # Same code, a new object.
            seen.append(discovery.changed())
        assert True in seen[:2]

    @pytest.mark.parametrize("kind", ["staticmethod", "classmethod"])
    def test_code_assigned_on_a_wrapped_static_or_class_method_is_seen(self, app, kind):
        exec(  # noqa: S102
            f"class Wrapped:\n    @{kind}\n    def method(first, value=None):\n        return value\n",
            app.__dict__,
        )
        discovery, observations = settled(app.__name__, "Wrapped.method")
        assert outcome(discovery, observations, "Wrapped.method") == "selected"

        scope: dict = {}
        exec("def method(first, value=None, extra=None):\n    return value\n", app.__dict__, scope)  # noqa: S102
        code = scope["method"].__code__.replace(co_qualname="Wrapped.method")
        app.Wrapped.__dict__["method"].__func__.__code__ = code
        assert discovery.changed()

    def test_an_attribute_set_after_a_bases_change_looks_at_nothing(self, app, looked):
        discovery, observations = settled(app.__name__, "Service.missing")
        app.Service.__bases__ = (app.Other,)
        assert not discovery.changed()  # Still pending: a look, no pass.
        discovery.run(observations)  # Records the new MRO.
        assert not discovery.changed()
        looked.clear()
        app.Service.cache = 1
        assert not discovery.changed()
        assert looked == []

    def test_names_a_target_stopped_reading_are_freed(self, classes):
        reference = Discovery()
        reference.run(offered(classes.__name__, "Guarded.run"))
        discovery = Discovery()
        discovery.run(offered(classes.__name__, "Guarded.run"))
        # A pass looks only at what is new: `other`, in a look of its own.
        discovery.run(offered(classes.__name__, "Guarded.run", "Guarded.other"))
        discovery.run(offered(classes.__name__, "Guarded.run"))
        names, slots = discovery.watch.stats()[2:4]
        assert names == reference.watch.stats()[2]  # `other` is no longer looked up.
        assert slots - names == 2  # Its slots are free for reuse, not still linked.

    def test_a_released_dictionary_is_no_longer_watched(self, app, tmp_path):
        name = "_watched_released"
        other = types.ModuleType(name)
        exec("def run(value):\n    return value\n", other.__dict__)  # noqa: S102
        sys.modules[name] = other
        try:
            discovery = Discovery()
            discovery.run(offered(name, "run"))
            discovery.run(offered(app.__name__, "run"))  # `other` is no longer read.
            before = _native.TargetWatch.notes()
            for value in range(100):
                other.counter = value
            assert _native.TargetWatch.notes() == before
        finally:
            del sys.modules[name]

    def test_a_lost_callback_makes_every_target_owed_a_look(self, app, looked):
        inject = getattr(_native, "_watch_inject_loss", None)
        if inject is None:
            pytest.skip("needs the compiled module built with the adapter-test-surface feature")
        discovery, _ = settled(app.__name__, "run", "Service.count")
        looked.clear()
        inject()
        assert not discovery.changed()
        assert sorted(t for look in looked for t in look) == sorted(
            [(app.__name__, "run"), (app.__name__, "Service.count")]
        )
        assert discovery.unwatched == ()
        inject()
        discovery.changed()
        inject()
        discovery.changed()
        assert discovery.unwatched == ("incomplete",)  # Two calls in a row missed changes.
        discovery.changed()
        discovery.changed()
        assert discovery.unwatched == ()

    def test_a_change_from_one_discovery_is_not_hidden_from_another(self, app):
        first, _ = settled(app.__name__, "Service.missing")
        second, observations = settled(app.__name__, "Service.missing")
        app.Service.cache = 1
        app.Service.__bases__ = (app.Other,)
        app.Other.missing = lambda self: None
        assert second.changed()
        second.run(observations)  # Records its own new MRO.
        assert first.changed()

    def test_a_descriptor_type_with_too_long_an_mro_is_refused(self, app):
        exec(  # noqa: S102
            "class D0:\n    def __get__(self, instance, owner=None):\n        return None\n"
            + "".join(f"class D{i}(D{i - 1}):\n    pass\n" for i in range(1, 66))
            + "class LongMeta(type):\n    run = D65()\n"
            + "class Long(metaclass=LongMeta):\n    def run(self, value):\n        return value\n",
            app.__dict__,
        )
        discovery, observations = settled(app.__name__, "Long.run")
        (report,) = discovery.run(observations)
        assert report.outcome == "unavailable"

    def test_a_write_still_pending_after_two_looks_is_seen_once_applied(self, app):
        """A later dict watcher that lets two looks run before the write lands: the hit stays
        pending until the dictionary holds the new value."""
        import ctypes

        discovery, _ = settled(app.__name__, "run")
        inside: list[bool] = []
        callback = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
        )(lambda *args: inside.extend([discovery.changed(), discovery.changed()]) or 0)
        api = ctypes.pythonapi
        api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
        theirs = api.PyDict_AddWatcher(callback)
        try:
            api.PyDict_Watch(theirs, app.__dict__)
            exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        finally:
            api.PyDict_ClearWatcher(theirs)
        assert inside == [False, False]
        assert discovery.changed()


def _later_dict_watcher(dictionary, action):
    """Registers a dict watcher after Struct's, watching `dictionary`; its callback runs
    `action` before CPython applies the change. Returns a function that removes it."""
    import ctypes

    callback = ctypes.CFUNCTYPE(
        ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
    )(lambda *args: action() or 0)
    api = ctypes.pythonapi
    api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
    theirs = api.PyDict_AddWatcher(callback)
    api.PyDict_Watch(theirs, dictionary)

    def remove():
        api.PyDict_ClearWatcher(theirs)
        del callback_holder[:]

    callback_holder = [callback]
    return remove


class TestNotificationsAreDurable:
    """A notification is cleared only by observing the change it announced, never by a number of
    looks or by a pass that records again (review round 8)."""

    def test_a_rebind_survives_twelve_looks_made_before_it_lands(self, app):
        discovery, _ = settled(app.__name__, "run")
        inside: list[bool] = []
        degraded: list[tuple] = []

        def poll():
            for _ in range(12):
                inside.append(discovery.changed())
            degraded.append(discovery.unwatched)

        remove = _later_dict_watcher(app.__dict__, poll)
        try:
            exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        finally:
            remove()
        assert inside == [False] * 12
        assert degraded == [("incomplete",)]  # Pending past 8 looks: reported meanwhile.
        assert discovery.changed()

    def test_a_pass_recorded_before_a_rebind_lands_keeps_it_pending(self, app):
        discovery, observations = settled(app.__name__, "run")
        remove = _later_dict_watcher(app.__dict__, lambda: discovery.run(observations) and None)
        try:
            exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        finally:
            remove()
        assert discovery.changed()

    def test_a_write_survives_its_target_being_dropped_and_offered_again_before_it_lands(
        self, app
    ):
        """The pending write outlives the record that read it, as an orphan held until the
        write is observed."""
        discovery, observations = settled(app.__name__, "run")

        def drop_and_offer_again():
            discovery.run(offered(app.__name__, "Service.count"))
            discovery.run(observations)

        remove = _later_dict_watcher(app.__dict__, drop_and_offer_again)
        try:
            exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        finally:
            remove()
        assert discovery.changed()

    @pytest.mark.parametrize("close", [False, True])
    def test_a_replacement_no_key_covers_survives_its_reader_being_dropped_and_offered_again(
        self, app, close
    ):
        """A value replaced under an existing key, through a `str` subclass so no key covers it,
        while another program's watcher follows Struct's and, before the write lands, drops every
        target and offers this one again. On 3.14 the pending change (an unproven mark) has no reader in between, so it moves to an orphan that holds the
        dictionary. Reoffering adds a reader while the orphan keeps the mark: it is reported once,
        rediscovery selects the replacement, and the orphan's hold ends once the change counts. Closing the owner while it is pending ends the
        hold too. (On 3.12 and 3.13 the dictionary keeps one more reference after this sequence,
        from before this module existed.)"""
        from struct_sdk_native import _native

        class Key(str):
            pass

        scratch = {"__name__": app.__name__}
        exec("def run(value, extra=None):\n    return value\n", scratch)  # noqa: S102
        # Both functions' globals are the module's and both stay alive, so the dictionary's
        # reference count below changes only with what Struct holds.
        replacement = types.FunctionType(scratch["run"].__code__, app.__dict__, "run")
        previous = app.run
        unheld = sys.getrefcount(app.__dict__)
        discovery, observations = settled(app.__name__, "run")
        held = sys.getrefcount(app.__dict__)
        assert held == unheld + 1
        inside = {}

        def drop_all_and_offer_again():
            # The store in progress holds the dictionary too, so counts here are relative.
            inside["before"] = sys.getrefcount(app.__dict__)
            discovery.run([])
            # No target reads the dictionary now: only an orphan can still hold it.
            inside["no_reader"] = sys.getrefcount(app.__dict__)
            discovery.run(observations)
            inside["offered_again"] = sys.getrefcount(app.__dict__)
            inside["polls"] = [discovery.changed() for _ in range(3)]

        remove = _later_dict_watcher(app.__dict__, drop_all_and_offer_again)
        try:
            app.__dict__[Key("run")] = replacement
        finally:
            remove()
        assert app.run is not previous
        assert inside["polls"] == [False] * 3
        if sys.version_info >= (3, 14):
            # The table's reference moved to the orphan; without one this would be one less.
            assert inside["no_reader"] == inside["before"], inside
            assert inside["offered_again"] == inside["before"] + 1, inside
        if close:
            del discovery
            gc.collect()
            if sys.version_info >= (3, 14):
                assert sys.getrefcount(app.__dict__) == unheld
            return
        seen = []
        for _ in range(20):
            seen.append(discovery.changed())
            if seen[-1]:
                (selection,) = discovery.run(observations)
        assert seen.count(True) == 1, seen
        # Through 3.13 the version tag shows it at once; on 3.14 it is looked at after 8 calls,
        # 3 of them made inside the callback.
        if sys.version_info >= (3, 14):
            assert 0 < seen.index(True) <= 5, seen
        else:
            assert seen[0], seen
        (live,) = _native.resolve_targets([(app.__name__, "run")], 100_000)
        assert selection.outcome == "selected"
        assert tuple(selection.target.code_generation) == tuple(live.code_generation)
        assert discovery.unwatched == ()
        if sys.version_info >= (3, 14):
            assert sys.getrefcount(app.__dict__) == held

    def test_a_code_assignment_survives_a_pass_made_before_it_lands(self, app):
        import ctypes

        discovery, observations = settled(app.__name__, "run")
        callback = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)(
            lambda event, function, value: ((discovery.run(observations) and None) if event == 2 else None) or 0
        )
        theirs = ctypes.pythonapi.PyFunction_AddWatcher(callback)
        try:

            def run(value):
                return value + 1

            app.run.__code__ = run.__code__
        finally:
            ctypes.pythonapi.PyFunction_ClearWatcher(theirs)
        assert discovery.changed()

    def test_a_replacement_no_key_covers_is_seen_even_with_a_later_watcher(self, app):
        """A value replaced under an existing key, written through a `str` subclass so no key
        covers it, while another program's watcher follows Struct's, and a pass runs after every
        look that reports a change. Through 3.13 the version tag shows it applied at once. 3.14 has
        no tag, and the change moves neither the key table nor the entry count.
        After 8 pending looks, its targets are looked at on every look, so the
        ninth reports it, and watching is reported incomplete until it counts as applied at the
        sixteenth."""

        class Key(str):
            pass

        discovery, observations = settled(app.__name__, "run")
        scratch = {"__name__": app.__name__}
        exec("def run(value, extra=None):\n    return value\n", scratch)  # noqa: S102
        remove = _later_dict_watcher(app.__dict__, lambda: None)
        try:
            app.__dict__[Key("run")] = scratch["run"]
            seen, degraded = [], []
            for _ in range(20):
                seen.append(discovery.changed())
                degraded.append(discovery.unwatched)
                if seen[-1]:
                    discovery.run(observations)
        finally:
            remove()
        if sys.version_info < (3, 14):
            assert seen == [True] + [False] * 19
            assert degraded == [()] * 20
        else:
            assert seen == [False] * 8 + [True] + [False] * 11
            assert degraded == [()] * 8 + [("incomplete",)] * 7 + [()] * 5

    def test_a_cleared_dictionary_survives_looks_made_before_it_is_cleared(self):
        name = "_watched_cleared_durably"
        module = types.ModuleType(name)
        exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
        sys.modules[name] = module
        try:
            discovery, observations = settled(name, "run")
            inside: list[bool] = []
            remove = _later_dict_watcher(
                module.__dict__, lambda: inside.extend(discovery.changed() for _ in range(3))
            )
            try:
                module.__dict__.clear()
            finally:
                remove()
            assert inside == [False, False, False]
            assert discovery.changed()
            assert outcome(discovery, observations, "run") == "pending"
        finally:
            del sys.modules[name]

    def test_an_import_survives_a_look_made_before_sys_modules_holds_it(self, app):
        name = app.__name__
        sys.modules.pop(name)
        discovery, observations = settled(name, "run")
        inside: list[bool] = []
        remove = _later_dict_watcher(sys.modules, lambda: inside.append(discovery.changed()))
        try:
            sys.modules[name] = app
        finally:
            remove()
        assert inside == [False]
        assert discovery.changed()
        assert outcome(discovery, observations, "run") == "selected"

    def test_a_code_assignment_survives_looks_made_before_it_lands(self, app):
        import ctypes

        discovery, _ = settled(app.__name__, "run")
        inside: list[bool] = []
        callback = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)(
            lambda event, function, value: (inside.extend(discovery.changed() for _ in range(3)) if event == 2 else None) or 0
        )
        theirs = ctypes.pythonapi.PyFunction_AddWatcher(callback)
        try:

            def run(value):
                return value + 1

            app.run.__code__ = run.__code__
        finally:
            ctypes.pythonapi.PyFunction_ClearWatcher(theirs)
        assert inside == [False, False, False]
        assert discovery.changed()


class TestReviewRoundNine:
    """Findings of the review bot on 2026-11-15 04:38Z (PR #5427)."""

    def test_a_pending_write_in_a_dictionary_too_large_to_scan_stays_pending_then_is_looked_at(
        self, app, looked
    ):
        """A visibility check scans no more than one discovery pass may. Past that, the write is
        not taken as seen: it stays pending, and after `MAX_PENDING` calls its target is looked
        at on every call."""
        discovery, _ = settled(app.__name__, "run")
        for index in range(100_001):
            app.__dict__[f"g{index}"] = index  # No target looked these up: no look.
        assert not discovery.changed()
        looked.clear()
        exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        calls = [discovery.changed() for _ in range(12)]
        assert True in calls
        assert calls.index(True) >= 8  # Not seen early: the scan didn't run.
        assert discovery.unwatched == ("incomplete",)

    def test_past_the_orphan_cap_a_pending_change_is_dropped_counted_and_every_target_owed_a_look(
        self, app, looked
    ):
        """At the cap (`watch.rs:MAX_ORPHANS`, 1,024; lowered to 0 here through the adapter test
        surface) a new pending change is dropped, counted in `stats()`, and every target is owed
        a look, so the change is still seen."""
        set_cap = getattr(_native, "_watch_set_orphan_cap", None)
        if set_cap is None:
            pytest.skip("needs the compiled module built with the adapter-test-surface feature")
        discovery, _ = settled(app.__name__, "run")

        def drop():
            discovery.watch.retain([])  # The target's pending write would become an orphan.

        set_cap(0)
        try:
            remove = _later_dict_watcher(app.__dict__, drop)
            try:
                exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
            finally:
                remove()
        finally:
            set_cap(None)
        assert discovery.watch.stats()[4] == 1
        assert discovery.changed()  # Seen through the look every target was owed.

    def test_a_refusal_because_contextlib_cannot_be_verified_counts_every_key(self, monkeypatch):
        import contextlib

        name = "_watched_cm_library"
        module = types.ModuleType(name)
        exec(  # noqa: S102
            "from contextlib import contextmanager\n\n@contextmanager\ndef scope(value):\n    yield value\n",
            module.__dict__,
        )
        sys.modules[name] = module
        try:
            discovery, observations = settled(name, "scope")
            assert outcome(discovery, observations, "scope") == "selected"
            namespace = contextlib.__dict__
            before = len(namespace)
            # Plain names nothing looks up, past what one pass may scan: `contextlib` can't be
            # verified, so the target is refused.
            for index in range(100_001):
                namespace[f"_struct_filler_{index}"] = index
            try:
                # Writes to keys nothing looked up report nothing while the target is selected,
                # so a pass doesn't look at it again: a discovery with nothing watched yet does.
                discovery = Discovery()
                discovery.run(observations)
                assert outcome(discovery, observations, "scope") == "unavailable"
                assert not discovery.changed()
            finally:
                # `popitem` takes them off the end, which shrinks the table again. These are
                # writes to keys nothing looked up: only an every-key dependency sees them.
                while len(namespace) > before:
                    namespace.popitem()
            assert discovery.changed()
            assert outcome(discovery, observations, "scope") == "selected"
        finally:
            del sys.modules[name]


class TestReviewRoundTen:
    """Findings of the review bot on 2026-11-15 (PR #5427)."""

    def test_a_long_key_is_rejected_by_length_without_being_looked_up(self, app):
        """The callback runs inside the host's write. A key longer than every name looked up in
        that dictionary can't be one of them, so it is rejected before it is hashed. The cost per
        write is measured by the manual `scripts/live_watch_key_cost.py`."""
        discovery, _ = settled(app.__name__, "run")  # Held: dropping it stops the watch.
        lookups = getattr(_native, "_watch_name_lookups", None)
        before = lookups() if lookups else 0
        key = "k" * (2 * 1024 * 1024)
        for value in (object(), object()):
            app.__dict__[key] = value  # A real change: an event each time.
        if lookups:
            assert lookups() == before  # Never hashed.
            app.__dict__["x"] = 1
            assert lookups() == before + 1  # A short key is looked up.
            del app.__dict__["x"]
        del app.__dict__[key]
        assert not discovery.changed()  # Still watched, and neither key is any target's.

    def test_forgetting_targets_never_grows_the_free_slot_list(self, app):
        """Forgetting runs in paced batches with the GIL held. Growing the list of freed key slots
        there was an allocation of 1 KiB or more, which could first make the allocator merge every
        small block the earlier batches freed (0.3-2.4 ms for one batch of 64). Recording keeps
        room for every slot, so a forget only frees."""
        growths = getattr(_native, "_watch_free_list_growths", None)
        if growths is None:
            pytest.skip("needs the adapter test surface")
        symbols = [f"f{index}" for index in range(3_000)]
        exec("".join(f"def {symbol}(value):\n    return value\n" for symbol in symbols), app.__dict__)  # noqa: S102
        discovery, observations = settled(app.__name__, *symbols)
        before = growths()
        discovery.run(observations[:100])  # Forgets 2,900 targets, freeing their key slots.
        assert growths() == before
        assert outcome(discovery, observations[:100], "f0") == "selected"

    def test_a_long_key_still_counts_for_a_target_that_reads_every_key(self, app, looked):
        """The length check only skips the name map: a target whose refusal can come from any key
        is still looked at for a long one."""

        class Key(str):
            pass

        app.__dict__[Key("odd")] = 1
        discovery, observations = settled(app.__name__, "run")
        assert discovery.run(observations)[0].code == "operation_ambiguous"
        looked.clear()
        app.__dict__["k" * (2 * 1024 * 1024)] = 1
        assert not discovery.changed()
        assert looked == [[(app.__name__, "run")]]

    def test_one_scan_budget_covers_every_dictionary_in_a_call_and_the_rest_waits(self, app):
        """Two dictionaries of 60,000 keys each, each with a write to check: one call scans one
        (60,000 of its 100,000-key budget) and carries the other to the next call."""
        name = "_watched_second_large"
        other = types.ModuleType(name)
        exec("def run(value):\n    return value\n", other.__dict__)  # noqa: S102
        sys.modules[name] = other
        try:
            observations = offered(app.__name__, "run") + offered(name, "run")
            discovery = Discovery()
            discovery.run(observations)
            for module in (app, other):
                for index in range(60_000):
                    module.__dict__[f"g{index}"] = index  # No target looked these up: no look.
            assert not discovery.changed()
            for module in (app, other):
                exec("def run(value, extra=None):\n    return value\n", module.__dict__)  # noqa: S102
            # The native report, before any look: one dictionary checked per call.
            assert discovery.watch.changes() == [(app.__name__, "run")]
            assert discovery.watch.changes() == [(name, "run")]
            assert discovery.watch.changes() == []
        finally:
            del sys.modules[name]

    def test_a_registry_scan_that_does_not_fit_what_is_left_waits_for_the_next_call(self, app):
        later = "_watched_imported_after_a_large_scan"
        module = types.ModuleType(later)
        exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
        discovery = Discovery()
        discovery.run(offered(app.__name__, "run") + offered(later, "run"))
        for index in range(99_900 - len(app.__dict__)):
            app.__dict__[f"g{index}"] = index  # No target looked these up: no look.
        assert not discovery.changed()
        exec("def run(value, extra=None):\n    return value\n", app.__dict__)  # noqa: S102
        sys.modules[later] = module
        try:
            # About 99,900 of the budget go to `app`; `sys.modules` doesn't fit what is left.
            assert discovery.watch.changes() == [(app.__name__, "run")]
            assert discovery.watch.changes() == [(later, "run")]
        finally:
            del sys.modules[later]

    def test_a_descriptor_type_refused_for_its_mro_is_seen_once_the_mro_is_shortened(self, app):
        exec(  # noqa: S102
            "class D0:\n    def __get__(self, instance, owner=None):\n        return None\n"
            + "".join(f"class D{i}(D{i - 1}):\n    pass\n" for i in range(1, 66))
            + "class Short:\n    def __get__(self, instance, owner=None):\n        return None\n"
            + "class LongMeta(type):\n    run = D65()\n"
            + "class Long(metaclass=LongMeta):\n    def run(self, value):\n        return value\n",
            app.__dict__,
        )
        discovery, observations = settled(app.__name__, "Long.run")
        assert outcome(discovery, observations, "Long.run") == "unavailable"
        app.D65.__bases__ = (app.Short,)
        assert discovery.changed()
        assert outcome(discovery, observations, "Long.run") == "selected"

    def test_a_metaclass_refused_for_its_mro_is_seen_once_the_mro_is_shortened(self, app):
        exec(  # noqa: S102
            "class M0(type):\n    pass\n"
            + "".join(f"class M{i}(M{i - 1}):\n    pass\n" for i in range(1, 66))
            + "class Long(metaclass=M65):\n    def run(self, value):\n        return value\n",
            app.__dict__,
        )
        discovery, observations = settled(app.__name__, "Long.run")
        assert outcome(discovery, observations, "Long.run") == "unavailable"
        app.M65.__bases__ = (type,)
        assert discovery.changed()
        assert outcome(discovery, observations, "Long.run") == "selected"


class TestReviewRoundEleven:
    """Findings of the review bot on 2026-11-15 (PR #5427)."""

    def test_a_later_watcher_unwatching_during_a_pending_change_does_not_make_it_visible(self):
        """`PyDict_Unwatch` clears a watcher bit in the tag's low byte without changing the
        contents, so the version compared leaves those bits out."""
        import ctypes

        name = "_watched_unwatched_mid_change"
        module = types.ModuleType(name)
        exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
        sys.modules[name] = module
        try:
            discovery, observations = settled(name, "run")
            api = ctypes.pythonapi
            api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
            api.PyDict_Unwatch.argtypes = [ctypes.c_int, ctypes.py_object]
            theirs: list[int] = []
            inside: list[bool] = []

            def unwatch_and_poll(*args):
                api.PyDict_Unwatch(theirs[0], module.__dict__)
                inside.append(discovery.changed())
                return 0

            callback = ctypes.CFUNCTYPE(
                ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
            )(unwatch_and_poll)
            theirs.append(api.PyDict_AddWatcher(callback))
            try:
                api.PyDict_Watch(theirs[0], module.__dict__)
                module.__dict__.clear()
            finally:
                api.PyDict_ClearWatcher(theirs[0])
            assert inside == [False]
            assert discovery.changed()
            assert outcome(discovery, observations, "run") == "pending"
        finally:
            del sys.modules[name]

    def test_a_dictionary_that_stays_pending_cannot_keep_the_scan_budget(self, app):
        """Two 60,000-key modules. A write to the first stays in flight while the second's
        function is replaced: the first goes to the back once scanned, so the second is scanned
        by the next call."""
        name = "_watched_second_behind_a_pending_one"
        other = types.ModuleType(name)
        exec("def run(value):\n    return value\n", other.__dict__)  # noqa: S102
        sys.modules[name] = other
        try:
            observations = offered(app.__name__, "run") + offered(name, "run")
            discovery = Discovery()
            discovery.run(observations)
            for module in (app, other):
                for index in range(60_000):
                    module.__dict__[f"g{index}"] = index  # No target looked these up: no look.
            assert not discovery.changed()
            inside: list[bool] = []

            def replace_the_other_and_poll():
                exec("def run(value, extra=None):\n    return value\n", other.__dict__)  # noqa: S102
                inside.extend(discovery.changed() for _ in range(4))

            remove = _later_dict_watcher(app.__dict__, replace_the_other_and_poll)
            try:
                exec("def run(value):\n    return value\n", app.__dict__)  # noqa: S102
            finally:
                remove()
            assert True in inside[:2]
        finally:
            del sys.modules[name]


class TestReentrant:
    """A dict watcher runs before the change is applied. A look made from inside another
    watcher's callback, which runs after Struct's, sees the old value; the change must still be
    reported by the next call."""

    def test_a_look_from_a_later_watchers_callback_does_not_lose_the_change(self, app):
        import ctypes

        discovery, _ = settled(app.__name__, "run")
        inside: list[bool] = []
        callback = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
        )(lambda *args: inside.append(discovery.changed()) or 0)
        api = ctypes.pythonapi
        api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
        theirs = api.PyDict_AddWatcher(callback)
        try:
            api.PyDict_Watch(theirs, app.__dict__)
            app.run = lambda value: value
            assert inside == [False]  # The old function was still there.
            assert discovery.changed()
        finally:
            api.PyDict_ClearWatcher(theirs)

    def test_a_visible_change_is_looked_at_once_then_not_again(self, app, looked):
        """Once the change is observed it is cleared: no fixed echo of extra looks."""
        discovery, _ = settled(app.__name__, "run")
        looked.clear()

        app.run = types.FunctionType(app.run.__code__, app.__dict__, "run")
        assert not discovery.changed() and not discovery.changed() and not discovery.changed()
        assert looked == [[(app.__name__, "run")]]


class TestQuiet:
    """What costs no look, and what is announced but needs no pass."""

    def test_nothing_changed_looks_at_nothing(self, app, looked):
        discovery, _ = settled(app.__name__, "run", "Service.count", "late")
        looked.clear()

        assert not any(discovery.changed() for _ in range(5))
        assert looked == []

    def test_a_name_no_target_looked_up_costs_no_look(self, app, looked):
        """A counter or cache held in a module or class global, written every call."""
        discovery, _ = settled(app.__name__, "run", "Service.count", "Other.missing")
        looked.clear()

        for value in range(100):
            app.counter = value
            app.Service.cache = {value: value}
        del app.counter
        app.__dict__.update(counter=1, other=2)
        assert not discovery.changed()
        assert looked == []

    def test_a_name_a_target_looked_up_is_looked_at_with_only_its_targets(self, app, looked):
        discovery, _ = settled(app.__name__, "run", "Service.count", "Other.missing")
        looked.clear()

        # Another function object with the same code: a look and no pass. (Assigning the very
        # same object sends no event at all.)
        app.run = types.FunctionType(app.run.__code__, app.__dict__, "run")
        assert not discovery.changed()
        assert looked == [[(app.__name__, "run")]]
        looked.clear()
        service = app.Service  # On the way to `Service.count` only.
        del app.Service
        app.Service = service
        assert not discovery.changed()
        assert looked == [[(app.__name__, "Service.count")]]
        assert not discovery.changed()
        looked.clear()
        app.Other.missing = lambda self: None  # A name a pending target looked up.
        assert discovery.changed()
        assert looked == [[(app.__name__, "Other.missing")]]

    def test_an_update_naming_a_looked_up_key_is_seen(self, app):
        discovery, _ = settled(app.__name__, "run")

        app.__dict__.update(other=1, run=lambda value: value)
        assert discovery.changed()

    def test_a_cleared_dictionary_changes_every_name_in_it(self, looked):
        name = "_watched_cleared"
        module = types.ModuleType(name)
        exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
        sys.modules[name] = module
        try:
            discovery, _ = settled(name, "run")
            looked.clear()
            module.__dict__.clear()  # No key: every target that read it.
            assert discovery.changed()
            assert looked == [[(name, "run")]]
        finally:
            del sys.modules[name]

    def test_a_key_that_is_not_an_ascii_str_counts_as_every_name(self, app, looked):
        discovery, _ = settled(app.__name__, "run")
        looked.clear()

        app.__dict__[1] = "an int key"
        assert not discovery.changed()
        assert looked == [[(app.__name__, "run")]]
        looked.clear()
        app.__dict__["caf\u00e9"] = 1
        assert not discovery.changed()
        assert looked == [[(app.__name__, "run")]]

    def test_a_value_refused_for_what_it_is_depends_on_its_own_name_only(self, app, looked):
        """A wrapper, such as `functools.lru_cache`'s, is refused for the value at its name, so
        only that name matters: a counter written beside it costs no look."""
        app.decorated = app.logged(app.decorated)
        discovery, observations = settled(app.__name__, "decorated", "run")
        assert outcome(discovery, observations, "decorated") == "unavailable"
        looked.clear()

        for value in range(100):
            app.counter = value
        assert not discovery.changed()
        assert looked == []
        app.decorated = app.decorated.__wrapped__
        assert discovery.changed()

    def test_a_refusal_that_can_depend_on_any_key_is_looked_at_for_any_key(self, app, looked):
        """A key that isn't a plain string makes every name in that namespace ambiguous, so any
        write to it (removing that key, say) is a reason to look again."""

        class Key(str):
            pass

        app.__dict__[Key("odd")] = 1
        discovery, observations = settled(app.__name__, "run")
        assert discovery.run(observations)[0].code == "operation_ambiguous"
        looked.clear()

        app.counter = 1
        assert not discovery.changed()
        assert looked == [[(app.__name__, "run")]]
        for key in [key for key in app.__dict__ if type(key) is Key]:
            del app.__dict__[key]
        assert discovery.changed()

    def test_the_same_code_assigned_again_needs_no_pass(self, app):
        discovery, _ = settled(app.__name__, "run")

        app.run.__code__ = app.run.__code__
        assert not discovery.changed()

    def test_a_target_no_longer_offered_is_no_longer_watched(self, app, looked):
        discovery = Discovery()
        discovery.run(offered(app.__name__, "run", "Service.count"))
        discovery.run(offered(app.__name__, "run"))
        looked.clear()

        app.Service.count = lambda self, limit: limit
        assert not discovery.changed()
        assert looked == []

    def test_a_dropped_discovery_stops_watching(self, app):
        discovery, _ = settled(app.__name__, "Service.count")
        watch = discovery.watch
        assert watch is not None
        del discovery, watch
        survivor, _ = settled(app.__name__, "run")

        app.Service.count = lambda self, limit: limit
        assert survivor.watch.changes() == []


class TestNotAnnounced:
    """CPython announces none of these. Each is a documented limit: the next reconciliation
    for any other reason picks it up."""

    def test_a_modules_class_reassigned(self, app):
        discovery, _ = settled(app.__name__, "run")

        class Lazy(types.ModuleType):
            pass

        app.__class__ = Lazy
        try:
            assert discovery.watch.changes() == []
            assert not discovery.changed()
        finally:
            app.__class__ = types.ModuleType

    def test_a_context_manager_closure_cell_given_another_function(self, app):
        discovery, _ = settled(app.__name__, "scope")
        cell = app.scope.__closure__[0]
        original = cell.cell_contents
        replacement: dict = {}
        exec(  # noqa: S102
            "def scope(value):\n    yield value + 1\n", app.__dict__, replacement
        )
        cell.cell_contents = replacement["scope"]
        try:
            assert discovery.watch.changes() == []
            assert not discovery.changed()
        finally:
            cell.cell_contents = original

    def test_a_static_method_wrapper_initialized_again(self, app):
        discovery, _ = settled(app.__name__, "Service.build")
        wrapper = app.Service.__dict__["build"]

        def build(value):
            return value + 1

        build.__qualname__ = "Service.build"
        wrapper.__init__(build)
        assert discovery.watch.changes() == []

    def test_a_value_only_module_getattr_provides(self, app):
        """Discovery never calls ``__getattr__``, so such a target stays pending, and what the
        hook returns is never bound. Changing the hook's answer has nothing to announce."""
        discovery, observations = settled(app.__name__, "dynamic")
        answers = [app.run]
        app.__getattr__ = lambda name: answers[0]
        assert not discovery.changed()  # Announced, looked at, and still pending.
        assert outcome(discovery, observations, "dynamic") == "pending"
        answers[0] = app.Service.count
        assert discovery.watch.changes() == []


def _child(code: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-c", textwrap.dedent(code)],
        capture_output=True,
        text=True,
        check=False,
        env={**os.environ, "PYTHONPATH": os.pathsep.join(sys.path)},
        timeout=120,
    )


@pytest.mark.parametrize("kind", ["PyDict_AddWatcher", "PyType_AddWatcher", "PyFunction_AddWatcher"])
def test_with_no_watcher_slot_left_every_call_looks_at_every_target(kind):
    """CPython has eight watchers of each kind per interpreter. With all of one kind taken
    before the SDK asks, nothing is watched; each call checks at most 256 targets natively, so a
    change is seen within ceil(targets / 256) calls (the next call with this test's one target)."""
    result = _child(
        f"""
        import ctypes, sys, types
        callback = ctypes.CFUNCTYPE(ctypes.c_int)(lambda *a: 0)
        add = getattr(ctypes.pythonapi, "{kind}")
        taken = []
        while True:
            try:
                taken.append(add(callback))
            except RuntimeError:
                break
        # 3.13 reserves two dict watcher slots for its optimizer (`BUILTINS_WATCHER_ID`,
        # `GLOBALS_WATCHER_ID`), so a process gets six of those; 3.14 also reserves type watcher
        # slot 0 for it (`PyType_AddWatcher` starts at 1), so a process gets seven of those.
        free = 8
        if "{kind}" == "PyDict_AddWatcher" and sys.version_info >= (3, 13):
            free = 6
        if "{kind}" == "PyType_AddWatcher" and sys.version_info >= (3, 14):
            free = 7
        assert len(taken) == free, taken

        from struct_sdk_native._native import Discovery
        app = types.ModuleType("_full_app")
        exec("def run(value):\\n    return value\\n", app.__dict__)
        sys.modules["_full_app"] = app
        point = {{"target": {{"module": "_full_app", "symbol": "run"}}, "at": {{"event": "enter"}},
                 "capture": {{}}, "emit": {{"event": {{"name": "e", "attributes": {{}},
                 "severity": "info", "requires": []}}}}}}
        discovery = Discovery(record_looks=True)
        discovery.run([("run", True, [point])])
        assert discovery.watch.changes() is None
        kind = {{"PyDict_AddWatcher": "dict", "PyType_AddWatcher": "type"}}.get("{kind}", "function")
        assert kind in discovery.unwatched, discovery.unwatched
        discovery.looks()
        assert not discovery.changed() and [len(look) for look in discovery.looks()] == [1]
        exec("def run(value, other=None):\\n    return value\\n", app.__dict__)
        assert discovery.changed()
        # This test's ctypes callbacks don't outlive finalization; the SDK's own watchers stay.
        clear = getattr(ctypes.pythonapi, "{kind}".replace("Add", "Clear"))
        for id in taken:
            clear(id)
        print("ok")
        """
    )
    assert result.returncode == 0 and result.stdout.strip() == "ok", result.stderr


def test_a_watcher_registered_by_other_code_keeps_working():
    """The SDK takes one slot of each kind and leaves the others' callbacks alone."""
    result = _child(
        """
        import ctypes, sys, types
        seen = []
        callback = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_int, ctypes.py_object, ctypes.c_void_p, ctypes.c_void_p
        )(lambda event, d, k, v: seen.append(event) or 0)
        api = ctypes.pythonapi
        api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
        theirs = api.PyDict_AddWatcher(callback)
        from struct_sdk_native._native import Discovery
        app = types.ModuleType("_shared_app")
        exec("def run(value):\\n    return value\\n", app.__dict__)
        sys.modules["_shared_app"] = app
        api.PyDict_Watch(theirs, app.__dict__)
        point = {"target": {"module": "_shared_app", "symbol": "run"}, "at": {"event": "enter"},
                 "capture": {}, "emit": {"event": {"name": "e", "attributes": {},
                 "severity": "info", "requires": []}}}
        discovery = Discovery()
        discovery.run([("run", True, [point])])
        app.run = lambda value: value
        assert discovery.changed() and seen, seen
        api.PyDict_ClearWatcher(theirs)
        print("ok")
        """
    )
    assert result.returncode == 0 and result.stdout.strip() == "ok", result.stderr


def test_function_watcher_ignores_functions_it_was_not_asked_about(app):
    """The function watcher is called for every function the process creates or destroys, and
    returns at once for anything but a `__code__` assignment on a recorded function."""
    discovery, _ = settled(app.__name__, "run")

    def other(value):
        return value

    for _ in range(1000):
        (lambda: None)  # noqa: B018
    other.__code__ = app.Service.count.__code__
    assert discovery.watch.changes() == []


def test_a_watcher_registered_before_struct_takes_the_slower_path_on_314():
    """On 3.14 the watcher bits Struct's callback reads show the watchers still to run only when
    no other program's watcher ran first. Another program's dict
    watcher took a slot before Struct's and watches nothing else, so a replacement no key covers
    takes the slower path anyway: looked at after 8 calls, counted after 16. Through 3.13 the
    version tag shows it applied at once."""
    result = _child(
        """
        import ctypes, sys, types
        callback = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
        )(lambda *args: 0)
        theirs = ctypes.pythonapi.PyDict_AddWatcher(callback)
        assert theirs >= 0, theirs
        from struct_sdk_native._native import Discovery
        app = types.ModuleType("_first_app")
        exec("def run(value):\\n    return value\\n", app.__dict__)
        sys.modules["_first_app"] = app
        point = {"target": {"module": "_first_app", "symbol": "run"}, "at": {"event": "enter"},
                 "capture": {}, "emit": {"event": {"name": "e", "attributes": {},
                 "severity": "info", "requires": []}}}
        observations = [("run", True, [point])]
        discovery = Discovery()
        discovery.run(observations)
        assert not discovery.changed()

        class Key(str):
            pass

        scratch = {"__name__": "_first_app"}
        exec("def run(value, extra=None):\\n    return value\\n", scratch)
        app.__dict__[Key("run")] = scratch["run"]
        seen, degraded = [], []
        for _ in range(20):
            seen.append(discovery.changed())
            degraded.append(discovery.unwatched)
            if seen[-1]:
                discovery.run(observations)
        if sys.version_info < (3, 14):
            assert seen == [True] + [False] * 19, seen
            assert degraded == [()] * 20, degraded
        else:
            assert seen == [False] * 8 + [True] + [False] * 11, seen
            assert degraded == [()] * 8 + [("incomplete",)] * 7 + [()] * 5, degraded
        ctypes.pythonapi.PyDict_ClearWatcher(theirs)
        print("ok")
        """
    )
    assert result.returncode == 0 and result.stdout.strip() == "ok", result.stderr
