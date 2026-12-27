use super::{
    Access, AccessError, AccessResult, Runtime,
    policy::{AgentLevel, Factor, Policy},
};
use crate::admin::{SigningStage, council_analysis::CouncilSample};
use rand::{RngCore, rngs::OsRng};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{net::IpAddr, time::Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const SIGNATURE_TTL: u64 = 120;
const COUNCIL_TICKET_TTL: u64 = 300;
const ENROLLMENT_TTL: u64 = 300;

/// Wall time provides the displayed deadlines and bounds suspend time.
/// Elapsed time keeps those lifetimes bounded across a clock correction.
/// OTP steps always use the actual UTC timestamp.
#[derive(Clone, Copy)]
struct Issued {
    unix: u64,
    at: Instant,
}

impl Issued {
    fn now(unix: u64) -> Self {
        Self {
            unix,
            at: Instant::now(),
        }
    }

    fn expired(self, now: Self, seconds: u64) -> bool {
        now.unix.saturating_sub(self.unix) >= seconds
            || now.at.saturating_duration_since(self.at).as_secs() >= seconds
    }
}

pub(super) struct Session {
    id: uuid::Uuid,
    pub(super) source: IpAddr,
    created: Issued,
    last_seen: Issued,
    csrf: Zeroizing<String>,
    enrollment: Option<(Factor, Issued)>,
    pending: Option<PendingReview>,
    council_ticket: Option<([u8; 32], Issued)>,
}

struct SigningApproval {
    challenge: String,
    stage: SigningStage,
    context: Value,
}

// Only signing previews have an approval. Analysis never takes an approval
// challenge and cannot be used to recover the original transaction context.
struct PendingReview {
    issued: Issued,
    approval: Option<SigningApproval>,
    council: Option<(String, CouncilSample)>,
}

pub(crate) struct Login {
    pub cookie: Zeroizing<String>,
    pub ttl_secs: u64,
    pub report: Value,
}

/// Internal server capability. The public session id is only for display and revocation.
#[derive(Clone)]
pub(crate) struct Grant {
    pub source: Option<IpAddr>,
    key: Option<[u8; 32]>,
}

pub(crate) struct Proof<'a> {
    pub cookie: &'a str,
    pub csrf: &'a str,
    pub code: &'a str,
    pub source: IpAddr,
    pub now: u64,
    pub interactive: bool,
}

/// A write is either protected here or checked atomically with its action.
/// Signing and access management consume their factor under the same lock as
/// the pending challenge or policy change, after parsing the bounded body.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Read,
    Change,
    Sensitive,
    ManageAccess(AccessResult<()>),
    Preview,
    Signing,
    Logout,
}

impl Grant {
    pub(in crate::admin) fn is_browser(&self) -> bool {
        self.key.is_some()
    }

    pub(in crate::admin) fn bearer(source: Option<IpAddr>) -> Self {
        Self { source, key: None }
    }
}

fn random_token() -> Zeroizing<String> {
    let mut data = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(data.as_mut());
    Zeroizing::new(hex::encode(data.as_slice()))
}

impl Runtime {
    fn purge(&mut self, now: u64) {
        self.purge_at(Issued::now(now));
    }

    fn purge_at(&mut self, now: Issued) {
        let p = &self.saved.policy;
        self.sessions.retain(|_, session| {
            if session
                .pending
                .as_ref()
                .is_some_and(|p| p.issued.expired(now, SIGNATURE_TTL))
            {
                session.pending = None;
            }
            if session
                .council_ticket
                .is_some_and(|(_, issued)| issued.expired(now, COUNCIL_TICKET_TTL))
            {
                session.council_ticket = None;
            }
            if session
                .enrollment
                .as_ref()
                .is_some_and(|(_, issued)| issued.expired(now, ENROLLMENT_TTL))
            {
                session.enrollment = None;
            }
            !session.created.expired(now, p.lifetime_minutes * 60)
                && !session.last_seen.expired(now, p.idle_minutes * 60)
        });
    }

    fn session_key(&self, grant: &Grant) -> AccessResult<[u8; 32]> {
        grant
            .key
            .filter(|key| {
                self.sessions
                    .get(key)
                    .is_some_and(|s| Some(s.source) == grant.source)
            })
            .ok_or(AccessError::SessionRequired)
    }

