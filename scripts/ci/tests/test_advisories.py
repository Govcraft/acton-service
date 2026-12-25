"""Check the compiler and package bounds of the temporary RustSec workaround."""

import sys
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from advisories import ADVISORY, CHECKSUM, needs_workaround, scoped_config

LEGACY = {"name": "curve25519-dalek", "version": "4.1.3", "checksum": CHECKSUM}
PATCHED = {"name": "curve25519-dalek", "version": "5.1.0"}


class AdvisoryTests(unittest.TestCase):
    def test_stable_rust_and_reviewed_packages(self):
        self.assertTrue(needs_workaround([LEGACY, PATCHED], "1.99.0", {}))

    def test_no_exception_after_upgrade(self):
        self.assertFalse(needs_workaround([PATCHED], "1.99.0-nightly", {}))
        self.assertFalse(needs_workaround([], "1.99.0", {}))

    def test_reject_unreviewed_versions_even_alongside_legacy(self):
        for version in ("3.2.1", "4.1.2", "4.2.0", "5.0.0", "5.1.0-rc.1"):
            other = {**PATCHED, "version": version}
            with (
                self.subTest(version=version),
                self.assertRaisesRegex(ValueError, ADVISORY),
            ):
                needs_workaround([LEGACY, other], "1.99.0", {})

    def test_untrusted_package(self):
        with self.assertRaisesRegex(ValueError, ADVISORY):
            needs_workaround([{**LEGACY, "checksum": "changed"}], "1.99.0", {})

    def test_nightly_beta_and_unknown_compilers(self):
        for suffix in ("-nightly", "-dev", "-beta.1", " unknown"):
            with (
                self.subTest(suffix=suffix),
                self.assertRaisesRegex(ValueError, ADVISORY),
            ):
                needs_workaround([LEGACY], "1.99.0" + suffix, {})

    def test_nightly_overrides(self):
        for key, val in (
            ("RUSTC_BOOTSTRAP", "1"),
            ("RUSTFLAGS", "--cfg nightly"),
            ("CARGO_ENCODED_RUSTFLAGS", "--cfg=nightly"),
            ("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", "--cfg nightly"),
        ):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, ADVISORY):
                needs_workaround([LEGACY], "1.99.0", {key: val})

    def test_only_one_advisory_is_added(self):
        initial = '[advisories]\nignore = ["OTHER"]\nyanked = "deny"\n[bans]\ndeny = []'
        expected = tomllib.loads(initial)
        expected["advisories"]["ignore"].insert(0, ADVISORY)
        self.assertEqual(tomllib.loads(scoped_config(initial)), expected)

    def test_unrecognized_config_fails(self):
        with self.assertRaises(ValueError):
            scoped_config("[advisories]\nignore=[]")
