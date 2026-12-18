import unittest

from unittest.mock import patch

from ltp_scan import classify, inventory, select_cases, verify


class ScanTests(unittest.TestCase):
    def test_helper_without_final_newline(self):
        self.assertEqual(classify("usage: helper===RC:1===", False), ("FAIL", 1))
        self.assertEqual(classify("===RC:0===", True), ("PASS", 0))

    def test_unknown_panic_stays_visible(self):
        self.assertEqual(classify("FOCOS_PANIC\nbad frame", True), ("PANIC", None))
        self.assertEqual(classify("FocOS init exit=138\nFOCOS_PANIC\nfailed: init failed",
                                  False), ("INIT_EXIT", None))
        self.assertEqual(classify("FocOS deadlock: no wake source\nFOCOS_PANIC\n"
                                  "cannot run /sbin/init: errno 35", False), ("DEADLOCK", None))

    def test_missing_exit(self):
        self.assertEqual(classify("", False), ("NO_RC", None))
        self.assertEqual(classify("", True), ("TIMEOUT", None))

    @patch("ltp_scan.subprocess.check_output")
    def test_directory_counts_for_glob_only(self, listing):
        listing.return_value = (b"/1/040755/0/0/.//\n/2/040755/0/0/datafiles//\n"
                                b"/3/100755/0/0/test1/99/\n")
        count, names = inventory("image", "musl")
        self.assertEqual((count, names), (2, {"test1"}))
        verify({"test1": {}}, names)
        with self.assertRaises(SystemExit):
            verify({"test2": {}}, names)

    def test_select_cases_matches_inventory_once_and_rejects_unsafe_names(self):
        names = {"getxattr01", "getxattr02", "other", "bad;name"}
        self.assertEqual(select_cases(names, ["getxattr*", "getxattr01"]),
                         ["getxattr01", "getxattr02"])
        for patterns in (["*"], ["other", "absent"]):
            with self.assertRaises(SystemExit):
                select_cases(names, patterns)
