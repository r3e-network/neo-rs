// Copyright (c) 2024 R3E Network
// Licensed under the MIT License. See LICENSE file for details.

//! Data representation of an application execution result.
//!
//! Mirrors C# `Neo.SmartContract.ApplicationExecuted` and lives in
//! `neo-execution::ledger` so `neo-protocol` stays free of any `neo-vm`
//! dependency.

use crate::log_event_args::LogEventArgs;
use neo_primitives::TriggerType;
use neo_protocol::payloads::Transaction;
use neo_vm::{NotifyEventArgs, StackItem, VmState};
use std::sync::Arc;

/// Result of executing a script in the application engine, matching the C#
/// `Neo.SmartContract.ApplicationExecuted` notification.
#[derive(Debug, Clone)]
pub struct ApplicationExecuted {
    /// The transaction that triggered the execution, if any.
    pub transaction: Option<Arc<Transaction>>,
    /// The trigger that caused the execution (e.g. application or verification).
    pub trigger: TriggerType,
    /// Final Neo VM state after execution (HALT, FAULT, etc.).
    pub vm_state: VmState,
    /// The fault exception message if execution failed.
    pub exception: Option<String>,
    /// Total GAS consumed by the execution.
    pub gas_consumed: i64,
    /// Result stack items remaining on the evaluation stack.
    pub stack: Vec<StackItem>,
    /// Notifications emitted via `System.Runtime.Notify` during execution.
    pub notifications: Vec<NotifyEventArgs>,
    /// Log messages emitted via `System.Runtime.Log` during execution.
    pub logs: Vec<LogEventArgs>,
}

impl ApplicationExecuted {
    /// Creates an execution result from its constituent parts.
    pub fn new(
        transaction: Option<Arc<Transaction>>,
        trigger: TriggerType,
        vm_state: VmState,
        exception: Option<String>,
        gas_consumed: i64,
        stack: Vec<StackItem>,
        notifications: Vec<NotifyEventArgs>,
        logs: Vec<LogEventArgs>,
    ) -> Self {
        Self {
            transaction,
            trigger,
            vm_state,
            exception,
            gas_consumed,
            stack,
            notifications,
            logs,
        }
    }
}
