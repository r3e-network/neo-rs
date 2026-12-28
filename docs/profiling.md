# Performance Profiling Guide

## Overview

Run the Linux helpers from the repository root with Cargo's default
`target/` directory and native build target. Use a dedicated test store.
Capture the same height range, profile and workload on both builds.
Record the commit, hardware and command line with each capture.

## Prerequisites

### Linux

```bash
# Ubuntu/Debian
sudo apt install linux-tools-common linux-tools-generic heaptrack

# Arch
sudo pacman -S perf heaptrack
```

### Flamegraph Tools

```bash
git clone https://github.com/brendangregg/FlameGraph
export PATH=$PATH:$PWD/FlameGraph
```

## CPU Profiling

### Quick Start

```bash
./scripts/profiling/cpu-profile.sh --network testnet --storage ./target/profile-cpu --no-fast-sync
```

### Manual Profiling

```bash
# Build with debug symbols
CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --locked -p neo-node

# Record with perf
perf record -F 99 -g --call-graph dwarf target/release/neo-node \
  --network testnet --storage ./target/profile-cpu --no-fast-sync

# Generate flamegraph
perf script | stackcollapse-perf.pl | flamegraph.pl > flamegraph.svg
```

## Memory Profiling

### Quick Start

```bash
./scripts/profiling/memory-profile.sh --network testnet --storage ./target/profile-memory --no-fast-sync
```

### Analysis

```bash
heaptrack_gui target/profiling/heaptrack.*.gz
```

## Benchmarking

### Run the payload serialization benchmark

The helper runs the `payload_serialization` Criterion target in `neo-benches`.
Arguments after the script name go to Criterion. For a regression comparison
see [the benchmark guide](BENCHMARK_REGRESSION.md).

```bash
./scripts/profiling/benchmark.sh
```

### View Results

```bash
xdg-open target/criterion/report/index.html
```

## Interpreting Results

### CPU Hotspots

- Wide bars = high CPU time
- Inspect the calling paths behind wide frames
- Target >1% of total time

### Memory Issues

- Look for allocation spikes
- Check for memory leaks (monotonic growth)
- Identify temporary allocations in hot paths

## Next Steps

After profiling:

1. Identify top 3 hotspots
2. Create targeted optimization tasks
3. Benchmark before/after changes
4. Verify protocol compatibility maintained
