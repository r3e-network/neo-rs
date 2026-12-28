//! Partition the sorted NCSR row stream at actual Neo trie branches.
//!
//! Keep at most one frame of rows in memory. If the next row overflows it,
//! split at the first differing nibble and finish only the children that
//! cannot receive later rows. Never split inside a compressed extension.

use anyhow::{Context, Result, ensure};
use neo_primitives::UInt256;
use neo_zk_guest::mpt::{BRANCH_VALUE_INDEX, MAX_VALUE_LENGTH, MptNode};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_SHARDS: usize = 131_072;
const HEADER: usize = 124;
const STATE_DOMAIN: &[u8] = b"neo-rs:NCSP:contract-state:v1\0";
const SHARD_DOMAIN: &[u8] = b"neo-rs:NCSP:contract-shard:v1\0";

struct Row {
    key_len: usize,
    encoded: Vec<u8>,
}

impl Row {
    fn read(mut reader: impl Read) -> Result<Self> {
        let mut lengths = [0; 8];
        reader.read_exact(&mut lengths)?;
        let key_len = u32::from_le_bytes(lengths[..4].try_into()?) as usize;
        let value_len = u32::from_le_bytes(lengths[4..].try_into()?) as usize;
        ensure!(
            (4..=81).contains(&key_len) && value_len <= MAX_VALUE_LENGTH,
            "invalid NCSR row length"
        );
        let mut encoded = vec![0; 8 + key_len + value_len];
        encoded[..8].copy_from_slice(&lengths);
        reader.read_exact(&mut encoded[8..])?;
        let id = i32::from_le_bytes(encoded[8..12].try_into()?);
        ensure!(!matches!(id, -4 | i32::MIN), "excluded NCSR contract ID");
        Ok(Self { key_len, encoded })
    }

    fn key(&self) -> &[u8] {
        &self.encoded[8..8 + self.key_len]
    }

    fn path(&self) -> Vec<u8> {
        self.key().iter().flat_map(|&b| [b >> 4, b & 15]).collect()
    }

    fn slot(&self, depth: usize) -> Option<u8> {
        self.key().get(depth / 2).map(|b| {
            if depth.is_multiple_of(2) {
                b >> 4
            } else {
                b & 15
            }
        })
    }
}

fn common(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn common_nibbles(a: &Row, b: &Row) -> usize {
    let depth = common(a.key(), b.key()) * 2;
    depth + usize::from(a.slot(depth).is_some() && a.slot(depth) == b.slot(depth))
}

/// The first 156 bytes of the public journal are fixed by local data. Only
/// the 32-byte subtree root is an output chosen by execution of the guest.
pub(super) struct Shard {
    pub(super) expected: [u8; 156],
    pub(super) depth: usize,
    pub(super) rows: usize,
    first: Vec<u8>,
    last: Vec<u8>,
    offset: u64,
    len: usize,
}

impl Shard {
    pub(super) fn frame(&self, file: &mut (impl Read + Seek)) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(self.offset))?;
        let mut frame = vec![0; HEADER + self.len];
        frame[..HEADER].copy_from_slice(&self.expected[..HEADER]);
        frame[..4].copy_from_slice(b"NCSF");
        file.read_exact(&mut frame[HEADER..])?;
        let digest = Sha256::new()
            .chain_update(SHARD_DOMAIN)
            .chain_update(&frame[HEADER..])
            .chain_update(&frame[112..120])
            .finalize();
        ensure!(
            digest[..] == self.expected[124..],
            "NCSR input changed after planning"
        );
        Ok(frame)
    }

    pub(super) fn check(&self, journal: &[u8]) -> Result<UInt256> {
        ensure!(
            journal.len() == 188 && journal[..156] == self.expected,
            "shard journal differs from the local plan"
        );
        let hash: [u8; 32] = journal[156..].try_into()?;
        Ok(UInt256::from(hash))
    }
}

struct Pending {
    header: [u8; 120],
    depth: usize,
    offset: u64,
    bytes: usize,
    queue: VecDeque<Row>,
    shards: Vec<Shard>,
}

impl Pending {
    fn emit(&mut self, count: usize, depth: usize) -> Result<()> {
        ensure!(count > 0 && count <= self.queue.len(), "empty shard");
        ensure!(
            self.shards.len() < MAX_SHARDS,
            "plan exceeds {MAX_SHARDS} shards"
        );
        let first = self.queue[0].path();
        let last = self.queue[count - 1].path();
        ensure!(common(&first, &last) >= depth, "invalid shard prefix");
        let mut expected = [0; 156];
        expected[..112].copy_from_slice(&self.header[..112]);
        expected[..4].copy_from_slice(b"NCSW");
        expected[112..120].copy_from_slice(&(count as u64).to_le_bytes());
        expected[120..124].copy_from_slice(&(depth as u32).to_le_bytes());
        let mut hash = Sha256::new().chain_update(SHARD_DOMAIN);
        let mut len = 0;
        for row in self.queue.drain(..count) {
            hash.update(&row.encoded);
            len += row.encoded.len();
        }
        hash.update(&expected[112..120]);
        expected[124..].copy_from_slice(&hash.finalize());
        self.shards.push(Shard {
            expected,
            depth,
            rows: count,
            first,
            last,
            offset: self.offset,
            len,
        });
        self.offset = self
            .offset
            .checked_add(len as u64)
            .context("NCSR offset overflow")?;
        self.bytes -= len;
        Ok(())
    }

