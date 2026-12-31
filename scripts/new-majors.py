"""Lists the crates Cargo.toml names of which a version is out that it does
not allow, as a new major version: `make update` leaves those, as they may
need the code changed.

    python3 -I scripts/new-majors.py
"""

import json
import re
import subprocess
import sys


def major(version):
    """The part of a version that has to stay the same for Cargo: up to the
    first number that is not 0."""
    numbers = re.match(r"[\d.]+", version).group().split(".")
    for i, n in enumerate(numbers):
        if n != "0":
            return numbers[: i + 1]
    return numbers


def newer(packages, said):
    """(name, version used, newest, who names it) of what `cargo update
    --verbose` said about the crates `packages` name."""
    named = {}
    for package in packages:
        for d in package["dependencies"]:
            if d["source"] and re.match(r"\^?\d", d["req"]):
                majors = named.setdefault(d["name"], {})
                majors.setdefault(tuple(major(d["req"].lstrip("^"))), set()).add(package["name"])
    found = set()
    for name, now, out in re.findall(r"^ *\w+ (\S+) v(\S+) .*\(available: v([^\s)]+)", said, re.M):
        users = named.get(name, {}).get(tuple(major(now)))
        if users and major(out) != major(now):
            found.add((name, now, out, ", ".join(sorted(users))))
    return sorted(found)


def main():
    metadata = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"],
                              stdout=subprocess.PIPE, check=True).stdout
    said = subprocess.run(["cargo", "update", "--dry-run", "--verbose"],
                          stderr=subprocess.PIPE, universal_newlines=True, check=True).stderr
    found = newer(json.loads(metadata)["packages"], said)
    if not found:
        print("no crate Cargo.toml names has a new major version")
        return
    print("new major versions, not taken (change Cargo.toml, and the code where it needs it):")
    for name, now, out, users in found:
        print(f"  {name} {now} -> {out} (in {users})")


if __name__ == "__main__":
    sys.exit(main())
