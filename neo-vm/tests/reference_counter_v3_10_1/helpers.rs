#![allow(dead_code, unused_imports)]

use neo_vm::stack_item::{Array, Map, Struct};
use neo_vm::{
    ExecutionEngine, ExecutionEngineLimits, Instruction, OpCode, ReferenceCounter, Script,
    StackItem, VmOrderedDictionary, VmResult, VmState,
};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::ref_model::*;

pub(super) const MAX_STACK_SIZE: usize = 2048;
pub(super) const SMALL_STACK: usize = 1024 * 1024;
pub(super) const LARGE_STACK: usize = 64 * 1024 * 1024;
pub(super) const RUN_LIMIT: Duration = Duration::from_secs(120);
/// How long a script that stores a collection into itself may take.
pub(super) const SELF_REFERENCE_LIMIT: Duration = Duration::from_secs(20);

/// Runs `body` on a thread with `stack_size` bytes of stack. A worker that has
/// not returned within `limit` fails the test and is left behind, not joined.
pub(super) fn run_on_thread<T: Send + 'static>(
    label: &str,
    stack_size: usize,
    limit: Duration,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (sender, receiver) = mpsc::channel();
    let worker = thread::Builder::new()
        .stack_size(stack_size)
        .spawn(move || {
            let _ = sender.send(body());
        })
        .expect("spawn worker thread");
    match receiver.recv_timeout(limit) {
        Ok(value) => {
            worker.join().expect("worker thread exits");
            value
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{label}: did not return within {limit:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => match worker.join() {
            Err(payload) => std::panic::resume_unwind(payload),
            Ok(()) => panic!("{label}: worker ended without a result"),
        },
    }
}

pub(super) fn on_small_stack<T: Send + 'static>(
    label: &str,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    run_on_thread(label, SMALL_STACK, RUN_LIMIT, body)
}

pub(super) fn on_large_stack<T: Send + 'static>(
    label: &str,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    run_on_thread(label, LARGE_STACK, RUN_LIMIT, body)
}

// ---------------------------------------------------------------------------
// Script assembly
// ---------------------------------------------------------------------------

/// One VM instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Instr {
    /// An opcode without operand.
    Op(OpCode),
    /// A small non-negative integer: PUSH0..PUSH16 or PUSHINT32.
    Int(usize),
    /// `INITSLOT locals, arguments`.
    InitSlot(u8, u8),
    /// `INITSSLOT count`.
    InitSSlot(u8),
}

pub(super) use Instr::{InitSSlot, InitSlot, Int, Op};

pub(super) fn assemble(program: &[Instr]) -> Vec<u8> {
    let mut script = Vec::new();
    for instr in program {
        match *instr {
            Op(opcode) => script.push(opcode.byte()),
            Int(value) if value <= 16 => script.push(OpCode::PUSH0.byte() + value as u8),
            Int(value) => {
                script.push(OpCode::PUSHINT32.byte());
                script.extend(i32::try_from(value).expect("small operand").to_le_bytes());
            }
            InitSlot(locals, arguments) => {
                script.extend([OpCode::INITSLOT.byte(), locals, arguments]);
            }
            InitSSlot(count) => script.extend([OpCode::INITSSLOT.byte(), count]),
        }
    }
    script
}

pub(super) fn instr_name(instr: Instr) -> String {
    match instr {
        Op(opcode) => format!("{opcode:?}"),
        Int(value) => format!("PUSH({value})"),
        InitSlot(locals, arguments) => format!("INITSLOT({locals},{arguments})"),
        InitSSlot(count) => format!("INITSSLOT({count})"),
    }
}

/// The instructions up to and including `index`, the last sixty at most.
pub(super) fn listing(program: &[Instr], index: usize) -> String {
    let end = (index + 1).min(program.len());
    let start = end.saturating_sub(60);
    let names: Vec<String> = program[start..end].iter().map(|i| instr_name(*i)).collect();
    format!("#{start}..#{}: {}", end.saturating_sub(1), names.join(" "))
}

