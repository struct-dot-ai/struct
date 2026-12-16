"""Final values and dictionaries, read from real objects by the real adapter."""

import collections
import enum
import sys
import types

import pytest
from adapter_support import (
    BLOCKED,
    LIMIT,
    MISMATCH_ABSENT,
    MISMATCH_PRESENT,
    MISSING,
    NULL,
    VALID_INT_5,
    HostileMethods,
    field,
    key,
    native,
    read,
)


@pytest.mark.parametrize(
    ("value", "declared"),
    [(True, "bool"), (False, "bool"), (0, "int"), (-(2**63), "int"), (2**63 - 1, "int"),
     (0.0, "float"), (-1.5, "float"), ("", "str"), ("plain", "str"), ("é", "str"), ("日本語", "str"),
     ("🙂 mixed é", "str")],
)  # fmt: skip
def test_exact_scalars_come_back_as_themselves(value, declared):
    outcome = read(value, declared=declared)
    assert outcome == (value, "valid", "present", 0)
    assert type(outcome[0]) is type(value)


def test_none_is_null_and_present():
    assert read(None, declared="str") == NULL


@pytest.mark.parametrize(
    ("value", "declared"),
    [(1, "float"), (1.0, "int"), (True, "int"), (1, "bool"), ("1", "int"), (1, "str"),
     (float("nan"), "float"), (float("inf"), "float"), (float("-inf"), "float"),
     ("lone \ud800 surrogate", "int"), ({}, "int"), ([], "str"), (object(), "int")],
)  # fmt: skip
def test_nothing_is_coerced(value, declared):
    assert read(value, declared=declared) == MISMATCH_PRESENT


def test_a_string_with_no_utf8_form_read_for_a_string_field_is_invalid_string():
    assert read("lone \ud800 surrogate", declared="str") == (
        None,
        "invalid_string",
        "present",
        0,
    )


def test_an_int_outside_64_bits_is_over_the_limit_or_the_wrong_type():
    assert read(2**63, declared="int") == (None, "limit_exceeded", "present", 0)
    assert read(-(2**63) - 1, declared="int") == (None, "limit_exceeded", "present", 0)
    assert read(2**200, declared="float") == MISMATCH_PRESENT


class HostileInt(HostileMethods, int):
    pass


class HostileStr(HostileMethods, str):
    pass


class HostileFloat(HostileMethods, float):
    pass


class Color(enum.IntEnum):
    RED = 5


class Label(str, enum.Enum):
    A = "a"


@pytest.mark.parametrize(
    ("value", "declared"),
    [(HostileInt(5), "int"), (HostileStr("x"), "str"), (HostileFloat(1.5), "float"),
     (Color.RED, "int"), (Label.A, "str")],
)  # fmt: skip
def test_a_subclass_or_enum_is_never_read_as_a_scalar(value, declared):
    assert read(value, declared=declared) == MISMATCH_PRESENT


@pytest.mark.parametrize(
    ("text", "expected"),
    [("a" * 4096, "valid"), ("a" * 4097, "limit_exceeded"),
     ("é" * 2048, "valid"), ("é" * 2048 + "a", "limit_exceeded"),
     ("日" * 1365 + "a", "valid"), ("日" * 1366, "limit_exceeded"),
     ("🙂" * 1024, "valid"), ("🙂" * 1024 + "a", "limit_exceeded")],
)  # fmt: skip
def test_the_string_limit_is_in_utf8_bytes(text, expected):
    outcome = read(text, declared="str")
    assert outcome[1:3] == (expected, "present")
    assert outcome[0] == (text if expected == "valid" else None)


def test_a_huge_string_is_refused_as_a_string_and_mismatched_as_anything_else():
    huge = "x" * 10_000_000
    assert read(huge, declared="str")[1] == "limit_exceeded"
    assert read(huge, declared="int") == MISMATCH_PRESENT


@pytest.mark.parametrize("unit", ["a", "é", "日", "🙂"])
def test_encoding_a_huge_string_stops_at_the_limit(unit):
    outcome, encoded_bytes = native._adapter_encode_probe(unit * 1_000_000, 4096)
    assert outcome == "too_long"
    assert encoded_bytes <= 4096


@pytest.mark.parametrize("text", ["é" * 40, "日本語" * 10, "🙂" * 10])
def test_reading_a_string_leaves_no_utf8_cache_on_it(text):
    size_before = sys.getsizeof(text)
    assert read(text, declared="str")[1] == "valid"
    assert sys.getsizeof(text) == size_before


