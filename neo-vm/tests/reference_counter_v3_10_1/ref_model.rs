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

use super::helpers::*;

// ---------------------------------------------------------------------------
// Reference model of the Neo.VM v3.10.1 counter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RItem {
    Null,
    Int(i64),
    Compound(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Array,
    Struct,
    Map,
}

pub(super) struct RCompound {
    pub(super) kind: Kind,
    /// Array and Struct: the items. Map: key, value, key, value, … in
    /// insertion order.
    pub(super) items: Vec<RItem>,
    pub(super) stack_references: isize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SlotKind {
    Static,
    Local,
    Argument,
}

pub(super) const LOAD_STATIC: [OpCode; 3] = [OpCode::LDSFLD0, OpCode::LDSFLD1, OpCode::LDSFLD2];
pub(super) const STORE_STATIC: [OpCode; 3] = [OpCode::STSFLD0, OpCode::STSFLD1, OpCode::STSFLD2];
pub(super) const LOAD_LOCAL: [OpCode; 3] = [OpCode::LDLOC0, OpCode::LDLOC1, OpCode::LDLOC2];
pub(super) const STORE_LOCAL: [OpCode; 3] = [OpCode::STLOC0, OpCode::STLOC1, OpCode::STLOC2];
pub(super) const LOAD_ARGUMENT: [OpCode; 3] = [OpCode::LDARG0, OpCode::LDARG1, OpCode::LDARG2];
pub(super) const STORE_ARGUMENT: [OpCode; 3] = [OpCode::STARG0, OpCode::STARG1, OpCode::STARG2];

/// `(slot, index, is a store)` for the slot opcodes the tests use.
pub(super) fn slot_access(opcode: OpCode) -> Option<(SlotKind, usize, bool)> {
    let tables = [
        (SlotKind::Static, false, LOAD_STATIC),
        (SlotKind::Static, true, STORE_STATIC),
        (SlotKind::Local, false, LOAD_LOCAL),
        (SlotKind::Local, true, STORE_LOCAL),
        (SlotKind::Argument, false, LOAD_ARGUMENT),
        (SlotKind::Argument, true, STORE_ARGUMENT),
    ];
    tables.into_iter().find_map(|(kind, store, table)| {
        table
            .iter()
            .position(|candidate| *candidate == opcode)
            .map(|index| (kind, index, store))
    })
}

/// Why the model stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ModelFault {
    /// The instruction itself failed.
    Instruction(String),
    /// `PostExecuteInstruction` found `Count > MaxStackSize`.
    Limit(String),
}

#[derive(Default)]
pub(super) struct RefModel {
    pub(super) count: usize,
    pub(super) heap: Vec<RCompound>,
    pub(super) stack: Vec<RItem>,
    pub(super) static_fields: Option<Vec<RItem>>,
    pub(super) local_variables: Option<Vec<RItem>>,
    pub(super) arguments: Option<Vec<RItem>>,
}

impl RefModel {
    pub(super) fn alloc(&mut self, kind: Kind, items: Vec<RItem>) -> usize {
        self.heap.push(RCompound {
            kind,
            items,
            stack_references: 0,
        });
        self.heap.len() - 1
    }

    /// `CompoundType.SubItems`.
    pub(super) fn sub_items(&self, id: usize) -> Vec<RItem> {
        let compound = &self.heap[id];
        match compound.kind {
            Kind::Map => {
                let keys = compound.items.iter().step_by(2);
                let values = compound.items.iter().skip(1).step_by(2);
                keys.chain(values).copied().collect()
            }
            Kind::Array | Kind::Struct => compound.items.clone(),
        }
    }

    /// `CompoundType.Count`.
    pub(super) fn len_of(&self, id: usize) -> usize {
        let compound = &self.heap[id];
        match compound.kind {
            Kind::Map => compound.items.len() / 2,
            Kind::Array | Kind::Struct => compound.items.len(),
        }
    }

    /// `ReferenceCounter.AddStackReference`.
    pub(super) fn add_stack_reference(&mut self, item: RItem, n: usize) {
        self.count += n;
        if let RItem::Compound(id) = item {
            self.heap[id].stack_references += n as isize;
            if self.heap[id].stack_references == n as isize {
                for sub in self.sub_items(id) {
                    self.add_stack_reference(sub, 1);
                }
            }
        }
    }

