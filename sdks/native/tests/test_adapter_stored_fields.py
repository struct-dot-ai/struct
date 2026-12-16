"""Stored-field hops on real instances. A read must answer as `obj.name` would, or say it can't."""

import dataclasses
import functools
import subprocess
import sys
import types
import unittest.mock
import weakref
from typing import ClassVar, NamedTuple

from adapter_support import (
    BLOCKED,
    LIMIT,
    MISSING,
    VALID_INT_5,
    HostileMethods,
    called,
    field,
    key,
    native,
    read,
)


class Plain:
    def __init__(self, **values):
        for name, value in values.items():
            setattr(self, name, value)


class Hostile(HostileMethods):
    """Stored values, plus every method a careless reader might call."""

    def __init__(self, **values):
        for name, value in values.items():
            object.__setattr__(self, name, value)


def test_a_default_instance_reads_inline_values_without_building_a_dict():
    instance = Plain(total=5, label="x", nothing=None)
    assert native._adapter_instance_storage(instance) == "values"
    assert read(instance, field("total")) == VALID_INT_5
    assert read(instance, field("label"), declared="str")[0] == "x"
    assert read(instance, field("nothing"), declared="str")[1] == "null"
    assert read(instance, field("absent")) == MISSING
    assert native._adapter_instance_storage(instance) == "values"


def test_an_attribute_deleted_from_inline_values_is_missing():
    instance = Plain(total=5, other=1)
    del instance.total
    assert read(instance, field("total")) == MISSING
    assert read(instance, field("other"))[0] == 1


def test_inline_values_on_an_instance_with_hostile_methods_never_call_them():
    instance = Hostile(total=5)
    assert native._adapter_instance_storage(instance) == "values"
    assert read(instance, field("total")) == VALID_INT_5


def test_a_materialized_dict_is_scanned_like_any_dictionary():
    instance = Plain(total=5)
    assert instance.__dict__ == {"total": 5}
    assert native._adapter_instance_storage(instance) == "dict"
    assert read(instance, field("total")) == VALID_INT_5
    assert read(instance, field("absent")) == MISSING


def test_a_custom_key_in_the_instance_dict_blocks_absence_but_not_an_exact_match():
    instance = Plain(total=5)
    vars(instance)[Colliding("other")] = 1
    assert read(instance, field("total")) == VALID_INT_5
    assert read(instance, field("other")) == BLOCKED


class Colliding(HostileMethods):
    def __init__(self, text):
        self.text = text

    def __hash__(self):
        return hash(self.text)


class HostileStr(HostileMethods, str):
    pass


def test_setattr_with_a_str_subclass_name_never_compares_it():
    instance = Plain()
    setattr(instance, HostileStr("total"), 5)
    assert read(instance, field("total")) == BLOCKED


def test_an_instance_dict_over_the_limit_is_refused():
    instance = Plain()
    vars(instance).update({str(number): number for number in range(1025)})
    assert read(instance, field("0")) == LIMIT


def test_a_replaced_instance_dict_that_is_a_subclass_is_blocked():
    class Mapping(HostileMethods, dict):
        pass

    instance = Plain()
    instance.__dict__ = Mapping(total=5)
    assert read(instance, field("total")) == BLOCKED


def test_a_deleted_instance_dict_means_nothing_is_stored():
    instance = Plain(total=5)
    del instance.__dict__
    assert native._adapter_instance_storage(instance) == "nothing"
    assert read(instance, field("total")) == MISSING


def test_many_attributes_overflow_shared_keys_into_a_dict():
    instance = Plain(**{f"a{number}": number for number in range(40)})
    assert read(instance, field("a39"))[0] == 39
    assert read(instance, field("a0"))[0] == 0


def test_subclass_instances_keep_their_own_shared_keys():
    class Base:
        def __init__(self):
            self.base = 1

    class Child(Base):
        def __init__(self):
            super().__init__()
            self.child = 5

    instance = Child()
    assert read(instance, field("child")) == VALID_INT_5
    assert read(instance, field("base"))[0] == 1


def test_assigning_class_materializes_first_and_reads_stay_correct():
    class First:
        pass

    class Second:
        pass

    instance = First()
    instance.total = 5
    instance.__class__ = Second
    assert read(instance, field("total")) == VALID_INT_5


class WithDefault:
    total = 0
    method_like: ClassVar[int] = 1


def test_a_class_attribute_alone_is_blocked_because_the_reader_will_not_answer_from_the_class():
    assert read(WithDefault(), field("total")) == BLOCKED


