use super::StdLib;
use crate::application_engine::ApplicationEngine;
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use neo_vm::BinarySerializer;
use neo_vm::StackItem;
use num_bigint::{BigInt, Sign};
use num_traits::{Num, ToPrimitive, Zero};

/// Maximum input length for native contract methods.
const MAX_INPUT_LENGTH: usize = 1024;

fn validate_args_not_empty(args: &[Vec<u8>], method: &str) -> Result<()> {
    if args.is_empty() {
        return Err(Error::native_contract(format!(
            "{method} requires at least one argument"
        )));
    }
    Ok(())
}

fn validate_max_input_length(data: &[u8], method: &str) -> Result<()> {
    if data.len() > MAX_INPUT_LENGTH {
        return Err(Error::native_contract(format!(
            "{method} input exceeds max length {MAX_INPUT_LENGTH} (got {})",
            data.len()
        )));
    }
    Ok(())
}

fn extract_first_arg<'a>(args: &'a [Vec<u8>], method: &str) -> Result<&'a [u8]> {
    validate_args_not_empty(args, method)?;
    validate_max_input_length(&args[0], method)?;
    Ok(&args[0])
}

fn extract_first_arg_as_string(args: &[Vec<u8>], method: &str) -> Result<String> {
    let data = extract_first_arg(args, method)?;
    String::from_utf8(data.to_vec())
        .map_err(|_| Error::native_contract(format!("{method} requires valid UTF-8 string")))
}

