//! Explicit role transitions. The web console cannot change the process role
//! or override a public key pinned by the service manager.
use super::*;
use crate::admin::profile::set_field;
use crate::config::{NodeRole, SignerKeySection, SignerProviderKind, parse_public_key};
use crate::consensus::{DbftConsensusController, Election, signing_tip_is_current};
use neo_cryptography::ECPoint;
use neo_keystore::signing::SignPurpose;
use neo_primitives::UInt160;
use neo_wallets::Contract;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(super) struct Identity {
    pub role: Option<NodeRole>,
    pub pinned: Option<String>,
    /// CLI-selected wallets and --admin-signing have their own startup checks.
    pub host_managed_wallet: bool,
    pub system: std::sync::Weak<NeoSystem>,
}

/// Record public contracts before relocking. A file-locked account also has
/// an encrypted key, but remains unavailable even with a valid password.
pub(super) struct SigningAccounts(HashMap<UInt160, Vec<u8>>);

impl SigningAccounts {
    pub(super) fn inspect_and_lock(wallet: &Nep6Wallet) -> Self {
        let scripts = wallet
            .get_accounts()
            .into_iter()
            .filter(|account| account.has_key() && !account.is_locked())
            .filter_map(|account| {
                let script = &account.contract()?.script;
                ContractHelper::is_signature_contract(script)
                    .then(|| (account.script_hash(), script.clone()))
            })
            .collect();
        wallet.lock();
        Self(scripts)
    }

    pub(super) fn permits(&self, hash: &UInt160, contract: &Contract) -> bool {
        self.0.get(hash) == Some(&contract.script)
    }

    fn contains(&self, key: &ECPoint) -> bool {
        let expected = Contract::create_signature_contract(key.clone());
        self.permits(&expected.script_hash(), &expected)
    }
}

fn parse(key: &str) -> Result<ECPoint, String> {
    parse_public_key(key, "role_public_key")
        .map_err(|_| "expected a compressed N3 public key".into())
}

fn local_signer_keys(config: &NodeConfig) -> impl Iterator<Item = &SignerKeySection> {
    config
        .signer_service
        .iter()
        .filter(|service| service.enabled)
        .flat_map(|service| &service.providers)
        .filter(|provider| provider.enabled && provider.kind == SignerProviderKind::Nep6)
        .flat_map(|provider| &provider.keys)
}

fn matches_local_signer(
    config: &NodeConfig,
    permits: impl Fn(&UInt160, &Contract) -> bool,
) -> bool {
    local_signer_keys(config).all(|key| {
        let Ok(public) = parse_public_key(&key.public_key_hex, "signer public key") else {
            return false;
        };
        let contract = Contract::create_signature_contract(public);
        let hash = contract.script_hash();
        key.account.parse::<UInt160>().ok() == Some(hash) && permits(&hash, &contract)
    })
}

impl Identity {
    fn current_seat(&self) -> Option<(Vec<ECPoint>, usize)> {
        let system = self.system.upgrade()?;
        let snapshot = system.try_read_snapshot().ok()?;
        let election = Election::read(&snapshot, system.settings()).ok()?;
        let controller = system.get_service::<DbftConsensusController>().ok()??;
        let selected = controller.selected_validator(&election)?;
        signing_tip_is_current(&system, election.height).then_some((election.validators, selected))
    }

    fn unpinned_consensus(&self, config: &NodeConfig) -> bool {
        self.role.or(config.role) == Some(NodeRole::Consensus)
            && self.pinned.is_none()
            && config.role_public_key.is_none()
            && !config
                .dbft
                .as_ref()
                .and_then(|d| d.remote_signer.as_ref())
                .is_some_and(|s| s.enabled)
    }

