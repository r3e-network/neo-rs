"""Exercise the MainNet example's fresh-install path without touching a host service."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[2] / "deployment/mainnet/scripts/install.sh"
if os.name == "nt":
    # Use Git Bash explicitly, never the Windows launcher for WSL.
    git = shutil.which("git")
    candidate = Path(git).parents[1] / "bin/bash.exe" if git else None
    BASH = str(candidate) if candidate and candidate.is_file() else None
else:
    BASH = shutil.which("bash")

# The script runs in a throwaway directory. No system commands are on PATH.
# Only fixture file operations use the shell's default utility search path.
FIXTURE = r"""
[[ $PWD = */"$FIXTURE_NAME" && -f ./fixture.sh && -d ./units ]] || exit 88
PATH="$PWD/no-programs"
record() { printf '%s\n' "$*" >> changes; }
id() {
    [[ $ACCOUNT != absent ]] || return 1
    case "$1" in
        -u) if [[ $ACCOUNT = root ]]; then echo 0; else echo 1100; fi ;;
        -G) if [[ $ACCOUNT = mismatch ]]; then echo 1100; else echo '1100 1200'; fi ;;
    esac
}
getent() {
    [[ $1 = group && $2 = neo ]] || return 1
    case $GROUP in
        present) echo 'neo:x:1200:' ;;
        root) echo 'neo:x:0:' ;;
        absent) return 2 ;;
        *) return 1 ;;
    esac
}
useradd() { record useradd "$@"; ACCOUNT=present; GROUP=present; }
systemctl() {
    if [[ $1 = show ]]; then
        case $UNIT_STATE in
            installed-late) printf 'custom' > "$UNIT_FILE"; echo not-found ;;
            missing) echo not-found; return 4 ;;
            unavailable) return 1 ;;
            *) echo "$UNIT_STATE" ;;
        esac
        return 0
    fi
    record systemctl "$@"
}
ufw() { record ufw "$@"; }
firewall-cmd() { record firewalld "$@"; }
find() { command -p find "$@"; }
cat() { command -p cat "$@"; }
mkdir() { record mkdir "$@"; command -p mkdir "$@"; }
cp() { record cp "$@"; command -p cp "$@"; }
chmod() { record chmod "$@"; if [[ $FIXTURE_OS = posix ]]; then command -p chmod "$@"; fi; }
chown() { record chown "$@"; }
install() {
    record install "$@"
    # Git Bash on NTFS cannot set 0750/0640. Verify the requested modes
    # from the command record, and also check the actual modes on POSIX.
    local args=()
    while (( $# )); do
        case $1 in
            -o|-g) shift 2 ;;
            *) args+=("$1"); shift ;;
        esac
    done
    if [[ $FIXTURE_OS = posix ]]; then
        command -p install "${args[@]}"
    elif [[ ${args[0]} = -d ]]; then
        command -p mkdir -p "${args[@]:3}"
    else
        command -p cp "${args[@]:2}"
    fi
}
"""


@unittest.skipUnless(BASH, "Bash required")
class MainnetInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="neo-install-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        # Git Bash maps TEMP to /tmp. Keep it separate from the test's cwd.
        self.scratch = self.root / "scratch"
        self.scratch.mkdir()
        self.dest = self.root / "installed"
        self.unit = self.root / "units/neo-node.service"
        self.unit.parent.mkdir()
        self.binary = self.root / "bin/neo-node"
        self.binary.parent.mkdir()
        self.binary.write_bytes(b"""#!/bin/bash
case "$*" in
    --version) echo 'neo-node 1.3.0' ;;
    'init --role full --output '*) printf 'generated' > "$5" ;;
    *) exit 1 ;;
