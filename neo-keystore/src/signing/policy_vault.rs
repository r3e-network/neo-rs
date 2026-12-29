//! AI-Agent session-key `PolicyVault` with rolling spend caps, contract allowlists,
//! simulation-ticket binding, single-use ECDSA P-256 (Passkey/WebAuthn) human
//! approval escalation, and a tamper-evident SHA-256 hash-chained audit log.
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use neo_cryptography::Crypto;
use neo_primitives::UInt160;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const DOMAIN_SEPARATOR: &[u8] = b"neo-rs:policy-vault:v1";

/// Policy constraints bound to one AI-Agent session key.
#[derive(Debug, Clone)]
pub struct SessionPolicy {
    /// Unique identifier for the session key.
    pub session_id: String,
    /// Unix timestamp (ms) after which the session key is unconditionally denied.
    pub expires_at_ms: i64,
    /// Maximum network/system fee per transaction (datoshi) without human approval.
    pub max_fee_per_tx_datoshi: u64,
    /// Maximum value transfer per transaction (datoshi) without human approval.
    pub max_spend_per_tx_datoshi: u64,
    /// Maximum cumulative spend within `window_ms` (datoshi) without human approval.
    pub max_spend_per_window_datoshi: u64,
    /// Rolling window duration in milliseconds.
    pub window_ms: i64,
    /// Allowed target contracts. When non-empty, unlisted targets escalate or deny.
    pub allowed_contracts: BTreeSet<UInt160>,
    /// When `true`, requests without a simulation ticket from `agent_simulateTransaction`
    /// are denied unconditionally.
    pub require_simulation_ticket: bool,
    /// Optional compressed/uncompressed ECDSA P-256 public key (Passkey / WebAuthn
    /// credential) authorized to co-sign escalated approvals.
    pub approver_pubkey: Option<Vec<u8>>,
}

/// Single-use human approval signature over the canonical challenge bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyApproval {
    /// 64-byte raw `(r || s)` ECDSA P-256 signature.
    pub signature: [u8; 64],
    /// Unix timestamp (ms) after which this approval expires.
    pub expires_at_ms: i64,
}

/// Request evaluated by [`PolicyVault::evaluate`].
#[derive(Debug, Clone)]
pub struct VaultRequest {
    /// Session key identifier.
    pub session_id: String,
    /// Target script/contract hash.
    pub script_hash: UInt160,
    /// Declared total fee in datoshi.
    pub fee_datoshi: u64,
    /// Estimated total outflow in datoshi.
    pub spend_datoshi: u64,
    /// Simulation ticket returned by `experimental_agentsimulatetransaction`.
    pub simulation_ticket: Option<[u8; 32]>,
    /// Optional SHA-256 digest binding the simulated signer list.
    pub signers_digest: Option<[u8; 32]>,
    /// Current wall-clock timestamp (Unix ms).
    pub now_ms: i64,
    /// Optional Passkey/WebAuthn escalation approval.
    pub human_approval: Option<PasskeyApproval>,
}

/// Authorization outcome returned by [`PolicyVault::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultDecision {
    /// Request satisfied policy (or valid single-use human approval) and may proceed.
    Approved,
    /// Request violated a hard constraint and must not be signed.
    Denied {
        /// Human-readable rejection reason.
        reason: String,
    },
    /// Request exceeded automated session bounds; caller must obtain a P-256
    /// Passkey signature over [`Self::RequireHumanApproval::challenge_digest`].
    RequireHumanApproval {
        /// Canonical SHA-256 digest of the approval challenge message.
        challenge_digest: [u8; 32],
        /// Exact expiration timestamp (Unix ms) bound into `challenge_digest`.
        challenge_expires_at_ms: i64,
        /// Human-readable escalation reason.
        reason: String,
    },
}

