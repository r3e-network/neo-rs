#![allow(dead_code, unused_imports)]
//! Integration tests for NeoVM hardfork-gated interpreter semantics.

use neo_vm::{
    ExecutionEngine, ExecutionEngineLimits, InterpreterSemantics, OpCode, Script, StackValue,
    SyscallProvider, VmState, interpret_with_stack_and_syscalls,
};

struct SemanticsHost(InterpreterSemantics);

impl SyscallProvider for SemanticsHost {
    fn semantics(&self) -> InterpreterSemantics {
        self.0
    }

    fn syscall(
        &mut self,
        api: u32,
        _ip: usize,
        _stack: &mut Vec<StackValue>,
    ) -> Result<(), String> {
        Err(format!("unexpected syscall 0x{api:08x}"))
    }
}

fn semantics(pre_gorgon: bool) -> InterpreterSemantics {
    InterpreterSemantics {
        zero_shift_converts_to_integer: !pre_gorgon,
        pre_gorgon_collection_semantics: pre_gorgon,
        ..InterpreterSemantics::DEFAULT
    }
}

fn limits(pre_gorgon: bool) -> ExecutionEngineLimits {
    ExecutionEngineLimits {
        zero_shift_converts_to_integer: !pre_gorgon,
        pre_gorgon_collection_semantics: pre_gorgon,
        ..ExecutionEngineLimits::DEFAULT
    }
}

fn run_fast(script: &[u8], pre_gorgon: bool) -> (VmState, Vec<StackValue>) {
    let mut host = SemanticsHost(semantics(pre_gorgon));
    match interpret_with_stack_and_syscalls(script, Vec::new(), &mut host) {
        Ok(result) if result.state == VmState::Halt => (result.state, result.stack),
        Ok(_) => (VmState::Fault, Vec::new()),
        Err(_) => (VmState::Fault, Vec::new()),
    }
}

fn run_canonical(script: &[u8], pre_gorgon: bool) -> (VmState, Vec<StackValue>) {
    let mut engine = ExecutionEngine::new(None);
    engine.set_limits(limits(pre_gorgon));
    engine
        .load_script(Script::new_relaxed(script.to_vec()), -1, 0)
        .expect("load differential script");
    let state = engine.execute();
    let stack = if state == VmState::Halt {
        engine
            .result_stack()
            .iter()
            .cloned()
            .map(StackValue::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("canonical result converts to ABI values")
    } else {
        Vec::new()
    };
    (state, stack)
}

fn assert_engines_match(script: &[u8], pre_gorgon: bool) -> (VmState, Vec<StackValue>) {
    let fast = run_fast(script, pre_gorgon);
    let canonical = run_canonical(script, pre_gorgon);
    assert_eq!(
        fast, canonical,
        "pre_gorgon={pre_gorgon}, script={script:02x?}"
    );
    fast
}

fn push_i32(value: i32) -> Vec<u8> {
    let mut script = vec![OpCode::PUSHINT32.byte()];
    script.extend(value.to_le_bytes());
    script
}

#[path = "interpreter_hardfork_semantics/part_1.rs"]
mod part_1;
#[path = "interpreter_hardfork_semantics/part_2.rs"]
mod part_2;