pub(super) fn ops(opcodes: &[OpCode]) -> Vec<Instr> {
    opcodes.iter().map(|opcode| Op(*opcode)).collect()
}

pub(super) fn repeat(prefix: &[Instr], round: &[Instr], rounds: usize) -> Vec<Instr> {
    let mut program = prefix.to_vec();
    for _ in 0..rounds {
        program.extend_from_slice(round);
    }
    program
}

pub(super) fn concat(parts: &[&[Instr]]) -> Vec<Instr> {
    parts.iter().flat_map(|part| part.iter().copied()).collect()
}

/// `NEWARRAY0 DUP (NEWARRAY0 TUCK APPEND)×k`: A0 ⊃ A1 ⊃ … ⊃ Ak with A0 and Ak
/// on the stack. Every array but A0 and Ak is held by its parent only.
pub(super) fn append_chain(k: usize) -> Vec<Instr> {
    use OpCode::*;
    repeat(&ops(&[NEWARRAY0, DUP]), &ops(&[NEWARRAY0, TUCK, APPEND]), k)
}

/// `PUSH1 NEWARRAY DUP (PUSH1 NEWARRAY TUCK PUSH0 SWAP SETITEM)×k`: every
/// round stores a new one-slot array into slot 0 of the previous one.
pub(super) fn setitem_array_chain(k: usize) -> Vec<Instr> {
    use OpCode::*;
    repeat(
        &[Int(1), Op(NEWARRAY), Op(DUP)],
        &[
            Int(1),
            Op(NEWARRAY),
            Op(TUCK),
            Int(0),
            Op(SWAP),
            Op(SETITEM),
        ],
        k,
    )
}

/// `NEWMAP DUP (NEWMAP TUCK PUSH0 SWAP SETITEM)×k`: every round stores a new
/// map under key 0 of the previous one.
pub(super) fn setitem_map_chain(k: usize) -> Vec<Instr> {
    use OpCode::*;
    repeat(
        &ops(&[NEWMAP, DUP]),
        &[Op(NEWMAP), Op(TUCK), Int(0), Op(SWAP), Op(SETITEM)],
        k,
    )
}

/// `NEWSTRUCT0 (NEWSTRUCT0 TUCK SWAP APPEND)×k`: a struct nested k deep, built
/// inside out because APPEND clones a struct value.
pub(super) fn struct_chain(k: usize) -> Vec<Instr> {
    use OpCode::*;
    repeat(
        &ops(&[NEWSTRUCT0]),
        &ops(&[NEWSTRUCT0, TUCK, SWAP, APPEND]),
        k,
    )
}

/// An array of `n` items appended to an array that only its parent holds:
/// `NEWARRAY0 PUSH1 PACK` packs A into P, `DUP PUSH0 PICKITEM` fetches A.
pub(super) fn append_into_nested(n: usize) -> Vec<Instr> {
    use OpCode::*;
    let mut program = ops(&[NEWARRAY0, PUSH1, PACK, DUP, PUSH0, PICKITEM]);
    program.extend([Int(n), Op(NEWARRAY), Op(APPEND)]);
    program
}

/// `PUSH300 NEWARRAY PUSH1 PACK DUP <release>`: a 300-item array packed into
/// P and then taken out of it again.
pub(super) fn packed_child_release(release: &[Instr]) -> Vec<Instr> {
    use OpCode::*;
    let mut program = vec![Int(300), Op(NEWARRAY), Int(1), Op(PACK), Op(DUP)];
    program.extend_from_slice(release);
    program
}

/// `(NEWARRAY0 DUP DUP APPEND DROP)×rounds`: every round leaves behind one
/// array that holds itself and that nothing else refers to.
pub(super) fn abandoned_cycles(rounds: usize) -> Vec<Instr> {
    use OpCode::*;
    repeat(&[], &ops(&[NEWARRAY0, DUP, DUP, APPEND, DROP]), rounds)
}

