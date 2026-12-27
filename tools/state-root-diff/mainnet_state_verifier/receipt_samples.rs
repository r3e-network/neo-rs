//! Independent offline application logs. Neither sparse samples nor a
//! contiguous archive can establish two-upstream agreement on audit rows.
use super::*;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read},
};

const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    height: u32,
    block_log: Option<Value>,
    #[serde(default)]
    transactions: Vec<Value>,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct SampleSummary {
    pub(super) heights: u64,
    pub(super) system_receipts: u64,
    pub(super) transaction_receipts: u64,
}

#[derive(Default)]
pub(super) struct Samples {
    pending: VecDeque<Row>,
    archive: Option<Archive>,
    summary: SampleSummary,
}

struct Archive {
    input: BufReader<File>,
    buffer: Vec<u8>,
    target: u32,
}

impl Archive {
    fn read(&mut self, height: u32) -> Result<Row> {
        self.buffer.clear();
        let len = self
            .input
            .by_ref()
            .take(MAX_BYTES + 1)
            .read_until(b'\n', &mut self.buffer)?;
        anyhow::ensure!(len > 0, "missing receipt archive row at height {height}");
        anyhow::ensure!(
            len as u64 <= MAX_BYTES,
            "receipt archive row exceeds 16 MiB at height {height}"
        );
        let row: Row = serde_json::from_slice(&self.buffer)
            .with_context(|| format!("invalid receipt archive row at height {height}"))?;
        anyhow::ensure!(
            row.height == height && row.block_log.is_some(),
            "expected a complete block log for height {height} in receipt archive"
        );
        // Check termination before the last batch publishes any audit rows.
        if height == self.target {
            anyhow::ensure!(
                self.input.fill_buf()?.is_empty(),
                "receipt archive contains data after target {height}"
            );
        }
        Ok(row)
    }
}

impl Samples {
    pub(super) fn archive(path: &Path, start: u32, target: u32) -> Result<Self> {
        anyhow::ensure!(start <= target, "receipt archive range is empty");
        let mut archive = Archive {
            input: BufReader::new(File::open(path)?),
            buffer: Vec::new(),
            target,
        };
        Ok(Self {
            pending: VecDeque::from([archive.read(start)?]),
            archive: Some(archive),
            summary: SampleSummary::default(),
        })
    }

    pub(super) fn load(path: &Path, start: u32, target: u32) -> Result<Self> {
        // This is a small selection of exported results, not a full history.
        let mut buf = Vec::new();
        File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut buf)?;
        anyhow::ensure!(
            buf.len() as u64 <= MAX_BYTES,
            "receipt samples exceed 16 MiB"
        );
        let mut samples = Self::default();
        for (i, line) in std::str::from_utf8(&buf)?.lines().enumerate() {
            let row: Row = serde_json::from_str(line)
                .with_context(|| format!("invalid receipt sample at line {}", i + 1))?;
            anyhow::ensure!(
                (start..=target).contains(&row.height)
                    && samples.pending.back().is_none_or(|p| p.height < row.height),
                "receipt sample heights must be in range and strictly increasing at line {}",
                i + 1
            );
            anyhow::ensure!(
                row.block_log.is_some() || !row.transactions.is_empty(),
                "empty receipt sample at height {}",
                row.height
            );
            samples.pending.push_back(row);
        }
        anyhow::ensure!(!samples.pending.is_empty(), "receipt sample file is empty");
        Ok(samples)
    }

    pub(super) fn next(&self) -> Option<u32> {
        self.pending.front().map(|row| row.height)
    }

    pub(super) fn finish(self) -> Result<Option<SampleSummary>> {
        if let Some(height) = self.next() {
            bail!("receipt sample at height {height} was not executed");
        }
        Ok((self.summary.heights > 0).then_some(self.summary))
    }

    /// The actual transaction list, never an index supplied by the log
    /// exporter, determines which Application execution is compared.
    pub(super) fn verify(
        &mut self,
        height: u32,
        block_hash: UInt256,
        ids: &[UInt256],
        actual: Option<&[ExecutionReceipt]>,
    ) -> Result<()> {
        let row = self.pending.front().context("missing receipt sample")?;
        let receipts = actual.context("sampled block has no local receipts")?;
        anyhow::ensure!(
            row.height == height
                && receipts.len() == ids.len() + 2
                && receipts[0].trigger == "OnPersist"
                && receipts[ids.len() + 1].trigger == "PostPersist"
                && receipts[1..ids.len() + 1]
                    .iter()
                    .all(|r| r.trigger == "Application"),
            "unexpected local receipt count or order at height {height}"
        );
        if let Some(log) = &row.block_log {
            let expected = parse_application_log(log, block_hash)?;
            anyhow::ensure!(
                expected.len() == 2
                    && expected[0] == receipts[0]
                    && expected[1] == receipts[ids.len() + 1],
                "sampled system receipts differ at height {height}"
            );
        }
        // An ordered subsequence with exactly the block's transaction count
        // binds every receipt to its actual transaction, including empty blocks.
        anyhow::ensure!(
            self.archive.is_none() || row.transactions.len() == ids.len(),
            "receipt archive transaction count differs at height {height}"
        );
        let mut positions = ids.iter().enumerate();
        for log in &row.transactions {
            let txid = parse_hash(log.get("txid").and_then(Value::as_str), "sample txid")?;
            let (index, &hash) = positions.find(|(_, id)| **id == txid).with_context(|| {
                format!("missing, duplicate or out-of-order sample {txid} at height {height}")
            })?;
            let expected = parse_transaction_log(log, hash)?;
            anyhow::ensure!(
                expected.len() == 1 && expected[0] == receipts[index + 1],
                "sampled transaction receipt differs at height {height}, transaction {index} ({txid}): expected {expected:?}, got {:?}",
                receipts[index + 1]
            );
        }
        self.summary.heights += 1;
        self.summary.system_receipts += u64::from(row.block_log.is_some()) * 2;
        self.summary.transaction_receipts += row.transactions.len() as u64;
        self.pending.pop_front();
        if let Some(archive) = &mut self.archive
            && height < archive.target
        {
            self.pending.push_back(archive.read(height + 1)?);
        }
        Ok(())
    }
}
