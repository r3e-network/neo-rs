# Windows setup for the formal checks

The [verification workflow](../../.github/workflows/formal-verification.yml)
uses Ubuntu 24.04. On Windows, use a Linux shell in WSL for the Bash drivers
or run the workflow on the intended revision. The native node archive does
not include the models.

In a source checkout, run these checks from the repository root in WSL.

```bash
python3 --version
coqc --version
command -v coqchk
java -version
command -v sha256sum
```

For Coq, follow the [local checks](QUICKSTART.md#run-the-coq-checks-locally).
For TLC, use the workflow's Java 21 setup and matching `tla2tools.jar`.
Verify its SHA-256 against the value pinned in that revision of the workflow.
Use [the TLC driver](TLAPLUS-RUN-GUIDE.md) with a Linux path for the JAR.

The [Windows installation notes](../archive/formal-verification/INSTALLATION-GUIDE-WINDOWS.md)
in the archive refer to an earlier local setup.
