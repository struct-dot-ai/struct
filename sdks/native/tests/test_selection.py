"""Structural selection, native (`selection.rs`), over hand-written normalized definitions and
synthetic code facts. `test_selection_contract.py` runs the shared fixtures through the real
compiler, `test_adapter_targets.py` finds real targets in real loaded modules, and the discovery
state's rules (what a pass looks at, the sweep, first-come order, backoff) are Rust tests in
`discovery_state.rs`, against a fake look.
"""

import os
from typing import Any

import pytest

try:
    from struct_sdk_native._native import (
        Discovery,
        LoadedTarget,
        definition_requirements,
        select_versions,
    )
except ImportError:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_COMPILED") or os.environ.get(
        "STRUCT_SDK_NATIVE_REQUIRE_ADAPTER"
    ):
        raise
    pytest.skip("needs the compiled module", allow_module_level=True)


def read(root: str, *keys: str) -> dict[str, Any]:
    return {"root": root, "steps": [["key", key] for key in keys]}


def definition(
    symbol: str = "QueryService.count", at: str = "enter", **captures: Any
) -> dict:
    return {
        "target": {"module": "acme.query", "symbol": symbol},
        "at": {"event": at},
        "capture": {
            name: {"read": value, "type": "int"} for name, value in captures.items()
        },
        "emit": {
            "event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}
        },
    }


def function(*parameters: str, local_names: tuple[str, ...] = ()) -> LoadedTarget:
    return LoadedTarget(
        "function",
        parameters=list(parameters),
        locals=list(parameters + local_names),
    )


def facts_for(table: dict[str, LoadedTarget]):
    def lookup(module: str, symbol: str) -> LoadedTarget:
        return table.get(f"{module}:{symbol}", LoadedTarget("pending", "not loaded"))

    return lookup


class Needs:
    """`definition_requirements`, read as sets."""

    def __init__(self, definition: Any) -> None:
        module, symbol, points, arguments, local_names = definition_requirements(definition)
        self.module, self.symbol = module, symbol
        self.points = frozenset(points)
        self.arguments = frozenset(arguments)
        self.locals = frozenset(local_names)


def requirements(definition: Any) -> Needs:
    return Needs(definition)


def select(observation, facts):
    versions, enabled = observation
    return select_versions(versions, enabled=enabled, facts=facts)


NEW = definition(limit=read("args", "max_items"))
OLD = definition(limit=read("args", "limit"))


def observe(*versions: dict, enabled: bool = True) -> tuple[list[dict], bool]:
    return list(versions), enabled


class TestRequirements:
    def test_reads_target_points_and_binding_names_from_every_phase(self):
        paired = {
            "target": {"module": "acme.jobs", "symbol": "run"},
            "start": {
                "at": {"event": "enter"},
                "capture": {
                    "id": {"read": read("args", "job", "id"), "type": "string"}
                },
                "when": {"present": {"path": read("locals", "ready")}},
            },
            "end": {"events": ["return", "unwind"]},
            "on": [
                {
                    "at": {"event": "return"},
                    "capture": {
                        "n": {
                            "read": {
                                "if": {"present": {"path": read("result", "n")}},
                                "then": read("result", "n"),
                                "else": read("locals", "fallback"),
                            },
                            "type": "int",
                        }
                    },
                    "emit": {
                        "metrics": [{"when": {"is_null": {"path": read("args", "x")}}}]
                    },
                }
            ],
        }

        needs = requirements(paired)

        assert (needs.module, needs.symbol) == ("acme.jobs", "run")
        assert needs.points == {"enter", "return", "unwind"}
        assert needs.arguments == {"job", "x"}
        assert needs.locals == {"ready", "fallback"}

    def test_result_exception_and_start_reads_bind_to_nothing(self):
        needs = requirements(
            definition(
                at="return",
                total=read("result", "total"),
                saved=read("start", "limit"),
                took={"root": "duration_s", "steps": []},
            )
        )

        assert needs.arguments == needs.locals == frozenset()

    def test_an_attribute_called_root_is_not_a_read(self):
        shaped = definition()
        shaped["emit"]["event"]["attributes"] = {"root": {"field": "x"}}

        assert requirements(shaped).arguments == frozenset()

    @pytest.mark.parametrize(
        "broken",
        [
            {},
            {"target": {"module": "acme\ud800", "symbol": "f"}, "at": {"event": "enter"}},
            {"target": {"module": "m"}, "at": {"event": "enter"}},
            {"target": {"module": "m", "symbol": "f"}},
            {"target": {"module": "m", "symbol": "f"}, "at": {"event": 1}},
            {
                "target": {"module": "m", "symbol": "f"},
                "at": {"event": "enter"},
                "on": {},
            },
            definition(limit={"root": "args", "steps": []}),
            definition(limit={"root": "args", "steps": [["stored", "x"]]}),
        ],
    )
    def test_anything_but_a_normalized_definition_is_refused(self, broken):
        with pytest.raises(ValueError):
            requirements(broken)


