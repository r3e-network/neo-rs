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
// Differential: fixed scripts
// ---------------------------------------------------------------------------

/// A 600-item struct held `copies` times by another struct, which APPEND then
/// has to clone: `copies + 600 × copies` sub-items against a budget of 2047.
fn struct_clone_budget(copies: usize) -> Vec<Instr> {
    use OpCode::*;
    let mut program = vec![Int(600), Op(NEWSTRUCT)];
    program.extend(std::iter::repeat_n(Op(DUP), copies - 1));
    program.extend([Int(copies), Op(PACKSTRUCT)]);
    program.extend(ops(&[NEWARRAY0, TUCK, SWAP, APPEND]));
    program
}

fn fixed_scripts() -> Vec<(&'static str, Vec<Instr>)> {
    use OpCode::*;
    vec![
        ("APPEND chain of 150", append_chain(150)),
        ("array SETITEM chain of 100", setitem_array_chain(100)),
        ("map SETITEM chain of 100", setitem_map_chain(100)),
        ("struct nested once", struct_chain(1)),
        ("struct nested 5 deep", struct_chain(5)),
        ("struct nested 30 deep", struct_chain(30)),
        ("100 items appended below a parent", append_into_nested(100)),
        (
            "REMOVE of a packed child",
            packed_child_release(&[Int(0), Op(REMOVE), Op(DROP)]),
        ),
        (
            "CLEARITEMS of a packed child",
            packed_child_release(&[Op(CLEARITEMS), Op(DROP)]),
        ),
        (
            "POPITEM of a packed child",
            packed_child_release(&[Op(POPITEM), Op(DROP), Op(DROP)]),
        ),
        ("50 abandoned cycles", abandoned_cycles(50)),
        (
            "array holding itself",
            ops(&[NEWARRAY0, DUP, DUP, APPEND, DUP, DUP, APPEND, DROP]),
        ),
        (
            "two arrays holding each other, dropped",
            ops(&[
                NEWARRAY0, NEWARRAY0, OVER, OVER, APPEND, SWAP, OVER, OVER, APPEND, DROP, DROP,
            ]),
        ),
        (
            "map packed, then keys, values and UNPACK",
            vec![
                Int(7),
                Int(1),
                Op(NEWARRAY0),
                Int(2),
                Int(2),
                Op(PACKMAP),
                Op(DUP),
                Op(KEYS),
                Op(OVER),
                Op(VALUES),
                Op(ROT),
                Op(UNPACK),
            ],
        ),
        (
            "map packed with a repeated key",
            vec![Int(7), Int(1), Op(NEWARRAY0), Int(1), Int(2), Op(PACKMAP)],
        ),
        (
            "array reversed, read and measured",
            vec![
                Int(1),
                Int(2),
                Int(3),
                Int(3),
                Op(PACK),
                Op(DUP),
                Op(REVERSEITEMS),
                Op(DUP),
                Int(0),
                Op(PICKITEM),
                Op(OVER),
                Op(SIZE),
            ],
        ),
        (
            "VALUES clones the structs it copies",
            vec![
                Op(NEWSTRUCT0),
                Op(DUP),
                Int(5),
                Op(APPEND),
                Int(1),
                Op(PACK),
                Op(DUP),
                Op(VALUES),
            ],
        ),
        (
            "array of collections unpacked",
            vec![
                Int(2),
                Op(NEWARRAY),
                Op(NEWARRAY0),
                Op(NEWMAP),
                Int(3),
                Op(PACK),
                Op(DUP),
                Op(UNPACK),
            ],
        ),
        (
            "struct packed from the stack",
            vec![
                Op(NEWSTRUCT0),
                Op(DUP),
                Int(2),
                Op(PACKSTRUCT),
                Op(DUP),
                Int(0),
                Op(PICKITEM),
                Int(9),
                Op(APPEND),
            ],
        ),
        (
            "static fields",
            vec![
                InitSSlot(2),
                Op(NEWARRAY0),
                Op(DUP),
                Op(STSFLD0),
                Op(DUP),
                Op(LDSFLD0),
                Op(APPEND),
                Op(LDSFLD0),
                Op(STSFLD1),
                Op(DROP),
                Op(PUSHNULL),
                Op(STSFLD0),
            ],
        ),
        (
            "arguments and locals",
            vec![
                Int(4),
                Op(NEWARRAY0),
                InitSlot(2, 2),
                Op(LDARG0),
                Op(LDARG1),
                Op(APPEND),
                Op(LDARG0),
                Op(STLOC0),
                Op(PUSHNULL),
                Op(STARG0),
                Op(LDLOC0),
                Op(DUP),
                Op(STLOC1),
                Int(300),
                Op(NEWARRAY),
                Op(APPEND),
            ],
        ),
        (
            "slot of an array that only its parent holds, replaced twice",
            vec![
                Int(1),
                Op(NEWARRAY),
                Int(1),
                Op(PACK),
                Op(DUP),
                Int(0),
                Op(PICKITEM),
                Int(0),
                Int(300),
                Op(NEWARRAY),
                Op(SETITEM),
                Op(DUP),
                Int(0),
                Op(PICKITEM),
                Int(0),
                Op(PUSHNULL),
                Op(SETITEM),
            ],
        ),
        (
            "map value set, replaced and removed",
            vec![
                Op(NEWMAP),
                Op(DUP),
                Int(1),
                Op(NEWARRAY0),
                Op(SETITEM),
                Op(DUP),
                Int(1),
                Int(300),
                Op(NEWARRAY),
                Op(SETITEM),
                Op(DUP),
                Int(1),
                Op(PUSHNULL),
                Op(SETITEM),
                Op(DUP),
                Int(1),
                Op(REMOVE),
                Op(DUP),
                Int(1),
                Op(REMOVE),
            ],
        ),
        (
            "map cleared",
            vec![
                Int(300),
                Op(NEWARRAY),
                Int(1),
                Op(NEWMAP),
                Int(2),
                Int(2),
                Op(PACKMAP),
                Op(DUP),
                Op(CLEARITEMS),
            ],
        ),
        (
            "stack cleared",
            vec![
                Op(NEWARRAY0),
                Op(DUP),
                Op(DUP),
                Op(APPEND),
                Int(3),
                Op(NEWARRAY),
                Op(CLEAR),
            ],
        ),
        (
            "stack shuffled",
            vec![
                Op(NEWARRAY0),
                Op(NEWMAP),
                Int(3),
                Op(ROT),
                Op(TUCK),
                Op(NIP),
                Int(2),
                Op(PICK),
                Op(SWAP),
                Op(OVER),
            ],
        ),
    ]
}

