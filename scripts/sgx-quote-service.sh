#!/usr/bin/env bash
# Operator-side SGX quote service driver (strict hardware mode).
#
# Drives the neo-tee per-request quote handshake documented in
# docs/tee-sgx-quote-service.md:
#
#   1. watch <sealed-data-dir>/sgx.quote_request for a 64-byte report data;
#   2. invoke the generator command with the report data as a hex string in $1;
#   3. the generator must write the raw quote bytes (an ECDSA quote v3 whose
#      report_data equals those 64 bytes) to stdout;
#   4. atomically replace <sealed-data-dir>/sgx.quote with the result.
#
# The node re-verifies every quote (DCAP signature, collateral, enclave
# identity), so a broken or malicious generator can only cause failures —
# never acceptance of foreign evidence.
#
# Usage:
#   scripts/sgx-quote-service.sh <sealed-data-dir> <generator-command> [args...]
#
# Example generator contract (pseudo):
#   my-dcap-generator "$hex_report_data" > "$tmp_quote"
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "usage: $0 <sealed-data-dir> <generator-command> [args...]" >&2
    exit 2
fi

sealed_dir=$1
shift
generator=("$@")

request_file=$sealed_dir/sgx.quote_request
quote_file=$sealed_dir/sgx.quote
last_request=""
last_mtime=0

mkdir -p "$sealed_dir"
touch "$request_file"

echo "sgx-quote-service: watching $request_file (generator: ${generator[*]})"

while true; do
    # Read the current request; the node writes exactly 64 bytes and rewrites
    # the file on every request, so trigger on content OR mtime change (a
    # repeated identical request must also regenerate: the node only accepts
    # byte-fresh quotes).
    request=$(xxd -p -c 64 "$request_file" 2>/dev/null || true)
    request_mtime=$(stat -c %Y "$request_file" 2>/dev/null || echo 0)
    if [ -n "$request" ] && { [ "$request" != "$last_request" ] || [ "$request_mtime" != "$last_mtime" ]; }; then
        tmp_quote=$(mktemp "$sealed_dir/.sgx.quote.XXXXXX")
        if "${generator[@]}" "$request" > "$tmp_quote" && [ -s "$tmp_quote" ]; then
            # Atomic replace so the node never observes a partial quote.
            mv -f "$tmp_quote" "$quote_file"
            chmod 600 "$quote_file"
            last_request=$request
            last_mtime=$request_mtime
            echo "sgx-quote-service: served quote for report data $request"
        else
            rm -f "$tmp_quote"
            echo "sgx-quote-service: generator failed for report data $request" >&2
        fi
    fi
    sleep 0.05
done