/// Immutable, hash-chained audit entry emitted for every vault evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultAuditRecord {
    /// Monotonically increasing sequence number (`0, 1, 2, ...`).
    pub seq: u64,
    /// `entry_hash` of record `seq - 1`, or `[0; 32]` for genesis entry `0`.
    pub prev_hash: [u8; 32],
    /// SHA-256 digest binding `prev_hash` and all record fields.
    pub entry_hash: [u8; 32],
    /// Session identifier evaluated.
    pub session_id: String,
    /// Target contract hash.
    pub script_hash: UInt160,
    /// Fee requested (datoshi).
    pub fee_datoshi: u64,
    /// Spend requested (datoshi).
    pub spend_datoshi: u64,
    /// Simulation ticket presented, if any.
    pub simulation_ticket: Option<[u8; 32]>,
    /// Canonical SHA-256 digest of the signers evaluated, if any.
    pub signers_digest: Option<[u8; 32]>,
    /// Decision tag (`"approved"`, `"denied"`, or `"require_human_approval"`).
    pub decision: &'static str,
    /// Detail reason for denial or escalation.
    pub reason: String,
    /// Evaluation timestamp (Unix ms).
    pub timestamp_ms: i64,
}

impl VaultAuditRecord {
    fn compute_hash(&self) -> [u8; 32] {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&self.prev_hash);
        buf.extend_from_slice(&self.seq.to_le_bytes());
        buf.extend_from_slice(&(self.session_id.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.session_id.as_bytes());
        buf.extend_from_slice(&self.script_hash.as_bytes());
        buf.extend_from_slice(&self.fee_datoshi.to_le_bytes());
        buf.extend_from_slice(&self.spend_datoshi.to_le_bytes());
        match self.simulation_ticket {
            Some(ticket) => {
                buf.push(1);
                buf.extend_from_slice(&ticket);
            }
            None => buf.push(0),
        }
        match self.signers_digest {
            Some(digest) => {
                buf.push(1);
                buf.extend_from_slice(&digest);
            }
            None => buf.push(0),
        }
        buf.extend_from_slice(&(self.decision.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.decision.as_bytes());
        buf.extend_from_slice(&(self.reason.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.reason.as_bytes());
        buf.extend_from_slice(&self.timestamp_ms.to_le_bytes());
        Crypto::sha256(&buf)
    }
}

/// Canonical domain-separated approval challenge bytes signed by a Passkey/WebAuthn key.
#[must_use]
pub fn build_approval_challenge(
    session_id: &str,
    script_hash: &UInt160,
    fee_datoshi: u64,
    spend_datoshi: u64,
    ticket: Option<&[u8; 32]>,
    signers_digest: Option<&[u8; 32]>,
    expires_at_ms: i64,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(DOMAIN_SEPARATOR);
    buf.extend_from_slice(&(session_id.len() as u32).to_le_bytes());
    buf.extend_from_slice(session_id.as_bytes());
    buf.extend_from_slice(&script_hash.as_bytes());
    buf.extend_from_slice(&fee_datoshi.to_le_bytes());
    buf.extend_from_slice(&spend_datoshi.to_le_bytes());
    match ticket {
        Some(t) => {
            buf.push(1);
            buf.extend_from_slice(t);
        }
        None => buf.push(0),
    }
    match signers_digest {
        Some(d) => {
            buf.push(1);
            buf.extend_from_slice(d);
        }
        None => buf.push(0),
    }
    buf.extend_from_slice(&expires_at_ms.to_le_bytes());
    buf
}

/// Maximum accepted lifetime for a human Passkey approval signature (5 minutes).
pub const MAX_APPROVAL_TTL_MS: i64 = 300_000;
/// Maximum audit records retained in memory inside [`PolicyVault`].
pub const MAX_AUDIT_RECORDS: usize = 10_000;
/// Maximum registered simulation tickets retained inside [`PolicyVault`].
pub const MAX_SIMULATION_TICKETS: usize = 4_096;
/// Default lifetime of a registered simulation ticket (5 minutes).
pub const DEFAULT_SIMULATION_TICKET_TTL_MS: i64 = 300_000;
/// Maximum rolling-window spend entries retained per session.
pub const MAX_SPEND_WINDOW_ENTRIES: usize = 4_096;

/// Parameter-bound simulation ticket registered by `experimental_agentsimulatetransaction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationTicketRecord {
    /// Target script/contract hash simulated.
    pub script_hash: UInt160,
    /// Minimum required fee (simulated gas consumed in datoshi).
    pub min_fee_datoshi: u64,
    /// Minimum required outflow (simulated transfer sum in datoshi).
    pub min_spend_datoshi: u64,
    /// Optional session ID binding restricting reuse across sessions.
    pub session_id: Option<String>,
    /// Optional SHA-256 digest binding the simulated signer list.
    pub signers_digest: Option<[u8; 32]>,
    /// Expiration timestamp (Unix ms) for this simulation ticket.
    pub expires_at_ms: i64,
}

#[derive(Default)]
struct VaultState {
    policies: BTreeMap<String, SessionPolicy>,
    spend_windows: BTreeMap<String, VecDeque<(i64, u64)>>,
    simulation_tickets: BTreeMap<[u8; 32], SimulationTicketRecord>,
    consumed_approvals: BTreeMap<[u8; 32], i64>,
    audit_log: VecDeque<VaultAuditRecord>,
    next_audit_seq: u64,
    last_audit_hash: [u8; 32],
}

/// Thread-safe policy engine guarding AI-Agent session keys.
#[derive(Default)]
pub struct PolicyVault {
    state: Mutex<VaultState>,
}

impl std::fmt::Debug for PolicyVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.state.lock();
        f.debug_struct("PolicyVault")
            .field("sessions", &guard.policies.len())
            .field("audit_entries", &guard.audit_log.len())
            .finish_non_exhaustive()
    }
}

