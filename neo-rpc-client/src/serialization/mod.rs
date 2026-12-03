//! Shared RPC serialization helpers for Neo wire-compatible payloads.

pub mod stack_item_json;

use neo_cryptography::Base64;
use neo_codec::{BinaryWriter, IoResult, Serializable};

pub fn serializable_to_bytes<T>(value: &T) -> IoResult<Vec<u8>>
where
    T: Serializable,
{
    let mut writer = BinaryWriter::new();
    value.serialize(&mut writer)?;
    Ok(writer.into_bytes())
}

pub fn serializable_to_base64<T>(value: &T) -> IoResult<String>
where
    T: Serializable,
{
    serializable_to_bytes(value).map(Base64::encode)
}
