# C# NeoVM comparison runner

This tool runs the [shared vectors](../../vectors/vm/diff-vectors.json) on a
bare NeoVM engine. The [project](csharp-vm-runner.csproj) targets .NET 10
and pins Neo and Neo.VM to the 3.10.1 comparison baseline. The vectors cover
VM execution without node services, storage or host syscalls.

From a source checkout, use a .NET 10 SDK with access to the pinned NuGet
packages. To compare against the [Rust runner](../../neo-rpc-server/examples/vm_diff_runner.rs),
also provide the workspace Rust toolchain and Python 3. Run from the repository
root in Bash.

```bash
(
  set -eu
  out="$(mktemp -d)"
  echo "Comparison files in $out"
  vectors="$PWD/vectors/vm/diff-vectors.json"
  dotnet run --project tools/csharp-vm-runner -- "$vectors" "$out/csharp.json"
  cargo run --locked -p neo-rpc-server --example vm_diff_runner -- "$vectors" "$out/rust.json"
  python3 scripts/vm-diff.py "$out/rust.json" "$out/csharp.json" --report "$out/report.json"
)
```

The [comparator](../../scripts/vm-diff.py) returns 0 for matching outputs,
1 for differences and 2 for invalid input or usage. Check the vector count
and investigate any `harness_error` before using the comparison as evidence.

On Windows, use a regular PowerShell session under your own account.
`dotnet --list-sdks` shows the available SDKs. To diagnose package restore
separately, run `dotnet restore tools/csharp-vm-runner` from the repository
root. If NuGet cannot locate the profile, reopen a shell with the current
user's profile loaded and check the user's NuGet configuration. The runner
requires no machine-wide environment overrides.
