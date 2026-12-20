"""Check key output handling without generating or reading a signing key."""

import argparse
import contextlib
import importlib.util
import io
import os
import pathlib
import stat
import tempfile
import unittest
from unittest.mock import patch


@unittest.skipUnless(os.name == "posix", "Key generation requires Unix file permissions.")
class KeyOutputTests(unittest.TestCase):
    """Use a private temporary folder and substitute ordinary bytes for OpenSSL output."""

    def setUp(self):
        """Load the maintainer script without invoking its command line."""
        spec = importlib.util.spec_from_file_location("sign_update", pathlib.Path(__file__).with_name("sign-update.py"))
        self.script = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.script)
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.out = pathlib.Path(folder.name) / "output"

    def generate(self, force=True):
        """Exercise the command with both OpenSSL calls disabled."""
        args = argparse.Namespace(out=self.out, force=force, key_id="test")
        with (
            patch.object(self.script, "run_openssl", return_value=b"replacement"),
            patch.object(self.script, "extract_raw_pubkey", return_value=b""),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.script.cmd_keygen(args)

    def test_force_replaces_shared_file_privately(self):
        """The old inode never receives new bytes, even through a hard link."""
        self.out.write_bytes(b"old")
        self.out.chmod(0o644)
        alias = self.out.with_name("alias")
        os.link(self.out, alias)
        self.generate()
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o600)
        self.assertEqual(self.out.read_bytes(), b"replacement")
        self.assertEqual(alias.read_bytes(), b"old")

    def test_refuse_symlink_and_directory(self):
        """Force cannot write through a link or replace a directory."""
        target = self.out.with_name("target")
        target.write_bytes(b"old")
        self.out.symlink_to(target)
        with self.assertRaises(SystemExit):
            self.generate()
        self.assertEqual(target.read_bytes(), b"old")
        self.out.unlink()
        self.out.mkdir()
        with self.assertRaises(SystemExit):
            self.generate()

    def test_new_output_and_no_clobber(self):
        """A new file is private and requires explicit permission to replace."""
        self.generate(force=False)
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o600)
        with self.assertRaises(SystemExit):
            self.generate(force=False)