    fn report(&self, session: &Session, can_sign: bool) -> Value {
        json!({
            "authenticated":true, "source":session.source, "session_id":session.id,
            "csrf":session.csrf.as_str(), "expires_at": session.created.unix.saturating_add(self.saved.policy.lifetime_minutes * 60),
            "idle_minutes":self.saved.policy.idle_minutes, "otp_enabled":self.saved.factor.is_some(),
            "otp_for_all_changes": self.saved.policy.otp_for_all_changes,
            "signing_enabled":can_sign && self.saved.policy.allow_signing && self.saved.factor.is_some(),
            "model_analysis_enabled":self.saved.policy.allow_model_analysis,
            "requests_per_second":self.saved.policy.requests_per_second,
            "burst":self.saved.policy.burst,
        })
    }
}

impl Access {
    fn consume_code(&self, state: &mut Runtime, code: &str, now: u64) -> AccessResult<()> {
        if state.saved.factor.is_some() {
            if code.is_empty() {
                return Err(AccessError::Otp);
            }
            let mut next = state.saved.clone();
            let factor = next.factor.as_mut().ok_or(AccessError::Forbidden)?;
            factor.verify(code, now)?;
            next.persist(self.options.policy_file.as_deref())?;
            state.saved = next;
        }
        Ok(())
    }

    pub(in crate::admin) fn allow_token(&self) -> bool {
        let state = self.state.lock();
        state.saved.policy.allow_bearer && state.saved.factor.is_none()
    }

    pub(in crate::admin) fn allow_model(&self) -> bool {
        self.state.lock().saved.policy.allow_model_analysis
    }

    fn require_signing(&self, state: &Runtime) -> AccessResult<()> {
        if self.options.manual_signing
            && state.saved.policy.allow_signing
            && state.saved.factor.is_some()
        {
            Ok(())
        } else {
            Err(AccessError::Forbidden)
        }
    }