    /// `ReferenceCounter.RemoveStackReference`.
    pub(super) fn remove_stack_reference(&mut self, item: RItem) {
        match item {
            RItem::Compound(id) => {
                if self.heap[id].stack_references != 0 {
                    self.count -= 1;
                    self.heap[id].stack_references -= 1;
                    if self.heap[id].stack_references == 0 {
                        for sub in self.sub_items(id) {
                            self.remove_stack_reference(sub);
                        }
                    }
                }
            }
            RItem::Null | RItem::Int(_) => self.count -= 1,
        }
    }

    pub(super) fn is_stack_referenced(&self, id: usize) -> bool {
        self.heap[id].stack_references != 0
    }

    pub(super) fn push(&mut self, item: RItem) {
        self.stack.push(item);
        self.add_stack_reference(item, 1);
    }

    pub(super) fn pop(&mut self) -> Result<RItem, String> {
        let item = self.stack.pop().ok_or("stack underflow")?;
        self.remove_stack_reference(item);
        Ok(item)
    }

    pub(super) fn peek(&self, from_top: usize) -> Result<RItem, String> {
        let len = self.stack.len();
        if from_top >= len {
            return Err("peek out of range".into());
        }
        Ok(self.stack[len - 1 - from_top])
    }

    /// `EvaluationStack.Insert(index, item)`, the index counted from the top.
    pub(super) fn insert(&mut self, from_top: usize, item: RItem) -> Result<(), String> {
        let len = self.stack.len();
        if from_top > len {
            return Err("insert out of range".into());
        }
        self.stack.insert(len - from_top, item);
        self.add_stack_reference(item, 1);
        Ok(())
    }

    /// `EvaluationStack.Remove(index)`, the index counted from the top.
    pub(super) fn remove(&mut self, from_top: usize) -> Result<RItem, String> {
        let len = self.stack.len();
        if from_top >= len {
            return Err("remove out of range".into());
        }
        let item = self.stack.remove(len - 1 - from_top);
        self.remove_stack_reference(item);
        Ok(item)
    }

    /// `EvaluationStack.Swap`: no counter call.
    pub(super) fn swap(&mut self, a_from_top: usize, b_from_top: usize) -> Result<(), String> {
        let len = self.stack.len();
        if a_from_top >= len || b_from_top >= len {
            return Err("swap out of range".into());
        }
        self.stack.swap(len - 1 - a_from_top, len - 1 - b_from_top);
        Ok(())
    }

    /// `Pop().GetInteger()`.
    pub(super) fn pop_integer(&mut self) -> Result<i64, String> {
        match self.pop()? {
            RItem::Int(value) => Ok(value),
            RItem::Null | RItem::Compound(_) => Err("not an integer".into()),
        }
    }

    /// `Pop<PrimitiveType>()`; integers are the only primitives the model has.
    pub(super) fn pop_primitive(&mut self) -> Result<i64, String> {
        self.pop_integer()
    }

    /// `PopNoRef()`: pops without releasing the item's stack reference.
    pub(super) fn pop_no_ref(&mut self) -> Result<RItem, String> {
        self.stack
            .pop()
            .ok_or_else(|| "stack underflow".to_string())
    }

    /// `PopNoRef<CompoundType>()`.
    pub(super) fn pop_no_ref_compound(&mut self) -> Result<usize, String> {
        match self.pop_no_ref()? {
            RItem::Compound(id) => Ok(id),
            RItem::Null | RItem::Int(_) => Err("not a compound".into()),
        }
    }

    /// `PopNoRef<PrimitiveType>()`.
    pub(super) fn pop_no_ref_primitive(&mut self) -> Result<i64, String> {
        match self.pop_no_ref()? {
            RItem::Int(value) => Ok(value),
            RItem::Null | RItem::Compound(_) => Err("not an integer".into()),
        }
    }

    pub(super) fn pop_compound(&mut self) -> Result<usize, String> {
        match self.pop()? {
            RItem::Compound(id) => Ok(id),
            RItem::Null | RItem::Int(_) => Err("not a compound".into()),
        }
    }

    /// `Pop<VMArray>()`: an Array or a Struct.
    pub(super) fn pop_array(&mut self) -> Result<usize, String> {
        let id = self.pop_compound()?;
        if self.heap[id].kind == Kind::Map {
            return Err("not an array".into());
        }
        Ok(id)
    }

