#!/usr/bin/env python3
"""Thin measured-subprocess wrapper and tool discovery for the benchmark harness.

Each measured workload runs in a fresh child process with its own process
group. The wrapper records wall time from ``time.perf_counter_ns`` and CPU
user/system time plus peak RSS from ``os.wait4``'s child rusage. A timeout
kills the whole process group, reaps the child, and reports a timed-out
measurement rather than leaving a partial run behind. Capture files are
removed in ``finally``; callers own their work-directory cleanup.
"""

from __future__ import annotations

import math
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from types import FrameType
from typing import Any, Final

__all__ = [
    "CANCELLATION_SIGNALS",
    "THREAD_ENV_KEYS",
    "ProcessMeasurement",
    "ToolLookup",
    "clear_cancellation_request",
    "discover_tool",
    "install_cancellation_handlers",
    "request_cancellation",
    "restore_cancellation_handlers",
    "run_measured_process",
    "stderr_tail",
    "thread_environment",
]

THREAD_ENV_KEYS: Final[tuple[str, ...]] = (
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "RAYON_NUM_THREADS",
)

_POLL_INTERVAL_S: Final[float] = 0.005
_MAX_CAPTURE_CHARS: Final[int] = 32_000
_STDERR_TAIL_LINES: Final[int] = 8
_STDERR_TAIL_CHARS: Final[int] = 1_000
_SPAWN_BLOCKED_SIGNALS: Final[tuple[int, ...]] = tuple(
    int(signum)
    for signum in (
        signal.SIGINT,
        signal.SIGTERM,
        getattr(signal, "SIGHUP", None),
    )
    if signum is not None
)
CANCELLATION_SIGNALS: Final[tuple[int, ...]] = tuple(
    int(signum)
    for signum in (signal.SIGTERM, getattr(signal, "SIGHUP", None))
    if signum is not None
)
_cancellation_signum: int | None = None
_spawn_critical_depth = 0


@dataclass(frozen=True, slots=True)
class ProcessMeasurement:
    """One measured process execution."""

    wall_s: float
    cpu_user_s: float
    cpu_sys_s: float
    cpu_total_s: float
    peak_rss_mib: float
    peak_rss_source: str
    exit_code: int | None
    timed_out: bool
    error: str | None
    stdout: str
    stderr: str


@dataclass(frozen=True, slots=True)
class ToolLookup:
    """Where a required executable was searched and whether it was found."""

    name: str
    path: Path | None
    searched: tuple[str, ...]

    @property
    def found(self) -> bool:
        return self.path is not None

    def diagnostic(self) -> str:
        if self.path is not None:
            return f"{self.name}: {self.path}"
        searched = "\n".join(f"  - {entry}" for entry in self.searched)
        return f"{self.name}: not found; searched:\n{searched}"


def _rss_mib(raw_ru_maxrss: float) -> tuple[float, str]:
    if sys.platform == "darwin":
        return raw_ru_maxrss / (1024.0 * 1024.0), "wait4_ru_maxrss_bytes"
    return raw_ru_maxrss / 1024.0, "wait4_ru_maxrss_kib"


def stderr_tail(measurement: ProcessMeasurement) -> str:
    """Return a bounded stderr excerpt from one measured process."""
    lines = [line.strip() for line in measurement.stderr.splitlines() if line.strip()]
    if not lines:
        return ""
    return "\n".join(lines[-_STDERR_TAIL_LINES:])[-_STDERR_TAIL_CHARS:]


def _decode_capture(path: Path) -> str:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    if len(text) > _MAX_CAPTURE_CHARS:
        return text[-_MAX_CAPTURE_CHARS:]
    return text


def request_cancellation(signum: int) -> None:
    """Record the first cancellation signal for the measured-process wait path."""
    global _cancellation_signum
    if _cancellation_signum is None:
        _cancellation_signum = signum


def clear_cancellation_request() -> None:
    """Clear any recorded cancellation signal."""
    global _cancellation_signum
    _cancellation_signum = None


