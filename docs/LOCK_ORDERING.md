# Lock Ordering Guide

Use this guide when reviewing changes to shared state in neo-rs.

## Overview

Prefer independent scopes. Where a module specifies an acquisition order,
follow it even for read access. The levels below identify the subsystems to
review. A sequence of operations in different scopes does not imply that
the guards can be held together.

## Lock scopes and ordering

### Level 1: Storage Layer
These locks must be acquired first as they represent the foundation of data access.

1. **Store locks** (persistence layer)
   - `StoreCache` internal locks
   - MDBX locks (internal to storage backend)

### Level 2: Ledger State
Locks that manage blockchain state and headers.

2. **LedgerContext locks** (in order):
   - `hashes_by_index` (RwLock)
   - `headers_by_index` (RwLock)
   - `blocks_by_hash` (RwLock)
   - `extensibles_by_hash` (RwLock)
   - `transactions_by_hash` (RwLock)

3. **HeaderCache locks**
   - Internal cache locks

### Level 3: System Context
System-wide state and registries.

4. **Typed services**. Release the `context.extensions` write guard before
   taking `self_ref`. See [service registration](../neo-system/src/neo_system/services.rs).

5. **Wallet changes**. Access `current_wallet` and `wallet_changed_handlers`
   in separate scopes. Release both before invoking wallet callbacks.

### Level 4: Consensus and Mempool

6. **Memory pool**. For post-persist updates, sample the header backlog
   and obtain any required read view before acquiring `memory_pool`.
   [Pool callbacks](../neo-system/src/neo_system/mempool.rs) can run under
   this mutex. Avoid re-entering the pool from a callback.

7. **RelayExtensibleCache locks**
   - Internal relay cache locks

### Level 5: Event Handlers

Keep event handlers and the pool in separate lock scopes. Copy handles
and release their guards before calling code that can access the pool.

8. **Commit notifications**. When snapshotting both handler lists in
   [NeoSystemContext](../neo-system/src/neo_system/context.rs), read
   `committing_handlers` before `committed_handlers`. Clone the lists
   before invoking callbacks.

### Level 6: P2P and Network
Network-related locks should be acquired last.

9. **Peer tracking**. [LocalNode](../neo-p2p/src/p2p/local_node/state.rs)
   releases `peers` before updating `peers_by_ip` when recording a new peer.
   Preserve the scope boundary when adding work to this path.

## Rules

### Core Principles

1. **Never hold a lock across an `.await` point**
   - Async operations can yield control, causing locks to be held for unpredictable durations
   - If async operations are needed, clone the data or drop the lock before awaiting
   
   ```rust
   // WRONG - holding lock across await
   let guard = self.data.lock();
   some_async_call().await;
   drop(guard);
   
   // CORRECT - clone and drop before await
   let guard = self.data.lock();
   let data = guard.clone();
   drop(guard);
   some_async_call().await;
   
   // CORRECT - scope ensures lock is dropped
   let value = {
       self.data.lock().clone()
   };
   some_async_call().await;
   ```

2. **Observe the documented order within each subsystem**
   - Finish ledger lookups before entering a pool update.
   - Keep independent operations in separate scopes.

3. **Minimize lock scope**
   - Hold locks for the shortest time possible
   - Use explicit scopes `{}` to ensure early drop

4. **Never acquire the same lock twice**
   - This includes recursive calls
   - Use lock-free methods or pass data by value

5. **Document lock ordering in complex functions**
   - Add comments when multiple locks are involved
   - Reference this guide in documentation

### Safe Patterns

#### Pattern 1: Sequential Lock Acquisition
```rust
// Acquire locks in order, drop early
{
    let hashes = self.ledger.hashes_by_index.write();
    // ... modify hashes ...
} // Drop level 2 lock

{
    let mempool = self.memory_pool.lock();
    // ... modify mempool ...
} // Drop level 4 lock
```

#### Pattern 2: Read-Only Access
```rust
// Follow the LedgerContext order even when both operations are reads.
let hashes = self.ledger.hashes_by_index.read();
let headers = self.ledger.headers_by_index.read();
// ... read operations ...
```

