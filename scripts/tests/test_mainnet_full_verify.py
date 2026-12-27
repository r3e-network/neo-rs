import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


MODULE_PATH = Path(__file__).resolve().parents[1] / "mainnet-full-verify.py"
SPEC = importlib.util.spec_from_file_location("mainnet_full_verify", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise ImportError(f"unable to load module from {MODULE_PATH}")
verifier = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verifier)

ROOT_A = "0x" + "ab" * 32
ROOT_B = "0x" + "cd" * 32
LOCAL = "http://127.0.0.1:10332"
REFERENCE = "http://seed1.neo.org:10332"


class FakeClient:
    def __init__(self, url, timeout=30.0):
        self.url = url
        self.timeout = timeout
        self.closed = False

    def close(self):
        self.closed = True


class RootClient:
    def __init__(self, result):
        self.url = "http://fake"
        self.result = result

    def call(self, method, params, retries):
        return self.result


class StrictRootTests(unittest.TestCase):
    def test_normalize_root_accepts_only_canonical_shapes(self):
        self.assertEqual(verifier.normalize_root("AB" * 32), ROOT_A)
        self.assertEqual(verifier.normalize_root("0X" + "AB" * 32), ROOT_A)
        self.assertEqual(verifier.normalize_root(ROOT_A), ROOT_A)

    def test_normalize_root_rejects_non_strings_and_malformed_roots(self):
        invalid = [
            None,
            True,
            1,
            b"ab" * 32,
            "",
            "0x",
            "0x" + "ab" * 31,
            "ab" * 32 + "a",
            "0x" + "gg" * 32,
            "root",
        ]
        for value in invalid:
            with self.subTest(value=value), self.assertRaises(ValueError):
                verifier.normalize_root(value)

    def test_fetch_stateroot_rejects_invalid_root(self):
        client = RootClient({"index": 7, "roothash": "not-a-root"})
        with self.assertRaisesRegex(RuntimeError, "invalid root"):
            verifier.fetch_stateroot(client, 7, retries=1)

    def test_fetch_stateroot_requires_exact_integer_index(self):
        invalid_indexes = [None, True, 7.0, "7", 8]
        for index in invalid_indexes:
            with self.subTest(index=index):
                client = RootClient({"index": index, "rootHash": ROOT_A})
                with self.assertRaisesRegex(RuntimeError, "index"):
                    verifier.fetch_stateroot(client, 7, retries=1)

        client = RootClient({"index": 7, "rootHash": ROOT_A})
        row = verifier.fetch_stateroot(client, 7, retries=1)
        self.assertEqual(row["height"], 7)
        self.assertEqual(row["roothash"], ROOT_A)


