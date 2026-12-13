use super::StdLib;
use neo_protocol::Hardfork;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::CoreError as Error;
use neo_smart_contract::error::CoreResult as Result;
use neo_vm::{BinarySerializer, JsonSerializer};

impl StdLib {
    /// Serializes a stack item using the binary serializer.
    pub(super) fn serialize(
        &self,
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "serialize requires data argument".to_string(),
            ));
        }

        let item = match engine.native_any_arg(0) {
            Some(item) => item.clone(),
            None => self.decode_stack_item(engine, &args[0])?,
        };
        BinarySerializer::serialize(&item, engine.execution_limits())
            .map_err(|e| Error::native_contract(format!("Serialize failed: {e}")))
    }

    /// Deserializes a binary-serialized stack item.
    pub(super) fn deserialize(
        &self,
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "deserialize requires data argument".to_string(),
            ));
        }

        let item = BinarySerializer::deserialize(&args[0], engine.execution_limits(), None)
            .map_err(|e| Error::native_contract(format!("Deserialize failed: {e}")))?;
        BinarySerializer::serialize(&item, engine.execution_limits())
            .map_err(|e| Error::native_contract(format!("Deserialize failed: {e}")))
    }

    /// Serializes a stack item to JSON.
    pub(super) fn json_serialize(
        &self,
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "jsonSerialize requires data argument".to_string(),
            ));
        }

        let item = match engine.native_any_arg(0) {
            Some(item) => item.clone(),
            None => self.decode_stack_item(engine, &args[0])?,
        };
        JsonSerializer::serialize_to_byte_array(&item, engine.execution_limits().max_item_size)
            .map_err(|e| Error::native_contract(format!("JSON serialization error: {e}")))
    }

    /// Deserializes JSON into a stack item.
    pub(super) fn json_deserialize(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "jsonDeserialize requires JSON string argument".to_string(),
            ));
        }

        let max_items = engine.execution_limits().max_stack_size as usize;
        let is_basilisk_enabled = engine.is_hardfork_enabled(Hardfork::HfBasilisk);
        let item = JsonSerializer::deserialize_with_max_items_for_hardfork(
            &args[0],
            10,
            max_items,
            is_basilisk_enabled,
        )
        .map_err(|e| Error::native_contract(format!("JSON deserialization error: {e}")))?;
        // Push the deserialized StackItem directly onto the VM operand stack so
        // binary-serializer framing bytes (6B) never falsely reject valid items
        // right up to `max_item_size`.
        engine.set_state(
            neo_smart_contract::application_engine::NativeStackItemOverride(item.clone()),
        );
        let mut limits = *engine.execution_limits();
        limits.max_item_size = u32::MAX;
        BinarySerializer::serialize(&item, &limits)
            .map_err(|e| Error::native_contract(format!("JSON deserialization error: {e}")))
    }
}
