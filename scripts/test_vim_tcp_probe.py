"""vim_tcp_probe 的断言回归：正向文本必须通过，篡改后的文本必须被拒。"""
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import vim_tcp_probe as probe


def p0_text() -> str:
    return "\n".join([
        "/dev/console",
        "TTY=0",
        "/usr/bin/vim",
        "VIM - Vi IMproved 9.1 (2024 Jan 02, compiled Jul 19 2025 02:13:20)",
        "Included patches: 1-1566",
        "speed 115200 baud; rows 24; columns 80; line = 0;",
        "BEFORE=0",
        '  File: "edit.txt" [New]',
        "~",
        "VIM=0",
        "REOPEN=0",
        "ORIGINAL=0",
        "COPY=0",
        " 46 4f 43 4f 53 2d 56 49 4d 0a",
        "AFTER=0",
        "DONE",
        "FocOS init exit=0",
        "FOCOS_BOOT_OK",
    ]) + "\n"


def p1_text(inc_cmds=None, run11="RUN11=11", full_cmds=None, rebuild_cmds=None) -> str:
    inc = inc_cmds if inc_cmds is not None else list(probe.INC_CMDS)
    full = full_cmds if full_cmds is not None else list(probe.FULL_CMDS)
    rebuild = rebuild_cmds if rebuild_cmds is not None else list(probe.REBUILD_CMDS)
    return "\n".join([
        "BEFORE=0",
        *full,
        "FULL=0",
        "RUN9=9",
        "\"b.c\" 1L, 23B",
        "~",
        "VIMB=0",
        *inc,
        "INC=0",
        run11,
        "rm -f app a.o b.o",
        "CLEAN=0",
        "Makefile  a.c       b.c",
        *rebuild,
        "REBUILD=0",
        "RUN11B=11",
        "AFTER=0",
        "DONE",
        "FocOS init exit=0",
        "FOCOS_BOOT_OK",
    ]) + "\n"


class P0Checks(unittest.TestCase):
    def test_baseline_passes(self):
        self.assertEqual(probe.check_p0(p0_text()), [])

    def test_missing_after_snapshot_compare_fails(self):
        text = p0_text().replace("AFTER=0\n", "AFTER=1\n")
        self.assertTrue(any("AFTER=0" in m for m in probe.check_p0(text)))

    def test_missing_console_device_line_is_rejected(self):
        """tty 换成别的设备路径、退出码仍 0 时必须失败。"""
        text = p0_text().replace("/dev/console\n", "/dev/ttyS0\n")
        problems = probe.check_p0(text)
        self.assertTrue(any("/dev/console" in m for m in problems), problems)

    def test_console_line_must_precede_tty_status(self):
        text = p0_text().replace("/dev/console\n", "").replace(
            "TTY=0\n", "TTY=0\n/dev/console\n")
        self.assertTrue(any("顺序" in m for m in probe.check_p0(text)))


class LineMatch(unittest.TestCase):
    def test_matches_first_line_after_crlf_and_lf(self):
        pat = probe._line_re(b"RUN9=9")
        self.assertTrue(pat.search(b"RUN9=9\r\nnext"))
        self.assertTrue(pat.search(b"x\nRUN9=9\nnext"))
        self.assertTrue(pat.search(b"x\r\nRUN9=9\r\nnext"))
        self.assertTrue(pat.search(b"x\nRUN9=9"))          # 行尾是缓冲结尾

    def test_does_not_match_partial_line(self):
        pat = probe._line_re(b"RUN9=9")
        self.assertIsNone(pat.search(b"RUN9=90\r\n"))
        self.assertIsNone(pat.search(b"xRUN9=9\r\n"))

    def test_wrong_hex_fails(self):
        text = p0_text().replace(" 46 4f 43 4f 53 2d 56 49 4d 0a", " 46 4f 43 4f 53 2d 56 49 4d 0a 0a")
        self.assertTrue(any("十六进制" in m for m in probe.check_p0(text)))

    def test_substring_does_not_satisfy_exact_line(self):
        # `VIM=0` 不能被 `VIM=01` 这种行满足
        text = p0_text().replace("VIM=0\n", "VIM=01\n")
        self.assertTrue(any("VIM=0" in m for m in probe.check_p0(text)))


class P1Checks(unittest.TestCase):
    def test_baseline_passes(self):
        self.assertEqual(probe.check_p1(p1_text()), [])

    def test_run11_110_is_rejected(self):
        """架构师发现的误判：RUN11=110 曾被 `in` 子串匹配当成 11。"""
        problems = probe.check_p1(p1_text(run11="RUN11=110"))
        self.assertTrue(any("RUN11=11" in m for m in problems), problems)

    def test_missing_incremental_link_is_rejected(self):
        """删掉增量里的链接命令必须失败。"""
        problems = probe.check_p1(p1_text(inc_cmds=["cc -c b.c"]))
        self.assertTrue(any("增量构建" in m for m in problems), problems)

    def test_incremental_recompiling_a_c_is_rejected(self):
        problems = probe.check_p1(p1_text(inc_cmds=["cc -c a.c", "cc -c b.c", "cc -o app a.o b.o"]))
        self.assertTrue(any("增量构建" in m for m in problems), problems)

    def test_missing_link_everywhere_is_rejected(self):
        problems = probe.check_p1(p1_text(
            full_cmds=["cc -c a.c", "cc -c b.c"],
            inc_cmds=["cc -c b.c"],
            rebuild_cmds=["cc -c a.c", "cc -c b.c"],
        ))
        self.assertTrue(any("全量构建" in m for m in problems), problems)
        self.assertTrue(any("增量构建" in m for m in problems), problems)

    def test_swapped_run9_and_after_is_rejected(self):
        """架构师第 22 轮：交换 RUN9=9 与 AFTER=0 两行仍通过，这里要求按顺序。"""
        text = p1_text().replace("RUN9=9\n", "").replace("AFTER=0\n", "AFTER=0\nRUN9=9\n")
        problems = probe.check_p1(text)
        self.assertTrue(any("顺序" in m for m in problems), problems)

    def test_duplicate_ls_line_earlier_does_not_confuse_rebuild(self):
        """CLEAN=0 之前出现同名 ls 行时，重建段仍应按 CLEAN=0 之后的那个算。"""
        text = p1_text().replace("RUN9=9\n", "RUN9=9\nMakefile  a.c       b.c\n")
        self.assertEqual(probe.check_p1(text), [])

    def test_ls_line_must_be_between_clean_and_rebuild(self):
        # ls 行挪到 REBUILD=0 之后就说明 clean 后没核对产物，必须失败
        text = p1_text().replace("Makefile  a.c       b.c\n", "").replace(
            "RUN11B=11\n", "Makefile  a.c       b.c\nRUN11B=11\n")
        problems = probe.check_p1(text)
        self.assertTrue(any("ls" in m or "重建" in m for m in problems), problems)

    def test_clean_removing_wrong_file_is_rejected(self):
        text = p1_text().replace("rm -f app a.o b.o", "rm -f app a.o")
        self.assertTrue(any("clean" in m for m in probe.check_p1(text)))

    def test_leftover_artifacts_after_clean_is_rejected(self):
        text = p1_text().replace("Makefile  a.c       b.c", "Makefile  a.c       b.c       app")
        self.assertTrue(any("ls" in m for m in probe.check_p1(text)))


if __name__ == "__main__":
    unittest.main()