    fn push(&mut self, row: Row, limit: usize) -> Result<()> {
        if let Some(last) = self.queue.back() {
            ensure!(
                last.key() < row.key(),
                "NCSR keys must be strictly increasing"
            );
            let shared = common_nibbles(last, &row);
            if shared < self.depth {
                self.emit(self.queue.len(), self.depth)?;
                self.depth = shared + 1;
            }
        }
        while self.queue.len() >= limit || HEADER + self.bytes + row.encoded.len() > MAX_FRAME {
            let first = self.queue.front().context("oversized NCSR row")?;
            let fork = common_nibbles(first, &row);
            let next = row.slot(fork).context("unordered NCSR branch")?;
            // A key ending at the branch is the value child at slot 16. Its
            // remaining path is empty, even when its value has zero bytes.
            if first.slot(fork).is_none() {
                self.emit(1, fork)?;
            }
            while let Some(slot) = self.queue.front().and_then(|r| r.slot(fork)) {
                if slot == next {
                    break;
                }
                ensure!(slot < next, "out-of-order shard");
                let n = self
                    .queue
                    .iter()
                    .take_while(|r| r.slot(fork) == Some(slot))
                    .count();
                self.emit(n, fork + 1)?;
            }
            self.depth = fork + 1;
        }
        self.bytes += row.encoded.len();
        self.queue.push_back(row);
        Ok(())
    }
}

pub(super) struct Plan {
    pub(super) header: [u8; 120],
    pub(super) digest: [u8; 32],
    pub(super) rows: u64,
    pub(super) shards: Vec<Shard>,
}

impl Plan {
    pub(super) fn read(mut file: impl Read, limit: usize) -> Result<Self> {
        ensure!(
            (1..=8192).contains(&limit),
            "rows per shard must be 1..=8192"
        );
        let mut header = [0; 120];
        file.read_exact(&mut header)?;
        ensure!(
            &header[..8] == b"NCSR\x01\0\0\0" && header[44..48] != [0; 4],
            "expected NCSR v1 at a nonzero height"
        );
        let rows = u64::from_le_bytes(header[112..].try_into()?);
        ensure!(
            (1..=MAX_SHARDS as u64 * limit as u64).contains(&rows),
            "NCSR count outside the selected plan capacity"
        );
        let mut state = Sha256::new().chain_update(STATE_DOMAIN);
        let mut pending = Pending {
            header,
            depth: 0,
            offset: 120,
            bytes: 0,
            queue: VecDeque::new(),
            shards: Vec::new(),
        };
        for _ in 0..rows {
            let row = Row::read(&mut file)?;
            state.update(&row.encoded);
            pending.push(row, limit)?;
        }
        ensure!(file.read(&mut [0])? == 0, "trailing NCSR bytes");
        pending.emit(pending.queue.len(), pending.depth)?;
        let shards = pending.shards;
        ensure!(
            shards.iter().map(|s| s.rows as u64).sum::<u64>() == rows,
            "incomplete plan"
        );
        let digest = state.chain_update(rows.to_le_bytes()).finalize().into();
        Ok(Self {
            header,
            digest,
            rows,
            shards,
        })
    }

    pub(super) fn root(&self, roots: &[UInt256]) -> Result<UInt256> {
        ensure!(
            self.shards.len() == roots.len(),
            "missing or extra subtree roots"
        );
        combine(&self.shards, roots, 0)
    }
}

/// Rebuild only the canonical branches and extensions above the proven nodes.
/// Prefixes are derived from the original ordered keys, never from a prover.
fn combine(parts: &[Shard], roots: &[UInt256], depth: usize) -> Result<UInt256> {
    let first = parts.first().context("missing shard")?;
    if parts.len() == 1 {
        ensure!(first.depth == depth, "shard is not a direct child");
        return Ok(roots[0]);
    }
    let fork = common(&first.first, &parts[parts.len() - 1].last);
    ensure!(fork >= depth && fork < 162, "invalid branch depth");
    let mut branch = MptNode::empty_branch();
    let MptNode::Branch(children) = &mut branch else {
        unreachable!()
    };
    let mut pos = 0;
    if first.first.len() == fork {
        ensure!(
            first.rows == 1 && first.depth == fork,
            "invalid branch value"
        );
        children[BRANCH_VALUE_INDEX] = MptNode::Hash(roots[0]);
        pos += 1;
    }
    while pos < parts.len() {
        let &slot = parts[pos].first.get(fork).context("missing shard slot")?;
        let mut end = pos + 1;
        while end < parts.len() && parts[end].first.get(fork) == Some(&slot) {
            end += 1;
        }
        ensure!(
            parts[end - 1].last.get(fork) == Some(&slot),
            "shard crosses a branch"
        );
        let child = combine(&parts[pos..end], &roots[pos..end], fork + 1)?;
        children[slot as usize] = MptNode::Hash(child);
        pos = end;
    }
    if depth < fork {
        branch = MptNode::Extension {
            key: first.first[depth..fork].to_vec(),
            next: Box::new(branch),
        };
    }
    branch.hash().map_err(anyhow::Error::msg)
}