def test_an_instance_value_wins_over_a_plain_class_attribute_in_inline_values_and_in_a_dict():
    inline = WithDefault()
    inline.total = 5
    assert native._adapter_instance_storage(inline) == "values"
    assert read(inline, field("total")) == VALID_INT_5

    materialized = WithDefault()
    materialized.total = 5
    vars(materialized)
    assert native._adapter_instance_storage(materialized) == "dict"
    assert read(materialized, field("total")) == VALID_INT_5

    other = WithDefault()
    vars(other)
    assert read(other, field("total")) == BLOCKED


def test_a_custom_key_in_a_shadowing_instance_dict_blocks_a_missing_field():
    other = WithDefault()
    vars(other)[Colliding("total")] = 1
    assert read(other, field("total")) == BLOCKED


def test_an_exact_match_in_a_shadowing_instance_dict_wins_over_a_custom_key():
    other = WithDefault()
    other.total = 5
    vars(other)[Colliding("total")] = 1
    assert read(other, field("total")) == VALID_INT_5


def test_a_replaced_instance_dict_that_is_a_subclass_blocks_a_shadowing_read():
    class Mapping(HostileMethods, dict):
        pass

    instance = WithDefault()
    instance.__dict__ = Mapping(total=5)
    assert read(instance, field("total")) == BLOCKED


def test_a_shadowing_instance_dict_over_the_limit_is_refused():
    other = WithDefault()
    vars(other).update({str(number): number for number in range(1025)})
    assert read(other, field("total")) == LIMIT


@dataclasses.dataclass
class Record:
    total: int = 0
    tags: list = dataclasses.field(default_factory=list)


@dataclasses.dataclass(slots=True)
class SlottedRecord:
    total: int = 0


@dataclasses.dataclass(frozen=True)
class FrozenRecord:
    total: int


def test_dataclasses_read_their_stored_values():
    assert read(Record(total=5), field("total")) == VALID_INT_5
    assert read(SlottedRecord(total=5), field("total")) == VALID_INT_5
    assert read(FrozenRecord(total=5), field("total")) == VALID_INT_5


class WithSlots:
    __slots__ = ("__weakref__", "total", "unset")

    def __init__(self, total):
        self.total = total


class SlotChild(WithSlots):
    __slots__ = ("extra",)


class SlotAndDict(WithSlots):
    pass


class HostileSlots(HostileMethods):
    __slots__ = ("total",)

    def __init__(self, total):
        object.__setattr__(self, "total", total)


def test_a_verified_slot_is_read_directly_and_an_unset_one_is_missing():
    assert read(WithSlots(5), field("total")) == VALID_INT_5
    assert read(WithSlots(5), field("unset")) == MISSING
    assert read(WithSlots(5), field("absent")) == MISSING
    assert native._adapter_instance_storage(WithSlots(5)) == "nothing"


def test_inherited_slots_and_a_dict_alongside_them():
    child = SlotChild(5)
    child.extra = 1
    assert read(child, field("total")) == VALID_INT_5
    assert read(child, field("extra"))[0] == 1

    mixed = SlotAndDict(5)
    mixed.free = 1
    assert read(mixed, field("total")) == VALID_INT_5
    assert read(mixed, field("free"))[0] == 1


def test_a_slot_on_a_hostile_class_runs_nothing():
    assert read(HostileSlots(5), field("total")) == VALID_INT_5


def test_a_slot_replaced_by_a_property_is_blocked():
    class Slotted:
        __slots__ = ("total",)

    instance = Slotted()
    instance.total = 5
    Slotted.total = property(lambda self: called("getter"))
    assert read(instance, field("total")) == BLOCKED


def test_a_slot_descriptor_from_an_unrelated_class_is_blocked():
    class Owner:
        __slots__ = ("total",)

    class Unrelated:
        # Big enough that the descriptor's offset lands on `held`, so only the owner check stops it.
        __slots__ = ("held", "more")
        total = Owner.__dict__["total"]

    instance = Unrelated()
    instance.held = 5
    assert read(instance, field("total")) == BLOCKED


def test_a_member_descriptor_that_is_not_a_plain_object_slot_is_blocked():
    # `slice.start` is an older object member that reads None when unset, and `real` is a getter.
    assert read(slice(1, 2, 3), field("start")) == BLOCKED
    assert read(1 + 2j, field("real")) == BLOCKED


def test_a_traceback_member_is_blocked_and_a_stacktrace_read_fires_no_audit_event():
    script = """
import sys
from struct_sdk_native import _native

events = []
sys.addaudithook(lambda event, args: events.append(event))
try:
    raise ValueError
except ValueError as raised:
    error = raised
    traceback = raised.__traceback__
before = len(events)
outcome = _native._adapter_read("result", [("field", "tb_frame")], "int", {"result": traceback})
assert outcome == (None, "blocked_read", "unknown", 0), outcome
stack = _native._adapter_read("exception.stacktrace", [], "str", {"exception": error})
assert stack[1] == "valid", stack
assert events[before:] == [], events[before:]
"""
    subprocess.run([sys.executable, "-c", script], check=True, capture_output=True)


