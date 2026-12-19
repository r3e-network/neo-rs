//! FindOptions - matches C# Neo.SmartContract.FindOptions exactly

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use bitflags::bitflags;

bitflags! {
    /// Specify the options to be used during the search (matches C# FindOptions)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FindOptions: u8 {
        /// No option is set. The results will be an iterator of (key, value)
        const None = 0;

        /// Indicates that only keys need to be returned. The results will be an iterator of keys
        const KeysOnly = 1 << 0;

        /// Indicates that the prefix byte of keys should be removed before return
        const RemovePrefix = 1 << 1;

        /// Indicates that only values need to be returned. The results will be an iterator of values
        const ValuesOnly = 1 << 2;

        /// Indicates that values should be deserialized before return
        const DeserializeValues = 1 << 3;

        /// Indicates that only the field 0 of the deserialized values need to be returned.
        /// This flag must be set together with DeserializeValues
        const PickField0 = 1 << 4;

        /// Indicates that only the field 1 of the deserialized values need to be returned.
        /// This flag must be set together with DeserializeValues
        const PickField1 = 1 << 5;

        /// Indicates that results should be returned in backwards (descending) order
        const Backwards = 1 << 7;

        /// This value is only for internal use, and shouldn't be used in smart contracts
        const All = Self::KeysOnly.bits() | Self::RemovePrefix.bits() | Self::ValuesOnly.bits() |
                    Self::DeserializeValues.bits() | Self::PickField0.bits() | Self::PickField1.bits() |
                    Self::Backwards.bits();
    }
}

impl FindOptions {
    /// Validates FindOptions for conflicting flags (matches C# `ApplicationEngine.ValidateFindOptions`).
    pub fn validate(self) -> Result<(), String> {
        if self.bits() & !Self::All.bits() != 0 {
            return Err(format!("Invalid FindOptions value: {self:?}"));
        }

        let keys_only = self.contains(Self::KeysOnly);
        let values_only = self.contains(Self::ValuesOnly);
        let deserialize = self.contains(Self::DeserializeValues);
        let pick_field0 = self.contains(Self::PickField0);
        let pick_field1 = self.contains(Self::PickField1);

        if keys_only && values_only {
            return Err("KeysOnly and ValuesOnly cannot be used together".to_string());
        }

        if keys_only && (deserialize || pick_field0 || pick_field1) {
            return Err(
                "KeysOnly cannot be used with ValuesOnly, DeserializeValues, PickField0, or PickField1"
                    .to_string(),
            );
        }

        if values_only && (keys_only || self.contains(Self::RemovePrefix)) {
            return Err("ValuesOnly cannot be used with KeysOnly or RemovePrefix".to_string());
        }

        if pick_field0 && pick_field1 {
            return Err("PickField0 and PickField1 cannot be used together".to_string());
        }

        if (pick_field0 || pick_field1) && !deserialize {
            return Err("PickField0 and PickField1 require DeserializeValues".to_string());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_matches_csharp_find_options_matrix() {
        for valid in [
            FindOptions::None,
            FindOptions::KeysOnly,
            FindOptions::KeysOnly | FindOptions::RemovePrefix,
            FindOptions::KeysOnly | FindOptions::Backwards,
            FindOptions::ValuesOnly,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues | FindOptions::PickField0,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues | FindOptions::PickField1,
            FindOptions::ValuesOnly | FindOptions::Backwards,
            FindOptions::RemovePrefix | FindOptions::DeserializeValues | FindOptions::PickField0,
        ] {
            assert!(valid.validate().is_ok(), "expected valid: {valid:?}");
        }

        for invalid in [
            FindOptions::ValuesOnly | FindOptions::RemovePrefix, // 0x06
            FindOptions::ValuesOnly | FindOptions::RemovePrefix | FindOptions::DeserializeValues, // 0x0E
            FindOptions::KeysOnly | FindOptions::ValuesOnly, // 0x05
            FindOptions::KeysOnly | FindOptions::DeserializeValues, // 0x09
            FindOptions::KeysOnly | FindOptions::DeserializeValues | FindOptions::PickField0, // 0x19
            FindOptions::PickField0,
            FindOptions::PickField1,
            FindOptions::DeserializeValues | FindOptions::PickField0 | FindOptions::PickField1,
        ] {
            assert!(invalid.validate().is_err(), "expected invalid: {invalid:?}");
        }
    }
}
