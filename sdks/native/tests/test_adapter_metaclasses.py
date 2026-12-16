"""Metaclasses are judged by lookup behavior, without executing that behavior."""

import gc
import sys
import types

import pytest
from test_adapter_targets import BUDGET, _native

SOURCE = """
from abc import ABC
from enum import Enum
from typing import Protocol

class Abstract(ABC):
    def act(self, x): return x + 1
    @staticmethod
    def static(x): return x + 2
    @classmethod
    def make(cls, x): return x + 3
    class Inner(ABC):
        def act(self, x): return x + 4

class Choice(Enum):
    ONE = 1
    def act(self, x): return x + 1

class Contract(Protocol):
    def act(self, x): return x + 1

calls = []
class Fallback(type):
    def __getattr__(cls, name):
        calls.append(name)
        raise AssertionError("missing attribute hook ran")

class Model(metaclass=Fallback):
    def act(self, x): return x + 1
    @staticmethod
    def static(x): return x + 2
    @classmethod
    def make(cls, x): return x + 3

class Child(Model): pass

class ExplicitDefault(Fallback):
    __getattribute__ = type.__getattribute__
    mro = type.mro
class Explicit(metaclass=ExplicitDefault):
    def act(self, x): return x

class MagicShadow(type):
    @property
    def __getattr__(cls):
        calls.append("magic descriptor")
        raise AssertionError("magic descriptor ran")
class Magic(metaclass=MagicShadow):
    def __getattr__(self, name): return name

class Redirect(Fallback):
    def __getattribute__(cls, name):
        calls.append(name)
        raise AssertionError("getattribute ran")

class Guarded(metaclass=Redirect):
    def act(self, x): return x

class ShadowMeta(Fallback):
    @property
    def act(cls):
        calls.append("descriptor")
        raise AssertionError("descriptor ran")

class Shadow(metaclass=ShadowMeta):
    def act(self, x): return x
    def other(self, x): return x

class ShadowChildMeta(ShadowMeta): pass
class InheritedShadow(metaclass=ShadowChildMeta):
    def act(self, x): return x

class NonData:
    def __get__(self, instance, owner):
        calls.append("nondata")
        raise AssertionError("nondata ran")

class NonDataMeta(type):
    act = NonData()

class NonDataShadow(metaclass=NonDataMeta):
    def act(self, x): return x

class DescriptorMeta(type):
    def __get__(cls, instance, owner):
        calls.append("class descriptor")
        raise AssertionError("class descriptor ran")

class Outer:
    class Inner(metaclass=DescriptorMeta):
        def act(self, x): return x

class ModuleClass(metaclass=DescriptorMeta):
    def act(self, x): return x

class CustomMro(type):
    def mro(cls): return type.mro(cls)
class Ordered(metaclass=CustomMro):
    def act(self, x): return x

class Base:
    def act(self, x): return x - 1
class Reorder(type):
    def mro(cls): return [Base, cls, object]
class Reordered(metaclass=Reorder):
    def act(self, x): return x
del Reorder.mro
"""


@pytest.fixture
def model_module():
    module = types.ModuleType("metaclass_targets")
    exec(compile(SOURCE, "metaclass_targets.py", "exec"), vars(module))  # noqa: S102 — fixed fixture
    sys.modules[module.__name__] = module
    try:
        yield module
    finally:
        del sys.modules[module.__name__]


def discover(*symbols, budget=BUDGET):
    return _native.resolve_targets(
        [("metaclass_targets", symbol) for symbol in symbols], budget
    )


def test_ordinary_declarations_with_metaclasses_and_fallbacks_bind(model_module):
    symbols = [
        "Abstract.act",
        "Abstract.static",
        "Abstract.make",
        "Abstract.Inner.act",
        "Choice.act",
        "Contract.act",
        "Model.act",
        "Model.static",
        "Model.make",
        "NonDataShadow.act",
        "ModuleClass.act",
        "Shadow.other",
        "Explicit.act",
    ]
    found = discover(*symbols)
    assert [(f.state, f.qualname) for f in found] == [("function", s) for s in symbols]
    assert model_module.calls == []


@pytest.mark.parametrize(
    ("symbol", "state", "reason"),
    [
        ("Guarded.act", "unsupported", "__getattribute__"),
        ("Shadow.act", "unsupported", "data descriptor"),
        ("InheritedShadow.act", "unsupported", "data descriptor"),
        ("Outer.Inner.act", "unsupported", "descriptor"),
        ("Ordered.act", "unsupported", "mro"),
        ("Reordered.act", "unsupported", "MRO"),
        ("Child.act", "ambiguous", "inherited"),
        ("Model.missing", "unsupported", "__getattr__"),
        ("Magic.__getattr__", "unsupported", "data descriptor"),
    ],
)
def test_unprovable_targets_refuse_without_running_hooks(
    model_module, symbol, state, reason
):
    (found,) = discover(symbol)
    assert found.state == state
    assert reason in found.detail
    assert model_module.calls == []


