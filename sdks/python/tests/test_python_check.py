"""The standalone environment checker, scripts/struct-python-check.py, that customers download.

The checker is one standard-library file that customers download and run with their app's own
interpreter, so it must work when `import struct_sdk` fails. These tests load it by path and drive
its pure `diagnose()` with environment snapshots in fixtures/python_check/, each recorded with the
checker's `--json` from a clean CPython venv holding exactly the versions in its name. A second
group runs the script itself against fake installed distributions.
"""

from __future__ import annotations

import ast
import copy
import importlib.util
import json
import os
import shutil
import signal
import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest

CHECKER = Path(__file__).resolve().parents[1] / "scripts" / "struct-python-check.py"
FIXTURES = Path(__file__).resolve().parent / "fixtures" / "python_check"

_spec = importlib.util.spec_from_file_location("struct_python_check", CHECKER)
assert _spec is not None and _spec.loader is not None
check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(check)

LEGACY_IMPORT = "sdk-0.5.25-native-0.1.15-otel-1.46.1"
LEGACY_PINNED = "sdk-0.5.25-native-0.1.15-otel-1.45.1"
FIRST_FIXED = "sdk-0.5.29-native-0.2.1-otel-1.46.1"
WORKING = "sdk-0.5.32-native-0.2.3-otel-1.46.1"
NO_NATIVE = "python-3.11-sdk-0.5.32-fallback-native"


def facts(name: str, **changes: object) -> dict:
    loaded = json.loads((FIXTURES / f"{name}.json").read_text())
    for dotted, value in changes.items():
        target = loaded
        *parents, leaf = dotted.split("__")
        for parent in parents:
            target = target[parent]
        target[leaf] = copy.deepcopy(value)
    return loaded


def test_the_checker_runs_on_every_python_the_sdk_ever_supported():
    tree = ast.parse(CHECKER.read_text(), feature_version=(3, 8))
    imported = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported |= {alias.name.split(".")[0] for alias in node.names}
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    assert imported <= set(sys.stdlib_module_names) | {"__future__"}


def test_the_recorded_legacy_import_failure_is_confirmed_and_upgraded():
    found = check.diagnose(facts(LEGACY_IMPORT))
    assert found["verdict"] == "import_incompatible"
    assert found["certainty"] == "confirmed"
    assert found["reason"] == "ImportError (missing_name: LogExportResult from opentelemetry.sdk._logs.export)"
    assert "0.5.29" in found["why"]
    assert 'python -m pip install --upgrade "struct-sdk>=0.5.32"' in found["recovery"]
    assert "restart" in found["recovery"]


def test_without_the_import_probe_metadata_alone_names_the_same_cause():
    found = check.diagnose(facts(LEGACY_IMPORT, probe={"ran": False, "error": "skipped (--metadata-only)"}))
    assert (found["verdict"], found["certainty"], found["reason"]) == ("import_incompatible", "likely", None)


def test_legacy_pair_on_pinned_opentelemetry_reaches_binding_and_is_a_plan_incompatibility():
    found = check.diagnose(facts(LEGACY_PINNED), reported="invalid_plan")
    assert (found["verdict"], found["certainty"], found["reason"]) == ("plan_incompatible", "likely", "invalid_plan")
    assert "0.1.15" in found["why"] and "0.2.0" in found["why"]
    assert "struct-sdk>=0.5.32" in found["recovery"]


def test_legacy_native_is_flagged_before_anyone_reports_invalid_plan():
    found = check.diagnose(facts(LEGACY_PINNED))
    assert (found["verdict"], found["reason"]) == ("plan_incompatible", None)


def test_invalid_plan_on_an_intermediate_pair_is_only_possibly_the_package():
    found = check.diagnose(facts(FIRST_FIXED), reported="invalid_plan")
    assert (found["verdict"], found["certainty"]) == ("plan_incompatible", "possible")
    assert "not confirmed" in found["why"]


def test_invalid_plan_on_the_working_pair_is_not_blamed_on_packages_or_grants():
    found = check.diagnose(facts(WORKING), reported="invalid_plan")
    assert (found["verdict"], found["certainty"], found["reason"]) == ("plan_incompatible", "likely", "invalid_plan")
    assert "Don't change package versions or key grants" in found["recovery"]
    assert "pip install" not in found["recovery"]


def test_the_working_pair_is_ready():
    found = check.diagnose(facts(WORKING))
    assert (found["verdict"], found["certainty"]) == ("ready", "confirmed")
    assert "observations verify" in found["recovery"]


def test_an_older_pair_that_imports_is_ready_but_told_to_upgrade():
    found = check.diagnose(facts(FIRST_FIXED))
    assert (found["verdict"], found["certainty"]) == ("ready", "likely")
    assert "struct-sdk>=0.5.32" in found["recovery"]


def test_a_supported_sdk_without_native_capture_keeps_telemetry():
    found = check.diagnose(facts(NO_NATIVE))
    assert (found["verdict"], found["certainty"], found["reason"]) == (
        "native_unavailable", "confirmed", "unsupported_platform")
    assert "Telemetry still works" in found["why"]
    assert "3.12, 3.13 or 3.14.5+" in found["recovery"]


@pytest.mark.parametrize(
    ("version", "free_threaded", "platform", "machine"),
    [
        ("3.14.2", False, "linux", "x86_64"),
        ("3.13.9", True, "linux", "x86_64"),
        ("3.12.8", False, "win32", "AMD64"),
        ("3.15.0", False, "linux", "aarch64"),
    ],
)
def test_interpreters_without_capture_are_named(version, free_threaded, platform, machine):
    env = facts(WORKING, python__version=version, python__free_threaded=free_threaded,
                python__platform=platform, python__machine=machine,
                probe={"ran": False, "error": "skipped (--metadata-only)"})
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("native_unavailable", "confirmed")


FALLBACK = {"available": False, "reason": "native_module_missing", "native_version": None}


def test_a_fallback_wheel_on_a_supported_interpreter_is_reinstalled_for_this_platform():
    env = facts(WORKING, native_wheel_tags=["py3-none-any"], probe__capture=FALLBACK)
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("native_unavailable", "native_module_missing")
    assert "pip install --force-reinstall --no-deps 'struct-sdk-native==0.2.3'" in found["recovery"]
    assert "it should show a compiled wheel" in found["recovery"]


def test_a_fallback_wheel_on_an_old_glibc_needs_a_newer_base_image_not_a_reinstall():
    env = facts(WORKING, native_wheel_tags=["py3-none-any"], python__libc="glibc 2.17", probe__capture=FALLBACK)
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("native_unavailable", "confirmed")
    assert "glibc 2.17 is older than 2.28" in found["why"]
    assert "base image with glibc 2.28" in found["recovery"] and "reinstall struct-sdk-native" not in found["recovery"]


def test_a_loaded_module_that_fails_its_layout_check_is_reported_not_reinstalled():
    env = facts(WORKING, probe__capture={"available": False, "reason": "adapter_unavailable", "native_version": "0.2.3"})
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("native_unavailable", "adapter_unavailable")
    assert "module loaded" in found["why"] and "report it to Struct" in found["recovery"]
    assert "reinstall" not in found["recovery"].lower()


def test_a_native_module_other_than_the_installed_distribution_is_named():
    env = facts(WORKING, probe__capture={"available": True, "reason": None, "native_version": "0.2.1"})
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("import_incompatible", "native module 0.2.1, distribution 0.2.3")


@pytest.mark.parametrize(
    ("probe", "recovery"),
    [
        ({"ran": False, "error": "skipped (--metadata-only)"}, "without --metadata-only"),
        ({"ran": False, "error": "the import check timed out after 60 s"}, 'import struct_sdk'),
        ({"ran": False, "error": "the import check exited with status 3"}, 'import struct_sdk'),
    ],
)
def test_readiness_needs_the_import_and_capture_confirmed(probe, recovery):
    found = check.diagnose(facts(WORKING, probe=probe))
    assert (found["verdict"], found["certainty"], found["reason"]) == ("undetermined", "possible", probe["error"])
    assert recovery in found["recovery"]


def test_an_unversioned_requirement_must_still_be_installed():
    env = facts(WORKING)
    env["packages"]["opentelemetry-instrumentation-logging"] = None
    env["sdk_requires"] = env["sdk_requires"] + ["opentelemetry-instrumentation-logging"]
    found = check.diagnose(env)
    assert found["verdict"] == "import_incompatible"
    assert "opentelemetry-instrumentation-logging (any version) (installed: missing)" in found["why"]
    env["packages"]["opentelemetry-instrumentation-logging"] = "0.67b1"
    assert check.diagnose(env)["verdict"] == "ready"


def test_a_dependency_whose_metadata_cannot_be_read_is_not_called_missing():
    env = facts(WORKING, metadata_errors=["opentelemetry-sdk: ValueError: installed distribution has no Version metadata"])
    env["packages"]["opentelemetry-sdk"] = None
    found = check.diagnose(env)
    assert found["verdict"] == "undetermined" and "could not be read" in found["reason"]


def test_an_older_pair_on_an_unknown_runtime_names_the_runtime_before_the_upgrade():
    env = facts("sdk-0.5.29-native-0.2.1-otel-1.46.1", native_wheel_tags=["py3-none-any"], probe__capture=FALLBACK)
    env["python"].update(libc=None)
    found = check.diagnose(env)
    assert found["recovery"].startswith("If this system uses musl older than 1.2")
    assert "Otherwise: Upgrade with your dependency manager" in found["recovery"]


def test_unreadable_requirements_are_never_a_confirmed_match():
    env = facts(WORKING, sdk_requires=None)
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("undetermined", "possible")
    assert "requirements" in found["reason"]


def test_an_unevaluated_requirement_is_undetermined_not_ready():
    env = facts(WORKING)
    env["sdk_requires"] = env["sdk_requires"] + ["opentelemetry-sdk>=1.46.*.x"]
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("undetermined", "opentelemetry-sdk unreadable")


def test_a_local_build_of_the_same_native_version_is_not_a_shadowed_module():
    env = facts(WORKING, probe__capture={"available": True, "reason": None, "native_version": "0.2.3"})
    env["packages"]["struct-sdk-native"] = "0.2.3+vendor"
    assert check.diagnose(env)["verdict"] == "ready"


@pytest.mark.parametrize(
    ("python", "advice"),
    [
        ({"platform": "darwin", "machine": "arm64", "libc": None, "macos": "10.15.7"}, "macOS 11 or later"),
        ({"libc": None, "soabi": "cpython-312-x86_64-linux-musl"}, "If this system uses musl older than 1.2"),
    ],
)
def test_a_fallback_wheel_on_an_old_or_unknown_runtime_needs_a_newer_one_first(python, advice):
    env = facts(WORKING, native_wheel_tags=["py3-none-any"], probe__capture=FALLBACK)
    env["python"].update(python)
    found = check.diagnose(env)
    assert found["verdict"] == "native_unavailable"
    # The runtime change comes before any reinstall.
    assert found["recovery"].startswith(advice.split(" or ")[0][:20]) or found["recovery"].startswith("To capture")
    assert advice in found["recovery"]