class TestSelect:
    def test_the_first_version_that_binds_wins_and_lower_ones_are_not_considered(self):
        report = select(
            observe(NEW, OLD),
            facts_for(
                {
                    "acme.query:QueryService.count": function(
                        "self", "max_items", "limit"
                    )
                }
            ),
        )

        assert (report.outcome, report.selected_index, report.code) == (
            "selected",
            0,
            None,
        )
        assert [(c.index, c.state, c.code) for c in report.candidates] == [
            (0, "selected", None),
            (1, "not_considered", None),
        ]
        assert report.target is not None and report.target.state == "function"

    def test_old_code_selects_the_version_its_parameters_fit(self):
        report = select(
            observe(NEW, OLD),
            facts_for({"acme.query:QueryService.count": function("self", "limit")}),
        )

        assert (report.outcome, report.selected_index) == ("selected", 1)
        assert report.candidates[0].code == "parameter_not_found"
        assert (
            report.candidates[0].detail
            == "`QueryService.count` has no parameter `max_items`"
        )

    def test_a_local_has_to_exist_but_needs_no_value(self):
        uses_local = definition(at="return", seen=read("locals", "total"))
        with_local = facts_for(
            {"acme.query:QueryService.count": function("self", local_names=("total",))}
        )
        without = facts_for({"acme.query:QueryService.count": function("self")})

        assert select(observe(uses_local), with_local).outcome == "selected"
        assert select(observe(uses_local), without).code == "parameter_not_found"

    def test_a_name_that_may_be_unreadable_is_unsupported_not_missing(self):
        table = {
            "acme.query:QueryService.count": LoadedTarget(
                "function",
                parameters=["limit"],
                locals=["limit"],
                unreadable_parameters=True,
            )
        }

        missing = select(observe(NEW), facts_for(table))
        present = select(observe(OLD), facts_for(table))

        assert (missing.outcome, missing.code) == ("unavailable", "unsupported_capability")
        assert present.outcome == "selected"

    def test_a_pending_higher_version_does_not_block_a_lower_one_that_binds(self):
        newer = definition(
            symbol="QueryService.count_v2", limit=read("args", "max_items")
        )

        report = select(
            observe(newer, OLD),
            facts_for({"acme.query:QueryService.count": function("self", "limit")}),
        )

        assert (report.outcome, report.selected_index) == ("selected", 1)
        assert report.candidates[0].state == "pending"

    def test_pending_wins_over_incompatible_when_nothing_binds(self):
        newer = definition(symbol="QueryService.count_v2")

        report = select(
            observe(newer, NEW),
            facts_for({"acme.query:QueryService.count": function("self")}),
        )

        assert (report.outcome, report.code) == ("pending", "pending_import")

    def test_unavailable_reports_the_highest_priority_reason(self):
        table = {
            "acme.query:QueryService.count": LoadedTarget("ambiguous", "an alias"),
            "acme.query:other": function("x"),
        }
        report = select(
            observe(NEW, definition(symbol="other", limit=read("args", "nope"))),
            facts_for(table),
        )

        assert (report.outcome, report.code) == ("unavailable", "operation_ambiguous")
        assert [c.code for c in report.candidates] == [
            "operation_ambiguous",
            "parameter_not_found",
        ]

    @pytest.mark.parametrize("point", ["except", "before", "after", "location"])
    def test_an_interior_point_waits_for_the_loaded_target_before_source_proof(
        self, point
    ):
        report = select(observe(definition(at=point)), facts_for({}))

        assert (report.outcome, report.code) == (
            "pending",
            "pending_import",
        )

    def test_stopped_and_empty_observations_search_nothing(self):
        def never(module: str, symbol: str) -> LoadedTarget:
            raise AssertionError("looked up a target")

        assert select(observe(NEW, enabled=False), never).outcome == "stopped"
        assert select(observe(), never).outcome == "no_offered_version"

    def test_a_malformed_version_is_incompatible_and_the_next_one_still_binds(self):
        report = select(
            observe({"nonsense": True}, OLD),
            facts_for({"acme.query:QueryService.count": function("limit")}),
        )

        assert (report.outcome, report.selected_index) == ("selected", 1)
        assert report.candidates[0].code == "install_failed"

    def test_a_failing_lookup_is_a_reason_not_an_exception(self):
        def broken(module: str, symbol: str) -> LoadedTarget:
            raise RuntimeError("boom")

        report = select(observe(NEW), broken)

        assert (report.outcome, report.code) == ("unavailable", "install_failed")


