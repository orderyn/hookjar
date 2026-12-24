"""Prints the licences of everything that is built into hookjar. They all ask for this."""

import json
import subprocess
from pathlib import Path

# Everything that release.yml builds for.
SYSTEMS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
)
NAMES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")


def libraries():
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    for system in SYSTEMS:
        command += ["--filter-platform", system]
    data = json.loads(subprocess.run(command, check=True, capture_output=True).stdout)
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    root = data["resolve"]["root"]
    found, todo = set(), [root]
    while todo:
        package = todo.pop()
        if package in found:
            continue
        found.add(package)
        for dep in nodes[package]["deps"]:
            # Not what only the tests or the build use.
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    return [p for p in data["packages"] if p["id"] in found - {root}]


texts = {}
print("hookjar contains these libraries. Their source code is on https://crates.io.\n")
print("- Rust's standard library: MIT OR Apache-2.0")
for library in sorted(libraries(), key=lambda p: (p["name"], p["version"])):
    name = f"{library['name']} {library['version']}"
    print(f"- {name}: {library['license']}")
    folder = Path(library["manifest_path"]).parent
    files = [f for f in sorted(folder.iterdir()) if f.is_file() and f.name.upper().startswith(NAMES)]
    if not files:
        raise SystemExit(f"{name} has no licence file")
    for file in files:
        text = file.read_text(encoding="utf-8").strip()
        texts.setdefault(text, []).append(name)

for text, names in texts.items():
    print(f"\n\n{'=' * 80}\n{', '.join(dict.fromkeys(names))}\n{'=' * 80}\n\n{text}")
