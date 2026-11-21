"""Exercise the tablet installer without downloading or reloading real units."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
TABLET_OPTIONS = "vnc headless size position align vnc-password-file".split()


class InstallTablet(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="gliff-tablet-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.home = self.root / "home"
        self.config = self.root / "config & 50% $tablet"
        self.data = self.root / "data & 50% $tablet" / "gliff-tablet"
        self.stock = self.root / "stock" / "gliff-server"
        self.later = self.root / "later bin" / "gliff-server"
        self.local = self.home / ".local/bin/gliff-server"
        self.tools = self.root / "system tools"
        self.tools.mkdir()
        for utility in ("dirname", "grep", "install", "mkdir", "python3"):
            path = shutil.which(utility)
            if path is None:
                self.fail(f"{utility} is needed to run this test")
            (self.tools / utility).symlink_to(path)
        self.write_program(self.tools / "systemctl", 'test "$*" = "--user daemon-reload"')
        self.server(self.stock, ["vnc"])
        (self.data / "novnc/include").mkdir(parents=True)
        (self.data / "novnc/include/rfb.js").touch()
        self.write_program(
            self.data / "venv/bin/python",
            'test "$*" = "-m pip install --quiet --disable-pip-version-check websockify==0.13.0"',
        )
        self.installer = ROOT / "bin/install-tablet"
        self.units = self.config / "systemd/user"
        self.env = os.environ.copy()
        self.env.pop("GLIFF_SERVER", None)
        self.env.update(
            HOME=str(self.home),
            XDG_CONFIG_HOME=str(self.config),
            XDG_DATA_HOME=str(self.data.parent),
            DBUS_SESSION_BUS_ADDRESS=f"unix:path={self.root / 'no-bus'}",
            PATH=os.pathsep.join(map(str, (self.tools, self.stock.parent, self.later.parent))),
        )

    @staticmethod
    def write_program(path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
        path.chmod(0o755)

    def server(self, path, options=TABLET_OPTIONS):
        flags = " ".join(f"'  --{option}'" for option in options)
        self.write_program(path, f"""test "$1" = --help && printf '%s\\n' {flags}""")

    def run_installer(self):
        return subprocess.run(
            [self.installer],
            env=self.env, cwd=self.root, text=True, capture_output=True, timeout=30,
        )

    def assert_selects(self, server):
        run = self.run_installer()
        self.assertEqual(run.returncode, 0, run.stderr)
        unit = (self.units / "gliff-tablet-vnc.service").read_text(encoding="utf-8")
        executable = str(server).replace("%", "%%")
        self.assertIn(f'ExecStart="{executable}" --vnc', unit)
        config = str(self.config / "gliff").replace("%", "%%")
        self.assertIn(f"EnvironmentFile=-{config}/tablet.env\n", unit)
        password_file = config.replace("$", "$$") + "/vnc-password"
        self.assertIn(f'--vnc-password-file "{password_file}"\n', unit)
        web = (self.units / "gliff-tablet-web.service").read_text(encoding="utf-8")
        data = str(self.data).replace("%", "%%")
        self.assertIn(f'Environment="GLIFF_CONFIG_DIR={config}"\n', web)
        bridge = data.replace("$", "$$") + "/tablet-web.py"
        self.assertIn(f'ExecStart="{data}/venv/bin/python" "{bridge}"\n', web)

    def test_local_server_wins_even_outside_path(self):
        self.server(self.local)
        self.server(self.later)
        self.assert_selects(self.local)

    def test_path_skips_incompatible_first_server(self):
        self.server(self.later)
        self.assert_selects(self.later)

    def test_explicit_relative_path_overrides_local_server(self):
        self.server(self.local)
        self.server(self.later)
        self.env["GLIFF_SERVER"] = str(self.later.relative_to(self.root))
        self.assert_selects(self.later)

    def test_explicit_incompatible_server_fails_before_writing_units(self):
        self.server(self.local)
        self.env["GLIFF_SERVER"] = str(self.stock)
        run = self.run_installer()
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("GLIFF_SERVER must name an executable", run.stderr)
        self.assertFalse(self.units.exists())

    def test_checkout_build_is_copied_for_the_service(self):
        checkout = self.root / "checkout"
        (checkout / "bin").mkdir(parents=True)
        shutil.copy2(self.installer, checkout / "bin/install-tablet")
        shutil.copytree(ROOT / "tablet", checkout / "tablet")
        self.installer = checkout / "bin/install-tablet"
        server = checkout / "target/release/gliff-server"
        self.server(server)
        installed = self.data / "gliff-server"
        self.assert_selects(installed)
        self.assertEqual(installed.read_bytes(), server.read_bytes())

    def test_units_pass_systemd_verification(self):
        analyze = shutil.which("systemd-analyze")
        if analyze is None:
            self.skipTest("systemd-analyze is needed to verify the generated units")
        self.server(self.local)
        self.assert_selects(self.local)
        runtime = self.root / "run"
        runtime.mkdir(mode=0o700)
        run = subprocess.run(
            [analyze, "--user", "verify", *sorted(self.units.glob("*.service"))],
            env={**self.env, "XDG_RUNTIME_DIR": str(runtime)},
            text=True, capture_output=True, timeout=30,
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stderr, "")


if __name__ == "__main__":
    unittest.main()
