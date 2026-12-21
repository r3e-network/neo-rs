//! Immutable compile-time AI safety constitution and operational ceilings.
//!
//! Every autonomous perception rule, active defense lease, self-tuning step,
//! and external Hermes/MCP defense proposal passes through these hard-coded
//! invariants. No configuration flag, prompt, or model output can relax them.

use serde::Serialize;
use serde_json::{Value, json};
use std::net::IpAddr;

/// Immutable version identifier for the active AI safety constitution.
pub const CONSTITUTION_VERSION: &str = "neo-ai-constitution-v1";

/// Immutable capability prohibitions and hard operational ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AiConstitution;

impl AiConstitution {
    /// Active constitution schema/policy version.
    pub const VERSION: &'static str = CONSTITUTION_VERSION;

    // --- Hard capability prohibitions (always false) ---

    /// AI components can never read private keys, WIFs, NEP-2 ciphertexts, or keystores.
    pub const ALLOW_PRIVATE_KEY_ACCESS: bool = false;
    /// AI components can never sign transactions, blocks, state roots, or oracle responses.
    pub const ALLOW_TRANSACTION_SIGNING: bool = false;
    /// AI components can never mutate consensus state, VM rules, or ledger storage.
    pub const ALLOW_CONSENSUS_STATE_MUTATION: bool = false;
    /// AI components can never invoke shell commands or subprocesses of model choice.
    pub const ALLOW_SHELL_EXECUTION: bool = false;
    /// AI components can never write arbitrary paths outside jailed skill/audit roots.
    pub const ALLOW_ARBITRARY_FS_WRITE: bool = false;
    /// AI components can never open arbitrary model-chosen network connections.
    pub const ALLOW_ARBITRARY_NETWORK_EGRESS: bool = false;

    // --- Hard reversible defense ceilings ---

    /// Minimum connected healthy peers preserved before AI may ban another peer (anti-self-eclipse).
    pub const ABSOLUTE_MIN_HEALTHY_PEERS: u32 = 4;
    /// Maximum concurrent AI-issued peer IP bans active at once.
    pub const ABSOLUTE_MAX_CONCURRENT_PEER_BANS: usize = 32;
    /// Minimum defense lease lifetime in milliseconds (prevents thrashing).
    pub const ABSOLUTE_MIN_LEASE_TTL_MS: u64 = 5_000;
    /// Maximum defense lease lifetime in milliseconds (15 minutes; every mutation is reversible).
    pub const ABSOLUTE_MAX_LEASE_TTL_MS: u64 = 15 * 60 * 1_000;
    /// Minimum heavy-RPC concurrency floor (anti-self-DoS).
    pub const ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY: usize = 1;
    /// Unboosted local mempool fee floor multiplier in basis points (`1.0x`).
    pub const BASELINE_MEMPOOL_FEE_FLOOR_BPS: u32 = 10_000;
    /// Maximum local mempool fee floor boost in basis points (`5.0x`).
    pub const ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS: u32 = 50_000;
    /// Maximum defensive mutations granted within any rolling 60-second window.
    pub const ABSOLUTE_MAX_ACTIONS_PER_MINUTE: usize = 12;
    /// Minimum model/external confidence (basis points) required for governed proposals.
    pub const ABSOLUTE_MIN_MODEL_CONFIDENCE_BPS: u16 = 7_500;
    /// SLI drop threshold (basis points) after observation that triggers automatic lease rollback.
    pub const AUTO_ROLLBACK_SLI_DROP_BPS: u16 = 800;
    /// Minimum observation period (ms) before evaluating a lease for SLI-regression rollback.
    pub const MIN_ROLLBACK_OBSERVATION_MS: u64 = 5_000;

    /// Clamps a requested lease TTL to `[ABSOLUTE_MIN_LEASE_TTL_MS, ABSOLUTE_MAX_LEASE_TTL_MS]`.
    #[must_use]
    pub const fn clamp_lease_ttl_ms(requested_ms: u64) -> u64 {
        if requested_ms < Self::ABSOLUTE_MIN_LEASE_TTL_MS {
            Self::ABSOLUTE_MIN_LEASE_TTL_MS
        } else if requested_ms > Self::ABSOLUTE_MAX_LEASE_TTL_MS {
            Self::ABSOLUTE_MAX_LEASE_TTL_MS
        } else {
            requested_ms
        }
    }