    /// The role card can read public wallet metadata. Changes that depend
    /// on the current validator seat still require the wallet-aware wizard.
    pub(super) fn check_signer_toggle(
        &self,
        before: &NodeConfig,
        after: &NodeConfig,
    ) -> Result<(), String> {
        let enabled = |c: &NodeConfig| c.signer_service.as_ref().is_some_and(|s| s.enabled);
        if enabled(before) == enabled(after) {
            return Ok(());
        }
        let active = if enabled(after) { after } else { before };
        if self.unpinned_consensus(after)
            && !active
                .role_signers(SignPurpose::Consensus)
                .map_err(|_| "check the configured consensus signer bindings on the host")?
                .is_empty()
        {
            return Err("to keep the current validator, use Configure signer with the attached wallet or set role_public_key on the host before switching consensus signers".into());
        }
        if self.host_managed_wallet
            || !after.unlock_wallet.is_active
            || local_signer_keys(after).next().is_none()
        {
            return Ok(());
        }
        let Some(path) = after.unlock_wallet.path.as_deref() else {
            return Err("attach a wallet before enabling the local signer".into());
        };
        if Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("db3"))
        {
            return Ok(());
        }
        let settings = self.system.upgrade().map_or_else(
            || after.protocol_settings(),
            |system| system.settings().clone(),
        );
        let wallet = Nep6Wallet::open_locked(path, settings.into())
            .map_err(|_| "cannot read the attached NEP-6 wallet for this signer")?;
        if !matches_local_signer(after, |hash, contract| {
            wallet.is_account_locked_in_file(hash) == Some(false)
                && wallet.get_account(hash).is_some_and(|account| {
                    account.has_key()
                        && account
                            .contract()
                            .is_some_and(|c| c.script == contract.script)
                })
        }) {
            return Err("the attached wallet does not match the local signer. Use Configure signer to review the new account or restore the original wallet".into());
        }
        Ok(())
    }

    /// A legacy unpinned consensus wallet selects the first authorized
    /// validator in election order. Adding a key can change that seat too.
    pub(super) fn check_consensus_wallet(
        &self,
        config: &NodeConfig,
        accounts: &SigningAccounts,
    ) -> Result<(), String> {
        if !self.unpinned_consensus(config) {
            return Ok(());
        }
        let bindings = config
            .role_signers(SignPurpose::Consensus)
            .map_err(|_| "check the configured consensus signer bindings on the host")?;
        if !bindings.is_empty()
            && bindings
                .iter()
                .all(|(_, p)| p.kind == SignerProviderKind::Tpm2Cng)
        {
            return Ok(());
        }
        let (validators, selected) = self.current_seat().ok_or(
            "cannot determine the local validator. Wait for synchronization or configure role_public_key and the wallet together on the host",
        )?;
        // A consensus-authorized unified signer takes precedence over
        // ordinary wallet selection. TPM accounts do not use the NEP-6 file.
        let proposed = validators.iter().position(|key| {
            if bindings.is_empty() {
                return accounts.contains(key);
            }
            bindings.iter().any(|(bound, p)| {
                bound == key && (p.kind == SignerProviderKind::Tpm2Cng || accounts.contains(key))
            })
        });
        if proposed != Some(selected) {
            return Err("the selected wallet or signer would not retain the current validator. To change identities, configure role_public_key, the wallet and signer bindings together on the host".into());
        }
        Ok(())
    }

    fn candidate_key(&self, params: &JsonValue) -> Result<ECPoint, String> {
        if self.role != Some(NodeRole::Candidate) {
            return Err("this operation requires --role candidate".into());
        }
        let key = parse(&required_str(params, "role_public_key")?)?;
        if let Some(pinned) = self.pinned.as_deref()
            && key != parse(pinned)?
        {
            return Err("this node's public key is fixed by the launch options".into());
        }
        Ok(key)
    }

    /// Going back to observation leaves all wallet files, provider metadata
    /// and recovery journals untouched. The pending profile activates no keys.
    pub(super) fn observe(
        &self,
        params: JsonValue,
        profile: &Path,
        validator: &ConfigValidator,
    ) -> Result<JsonValue, String> {
        if params.get("auto_recover").is_some() {
            return Err("dbft.auto_recover is unavailable in observation mode".into());
        }
        if params["observe_only"] != true || !params["revision"].is_string() {
            return Err(
                "review the current profile and explicitly confirm observation only".into(),
            );
        }
        let key = self.candidate_key(&params)?;
        let original = read_for_change(profile, &params)?;
        let config = load_profile_text(&original)?;
        if config.unlock_wallet.password.is_some() {
            return Err("move the wallet password out of the profile first".into());
        }
        let mut document = original
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| "invalid profile")?;
        let root = document.as_table_mut();
        set_field(
            root,
            "role_public_key",
            toml_edit::value(Hex::encode(key.as_bytes())),
        );
        let mut applied = vec!["role_public_key".to_owned()];
        for (name, key) in [
            ("dbft", "enabled"),
            ("dbft", "auto_start"),
            ("consensus", "enabled"),
            ("consensus", "auto_start"),
            ("unlock_wallet", "is_active"),
            ("signer_service", "enabled"),
        ] {
            if root.contains_key(name) {
                set_field(ensure_table(root, name)?, key, toml_edit::value(false));
                applied.push(format!("{name}.{key}"));
            }
        }
        if let Some(dbft) = root.get_mut("dbft").and_then(toml_edit::Item::as_table_mut) {
            config_actions::clear_auto_recover(dbft, &mut applied);
        }
        let report = persist_document(profile, &original, &document.to_string(), Some(validator))
            .map_err(|err| err.to_string())?;
        Ok(json!({"applied":applied,"backup":report.backup,"restart_required":true}))
    }

    pub(super) fn bind(
        &self,
        params: &JsonValue,
        mut config: NodeConfig,
        accounts: &SigningAccounts,
        root: &mut toml_edit::Table,
        applied: &mut Vec<String>,
    ) -> Result<(), String> {
        // The raw profile lacks CLI role overrides. Resolve them for this
        // check only: a wallet move must keep the account startup will use,
        // including an Oracle or StateRoot identity inferred from its signer.
        config.role = self.role.or(config.role);
        if let Some(pinned) = &self.pinned {
            config.role_public_key = Some(pinned.clone());
        }
        let expected = config.role_key().map_err(|_| {
            "cannot determine the signing identity. Check role_public_key and signer bindings on the host"
        })?;
        let key = if params["candidate_standby"] == true {
            let supplied = self.candidate_key(params)?;
            if !params["revision"].is_string()
                || expected.as_ref().is_some_and(|key| *key != supplied)
            {
                return Err(
                    "select the observed public key and review the current profile first".into(),
                );
            }
            if config
                .dbft
                .as_ref()
                .and_then(|d| d.remote_signer.as_ref())
                .is_some_and(|s| s.enabled)
            {
                return Err("a remote dBFT signer is already configured".into());
            }
            if let Some(service) = config.signer_service.as_ref().filter(|s| s.enabled)
                && !service
                    .providers
                    .iter()
                    .any(|p| p.default && p.enabled && p.kind == SignerProviderKind::Nep6)
            {
                return Err("a non-local signer is already configured".into());
            }
            let name = if root.contains_key("consensus") {
                "consensus"
            } else {
                "dbft"
            };
            let dbft = ensure_table(root, name)?;
            for key in ["enabled", "auto_start"] {
                set_field(dbft, key, toml_edit::value(true));
                applied.push(format!("{name}.{key}"));
            }
            set_field(
                root,
                "role_public_key",
                toml_edit::value(Hex::encode(supplied.as_bytes())),
            );
            applied.push("role_public_key".into());
            Some(supplied)
        } else {
            if params.get("role_public_key").is_some() || params.get("candidate_standby").is_some()
            {
                return Err("expected explicit candidate standby activation".into());
            }
            expected
        };
        if let Some(key) = key
            && !accounts.contains(&key)
        {
            return Err(
                "the selected wallet has no unlocked signing account matching role_public_key or the configured signing identity. To change identities, update the wallet, role key and signer bindings together on the host".into(),
            );
        }
        self.check_consensus_wallet(&config, accounts)?;
        if !self.host_managed_wallet
            && !matches_local_signer(&config, |hash, contract| accounts.permits(hash, contract))
        {
            return Err("the new wallet must retain every enabled local signer account. To change accounts, disable the signer service, attach the new wallet and use Configure signer before restarting".into());
        }
        Ok(())
    }
}

/// This wizard is deliberately limited to replacing its own local template.
/// External, multi-provider or customized key sets are managed on the host.
pub(super) fn check_replacement(config: &NodeConfig, params: &JsonValue) -> Result<(), String> {
    let Some(service) = &config.signer_service else {
        return Ok(());
    };
    if !matches!(&service.providers[..],[p] if p.kind==SignerProviderKind::Nep6
        && p.id=="local-nep6" && p.default && p.keys.len()==1 && p.keys[0].key_id=="wallet-default")
    {
        return Err("keep custom or external signing providers under host management".into());
    }
    if params["replace_existing"] != true || !params["revision"].is_string() {
        return Err("review and confirm replacement of the existing local signer".into());
    }
    Ok(())
}