def test_unreadable_metadata_is_not_a_missing_sdk():
    env = facts(WORKING, metadata_errors=["struct-sdk: OSError: unreadable"])
    env["packages"]["struct-sdk"] = None
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("undetermined", "struct-sdk: OSError: unreadable")


def test_a_genuine_access_denial_asks_for_the_exact_pair_never_a_wider_key():
    found = check.diagnose(facts(WORKING, key="signed_ingest"), reported="configuration_forbidden")
    assert (found["verdict"], found["certainty"], found["reason"]) == (
        "permission_denied", "confirmed", "configuration_forbidden")
    assert "selected pair" in found["recovery"]
    assert "Don't switch to an every-service key" in found["recovery"]


def test_configuration_forbidden_separates_a_refused_key_from_a_denied_pair():
    found = check.diagnose(facts(WORKING, key="signed_ingest"), reported="configuration_forbidden")
    assert "401 or 403" in found["why"] and "answered 403" not in found["why"]
    for code in ("http_401", "key_revoked", "api_key_scope_required", "observation_configuration_not_permitted",
                 "http_403", "client_not_approved"):
        assert code in found["why"] and code in found["recovery"]
    assert found["recovery"].index("create an SDK key") < found["recovery"].index("selected pair")


def test_configuration_forbidden_names_the_repair_for_each_structured_code():
    found = check.diagnose(facts(WORKING, key="api_key"), reported="configuration_forbidden")
    why, recovery = found["why"], found["recovery"]
    assert "api_key_scope_required means an API key lacks the observations:read scope" in why
    assert "For http_401, key_revoked or api_key_scope_required, create an SDK key" in recovery
    assert "only the scopes the SDK needs" in recovery
    # The same code covers a missing pair, an administrator key and a key this Struct didn't sign.
    assert "administrator key (ak-) or an ingest key this Struct didn't sign" in why
    assert "replace an administrator key (ak-)" in recovery and "if it lacks them" in recovery
    assert "create an SDK key if it already has them" in recovery
    assert "run this checker again with --reported client_not_approved" in recovery
    assert "--all-services" not in recovery and "every-service key" in recovery


def test_client_not_approved_is_a_version_check_not_a_grant():
    found = check.diagnose(facts(FIRST_FIXED), reported="client_not_approved")
    assert found["verdict"] == "permission_denied"
    assert "no access grant changes it" in found["why"]
    assert "struct-sdk>=0.5.32" in found["recovery"]


def test_a_telemetry_only_key_never_reads_configuration():
    found = check.diagnose(facts(WORKING, key="telemetry_only_ingest"))
    assert (found["verdict"], found["reason"]) == ("permission_denied", "ingest_only_key")
    assert check.SDK_KEY_COMMAND in found["recovery"]
    reported = check.diagnose(facts(WORKING, key="telemetry_only_ingest"), reported="configuration_forbidden")
    assert (reported["verdict"], reported["reason"]) == ("permission_denied", "configuration_forbidden")
    assert "before signing" in reported["why"]


def test_the_administrator_key_is_named_whatever_verify_shows():
    assert check._key_kind({"STRUCT_INGEST_KEY": "ak-synthetic"}) == "administrator_key"
    # Struct drops its telemetry too, so verify shows no_data_yet, not configuration_forbidden.
    for reported in (None, "no_data_yet", "configuration_forbidden"):
        found = check.diagnose(facts(WORKING, key="administrator_key"), reported=reported, service_telemetry="absent")
        assert (found["verdict"], found["certainty"], found["reason"]) == (
            "permission_denied", "confirmed", reported or "administrator_key")
        assert check.SDK_KEY_COMMAND in found["recovery"] and "in place of the administrator key" in found["recovery"]
    assert check.diagnose(facts(WORKING, key="administrator_key"), reported="invalid_plan")["verdict"] == "plan_incompatible"


def test_zero_spans_check_the_key_before_the_identity():
    found = check.diagnose(facts(WORKING, key="signed_ingest"), reported="no_data_yet", service_telemetry="absent")
    recovery = found["recovery"]
    assert recovery.index("a key this Struct issued") < recovery.index("exact service name and environment")


@pytest.mark.parametrize("reported", [None, "configuration_forbidden"])
def test_a_repair_is_confirmed_in_a_window_after_the_restart(reported):
    found = check.diagnose(facts(WORKING, key="api_key"), reported=reported)
    assert "--since 5m" in found["recovery"] and "--since 15m" not in found["recovery"]
    assert "run for five minutes" in found["recovery"]


@pytest.mark.parametrize(
    ("telemetry", "verdict"),
    [("absent", "no_matching_process"), ("seen", "absent_traffic"), (None, "undetermined")],
)
def test_no_data_yet_splits_on_whether_the_service_sends_telemetry(telemetry, verdict):
    env = facts(WORKING, service={"name": "checkout-api", "environment": "staging"})
    found = check.diagnose(env, reported="no_data_yet", service_telemetry=telemetry)
    assert (found["verdict"], found["reason"]) == (verdict, "no_data_yet")
    if verdict == "no_matching_process":
        assert "service.name=checkout-api, deployment.environment.name=staging" in found["why"]
        # An idle or logs-only process fetches the configuration without sending spans.
        assert found["certainty"] == "possible" and "idle" in found["why"]
        assert found["recovery"].startswith("Send one new request that runs the observed function")
    if verdict == "absent_traffic":
        assert found["certainty"] == "possible" and "observations=False" in found["why"]


def test_observations_switched_off_in_the_shell_likely_stop_the_configuration_fetch():
    env = facts(WORKING, observations_env="off")
    found = check.diagnose(env, reported="no_data_yet", service_telemetry="seen")
    # observations=True in struct.init() overrides the switch, so it is likely, not confirmed.
    assert (found["verdict"], found["certainty"]) == ("no_matching_process", "likely")
    assert "STRUCT_OBSERVATIONS in this shell switches Observations off" in found["why"]
    assert "observations=True" in found["why"]


def test_a_mandatory_dependency_outside_the_reported_packages_is_still_checked():
    env = facts(WORKING, dependencies={"wrapt": "1.17.2"})
    env["sdk_requires"] = env["sdk_requires"] + ["wrapt>=1.17.3"]
    found = check.diagnose(env)
    assert found["verdict"] == "import_incompatible" and "wrapt >=1.17.3 (installed: 1.17.2)" in found["why"]
    env["dependencies"]["wrapt"] = "1.17.3"
    assert check.diagnose(env)["verdict"] == "ready"


def test_an_sdk_version_the_checker_cannot_read_is_never_confirmed():
    env = facts(WORKING)
    env["packages"]["struct-sdk"] = "latest-build"
    found = check.diagnose(env)
    assert (found["verdict"], found["reason"]) == ("undetermined", "struct-sdk version latest-build")


def test_import_finders_the_probe_cannot_use_make_its_result_undetermined():
    env = facts(WORKING, import_finders=["__editable___requests_2_31_0_finder._EditableFinder"])
    found = check.diagnose(env)
    assert found["verdict"] == "undetermined" and "__editable___requests" in found["reason"]


def test_a_shadowed_native_module_is_reinstalled_at_its_own_version():
    env = facts(WORKING, probe__capture={"available": True, "reason": None, "native_version": "0.2.1"})
    recovery = check.diagnose(env)["recovery"]
    assert "pip install --force-reinstall --no-deps 'struct-sdk-native==0.2.3'" in recovery
    assert "struct-sdk>=" not in recovery


def test_shell_settings_reach_the_report_only_as_plain_tokens():
    environ = {
        "OTEL_SERVICE_NAME": "/srv/app/pk-v2.SYNTHETICSECRET",
        "OTEL_RESOURCE_ATTRIBUTES": "deployment.environment.name=sk-SYNTHETICSECRET",
        "STRUCT_OBSERVATIONS": "/home/someone/pk-v2.SYNTHETICSECRET",
    }
    found = check.collect(run_probe=False, environ=environ)
    assert found["service"] == {"name": "unreadable", "environment": "unreadable"}
    assert found["observations_env"] == "on"
    assert "SYNTHETICSECRET" not in json.dumps(found)
    assert check.collect(run_probe=False, environ={"STRUCT_OBSERVATIONS": " False "})["observations_env"] == "off"
    plain = {"OTEL_RESOURCE_ATTRIBUTES": "service.name=checkout-api,deployment.environment.name=staging"}
    assert check.collect(run_probe=False, environ=plain)["service"] == {"name": "checkout-api", "environment": "staging"}


ADMIN_SHAPED = "ak-" + "S" * 43


@pytest.mark.parametrize("environ", [
    {"OTEL_SERVICE_NAME": ADMIN_SHAPED},
    {"OTEL_RESOURCE_ATTRIBUTES": "service.name=" + ADMIN_SHAPED},
    {"OTEL_RESOURCE_ATTRIBUTES": "deployment.environment.name=" + ADMIN_SHAPED},
    {"OTEL_RESOURCE_ATTRIBUTES": "deployment.environment=" + ADMIN_SHAPED},
])
@pytest.mark.parametrize("mode", [(), ("--json",)])
def test_an_administrator_key_in_an_identity_field_is_never_shown(healthy_site, environ, mode):
    site, project = healthy_site
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(environ, PYTHONPATH=str(site), STRUCT_INGEST_KEY="pk-v2.synthetic")
    done = subprocess.run([sys.executable, str(CHECKER), *mode, "--reported", "no_data_yet"], cwd=project,
                          env=env, capture_output=True, text=True, timeout=120)
    assert done.returncode == 1 and ADMIN_SHAPED[3:] not in done.stdout + done.stderr
    assert ("is a signed ingest key" if not mode else '"key": "signed_ingest"') in done.stdout


def test_the_sdk_key_command_names_the_key_and_exactly_one_pair():
    assert check.SDK_KEY_COMMAND == (
        'struct keys ingest create --name "<service>-<environment>-sdk" --grant <service>:<environment>')
    for key, reported in (("telemetry_only_ingest", None), ("administrator_key", None),
                          ("api_key", "configuration_forbidden")):
        recovery = check.diagnose(facts(WORKING, key=key), reported=reported)["recovery"]
        assert "'%s'" % check.SDK_KEY_COMMAND in recovery and "keys api create" not in recovery


