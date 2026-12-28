"""Exercise the installers with local archives, fake downloads and no user settings."""

import base64
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[2]
BASH = shutil.which("bash")
if os.name == "nt" and shutil.which("git"):
    BASH = str(Path(shutil.which("git")).parents[1] / "bin/bash.exe")
# WSL can expose the Windows executable, which cannot use this Linux fixture's
# paths or isolated environment. On Windows, which applies PATHEXT itself.
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")
TOOLS = ("neo-node", "neo-anvil", "neo-validator")


SH = r"""
set -eu
root=$PWD
export HOME="$root/home" XDG_CONFIG_HOME="$root/home/.config" TMPDIR="$root/tmp"
export NEO_RS_INSTALL_DIR="$root/install dir" CARGO_TARGET_DIR="$root/other build"
uname() { if [[ $1 = -s ]]; then echo Linux; else echo "$MACHINE"; fi; }
curl() {
  local out=
  while (( $# > 1 )); do
    if [[ $1 = -o ]]; then out=$2; shift 2; else shift; fi
  done
  case "$1" in
    */archive/refs/tags/v1.2.3.tar.gz) cp "$root/$ARCHIVE" "$out" ;;
    */download/v1.2.3/"$ARCHIVE")
      if [[ $FALLBACK = 1 ]]; then echo 404; else cp "$root/$ARCHIVE" "$out"; echo 200; fi ;;
    */download/v1.2.3/"$ARCHIVE.sha256") cp "$root/$ARCHIVE.sha256" "$out" ;;
    *) return 1 ;;
  esac
}
rustc() {
  [[ $1 = -vV && -f config/config.example.toml && $RUST_HOST != unavailable ]] || return 1
  printf 'rustc 1.100.0\r\nhost: %s\r\n' "$RUST_HOST"
}
cargo() {
  local dir="$CARGO_TARGET_DIR" target="$CARGO_BUILD_TARGET"
  while (( $# )); do
    case "$1" in
      --target-dir) dir=$2; shift 2 ;;
      --target) target=$2; shift 2 ;;
      *) shift ;;
    esac
  done
  mkdir -p "$dir/$target/release"
  cp neo-node neo-anvil neo-validator "$dir/$target/release/"
  echo "$target" >> "$root/builds"
}
source ./install.sh "$@"
"""

# Redirect the two user profile operations in the in-memory script. No change
# to the machine's PATH or registry, even if the installer accepts a bad file.
PS = r"""
class FixtureEnvironment {
    static [string] GetEnvironmentVariable($name, $scope) { return 'existing' }
    static [void] SetEnvironmentVariable($name, $value, $scope) {
        [IO.File]::WriteAllText((Join-Path $env:TEMP 'path.updated'), $value)
    }
}
function Invoke-WebRequest($Uri, $OutFile, [switch]$UseBasicParsing) {
    Copy-Item -LiteralPath ([IO.Path]::GetFileName($Uri)) -Destination $OutFile
    $pkg = [IO.Path]::GetFileNameWithoutExtension($env:ARCHIVE)
    $extract = Join-Path (Split-Path $OutFile) "extract/$pkg"
    foreach ($directory in @($extract, $env:NEO_RS_INSTALL_DIR)) {
        $binary = Join-Path $directory 'neo-node.exe'
        Set-Item -LiteralPath "Function:global:$binary" -Value {
            $global:LASTEXITCODE = [int]$env:EXIT_CODE
            Write-Output "neo-node $env:REPORTED"
        }
    }
}
"""


