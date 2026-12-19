#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use crate::codec::{IoError, IoResult, MemoryReader};

// The witness-group sizes and the hex group parser belong to the protocol model.
pub use crate::witness_rule::{
    ECPOINT_COMPRESSED_SIZE, ECPOINT_UNCOMPRESSED_SIZE, parse_group_bytes,
};

/// Reads a group (ECPoint) from the reader, validating the encoding prefix.
pub fn read_group_bytes(reader: &mut MemoryReader) -> IoResult<Vec<u8>> {
    let prefix = reader.peek()?;
    let encoded_len = match prefix {
        0x02 | 0x03 => ECPOINT_COMPRESSED_SIZE,
        0x04 => ECPOINT_UNCOMPRESSED_SIZE,
        _ => {
            return Err(IoError::invalid_data(
                "Invalid ECPoint encoding prefix for witness group",
            ));
        }
    };
    reader.read_bytes(encoded_len)
}
