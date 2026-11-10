"""Publish only the allowlisted desktop assets; never copy the source workspace."""

import hashlib
import json
import pathlib
import re
import shutil
import subprocess
import sys

TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
)
BASE = "https://raw.githubusercontent.com/picoo-studio/rumi-releases"
TRAILER = "Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>"


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args], text=True).strip()


def publish(artifacts, repo, source_revision):
    assets = []
    version = None
    for target in TARGETS:
        name = f"rumi-{target}"
        binary = artifacts / name
        metadata = json.loads((artifacts / f"{name}.json").read_text())
        digest = hashlib.sha256(binary.read_bytes()).hexdigest()
        assert metadata["source_revision"] == source_revision, "mixed source revisions"
        assert metadata["target"] == target, "wrong target"
        assert metadata["size"] == binary.stat().st_size, "size mismatch"
        assert 0 < metadata["size"] <= 128 * 1024 * 1024, "binary too large"
        assert metadata["sha256"] == digest, "checksum mismatch"
        assert re.fullmatch(r"\d+\.\d+\.\d+", metadata["version"]), "stable versions only"
        version = version or metadata["version"]
        assert metadata["version"] == version, "mixed versions"
        assets.append(dict(target=target, sha256=digest, size=metadata["size"]))

    previous = repo / "latest.json"
    if previous.exists():
        old = json.loads(previous.read_text())
        numeric = lambda v: tuple(map(int, v.split(".")))
        assert numeric(version) > numeric(old["version"]), "bump Cargo.toml before publishing"

    for target in TARGETS:
        name = f"rumi-{target}"
        shutil.copyfile(artifacts / name, repo / name)
        git(repo, "add", "--", name)
    git(repo, "commit", "-m", f"Publish desktop binaries {version}", "-m", TRAILER)
    revision = git(repo, "rev-parse", "HEAD")
    for asset in assets:
        asset["url"] = f"{BASE}/{revision}/rumi-{asset['target']}"
    manifest = dict(schema=1, version=version, source_revision=source_revision, assets=assets)
    previous.write_text(json.dumps(manifest, indent=2) + "\n")
    checksums = "".join(f"{a['sha256']}  rumi-{a['target']}\n" for a in assets)
    (repo / "SHA256SUMS").write_text(checksums)
    git(repo, "add", "--", "latest.json", "SHA256SUMS")
    git(repo, "commit", "-m", f"Publish desktop manifest {version}", "-m", TRAILER)
    print(f"Prepared {version}: {len(assets)} verified platform assets")


if __name__ == "__main__":
    publish(pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3])
