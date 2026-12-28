#!/bin/bash
# Run the Criterion payload suite. Pass --profile-time=5 to sample under a profiler.

set -euo pipefail
cd "$(dirname "$0")/../.."

cargo bench --locked -p neo-benches --bench payload_serialization -- "$@"
