## Summary

Describe the observed problem and the expected behavior. Link the relevant issue.

## Checks

- [ ] Run `cargo fmt --all --check`.
- [ ] Run `cargo clippy --locked --workspace --all-targets --profile test -- -D warnings`.
- [ ] Run `cargo test --locked --workspace`.
- [ ] Include focused regression results and call out skipped checks.

## Operator impact

- [ ] Update the changelog and relevant guides for configuration, CLI or behavior changes.
- [ ] Describe data compatibility and recovery for storage or deployment changes.
- [ ] For protocol changes, cover replay before, at and after activation.
- [ ] Review security implications. Use [private reporting](../SECURITY.md) for sensitive issues.
