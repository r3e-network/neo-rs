"""Run release.yml's Bash steps offline with fake GitHub and Cargo responses."""

import hashlib
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
import zipfile
from pathlib import Path
from urllib.parse import unquote, urlsplit

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
BASH = "bash"
if os.name == "nt":
    BASH = str(Path(shutil.which("git")).parents[1] / "bin/bash.exe")
TAG = "v1.2.3"
RESOLVE = "Resolve release tag and checkout ref"
VERSION = "Match the tag to the neo-node package before building any assets"
PACKAGE = "Package release archive and SHA-256"
BUNDLE = "Bundle installer scripts and generate unified SHA256SUMS.txt"
UPLOAD = "Upload assets to GitHub Release"
PROMOTE = "Promote the current stable release digest"

# Bash functions take precedence over any installed gh or cargo. jq and
# sha256sum are the local tools used by the Ubuntu release runner.
SHIMS = r"""
if [[ "$OSTYPE" == msys* ]]; then jq() { command jq -b "$@"; }; fi
cargo() {
  [[ "$1" == metadata ]] || return 1
  printf '{"packages":[{"name":"neo-node","version":"%s"}]}\n' "$VERSION"
}
node() {
  [[ "$1" == scripts/test_web_bundle.mjs && -s "$1" && "$2" == "dist/neo-rs-$TAG-wasm32-web-light-client/web" ]] || return 1
  [[ "$(cat "$2/neo_web.wasm")" == fresh && "$FAIL_AT" != browser ]] || return 1
  echo loaded >> "$GITHUB_OUTPUT"
}
docker() {
  echo "docker $*" >> calls
  [[ "$1 $2 $3" == "buildx imagetools create" && "$FAIL_AT" != docker ]]
}
gh() {
  echo "$*" >> calls
  case "$1 $2 ${3:-}" in
    "api --paginate "*)
      if [[ "${4:-}" == --jq ]]; then jq -r "$5" <<< "$RELEASES"; else printf '%s\n' "$RELEASES"; fi
      [[ "$FAIL_AT" != releases ]] || return 1
      ;;
    "api repos/$GITHUB_REPOSITORY/releases/latest "*)
      [[ "$FAIL_AT" != latest ]] || return 1
      printf '%s\n' "$LATEST"
      ;;
    "api --method POST") echo "${POST_ID:-17}" ;;
    "release upload "*) [[ "$FAIL_AT" != upload ]] ;;
    "api --method PATCH")
      [[ "$FAIL_AT" != patch ]] || return 1
      printf '{"draft":%s,"tag_name":"%s","name":"neo-rs %s"}\n' "$STILL_DRAFT" "$TAG" "$TAG"
      ;;
    *) return 1 ;;
  esac
}
"""


