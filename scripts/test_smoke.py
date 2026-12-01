"""验证精简后的 smoke.py 标记、panic 与退出状态检查逻辑，以及 basic 包装命令的退出码传播。"""
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

import smoke


def load_basic_wrapper_cmd(suite: str) -> str:
    main_rs = (Path(__file__).resolve().parents[1] / "kernel" / "src" / "main.rs").read_text()
    match = re.search(
        r'fn basic_nonexec_wrapper_cmd\(suite: &str\) -> String \{\s*format!\(\s*"(.*?)"\s*\)\s*\}',
        main_rs,
        re.DOTALL,
    )
    if not match:
        raise AssertionError("basic_nonexec_wrapper_cmd not found in kernel/src/main.rs")
    raw = re.sub(r"\\\n[ \t]*", "", match.group(1))
    template = raw.replace('\\n', '\n').replace('\\"', '"')
    return template.replace("{suite}", suite)


class SmokeValidationTests(unittest.TestCase):
    def test_accepts_clean_boot_output(self):
        smoke.validate_result("FocOS: early S-mode boot\nFOCOS_BOOT_OK\n", 0)

    def test_rejects_nonzero_exit(self):
        with self.assertRaises(ValueError):
            smoke.validate_result("FOCOS_BOOT_OK\n", 1)

    def test_rejects_panic_output(self):
        with self.assertRaises(ValueError):
            smoke.validate_result("FOCOS_PANIC\nFOCOS_BOOT_OK\n", 0)

    def test_rejects_missing_or_duplicate_marker(self):
        with self.assertRaises(ValueError):
            smoke.validate_result("FocOS: early S-mode boot\n", 0)
        with self.assertRaises(ValueError):
            smoke.validate_result("FOCOS_BOOT_OK\nFOCOS_BOOT_OK\n", 0)


class BasicWrapperTests(unittest.TestCase):
    def _run_wrapper(self, create_basic: bool, run_all_exit: int = 0):
        cmd = load_basic_wrapper_cmd("musl")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            busybox = root / "busybox"
            busybox.write_text(
                "#!/bin/sh\n"
                "applet=$1; shift\n"
                "if [ \"$applet\" = echo ]; then printf '%s\\n' \"$*\"; exit 0; fi\n"
                "if [ \"$applet\" = sh ]; then exec /bin/sh \"$@\"; fi\n"
                "exit 127\n"
            )
            busybox.chmod(0o755)
            if create_basic:
                basic_dir = root / "basic"
                basic_dir.mkdir()
                (basic_dir / "run-all.sh").write_text(f"exit {run_all_exit}\n")
            return subprocess.run(
                ["/bin/sh", "-c", cmd],
                cwd=root,
                capture_output=True,
                text=True,
                check=False,
            )

    def test_propagates_inner_nonzero_exit(self):
        res = self._run_wrapper(create_basic=True, run_all_exit=7)
        self.assertEqual(res.returncode, 7)
        self.assertIn("#### OS COMP TEST GROUP START basic-musl ####", res.stdout)
        self.assertIn("#### OS COMP TEST GROUP END basic-musl ####", res.stdout)

    def test_propagates_missing_basic_dir(self):
        res = self._run_wrapper(create_basic=False)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("#### OS COMP TEST GROUP START basic-musl ####", res.stdout)
        self.assertIn("#### OS COMP TEST GROUP END basic-musl ####", res.stdout)

    def test_returns_zero_on_success(self):
        res = self._run_wrapper(create_basic=True, run_all_exit=0)
        self.assertEqual(res.returncode, 0)
        self.assertIn("#### OS COMP TEST GROUP START basic-musl ####", res.stdout)
        self.assertIn("#### OS COMP TEST GROUP END basic-musl ####", res.stdout)


if __name__ == "__main__":
    unittest.main()
