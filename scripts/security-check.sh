#!/usr/bin/env bash
# Local source checks and focused Rust regressions. For dependency policy,
# use the separate "deny" lane of scripts/verify-local.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "=========================================="
echo "Neo-RS Security Check"
echo "=========================================="

ERRORS=0
WARNINGS=0

error() { echo "[ERROR] $1"; ((ERRORS++)) || true; }
warn() { echo "[WARN] $1"; ((WARNINGS++)) || true; }
success() { echo "[OK] $1"; }

# Cargo accepts filters that select zero tests. Require the exact test to run.
check_test() {
    local output
    if output=$(cargo test --locked -p "$1" --lib "$2" -- --exact --format pretty) &&
        grep -Fq "test $2 ... ok" <<<"$output"; then
        success "$2"
    else
        printf '%s\n' "$output"
        error "$2 failed or did not run"
    fi
}

echo ""
echo "1. Wallet key generation..."
echo "--------------------------------------------------"

if grep -q "thread_rng" neo-wallets/src/key_pair.rs; then
    error "Found thread_rng in key_pair.rs"
elif [[ $? -eq 1 ]]; then
    success "No thread_rng reference in key_pair.rs"
else
    error "Cannot read neo-wallets/src/key_pair.rs"
fi
check_test neo-wallets key_pair::tests::test_key_pair_generation

echo ""
echo "2. Checking the VM integer size limit..."
echo "----------------------------------------"

check_test neo-vm abi::stack_value::tests::integers_convert_through_the_shared_size_limit

echo ""
echo "3. Counting VM source lines containing unsafe..."
echo "---------------------------------------"

if UNSAFE_COUNT=$( { grep -r --include="*.rs" "unsafe" neo-vm/src || [[ $? -eq 1 ]]; } | wc -l); then
    echo "$UNSAFE_COUNT matching lines in neo-vm/src (including comments)"
    if [ "$UNSAFE_COUNT" -gt 50 ]; then
        warn "More than 50 matching lines"
    fi
else
    error "Cannot read neo-vm/src"
fi

echo ""
echo "4. Verifying compilation..."
echo "---------------------------"

if cargo check --locked -p neo-node --quiet; then
    success "Compilation passed"
else
    error "Compilation failed"
fi

echo ""
echo "=========================================="
echo "Summary: Errors=$ERRORS, Warnings=$WARNINGS"
echo "=========================================="

if [ $ERRORS -gt 0 ]; then
    echo "FAILED"
    exit 1
else
    echo "PASSED"
    exit 0
fi
