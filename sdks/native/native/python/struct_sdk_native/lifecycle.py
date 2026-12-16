"""Internal function lifecycle over verified SIL plans and selected live code.

No wire parsing, discovery scheduling, OTel provider calls or struct.init wiring.
All operations fail open. The owner calls expire/drain periodically and shutdown with a deadline.
"""

from __future__ import annotations

import math
import os
import sys
import time
import weakref
from collections.abc import Callable, Sequence
from contextlib import AbstractContextManager, nullcontext
from dataclasses import dataclass
from functools import wraps
from importlib import import_module
from threading import TIMEOUT_MAX, Event, Lock, Thread, current_thread, get_ident, local
from typing import TYPE_CHECKING, Any, ParamSpec, TypeVar
from uuid import uuid4

from .monitoring import Installation, code_changes, rewrites_live

if TYPE_CHECKING:
    from ._native import BoundaryPlan, LifecycleMonitor, LifecycleRecord, Requests


def suppress_capture() -> AbstractContextManager[object]:
    """Suppress native capture in synchronous SDK work on this thread; never span await/yield.

    Use a fresh context manager per scope. Application work outside it remains eligible.
    No OTel context is attached, and no host provider is modified.
    """
    try:
        return import_module("struct_sdk_native._native").CaptureSuppression()  # type: ignore[no-any-return]
    except BaseException:  # noqa: BLE001 — the fallback has no native hooks to suppress
        return nullcontext()


_P = ParamSpec("_P")
_T = TypeVar("_T")


def _sdk_work(function: Callable[_P, _T]) -> Callable[_P, _T]:
    @wraps(function)
    def run(*args: _P.args, **kwargs: _P.kwargs) -> _T:
        try:
            with suppress_capture():
                result = function(*args, **kwargs)
        except BaseException:
            # The call already raises: nothing kept during it is left for a later hook.
            _hand_back_kept(let_go=True)
            raise
        # The host's own exception a consumer raised during this call, kept natively while the
        # guard was open, goes to this call's caller (the outermost, when calls nest); on a
        # thread of Struct's own it is let go.
        _hand_back_kept()
        return result

    return run


# Threads of Struct's own (the shutdown executor, the SDK's controller), where no exception is the
# host's: what a consumer kept there is let go, never raised out of the thread.
_OWN = local()


def struct_thread() -> None:
    """Marks the calling thread as one of Struct's own."""
    _OWN.own = True


def _hand_back_kept(let_go: bool = False) -> None:
    try:
        native = import_module("struct_sdk_native._native")
        hand_back, drop = native.hand_back_kept, native.drop_kept
    except ImportError:  # an absent module keeps nothing
        return
    if let_go or getattr(_OWN, "own", False):
        drop()
    else:
        hand_back()


def _capture_allowed() -> bool:
    """Check already-loaded SDK context APIs before reads, without importing integrations.

    R12 excludes every Temporal workflow execution, including replay and synchronous helpers.
    Activities and ordinary application calls remain eligible. Failures refuse capture only.
    """
    try:
        context = sys.modules.get("opentelemetry.context")
        if context is not None and context.get_value(
            context._SUPPRESS_INSTRUMENTATION_KEY
        ):
            return False
        workflow = sys.modules.get("temporalio.workflow")
        return workflow is None or not workflow.in_workflow()
    except BaseException:  # noqa: BLE001
        return False


# The native capture-policy read is proved against exactly this code (`_policy_proof.prove`).
_CAPTURE_POLICY_CODE = _capture_allowed.__code__


def _arm_policy(monitor: LifecycleMonitor) -> bool:
    """Prove the native capture-policy read for `monitor`, on a thread that is not a hook.

    The hooks read the policy natively and never call `_capture_allowed`: until a proof stands,
    and whenever a watched change ends it, a capture is refused and counted `policy_unproven`.
    """
    try:
        from ._policy_proof import prove
    except ImportError:
        return False
    # The native side contains the proof: a proof that raises arms nothing and raises nothing.
    return bool(monitor.arm_policy(prove))


@dataclass(frozen=True)
class ShutdownResult:
    """Native handoff counts, not transport acknowledgements. In-flight outcome is unknown.

    A stuck consumer/audit hook can leave a daemon cleanup worker behind. Admission stays off;
    no application task is cancelled and later notifications stop at the original deadline.
    """

    cleanup_complete: bool
    closed: int = 0
    notified: int = 0
    abandoned: int = 0
    in_flight: int = 0
    outcome_unknown: int = 0


