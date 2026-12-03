"""Every way out to the network is refused for a test not marked ``network``.

Each probe runs under a nested refusing scope, so the refused attempt is
recorded there and does not fail the probe's own test. The addresses are
TEST-NET (192.0.2.0/24) and reserved names, which no packet may reach anyway:
the guard refuses before anything is sent.
"""

from __future__ import annotations

import _socket
import os
import shutil
import socket
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

import offline_guard
import pytest

_REMOTE = ("192.0.2.1", 9)
_REPO_ROOT = Path(__file__).resolve().parents[2]
_MAKE_CONTROL_ENV = ("MAKEFILES", "MAKEFLAGS", "GNUMAKEFLAGS")


def _refused(probe: Callable[[], object]) -> list[str]:
    with (
        offline_guard.scope(allow_network=False) as attempts,
        pytest.raises(offline_guard.NetworkRefused),
    ):
        probe()
    return attempts


def test_a_connect_at_the_socket_module_layer_is_refused() -> None:
    def probe() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.connect(_REMOTE)

    assert _refused(probe) == [f"socket.connect({_REMOTE!r})"]


def test_a_connect_on_a_raw_socket_is_refused() -> None:
    def probe() -> None:
        sock = _socket.socket(_socket.AF_INET, _socket.SOCK_STREAM)
        try:
            sock.connect(_REMOTE)
        finally:
            sock.close()

    assert _refused(probe) == [f"socket.connect({_REMOTE!r})"]


def test_a_datagram_sent_without_connecting_is_refused() -> None:
    def probe() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.sendto(b"x", _REMOTE)

    assert _refused(probe) == [f"socket.sendto({_REMOTE!r})"]


def test_a_connect_to_a_name_is_refused_before_the_name_is_resolved() -> None:
    def probe() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.connect(("example.invalid", 9))

    # A name that does not resolve would raise gaierror, unrecorded, if the
    # lookup ran before the refusal.
    assert _refused(probe) == ["socket.connect(('example.invalid', 9))"]


def test_a_datagram_to_a_name_is_refused_before_the_name_is_resolved() -> None:
    def probe() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.sendto(b"x", ("example.invalid", 9))

    assert _refused(probe) == ["socket.sendto(('example.invalid', 9))"]


def test_a_datagram_socket_connected_to_a_name_is_refused() -> None:
    def probe() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect_ex(("example.invalid", 9))

    assert _refused(probe) == ["socket.connect(('example.invalid', 9))"]


@pytest.mark.parametrize(
    "lookup",
    [
        lambda: socket.getaddrinfo("example.invalid", 443),
        lambda: socket.gethostbyname("example.invalid"),
        lambda: socket.gethostbyname_ex("example.invalid"),
        lambda: socket.gethostbyaddr("192.0.2.1"),
        lambda: socket.getnameinfo(_REMOTE, 0),
    ],
    ids=["getaddrinfo", "gethostbyname", "gethostbyname_ex", "gethostbyaddr", "getnameinfo"],
)
def test_every_resolver_entry_point_is_refused(lookup: Callable[[], object]) -> None:
    assert len(_refused(lookup)) == 1


def test_a_python_child_inherits_the_refusal() -> None:
    child = subprocess.run(
        [sys.executable, "-c", f"import socket; socket.create_connection({_REMOTE!r}, timeout=5)"],
        capture_output=True,
        text=True,
        check=False,
    )
    assert child.returncode != 0
    assert "offline test reached the network" in child.stderr


@pytest.mark.parametrize(
    "options",
    [
        ["-I", "-c", "pass"],
        ["-S", "-c", "pass"],
        ["-E", "-c", "pass"],
        ["-Ec", "pass"],
        ["-bE", "-c", "pass"],
        ["-X", "dev", "-E", "-c", "pass"],
        ["-Wdefault", "-sS", "-c", "pass"],
    ],
    ids=[
        "isolated",
        "no-site",
        "ignore-environment",
        "clustered-with-c",
        "clustered",
        "after-X",
        "after-W",
    ],
)
def test_a_python_child_that_would_skip_the_refusal_is_not_started(options: list[str]) -> None:
    attempts = _refused(lambda: subprocess.run([sys.executable, *options], check=False))
    assert len(attempts) == 1


