//! StdLib native contract implementation.
//!
//! The StdLib contract provides standard utility functions for smart contracts,
//! including string manipulation, JSON operations, and mathematical functions.

use super::{NativeContract, NativeMethod};
use neo_primitives::UInt160;
use neo_smart_contract::impl_native_contract;

mod encoding;
mod helpers;
mod memory;
mod metadata;
mod numbers;
mod serialization;
mod strings;

/// The StdLib native contract.
#[derive(Debug)]
pub struct StdLib {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
}

impl StdLib {
    const ID: i32 = -2;

    /// Creates a new StdLib contract.
    ///
    /// Hash: `0xacce6fd80d44e1796aa0c2c625e9e4e0ce39efc0`.
    pub fn new() -> Self {
        crate::native::stateless_native_contract!(
            StdLib,
            "0xacce6fd80d44e1796aa0c2c625e9e4e0ce39efc0"
        )
    }
}

impl NativeContract for StdLib {
    impl_native_contract!(hash, "StdLib", methods);

    fn id(&self) -> i32 {
        self.id
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut neo_smart_contract::application_engine::ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<neo_smart_contract::error::CoreResult<neo_vm::StackItem>> {
        use memchr::memmem;
        use neo_cryptography::{Base58, Base64, Hex};
        use neo_protocol::Hardfork;
        use neo_smart_contract::error::CoreError as Error;
        use neo_vm::{BinarySerializer, JsonSerializer, StackItem};

        match method {
            "serialize" if args.len() == 1 => Some(
                BinarySerializer::serialize(&args[0], engine.execution_limits())
                    .map(StackItem::from_byte_string)
                    .map_err(|e| Error::native_contract(format!("Serialize failed: {e}"))),
            ),
            "deserialize" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                Some(
                    BinarySerializer::deserialize(bytes, engine.execution_limits(), None)
                        .map_err(|e| Error::native_contract(format!("Deserialize failed: {e}"))),
                )
            }
            "jsonSerialize" if args.len() == 1 => Some(
                JsonSerializer::serialize_to_byte_array(
                    &args[0],
                    engine.execution_limits().max_item_size,
                )
                .map(StackItem::from_byte_string)
                .map_err(|e| Error::native_contract(format!("JSON serialization error: {e}"))),
            ),
            "jsonDeserialize" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                let max_items = engine.execution_limits().max_stack_size as usize;
                let is_basilisk = engine.is_hardfork_enabled(Hardfork::HfBasilisk);
                Some(
                    JsonSerializer::deserialize_with_max_items_for_hardfork(
                        bytes,
                        10,
                        max_items,
                        is_basilisk,
                    )
                    .map_err(|e| {
                        Error::native_contract(format!("JSON deserialization error: {e}"))
                    }),
                )
            }
            "memoryCompare" if args.len() == 2 => {
                let (StackItem::ByteString(lhs), StackItem::ByteString(rhs)) = (&args[0], &args[1])
                else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(lhs, "memoryCompare") {
                    return Some(Err(err));
                }
                if let Err(err) = self.ensure_max_input_len(rhs, "memoryCompare") {
                    return Some(Err(err));
                }
                let ord = match lhs.cmp(rhs) {
                    std::cmp::Ordering::Less => -1i64,
                    std::cmp::Ordering::Equal => 0i64,
                    std::cmp::Ordering::Greater => 1i64,
                };
                Some(Ok(StackItem::from_i64(ord)))
            }
            "memorySearch" if (2..=4).contains(&args.len()) => {
                let (StackItem::ByteString(mem), StackItem::ByteString(value)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                let start = if args.len() >= 3 {
                    let StackItem::Integer(v) = &args[2] else {
                        return None;
                    };
                    match v.to_i64().and_then(|n| i32::try_from(n).ok()) {
                        Some(s) => s,
                        None => {
                            return Some(Err(Error::native_contract(
                                "start parameter out of range",
                            )));
                        }
                    }
                } else {
                    0i32
                };
                let backward = if args.len() == 4 {
                    match &args[3] {
                        StackItem::Boolean(b) => *b,
                        _ => return None,
                    }
                } else {
                    false
                };
                if let Err(err) = self.ensure_max_input_len(mem, "memorySearch") {
                    return Some(Err(err));
                }
                if start < 0 || start as usize > mem.len() {
                    return Some(Err(Error::native_contract(format!(
                        "start index {start} out of range [0, {}]",
                        mem.len()
                    ))));
                }
                let start_usize = start as usize;
                if value.is_empty() {
                    return Some(Ok(StackItem::from_i64(i64::from(start))));
                }
                let pos = if backward {
                    memmem::rfind(&mem[..start_usize], value).map_or(-1i64, |p| p as i64)
                } else {
                    memmem::find(&mem[start_usize..], value)
                        .map_or(-1i64, |p| (start_usize + p) as i64)
                };
                Some(Ok(StackItem::from_i64(pos)))
            }
            "stringSplit" if args.len() == 2 || args.len() == 3 => {
                let (StackItem::ByteString(data), StackItem::ByteString(sep)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                let remove_empty = if args.len() == 3 {
                    match &args[2] {
                        StackItem::Boolean(b) => *b,
                        _ => return None,
                    }
                } else {
                    false
                };
                if let Err(err) = self.ensure_max_input_len(data, "stringSplit") {
                    return Some(Err(err));
                }
                let Ok(string_data) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract("Invalid UTF-8 string")));
                };
                let Ok(separator) = std::str::from_utf8(sep) else {
                    return Some(Err(Error::native_contract("Invalid UTF-8 separator")));
                };
                let items: Vec<StackItem> = if separator.is_empty() {
                    if remove_empty && string_data.is_empty() {
                        Vec::new()
                    } else {
                        vec![StackItem::from_byte_string(string_data.as_bytes().to_vec())]
                    }
                } else if remove_empty {
                    string_data
                        .split(separator)
                        .filter(|s| !s.is_empty())
                        .map(|s| StackItem::from_byte_string(s.as_bytes().to_vec()))
                        .collect()
                } else {
                    string_data
                        .split(separator)
                        .map(|s| StackItem::from_byte_string(s.as_bytes().to_vec()))
                        .collect()
                };
                Some(Ok(StackItem::from_array(items)))
            }
            "strLen" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "strLen") {
                    return Some(Err(err));
                }
                let Ok(string_data) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract("Invalid UTF-8 string")));
                };
                let length = if huyao_enabled {
                    string_data.chars().count() as i64
                } else {
                    strings::count_pre_huyao_text_elements(string_data) as i64
                };
                Some(Ok(StackItem::from_i64(length)))
            }
            "itoa" if args.len() == 1 || args.len() == 2 => {
                let StackItem::Integer(val) = &args[0] else {
                    return None;
                };
                let base = if args.len() == 2 {
                    let StackItem::Integer(b) = &args[1] else {
                        return None;
                    };
                    match b.to_i64().and_then(|n| i32::try_from(n).ok()) {
                        Some(b) => b,
                        None => {
                            return Some(Err(Error::native_contract(
                                "Invalid base argument for itoa",
                            )));
                        }
                    }
                } else {
                    10
                };
                let encoded = match base {
                    10 => match val.to_i64() {
                        Some(small) => small.to_string(),
                        None => val.to_bigint().to_string(),
                    },
                    16 => self.format_hex_twos_complement(&val.to_bigint()),
                    _ => return Some(Err(Error::native_contract(format!("Invalid base: {base}")))),
                };
                Some(Ok(StackItem::from_byte_string(encoded.into_bytes())))
            }
            "atoi" if args.len() == 1 || args.len() == 2 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                let base = if args.len() == 2 {
                    let StackItem::Integer(b) = &args[1] else {
                        return None;
                    };
                    match b.to_i64().and_then(|n| i32::try_from(n).ok()) {
                        Some(b) => b,
                        None => {
                            return Some(Err(Error::native_contract(
                                "Invalid base argument for atoi",
                            )));
                        }
                    }
                } else {
                    10
                };
                if let Err(err) = self.ensure_max_input_len(data, "atoi") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract("Invalid UTF-8 string")));
                };
                match base {
                    10 => {
                        let digits = s
                            .strip_prefix('+')
                            .or_else(|| s.strip_prefix('-'))
                            .unwrap_or(s);
                        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                            return Some(Err(Error::native_contract("Invalid number format")));
                        }
                        if digits.len() <= 18
                            && let Ok(small) = s.parse::<i64>()
                        {
                            return Some(Ok(StackItem::from_i64(small)));
                        }
                        let Ok(parsed) = s.parse::<num_bigint::BigInt>() else {
                            return Some(Err(Error::native_contract("Invalid number format")));
                        };
                        if parsed.to_signed_bytes_le().len() > 32 {
                            return Some(Err(Error::native_contract("Integer overflow in atoi")));
                        }
                        Some(Ok(StackItem::from_int(parsed)))
                    }
                    16 => match self.parse_hex_twos_complement(s) {
                        Ok(parsed) => {
                            if parsed.to_signed_bytes_le().len() > 32 {
                                Some(Err(Error::native_contract("Integer overflow in atoi")))
                            } else {
                                Some(Ok(StackItem::from_int(parsed)))
                            }
                        }
                        Err(err) => Some(Err(err)),
                    },
                    _ => Some(Err(Error::native_contract(format!("Invalid base: {base}")))),
                }
            }
            "base64Encode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base64Encode") {
                    return Some(Err(err));
                }
                Some(Ok(StackItem::from_byte_string(
                    Base64::encode(data).into_bytes(),
                )))
            }
            "base64Decode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base64Decode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "base64Decode requires valid UTF-8 string",
                    )));
                };
                Some(
                    Base64::decode_dotnet_semantics(s)
                        .map(StackItem::from_byte_string)
                        .map_err(|_| Error::native_contract("Invalid base64 data")),
                )
            }
            "base64UrlEncode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base64UrlEncode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "base64UrlEncode requires valid UTF-8 string",
                    )));
                };
                Some(Ok(StackItem::from_byte_string(
                    Base64::url_encode_no_pad(s.as_bytes()).into_bytes(),
                )))
            }
            "base64UrlDecode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base64UrlDecode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "base64UrlDecode requires valid UTF-8 string",
                    )));
                };
                Some(
                    Base64::url_decode_no_pad_lenient(s)
                        .map(|decoded| {
                            StackItem::from_byte_string(
                                String::from_utf8_lossy(&decoded).into_owned().into_bytes(),
                            )
                        })
                        .map_err(|_| Error::native_contract("Invalid base64url data")),
                )
            }
            "base58Encode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base58Encode") {
                    return Some(Err(err));
                }
                Some(Ok(StackItem::from_byte_string(
                    Base58::encode(data).into_bytes(),
                )))
            }
            "base58Decode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base58Decode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "base58Decode requires valid UTF-8 string",
                    )));
                };
                Some(
                    Base58::decode(s)
                        .map(StackItem::from_byte_string)
                        .map_err(|e| Error::native_contract(format!("Invalid base58 data: {e}"))),
                )
            }
            "base58CheckEncode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base58CheckEncode") {
                    return Some(Err(err));
                }
                Some(Ok(StackItem::from_byte_string(
                    Base58::encode_check(data).into_bytes(),
                )))
            }
            "base58CheckDecode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "base58CheckDecode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "base58CheckDecode requires valid UTF-8 string",
                    )));
                };
                Some(
                    Base58::decode_check(s)
                        .map(StackItem::from_byte_string)
                        .map_err(|e| {
                            Error::native_contract(format!("Invalid base58check data: {e}"))
                        }),
                )
            }
            "hexEncode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "hexEncode") {
                    return Some(Err(err));
                }
                Some(Ok(StackItem::from_byte_string(
                    Hex::encode(data).into_bytes(),
                )))
            }
            "hexDecode" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                if let Err(err) = self.ensure_max_input_len(data, "hexDecode") {
                    return Some(Err(err));
                }
                let Ok(s) = std::str::from_utf8(data) else {
                    return Some(Err(Error::native_contract(
                        "hexDecode requires valid UTF-8 string",
                    )));
                };
                Some(
                    Hex::decode(s)
                        .map(StackItem::from_byte_string)
                        .map_err(|e| Error::native_contract(format!("Invalid hex data: {e}"))),
                )
            }
            _ => None,
        }
    }
}

neo_storage::impl_default_via_new!(StdLib);

#[cfg(test)]
mod tests;