def test_a_pair_installed_out_of_step_is_an_import_incompatibility():
    env = facts(WORKING)
    env["packages"]["struct-sdk-native"] = "0.2.1"
    found = check.diagnose(env)
    assert found["verdict"] == "import_incompatible"
    assert "struct-sdk-native ==0.2.3 (installed: 0.2.1)" in found["why"]


def test_a_missing_sdk_is_named():
    env = facts(WORKING)
    env["packages"]["struct-sdk"] = None
    assert check.diagnose(env)["verdict"] == "sdk_missing"


@pytest.mark.parametrize("manager", ["uv", "poetry", "pipenv", "pdm", "pip"])
def test_the_upgrade_goes_through_the_projects_dependency_manager(manager):
    found = check.diagnose(facts(LEGACY_IMPORT, manager=manager))
    assert check.upgrade_command(manager) in found["recovery"]


@pytest.mark.parametrize(
    ("version", "specifier", "expected"),
    [
        ("0.1.15", "<0.2,>=0.1.13", True),
        ("0.2.0", "<0.2,>=0.1.13", False),
        ("0.2.3", "==0.2.3", True),
        ("0.2.3", "==0.2.1", False),
        ("0.67b1", ">=0.66b1", True),
        ("1.46.1", "~=1.45", True),
        ("2.0", "~=1.45", False),
        ("1.46.0", "==1.46.*", True),
        ("1.46+build", "==1.46.*", True),
        ("1.46", "==1.46.0.*", True),
        ("1.46.0rc1", "<1.46.0", False),
        ("1.45.9", "<1.46.0", True),
        ("1.46.0.post1", ">1.46.0", False),
        ("1.46.1", ">1.46.0", True),
        ("0.2.3+a", "==0.2.3+b", False),
        ("0.2.3+a", "==0.2.3", True),
        ("0.2.3", "===0.2.3", True),
        ("0.2.4", "===0.2.3", False),
        ("0.2.3", ">=0.2,<0.3", True),
        ("0.2.3.post1", ">0.2.3rc1", True),
        ("0.2.3+vendor", ">0.2.3rc1", True),
        ("0.2.3rc1.post1", ">0.2.3rc1", False),
        ("0.2.4", ">0.2.3rc1", True),
        ("0.2.3+vendor.01", "==0.2.3+vendor.1", True),
        ("0.2.3+Vendor-1", "==0.2.3+vendor.1", True),
        ("1!1.46.1", ">=1!1.46.2", False),
        ("1!1.46.2", ">=1.46.2", True),
        ("1!1.46.2", "==1.46.*", False),
        ("1.0.post0.dev1", "<1.0.post1", True),
        ("1.0.post0.dev1", ">=1.0.dev0,<1.0.post1", True),
        ("1.0rc1", "<1.0.post1", True),
        ("1.0.post1.dev0", "<1.0.post1", False),
        ("1.0rc1", "<1.0", False),
        ("1.0.post0.dev1", "<1.0", False),
    ],
)
def test_requirement_checks(version, specifier, expected):
    assert check.satisfies(version, specifier) is expected


def test_versions_order_like_pep_440():
    assert check.older("0.5.28", "0.5.29") and not check.older("0.5.29", "0.5.29")
    assert check.older("1.46.0rc1", "1.46.0") and check.older("0.66b1", "0.66")


@pytest.mark.parametrize("spelling", ["0.5.32pre1", "0.5.32preview1", "0.5.32-pre.1", "0.5.32c1"])
def test_pre_and_preview_are_release_candidates(spelling):
    assert check.version_key(spelling) == check.version_key("0.5.32rc1")
    assert check.older(spelling, "0.5.32") and not check.older(spelling, "0.5.32b9")
    assert check.satisfies(spelling, "==0.5.32rc1") is True


def test_an_implicit_post_release_is_a_post_release():
    assert check.version_key("0.5.32-1") == check.version_key("0.5.32.post1")
    assert check.satisfies("0.5.32-1", "==0.5.32.post1") is True
    assert check.older("0.5.32", "0.5.32-1") and check.older("0.5.32-1", "0.5.32-2")
    assert check.older("0.5.32-1", "0.5.33") and not check.older("0.5.32-1", "0.5.32")
    assert check.satisfies("0.2.3-1", ">0.2.3") is False and check.satisfies("0.2.3-1", ">=0.2.3") is True


def test_unreadable_specifiers_are_unknown_never_satisfied():
    assert check.satisfies("0.2.3", "==0.2.*.x") is None
    assert check.satisfies("not-a-version", ">=1") is None


@pytest.mark.parametrize(("requirement", "verdict"), [("wrapt>=1?0", "undetermined"), ("wrapt>=\t99.0", "import_incompatible")])
def test_a_requirement_keeps_its_name_through_collection_and_diagnosis(requirement, verdict):
    parsed = check.parse_requirement(requirement)
    assert parsed[0] == "wrapt" and check.parse_requirement(check.requirement_text(parsed)) == parsed
    env = facts(WORKING)
    env["sdk_requires"] = [r for r in env["sdk_requires"] if not r.startswith("wrapt")] + [check.requirement_text(parsed)]
    env["dependencies"]["wrapt"] = "2.0.1"
    found = check.diagnose(env)
    assert found["verdict"] == verdict and "wrapt" in found["why"] + (found["reason"] or "")
    assert "?" not in json.dumps(found)


@pytest.mark.parametrize("requirement", ["wrapt===pk-v2.SECRETSECRET", "wrapt>=1.0,===sk-SECRETSECRET", "wrapt==pk.*"])
def test_a_bound_that_is_not_a_version_is_unreadable(requirement):
    assert check.parse_requirement(requirement) == ("wrapt", "unreadable")


def test_an_unversioned_requirement_on_an_unreadable_version_is_undetermined():
    env = facts(WORKING)
    env["sdk_requires"] = [r for r in env["sdk_requires"] if not r.startswith("wrapt")] + ["wrapt"]
    env["dependencies"]["wrapt"] = "unreadable"
    found = check.diagnose(env)
    assert found["verdict"] == "undetermined" and "wrapt (any version)" in found["reason"]


def test_a_direct_reference_keeps_its_name_never_its_url():
    parsed = check.parse_requirement("struct-sdk-native @ file:///home/someone/native.whl")
    assert parsed == ("struct-sdk-native", "unreadable") and "someone" not in check.requirement_text(parsed)
    assert check.parse_requirement("wrapt[extra]>=1.17.3") == ("wrapt", ">=1.17.3")


LINUX_312 = {"python_version": "3.12", "python_full_version": "3.12.8", "os_name": "posix", "sys_platform": "linux",
             "platform_system": "Linux", "platform_machine": "x86_64", "platform_release": "6.8.0",
             "platform_version": "#1 SMP", "platform_python_implementation": "CPython",
             "implementation_name": "cpython", "implementation_version": "3.12.8", "extra": ""}


@pytest.mark.parametrize(("requirement", "parsed"), [
    ("wrapt>=99; python_version >= '3.8'", ("wrapt", ">=99")),
    ("wrapt>=99; python_version < '3.8'", None),
    ("anthropic>=0.30.0; extra == 'anthropic'", None),
    ("litellm[mcp]>=1.93.0; (python_version >= '3.14') and extra == 'litellm'", None),
    ("wrapt>=99; sys_platform == 'win32' or platform_machine in 'x86_64 aarch64'", ("wrapt", ">=99")),
    ('importlib-metadata>=6; python_version < "3.10" and implementation_name == "cpython"', None),
    ("wrapt>=99; python_version == '3.12.*'", ("wrapt", ">=99")),
    ("wrapt>=99; python_version == '3.11.*'", None),
    ("wrapt>=99; python_version != '3.12.*'", None),
    ("wrapt>=99; python_version != '3.11.*'", ("wrapt", ">=99")),
    ("wrapt>=99; python_full_version == '3.12.*' and platform_version == '#1 SMP'", ("wrapt", ">=99")),
    ("wrapt>=99; python_version == '3.12.*' and extra == 'example'", None),
    ("wrapt>=99; python_version >= '3.12.*'", ("wrapt", "unreadable")),
    ("wrapt>=99; unknown_variable == '1'", ("wrapt", "unreadable")),
    ("wrapt>=99; (python_version >= '3.8'", ("wrapt", "unreadable")),
    ("wrapt @ https://example.invalid/wrapt.whl ; python_version >= '3.8'", ("wrapt", "unreadable")),
    ("??? /opt/Example Client", ("", "unreadable")),
    ("??? ; python_version < '3.8'", None),
])
def test_environment_markers_are_evaluated_for_this_interpreter(requirement, parsed):
    assert check.parse_requirement(requirement, LINUX_312) == parsed


@pytest.mark.parametrize(("requirement", "parsed"), [
    ("wrapt>=99; platform_version == '#1  SMP\tPREEMPT'", ("wrapt", ">=99")),
    ("wrapt>=99; platform_version == '#1 SMP PREEMPT'", None),
    ("wrapt>=99; platform_version not   in '#1  SMP\tPREEMPT'", None),
    ("wrapt>=99; '#1  SMP'   in platform_version", ("wrapt", ">=99")),
])
def test_a_quoted_marker_value_keeps_its_whitespace(requirement, parsed):
    environment = dict(LINUX_312, platform_version="#1  SMP\tPREEMPT")
    assert check.parse_requirement(requirement, environment) == parsed


@pytest.mark.parametrize(("requirement", "parsed"), [
    ("wrapt>=1. 99", ("wrapt", "unreadable")),
    ("wrapt>=1.0)", ("wrapt", "unreadable")),
    ("wrapt (>=1.0", ("wrapt", "unreadable")),
    ("wrapt>=1.0,", ("wrapt", "unreadable")),
    ("wrapt>=1.0,(<2)", ("wrapt", "unreadable")),
    ("wrapt>=\t99.0", ("wrapt", ">=99.0")),
    ("wrapt ( >= 1.0 , < 2 )", ("wrapt", ">=1.0,<2")),
    ("wrapt[extra] (>=1.0)", ("wrapt", ">=1.0")),
    ("wrapt", ("wrapt", "")),
    ("wrapt[>=99]>=1.0", ("wrapt", "unreadable")),
    ("wrapt[extra>=1.0", ("wrapt", "unreadable")),
    ("wrapt[a,]>=1.0", ("wrapt", "unreadable")),
    ("wrapt[a b]>=1.0", ("wrapt", "unreadable")),
    ("wrapt[ extra , other_2 ]>=1.0", ("wrapt", ">=1.0")),
    ("wrapt[]>=1.0", ("wrapt", ">=1.0")),
    ("wrapt~=1", ("wrapt", "unreadable")),
    ("wrapt>=1.0+local", ("wrapt", "unreadable")),
    ("wrapt<=1.*", ("wrapt", "unreadable")),
    ("wrapt~=1.0", ("wrapt", "~=1.0")),
    ("wrapt==1.0+local", ("wrapt", "==1.0+local")),
    ("wrapt!=1.0+local", ("wrapt", "!=1.0+local")),
    ("wrapt.>=99", ("wrapt", "unreadable")),
    ("wrapt>=\u00a099", ("wrapt", "unreadable")),
])
def test_a_malformed_specifier_is_unreadable_never_rewritten(requirement, parsed):
    assert check.parse_requirement(requirement, LINUX_312) == parsed


