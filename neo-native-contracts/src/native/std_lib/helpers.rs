use super::StdLib;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::CoreError as Error;
use neo_smart_contract::error::CoreResult as Result;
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

    pub(super) fn parse_hex_twos_complement(&self, input: &str) -> Result<BigInt> {
        if input.is_empty() {
            return Err(Error::native_contract(
                "Invalid hex number format".to_string(),
            ));
        }
        if input.starts_with('+') || input.starts_with('-') {
            return Err(Error::native_contract(
                "Invalid hex number format".to_string(),
            ));
        }
        if !input.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::native_contract(
                "Invalid hex number format".to_string(),
            ));
        }

        let normalized = input.to_ascii_lowercase();
        let unsigned = BigInt::from_str_radix(&normalized, 16)
            .map_err(|_| Error::native_contract("Invalid hex number format"))?;
        let bits = input
            .len()
            .checked_mul(4)
            .ok_or_else(|| Error::native_contract("Hex value too large"))?;
        if bits == 0 {
            return Ok(BigInt::from(0));
        }

        let sign_bit = BigInt::from(1) << (bits - 1);
        if (&unsigned & &sign_bit) != BigInt::from(0) {
            let modulus = BigInt::from(1) << bits;
            Ok(unsigned - modulus)
        } else {
            Ok(unsigned)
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
