#!/usr/bin/env python3
"""Write vendor/ssd-refresh/OWN-BACKUP-PATCH.json and OWN-BACKUP.patch from an upstream clone.

    scripts/vendor-ssd-refresh.py <clone of github.com/zenshay/ssd-refresh> <tag>

The clone must have the tag checked out. Upstream bytes come from git objects
(`git show <commit>:<path>`), not from the clone's working tree, so line-ending
settings of the machine do not change them. Every file in vendor/ssd-refresh
except the three Own Backup files must exist upstream at the same path; a file
that differs is a changed file and goes into the patch. scripts/check-vendor.py
checks the result.
"""
import hashlib
import json
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
VENDOR = REPO / "vendor" / "ssd-refresh"
OWN = {"OWN-BACKUP-PATCH.json", "OWN-BACKUP.patch", "README-OWN-BACKUP.md"}
REASON = ("The library of ssd-refresh for the SSD refresh part of Own Backup. Command line "
          "removed (with ctrlc); sha2 0.10; NVMe SMART query fixed (upstream got "
          "ERROR_INVALID_FUNCTION and read the answer 8 bytes early); no vssadmin output "
          "parsing; an optional observer of places on the volume for the disk map and of the "
          "work ahead for the time left; a flaky "
          "Linux test retries a busy lock. See README-OWN-BACKUP.md.")


def git(clone, *args, text=True):
    return subprocess.run(["git", "-C", str(clone), "-c", "core.autocrlf=false", *args],
                          check=True, capture_output=True, text=text).stdout


def sha(data):
    return hashlib.sha256(data).hexdigest()


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    clone, tag = Path(sys.argv[1]).resolve(), sys.argv[2]
    commit = git(clone, "rev-parse", f"{tag}^{{commit}}").strip()
    if git(clone, "rev-parse", "HEAD").strip() != commit:
        raise SystemExit(f"{clone} is not at {tag}")
    upstream_tree = set(git(clone, "ls-tree", "-r", "--name-only", commit).split("\n")) - {""}
    ours = sorted(p.relative_to(VENDOR).as_posix() for p in VENDOR.rglob("*")
                  if p.is_file() and p.name not in OWN)
    upstream_files, changed = {}, {}
    with tempfile.TemporaryDirectory(prefix="ssd-refresh-patch-") as folder:
        a, b = Path(folder) / "a", Path(folder) / "b"
        for rel in ours:
            if rel not in upstream_tree:
                raise SystemExit(f"{rel} is not an upstream file")
            before = git(clone, "show", f"{commit}:{rel}", text=False)
            after = (VENDOR / rel).read_bytes()
            upstream_files[rel] = sha(before)
            if before != after:
                changed[rel] = {"before": sha(before), "after": sha(after)}
                for root, data in ((a, before), (b, after)):
                    (root / rel).parent.mkdir(parents=True, exist_ok=True)
                    (root / rel).write_bytes(data)
        result = subprocess.run(["git", "-c", "core.autocrlf=false", "diff", "--no-index",
                                 "--no-color", "--full-index", "--no-prefix", "a", "b"],
                                cwd=folder, capture_output=True)
        if result.returncode not in (0, 1):
            raise SystemExit(result.stderr.decode())
        patch = result.stdout
    version = tomllib.loads((VENDOR / "Cargo.toml").read_text())["package"]["version"]
    if tag != f"v{version}":
        raise SystemExit(f"vendor/ssd-refresh/Cargo.toml has {version}, the tag is {tag}")
    omitted = sorted(p for p in upstream_tree
                     if p.startswith("src/") and p not in upstream_files)
    manifest = {
        "crate": "ssd-refresh",
        "version": version,
        "upstream_repo": "https://github.com/zenshay/ssd-refresh",
        "upstream_tag": tag,
        "upstream_commit": commit,
        "reason": REASON,
        "omitted_src_files": omitted,
        "patch": "OWN-BACKUP.patch",
        "upstream_files": upstream_files,
        "changed_files": changed,
    }
    (VENDOR / "OWN-BACKUP.patch").write_bytes(patch)
    (VENDOR / "OWN-BACKUP-PATCH.json").write_bytes(
        (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode())
    print(f"{len(upstream_files)} upstream files, {len(changed)} changed, "
          f"{len(omitted)} src files omitted, patch {len(patch)} bytes")


if __name__ == "__main__":
    main()
