"""Check package flags without running makepkg or touching a user configuration."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SEP = "\x1f"


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "needs Bash on Linux")
class BuildFlags(unittest.TestCase):
    def flags(self, **changes):
        env = dict(PATH=os.environ["PATH"], HOME="/test home", srcdir="/test source")
        env.update(changes)
        value = subprocess.check_output(
            ["bash", "--noprofile", "--norc", "-eu", "-c",
             'source packaging/arch/PKGBUILD.in\n'
             '_harbor_build_env\n'
             '[[ $CARGO_TARGET_DIR = "$srcdir/target" && $CARGO_NET_OFFLINE = true ]]\n'
             'printf %s "$CARGO_ENCODED_RUSTFLAGS"'],
            env=env, cwd=ROOT, text=True,
        )
        return value.split(SEP)

    def test_default_home_and_no_extra_arguments(self):
        self.assertEqual(self.flags(), ["--remap-path-prefix=/test source=/build",
                                        "--remap-path-prefix=/test home/.cargo=/cargo"])

    def test_makepkg_flags_and_custom_cache(self):
        self.assertEqual(self.flags(RUSTFLAGS=" -C   force-frame-pointers=yes ",
                                    CARGO_HOME="/cache with spaces"),
                         ["-C", "force-frame-pointers=yes",
                          "--remap-path-prefix=/test source=/build",
                          "--remap-path-prefix=/cache with spaces=/cargo"])

    def test_encoded_flags_have_priority_even_when_empty(self):
        base = self.flags()
        self.assertEqual(self.flags(RUSTFLAGS="-g", CARGO_ENCODED_RUSTFLAGS=""), base)
        self.assertEqual(self.flags(RUSTFLAGS="-g", CARGO_ENCODED_RUSTFLAGS="-C" + SEP + "opt-level=2"),
                         ["-C", "opt-level=2", *base])

    def run_phases(self, directory, **changes):
        src = Path(directory).resolve() / "source with spaces"
        (src / "sky-harbor").mkdir(parents=True)
        env = dict(PATH=os.environ["PATH"], HOME="/test home", srcdir=str(src),
                   CARGO_HOME="/offline cache", RUSTFLAGS="-C force-frame-pointers=yes")
        env.update(changes)
        # makepkg may call both functions in the same shell. Capture the flags
        # seen by Cargo, including the metadata pipeline, without invoking it.
        commands = r"""
source packaging/arch/PKGBUILD.in
cargo() {
    [[ $CARGO_TARGET_DIR = "$srcdir/target" && $CARGO_NET_OFFLINE = true ]]
    printf '%s\n' "$CARGO_ENCODED_RUSTFLAGS" > "$srcdir/$1.flags"
    if [[ $1 = metadata ]]; then return "${METADATA_STATUS:-0}"; fi
}
desktop-file-validate() { :; }
python3() { cat; }
before=$PWD
build
check
[[ $before = "$PWD" && ! -v CARGO_TARGET_DIR && ! -v CARGO_NET_OFFLINE ]]
printf '%s' "${CARGO_ENCODED_RUSTFLAGS-unset}"
"""
        return src, subprocess.run(
            ["bash", "--noprofile", "--norc", "-eu", "-c", commands],
            env=env, cwd=ROOT, text=True, capture_output=True,
        )

    def test_build_and_check_do_not_accumulate_or_leak_flags(self):
        for initial in (None, "", "-C" + SEP + "opt-level=2"):
            with self.subTest(initial=initial), tempfile.TemporaryDirectory() as directory:
                env = {} if initial is None else {"CARGO_ENCODED_RUSTFLAGS": initial}
                src, result = self.run_phases(directory, **env)
                first = (src / "build.flags").read_bytes()
                self.assertEqual(first, (src / "metadata.flags").read_bytes())
                self.assertEqual(first, (src / "test.flags").read_bytes())
                self.assertEqual(first.count(b"--remap-path-prefix="), 2)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "unset" if initial is None else initial)

    def test_failed_metadata_cannot_leave_a_successful_build(self):
        with tempfile.TemporaryDirectory() as directory:
            src, result = self.run_phases(directory, METADATA_STATUS="23")
            self.assertEqual(result.returncode, 23, result.stderr)
            self.assertFalse((src / "source-commit").exists())
            self.assertFalse((src / "test.flags").exists())


if __name__ == "__main__":
    unittest.main()