def install_cancellation_handlers(saved: dict[int, Any] | None = None) -> dict[int, Any]:
    """Install idempotent SIGTERM/SIGHUP cancellation for a benchmark CLI."""
    if saved is None:
        saved = {}
    if threading.current_thread() is not threading.main_thread():
        return saved
    clear_cancellation_request()
    cancelling = False

    def cancel(signum: int, _frame: FrameType | None) -> None:
        nonlocal cancelling
        if cancelling:
            return
        request_cancellation(signum)
        cancelling = True
        # A signal delivered to another thread can run this handler inside the
        # spawn call before Popen returns its PID. Defer the exception until
        # the child is captured so cleanup can always kill and reap its group.
        if _spawn_critical_depth > 0:
            return
        raise SystemExit(128 + signum)

    for signum in CANCELLATION_SIGNALS:
        try:
            previous = signal.getsignal(signum)
            signal.signal(signum, cancel)
        except (ValueError, OSError):
            continue
        saved[signum] = previous
    return saved


def restore_cancellation_handlers(saved: dict[int, Any]) -> None:
    """Restore the signal dispositions replaced by ``install_cancellation_handlers``."""
    for signum, previous in list(saved.items()):
        try:
            signal.signal(signum, previous)
        except (ValueError, OSError):
            pass
    saved.clear()
    clear_cancellation_request()


def _raise_if_cancellation_requested() -> None:
    if _cancellation_signum is not None:
        raise SystemExit(128 + _cancellation_signum)


