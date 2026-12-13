#[allow(unused_imports)]
use neo_vm::stack_item::{Array, Map, Struct};
#[allow(unused_imports)]
use neo_vm::{
    ExecutionEngine, ExecutionEngineLimits, Instruction, OpCode, ReferenceCounter, Script,
    StackItem, VmOrderedDictionary, VmResult, VmState,
};
#[allow(unused_imports)]
use std::collections::{HashMap, VecDeque};
#[allow(unused_imports)]
use std::fmt::Write as _;
#[allow(unused_imports)]
use std::sync::mpsc;
#[allow(unused_imports)]
use std::thread;
#[allow(unused_imports)]
use std::time::Duration;

#[allow(unused_imports)]
use super::helpers::*;
#[allow(unused_imports)]
use super::ref_model::*;

// ---------------------------------------------------------------------------
// Chains: a value attached to a collection that only its parent holds
// ---------------------------------------------------------------------------

#[test]
fn append_chain_counts_every_link_up_to_the_limit() {
    // Round r ends with r + 2 references and peaks at r + 3 after its TUCK.
    for k in [1, 2, 10, 2044, 2045] {
        let label = format!("APPEND chain of {k}");
        assert_eq!(
            chain_outcome(&label, append_chain(k)),
            Outcome::Halt(k + 2),
            "{label}"
        );
    }
    for k in [2046, 2047, 2100, 5000] {
        let label = format!("APPEND chain of {k}");
        assert_eq!(
            chain_outcome(&label, append_chain(k)),
            Outcome::LimitFault {
                index: 2 + 3 * 2045 + 1,
                count: 2049
            },
            "{label}"
        );
    }
}

#[test]
fn array_setitem_chain_counts_every_link_up_to_the_limit() {
    // Round r ends with r + 3 references and peaks at r + 6 after its PUSH0.
    for k in [1, 2, 10, 2041, 2042] {
        let label = format!("array SETITEM chain of {k}");
        assert_eq!(
            chain_outcome(&label, setitem_array_chain(k)),
            Outcome::Halt(k + 3),
            "{label}"
        );
    }
    for k in [2043, 2044, 2100] {
        let label = format!("array SETITEM chain of {k}");
        assert_eq!(
            chain_outcome(&label, setitem_array_chain(k)),
            Outcome::LimitFault {
                index: 3 + 6 * 2042 + 3,
                count: 2049
            },
            "{label}"
        );
    }
}

#[test]
fn map_setitem_chain_counts_every_key_and_value_up_to_the_limit() {
    // Round r ends with 2r + 2 references and peaks at 2r + 3 after its PUSH0.
    for k in [1, 2, 10, 1021, 1022] {
        let label = format!("map SETITEM chain of {k}");
        assert_eq!(
            chain_outcome(&label, setitem_map_chain(k)),
            Outcome::Halt(2 * k + 2),
            "{label}"
        );
    }
    for k in [1023, 1024, 1100] {
        let label = format!("map SETITEM chain of {k}");
        assert_eq!(
            chain_outcome(&label, setitem_map_chain(k)),
            Outcome::LimitFault {
                index: 2 + 5 * 1022 + 2,
                count: 2049
            },
            "{label}"
        );
    }
}

#[test]
fn append_to_an_array_that_only_its_parent_holds_is_counted() {
    for n in [100, 300, 2044] {
        let label = format!("{n} items appended below a parent");
        assert_eq!(
            chain_outcome(&label, append_into_nested(n)),
            Outcome::Halt(n + 3),
            "{label}"
        );
    }
    // P, A and the new array with its 2045 items while it is on the stack.
    assert_eq!(
        chain_outcome(
            "2045 items appended below a parent",
            append_into_nested(2045)
        ),
        Outcome::LimitFault {
            index: 7,
            count: 2049
        }
    );
}

