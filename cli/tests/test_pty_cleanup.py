"""Run with python3 -m unittest discover -s cli/tests -p test_pty_cleanup.py."""
import signal
import unittest
from unittest.mock import Mock, call, patch

import pty_cleanup


class PtyCleanupTests(unittest.TestCase):
    def setUp(self):
        self.os = Mock(WNOHANG=1)
        self.clock = Mock()
        self.clock.monotonic.return_value = 10.0
        for attr, fake in (("os", self.os), ("time", self.clock)):
            scoped = patch.object(pty_cleanup, attr, fake)
            scoped.start()
            self.addCleanup(scoped.stop)

    def test_closes_before_signaling_and_reaps_without_blocking(self):
        self.os.waitpid.side_effect = [(0, 0), (42, 0)]
        self.clock.monotonic.side_effect = [10.0, 10.0]
        pty_cleanup.close_pty_child(42, 7)
        self.assertEqual(self.os.mock_calls, [
            call.close(7),
            call.kill(42, signal.SIGKILL),
            call.waitpid(42, self.os.WNOHANG),
            call.waitpid(42, self.os.WNOHANG),
        ])
        self.clock.sleep.assert_called_once_with(pty_cleanup.REAP_POLL_INTERVAL)

    def test_reaps_a_child_that_already_exited(self):
        self.os.kill.side_effect = ProcessLookupError
        self.os.waitpid.return_value = (42, 0)
        pty_cleanup.close_pty_child(42, 7)
        self.os.waitpid.assert_called_once_with(42, self.os.WNOHANG)
        self.clock.sleep.assert_not_called()

    def test_stalled_reap_is_bounded_and_fails(self):
        self.os.waitpid.return_value = (0, 0)
        deadline = 10.0 + pty_cleanup.REAP_TIMEOUT
        self.clock.monotonic.side_effect = [10.0, deadline - 0.001, deadline]
        with self.assertRaisesRegex(TimeoutError, "PTY child 42 was not reaped"):
            pty_cleanup.close_pty_child(42, 7)
        self.assertEqual(self.os.waitpid.call_args_list, [call(42, self.os.WNOHANG)] * 2)
        self.clock.sleep.assert_called_once()
        self.assertAlmostEqual(self.clock.sleep.call_args.args[0], 0.001)

    def test_close_error_is_preserved_and_child_is_reaped(self):
        self.os.close.side_effect = OSError("close failed")
        self.os.waitpid.return_value = (42, 0)
        with self.assertRaisesRegex(OSError, "close failed"):
            pty_cleanup.close_pty_child(42, 7)
        self.os.waitpid.assert_called_once_with(42, self.os.WNOHANG)

    def test_never_signals_a_pid_group(self):
        for pid in (0, -1):
            with self.assertRaises(ValueError):
                pty_cleanup.close_pty_child(pid, 7)
        self.assertEqual(self.os.mock_calls, [])


if __name__ == "__main__":
    unittest.main()
