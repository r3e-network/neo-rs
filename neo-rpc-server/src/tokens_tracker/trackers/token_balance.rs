//! Token balance record stored by TokensTracker.
//!
//! Represents a user's balance for a specific token.

use super::super::extensions::bigint_var_size;
use neo_primitives::codec::{BinaryWriter, IoResult, MemoryReader, Serializable};
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};

/// TokensTracker v3.11.6 uses ReadVarMemory(32) for both stored amounts.
pub(crate) const MAX_AMOUNT_BYTES: usize = 32;

/// Balance record for a token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TokenBalance {
    /// Current balance amount.
    pub balance: BigInt,
    /// Block height when the balance was last updated.
    pub last_updated_block: u32,
}

impl TokenBalance {
    /// Validate the entire record before deciding whether its asset can be returned.
    pub(crate) fn read_parts<'a>(reader: &mut MemoryReader<'a>) -> IoResult<(&'a [u8], u32)> {
        let amount = reader.read_var_memory(MAX_AMOUNT_BYTES)?;
        Ok((amount, reader.read_u32()?))
    }
}

impl Serializable for TokenBalance {
    fn size(&self) -> usize {
        bigint_var_size(&self.balance) + 4
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        let bytes = self.balance.to_signed_bytes_le();
        writer.write_var_bytes(&bytes)?;
        writer.write_u32(self.last_updated_block)?;
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let (bytes, last_updated_block) = Self::read_parts(reader)?;
        Ok(Self {
            balance: BigInt::from_signed_bytes_le(bytes),
            last_updated_block,
        })
    }
}
