#!/usr/bin/env python3
"""Every workspace member must inherit the workspace's unsafe-code policy.

Root ``Cargo.toml`` owns the one Rust lint policy
(``[workspace.lints.rust] unsafe_code = "deny"``) and each member opts in with
``[lints] workspace = true``; a member that omits the table silently reverts to
the compiler default and can add ``unsafe`` without review. The standalone
``tools/panic_hook_gate`` workspace is not a member and forbids ``unsafe``
outright instead of inheriting. This check fails a tree where a member drops
the inheritance or either workspace's policy drifts.

Usage::

    check_workspace_lints.py              check this repository
    check_workspace_lints.py <root>       check the tree at <root>
    check_workspace_lints.py --self-test  run the check against an agreeing
                                          fixture and fixtures that drop or
                                          weaken each enforced policy, requiring
                                          the first to pass and the rest to fail
"""

from __future__ import annotations

import sys
import tempfile
import tomllib
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path

FAIL_PREFIX = "FAIL: "

# The one workspace lint policy the root owns and every member inherits.
WORKSPACE_UNSAFE_LINT = "deny"
# The standalone probe forbids unsafe outright; it has no justified site and
# must never grow one.
PANIC_HOOK_GATE_UNSAFE_LINT = "forbid"
PANIC_HOOK_GATE_MANIFEST = "tools/panic_hook_gate/Cargo.toml"


def fail(message: str) -> None:
    print(f"{FAIL_PREFIX}{message}", file=sys.stderr)


def read_toml(path: Path) -> dict:
    with path.open("rb") as handle:
        return tomllib.load(handle)


def read_workspace_members(root: Path) -> list[str]:
    """The member paths of the workspace whose manifest sits at ``root``."""
    document = read_toml(root / "Cargo.toml")
    members = document.get("workspace", {}).get("members", [])
    paths = [member for member in members if isinstance(member, str)]
    if not paths:
        fail(f"could not read the workspace member list from {root / 'Cargo.toml'}")
        raise SystemExit(1)
    return paths


def check(root: Path) -> bool:
    """Whether the root policy holds and every member inherits it.

    Prints one line per manifest and a verdict; False names each manifest
    that disagrees on stderr.
    """
    root_manifest = root / "Cargo.toml"
    if not root_manifest.is_file():
        fail(f"{root_manifest} does not exist")
        return False

    ok = True
    root_document = read_toml(root_manifest)
    unsafe_lint = (
        root_document.get("workspace", {}).get("lints", {}).get("rust", {})
    ).get("unsafe_code")
    if unsafe_lint == WORKSPACE_UNSAFE_LINT:
        print(f"  ok: [workspace.lints.rust] unsafe_code = {unsafe_lint!r}")
    else:
        fail(
            f"{root_manifest} must set [workspace.lints.rust] "
            f"unsafe_code = {WORKSPACE_UNSAFE_LINT!r}, found {unsafe_lint!r}"
        )
        ok = False

    for member in read_workspace_members(root):
        manifest = root / member / "Cargo.toml"
        if not manifest.is_file():
            fail(f"workspace member {member} has no Cargo.toml")
            return False
        inherits = read_toml(manifest).get("lints", {}).get("workspace") is True
        if inherits:
            print(f"  ok: {member} inherits [lints] workspace = true")
        else:
            fail(
                f"{manifest} must declare [lints] workspace = true so it "
                f"inherits the workspace unsafe_code policy"
            )
            ok = False

    gate_manifest = root / PANIC_HOOK_GATE_MANIFEST
    if not gate_manifest.is_file():
        fail(f"{gate_manifest} does not exist")
        return False
    gate_lint = (read_toml(gate_manifest).get("lints", {}).get("rust", {})).get(
        "unsafe_code"
    )
    if gate_lint == PANIC_HOOK_GATE_UNSAFE_LINT:
        print(
            f"  ok: {PANIC_HOOK_GATE_MANIFEST} "
            f"forbids unsafe_code = {gate_lint!r}"
        )
    else:
        fail(
            f"{gate_manifest} must set [lints.rust] "
            f"unsafe_code = {PANIC_HOOK_GATE_UNSAFE_LINT!r}, found {gate_lint!r}"
        )
        ok = False

    if not ok:
        fail(
            "the workspace unsafe_code lint policy is not fully enforced: "
            "every member must inherit it and panic_hook_gate must forbid it"
        )
        return False
    print(
        "OK: every workspace member inherits unsafe_code = "
        f"{WORKSPACE_UNSAFE_LINT!r} and panic_hook_gate forbids it"
    )
    return True