@dataclass(frozen=True)
class Observation:
    """One selected membership. Ordered overlay/baseline alternatives retain separate owners."""

    observation_id: str
    incarnation: str
    stop_serial: int
    membership_token: str
    definition_id: str
    plan: BoundaryPlan
    code_generation: tuple[int, int]
    overlay_id: str | None = None
    enabled: bool = True


@dataclass(frozen=True)
class _Rewrite:
    """The part of a plan the code owner reads: the target and the interior selector."""

    module: str
    symbol: str
    interior: str


@dataclass(frozen=True)
class _Interior:
    """A desired interior point, as native holds it (`LifecycleMonitor.desired_interiors`), in
    the shape the code owner reads."""

    plan: _Rewrite
    code_generation: tuple[int, int]
    enabled: bool


@dataclass(frozen=True)
class Expiry:
    """Authenticated server times in ns; request time comes from request_time_ns()."""

    overlay_id: str
    generation: int
    request_started_ns: int
    expires_at_unix_ns: int
    server_now_unix_ns: int


@dataclass
class Prepared:
    """Single-use preparation token. release() frees its staged plans without activating."""

    _runtime: Lifecycle
    generation: int
    runtime_id: str
    _consumed: bool = False
    # The prepared native requests, kept alive until the token is consumed.
    _observations: tuple[Any, ...] = ()

    def release(self) -> None:
        if not self._consumed:
            self._consumed = True
            self._observations = ()
            self._runtime._release(self.generation, self.runtime_id)


# How long `close()` waits for a stopped worker to end. Idle workers normally exit quickly;
# startup or active cleanup can outlast the wait.
_WORKER_EXIT_SECONDS = 1.0


class _ShutdownExecutor:
    """One process-owned worker, started before the runtime can admit capture.

    Idle workers hold the owner weakly. Startup failure revokes this executor before any
    monitor is published, even when Thread.start raised after creating the native thread.

    The worker is a daemon thread, and CPython before 3.14 can crash at exit when a daemon thread
    wakes while the interpreter finalizes: the thread state it wakes into has been freed
    (CPython gh-124878). So a stop waits, bounded, for the woken worker to end, and a stop during
    finalization leaves the parked worker asleep to end with the process.
    """

    def __init__(self, owner: Lifecycle) -> None:
        self.pid = os.getpid()
        self.owner = weakref.ref(owner, self._owner_collected)
        self.requested = Event()
        self.completed = Event()
        self.stopping = Event()
        self.worker = Thread(
            target=self._run, name="struct-observations-shutdown", daemon=True
        )

    def start(self) -> None:
        try:
            self.worker.start()
        except BaseException:
            self.stop()
            raise

    def _owner_collected(self, _: weakref.ReferenceType[Lifecycle]) -> None:
        try:
            self.stop()
        except BaseException:  # noqa: BLE001, S110 — collection/interpreter teardown stays silent
            pass

    @_sdk_work
    def stop(self, timeout: float | None = None) -> None:
        if self.pid != os.getpid():
            return
        self.stopping.set()
        if sys.is_finalizing():
            return
        self.requested.set()
        self._join(_WORKER_EXIT_SECONDS if timeout is None else timeout)

    def _join(self, timeout: float) -> None:
        """Waits at most `timeout` seconds for the worker to end. A worker whose start was
        interrupted after it set its ident can't be joined until it has started, so that is
        retried within the same time. One that never set its ident is not waited for: its thread
        may never have been created, and if it was, it sees `stopping` and ends at once."""
        worker = self.worker
        if worker is current_thread():
            return
        deadline = time.monotonic() + timeout
        while worker.ident is not None:
            try:
                worker.join(max(0.0, deadline - time.monotonic()))
                return
            except RuntimeError:
                if time.monotonic() >= deadline:
                    return
                time.sleep(0.001)

    @_sdk_work
    def _run(self) -> None:
        struct_thread()
        if self.pid != os.getpid():
            return
        try:
            while True:
                self.requested.wait()
                self.requested.clear()
                if self.stopping.is_set():
                    return
                owner = self.owner()
                if owner is None:
                    return
                monitor = None
                try:
                    with suppress_capture():
                        monitor = owner._monitor
                        if monitor is not None:
                            monitor.finish_shutdown()
                            # A frame CPython freed without a terminal event would hold
                            # its cleanup slot, and so the hooks, forever.
                            monitor.sweep()
                        if (
                            monitor is not None
                            and monitor.snapshot()["awaiting_cleanup"]
                        ):
                            owner._sync_progress()
                        elif owner._installation.remove() and owner._remove_code():
                            owner._cleanup_complete = True
                except BaseException:  # noqa: BLE001
                    owner.reason = "cleanup_pending"
                finally:
                    self.completed.set()
                if owner._cleanup_complete:
                    return
                # A failed physical removal can be retried by the same worker. Retain no
                # owner/consumer while idle, including when that consumer closes over owner.
                del owner, monitor
        except BaseException:  # noqa: BLE001, S110 — an SDK worker never logs into the host
            pass
        finally:
            self.completed.set()