class TestDiscoveryOnLoadedCode:
    """The native state over real loaded modules; its rules are Rust tests."""

    def test_run_selects_what_loaded_code_binds_and_a_later_import_is_seen(self, tmp_path):
        import sys
        import types

        name = "_struct_selection_fixture"
        module = types.ModuleType(name)
        exec("class QueryService:\n    def count(self, limit):\n        return limit\n", module.__dict__)  # noqa: S102
        later = definition(symbol="QueryService.count")
        later["target"]["module"] = name
        discovery = Discovery()
        (report,) = discovery.run([("count", True, [later])])
        assert (report.outcome, report.code) == ("pending", "pending_import")
        sys.modules[name] = module
        try:
            assert discovery.changed()
            (report,) = discovery.run([("count", True, [later])])
            assert report.outcome == "selected"
            assert report.target.qualname == "QueryService.count"
            assert report.target.code_generation is not None
            assert not discovery.changed()
            assert discovery.targets_looked >= 2
        finally:
            sys.modules.pop(name, None)
            discovery.close()

    @pytest.fixture
    def loaded(self):
        """A loaded module with `QueryService.count(self, limit)`; its name."""
        import sys
        import types

        name = "_struct_selection_loaded"
        module = types.ModuleType(name)
        exec("class QueryService:\n    def count(self, limit):\n        return limit\n", module.__dict__)  # noqa: S102
        sys.modules[name] = module
        try:
            yield name
        finally:
            sys.modules.pop(name, None)

    @staticmethod
    def at(module: str, point: str = "enter") -> dict:
        found = definition(at=point)
        found["target"]["module"] = module
        if point == "location":
            found["at"]["line"] = 3
        return found

    def nested(self, depth: int) -> dict:
        deep: dict = {}
        for _ in range(depth):
            deep = {"next": deep}
        return deep

    @pytest.mark.parametrize("broken", ["nonsense", "too deep"])
    def test_a_definition_that_cannot_be_read_settles(self, loaded, broken):
        """Reading it again won't change it: refused, and no pass stays due for it."""
        version = {"nonsense": True} if broken == "nonsense" else dict(self.at(loaded), extra=self.nested(200))
        discovery = Discovery()
        try:
            (report,) = discovery.run([("o", True, [version])])
            assert (report.outcome, report.code) == ("unavailable", "install_failed")
            assert not discovery.changed()
        finally:
            discovery.close()

    def test_an_interior_proof_that_raised_is_selected_again(self, loaded):
        def raises(*args):
            raise RuntimeError("an audit hook refused the compile")

        version = self.at(loaded, "location")
        discovery = Discovery()
        try:
            (report,) = discovery.run([("o", True, [version])], prove=raises)
            assert (report.outcome, report.code) == ("unavailable", "install_failed")
            assert discovery.changed(), "nothing lasting was learned"
            (report,) = discovery.run([("o", True, [version])], prove=lambda *args: None)
            assert report.outcome == "selected"
            assert not discovery.changed()
        finally:
            discovery.close()

    @pytest.mark.parametrize("raised", [KeyboardInterrupt, SystemExit])
    def test_what_the_host_raises_in_a_proof_reaches_the_host(self, loaded, raised):
        def interrupted(*args):
            raise raised

        version = self.at(loaded, "location")
        discovery = Discovery()
        try:
            with pytest.raises(raised):
                discovery.run([("o", True, [version])], prove=interrupted)
            with pytest.raises(raised):
                discovery.select_all([("o", True, [version])], prove=interrupted)
            with pytest.raises(raised):
                select_versions([version], prove=interrupted)
        finally:
            discovery.close()

    def test_a_watch_closed_from_outside_closes_discovery(self, loaded):
        """As shutdown closes the controller's watch by its owner: nothing more is watched or
        swept, and a pass is no longer due."""
        discovery = Discovery()
        (report,) = discovery.run([("o", True, [self.at(loaded)])])
        assert report.outcome == "selected"
        # The view closes the watch by its owner, as `close_watch` does.
        discovery.watch.close()
        assert not discovery.changed()
        assert discovery.watch is None
        discovery.close()

    @pytest.mark.parametrize(
        ("extra", "readable"),
        [
            (2**63 - 1, True),
            (2**63, False),
            (2**64, False),
            (1.5e3, True),
            ("\ud800", False),
            ("nested 62", True),
            ("nested 63", False),
        ],
    )
    def test_json_text_and_python_objects_are_read_alike(self, loaded, extra, readable):
        """The limits the SIL parser sets on JSON text (integers within signed 64 bits,
        containers at most 64 deep, UTF-8 strings) hold for Python objects too."""
        import json

        if isinstance(extra, str) and extra.startswith("nested"):
            deep: dict = {}
            for _ in range(int(extra.split()[1])):
                deep = {"next": deep}
            extra = deep
        version = dict(self.at(loaded), extra=extra)
        as_text = json.dumps(version)
        outcomes = {select_versions([version]).outcome, select_versions([as_text]).outcome}
        assert outcomes == {"selected" if readable else "unavailable"}

    @pytest.mark.parametrize(
        "text_only",
        ['"x": 18446744073709551616', '"x": 1e400'],
    )
    def test_json_text_beyond_the_sil_parser_limits_is_malformed(self, loaded, text_only):
        import json

        text = json.dumps(self.at(loaded))[:-1] + ", " + text_only + "}"
        report = select_versions([text])
        assert (report.outcome, report.code) == ("unavailable", "install_failed")

    @pytest.mark.parametrize("extra", [float("nan"), float("inf"), {1: 2}])
    def test_python_objects_json_cannot_hold_are_malformed(self, loaded, extra):
        report = select_versions([dict(self.at(loaded), extra=extra)])
        assert (report.outcome, report.code) == ("unavailable", "install_failed")

    def test_an_interior_point_with_no_at_is_unsupported(self, loaded):
        version = {"target": {"module": loaded, "symbol": "QueryService.count"},
                   "end": {"events": ["location"]}}
        report = select_versions([version])
        assert (report.outcome, report.code) == ("unavailable", "unsupported_capability")

    @pytest.mark.parametrize("raised", [KeyboardInterrupt, SystemExit])
    def test_what_the_host_raises_in_a_facts_lookup_reaches_the_host(self, raised):
        def interrupted(module, symbol):
            raise raised

        with pytest.raises(raised):
            select_versions([definition()], facts=interrupted)
        # An `Exception` is a fault of that target, not an error.
        def broken(module, symbol):
            raise RuntimeError("boom")

        assert select_versions([definition()], facts=broken).code == "install_failed"

    @pytest.mark.parametrize("form", ["bytes", "str"])
    def test_text_over_what_the_sil_parser_reads_is_refused(self, loaded, form):
        import json

        text = json.dumps(dict(self.at(loaded), extra="x" * (1024 * 1024)))
        version = text.encode() if form == "bytes" else text
        assert select_versions([version]).code == "install_failed"

    def test_a_long_str_is_sized_in_utf8_bytes_a_chunk_at_a_time(self, loaded):
        import json

        # Under 1 MiB characters but over 1 MiB of UTF-8: four bytes each.
        wide = json.dumps(dict(self.at(loaded), extra="\U0001f600" * 300_000), ensure_ascii=False)
        assert len(wide) < 1024 * 1024 < len(wide.encode())
        assert select_versions([wide]).code == "install_failed"
        # Text longer than one chunk, two-byte characters on both sides of a chunk's edge, still
        # reads (`discovery.rs` tests check the copy is exact).
        mixed = "x" * 16_000 + "\u00e9" * 1_000 + "x" * 1_000
        text = json.dumps(dict(self.at(loaded), extra=mixed), ensure_ascii=False)
        assert select_versions([text]).outcome == "selected"

    def test_python_objects_with_more_values_than_a_definition_can_hold_are_refused(self, loaded):
        # One more than a 32 KiB definition can hold (`MAX_DEFINITION_BYTES / 2`).
        over = 16_385
        wide = dict(self.at(loaded), extra=dict.fromkeys(map(str, range(over)), 0))
        assert select_versions([wide]).code == "install_failed"
        long = dict(self.at(loaded), extra=[0] * over)
        assert select_versions([long]).code == "install_failed"
        # Containers each within the budget, together over it.
        nested = dict(self.at(loaded), extra=[[0] * 9_000, [0] * 9_000])
        assert select_versions([nested]).code == "install_failed"
        # A container that holds itself: its items are taken from the budget before any is
        # copied, so the second time round it is over.
        itself = dict.fromkeys(map(str, range(16_000)))
        itself["0"] = itself
        assert select_versions([dict(self.at(loaded), extra=itself)]).code == "install_failed"
        # A definition of ordinary size still reads.
        assert select_versions([dict(self.at(loaded), extra=list(range(100)))]).outcome == "selected"

    def test_a_str_subclass_is_refused_without_running_its_code(self, loaded):
        import json

        class Sneaky(str):
            def __len__(self):
                raise KeyboardInterrupt

        text = json.dumps(self.at(loaded))
        assert select_versions([Sneaky(text)]).code == "install_failed"
        as_value = dict(self.at(loaded), extra=Sneaky("x"))
        assert select_versions([as_value]).code == "install_failed"

    def test_a_dict_is_refused_by_the_table_collecting_it_would_scan(self, loaded):
        # Emptied of all but one of 50,000 keys: a length of one, and 50,000 table entries,
        # deleted ones included, which collecting it would scan.
        sparse = {str(i): i for i in range(50_000)}
        for key in list(sparse)[:-1]:
            del sparse[key]
        assert len(sparse) == 1
        assert select_versions([dict(self.at(loaded), extra=sparse)]).code == "install_failed"
        # A few deletions leave a dict within the budget readable.
        worn = {"a": 1, "b": 2}
        del worn["a"]
        assert select_versions([dict(self.at(loaded), extra=worn)]).outcome == "selected"
        # A dict subclass is refused: its table isn't read.
        from collections import OrderedDict

        ordered = OrderedDict(a=1)
        assert select_versions([dict(self.at(loaded), extra=ordered)]).code == "install_failed"

    @pytest.mark.parametrize("where", ["value", "key"])
    def test_python_objects_with_more_string_bytes_than_a_definition_can_hold_are_refused(
        self, loaded, where
    ):
        # Over the 32 KiB a normalized definition can be (`MAX_DEFINITION_BYTES`).
        long = "x" * (32 * 1024 + 1)
        extra = long if where == "value" else {long: 1}
        assert select_versions([dict(self.at(loaded), extra=extra)]).code == "install_failed"
        # Strings each within the budget, together over it.
        combined = dict(self.at(loaded), extra=["x" * 20_000, "y" * 20_000])
        assert select_versions([combined]).code == "install_failed"
