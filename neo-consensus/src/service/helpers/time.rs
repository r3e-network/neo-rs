use neo_primitives::time_provider::unix_millis;

/// Gets the current timestamp in milliseconds
pub(in crate::service) fn current_timestamp() -> u64 {
    unix_millis()
}

pub(in crate::service) fn generate_nonce() -> u64 {
    neo_primitives::random::random_u64()
}