esac
""")
        self.binary.chmod(0o755)
        (self.root / "config").mkdir()
        (self.root / "config/config.toml").write_bytes(b"private fixture")

    def launch(self, *, success=False, account="absent", group="absent", state="not-found"):
        source = INSTALLER.read_text(encoding="utf-8")
        self.assertTrue(source.rstrip().endswith('main "$@"'))
        source = source.rsplit('main "$@"', 1)[0]
        source = source.replace("/opt/neo-node", "$PWD/installed")
        source = source.replace("/etc/systemd/system", "$PWD/units")
        source = source.replace("../../config/config.example.toml", "$PWD/example.toml")
        self.assertNotIn("/opt/", source)
        self.assertNotIn("/etc/", source)
        main = "\ncheck_root() { :; }\ncheck_system_requirements() { :; }\nmain\n"
        (self.root / "fixture.sh").write_bytes((FIXTURE + source + main).encode())
        env = {k: os.environ[k] for k in ("SYSTEMROOT", "WINDIR") if k in os.environ}
        env.update(HOME=str(self.root), TMP=str(self.scratch), TEMP=str(self.scratch),
                   ACCOUNT=account, GROUP=group, UNIT_STATE=state,
                   FIXTURE_OS=os.name, FIXTURE_NAME=self.root.name)
        result = subprocess.run(
            [BASH, "--noprofile", "--norc", "fixture.sh"],
            cwd=self.root, env=env, encoding="utf-8", capture_output=True, timeout=45,
        )
        self.assertNotEqual(result.returncode, 88, "Bash did not enter the isolated test directory")
        self.assertEqual(result.returncode == 0, success, (result.stdout, result.stderr))
        log = self.root / "changes"
        if not success and state != "installed-late":
            self.assertFalse(log.exists(), log.read_text("utf-8") if log.exists() else "")
            return result.stdout + result.stderr
        return log.read_text("utf-8")

    def test_missing_binary_creates_nothing(self):
        self.binary.unlink()
        self.assertIn("neo-node", self.launch())
        self.assertFalse(self.dest.exists())

    def test_broken_binary_creates_nothing(self):
        self.binary.write_bytes(b"#!/bin/bash\nexit 78\n")
        self.assertIn("neo-node", self.launch())

    @unittest.skipUnless(os.name == "posix", "POSIX symlink and executable bits required")
    def test_non_executable_and_linked_root_are_rejected(self):
        self.binary.chmod(0o600)
        self.assertIn("executable", self.launch())
        self.binary.chmod(0o755)
        target = self.root / "other"
        target.mkdir()
        self.dest.symlink_to(target, target_is_directory=True)
        self.assertIn("UPGRADE_GUIDE", self.launch())
        self.assertEqual(list(target.iterdir()), [])

    def test_empty_input_does_not_fall_back_to_example(self):
        (self.root / "config/config.toml").write_bytes(b"")
        (self.root / "example.toml").write_bytes(b"example")
        self.assertIn("config.toml", self.launch())

    def test_installed_profile_and_hidden_data_are_untouched(self):
        self.dest.mkdir()
        for name in (".existing", "config/config.toml", "data/mainnet/mdbx.dat"):
            with self.subTest(path=name):
                path = self.dest / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"keep")
                self.assertIn("UPGRADE_GUIDE", self.launch())
                self.assertEqual(path.read_bytes(), b"keep")
                path.unlink()
                while path.parent != self.dest:
                    path = path.parent
                    path.rmdir()

    def test_existing_unit_and_drop_in_are_untouched(self):
        self.unit.write_bytes(b"custom")
        self.assertIn("UPGRADE_GUIDE", self.launch())
        self.assertEqual(self.unit.read_bytes(), b"custom")
        self.unit.unlink()
        self.unit.with_suffix(".service.d").mkdir()
        self.assertIn("UPGRADE_GUIDE", self.launch())

    def test_external_unit_or_unavailable_manager_prevents_installation(self):
        for state in ("loaded", "masked", "unavailable"):
            with self.subTest(state=state):
                self.assertIn("neo-node.service", self.launch(state=state))

    def test_unit_created_after_preflight_is_not_replaced_or_enabled(self):
        log = self.launch(state="installed-late")
        self.assertEqual(self.unit.read_bytes(), b"custom")
        self.assertNotIn("systemctl ", log)
        self.assertNotIn("ufw ", log)

    def test_account_without_config_access_is_not_modified(self):
        for account, group in (("mismatch", "present"), ("present", "absent"),
                               ("root", "present"), ("absent", "root"), ("absent", "error")):
            with self.subTest(account=account, group=group):
                self.assertIn("neo", self.launch(account=account, group=group))

    def test_fresh_install_uses_separate_writable_directories(self):
        log = self.launch(success=True)
        self.assertIn("useradd ", log)
        self.assertIn("--user-group", log)
        self.assertNotIn("chown -R", log)
        self.assertIn("install -d -o root -g root -m 0755", log)
        self.assertIn("install -o root -g root -m 0755 ./bin/neo-node ", log)
        self.assertIn("install -d -o root -g neo -m 0750", log)
        self.assertIn("install -o root -g neo -m 0640", log)
        self.assertIn("install -d -o neo -g neo -m 0700", log)
        self.assertEqual((self.dest / "config/config.toml").read_bytes(), b"private fixture")
        self.assertEqual((self.dest / "bin/neo-node").read_bytes(), self.binary.read_bytes())
        unit = self.unit.read_text("utf-8")
        work = unit.split("WorkingDirectory=", 1)[1].splitlines()[0]
        self.assertTrue(work.endswith(f"/{self.root.name}/installed"))
        writable = next(row for row in unit.splitlines() if row.startswith("ReadWritePaths="))
        self.assertEqual(writable, f"ReadWritePaths={work}/data {work}/logs {work}/backups")
        self.assertIn("--health-port 8080", unit)
        self.assertIn("systemctl enable neo-node", log)
        self.assertIn("ufw allow 10333/tcp", log)
        self.assertNotIn("systemctl start", log)
        if os.name == "posix":
            for path, mode in [(".", 0o755), ("bin", 0o755), ("bin/neo-node", 0o755),
                               ("config", 0o750), ("config/config.toml", 0o640),
                               ("data", 0o700), ("logs", 0o700), ("backups", 0o700)]:
                self.assertEqual((self.dest / path).stat().st_mode & 0o777, mode, path)

    def test_empty_directory_and_existing_account_are_supported(self):
        self.dest.mkdir()
        (self.root / "config/config.toml").unlink()
        (self.root / "example.toml").write_bytes(b"example")
        log = self.launch(success=True, account="present", group="present", state="missing")
        self.assertNotIn("useradd ", log)
        self.assertNotIn("chown -R", log)
        self.assertEqual((self.dest / "config/config.toml").read_bytes(), b"example")

    def test_existing_group_and_generated_template(self):
        (self.root / "config/config.toml").unlink()
        log = self.launch(success=True, group="present")
        self.assertIn("useradd --system --gid neo", log)
        self.assertIn("chown root:neo", log)
        self.assertIn("chmod 0640", log)
        self.assertEqual((self.dest / "config/config.toml").read_bytes(), b"generated")


if __name__ == "__main__":
    unittest.main()