// ---------------------------------------------------------------------------
// Fingerprints: a value graph written out without recursion
// ---------------------------------------------------------------------------

/// What a fingerprint needs to know about one item.
pub(super) enum Shape<I> {
    Null,
    Integer(String),
    Other(String),
    Compound {
        kind: char,
        identity: (u8, usize),
        stack_references: isize,
        children: Vec<I>,
    },
}

/// Writes out `roots` and everything reachable from them: values, the order
/// of sub-items, which compounds are the same object, and the stack
/// reference count of every compound. Compounds are numbered in the order
/// they are first met, so two graphs of the same shape give the same text.
pub(super) fn fingerprint<I: Clone>(roots: &[I], shape: impl Fn(&I) -> Shape<I>) -> String {
    enum Work<I> {
        Item(I),
        Close,
    }

    let mut text = String::new();
    let mut numbers: HashMap<(u8, usize), usize> = HashMap::new();
    let mut work: Vec<Work<I>> = roots.iter().rev().cloned().map(Work::Item).collect();
    while let Some(next) = work.pop() {
        let item = match next {
            Work::Close => {
                text.push_str("] ");
                continue;
            }
            Work::Item(item) => item,
        };
        match shape(&item) {
            Shape::Null => text.push_str("null "),
            Shape::Integer(value) => {
                let _ = write!(text, "{value} ");
            }
            Shape::Other(description) => {
                let _ = write!(text, "<{description}> ");
            }
            Shape::Compound {
                kind,
                identity,
                stack_references,
                children,
            } => {
                if let Some(number) = numbers.get(&identity) {
                    let _ = write!(text, "@{number} ");
                    continue;
                }
                let number = numbers.len();
                numbers.insert(identity, number);
                let _ = write!(text, "{kind}{number}x{stack_references}[ ");
                work.push(Work::Close);
                work.extend(children.into_iter().rev().map(Work::Item));
            }
        }
    }
    text
}

pub(super) fn model_fingerprint(model: &RefModel) -> String {
    fingerprint(&model.stack, |item| match *item {
        RItem::Null => Shape::Null,
        RItem::Int(value) => Shape::Integer(value.to_string()),
        RItem::Compound(id) => {
            let compound = &model.heap[id];
            Shape::Compound {
                kind: match compound.kind {
                    Kind::Array => 'A',
                    Kind::Struct => 'S',
                    Kind::Map => 'M',
                },
                identity: (0, id),
                stack_references: compound.stack_references,
                children: compound.items.clone(),
            }
        }
    })
}

pub(super) fn engine_fingerprint(roots: &[StackItem]) -> String {
    fingerprint(roots, |item| match item {
        StackItem::Null => Shape::Null,
        StackItem::Integer(_) => Shape::Integer(item.as_int().map_or_else(
            |error| format!("integer error {error}"),
            |value| value.to_string(),
        )),
        StackItem::Array(array) => Shape::Compound {
            kind: 'A',
            identity: (0, array.id()),
            stack_references: array.stack_references(),
            children: array.items(),
        },
        StackItem::Struct(structure) => Shape::Compound {
            kind: 'S',
            identity: (1, structure.id()),
            stack_references: structure.stack_references(),
            children: structure.items(),
        },
        StackItem::Map(map) => Shape::Compound {
            kind: 'M',
            identity: (2, map.id()),
            stack_references: map.stack_references(),
            children: map.iter().flat_map(|(key, value)| [key, value]).collect(),
        },
        StackItem::Boolean(value) => Shape::Other(format!("boolean {value}")),
        StackItem::ByteString(bytes) => Shape::Other(format!("bytes {}", bytes.len())),
        _ => Shape::Other("other".to_string()),
    })
}

// ---------------------------------------------------------------------------
// Running a script on the model and on the engine
// ---------------------------------------------------------------------------