def run_measured_process(
    command: Sequence[str],
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
    timeout_s: float,
) -> ProcessMeasurement:
    """Run *command* in a fresh process group and measure it."""
    if not math.isfinite(timeout_s) or timeout_s <= 0.0:
        raise ValueError(f"timeout_s must be positive and finite, got {timeout_s}")
    _raise_if_cancellation_requested()
    child_env = dict(os.environ if env is None else env)
    out_path: Path | None = None
    err_path: Path | None = None
    measurement: ProcessMeasurement | None = None
    caught: BaseException | None = None
    try:
        with tempfile.NamedTemporaryFile(delete=False) as out_file:
            out_path = Path(out_file.name)
        with tempfile.NamedTemporaryFile(delete=False) as err_file:
            err_path = Path(err_file.name)

        start_ns = time.perf_counter_ns()
        started = time.monotonic()
        deadline = started + timeout_s
        try:
            with out_path.open("wb") as stdout_handle, err_path.open("wb") as stderr_handle:
                process: subprocess.Popen[bytes] | None = None
                try:
                    saved_mask = signal.pthread_sigmask(
                        signal.SIG_BLOCK, _SPAWN_BLOCKED_SIGNALS
                    )

                    def restore_child_mask() -> None:
                        signal.pthread_sigmask(signal.SIG_SETMASK, saved_mask)

                    global _spawn_critical_depth
                    _spawn_critical_depth += 1
                    try:
                        try:
                            process = subprocess.Popen(
                                list(command),
                                cwd=None if cwd is None else str(cwd),
                                env=child_env,
                                stdout=stdout_handle,
                                stderr=stderr_handle,
                                start_new_session=True,
                                preexec_fn=restore_child_mask,
                            )
                        finally:
                            signal.pthread_sigmask(signal.SIG_SETMASK, saved_mask)
                    finally:
                        _spawn_critical_depth -= 1
                    _raise_if_cancellation_requested()
                    timed_out = False
                    while True:
                        _raise_if_cancellation_requested()
                        pid, status, usage = os.wait4(process.pid, os.WNOHANG)
                        if pid == process.pid:
                            break
                        if time.monotonic() >= deadline:
                            timed_out = True
                            try:
                                os.killpg(process.pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                            _, status, usage = os.wait4(process.pid, 0)
                            break
                        time.sleep(_POLL_INTERVAL_S)
                    _raise_if_cancellation_requested()
                    exit_code = os.waitstatus_to_exitcode(status)
                    process.returncode = exit_code
                except BaseException:
                    if process is not None:
                        try:
                            os.killpg(process.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        try:
                            _, status, _ = os.wait4(process.pid, 0)
                        except ChildProcessError:
                            pass
                        else:
                            process.returncode = os.waitstatus_to_exitcode(status)
                    raise
        except OSError as spawn_error:
            if _cancellation_signum is not None:
                cancellation = SystemExit(128 + _cancellation_signum)
                cancellation.add_note(
                    f"failed to start {command[0] if command else '<empty>'}: {spawn_error}"
                )
                raise cancellation from spawn_error
            wall_s = (time.perf_counter_ns() - start_ns) / 1_000_000_000.0
            measurement = ProcessMeasurement(
                wall_s=wall_s,
                cpu_user_s=0.0,
                cpu_sys_s=0.0,
                cpu_total_s=0.0,
                peak_rss_mib=0.0,
                peak_rss_source="unavailable",
                exit_code=None,
                timed_out=False,
                error=f"failed to start {command[0] if command else '<empty>'}: {spawn_error}",
                stdout=_decode_capture(out_path),
                stderr=_decode_capture(err_path),
            )

        else:
            wall_s = (time.perf_counter_ns() - start_ns) / 1_000_000_000.0
            cpu_user_s = float(usage.ru_utime)
            cpu_sys_s = float(usage.ru_stime)
            peak_rss_mib, peak_rss_source = _rss_mib(float(usage.ru_maxrss))
            error: str | None = None
            if timed_out:
                error = f"timed out after {timeout_s:.3f} s"
            elif exit_code != 0:
                error = f"process exited with status {exit_code}"
            measurement = ProcessMeasurement(
                wall_s=wall_s,
                cpu_user_s=cpu_user_s,
                cpu_sys_s=cpu_sys_s,
                cpu_total_s=cpu_user_s + cpu_sys_s,
                peak_rss_mib=peak_rss_mib,
                peak_rss_source=peak_rss_source,
                exit_code=exit_code,
                timed_out=timed_out,
                error=error,
                stdout=_decode_capture(out_path),
                stderr=_decode_capture(err_path),
            )
    except BaseException as caught_error:
        caught = caught_error
        raise
    finally:
        cleanup_errors: list[tuple[Path, OSError]] = []
        for capture in (out_path, err_path):
            if capture is not None:
                try:
                    capture.unlink(missing_ok=True)
                except OSError as cleanup_error:
                    if caught is not None:
                        caught.add_note(f"failed to remove capture {capture}: {cleanup_error}")
                    else:
                        cleanup_errors.append((capture, cleanup_error))
        if cleanup_errors:
            if measurement is not None and measurement.error is not None:
                detail = "; ".join(
                    f"failed to remove capture {capture}: {error}"
                    for capture, error in cleanup_errors
                )
                measurement = replace(
                    measurement,
                    error=f"{measurement.error}; {detail}",
                )
            else:
                raise cleanup_errors[0][1]
    assert measurement is not None
    return measurement


def thread_environment(base: Mapping[str, str] | None = None) -> dict[str, str]:
    """Return a copy of the environment with all thread pools pinned to one."""
    environment = dict(os.environ if base is None else base)
    for key in THREAD_ENV_KEYS:
        environment[key] = "1"
    return environment


def discover_tool(
    name: str,
    *,
    explicit: str | Path | None = None,
    env_var: str,
    candidate_names: Sequence[str],
    env: Mapping[str, str] | None = None,
) -> ToolLookup:
    """Find an executable from an explicit path, an env var, or ``PATH``."""
    environment = os.environ if env is None else env
    searched: list[str] = []
    if explicit is not None:
        explicit_path = Path(explicit).expanduser()
        searched.append(f"--{name.lower()}: {explicit_path}")
        if explicit_path.is_file() and os.access(explicit_path, os.X_OK):
            return ToolLookup(name=name, path=explicit_path.resolve(), searched=tuple(searched))
        return ToolLookup(name=name, path=None, searched=tuple(searched))
    env_value = environment.get(env_var)
    if env_value is not None:
        env_path = Path(env_value).expanduser()
        searched.append(f"{env_var}: {env_path}")
        if env_path.is_file() and os.access(env_path, os.X_OK):
            return ToolLookup(name=name, path=env_path.resolve(), searched=tuple(searched))
        return ToolLookup(name=name, path=None, searched=tuple(searched))
    path_value = environment.get("PATH", "")
    searched.append(f"PATH={path_value}")
    for candidate in candidate_names:
        found = shutil.which(candidate, path=path_value)
        if found is not None:
            return ToolLookup(name=name, path=Path(found).resolve(), searched=tuple(searched))
    return ToolLookup(name=name, path=None, searched=tuple(searched))
