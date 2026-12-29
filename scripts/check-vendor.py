#!/usr/bin/env python3
"""Validate local copies (GTK3, binrw, ssd-refresh) against their original files."""
import hashlib
import json
import argparse
import subprocess
import tempfile
from pathlib import Path

repo = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--audit", action="store_true", help="also audit the original registry versions for new advisories")
parser.add_argument("--cargo-audit", default="cargo-audit")
parser.add_argument("--ssd-refresh-clone", type=Path,
                    help="a clone of github.com/zenshay/ssd-refresh: also check the upstream hashes against its git objects")
args = parser.parse_args()
manifests = []
def sha(data):
    return hashlib.sha256(data).hexdigest()

for name, version in [("glib", "0.18.5"), ("glib-macros", "0.18.5"), ("gtk3-macros", "0.18.2"), ("binrw", "0.11.3")]:
    root = repo / "vendor" / name
    manifest = json.loads((root / "OWN-BACKUP-PATCH.json").read_text())
    manifests.append(manifest)
    assert manifest["crate"] == name and manifest["version"] == version
    originals = manifest["upstream_files"]
    changed = manifest["changed_files"]
    actual = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()}
    assert actual == set(originals) | {"OWN-BACKUP-PATCH.json"}, f"{name}: unexpected files"
    if name == "binrw":
        assert set(changed) == {"src/helpers.rs", "src/lib.rs"}
    if name == "glib":
        assert set(changed) == {"src/lib.rs", "src/variant_iter.rs"}
        assert manifest["fix_commit"] == "05dff0ee696f9bcd8617cd48c4b812d046d440cb"
    for file, original_hash in originals.items():
        data = (root / file).read_bytes()
        if file not in changed:
            assert sha(data) == original_hash, f"{name}/{file}: unrecorded change"
            continue
        change = changed[file]
        assert change["before"] == original_hash and sha(data) == change["after"], f"{name}/{file}: hash mismatch"
        text = data.decode()
        if name == "glib" and file == "src/variant_iter.rs":
            assert text.count("let mut p: *mut libc::c_char = std::ptr::null_mut();") == 1
            assert text.count("                &mut p,") == 1
            text = text.replace("let mut p: *mut libc::c_char", "let p: *mut libc::c_char").replace("                &mut p,", "                &p,")
        elif name == "binrw" and file == "src/helpers.rs":
            new = ("fn default_reader<'a, R: Read + Seek, T: BinRead>(\n    reader: &mut R,\n"
                   "    endian: Endian,\n    args: T::Args<'a>,\n) -> BinResult<T>")
            assert text.count(new) == 1
            text = text.replace(new, "#[binrw::parser(reader, endian)]\n"
                                "fn default_reader<'a, T: BinRead>(args: T::Args<'a>, ...) -> BinResult<T>")
        elif name == "binrw" and file == "src/lib.rs":
            assert text.startswith("#![allow(warnings)]\n")
            assert text.count("pub extern crate self as binrw;") == 1
            text = text.replace("#![allow(warnings)]\n", "", 1).replace(
                "pub extern crate self as binrw;", "extern crate self as binrw;")
        elif name == "glib" and file == "src/lib.rs":
            assert text.count("#![allow(warnings)]\n") == 1
            text = text.replace("#![allow(warnings)]\n", "", 1)
        elif file.endswith(".rs"):
            assert "proc_macro_error3::" in text
            text = text.replace("proc_macro_error3::", "proc_macro_error::")
            if name == "gtk3-macros" and file == "src/lib.rs":
                assert text.count("#![allow(warnings)]\n\n") == 1
                text = text.replace("#![allow(warnings)]\n\n", "", 1)
        elif file == "Cargo.toml":
            new = '[dependencies.proc-macro-error3]\nversion = "3.1.1"\ndefault-features = false\nfeatures = ["syn2-error"]'
            assert text.count(new) == 1
            text = text.replace(new, '[dependencies.proc-macro-error]\nversion = "1.0"')
        elif file == "Cargo.toml.orig":
            new = 'proc-macro-error3 = { version = "3.1.1", default-features = false, features = ["syn2-error"] }'
            assert text.count(new) == 1
            text = text.replace(new, 'proc-macro-error = "1.0"')
        else:
            raise AssertionError(f"{name}/{file}: unsupported patch")
        assert sha(text.encode()) == original_hash, f"{name}/{file}: change exceeds the documented patch"
    print(f"{name} {version}: {len(originals)} upstream files, {len(changed)} checked changes")

# ssd-refresh is a git source, not a crates.io crate, and its changes are too large
# for inline replacements: the recorded patch is applied in reverse instead.
SSD_REFRESH_CHANGED = {"Cargo.toml", "src/common.rs", "src/control.rs", "src/csv.rs",
                       "src/gui_messages_tests.rs", "src/progress.rs", "src/reader.rs",
                       "src/refresh.rs", "src/refresh/file.rs", "src/refresh/file_tests.rs", "src/scan.rs",
                       "src/sys/linux.rs", "src/sys/unix.rs", "src/sys/windows/access.rs",
                       "src/sys/windows/relocation.rs", "src/sys/windows/smart.rs",
                       "src/verify.rs"}
