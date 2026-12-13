//! The canonical engine counts stack references the way Neo.VM v3.10.1 does.
//!
//! [`RefModel`] is a transcript of the reference rules, written from
//! `ReferenceCounter.cs`, `EvaluationStack.cs`, `Slot.cs`,
//! `JumpTable.Compound.cs`, `JumpTable.Stack.cs`, `JumpTable.Slot.cs`,
//! `JumpTable.Control.cs` (`Ret`), `ExecutionEngine.cs` and `Types/Struct.cs`
//! at the tag. It is our reading of that source, not the reference
//! implementation itself; where the two disagree the source is right.
//!
//! * `AddStackReference(item, n)`: `Count += n`; a compound gets
//!   `StackReferences += n` and, when that made it `n`, every sub-item gets
//!   `AddStackReference(sub)`.
//! * `RemoveStackReference(item)`: anything but a compound takes one off
//!   `Count`; a compound only when `StackReferences != 0`, and then
//!   `StackReferences -= 1` and at zero every sub-item is released.
//! * The sub-items of a map are its keys followed by its values.
//! * Collections never call the counter. APPEND, SETITEM, REMOVE, CLEARITEMS
//!   and POPITEM do, and only when the collection is stack referenced, which
//!   includes being held by a referenced collection.
//! * Nothing is ever collected: a value that holds itself stays counted.
//! * After every instruction, a caught engine exception and the implicit RET
//!   included, `Count > MaxStackSize` faults.
//!
//! The model keeps the recursion of the reference, so it runs on a large
//! stack. The engine runs on a 1 MiB stack wherever a test builds a long
//! chain.

#[path = "reference_counter_v3_10_1/chain_and_cycles.rs"]
mod chain_and_cycles;
#[path = "reference_counter_v3_10_1/helpers.rs"]
mod helpers;
#[path = "reference_counter_v3_10_1/ref_model.rs"]
mod ref_model;
#[path = "reference_counter_v3_10_1/scripted_and_random.rs"]
mod scripted_and_random;