impl PolicyVault {
    /// Creates an empty [`PolicyVault`] (deny-all until session policies are registered).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a [`SessionPolicy`].
    pub fn register_session(&self, policy: SessionPolicy) {
        self.state
            .lock()
            .policies
            .insert(policy.session_id.clone(), policy);
    }

    /// Revokes a session immediately.
    pub fn revoke_session(&self, session_id: &str) -> bool {
        let mut guard = self.state.lock();
        guard.spend_windows.remove(session_id);
        guard.policies.remove(session_id).is_some()
    }

    /// Registers a parameter-bound simulation ticket issued by the simulator.
    pub fn register_simulation_ticket(
        &self,
        ticket: [u8; 32],
        record: SimulationTicketRecord,
        now_ms: i64,
    ) {
        let mut guard = self.state.lock();
        guard
            .simulation_tickets
            .retain(|_, rec| rec.expires_at_ms >= now_ms);
        while guard.simulation_tickets.len() >= MAX_SIMULATION_TICKETS
            && !guard.simulation_tickets.contains_key(&ticket)
        {
            if let Some(oldest) = guard
                .simulation_tickets
                .iter()
                .min_by_key(|(_, rec)| rec.expires_at_ms)
                .map(|(&k, _)| k)
            {
                guard.simulation_tickets.remove(&oldest);
            } else {
                break;
            }
        }
        guard.simulation_tickets.insert(ticket, record);
    }

    /// Evaluates `req`, enforces hard caps and rolling windows, consumes valid
    /// single-use P-256 human approvals, and appends a hash-chained audit record.
    pub fn evaluate(&self, req: &VaultRequest) -> VaultDecision {
        let mut guard = self.state.lock();
        let decision = Self::evaluate_locked(&mut guard, req);
        let (tag, reason) = match &decision {
            VaultDecision::Approved => ("approved", String::new()),
            VaultDecision::Denied { reason } => ("denied", reason.clone()),
            VaultDecision::RequireHumanApproval { reason, .. } => {
                ("require_human_approval", reason.clone())
            }
        };
        let prev_hash = guard.last_audit_hash;
        let seq = guard.next_audit_seq;
        let mut record = VaultAuditRecord {
            seq,
            prev_hash,
            entry_hash: [0u8; 32],
            session_id: req.session_id.clone(),
            script_hash: req.script_hash,
            fee_datoshi: req.fee_datoshi,
            spend_datoshi: req.spend_datoshi,
            simulation_ticket: req.simulation_ticket,
            signers_digest: req.signers_digest,
            decision: tag,
            reason,
            timestamp_ms: req.now_ms,
        };
        record.entry_hash = record.compute_hash();
        guard.last_audit_hash = record.entry_hash;
        guard.next_audit_seq = seq.saturating_add(1);
        guard.audit_log.push_back(record);
        while guard.audit_log.len() > MAX_AUDIT_RECORDS {
            guard.audit_log.pop_front();
        }
        decision
    }

