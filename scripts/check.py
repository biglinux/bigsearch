#!/usr/bin/env python3
"""Check what the compiler does not: dependencies, versions, units, catalogs, prose.

    scripts/check.py

Runs every check and exits 1 when one fails. A tool that is not installed is a
failure, since its check did not run.
"""

import json
import os
import subprocess
import sys
import tempfile
import tomllib
from collections.abc import Callable, Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
UNITS = ROOT / "apps/big-search/packaging"
CATALOGS = ROOT / "apps/big-docinfo/po"


def run(*command: str | Path, **environment: str) -> str | None:
    """The output of a command that failed, or None when it passed."""
    try:
        done = subprocess.run(
            command,
            cwd=ROOT,
            env=os.environ | environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
            encoding="utf-8",
            errors="replace",
            timeout=600,
        )
    except FileNotFoundError:
        return f"{command[0]} is not installed"
    except subprocess.TimeoutExpired as late:
        return f"{command[0]} ran for more than {late.timeout:.0f} seconds"
    return None if done.returncode == 0 else done.stdout.strip() or "failed"


def tracked(*patterns: str) -> list[str]:
    listed = subprocess.run(
        ["git", "ls-files", "-z", *patterns],
        cwd=ROOT,
        check=True,
        capture_output=True,
        encoding="utf-8",
        timeout=60,
    )
    return [name for name in listed.stdout.split("\0") if name]


def crates() -> Iterator[str]:
    """Crates of Cargo.lock that approved-crates.txt does not hold, and the reverse."""
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    locked = {package["name"] for package in lock["package"] if "source" in package}
    lines = (ROOT / "approved-crates.txt").read_text(encoding="utf-8").splitlines()
    approved = {line.strip() for line in lines if line.strip() and line[0] != "#"}
    for name in sorted(locked - approved):
        yield f"{name} is in Cargo.lock and not approved"
    for name in sorted(approved - locked):
        yield f"{name} is approved and no longer in Cargo.lock"


def version() -> Iterator[str]:
    """A package version other than the one the program prints."""
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    printed = manifest["workspace"]["package"]["version"]
    recipe = (ROOT / "pkgbuild/PKGBUILD").read_text(encoding="utf-8").splitlines()
    packaged = [
        line.removeprefix("pkgver=") for line in recipe if line.startswith("pkgver=")
    ]
    if packaged != [printed]:
        yield f"Cargo.toml has {printed}, PKGBUILD has {packaged}"


def units() -> Iterator[str]:
    """Units systemd refuses, and services above their exposure ceiling."""
    text = (ROOT / "systemd-exposure.json").read_text(encoding="utf-8")
    ceilings: dict[str, float] = json.loads(text)
    services = sorted(UNITS.glob("*.service"))
    if {service.name for service in services} != set(ceilings):
        yield "systemd-exposure.json does not list the services of the package"
    # The units start the program from the home folder; verify wants it there.
    with tempfile.TemporaryDirectory() as home:
        program = Path(home, ".local/bin/big-search")
        program.parent.mkdir(parents=True)
        program.write_text("#!/bin/sh\n", encoding="utf-8")
        program.chmod(0o755)
        places = {"HOME": home, "XDG_RUNTIME_DIR": home}
        analyze = ("systemd-analyze", "--user")
        everything = [*services, *sorted(UNITS.glob("*.path"))]
        if failure := run(*analyze, "verify", *everything, **places):
            yield failure
        for service in services:
            ceiling = round(ceilings.get(service.name, 0) * 10)
            threshold = f"--threshold={ceiling}"
            if failure := run(
                *analyze, "security", "--offline=yes", threshold, service, **places
            ):
                yield failure


def catalogs() -> Iterator[str]:
    """Languages listed without a catalog or the reverse, and invalid catalogs."""
    listed = (CATALOGS / "LINGUAS").read_text(encoding="utf-8").split()
    found = sorted(catalog.stem for catalog in CATALOGS.glob("*.po"))
    if sorted(listed) != found:
        yield f"LINGUAS and the catalogs differ: {set(listed) ^ set(found)}"
    for language in found:
        catalog = CATALOGS / f"{language}.po"
        if failure := run("msgfmt", "--check", "--output-file=/dev/null", catalog):
            yield failure


def tool(*command: str) -> Callable[[], Iterator[str]]:
    def check() -> Iterator[str]:
        if failure := run(*command):
            yield failure

    return check


def main() -> int:
    checks = {
        "approved crates": crates,
        "version": version,
        "units": units,
        "catalogs": catalogs,
        "cargo deny": tool("cargo", "deny", "--log-level", "error", "check"),
        "owner rules": tool("ast-grep", "scan", "--error"),
        "spelling": tool("typos"),
        "shell": tool("shellcheck", *tracked("*.sh", "*PKGBUILD", "*/suggest-name")),
        "workflows": tool("actionlint"),
        "workflow security": tool("zizmor", "--offline", "--quiet", ".github"),
    }
    failed = False
    for name, check in checks.items():
        failures = list(check())
        failed = failed or bool(failures)
        print(f"{'FAILED' if failures else 'ok':<8}{name}", flush=True)
        for failure in failures:
            print(failure, flush=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
