use super::super::super::proto::neofs_v2;
use super::super::helpers::json_string;
use neo_cryptography::Base64;

fn neofs_json_bytes_value(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        Some("{}".to_string())
    } else {
        let value = Base64::encode(bytes);
        Some(format!("{{ \"value\": {} }}", json_string(&value)))
    }
}

pub(crate) fn neofs_json_object_id(id: &neofs_v2::refs::ObjectId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}

pub(crate) fn neofs_json_container_id(id: &neofs_v2::refs::ContainerId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}

pub(crate) fn neofs_json_owner_id(id: &neofs_v2::refs::OwnerId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}
