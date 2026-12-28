"""Smoke CLI parsing only. No node, prover or proof files are used."""
import importlib.util
import io
from pathlib import Path
import sys
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("ncsp_smoke", Path(__file__).with_name("ncsp_smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class SmokeProgramKeys(unittest.TestCase):
    single = "0x" + "Ab" * 32
    shard = "0x00" + "CD" * 31

    def setUp(self):
        self.argv = ["ncsp_smoke.py", "--node", __file__, "--host", __file__,
                     "--fixture", "fixture", "--proof", "single.proof", "--prove",
                     "--expected-vkey", self.single]
        self.parts = ["--shard-proofs", "parts", "--shard-vkey", self.shard]
        temp = patch.object(smoke.tempfile, "TemporaryDirectory")
        self.temp = temp.start()
        self.addCleanup(temp.stop)
        self.temp.return_value.__enter__.return_value = "work"
        check = patch.object(smoke, "check")
        self.check = check.start()
        self.addCleanup(check.stop)

    def test_normalizes_both_program_keys_before_checking_the_fixture(self):
        for extra in ([], self.parts):
            with self.subTest(sharded=bool(extra)), patch.object(sys, "argv", self.argv + extra):
                smoke.main()
                args, _ = self.check.call_args.args
                self.assertEqual(args.expected_vkey, self.single.lower())
                self.assertEqual(args.shard_vkey, self.shard.lower() if extra else None)

    def test_invalid_key_stops_before_any_fixture_or_proof_work(self):
        for flag in ("--expected-vkey", "--shard-vkey"):
            for bad in ("", "a" * 64, "0X" + "a" * 64, self.single[:-1], self.single + "0",
                        self.single[:-1] + "g", self.single + " "):
                argv = self.argv + self.parts
                argv[argv.index(flag) + 1] = bad
                with self.subTest(flag=flag, bad=bad), patch.object(sys, "argv", argv):
                    stderr = io.StringIO()
                    with patch.object(sys, "stderr", stderr), self.assertRaises(SystemExit) as exc:
                        smoke.main()
                    self.assertEqual(exc.exception.code, 2)
                    self.assertIn(flag, stderr.getvalue().splitlines()[-1])
                    self.temp.assert_not_called()
                    self.check.assert_not_called()


if __name__ == "__main__":
    unittest.main()
