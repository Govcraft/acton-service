"""Run workspace advisory checks with the stable-only RustSec workaround."""

import argparse
import os
import re
import subprocess
import tempfile
import tomllib
from pathlib import Path

ADVISORY = "RUSTSEC-2026-0620"
# https://rustsec.org/advisories/RUSTSEC-2026-0620.html
# Only the upstream 4.1.3 package used by PASETO and NATS has been reviewed.
CHECKSUM = "97fb8b7c4503de7d6ae7b42ab72a5a59857b4c937ec27a3d4539dba95b5ab2be"


def needs_workaround(packages: list[dict], release: str, env: dict) -> bool:
    """Require stable Rust and a known package before excluding the advisory."""
    needed = False
    for package in packages:
        if package["name"] != "curve25519-dalek":
            continue
        version = package["version"]
        if re.fullmatch(r"\d+\.\d+\.\d+", version) and tuple(
            map(int, version.split("."))
        ) >= (5, 1, 0):
            continue
        if version != "4.1.3" or package.get("checksum") != CHECKSUM:
            raise ValueError(f"{ADVISORY}: unreviewed curve25519-dalek {version}")
        needed = True
    if not needed:
        return False

    # The affected backend in 4.1.3 requires nightly. The 5.0.0 release was
    # also affected on stable and must never inherit this exception.
    if not re.fullmatch(r"\d+\.\d+\.\d+", release):
        raise ValueError(f"{ADVISORY}: expected stable rustc, got {release!r}")
    for name, value in env.items():
        if (name.endswith("RUSTFLAGS") and "nightly" in value) or (
            name == "RUSTC_BOOTSTRAP" and value not in ("", "-1")
        ):
            raise ValueError(f"{ADVISORY}: cannot verify stable build with {name}")
    return True


def scoped_config(config: str) -> str:
    """Extend just advisories.ignore in an ephemeral cargo-deny policy."""
    expected = tomllib.loads(config)
    expected["advisories"]["ignore"].insert(0, ADVISORY)
    updated = config.replace("ignore = [", f'ignore = [\n    "{ADVISORY}",', 1)
    if tomllib.loads(updated) != expected:
        raise ValueError("Could not scope the cargo-deny advisory policy")
    return updated


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tool", nargs="?", choices=("audit", "deny"))
    parser.add_argument("checks", nargs="*")
    args = parser.parse_args()
    if args.checks and args.tool != "deny":
        parser.error("Only cargo-deny accepts checks")
    packages = tomllib.loads(Path("Cargo.lock").read_text())["package"]
    rustc = os.getenv("RUSTC") or "rustc"
    info = subprocess.check_output([rustc, "-vV"], text=True)
    release = next(s[9:] for s in info.splitlines() if s.startswith("release: "))
    audit = ["cargo", "audit"]
    deny = ["cargo", "deny", "--locked", "--all-features"]
    with tempfile.TemporaryDirectory() as directory:
        if needs_workaround(packages, release, os.environ):
            print(
                f"{ADVISORY}: curve25519-dalek 4.1.3 on stable rustc {release} "
                "uses RustSec's recommended workaround.",
                flush=True,
            )
            audit.extend(["--ignore", ADVISORY])
            if args.tool != "audit":
                policy = Path(directory) / "deny.toml"
                policy.write_text(scoped_config(Path("deny.toml").read_text()))
                deny.extend(["--config", str(policy)])
        if args.tool != "deny":
            subprocess.run(audit, check=True)
        if args.tool != "audit":
            checks = args.checks or ["advisories", "licenses", "bans", "sources"]
            subprocess.run([*deny, "check", *checks], check=True)


if __name__ == "__main__":
    main()
