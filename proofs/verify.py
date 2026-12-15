"""Check one workspace against the theory and verifier pinned by its libmcp."""

import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib
from functools import cache
from pathlib import Path
from typing import TypedDict

HERE = Path(__file__).resolve().parent
ROOT = Path.cwd()
REVISION = (HERE / "verus-rev").read_text().strip()
HISTORY = {"history::refine", "history::handoff", "history::resume"}

TIME = HERE / "time"
CLOCK = TIME / "Cargo.toml"
COMPANION = "https://github.com/forever-and-ever/verus-1337.git"
TEMPORAL = {
    "temporal": ("progress::descend", "lasso::certify", "check::validate"),
    "compose": ("after", "through"),
    "duplex": ("funded", "delivery", "cycle"),
    "rollover": (
        "authority",
        "succession",
        "realizable",
        "missed_deadline",
        "idle_forever",
    ),
    "request": ("budget", "termination", "supervised", "realizable", "revoked_forever"),
    "service": (
        "response",
        "recovery",
        "refusal",
        "once",
        "no_withdrawal",
        "realizable",
    ),
}
LIBRARY = ("action", "check", "defs", "lasso", "progress", "rules", "state_machine")

# This convention restricts cfg to proof material, imports and ordinary derives.
# It does not certify arbitrary macro expansion.
GHOST = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*verus_keep_ghost\s*\)\s*\]\s*(?=use\b|(?:verus|proof|proof_decl)!)"
    r"|#\s*\[\s*cfg\s*\(\s*not\s*\(\s*verus_keep_ghost\s*\)\s*\)\s*\]\s*(?=use\b)"
    r"|#\s*\[\s*cfg_attr\s*\(\s*verus_keep_ghost\s*,\s*(?=verus_(?:verify|spec)\b)"
    r"|#\s*\[\s*cfg_attr\s*\(\s*not\s*\(\s*verus_keep_ghost\s*\)\s*,\s*"
    r"(?=derive\b|default\b|expect\b|serde\b|error\b)"
)


class Target(TypedDict):
    source: str
    verify: list[str]


@cache
def dependencies() -> dict[str, list[Path]]:
    host = subprocess.check_output(
        ["rustc", "--print", "host-tuple"], text=True
    ).strip()
    command = [
        "cargo",
        "metadata",
        "--format-version=1",
        "--locked",
        "--all-features",
        "--filter-platform",
        host,
    ]
    packages = json.loads(subprocess.check_output(command))["packages"]
    roots: dict[str, list[Path]] = {}
    for package in packages:
        if re.fullmatch(r"git\+.*#[0-9a-f]{40}", package["source"] or ""):
            root = Path(package["manifest_path"]).resolve().parent
            roots.setdefault(package["name"], []).append(root)
    return roots


def resolve(name: str, spec: dict) -> tuple[Path, Target]:
    """An import selects an owner's entire target, including its obligations."""
    root = ROOT
    if "dependency" in spec:
        package = spec["dependency"]
        candidates = dependencies().get(package, [])
        if len(candidates) != 1 or spec.keys() != {"dependency"}:
            sys.exit(f"Expected one locked Git dependency for {name}: {package}")
        root = candidates[0]
        if package == "libmcp":
            if root != HERE.parent / "crates" / "libmcp":
                sys.exit("The proof runner and libmcp must be the same checkout")
            root = HERE.parent
        spec = tomllib.loads((root / "proofs.toml").read_text())[name]
    if spec.keys() - {"source", "verify"} or not spec.get("verify"):
        sys.exit(f"Invalid verification target: {name}")
    return root, Target(
        source=spec["source"],
        verify=spec["verify"],
    )


def inputs(depfile: Path) -> set[Path]:
    rule = depfile.read_text().splitlines()[0]
    return {Path(p).resolve() for p in shlex.split(rule.split(": ", 1)[1])}


def production(roots: set[Path]) -> set[Path]:
    # Read depfiles of this Cargo invocation, never an arena-wide glob.
    command = [
        "cargo",
        "check",
        "--locked",
        "--workspace",
        "--all-features",
        "--message-format=json-render-diagnostics",
    ]
    files = set()
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as check:
        assert check.stdout is not None
        for line in check.stdout:
            message = json.loads(line)
            if message["reason"] != "compiler-artifact" or message["profile"]["test"]:
                continue
            manifest = Path(message["manifest_path"])
            if not any(manifest.is_relative_to(root) for root in roots):
                continue
            for filename in message["filenames"]:
                path = Path(filename)
                if path.suffix == ".rmeta":
                    files.update(
                        inputs(path.with_name(path.stem.removeprefix("lib") + ".d"))
                    )
    if check.returncode:
        sys.exit(check.returncode)
    return files


def toolchain() -> str:
    if any(os.getenv(k) for k in ("VERUS_Z3_PATH", "VERUS_EXTRA_ARGS", "VERUS_ROOT")):
        sys.exit("Use the pinned upstream Verus distribution without overrides")
    rust = subprocess.check_output(["rustc", "-Vv"], text=True)
    fields = dict(line.split(": ", 1) for line in rust.splitlines() if ": " in line)
    expected = fields["release"] + "-" + fields["host"]
    return expected