impl StdLib {
    /// Validate that `args` has at least one element and its length is within limits.
    ///
    /// This method now delegates to the shared utility function to reduce duplication.
    pub(super) fn validate_single_arg<'a>(
        &self,
        args: &'a [Vec<u8>],
        method: &str,
    ) -> Result<&'a [u8]> {
        extract_first_arg(args, method)
    }

    /// Validate a single arg and convert it to a UTF-8 string.
    ///
    /// This method now delegates to the shared utility function to reduce duplication.
    pub(super) fn validate_string_arg(&self, args: &[Vec<u8>], method: &str) -> Result<String> {
        extract_first_arg_as_string(args, method)
    }

    /// Ensure data does not exceed maximum input length.
    ///
    /// This method now delegates to the shared utility function to reduce duplication.
    pub(super) fn ensure_max_input_len(&self, data: &[u8], method: &str) -> Result<()> {
        validate_max_input_length(data, method)
    }

    pub(super) fn parse_optional_base(
        &self,
        args: &[Vec<u8>],
        index: usize,
        method: &str,
    ) -> Result<i32> {
        if args.len() <= index {
            return Ok(10);
        }
        let base = BigInt::from_signed_bytes_le(&args[index]);
        base.to_i32()
            .ok_or_else(|| Error::native_contract(format!("Invalid base argument for {method}")))
    }

    pub(super) fn parse_dec_dotnet(&self, input: &str) -> Result<BigInt> {
        let trimmed = input.trim_end_matches('\0');
        let digits = trimmed
            .strip_prefix('+')
            .or_else(|| trimmed.strip_prefix('-'))
            .unwrap_or(trimmed);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::native_contract("Invalid number format"));
        }
        trimmed
            .parse::<BigInt>()
            .map_err(|_| Error::native_contract("Invalid number format"))
    }

    pub(super) fn parse_hex_twos_complement(&self, input: &str) -> Result<BigInt> {
        fn hex_nibble(b: u8) -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        }
        fn parse_u32_hex_block(block: &[u8]) -> Result<u32> {
            let mut end = block.len();
            while end > 0 && block[end - 1] == b'\0' {
                end -= 1;
            }
            let digits = &block[..end];
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
                return Err(Error::native_contract(
                    "Invalid hex number format".to_string(),
                ));
            }
            let digits_str = std::str::from_utf8(digits)
                .map_err(|_| Error::native_contract("Invalid hex number format".to_string()))?;
            u32::from_str_radix(digits_str, 16)
                .map_err(|_| Error::native_contract("Invalid hex number format".to_string()))
        }
        let bytes = input.as_bytes();
        let Some(&first) = bytes.first() else {
            return Err(Error::native_contract(
                "Invalid hex number format".to_string(),
            ));
        };
        let Some(first_val) = hex_nibble(first) else {
            return Err(Error::native_contract(
                "Invalid hex number format".to_string(),
            ));
        };
        let is_neg = first_val >= 8;
        let sign_bits: u32 = if is_neg { u32::MAX } else { 0 };
        // Match .NET 10 TryParseBigIntegerHexOrBinaryNumberStyle: parse the
        // unaligned prefix and leading sign-extension 8-char blocks with
        // uint.TryParse (allowing block-trailing NULs), then parse remaining
        // blocks strictly with no NULs.
        let unaligned = bytes.len() % 8;
        let mut pos = unaligned;
        let mut first_block = if unaligned != 0 {
            let v = parse_u32_hex_block(&bytes[..unaligned])?;
            (sign_bits << (unaligned * 4)) | v
        } else {
            sign_bits
        };
        while pos < bytes.len() && first_block == sign_bits {
            first_block = parse_u32_hex_block(&bytes[pos..pos + 8])?;
            pos += 8;
        }
        if pos == bytes.len() {
            if is_neg {
                Ok(BigInt::from(first_block) - (BigInt::from(1u8) << 32))
            } else {
                Ok(BigInt::from(first_block))
            }
        } else {
            let rem = &bytes[pos..];
            if !rem.iter().all(u8::is_ascii_hexdigit) {
                return Err(Error::native_contract(
                    "Invalid hex number format".to_string(),
                ));
            }
            let rem_str = std::str::from_utf8(rem)
                .map_err(|_| Error::native_contract("Invalid hex number format".to_string()))?;
            let rem_val = BigInt::from_str_radix(rem_str, 16)
                .map_err(|_| Error::native_contract("Invalid hex number format".to_string()))?;
            let rem_bits = rem
                .len()
                .checked_mul(4)
                .ok_or_else(|| Error::native_contract("Hex value too large"))?;
            let total_bits = rem_bits
                .checked_add(32)
                .ok_or_else(|| Error::native_contract("Hex value too large"))?;
            let combined = (BigInt::from(first_block) << rem_bits) + rem_val;
            if is_neg {
                Ok(combined - (BigInt::from(1u8) << total_bits))
            } else {
                Ok(combined)
            }
        }
    }

    pub(super) fn format_hex_twos_complement(&self, value: &BigInt) -> String {
        if value.is_zero() {
            return "0".to_string();
        }
        if value.sign() != Sign::Minus {
            let hex = value.to_str_radix(16);
            let requires_sign_padding = matches!(hex.as_bytes().first(), Some(b'8'..=b'f'));
            return if requires_sign_padding {
                format!("0{hex}")
            } else {
                hex
            };
        }

        let abs_value = (-value).to_biguint().unwrap_or_default();
        let bit_len = abs_value.to_str_radix(2).len();
        let is_power_of_two = !abs_value.is_zero() && (&abs_value & (&abs_value - 1u32)).is_zero();
        let bits_required = if is_power_of_two {
            bit_len
        } else {
            bit_len + 1
        };
        let nibbles = bits_required.div_ceil(4);
        let bits = nibbles * 4;
        let modulus = BigInt::from(1) << bits;
        let unsigned = modulus + value;
        let mut hex = unsigned.to_str_radix(16);
        if hex.len() < nibbles {
            let padding = "0".repeat(nibbles - hex.len());
            hex = format!("{padding}{hex}");
        }
        hex
    }

    pub(super) fn decode_stack_item(
        &self,
        engine: &ApplicationEngine,
        data: &[u8],
    ) -> Result<StackItem> {
        let limits = engine.execution_limits();
        match BinarySerializer::deserialize(data, limits, None) {
            Ok(item) => Ok(item),
            Err(_) => Ok(StackItem::from_byte_string(data.to_vec())),
        }
    }
}
