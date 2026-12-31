#!/usr/bin/env python3
"""Print the licence of every crate that goes into the macOS app."""
import json, pathlib, subprocess

metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version", "1",
    "--filter-platform", "aarch64-apple-darwin",
]))
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
# Follow normal dependencies only: build and test tools are not shipped.
shipped, queue = set(), [metadata["resolve"]["root"]]
while queue:
    package = queue.pop()
    if package in shipped:
        continue
    shipped.add(package)
    for dep in nodes[package]["deps"]:
        if any(kind["kind"] is None for kind in dep["dep_kinds"]):
            queue.append(dep["pkg"])

texts = {}
print("Anode includes the following open source software.\n")
for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
    if package["id"] not in shipped or package["source"] is None:
        continue
    source = package["repository"] or f"https://crates.io/crates/{package['name']}"
    print(f"{package['name']} {package['version']}\n  {package['license'] or 'see below'}\n  {source}")
    folder = pathlib.Path(package["manifest_path"]).parent
    for path in sorted(folder.iterdir()):
        if path.is_file() and path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")):
            text = path.read_text(errors="replace").strip()
            texts.setdefault(text, []).append(f"{package['name']} {package['version']}")
for text, users in texts.items():
    print("\n" + "=" * 78 + "\n" + ", ".join(users) + "\n\n" + text)
