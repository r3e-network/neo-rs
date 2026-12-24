# Contributing to neo-rs

Thanks for helping improve the Neo Rust node implementation. This guide will help you get started with contributing to the project.

## Table of Contents

- [Getting Started](#getting-started)
- [Development Setup](#development-setup)
- [Workflow](#workflow)
- [Code Standards](#code-standards)
- [Testing](#testing)
- [Documentation](#documentation)
- [Pull Request Process](#pull-request-process)
- [Communication](#communication)
- [Security](#security)

## Getting Started

### Finding Work

- **Good First Issues**: Look for issues labeled `good-first-issue` in the GitHub issue tracker
- **Help Wanted**: Issues labeled `help-wanted` are ready for community contributions
- **Documentation**: Improvements to docs, examples, and guides are always welcome
- **Testing**: Adding test coverage, especially for edge cases and protocol compliance

### Before You Start

1. Read the [Architecture Guide](ARCHITECTURE.md) to understand the codebase structure
2. Review the [Style Guide](docs/STYLE.md) for code organization and naming conventions
3. Check existing issues and PRs to avoid duplicate work
4. For large features, open an issue first to discuss the approach

## Development Setup

### Prerequisites

- **Rust**: 1.100.0, pinned by `rust-toolchain.toml`. Install [rustup](https://rustup.rs/);
  it selects the pinned toolchain automatically inside the repository. See
  [docs/TOOLCHAIN.md](docs/TOOLCHAIN.md) for the toolchain and lint policy.

- **C toolchain**: used to compile `libmdbx` (via `neo-storage`) and `blst`
  from source; no system database package is needed.
  ```bash
  # Debian/Ubuntu
  sudo apt-get install build-essential clang cmake

  # macOS
  xcode-select --install

  # Windows: Visual Studio Build Tools with the C/C++ workload (MSVC).
  ```

- **Git**: For version control

### Clone and Build

```bash
# Fork the repository on GitHub, then clone your fork
git clone https://github.com/YOUR_USERNAME/neo-rs.git
cd neo-rs

# Add upstream remote
git remote add upstream https://github.com/r3e-network/neo-rs.git

# Build with default features (faster for development)
cargo build

# Build with full features (includes MDBX backend)
cargo build --features full

# Build release version
cargo build --release --features full
```

### Build Features

The project uses Cargo features to enable optional functionality:

- `full`: Enables MDBX storage backend and full node feature set (recommended for production configs)
- `tee`: Trusted Execution Environment support
- `hsm`: Hardware Security Module support
- `runtime`: VM runtime features (used in neo-core tests)
- `server`: RPC server features (used in neo-rpc tests)

For development, the default feature set is usually sufficient. Use `--features full` when testing with production configurations.

## Workflow

### 1. Create a Branch

Always create a feature branch from the latest `main`:

```bash
# Update your local main
git checkout main
git pull upstream main

# Create a feature branch
git checkout -b feature/your-feature-name
# or for bug fixes
git checkout -b fix/issue-description
```

Branch naming conventions:
- `feature/description` - New features
- `fix/description` - Bug fixes
- `docs/description` - Documentation changes
- `refactor/description` - Code refactoring
- `test/description` - Test additions or improvements

### 2. Make Changes

- Keep commits focused and atomic
- Write clear commit messages (see [Commit Messages](#commit-messages))
- Add tests for new functionality
- Update documentation as needed

### 3. Commit Messages

Follow this format for commit messages:

```
<type>(<scope>): <subject>

<body>

<footer>
```

**Types**:
- `feat`: New feature
- `fix`: Bug fix
- `docs`: Documentation changes
- `style`: Code style changes (formatting, no logic change)
- `refactor`: Code refactoring
- `test`: Adding or updating tests
- `chore`: Maintenance tasks, dependency updates

**Examples**:
```
feat(rpc): add rate limiting to JSON-RPC endpoints

Implement token bucket rate limiting using the governor crate.
Default limit is 100 requests per minute per IP.

Closes #123

---

fix(consensus): prevent duplicate change view messages

Add deduplication check before broadcasting ChangeView.
Resolves issue where nodes would spam the network during
view changes.

Fixes #456
```

### 4. Keep Your Branch Updated

Regularly sync with upstream to avoid conflicts:

```bash
git fetch upstream
git rebase upstream/main

# If conflicts occur, resolve them and continue
git add .
git rebase --continue
```

### 5. Run Pre-PR Checks

Before opening a PR, ensure all checks pass locally:

```bash
# Format code
cargo fmt --all

# Run linter
cargo clippy --workspace --all-targets -- -D warnings

# Run tests
cargo test --workspace

# Run full-feature neo-node tests
cargo test -p neo-node --features full,ai-first,tee,enterprise --bins

# Run workspace doctests
cargo test --workspace --doc

# Check documentation builds
cargo doc --workspace --no-deps

# If you modified Docker files
docker build -t neo-rs-test .
docker compose config
```

### 6. Protocol Compliance (if applicable)

If your changes affect protocol behavior, run differential parity and vector checks against Neo N3 v3.11.6:

```bash
# Run NeoVM vector regression corpus
cargo test -p neo-vm --test vm_vector_regression

# Run block/native execution parity tests
cargo test -p neo-execution

# Run C# v3.11.6 differential parity suite
python tools/parity-oracle/run_parity_suite.py --suite all --release
```

## Code Standards

### Style

- Use `cargo fmt` for consistent formatting
- Follow Rust naming conventions (snake_case for functions/variables, PascalCase for types)
- Keep line length under 100 characters where practical
- Prefer explicit types when they improve readability

### Best Practices

- **Error Handling**: Use `Result` types, avoid panics in library code
- **Documentation**: Public APIs must have doc comments with examples
- **Safety**: Avoid `unsafe` unless necessary; document safety invariants
- **Performance**: Profile before optimizing; document performance-critical sections
- **Dependencies**: Minimize new dependencies; prefer workspace-shared versions

### Architecture Guidelines

- **Layered Architecture**: Respect dependency boundaries enforced by `tests/tests/layer_boundary_tests` (see [ARCHITECTURE.md](ARCHITECTURE.md)):
  - **L0 Foundation**: `neo-primitives`, `neo-cryptography`
  - **L1 Protocol**: `neo-protocol`
  - **L2 Core Kernel**: `neo-mpt`, `neo-storage`, `neo-vm`, `neo-execution`
  - **L3 Services**: `neo-p2p`, `neo-neofs`, `neo-oracle`, `neo-light-client`, `neo-web`, `neo-rpc-server`, `neo-system`, `neo-wallets`, `neo-keystore`, `neo-consensus`
  - **L4 Daemon & Tools**: `neo-probe`, `neo-node`, `tools/*`

**Never introduce circular dependencies between crates.**

### Code Comments

- Add comments for non-obvious behavior, algorithms, or protocol requirements
- Reference C# implementation when maintaining compatibility: `// Matches C# Neo.csproj: ClassName.Method`
- Document assumptions and invariants
- Avoid restating what the code already says

## Testing

### Running Tests

```bash
# All workspace tests
cargo test --workspace

# Specific crate
cargo test -p neo-core

# Specific test
cargo test -p neo-vm test_name

# With output
cargo test -- --nocapture

# Integration tests
cargo test --workspace --test integration_test_name

# Everything CI checks on a push, then the lanes CI does not run any more
scripts/verify-local.ps1            # PowerShell
scripts/verify-local.sh             # bash
scripts/verify-local.ps1 miri coverage features
scripts/verify-local.sh all
```

Every CI job has to finish within fifteen minutes, so CI runs the quick checks only:
format, clippy, the workspace tests, the check with the latest stable toolchain, the
dependency policy and the protocol parity checks. The feature matrix, the tests behind
a feature, Miri, coverage, the benchmark gate and fuzzing run on the machine that
made the change with `scripts/verify-local` (the lanes are listed at the top of the
script). Run the lanes your change touches before you push.

### Test Categories

1. **Unit Tests**: Test individual functions and modules
   - Located in `#[cfg(test)] mod tests` within source files
   - Focus on edge cases and error conditions

2. **Integration Tests**: Test crate interactions
   - Located in `tests/` directory
   - Test public API behavior

3. **Protocol Tests**: Ensure C# v3.11.3 compatibility
   - Located in `neo-vm/tests/`, `neo-execution/`, and `vectors/`
   - Validate serialization, gas costs, and execution results

4. **Differential Parity Oracle**: Located in `tools/parity-oracle`
   - Exercises 24,409+ opcodes, syscalls, and native contract cases against C# v3.11.3 and NeoGo v0.124.0

### Writing Tests

- Test new features and bug fixes
- Include both success and failure cases
- Use descriptive test names: `test_transfer_with_insufficient_balance_fails`
- Use `#[should_panic]` sparingly; prefer `assert!(result.is_err())`

Example:
```rust
#[test]
fn test_uint256_from_hex_valid() {
    let hex = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
    let result = UInt256::from_hex(hex);
    assert!(result.is_ok());
    assert_eq!(result.unwrap().to_string(), hex);
}

#[test]
fn test_uint256_from_hex_invalid_length() {
    let hex = "0x1234";
    let result = UInt256::from_hex(hex);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ParseError::InvalidLength));
}
```

## Documentation

### Code Documentation

All public APIs require documentation:

```rust
/// Converts a hexadecimal string to a UInt256.
///
/// # Arguments
///
/// * `hex` - A hexadecimal string with optional "0x" prefix
///
/// # Returns
///
/// Returns `Ok(UInt256)` on success, or `Err(ParseError)` if the input is invalid.
///
/// # Examples
///
/// ```
/// use neo_primitives::UInt256;
///
/// let hash = UInt256::from_hex("0x1234...").unwrap();
/// ```
///
/// # Errors
///
/// Returns `ParseError::InvalidLength` if the hex string is not 64 characters.
/// Returns `ParseError::InvalidCharacter` if the string contains non-hex characters.
pub fn from_hex(hex: &str) -> Result<Self, ParseError> {
    // Implementation
}
```

### Documentation Files

When adding features that affect users, update:

- **README.md**: For user-facing features, configuration changes
- **CHANGELOG.md**: For all behavior changes, new features, bug fixes
- **ARCHITECTURE.md**: For structural changes
- **docs/**: For detailed guides (RPC_USAGE.md, DEPLOYMENT.md, OPERATIONS.md, etc.)

### Examples

Add examples to `examples/` directory for common use cases:

```rust
// neo-core/examples/verify_transaction.rs
use neo_core::*;

fn main() {
    // Example code demonstrating transaction verification
}
```

## Pull Request Process

### Before Opening a PR

1. ✅ Run all pre-PR checks (formatting, linting, tests)
2. ✅ Update CHANGELOG.md with your changes
3. ✅ Update documentation if behavior changes
4. ✅ Ensure your branch is up to date with main
5. ✅ Write a clear PR description

### PR Template

Use this template for your PR description:

```markdown
## Description

Brief description of what this PR does and why.

## Changes

- List of specific changes made
- Another change
- Third change

## Testing

- [ ] Unit tests added/updated
- [ ] Integration tests pass
- [ ] Protocol compatibility verified (if applicable)
- [ ] Manual testing performed

## Checklist

- [ ] Code formatted with `cargo fmt`
- [ ] Lints pass with `cargo clippy`
- [ ] Tests pass with `cargo test --workspace`
- [ ] Documentation updated
- [ ] CHANGELOG.md updated

## Related Issues

Closes #123
Relates to #456

## Breaking Changes

None / List any breaking changes and migration path
```

### PR Guidelines

- **Title**: Clear and concise (e.g., "feat(rpc): add rate limiting to endpoints")
- **Size**: Keep PRs focused; break large changes into smaller PRs
- **Description**: Explain what, why, and how
- **Testing**: Describe what testing was done
- **Screenshots**: Include for UI changes (CLI output, logs, etc.)
- **Breaking Changes**: Clearly document any breaking changes

### Review Process

1. **Automated Checks**: CI must pass (formatting, linting, tests, compatibility)
2. **Code Review**: Maintainers will review your code
3. **Feedback**: Address review comments promptly
4. **Approval**: At least one maintainer approval required
5. **Merge**: Maintainers will merge approved PRs

### After Merge

- Delete your feature branch
- Update your local main: `git pull upstream main`
- Close any related issues if not auto-closed

## Communication

### Channels

- **GitHub Issues**: Bug reports, feature requests, questions
- **Pull Requests**: Code review and discussion
- **Discussions**: General questions and community discussions

### Issue Templates

Use the appropriate template when creating issues:

- **Bug Report**: For reporting bugs
- **Feature Request**: For suggesting new features
- **Question**: For asking questions

### PR Communication

- **Be Clear**: Clearly describe assumptions and open questions
- **Link Issues**: Reference related issues and PRs
- **User Impact**: Describe how changes affect users
- **Be Responsive**: Respond to review comments in a timely manner
- **Be Respectful**: Follow the code of conduct

## Security

### Reporting Vulnerabilities

**Do NOT open public issues for security vulnerabilities.**

Follow the process in [SECURITY.md](SECURITY.md):

- Email: `security@r3e.network`
- Include clear description, reproduction steps, and proof-of-concept
- We will acknowledge within 5 business days

### Security Best Practices

- Never commit secrets, keys, or credentials
- Use `zeroize` for sensitive data in memory
- Validate all external inputs
- Follow Rust safety guidelines
- Run security checks: `bash scripts/security-check.sh`

## Additional Resources

### Documentation

- [Architecture Guide](ARCHITECTURE.md) - System architecture and design
- [Style Guide](docs/STYLE.md) - Code organization and conventions
- [RPC Hardening](docs/RPC_HARDENING.md) - JSON-RPC security and reverse-proxy configuration
- [Deployment Guide](docs/DEPLOYMENT.md) - Production deployment
- [Operations Guide](docs/OPERATIONS.md) - Maintenance and operations
- [Three-Way Parity Audit](docs/THREE_WAY_PARITY_AUDIT.md) - C# v3.11.3 and NeoGo v0.124.0 parity reference

### Scripts

Helpful scripts in `scripts/`:

- `verify-protocol-consistency.py` - State-root and RPC differential validation
- `security-check.sh` - Security auditing
- `backup-rocksdb.sh` - Consistent online storage backup of a running node (MDBX snapshot via the admin console; filename retained for compatibility)
- `restore-backup.sh` - Put a storage backup back in place
- `mainnet-full-validation.sh` - Full MainNet validation
- `verify-local.ps1`, `verify-local.sh` - The checks that CI does not run: feature matrix, feature-gated tests, Miri, coverage, benchmarks, fuzzing

### CI Workflows

Located in `.github/workflows/`. Every job is failed when it runs past fifteen minutes,
so a push or a pull request runs the quick gate only; the slower lanes are run with
`scripts/verify-local` before pushing.

- `ci.yml` - Format, clippy, tests, full-feature lane, stable-toolchain check, dependency policy, protocol goldens and surface parity on every push. By hand (`workflow_dispatch`): the libFuzzer smoke
- `formal-verification.yml` - Coq, TLC, and Stateright dBFT model checks, on changes under `formal/` or `neo-consensus/`
- `backup-drill.yml` - Storage snapshot tests and an end-to-end backup / restore drill, on changes to the backup code
- `benchmark-regression.yml` - The benchmark gate, by hand
- `mainnet-validation.yml` - State-root differential against C# on a self-hosted runner, by hand
- `release.yml` - The `v*` tag build that publishes the image

### Key Concepts

- **Neo N3**: Neo blockchain version 3
- **C# Parity**: Byte-for-byte compatibility with official C# v3.11.3 implementation
- **Protocol Version**: Targeting C# Neo v3.11.3 with NeoVM v3.11.3 (`HfAspidochelone` through `HfJackalope`); see `docs/THREE_WAY_PARITY_AUDIT.md`.
- **Native Contracts**: Built-in smart contracts (GasToken, NeoToken, ContractManagement, PolicyContract, etc.)
- **dBFT**: Delegated Byzantine Fault Tolerance consensus

## Release Notes

When your PR is merged, it should be documented in `CHANGELOG.md` under the "Unreleased" section. Changes are categorized as:

- **Added**: New features
- **Changed**: Changes to existing functionality
- **Deprecated**: Features that will be removed
- **Removed**: Removed features
- **Fixed**: Bug fixes
- **Security**: Security improvements

## License

By contributing to neo-rs, you agree that your contributions will be licensed under the MIT License.

---

Thank you for contributing to neo-rs! Your efforts help build a robust Rust implementation of the Neo blockchain.