    pub(super) fn array_index(&self, id: usize, index: i64) -> Result<usize, String> {
        usize::try_from(index)
            .ok()
            .filter(|index| *index < self.heap[id].items.len())
            .ok_or_else(|| "index out of range".to_string())
    }

    /// Position of `key` in the flat item list of map `id`.
    pub(super) fn map_position(&self, id: usize, key: i64) -> Option<usize> {
        self.heap[id]
            .items
            .chunks(2)
            .position(|entry| entry[0] == RItem::Int(key))
            .map(|entry| entry * 2)
    }

    /// `Struct.Clone(limits)`: breadth first, one unit of a
    /// `MaxStackSize - 1` budget per sub-item, nested structs cloned and
    /// everything else shared.
    pub(super) fn clone_struct(&mut self, id: usize) -> Result<usize, String> {
        let mut budget = MAX_STACK_SIZE as i64 - 1;
        let result = self.alloc(Kind::Struct, Vec::new());
        let mut queue = VecDeque::from([(result, id)]);
        while let Some((target, source)) = queue.pop_front() {
            for item in self.heap[source].items.clone() {
                budget -= 1;
                if budget < 0 {
                    return Err("Beyond struct subitem clone limits!".into());
                }
                match item {
                    RItem::Compound(nested) if self.heap[nested].kind == Kind::Struct => {
                        let copy = self.alloc(Kind::Struct, Vec::new());
                        self.heap[target].items.push(RItem::Compound(copy));
                        queue.push_back((copy, nested));
                    }
                    other => self.heap[target].items.push(other),
                }
            }
        }
        Ok(result)
    }

    pub(super) fn clone_if_struct(&mut self, item: RItem) -> Result<RItem, String> {
        match item {
            RItem::Compound(id) if self.heap[id].kind == Kind::Struct => {
                Ok(RItem::Compound(self.clone_struct(id)?))
            }
            other => Ok(other),
        }
    }

    pub(super) fn slot(&mut self, kind: SlotKind) -> &mut Option<Vec<RItem>> {
        match kind {
            SlotKind::Static => &mut self.static_fields,
            SlotKind::Local => &mut self.local_variables,
            SlotKind::Argument => &mut self.arguments,
        }
    }

    /// `new Slot(count, referenceCounter)`.
    pub(super) fn new_slot(&mut self, count: usize) -> Vec<RItem> {
        self.add_stack_reference(RItem::Null, count);
        vec![RItem::Null; count]
    }

    /// `Slot.ClearReferences()`.
    pub(super) fn clear_references(&mut self, kind: SlotKind) {
        if let Some(items) = self.slot(kind).clone() {
            for item in items {
                self.remove_stack_reference(item);
            }
        }
    }

    /// One instruction followed by `PostExecuteInstruction`.
    pub(super) fn step(&mut self, instr: Instr) -> Result<(), ModelFault> {
        self.execute(instr).map_err(ModelFault::Instruction)?;
        self.post_execute_instruction()
    }

    /// The RET that `ExecuteNext` substitutes at the end of the script: the
    /// evaluation stack becomes the result stack without a counter call,
    /// `ContextUnloaded` releases the slots, and the limit is checked.
    pub(super) fn implicit_ret(&mut self) -> Result<(), ModelFault> {
        self.clear_references(SlotKind::Static);
        self.clear_references(SlotKind::Local);
        self.clear_references(SlotKind::Argument);
        self.post_execute_instruction()
    }

    pub(super) fn post_execute_instruction(&self) -> Result<(), ModelFault> {
        if self.count > MAX_STACK_SIZE {
            return Err(ModelFault::Limit(format!(
                "MaxStackSize exceed: {}/{MAX_STACK_SIZE}",
                self.count
            )));
        }
        Ok(())
    }

