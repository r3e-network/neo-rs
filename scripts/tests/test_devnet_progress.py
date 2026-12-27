"""Exercise the four-seat explorer check without starting a network."""

import json
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from test_devnet_explorer import BelowQuorumProgress, network_until


def snapshot(tick, *, height=12, view=0, commits=2, request=False):
    nodes = []
    for member in range(1, 5):
        running = member > 2
        progress = {
            "height": height, "view": view, "quorum": 3, "preparations": 3,
            "commits": commits, "height_commits": commits, "block_assembled": False,
            "requested_view": view + 1 if request and member == 3 else None,
            "change_view_votes": int(request),
        }
        nodes.append({
            "id": member, "running": running, "height": height - 1 if running else None,
            "sample_status": "fresh" if running else "unavailable",
            "consensus": progress if running else None,
        })
    return {
        "nodes": nodes, "running": 2, "ready": False, "busy": False, "stale": False,
        "updated_at_unix": 1000 + tick, "revision": 27, "block_time_ms": 1800,
        "consistent": True,
    }


class NetworkWaitTests(unittest.TestCase):
    def timeout_samples(self, frames):
        process = unittest.mock.Mock()
        process.poll.return_value = None
        ticks = [*range(len(frames) + 1), 121]
        with patch("test_devnet_explorer.time.monotonic", side_effect=ticks), \
                patch("test_devnet_explorer.time.sleep"):
            with self.assertRaises(TimeoutError) as raised:
                network_until(process, "waiting for quorum", iter(frames).__next__, lambda _: None)
        label, payload = str(raised.exception).split(" | recent network samples ", 1)
        self.assertEqual(label, "waiting for quorum")
        self.assertNotIn("unrelated", payload)
        return json.loads(payload)

    def test_timeout_reports_recent_per_seat_progress_only(self):
        frames = [snapshot(tick, height=tick + 2, request=True) for tick in range(6)]
        for data in frames:
            data["token"] = "unrelated admin value"
            data["nodes"][3].update(peers=3, public_key="unrelated member value")
            data["nodes"][2]["consensus"].update(debug="unrelated vote value")
            data["nodes"][2]["peers"] = "unrelated type"
        reports = self.timeout_samples(frames)
        self.assertEqual([p["updated_at_unix"] for p in reports], [1002, 1003, 1004, 1005])
        self.assertEqual(reports[-1]["nodes"][2]["consensus"]["requested_view"], 1)
        self.assertEqual(reports[-1]["nodes"][3]["peers"], 3)
        self.assertNotIn("consensus", reports[-1]["nodes"][0])

    def test_timeout_distinguishes_lag_and_stopped_consensus_from_stale_samples(self):
        data = snapshot(0)
        data["nodes"][2].update(healthy=False, dbft_running=True, header_lag=2,
                                time_ms=999000, consensus=None)
        data["nodes"][3].update(healthy=False, dbft_running=False, header_lag=0, consensus=None)
        states = ["stale", "draining", "shutting_down", "fatal_error"]
        unavailable = snapshot(1)
        for node, state in zip(unavailable["nodes"], states):
            node.update(sample_status=state, consensus=None)
        current, later = self.timeout_samples([data, unavailable])
        self.assertEqual([n["sample_status"] for n in later["nodes"]], states)
        self.assertEqual(current["nodes"][0]["sample_status"], "unavailable")
        lagging, stopped = current["nodes"][2:]
        self.assertEqual(lagging["sample_status"], "fresh")
        self.assertIs(lagging["healthy"], False)
        self.assertIs(lagging["dbft_running"], True)
        self.assertEqual(lagging["header_lag"], 2)
        self.assertEqual(lagging["time_ms"], 999000)
        self.assertIs(stopped["dbft_running"], False)
        self.assertEqual(stopped["header_lag"], 0)

    def test_timeout_excludes_unrecognized_states_and_mistyped_numbers_or_flags(self):
        data = snapshot(0)
        data.update(ready=1, running=True, height=-1)
        node = data["nodes"][2]
        node.update(sample_status="unrelated state", healthy=0, dbft_running=1,
                    header_lag=1.0, time_ms=2**64, peers=False)
        node["consensus"].update(view=True, block_assembled=0)
        data["nodes"][3]["consensus"] = "unrelated text"
        report, = self.timeout_samples([data])
        self.assertTrue({"ready", "running", "height"}.isdisjoint(report))
        self.assertNotIn("consensus", report["nodes"][3])
        member = report["nodes"][2]
        self.assertTrue({"sample_status", "healthy", "dbft_running", "header_lag",
                         "time_ms", "peers"}.isdisjoint(member))
        self.assertTrue({"view", "block_assembled"}.isdisjoint(member["consensus"]))

    def test_success_returns_original_result_and_assertions_still_fail(self):
        process = unittest.mock.Mock()
        process.poll.return_value = None
        data = snapshot(0)
        self.assertIs(network_until(process, "sample", lambda: data, lambda s: s), data)
        with self.assertRaisesRegex(AssertionError, "unexpected"):
            network_until(process, "sample", lambda: data, lambda _: self.fail("unexpected"))


