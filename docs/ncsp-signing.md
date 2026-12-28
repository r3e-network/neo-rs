# NCSP package signing

`neo-node ncsp` creates an `ML-DSA-65` operator key, signs NCSP packages
and fast-sync catalogs, and verifies detached signatures. These commands
exit without opening the node's chain store. Use an operator key dedicated
to snapshot publication. Wallets, validator keys and local consensus
signing state stay on their original hosts.

## What the signature covers

A detached signature authenticates the exact package or catalog bytes.
`ncsp verify` does not import the file or check the network, state root or
index coverage. A package and a catalog use distinct message prefixes.

| Object | Signed message |
| --- | --- |
| Package | `neo-ncsp-v1-sha256:` followed by the SHA-256 digest of the file |
| Catalog | `neo-ncsp-catalog-v1-sha256:` followed by the SHA-256 digest of the exact JSON bytes |

The detached envelope is `NMS1` version 1, exactly 5,269 bytes.
The envelope version is independent of the NCSP container version.

`magic(4)="NMS1" | version(1)=1 | reserved(3)=0 | pubkey(1952) | sig(3309)`

| Import mode | Trust decision |
| --- | --- |
| Compact v3 | Pin the operator key in `NEO_NCSP_ML_DSA_PUBKEY` for your own packages. Without a pin, production import uses the published MainNet key. |
| Indexed v4 | Explicitly supply `NEO_NCSP_ML_DSA_PUBKEY` and `--trust-ncsp-indexes` or its profile equivalent. This authorizes the operator to attest to history such as receipt and transfer indexes. There is no implicit key selection for v4. |
| Legacy v2 | Only the [single default MainNet checkpoint](fast-sync.md#single-mainnet-v2-exception) with the original publisher key, length, digest and height is eligible. Signing another v2 file cannot make it importable. |

Import also checks independent RPC commitments and witnesses. A valid
operator signature cannot replace them and provides no zero-knowledge proof
that the source retained or executed every historical transaction.

For indexed v4 packages, [`neo-node ncsp inspect`](NCSP_INDEX_PROOFS.md)
also checks record structure and can require an independently pinned
logical `snapshot_id` with `--expect-id`. For a byte-for-byte match, add
`--expect-sha256 HEX` to the inspection. To import the exact reviewed file,
use its [`package_sha256`](fast-sync.md#pin-the-approved-v4-file) with
`--ncsp-package-sha256`. This digest covers the package file alone.

## Key file

`neo-node ncsp keygen` writes these fields to a JSON key file.

| Field | Meaning |
| --- | --- |
| `format` | `neo-ncsp-mldsa65-v1` |
| `algorithm` | `ML-DSA-65` |
| `public_key` | 1,952-byte verifying key, hex |
| `seed` | 32-byte signing seed, hex, present only when the file is not encrypted |
| `kdf` / `n` / `r` / `p` / `salt` / `nonce` / `ciphertext` | Present when the seed is encrypted with scrypt and AES-256-GCM |

For an encrypted key, provide `--password-file` or
`NEO_NCSP_SIGNING_PASSWORD`. The file takes precedence. Without a password,
`keygen` writes a plaintext seed. Prepare a private directory and a
nonempty, protected password file before running the example. Use a secret
manager or your normal secure provisioning process. The command never
prints the seed. Unix key files use mode `0600`. On Windows, restrict access
to the directory and both files using the signing account's ACL.

`keygen` refuses to overwrite an existing file unless `--force` is set.
Keep the existing key for subsequent exports from the same operator.

## Commands

### Signing host

The examples assume `neo-node` on `PATH`. Run key generation once. Save
only the public key output from `pubkey` as a single line of hex.

```bash
neo-node ncsp keygen --out ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
neo-node ncsp pubkey --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass > ./operator.pub
```

After [compact export](ncsp-v3.md#operator-commands) or
[indexed export](fast-sync.md#restore-role-indexes-with-ncsp-v4), sign the
finished file. Substitute `./exchange.ncsp` for `./chain-v3.ncsp` to sign
the indexed example. A new export to the same path needs a new signature.

```bash
neo-node ncsp sign --package ./chain-v3.ncsp \
  --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
neo-node ncsp verify --package ./chain-v3.ncsp --pubkey "$(cat ./operator.pub)"
```

For a catalog, update paths, heights and checksums to match the finished
packages first. Sign the final JSON bytes, including any whitespace.
A local file import skips the catalog and still checks the package and RPC evidence.

```bash
neo-node ncsp sign-catalog --catalog ./config.json \
  --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
neo-node ncsp verify-catalog --catalog ./config.json --pubkey "$(cat ./operator.pub)"
```

`sign` and `sign-catalog` append `.sig` to the full filename by default.
`--output` selects another output path. The standalone verification commands
accept `--sig` for such paths. For import, place the sidecar at the expected
name, e.g. `chain-v3.ncsp.sig` beside `chain-v3.ncsp`.

### Receiving host

Obtain `operator.pub` through a trusted channel independent of the
download. Compare it with the operator's approved key. Never take the key
from an unverified sidecar as the trust decision. The expected public key
is 3,904 hex characters. Standalone `verify` and `verify-catalog` require
`--pubkey` or `NEO_NCSP_ML_DSA_PUBKEY`, including when verifying a release
that would use a built-in import key.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
neo-node ncsp verify --package ./chain-v3.ncsp
```

In PowerShell, set the same process environment variable and use the
installed binary, or `.\neo-node.exe` from the extracted package directory.

```powershell
$env:NEO_NCSP_ML_DSA_PUBKEY = (Get-Content -Raw .\operator.pub).Trim()
.\neo-node.exe ncsp verify --package .\chain-v3.ncsp
```

A one-off `--pubkey` passed to `verify` does not configure a later import.
Keep the pin in the import shell, configure independent reference RPCs
and follow the [bootstrap guide](fast-sync.md#signature-and-rpc-checks).
The published NCSP catalog requires `config.json.sig`. Custom non-NGD
catalogs require their own sidecar when the key is explicitly pinned.
Ordinary NGD block archive catalogs use checksums. With `trust_indexes`,
every catalog URL requires a sidecar signed by the same explicitly pinned
operator as the v4 package. The full entry and selected package must
both start at height zero.

## Tests

`ncsp_signing_keyfile_sign_and_verify_round_trip` generates a key, signs a package and a catalog, and checks that a one-byte package change fails verification. Encrypted key files must reject a missing or wrong password.
