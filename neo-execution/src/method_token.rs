//! `MethodToken` — matches C# `Neo.SmartContract.MethodToken` exactly.
//!
//! This is a smart-contract concept: it describes a method a contract calls
//! statically (contract hash, method name, argument count, return flag and
//! `CallFlags`). It therefore lives with the smart-contract model instead of
//! the generic `neo-codec` codec crate, which only supplies the serialization
//! primitives used below.
//!
//! Serialization has exactly one validated path: the [`Serializable`]
//! implementation. The former byte-slice `serialize`/`deserialize`/`size`
//! helpers bypassed the method-name restrictions and are intentionally gone —
//! callers go through [`Serializable`] (or `BinarySerializer`), so a token can
//! never be written or read in a shape that validation would reject.

use neo_primitives::codec::serializable::helper::get_var_size_str;
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::{CallFlags, UInt160};
use serde::{Deserialize, Serialize};

/// Longest method name accepted by C# (`MethodToken.Method` is VarString with
/// a 32-byte cap).
const MAX_METHOD_NAME_LENGTH: usize = 32;

/// Represents the methods that a contract will call statically (matches C#
/// `MethodToken`).
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodToken {
    /// The hash of the contract to be called.
    pub hash: UInt160,

    /// The name of the method to be called.
    pub method: String,

    /// The number of parameters of the method to be called.
    pub parameters_count: u16,

    /// Indicates whether the method to be called has a return value.
    pub has_return_value: bool,

    /// The `CallFlags` to be used to call the contract.
    pub call_flags: CallFlags,
}

impl Default for MethodToken {
    fn default() -> Self {
        Self {
            hash: UInt160::zero(),
            method: String::new(),
            parameters_count: 0,
            has_return_value: false,
            call_flags: CallFlags::NONE,
        }
    }
}

/// Validates the method-name rules shared by construction and serialization.
fn validate_method_name(method: &str) -> IoResult<()> {
    if method.starts_with('_') {
        return Err(IoError::invalid_data(
            "Method name cannot start with '_'".to_string(),
        ));
    }
    if method.len() > MAX_METHOD_NAME_LENGTH {
        return Err(IoError::invalid_data("Method name too long"));
    }
    Ok(())
}

impl Serializable for MethodToken {
    fn size(&self) -> usize {
        UInt160::LENGTH
            + get_var_size_str(&self.method)
            + 2 // ParametersCount (u16)
            + 1 // HasReturnValue (bool)
            + 1 // CallFlags (u8)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        validate_method_name(&self.method)?;

        writer.write_bytes(&self.hash.as_bytes())?;
        writer.write_var_string(&self.method)?;
        writer.write_u16(self.parameters_count)?;
        writer.write_bool(self.has_return_value)?;
        writer.write_u8(self.call_flags.bits())?;
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let hash_bytes = reader.read_bytes(UInt160::LENGTH)?;
        let hash =
            UInt160::from_bytes(&hash_bytes).map_err(|e| IoError::invalid_data(e.to_string()))?;
        let method = reader.read_var_string(MAX_METHOD_NAME_LENGTH)?;
        validate_method_name(&method)?;
        let parameters_count = reader.read_uint16()?;
        let has_return_value = reader.read_boolean()?;
        let call_flags_bits = reader.read_byte()?;
        let call_flags = CallFlags::from_bits(call_flags_bits)
            .ok_or_else(|| IoError::invalid_data("CallFlags is not valid"))?;

        Ok(Self {
            hash,
            method,
            parameters_count,
            has_return_value,
            call_flags,
        })
    }
}

impl MethodToken {
    /// Creates a new `MethodToken`, applying the method-name restrictions.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the method name starts with `_` or
    /// exceeds 32 bytes.
    pub fn new(
        hash: UInt160,
        method: String,
        parameters_count: u16,
        has_return_value: bool,
        call_flags: CallFlags,
    ) -> Result<Self, String> {
        validate_method_name(&method).map_err(|error| error.to_string())?;

        Ok(Self {
            hash,
            method,
            parameters_count,
            has_return_value,
            call_flags,
        })
    }

    /// Converts to JSON representation (C# `MethodToken.ToJson`).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "hash": self.hash.to_string(),
            "method": self.method,
            "paramcount": self.parameters_count,
            "hasreturnvalue": self.has_return_value,
            "callflags": call_flags_to_string(self.call_flags),
        })
    }

    /// Parses the JSON representation produced by [`Self::to_json`].
    ///
    /// Mirrors the C# JSON.NET mapping (`NefFile.FromJson` reads tokens
    /// through `ToObject<MethodToken>`), which applies no method-name or
    /// `CallFlags` validation on read: the hash is the "0x"-prefixed display
    /// hex, `paramcount` accepts a number or a numeric string, and
    /// `callflags` accepts the raw bit value (number or numeric string) as
    /// well as the flag names joined by `", "` for RPC-client style output.
    pub fn from_json(json: &serde_json::Value) -> Result<Self, String> {
        let hash = json["hash"]
            .as_str()
            .and_then(|text| UInt160::parse(text).ok())
            .ok_or_else(|| "Missing or invalid 'hash' field".to_string())?;
        let method = json["method"]
            .as_str()
            .ok_or_else(|| "Missing or invalid 'method' field".to_string())?
            .to_string();
        let parameters_count = parse_u16_json(&json["paramcount"])?;
        let has_return_value = json["hasreturnvalue"]
            .as_bool()
            .ok_or_else(|| "Missing or invalid 'hasreturnvalue' field".to_string())?;
        let call_flags = parse_call_flags_json(&json["callflags"])?;

        Ok(Self {
            hash,
            method,
            parameters_count,
            has_return_value,
            call_flags,
        })
    }
}