# --- The script itself, against fake installed distributions --------------------------------


def _dist(site: Path, name: str, version: str, requires: tuple[str, ...] = (), tag: str = "") -> None:
    info = site / f"{name.replace('-', '_')}-{version}.dist-info"
    info.mkdir()
    lines = ["Metadata-Version: 2.1", f"Name: {name}", f"Version: {version}"]
    lines += [f"Requires-Dist: {requirement}" for requirement in requires]
    (info / "METADATA").write_text("\n".join(lines) + "\n")
    if tag:
        (info / "WHEEL").write_text(f"Wheel-Version: 1.0\nTag: {tag}\n")


@pytest.fixture
def legacy_site(tmp_path):
    site = tmp_path / "site"
    site.mkdir()
    marker = tmp_path / "imported"
    _dist(site, "struct-sdk", "0.5.25", ("opentelemetry-api>=1.45.1", "struct-sdk-native<0.2,>=0.1.13",
                                         'anthropic>=0.30.0; extra == "anthropic"'))
    _dist(site, "struct-sdk-native", "0.1.15", tag="cp312-cp312-manylinux_2_28_x86_64")
    for name in ("opentelemetry-api", "opentelemetry-sdk", "opentelemetry-exporter-otlp-proto-http"):
        _dist(site, name, "1.46.1")
    (site / "struct_sdk").mkdir()
    (site / "struct_sdk" / "__init__.py").write_text(textwrap.dedent(f"""
        open({str(marker)!r}, "w").close()
        raise ImportError("cannot import name 'LogExportResult' from 'opentelemetry.sdk._logs.export' "
                          "(/home/customer/app/.venv/lib/python3.12/site-packages/export.py)")
    """))
    (site / "struct_sdk_native").mkdir()
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent("""
        from collections import namedtuple
        def capability_report():
            return namedtuple("R", "available reason native_version")(True, None, "0.1.15")
    """))
    project = tmp_path / "project"
    project.mkdir()
    (project / "uv.lock").write_text("")
    return site, project, marker


@pytest.mark.parametrize(
    ("body", "error"),
    [
        ("import time\ntime.sleep(30)\n", "the import check timed out after 2 s"),
        ("import os\nos._exit(3)\n", "the import check exited with status 3"),
        ("import sys\nsys.stdout.write('x' * 4_000_000)\nsys.stdout.flush()\nimport os\nos._exit(0)\n",
         "the import check exited with status 0"),
        ("import sys\nwhile True:\n    sys.stdout.write('o' * 65536)\n    sys.stderr.write('e' * 65536)\n",
         "the import check timed out after 2 s"),
        ("import subprocess, sys\nsubprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
         "import os\nos._exit(4)\n", "the import check exited with status 4"),
        ("import subprocess, sys, time\nsubprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
         "time.sleep(30)\n", "the import check timed out after 2 s"),
    ],
)
def test_a_probe_that_hangs_crashes_or_floods_ends_bounded_and_undetermined(tmp_path, monkeypatch, body, error):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    (site / "struct_sdk_native" / "__init__.py").write_text(body)
    monkeypatch.setattr(check, "PROBE_TIMEOUT_SECONDS", 2)
    started = time.monotonic()
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p])
    assert found == {"ran": False, "category": "timeout" if "timed out" in error else "crashed", "error": error}
    # Descendants holding the output pipes are stopped with the probe, so the check stays bounded.
    assert time.monotonic() - started < 15
    env = facts(WORKING, probe=found)
    assert check.diagnose(env)["verdict"] == "undetermined"


def test_a_huge_exception_message_still_reports_its_type_and_category(tmp_path):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    (site / "struct_sdk_native" / "__init__.py").write_text("raise ImportError('x' * 1_000_000)\n")
    raw: dict = {}
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p], raw=raw)
    assert found["ran"] is True and found["capture"]["detail"]["category"] == "import_failed"
    assert len(raw["capture"]) == 4000


def test_two_long_unicode_errors_both_keep_their_categories(tmp_path):
    site = tmp_path / "site"
    for package in ("struct_sdk_native", "struct_sdk"):
        (site / package).mkdir(parents=True)
        (site / package / "__init__.py").write_text("raise ImportError('\\U0001F600' * 5000)\n")
    raw: dict = {}
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p], raw=raw)
    assert found["ran"] is True and found["capture"]["detail"]["category"] == "import_failed"
    assert found["sdk_import"]["detail"]["category"] == "import_failed"
    assert set(raw) == {"capture", "sdk_import"} and all(0 < len(text) <= 4000 for text in raw.values())


def test_an_oversized_module_name_is_dropped_and_the_category_kept(tmp_path):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    (site / "struct_sdk_native" / "__init__.py").write_text("raise ModuleNotFoundError('x', name='m' * 100_000)\n")
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p], raw={})
    assert found["ran"] is True and found["capture"]["detail"]["category"] == "missing_module"
    assert found["capture"]["detail"]["module"] is None


def test_crash_output_is_cut_like_any_error_text(tmp_path):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    (site / "struct_sdk_native" / "__init__.py").write_text(
        "import os, sys\nsys.stderr.write('y' * 10_000 + '\\n')\nsys.stderr.flush()\nos._exit(3)\n")
    raw: dict = {}
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p], raw=raw)
    assert found["ran"] is False and found["category"] == "crashed" and len(raw["probe"]) == 4000


def test_a_result_followed_by_a_failed_exit_is_not_trusted(tmp_path):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent("""
        import atexit, os
        from collections import namedtuple
        atexit.register(lambda: os._exit(5))
        def capability_report():
            return namedtuple("R", "available reason native_version")(True, None, "0.2.3")
    """))
    (site / "struct_sdk").mkdir()
    (site / "struct_sdk" / "__init__.py").write_text("")
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p])
    assert found == {"ran": False, "category": "crashed",
                     "error": "the import check reported its result, then exited with status 5"}
    assert check.diagnose(facts(WORKING, probe=found))["verdict"] == "undetermined"


def test_a_reader_that_fails_to_start_still_stops_the_probe(tmp_path, monkeypatch):
    site = tmp_path / "site"
    (site / "struct_sdk_native").mkdir(parents=True)
    pid_file = tmp_path / "pid"
    (site / "struct_sdk_native" / "__init__.py").write_text(
        f"import os, time\nopen({str(pid_file)!r}, 'w').write(str(os.getpid()))\ntime.sleep(60)\n")
    starts = []
    real_start = check._Tail.start

    def start(self):
        starts.append(self)
        if len(starts) == 2:
            time.sleep(1)
            raise RuntimeError("can't start new thread")
        real_start(self)

    monkeypatch.setattr(check._Tail, "start", start)
    found = check.probe(paths=[str(site)] + [p for p in sys.path if p])
    assert found == {"ran": False, "category": "probe_failed", "error": "RuntimeError (probe_failed)"}
    pid = int(pid_file.read_text())
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)


@pytest.mark.skipif(os.name != "posix", reason="POSIX signals")
@pytest.mark.parametrize(("signum", "status"), [(signal.SIGTERM, -signal.SIGTERM), (signal.SIGINT, None)])
def test_a_cancelled_check_stops_the_probe_and_its_descendants(tmp_path, signum, status):
    site, tmp = tmp_path / "site", tmp_path / "tmp"
    (site / "struct_sdk_native").mkdir(parents=True)
    tmp.mkdir()
    pids = tmp_path / "pids"
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent(f"""
        import os, subprocess, sys, time
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        open({str(pids)!r}, "w").write("%d %d" % (os.getpid(), child.pid))
        time.sleep(120)
    """))
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site), TMPDIR=str(tmp))
    checker = subprocess.Popen([sys.executable, str(CHECKER), "--json"], cwd=tmp_path, env=env,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    deadline = time.monotonic() + 30
    while not (pids.exists() and len(pids.read_text().split()) == 2) and time.monotonic() < deadline:
        time.sleep(0.1)
    started = time.monotonic()
    checker.send_signal(signum)
    checker.communicate(timeout=15)
    assert time.monotonic() - started < 10
    if status is not None:
        assert checker.returncode == status
    else:
        assert checker.returncode != 0
    time.sleep(0.5)
    for pid in map(int, pids.read_text().split()):
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    assert list(tmp.iterdir()) == []


_SIGNAL_AT_START = r'''
import os, runpy, signal, subprocess, sys, time
pids, checker, signum = sys.argv[1], sys.argv[2], int(sys.argv[3])
real = subprocess.Popen
class Started(real):
    def __init__(self, args, *rest, **kwargs):
        super().__init__(args, *rest, **kwargs)
        if "-S" in args:
            deadline = time.monotonic() + 30
            while not (os.path.exists(pids) and len(open(pids).read().split()) == 2) and time.monotonic() < deadline:
                time.sleep(0.05)
            os.kill(os.getpid(), signum)
subprocess.Popen = Started
sys.argv = [checker, "--json"]
runpy.run_path(checker, run_name="__main__")
'''


@pytest.mark.skipif(os.name != "posix", reason="POSIX signals")
@pytest.mark.parametrize("signum", [signal.SIGTERM, signal.SIGINT])
def test_a_signal_as_the_probe_starts_still_stops_it_and_its_descendants(tmp_path, signum):
    site, tmp = tmp_path / "site", tmp_path / "tmp"
    (site / "struct_sdk_native").mkdir(parents=True)
    tmp.mkdir()
    pids = tmp_path / "pids"
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent(f"""
        import os, subprocess, sys, time
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        open({str(pids)!r}, "w").write("%d %d" % (os.getpid(), child.pid))
        time.sleep(120)
    """))
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site), TMPDIR=str(tmp))
    started = time.monotonic()
    done = subprocess.run([sys.executable, "-c", _SIGNAL_AT_START, str(pids), str(CHECKER), str(int(signum))],
                          cwd=tmp_path, env=env, capture_output=True, timeout=60)
    assert time.monotonic() - started < 30
    assert done.returncode == -signum
    time.sleep(0.5)
    for pid in map(int, pids.read_text().split()):
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    assert list(tmp.iterdir()) == []