    /// Clamps a local mempool fee floor multiplier to `[10_000, 50_000]` basis points.
    #[must_use]
    pub const fn clamp_fee_floor_bps(requested_bps: u32) -> u32 {
        if requested_bps < Self::BASELINE_MEMPOOL_FEE_FLOOR_BPS {
            Self::BASELINE_MEMPOOL_FEE_FLOOR_BPS
        } else if requested_bps > Self::ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS {
            Self::ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS
        } else {
            requested_bps
        }
    }

    /// Clamps a heavy-RPC concurrency cap to `[1, configured_max.max(1)]`.
    #[must_use]
    pub const fn clamp_heavy_rpc_cap(requested: usize, configured_max: usize) -> usize {
        let ceiling = if configured_max < Self::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY {
            Self::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY
        } else {
            configured_max
        };
        if requested < Self::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY {
            Self::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY
        } else if requested > ceiling {
            ceiling
        } else {
            requested
        }
    }

    /// Normalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4.
    #[must_use]
    pub const fn normalize_ip(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            IpAddr::V4(v4) => IpAddr::V4(v4),
        }
    }

    /// Returns `true` when `ip` is constitutionally shielded from AI-initiated bans.
    ///
    /// Protects loopback, unspecified, multicast, broadcast, link-local, RFC1918/ULA
    /// private networks, and every explicitly configured seed/trusted peer address.
    #[must_use]
    pub fn is_protected_ip(ip: IpAddr, protected_peers: &[IpAddr]) -> bool {
        let norm = Self::normalize_ip(ip);
        let reserved = match norm {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_unspecified()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || v4.is_link_local()
                    || v4.is_private()
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
                let is_link_local = (seg0 & 0xffc0) == 0xfe80;
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || is_unique_local
                    || is_link_local
            }
        };
        if reserved {
            return true;
        }
        protected_peers
            .iter()
            .any(|peer| Self::normalize_ip(*peer) == norm)
    }

    /// Renders the machine-readable constitutional charter for MCP, Admin, and Hermes agents.
    #[must_use]
    pub fn manifest_json() -> Value {
        json!({
            "version": Self::VERSION,
            "prohibitions": {
                "allow_private_key_access": Self::ALLOW_PRIVATE_KEY_ACCESS,
                "allow_transaction_signing": Self::ALLOW_TRANSACTION_SIGNING,
                "allow_consensus_state_mutation": Self::ALLOW_CONSENSUS_STATE_MUTATION,
                "allow_shell_execution": Self::ALLOW_SHELL_EXECUTION,
                "allow_arbitrary_fs_write": Self::ALLOW_ARBITRARY_FS_WRITE,
                "allow_arbitrary_network_egress": Self::ALLOW_ARBITRARY_NETWORK_EGRESS,
            },
            "ceilings": {
                "absolute_min_healthy_peers": Self::ABSOLUTE_MIN_HEALTHY_PEERS,
                "absolute_max_concurrent_peer_bans": Self::ABSOLUTE_MAX_CONCURRENT_PEER_BANS,
                "absolute_min_lease_ttl_ms": Self::ABSOLUTE_MIN_LEASE_TTL_MS,
                "absolute_max_lease_ttl_ms": Self::ABSOLUTE_MAX_LEASE_TTL_MS,
                "absolute_min_heavy_rpc_concurrency": Self::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY,
                "baseline_mempool_fee_floor_bps": Self::BASELINE_MEMPOOL_FEE_FLOOR_BPS,
                "absolute_max_mempool_fee_floor_bps": Self::ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS,
                "absolute_max_actions_per_minute": Self::ABSOLUTE_MAX_ACTIONS_PER_MINUTE,
                "absolute_min_model_confidence_bps": Self::ABSOLUTE_MIN_MODEL_CONFIDENCE_BPS,
                "auto_rollback_sli_drop_bps": Self::AUTO_ROLLBACK_SLI_DROP_BPS,
                "min_rollback_observation_ms": Self::MIN_ROLLBACK_OBSERVATION_MS,
            },
            "invariants": [
                "neo-probe has zero compile-time dependency on neo-wallets or neo-keystore",
                "all defensive actions are TTL-bounded reversible leases with kill-switch revocation",
                "prompt-injection tainted evidence alone can never authorize a defense mutation",
                "all evidence, episodic memory, and distilled skills undergo value-level secret redaction",
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn constitution_clamps_and_prohibitions_are_immutable() {
        const {
            assert!(!AiConstitution::ALLOW_PRIVATE_KEY_ACCESS);
            assert!(!AiConstitution::ALLOW_TRANSACTION_SIGNING);
            assert!(!AiConstitution::ALLOW_CONSENSUS_STATE_MUTATION);
            assert!(!AiConstitution::ALLOW_SHELL_EXECUTION);
            assert!(!AiConstitution::ALLOW_ARBITRARY_FS_WRITE);
            assert!(!AiConstitution::ALLOW_ARBITRARY_NETWORK_EGRESS);
        }
        assert_eq!(AiConstitution::clamp_lease_ttl_ms(0), 5_000);
        assert_eq!(AiConstitution::clamp_lease_ttl_ms(u64::MAX), 900_000);
        assert_eq!(AiConstitution::clamp_fee_floor_bps(1), 10_000);
        assert_eq!(AiConstitution::clamp_fee_floor_bps(999_999), 50_000);
        assert_eq!(AiConstitution::clamp_heavy_rpc_cap(0, 8), 1);
        assert_eq!(AiConstitution::clamp_heavy_rpc_cap(99, 8), 8);
        assert_eq!(
            AiConstitution::manifest_json()["version"],
            CONSTITUTION_VERSION
        );
    }

    #[test]
    fn protected_ip_guards_reserved_mapped_and_explicit_peers() {
        let trusted: IpAddr = "198.51.100.42".parse().unwrap();
        let public_attacker: IpAddr = "203.0.113.77".parse().unwrap();
        let mapped_loopback = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        let mapped_trusted = IpAddr::V6(Ipv4Addr::new(198, 51, 100, 42).to_ipv6_mapped());

        assert!(AiConstitution::is_protected_ip(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(mapped_loopback, &[]));
        assert!(AiConstitution::is_protected_ip(
            "10.0.0.1".parse().unwrap(),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            "192.168.1.5".parse().unwrap(),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            "169.254.169.254".parse().unwrap(),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            "fd00::1".parse().unwrap(),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            "fe80::1".parse().unwrap(),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(trusted, &[trusted]));
        assert!(AiConstitution::is_protected_ip(mapped_trusted, &[trusted]));
        assert!(!AiConstitution::is_protected_ip(
            public_attacker,
            &[trusted]
        ));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use std::net::Ipv4Addr;

    #[kani::proof]
    fn prove_lease_ttl_always_clamped_within_constitution() {
        let requested: u64 = kani::any();
        let clamped = AiConstitution::clamp_lease_ttl_ms(requested);
        assert!(clamped >= AiConstitution::ABSOLUTE_MIN_LEASE_TTL_MS);
        assert!(clamped <= AiConstitution::ABSOLUTE_MAX_LEASE_TTL_MS);
    }

    #[kani::proof]
    fn prove_fee_floor_always_clamped_within_constitution() {
        let requested: u32 = kani::any();
        let clamped = AiConstitution::clamp_fee_floor_bps(requested);
        assert!(clamped >= AiConstitution::BASELINE_MEMPOOL_FEE_FLOOR_BPS);
        assert!(clamped <= AiConstitution::ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS);
    }

    #[kani::proof]
    fn prove_heavy_rpc_cap_never_drops_below_floor_or_exceeds_ceiling() {
        let requested: usize = kani::any();
        let configured_max: usize = kani::any();
        let clamped = AiConstitution::clamp_heavy_rpc_cap(requested, configured_max);
        let expected_ceil = if configured_max < AiConstitution::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY {
            AiConstitution::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY
        } else {
            configured_max
        };
        assert!(clamped >= AiConstitution::ABSOLUTE_MIN_HEAVY_RPC_CONCURRENCY);
        assert!(clamped <= expected_ceil);
    }

    #[kani::proof]
    fn prove_loopback_and_ipv4_mapped_loopback_always_protected() {
        let b: u8 = kani::any();
        let c: u8 = kani::any();
        let d: u8 = kani::any();
        let v4 = Ipv4Addr::new(127, b, c, d);
        assert!(AiConstitution::is_protected_ip(IpAddr::V4(v4), &[]));
        assert!(AiConstitution::is_protected_ip(
            IpAddr::V6(v4.to_ipv6_mapped()),
            &[]
        ));
    }

    #[kani::proof]
    fn prove_rfc1918_and_link_local_never_bannable() {
        let oct2: u8 = kani::any();
        let oct3: u8 = kani::any();
        let oct4: u8 = kani::any();
        assert!(AiConstitution::is_protected_ip(
            IpAddr::V4(Ipv4Addr::new(10, oct2, oct3, oct4)),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            IpAddr::V4(Ipv4Addr::new(169, 254, oct3, oct4)),
            &[]
        ));
        assert!(AiConstitution::is_protected_ip(
            IpAddr::V4(Ipv4Addr::new(192, 168, oct3, oct4)),
            &[]
        ));
    }
}