/// Formats `CallFlags` identically to .NET `[Flags]` `CallFlags.ToString()`.
pub fn call_flags_to_string(flags: CallFlags) -> String {
    match flags.bits() {
        0x00 => "None".to_string(),
        0x01 => "ReadStates".to_string(),
        0x02 => "WriteStates".to_string(),
        0x03 => "States".to_string(),
        0x04 => "AllowCall".to_string(),
        0x05 => "ReadOnly".to_string(),
        0x06 => "WriteStates, AllowCall".to_string(),
        0x07 => "WriteStates, ReadOnly".to_string(),
        0x08 => "AllowNotify".to_string(),
        0x09 => "ReadStates, AllowNotify".to_string(),
        0x0a => "WriteStates, AllowNotify".to_string(),
        0x0b => "States, AllowNotify".to_string(),
        0x0c => "AllowCall, AllowNotify".to_string(),
        0x0d => "ReadOnly, AllowNotify".to_string(),
        0x0e => "WriteStates, AllowCall, AllowNotify".to_string(),
        0x0f => "All".to_string(),
        other => other.to_string(),
    }
}

/// Parses a JSON number or numeric string as a `u16` field.
fn parse_u16_json(value: &serde_json::Value) -> Result<u16, String> {
    if let Some(number) = value.as_f64() {
        if number < 0.0 || number > f64::from(u16::MAX) || number.fract() != 0.0 {
            return Err("Invalid 'paramcount' field".to_string());
        }
        return Ok(number as u16);
    }
    if let Some(text) = value.as_str() {
        return text
            .parse::<u16>()
            .map_err(|_| "Invalid 'paramcount' field".to_string());
    }
    Err("Missing 'paramcount' field".to_string())
}

/// Parses `callflags` as a bit value (number or numeric string) or as the
/// `", "`-joined flag names (JSON.NET enum round-trip).
fn parse_call_flags_json(value: &serde_json::Value) -> Result<CallFlags, String> {
    if let Some(number) = value.as_f64() {
        if number < 0.0 || number > f64::from(u8::MAX) || number.fract() != 0.0 {
            return Err("Invalid 'callflags' field".to_string());
        }
        return CallFlags::from_bits(number as u8)
            .ok_or_else(|| format!("Invalid CallFlags value: {}", number as u8));
    }
    if let Some(text) = value.as_str() {
        if let Ok(bits) = text.parse::<u8>() {
            return CallFlags::from_bits(bits)
                .ok_or_else(|| format!("Invalid CallFlags value: {bits}"));
        }
        return parse_call_flags_names(text);
    }
    Err("Missing 'callflags' field".to_string())
}