def write_workspace(
    root: Path,
    member_lints: str,
    gate_lints: str,
    workspace_lints: str = '[workspace.lints.rust]\nunsafe_code = "deny"\n',
) -> None:
    """A minimal workspace at ``root`` with one member and the probe crate."""
    (root / "crates" / "one").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        f'[workspace]\nmembers = ["crates/one"]\n\n{workspace_lints}'
    )
    (root / "crates" / "one" / "Cargo.toml").write_text(
        f'[package]\nname = "one"\nversion = "0.1.0"\n\n{member_lints}'
    )
    gate = root / PANIC_HOOK_GATE_MANIFEST
    gate.parent.mkdir(parents=True, exist_ok=True)
    gate.write_text(f'[package]\nname = "panic_hook_gate"\nversion = "0.1.0"\n\n{gate_lints}')


def check_with_diagnostics(root: Path) -> tuple[bool, str]:
    """The check verdict and stderr, without expected failures noisy in CI."""
    stderr = StringIO()
    with redirect_stderr(stderr), redirect_stdout(StringIO()):
        ok = check(root)
    return ok, stderr.getvalue()


def self_test() -> bool:
    """The agreeing fixture passes; each drifted policy fails, named."""
    with tempfile.TemporaryDirectory(prefix="workspace-lints-selftest-") as tmp:
        base = Path(tmp)
        inherit = "[lints]\nworkspace = true\n"
        forbid = '[lints.rust]\nunsafe_code = "forbid"\n'
        allow = '[lints.rust]\nunsafe_code = "allow"\n'
        workspace_allow = '[workspace.lints.rust]\nunsafe_code = "allow"\n'

        agree = base / "agree"
        write_workspace(agree, member_lints=inherit, gate_lints=forbid)
        ok, errors = check_with_diagnostics(agree)
        if not ok:
            fail(f"self-test: the inheriting fixture must pass; stderr:\n{errors}")
            return False

        disagreements = [
            (
                "missing-inheritance",
                allow,
                forbid,
                None,
                "crates/one/Cargo.toml",
                "must declare [lints] workspace = true",
            ),
            (
                "root-policy-drift",
                inherit,
                forbid,
                workspace_allow,
                "Cargo.toml",
                "unsafe_code = 'deny'",
            ),
            (
                "gate-policy-drift",
                inherit,
                allow,
                None,
                PANIC_HOOK_GATE_MANIFEST,
                "unsafe_code = 'forbid'",
            ),
        ]
        for (
            name,
            member_lints,
            gate_lints,
            workspace_lints,
            relative_manifest,
            diagnostic,
        ) in disagreements:
            disagree = base / name
            if workspace_lints is None:
                write_workspace(disagree, member_lints, gate_lints)
            else:
                write_workspace(disagree, member_lints, gate_lints, workspace_lints)
            ok, errors = check_with_diagnostics(disagree)
            if ok:
                fail(f"self-test: the {name} fixture must fail")
                return False
            manifest = disagree / relative_manifest
            if str(manifest) not in errors or diagnostic not in errors:
                fail(
                    f"self-test: {name} must name {manifest} and report "
                    f"{diagnostic!r}; stderr:\n{errors}"
                )
                return False

    print(
        "OK: self-test passed (the inheriting fixture passes; missing inheritance, "
        "root deny drift, and gate forbid drift each fail with their manifest and reason)"
    )
    return True


def main(argv: list[str]) -> int:
    if len(argv) > 1:
        print(__doc__ or "", file=sys.stderr)
        return 2
    if argv and argv[0] == "--self-test":
        return 0 if self_test() else 1
    root = Path(argv[0]).resolve() if argv else Path(__file__).resolve().parent.parent
    return 0 if check(root) else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