def test_no_python_or_audit_callbacks_during_metaclass_discovery(model_module):
    targets = [
        ("metaclass_targets", name)
        for name in (
            "Abstract.act",
            "Model.act",
            "Model.missing",
            "Guarded.act",
            "Shadow.act",
            "Outer.Inner.act",
            "Reordered.act",
        )
    ]
    calls, events = [], []
    recording = False

    def audit(event, args):
        if recording:
            events.append(event)

    def profile(frame, event, arg):
        if event == "call":
            calls.append(frame.f_code.co_qualname)

    sys.addaudithook(audit)
    sys.setprofile(profile)
    try:
        recording = True
        found = _native.resolve_targets(targets, BUDGET)
        recording = False
    finally:
        recording = False
        sys.setprofile(None)
    assert [f.state for f in found[:2]] == ["function", "function"]
    assert calls == events == model_module.calls == []


def test_lookup_changes_are_rechecked_on_every_pass(model_module):
    (before,) = discover("Model.act")
    model_module.Fallback.__getattribute__ = model_module.Redirect.__dict__[
        "__getattribute__"
    ]
    (changed,) = discover("Model.act")
    del model_module.Fallback.__getattribute__
    (restored,) = discover("Model.act")
    assert before.state == restored.state == "function"
    assert changed.state == "unsupported"
    assert before.code_generation == restored.code_generation


def test_metaclass_namespaces_are_charged_to_the_pass_budget(model_module):
    for i in range(1200):
        setattr(model_module.Fallback, f"padding_{i}", i)
    (short,) = discover("Model.act", budget=1000)
    (enough,) = discover("Model.act")
    assert short.state == "unsupported"
    assert enough.state == "function"


def test_targets_on_one_class_share_metaclass_scans(model_module):
    for i in range(1200):
        setattr(model_module.Fallback, f"padding_{i}", i)
    low, high = 1, BUDGET
    while low < high:
        mid = (low + high) // 2
        if discover("Model.act", budget=mid)[0].state == "function":
            high = mid
        else:
            low = mid + 1
    # Other methods add only code slots; the class and metaclass tables are shared.
    found = discover("Model.act", "Model.static", "Model.make", budget=low + 3)
    assert [f.state for f in found] == ["function"] * 3


def test_pydantic_models_bind_real_instance_static_and_class_methods(model_module):
    exec(  # noqa: S102 — fixed Pydantic fixture
        """
from pydantic import BaseModel
class Validated(BaseModel):
    value: int
    def act(self, x): return self.value + x
    @staticmethod
    def static(x): return x + 2
    @classmethod
    def make(cls, x): return cls(value=x)
""",
        vars(model_module),
    )
    found = discover("Validated.act", "Validated.static", "Validated.make")
    assert [f.state for f in found] == ["function"] * 3
    (missing,) = discover("Validated.missing")
    assert missing.state == "unsupported" and "__getattr__" in missing.detail
    assert model_module.Validated.make(7).act(3) == 10
    assert model_module.Validated.static(7) == 9


def test_custom_metaclass_key_refuses_without_hashing_or_comparison(model_module):
    class Key(str):
        def __eq__(self, other):
            raise AssertionError("compared custom key")

        __hash__ = str.__hash__

    # Test-only dict mutation models a native extension inserting a non-exact-string key.
    namespace = gc.get_referents(model_module.Fallback.__dict__)[0]
    key = Key("unrelated")
    namespace[key] = 1
    try:
        (found,) = discover("Model.act")
        assert found.state == "ambiguous"
        assert "plain string" in found.detail
    finally:
        del namespace[key]


@pytest.mark.parametrize("mutation", ["getattribute", "descriptor", "mro", "code"])
@pytest.mark.parametrize("when", ["prepare", "activate"])
def test_lifecycle_rechecks_metaclass_proof(model_module, mutation, when):
    from struct_sdk_native.lifecycle import Lifecycle
    from test_lifecycle import observation, paired

    item = observation(paired(model_module, symbol="Model.act", argument="x"))
    records = []
    runtime = Lifecycle(records.append)
    try:
        if when == "activate":
            prepared = runtime.prepare([item], generation=1, publication_revision=1)
            assert prepared is not None
        if mutation == "getattribute":
            model_module.Fallback.__getattribute__ = model_module.Redirect.__dict__[
                "__getattribute__"
            ]
        elif mutation == "descriptor":
            model_module.Fallback.act = model_module.ShadowMeta.__dict__["act"]
        elif mutation == "mro":
            model_module.Fallback.mro = model_module.CustomMro.__dict__["mro"]
        else:
            function = model_module.Model.__dict__["act"]
            function.__code__ = function.__code__.replace()
        if when == "prepare":
            assert runtime.prepare([item], generation=1, publication_revision=1) is None
        else:
            assert not runtime.activate(prepared)
        assert runtime.reason == ("code_changed" if when == "prepare" else "superseded")
        assert records == model_module.calls == []
    finally:
        assert runtime.close()
