use super::account::Nep6Account;
use crate::account::{Contract, StandardWalletAccount, WalletAccount};
use crate::helper::Helper;
use crate::nep2::ScryptParameters;
use crate::wallet::{Version, WalletError, WalletResult};
use neo_cryptography::Base64;
use neo_primitives::ContractParameterType;
use neo_protocol::ProtocolSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// A NEP-6 wallet document: the JSON written by [`super::Nep6Wallet`] and read by every
/// NEP-6 client.
///
/// [`ScryptParameters`] are checked on deserialization only through their JSON
/// types; whether they are usable (`n` a power of two within the memory limit)
/// is verified when a key is decrypted or encrypted with them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nep6WalletFile {
    /// Wallet name.
    pub name: Option<String>,
    /// NEP-6 version, `"1.0"`.
    pub version: String,
    /// Parameters every account `key` is NEP-2 encrypted with.
    pub scrypt: ScryptParameters,
    /// Accounts in file order.
    pub accounts: Vec<Nep6AccountFile>,
    /// Application-defined metadata.
    pub extra: Option<Value>,
}

/// An account entry of a NEP-6 wallet document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nep6AccountFile {
    /// Base58 address of the account.
    pub address: String,
    /// Optional user supplied label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether the wallet opens with this account selected.
    #[serde(rename = "isDefault")]
    pub is_default: bool,
    /// Whether the account must stay locked (`v3.11.6`: required field in NEP-6 JSON).
    pub lock: bool,
    /// NEP-2 encrypted private key; absent for watch-only accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Verification contract of the account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract: Option<Nep6ContractFile>,
    /// Application-defined metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

/// A parameter of a NEP-6 verification contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nep6ContractParameterFile {
    /// Parameter name.
    pub name: String,
    /// NEP-6 parameter type name, e.g. `"Signature"`.
    #[serde(rename = "type")]
    pub param_type: String,
}

/// The verification contract of a NEP-6 account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nep6ContractFile {
    /// Verification script as a Base64 string (NEP-6 standard).
    pub script: String,
    /// Parameters the contract accepts.
    pub parameters: Vec<Nep6ContractParameterFile>,
    /// Whether the contract is deployed as a chain contract (`v3.11.6`: required field in NEP-6 JSON).
    pub deployed: bool,
}

impl Nep6ContractFile {
    /// Converts a wallet contract into its NEP-6 form (not deployed).
    #[must_use]
    pub fn from_contract(contract: &Contract) -> Self {
        Self::from_contract_with_metadata(contract, None, false)
    }

    /// Converts a wallet contract into its NEP-6 form, preserving parameter names
    /// (when lengths match) and the `deployed` flag.
    #[must_use]
    pub fn from_contract_with_metadata(
        contract: &Contract,
        parameter_names: Option<&[String]>,
        deployed: bool,
    ) -> Self {
        let names = parameter_names.filter(|n| n.len() == contract.parameter_list.len());
        Nep6ContractFile {
            script: Base64::encode(&contract.script),
            parameters: contract
                .parameter_list
                .iter()
                .enumerate()
                .map(|(i, param_type)| Nep6ContractParameterFile {
                    name: names.map_or_else(|| format!("parameter{i}"), |list| list[i].clone()),
                    param_type: parameter_type_name(*param_type).to_string(),
                })
                .collect(),
            deployed,
        }
    }