def temporal_root() -> Path:
    """Import proof sources only from the explorer's exact locked Git package."""
    dependency = tomllib.loads(CLOCK.read_text())["dependencies"]["verus-temporal"]
    rev = dependency["rev"]
    if dependency.get("git") != COMPANION or not re.fullmatch("[0-9a-f]{40}", rev):
        sys.exit("Expected a full verus-1337 Git revision")
    packages = json.loads(
        subprocess.check_output(
            [
                "cargo",
                "metadata",
                "--locked",
                "--offline",
                "--format-version=1",
                "--manifest-path",
                CLOCK,
            ]
        )
    )["packages"]
    matches = [
        Path(p["manifest_path"]).resolve().parent
        for p in packages
        if p["name"] == "verus-temporal"
        and p["source"] == f"git+{COMPANION}?rev={rev}#{rev}"
    ]
    if len(matches) != 1:
        sys.exit("Expected one pinned verus-temporal package")
    root = matches[0]
    if (
        subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip() != rev
        or subprocess.check_output(
            ["git", "status", "--porcelain", "--", ".", "../tools", "../verus-rev"], cwd=root
        )
    ):
        sys.exit(f"Expected a clean companion at {rev}")
    return root


def explore() -> None:
    common = ["--manifest-path", str(CLOCK), "--locked", "--offline"]
    subprocess.run(["cargo", "fmt", "--manifest-path", CLOCK, "--check"], check=True)
    subprocess.run(
        ["cargo", "clippy", *common, "--all-targets", "--", "-D", "warnings"],
        check=True,
    )
    subprocess.run(["cargo", "run", *common, "--quiet"], check=True)


def verify(tmp: Path) -> None:
    if not (ROOT / "semantics.md").read_text(encoding="utf-8").strip():
        sys.exit("Expected a nonempty semantics.md at the project root")
    manifest = tomllib.loads((ROOT / "proofs.toml").read_text())
    targets = {name: resolve(name, spec) for name, spec in manifest.items()}
    if not targets:
        sys.exit("No production proof targets")
    compiler = toolchain()
    compiled = prove(tmp, compiler, targets)
    missing = compiled - production({root for root, _ in targets.values()})
    if missing:
        sys.exit(f"Verified sources absent from Cargo: {missing}")
    if ROOT == HERE.parent:
        explore()


def prove(
    tmp: Path, compiler: str, targets: dict[str, tuple[Path, Target]]
) -> set[Path]:
    modules = {"history": HERE / "history.rs"}
    required = set(HISTORY)
    nested = set()
    exports = ""
    # Consumers inherit history and the production targets they select, never
    # the supervisor's temporal workspace or a second verifier distribution.
    if ROOT == HERE.parent:
        library = temporal_root()
        for name, labels in TEMPORAL.items():
            modules[name] = (
                library / "mod.rs" if name == "temporal" else TIME / f"{name}.rs"
            )
            required.update(f"{name}::{label}" for label in labels)
        nested = {library / f"{name}.rs" for name in LIBRARY}
        exports = "pub use temporal::{action, defs, rules, state_machine};\n"
    for name, (base, entry) in targets.items():
        source = (base / entry["source"]).resolve()
        if not name.isidentifier() or name in modules:
            sys.exit(f"Invalid verification target: {name}")
        if (
            not source.is_relative_to(base)
            or "src" not in source.relative_to(base).parts
        ):
            sys.exit(f"Expected a local production module: {source}")
        if "verus_keep_ghost" in GHOST.sub("", source.read_text()):
            sys.exit(f"Unexpected ghost selection: {source}")
        modules[name] = source
        required.update(f"{name}::{symbol}" for symbol in entry["verify"])
    if len(set(modules.values())) != len(modules):
        sys.exit("Duplicate production module")
    root = tmp / "service.rs"
    root.write_text(
        "#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene), verus::untrusted)]\n"
        '#![allow(dead_code, reason = "Cargo, not the proof root, supplies callers")]\n'
        + "".join(
            f"#[path = {json.dumps(str(source), ensure_ascii=False)}]\npub mod {name};\n"
            for name, source in modules.items()
        )
        + exports
    )
    deps = tmp / "service.d"
    command = [
        "verus",
        "--edition=2024",
        "--crate-type=lib",
        "--no-cheating",
        "--output-json",
        "--triggers-mode",
        "silent",
        f"--emit=dep-info={deps},metadata={tmp / 'service.rmeta'}",
        str(root),
    ]
    run = subprocess.run(
        command, check=False, cwd=tmp, stdout=subprocess.PIPE, text=True
    )
    if run.returncode:
        sys.exit(run.returncode)
    report = json.loads(run.stdout)
    tool = report["verus"]
    if (
        tool["commit"] != REVISION
        or tool["profile"] != "release"
        or tool["version"].endswith(".dirty")
        or tool["toolchain"].split()[0] != compiler
    ):
        sys.exit(f"Expected upstream Verus {REVISION} on {compiler}, got {tool}")
    result = report["verification-results"]
    if not (
        result["success"]
        and result["is-verifying-entire-crate"]
        and result["verified"] >= len(required)
        and not result["errors"]
    ):
        sys.exit(f"Incomplete proof: {result}")
    actual = {
        symbol.removeprefix("service::")
        for symbol, details in report["func-details"].items()
        if symbol.startswith("service::") and details["obligation_proof_notes"]
    }
    if required != actual:
        sys.exit(f"Labelled obligations changed: {sorted(actual ^ required)}")
    expected = {root, *modules.values(), *nested}
    if inputs(deps) != expected:
        sys.exit(f"Unexpected verifier inputs: {inputs(deps) ^ expected}")
    print(
        f"Verus {REVISION[:8]}: {result['verified']} verified, "
        f"{len(actual)} labelled, 0 errors"
    )
    return {modules[name] for name in targets}


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="service-proof-") as scratch:
        verify(Path(scratch))