root = repo / "vendor" / "ssd-refresh"
manifest = json.loads((root / "OWN-BACKUP-PATCH.json").read_text())
assert manifest["crate"] == "ssd-refresh" and manifest["version"] == "1.2.1"
assert manifest["upstream_tag"] == "v1.2.1"
assert manifest["upstream_commit"] == "0a55cfa37aae5e123adb9b63a6eb509cb160ab14"
originals, changed = manifest["upstream_files"], manifest["changed_files"]
actual = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()}
own = {"OWN-BACKUP-PATCH.json", "OWN-BACKUP.patch", "README-OWN-BACKUP.md"}
assert actual == set(originals) | own, f"ssd-refresh: unexpected files {sorted(actual ^ (set(originals) | own))}"
assert set(changed) == SSD_REFRESH_CHANGED, "ssd-refresh: unexpected set of changed files"
patch = (root / "OWN-BACKUP.patch").read_bytes()
assert b"\r" not in patch, "ssd-refresh: the patch has CR bytes"
headers = [line for line in patch.decode().split("\n") if line.startswith("diff --git ")]
assert sorted(headers) == sorted(f"diff --git a/{f} b/{f}" for f in changed), "ssd-refresh: the patch touches other files"
assert b"\nnew file mode" not in patch and b"\ndeleted file mode" not in patch and b"\nrename " not in patch
for file, original_hash in originals.items():
    data = (root / file).read_bytes()
    if file not in changed:
        assert sha(data) == original_hash, f"ssd-refresh/{file}: unrecorded change"
    else:
        change = changed[file]
        assert change["before"] == original_hash and sha(data) == change["after"], f"ssd-refresh/{file}: hash mismatch"
with tempfile.TemporaryDirectory(prefix="own-backup-vendor-patch-") as folder:
    for file in changed:
        (Path(folder) / file).parent.mkdir(parents=True, exist_ok=True)
        (Path(folder) / file).write_bytes((root / file).read_bytes())
    (Path(folder) / "OWN-BACKUP.patch").write_bytes(patch)
    subprocess.run(["git", "-c", "core.autocrlf=false", "apply", "-R", "--whitespace=nowarn", "OWN-BACKUP.patch"],
                   cwd=folder, check=True)
    for file, change in changed.items():
        assert sha((Path(folder) / file).read_bytes()) == change["before"], \
            f"ssd-refresh/{file}: the change exceeds the recorded patch"
if args.ssd_refresh_clone:
    clone = ["git", "-C", str(args.ssd_refresh_clone), "-c", "core.autocrlf=false"]
    tag = subprocess.run(clone + ["rev-parse", "v1.2.1^{commit}"], check=True, capture_output=True, text=True)
    assert tag.stdout.strip() == manifest["upstream_commit"], "ssd-refresh: the clone's v1.2.1 is another commit"
    for file, original_hash in originals.items():
        blob = subprocess.run(clone + ["show", f"{manifest['upstream_commit']}:{file}"], check=True, capture_output=True)
        assert sha(blob.stdout) == original_hash, f"ssd-refresh/{file}: not the upstream file"
    print("ssd-refresh: upstream hashes match the clone")
print(f"ssd-refresh 1.2.1: {len(originals)} upstream files, {len(changed)} changes match the recorded patch")

if args.audit:
    # cargo-audit excludes path packages. Audit their real upstream identities
    # separately so a future advisory cannot disappear behind the local patch.
    lock = 'version = 4\n'
    for manifest in manifests:
        lock += '\n[[package]]\n'
        for key, value in [("name", manifest["crate"]), ("version", manifest["version"]),
                           ("source", "registry+https://github.com/rust-lang/crates.io-index"),
                           ("checksum", manifest["upstream_crate_checksum"])]:
            lock += f'{key} = {json.dumps(value)}\n'
    with tempfile.TemporaryDirectory(prefix="own-backup-vendor-audit-") as folder:
        path = Path(folder) / "Cargo.lock"
        path.write_text(lock)
        result = subprocess.run([args.cargo_audit, "audit", "--file", str(path), "--json"],
                                text=True, capture_output=True, check=False)
    report = json.loads(result.stdout)
    assert not report["vulnerabilities"]["found"], "new vendor vulnerability"
    for kind, warnings in report["warnings"].items():
        for warning in warnings:
            fixed = (kind == "unsound" and warning["advisory"]["id"] == "RUSTSEC-2024-0429"
                     and warning["package"]["name"] == "glib" and warning["package"]["version"] == "0.18.5")
            assert fixed, f"unreviewed vendor advisory: {warning['advisory']['id']}"
            print("RUSTSEC-2024-0429: upstream advisory covered by the verified local fix")
    assert result.returncode == 0, result.stderr
    print("Original vendor versions: no additional advisories")
    print("ssd-refresh: a git source, not in the RustSec database; review upstream changes when updating")