/// One instruction releases a chain of two thousand arrays and activates it
/// again, on a 1 MiB stack.
#[test]
fn deep_chain_is_released_and_activated_within_one_instruction() {
    use OpCode::*;

    // STLOC0 pops A0, which releases A0..A2000, and stores it in the slot,
    // which activates them again.
    let program = concat(&[
        &[InitSlot(1, 0)],
        &append_chain(2000),
        &ops(&[DROP, STLOC0, LDLOC0, DROP]),
    ]);
    assert_eq!(program.len(), 6007);
    let trace = assert_matches_reference_on_small_stack("chain through a local", program);
    assert_eq!(trace.counts[6002..], [2003, 2002, 2001, 2002, 2001]);
    assert_eq!(outcome(&trace), Outcome::Halt(0));

    let program = concat(&[&append_chain(2000), &ops(&[DROP, DROP])]);
    let trace = assert_matches_reference_on_small_stack("chain dropped", program);
    assert_eq!(trace.counts[6001..], [2002, 2001, 0]);
    assert_eq!(outcome(&trace), Outcome::Halt(0));
}

// ---------------------------------------------------------------------------
// REMOVE, CLEARITEMS, POPITEM
// ---------------------------------------------------------------------------

#[test]
fn remove_releases_what_the_array_held() {
    use OpCode::*;

    let (counts, outcome) = counts_and_outcome(
        "REMOVE from an array",
        packed_child_release(&[Int(0), Op(REMOVE)]),
    );
    assert_eq!(counts, [1, 301, 302, 302, 303, 304, 1]);
    assert_eq!(outcome, Outcome::Halt(1));

    let (counts, outcome) = counts_and_outcome(
        "REMOVE from an array, then DROP",
        packed_child_release(&[Int(0), Op(REMOVE), Op(DROP)]),
    );
    assert_eq!(counts, [1, 301, 302, 302, 303, 304, 1, 0]);
    assert_eq!(outcome, Outcome::Halt(0));
}

#[test]
fn remove_releases_the_key_and_the_value_of_a_map() {
    use OpCode::*;

    let program = vec![
        Int(300),
        Op(NEWARRAY),
        Int(5),
        Int(1),
        Op(PACKMAP),
        Op(DUP),
        Int(5),
        Op(REMOVE),
    ];
    let (counts, outcome) = counts_and_outcome("REMOVE from a map", program);
    assert_eq!(counts, [1, 301, 302, 303, 303, 304, 305, 1]);
    assert_eq!(outcome, Outcome::Halt(1));
}

#[test]
fn clearitems_releases_what_the_array_held() {
    use OpCode::*;

    let (counts, outcome) =
        counts_and_outcome("CLEARITEMS", packed_child_release(&[Op(CLEARITEMS)]));
    assert_eq!(counts, [1, 301, 302, 302, 303, 1]);
    assert_eq!(outcome, Outcome::Halt(1));

    let (counts, outcome) = counts_and_outcome(
        "CLEARITEMS, then DROP",
        packed_child_release(&[Op(CLEARITEMS), Op(DROP)]),
    );
    assert_eq!(counts, [1, 301, 302, 302, 303, 1, 0]);
    assert_eq!(outcome, Outcome::Halt(0));
}

#[test]
fn popitem_moves_the_reference_from_the_array_to_the_stack() {
    use OpCode::*;

    let (counts, outcome) = counts_and_outcome("POPITEM", packed_child_release(&[Op(POPITEM)]));
    assert_eq!(counts, [1, 301, 302, 302, 303, 302]);
    assert_eq!(outcome, Outcome::Halt(302));

    let (counts, outcome) = counts_and_outcome(
        "POPITEM, then DROP DROP",
        packed_child_release(&[Op(POPITEM), Op(DROP), Op(DROP)]),
    );
    assert_eq!(counts, [1, 301, 302, 302, 303, 302, 1, 0]);
    assert_eq!(outcome, Outcome::Halt(0));
}

// ---------------------------------------------------------------------------
// Collections that hold themselves
// ---------------------------------------------------------------------------

