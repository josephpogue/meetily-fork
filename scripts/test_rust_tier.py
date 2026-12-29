"""factory/rust.sh must run the Rust test programs with an empty HOME, never the caller's.

`cargo`, `rustc` and `brew` are stand-ins in a throwaway HOME; nothing is compiled and no real file is read.
The script runs from a copy in a throwaway repo, so it writes nothing into this checkout.
"""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "factory" / "rust.sh"
TRIPLE = "aarch64-apple-darwin"
# Cargo's own name for the program that launches test programs of this triple.
RUNNER = "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER"

# One stand-in serves every name; it appends each call's name, arguments and environment to the log.
# Like cargo, `cargo test` starts the test program through the runner when one is set, directly when not,
# and fails when the test program fails.
STAND_IN = """\
import json, os, subprocess, sys

tmp = "@TMP@"
name = os.path.basename(sys.argv[0])
args = sys.argv[1:]
call = {"name": name, "args": args, "env": dict(os.environ)}
if name == "test-program":
    home = os.environ.get("HOME", "")
    call["home_exists"] = os.path.isdir(home)
    call["home_files"] = os.listdir(home) if call["home_exists"] else None
with open(os.path.join(tmp, "calls.jsonl"), "a") as log:
    log.write(json.dumps(call) + "\\n")

if name == "rustc":
    print("rustc 1.0.0\\nhost: @TRIPLE@")
elif name == "brew":
    print(os.path.join(tmp, "openssl"))
elif name == "cargo" and args[:1] == ["test"]:
    runner = os.environ.get("@RUNNER@", "").split()
    sys.exit(subprocess.run(runner + [os.path.join(tmp, "test-program")]).returncode)
elif name == "test-program":
    sys.exit(int(open(os.path.join(tmp, "exit-code")).read()))
"""


def snapshot(root):
    """Every path under `root`, with the content of each file."""
    return {
        str(p.relative_to(root)): p.read_bytes() if p.is_file() else None
        for p in sorted(root.rglob("*"))
    }


class RustTier(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.tmp = Path(d.name).resolve()

        repo = self.tmp / "repo"
        (repo / "factory").mkdir(parents=True)
        self.script = repo / "factory" / "rust.sh"
        shutil.copy(SCRIPT, self.script)

        # The caller's HOME: a vault note, the stand-ins, and an already built llama-helper, so that
        # nothing the stand-ins do changes it.
        self.home = self.tmp / "caller-home"
        (self.home / "brain" / "vault").mkdir(parents=True)
        (self.home / "brain" / "vault" / "note.md").write_text("private note\n")
        built = self.home / ".cache" / "meetily-fork" / "test-target" / "debug"
        built.mkdir(parents=True)
        (built / "llama-helper").write_text("stand-in\n")
        bin_dir = self.home / ".cargo" / "bin"
        bin_dir.mkdir(parents=True)

        body = f"#!{sys.executable}\n" + STAND_IN
        for mark, value in (("@TMP@", str(self.tmp)), ("@TRIPLE@", TRIPLE), ("@RUNNER@", RUNNER)):
            body = body.replace(mark, value)
        for stub in (bin_dir / "cargo", bin_dir / "rustc", bin_dir / "brew", self.tmp / "test-program"):
            stub.write_text(body)
            stub.chmod(0o755)

    def run_tier(self, test_exit_code):
        (self.tmp / "exit-code").write_text(str(test_exit_code))
        env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
        return subprocess.run(
            ["/bin/bash", str(self.script)], env=env, capture_output=True, text=True, timeout=30
        )

    def program_call(self, result):
        """The one recorded start of the test program."""
        log = self.tmp / "calls.jsonl"
        calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
        started = [c for c in calls if c["name"] == "test-program"]
        self.assertEqual(len(started), 1, f"test program did not run once\n{result.stderr}")
        return started[0]

    def test_test_programs_start_with_an_empty_home_that_is_not_the_callers(self):
        result = self.run_tier(0)
        self.assertEqual(result.returncode, 0, result.stderr)
        call = self.program_call(result)
        home = call["env"].get("HOME", "")
        self.assertTrue(home, "test program got no HOME")
        self.assertNotEqual(Path(home).resolve(), self.home)
        self.assertTrue(call["home_exists"], f"HOME {home} did not exist")
        self.assertEqual(call["home_files"], [], f"HOME {home} was not empty")

    def test_failing_test_command_fails_the_script(self):
        # 101 is what cargo's test programs exit with when a test fails.
        result = self.run_tier(101)
        self.program_call(result)
        self.assertNotEqual(result.returncode, 0, "a failing test run passed")

    def assert_nothing_left(self, test_exit_code):
        before = snapshot(self.home)
        result = self.run_tier(test_exit_code)
        home = Path(self.program_call(result)["env"]["HOME"])
        self.assertNotEqual(home.resolve(), self.home, "tests ran in the caller's HOME")
        self.assertFalse(home.exists(), f"temporary HOME {home} was left behind")
        self.assertEqual(snapshot(self.home), before, "the caller's HOME changed")

    def test_passing_run_leaves_callers_home_unchanged_and_no_temporary_home(self):
        self.assert_nothing_left(0)

    def test_failing_run_leaves_callers_home_unchanged_and_no_temporary_home(self):
        self.assert_nothing_left(101)


if __name__ == "__main__":
    unittest.main()