class Getter:
    @property
    def total(self):
        called("property")
        return 5


class DataDescriptor:
    def __get__(self, instance, owner=None):
        called("__get__")
        return 5

    def __set__(self, instance, value):
        called("__set__")


class NonDataDescriptor:
    def __get__(self, instance, owner=None):
        called("__get__")
        return 5


class UsesDescriptors:
    data = DataDescriptor()
    non_data = NonDataDescriptor()

    def method(self):
        called("method")

    @functools.cached_property
    def cached(self):
        return 5


def test_a_property_never_runs_even_with_a_same_named_value_stored():
    assert read(Getter(), field("total")) == BLOCKED
    instance = Getter()
    vars(instance)["total"] = 5
    assert read(instance, field("total")) == BLOCKED


def test_a_data_descriptor_never_runs_and_beats_a_stored_value():
    instance = UsesDescriptors()
    assert read(instance, field("data")) == BLOCKED
    vars(instance)["data"] = 5
    assert read(instance, field("data")) == BLOCKED


def test_a_non_data_descriptor_never_runs_and_loses_to_a_stored_value():
    instance = UsesDescriptors()
    assert read(instance, field("non_data")) == BLOCKED
    instance.non_data = 5
    assert read(instance, field("non_data")) == VALID_INT_5


def test_a_descriptor_with_only_a_setter_never_runs_and_loses_to_a_stored_value():
    class SetterOnly:
        def __set__(self, instance, value):
            called("__set__")

    class Holder:
        total = SetterOnly()

    with_nothing_stored = Holder()
    assert read(with_nothing_stored, field("total")) == BLOCKED
    assert type(with_nothing_stored.total) is SetterOnly

    with_a_dict = Holder()
    vars(with_a_dict)["total"] = 5
    assert with_a_dict.total == 5
    assert read(with_a_dict, field("total")) == VALID_INT_5


def test_a_descriptor_with_a_getter_and_only_a_deleter_is_blocked_over_a_stored_value():
    class WithDeleter:
        def __get__(self, instance, owner=None):
            called("__get__")
            return 7

        def __delete__(self, instance):
            called("__delete__")

    class Holder:
        total = WithDeleter()

    instance = Holder()
    vars(instance)["total"] = 5
    assert read(instance, field("total")) == BLOCKED


def test_a_method_is_blocked_rather_than_bound():
    assert read(UsesDescriptors(), field("method")) == BLOCKED


def test_a_cached_property_reads_only_once_it_stored_its_value():
    instance = UsesDescriptors()
    assert read(instance, field("cached")) == BLOCKED
    assert instance.cached == 5
    assert read(instance, field("cached")) == VALID_INT_5


class HasGetattr:
    def __init__(self):
        self.total = 5

    def __getattr__(self, name):
        called("__getattr__")
        return 5


class HasGetattribute:
    def __init__(self):
        self.total = 5

    def __getattribute__(self, name):
        called("__getattribute__")
        return object.__getattribute__(self, name)


class InheritsGetattribute(HasGetattribute):
    pass


def test_custom_attribute_lookup_blocks_every_field_and_never_runs():
    for instance in (HasGetattr(), HasGetattribute(), InheritsGetattribute()):
        assert read(instance, field("total")) == BLOCKED
        assert read(instance, field("absent")) == BLOCKED


def test_a_class_can_restore_generic_lookup():
    class Restored(HasGetattribute):
        __getattribute__ = object.__getattribute__

    instance = Restored()
    assert read(instance, field("total")) == VALID_INT_5


class LoudMeta(type):
    def __getattribute__(cls, name):
        called("meta.__getattribute__")
        return super().__getattribute__(name)

    def __getattr__(cls, name):
        called("meta.__getattr__")
        raise AttributeError(name)

    def __eq__(cls, other):
        called("meta.__eq__")
        return cls is other

    def __hash__(cls):
        called("meta.__hash__")
        return id(cls)

    def __instancecheck__(cls, instance):
        called("meta.__instancecheck__")
        return True

    def __subclasscheck__(cls, subclass):
        called("meta.__subclasscheck__")
        return True

    def mro(cls):
        return super().mro()


class UnderLoudMeta(metaclass=LoudMeta):
    def __init__(self):
        self.total = 5


def test_the_metaclass_is_never_consulted():
    instance = UnderLoudMeta()
    assert read(instance, field("total")) == VALID_INT_5
    assert read(instance, field("absent")) == MISSING