#[test]
fn fixed_scripts_count_like_the_reference() {
    on_large_stack("fixed scripts", || {
        for (label, program) in fixed_scripts() {
            let trace = assert_matches_reference(label, &program);
            assert!(trace.halted, "{label}: {:?}", trace.fault);
        }
    });
}

#[test]
fn faults_happen_where_the_reference_faults() {
    use OpCode::*;

    let other = |index| Outcome::OtherFault { index };
    let scripts: Vec<(&'static str, Vec<Instr>, Outcome)> = vec![
        (
            "PICKITEM past the end of an array",
            vec![Op(NEWARRAY0), Int(0), Op(PICKITEM)],
            other(2),
        ),
        (
            "PICKITEM of a missing key",
            vec![Op(NEWMAP), Int(1), Op(PICKITEM)],
            other(2),
        ),
        (
            "REMOVE past the end of an array",
            vec![Int(1), Op(NEWARRAY), Int(1), Op(REMOVE)],
            other(3),
        ),
        (
            "SETITEM past the end of an array",
            vec![Op(NEWARRAY0), Int(0), Int(1), Op(SETITEM)],
            other(3),
        ),
        (
            "POPITEM of an empty array",
            vec![Op(NEWARRAY0), Op(POPITEM)],
            other(1),
        ),
        (
            "APPEND to a map",
            vec![Op(NEWMAP), Int(1), Op(APPEND)],
            other(2),
        ),
        (
            "PACK of more than the stack holds",
            vec![Int(1), Int(5), Op(PACK)],
            other(2),
        ),
        (
            "NEWARRAY above MaxStackSize",
            vec![Int(2049), Op(NEWARRAY)],
            other(1),
        ),
        (
            "NEWSTRUCT above MaxStackSize",
            vec![Int(2049), Op(NEWSTRUCT)],
            other(1),
        ),
        (
            "NEWARRAY of MaxStackSize items",
            vec![Int(2048), Op(NEWARRAY)],
            Outcome::LimitFault {
                index: 1,
                count: 2049,
            },
        ),
        (
            "NEWARRAY of MaxStackSize - 1 items",
            vec![Int(2047), Op(NEWARRAY)],
            Outcome::Halt(2048),
        ),
        (
            "INITSSLOT twice",
            vec![InitSSlot(1), InitSSlot(1)],
            other(1),
        ),
        ("LDLOC0 without INITSLOT", vec![Op(LDLOC0)], other(0)),
        (
            "struct clone within its budget",
            struct_clone_budget(3),
            Outcome::Halt(1805),
        ),
        (
            "struct clone beyond its budget",
            struct_clone_budget(4),
            other(10),
        ),
    ];

    on_large_stack("faulting scripts", move || {
        for (label, program, expected) in scripts {
            let trace = assert_matches_reference(label, &program);
            assert_eq!(outcome(&trace), expected, "{label}");
        }
    });
}