def test_a_restart_on_python_3_8_and_3_9_keeps_the_isolation_options(monkeypatch):
    flags = type("Flags", (), dict(isolated=1, ignore_environment=1, no_user_site=1, no_site=0,
                                   dont_write_bytecode=1, optimize=0, bytes_warning=0))()
    monkeypatch.setattr(check, "sys", type("Sys", (), dict(flags=flags, warnoptions=["error"],
                                                          _xoptions={"utf8": True, "dev": "1"}))())
    assert check._interpreter_options() == ["-I", "-B", "-Werror", "-Xutf8", "-Xdev=1"]
    flags.isolated, flags.no_site = 0, 1
    assert check._interpreter_options()[:3] == ["-E", "-s", "-S"]


def _run(site: Path, project: Path, *args: str) -> subprocess.CompletedProcess:
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site), STRUCT_INGEST_KEY="pk-v2.secret-value-123",
               OTEL_SERVICE_NAME="checkout-api")
    return subprocess.run([sys.executable, str(CHECKER), *args], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)


def test_the_script_diagnoses_a_legacy_install_that_cannot_import(legacy_site):
    site, project, marker = legacy_site
    done = _run(site, project, "--json")
    assert done.returncode == 1, done.stderr
    result = json.loads(done.stdout)
    assert result["checker_version"] == "3"
    assert (result["verdict"], result["certainty"]) == ("import_incompatible", "confirmed")
    assert result["reason"] == "ImportError (missing_name: LogExportResult from opentelemetry.sdk._logs.export)"
    assert 'uv add "struct-sdk>=0.5.32"' in result["recovery"]
    assert result["facts"]["key"] == "signed_ingest"
    assert result["facts"]["service"]["name"] == "checkout-api"
    assert result["facts"]["sdk_requires"] == ["opentelemetry-api>=1.45.1", "struct-sdk-native<0.2,>=0.1.13"]
    assert marker.exists()
    for leaked in ("secret-value-123", "/home/customer", str(site), str(project)):
        assert leaked not in done.stdout


def test_the_text_report_names_versions_and_one_next_step(legacy_site):
    site, project, _ = legacy_site
    done = _run(site, project)
    assert done.returncode == 1
    assert "Verdict:   import_incompatible (confirmed)" in done.stdout
    assert "struct-sdk:    0.5.25 (requires struct-sdk-native <0.2,>=0.1.13); import failed" in done.stdout
    assert "struct-sdk-native 0.1.15, compiled wheel cp312-cp312-manylinux_2_28_x86_64" in done.stdout
    assert done.stdout.count("Next step:") == 1
    assert "secret-value-123" not in done.stdout


def test_metadata_only_never_imports_the_sdk(legacy_site):
    site, project, marker = legacy_site
    done = _run(site, project, "--metadata-only", "--json")
    result = json.loads(done.stdout)
    assert (result["verdict"], result["certainty"]) == ("import_incompatible", "likely")
    assert not marker.exists()


def test_a_relative_pythonpath_is_read_from_where_the_checker_runs(legacy_site):
    site, project, marker = legacy_site
    relative = os.path.relpath(site, project)
    done = _run(Path(relative), project, "--json")
    result = json.loads(done.stdout)
    assert (result["verdict"], result["certainty"]) == ("import_incompatible", "confirmed")
    assert marker.exists()


def test_an_auto_instrumentation_hook_on_the_path_never_runs_in_the_probe(legacy_site, tmp_path):
    site, project, _ = legacy_site
    hook = tmp_path / "otel" / "opentelemetry" / "instrumentation" / "auto_instrumentation"
    hook.mkdir(parents=True)
    starts = tmp_path / "starts"
    (hook / "sitecustomize.py").write_text(f"open({str(starts)!r}, 'a').write('start\\n')\n")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=os.pathsep.join([str(hook), str(site)]))
    done = subprocess.run([sys.executable, str(CHECKER), "--json"], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert found["facts"]["probe"]["ran"] is True and found["facts"]["startup_hook"] == "ran"
    assert found["verdict"] == "import_incompatible"
    # Python ran the hook once before the checker; the restarted checker and its probe never did.
    assert starts.read_text() == "start\n"
    shown = subprocess.run([sys.executable, str(CHECKER)], cwd=project, env=env,
                           capture_output=True, text=True, timeout=120).stdout
    assert "OTEL_PYTHON_DISTRO=none OTEL_PYTHON_CONFIGURATOR=none" in shown
    env.update(OTEL_PYTHON_DISTRO="none", OTEL_PYTHON_CONFIGURATOR="none")
    quiet = subprocess.run([sys.executable, str(CHECKER), "--json"], cwd=project, env=env,
                           capture_output=True, text=True, timeout=120).stdout
    assert json.loads(quiet)["facts"]["startup_hook"] == "inert"


def test_a_hook_a_pth_file_puts_back_after_the_restart_is_inert(legacy_site, tmp_path):
    site, project, _ = legacy_site
    venv = tmp_path / "venv"
    subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(venv)], check=True, timeout=120)
    python = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    packages = Path(subprocess.run([str(python), "-c", "import sysconfig; print(sysconfig.get_paths()['purelib'])"],
                                   capture_output=True, text=True, check=True).stdout.strip())
    hook = tmp_path / "otel" / "opentelemetry" / "instrumentation" / "auto_instrumentation"
    hook.mkdir(parents=True)
    starts = tmp_path / "starts"
    (hook / "sitecustomize.py").write_text(
        f"import os\nopen({str(starts)!r}, 'a').write('%s %s\\n' % (os.environ.get('OTEL_PYTHON_DISTRO'), "
        f"os.environ.get('OTEL_PYTHON_CONFIGURATOR')))\n")
    (packages / "otel_hook.pth").write_text(f"import sys; sys.path.insert(0, {str(hook)!r})\n")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=os.pathsep.join([str(hook), str(site)]), OTEL_PYTHON_DISTRO="struct")
    done = subprocess.run([str(python), str(CHECKER), "--json"], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert found["facts"]["startup_hook"] == "ran" and found["verdict"] == "import_incompatible"
    # The hook ran with the app's settings before the checker, then, put back by the .pth, inert.
    assert starts.read_text().splitlines() == ["struct None", "none none"]


def test_site_startup_code_never_runs_in_the_probe(legacy_site, tmp_path):
    site, project, _ = legacy_site
    venv = tmp_path / "venv"
    subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(venv)], check=True, timeout=120)
    python = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    packages = Path(subprocess.run([str(python), "-c", "import sysconfig; print(sysconfig.get_paths()['purelib'])"],
                                   capture_output=True, text=True, check=True).stdout.strip())
    starts = tmp_path / "starts"
    (packages / "zz_hook.pth").write_text(f"import os; open({str(starts)!r}, 'a').write('pth %d\\n' % os.getpid())\n")
    (packages / "sitecustomize.py").write_text(
        f"import os\nopen({str(starts)!r}, 'a').write('sitecustomize %d\\n' % os.getpid())\n")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site))
    done = subprocess.run([str(python), str(CHECKER), "--json"], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert found["facts"]["probe"]["ran"] is True and found["verdict"] == "import_incompatible"
    lines = starts.read_text().splitlines()
    # The hooks ran in the checker's own process before it started (a `lib64` symlink can repeat
    # the .pth, and a distribution's own sitecustomize can shadow ours), never in the probe.
    assert "pth" in {line.split()[0] for line in lines}
    assert len({line.split()[1] for line in lines}) == 1


def test_a_restart_keeps_empty_pythonpath_entries_as_the_launch_directory(legacy_site, tmp_path):
    site, project, _ = legacy_site
    for item in site.iterdir():
        shutil.copytree(item, project / item.name)
    hook = tmp_path / "otel" / "opentelemetry" / "instrumentation" / "auto_instrumentation"
    hook.mkdir(parents=True)
    (hook / "sitecustomize.py").write_text("")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=os.pathsep.join([str(hook), "", str(tmp_path / "elsewhere"), ""]))
    done = subprocess.run([sys.executable, str(CHECKER), "--json"], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert found["facts"]["startup_hook"] == "ran"
    assert found["facts"]["packages"]["struct-sdk"] == "0.5.25"
    assert (found["verdict"], found["certainty"]) == ("import_incompatible", "confirmed")


def test_a_distribution_without_a_version_is_unreadable_not_missing(tmp_path):
    site = tmp_path / "site"
    info = site / "struct_sdk-0.5.32.dist-info"
    info.mkdir(parents=True)
    (info / "METADATA").write_text("Metadata-Version: 2.1\nName: struct-sdk\n")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site))
    done = subprocess.run([sys.executable, "-W", "error", str(CHECKER), "--json", "--metadata-only"], cwd=tmp_path,
                          env=env, capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert (found["verdict"], found["reason"]) == (
        "undetermined", "struct-sdk: ValueError (metadata_unreadable)")
    assert done.stderr == "" and done.returncode == 1


@pytest.fixture
def healthy_site(tmp_path):
    """struct-sdk 0.5.32 with a RECORD, its native module and capture, and nothing else."""
    site = tmp_path / "site"
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("struct-sdk-native==0.2.3",))
    (site / "struct_sdk-0.5.32.dist-info" / "RECORD").write_text("struct_sdk/__init__.py,,\n")
    _dist(site, "struct-sdk-native", "0.2.3", tag="cp312-cp312-manylinux_2_28_x86_64")
    (site / "struct_sdk").mkdir()
    (site / "struct_sdk" / "__init__.py").write_text("")
    (site / "struct_sdk_native").mkdir()
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent("""
        from collections import namedtuple
        def capability_report():
            return namedtuple("R", "available reason native_version")(True, None, "0.2.3")
    """))
    project = tmp_path / "project"
    project.mkdir()
    return site, project


# Whether the checker counts the interpreter running these tests as capture-capable (3.14.0 to 3.14.4 isn't).
needs_capture = pytest.mark.skipif(
    not (sys.version_info[:2] in ((3, 12), (3, 13)) or sys.version_info[:3] >= (3, 14, 5)),
    reason="the checker reports no capture on this interpreter")


def _check(project: Path, pythonpath: str, *args: str) -> subprocess.CompletedProcess:
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=pythonpath)
    return subprocess.run([sys.executable, str(CHECKER), *args], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)


@pytest.mark.skipif(sys.version_info[:2] not in ((3, 12), (3, 13)), reason="capture needs CPython 3.12 or 3.13 here")
def test_a_local_struct_sdk_that_shadows_the_installed_one_is_named(healthy_site):
    site, project = healthy_site
    healthy = json.loads(_check(project, str(site), "--json").stdout)
    assert (healthy["verdict"], healthy["certainty"], healthy["facts"]["probe"]["sdk_origin"]) == (
        "ready", "confirmed", "installed")
    (project / "struct_sdk.py").write_text("")
    done = _check(project, os.pathsep.join(["", str(site)]), "--json")
    found = json.loads(done.stdout)
    assert found["facts"]["probe"]["sdk_origin"] == "other"
    assert (found["verdict"], done.returncode) == ("import_incompatible", 1)
    assert str(project) not in done.stdout and str(site) not in done.stdout