/// Parses flag names accepted by JSON.NET enum round-trips
/// (case-insensitive, `|`/`,`/whitespace separators, underscores ignored).
fn parse_call_flags_names(value: &str) -> Result<CallFlags, String> {
    let mut result = CallFlags::empty();
    let mut matched = false;
    for part in value
        .replace('_', "")
        .split(|c: char| c == '|' || c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
    {
        matched = true;
        let flag = match part.to_ascii_uppercase().as_str() {
            "NONE" => CallFlags::empty(),
            "READSTATES" => CallFlags::READ_STATES,
            "WRITESTATES" => CallFlags::WRITE_STATES,
            "ALLOWCALL" => CallFlags::ALLOW_CALL,
            "ALLOWNOTIFY" => CallFlags::ALLOW_NOTIFY,
            "STATES" => CallFlags::STATES,
            "READONLY" => CallFlags::READ_ONLY,
            "ALL" => CallFlags::ALL,
            _other => return Err(format!("Invalid call flags: {value}")),
        };
        result |= flag;
    }
    if matched {
        Ok(result)
    } else {
        Err(format!("Invalid call flags: {value}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::codec::BinaryWriter;

    fn token(method: &str) -> MethodToken {
        MethodToken::new(UInt160::zero(), method.to_string(), 2, true, CallFlags::ALL)
            .expect("valid method name")
    }

    #[test]
    fn round_trips_through_the_validated_codec() {
        let token = token("transfer");
        let mut writer = BinaryWriter::new();
        writer.write_serializable(&token).expect("serialize");

        let bytes = writer.into_bytes();
        assert_eq!(bytes.len(), token.size());

        let mut reader = MemoryReader::new(&bytes);
        let decoded = <MethodToken as Serializable>::deserialize(&mut reader).expect("deserialize");
        assert_eq!(decoded, token);
    }

    #[test]
    fn constructor_rejects_underscore_prefix() {
        assert!(
            MethodToken::new(
                UInt160::zero(),
                "_reserved".to_string(),
                0,
                false,
                CallFlags::NONE
            )
            .is_err()
        );
    }

    #[test]
    fn constructor_rejects_over_long_names() {
        let long = "a".repeat(MAX_METHOD_NAME_LENGTH + 1);
        assert!(MethodToken::new(UInt160::zero(), long, 0, false, CallFlags::NONE).is_err());
    }

    #[test]
    fn serialization_rejects_a_token_written_past_validation() {
        // The codec must never emit a shape that `deserialize` would reject.
        let mut token = token("ok");
        token.method = "_bypass".to_string();

        let mut writer = BinaryWriter::new();
        assert!(writer.write_serializable(&token).is_err());
    }

    #[test]
    fn deserialization_rejects_an_underscore_prefixed_name() {
        // Hand-build a payload that the constructor would refuse.
        let mut writer = BinaryWriter::new();
        writer.write_bytes(&UInt160::zero().as_bytes()).unwrap();
        writer.write_var_string("_hidden").unwrap();
        writer.write_u16(0).unwrap();
        writer.write_bool(false).unwrap();
        writer.write_u8(CallFlags::NONE.bits()).unwrap();

        let bytes = writer.into_bytes();
        let mut reader = MemoryReader::new(&bytes);
        assert!(<MethodToken as Serializable>::deserialize(&mut reader).is_err());
    }

    #[test]
    fn json_round_trips_the_wire_form() {
        let token = token("transfer");
        let json = token.to_json();
        assert_eq!(json["hash"], token.hash.to_string());
        assert_eq!(json["callflags"], "All");

        let parsed = MethodToken::from_json(&json).unwrap();
        assert_eq!(parsed, token);
    }

    #[test]
    fn call_flags_json_matches_csharp_enum_strings() {
        let expected = [
            "None",
            "ReadStates",
            "WriteStates",
            "States",
            "AllowCall",
            "ReadOnly",
            "WriteStates, AllowCall",
            "WriteStates, ReadOnly",
            "AllowNotify",
            "ReadStates, AllowNotify",
            "WriteStates, AllowNotify",
            "States, AllowNotify",
            "AllowCall, AllowNotify",
            "ReadOnly, AllowNotify",
            "WriteStates, AllowCall, AllowNotify",
            "All",
        ];
        for (bits, name) in expected.iter().enumerate() {
            let flags = CallFlags::from_bits(bits as u8).unwrap();
            assert_eq!(call_flags_to_string(flags), *name);
            let tok = MethodToken::new(UInt160::zero(), "m".to_string(), 0, false, flags).unwrap();
            let json = tok.to_json();
            assert_eq!(json["callflags"], *name);
            assert_eq!(MethodToken::from_json(&json).unwrap(), tok);
        }
    }

    #[test]
    fn from_json_accepts_string_fields_and_named_flags() {
        // RPC-client style output: numeric strings and named flag strings.
        let json = serde_json::json!({
            "hash": "0x0bf916d727c75f2e51e1ab2c476304513da59701",
            "method": "balanceOf",
            "paramcount": "2",
            "hasreturnvalue": true,
            "callflags": "ReadOnly",
        });
        let parsed = MethodToken::from_json(&json).unwrap();
        assert_eq!(parsed.parameters_count, 2);
        assert_eq!(parsed.call_flags, CallFlags::READ_ONLY);
        assert_eq!(
            parsed.hash.to_string(),
            "0x0bf916d727c75f2e51e1ab2c476304513da59701"
        );
    }

    #[test]
    fn from_json_accepts_combined_flag_names() {
        let json = serde_json::json!({
            "hash": UInt160::zero().to_string(),
            "method": "transfer",
            "paramcount": 1,
            "hasreturnvalue": false,
            "callflags": "ReadStates, AllowNotify",
        });
        let parsed = MethodToken::from_json(&json).unwrap();
        assert_eq!(
            parsed.call_flags,
            CallFlags::READ_STATES | CallFlags::ALLOW_NOTIFY
        );
    }

    #[test]
    fn from_json_rejects_malformed_fields() {
        let valid = token("transfer").to_json();

        let mut bad_hash = valid.clone();
        bad_hash["hash"] = "0xnothex".into();
        assert!(MethodToken::from_json(&bad_hash).is_err());

        let mut no_method = valid.clone();
        no_method["method"] = serde_json::Value::Null;
        assert!(MethodToken::from_json(&no_method).is_err());

        let mut bad_paramcount = valid.clone();
        bad_paramcount["paramcount"] = 70000.into();
        assert!(MethodToken::from_json(&bad_paramcount).is_err());

        let mut no_has_return = valid.clone();
        no_has_return["hasreturnvalue"] = serde_json::Value::Null;
        assert!(MethodToken::from_json(&no_has_return).is_err());

        let mut bad_flags = valid.clone();
        bad_flags["callflags"] = "Nonsense".into();
        assert!(MethodToken::from_json(&bad_flags).is_err());
    }
}