    fn evaluate_locked(state: &mut VaultState, req: &VaultRequest) -> VaultDecision {
        let Some(policy) = state.policies.get(&req.session_id).cloned() else {
            return VaultDecision::Denied {
                reason: "unknown or revoked session key".to_string(),
            };
        };
        if req.now_ms > policy.expires_at_ms {
            return VaultDecision::Denied {
                reason: "session key expired".to_string(),
            };
        }
        if policy.require_simulation_ticket && req.simulation_ticket.is_none() {
            return VaultDecision::Denied {
                reason: "missing mandatory simulation ticket".to_string(),
            };
        }
        if let Some(ref ticket) = req.simulation_ticket {
            state
                .simulation_tickets
                .retain(|_, rec| rec.expires_at_ms >= req.now_ms);
            let Some(rec) = state.simulation_tickets.get(ticket) else {
                return VaultDecision::Denied {
                    reason: "unknown or expired simulation ticket".to_string(),
                };
            };
            if rec
                .session_id
                .as_deref()
                .is_some_and(|s| s != req.session_id)
            {
                return VaultDecision::Denied {
                    reason: "simulation ticket session_id mismatch".to_string(),
                };
            }
            if rec.script_hash != req.script_hash {
                return VaultDecision::Denied {
                    reason: "simulation ticket script_hash mismatch".to_string(),
                };
            }
            if rec.signers_digest != req.signers_digest {
                return VaultDecision::Denied {
                    reason: "simulation ticket signers mismatch".to_string(),
                };
            }
            if req.fee_datoshi < rec.min_fee_datoshi {
                return VaultDecision::Denied {
                    reason: "declared fee is below simulated gas consumption".to_string(),
                };
            }
            if req.spend_datoshi < rec.min_spend_datoshi {
                return VaultDecision::Denied {
                    reason: "declared spend is below simulated transfer outflow".to_string(),
                };
            }
        }

        // Prune expired entries from this session's rolling spend window.
        let window_start = req.now_ms.saturating_sub(policy.window_ms.max(0));
        let window = state
            .spend_windows
            .entry(req.session_id.clone())
            .or_default();
        while let Some(&(ts, _)) = window.front() {
            if ts < window_start {
                window.pop_front();
            } else {
                break;
            }
        }
        let used_in_window: u64 = window
            .iter()
            .fold(0u64, |acc, &(_, amt)| acc.saturating_add(amt));
        let projected_window = used_in_window.saturating_add(req.spend_datoshi);

        let escalation_reason = if !policy.allowed_contracts.is_empty()
            && !policy.allowed_contracts.contains(&req.script_hash)
        {
            Some("target contract is outside session allowlist".to_string())
        } else if req.fee_datoshi > policy.max_fee_per_tx_datoshi {
            Some(format!(
                "fee {} exceeds session cap {}",
                req.fee_datoshi, policy.max_fee_per_tx_datoshi
            ))
        } else if req.spend_datoshi > policy.max_spend_per_tx_datoshi {
            Some(format!(
                "spend {} exceeds per-tx cap {}",
                req.spend_datoshi, policy.max_spend_per_tx_datoshi
            ))
        } else if projected_window > policy.max_spend_per_window_datoshi {
            Some(format!(
                "rolling window spend {} exceeds cap {}",
                projected_window, policy.max_spend_per_window_datoshi
            ))
        } else {
            None
        };

        if let Some(reason) = escalation_reason {
            let Some(ref approver_pubkey) = policy.approver_pubkey else {
                return VaultDecision::Denied { reason };
            };
            let Some(ref approval) = req.human_approval else {
                let challenge_expires_at_ms = req.now_ms.saturating_add(300_000);
                let preview = build_approval_challenge(
                    &req.session_id,
                    &req.script_hash,
                    req.fee_datoshi,
                    req.spend_datoshi,
                    req.simulation_ticket.as_ref(),
                    req.signers_digest.as_ref(),
                    challenge_expires_at_ms,
                );
                return VaultDecision::RequireHumanApproval {
                    challenge_digest: Crypto::sha256(&preview),
                    challenge_expires_at_ms,
                    reason,
                };
            };
            if req.now_ms > approval.expires_at_ms {
                return VaultDecision::Denied {
                    reason: "human approval signature expired".to_string(),
                };
            }
            if approval.expires_at_ms > req.now_ms.saturating_add(MAX_APPROVAL_TTL_MS) {
                return VaultDecision::Denied {
                    reason: "human approval expiry exceeds maximum allowed TTL".to_string(),
                };
            }
            // Prune expired approval nonces so replay protection stays bounded.
            state.consumed_approvals.retain(|_, exp| *exp >= req.now_ms);
            let challenge = build_approval_challenge(
                &req.session_id,
                &req.script_hash,
                req.fee_datoshi,
                req.spend_datoshi,
                req.simulation_ticket.as_ref(),
                req.signers_digest.as_ref(),
                approval.expires_at_ms,
            );
            let approval_id = Crypto::sha256(&challenge);
            if state.consumed_approvals.contains_key(&approval_id) {
                return VaultDecision::Denied {
                    reason: "human approval signature already consumed (replay rejected)"
                        .to_string(),
                };
            }
            if !Crypto::verify_signature_secp256r1(&challenge, &approval.signature, approver_pubkey)
            {
                return VaultDecision::Denied {
                    reason: "invalid P-256 human approval signature".to_string(),
                };
            }
            state
                .consumed_approvals
                .insert(approval_id, approval.expires_at_ms);
        }

        if let Some(ref ticket) = req.simulation_ticket {
            state.simulation_tickets.remove(ticket);
        }
        if req.spend_datoshi > 0 {
            let window = state
                .spend_windows
                .entry(req.session_id.clone())
                .or_default();
            if window.len() >= MAX_SPEND_WINDOW_ENTRIES
                && let (Some((_, a1)), Some((t2, a2))) = (window.pop_front(), window.pop_front())
            {
                window.push_front((t2, a1.saturating_add(a2)));
            }
            window.push_back((req.now_ms, req.spend_datoshi));
        }
        VaultDecision::Approved
    }