    /// Rebuilds the wallet contract.
    ///
    /// # Errors
    ///
    /// Returns an error when the script is not valid Base64 or a parameter type
    /// is not a NEP-6 type name.
    pub fn to_contract(&self) -> WalletResult<Contract> {
        let script = Base64::decode(&self.script)
            .map_err(|e| WalletError::Other(format!("bad script base64: {e}")))?;
        let parameter_list = self
            .parameters
            .iter()
            .map(|p| {
                parameter_type_from_name(&p.param_type).ok_or_else(|| {
                    WalletError::Other(format!(
                        "unknown contract parameter type '{}'",
                        p.param_type
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Contract::create(parameter_list, script))
    }
}

pub(super) fn format_nep6_version(version: Version) -> String {
    if version.build == 0 {
        format!("{}.{}", version.major, version.minor)
    } else {
        version.to_string()
    }
}

pub(super) fn parse_version(text: &str) -> WalletResult<Version> {
    let trimmed = text.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    let version = match parts.as_slice() {
        [major, minor] => Version::new(
            major.parse::<u8>().map_err(|_| {
                WalletError::Other(format!("invalid NEP-6 wallet version '{text}'"))
            })?,
            minor.parse::<u8>().map_err(|_| {
                WalletError::Other(format!("invalid NEP-6 wallet version '{text}'"))
            })?,
            0,
        ),
        [major, minor, build] => Version::new(
            major.parse::<u8>().map_err(|_| {
                WalletError::Other(format!("invalid NEP-6 wallet version '{text}'"))
            })?,
            minor.parse::<u8>().map_err(|_| {
                WalletError::Other(format!("invalid NEP-6 wallet version '{text}'"))
            })?,
            build.parse::<u8>().map_err(|_| {
                WalletError::Other(format!("invalid NEP-6 wallet version '{text}'"))
            })?,
        ),
        _ => {
            return Err(WalletError::Other(format!(
                "invalid NEP-6 wallet version '{text}'"
            )));
        }
    };
    if version != Version::nep6() {
        return Err(WalletError::Other(format!(
            "unsupported NEP-6 wallet version '{text}'"
        )));
    }
    Ok(version)
}

pub(super) fn build_account(
    file: &Nep6AccountFile,
    settings: &Arc<ProtocolSettings>,
) -> WalletResult<Nep6Account> {
    let version = settings.address_version;
    let script_hash = Helper::to_script_hash(&file.address, version).map_err(WalletError::Other)?;
    let (contract, parameter_names, deployed) = match &file.contract {
        Some(c) => {
            let parsed = c.to_contract()?;
            if parsed.script_hash() != script_hash {
                return Err(WalletError::Other(format!(
                    "NEP-6 account '{}' contract script hash does not match address",
                    file.address
                )));
            }
            let names = c.parameters.iter().map(|p| p.name.clone()).collect();
            (Some(parsed), Some(names), c.deployed)
        }
        None => (None, None, false),
    };

    let mut inner = match &file.key {
        Some(nep2_key) => StandardWalletAccount::new_from_encrypted(
            script_hash,
            nep2_key.clone(),
            contract,
            settings.clone(),
        ),
        None => StandardWalletAccount::new_watch_only(script_hash, contract, settings.clone()),
    };
    inner.set_label(file.label.clone());
    inner.set_is_default(file.is_default);
    Ok(Nep6Account {
        inner,
        extra: file.extra.clone(),
        lock: file.lock,
        parameter_names,
        deployed,
    })
}

/// NEP-6 name of a contract parameter type (C# `ContractParameterType.ToString`).
fn parameter_type_name(param_type: ContractParameterType) -> &'static str {
    match param_type {
        ContractParameterType::Signature => "Signature",
        ContractParameterType::Boolean => "Boolean",
        ContractParameterType::Integer => "Integer",
        ContractParameterType::Hash160 => "Hash160",
        ContractParameterType::Hash256 => "Hash256",
        ContractParameterType::ByteArray => "ByteArray",
        ContractParameterType::PublicKey => "PublicKey",
        ContractParameterType::String => "String",
        ContractParameterType::Array => "Array",
        ContractParameterType::Map => "Map",
        ContractParameterType::InteropInterface => "InteropInterface",
        ContractParameterType::Any => "Any",
        ContractParameterType::Void => "Void",
    }
}

/// Contract parameter type for a NEP-6 type name; `None` when the name is not one.
fn parameter_type_from_name(name: &str) -> Option<ContractParameterType> {
    Some(match name {
        "Signature" => ContractParameterType::Signature,
        "Boolean" => ContractParameterType::Boolean,
        "Integer" => ContractParameterType::Integer,
        "Hash160" => ContractParameterType::Hash160,
        "Hash256" => ContractParameterType::Hash256,
        "ByteArray" => ContractParameterType::ByteArray,
        "PublicKey" => ContractParameterType::PublicKey,
        "String" => ContractParameterType::String,
        "Array" => ContractParameterType::Array,
        "Map" => ContractParameterType::Map,
        "InteropInterface" => ContractParameterType::InteropInterface,
        "Any" => ContractParameterType::Any,
        "Void" => ContractParameterType::Void,
        _ => return None,
    })
}

pub(super) fn to_pretty_json(file: &Nep6WalletFile) -> WalletResult<String> {
    serde_json::to_string_pretty(file)
        .map_err(|e| WalletError::Other(format!("failed to serialize wallet: {e}")))
}

pub(super) fn account_to_file(
    account: &Nep6Account,
    version: u8,
    scrypt: ScryptParameters,
    password: Option<&str>,
) -> WalletResult<Nep6AccountFile> {
    let inner = &account.inner;
    let contract_file = inner.contract().map(|contract| {
        Nep6ContractFile::from_contract_with_metadata(
            contract,
            account.parameter_names.as_deref(),
            account.deployed,
        )
    });
    Ok(Nep6AccountFile {
        address: Helper::to_address(&inner.script_hash(), version),
        label: inner.label().map(str::to_string),
        is_default: inner.is_default(),
        // The flag as read from (or set for) the file, not the session state.
        lock: account.lock,
        key: persisted_nep2_key(inner, version, scrypt, password)?,
        contract: contract_file,
        extra: account.extra.clone(),
    })
}

/// Returns the NEP-2 payload to persist for `inner`.
///
/// NEP-6 stores private keys only as the encrypted `key` field. An account
/// created from a raw private key or a WIF has none yet, so the decrypted key is
/// encrypted with `password` here rather than being dropped from the file.
///
/// # Errors
///
/// Returns [`WalletError::MissingPassword`] when key material exists but no
/// password is available to encrypt it, and [`WalletError::AccountLocked`] when
/// the key material cannot be recovered either.
fn persisted_nep2_key(
    inner: &StandardWalletAccount,
    version: u8,
    scrypt: ScryptParameters,
    password: Option<&str>,
) -> WalletResult<Option<String>> {
    if let Some(nep2) = inner.nep2_key() {
        return Ok(Some(nep2));
    }
    if !inner.has_key() {
        // Watch-only account: there is nothing to protect.
        return Ok(None);
    }
    let Some(password) = password else {
        return Err(WalletError::MissingPassword);
    };
    let key = inner
        .key_for_persistence()
        .ok_or(WalletError::AccountLocked)?;
    Ok(Some(key.to_nep2_with_params(password, version, &scrypt)?))
}