def _venv_with(site: Path, where: Path) -> Path:
    """A clean venv holding the synthetic site's packages, so nothing reaches the checker through PYTHONPATH."""
    subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(where)], check=True, timeout=120)
    python = where / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    purelib = subprocess.run([str(python), "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
                             capture_output=True, text=True, check=True, timeout=60).stdout.strip()
    shutil.copytree(site, purelib, dirs_exist_ok=True)
    return python


@pytest.mark.skipif(sys.version_info[:2] not in ((3, 12), (3, 13)), reason="capture needs CPython 3.12 or 3.13 here")
@pytest.mark.parametrize("launch", ["script", "module"])
@pytest.mark.parametrize("shadow", ["", "raise ImportError('local file')\n", None])
def test_a_checker_saved_in_the_applications_first_import_folder_sees_its_shadows(healthy_site, tmp_path, launch, shadow):
    site, project = healthy_site
    python = _venv_with(site, tmp_path / "venv")
    first = project / "src" if launch == "script" else project
    first.mkdir(exist_ok=True)
    (first / "app.py").write_text("import struct_sdk\n")
    if shadow is not None:
        (first / "struct_sdk.py").write_text(shadow)
    shutil.copy(CHECKER, first / CHECKER.name)
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_", "PYTHON"))}
    app = [str(python), "src/app.py"] if launch == "script" else [str(python), "-m", "app"]
    started = subprocess.run(app, cwd=project, env=env, capture_output=True, text=True, timeout=60)
    assert (started.returncode == 0) == (shadow != "raise ImportError('local file')\n")
    checker = [str(python), str(first.relative_to(project) / CHECKER.name), "--json"]
    done = subprocess.run(checker, cwd=project, env=env, capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    expected = "ready" if shadow is None else "import_incompatible"
    assert (found["verdict"], done.returncode) == (expected, 0 if shadow is None else 1)
    if shadow is None:
        assert "first import folder" in found["why"]
    isolated = subprocess.run([str(python), "-I", *checker[1:]], cwd=project, env=env,
                              capture_output=True, text=True, timeout=120)
    assert (json.loads(isolated.stdout)["verdict"], isolated.returncode) == ("ready", 0)


@pytest.mark.skipif(sys.version_info[:2] not in ((3, 12), (3, 13)), reason="capture needs CPython 3.12 or 3.13 here")
@pytest.mark.parametrize("shadow", [True, False])
def test_a_relative_pythonpath_is_taken_from_the_folder_the_application_starts_in(healthy_site, tmp_path, shadow):
    site, project = healthy_site
    python = _venv_with(site, tmp_path / "venv")
    (project / "src").mkdir()
    (project / "deps").mkdir()
    (project / "src" / "app.py").write_text("import struct_sdk\n")
    if shadow:
        (project / "deps" / "struct_sdk.py").write_text("raise ImportError('local file')\n")
    shutil.copy(CHECKER, project / "src" / CHECKER.name)
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_", "PYTHON"))}
    env.update(PYTHONPATH="deps")
    started = subprocess.run([str(python), "src/app.py"], cwd=project, env=env, capture_output=True, timeout=60)
    assert (started.returncode == 0) == (not shadow)
    checker = [str(python), os.path.join("src", CHECKER.name), "--json"]
    done = subprocess.run(checker, cwd=project, env=env, capture_output=True, text=True, timeout=120)
    assert (json.loads(done.stdout)["verdict"], done.returncode) == (("import_incompatible", 1) if shadow else ("ready", 0))
    isolated = subprocess.run([str(python), "-I", *checker[1:]], cwd=project, env=env,
                              capture_output=True, text=True, timeout=120)
    assert (json.loads(isolated.stdout)["verdict"], isolated.returncode) == ("ready", 0)


@needs_capture
@pytest.mark.parametrize("reported", ["client_not_approved", "invalid_plan"])
def test_an_sdk_version_that_is_not_a_version_never_reaches_a_version_conclusion(healthy_site, reported):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text().replace("Version: 0.5.32", "Version: latest-build"))
    done = _check(project, str(site), "--json", "--reported", reported)
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == ("undetermined", 1)
    assert found["reason"] == "%s; struct-sdk version unreadable" % reported
    assert "should be approved" not in found["recovery"] and "current package pair" not in found["why"]


@needs_capture
@pytest.mark.parametrize(("requirement", "verdict"), [
    ("wrapt>=99; python_version >= '3.8'", "import_incompatible"),
    ("wrapt>=99; python_version < '3.8'", "ready"),
    ("wrapt>=99; extra == 'example'", "ready"),
    ("wrapt @ https://example.invalid/wrapt.whl", "undetermined"),
])
def test_a_requirement_with_a_marker_or_reference_is_checked_by_the_script(healthy_site, requirement, verdict):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: %s\n" % requirement)
    _dist(site, "wrapt", "2.5.2")
    done = _check(project, str(site), "--json")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == (verdict, 0 if verdict == "ready" else 1)
    assert "example.invalid" not in done.stdout


@needs_capture
@pytest.mark.parametrize(("requirement", "verdict"), [
    ("wrapt>=1. 99", "undetermined"), ("wrapt>=1.0)", "undetermined"), ("wrapt>=\t99.0", "import_incompatible")])
def test_a_malformed_specifier_is_checked_by_the_script(healthy_site, requirement, verdict):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: %s\n" % requirement)
    _dist(site, "wrapt", "2.5.2")
    done = _check(project, str(site), "--json")
    assert (json.loads(done.stdout)["verdict"], done.returncode) == (verdict, 1)


@needs_capture
@pytest.mark.parametrize("requirement", ["wrapt[>=99]>=1.0", "wrapt[extra]>=1.0"])
def test_malformed_extras_are_checked_by_the_script(healthy_site, requirement):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: %s\n" % requirement)
    _dist(site, "wrapt", "2.5.2")
    done = _check(project, str(site), "--json")
    expected = ("ready", 0) if requirement == "wrapt[extra]>=1.0" else ("undetermined", 1)
    assert (json.loads(done.stdout)["verdict"], done.returncode) == expected


@needs_capture
@pytest.mark.parametrize("owner", ["struct-sdk", "opentelemetry-api"])
@pytest.mark.parametrize(("marker", "verdict"), [
    ("unknown_variable == '1'", "undetermined"),
    ("python_version >= '3.0'", "import_incompatible"),
    ("python_version < '3.0'", "ready"),
])
def test_an_absent_dependency_counts_only_when_its_marker_holds(healthy_site, owner, marker, verdict):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: opentelemetry-api>=1.0\n")
    _dist(site, "opentelemetry-api", "1.46.1")
    owned = site / ("struct_sdk-0.5.32.dist-info" if owner == "struct-sdk" else "opentelemetry_api-1.46.1.dist-info")
    (owned / "METADATA").write_text((owned / "METADATA").read_text() + "Requires-Dist: example-helper>=1; %s\n" % marker)
    done = _check(project, str(site), "--json")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == (verdict, 0 if verdict == "ready" else 1)
    if verdict == "undetermined":
        assert "example-helper unreadable" in found["reason"] and "not installed" in found["reason"]


@needs_capture
@pytest.mark.parametrize("owner", ["struct-sdk", "opentelemetry-api"])
@pytest.mark.parametrize(("requirement", "installed", "verdict"), [
    ("example-helper~=1", None, "undetermined"),
    ("example-helper>=1.0+local", None, "undetermined"),
    ("example-helper~=1.0", None, "import_incompatible"),
    ("example-helper>=1.0", None, "import_incompatible"),
    ("example-helper==1.0+local", None, "import_incompatible"),
    ("example-helper~=1", "1.2", "undetermined"),
    ("example-helper~=1.0", "1.2", "ready"),
    ("example-helper>=1.0", "1.2", "ready"),
    ("example-helper==1.0+local", "1.0+local", "ready"),
])
def test_an_undefined_comparison_is_unreadable_whether_or_not_installed(healthy_site, owner, requirement, installed, verdict):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: opentelemetry-api>=1.0\n")
    _dist(site, "opentelemetry-api", "1.46.1")
    if installed:
        _dist(site, "example-helper", installed)
    owned = site / ("struct_sdk-0.5.32.dist-info" if owner == "struct-sdk" else "opentelemetry_api-1.46.1.dist-info")
    (owned / "METADATA").write_text((owned / "METADATA").read_text() + "Requires-Dist: %s\n" % requirement)
    done = _check(project, str(site), "--json")
    assert (json.loads(done.stdout)["verdict"], done.returncode) == (verdict, 0 if verdict == "ready" else 1)


@needs_capture
@pytest.mark.parametrize(("requirement", "verdict"), [
    ("opentelemetry-example>=1; unknown_variable == '1'", "undetermined"),
    ("opentelemetry-example>=1; python_version >= '3.0'", "import_incompatible"),
    ("opentelemetry-example>=1; python_version < '3.0'", "ready"),
    ("opentelemetry-example>=1.0+local", "import_incompatible"),
])
def test_a_reached_package_counts_only_when_every_marker_on_its_path_holds(healthy_site, requirement, verdict):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: %s\n" % requirement)
    _dist(site, "opentelemetry-example", "1.0", ("example-helper>=1",))
    done = _check(project, str(site), "--json")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == (verdict, 0 if verdict == "ready" else 1)
    assert ("opentelemetry-example" in found["facts"]["otel_uncertain"]) == (verdict == "undetermined")
    if verdict == "undetermined":
        assert "example-helper >=1, required by opentelemetry-example 1.0, which may not apply" in found["reason"]
    if verdict == "import_incompatible":
        assert "example-helper >=1, required by opentelemetry-example 1.0 (installed: missing)" in found["why"]


def test_zero_spans_check_the_opt_out_before_the_identity():
    found = check.diagnose(facts(WORKING, key="api_key"), reported="no_data_yet", service_telemetry="absent")
    assert "passes observations=False" in found["why"]
    recovery = found["recovery"]
    assert recovery.startswith("Send one new request")
    assert recovery.index("observations=False") < recovery.index("exact service name and environment")


def test_spans_seen_do_not_confirm_a_current_matching_process():
    env = facts(WORKING, service={"name": "checkout-api", "environment": "production"})
    found = check.diagnose(env, reported="no_data_yet", service_telemetry="seen")
    assert (found["verdict"], found["certainty"]) == ("absent_traffic", "possible")
    assert "a current matching process is not confirmed" in found["why"]
    assert "service.name=checkout-api, deployment.environment.name=production" in found["why"]
    recovery = found["recovery"]
    assert recovery.index("exact service name and environment") < recovery.index("observations=False")


THIS_PYTHON = "%d.%d" % sys.version_info[:2]

# Runs the checker with platform.version() returning argv[1].
_WITH_PLATFORM_VERSION = r'''
import platform, runpy, sys
version = sys.argv[1]
platform.version = lambda: version
sys.argv = sys.argv[2:]
runpy.run_path(sys.argv[0], run_name="__main__")
'''


@needs_capture
@pytest.mark.parametrize(("literal", "applies"), [("#1  SMP  PREEMPT", True), ("#1 SMP PREEMPT", False)])
def test_a_marker_literal_keeps_its_own_spacing(healthy_site, literal, applies):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: wrapt>=99; platform_version == '%s'\n" % literal)
    _dist(site, "wrapt", "2.5.2")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site))
    done = subprocess.run([sys.executable, "-c", _WITH_PLATFORM_VERSION, "#1  SMP  PREEMPT", str(CHECKER), "--json"],
                          cwd=project, env=env, capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == (("import_incompatible", 1) if applies else ("ready", 0))


@needs_capture
@pytest.mark.parametrize(("marker", "applies"), [
    ("python_version == '%s.*'" % THIS_PYTHON, True),
    ("python_version == '3.7.*'", False),
    ("python_version != '%s.*'" % THIS_PYTHON, False),
    ("python_version != '3.7.*'", True),
])
@pytest.mark.parametrize("wrapt", ["2.5.2", None])
def test_a_wildcard_marker_is_checked_by_the_script(healthy_site, marker, applies, wrapt):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: wrapt>=99; %s\n" % marker)
    if wrapt:
        _dist(site, "wrapt", wrapt)
    done = _check(project, str(site), "--json")
    found = json.loads(done.stdout)
    expected = ("import_incompatible", 1) if applies else ("ready", 0)
    assert (found["verdict"], done.returncode) == expected
    if applies:
        assert "wrapt >=99" in found["why"]


@needs_capture
@pytest.mark.parametrize("owner", ["struct-sdk", "opentelemetry-api"])
def test_a_requirement_with_no_package_name_is_unreadable_never_skipped(healthy_site, owner):
    site, project = healthy_site
    metadata = site / "struct_sdk-0.5.32.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text() + "Requires-Dist: opentelemetry-api>=1.0\n")
    _dist(site, "opentelemetry-api", "1.46.1")
    owned = site / ("struct_sdk-0.5.32.dist-info" if owner == "struct-sdk" else "opentelemetry_api-1.46.1.dist-info")
    (owned / "METADATA").write_text((owned / "METADATA").read_text() + "Requires-Dist: ??? /opt/Example Client\n")
    done = _check(project, str(site), "--json")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == ("undetermined", 1)
    assert "an unreadable requirement" in found["reason"] and "Example" not in done.stdout
    assert check.UNREADABLE_REQUIREMENT in json.dumps(found["facts"])


@needs_capture
def test_a_native_version_that_is_not_a_version_never_reaches_a_current_pair_claim(healthy_site):
    site, project = healthy_site
    metadata = site / "struct_sdk_native-0.2.3.dist-info" / "METADATA"
    metadata.write_text(metadata.read_text().replace("Version: 0.2.3", "Version: latest-build"))
    done = _check(project, str(site), "--json", "--reported", "invalid_plan")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == ("undetermined", 1)
    assert found["reason"] == "invalid_plan; struct-sdk-native version unreadable"
    assert "current package pair" not in found["why"] and "Don't change package versions" not in found["recovery"]
    denied = json.loads(_check(project, str(site), "--json", "--reported", "configuration_forbidden").stdout)
    assert denied["verdict"] == "permission_denied"


def test_import_finders_from_startup_code_are_found_in_a_real_interpreter(healthy_site, tmp_path):
    site, project = healthy_site
    venv = tmp_path / "venv"
    subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(venv)], check=True, timeout=120)
    python = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    packages = Path(subprocess.run([str(python), "-c", "import sysconfig; print(sysconfig.get_paths()['purelib'])"],
                                   capture_output=True, text=True, check=True).stdout.strip())
    (packages / "__editable___demo_finder.py").write_text(textwrap.dedent("""
        import sys
        class _EditableFinder:
            @classmethod
            def find_spec(cls, fullname, path=None, target=None):
                return None
        def install():
            sys.meta_path.append(_EditableFinder)
    """))
    (packages / "__editable__.demo-1.0.pth").write_text("import __editable___demo_finder; __editable___demo_finder.install()\n")
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site))
    done = subprocess.run([str(python), str(CHECKER), "--json"], cwd=project, env=env,
                          capture_output=True, text=True, timeout=120)
    found = json.loads(done.stdout)
    assert found["facts"]["import_finders"] == ["__editable___demo_finder._EditableFinder"]
    assert (found["verdict"], done.returncode) == ("undetermined", 1)
    (packages / "__editable__.demo-1.0.pth").unlink()
    clean_run = json.loads(subprocess.run([str(python), str(CHECKER), "--json"], cwd=project, env=env,
                                          capture_output=True, text=True, timeout=120).stdout)
    assert clean_run["facts"]["import_finders"] == []