class Lifecycle:
    """One process-local dispatch engine and one monitoring tool slot.

    generations are strictly increasing local request IDs; publication_revision is provenance.
    Preparation receives a change to the verified desired set and enforces fences before code
    binding: by default the entire set, or with ``replace=False`` only the observations it names
    and those it removes, so a change costs its own size. Empty desired membership is ordinary
    drain. stop() closes admitted work incomplete.
    """

    def __init__(
        self,
        consumer: Callable[[LifecycleRecord], None],
        *,
        max_entries: int = 1000,
        max_bytes: int = 4 * 1024 * 1024,
        max_observations: int = 10_000,
        max_plan_bytes: int = 256 * 1024 * 1024,
        native_events: Any = None,
    ) -> None:
        self.reason: str | None = None
        # The interior targets the last activation refused, each `(module, symbol,
        # code_generation, reason)`: that activation failed with no reason of its own, so the
        # installer can install the rest of its change without them (`rewriter.TargetsRefused`).
        self.refused_targets: list[tuple[str, str, Any, str]] = []
        self.runtime_id = ""
        self._pid = os.getpid()
        self._fork_reset_pid = self._pid
        self.fork_thread_id = get_ident()
        self._initialization_lock = Lock()
        self._initializing: object | None = None
        self._limits = (max_entries, max_bytes, max_observations, max_plan_bytes)
        self._code_owner = None
        self._rewriting = False
        self._prepared: Prepared | None = None
        self._rewrite_lock = Lock()
        self._installation = Installation()
        self._monitor: LifecycleMonitor | None = None
        self._closed = False
        self._terminal = False
        self._shutdown_executor: _ShutdownExecutor | None = None
        self._cleanup_complete = False
        self._fork_cleanup: Callable[[], bool] | None = None
        # The installation and rewrite count of the last mask synchronization that succeeded;
        # see `_masks_current`.
        self._masks_settled: tuple[object, ...] | None = None
        # Tracked calls running rewritten code, as the last settled drain read it (below).
        self._rewritten_calls = 0
        self.initialize(consumer, native_events=native_events)
        try:
            _fork_owners[id(self)] = self
        except BaseException:  # noqa: BLE001, S110 — native fork-generation checks still refuse inherited capture
            pass

    def _after_in_child(self) -> None:
        """No consumer, waiting, audit hooks, provider resets or worker startup after fork."""
        if self._fork_reset_pid == os.getpid():
            return
        self._fork_reset_pid = os.getpid()
        self.fork_thread_id = get_ident()
        self._initialization_lock = Lock()
        self._rewrite_lock = Lock()
        self._initializing = None
        self._rewriting = False
        self._closed = True
        self._terminal = False
        self.reason = "started_before_fork"
        self._shutdown_executor = None
        self._cleanup_complete = False
        self._masks_settled = None
        self._rewritten_calls = 0
        try:
            if self._monitor is not None:
                self._monitor.disarm()
            self._installation._after_in_child()
        except BaseException:  # noqa: BLE001, S110 — native fork-generation checks remain authoritative
            pass

    @_sdk_work
    def initialize(self, consumer: Callable[[LifecycleRecord], None], *, native_events: Any = None) -> bool:
        """Idempotent in one process; after fork requires a fresh process-owned consumer.

        S6 must create fresh output/poller/export state before calling this in the worker.
        No parent plans, invocation IDs, preparation tokens or desired generations are reused.
        Explicit shutdown is terminal in the same process; construct a new Lifecycle to restart.
        """
        # Explicit worker initialization also rearms cleanup left by an earlier fork
        # generation. The at-fork hook itself must never invoke these consumers.
        for owner in list(_fork_owners.values()):
            if owner._pid != os.getpid() and owner._fork_cleanup is not None:
                owner._arm_fork_cleanup()
        child = self._pid != os.getpid()
        if child:
            self._after_in_child()
        if not child and self._terminal:
            return False
        if not child and self._monitor is not None:
            return not self._closed and self._initializing is None
        lock = self._initialization_lock
        if not lock.acquire(blocking=False):
            return False
        token = object()
        self._initializing = token
        try:
            return self._initialize(consumer, token, os.getpid(), native_events)
        finally:
            if self._initializing is token:
                self._initializing = None
            lock.release()

    @_sdk_work
    def retain_fork_cleanup(self, consumer: Callable[[int], bool]) -> bool:
        """Keep inherited masks solely to restore the child's original Context tokens.

        The fresh child runtime owns capture separately. No inherited native table,
        clock, lock, frame, selected value or capture consumer is used by this path.
        """
        if self._pid == os.getpid() or self._monitor is None:
            return False
        self._after_in_child()

        def clean() -> bool:
            if (
                consumer(self.fork_thread_id)
                and self._installation.remove()
                and self._remove_code()
            ):
                self._cleanup_complete = True
                self._fork_cleanup = None
                return True
            return False

        self._fork_cleanup = clean
        return self._arm_fork_cleanup()

    def _arm_fork_cleanup(self) -> bool:
        try:
            if self._monitor is not None and self._fork_cleanup is not None:
                self._monitor.retain_fork_cleanup(self._fork_cleanup)
                return True
        except BaseException:  # noqa: BLE001 — cleanup must never break the host
            self.reason = "cleanup_pending"
        return False

    def _initialize(
        self, consumer: Callable[[LifecycleRecord], None], token: object, pid: int, native_events: Any = None
    ) -> bool:
        child = self._pid != pid
        executor = None
        try:
            if child and (not self._installation.remove() or not self._remove_code()):
                self.reason = "cleanup_pending"
                return False
            if child and self._prepared is not None:
                self._prepared._observations = ()
                self._prepared._consumed = True
                self._prepared = None
            native = import_module("struct_sdk_native._native")
            owner_ref = weakref.ref(self)

            def deliver(record: LifecycleRecord) -> None:
                try:
                    consumer(record)
                finally:
                    owner = owner_ref()
                    if (
                        owner is not None
                        and owner._pid == os.getpid()
                        and owner._terminal
                        and record.completion == "cleanup"
                        and owner._shutdown_executor is not None
                    ):
                        owner._shutdown_executor.requested.set()

            monitor = native.LifecycleMonitor(deliver, *self._limits, _capture_allowed, *(() if native_events is None else (native_events,)))
            # Without a proof, captures are refused until the controller proves one.
            _arm_policy(monitor)
            identity = uuid4().hex
            installation = Installation()
            executor = _ShutdownExecutor(self)
            executor.start()
            if pid != os.getpid() or self._initializing is not token or self._terminal:
                executor.stop()
                self.reason = "superseded"
                return False
            self._shutdown_executor = executor
            self._installation = installation
            self._pid = pid
            self.runtime_id = identity
            self._cleanup_complete = False
            self._closed = False
            self.reason = None
            self._monitor = monitor
            self._code_owner = None
            # Cancellation is monotonic: initialize never resets _terminal. Publication can
            # release the GIL or run a destructor, so recheck after it as well. Admission is
            # withheld until initialize's finally clears the token; cancellation also gates it.
            if pid != os.getpid() or self._terminal or self._initializing is not token:
                monitor.disarm()
                executor.stop()
                if self._monitor is monitor:
                    self._monitor = None
                    self._shutdown_executor = None
                    self._closed = True
                    self.reason = "superseded"
                return False
            return True
        except BaseException:  # noqa: BLE001 — missing native capability never affects the host
            if executor is not None:
                executor.stop()
            self._shutdown_executor = None
            self._monitor = None
            self._closed = True
            self.reason = (
                "install_failed" if executor is not None else "unsupported_capability"
            )
            return False

    @property
    def faults(self) -> int:
        try:
            return self._monitor.faults if self._monitor is not None else 0
        except BaseException:  # noqa: BLE001
            return 0

    def request_time_ns(self) -> int | None:
        try:
            return (
                self._monitor.request_time_ns() if self._monitor is not None else None
            )
        except BaseException:  # noqa: BLE001
            return None

    @_sdk_work
    def prepare(
        self,
        observations: Sequence[Observation] = (),
        *,
        generation: int,
        publication_revision: int,
        scope_incarnation: str = "local",
        policy_generation: int = 0,
        expiries: Sequence[Expiry] = (),
        replace: bool = True,
        removed: Sequence[str] = (),
        requests: list[Any] | Requests | None = None,
    ) -> Prepared | None:
        """Stage a change to the desired set. ``observations`` lists every selected membership of
        each observation it names. With ``replace`` it is the whole set; otherwise those
        observations' memberships are replaced, the ``removed`` ones are dropped and every other
        observation keeps what it has. ``requests``, in place of ``observations`` (pass one or the
        other: with ``requests``, ``observations`` is not read), are the same memberships already
        in the native monitor's form: native publication's `Requests` object for a slice
        (`Installer.publish`), or a list of ``(plan, code_generation, (observation_id,
        incarnation, stop_serial, membership_token, definition_id, overlay_id, enabled))``."""
        if (
            self._monitor is None
            or self._closed
            or self._terminal
            or self._initializing is not None
        ):
            return None
        self.reason = None
        self.refused_targets = []
        try:
            if requests is None:
                requests = [
                    (
                        o.plan,
                        o.code_generation,
                        (
                            o.observation_id,
                            o.incarnation,
                            o.stop_serial,
                            o.membership_token,
                            o.definition_id,
                            o.overlay_id,
                            o.enabled,
                        ),
                    )
                    for o in observations
                ]
            token = self._monitor.prepare(
                generation,
                publication_revision,
                scope_incarnation,
                policy_generation,
                requests,
                [
                    (
                        e.overlay_id,
                        e.generation,
                        e.request_started_ns,
                        e.expires_at_unix_ns,
                        e.server_now_unix_ns,
                    )
                    for e in expiries
                ],
                replace,
                list(removed),
            )
            prepared = Prepared(
                self,
                token,
                self.runtime_id,
                # Native's requests are one object for the slice (empty for a removal only); a
                # list is copied.
                _observations=(
                    tuple(requests)
                    if isinstance(requests, list)
                    else ((requests,) if len(requests) else ())
                ),
            )
            previous = self._prepared
            if previous is not None and previous.generation > token:
                prepared._observations = ()
                prepared._consumed = True
                return prepared
            if previous is not None:
                previous._observations = ()
                previous._consumed = True
            self._prepared = prepared
            return prepared
        except BaseException as error:  # noqa: BLE001 — do not format host exceptions
            reason = error.args[0] if type(error) is ValueError and error.args else None
            self.reason = reason if type(reason) is str else "prepare_failed"
            return None
        finally:
            previous = self._prepared
            try:
                desired = self._monitor.snapshot()["desired_generation"]
            except BaseException:  # noqa: BLE001 — a failed status read cannot retain plans
                desired = None
            if previous is not None and (
                self._closed or self._terminal or desired != previous.generation
            ):
                previous._observations = ()
                previous._consumed = True
                if self._prepared is previous:
                    self._prepared = None

    @_sdk_work
    def activate(self, prepared: Prepared) -> bool:
        if (
            prepared._runtime is not self
            or prepared.runtime_id != self.runtime_id
            or prepared._consumed
            or self._monitor is None
            or self._closed
            or self._terminal
            or self._initializing is not None
        ):
            self.reason = "superseded"
            return False
        rewrite_lock = self._rewrite_lock
        if not rewrite_lock.acquire(blocking=False):
            self.reason = "superseded"
            return False
        self.refused_targets = []
        prepared._consumed = True
        prepared._observations = ()
        if self._prepared is prepared:
            self._prepared = None
        committed = False
        try:
            # The code owner rewrites for native's whole desired set, which a change takes into
            # it when prepared (activated or not) and a stop disables: what stays, and this one.
            interior = [
                _Interior(_Rewrite(module, symbol, selector), code, enabled)
                for module, symbol, selector, code, enabled in self._monitor.desired_interiors()
            ]
            self._rewriting = self._code_owner is not None or bool(interior)
            if self._code_owner is None and interior:
                from .rewriter import CodeOwner

                if self._closed or self._terminal:
                    self.reason = "superseded"
                    return False
                self._code_owner = CodeOwner(
                    import_module("struct_sdk_native._native"),
                    self._monitor,
                    self._limits[3],
                )
            if self._code_owner is not None:
                self._code_owner.stage(
                    interior,
                    lambda: (
                        not self._closed
                        and not self._terminal
                        and prepared.runtime_id == self.runtime_id
                    ),
                )
            if not self._installation._install_lifecycle(self._monitor):
                self.reason = self._installation.reason
                return False
            expected = self._code_owner.expected_codes() if self._code_owner else None
            committed_codes = (
                self._code_owner.committed_codes() if self._code_owner else None
            )
            rewrites = code_changes()
            full = self._sync_in_full()
            # Read before: a call that ends during the synchronization then shows as a fall.
            calls = self._monitor.snapshot().get("rewritten_calls", 0)
            if not self._installation._sync_lifecycle(
                prepared.generation,
                expected,
                committed_codes,
                full=full,
            ):
                self._masks_settled = None
                self.reason = self._installation.reason
                return False
            committed = True
            self._note_rewritten_calls(calls, full)
            self._masks_settled = (
                (self._installation, rewrites)
                if self._installation.masks_synchronized and rewrites == code_changes()
                else None
            )
            if self._code_owner is not None:
                self._code_owner.commit()
            self.reason = self._installation.reason
            return True
        except BaseException as error:  # noqa: BLE001
            self.reason = "cleanup_pending" if committed else "install_failed"
            if not committed and isinstance(error, ValueError):
                try:
                    from .rewriter import TargetsRefused, target_reason
                    from .source_proof import Refusal

                    if type(error) is TargetsRefused:
                        # No reason of the change's own: the installer refuses these targets.
                        self.reason = None
                        self.refused_targets = error.targets
                    elif type(error) is Refusal and error.args == ("cleanup_pending",):
                        self.reason = "cleanup_pending"
                    else:
                        # A refusal's own reason; a host's exception (an audit hook on the code
                        # setter, say) is `install_failed` whatever its text.
                        self.reason = target_reason(error) or "install_failed"
                except BaseException:  # noqa: BLE001, S110 — the generic reason stands
                    pass
            return committed
        finally:
            try:
                if not committed and self._code_owner is not None:
                    self._code_owner.rollback()
            except BaseException:  # noqa: BLE001 — cleanup is inert and retryable
                self.reason = "cleanup_pending"
            finally:
                self._rewriting = False
                self._release(prepared.generation, prepared.runtime_id)
                rewrite_lock.release()

    def _sync_progress(self, full: bool = True) -> bool:
        # A setter/audit callback can reenter drain during a partly staged replacement.
        # Defer mask synchronization until rollback or publication settles physical code.
        rewrite_lock = self._rewrite_lock
        if not rewrite_lock.acquire(blocking=False):
            return False
        try:
            return self._installation._sync_lifecycle(full=full)
        finally:
            rewrite_lock.release()

    def _remove_code(self) -> bool:
        if self._code_owner is None and not self._rewriting:
            return True
        rewrite_lock = self._rewrite_lock
        if not rewrite_lock.acquire(blocking=False):
            return False
        try:
            return self._code_owner is None or self._code_owner.close()
        finally:
            rewrite_lock.release()

    @_sdk_work
    def _release(self, generation: int, runtime_id: str) -> None:
        try:
            if self._monitor is not None and runtime_id == self.runtime_id:
                self._monitor.release(generation)
        except BaseException:  # noqa: BLE001
            self.reason = "release_failed"

    @_sdk_work
    def stop(self, observation_id: str, incarnation: str, stop_serial: int) -> int:
        if self._monitor is None:
            return 0
        try:
            return self._monitor.stop(observation_id, incarnation, stop_serial)
        except BaseException:  # noqa: BLE001
            return 0

    @_sdk_work
    def stop_owner(self, overlay_id: str, expiry_generation: int) -> int:
        if self._monitor is None:
            return 0
        try:
            return self._monitor.stop_owner(overlay_id, expiry_generation)
        except BaseException:  # noqa: BLE001
            return 0

    @_sdk_work
    def expire(self) -> int:
        try:
            return self._monitor.expire() if self._monitor is not None else 0
        except BaseException:  # noqa: BLE001
            return 0

    def arm_policy(self) -> bool:
        """Prove the native capture-policy read again if no proof stands. Controller thread only.

        True when one stands, or when nothing captures (no monitor was installed, or the lifecycle
        is closed or a forked child's), so there is no policy loss to report. A proof that keeps
        failing is retried with backoff (at most once every 64 calls; `drain` calls it too), so a
        library the proof cannot accept is not proved on every tick.
        """
        monitor = self._monitor
        if monitor is None or self._closed:
            return True
        with suppress_capture():
            return _arm_policy(monitor)

    @_sdk_work
    def drain(self) -> dict[str, int]:
        """Nonblocking progress/physical cleanup. It never cancels application work."""
        if self._monitor is None:
            return {}
        try:
            # Every SDK version's controller calls `drain` on each tick; only newer ones also call
            # `arm_policy`. Proving here too means a plan a watched change ended is proved again
            # under any SDK this module is paired with. A standing plan costs one check.
            if not self._closed:
                _arm_policy(self._monitor)
            # Frames CPython freed or closed without a terminal event.
            self._monitor.sweep()
            if not self._closed:
                self.expire()
            snapshot = self._monitor.snapshot()
            # A call admitted before an undo still runs the rewritten code, which no queued
            # change names (it is not its binding's code). When such calls end with no rewrite
            # live, that code may have lost its last user: synchronize in full once.
            calls = snapshot.get("rewritten_calls", 0)
            ended = calls < self._rewritten_calls and not rewrites_live()
            if (
                self._closed
                or self._installation.tool_id is None
                or (self._masks_current(snapshot) and not ended)
            ):
                self._note_rewritten_calls(calls, False)
                return snapshot
            rewrites = code_changes()
            full = self._sync_in_full() or ended
            synchronized = self._sync_progress(full=full)
            snapshot = self._monitor.snapshot()
            if synchronized:
                self._note_rewritten_calls(calls, full)
            # Settle only on a pass that succeeded with no rewrite underneath it. A change
            # native records meanwhile waits in its queue for the next synchronization.
            self._masks_settled = (
                (self._installation, rewrites)
                if synchronized
                and self._installation.masks_synchronized
                and rewrites == code_changes()
                else None
            )
            return snapshot
        except BaseException:  # noqa: BLE001
            self._masks_settled = None
            return {}

    def _masks_known(self) -> bool:
        """Whether the masks are as the last successful synchronization left them, apart from
        the changes native has queued since: then applying that queue brings them up to date.

        The masks follow the code of prepared, active and still-admitted bindings. Native counts
        each code's users (``prepare``, a release, ``stop``, a commit, an admitted invocation
        ending) and queues a code when its need for a hook changes, so nothing there is
        missed between synchronizations. What it can't see moves the masks to a full
        synchronization instead:

        - any lifecycle in this process rewriting a function, or undoing a rewrite, which puts
          another code object on a function this one may hook: ``monitoring.code_changes``;
        - a failed or interrupted synchronization, which never settles and so is retried;
        - losing the tool slot, checked here on every call.

        A mask other code changes under our tool ID shows in none of these and is not restored:
        that is an accepted limit.
        """
        settled = self._masks_settled
        return (
            settled is not None
            and settled[0] is self._installation
            and settled[1] == code_changes()
            and self._installation._lifecycle_intact()
        )

    def _masks_current(self, snapshot: dict[str, int]) -> bool:
        """``_masks_known`` with nothing queued, in constant time."""
        return self._masks_known() and snapshot.get("mask_changes", 1) == 0

    def _note_rewritten_calls(self, calls: int, full: bool) -> None:
        """Remember how many calls running rewritten code the masks may still hook. Only a full
        synchronization, which derives every mask again, lowers it; a fall seen with no
        rewrite live then asks ``drain`` for one. While another rewrite is live, code such a
        call leaves keeps its mask until the next synchronization, which is full then: an
        accepted limit, since nothing runs that code any more."""
        self._rewritten_calls = calls if full else max(self._rewritten_calls, calls)

    def _sync_in_full(self) -> bool:
        """Every mask is synchronized when they aren't known, and while any lifecycle in this
        process has a rewrite on a function (interior points): a queued change names only a
        function's original code, not the rewritten code it runs, which needs the same hook
        added and cleared. Otherwise only the queued changes are applied; ``drain`` also
        synchronizes in full when a call running a rewrite an undo took off its function ends."""
        return not self._masks_known() or rewrites_live()

    @_sdk_work
    def shutdown(self, deadline: float) -> ShutdownResult:
        """Stop admission now and wait at most until an absolute time.monotonic() deadline.

        No export flush here: S6 passes the remaining budget to S1/S2/S3 after this call.
        Cleanup runs on the initialized daemon so thread-start audit hooks cannot hold this caller.
        Repeated calls may wait for cleanup; they never extend the notification deadline.
        """
        self._closed = True
        self._terminal = True
        if self._prepared is not None:
            self._prepared.release()
            self._prepared = None
        initializing = self._initialization_lock.locked()
        self._initializing = None
        try:
            if self._pid != os.getpid():
                self._after_in_child()
                return ShutdownResult(False)
            monitor = self._monitor
            if monitor is None:
                return ShutdownResult(not initializing)
            monitor.disarm()
            remaining = (
                min(max(0.0, deadline - time.monotonic()), (2**64 - 1) / 1_000_000_000)
                if math.isfinite(deadline)
                else 0.0
            )
            monitor.begin_shutdown(min(int(remaining * 1_000_000_000), 2**64 - 1))
            executor = self._shutdown_executor
            if executor is not None and not self._cleanup_complete:
                executor.completed.clear()
                executor.requested.set()
                if (
                    executor.worker is not current_thread()
                    and not self._cleanup_complete
                ):
                    executor.completed.wait(
                        min(max(0.0, deadline - time.monotonic()), TIMEOUT_MAX)
                        if math.isfinite(deadline)
                        else 0.0
                    )
            if executor is not None and self._cleanup_complete:
                # Nothing is left for the worker: let it end before the host can exit.
                executor.stop(
                    min(max(0.0, deadline - time.monotonic()), TIMEOUT_MAX)
                    if math.isfinite(deadline)
                    else 0.0
                )
            snapshot = monitor.snapshot()
            return ShutdownResult(
                self._cleanup_complete,
                snapshot.get("shutdown_closed", 0),
                snapshot.get("shutdown_notified", 0),
                snapshot.get("shutdown_abandoned", 0),
                snapshot.get("in_flight", 0),
                snapshot.get("shutdown_unknown", 0) + snapshot.get("in_flight", 0),
            )
        except BaseException:  # noqa: BLE001 — never let shutdown break the application
            self.reason = "cleanup_pending"
            return ShutdownResult(False)

    @_sdk_work
    def close(self) -> bool:
        """Disarm admission; retry removal after charged context cleanup has drained."""
        self._closed = True
        self._terminal = True
        if self._prepared is not None:
            self._prepared.release()
            self._prepared = None
        self._initializing = None
        try:
            if self._monitor is not None:
                self._monitor.deactivate()
                self._monitor.sweep()
                if self._monitor.snapshot()["awaiting_cleanup"]:
                    self._sync_progress()
                    return False
        except BaseException:  # noqa: BLE001
            return False
        # Success is monotonic after cancellation fences future installations. A contended
        # remove may return False before another caller succeeds; never publish that stale
        # result over success (the initialized cleanup worker may already have exited).
        if self._installation.remove() and self._remove_code():
            self._cleanup_complete = True
        if self._shutdown_executor is not None and self._cleanup_complete:
            self._shutdown_executor.stop()
        return self._cleanup_complete


# os.register_at_fork has no unregister operation. One module callback holds only weak owners;
# dead runtimes disappear instead of accumulating callbacks across shutdown/recreation.
_fork_owners: weakref.WeakValueDictionary[int, Lifecycle] = (
    weakref.WeakValueDictionary()
)


def _after_fork() -> None:
    for owner in list(_fork_owners.values()):
        try:
            owner._after_in_child()
        except BaseException:  # noqa: BLE001, S110 — other owners still need their child reset
            pass


try:
    if hasattr(os, "register_at_fork"):
        os.register_at_fork(after_in_child=_after_fork)
except BaseException:  # noqa: BLE001, S110 — native fork-generation checks still refuse inherited capture
    pass