def test_a_custom_key_colliding_in_a_class_dictionary_is_never_compared():
    # A real `_PyType_Lookup` would call this key's `__eq__`.
    hostile_class = type("HostileClass", (), {Colliding("total"): 1})
    instance = hostile_class()
    vars(instance)["total"] = 5
    assert read(instance, field("total")) == BLOCKED
    assert read(instance, field("absent")) == BLOCKED


def test_a_custom_key_in_a_base_class_dictionary_blocks_too():
    base = type("Base", (), {Colliding("x"): 1})

    class Child(base):
        pass

    assert read(Child(), field("total")) == BLOCKED


def test_the_class_scan_has_one_budget_for_the_whole_mro():
    large = type("Large", (), {f"a{number}": number for number in range(1100)})
    assert read(large(), field("anything")) == LIMIT

    first = type("First", (), {f"f{number}": number for number in range(600)})
    second = type("Second", (first,), {f"s{number}": number for number in range(600)})
    assert read(second(), field("anything")) == LIMIT
    assert read(second(), field("anything"), max_entries=2000) == MISSING


def test_a_repeating_custom_mro_is_refused_rather_than_walked():
    class Repeats(type):
        def mro(cls):
            return [cls] * 2000 + super().mro()

    class Long(metaclass=Repeats):
        pass

    assert read(Long(), field("absent")) == LIMIT

    class Owner:
        __slots__ = ("total",)

    # Found on the first class, so only the check on the whole MRO keeps the owner walk bounded.
    class LongWithForeignSlot(metaclass=Repeats):
        total = Owner.__dict__["total"]

    assert read(LongWithForeignSlot(), field("total")) == LIMIT


class LiesAboutItself:
    __class__ = dict  # type: ignore[assignment]

    def __init__(self):
        self.total = 5


def test_a_lying_class_attribute_does_not_fool_exact_type_checks():
    assert read(LiesAboutItself(), field("total")) == VALID_INT_5
    assert read(LiesAboutItself(), key("total")) == BLOCKED
    assert read(LiesAboutItself()) == (None, "type_mismatch", "present", 0)


class DictGetter:
    def __init__(self):
        self.total = 5

    @property
    def __dict__(self):  # type: ignore[override]
        called("__dict__ getter")
        return {"total": 99}


def test_a_getter_named_dunder_dict_never_runs():
    assert read(DictGetter(), field("total")) == VALID_INT_5


def test_variable_size_instances_read_their_managed_storage():
    class Number(int):
        pass

    class Row(tuple):
        pass

    number = Number(1)
    number.total = 5
    row = Row()
    row.total = 5
    assert read(number, field("total")) == VALID_INT_5
    assert read(row, field("total")) == VALID_INT_5
    assert read(number, field("absent")) == MISSING


class Point(NamedTuple):
    total: int


def test_builtin_and_framework_objects_are_refused_or_proved_absent_without_running_anything():
    assert read(Point(5), field("total")) == BLOCKED
    assert read(types, field("ModuleType")) == BLOCKED
    assert read(Plain, field("__init__")) == BLOCKED
    assert read(Plain(), field("__class__")) == BLOCKED
    assert read(Plain(), field("__dict__")) == BLOCKED
    assert read([1, 2], field("append")) == BLOCKED
    assert read([1, 2], field("absent")) == MISSING
    assert read(object(), field("absent")) == MISSING
    assert read(unittest.mock.MagicMock(), field("total")) == BLOCKED


def test_a_weak_proxy_is_blocked_and_not_followed():
    target = Plain(total=5)
    assert read(weakref.proxy(target), field("total")) == BLOCKED
    assert read(weakref.ref(target), field("total")) == MISSING


def test_stored_exception_attributes_read_through_the_instance_dict_pointer():
    class Failure(Exception):
        pass

    failure = Failure("boom")
    assert read(failure, field("code")) == MISSING
    failure.code = 5
    assert read(failure, field("code")) == VALID_INT_5


def test_function_attributes_read_through_the_instance_dict_pointer():
    def function():
        pass

    assert read(function, field("code")) == MISSING
    function.code = 5
    assert read(function, field("code")) == VALID_INT_5
    assert read(function, field("__name__")) == BLOCKED


def test_a_path_can_mix_fields_and_keys():
    inner = Plain(total=5)
    value = Plain(items={"first": WithSlots(inner)})
    assert read(value, field("items"), key("first"), field("total"), field("total")) == VALID_INT_5


def test_reads_change_no_reference_counts():
    total = 123456789
    instance = Plain(total=total)
    counts = [sys.getrefcount(item) for item in (instance, total, Plain)]
    for _ in range(200):
        read(instance, field("total"))
        read(instance, field("absent"))
    assert [sys.getrefcount(item) for item in (instance, total, Plain)] == counts