// ---------------------------------------------------------------------------
// Differential: scripts generated from fixed seeds
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..bound`.
    fn below(&mut self, bound: usize) -> usize {
        ((self.next() >> 33) % bound as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// Writes a script while running it on the reference model, so that every
/// instruction it emits finds the operands it needs. The script ends at the
/// first instruction the model faults on.
struct Generator {
    rng: Rng,
    model: RefModel,
    program: Vec<Instr>,
    stopped: bool,
    /// Allows collections of a few hundred items, which reach the limit.
    heavy: bool,
}

impl Generator {
    fn emit(&mut self, instr: Instr) {
        if self.stopped {
            return;
        }
        self.program.push(instr);
        self.stopped = self.model.step(instr).is_err();
    }

    fn op(&mut self, opcode: OpCode) {
        self.emit(Op(opcode));
    }

    fn int(&mut self, bound: usize) {
        let value = self.rng.below(bound);
        self.emit(Int(value));
    }

    fn depth(&self) -> usize {
        self.model.stack.len()
    }

    /// `(id, kind, length)` of the collection `from_top` items below the top.
    fn compound_at(&self, from_top: usize) -> Option<(usize, Kind, usize)> {
        match self.model.peek(from_top) {
            Ok(RItem::Compound(id)) => Some((id, self.model.heap[id].kind, self.model.len_of(id))),
            _ => None,
        }
    }

    fn array_at(&self, from_top: usize) -> Option<(usize, Kind, usize)> {
        self.compound_at(from_top)
            .filter(|(_, kind, _)| *kind != Kind::Map)
    }

    /// Pushes one value: a new one or one that is on the stack already,
    /// which may be the collection the next instruction works on.
    fn value(&mut self) {
        use OpCode::*;
        match self.rng.below(10) {
            0..=2 => self.int(20),
            3 => self.op(PUSHNULL),
            4 => self.op(NEWARRAY0),
            5 => self.op(NEWSTRUCT0),
            6 => self.op(NEWMAP),
            _ if self.depth() > 0 => {
                let bound = self.depth().min(6);
                self.int(bound);
                self.op(PICK);
            }
            _ => self.int(20),
        }
    }

    fn existing_key(&mut self, id: usize) -> Option<usize> {
        let keys: Vec<usize> = self.model.heap[id]
            .items
            .iter()
            .step_by(2)
            .filter_map(|key| match key {
                RItem::Int(value) => usize::try_from(*value).ok(),
                _ => None,
            })
            .collect();
        if keys.is_empty() {
            return None;
        }
        Some(keys[self.rng.below(keys.len())])
    }

    /// A key that the map has, more often than not.
    fn map_key(&mut self, id: usize) -> usize {
        match self.existing_key(id) {
            Some(key) if self.rng.chance(60) => key,
            _ => self.rng.below(6),
        }
    }

    /// An index or key that `id` has, if it has one.
    fn position_in(&mut self, id: usize, kind: Kind, len: usize) -> Option<usize> {
        match kind {
            Kind::Map => self.existing_key(id),
            Kind::Array | Kind::Struct if len > 0 => Some(self.rng.below(len)),
            Kind::Array | Kind::Struct => None,
        }
    }

    fn prologue(&mut self) {
        if self.rng.chance(50) {
            let count = 1 + self.rng.below(3);
            self.emit(InitSSlot(count as u8));
        }
        if self.rng.chance(60) {
            let arguments = self.rng.below(3);
            let locals = self.rng.below(4);
            if arguments + locals > 0 {
                for _ in 0..arguments {
                    self.value();
                }
                self.emit(InitSlot(locals as u8, arguments as u8));
            }
        }
    }

    fn slot_instruction(&mut self) {
        let slots = [
            (&self.model.static_fields, LOAD_STATIC, STORE_STATIC),
            (&self.model.local_variables, LOAD_LOCAL, STORE_LOCAL),
            (&self.model.arguments, LOAD_ARGUMENT, STORE_ARGUMENT),
        ];
        let usable: Vec<(usize, [OpCode; 3], [OpCode; 3])> = slots
            .into_iter()
            .filter_map(|(slot, load, store)| slot.as_ref().map(|items| (items.len(), load, store)))
            .collect();
        if usable.is_empty() {
            self.value();
            return;
        }
        let (len, load, store) = usable[self.rng.below(usable.len())];
        let index = self.rng.below(len);
        if self.depth() > 0 && self.rng.chance(50) {
            self.op(store[index]);
        } else {
            self.op(load[index]);
        }
    }

    /// An instruction that faults in the reference.
    fn faulting_instruction(&mut self) {
        use OpCode::*;
        let depth = self.depth();
        let program = match self.rng.below(5) {
            0 => vec![Op(NEWARRAY0), Int(0), Op(PICKITEM)],
            1 => vec![Op(NEWARRAY0), Op(POPITEM)],
            2 => vec![Int(1), Op(NEWARRAY), Int(3), Op(REMOVE)],
            3 => vec![Op(NEWMAP), Int(1), Op(PICKITEM)],
            _ => vec![Int(depth + 5), Op(PACK)],
        };
        for instr in program {
            self.emit(instr);
        }
    }

    fn step(&mut self) {
        use OpCode::*;

        let depth = self.depth();
        if depth > 10 && self.rng.chance(40) {
            self.op(DROP);
            return;
        }
        let top = self.compound_at(0);
        let top_array = self.array_at(0);
        match self.rng.below(100) {
            0..=11 => self.value(),
            12..=15 => {
                let bound = if self.heavy && self.rng.chance(60) {
                    900
                } else {
                    4
                };
                self.int(bound);
                let opcode = if self.rng.chance(70) {
                    NEWARRAY
                } else {
                    NEWSTRUCT
                };
                self.op(opcode);
            }
            16..=19 if depth >= 1 => self.op(DUP),
            20..=22 if depth >= 2 => self.op(OVER),
            23..=25 if depth >= 2 => self.op(TUCK),
            26..=28 if depth >= 2 => self.op(SWAP),
            29..=30 if depth >= 3 => self.op(ROT),
            31..=35 if depth >= 1 => self.op(DROP),
            36..=37 if depth >= 2 => self.op(NIP),
            38..=42 => {
                self.int(depth.min(4) + 1);
                let opcode = if self.rng.chance(70) {
                    PACK
                } else {
                    PACKSTRUCT
                };
                self.op(opcode);
            }
            43..=46 => {
                let pairs = 1 + self.rng.below(2);
                for _ in 0..pairs {
                    self.value();
                    self.int(4);
                }
                self.emit(Int(pairs));
                self.op(PACKMAP);
            }
            47..=49 => match top {
                Some((_, _, len)) if len <= 6 => {
                    if self.rng.chance(50) {
                        self.op(DUP);
                    }
                    self.op(UNPACK);
                }
                _ => self.value(),
            },
            50..=54 => match top {
                Some((id, kind, len)) => match self.position_in(id, kind, len) {
                    Some(position) => {
                        if self.rng.chance(70) {
                            self.op(DUP);
                        }
                        self.emit(Int(position));
                        self.op(PICKITEM);
                    }
                    None => self.value(),
                },
                None => self.value(),
            },
            55..=66 => {
                let below_top = self.array_at(1);
                match self.rng.below(4) {
                    // The collection itself.
                    0 if top_array.is_some() => {
                        self.op(DUP);
                        self.op(DUP);
                        self.op(APPEND);
                    }
                    2 if below_top.is_some() => {
                        self.op(OVER);
                        self.op(OVER);
                        self.op(APPEND);
                    }
                    // Uses up what may be the only stack reference.
                    3 if below_top.is_some() => self.op(APPEND),
                    _ if top_array.is_some() => {
                        self.op(DUP);
                        self.value();
                        self.op(APPEND);
                    }
                    _ => self.value(),
                }
            }
            67..=76 => match top {
                Some((id, kind, len)) if kind == Kind::Map || len > 0 => {
                    if self.rng.chance(80) {
                        self.op(DUP);
                    }
                    let key = match kind {
                        Kind::Map => self.map_key(id),
                        Kind::Array | Kind::Struct => self.rng.below(len),
                    };
                    self.emit(Int(key));
                    self.value();
                    self.op(SETITEM);
                }
                _ => self.value(),
            },
            77..=81 => match top {
                Some((id, kind, len)) if kind == Kind::Map || len > 0 => {
                    if self.rng.chance(70) {
                        self.op(DUP);
                    }
                    let key = match kind {
                        Kind::Map => self.map_key(id),
                        Kind::Array | Kind::Struct => self.rng.below(len),
                    };
                    self.emit(Int(key));
                    self.op(REMOVE);
                }
                _ => self.value(),
            },
            82..=84 if top.is_some() => {
                if self.rng.chance(70) {
                    self.op(DUP);
                }
                self.op(CLEARITEMS);
            }
            85..=88 => match top_array {
                Some((_, _, len)) if len > 0 => {
                    if self.rng.chance(70) {
                        self.op(DUP);
                    }
                    self.op(POPITEM);
                }
                _ => self.value(),
            },
            89..=94 => self.slot_instruction(),
            95..=97 => match top {
                Some((_, kind, _)) => {
                    let choices: &[OpCode] = match kind {
                        Kind::Map => &[KEYS, VALUES, SIZE],
                        Kind::Array | Kind::Struct => &[VALUES, SIZE, REVERSEITEMS],
                    };
                    let opcode = choices[self.rng.below(choices.len())];
                    self.op(DUP);
                    self.op(opcode);
                }
                None => self.value(),
            },
            98 if self.rng.chance(10) => self.op(CLEAR),
            98 if self.rng.chance(10) => self.faulting_instruction(),
            _ => self.value(),
        }
    }
}

fn random_script(seed: u64, heavy: bool, steps: usize) -> Vec<Instr> {
    let mut generator = Generator {
        rng: Rng::new(seed),
        model: RefModel::default(),
        program: Vec::new(),
        stopped: false,
        heavy,
    };
    generator.prologue();
    for _ in 0..steps {
        if generator.stopped {
            break;
        }
        generator.step();
    }
    generator.program
}

#[test]
fn random_scripts_count_like_the_reference() {
    let (halted, limit_faults, other_faults, instructions) =
        on_large_stack("random scripts", || {
            let mut halted = 0_usize;
            let mut limit_faults = 0_usize;
            let mut other_faults = 0_usize;
            let mut instructions = 0_usize;
            for (heavy, seeds, steps) in [(false, 400_u64, 200_usize), (true, 150, 300)] {
                for seed in 1..=seeds {
                    let seed = if heavy { 1_000_000 + seed } else { seed };
                    let program = random_script(seed, heavy, steps);
                    let label =
                        format!("random script, seed {seed}, {steps} steps, heavy: {heavy}");
                    let trace = assert_matches_reference(&label, &program);
                    instructions += trace.counts.len();
                    match outcome(&trace) {
                        Outcome::Halt(_) => halted += 1,
                        Outcome::LimitFault { .. } => limit_faults += 1,
                        Outcome::OtherFault { .. } => other_faults += 1,
                    }
                }
            }
            (halted, limit_faults, other_faults, instructions)
        });
    println!(
        "random scripts: {halted} halted, {limit_faults} faulted on the limit, \
         {other_faults} faulted in an instruction, {instructions} instructions compared"
    );
    // The batch has to reach all three endings to mean anything.
    assert!(halted > 0, "no generated script halted");
    assert!(limit_faults > 0, "no generated script reached the limit");
    assert!(
        other_faults > 0,
        "no generated script faulted in an instruction"
    );
}