    pub(super) fn execute(&mut self, instr: Instr) -> Result<(), String> {
        match instr {
            Int(value) => self.push(RItem::Int(value as i64)),
            InitSSlot(count) => {
                if self.static_fields.is_some() {
                    return Err("INITSSLOT cannot be executed twice".into());
                }
                if count == 0 {
                    return Err("INITSSLOT operand cannot be 0".into());
                }
                let slot = self.new_slot(usize::from(count));
                self.static_fields = Some(slot);
            }
            InitSlot(locals, arguments) => {
                if self.local_variables.is_some() || self.arguments.is_some() {
                    return Err("INITSLOT cannot be executed twice".into());
                }
                if locals == 0 && arguments == 0 {
                    return Err("INITSLOT operands cannot both be 0".into());
                }
                if locals > 0 {
                    let slot = self.new_slot(usize::from(locals));
                    self.local_variables = Some(slot);
                }
                if arguments > 0 {
                    let mut items = Vec::new();
                    for _ in 0..arguments {
                        items.push(self.pop()?);
                    }
                    // `new Slot(items, referenceCounter)`.
                    for item in &items {
                        self.add_stack_reference(*item, 1);
                    }
                    self.arguments = Some(items);
                }
            }
            Op(opcode) => self.execute_opcode(opcode)?,
        }
        Ok(())
    }