@pytest.mark.parametrize(
    "options",
    [["-c", "pass"], ["-c", "pass", "-E"], ["-X", "E", "-c", "pass"], ["-m", "json.tool", "-E"]],
    ids=["plain", "flag-after-code", "X-value", "flag-after-module"],
)
def test_a_python_child_whose_flags_keep_the_refusal_is_started(options: list[str]) -> None:
    with offline_guard.scope(allow_network=False) as attempts:
        subprocess.run([sys.executable, *options], check=False, capture_output=True)
    assert attempts == []


def test_a_python_child_given_an_environment_without_the_refusal_is_not_started() -> None:
    bare = {key: value for key, value in os.environ.items() if key != offline_guard.ENV_FLAG}
    attempts = _refused(
        lambda: subprocess.run([sys.executable, "-c", "pass"], env=bare, check=False)
    )
    assert len(attempts) == 1


LOCAL_COMMAND_LINES = [
    pytest.param(["uname", "-p"], id="processor-lookup"),
    pytest.param(["readelf", "-d", sys.executable], id="dynamic-section"),
]


@pytest.mark.parametrize("argv", LOCAL_COMMAND_LINES)
def test_a_local_command_runs(argv: list[str]) -> None:
    with offline_guard.scope(allow_network=False) as attempts:
        subprocess.run(argv, check=False, capture_output=True)
    assert attempts == []


@pytest.mark.parametrize("argv", LOCAL_COMMAND_LINES)
def test_another_program_under_a_local_command_line_is_not_started(
    argv: list[str], tmp_path: Path
) -> None:
    impostor = tmp_path / argv[0]
    impostor.write_text("#!/bin/sh\n")
    impostor.chmod(0o755)
    path_first = {
        **os.environ,
        "PATH": os.pathsep.join([str(tmp_path), os.environ.get("PATH", "")]),
    }

    assert len(_refused(lambda: subprocess.run(argv, executable="/bin/echo", check=False))) == 1
    assert len(_refused(lambda: subprocess.run(argv, env=path_first, check=False))) == 1


def test_a_dynamic_section_read_of_more_than_one_file_is_not_started() -> None:
    argv = ["readelf", "-d", sys.executable, sys.executable]
    assert len(_refused(lambda: subprocess.run(argv, check=False, capture_output=True))) == 1


def test_make_allowlist_refuses_a_caller_selected_makefile(tmp_path: Path) -> None:
    marker = tmp_path / "makefile-executed"
    (tmp_path / "Makefile").write_text(f"$(shell touch {marker})\n", encoding="utf-8")

    attempts = _refused(
        lambda: subprocess.run(
            ["make", "--no-print-directory", "-pn"],
            cwd=tmp_path,
            env={"PATH": "/usr/bin:/bin"},
            check=False,
            capture_output=True,
        )
    )

    assert len(attempts) == 1
    assert not marker.exists()


@pytest.mark.parametrize("variable", _MAKE_CONTROL_ENV)
def test_make_allowlist_refuses_make_control_environment(variable: str, tmp_path: Path) -> None:
    marker = tmp_path / "environment-executed"
    env = {"PATH": "/usr/bin:/bin"}
    if variable == "MAKEFILES":
        injection = tmp_path / "injection.mk"
        injection.write_text(f"$(shell touch {marker})\n", encoding="utf-8")
        env[variable] = str(injection)
    else:
        env[variable] = f"--eval=$(shell touch {marker})"

    attempts = _refused(
        lambda: subprocess.run(
            ["make", "--no-print-directory", "-pn"],
            cwd=_REPO_ROOT,
            env=env,
            check=False,
            capture_output=True,
        )
    )

    assert len(attempts) == 1
    assert not marker.exists()


def test_make_allowlist_refuses_an_unaudited_parse_time_tool(tmp_path: Path) -> None:
    tools = tmp_path / "tools"
    tools.mkdir()
    make = shutil.which("make", path="/usr/bin:/bin")
    assert make is not None
    (tools / "make").symlink_to(make)
    marker = tmp_path / "sed-executed"
    (tools / "sed").write_text(f'#!/bin/sh\nprintf executed > "{marker}"\n', encoding="utf-8")
    (tools / "sed").chmod(0o755)

    attempts = _refused(
        lambda: subprocess.run(
            ["make", "--no-print-directory", "-pn"],
            cwd=_REPO_ROOT,
            env={"PATH": str(tools)},
            check=False,
            capture_output=True,
        )
    )

    assert len(attempts) == 1
    assert not marker.exists()


