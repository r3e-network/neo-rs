//! Canonical transaction-execution observation records and bounded sink types.

use neo_primitives::UInt256;
use neo_vm::VmState;
use tokio::sync::mpsc;

/// Schema version of the canonical transaction-execution observation contract.
pub const TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION: u16 = 1;

/// Version of the fixed canonical transaction-execution classification rule.
pub const TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION: &str =
    "canonical-transaction-execution-v1";

/// Canonical execution stage that produced a read-only observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionExecutionStage {
    /// Transaction application execution during block persistence.
    Application,
}

impl TransactionExecutionStage {
    /// Stable evidence representation for this stage.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Application => "application",
        }
    }
}

/// Coarse, non-authoritative category for a canonical execution anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionExecutionExceptionCategory {
    /// The VM entered FAULT without exposing a caught exception payload.
    VmFault,
    /// The VM safely converted an execution exception into FAULT.
    CaughtVmException,
}

impl TransactionExecutionExceptionCategory {
    /// Stable evidence representation for this category.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VmFault => "vm_fault",
            Self::CaughtVmException => "caught_vm_exception",
        }
    }
}

/// Read-only evidence emitted only after the containing block commits successfully.
///
/// This record is diagnostic input only. It cannot change transaction execution,
/// state, block validity, persistence, or replay results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionExecutionObservation {
    /// Hash of the transaction whose canonical execution faulted.
    pub transaction_hash: UInt256,
    /// Height of the successfully committed containing block.
    pub block_height: u32,
    /// Hash of the successfully committed containing block.
    pub block_hash: UInt256,
    /// Canonical pipeline stage that produced the result.
    pub execution_stage: TransactionExecutionStage,
    /// Final VM state observed by canonical persistence.
    pub vm_state: VmState,
    /// Coarse category derived from the already-captured VM result.
    pub exception_category: TransactionExecutionExceptionCategory,
    /// GAS consumed by the canonical execution.
    pub gas_consumed: i64,
    /// Version of the observation payload schema.
    pub schema_version: u16,
    /// Version of the fixed classification rule.
    pub rule_version: &'static str,
    /// Diagnostic capture time; never used by canonical logic.
    pub observed_at_unix_ms: u64,
}

/// Bounded sender used by canonical persistence as a non-blocking diagnostic sink.
pub type TransactionExecutionSink = mpsc::Sender<TransactionExecutionObservation>;