    pub(super) fn execute_opcode(&mut self, opcode: OpCode) -> Result<(), String> {
        use OpCode::*;

        let byte = opcode.byte();
        if (PUSH0.byte()..=PUSH16.byte()).contains(&byte) {
            self.push(RItem::Int(i64::from(byte - PUSH0.byte())));
            return Ok(());
        }

        if let Some((kind, index, store)) = slot_access(opcode) {
            let len = self
                .slot(kind)
                .as_ref()
                .map(Vec::len)
                .ok_or("slot has not been initialized")?;
            if index >= len {
                return Err("slot index out of range".into());
            }
            if store {
                // `slot[index] = engine.Pop()`: release the old value, store,
                // reference the new one.
                let value = self.pop()?;
                let old = self.slot(kind).as_ref().expect("slot exists")[index];
                self.remove_stack_reference(old);
                self.slot(kind).as_mut().expect("slot exists")[index] = value;
                self.add_stack_reference(value, 1);
            } else {
                let value = self.slot(kind).as_ref().expect("slot exists")[index];
                self.push(value);
            }
            return Ok(());
        }

        match opcode {
            PUSHNULL => self.push(RItem::Null),
            NEWARRAY0 | NEWSTRUCT0 | NEWMAP => {
                let kind = match opcode {
                    NEWARRAY0 => Kind::Array,
                    NEWSTRUCT0 => Kind::Struct,
                    _ => Kind::Map,
                };
                let id = self.alloc(kind, Vec::new());
                self.push(RItem::Compound(id));
            }
            NEWARRAY | NEWSTRUCT => {
                let n = self.pop_integer()?;
                if n < 0 || n > MAX_STACK_SIZE as i64 {
                    return Err("collection size out of range".into());
                }
                let kind = if opcode == NEWARRAY {
                    Kind::Array
                } else {
                    Kind::Struct
                };
                let id = self.alloc(kind, vec![RItem::Null; n as usize]);
                self.push(RItem::Compound(id));
            }
            DUP => {
                let top = self.peek(0)?;
                self.push(top);
            }
            OVER => {
                let second = self.peek(1)?;
                self.push(second);
            }
            PICK => {
                let n = self.pop_integer()?;
                let n = usize::try_from(n).map_err(|_| "negative PICK index")?;
                let item = self.peek(n)?;
                self.push(item);
            }
            TUCK => {
                let top = self.peek(0)?;
                self.insert(2, top)?;
            }
            SWAP => self.swap(0, 1)?,
            ROT => {
                self.swap(1, 2)?;
                self.swap(0, 1)?;
            }
            DROP => {
                self.pop()?;
            }
            NIP => {
                self.remove(1)?;
            }
            CLEAR => {
                // `EvaluationStack.Clear()` releases every item.
                for item in std::mem::take(&mut self.stack) {
                    self.remove_stack_reference(item);
                }
            }
            PACK | PACKSTRUCT => {
                let n = self.pop_integer()?;
                if n < 0 || n as usize > self.stack.len() {
                    return Err("PACK size out of range".into());
                }
                let kind = if opcode == PACK {
                    Kind::Array
                } else {
                    Kind::Struct
                };
                let id = self.alloc(kind, Vec::new());
                for _ in 0..n {
                    // v3.11.2: the items are popped without releasing their
                    // references.
                    let item = self.pop_no_ref()?;
                    self.heap[id].items.push(item);
                }
                // `StackReferences++` plus `PushItemCounted(collection, 1)`: the
                // collection joins the stack with a single counter entry and no
                // sub-item cascade.
                self.heap[id].stack_references = 1;
                self.count += 1;
                self.stack.push(RItem::Compound(id));
            }
            PACKMAP => {
                let n = self.pop_integer()?;
                if n < 0 || n as usize * 2 > self.stack.len() {
                    return Err("PACKMAP size out of range".into());
                }
                let id = self.alloc(Kind::Map, Vec::new());
                for _ in 0..n {
                    // v3.11.2: the operands are popped without releasing their
                    // references; a duplicate key releases the key and the value
                    // it replaces.
                    let key = self.pop_no_ref_primitive()?;
                    let value = self.pop_no_ref()?;
                    match self.map_position(id, key) {
                        Some(position) => {
                            self.remove_stack_reference(RItem::Int(key));
                            let old = self.heap[id].items[position + 1];
                            self.remove_stack_reference(old);
                            self.heap[id].items[position + 1] = value;
                        }
                        None => self.heap[id].items.extend([RItem::Int(key), value]),
                    }
                }
                self.heap[id].stack_references = 1;
                self.count += 1;
                self.stack.push(RItem::Compound(id));
            }
            UNPACK => {
                // v3.11.2: the compound is popped without releasing its
                // reference; the popped slot is dropped without cascading into
                // the sub items and the counter falls by one for the slot
                // itself (`RemoveStackReference(StackItem.Null)`).
                let id = self.pop_no_ref_compound()?;
                self.heap[id].stack_references -= 1;
                self.count -= 1;
                let referenced = self.is_stack_referenced(id);
                let items = self.heap[id].items.clone();
                match self.heap[id].kind {
                    Kind::Map => {
                        for entry in items.chunks(2).rev() {
                            if referenced {
                                self.push(entry[1]);
                                // `PushItemCounted(key, 1)`: the key joins the
                                // stack with one counter entry but no stack
                                // reference of its own.
                                self.count += 1;
                                self.stack.push(entry[0]);
                            } else {
                                self.stack.push(entry[1]);
                                self.stack.push(entry[0]);
                            }
                        }
                    }
                    Kind::Array | Kind::Struct => {
                        for item in items.iter().rev() {
                            if referenced {
                                self.push(*item);
                            } else {
                                self.stack.push(*item);
                            }
                        }
                    }
                }
                let count = self.len_of(id);
                self.push(RItem::Int(count as i64));
            }
            SIZE => {
                let id = self.pop_compound()?;
                let count = self.len_of(id);
                self.push(RItem::Int(count as i64));
            }
            KEYS => {
                let id = self.pop_compound()?;
                if self.heap[id].kind != Kind::Map {
                    return Err("KEYS needs a map".into());
                }
                let keys = self.heap[id].items.iter().step_by(2).copied().collect();
                let array = self.alloc(Kind::Array, keys);
                self.push(RItem::Compound(array));
            }
            VALUES => {
                // v3.11.2: the collection is popped without releasing its
                // reference; the popped slot is dropped without cascading into
                // the sub items.
                let id = self.pop_no_ref_compound()?;
                self.heap[id].stack_references -= 1;
                let referenced = self.is_stack_referenced(id);
                let values: Vec<RItem> = match self.heap[id].kind {
                    Kind::Map => {
                        if !referenced {
                            // `Dec(map.Count)`: one counter entry per key
                            // leaves with the unreferenced map.
                            self.count -= self.heap[id].items.len() / 2;
                        }
                        self.heap[id]
                            .items
                            .iter()
                            .skip(1)
                            .step_by(2)
                            .copied()
                            .collect()
                    }
                    Kind::Array | Kind::Struct => self.heap[id].items.clone(),
                };
                let array = self.alloc(Kind::Array, Vec::new());
                if referenced {
                    // Every value (or its struct clone) gains a stack
                    // reference of its own while the source stays referenced.
                    for value in values {
                        let value = self.clone_if_struct(value)?;
                        self.heap[array].items.push(value);
                        self.add_stack_reference(value, 1);
                    }
                } else {
                    for value in values {
                        if let RItem::Compound(value_id) = value
                            && self.heap[value_id].kind == Kind::Struct
                        {
                            let clone = self.clone_struct(value_id)?;
                            self.remove_stack_reference(value);
                            let clone = RItem::Compound(clone);
                            self.add_stack_reference(clone, 1);
                            self.heap[array].items.push(clone);
                            continue;
                        }
                        self.heap[array].items.push(value);
                    }
                }
                // `newArray.StackReferences++` plus `PushItemCounted(newArray,
                // 0)`: the result joins the stack without a counter entry of
                // its own.
                self.heap[array].stack_references = 1;
                self.stack.push(RItem::Compound(array));
            }
            REVERSEITEMS => {
                let id = self.pop_array()?;
                self.heap[id].items.reverse();
            }
            PICKITEM => {
                let key = self.pop_primitive()?;
                let id = self.pop_compound()?;
                let item = match self.heap[id].kind {
                    Kind::Map => {
                        let position = self.map_position(id, key).ok_or("key not found")?;
                        self.heap[id].items[position + 1]
                    }
                    Kind::Array | Kind::Struct => {
                        let index = self.array_index(id, key)?;
                        self.heap[id].items[index]
                    }
                };
                self.push(item);
            }
            APPEND => {
                let item = self.pop()?;
                let id = self.pop_array()?;
                let item = self.clone_if_struct(item)?;
                self.heap[id].items.push(item);
                if self.is_stack_referenced(id) {
                    self.add_stack_reference(item, 1);
                }
            }
            SETITEM => {
                // v3.11.2: the value is popped without releasing its
                // reference; for a struct that reference moves onto the clone.
                let value = self.pop_no_ref()?;
                let value = match value {
                    RItem::Compound(value_id) if self.heap[value_id].kind == Kind::Struct => {
                        self.remove_stack_reference(value);
                        let clone = self.clone_struct(value_id)?;
                        let clone = RItem::Compound(clone);
                        self.add_stack_reference(clone, 1);
                        clone
                    }
                    other => other,
                };
                let key = self.pop_primitive()?;
                let id = self.pop_compound()?;
                match self.heap[id].kind {
                    Kind::Map => {
                        let existing = self.map_position(id, key);
                        if self.is_stack_referenced(id) {
                            match existing {
                                Some(position) => {
                                    let old = self.heap[id].items[position + 1];
                                    self.remove_stack_reference(old);
                                }
                                None => self.add_stack_reference(RItem::Int(key), 1),
                            }
                        } else {
                            self.remove_stack_reference(value);
                        }
                        match existing {
                            None => self.heap[id].items.extend([RItem::Int(key), value]),
                            Some(position) => self.heap[id].items[position + 1] = value,
                        }
                    }
                    Kind::Array | Kind::Struct => {
                        let index = match self.array_index(id, key) {
                            Ok(index) => index,
                            Err(message) => {
                                // v3.11.2 releases the value it is about to
                                // discard before the throw unwinds.
                                self.remove_stack_reference(value);
                                return Err(message);
                            }
                        };
                        if self.is_stack_referenced(id) {
                            let old = self.heap[id].items[index];
                            self.remove_stack_reference(old);
                        } else {
                            self.remove_stack_reference(value);
                        }
                        self.heap[id].items[index] = value;
                    }
                }
            }
            REMOVE => {
                let key = self.pop_primitive()?;
                let id = self.pop_compound()?;
                match self.heap[id].kind {
                    Kind::Map => {
                        if let Some(position) = self.map_position(id, key) {
                            let old = self.heap[id].items[position + 1];
                            self.heap[id].items.drain(position..position + 2);
                            if self.is_stack_referenced(id) {
                                self.remove_stack_reference(RItem::Int(key));
                                self.remove_stack_reference(old);
                            }
                        }
                    }
                    Kind::Array | Kind::Struct => {
                        let index = self.array_index(id, key)?;
                        let item = self.heap[id].items.remove(index);
                        if self.is_stack_referenced(id) {
                            self.remove_stack_reference(item);
                        }
                    }
                }
            }
            CLEARITEMS => {
                let id = self.pop_compound()?;
                let sub_items = self.sub_items(id);
                self.heap[id].items.clear();
                if self.is_stack_referenced(id) {
                    for sub in sub_items {
                        self.remove_stack_reference(sub);
                    }
                }
            }
            POPITEM => {
                let id = self.pop_array()?;
                let item = *self.heap[id]
                    .items
                    .last()
                    .ok_or("POPITEM on an empty array")?;
                self.push(item);
                self.heap[id].items.pop();
                if self.is_stack_referenced(id) {
                    self.remove_stack_reference(item);
                }
            }
            other => return Err(format!("the reference model does not cover {other:?}")),
        }
        Ok(())
    }
}
