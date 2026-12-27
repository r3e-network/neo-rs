"""Offline acceptance cases with one real N3 genesis and tiny synthetic successors."""

import hashlib
import importlib.util
import json
import struct
import tempfile
import unittest
from pathlib import Path


TOOL = Path(__file__).resolve().parents[2] / "tools/state-root-diff/compare_offline_runs.py"
SPEC = importlib.util.spec_from_file_location("compare_offline_runs", TOOL)
if SPEC is None or SPEC.loader is None:
    raise ImportError(f"unable to load {TOOL}")
offline = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(offline)

# MainNet block 0, also used by mainnet_state_verifier/tests.rs::genesis_package.
GENESIS = bytes(68) + bytes.fromhex(
    "88ea19ef550100001dac2b7c000000000000000000"
    "6b123dd8bec718648852bbc78595e3536a058f9f0100011100"
)
GENESIS_HASH = "0x1f4d1defa46faa5e7b9b8d3f79a06bec777d7c26c4aa5f6f5899a291daa87c15"
GENESIS_ROOT = "0x58a5157b7e99eeabf631291f1747ec8eb12ab89461cda888492b17a301de81e8"
HEADER = struct.Struct("<I32s32sQQIB20s")
ROOTS = [GENESIS_ROOT] + ["0x" + f"{i:02x}" * 32 for i in range(1, 4)]


def digest(block):
    return hashlib.sha256(block[:HEADER.size]).digest()


def varbytes(size):
    prefix = bytes([size]) if size < 253 else struct.pack("<BH", 253, size)
    return prefix + bytes(size)


def jsonl(rows):
    return b"".join(json.dumps(row, separators=(",", ":")).encode() + b"\n" for row in rows)


class OfflineRunsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        base = Path(directory.name)
        self.package = base / "chain.acc"
        self.roots = base / "roots.jsonl"
        self.runs = [base / mode for mode in ("auto", "canonical", "verify")]
        for run in self.runs:
            run.mkdir()
        self.reference = [{"height": h, "roothash": root} for h, root in enumerate(ROOTS)]
        self.roots.write_bytes(jsonl(self.reference))
        self.blocks = [GENESIS]
        # Bodies are deliberately opaque. Only the declared counts are compared.
        for h, suffix in enumerate((
            b"\x01" + varbytes(252) + varbytes(253) + b"\x02ab",
            b"\x01" + varbytes(1024) + varbytes(1024) + b"\xfd\xfd\x00" + bytes(253),
            b"\x01\x00\x01\x11\x00",
        ), 1):
            header = HEADER.pack(0, digest(self.blocks[-1]), bytes([h]) * 32,
                                 1468595301000 + h * 15000, h, h, 0, GENESIS[89:109])
            self.blocks.append(header + suffix)
        self.counts = [0, 2, 253, 0]
        self.install()

    def install(self, target=3):
        package = bytearray(struct.pack("<II", 0, len(self.blocks)))
        self.rows = []
        for h, raw in enumerate(self.blocks):
            offset = len(package)
            package.extend(struct.pack("<i", len(raw)) + raw)
            self.rows.append(dict(
                height=h, block_hash="0x" + digest(raw)[::-1].hex(), state_root=ROOTS[h],
                transaction_count=self.counts[h], receipts_verified=False, receipt_count=0,
                offline_block_offset=offset, offline_next_offset=len(package),
            ))
        self.package.write_bytes(package)
        self.write_audits(jsonl(self.rows[:target + 1]))
        for run in self.runs:
            summary = dict(
                network="mainnet", source=str(self.package), execution_mode=run.name,
                package_start=0, package_end=len(self.blocks) - 1, target_height=target,
                verified_through=target, initial_height=None, complete_for_target=True,
                blocks_executed_this_run=target + 1, reference_roots_compared=target + 1,
                local_replay_only=False, reference_roots=str(self.roots), receipts_verified=False,
            )
            (run / "last-run.json").write_bytes(json.dumps(summary).encode())

    def write_audits(self, data):
        for run in self.runs:
            (run / "verified.jsonl").write_bytes(data)

    def compare(self, checkpoints=()):
        return offline.compare(self.package, self.roots, self.runs, checkpoints)

    def test_genesis_and_counts(self):
        self.assertEqual((HEADER.size, len(GENESIS)), (109, 114))
        self.assertEqual(self.rows[0]["block_hash"], GENESIS_HASH)
        self.assertEqual(self.rows[0]["offline_block_offset"], 8)
        self.assertEqual(self.rows[0]["offline_next_offset"], 126)
        result = self.compare()
        self.assertIs(result["byte_equal"], True)
        self.assertEqual((result["rows"], result["through"]), (4, 3))
        self.assertEqual((result["transactions"], result["nonempty"]), (255, 2))
        self.assertEqual(result["checkpoints"], {"0": GENESIS_ROOT, "3": ROOTS[3]})

    def test_checkpoint_neighbours_are_clipped_to_the_audit(self):
        self.assertEqual(self.compare([1])["checkpoints"], {str(h): r for h, r in enumerate(ROOTS)})
        for outside in (-1, 4, True, 1.0):
            with self.subTest(checkpoint=outside), self.assertRaises(ValueError):
                self.compare([outside])
        self.install(target=0)
        result = self.compare([0])
        self.assertEqual(result["checkpoints"], {"0": GENESIS_ROOT})
        self.assertEqual(result["next_offset"], 126)

    def test_partial_target_accepts_longer_reference_but_no_extra_audit(self):
        self.install(target=1)
        result = self.compare()
        self.assertEqual((result["rows"], result["transactions"], result["nonempty"]), (2, 2, 1))
        self.assertEqual(result["through"], 1)
        self.assertEqual(result["checkpoints"], {"0": GENESIS_ROOT, "1": ROOTS[1]})
        self.write_audits(jsonl(self.rows[:3]))
        with self.assertRaises(ValueError):
            self.compare()

    def test_distinct_runs_and_byte_equality_including_the_last_file(self):
        a, b, c = self.runs
        self.assertTrue(offline.compare(self.package, self.roots, [a, b])["byte_equal"])
        for dirs in ([], [a], [a, a], [a, b, a / ".." / a.name]):
            with self.subTest(dirs=len(dirs)), self.assertRaises(ValueError):
                offline.compare(self.package, self.roots, dirs)
        audit = c / "verified.jsonl"
        audit.write_bytes(audit.read_bytes().replace(b"\n", b"\r\n"))
        with self.assertRaises(ValueError):
            self.compare()
        audit.unlink()
        with self.assertRaises((OSError, ValueError)):
            self.compare()

    def test_each_run_must_cover_the_same_target_from_genesis(self):
        summary = self.runs[-1] / "last-run.json"
        original = json.loads(summary.read_bytes())
        for field, bad in (
            ("network", "testnet"), ("execution_mode", "unknown"),
            ("package_start", 1), ("package_end", 4), ("target_height", 2),
            ("verified_through", 2), ("initial_height", 0), ("complete_for_target", False),
            ("blocks_executed_this_run", 3), ("reference_roots_compared", 3),
            ("receipts_verified", True), ("local_replay_only", True),
        ):
            with self.subTest(field=field):
                summary.write_bytes(json.dumps({**original, field: bad}).encode())
                with self.assertRaises(ValueError):
                    self.compare()
        del original["initial_height"]
        summary.write_bytes(json.dumps(original).encode())
        with self.assertRaises(ValueError):
            self.compare()

    def test_identical_incorrect_audits_are_not_evidence_of_agreement(self):
        for field, wrong in (
            ("height", 0), ("height", True), ("state_root", GENESIS_ROOT),
            ("block_hash", GENESIS_HASH), ("transaction_count", 3), ("transaction_count", 2.0),
            ("offline_block_offset", 127), ("offline_next_offset", self.rows[1]["offline_next_offset"] + 1),
            ("receipt_count", 1), ("receipts_verified", True),
        ):
            with self.subTest(field=field, wrong=wrong):
                rows = self.rows.copy()
                rows[1] = {**rows[1], field: wrong}
                self.write_audits(jsonl(rows))
                with self.assertRaises(ValueError):
                    self.compare()

    def test_incomplete_or_malformed_lines_in_all_runs_are_rejected(self):
        good = jsonl(self.rows)
        for name, bad in (
            ("truncated", jsonl(self.rows[:-1])), ("unterminated", good.rstrip(b"\n")),
            ("nonobject", b"null\n"), ("bad_json", b"{\n"), ("extra_blank", good + b"\n"),
        ):
            with self.subTest(name=name):
                self.write_audits(bad)
                with self.assertRaises(ValueError):
                    self.compare()

    def test_reference_roots_must_cover_each_height_with_valid_hashes(self):
        for records in (self.reference[:-1], [self.reference[0]] + self.reference,
                        list(reversed(self.reference))):
            self.roots.write_bytes(jsonl(records))
            with self.assertRaises(ValueError):
                self.compare()
        for bad in ("0xab", "0x" + "zz" * 32):
            with self.subTest(bad=bad):
                self.rows[2]["state_root"] = self.reference[2]["roothash"] = bad
                self.write_audits(jsonl(self.rows))
                self.roots.write_bytes(jsonl(self.reference))
                with self.assertRaises(ValueError):
                    self.compare()

    def test_duplicate_fields_cannot_be_hidden_by_a_valid_last_value(self):
        # A normal last-value-wins decoder would see the expected first row.
        audits, roots = jsonl(self.rows), jsonl(self.reference)
        for source, prefix in (
            ("audit", b'{"transaction_count":99,'),
            ("audit", b'{"height":0,'),
            ("reference", b'{"roothash":null,'),
            ("reference", b'{"he\\u0069ght":1,'),
        ):
            with self.subTest(source=source, prefix=prefix):
                self.write_audits(prefix + audits[1:] if source == "audit" else audits)
                self.roots.write_bytes(prefix + roots[1:] if source == "reference" else roots)
                with self.assertRaises(ValueError):
                    self.compare()

    def test_final_reference_must_be_one_complete_record(self):
        before = jsonl(self.reference[:-1])
        final = json.dumps(self.reference[-1]).encode()
        self.roots.write_bytes(before + final)
        self.assertEqual(self.compare()["through"], 3)
        # With a bounded read the first 64 KiB alone would look valid.
        self.roots.write_bytes(before + final.ljust(65536) + b"{}\n")
        with self.assertRaises(ValueError):
            self.compare()

    def test_package_framing_and_eof(self):
        data = self.package.read_bytes()
        for name, malformed in (
            ("short_header", data[:7]), ("nonzero_start", struct.pack("<I", 1) + data[4:]),
            ("zero_count", bytes(8) + data[8:]), ("negative_size", data[:8] + struct.pack("<i", -1)),
            ("zero_size", data[:8] + bytes(4)), ("partial_size", data[:10]),
            ("truncated_block", data[:-1]), ("trailing_byte", data + b"\x00"),
        ):
            with self.subTest(name=name):
                self.package.write_bytes(malformed)
                with self.assertRaises(ValueError):
                    self.compare()

    def test_header_checks_are_independent_of_the_reported_hashes(self):
        original = self.blocks[-1]
        # Recompute every audit hash and offset after corrupting a structural field.
        for field, pos, value in (("version", 0, 2), ("previous_hash", 4, 0), ("height", 84, 2)):
            with self.subTest(field=field):
                changed = bytearray(original)
                if field == "previous_hash":
                    changed[pos] ^= 1
                else:
                    struct.pack_into("<I", changed, pos, value)
                self.blocks[-1] = changed
                self.install()
                with self.assertRaises(ValueError):
                    self.compare()

    def test_unsigned_header_hash_covers_every_field_at_the_tip(self):
        data = self.package.read_bytes()
        start = self.rows[-1]["offline_block_offset"] + 4
        for index in (36, 68, 76, 88, 108):
            with self.subTest(byte=index):
                bad = bytearray(data)
                bad[start + index] ^= 1
                self.package.write_bytes(bad)
                with self.assertRaises(ValueError):
                    self.compare()

    def test_invalid_witness_framing_and_declared_counts(self):
        header = self.blocks[-1][:HEADER.size]
        for suffix in (
            b"\x00\x00\x00\x00", b"\x02\x00\x00\x00", b"\x01\x04xx",
            b"\x01\x00\x05xx", b"\x01\x00\x00", b"\x01\x00\x00\xfd\xfd",
            b"\x01\xfd\x00\x00\x00\x00", b"\x01\x00\x00\xfd\x00\x00",
            b"\x01\x00\x00\x00x",
        ):
            with self.subTest(suffix=suffix):
                self.blocks[-1] = header + suffix
                self.install()
                with self.assertRaises(ValueError):
                    self.compare()
        self.blocks[-1] = header + b"\x01\x00\x00\x02x"
        self.counts[-1] = 2
        self.install()
        with self.assertRaises(ValueError):
            self.compare()

    def test_version_one_can_follow_zero_but_cannot_revert(self):
        for version in (1, 0):
            with self.subTest(version=version):
                second = bytearray(self.blocks[2])
                third = bytearray(self.blocks[3])
                struct.pack_into("<I", second, 0, 1)
                struct.pack_into("<I", third, 0, version)
                third[4:36] = digest(second)
                self.blocks[2:] = [second, third]
                self.install()
                if version == 1:
                    self.assertEqual(self.compare()["through"], 3)
                else:
                    with self.assertRaises(ValueError):
                        self.compare()

    def test_each_witness_script_is_limited_to_1024_bytes(self):
        for inv, verify in ((1025, 0), (0, 1025)):
            with self.subTest(inv=inv, verify=verify):
                header = self.blocks[3][:HEADER.size]
                self.blocks[3] = header + b"\x01" + varbytes(inv) + varbytes(verify) + b"\0"
                self.install()
                with self.assertRaises(ValueError):
                    self.compare()

    def test_transaction_count_has_a_uint16_wire_limit(self):
        header = self.blocks[3][:HEADER.size] + b"\x01\x00\x00"
        self.counts[3] = 65535
        self.blocks[3] = header + b"\xfd\xff\xff" + bytes(65535)
        self.install()
        self.assertEqual(self.compare()["transactions"], 65535 + 255)
        self.counts[3] = 65536
        self.blocks[3] = header + b"\xfe\x00\x00\x01\x00" + bytes(65536)
        self.install()
        with self.assertRaises(ValueError):
            self.compare()


if __name__ == "__main__":
    unittest.main()