/// What one run looked like, instruction by instruction.
#[derive(Debug, Default)]
pub(super) struct Trace {
    /// The count after every instruction that ran, the faulting one included.
    pub(super) counts: Vec<usize>,
    /// The evaluation stack after every instruction that succeeded, when
    /// asked for.
    pub(super) stacks: Vec<String>,
    /// `(index, is the limit check, message)` of the instruction that faulted.
    pub(super) fault: Option<(usize, bool, String)>,
    /// Count and result stack once the script has ended with the implicit RET.
    pub(super) final_count: usize,
    pub(super) result: String,
    pub(super) halted: bool,
}

pub(super) fn reference_trace(program: &[Instr], with_stacks: bool) -> Trace {
    let mut model = RefModel::default();
    let mut trace = Trace::default();
    for (index, instr) in program.iter().enumerate() {
        let outcome = model.step(*instr);
        trace.counts.push(model.count);
        match outcome {
            Ok(()) => {
                if with_stacks {
                    trace.stacks.push(model_fingerprint(&model));
                }
            }
            Err(ModelFault::Instruction(message)) => {
                trace.fault = Some((index, false, message));
                return trace;
            }
            Err(ModelFault::Limit(message)) => {
                trace.fault = Some((index, true, message));
                return trace;
            }
        }
    }
    if let Err(fault) = model.implicit_ret() {
        panic!("the implicit RET cannot raise the count: {fault:?}");
    }
    trace.final_count = model.count;
    trace.result = model_fingerprint(&model);
    trace.halted = true;
    trace
}

pub(super) fn engine_for(script: &[u8]) -> ExecutionEngine {
    let mut engine = ExecutionEngine::new(None);
    engine.set_limits(ExecutionEngineLimits::DEFAULT);
    engine
        .load_script(Script::new_relaxed(script.to_vec()), -1, 0)
        .expect("load test script");
    engine
}

pub(super) fn is_limit_fault(message: &str) -> bool {
    message.contains("MaxStackSize exceed")
}

/// Steps the engine through `program` one instruction at a time and then lets
/// it finish. The engine is returned so the caller decides where the values
/// it still holds are dropped.
pub(super) fn engine_trace(program: &[Instr], with_stacks: bool) -> (Trace, ExecutionEngine) {
    let mut engine = engine_for(&assemble(program));
    let mut trace = Trace::default();
    for index in 0..program.len() {
        let outcome = engine.execute_next();
        let signed = engine.reference_counter().signed_count();
        assert!(
            signed >= 0,
            "the count went below zero ({signed}) at {}",
            listing(program, index)
        );
        trace.counts.push(engine.reference_counter().count());
        match outcome {
            Ok(()) if engine.state() == VmState::Fault => {
                let message = "the engine faulted without returning an error".to_string();
                trace.fault = Some((index, false, message));
                return (trace, engine);
            }
            Ok(()) => {
                if with_stacks {
                    let stack: Vec<StackItem> = engine
                        .current_context()
                        .map(|context| context.evaluation_stack().iter().cloned().collect())
                        .unwrap_or_default();
                    trace.stacks.push(engine_fingerprint(&stack));
                }
            }
            Err(error) => {
                let message = error.to_string();
                trace.fault = Some((index, is_limit_fault(&message), message));
                engine.fault(error);
                return (trace, engine);
            }
        }
    }
    let state = engine.execute();
    trace.halted = state == VmState::Halt;
    trace.final_count = engine.reference_counter().count();
    let result: Vec<StackItem> = engine.result_stack().iter().cloned().collect();
    trace.result = engine_fingerprint(&result);
    (trace, engine)
}

