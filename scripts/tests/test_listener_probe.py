"""Test local probes shared by the node process checks."""

import socket
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from test_admin_console import closed
    from test_node_system import System


class ListenerProbeTests(unittest.TestCase):
    def test_system_launch_uses_the_selected_profile_once(self):
        with tempfile.TemporaryDirectory() as folder:
            system = System(Path("neo-node"), Path(folder))
            system.agent_args = ["--agent", "--agent-port", str(system.agent)]
            original = system.cmd.copy()
            for services, options, expected in (
                (True, {}, "node.toml"),
                (True, {"profile": "busy-health.toml"}, "busy-health.toml"),
                (False, {}, "node.toml"),
            ):
                args = system.launch_args(services, **options)
                self.assertEqual(args.count("--config"), 1)
                self.assertEqual(args[args.index("--config") + 1], expected)
                self.assertEqual(args.count("--agent-port"), 1)
                self.assertEqual("--web" in args, services)
                self.assertEqual("--explorer" in args, services)
                self.assertEqual(system.cmd, original)

    def test_tcp_self_connect_is_not_a_listener(self):
        # Force the client's ephemeral port to match a released destination
        # port. Both Linux and Windows can complete this connection locally.
        with socket.socket() as client:
            client.bind(("127.0.0.1", 0))
            port = client.getsockname()[1]
            with patch("test_admin_console.socket.socket", return_value=client):
                self.assertTrue(closed(port))

    def test_real_listener_remains_visible(self):
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen(1)
            self.assertFalse(closed(server.getsockname()[1]))


if __name__ == "__main__":
    unittest.main()