    /// Returns a cloned snapshot of the hash-chained audit ledger.
    #[must_use]
    pub fn audit_log(&self) -> Vec<VaultAuditRecord> {
        self.state.lock().audit_log.iter().cloned().collect()
    }

    /// Verifies sequence monotonicity, `prev_hash` links, and entry digests over
    /// every record in the audit ledger.
    #[must_use]
    pub fn verify_audit_chain(&self) -> bool {
        let records = self.audit_log();
        verify_audit_records(&records)
    }
}

/// Pure verifier for an exported slice of [`VaultAuditRecord`] entries.
#[must_use]
pub fn verify_audit_records(records: &[VaultAuditRecord]) -> bool {
    let Some(first) = records.first() else {
        return true;
    };
    let mut expected_seq = first.seq;
    // A full chain starts at seq 0 with a zero prev_hash; a bounded retained tail
    // starts at its oldest retained record's prev_hash anchor.
    let mut expected_prev = if first.seq == 0 {
        [0u8; 32]
    } else {
        first.prev_hash
    };
    for record in records {
        if record.seq != expected_seq || record.prev_hash != expected_prev {
            return false;
        }
        let digest = record.compute_hash();
        if record.entry_hash != digest {
            return false;
        }
        expected_prev = digest;
        expected_seq = expected_seq.saturating_add(1);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_wallets::KeyPair;

    #[test]
    fn policy_vault_enforces_caps_passkey_escalation_replay_protection_and_audit_chain() {
        let approver = KeyPair::generate().expect("generate p256 keypair");
        let target = UInt160::from([0x11; 20]);
        let other = UInt160::from([0x22; 20]);
        let mut allowed = BTreeSet::new();
        allowed.insert(target);

        let vault = PolicyVault::new();
        vault.register_session(SessionPolicy {
            session_id: "agent-1".to_string(),
            expires_at_ms: 10_000,
            max_fee_per_tx_datoshi: 100,
            max_spend_per_tx_datoshi: 500,
            max_spend_per_window_datoshi: 700,
            window_ms: 1_000,
            allowed_contracts: allowed,
            require_simulation_ticket: true,
            approver_pubkey: Some(approver.compressed_public_key()),
        });

        let ticket = [0xAB; 32];
        let ticket_other = [0xCD; 32];
        vault.register_simulation_ticket(
            ticket,
            SimulationTicketRecord {
                script_hash: target,
                min_fee_datoshi: 50,
                min_spend_datoshi: 100,
                session_id: Some("agent-1".to_string()),
                signers_digest: None,
                expires_at_ms: 10_000,
            },
            1_000,
        );
        vault.register_simulation_ticket(
            ticket_other,
            SimulationTicketRecord {
                script_hash: other,
                min_fee_datoshi: 50,
                min_spend_datoshi: 100,
                session_id: Some("agent-1".to_string()),
                signers_digest: None,
                expires_at_ms: 10_000,
            },
            1_000,
        );
        // Missing simulation ticket -> denied.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: target,
                fee_datoshi: 10,
                spend_datoshi: 100,
                simulation_ticket: None,
                signers_digest: None,
                now_ms: 1_000,
                human_approval: None,
            }),
            VaultDecision::Denied { .. }
        ));
        // Forged/unregistered ticket -> denied.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: target,
                fee_datoshi: 50,
                spend_datoshi: 100,
                simulation_ticket: Some([0xEE; 32]),
                signers_digest: None,
                now_ms: 1_000,
                human_approval: None,
            }),
            VaultDecision::Denied { .. }
        ));
        // Mismatched script_hash -> denied.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: other,
                fee_datoshi: 50,
                spend_datoshi: 100,
                simulation_ticket: Some(ticket),
                signers_digest: None,
                now_ms: 1_000,
                human_approval: None,
            }),
            VaultDecision::Denied { .. }
        ));
        // Under-reported fee -> denied.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: target,
                fee_datoshi: 49,
                spend_datoshi: 100,
                simulation_ticket: Some(ticket),
                signers_digest: None,
                now_ms: 1_000,
                human_approval: None,
            }),
            VaultDecision::Denied { .. }
        ));

        // Within policy -> approved (window used = 400).
        assert_eq!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: target,
                fee_datoshi: 50,
                spend_datoshi: 400,
                simulation_ticket: Some(ticket),
                signers_digest: None,
                now_ms: 1_100,
                human_approval: None,
            }),
            VaultDecision::Approved
        );

        // Re-register a fresh ticket because the previous ticket was consumed on approval.
        let ticket_next = [0xAE; 32];
        vault.register_simulation_ticket(
            ticket_next,
            SimulationTicketRecord {
                script_hash: target,
                min_fee_datoshi: 50,
                min_spend_datoshi: 100,
                session_id: Some("agent-1".to_string()),
                signers_digest: None,
                expires_at_ms: 10_000,
            },
            1_150,
        );

        // Next spend pushes rolling window to 400 + 400 = 800 > 700 -> escalates.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: target,
                fee_datoshi: 50,
                spend_datoshi: 400,
                simulation_ticket: Some(ticket_next),
                signers_digest: None,
                now_ms: 1_200,
                human_approval: None,
            }),
            VaultDecision::RequireHumanApproval { .. }
        ));

        // Valid P-256 Passkey approval overrides escalation ONCE.
        let exp = 5_000;
        let challenge =
            build_approval_challenge("agent-1", &other, 50, 900, Some(&ticket_other), None, exp);
        let sig_vec = approver.sign(&challenge).expect("sign challenge");
        let sig: [u8; 64] = sig_vec.try_into().expect("64-byte raw sig");
        let approval = PasskeyApproval {
            signature: sig,
            expires_at_ms: exp,
        };
        assert_eq!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: other,
                fee_datoshi: 50,
                spend_datoshi: 900,
                simulation_ticket: Some(ticket_other),
                signers_digest: None,
                now_ms: 1_300,
                human_approval: Some(approval.clone()),
            }),
            VaultDecision::Approved
        );

        // Replaying the exact same approval must be rejected.
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "agent-1".to_string(),
                script_hash: other,
                fee_datoshi: 50,
                spend_datoshi: 900,
                simulation_ticket: Some(ticket_other),
                signers_digest: None,
                now_ms: 1_301,
                human_approval: Some(approval),
            }),
            VaultDecision::Denied { .. }
        ));

        // Audit chain integrity verifies cleanly and detects any single-bit tamper.
        assert!(vault.verify_audit_chain());
        let mut tampered = vault.audit_log();
        assert_eq!(tampered.len(), 8);
        tampered[2].spend_datoshi = 1;
        assert!(!verify_audit_records(&tampered));
        let mut tampered_signer = vault.audit_log();
        tampered_signer[2].signers_digest = Some([0x99; 32]);
        assert!(!verify_audit_records(&tampered_signer));
    }

    #[test]
    fn approval_challenge_binds_signers_without_ticket() {
        let approver = KeyPair::generate().expect("generate p256 keypair");
        let target = UInt160::from([0x11; 20]);
        let signer_a = [0xAA; 32];
        let signer_b = [0xBB; 32];
        let vault = PolicyVault::new();
        vault.register_session(SessionPolicy {
            session_id: "s-no-ticket".to_string(),
            expires_at_ms: 10_000,
            max_fee_per_tx_datoshi: 100,
            max_spend_per_tx_datoshi: 50,
            max_spend_per_window_datoshi: 50,
            window_ms: 1_000,
            allowed_contracts: BTreeSet::from([target]),
            require_simulation_ticket: false,
            approver_pubkey: Some(approver.compressed_public_key()),
        });
        let exp = 5_000;
        let challenge =
            build_approval_challenge("s-no-ticket", &target, 10, 500, None, Some(&signer_a), exp);
        let sig: [u8; 64] = approver.sign(&challenge).unwrap().try_into().unwrap();
        let approval = PasskeyApproval {
            signature: sig,
            expires_at_ms: exp,
        };
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "s-no-ticket".to_string(),
                script_hash: target,
                fee_datoshi: 10,
                spend_datoshi: 500,
                simulation_ticket: None,
                signers_digest: Some(signer_b),
                now_ms: 1_000,
                human_approval: Some(approval.clone()),
            }),
            VaultDecision::Denied { .. }
        ));
        assert!(matches!(
            vault.evaluate(&VaultRequest {
                session_id: "s-no-ticket".to_string(),
                script_hash: target,
                fee_datoshi: 10,
                spend_datoshi: 500,
                simulation_ticket: None,
                signers_digest: None,
                now_ms: 1_000,
                human_approval: Some(approval.clone()),
            }),
            VaultDecision::Denied { .. }
        ));
        assert_eq!(
            vault.evaluate(&VaultRequest {
                session_id: "s-no-ticket".to_string(),
                script_hash: target,
                fee_datoshi: 10,
                spend_datoshi: 500,
                simulation_ticket: None,
                signers_digest: Some(signer_a),
                now_ms: 1_000,
                human_approval: Some(approval),
            }),
            VaultDecision::Approved
        );
    }
}
