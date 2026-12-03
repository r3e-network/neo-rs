use super::super::super::proto::neofs_v2;

pub fn neofs_json_object_id(id: &neofs_v2::refs::ObjectId) -> Option<String> {
    use neo_cryptography::Base64;
    let value = Base64::encode(&id.value);
    Some(format!("{{ \"value\": \"{value}\" }}"))
}

pub fn neofs_json_container_id(id: &neofs_v2::refs::ContainerId) -> Option<String> {
    use neo_cryptography::Base64;
    let value = Base64::encode(&id.value);
    Some(format!("{{ \"value\": \"{value}\" }}"))
}

pub fn neofs_json_owner_id(id: &neofs_v2::refs::OwnerId) -> Option<String> {
    use neo_cryptography::Base64;
    let value = Base64::encode(&id.value);
    Some(format!("{{ \"value\": \"{value}\" }}"))
}