/// Runs a script that stores a collection into itself on a worker thread: a
/// script that never returns fails the test instead of hanging the run.
fn self_reference_outcome(label: &str, program: Vec<Instr>) -> (Outcome, String) {
    let owned_label = label.to_string();
    run_on_thread(label, SMALL_STACK, SELF_REFERENCE_LIMIT, move || {
        let trace = assert_matches_reference(&owned_label, &program);
        (outcome(&trace), trace.result)
    })
}

#[test]
fn array_appended_to_itself_and_dropped_stays_counted() {
    use OpCode::*;

    let program = ops(&[NEWARRAY0, DUP, DUP, APPEND, DROP]);
    let (outcome, result) = self_reference_outcome("NEWARRAY0 DUP DUP APPEND DROP", program);
    assert_eq!(outcome, Outcome::Halt(1));
    assert_eq!(result, "");
}

#[test]
fn array_appended_to_itself_without_a_stack_reference_is_not_counted() {
    use OpCode::*;

    let program = ops(&[NEWARRAY0, DUP, APPEND]);
    let (outcome, result) = self_reference_outcome("NEWARRAY0 DUP APPEND", program);
    assert_eq!(outcome, Outcome::Halt(0));
    assert_eq!(result, "");
}

#[test]
fn array_stored_into_its_own_slot() {
    use OpCode::*;

    let program = vec![
        Int(1),
        Op(NEWARRAY),
        Op(DUP),
        Op(DUP),
        Int(0),
        Op(ROT),
        Op(SETITEM),
    ];
    let (outcome, result) = self_reference_outcome("array SETITEM of itself", program);
    assert_eq!(outcome, Outcome::Halt(2));
    assert_eq!(result, "A0x2[ @0 ] ");
}

#[test]
fn map_stored_as_its_own_value() {
    use OpCode::*;

    let program = vec![Op(NEWMAP), Op(DUP), Op(DUP), Int(0), Op(ROT), Op(SETITEM)];
    let (outcome, result) = self_reference_outcome("map SETITEM of itself", program);
    assert_eq!(outcome, Outcome::Halt(3));
    assert_eq!(result, "M0x2[ 0 @0 ] ");
}

#[test]
fn two_arrays_appended_to_each_other() {
    use OpCode::*;

    let program = ops(&[
        NEWARRAY0, NEWARRAY0, OVER, OVER, APPEND, SWAP, OVER, OVER, APPEND,
    ]);
    let (outcome, result) = self_reference_outcome("two arrays, each in the other", program);
    assert_eq!(outcome, Outcome::Halt(4));
    assert_eq!(result, "A0x2[ A1x2[ @0 ] ] @1 ");
}

#[test]
fn struct_appended_to_itself_holds_a_clone() {
    use OpCode::*;

    let program = ops(&[NEWSTRUCT0, DUP, DUP, APPEND]);
    let (outcome, result) = self_reference_outcome("NEWSTRUCT0 DUP DUP APPEND", program);
    assert_eq!(outcome, Outcome::Halt(2));
    assert_eq!(result, "S0x1[ S1x1[ ] ] ");

    let program = ops(&[NEWSTRUCT0, DUP, DUP, APPEND, DROP]);
    let (outcome, _) = self_reference_outcome("NEWSTRUCT0 DUP DUP APPEND DROP", program);
    assert_eq!(outcome, Outcome::Halt(0));
}