def test_dictionary_paths_walk_exact_dictionaries():
    value = {"a": {"b": {"c": {"d": 5}}}, "日本語": 5, "é": 5, "🙂": 5}
    assert read(value, key("a"), key("b"), key("c"), key("d")) == VALID_INT_5
    assert read(value, key("日本語")) == VALID_INT_5
    assert read(value, key("é")) == VALID_INT_5
    assert read(value, key("🙂")) == VALID_INT_5
    assert read(value, key("absent")) == MISSING
    assert read(value, key("a"), key("absent")) == MISSING


def test_a_key_differing_only_by_kind_or_length_does_not_match():
    value = {"caf": 1, "café": 2, "cafe": 3, "日本": 4}
    assert read(value, key("caf"))[0] == 1
    assert read(value, key("café"))[0] == 2
    assert read(value, key("cafe"))[0] == 3
    assert read(value, key("日本"))[0] == 4
    assert read(value, key("日本語")) == MISSING
    assert read(value, key("ca")) == MISSING


def test_steps_past_none_and_scalars():
    assert read({"a": None}, key("a"), key("b")) == MISSING
    assert read({"a": None}, key("a"), declared="str") == NULL
    assert read({"a": 1}, key("a"), key("b")) == MISMATCH_ABSENT
    assert read({"a": 1}, key("a"), field("b")) == MISMATCH_ABSENT
    assert read({"a": "x"}, key("a"), key("b")) == MISMATCH_ABSENT
    assert read({"a": 1}, field("a")) == MISMATCH_ABSENT


def test_a_dictionary_at_the_limit_scans_and_one_over_is_refused_with_the_key_present():
    at_limit = {str(number): number for number in range(1024)}
    assert read(at_limit, key("1023"))[0] == 1023
    over = {str(number): number for number in range(1025)}
    assert read(over, key("0")) == LIMIT


def test_deleted_keys_count_because_a_scan_walks_over_them():
    sparse = {str(number): number for number in range(5000)}
    for number in range(4999):
        del sparse[str(number)]
    assert len(sparse) == 1
    assert read(sparse, key("4999")) == LIMIT


def test_builtin_keys_cannot_equal_a_string_so_absence_is_proved():
    hostile_inside = (HostileMethods(),)
    value = {1: 1, None: 2, 1.5: 3, False: 4, b"x": 5, hostile_inside: 6, (): 7, "x": 5}
    assert read(value, key("x")) == VALID_INT_5
    assert read(value, key("absent")) == MISSING


class CollidingKey(HostileMethods):
    """Hashes like the string it wants to be mistaken for. A hash lookup would call `__eq__`."""

    def __init__(self, text):
        self.text = text

    def __hash__(self):
        return hash(self.text)


def test_a_colliding_custom_key_is_never_compared_and_blocks_absence():
    value = {CollidingKey("total"): 1, "other": 2}
    assert read(value, key("total")) == BLOCKED
    assert read(value, key("other"))[0] == 2


def test_an_exact_match_wins_over_a_colliding_custom_key_without_comparing():
    value = {CollidingKey("total"): 1}
    value["total"] = 5
    assert read(value, key("total")) == VALID_INT_5


def test_a_str_subclass_key_is_custom():
    value = {HostileStr("total"): 5}
    assert read(value, key("total")) == BLOCKED


class HostileDict(HostileMethods, dict):
    def __missing__(self, name):
        raise AssertionError("__missing__ ran")


@pytest.mark.parametrize(
    "value",
    [HostileDict(total=5), collections.OrderedDict(total=5),
     collections.defaultdict(int, total=5), collections.Counter(total=5),
     types.MappingProxyType({"total": 5}), collections.ChainMap({"total": 5}), [5], (5,)],
)  # fmt: skip
def test_anything_that_is_not_exactly_a_dict_blocks_a_key_step(value):
    assert read(value, key("total")) == BLOCKED
    assert read({"inner": value}, key("inner"), key("total")) == BLOCKED


def test_a_dict_subclass_as_the_final_value_is_only_a_type_mismatch():
    assert read(HostileDict(total=5)) == MISMATCH_PRESENT


def test_reads_change_no_reference_counts_and_keep_no_allocations():
    inner = 123456789
    text = "a string long enough to be its own object"
    value = {"inner": inner, "text": text}
    counts = [sys.getrefcount(item) for item in (value, inner, text)]
    for _ in range(200):
        read(value, key("inner"))
        read(value, key("text"), declared="str")
        read(value, key("absent"))
    assert [sys.getrefcount(item) for item in (value, inner, text)] == counts


def test_a_string_is_judged_by_whichever_problem_the_read_reaches_first():
    assert read("é" * 2049 + "\ud800", declared="str")[1] == "limit_exceeded"
    assert read("\ud800" + "é" * 2049, declared="str")[1] == "invalid_string"