@pytest.mark.parametrize("injection", ["make-function", "shell-syntax"])
def test_make_allowlist_refuses_executable_variable_values(
    injection: str, tmp_path: Path
) -> None:
    marker = tmp_path / "variable-executed"
    value = (
        f"$(shell printf executed > {marker})"
        if injection == "make-function"
        else f'"; printf executed > {marker}; #'
    )

    attempts = _refused(
        lambda: subprocess.run(
            [
                "make",
                "--no-print-directory",
                '--eval=show-env: ; @printf "%s" "$$RUSTUP_TOOLCHAIN"',
                "show-env",
            ],
            cwd=_REPO_ROOT,
            env={"PATH": "/usr/bin:/bin", "RUSTUP_TOOLCHAIN": value},
            check=False,
            capture_output=True,
        )
    )

    assert len(attempts) == 1
    assert not marker.exists()


def test_any_other_subprocess_is_not_started() -> None:
    assert len(_refused(lambda: subprocess.run(["true"], check=False))) == 1


def test_loopback_stays_open() -> None:
    with (
        offline_guard.scope(allow_network=False) as attempts,
        socket.create_server(("127.0.0.1", 0)) as server,
    ):
        port = server.getsockname()[1]
        with socket.create_connection(("127.0.0.1", port), timeout=5.0):
            pass
        with socket.create_connection(("localhost", port), timeout=5.0):
            pass
    assert attempts == []


@pytest.fixture(scope="session")
def _refused_during_session_fixture_setup() -> bool:
    return offline_guard.refuses_network()


@pytest.fixture(scope="module")
def _refused_during_module_fixture_setup() -> bool:
    return offline_guard.refuses_network()


def test_fixtures_above_function_scope_run_refused(
    _refused_during_session_fixture_setup: bool, _refused_during_module_fixture_setup: bool
) -> None:
    assert _refused_during_session_fixture_setup
    assert _refused_during_module_fixture_setup


_SESSION_PROBES = """
import socket

import pytest


@pytest.fixture(scope="module")
def reaches_out():
    try:
        socket.create_connection(("192.0.2.1", 9), timeout=5)
    except OSError:
        pass


def test_through_a_module_fixture(reaches_out):
    pass


def test_swallowing_the_refusal():
    try:
        socket.getaddrinfo("example.invalid", 443)
    except OSError:
        pass


def test_on_loopback_only():
    with socket.create_server(("127.0.0.1", 0)) as server:
        socket.create_connection(server.getsockname(), timeout=5).close()
"""


_IMPORT_TIME_PROBE = """
import socket

try:
    socket.getaddrinfo("example.invalid", 443)
except OSError:
    pass


def test_nothing():
    pass
"""


def _guarded_session(pytester: pytest.Pytester) -> None:
    """A pytest project of its own, so the repository's options never reach it."""
    pytester.makeini("[pytest]\n")
    pytester.makeconftest('pytest_plugins = ["offline_guard_plugin"]')


@pytest.mark.parametrize("workers", ["0", "2"])
def test_an_attempt_outside_any_test_fails_the_session(
    pytester: pytest.Pytester, workers: str
) -> None:
    _guarded_session(pytester)
    pytester.makepyfile(test_import_time=_IMPORT_TIME_PROBE)
    result = pytester.runpytest_subprocess("-p", "no:cacheprovider", "-n", workers)
    assert result.ret == pytest.ExitCode.TESTS_FAILED
    result.stdout.fnmatch_lines(["code outside any test reached the network: socket.getaddrinfo(*"])
    assert "subprocess" not in result.stdout.str()


def test_an_attempt_fails_the_test_that_made_it_even_when_swallowed(
    pytester: pytest.Pytester,
) -> None:
    _guarded_session(pytester)
    pytester.makepyfile(test_probes=_SESSION_PROBES)
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", "-p", "no:xdist")
    result.assert_outcomes(passed=3, errors=2)
    result.stdout.fnmatch_lines(
        [
            "*ERROR at teardown of test_through_a_module_fixture*",
            "*not marked network but reached the network: socket.getaddrinfo*",
            "*ERROR at teardown of test_swallowing_the_refusal*",
        ]
    )
