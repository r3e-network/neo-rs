//! MPT state-root benchmarks: build/commit and lookup.
//!
//! The node's state root is a Merkle-Patricia Trie over storage changes. This
//! suite measures the trie itself with an in-memory snapshot so changes to the
//! MPT path have a stable, replayable baseline.

use criterion::{Criterion, black_box};
use neo_cryptography::mpt_trie::{
    MptResult, MptStoreSnapshot, PathTrie, Trie, build_hash_trie_bottom_up,
    build_path_trie_bottom_up,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct MemoryStore {
    data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MptStoreSnapshot for MemoryStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.data.lock().expect("store").get(key).cloned())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.data.lock().expect("store").insert(key, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().expect("store").remove(&key);
        Ok(())
    }
}

fn entries(count: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..count)
        .map(|index| {
            let mut key = vec![0u8; 32];
            key[..8].copy_from_slice(&(index as u64).to_le_bytes());
            let mut value = vec![0u8; 32];
            value[..8].copy_from_slice(&((index as u64) * 7).to_le_bytes());
            (key, value)
        })
        .collect()
}

fn build_trie(count: usize) -> Trie<MemoryStore> {
    let store = Arc::new(MemoryStore::default());
    let mut trie = Trie::new(store, None, false);
    for (key, value) in entries(count) {
        trie.put(&key, &value).expect("put");
    }
    trie.commit().expect("commit");
    trie
}

fn build_trie_batch(count: usize) -> Trie<MemoryStore> {
    let store = Arc::new(MemoryStore::default());
    let mut trie = Trie::new(store, None, true);
    let mut batch: Vec<(Vec<u8>, Option<Vec<u8>>)> = entries(count)
        .into_iter()
        .map(|(k, v)| (k, Some(v)))
        .collect();
    batch.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    trie.apply_sorted_owned_batch(batch, true)
        .expect("batch put");
    trie.commit().expect("commit");
    trie
}

fn build_path_trie(count: usize) -> PathTrie<MemoryStore> {
    let store = Arc::new(MemoryStore::default());
    let mut trie = PathTrie::new(store);
    for (key, value) in entries(count) {
        trie.put(&key, &value).expect("put");
    }
    trie.commit().expect("commit");
    trie
}

fn bench_mpt_build(c: &mut Criterion) {
    for count in [1_000usize, 10_000] {
        c.bench_function(&format!("mpt_build_{count}"), |b| {
            b.iter(|| {
                let trie = build_trie(black_box(count));
                black_box(trie.root_hash());
            });
        });
        c.bench_function(&format!("mpt_batch_{count}"), |b| {
            b.iter(|| {
                let trie = build_trie_batch(black_box(count));
                black_box(trie.root_hash());
            });
        });
        c.bench_function(&format!("mpt_path_build_{count}"), |b| {
            b.iter(|| {
                let trie = build_path_trie(black_box(count));
                black_box(trie.root_hash());
            });
        });
        let mut sorted_items = entries(count);
        sorted_items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        c.bench_function(&format!("mpt_bottom_up_hash_{count}"), |b| {
            b.iter(|| {
                let store = MemoryStore::default();
                let stats = build_hash_trie_bottom_up(&store, black_box(&sorted_items))
                    .expect("bottom-up hash");
                black_box(stats.root_hash);
            });
        });
        c.bench_function(&format!("mpt_bottom_up_path_{count}"), |b| {
            b.iter(|| {
                let store = MemoryStore::default();
                let stats = build_path_trie_bottom_up(&store, black_box(&sorted_items))
                    .expect("bottom-up path");
                black_box(stats.root_hash);
            });
        });
    }

    // Compare 100 incremental pruned blocks (updating 32 hot keys per block):
    // hash-based pruned `Trie(full_state=false)` (reference-counted) vs `PathTrie` (in-place).
    let base_entries = entries(1_000);
    c.bench_function("mpt_pruned_100_blocks_hash_rc", |b| {
        b.iter(|| {
            let store = Arc::new(MemoryStore::default());
            let mut trie = Trie::new(store, None, false);
            for (k, v) in &base_entries {
                trie.put(k, v).expect("seed");
            }
            trie.commit().expect("seed commit");
            for blk in 0..100u32 {
                let val = blk.to_le_bytes();
                for i in 0..32usize {
                    let (k, _) = &base_entries[(i * 29 + blk as usize) % base_entries.len()];
                    trie.put(k, &val).expect("put");
                }
                trie.commit().expect("commit");
            }
            black_box(trie.root_hash());
        });
    });
    c.bench_function("mpt_pruned_100_blocks_path_based", |b| {
        b.iter(|| {
            let store = Arc::new(MemoryStore::default());
            let mut trie = PathTrie::new(store);
            for (k, v) in &base_entries {
                trie.put(k, v).expect("seed");
            }
            trie.commit().expect("seed commit");
            for blk in 0..100u32 {
                let val = blk.to_le_bytes();
                for i in 0..32usize {
                    let (k, _) = &base_entries[(i * 29 + blk as usize) % base_entries.len()];
                    trie.put(k, &val).expect("put");
                }
                trie.commit().expect("commit");
            }
            black_box(trie.root_hash());
        });
    });
}

fn bench_mpt_get(c: &mut Criterion) {
    for count in [1_000usize, 10_000] {
        let mut trie = build_trie(count);
        let keys = entries(count);
        c.bench_function(&format!("mpt_get_{count}"), |b| {
            b.iter(|| {
                for (key, _) in &keys {
                    black_box(trie.get(black_box(key)).expect("get"));
                }
            });
        });
    }
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench_mpt_build(&mut criterion);
    bench_mpt_get(&mut criterion);
    criterion.final_summary();
}
