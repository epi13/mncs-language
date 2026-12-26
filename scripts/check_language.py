"""Validate language-owned inputs without a local compiler."""
import hashlib
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def read(path):
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


def check():
    if (ROOT / "Cargo.toml").exists() or (ROOT / "crates/mncs-compiler").exists():
        raise ValueError("Compiler work belongs in mncs-compiler")
    index = read("docs/language-capabilities.json")
    expected = index.pop("content_identity")
    data = json.dumps(index, sort_keys=True, separators=(",", ":")).encode()
    if expected != "sha256:" + hashlib.sha256(data).hexdigest():
        raise ValueError("Invalid capability index identity")
    profiles = read("spec/source-profile-registry.json")
    contracts = read(".mncs/project.json")["contracts"]["provides"]
    profile = next(c for c in contracts if c["contract"] == "source-profile")
    if not (profile["version"] == profiles[-1]["version"] == index["current_profile"]):
        raise ValueError("Source profile declarations disagree")
    for item in profiles:
        if not (ROOT / item["spec_document"]).is_file():
            raise ValueError(item["spec_document"])
    for contract in contracts:
        for source in contract["fingerprint_sources"]:
            if not (ROOT / source).exists():
                raise ValueError(source)
    modules = index["library_modules"]
    if {m["path"] for m in modules} != {
        p.relative_to(ROOT).as_posix() for p in (ROOT / "library").rglob("*.mncs")
    }:
        raise ValueError("Library inventory is stale")
    for item in modules + index["examples"]:
        digest = hashlib.sha256((ROOT / item["path"]).read_bytes()).hexdigest()
        if item["source_identity"] != "sha256:" + digest:
            raise ValueError("Stale source identity for " + item["path"])
    print(f"Verified {len(profiles)} profiles, {len(modules)} modules and {len(index['examples'])} examples")


if __name__ == "__main__":
    check()
