"""Print a NeoVM price table from C# prices and the local Rust opcode map."""

import re
import urllib.request
from pathlib import Path

opcode_path = Path(__file__).resolve().parents[1] / "neo-vm/src/vm/opcode.rs"
rust_code = opcode_path.read_text(encoding="utf-8")
opcode_values = {
    name: int(value, 16)
    for name, value in re.findall(r"^\s*([A-Z][A-Z0-9_]*)\s*=\s*(0x[0-9A-Fa-f]+)\s*,", rust_code, re.M)
}
if not opcode_values:
    raise SystemExit(f"no opcodes parsed from {opcode_path}")
url = "https://raw.githubusercontent.com/neo-project/neo/master/src/Neo/SmartContract/ApplicationEngine.OpCodePrices.cs"
with urllib.request.urlopen(url, timeout=30) as response:
    csharp_code = response.read().decode('utf-8')

prices = [0] * 256
for line in csharp_code.split('\n'):
    line = line.strip()
    if line.startswith('[OpCode.') and ']' in line and '=' in line:
        m = re.match(r'\[OpCode\.([A-Z0-9_]+)\]\s*=\s*(.+),', line)
        if m:
            name = m.group(1)
            expr = m.group(2)
            if '<<' in expr:
                parts = expr.split('<<')
                val = int(parts[0].strip()) << int(parts[1].strip())
            else:
                val = int(expr.strip())

            if name in opcode_values:
                prices[opcode_values[name]] = val
            else:
                print(f"// Warning: {name} not found in Rust opcodes")

if not any(prices):
    raise SystemExit("no nonzero prices matched the local opcode map")

out = "        "
for i in range(256):
    out += f"{prices[i]}, "
    if (i + 1) % 30 == 0:
        out += "\n        "
print(out.strip())
