import unittest

from process_smoke import verify_libctest


class LibctestCoverage(unittest.TestCase):
    def test_requires_paired_distinct_cases_even_if_group_exits_zero(self):
        lines = [f"========== {action} entry-{kind}.exe test_{i} =========="
                 for kind, count in (("static", 107), ("dynamic", 110))
                 for i in range(count) for action in ("START", "END")]
        verify_libctest(lines)
        for bad in (lines[:-2], lines[:-1], lines[:2] + lines, lines[:1] + lines[2:]):
            with self.assertRaises(ValueError):
                verify_libctest(bad)
