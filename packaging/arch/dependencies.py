"""Emit only dependency metadata, never the build host's private paths."""

import json
import sys
import tomllib
from pathlib import Path

metadata = json.load(sys.stdin)
locked = tomllib.loads(Path("Cargo.lock").read_text(encoding="utf8"))
checksums = {
    (p["name"], p["version"], p["source"]): p["checksum"]
    for p in locked["package"]
    if "source" in p
}
print("crate\tversion\tdeclared_license\tsha256")
for p in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
    if p["source"] is None:
        assert p["name"] == "sky-harbor"
        continue
    key = p["name"], p["version"], p["source"]
    license_text = p["license"] or "See crate license file"
    print(p["name"], p["version"], " ".join(license_text.split()), checksums[key], sep="\t")