def test_windows_reports_unsupported_without_starting_the_import_check(monkeypatch):
    monkeypatch.setattr(check.sys, "platform", "win32")
    monkeypatch.setattr(check, "probe", lambda paths=None: pytest.fail("the probe started on Windows"))
    found = check.collect(run_probe=True, environ={})
    assert found["probe"] == {"ran": False, "category": "skipped",
                              "error": "skipped on Windows, where Observations aren't supported"}
    verdict = check.diagnose(facts(WORKING, python__platform="win32", python__machine="AMD64", probe=found["probe"]))
    assert (verdict["verdict"], verdict["certainty"]) == ("native_unavailable", "confirmed")


def test_opentelemetry_packages_out_of_step_with_each_other_are_named():
    env = facts(WORKING, **{"packages__opentelemetry-api": "1.45.1"})
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("import_incompatible", "likely")
    assert "opentelemetry-api ==1.46.1, required by opentelemetry-sdk 1.46.1 (installed: 1.45.1)" in found["why"]


def test_unreadable_opentelemetry_requirements_are_never_ready():
    found = check.diagnose(facts(WORKING, **{"otel_requires__opentelemetry-sdk": None}))
    assert found["verdict"] == "undetermined" and "opentelemetry-sdk's requirements" in found["reason"]


def test_the_script_checks_the_opentelemetry_packages_own_requirements(tmp_path):
    site = tmp_path / "site"
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("opentelemetry-api>=1.45.1", "opentelemetry-sdk>=1.27.0",
                                         "struct-sdk-native==0.2.3"))
    _dist(site, "struct-sdk-native", "0.2.3", tag="cp312-cp312-manylinux_2_28_x86_64")
    _dist(site, "opentelemetry-api", "1.45.1")
    _dist(site, "opentelemetry-sdk", "1.46.1", ("opentelemetry-api==1.46.1",
                                                "opentelemetry-semantic-conventions==0.67b1"))
    _dist(site, "opentelemetry-semantic-conventions", "0.67b1", ("opentelemetry-api==1.46.1",))
    done = _check(tmp_path, str(site), "--json", "--metadata-only")
    found = json.loads(done.stdout)
    assert (found["verdict"], done.returncode) == ("import_incompatible", 1)
    assert "opentelemetry-api ==1.46.1, required by opentelemetry-sdk 1.46.1 (installed: 1.45.1)" in found["why"]
    assert "required by opentelemetry-semantic-conventions 0.67b1" in found["why"]
    assert found["facts"]["otel_requires"]["opentelemetry-api"] == []


MALFORMED_NATIVE = ['0.2.3$(touch pwned)', '0.2.3"; touch pwned; "', "0.2.3`touch pwned`", "0.2.3' && touch pwned '"]


@pytest.mark.parametrize("version", MALFORMED_NATIVE)
def test_a_native_version_that_is_not_a_version_never_reaches_a_command(version):
    env = facts(WORKING, native_wheel_tags=["py3-none-any"], probe={"ran": False, "error": "skipped (--metadata-only)"},
                **{"packages__struct-sdk-native": version})
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("undetermined", "possible")
    assert version not in found["recovery"] and "touch" not in found["recovery"]
    shadowed = check.diagnose(facts(WORKING, probe__capture={"available": True, "reason": None, "native_version": "0.2.1"},
                                    **{"packages__struct-sdk-native": version}))
    assert "touch" not in shadowed["recovery"]


@pytest.mark.parametrize("version", MALFORMED_NATIVE)
def test_the_script_never_puts_malformed_native_metadata_in_a_command(tmp_path, version):
    site = tmp_path / "site"
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("struct-sdk-native==0.2.3",))
    _dist(site, "struct-sdk-native", version, tag="py3-none-any")
    for mode in ((), ("--json",)):
        done = _check(tmp_path, str(site), "--metadata-only", *mode)
        recovery = json.loads(done.stdout)["recovery"] if mode else done.stdout.split("Next step:", 1)[1].split("\n", 1)[0]
        assert done.returncode == 1 and "touch" not in recovery
    assert not (tmp_path / "pwned").exists()


@pytest.mark.parametrize(("python", "runtime"), [
    ({"libc": "glibc 2.17"}, "glibc 2.28 or later"),
    ({"platform": "darwin", "machine": "arm64", "macos": "10.15.7", "libc": None}, "macOS 11 or later"),
])
@pytest.mark.parametrize("version", MALFORMED_NATIVE)
def test_malformed_native_metadata_on_an_old_runtime_still_names_the_runtime(python, runtime, version):
    env = facts(WORKING, native_wheel_tags=["py3-none-any"], probe={"ran": False, "error": "skipped (--metadata-only)"},
                **{"packages__struct-sdk-native": version}, **{"python__" + key: value for key, value in python.items()})
    found = check.diagnose(env)
    assert (found["verdict"], found["certainty"]) == ("native_unavailable", "confirmed")
    assert runtime in found["recovery"] and "touch" not in found["recovery"]


def test_probe_and_metadata_fields_are_kept_only_when_they_parse():
    secret, path = "pk-v2.SECRETSECRET", "/home/someone/private"
    raw: dict = {}
    found = check._probe_result({
        "capture": {"available": False, "reason": "native_module_failed %s" % path, "native_version": "0.2.3" + path},
        "sdk_import": {"ok": False, "error": {"type": "Error %s" % secret, "category": "made_up", "module": path,
                                              "name": "x y", "errno": "2", "text": "Error: %s %s" % (path, secret)}},
        "sdk_origin": path,
    }, raw)
    assert found["capture"] == {"available": False, "reason": "unreadable", "native_version": "unreadable"}
    assert found["sdk_import"] == {"ok": False, "error": "Exception (raised)", "detail": {
        "type": "Exception", "category": "raised", "module": None, "name": None, "errno": None}}
    assert found["sdk_origin"] == "unknown"
    assert raw == {"sdk_import": "Error: %s %s" % (path, secret)}
    assert check.shown_version("0.2.3 %s" % path) == "unreadable" and check.shown_version(" 0.2.3 ") == "0.2.3"
    assert check.parse_requirement("wrapt (<2, %s)" % path) == ("wrapt", "unreadable")