#### Pattern 3: Lock and Clone
```rust
// Clone data to avoid holding lock during expensive operations
let data = {
    let guard = self.shared_state.read();
    guard.clone()
};
// Lock is dropped, now do expensive work with `data`
expensive_operation(data);
```

### Dangerous Patterns

#### Anti-pattern 1: Reverse Order Acquisition
```rust
// WRONG - acquiring higher-level lock before lower-level lock
let mempool = self.memory_pool.lock();  // Level 4
let hashes = self.ledger.hashes_by_index.write();  // Level 2 - DEADLOCK RISK!
```

#### Anti-pattern 2: Holding Lock Across Await
```rust
// WRONG - async operation while holding lock
let guard = self.data.lock();
some_async_fn().await;  // DEADLOCK RISK - lock held during yield
drop(guard);
```

#### Anti-pattern 3: Nested Lock Acquisition Without Order
```rust
// WRONG - acquiring locks without considering hierarchy
fn update_state(&self) {
    let a = self.lock_a.write();  // Unknown level
    self.helper_that_locks();      // Takes another lock - what level?
}
```

## Module-Specific Guidelines

### [LedgerContext](../neo-execution/src/ledger/ledger_context.rs)

The `LedgerContext` contains multiple independent `RwLock` fields. When multiple locks are needed:

1. `hashes_by_index` first
2. `headers_by_index` second
3. `blocks_by_hash` third
4. `extensibles_by_hash`
5. `transactions_by_hash`

Most methods only acquire a single lock, which is safe.

### [NeoSystem](../neo-system/src/neo_system/core.rs)

Follow the scope rules on the struct. During shutdown, take task handles
out of `core_tasks` and release the guard before awaiting the joins.

### [Blockchain actor](../neo-system/src/blockchain/mod.rs)

Uses async RwLocks from tokio. Same principles apply:
- Never hold across message processing boundaries
- Acquire in hierarchy order

## Testing for Deadlocks

Exercise concurrent reads, writes and callbacks. The
[ledger concurrency tests](../tests/lock_ordering_tests.rs) illustrate
overlapping operations. A successful run covers only the schedules exercised.
Runtime deadlock detection in `parking_lot` requires the `deadlock_detection`
feature and an explicit check in the process.

### Code Review Checklist
- [ ] All lock acquisitions follow hierarchy order
- [ ] No locks held across `.await` points
- [ ] Lock scopes are minimized
- [ ] Complex locking is documented
- [ ] No recursive lock acquisitions

## Violation Examples and Fixes

### Example 1: Wrong Order in Ledger Access

**Problem:**
```rust
// Acquiring in wrong order
let headers = self.headers_by_index.read();
let hashes = self.hashes_by_index.read();
```

**Fix:**
```rust
// Correct order
let hashes = self.hashes_by_index.read();
let headers = self.headers_by_index.read();
```

### Example 2: Lock Held Across Await

**Problem:**
```rust
async fn process_block(&self, block: Block) {
    let mut cache = self.block_cache.write();
    let verified = verify_block(&block).await;  // WRONG - lock held
    cache.insert(block.hash(), verified);
}
```

**Fix:**
```rust
async fn process_block(&self, block: Block) {
    let verified = verify_block(&block).await;  // Verify first
    let mut cache = self.block_cache.write();   // Then lock
    cache.insert(block.hash(), verified);
}  // Lock dropped at scope end
```

## Future Work

1. **Static Analysis**: Develop linting rules to detect lock ordering violations
2. **Lock Wrapper Types**: Create typed wrappers that encode hierarchy in the type system
3. **Lock-Free Alternatives**: Consider lock-free data structures where appropriate
4. **Performance Profiling**: Identify lock contention hotspots

## References

- Rust Nomicon: [Data Races and Race Conditions](https://doc.rust-lang.org/nomicon/races.html)
- `parking_lot` documentation: [Deadlock Detection](https://docs.rs/parking_lot/latest/parking_lot/#deadlock-detection)
- [Lock Ordering Best Practices](https://en.wikipedia.org/wiki/Lock_(computer_science)#Avoiding_deadlock)

## Changelog

- 2024-01: Initial lock hierarchy documentation
- Current: Updated service registration, notifications and shutdown scopes.
