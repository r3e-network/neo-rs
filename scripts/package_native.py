"""Build one native release archive from an explicit list of public inputs.

Run from the repository root. The release workflow also uses this script from
its own revision when backfilling tags that predate the packaging tool.
"""

import argparse
import hashlib
import os
import re
import tarfile
import tempfile
import zipfile
from pathlib import Path

TOOLS = ("neo-node", "neo-anvil", "neo-validator")
OPERATOR_FILES = (
    "config/mainnet-full-validation.toml",
    "docs/AGENT_GUIDE.md",
    "docs/CLI_USAGE.md",
    "docs/COUNCIL.md",
    "docs/DEPLOYMENT.md",
    "docs/DEVNET.md",
    "docs/EXCHANGE_DEPLOYMENT.md",
    "docs/EXCHANGE_INTEGRATION.md",
    "docs/METRICS.md",
    "docs/MONITORING.md",
    "docs/NCSP_INDEX_PROOFS.md",
    "docs/NODE_ROLES.md",
    "docs/OPERATIONS.md",
    "docs/RPC_HARDENING.md",
    "docs/SYSTEM_INTEGRATION.md",
    "docs/UPGRADE_GUIDE.md",
    "docs/admin-console.md",
    "docs/fast-sync.md",
    "docs/ncsp-modules.md",
    "docs/ncsp-signing.md",
    "docs/ncsp-v3.md",
    "scripts/agent_consensus.py",
    "scripts/agent_council.py",
    "scripts/agent_monitor.py",
    "scripts/agent_outbox.py",
    "scripts/agent_receipt.py",
    "scripts/agent_scan.py",
    "scripts/backup-rocksdb.sh",
    "scripts/restore-backup.sh",
    "scripts/rolling-upgrade.sh",
    "deployment/exchange/.env.example",
    "deployment/exchange/.gitignore",
    "deployment/exchange/compose.agent.yml",
    "deployment/exchange/compose.monitoring.yml",
    "deployment/exchange/docker-compose.yml",
    "deployment/exchange/exchange.toml",
    "deployment/exchange/monitoring/README.md",
    "deployment/exchange/monitoring/alerts.test.yml",
    "deployment/exchange/monitoring/alerts.yml",
    "deployment/exchange/monitoring/dashboards/exchange.json",
    "deployment/exchange/monitoring/prometheus.yml",
    "deployment/k8s/README.md",
    "deployment/k8s/config.toml",
    "deployment/k8s/kustomization.yaml",
    "deployment/k8s/service.yaml",
    "deployment/k8s/single-node.yaml",
    "deployment/k8s/statefulset.yaml",
    "deployment/neofs/neofs-storage.toml",
    "deployment/systemd/neo-node.service",
    "deployment/windows/install-service.ps1",
    "monitoring/grafana/dashboards.yml",
    "monitoring/grafana/datasources.yml",
)


def inputs(bin_dir, ext, legacy):
    entries = {tool + ext: bin_dir / (tool + ext) for tool in TOOLS}
    entries["LICENSE"] = Path("LICENSE")
    entries["config/config.example.toml"] = Path("config/config.example.toml")
    readme = Path("README.native.md")
    entries["README.md"] = Path("README.md") if legacy and not readme.exists() else readme
    verifier = Path("zkvm/sp1/verify_ncsp.py")
    if not legacy or verifier.exists():
        entries["scripts/verify_ncsp.py"] = verifier
    # Old releases shipped just the binaries, license, README and config.
    if not legacy or Path("docs/AGENT_GUIDE.md").exists() or Path("scripts/agent_monitor.py").exists():
        for name in OPERATOR_FILES:
            if not legacy or Path(name).exists():
                entries[name] = Path(name)
    # Windows may spell the checkout root using a short (8.3) directory name.
    # Resolve the root once, then reject redirects within our inputs.
    root = Path.cwd().resolve()
    for path in entries.values():
        if path.resolve() != root / path or not path.is_file() or not path.stat().st_size:
            raise SystemExit(f"Missing, empty or linked package input: {path}")
    return entries


def tar_metadata(info):
    info.uid = info.gid = 0
    info.uname = info.gname = ""
    info.mode = 0o755 if Path(info.name).name in TOOLS or info.name.endswith(".sh") else 0o644
    return info


def package(tag, target, bin_dir, legacy):
    if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*", target):
        raise SystemExit("Invalid native target")
    if not re.fullmatch(r"(?:dev-[a-f0-9]+|v[0-9][a-zA-Z0-9.+-]*)", tag):
        raise SystemExit("Invalid archive tag")
    windows = "-windows-" in target
    entries = inputs(bin_dir or Path("target") / target / "release", ".exe" if windows else "", legacy)
    name = f"neo-rs-{tag}-{target}"
    dist = Path("dist")
    dist.mkdir(exist_ok=True)
    # Never collect a staging directory. It may contain old builds or private
    # operator settings. Leave the previous archive intact on a packaging error.
    with tempfile.TemporaryDirectory(dir=dist) as work:
        archive = Path(work) / (name + (".zip" if windows else ".tar.gz"))
        if windows:
            # Clamp only out-of-range ZIP metadata, e.g. epoch-dated source tarballs.
            with zipfile.ZipFile(
                archive, "w", compression=zipfile.ZIP_DEFLATED, strict_timestamps=False
            ) as out:
                for relative, source in entries.items():
                    out.write(source, f"{name}/{relative}")
        else:
            with tarfile.open(archive, "w:gz", compresslevel=6) as out:
                for relative, source in entries.items():
                    out.add(source, arcname=f"{name}/{relative}", recursive=False, filter=tar_metadata)
        with archive.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        record = f"{digest}  {archive.name}\n"
        sidecar = archive.with_name(archive.name + ".sha256")
        sidecar.write_bytes(record.encode("ascii"))
        os.replace(archive, dist / archive.name)
        os.replace(sidecar, dist / sidecar.name)
        print(record, end="")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--bin-dir", type=Path)
    parser.add_argument("--legacy", action="store_true", help="backfill a tag without its own packager")
    args = parser.parse_args()
    if args.legacy and Path("scripts/package_native.py").exists():
        parser.error("The current checkout requires the complete release file list")
    package(args.tag, args.target, args.bin_dir, args.legacy)


if __name__ == "__main__":
    main()