/// The engine did, instruction by instruction, what the reference does.
pub(super) fn assert_same_trace(label: &str, program: &[Instr], reference: &Trace, engine: &Trace) {
    let reference_fault = reference.fault.as_ref().map(|fault| fault.0);
    let engine_fault = engine.fault.as_ref().map(|fault| fault.0);
    let compared = reference.counts.len().min(engine.counts.len());
    for index in 0..compared {
        let faulted = reference_fault == Some(index) || engine_fault == Some(index);
        if faulted {
            break;
        }
        assert_eq!(
            engine.counts[index],
            reference.counts[index],
            "{label}: count after instruction #{index}; {}",
            listing(program, index)
        );
        if let (Some(expected), Some(actual)) =
            (reference.stacks.get(index), engine.stacks.get(index))
        {
            assert_eq!(
                actual,
                expected,
                "{label}: evaluation stack after instruction #{index}; {}",
                listing(program, index)
            );
        }
    }
    assert_eq!(
        engine_fault,
        reference_fault,
        "{label}: faulting instruction; engine {:?}, reference {:?}; {}",
        engine.fault,
        reference.fault,
        listing(program, engine_fault.or(reference_fault).unwrap_or(0))
    );
    match (&reference.fault, &engine.fault) {
        (Some((index, reference_limit, reference_message)), Some((_, engine_limit, message))) => {
            assert_eq!(
                engine_limit, reference_limit,
                "{label}: kind of fault at #{index}: engine {message:?}, reference {reference_message:?}"
            );
            if *reference_limit {
                // Both ran the instruction to its end, so the counts compare.
                assert!(
                    message.contains(reference_message.as_str()),
                    "{label}: engine {message:?}, reference {reference_message:?}"
                );
                assert_eq!(engine.counts[*index], reference.counts[*index], "{label}");
            }
            assert!(!engine.halted, "{label}: the engine halted after a fault");
        }
        _ => {
            assert!(engine.halted, "{label}: the engine did not halt");
            assert_eq!(
                engine.final_count, reference.final_count,
                "{label}: final count"
            );
            assert_eq!(engine.result, reference.result, "{label}: result stack");
        }
    }
}

/// Runs `program` on both and compares them. For use on a large stack.
pub(super) fn assert_matches_reference(label: &str, program: &[Instr]) -> Trace {
    let with_stacks = program.len() <= 1500;
    let reference = reference_trace(program, with_stacks);
    let (engine, _engine) = engine_trace(program, with_stacks);
    assert_same_trace(label, program, &reference, &engine);
    engine
}

/// The reference trace comes from a large stack; the engine runs, and drops
/// what it built, on a 1 MiB stack.
pub(super) fn assert_matches_reference_on_small_stack(label: &str, program: Vec<Instr>) -> Trace {
    let model_program = program.clone();
    let reference = on_large_stack(label, move || reference_trace(&model_program, false));
    let owned_label = label.to_string();
    on_small_stack(label, move || {
        let (engine, vm) = engine_trace(&program, false);
        assert_same_trace(&owned_label, &program, &reference, &engine);
        drop(vm);
        engine
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Halted with this final count.
    Halt(usize),
    /// Faulted at this instruction with this count.
    LimitFault {
        index: usize,
        count: usize,
    },
    OtherFault {
        index: usize,
    },
}

pub(super) fn outcome(trace: &Trace) -> Outcome {
    match &trace.fault {
        None => {
            assert!(trace.halted, "neither halted nor faulted");
            Outcome::Halt(trace.final_count)
        }
        Some((index, true, _)) => Outcome::LimitFault {
            index: *index,
            count: trace.counts[*index],
        },
        Some((index, false, _)) => Outcome::OtherFault { index: *index },
    }
}

/// The engine and the reference agree on `program`; returns what happened.
/// The engine runs on a 1 MiB stack.
pub(super) fn chain_outcome(label: &str, program: Vec<Instr>) -> Outcome {
    outcome(&assert_matches_reference_on_small_stack(label, program))
}

/// The engine and the reference agree on `program`; returns the count after
/// every instruction and what happened.
pub(super) fn counts_and_outcome(label: &str, program: Vec<Instr>) -> (Vec<usize>, Outcome) {
    let owned_label = label.to_string();
    on_large_stack(label, move || {
        let trace = assert_matches_reference(&owned_label, &program);
        let outcome = outcome(&trace);
        (trace.counts, outcome)
    })
}
