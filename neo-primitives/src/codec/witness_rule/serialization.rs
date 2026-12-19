#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use super::helpers::{ECPOINT_COMPRESSED_SIZE, ECPOINT_UNCOMPRESSED_SIZE, read_group_bytes};
use super::{WitnessCondition, WitnessConditionType, WitnessRule, WitnessRuleAction};
use crate::UInt160;
use crate::codec::serializable::helper::deserialize_array_with;
use crate::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};

impl Serializable for WitnessCondition {
    fn size(&self) -> usize {
        WitnessCondition::size(self)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        serialize_with_depth(self, writer, WitnessCondition::MAX_NESTING_DEPTH)
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        deserialize_with_depth(reader, WitnessCondition::MAX_NESTING_DEPTH)
    }
}

fn serialize_with_depth(
    condition: &WitnessCondition,
    writer: &mut BinaryWriter,
    max_depth: usize,
) -> IoResult<()> {
    if max_depth == 0 {
        return Err(IoError::invalid_data("Max nesting depth exceeded"));
    }
    writer.write_u8(condition.condition_type().to_byte())?;
    match condition {
        WitnessCondition::Boolean { value } => writer.write_bool(*value)?,
        WitnessCondition::Not { condition } => {
            serialize_with_depth(condition, writer, max_depth - 1)?;
        }
        WitnessCondition::And { conditions } | WitnessCondition::Or { conditions } => {
            if conditions.is_empty() {
                return Err(IoError::invalid_data(
                    "Composite witness condition requires at least one entry",
                ));
            }
            if conditions.len() > WitnessCondition::MAX_SUBITEMS {
                return Err(IoError::invalid_data(
                    "Composite witness condition exceeds max subitems",
                ));
            }
            writer.write_var_int(conditions.len() as u64)?;
            for item in conditions {
                serialize_with_depth(item, writer, max_depth - 1)?;
            }
        }
        WitnessCondition::ScriptHash { hash } => Serializable::serialize(hash, writer)?,
        WitnessCondition::Group { group } | WitnessCondition::CalledByGroup { group } => {
            if group.len() != ECPOINT_COMPRESSED_SIZE {
                return Err(IoError::invalid_data(
                    "Group condition requires a 33-byte compressed ECPoint",
                ));
            }
            writer.write_bytes(group)?;
        }
        WitnessCondition::CalledByEntry => {}
        WitnessCondition::CalledByContract { hash } => {
            Serializable::serialize(hash, writer)?;
        }
    }
    Ok(())
}

/// Helper to deserialize a list of conditions (used by And/Or).
fn deserialize_condition_list(
    reader: &mut MemoryReader,
    max_depth: usize,
    error_msg: &'static str,
) -> IoResult<Vec<WitnessCondition>> {
    let conditions = deserialize_array_with(reader, WitnessCondition::MAX_SUBITEMS, |reader| {
        deserialize_with_depth(reader, max_depth - 1)
    })?;
    if conditions.is_empty() {
        return Err(IoError::invalid_data(error_msg));
    }
    Ok(conditions)
}

/// Helper to deserialize group bytes, preserving uncompressed SEC1 points so higher-level
/// `Signer::deserialize` curve validation can check `(x, y)` before normalizing to 33 bytes.
fn deserialize_group_bytes(reader: &mut MemoryReader) -> IoResult<Vec<u8>> {
    let bytes = read_group_bytes(reader)?;
    match bytes.len() {
        ECPOINT_COMPRESSED_SIZE => Ok(bytes),
        ECPOINT_UNCOMPRESSED_SIZE => {
            if bytes[0] != 0x04 {
                return Err(IoError::invalid_data("Invalid uncompressed ECPoint prefix"));
            }
            Ok(bytes)
        }
        _ => Err(IoError::invalid_data("Invalid ECPoint length")),
    }
}

/// Deserializes a witness condition, enforcing a maximum nesting depth.
pub(super) fn deserialize_with_depth(
    reader: &mut MemoryReader,
    max_depth: usize,
) -> IoResult<WitnessCondition> {
    if max_depth == 0 {
        return Err(IoError::invalid_data("Max nesting depth exceeded"));
    }

    let type_byte = reader.read_u8()?;
    let condition_type = WitnessConditionType::from_byte(type_byte)
        .ok_or_else(|| IoError::invalid_data("Invalid witness condition type"))?;

    match condition_type {
        WitnessConditionType::Boolean => Ok(WitnessCondition::Boolean {
            value: reader.read_bool()?,
        }),
        WitnessConditionType::Not => {
            let inner = deserialize_with_depth(reader, max_depth - 1)?;
            Ok(WitnessCondition::Not {
                condition: Box::new(inner),
            })
        }
        WitnessConditionType::And => {
            let conditions = deserialize_condition_list(
                reader,
                max_depth,
                "Invalid AND witness condition length",
            )?;
            Ok(WitnessCondition::And { conditions })
        }
        WitnessConditionType::Or => {
            let conditions = deserialize_condition_list(
                reader,
                max_depth,
                "Invalid OR witness condition length",
            )?;
            Ok(WitnessCondition::Or { conditions })
        }
        WitnessConditionType::ScriptHash => Ok(WitnessCondition::ScriptHash {
            hash: <UInt160 as Serializable>::deserialize(reader)?,
        }),
        WitnessConditionType::Group => Ok(WitnessCondition::Group {
            group: deserialize_group_bytes(reader)?,
        }),
        WitnessConditionType::CalledByEntry => Ok(WitnessCondition::CalledByEntry),
        WitnessConditionType::CalledByContract => Ok(WitnessCondition::CalledByContract {
            hash: <UInt160 as Serializable>::deserialize(reader)?,
        }),
        WitnessConditionType::CalledByGroup => Ok(WitnessCondition::CalledByGroup {
            group: deserialize_group_bytes(reader)?,
        }),
    }
}

impl Serializable for WitnessRule {
    fn size(&self) -> usize {
        WitnessRule::size(self)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_u8(self.action.to_byte())?;
        <WitnessCondition as Serializable>::serialize(&self.condition, writer)
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let action = WitnessRuleAction::from_byte(reader.read_u8()?)
            .ok_or_else(|| IoError::invalid_data("Invalid witness rule action"))?;
        let condition = <WitnessCondition as Serializable>::deserialize(reader)?;
        Ok(WitnessRule { action, condition })
    }
}