class CheckpointTests(unittest.TestCase):
    def make_checkpoint(self, path, local=LOCAL, reference=REFERENCE):
        checkpoint = verifier.Checkpoint(path, local, reference)
        checkpoint.add(3, ROOT_A)
        return checkpoint

    def test_checkpoint_flushes_first_match_then_batches_and_preserves_previous_file(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(verifier.time, "monotonic") as clock:
            clock.return_value = 10.0
            path = Path(tmp) / "resume.json"
            checkpoint = verifier.Checkpoint(path, LOCAL, REFERENCE)
            checkpoint.BATCH_SIZE = 2
            checkpoint.add(0, ROOT_A, batch=True)
            self.assertEqual(json.loads(path.read_bytes())["count"], 1)
            checkpoint.add(1, ROOT_A, batch=True)
            self.assertEqual(json.loads(path.read_bytes())["count"], 1)
            checkpoint.add(2, ROOT_A, batch=True)
            self.assertEqual(json.loads(path.read_bytes())["count"], 3)
            clock.return_value += checkpoint.FLUSH_SECONDS
            checkpoint.add(3, ROOT_B, batch=True)
            original = path.read_bytes()
            self.assertEqual(json.loads(original)["count"], 4)
            with mock.patch.object(Path, "replace", side_effect=OSError("busy")):
                with self.assertRaises(OSError):
                    checkpoint.add(4, ROOT_A)
            self.assertEqual(path.read_bytes(), original)
            self.assertEqual(list(Path(tmp).iterdir()), [path])
            checkpoint.flush()
            self.assertEqual(verifier.Checkpoint(path, LOCAL, REFERENCE).heights[4], ROOT_A)

    def test_persists_local_and_restores_only_identical_binding(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "checkpoint.json"
            self.make_checkpoint(path)
            payload = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(payload["local"], LOCAL)
            self.assertEqual(payload["reference"], REFERENCE)

            restored = verifier.Checkpoint(path, LOCAL, REFERENCE)
            self.assertEqual(restored.heights, {3: ROOT_A})

            for kwargs in [
                {"local": "http://other:10332", "reference": REFERENCE},
                {"local": LOCAL, "reference": "http://other-reference"},
            ]:
                with self.subTest(**kwargs), contextlib.redirect_stderr(io.StringIO()):
                    isolated = verifier.Checkpoint(path, **kwargs)
                self.assertEqual(isolated.heights, {})

    def test_legacy_and_malformed_checkpoints_are_never_partially_trusted(self):
        valid_payload = {
            "local": LOCAL,
            "reference": REFERENCE,
            "heights": {"3": ROOT_A},
        }
        malformed_payloads = [
            {"reference": REFERENCE, "heights": {"3": ROOT_A}},
            [],
            {**valid_payload, "heights": []},
            {**valid_payload, "heights": {True: ROOT_A}},
            {**valid_payload, "heights": {"03": ROOT_A}},
            {**valid_payload, "heights": {"3": ROOT_A, "4": "bad"}},
            {**valid_payload, "heights": {"3": None}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "checkpoint.json"
            for payload in malformed_payloads:
                with self.subTest(payload=payload):
                    path.write_text(json.dumps(payload), encoding="utf-8")
                    stderr = io.StringIO()
                    with contextlib.redirect_stderr(stderr):
                        checkpoint = verifier.Checkpoint(path, LOCAL, REFERENCE)
                    self.assertEqual(checkpoint.heights, {})
                    self.assertIn("ignoring invalid checkpoint", stderr.getvalue())


class RunTests(unittest.TestCase):
    def make_args(self, tmp, *extra):
        parser = verifier.build_parser()
        return parser.parse_args(
            [
                "--local",
                LOCAL,
                "--reference",
                REFERENCE,
                "--start",
                "0",
                "--end",
                "2",
                "--parallel",
                "1",
                "--report",
                str(Path(tmp) / "report.json"),
                *extra,
            ]
        )

    def invoke(self, args):
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch.object(verifier, "PooledRpcClient", FakeClient):
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                rc = verifier.run(args)
        report = json.loads(Path(args.report).read_text(encoding="utf-8"))
        return rc, report, stdout.getvalue(), stderr.getvalue()

    def test_explicit_report_does_not_touch_the_default_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            blocked = Path(tmp) / "outputs"
            blocked.write_text("keep", encoding="utf-8")
            args = self.make_args(tmp, "--end", "0", "--report-dir", str(blocked))
            args.report = str(Path(tmp) / "actual" / "sample.json")
            result = {"height": 0, "status": "missing_reference", "error": "offline"}
            with mock.patch.object(verifier, "_verify_height", return_value=result):
                rc, report, _, _ = self.invoke(args)
            self.assertEqual(rc, 1)
            self.assertEqual(report["report_path"], args.report)
            self.assertFalse(report["passed"])
            self.assertEqual(blocked.read_text(encoding="utf-8"), "keep")

    def assert_invalid_plan(self, tmp, args):
        with (
            mock.patch.object(verifier, "PooledRpcClient", FakeClient),
            mock.patch.object(verifier, "_verify_height", return_value={
                "status": "match", "height": 0, "local": ROOT_A,
            }) as check,
            contextlib.redirect_stderr(io.StringIO()),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(verifier.run(args), 2)
        check.assert_not_called()
        self.assertFalse(any(Path(tmp).iterdir()))

    def test_invalid_verification_options_do_not_issue_rpc_or_write_a_report(self):
        for flags in [
            ("--start", "-1"),
            ("--start", "4294967296", "--end", "4294967296"),
            ("--parallel", "0"),
            ("--timeout", "nan"),
            ("--retries", "0"),
            ("--progress-every", "-1"),
        ]:
            with self.subTest(option=flags[0], value=flags[1]), tempfile.TemporaryDirectory() as tmp:
                self.assert_invalid_plan(tmp, self.make_args(tmp, *flags))

    def test_explicit_empty_references_never_fall_back_to_network_defaults(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp)
            args.reference = [" , "]
            self.assert_invalid_plan(tmp, args)
            self.assertEqual(verifier._parse_reference_urls(None), verifier.DEFAULT_REFERENCE_SEEDS)

    def test_local_endpoint_cannot_serve_as_its_own_reference(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assert_invalid_plan(tmp, self.make_args(tmp, "--reference", LOCAL + "/"))

    def test_loopback_aliases_cannot_act_as_an_independent_reference(self):
        with mock.patch("socket.getaddrinfo", side_effect=AssertionError("no DNS during planning")):
            for host in ("localhost", "LOCALHOST.", "[0:0:0:0:0:0:0:1]", "[::ffff:127.0.0.1]"):
                with self.subTest(host=host), tempfile.TemporaryDirectory() as tmp:
                    self.assert_invalid_plan(
                        tmp, self.make_args(tmp, "--reference", f"http://{host}:10332/")
                    )

    def test_self_check_preserves_distinct_routes_and_ports(self):
        match = {"height": 0, "status": "match", "local": ROOT_A}
        for reference in ("http://localhost:10333", LOCAL + "/rpc", LOCAL + "/?chain=2",
                          "https://localhost:10332/", "http://127.0.0.2:10332"):
            with self.subTest(reference=reference), tempfile.TemporaryDirectory() as tmp:
                args = self.make_args(tmp, "--end", "0")
                args.reference = [reference]
                with mock.patch.object(verifier, "_verify_height", return_value=match):
                    self.assertEqual(self.invoke(args)[0], 0)

    def test_checkpoint_reuses_equivalent_old_endpoint_spellings(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resume.json"
            verifier.Checkpoint(path, LOCAL + "/", "http://A:80,http://b:1234").add(0, ROOT_A)
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(path))
            args.reference = ["http://b:1234/", "http://a/"]
            with mock.patch.object(verifier, "_verify_height") as check:
                rc, report, _, _ = self.invoke(args)
            self.assertEqual((rc, report["resumed_from_checkpoint"]), (0, 1))
            check.assert_not_called()

    def test_checkpoint_keeps_route_query_and_host_identity(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resume.json"
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(path))
            args.reference = ["http://LOCALHOST:80?chain=first"]
            result = {"height": 0, "status": "match", "local": ROOT_A}
            with mock.patch.object(verifier, "_verify_height", return_value=result) as checked:
                self.assertEqual(self.invoke(args)[0], 0)
                args.reference = ["http://localhost/?chain=first"]
                self.assertEqual(self.invoke(args)[1]["resumed_from_checkpoint"], 1)
                checked.assert_called_once()
            self.assertNotIn("chain=first", path.read_text(encoding="utf-8"))
            for ref in ("http://localhost/?chain=second", "http://localhost/rpc?chain=first",
                        "http://localhost:81/?chain=first", "http://127.0.0.1/?chain=first"):
                with self.subTest(ref=ref):
                    args.reference = [ref]
                    unavailable = {"height": 0, "status": "missing_reference", "error": "offline"}
                    with mock.patch.object(verifier, "_verify_height", return_value=unavailable):
                        self.assertEqual(self.invoke(args)[0], 1)

    def test_legacy_query_checkpoint_remains_usable_with_original_arguments(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resume.json"
            ref = "http://seed:80?chain=private"
            label = verifier.endpoint_label(ref)
            verifier.Checkpoint(path, LOCAL + "/", label).add(0, ROOT_A)
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(path))
            args.reference = [ref]
            with mock.patch.object(verifier, "_verify_height") as check:
                self.assertEqual(self.invoke(args)[1]["resumed_from_checkpoint"], 1)
            check.assert_not_called()

    def test_checkpoint_read_error_cannot_replace_existing_progress(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resume.json"
            verifier.Checkpoint(path, LOCAL + "/", REFERENCE).add(0, ROOT_A)
            original = path.read_bytes()
            args = self.make_args(tmp, "--start", "1", "--end", "1", "--checkpoint", str(path))
            with (
                mock.patch.object(Path, "read_text", side_effect=OSError("temporarily unavailable")),
                mock.patch.object(verifier, "_verify_height", return_value={
                    "height": 1, "status": "match", "local": ROOT_A,
                }) as check,
                contextlib.redirect_stderr(io.StringIO()),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertNotEqual(verifier.run(args), 0)
            check.assert_not_called()
            self.assertEqual(path.read_bytes(), original)
            self.assertFalse(Path(args.report).exists())

    def test_two_processes_cannot_overwrite_each_others_checkpoint(self):
        # The second process runs between the first process's load and flush.
        # Both use synthetic RPC results. No timing assumptions or real sockets.
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resume.json"
            other = Path(tmp) / "other.json"
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(path))
            child = [
                sys.executable, "-I", "-B", "-c",
                "import runpy, sys\n"
                "v = runpy.run_path(sys.argv[1])['verifier']\n"
                "v._verify_height = lambda h, *_: dict(height=h, status='match', local=sys.argv[2])\n"
                "sys.exit(v.run(v.build_parser().parse_args(sys.argv[3:])))",
                str(Path(__file__).resolve()), ROOT_B,
                "--local", LOCAL, "--reference", REFERENCE, "--start", "1", "--end", "1",
                "--checkpoint", str(path), "--report", str(other),
            ]

            def while_busy(height, *_):
                competing = subprocess.run(child, capture_output=True, text=True, timeout=15)
                self.assertNotEqual(competing.returncode, 0)
                self.assertIn("lock", competing.stderr.lower())
                self.assertFalse(other.exists())
                return {"height": height, "status": "match", "local": ROOT_A}

            with mock.patch.object(verifier, "_verify_height", side_effect=while_busy):
                self.assertEqual(self.invoke(args)[0], 0)
            retry = subprocess.run(child, capture_output=True, text=True, timeout=15)
            self.assertEqual(retry.returncode, 0, retry.stderr)
            self.assertEqual(json.loads(path.read_bytes())["heights"], {"0": ROOT_A, "1": ROOT_B})

    def test_ambiguous_checkpoint_does_not_skip_an_unverified_height(self):
        with tempfile.TemporaryDirectory() as tmp:
            checkpoint = Path(tmp) / "resume.json"
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(checkpoint))
            labels = json.dumps({"local": verifier.canonical_rpc_url(LOCAL),
                                 "reference": REFERENCE})[:-1]
            bodies = [
                f'"heights":{{"0":"{ROOT_A}","\\u0030":"{ROOT_B}"}}',
                f'"heights":{{}},"heights":{{"0":"{ROOT_A}"}}',
                f'"count":2,"heights":{{"0":"{ROOT_A}"}}',
                f'"count":true,"heights":{{"0":"{ROOT_A}"}}',
            ]
            for i, body in enumerate(bodies):
                with self.subTest(case=i):
                    checkpoint.write_text(labels + "," + body + "}", encoding="utf-8")
                    result = {"height": 0, "status": "missing_local", "error": "offline"}
                    with mock.patch.object(verifier, "_verify_height", return_value=result) as check:
                        rc, report, _, _ = self.invoke(args)
                    self.assertEqual(rc, 1)
                    self.assertEqual(report["resumed_from_checkpoint"], 0)
                    check.assert_called_once()

    def test_report_and_checkpoint_cannot_replace_each_other(self):
        with tempfile.TemporaryDirectory() as tmp:
            original = Path(tmp) / "report.json"
            args = self.make_args(tmp, "--end", "0", "--checkpoint", str(original))
            verifier.Checkpoint(original, verifier.canonical_rpc_url(LOCAL), REFERENCE).add(0, ROOT_A)
            saved = original.read_bytes()
            with (
                mock.patch.object(verifier, "PooledRpcClient", FakeClient),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()),
            ):
                self.assertEqual(verifier.run(args), 2)
            self.assertEqual(original.read_bytes(), saved)

    def test_forced_mismatch_must_also_fail_when_reference_is_the_sentinel(self):
        client = RootClient({"index": 3, "roothash": verifier.SENTINEL_ROOT})
        row = verifier._verify_height(3, client, [client], retries=1, force_mismatch_at=3)
        self.assertEqual(row["status"], "mismatch")
        self.assertNotEqual(row["local"], row["reference"])
        self.assertTrue(row["injected"])

    def test_ambiguous_rpc_result_does_not_match_or_enter_a_checkpoint(self):
        client = verifier.PooledRpcClient(LOCAL)
        conn = mock.Mock()
        response = conn.getresponse.return_value
        response.status = 200
        raw = f'{{"index":0,"roothash":"{ROOT_B}","roothash":"{ROOT_A}"}}'
        response.read.return_value = ('{"jsonrpc":"2.0","id":1,"result":' + raw + '}').encode()
        local = RootClient({"index": 0, "roothash": ROOT_A})
        with mock.patch.object(client, "_connection", return_value=conn):
            row = verifier._verify_height(0, local, [client], retries=1, force_mismatch_at=None)
        self.assertEqual(row["status"], "missing_reference")

    def test_conflicting_rpc_root_aliases_are_not_silently_resolved(self):
        both = {"index": 0, "roothash": ROOT_A, "rootHash": ROOT_B}
        with self.assertRaises(RuntimeError):
            verifier.fetch_stateroot(RootClient(both), 0, retries=1)
        both["rootHash"] = ROOT_A.upper()
        self.assertEqual(verifier.fetch_stateroot(RootClient(both), 0, retries=1)["roothash"], ROOT_A)

    def test_interrupted_run_flushes_pending_matches_and_resumes_only_missing_heights(self):
        def verified(height, *_):
            return {"status": "match", "height": height, "local": ROOT_A}

        def interrupted(height, *_):
            if height == 2:
                raise KeyboardInterrupt
            return verified(height)

        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp, "--checkpoint", str(Path(tmp) / "cp.json"))
            with mock.patch.object(verifier, "_verify_height", side_effect=interrupted):
                with self.assertRaises(KeyboardInterrupt):
                    self.invoke(args)
            self.assertFalse(Path(args.report).exists())
            with mock.patch.object(verifier, "_verify_height", side_effect=verified) as checked:
                rc, report, _, _ = self.invoke(args)
            self.assertEqual((rc, report["resumed_from_checkpoint"]), (0, 2))
            checked.assert_called_once()
            self.assertEqual(checked.call_args.args[0], 2)

    def test_progress_covers_a_full_default_interval_and_resumed_work(self):
        def success(height, *_):
            return {"status": "match", "height": height, "local": ROOT_A}

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(
            verifier, "_verify_height", side_effect=success
        ):
            args = self.make_args(tmp, "--end", "498", "--checkpoint", str(Path(tmp) / "cp.json"))
            self.assertNotIn("progress ", self.invoke(args)[3])
            args.end = 998
            rc, report, _, log = self.invoke(args)
            self.assertEqual(rc, 0)
            self.assertEqual(report["resumed_from_checkpoint"], 499)
            self.assertEqual(report["processed_this_run"], 500)
            self.assertIn("progress 500/500 ", log)
            args.end = 1000
            args.progress_every = 1
            rc, report, _, log = self.invoke(args)
            self.assertIn("progress 1/2 ", log)
            self.assertIn("progress 2/2 ", log)
            self.assertNotIn("progress ", self.invoke(args)[3])

    def test_automatic_reports_survive_two_runs_with_the_same_timestamp(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp, "--end", "0", "--report-dir", tmp)
            args.report = None
            height = {"status": "match", "height": 0, "local": ROOT_A}
            miss = {"status": "missing_reference", "height": 0, "error": "offline"}
            fixed_time = verifier.datetime.now(verifier.timezone.utc)
            with (
                mock.patch.object(verifier, "datetime") as clock,
                mock.patch.object(verifier, "PooledRpcClient", FakeClient),
                mock.patch.object(verifier, "_verify_height", side_effect=[miss, height]),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()),
            ):
                clock.now.return_value = fixed_time
                self.assertEqual(verifier.run(args), 1)
                self.assertEqual(verifier.run(args), 0)
            reports = list(Path(tmp).glob("mainnet-full-verify-*.json"))
            self.assertEqual(len(reports), 2, "success overwrote failure in the same second")
            self.assertEqual({json.loads(p.read_bytes())["passed"] for p in reports}, {True, False})
            for path in reports:
                self.assertEqual(json.loads(path.read_bytes())["report_path"], str(path))

    def test_scheduling_window_does_not_consume_the_whole_range(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp, "--parallel", "3")
            heights = iter(range(1000))
            with (
                verifier.ThreadPoolExecutor(max_workers=args.parallel) as workers,
                mock.patch.object(verifier, "_verify_height", side_effect=lambda h, *_: h),
            ):
                rows = verifier._verification_rows(workers, heights, None, [], args)
                with contextlib.closing(rows):
                    self.assertLess(next(rows), 128)
                    self.assertLessEqual(next(heights), 128)

    def test_automatic_report_at_maximum_height_uses_its_selected_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp, "--start", "4294967295", "--end", "4294967295")
            args.report = None
            logs = Path(tmp) / "reports"
            args.report_dir = str(logs)
            result = {"status": "match", "height": 2**32 - 1, "local": ROOT_A}
            with (
                mock.patch.object(verifier, "PooledRpcClient", FakeClient),
                mock.patch.object(verifier, "_verify_height", return_value=result),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()),
            ):
                self.assertEqual(verifier.run(args), 0)
            report, = logs.glob("mainnet-full-verify-*.json")
            data = json.loads(report.read_bytes())
            self.assertEqual(data["claimable_contiguous"], {"start": args.start, "end": args.end})
            self.assertEqual(data["report_path"], str(report))

    def test_jsonrpc_envelope_must_identify_the_request_and_exactly_one_outcome(self):
        client = verifier.PooledRpcClient(LOCAL)
        conn = mock.Mock()
        response = conn.getresponse.return_value
        response.status = 200
        for fields in [
            {"id": 2}, {"id": True}, {"id": None}, {"jsonrpc": "1.0"}, {"error": {}},
        ]:
            with self.subTest(fields=fields), mock.patch.object(client, "_connection", return_value=conn):
                response.read.return_value = json.dumps({
                    "jsonrpc": "2.0", "id": 1, "result": 42, **fields,
                }).encode()
                with self.assertRaises(RuntimeError):
                    client.call("getblockcount", [], retries=1)

    def test_throttled_reference_retries_without_dropping_the_connection(self):
        client = verifier.PooledRpcClient(LOCAL)
        conn = mock.Mock()
        response = conn.getresponse.return_value
        response.status = 200
        response.read.side_effect = [
            b'{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"too many"}}',
            b'{"jsonrpc":"2.0","id":1,"result":42}',
        ]
        with (
            mock.patch.object(client, "_connection", return_value=conn),
            mock.patch.object(client, "_drop") as drop,
            mock.patch.object(verifier.time, "sleep") as delay,
        ):
            self.assertEqual(client.call("getblockcount", [], retries=2), 42)
        self.assertEqual(conn.request.call_count, 2)
        delay.assert_called_once()
        drop.assert_not_called()

    def test_rpc_request_preserves_endpoint_routing(self):
        client = verifier.PooledRpcClient("http://127.0.0.1:12345/rpc;v=2?net=private")
        conn = mock.Mock()
        response = conn.getresponse.return_value
        response.status = 200
        response.read.return_value = b'{"jsonrpc":"2.0","result":42,"id":1}'
        with mock.patch.object(client, "_connection", return_value=conn):
            self.assertEqual(client.call("getblockcount", [], retries=1), 42)
        self.assertEqual(conn.request.call_args.args[1], "/rpc;v=2?net=private")
        self.assertNotIn("net=private", client.url)
        self.assertNotEqual(client.url, verifier.endpoint_label("http://127.0.0.1:12345/rpc;v=2?net=test"))

    def test_fresh_first_missing_reference_fails_despite_later_matches(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp)

            def verify(height, *unused):
                if height == args.start:
                    return {
                        "height": height,
                        "status": "missing_reference",
                        "error": "reference unavailable",
                    }
                return {
                    "height": height,
                    "status": "match",
                    "local": ROOT_A,
                    "reference": ROOT_A,
                    "reference_source": REFERENCE,
                }

            with mock.patch.object(verifier, "_verify_height", side_effect=verify):
                rc, report, _, _ = self.invoke(args)

            self.assertEqual(rc, 1)
            self.assertFalse(report["passed"])
            self.assertEqual(report["matched"], 2)
            self.assertEqual(report["sample_count"], 3)
            self.assertIsNone(report["claimable_contiguous"])

    def test_resume_passes_only_when_every_sample_matched(self):
        for stride, end in [(1, 2), (2, 4)]:
            with self.subTest(stride=stride), tempfile.TemporaryDirectory() as tmp:
                checkpoint_path = Path(tmp) / "checkpoint.json"
                args = self.make_args(
                    tmp,
                    "--end",
                    str(end),
                    "--stride",
                    str(stride),
                    "--checkpoint",
                    str(checkpoint_path),
                )
                checkpoint = verifier.Checkpoint(
                    checkpoint_path, verifier.canonical_rpc_url(LOCAL), REFERENCE
                )
                for height in range(0, end + 1, stride):
                    checkpoint.add(height, ROOT_A)

                with mock.patch.object(verifier, "_verify_height") as verify:
                    rc, report, _, _ = self.invoke(args)
                verify.assert_not_called()
                self.assertEqual(rc, 0)
                self.assertTrue(report["passed"])
                self.assertEqual(report["matched"], report["sample_count"])
                self.assertEqual(
                    report["resumed_from_checkpoint"], report["sample_count"]
                )

    def test_resume_with_missing_sample_fails_in_contiguous_and_sampled_modes(self):
        for stride, end in [(1, 2), (2, 4)]:
            with self.subTest(stride=stride), tempfile.TemporaryDirectory() as tmp:
                checkpoint_path = Path(tmp) / "checkpoint.json"
                args = self.make_args(
                    tmp,
                    "--end",
                    str(end),
                    "--stride",
                    str(stride),
                    "--checkpoint",
                    str(checkpoint_path),
                )
                heights = list(range(0, end + 1, stride))
                checkpoint = verifier.Checkpoint(
                    checkpoint_path, verifier.canonical_rpc_url(LOCAL), REFERENCE
                )
                for height in heights[1:]:
                    checkpoint.add(height, ROOT_A)

                def verify(height, *unused):
                    return {
                        "height": height,
                        "status": "missing_reference",
                        "error": "reference unavailable",
                    }

                with mock.patch.object(verifier, "_verify_height", side_effect=verify):
                    rc, report, _, _ = self.invoke(args)
                self.assertEqual(rc, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["matched"], len(heights) - 1)
                self.assertEqual(report["sample_count"], len(heights))

    def test_forced_height_is_refetched_with_complete_checkpoint(self):
        with tempfile.TemporaryDirectory() as tmp:
            checkpoint_path = Path(tmp) / "checkpoint.json"
            args = self.make_args(
                tmp,
                "--checkpoint",
                str(checkpoint_path),
                "--force-mismatch-at",
                "1",
            )
            checkpoint = verifier.Checkpoint(
                checkpoint_path, verifier.canonical_rpc_url(LOCAL), REFERENCE
            )
            for height in range(3):
                checkpoint.add(height, ROOT_A)

            row = {
                "height": 1,
                "status": "mismatch",
                "local": verifier.SENTINEL_ROOT,
                "reference": ROOT_A,
                "reference_source": REFERENCE,
                "injected": True,
            }
            with mock.patch.object(
                verifier, "_verify_height", return_value=row
            ) as verify:
                rc, report, _, _ = self.invoke(args)

            verify.assert_called_once()
            self.assertEqual(verify.call_args.args[0], 1)
            self.assertEqual(verify.call_args.args[4], 1)
            self.assertEqual(rc, 1)
            self.assertFalse(report["passed"])
            self.assertEqual(report["resumed_from_checkpoint"], 2)
            self.assertEqual(report["matched"], 2)
            self.assertEqual(len(report["mismatches"]), 1)
            self.assertEqual(report["mismatches"][0]["height"], 1)
            self.assertTrue(report["mismatches"][0]["injected"])

    def test_force_mismatch_negative_control_still_fails(self):
        local = RootClient({"index": 7, "roothash": ROOT_A})
        reference = RootClient({"index": 7, "roothash": ROOT_A})
        reference.url = REFERENCE
        row = verifier._verify_height(
            7, local, [reference], retries=1, force_mismatch_at=7
        )
        self.assertEqual(row["status"], "mismatch")
        self.assertEqual(row["local"], verifier.SENTINEL_ROOT)
        self.assertEqual(row["reference"], ROOT_A)
        self.assertEqual(row["reference_source"], REFERENCE)
        self.assertTrue(row["injected"])

    def test_mismatch_report_includes_reference_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = self.make_args(tmp, "--end", "0")
            row = {
                "height": 0,
                "status": "mismatch",
                "local": verifier.SENTINEL_ROOT,
                "reference": ROOT_A,
                "reference_source": REFERENCE,
                "injected": True,
            }
            with mock.patch.object(verifier, "_verify_height", return_value=row):
                rc, report, _, stderr = self.invoke(args)
            self.assertEqual(rc, 1)
            self.assertEqual(
                report["mismatches"][0]["reference_source"], REFERENCE
            )
            self.assertIn(f"reference_source={REFERENCE}", stderr)
            self.assertTrue(report["mismatches"][0]["injected"])


if __name__ == "__main__":
    unittest.main()
