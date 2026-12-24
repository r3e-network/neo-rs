# NCSP package signing

The NCSP signing system creates an `ML-DSA-65` operator key, signs `.ncsp` packages and fast-sync catalogs, and verifies those detached signatures. The `.ncsp` wire format stays unchanged. Signatures live in sidecar files. Implementation modules are listed in [ncsp-modules.md](ncsp-modules.md).

## Overview

Import of an `NCSP v2` package requires a valid `<package>.ncsp.sig`. The verifying key is `NEO_NCSP_ML_DSA_PUBKEY` when that variable is set, otherwise the published MainNet key. This tool is the operator path that produces the key and signature files.

The signed message is domain-separated:

- package: `neo-ncsp-v1-sha256:` followed by the SHA-256 of the package bytes
- catalog: `neo-ncsp-catalog-v1-sha256:` followed by the SHA-256 of the catalog JSON

The detached envelope is `NMS1` version 1, exactly 5,269 bytes:

`magic(4)="NMS1" | version(1)=1 | reserved(3)=0 | pubkey(1952) | sig(3309)`

## Key file

`neo-node ncsp keygen` writes a JSON key file:

| Field | Meaning |
| --- | --- |
| `format` | `neo-ncsp-mldsa65-v1` |
| `algorithm` | `ML-DSA-65` |
| `public_key` | 1,952-byte verifying key, hex |
| `seed` | 32-byte signing seed, hex, present only when the file is not encrypted |
| `kdf` / `n` / `r` / `p` / `salt` / `nonce` / `ciphertext` | Present when the seed is encrypted with scrypt and AES-256-GCM |

An encrypted key requires `--password-file` or `NEO_NCSP_SIGNING_PASSWORD`. The command never prints the seed. On Unix the key file is created with mode `0600`. On Windows the operator must restrict the file ACL.

`keygen` refuses to overwrite an existing file unless `--force` is set.

## Commands

```bash
neo-node ncsp keygen --out ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
neo-node ncsp pubkey --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
neo-node ncsp sign --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass --package ./chain.ncsp
neo-node ncsp verify --package ./chain.ncsp --pubkey <3904-hex-chars>
neo-node ncsp sign-catalog --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass --catalog ./config.json
neo-node ncsp verify-catalog --catalog ./config.json --pubkey <3904-hex-chars>
```

`sign` writes `<package>.ncsp.sig` by default. `sign-catalog` writes `<catalog>.sig`. Both writes go through a temporary file and then replace the destination.

`verify` reads `<package>.ncsp.sig` unless `--sig` is set. If `--pubkey` is omitted, it uses `NEO_NCSP_ML_DSA_PUBKEY`.

These commands exit immediately after the signing action. They do not load node configuration or open chain storage.

## Design

The verifying key is stored in the signature envelope and compared with the operator-pinned key. A signature from any other key is rejected. Package signatures and catalog signatures use different domain prefixes, so one cannot be replayed as the other.

The signing seed stays in the key file. Import nodes only need the public key.

## Tests

`ncsp_signing_keyfile_sign_and_verify_round_trip` generates a key, signs a package and a catalog, and checks that a one-byte package change fails verification. Encrypted key files must reject a missing or wrong password.