class ReleaseWorkflow(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "release-assets").mkdir()

    def step(self, name, *, success=True, **overrides):
        yaml = WORKFLOW.read_text(encoding="utf-8")
        tail = yaml.split(f"- name: {name}\n", 1)[1].split("        run: |\n", 1)[1]
        script = textwrap.dedent(re.split(r"\n {0,9}\S", tail, maxsplit=1)[0])
        env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "TEMP", "TMP") if k in os.environ}
        env.update(TAG=TAG, TAG_INPUT="", GITHUB_REF=f"refs/tags/{TAG}", GITHUB_SHA="abcdef123",
                   GITHUB_OUTPUT="outputs", GITHUB_REPOSITORY="test/repo", GITHUB_EVENT_NAME="push",
                   GITHUB_RUN_ID="321", GITHUB_RUN_ATTEMPT="1", VERSION="1.2.3", PRERELEASE="false",
                   REGISTRY="registry.local", IMAGE_NAME="sample/neo-rs", RELEASE_TAG=TAG,
                   PUBLISH_RELEASE="true", RELEASES="[]", FAIL_AT="", STILL_DRAFT="false",
                   DIGEST="sha256:" + "e" * 64,
                   LATEST=json.dumps({"tag_name": TAG, "draft": False, "prerelease": False}),
                   PYTHON=sys.executable)
        env.update(overrides)
        result = self.root / ("calls" if name in (UPLOAD, PROMOTE) else "outputs")
        result.unlink(missing_ok=True)
        proc = subprocess.run([BASH, "--noprofile", "--norc", "-c", SHIMS + script],
                              cwd=self.root, env=env, text=True, capture_output=True,
                              timeout=90, check=False)
        self.assertEqual(proc.returncode == 0, success, (name, overrides, proc.stdout, proc.stderr))
        return result.read_text(encoding="utf-8") if result.exists() else ""

    def test_release_tag_and_package_version(self):
        for tag in ["V1.2.3", "1.2.3", "v1.2", "v01.2.3", "v1.2.3-01", "v1.2.3\nx=y", "v1.2.3/x"]:
            self.assertEqual(self.step(RESOLVE, TAG_INPUT=tag, success=False), "")
        self.assertEqual(self.step(RESOLVE, GITHUB_REF="refs/tags/vbad", success=False), "")
        self.assertIn("publish_release=false", self.step(RESOLVE, GITHUB_REF="refs/heads/dev"))
        self.assertIn(f"checkout_ref=refs/tags/{TAG}", self.step(RESOLVE))
        longest = TAG + "+" + "x" * 57
        self.assertIn(f"release_tag={longest}", self.step(RESOLVE, TAG_INPUT=longest))
        self.assertEqual(self.step(RESOLVE, TAG_INPUT=longest + "x", success=False), "")
        self.assertIn("prerelease=false", self.step(VERSION))
        self.assertEqual(self.step(VERSION, VERSION="1.2.4", success=False), "")
        version = "1.2.3-rc.2+test.0001"
        self.assertIn(f"release_tag=v{version}", self.step(RESOLVE, TAG_INPUT=f"v{version}"))
        self.assertIn("prerelease=true", self.step(VERSION, TAG=f"v{version}", VERSION=version))

    def test_browser_version_must_match_the_release(self):
        web = self.root / "neo-web/package.json"
        web.parent.mkdir()
        web.write_text('{"version":"1.2.3"}')
        self.step(VERSION)
        web.write_text('{"version":"1.2.2"}')
        self.step(VERSION, success=False)
        web.write_text('{}')
        self.step(VERSION, success=False)

    def test_both_macos_targets_run_the_native_smoke_test(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.assertRegex(workflow, r"target: aarch64-apple-darwin\s+os: macos-15\s")
        self.assertRegex(workflow, r"target: x86_64-apple-darwin\s+os: macos-15-intel\s")
        smoke = workflow.split("- name: Smoke-test binaries", 1)[1].split("- name:", 1)[0]
        self.assertNotIn("if:", smoke)
        for binary in ("neo-node", "neo-anvil", "neo-validator"):
            self.assertIn(f"/{binary}${{EXT}}", smoke)

    def test_image_build_only_pushes_a_versioned_tag(self):
        step = "Prepare tags"
        image = "registry.local/sample/neo-rs:"
        self.assertEqual(self.step(step), f"tags={image}{TAG}\n")
        self.assertEqual(self.step(step, PRERELEASE="true", RELEASE_TAG="v1.2.3-rc.1+x"),
                         f"tags={image}v1.2.3-rc.1_x\n")
        manual = {"GITHUB_EVENT_NAME": "workflow_dispatch"}
        self.assertEqual(self.step(step, **manual), f"tags={image}{TAG}\n")
        dev = {**manual, "PUBLISH_RELEASE": "false", "RELEASE_TAG": "dev-abcdef1"}
        self.assertEqual(self.step(step, **dev), f"tags={image}dev-abcdef1\n")
        self.assertEqual(self.step(step, **dev, TAG_INPUT="lab.1"), f"tags={image}lab.1\n")
        for tag in ("latest", "-test", "bad repo", "a,b", "a\nb", "x" * 129):
            self.assertEqual(self.step(step, **dev, TAG_INPUT=tag, success=False), "")
        self.step(step, **manual, TAG_INPUT="latest", success=False)
        self.step(step, TAG_INPUT="latest", PRERELEASE="true", success=False)

    def test_latest_requires_the_current_stable_push_and_the_built_digest(self):
        image = "registry.local/sample/neo-rs"
        digest = "sha256:" + "e" * 64
        calls = self.step(PROMOTE).splitlines()
        self.assertEqual(calls[0], "api repos/test/repo/releases/latest")
        self.assertEqual(calls[1:], [f"docker buildx imagetools create --tag {image}:latest {image}@{digest}"])
        newer = json.dumps({"tag_name": "v1.3.0", "draft": False, "prerelease": False})
        self.assertNotIn("docker ", self.step(PROMOTE, LATEST=newer))
        for opts in [{"GITHUB_EVENT_NAME": "workflow_dispatch"}, {"PRERELEASE": "true"},
                     {"PUBLISH_RELEASE": "false"}, {"TAG_INPUT": "lab"}]:
            self.assertEqual(self.step(PROMOTE, **opts), "")
        for opts in [{"DIGEST": ""}, {"DIGEST": "sha256:abcd"}, {"FAIL_AT": "latest"},
                     {"LATEST": "{}"}, {"LATEST": '{"tag_name": "v1.2.3", "draft": true}'}]:
            self.assertNotIn("docker ", self.step(PROMOTE, success=False, **opts))
        self.assertIn("docker ", self.step(PROMOTE, FAIL_AT="docker", success=False))

    def test_native_package_includes_standalone_agent_clients(self):
        self.check_native_package(with_verifier=True, native_readme=True)

    def test_native_package_backfills_tags_without_ncsp_verifier(self):
        self.check_native_package(with_verifier=False, native_readme=False)

    def test_native_package_backfills_tags_with_only_source_readme(self):
        self.check_native_package(with_verifier=True, native_readme=False)

    def test_native_readme_selection_does_not_depend_on_sp1(self):
        self.check_native_package(with_verifier=False, native_readme=True)

    def test_windows_zip_uses_portable_paths_and_accepts_epoch_sources(self):
        self.check_native_package(with_verifier=True, native_readme=True, windows=True)

    @unittest.skipUnless(os.name == "posix" and shutil.which("make"), "needs POSIX make")
    def test_make_dist_reuses_the_release_file_list(self):
        self.check_native_package(with_verifier=True, native_readme=True, via_make=True)

    @unittest.skipUnless(os.name == "posix" and shutil.which("make"), "needs POSIX make")
    def test_make_preserves_data_and_propagates_restore_failures(self):
        shutil.copyfile(WORKFLOW.parents[2] / "Makefile", self.root / "Makefile")
        old = self.root / "data/blocks/marker"
        old.parent.mkdir(parents=True)
        old.write_bytes(b"keep")
        scripts = self.root / "scripts"
        scripts.mkdir()
        backup = self.root / "backup 1"
        backup.mkdir()
        (backup / "BACKUP_MANIFEST").write_text("fixture")
        helper = scripts / "restore-backup.sh"
        helper.write_text('#!/bin/sh\nprintf "%s" "$1" > called\nexit "$RESTORE_CODE"\n')
        helper.chmod(0o755)

        def run(target, answer, code=0):
            return subprocess.run(["make", target], cwd=self.root, input=answer + "\n",
                                  env=dict(os.environ, RESTORE_CODE=str(code)),
                                  text=True, capture_output=True, timeout=10, check=False)

        self.assertNotEqual(run("db-clean", "y").returncode, 0)
        self.assertEqual(old.read_bytes(), b"keep")
        self.assertNotEqual(run("db-restore", "missing").returncode, 0)
        self.assertFalse((self.root / "called").exists())
        failed = run("db-restore", backup.name, 7)
        self.assertNotEqual(failed.returncode, 0)
        self.assertNotIn("Restore complete", failed.stdout)
        self.assertEqual((self.root / "called").read_text(), backup.name)
        (self.root / "called").unlink()
        success = run("db-restore", backup.name)
        self.assertEqual(success.returncode, 0, success)
        self.assertIn("Restore complete", success.stdout)
        self.assertEqual((self.root / "called").read_text(), backup.name)

    def check_native_package(self, *, with_verifier, native_readme, windows=False, via_make=False):
        # Exercise the actual native archive command with disposable binaries.
        # Only copy listed public files from the checkout into the isolated staging area.
        target = "x86_64-pc-windows-msvc" if windows else "x86_64-unknown-linux-gnu"
        archive, ext = ("zip", ".exe") if windows else ("tar.gz", "")
        pkg = f"neo-rs-{TAG}-{target}"
        src = WORKFLOW.parents[2]
        docs = ["AGENT_GUIDE", "NODE_ROLES", "EXCHANGE_DEPLOYMENT", "UPGRADE_GUIDE",
                "CLI_USAGE", "DEVNET", "admin-console", "SYSTEM_INTEGRATION",
                "EXCHANGE_INTEGRATION", "DEPLOYMENT", "COUNCIL", "RPC_HARDENING",
                "fast-sync", "ncsp-v3", "ncsp-modules", "ncsp-signing", "NCSP_INDEX_PROOFS",
                "OPERATIONS", "MONITORING"]
        clients = [f"scripts/agent_{name}.py" for name in ("monitor", "consensus", "receipt", "scan", "outbox", "council")]
        assets = ["config/config.example.toml", "config/mainnet-full-validation.toml",
                  "LICENSE", "README.md", *clients,
                  "scripts/backup-rocksdb.sh", "scripts/restore-backup.sh",
                  "deployment/windows/install-service.ps1", "deployment/systemd/neo-node.service",
                  "scripts/rolling-upgrade.sh", "deployment/neofs/neofs-storage.toml",
                  *(f"docs/{name}.md" for name in docs),
                  "deployment/k8s/README.md", "deployment/k8s/config.toml",
                  *(f"deployment/k8s/{name}.yaml" for name in
                    ("kustomization", "service", "single-node", "statefulset")),
                  "deployment/exchange/.env.example", "deployment/exchange/.gitignore",
                  "deployment/exchange/compose.monitoring.yml", "deployment/exchange/docker-compose.yml",
                  "deployment/exchange/compose.agent.yml",
                  "deployment/exchange/exchange.toml", "deployment/exchange/monitoring/alerts.yml",
                  "deployment/exchange/monitoring/README.md", "deployment/exchange/monitoring/alerts.test.yml",
                  "deployment/exchange/monitoring/prometheus.yml",
                  "deployment/exchange/monitoring/dashboards/exchange.json",
                  "monitoring/grafana/datasources.yml", "monitoring/grafana/dashboards.yml", "docs/METRICS.md"]
        # Compare the archive with the exact bytes supplied to the workflow.
        # The checkout may change while the archive and checksums are built.
        inputs = {name: (src / name).read_bytes() for name in assets}
        for path, contents in inputs.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_bytes(contents)
        if native_readme:
            inputs["README.md"] = (src / "README.native.md").read_bytes()
            (self.root / "README.native.md").write_bytes(inputs["README.md"])
        sp1 = self.root / "zkvm/sp1"
        (sp1 / "target/release").mkdir(parents=True)
        (sp1 / "target/release" / ("neo-zk-ncsp-host" + ext)).write_bytes(b"fixture only")
        for name in ("part-000000.proof", "operator.key", "ignore.py"):
            (sp1 / name).write_bytes(b"fixture only")
        verifier = "scripts/verify_ncsp.py"
        if with_verifier:
            inputs[verifier] = (src / "zkvm/sp1/verify_ncsp.py").read_bytes()
            (sp1 / "verify_ncsp.py").write_bytes(inputs[verifier])
            assets.append(verifier)
        binaries = self.root / "target" / target / "release"
        binaries.mkdir(parents=True)
        for name in ["neo-node", "neo-anvil", "neo-validator"]:
            (binaries / (name + ext)).write_bytes(b"fixture")
        (self.root / "scripts/ignore.py").write_bytes(b"not for distribution")
        (self.root / "deployment/neofs/neofs-wallet.json").write_text("local wallet fixture")
        (self.root / "deployment/neofs/local-storage.toml").write_text("local config fixture")
        extra = self.root / "deployment/exchange"
        (extra / "secrets").mkdir()
        for credential in ["rpc_pass", "rpc-a.pem", "rpc-b.pem", "grafana_admin_password",
                           "agent-a.token", "agent-b.token"]:
            (extra / "secrets" / credential).write_text("fixture only")
        (extra / ".env").write_text("fixture only")
        current = with_verifier and native_readme
        location = self.root if current else self.root / ".release-tools"
        (location / "scripts").mkdir(exist_ok=True, parents=True)
        script = src / "scripts/package_native.py"
        shutil.copyfile(script, location / "scripts/package_native.py")
        path = self.root / "dist" / f"{pkg}.{archive}"
        path.parent.mkdir(exist_ok=True)
        (path.parent / "stale.conf").write_bytes(b"old private configuration")
        (self.root / "config/extra.toml").write_text("private configuration")
        if windows:
            # Reproducible source archives may reset all file times to the Unix epoch.
            os.utime(self.root / "LICENSE", (0, 0))
        if via_make:
            shutil.copyfile(src / "Makefile", self.root / "Makefile")
            # A previous local build must not be packaged when Cargo writes elsewhere.
            stale = self.root / "target/release"
            stale.mkdir(parents=True)
            (stale / "neo-node").write_bytes(b"#!/bin/sh\nexit 19\n")
            (stale / "neo-node").chmod(0o755)
            custom = self.root / "alternate output"
            out = custom / target / "release"
            shutil.copytree(binaries, out)
            (out / "neo-node").write_bytes(b"#!/bin/sh\necho 'neo-node 1.2.3'\n")
            (out / "neo-node").chmod(0o755)
            command = ["make", "dist", "CARGO=true", f"HOST_TARGET={target}", f"CARGO_TARGET_DIR={custom}",
                       f"PYTHON={sys.executable}", "MAINNET_CONFIG=config/extra.toml"]
            def package():
                return subprocess.run(command, cwd=self.root, capture_output=True, text=True, timeout=30, check=False)

            for _ in range(2):
                result = package()
                self.assertEqual(result.returncode, 0, result)
                self.assertTrue(path.is_file(), list(self.root.glob("*.tar.gz")))
                self.assertFalse((path.parent / "bin/extra.toml").exists())
        else:
            self.step(PACKAGE, TARGET=target)
        if current:
            original = path.read_bytes()
            required = self.root / "docs/OPERATIONS.md"
            required.unlink()
            if via_make:
                self.assertNotEqual(package().returncode, 0)
            else:
                self.step(PACKAGE, TARGET=target, success=False)
            self.assertEqual(path.read_bytes(), original)
            if os.name == "posix" and not via_make:
                required.symlink_to(self.root / "config/extra.toml")
                self.step(PACKAGE, TARGET=target, success=False)
                self.assertEqual(path.read_bytes(), original)
        self.assertEqual((path.parent / "stale.conf").read_bytes(), b"old private configuration")
        digest, filename = path.with_name(path.name + ".sha256").read_text().split()
        self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), digest)
        self.assertIn(filename, (path.name, "*" + path.name))
        if windows:
            with zipfile.ZipFile(path) as z:
                self.assertEqual(z.getinfo(f"{pkg}/LICENSE").date_time, (1980, 1, 1, 0, 0, 0))
                self.assertFalse(any("\\" in name for name in z.namelist()))
                files = {k: z.read(k) for k in z.namelist() if not k.endswith("/")}
        else:
            with tarfile.open(path) as t:
                files = {k.name: t.extractfile(k).read() for k in t if k.isfile()}
                for exe in ("neo-node", "neo-anvil", "neo-validator", "scripts/restore-backup.sh"):
                    self.assertEqual(t.getmember(f"{pkg}/{exe}").mode, 0o755)
        self.assertEqual(set(files), {f"{pkg}/{path}" for path in
                                      [*assets, *[f"{name}{ext}" for name in ("neo-node", "neo-anvil", "neo-validator")]]})
        self.assertEqual(files[f"{pkg}/README.md"], inputs["README.md"])
        if native_readme:
            self.check_manual_links(files, pkg)
        if not with_verifier:
            return
        standalone = self.root / "extracted"
        (standalone / "scripts").mkdir(parents=True)
        for name in assets:
            self.assertIn(f"{pkg}/{name}", list(files))
            self.assertEqual(files[f"{pkg}/{name}"], inputs[name], name)
            if name in clients or name == verifier or name.endswith(".sh"):
                (standalone / name).write_bytes(files[f"{pkg}/{name}"])
        proc = subprocess.run([sys.executable, "-I", "-B", verifier, "--help"], cwd=standalone,
                              capture_output=True, timeout=30, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for flag in (b"--host", b"--proofs", b"--expect-index", b"--write-node-policy", b"--root-authority"):
            self.assertIn(flag, proc.stdout)
        for script in ("backup-rocksdb.sh", "restore-backup.sh"):
            result = subprocess.run([BASH, "scripts/" + script, "--help"], cwd=standalone,
                                    capture_output=True, timeout=30, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(b"--help", result.stdout)
        for client in clients:
            command = ["sync"] if client.endswith("agent_outbox.py") else []
            proc = subprocess.run([sys.executable, "-E", "-B", client, *command, "--help"], cwd=standalone,
                                  capture_output=True, timeout=30, check=False)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn(b"--network-magic", proc.stdout)

    def check_manual_links(self, files, pkg):
        # Resolve inline Markdown links against the archive, not the source tree.
        missing = []
        for name, body in files.items():
            if not name.endswith(".md"):
                continue
            source = body.decode("utf-8").replace("\r\n", "\n")
            prose = re.sub(r"(?ms)^ *```.*?^ *``` *$", "", source)
            for link in re.findall(r"\[[^\]\n]*\]\(([^()\s]+)\)", prose):
                dest = urlsplit(link)
                if dest.scheme or dest.netloc or not dest.path:
                    continue
                target = posixpath.normpath(posixpath.join(posixpath.dirname(name), unquote(dest.path)))
                if target not in files and not any(path.startswith(target + "/") for path in files):
                    missing.append((name[len(pkg) + 1:], link))
        self.assertFalse(missing, f"Unresolved native package links: {sorted(missing)}")

    def test_manual_links_resolve_inside_the_unpacked_directory(self):
        files = {
            "pkg/README.md": b"[Docs](docs/) [Guide](docs/sync.md#watch) [Online](https://example.org/)",
            "pkg/docs/sync.md": b"[Home](../README.md) [Watch](#watch)\r\n```\r\n[Example](absent)\r\n```\r\n",
        }
        self.check_manual_links(files, "pkg")
        # An installed directory cannot stand in for an absent document.
        files["pkg/docs/sync.md"] += b"[Missing](../docs/absent.md)"
        with self.assertRaisesRegex(AssertionError, "docs/absent.md"):
            self.check_manual_links(files, "pkg")

    @unittest.skipUnless(os.name == "posix" and shutil.which("zip"), "needs POSIX zip")
    def test_browser_archives_use_fresh_build_and_checked_bundle(self):
        src = WORKFLOW.parents[2]
        pkg = f"neo-rs-{TAG}-wasm32-web-light-client"
        step = "Package browser light-client bundle and SHA-256"
        files = {"LICENSE": "LICENSE", "package.json": "neo-web/package.json", "README.md": "neo-web/README.md"}
        for name in ("neo-web.js", "index.html", "neo-web.d.ts"):
            files[f"web/{name}"] = f"neo-web/web/{name}"
        for name in [*files.values(), "scripts/package_native.py", "scripts/test_web_bundle.mjs"]:
            dest = self.root / name
            dest.parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(src / name, dest)
        (self.root / "neo-web/web/neo_web.wasm").write_bytes(b"stale")
        wasm = self.root / "target/wasm32-unknown-unknown/release/neo_web.wasm"
        wasm.parent.mkdir(parents=True)
        wasm.write_bytes(b"fresh")
        self.step(step, FAIL_AT="browser", success=False)
        dist = self.root / "dist"
        self.assertEqual(list(dist.glob("*.sha256")), [])
        dist.rename(self.root / "failed")
        self.assertEqual(self.step(step), "loaded\n")
        expected = {f"{pkg}/{k}": (src / v).read_bytes() for k, v in files.items()}
        expected[f"{pkg}/web/neo_web.wasm"] = b"fresh"
        with tarfile.open(dist / f"{pkg}.tar.gz") as tar:
            self.assertEqual({m.name: tar.extractfile(m).read() for m in tar if m.isfile()}, expected)
        with zipfile.ZipFile(dist / f"{pkg}.zip") as bundle:
            self.assertEqual({f.filename: bundle.read(f) for f in bundle.infolist() if not f.is_dir()}, expected)
        for suffix in ("tar.gz", "zip"):
            archive = dist / f"{pkg}.{suffix}"
            record = Path(str(archive) + ".sha256").read_text()
            self.assertEqual(record, f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")

    def write_release_archives(self):
        targets = ["x86_64-unknown-linux-gnu.tar.gz", "aarch64-unknown-linux-gnu.tar.gz",
                   "x86_64-apple-darwin.tar.gz", "aarch64-apple-darwin.tar.gz",
                   "x86_64-pc-windows-msvc.zip", "wasm32-web-light-client.tar.gz",
                   "wasm32-web-light-client.zip"]
        assets = self.root / "release-assets"
        for target in targets:
            name = f"neo-rs-{TAG}-{target}"
            data = name.encode()
            (assets / name).write_bytes(data)
            # Git Bash normally writes a binary marker for the Windows ZIP.
            marker = "*" if "windows" in target else " "
            (assets / f"{name}.sha256").write_bytes(
                f"{hashlib.sha256(data).hexdigest()} {marker}{name}\n".encode()
            )
        return assets, targets

    def test_all_platforms_and_browser_archives_required(self):
        assets, targets = self.write_release_archives()
        self.step(BUNDLE)
        self.assertEqual(len((assets / "SHA256SUMS.txt").read_text().splitlines()), len(targets))
        for generated in ("SHA256SUMS.txt", "SHA256SUMS.txt.sha256"):
            (assets / generated).unlink()
        (assets / f"neo-rs-{TAG}-{targets[0]}").write_bytes(b"changed")
        self.step(BUNDLE, success=False)
        (assets / f"neo-rs-{TAG}-{targets[0]}").unlink()
        self.step(BUNDLE, success=False)

    def test_current_bundle_requires_both_installers_and_only_expected_assets(self):
        assets, _ = self.write_release_archives()
        (self.root / "scripts").mkdir()
        (self.root / "scripts/package_native.py").write_text("# current layout")
        self.step(BUNDLE, success=False)
        (self.root / "install.sh").write_text("first")
        self.step(BUNDLE, success=False)
        (self.root / "install.ps1").write_text("second")
        for name in ("stale.conf", ".hidden", "install.sh", "SHA256SUMS.txt"):
            with self.subTest(extra=name):
                extra = assets / name
                extra.write_text("unexpected")
                self.step(BUNDLE, success=False)
                extra.unlink()
        self.step(BUNDLE)
        self.assertEqual(len(list(assets.iterdir())), 18)
        self.assertEqual((assets / "install.ps1").read_text(), "second")
        self.assertEqual((assets / "install.sh").read_text(), "first")

    def test_publish_uses_only_notes_for_the_matching_tag(self):
        notes = self.root / "docs/releases"
        notes.mkdir(parents=True)
        (notes / "v1.2.1.md").write_text("wrong tag")
        self.assertIn("generate_release_notes=true", self.step(UPLOAD))
        (notes / f"{TAG}.md").write_text("operator notes")
        calls = self.step(UPLOAD)
        self.assertIn(f"body=@docs/releases/{TAG}.md", calls)
        self.assertNotIn("generate_release_notes", calls)
        self.assertNotIn("body=", self.step(UPLOAD, RELEASES='[{"tag_name":"v1.2.3","id":17,"draft":false}]'))

    def test_bundle_requires_one_matching_checksum_per_archive(self):
        assets, _ = self.write_release_archives()
        first, second = sorted(assets.glob("*.sha256"))[:2]
        correct = first.read_bytes()
        for invalid in [second.read_bytes(), correct + second.read_bytes()]:
            with self.subTest(lines=invalid.count(b"\n")):
                first.write_bytes(invalid)
                self.step(BUNDLE, success=False)
        first.write_bytes(correct)
        self.step(BUNDLE)

    def test_fresh_prerelease_requires_successful_upload_and_publication(self):
        calls = self.step(UPLOAD, TAG="v1.2.3-rc.1", PRERELEASE="true")
        self.assertIn("draft=true -F prerelease=true", calls)
        self.assertIn("make_latest=false", calls)
        self.assertLess(calls.index("POST"), calls.index("release upload"))
        self.assertLess(calls.index("release upload"), calls.index("PATCH"))
        self.assertNotIn("release upload", self.step(UPLOAD, POST_ID="null", success=False))

    def test_publishers_serialize_across_tags(self):
        publish = WORKFLOW.read_text(encoding="utf-8").split("\n  publish-assets:\n", 1)[1]
        job = publish.split("\n    steps:", 1)[0]
        self.assertRegex(job, r"concurrency:\s+group: [a-zA-Z0-9-]+\s+cancel-in-progress: false\s")

    def test_first_stable_push_is_promoted(self):
        calls = self.step(UPLOAD)
        self.assertIn("make_latest=true", calls)
        self.assertLess(calls.index("release upload"), calls.index("PATCH"))

    def test_latest_uses_numeric_stable_precedence_across_release_pages(self):
        for tag, published, expected in (
            ("v1.3.0", "v1.3.1", False),
            ("v1.3.1", "v1.3.0", True),
            ("v1.9.99", "v1.10.0", False),
            ("v1.10.0", "v1.9.99", True),
            ("v1.3.10", "v1.3.9", True),
            ("v1.3.0+different", "v1.3.0+old.4-git", False),
            ("v1.3.0", "v1.3.0+old", False),
            ("v1.3.0+build", "v1.2.99", True),
            ("v1.3.9007199254740993", "v1.3.9007199254740992", True),
        ):
            with self.subTest(tag=tag, published=published):
                records = [
                    {"tag_name": "v99.0.0", "draft": True, "prerelease": False},
                    {"tag_name": "v98.0.0", "draft": False, "prerelease": True},
                    {"tag_name": "v97.0.0-rc.1", "draft": False, "prerelease": False},
                    {"tag_name": "v1.0.0", "draft": False, "prerelease": False},
                ]
                later_page = [{"tag_name": published, "draft": False, "prerelease": False}]
                pages = json.dumps(records) + "\n" + json.dumps(later_page)
                calls = self.step(UPLOAD, TAG=tag, RELEASES=pages)
                self.assertIn(f"release upload {tag}", calls)
                self.assertIn(f"make_latest={str(expected).lower()}", calls)

    def test_resuming_an_older_draft_does_not_promote_it(self):
        draft = {"tag_name": TAG, "draft": True, "prerelease": False, "id": 17,
                 "name": f"neo-rs {TAG} (run 321)"}
        published = {"tag_name": "v1.3.1", "draft": False, "prerelease": False}
        calls = self.step(UPLOAD, GITHUB_RUN_ATTEMPT="2", RELEASES=json.dumps([published, draft]))
        self.assertNotIn("POST", calls)
        self.assertIn("release upload", calls)
        self.assertIn("make_latest=false", calls)

    def test_incomplete_release_listing_stops_before_writing(self):
        for failure in ({"FAIL_AT": "releases"}, {"RELEASES": ""}, {"RELEASES": "{}"},
                        {"RELEASES": "[]\ninvalid"}, {"RELEASES": '[{"tag_name":"v1.3.1"}]'}):
            with self.subTest(failure=failure):
                calls = self.step(UPLOAD, success=False, **failure).splitlines()
                self.assertEqual(calls, ["api --paginate repos/test/repo/releases?per_page=100"])

    def test_failed_publish_resumes_only_its_own_draft(self):
        title = f"neo-rs {TAG} (run 321)"
        for fail in ("upload", "patch"):
            calls = self.step(UPLOAD, FAIL_AT=fail, success=False)
            self.assertIn(f"name={title}", calls)
            self.assertEqual("PATCH" in calls, fail == "patch")
        draft = json.dumps([{"tag_name": TAG, "draft": True, "name": title, "id": 17}])
        self.step(UPLOAD, RELEASES=draft, success=False)
        retry = {"RELEASES": "[]\n" + draft, "GITHUB_RUN_ATTEMPT": "2"}
        calls = self.step(UPLOAD, **retry)
        self.assertNotIn("POST", calls)
        self.assertIn("--clobber", calls)
        self.assertLess(calls.index("release upload"), calls.index("PATCH"))
        self.assertIn(f"releases/17 -f name=neo-rs {TAG} -F draft=false", calls)
        self.assertIn("make_latest=true", calls)
        self.assertIn("make_latest=false", self.step(UPLOAD, GITHUB_EVENT_NAME="workflow_dispatch"))
        self.step(UPLOAD, **retry, STILL_DRAFT="true", success=False)
        for event in ("push", "workflow_dispatch"):
            calls = self.step(UPLOAD, **retry, GITHUB_RUN_ID="322", GITHUB_EVENT_NAME=event, success=False)
            self.assertEqual(len(calls.splitlines()), 1)
        self.step(UPLOAD, RELEASES=draft + "\n" + draft, GITHUB_RUN_ATTEMPT="2", success=False)

    def test_only_manual_backfill_can_replace_published_assets(self):
        release = json.dumps([{"tag_name": TAG, "draft": False, "prerelease": True, "id": 17}])
        self.assertEqual(len(self.step(UPLOAD, RELEASES=release).splitlines()), 1)
        calls = self.step(UPLOAD, RELEASES=release, GITHUB_EVENT_NAME="workflow_dispatch")
        self.assertIn("release upload", calls)
        self.assertIn("--clobber", calls)
        self.assertNotIn("PATCH", calls)
        self.assertNotIn("POST", calls)


if __name__ == "__main__":
    unittest.main()