/// The collection methods and the counter return when a collection is its
/// own sub-item.
#[test]
fn collections_hold_themselves_through_the_api() {
    run_on_thread(
        "collections holding themselves",
        SMALL_STACK,
        SELF_REFERENCE_LIMIT,
        || {
            let array = Array::new(vec![StackItem::Null]);
            let array_item = StackItem::Array(array.clone());
            array.set(0, array_item.clone()).expect("array set");
            array.push(array_item.clone()).expect("array push");

            let structure = Struct::new(vec![StackItem::Null]);
            let struct_item = StackItem::Struct(structure.clone());
            structure.set(0, struct_item.clone()).expect("struct set");
            structure.push(struct_item.clone()).expect("struct push");

            let map = Map::new(VmOrderedDictionary::new());
            let map_item = StackItem::Map(map.clone());
            map.set(StackItem::from_int(1), map_item.clone())
                .expect("map set");

            // item + its sub-items, each sub-item being the item again.
            for (item, references, sub_items) in
                [(&array_item, 3, 2), (&struct_item, 3, 2), (&map_item, 2, 2)]
            {
                let counter = ReferenceCounter::new();
                counter.add_stack_reference(item, 1);
                assert_eq!(counter.count(), 1 + sub_items);
                counter.remove_stack_reference(item);
                assert_eq!(counter.count(), sub_items);
                assert_eq!(counter.signed_count(), sub_items as isize);
                let held = match item {
                    StackItem::Array(array) => array.stack_references(),
                    StackItem::Struct(structure) => structure.stack_references(),
                    StackItem::Map(map) => map.stack_references(),
                    _ => unreachable!("only collections are tested"),
                };
                assert_eq!(held, references - 1);
            }
        },
    );
}

// ---------------------------------------------------------------------------
// Nothing is collected
// ---------------------------------------------------------------------------

#[test]
fn abandoned_cycles_stay_counted_until_the_limit() {
    // Every round leaves one more reference behind and peaks three above
    // where it started.
    let trace = assert_matches_reference_on_small_stack("2046 cycles", abandoned_cycles(2046));
    assert_eq!(outcome(&trace), Outcome::Halt(2046));
    assert_eq!(trace.result, "", "nothing is left on the stack");

    let trace = assert_matches_reference_on_small_stack("2047 cycles", abandoned_cycles(2047));
    assert_eq!(
        outcome(&trace),
        Outcome::LimitFault {
            index: 5 * 2046 + 2,
            count: 2049
        }
    );
}

// ---------------------------------------------------------------------------
// The check after the instruction
// ---------------------------------------------------------------------------

struct Finished {
    state: VmState,
    count: usize,
    fault: Option<String>,
    result: Vec<StackItem>,
}

/// Runs `script` to its end one instruction at a time, so that the error of
/// a faulting instruction can be reported.
fn run_to_end(script: Vec<u8>, prepare: impl FnOnce(&mut ExecutionEngine)) -> Finished {
    let mut engine = ExecutionEngine::new(None);
    engine.set_limits(ExecutionEngineLimits::DEFAULT);
    prepare(&mut engine);
    engine
        .load_script(Script::new_relaxed(script), -1, 0)
        .expect("load test script");
    let mut fault = None;
    while engine.state() != VmState::Halt && engine.state() != VmState::Fault {
        if let Err(error) = engine.execute_next() {
            fault = Some(error.to_string());
            engine.fault(error);
        }
    }
    Finished {
        state: engine.state(),
        count: engine.reference_counter().count(),
        fault,
        result: engine.result_stack().iter().cloned().collect(),
    }
}

/// Stands in for an instruction that has pushed a value before it raises a
/// script-catchable exception through `ExecuteThrow`, the way the v3.11.2
/// PICKITEM/SETITEM/THROW handlers do. No instruction of Neo.VM itself pushes
/// more than one value before raising, so the exception that lands in the
/// catch block never brings the count above where it started.
fn push_then_raise(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.push(StackItem::from_int(7))?;
    // The unwind's reference delta feeds the pricing stats, which this test
    // does not look at.
    engine.execute_throw_counted(Some(StackItem::from_byte_string(
        b"raised by the test handler".to_vec(),
    )))?;
    Ok(())
}

/// `PUSH1×pushes TRY { NOP } CATCH { DROP } RET`.
fn guarded_nop(pushes: usize) -> Vec<u8> {
    let mut script = vec![OpCode::PUSH1.byte(); pushes];
    script.extend([
        OpCode::TRY.byte(),
        6, // catch block
        0, // no finally block
        OpCode::NOP.byte(),
        OpCode::ENDTRY.byte(),
        5,
        OpCode::DROP.byte(), // catch: the exception
        OpCode::ENDTRY.byte(),
        2,
        OpCode::RET.byte(),
    ]);
    script
}

