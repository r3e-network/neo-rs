use super::StdLib;
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use num_bigint::BigInt;

const VM_MAX_INTEGER_SIZE: usize = 32;

impl StdLib {
    /// Converts a string to an integer.
    pub(super) fn atoi(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "atoi requires string argument".to_string(),
            ));
        }

        self.ensure_max_input_len(&args[0], "atoi")?;
        let string_data = String::from_utf8(args[0].clone())
            .map_err(|_| Error::native_contract("Invalid UTF-8 string"))?;
        let base = self.parse_optional_base(args, 1, "atoi")?;
        let value = match base {
            10 => self.parse_dec_dotnet(&string_data)?,
            16 => self.parse_hex_twos_complement(&string_data)?,
            _ => return Err(Error::native_contract(format!("Invalid base: {base}"))),
        };

        let encoded = value.to_signed_bytes_le();
        if encoded.len() > VM_MAX_INTEGER_SIZE {
            return Err(Error::native_contract("Integer overflow in atoi"));
        }

        Ok(encoded)
    }

    /// Converts an integer to a string.
    pub(super) fn itoa(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "itoa requires integer argument".to_string(),
            ));
        }

        let value = BigInt::from_signed_bytes_le(&args[0]);
        let base = self.parse_optional_base(args, 1, "itoa")?;
        let encoded = match base {
            10 => value.to_string(),
            16 => self.format_hex_twos_complement(&value),
            _ => return Err(Error::native_contract(format!("Invalid base: {base}"))),
        };

        Ok(encoded.into_bytes())
    }
}

#[cfg(test)]
mod atoi_tests {
    use super::*;

    #[test]
    fn atoi_matches_dotnet10_trailing_nul() {
        let std_lib = StdLib::new();
        for (input, base, expected) in [
            ("0\0", 10, 0i128),
            ("-0\0", 10, 0),
            ("123\0", 10, 123),
            ("-42\0\0", 10, -42),
            ("0f\0", 16, 15),
            ("f\0", 16, -241),
            ("ff\0", 16, -3841),
            ("ff\0\0", 16, -65281),
            ("f0000000\0", 16, -4_294_967_296),
            ("ffffffff0\0", 16, -4_026_531_856),
            ("8000000\0", 16, -4_160_749_568),
            ("0\x0012345678", 16, 305_419_896),
            ("7\x0012345678", 16, 30_370_190_968),
            ("f\x0012345678", 16, -1_034_781_698_440),
            ("8\x0012345678", 16, -1_064_846_469_512),
            ("0000000\x0012345678", 16, 305_419_896),
            ("fffffff\x0012345678", 16, -17_293_822_573_092_252_040),
            ("f\0\0", 16, -4_081),
            ("f\0\x0012345678", 16, -17_527_456_115_080),
            ("ffffffff\0", 16, -4_026_531_841),
            ("000000001\0\0\0\0\0\0\0", 16, 1),
            ("ffffffff1\0\0\0\0\0\0\0", 16, -4_294_967_295),
            ("0000000\x000000000\0", 16, 0),
            ("ffffffff0000000\0", 16, -4_294_967_296),
        ] {
            let parsed = match base {
                10 => std_lib.parse_dec_dotnet(input).expect(input),
                _ => std_lib.parse_hex_twos_complement(input).expect(input),
            };
            assert_eq!(
                parsed,
                BigInt::from(expected),
                "input={input:?} base={base}"
            );
        }
        for (input, base) in [
            ("\0", 10),
            ("-\0", 10),
            ("\x001", 10),
            ("1\x002", 10),
            ("7fffffff\0", 16),
            ("80000000\0", 16),
            ("07fffffff\0", 16),
            ("f\0\0\0\0\0\0\0\0", 16),
            ("ffffffff\x001234567", 16),
            ("00000000\0\0\0\0\0\0\0\0", 16),
            ("12345678\0", 16),
            ("1\x002345678", 16),
            ("fffffff\0fffffff\0", 16),
            ("00000000\x001234567", 16),
        ] {
            let res = match base {
                10 => std_lib.parse_dec_dotnet(input),
                _ => std_lib.parse_hex_twos_complement(input),
            };
            assert!(res.is_err(), "expected err for input={input:?} base={base}");
        }
    }
}