class Installer(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dest = self.root / "install dir"
        self.dest.mkdir()
        (self.root / "tmp").mkdir()
        (self.root / "home").mkdir()

    def install(self, *, windows=False, version="1.2.3", code=0, source=False,
                fallback=False, missing=False, empty=False, bad_digest=False,
                host="x86_64-unknown-linux-gnu", machine="x86_64"):
        target = "x86_64-pc-windows-msvc" if windows else "x86_64-unknown-linux-gnu"
        pkg = "neo-rs-v1.2.3-" + target
        archive = self.root / (pkg + (".zip" if windows else ".tar.gz"))
        files = self.root / "files"
        (files / "config").mkdir(parents=True)
        (files / "config/config.example.toml").write_bytes(b"example")
        for tool in TOOLS:
            name = tool + (".exe" if windows else "")
            (self.dest / name).write_bytes(b"original")
            if not missing or tool != TOOLS[-1]:
                body = f"#!/bin/sh\nprintf 'neo-node {version}\\r\\n'\nexit {code}\n"
                (files / name).write_bytes(b"" if empty and tool == TOOLS[-1] else body.encode())
                (files / name).chmod(0o755)
        if windows:
            with zipfile.ZipFile(archive, "w") as bundle:
                for file in files.rglob("*"):
                    if file.is_file():
                        bundle.write(file, f"{pkg}/{file.relative_to(files).as_posix()}")
        else:
            with tarfile.open(archive, "w:gz") as bundle:
                for file in files.rglob("*"):
                    if file.is_file():
                        info = bundle.gettarinfo(str(file), f"{pkg}/{file.relative_to(files).as_posix()}")
                        info.mode = 0o755
                        with file.open("rb") as data:
                            bundle.addfile(info, data)
        digest = "0" * 64 if bad_digest else hashlib.sha256(archive.read_bytes()).hexdigest()
        Path(str(archive) + ".sha256").write_bytes(f"{digest}  {archive.name}\r\n".encode())
        env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "WINDIR") if k in os.environ}
        temp = str(self.root / "tmp")
        env.update(HOME=str(self.root / "home"), TMP=temp, TEMP=temp, TMPDIR=temp,
                   NEO_RS_VERSION="1.2.3", NEO_RS_INSTALL_DIR=str(self.dest), ARCHIVE=archive.name,
                   CARGO_BUILD_TARGET="wasm32-unknown-unknown", MACHINE=machine, RUST_HOST=host,
                   FALLBACK=str(int(fallback)), REPORTED=version, EXIT_CODE=str(code))
        if windows:
            # A portable pwsh may depend on a non-system .NET runtime.
            for key in ("DOTNET_ROOT", "DOTNET_ROOT_X64", "DOTNET_ROOT_ARM64"):
                if key in os.environ:
                    env[key] = os.environ[key]
            script = (ROOT / "install.ps1").read_text(encoding="utf-8")
            script = script.replace("$HOME", "$env:HOME").replace("[Environment]::", "[FixtureEnvironment]::")
            self.assertEqual(script.count("SetEnvironmentVariable"),
                             script.count("[FixtureEnvironment]::SetEnvironmentVariable"))
            encoded = base64.b64encode((PS + script).encode("utf-16le")).decode()
            command = [POWERSHELL, "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded]
        else:
            shutil.copyfile(ROOT / "install.sh", self.root / "install.sh")
            command = [BASH, "--noprofile", "--norc", "-c", SH, "installer"]
            if source:
                command.append("--from-source")
        return subprocess.run(command, cwd=self.root, env=env, capture_output=True, timeout=90)

    def assert_rejected(self, *, windows=False, reason=None, **kwargs):
        result = self.install(windows=windows, **kwargs)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        expected = (b"missing or empty binary" if kwargs.get("missing") or kwargs.get("empty") else
                    b"sha-256 verification failed" if kwargs.get("bad_digest") else
                    b"version failed" if kwargs.get("code") else b"version does not match")
        self.assertIn(reason or expected, result.stderr.lower())
        self.assertEqual(len(list(self.dest.iterdir())), len(TOOLS))
        for tool in TOOLS:
            self.assertEqual((self.dest / (tool + (".exe" if windows else ""))).read_bytes(), b"original")
        self.assertFalse((self.root / "tmp/path.updated").exists())
        for path in (".profile", ".neo-rs/config/config.example.toml", ".config/neo-rs/config.example.toml"):
            self.assertFalse((self.root / "home" / path).exists())

    @unittest.skipUnless(BASH, "Bash required")
    def test_private_source_target(self):
        result = self.install(source=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "other build").exists())
        self.assertEqual((self.root / "builds").read_text().splitlines(), ["x86_64-unknown-linux-gnu"] * 2)
        self.assertEqual((self.root / "home/.config/neo-rs/config.example.toml").read_bytes(), b"example")

    @unittest.skipUnless(BASH, "Bash required")
    def test_fallback_checks_built_version(self):
        host = "x86_64-unknown-linux-musl"
        self.assert_rejected(fallback=True, version="1.2.2", host=host)
        self.assertEqual((self.root / "builds").read_text().splitlines(), [host] * 2)
        self.assertFalse((self.root / "other build").exists())

    @unittest.skipUnless(BASH, "Bash required")
    def test_source_accepts_host_outside_prebuilt_matrix(self):
        host = "riscv64gc-unknown-linux-gnu"
        result = self.install(source=True, host=host, machine="riscv64")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "builds").read_text().splitlines(), [host] * 2)

    @unittest.skipUnless(BASH, "Bash required")
    def test_source_requires_working_rustc_before_build(self):
        self.assert_rejected(source=True, host="unavailable", reason=b"rustc -vv")
        self.assertFalse((self.root / "builds").exists())

    @unittest.skipUnless(BASH, "Bash required")
    def test_source_rejects_missing_host_before_build(self):
        self.assert_rejected(source=True, host="", reason=b"rustc -vv")
        self.assertFalse((self.root / "builds").exists())

    @unittest.skipUnless(BASH, "Bash required")
    def test_prebuilt_preserves_configuration_and_accepts_crlf(self):
        cfg = self.root / "home/.config/neo-rs/config.example.toml"
        cfg.parent.mkdir(parents=True)
        cfg.write_bytes(b"existing")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(cfg.read_bytes(), b"existing")
        self.assertFalse((self.root / "builds").exists())
        self.assertTrue((self.root / "home/.profile").is_file())

    @unittest.skipUnless(BASH, "Bash required")
    def test_bash_checks_all_tools_before_replacement(self):
        self.assert_rejected(missing=True)

    @unittest.skipUnless(BASH, "Bash required")
    def test_bash_rejects_empty_tool(self):
        self.assert_rejected(empty=True)

    @unittest.skipUnless(BASH, "Bash required")
    def test_bash_rejects_other_release(self):
        self.assert_rejected(version="1.2.2")

    @unittest.skipUnless(BASH, "Bash required")
    def test_bash_rejects_failed_version_probe(self):
        self.assert_rejected(code=78)

    @unittest.skipUnless(BASH, "Bash required")
    def test_bash_rejects_checksum_mismatch(self):
        self.assert_rejected(bad_digest=True)

    @unittest.skipUnless(POWERSHELL, "PowerShell required")
    def test_windows_installs_verified_archive(self):
        result = self.install(windows=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "tmp/path.updated").is_file())
        self.assertEqual((self.root / "home/.neo-rs/config/config.example.toml").read_bytes(), b"example")
        for tool in TOOLS:
            self.assertEqual((self.dest / (tool + ".exe")).read_bytes(),
                             (self.root / "files" / (tool + ".exe")).read_bytes())

    @unittest.skipUnless(POWERSHELL, "PowerShell required")
    def test_windows_checks_all_tools_before_replacement(self):
        self.assert_rejected(windows=True, missing=True)

    @unittest.skipUnless(POWERSHELL, "PowerShell required")
    def test_windows_rejects_empty_tool(self):
        self.assert_rejected(windows=True, empty=True)

    @unittest.skipUnless(POWERSHELL, "PowerShell required")
    def test_windows_rejects_other_release(self):
        self.assert_rejected(windows=True, version="1.2.2")

    @unittest.skipUnless(POWERSHELL, "PowerShell required")
    def test_windows_rejects_failed_version_probe(self):
        self.assert_rejected(windows=True, code=78)


if __name__ == "__main__":
    unittest.main()