    /// Keep only the latest ticket fingerprint for this browser session.
    /// The node owns the signed packet and enforces its own expiry.
    pub(in crate::admin) fn bind_council_ticket(
        &self,
        grant: &Grant,
        ticket: &str,
        now: u64,
    ) -> AccessResult<()> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        self.require_signing(&state)?;
        let session = state
            .sessions
            .get_mut(&key)
            .ok_or(AccessError::SessionRequired)?;
        session.council_ticket = Some((Sha256::digest(ticket.as_bytes()).into(), Issued::now(now)));
        Ok(())
    }

    /// The original approval checked a fresh code. A separate submission
    /// remains a write, so recheck the session and current policy as well.
    pub(in crate::admin) fn authorize_council_submission(
        &self,
        grant: &Grant,
        ticket: &str,
        code: &str,
        now: u64,
    ) -> AccessResult<()> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        self.require_signing(&state)?;
        let digest = Sha256::digest(ticket.as_bytes());
        if !state.sessions[&key]
            .council_ticket
            .is_some_and(|(expected, _)| bool::from(expected.as_slice().ct_eq(&digest)))
        {
            return Err(AccessError::Invalid("Council ticket expired or replaced"));
        }
        if state.saved.policy.otp_for_all_changes {
            self.consume_code(&mut state, code, now)?;
        }
        // Consume before any network IO, including ambiguous delivery.
        state
            .sessions
            .get_mut(&key)
            .ok_or(AccessError::SessionRequired)?
            .council_ticket = None;
        Ok(())
    }

    pub(in crate::admin) fn prepare_signature(
        &self,
        grant: &Grant,
        context: Value,
        preview: &Value,
        now: u64,
    ) -> AccessResult<Value> {
        let stage = SigningStage::approved(preview);
        let council = CouncilSample::from_preview(preview);
        self.prepare_review(grant, Some((stage, context)), council, now)
    }

    pub(in crate::admin) fn prepare_inspection(
        &self,
        grant: &Grant,
        council: CouncilSample,
        now: u64,
    ) -> AccessResult<Value> {
        self.prepare_review(grant, None, Some(council), now)
    }

    fn prepare_review(
        &self,
        grant: &Grant,
        context: Option<(SigningStage, Value)>,
        council: Option<CouncilSample>,
        now: u64,
    ) -> AccessResult<Value> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        let mut result = json!({"expires_at":now.saturating_add(SIGNATURE_TTL)});
        let approval = if let Some((stage, context)) = context {
            self.require_signing(&state)?;
            let challenge = uuid::Uuid::new_v4().to_string();
            result["challenge"] = json!(challenge);
            Some(SigningApproval {
                challenge,
                stage,
                context,
            })
        } else {
            result["read_only"] = Value::Bool(true);
            None
        };
        let council = council.map(|sample| {
            let id = uuid::Uuid::new_v4().to_string();
            result["review_id"] = json!(id);
            let evidence = &sample.evidence["council"];
            result["signals"] = json!({
                "near_fee_limit":evidence["near_fee_limit"],
                "tight_network_fee":evidence["tight_network_fee"],
                "tight_system_fee":evidence["tight_system_fee"]
            });
            (id, sample)
        });
        let session = state
            .sessions
            .get_mut(&key)
            .ok_or(AccessError::SessionRequired)?;
        session.pending = Some(PendingReview {
            issued: Issued::now(now),
            approval,
            council,
        });
        Ok(result)
    }

    /// Return the redacted projection without consuming the approval or
    /// exposing its signing context. Recheck after inference as well.
    pub(in crate::admin) fn council_sample(
        &self,
        grant: &Grant,
        review_id: &str,
        now: u64,
    ) -> AccessResult<CouncilSample> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        if !state.saved.policy.allow_model_analysis {
            return Err(AccessError::Forbidden);
        }
        state.sessions[&key]
            .pending
            .as_ref()
            .and_then(|preview| preview.council.as_ref())
            .filter(|(id, _)| id == review_id)
            .map(|(_, sample)| sample.clone())
            .ok_or(AccessError::Invalid("Council preview expired or replaced"))
    }

    /// Only a reviewed payload stored by the server can be signed. Take it
    /// exactly once, even if the backend fails after producing a signature.
    pub(in crate::admin) fn take_signature(
        &self,
        grant: &Grant,
        challenge: &str,
        code: &str,
        now: u64,
    ) -> AccessResult<(SigningStage, Value)> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        self.require_signing(&state)?;
        if !state.sessions[&key]
            .pending
            .as_ref()
            .and_then(|preview| preview.approval.as_ref())
            .is_some_and(|approval| approval.challenge == challenge)
        {
            return Err(AccessError::Invalid(
                "signature preview expired or replaced",
            ));
        }
        self.consume_code(&mut state, code, now)?;
        let pending = state
            .sessions
            .get_mut(&key)
            .and_then(|s| s.pending.take())
            .and_then(|preview| preview.approval)
            .ok_or(AccessError::Forbidden)?;
        Ok((pending.stage, pending.context))
    }

    pub(in crate::admin) fn login(
        &self,
        source: IpAddr,
        code: &str,
        now: u64,
    ) -> AccessResult<Login> {
        let mut state = self.state.lock();
        state.purge(now);
        if !state.networks.permits(Some(source)) {
            return Err(AccessError::Forbidden);
        }
        self.consume_code(&mut state, code, now)?;
        // A successful login can recover from the session limit even when devices are lost.
        if state.sessions.len() >= state.saved.policy.max_sessions
            && let Some(oldest) = state
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_seen.at)
                .map(|(k, _)| *k)
        {
            state.sessions.remove(&oldest);
        }
        let cookie = random_token();
        let issued = Issued::now(now);
        let session = Session {
            id: uuid::Uuid::new_v4(),
            source,
            created: issued,
            last_seen: issued,
            csrf: random_token(),
            enrollment: None,
            pending: None,
            council_ticket: None,
        };
        let report = state.report(&session, self.options.manual_signing);
        state
            .sessions
            .insert(Sha256::digest(cookie.as_bytes()).into(), session);
        Ok(Login {
            cookie,
            ttl_secs: state.saved.policy.lifetime_minutes * 60,
            report,
        })
    }

    pub(in crate::admin) fn authorize_session(
        &self,
        proof: Proof<'_>,
        operation: Operation,
    ) -> AccessResult<Grant> {
        let key: [u8; 32] = Sha256::digest(proof.cookie.as_bytes()).into();
        let mut state = self.state.lock();
        state.purge(proof.now);
        if !state.networks.permits(Some(proof.source)) {
            return Err(AccessError::Forbidden);
        }
        let session = state
            .sessions
            .get(&key)
            .filter(|s| s.source == proof.source)
            .ok_or(AccessError::SessionRequired)?;
        let change = operation != Operation::Read;
        if change && !bool::from(session.csrf.as_bytes().ct_eq(proof.csrf.as_bytes())) {
            return Err(AccessError::Forbidden);
        }
        match operation {
            Operation::Signing => self.require_signing(&state)?,
            Operation::ManageAccess(confirmation) => confirmation?,
            Operation::Change if !state.saved.policy.otp_for_all_changes => {}
            Operation::Change | Operation::Sensitive => {
                self.consume_code(&mut state, proof.code, proof.now)?;
            }
            Operation::Read | Operation::Preview | Operation::Logout => {}
        }
        let session = state
            .sessions
            .get_mut(&key)
            .ok_or(AccessError::SessionRequired)?;
        if proof.interactive || change {
            session.last_seen = Issued::now(proof.now);
        }
        Ok(Grant {
            key: Some(key),
            source: Some(proof.source),
        })
    }

    pub(in crate::admin) fn report(
        &self,
        grant: &Grant,
        detailed: bool,
        now: u64,
    ) -> AccessResult<Value> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        let session = &state.sessions[&key];
        let mut report = state.report(session, self.options.manual_signing);
        if detailed {
            report["policy"] = json!(state.saved.policy);
            report["policy"]["agent_access"] =
                json!(state.saved.policy.agent_access.unwrap_or_default());
            report["agent_configured"] = json!(state.agent_control.is_some());
            report["agent_control_configured"] = json!(state.agent_control == Some(true));
            report["persistent"] = json!(self.options.policy_file.is_some());
            report["signing_available"] = json!(self.options.manual_signing);
            report["sessions"] = json!(state.sessions.values().map(|s|
                json!({"id":s.id,"source":s.source,"created":s.created.unix,"last_seen":s.last_seen.unix,"current":s.id==session.id})
            ).collect::<Vec<_>>());
            report["bans"] = json!(
                state
                    .clients
                    .iter()
                    .filter(|(_, c)| c.banned_until > now)
                    .map(|(ip, c)| json!({"source":ip,"until":c.banned_until}))
                    .collect::<Vec<_>>()
            );
            report["events"] = json!(state.events);
        }
        Ok(report)
    }

    pub(in crate::admin) fn logout(&self, grant: &Grant) -> AccessResult<()> {
        let mut state = self.state.lock();
        let key = state.session_key(grant)?;
        state.sessions.remove(&key);
        Ok(())
    }

    pub(in crate::admin) fn change(
        &self,
        grant: &Grant,
        command: Command,
        code: &str,
        now: u64,
    ) -> AccessResult<Value> {
        let mut state = self.state.lock();
        state.purge(now);
        let key = state.session_key(grant)?;
        let mut next = state.saved.clone();
        if let Some(factor) = &mut next.factor {
            if code.is_empty() {
                return Err(AccessError::Otp);
            }
            factor.verify(code, now)?;
        }
        match command {
            Command::Revoke { id } => {
                if !state.sessions.values().any(|session| session.id == id) {
                    return Err(AccessError::Invalid("session has already ended"));
                }
                if next.factor.is_some() {
                    next.persist(self.options.policy_file.as_deref())?;
                    state.saved = next;
                }
                state.sessions.retain(|_, s| s.id != id);
                return Ok(json!({"ok":true}));
            }
            Command::Unban { source } => {
                let target = Some(super::canonical_source_key(source));
                if !state
                    .clients
                    .get(&target)
                    .is_some_and(|client| client.banned_until > now)
                {
                    return Err(AccessError::Invalid("no active ban for this source"));
                }
                if next.factor.is_some() {
                    next.persist(self.options.policy_file.as_deref())?;
                    state.saved = next;
                }
                state.clients.remove(&target);
                return Ok(json!({"ok":true}));
            }
            Command::Set { mut policy } => {
                if !policy.validate()?.permits(grant.source) {
                    return Err(AccessError::Invalid(
                        "policy would lock out your current IP address",
                    ));
                }
                if policy.allow_signing && (next.factor.is_none() || !self.options.manual_signing) {
                    return Err(AccessError::Invalid(
                        "signing needs --admin-signing and an enrolled authenticator",
                    ));
                }
                // A pre-Agent client has no field for this limit. Only an
                // explicit "configured" removes a previously saved restriction.
                policy.agent_access = policy
                    .agent_access
                    .or(next.policy.agent_access)
                    .filter(|level| *level != AgentLevel::Configured);
                // Changing unrelated settings still works on a Web-only
                // restart. Only an initial grant requires a live Agent.
                if policy.agent_access == Some(AgentLevel::MfaReadOnly)
                    && (next.factor.is_none()
                        || (state.agent_control.is_none()
                            && next.policy.agent_access != Some(AgentLevel::MfaReadOnly)))
                {
                    return Err(AccessError::Invalid(
                        "monitoring requires an enrolled authenticator and --agent",
                    ));
                }
                // Never store a latent bearer grant while MFA is active.
                policy.allow_bearer &= next.factor.is_none();
                next.policy = policy;
            }
            Command::Enroll => {
                if next.factor.is_some() {
                    return Err(AccessError::Invalid("already enrolled"));
                }
                let mut bytes = Zeroizing::new([0u8; 20]);
                OsRng.fill_bytes(bytes.as_mut());
                let secret = totp_rs::Secret::from(bytes.as_slice());
                let factor = Factor {
                    secret: Zeroizing::new(secret.to_base32()),
                    last_step: 0,
                };
                let uri =
                    Zeroizing::new(factor.totp()?.to_url().map_err(|_| AccessError::Storage)?);
                let qr = qrcode::QrCode::new(uri.as_bytes()).map_err(|_| AccessError::Storage)?;
                let image: Vec<String> = (0..qr.width())
                    .map(|y| {
                        (0..qr.width())
                            .map(|x| {
                                if qr[(x, y)] == qrcode::Color::Dark {
                                    '1'
                                } else {
                                    '0'
                                }
                            })
                            .collect()
                    })
                    .collect();
                let until = now.saturating_add(ENROLLMENT_TTL);
                let response =
                    json!({"secret":factor.secret.as_str(),"qr":image,"expires_at":until});
                state
                    .sessions
                    .get_mut(&key)
                    .ok_or(AccessError::SessionRequired)?
                    .enrollment = Some((factor, Issued::now(now)));
                return Ok(response);
            }
            Command::Activate { code } => {
                if next.factor.is_some() {
                    return Err(AccessError::Forbidden);
                }
                let (mut factor, _) = state.sessions[&key]
                    .enrollment
                    .clone()
                    .ok_or(AccessError::Invalid("start a new authenticator enrollment"))?;
                factor.verify(code.as_str(), now)?;
                next.factor = Some(factor);
                // Removing the factor later must not re-enable an older automation grant.
                next.policy.allow_bearer = false;
            }
            Command::Disable => {
                next.factor = None;
                next.policy.allow_bearer = false;
                next.policy.allow_signing = false;
                if next.policy.agent_access == Some(AgentLevel::MfaReadOnly) {
                    next.policy.agent_access = Some(AgentLevel::Off);
                }
            }
        }
        let networks = next.policy.validate()?;
        next.persist(self.options.policy_file.as_deref())?;
        state.saved = next;
        state.networks = networks;
        // Changes revoke all other sessions, pending approvals, tickets and enrollments.
        state.sessions.retain(|k, _| *k == key);
        let session = state
            .sessions
            .get_mut(&key)
            .ok_or(AccessError::SessionRequired)?;
        session.pending = None;
        session.council_ticket = None;
        session.enrollment = None;
        state.purge(now);
        Ok(json!({"ok":true}))
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    Set { policy: Policy },
    Enroll,
    Activate { code: Zeroizing<String> },
    Disable,
    Revoke { id: uuid::Uuid },
    Unban { source: IpAddr },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_correction_cannot_extend_an_idle_session_or_review_window() {
        let access = Access::default();
        let wall = 1_810_000_020;
        let login = access
            .login(std::net::Ipv4Addr::LOCALHOST.into(), "", wall)
            .unwrap();
        let key: [u8; 32] = Sha256::digest(login.cookie.as_bytes()).into();
        let mut state = access.state.lock();
        let idle = state.saved.policy.idle_minutes * 60;
        let session = state.sessions.get_mut(&key).unwrap();
        let issued = session.created;
        session.council_ticket = Some(([0u8; 32], issued));
        session.pending = Some(PendingReview {
            issued,
            approval: Some(SigningApproval {
                challenge: "sample".into(),
                stage: SigningStage::approved(&Value::Null),
                context: Value::Null,
            }),
            council: None,
        });
        let after = |elapsed| Issued {
            unix: wall - 3,
            at: issued.at + std::time::Duration::from_secs(elapsed),
        };
        state.purge_at(after(SIGNATURE_TTL - 1));
        assert!(state.sessions[&key].pending.is_some());
        state.purge_at(after(SIGNATURE_TTL));
        assert!(state.sessions[&key].pending.is_none());
        state.purge_at(after(COUNCIL_TICKET_TTL - 1));
        assert!(state.sessions[&key].council_ticket.is_some());
        state.purge_at(after(COUNCIL_TICKET_TTL));
        assert!(state.sessions[&key].council_ticket.is_none());
        state.purge_at(after(idle - 1));
        assert!(state.sessions.contains_key(&key));
        state.purge_at(after(idle));
        assert!(state.sessions.is_empty());

        // A forward correction can expire a challenge early even if
        // monotonic time did not advance during system sleep.
        assert!(issued.expired(
            Issued {
                unix: wall + ENROLLMENT_TTL,
                ..issued
            },
            ENROLLMENT_TTL
        ));
    }
}
