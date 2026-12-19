//! Switches of the smart-contract layer. Each one is read once per process.

/// Whether native persistence profiling (`NEO_PERSIST_PROFILE`) is enabled.
///
/// Read once per process: the flag is checked for every persisted block and
/// is only ever set before the node starts.
pub fn persist_profile_enabled() -> bool {
    neo_primitives::process_flag!("NEO_PERSIST_PROFILE", false)
}