def test_the_script_shows_metadata_that_is_not_a_version_as_unreadable(tmp_path):
    site = tmp_path / "site"
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("struct-sdk-native==0.2.3", "opentelemetry-api>=1.45.1"))
    _dist(site, "struct-sdk-native", "0.2.3", tag="py3-none-any")
    info = site / "struct_sdk_native-0.2.3.dist-info" / "METADATA"
    info.write_text(info.read_text().replace("Version: 0.2.3", "Version: 0.2.3 /home/someone/x pk-v2.SECRETSECRET"))
    _dist(site, "opentelemetry-api", "1.46.1")
    info = site / "opentelemetry_api-1.46.1.dist-info" / "METADATA"
    info.write_text(info.read_text().replace("Version: 1.46.1", "Version: /home/someone/otel"))
    for mode in ((), ("--json",)):
        done = _check(tmp_path, str(site), "--metadata-only", *mode)
        assert done.returncode == 1 and "Traceback" not in done.stderr
        assert "/home/someone" not in done.stdout and "SECRETSECRET" not in done.stdout
        if mode:
            assert json.loads(done.stdout)["verdict"] in ("undetermined", "native_unavailable", "import_incompatible")


@pytest.mark.parametrize(("version", "specifier", "expected"), [
    ("1!1.46.1", "==1!1.46.*", True), ("1!1.47.0", "==1!1.46.*", False), ("1.46.1", "==1!1.46.*", False),
    ("1!1.46.1", "!=1!1.46.*", False), ("1.46.1", "!=1!1.46.*", True), ("1.46.1", "==0!1.46.*", True),
])
def test_epoch_wildcards(version, specifier, expected):
    assert check.satisfies(version, specifier) is expected


@pytest.mark.parametrize(("args", "problem"), [
    (("--reported", "pk-v2.SECRETSECRET/home/someone/x"), "argument --reported: invalid choice"),
    (("--json=pk-v2.SECRETSECRET/home/someone/x",), "argument --json: ignored explicit argument"),
    (("--metadata-only=pk-v2.SECRETSECRET/home/someone/x",), "argument --metadata-only: ignored explicit argument"),
    (("--service-telemetry=pk-v2.SECRETSECRET/home/someone/x",), "argument --service-telemetry: invalid choice"),
    (("--include-error-text=pk-v2.SECRETSECRET/home/someone/x",), "argument --include-error-text: ignored explicit argument"),
    (("pk-v2.SECRETSECRET/home/someone/x",), "error: unrecognized arguments\n"),
    (("--example=pk-v2.SECRETSECRET/home/someone/x",), "error: unrecognized arguments\n"),
    (("--reported",), "argument --reported: expected one argument"),
])
def test_usage_errors_never_echo_paths_or_keys(legacy_site, args, problem):
    site, project, _ = legacy_site
    done = _run(site, project, *args)
    assert done.returncode == 2 and "SECRETSECRET" not in done.stderr + done.stdout
    assert "/home/someone" not in done.stderr + done.stdout and problem in done.stderr


MARKERS = ("Example", "Client", "SECRETSECRET")


@pytest.mark.parametrize(("body", "category", "detail"), [
    ("import example_absent_module\n", "missing_module", {"module": "example_absent_module"}),
    ("from os import example_absent_name\n", "missing_name", {"module": "os", "name": "example_absent_name"}),
    ("import ctypes\nctypes.CDLL('/opt/Example Client/native.so')\n", "native_load_failed", {}),
    ("raise ImportError('/opt/Example Client/x.so: undefined symbol: pk-v2.SECRETSECRET')\n", "symbol_missing", {}),
    ("raise ImportError('/opt/Example Client/x.so: wrong ELF class: ELFCLASS32')\n", "abi_mismatch", {}),
    ("open('/opt/Example Client/config.json')\n", "os_error", {"errno": 2}),
    ("raise RuntimeError('/opt/Example Client')\n", "raised", {}),
])
def test_an_import_error_is_reported_by_category_and_its_text_only_on_request(tmp_path, body, category, detail):
    site = tmp_path / "site"
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("struct-sdk-native==0.2.3",))
    _dist(site, "struct-sdk-native", "0.2.3", tag="py3-none-any")
    (site / "struct_sdk").mkdir()
    (site / "struct_sdk" / "__init__.py").write_text(body)
    shown = [_check(tmp_path, str(site), *mode) for mode in ((), ("--json",))]
    for done in shown:
        assert done.returncode == 1 and "Traceback" not in done.stderr
        assert not any(marker in done.stdout + done.stderr for marker in MARKERS)
    found = json.loads(shown[1].stdout)
    sdk_import = found["facts"]["probe"]["sdk_import"]
    assert found["verdict"] == "import_incompatible" and found["reason"] == sdk_import["error"]
    assert sdk_import["detail"]["category"] == category and "error_text" not in found["facts"]
    assert {key: sdk_import["detail"][key] for key in detail} == detail
    text_mode = _check(tmp_path, str(site), "--include-error-text")
    json_mode = json.loads(_check(tmp_path, str(site), "--json", "--include-error-text").stdout)
    assert "may contain file paths" in text_mode.stdout and "sdk_import: " in text_mode.stdout
    assert json_mode["facts"]["error_text"]["sdk_import"].split(":")[0] == sdk_import["detail"]["type"]
    if "Example" in body:
        assert "Example Client" in text_mode.stdout and "Example Client" in json_mode["facts"]["error_text"]["sdk_import"]


_SIMULATED = r'''
import argparse, importlib.metadata, json, os, platform, re, runpy, subprocess, sys, sysconfig, tempfile, threading
spec = json.loads(sys.argv[1])
sysconfig.get_config_vars()  # loaded for this host before sys.platform changes
sys.platform = spec["platform"]
platform.machine = lambda: spec["machine"]
platform.mac_ver = lambda: (spec["macos"], ("", "", ""), "")
platform.libc_ver = lambda *args, **kwargs: ("", "")
platform.python_version = lambda: "3.12.8"  # a capture-capable CPython, whatever runs the tests
real = subprocess.Popen
class Recorded(real):
    def __init__(self, *args, **kwargs):
        open(spec["marker"], "a").write("probe\n")
        super().__init__(*args, **kwargs)
subprocess.Popen = Recorded
sys.argv = [spec["checker"]] + spec["args"]
runpy.run_path(spec["checker"], run_name="__main__")
'''


def _simulated(tmp_path: Path, site: Path, platform_name: str, machine: str, macos: str, *args: str):
    marker = tmp_path / "probes"
    marker.unlink(missing_ok=True)
    spec = {"platform": platform_name, "machine": machine, "macos": macos, "marker": str(marker),
            "checker": str(CHECKER), "args": list(args)}
    env = {key: value for key, value in os.environ.items() if not key.startswith(("STRUCT_", "OTEL_"))}
    env.update(PYTHONPATH=str(site))
    done = subprocess.run([sys.executable, "-c", _SIMULATED, json.dumps(spec)], cwd=tmp_path, env=env,
                          capture_output=True, text=True, timeout=120)
    return done, marker.read_text().count("probe") if marker.exists() else 0


def _fallback_site(tmp_path: Path, native_version: str) -> Path:
    site = tmp_path / "site"
    shutil.rmtree(site, ignore_errors=True)
    site.mkdir()
    _dist(site, "struct-sdk", "0.5.32", ("struct-sdk-native==0.2.3", "opentelemetry-api>=1.45.1"))
    (site / "struct_sdk-0.5.32.dist-info" / "RECORD").write_text("struct_sdk/__init__.py,,\n")
    (site / "struct_sdk").mkdir()
    (site / "struct_sdk" / "__init__.py").write_text("")
    _dist(site, "struct-sdk-native", native_version, tag="py3-none-any")
    (site / "struct_sdk_native").mkdir()
    (site / "struct_sdk_native" / "__init__.py").write_text(textwrap.dedent("""
        from collections import namedtuple
        def capability_report():
            return namedtuple("R", "available reason native_version")(False, "native_module_missing", None)
    """))
    _dist(site, "opentelemetry-api", "1.46.1")
    return site


@pytest.mark.parametrize("args", [(), ("--json",), ("--metadata-only",), ("--metadata-only", "--json")])
def test_a_simulated_windows_host_reports_unsupported_without_a_probe(tmp_path, args):
    done, probes = _simulated(tmp_path, _fallback_site(tmp_path, "0.2.3"), "win32", "AMD64", "", *args)
    assert (done.returncode, probes, done.stderr) == (1, 0, "")
    found = json.loads(done.stdout) if "--json" in args else None
    assert (found["verdict"] if found else done.stdout.split("Verdict:", 1)[1].split()[0]) == "native_unavailable"


@pytest.mark.parametrize("args", [(), ("--json",), ("--metadata-only",), ("--metadata-only", "--json")])
@pytest.mark.parametrize("version", ["0.2.3", *MALFORMED_NATIVE])
def test_a_simulated_macos_10_host_names_macos_11(tmp_path, args, version):
    done, probes = _simulated(tmp_path, _fallback_site(tmp_path, version), "darwin", "x86_64", "10.15.7", *args)
    assert done.returncode == 1 and "Traceback" not in done.stderr
    assert probes == (0 if "--metadata-only" in args else 1)
    if "--json" in args:
        found = json.loads(done.stdout)
        verdict, recovery = found["verdict"], found["recovery"]
    else:
        verdict = done.stdout.split("Verdict:", 1)[1].split()[0]
        recovery = done.stdout.split("Next step:", 1)[1].split("\n", 1)[0]
    assert verdict == "native_unavailable" and "macOS 11 or later" in recovery and "touch" not in recovery
    assert subprocess.run(["pgrep", "-f", str(tmp_path / "site")], capture_output=True).stdout == b""


def test_usage_errors_exit_2(legacy_site):
    site, project, _ = legacy_site
    assert _run(site, project, "--reported", "something_else").returncode == 2


def test_the_docs_publish_this_files_checksum():
    import hashlib

    page = CHECKER.parents[3] / "docs" / "observability" / "instrumentation" / "python.mdx"
    digest = hashlib.sha256(CHECKER.read_bytes()).hexdigest()
    assert f'echo "{digest}  struct-python-check.py" | sha256sum -c -' in page.read_text()
    url = "https://raw.githubusercontent.com/struct-dot-ai/agent-skills/main/python/v%s/struct-python-check.py"
    assert url % check.CHECKER_VERSION in page.read_text()