class BelowQuorumTests(unittest.TestCase):
    def test_change_request_is_local_and_matches_the_round(self):
        progress = BelowQuorumProgress()
        data = snapshot(0, commits=0, request=True)
        # Only one member has requested a view change. Do not sum observers.
        self.assertEqual(progress.observe(data, 0), "change-view request")
        data["nodes"][3]["consensus"]["view"] = 1
        self.assertIsNone(progress.observe(data, 1))
        data = snapshot(2, commits=0)
        data["nodes"][3]["consensus"]["change_view_votes"] = 1
        self.assertIsNone(progress.observe(data, 2))

    def test_committed_members_can_wait_for_recovery_without_changing_view(self):
        progress = BelowQuorumProgress()
        for tick in range(6):
            self.assertIsNone(progress.observe(snapshot(tick), tick))
        self.assertEqual(progress.observe(snapshot(6), 6), "pending commits")

    def test_one_frame_or_one_observer_never_proves_pending_commits(self):
        progress = BelowQuorumProgress()
        for tick in range(12):
            self.assertIsNone(progress.observe(snapshot(0), tick))
        for tick in range(12, 22):
            data = snapshot(tick, commits=0)
            data["nodes"][2]["consensus"].update(commits=1, height_commits=1)
            self.assertIsNone(progress.observe(data, tick))

    def test_wall_clock_or_long_sampling_gap_cannot_shortcut_the_wait(self):
        progress = BelowQuorumProgress()
        for tick in range(8):
            self.assertIsNone(progress.observe(snapshot(tick), tick / 10))
        # Both clocks now exceed the original deadline, but the supervisor
        # skipped more than one round sample lifetime. Start a fresh window.
        for tick in range(15, 21):
            self.assertIsNone(progress.observe(snapshot(tick), tick))
        self.assertEqual(progress.observe(snapshot(21), 21), "pending commits")

    def test_cannot_combine_samples_across_height_view_or_process_generation(self):
        for change in ("height", "view", "revision"):
            with self.subTest(change=change):
                progress = BelowQuorumProgress()
                for tick in range(11):
                    data = snapshot(
                        tick,
                        height=13 if tick >= 5 and change == "height" else 12,
                        view=1 if tick >= 5 and change == "view" else 0,
                    )
                    if tick >= 5 and change == "revision":
                        data["revision"] += 1
                    self.assertIsNone(progress.observe(data, tick))
                data["updated_at_unix"] += 1
                self.assertEqual(progress.observe(data, 11), "pending commits")

    def test_gap_resets_the_window_and_cannot_satisfy_a_view_request(self):
        for gap in ("stale", "busy", "member_stale", "absent", "no_sample", "assembled", "complete"):
            with self.subTest(gap=gap):
                progress = BelowQuorumProgress()
                for tick in range(11):
                    data = snapshot(tick, request=tick == 5)
                    if tick == 5:
                        other = data["nodes"][3]
                        if gap in ("stale", "busy"):
                            data[gap] = True
                        elif gap == "member_stale":
                            other["sample_status"] = "stale"
                        elif gap == "absent":
                            data["nodes"].pop()
                        elif gap == "no_sample":
                            other["consensus"] = None
                        elif gap == "assembled":
                            other["consensus"]["block_assembled"] = True
                        else:
                            other["consensus"].update(commits=3, height_commits=3)
                    self.assertIsNone(progress.observe(data, tick))

    def test_invalid_votes_and_stopped_seat_progress_remain_failures(self):
        for change in ({"change_view_votes": 0}, {"requested_view": 0}, {"commits": 5}):
            with self.subTest(change=change):
                data = snapshot(0, request=True)
                data["nodes"][2]["consensus"].update(change)
                with self.assertRaises(AssertionError):
                    BelowQuorumProgress().observe(data, 0)
        data = snapshot(0)
        data["nodes"][0]["consensus"] = data["nodes"][2]["consensus"]
        with self.assertRaises(AssertionError):
            BelowQuorumProgress().observe(data, 0)


if __name__ == "__main__":
    unittest.main()
