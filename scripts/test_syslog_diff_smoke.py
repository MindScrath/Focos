"""差分证据必须包含唯一的用例结果和结束标记。"""
import unittest

from syslog_diff_smoke import differences, parse_cases


class SyslogDiffSmokeTest(unittest.TestCase):
    def test_parse_ignores_boot_noise_and_accepts_crlf(self):
        self.assertEqual(
            parse_cases("booting\r\nCASE denied = -1\r\nCASE allowed = 0\nSYSLOG_DIFF_DONE\n"),
            {"denied": -1, "allowed": 0},
        )

    def test_reject_incomplete_or_ambiguous_output(self):
        for output in (
            "CASE test = 0\n",
            "CASE test = 0\nCASE test = 0\nSYSLOG_DIFF_DONE\n",
            "CASE test = bad\nSYSLOG_DIFF_DONE\n",
            "SYSLOG_DIFF_DONE\nCASE test = 0\n",
            "SYSLOG_DIFF_DONE\nSYSLOG_DIFF_DONE\n",
            "SYSLOG_DIFF_FAILED\nSYSLOG_DIFF_DONE\n",
        ):
            with self.subTest(output=output), self.assertRaises(ValueError):
                parse_cases(output)

    def test_compare_missing_extra_and_changed_cases(self):
        expected = {"same": 1, "changed": -1, "missing": 16}
        self.assertEqual(differences(expected, dict(reversed(list(expected.items())))), {})
        self.assertEqual(
            differences(expected, {"same": 1, "changed": -22, "extra": 0}),
            {
                "changed": {"expected": -1, "actual": -22},
                "extra": {"expected": None, "actual": 0},
                "missing": {"expected": 16, "actual": None},
            },
        )
