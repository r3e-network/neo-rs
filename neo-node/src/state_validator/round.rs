//! One StateService verification round. Only messages already accepted by
//! the ordinary extensible-inventory verifier reach this module.
use super::Signer;
use anyhow::{Context, Result, ensure};
use neo_cryptography::{Crypto, ECPoint};
use neo_execution::Contract;
use neo_primitives::{
    UInt160,
    codec::{BinaryWriter, Serializable},
    consensus::required_signatures,
};
use neo_protocol::{
    get_sign_data,
    payloads::{Witness, extensible::Extensible},
};
use neo_system::state_service::{STATE_SERVICE_CATEGORY, StateRoot};
use neo_vm::ScriptBuilder;
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

// Neo.Plugins.StateService VerificationService and VerificationContext.
pub(super) const WINDOW: u32 = 10;
const ANNOUNCEMENT_WINDOW: u32 = 100;
const VOTE: u8 = 0;
const ANNOUNCEMENT: u8 = 1;
const SIGNATURE_LENGTH: usize = 64;
const VOTE_LENGTH: usize = 1 + 4 + 4 + 1 + SIGNATURE_LENGTH;

pub(super) struct Round {
    pub root: StateRoot,
    validators: Vec<ECPoint>,
    local: usize,
    signatures: BTreeMap<usize, Vec<u8>>,
    vote: Option<Extensible>,
    notice: Option<Extensible>,
    pub next: Instant,
    retry: u32,
}

impl Round {
    pub(super) fn new(
        root: StateRoot,
        validators: Vec<ECPoint>,
        local: usize,
        now: Instant,
    ) -> Result<Self> {
        ensure!(
            local < validators.len() && validators.windows(2).all(|p| p[0] < p[1]),
            "invalid state validator list"
        );
        ensure!(
            root.index.checked_add(ANNOUNCEMENT_WINDOW).is_some(),
            "state message window overflows"
        );
        ensure!(
            root.version == 0 && root.witness.is_none(),
            "expected an unsigned local root"
        );
        Ok(Self {
            root,
            validators,
            local,
            signatures: BTreeMap::new(),
            vote: None,
            notice: None,
            next: now + Duration::from_secs(3),
            retry: 0,
        })
    }

    pub(super) fn matches(&self, validators: &[ECPoint]) -> bool {
        self.validators == validators
    }

    fn quorum(&self) -> usize {
        required_signatures(self.validators.len())
    }

    // Each retry rotates backwards by one validator, including at height 0.
    pub(super) fn is_sender(&self) -> bool {
        let n = self.validators.len();
        (self.root.index as usize % n + n - self.retry as usize % n) % n == self.local
    }

    pub(super) fn due_for_notice(&self) -> bool {
        self.vote.is_some() && self.is_sender() && self.signatures.len() >= self.quorum()
    }

    pub(super) fn notice_ready(&self) -> bool {
        self.notice.is_none() && self.due_for_notice()
    }

    pub(super) fn retry_after(&mut self, interval: Duration) {
        self.next = Instant::now()
            + interval
                .saturating_mul(1 << self.retry.min(6))
                .min(Duration::from_secs(180));
        self.retry = self.retry.saturating_add(1);
    }

    /// N3 Vote is [0, validator index (i32 LE), root index (u32 LE),
    /// VarBytes(64 bytes)]. The outer sender must also own the indicated slot.
    pub(super) fn receive(&mut self, payload: &Extensible, network: u32) -> Result<bool> {
        let data = &payload.data;
        if payload.category != STATE_SERVICE_CATEGORY
            || data.len() != VOTE_LENGTH
            || data[0] != VOTE
            || data[9] != SIGNATURE_LENGTH as u8
            || payload.valid_block_start != self.root.index
            || payload.valid_block_end != self.root.index + WINDOW
            || data[5..9] != self.root.index.to_le_bytes()
        {
            return Ok(false);
        }
        let i = usize::try_from(u32::from_le_bytes(data[1..5].try_into()?))?;
        let Some(key) = self.validators.get(i) else {
            return Ok(false);
        };
        if i == self.local
            || self.signatures.contains_key(&i)
            || self.signatures.len() >= self.quorum()
            || Contract::create_signature_contract(key.clone()).script_hash() != payload.sender
            || !Crypto::verify_signature(
                &get_sign_data(&self.root, network)?,
                &data[10..],
                key.as_bytes(),
            )
        {
            return Ok(false);
        }
        self.signatures.insert(i, data[10..].to_vec());
        Ok(true)
    }

    fn vote_contents(&self, signature: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            signature.len() == SIGNATURE_LENGTH,
            "invalid local state signature length"
        );
        let mut data = Vec::with_capacity(VOTE_LENGTH);
        data.push(VOTE);
        data.extend_from_slice(&i32::try_from(self.local)?.to_le_bytes());
        data.extend_from_slice(&self.root.index.to_le_bytes());
        data.push(SIGNATURE_LENGTH as u8);
        data.extend_from_slice(signature);
        Ok(data)
    }

    fn envelope(&self, sender: UInt160, data: Vec<u8>, window: u32) -> Extensible {
        let mut payload = Extensible::new();
        payload.category = STATE_SERVICE_CATEGORY.into();
        payload.valid_block_start = self.root.index;
        payload.valid_block_end = self.root.index + window;
        payload.sender = sender;
        payload.data = data;
        payload
    }

    pub(super) async fn vote(&mut self, signer: &Signer) -> Result<Extensible> {
        if let Some(payload) = &self.vote {
            return Ok(payload.clone());
        }
        let sig = signer.sign(&self.root, "state-root", &self.root).await?;
        let data = self.vote_contents(&sig)?;
        let mut payload = self.envelope(signer.account, data, WINDOW);
        signer
            .witness(&self.root, "state-vote-envelope", &mut payload)
            .await?;
        self.signatures.insert(self.local, sig);
        self.vote = Some(payload.clone());
        Ok(payload)
    }

    fn signed_root(&self) -> Result<StateRoot> {
        ensure!(
            self.signatures.len() >= self.quorum(),
            "not enough state votes"
        );
        let mut invocation = ScriptBuilder::new();
        for signature in self.signatures.values().take(self.quorum()) {
            invocation.emit_push(signature);
        }
        let mut root = self.root.clone();
        root.witness = Some(Witness::new_with_scripts(
            invocation.to_array(),
            Contract::create_multi_sig_redeem_script(self.quorum(), &self.validators),
        ));
        Ok(root)
    }

    pub(super) async fn announce(&mut self, signer: &Signer) -> Result<Extensible> {
        if let Some(payload) = &self.notice {
            return Ok(payload.clone());
        }
        ensure!(self.due_for_notice(), "not the current state-root sender");
        let root = self.signed_root()?;
        // Check the exact witness with the same gas rules, role history and
        // network magic as an incoming StateService message.
        {
            let snapshot = signer
                .system
                .try_read_snapshot()
                .context("state snapshot unavailable")?;
            ensure!(
                root.verify(signer.system.settings(), snapshot.data_cache()),
                "state quorum witness rejected"
            );
        }
        let mut data = BinaryWriter::new();
        data.write_u8(ANNOUNCEMENT)?;
        root.serialize(&mut data)?;
        let mut payload = self.envelope(signer.account, data.into_bytes(), ANNOUNCEMENT_WINDOW);
        signer
            .witness(&self.root, "state-root-envelope", &mut payload)
            .await?;
        self.notice = Some(payload.clone());
        Ok(payload)
    }
}
