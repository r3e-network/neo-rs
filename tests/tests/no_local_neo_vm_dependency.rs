//! Workspace checks ensuring no unintended local `neo-vm` patch overrides
//! and enforcing architectural layer boundaries.

#[path = "no_local_neo_vm_dependency/common.rs"]
mod common;
#[path = "no_local_neo_vm_dependency/manifest_and_native.rs"]
mod manifest_and_native;
#[path = "no_local_neo_vm_dependency/opcode_and_stack_item.rs"]
mod opcode_and_stack_item;
#[path = "no_local_neo_vm_dependency/rpc_and_runtime.rs"]
mod rpc_and_runtime;
#[path = "no_local_neo_vm_dependency/vm_facade_cleanup.rs"]
mod vm_facade_cleanup;
#[path = "no_local_neo_vm_dependency/vm_routing.rs"]
mod vm_routing;
