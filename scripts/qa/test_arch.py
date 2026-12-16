"""Check package flags without running makepkg or touching a user configuration."""
import os
from pathlib import Path
import shutil
import subprocess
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


if __name__ == "__main__":
    unittest.main()
