"""验证调度差分串口结果的格式和退出证据。"""
import unittest

from sched_diff_smoke import linux_release, parse_cases


class SchedDiffSmokeTest(unittest.TestCase):
    def test_parse_preserves_order_and_accepts_crlf(self):
        self.assertEqual(
            list(parse_cases("booting\r\nCASE denied = -1\r\nCASE fifo = 2319\nSCHED_DIFF_DONE\n").items()),
            [("denied", -1), ("fifo", 2319)],
        )

    def test_reject_incomplete_or_ambiguous_output(self):
        for output in (
            "CASE test = 0\n",
            "CASE test = 0\nCASE test = 0\nSCHED_DIFF_DONE\n",
            "CASE test = 01\nSCHED_DIFF_DONE\n",
            "CASE test = -0\nSCHED_DIFF_DONE\n",
            "SCHED_DIFF_DONE\nCASE test = 0\n",
            "SCHED_DIFF_DONE\nSCHED_DIFF_DONE\n",
            "SCHED_DIFF_FAILED\nSCHED_DIFF_DONE\n",
        ):
            with self.subTest(output=output), self.assertRaises(ValueError):
                parse_cases(output)

    def test_linux_release_requires_successful_exit(self):
        trace = "CPU: 0 PID: 1 Comm: init Not tainted 6.18.63-0-lts #1\n"
        self.assertEqual(
            linux_release("Attempted to kill init! exitcode=0x00000000\n" + trace),
            "6.18.63-0-lts",
        )
        with self.assertRaisesRegex(ValueError, "successful Linux init exit"):
            linux_release("Attempted to kill init! exitcode=0x00006f00\n" + trace)
        with self.assertRaisesRegex(ValueError, "missing Linux kernel release"):
            linux_release("Attempted to kill init! exitcode=0x00000000\n")