#[test]
fn limit_is_checked_after_a_caught_engine_exception() {
    let raise_on_nop = |engine: &mut ExecutionEngine| {
        engine
            .jump_table_mut()
            .register(OpCode::NOP, push_then_raise);
    };

    // 2046 + the pushed value + the exception = 2048.
    let run = run_to_end(guarded_nop(2046), raise_on_nop);
    assert_eq!(run.state, VmState::Halt, "{:?}", run.fault);
    assert_eq!(run.count, 2047);
    assert_eq!(run.result.len(), 2047);

    // 2047 + the pushed value + the exception = 2049, which the catch block
    // would bring back to 2048 with its DROP.
    let run = run_to_end(guarded_nop(2047), raise_on_nop);
    assert_eq!(run.state, VmState::Fault);
    let fault = run.fault.expect("the limit check reports an error");
    assert!(fault.contains("MaxStackSize exceed: 2049/2048"), "{fault}");
}

#[test]
fn caught_engine_exception_is_pushed_and_counted() {
    // TRY { NEWARRAY0 PUSH0 PICKITEM } CATCH { } RET
    let script = vec![
        OpCode::TRY.byte(),
        8,
        0,
        OpCode::NEWARRAY0.byte(),
        OpCode::PUSH0.byte(),
        OpCode::PICKITEM.byte(),
        OpCode::ENDTRY.byte(),
        4,
        OpCode::ENDTRY.byte(),
        2,
        OpCode::RET.byte(),
    ];
    let run = run_to_end(script, |_| {});
    assert_eq!(run.state, VmState::Halt, "{:?}", run.fault);
    assert_eq!(run.result.len(), 1, "the exception is the result");
    assert_eq!(run.count, 1);
}

fn ret_that_pushes(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.push(StackItem::from_int(1))
}

/// The RET that ends a script without one is an instruction like any other:
/// it is dispatched through the jump table and followed by the limit check.
#[test]
fn implicit_ret_runs_as_an_instruction() {
    let script = vec![OpCode::PUSH1.byte(); 2048];
    let run = run_to_end(script.clone(), |_| {});
    assert_eq!(run.state, VmState::Halt, "{:?}", run.fault);
    assert_eq!(run.count, 2048);

    let run = run_to_end(script, |engine| {
        engine
            .jump_table_mut()
            .register(OpCode::RET, ret_that_pushes);
    });
    assert_eq!(run.state, VmState::Fault);
    let fault = run.fault.expect("the limit check reports an error");
    assert!(fault.contains("MaxStackSize exceed: 2049/2048"), "{fault}");
}

#[test]
fn collection_size_and_item_count_follow_the_configured_limit() {
    use OpCode::*;

    let with_limit = |max_stack_size: u32, size: usize| {
        run_to_end(assemble(&[Int(size), Op(NEWARRAY)]), move |engine| {
            let mut limits = ExecutionEngineLimits::DEFAULT;
            limits.max_stack_size = max_stack_size;
            engine.set_limits(limits);
        })
    };

    let run = with_limit(4096, 3000);
    assert_eq!(run.state, VmState::Halt, "{:?}", run.fault);
    assert_eq!(run.count, 3001);

    let run = with_limit(4096, 4097);
    assert_eq!(run.state, VmState::Fault);
    let fault = run.fault.expect("NEWARRAY reports an error");
    assert!(
        !is_limit_fault(&fault),
        "NEWARRAY rejects the size: {fault}"
    );

    let run = with_limit(100, 99);
    assert_eq!(run.state, VmState::Halt, "{:?}", run.fault);
    assert_eq!(run.count, 100);

    // The size is allowed; the array and its hundred items are not.
    let run = with_limit(100, 100);
    assert_eq!(run.state, VmState::Fault);
    let fault = run.fault.expect("the limit check reports an error");
    assert!(fault.contains("MaxStackSize exceed: 101/100"), "{fault}");
}
