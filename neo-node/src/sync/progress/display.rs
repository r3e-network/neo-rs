use super::*;
use std::fmt;

impl SyncKind {
    fn name(self) -> &'static str {
        match self {
            Self::FastSync => "Fast sync",
            Self::NcspV2 => "NCSP v2",
            Self::NcspV3 => "NCSP v3",
            Self::NcspV4 => "NCSP v4",
            Self::Acc => "ACC",
            Self::Neofs => "NeoFS",
            Self::StateBundle => "State bundle",
            Self::NeofsSnapshot => "NeoFS state snapshot",
            Self::StateSidecar => "State sidecar",
            Self::P2p => "P2P",
        }
    }
}
impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Resolving => "Selecting sync source",
            Self::CheckingCache => "Checking cached package",
            Self::Cached => "Using cached package",
            Self::Downloading => "Downloading",
            Self::VerifyingDownload => "Checking download",
            Self::Extracting => "Extracting archive",
            Self::VerifyingSignature => "Checking package signature",
            Self::VerifyingPolicy => "Checking receiver policy",
            Self::VerifyingProof => "Verifying contract state proof",
            Self::CheckingReferences => "Checking reference nodes",
            Self::RestoringLedger => "Restoring ledger",
            Self::RestoringState => "Restoring contract state",
            Self::RestoringLogs => "Restoring application logs",
            Self::RestoringTokens => "Restoring token indexes",
            Self::RestoringReads => "Restoring state reads",
            Self::CheckingLedger => "Checking ledger",
            Self::CheckingIndexes => "Checking unselected indexes",
            Self::BuildingTrie => "Rebuilding state trie",
            Self::VerifyingState => "Verifying state root",
            Self::ScanningPrefix => "Scanning already committed blocks",
            Self::Replaying => "Replaying blocks",
            Self::Flushing => "Saving verified data",
            Self::Connecting => "Waiting for peers",
            Self::CatchingUp => "Catching up",
            Self::Following => "Following new blocks",
            Self::Completed => "Sync task completed",
            Self::Stopped => "Node stopped",
        }
    }
}

fn bytes(mut n: f64) -> String {
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if n < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{n:.0} B")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    unreachable!()
}

fn span(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

impl fmt::Display for ProgressEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind.name(), self.phase.name())?;
        if self.state == State::Stopped {
            return write!(f, " at #{}", self.done);
        }
        if self.state == State::Failed {
            f.write_str(" failed")?;
        }
        if let Some(unit) = self.unit {
            let label = match unit {
                Unit::Bytes => "bytes",
                Unit::Rows => "rows",
                Unit::Blocks => "blocks",
            };
            let amount = |n: u64| {
                if unit == Unit::Bytes {
                    bytes(n as f64)
                } else {
                    n.to_string()
                }
            };
            write!(f, "  {}", amount(self.done))?;
            if let Some(total) = self.total {
                if self.kind == SyncKind::P2p {
                    f.write_str(" / ~")?;
                } else {
                    f.write_str(" / ")?;
                }
                f.write_str(&amount(total))?;
            }
            if unit != Unit::Bytes {
                write!(f, " {label}")?;
            }
            if let Some(pct) = self.percent {
                write!(f, "  {pct:.2}%")?;
            }
            if let Some(rate) = self.rate_per_second {
                let rate = if unit == Unit::Bytes {
                    bytes(rate)
                } else {
                    format!("{rate:.2} {label}")
                };
                write!(f, "  {rate}/s")?;
            }
            if let Some(eta) = self.eta_seconds {
                write!(f, "  ETA {}", span(eta))?;
            }
        }
        if let Some(seconds) = self.unchanged_seconds {
            write!(f, "  unchanged for {}", span(seconds))?;
        }
        if (self.unit != Some(Unit::Blocks)
            || matches!(self.phase, Phase::CheckingLedger | Phase::ScanningPrefix))
            && let Some(height) = self.target_height
        {
            write!(f, "  target #{height}")?;
        }
        if self.elapsed_seconds > 0 {
            write!(f, "  elapsed {}", span(self.elapsed_seconds))?;
        }
        Ok(())
    }
}

impl Monitor {
    pub(super) fn log(&self, event: &ProgressEvent) {
        match self.output {
            Output::Node => {
                tracing::info!(target:"neo::sync", "{}",event);
            }
            Output::Stage => {
                use std::io::Write;
                // Stage's stdout is reserved for its single JSON receipt.
                let _ = writeln!(std::io::stderr().lock(), "{event}");
            }
            #[cfg(test)]
            Output::Record => {}
        }
    }
}
