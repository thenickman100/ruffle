//! The translation of verified ops into register code.

use super::{Code, Inlined, Ins, Reg, RegCode};
use crate::avm2::activation::Activation;
use crate::avm2::class::Class;
use crate::avm2::method::Method;
use crate::avm2::multiname::Multiname;
use crate::avm2::object::{Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::value::Value;
use crate::ecma_conversions::f64_to_wrapping_i32;

use gc_arena::Collect;
use std::cell::Cell;
use std::mem::{replace, take};

/// Methods with more instructions than this aren't inlined.
const MAX_INLINED: usize = 100;

/// Stands for operands that an instruction doesn't have.
const NONE: Reg = Reg::MAX;

/// The largest stack frame that inlining can lead to.
const MAX_FRAME: usize = 160;

/// How a value is represented.
#[derive(Clone, Collect, Copy, Debug, PartialEq)]
#[collect(require_static)]
pub enum Kind {
    /// An unboxed `f64`.
    N,
    /// An unboxed `i32`.
    I,
    /// An unboxed `u32`.
    U,
    /// An unboxed `bool`.
    B,
    /// A `Value` in the stack frame.
    V,
    /// Nothing, as this local might not be set yet.
    Unset,
}

impl Kind {
    /// The representation of values with this declared class.
    pub fn of(class: Option<Class<'_>>) -> Self {
        match class {
            Some(c) if c.is_builtin_number() => Self::N,
            Some(c) if c.is_builtin_int() => Self::I,
            Some(c) if c.is_builtin_uint() => Self::U,
            Some(c) if c.is_builtin_boolean() => Self::B,
            _ => Self::V,
        }
    }

    fn is_int(self) -> bool {
        matches!(self, Self::I | Self::U)
    }

    fn is_numeric(self) -> bool {
        self == Self::N || self.is_int()
    }
}

/// Where a value is.
#[derive(Clone, Copy)]
enum Place<'gc> {
    /// In this register, or in this slot of the stack frame.
    Reg(Reg),
    Const(Value<'gc>),
}

/// What's known about a local or a value on the operand stack.
#[derive(Clone, Copy)]
struct Val<'gc> {
    kind: Kind,
    /// The declared class of a `Kind::V`. The value might still be null.
    class: Option<Class<'gc>>,
    place: Place<'gc>,
}

type Entry<'gc> = Vec<(Kind, Option<Class<'gc>>)>;

struct Compiler<'c, 'gc> {
    method: Method<'gc>,
    /// The scope to inline methods for, if that should be done.
    inline: Option<ScopeChain<'gc>>,
    num_locals: usize,
    /// The locals, and then the operand stack. Values belong in the register
    /// with the same index.
    vals: Vec<Val<'gc>>,
    /// The locals that are read before they are set.
    read_unset: &'c mut [bool],
    /// The kinds and classes of `vals` at jump targets.
    entries: &'c mut [Option<Entry<'gc>>],
    /// The number of registers that inlined methods need.
    room: &'c mut usize,
    /// Whether the code is wrong as `entries` or `room` changed since.
    changed: bool,
    /// Instructions before this index can't be changed anymore.
    barrier: usize,
    /// The jumps to ops, whose targets need to be replaced.
    jumps: Vec<usize>,
    /// Regular calls for when the guards at these indices fail.
    calls: Vec<(usize, Vec<Ins>)>,
    rc: RegCode<'gc>,
}

/// Translates a method. Returns `None` if it has to be interpreted.
pub fn compile<'gc>(
    activation: &mut Activation<'_, 'gc>,
    method: Method<'gc>,
    ops: &[Op<'gc>],
    inline: Option<ScopeChain<'gc>>,
) -> Option<RegCode<'gc>> {
    let body = method.body().filter(|b| b.max_stack > 0)?;
    let mut entries = vec![None; ops.len() + 1];
    let mut read_unset = vec![false; body.num_locals as usize];
    let mut room = 0;
    for op in ops {
        if let Op::Jump { offset }
        | Op::PopJump { offset }
        | Op::IfTrue { offset }
        | Op::IfFalse { offset } = op
        {
            entries[*offset] = Some(Vec::new());
        } else if let Op::LookupSwitch(switch) = op {
            for offset in switch.case_offsets.iter().chain([&switch.default_offset]) {
                entries[offset.get()] = Some(Vec::new());
            }
        }
    }
    loop {
        let params = method.resolved_param_config().iter();
        let first_const = (body.num_locals + body.max_stack) as usize + room;
        let mut c = Compiler {
            method,
            inline,
            num_locals: body.num_locals as usize,
            vals: Vec::new(),
            read_unset: &mut read_unset,
            entries: &mut entries,
            room: &mut room,
            changed: false,
            barrier: 0,
            jumps: Vec::new(),
            calls: Vec::new(),
            rc: RegCode {
                code: Vec::new(),
                ops: Vec::new(),
                consts: Vec::new(),
                nums: Vec::new(),
                first_const,
                prologue: 0,
                params: params.map(|p| Kind::of(p.param_type)).collect(),
                result: Kind::of(method.resolved_return_type()),
                is_leaf: false,
                scope: inline.unwrap_or(activation.outer()),
                needs_scope: false,
                inlined: Vec::new(),
                calls_left: Cell::new(if inline.is_some() { 0 } else { 50 }),
            },
        };
        let is_done = c.run(activation, ops).is_some();
        if !c.changed {
            return is_done.then_some(c.rc);
        }
    }
}

/// The number of values an op with this multiname pops for its lazy parts.
fn lazy(multiname: &Multiname<'_>) -> usize {
    multiname.has_lazy_name() as usize + multiname.has_lazy_ns() as usize
}

impl<'gc> Compiler<'_, 'gc> {
    fn run(&mut self, activation: &mut Activation<'_, 'gc>, ops: &[Op<'gc>]) -> Option<()> {
        // The receiver and the parameters arrive boxed.
        self.push(Kind::V, self.method.bound_class());
        let method = self.method;
        for param in method.resolved_param_config() {
            self.push_unboxed(param.param_type);
        }
        self.rc.prologue = self.rc.code.len();
        if self.method.is_variadic() {
            self.push(Kind::V, None);
        }
        for local in self.vals.len()..self.num_locals {
            self.push(Kind::Unset, None);
            self.unset(local)?;
        }

        let mut starts = Vec::with_capacity(ops.len());
        let mut reachable = true;
        for (i, op) in ops.iter().enumerate() {
            if self.entries[i].is_some() {
                if reachable {
                    self.enter(i)?;
                }
                self.vals.clear();
                for (kind, class) in self.entries[i].clone()? {
                    self.push(kind, class);
                }
                // This is empty if no jump to here was found yet.
                reachable = !self.vals.is_empty();
                self.barrier = self.rc.code.len();
            }
            starts.push(self.rc.code.len());
            if reachable {
                reachable = self.op(activation, op)?;
            }
        }
        for i in take(&mut self.jumps) {
            let target = &mut self.rc.code[i].t;
            *target = starts[*target as usize] as u16;
        }
        for (guard, call) in take(&mut self.calls) {
            self.rc.code[guard].t = self.rc.code.len() as u16;
            self.rc.code.extend(call);
        }
        u16::try_from(self.rc.code.len().max(self.rc.ops.len()).max(ops.len())).ok()?;
        self.rc.is_leaf = !self.method.is_variadic()
            && self.rc.code[self.rc.prologue..].iter().all(|i| {
                !(Code::Gen..Code::LeaveV).contains(&i.code)
                    && !matches!(i.code, Code::CoerceV | Code::VToN | Code::VToI | Code::VToU)
            });
        Some(())
    }

    /// Prepares for a jump by moving the values to where the target has them.
    fn enter(&mut self, target: usize) -> Option<()> {
        let entry = self.entries[target].get_or_insert_default();
        if entry.is_empty() {
            *entry = self.vals.iter().map(|v| (v.kind, v.class)).collect();
            self.changed = true;
        }
        if entry.len() != self.vals.len() {
            return None;
        }
        for ((kind, class), val) in entry.iter_mut().zip(&self.vals) {
            let is_null = matches!(val.place, Place::Const(Value::Null));
            let joined = match (*kind, val.kind) {
                (Kind::V, Kind::V) if is_null || *class == val.class => (Kind::V, *class),
                (a, b) if a == b => (a, None),
                (Kind::Unset, _) | (_, Kind::Unset) => (Kind::Unset, None),
                (a, b) if a.is_numeric() && b.is_numeric() => (Kind::N, None),
                _ => (Kind::V, None),
            };
            self.changed |= joined != (*kind, *class);
            (*kind, *class) = joined;
        }
        // Locals come last, as others might still be in their registers.
        for (pos, (kind, _)) in entry.clone().into_iter().enumerate().rev() {
            self.settle(pos, kind)?;
        }
        Some(())
    }

    /// Emits a conditional jump to an op.
    fn branch(&mut self, code: Code, a: Reg, b: Reg, on: bool, target: usize) -> Option<()> {
        let jump = self.rc.code.len();
        self.emit(code, 0, a, b, on as usize, target)?;
        let vals = self.vals.clone();
        self.enter(target)?;
        self.vals = vals;
        if self.rc.code.len() == jump + 1 {
            self.jumps.push(jump);
        } else {
            // Skip the code that's only for the target.
            self.rc.code[jump].s ^= 1;
            self.rc.code[jump].t = self.rc.code.len() as u16 + 1;
            self.jump(target)?;
        }
        self.barrier = self.rc.code.len();
        Some(())
    }

    fn jump(&mut self, target: usize) -> Option<()> {
        self.jumps.push(self.rc.code.len());
        self.emit(Code::Jmp, 0, NONE, NONE, 1, target)
    }

    fn emit(&mut self, code: Code, d: Reg, a: Reg, b: Reg, s: usize, t: usize) -> Option<()> {
        let (s, t) = (s.try_into().ok()?, t.try_into().ok()?);
        self.rc.code.push(Ins {
            code,
            d,
            a,
            b,
            s,
            t,
        });
        Some(())
    }

    /// The last instruction, if it set this temporary register.
    fn last_setting(&mut self, reg: Reg) -> Option<&mut Ins> {
        let last = self.rc.code.get_mut(self.barrier..)?.last_mut()?;
        (reg as usize >= self.num_locals && last.sets(reg as usize)).then_some(last)
    }

    fn add_op(&mut self, op: &Op<'gc>) -> usize {
        self.rc.ops.push(*op);
        self.rc.ops.len() - 1
    }

    /// Returns the register for an unboxed constant.
    fn num_const(&mut self, bits: u64) -> Option<Reg> {
        let nums = &mut self.rc.nums;
        let i = nums.iter().position(|n| *n == bits).unwrap_or_else(|| {
            nums.push(bits);
            nums.len() - 1
        });
        Reg::try_from(self.rc.first_const + i).ok()
    }

    fn push(&mut self, kind: Kind, class: Option<Class<'gc>>) {
        let place = Place::Reg(self.vals.len() as Reg);
        self.vals.push(Val { kind, class, place });
    }

    /// Pushes a value with this declared class as its usual kind.
    fn push_kind(&mut self, class: Option<Class<'gc>>) {
        let kind = Kind::of(class);
        self.push(kind, class.filter(|_| kind == Kind::V));
    }

    fn push_const(&mut self, value: Value<'gc>) {
        self.vals.push(Val {
            kind: match value {
                Value::Number(_) => Kind::N,
                Value::Integer(_) => Kind::I,
                Value::Bool(_) => Kind::B,
                _ => Kind::V,
            },
            class: None,
            place: Place::Const(value),
        });
    }

    /// Pushes a `Value` with this declared class that's in the stack frame.
    fn push_unboxed(&mut self, class: Option<Class<'gc>>) -> Option<()> {
        self.push(Kind::V, class);
        self.coerce(self.vals.len() - 1, Kind::of(class))
    }

    fn convert(&mut self, d: Reg, a: Reg, from: Kind, to: Kind) -> Option<()> {
        let code = match (from, to) {
            (Kind::V, _) => {
                [Code::VToN, Code::VToI, Code::VToU, Code::VToB, Code::MovV][to as usize]
            }
            (_, Kind::V) => [Code::BoxN, Code::BoxI, Code::BoxU, Code::BoxB][from as usize],
            (Kind::I | Kind::B, Kind::N) => Code::IToN,
            (Kind::U, Kind::N) => Code::UToN,
            (Kind::N, Kind::I | Kind::U) => Code::NToI,
            (Kind::N, Kind::B) => Code::NToB,
            (Kind::I | Kind::U, Kind::B) => Code::IToB,
            _ => Code::MovN,
        };
        if d == a && matches!(code, Code::MovV | Code::MovN) {
            return Some(());
        }
        self.emit(code, d, a, NONE, 0, 0)
    }

    /// Returns a register that holds a value as this kind.
    fn get(&mut self, pos: usize, want: Kind) -> Option<Reg> {
        let (Val { kind, place, .. }, own) = (self.vals[pos], pos as Reg);
        let reg = match place {
            Place::Reg(reg) => reg,
            Place::Const(value) => {
                let number = match value {
                    Value::Number(n) => Some(n),
                    Value::Integer(i) => Some(i.into()),
                    Value::Bool(b) => Some(b.into()),
                    _ => None,
                };
                if want != Kind::V
                    && let Some(number) = number
                {
                    return self.num_const(match want {
                        Kind::N => number.to_bits(),
                        Kind::B => value.coerce_to_boolean().into(),
                        _ => f64_to_wrapping_i32(number) as u32 as u64,
                    });
                }
                self.rc.consts.push(value);
                self.emit(Code::ConstV, own, NONE, NONE, self.rc.consts.len() - 1, 0)?;
                self.convert(own, own, Kind::V, want)?;
                return Some(own);
            }
        };
        if kind == want || (want.is_int() && (kind.is_int() || kind == Kind::B)) {
            return Some(reg);
        }
        self.convert(own, reg, kind, want)?;
        Some(own)
    }

    /// Converts a value to this kind.
    fn coerce(&mut self, pos: usize, to: Kind) -> Option<()> {
        if self.vals[pos].kind != to {
            let reg = self.get(pos, to)?;
            self.vals[pos] = Val {
                kind: to,
                class: None,
                place: Place::Reg(reg),
            };
        }
        Some(())
    }

    /// Moves a value to its own register, as this kind.
    fn settle(&mut self, pos: usize, kind: Kind) -> Option<()> {
        if kind == Kind::Unset {
            return Some(());
        }
        let reg = self.get(pos, kind)?;
        self.convert(pos as Reg, reg, kind, kind)?;
        self.vals[pos].kind = kind;
        self.vals[pos].place = Place::Reg(pos as Reg);
        Some(())
    }

    /// Moves the values that are in a local that's about to change.
    fn before_change(&mut self, local: usize) -> Option<()> {
        for pos in self.num_locals..self.vals.len() {
            if matches!(self.vals[pos].place, Place::Reg(r) if r as usize == local) {
                self.settle(pos, self.vals[pos].kind)?;
            }
        }
        Some(())
    }

    fn get_local(&mut self, index: u32) -> Option<()> {
        let index = index as usize;
        let val = self.vals[index];
        if val.kind == Kind::Unset {
            // Start again with `undefined` as the initial value.
            self.changed = true;
            self.read_unset[index] = true;
            self.entries.iter_mut().flatten().for_each(Vec::clear);
            return None;
        }
        self.vals.push(val);
        Some(())
    }

    /// Makes a local `undefined`.
    fn unset(&mut self, index: usize) -> Option<()> {
        self.push_const(Value::Undefined);
        self.set_local(index as u32)?;
        if !self.read_unset[index] {
            self.vals[index].kind = Kind::Unset;
        }
        Some(())
    }

    fn set_local(&mut self, index: u32) -> Option<()> {
        if index == 0 {
            // Compilers never do this, so the receiver can be relied on.
            return None;
        }
        let mut val = self.vals.pop()?;
        let (local, pos) = (index as Reg, self.vals.len() as Reg);
        if let Place::Reg(reg) = val.place
            && reg != local
        {
            let len = self.rc.code.len();
            self.before_change(local as usize)?;
            if reg == pos
                && len == self.rc.code.len()
                && let Some(last) = self.last_setting(reg)
            {
                last.d = local;
            } else {
                self.convert(local, reg, val.kind, val.kind)?;
            }
            val.place = Place::Reg(local);
        } else if let Place::Const(_) = val.place {
            self.before_change(local as usize)?;
        }
        self.vals[local as usize] = val;
        Some(())
    }

    fn binary(&mut self, operands: Kind, result: Kind, code: Code) -> Option<()> {
        // The second operand is coerced first.
        let pos = self.vals.len() - 2;
        let mut b = self.get(pos + 1, operands)?;
        let mut a = self.get(pos, operands)?;
        self.vals.truncate(pos);
        self.push(result, None);
        // Combine this with a load that was only needed for it.
        let d = pos as Reg;
        if a == d && self.last_setting(a).is_some() && matches!(code, Code::AddN | Code::MulN) {
            (a, b) = (b, a);
        }
        if a != b
            && let Some(last) = self.last_setting(b)
            && let Some(code) = match (code, last.code) {
                (Code::AddN, Code::LdN) => Some(Code::AddLd),
                (Code::SubN, Code::LdN) => Some(Code::SubLd),
                (Code::MulN, Code::LdN) => Some(Code::MulLd),
                (Code::MulN, Code::LdN2) => Some(Code::MulLd2),
                _ => None,
            }
        {
            (last.code, last.d, last.b) = (code, d, last.a);
            last.a = a;
            return Some(());
        }
        self.emit(code, d, a, b, 0, 0)
    }

    fn unary(&mut self, kind: Kind, code: Code) -> Option<()> {
        let a = self.get(self.vals.len() - 1, kind)?;
        self.vals.pop();
        self.push(kind, None);
        self.emit(code, self.vals.len() as Reg - 1, a, NONE, 0, 0)
    }

    /// Adds a constant to the top value.
    fn add(&mut self, by: i32, kind: Kind) -> Option<()> {
        self.push_const(by.into());
        let code = if kind == Kind::N {
            Code::AddN
        } else {
            Code::AddI
        };
        self.binary(kind, kind, code)
    }

    fn add_to_local(&mut self, index: u32, by: i32, kind: Kind) -> Option<()> {
        self.get_local(index)?;
        self.add(by, kind)?;
        self.set_local(index)
    }

    /// Runs an op with its regular handler.
    fn regular(&mut self, op: &Op<'gc>, pops: usize) -> Option<()> {
        let base = self.vals.len().checked_sub(pops)?;
        for pos in base..self.vals.len() {
            self.settle(pos, Kind::V)?;
        }
        let op = self.add_op(op);
        self.emit(Code::Gen, base as Reg, 0, 0, op, pops)?;
        self.vals.truncate(base);
        Some(())
    }

    fn compare(&mut self, float: Code, int: Code, swap: bool) -> Option<()> {
        let pos = self.vals.len() - 2;
        let (a, b) = (self.vals[pos].kind, self.vals[pos + 1].kind);
        let (code, kind) = if a == b && matches!(a, Kind::I | Kind::B) {
            (int, Kind::I)
        } else {
            (float, Kind::N)
        };
        let mut b = self.get(pos + 1, kind)?;
        let mut a = self.get(pos, kind)?;
        if swap {
            (a, b) = (b, a);
        }
        self.vals.truncate(pos);
        self.push(Kind::B, None);
        self.emit(code, pos as Reg, a, b, 0, 0)
    }

    /// Compares the top values if one is null. Returns whether that worked.
    fn is_null(&mut self, activation: &mut Activation<'_, 'gc>) -> Option<bool> {
        let pos = self.vals.len() - 2;
        let defs = activation.avm2().class_defs();
        for (null, other) in [(pos, pos + 1), (pos + 1, pos)] {
            // XML objects have their own equality rules.
            if let Place::Const(Value::Null) = self.vals[null].place
                && let Some(c) = self.vals[other].class
                && ![defs.object, defs.xml, defs.xml_list].contains(&c)
            {
                let a = self.get(other, Kind::V)?;
                self.vals.truncate(pos);
                self.push(Kind::B, None);
                self.emit(Code::IsNull, pos as Reg, a, NONE, 0, 0)?;
                return Some(true);
            }
        }
        Some(false)
    }

    /// Jumps to an op if the top value is true, or false.
    fn condition(&mut self, mut on: bool, target: usize) -> Option<()> {
        let pos = self.vals.len() - 1;
        let val = self.vals[pos];
        if let Place::Reg(reg) = val.place
            && reg as usize == pos
        {
            while let Some(Ins {
                code: Code::NotB,
                a,
                ..
            }) = self.last_setting(reg).copied()
                && a == reg
            {
                self.rc.code.pop();
                on = !on;
            }
            if let Some(last) = self.last_setting(reg).copied()
                && let Some(code) = match last.code {
                    Code::LtN => Some(Code::JLtN),
                    Code::LeN => Some(Code::JLeN),
                    Code::EqN => Some(Code::JEqN),
                    Code::LtI => Some(Code::JLtI),
                    Code::LeI => Some(Code::JLeI),
                    Code::EqI => Some(Code::JEqI),
                    Code::IsNull => Some(Code::JNull),
                    _ => None,
                }
            {
                self.rc.code.pop();
                self.vals.pop();
                return self.branch(code, last.a, last.b, on, target);
            }
        }
        let (code, kind) = if val.kind == Kind::V {
            (Code::JV, Kind::V)
        } else {
            (Code::JB, Kind::B)
        };
        let a = self.get(pos, kind)?;
        self.vals.pop();
        self.branch(code, a, NONE, on, target)
    }

    fn const_object(&self, pos: usize) -> Option<Object<'gc>> {
        match self.vals[pos].place {
            Place::Const(value) => value.as_object(),
            _ => None,
        }
    }

    /// The class in a slot of an object that's always the same. Class
    /// definitions don't change after they're created.
    fn const_slot(&self, pos: usize, slot: usize) -> Option<Object<'gc>> {
        let object = self.const_object(pos)?;
        let is_const = object.vtable().is_const_slot(slot);
        let value = is_const.then(|| object.get_slot(slot))?.as_object()?;
        value.as_class_object().map(|_| value)
    }

    fn slot_class(
        &self,
        activation: &mut Activation<'_, 'gc>,
        pos: usize,
        slot: usize,
    ) -> Option<Class<'gc>> {
        let class = self.vals[pos].class.filter(|c| !c.is_interface())?;
        class
            .vtable()
            .slot_class(slot)?
            .get_class(activation)
            .ok()?
    }

    /// Pushes a constant with its class.
    fn push_object(&mut self, activation: &mut Activation<'_, 'gc>, value: Value<'gc>) {
        self.push_const(value);
        let top = self.vals.len() - 1;
        self.vals[top].class = Some(value.instance_class(activation));
    }

    fn get_slot(&mut self, activation: &mut Activation<'_, 'gc>, slot: usize) -> Option<()> {
        let pos = self.vals.len() - 1;
        if let Some(object) = self.const_slot(pos, slot) {
            self.vals.pop();
            self.push_object(activation, object.into());
            return Some(());
        }
        let class = self.slot_class(activation, pos, slot);
        let kind = Kind::of(class);
        let (a, d) = (self.get(pos, Kind::V)?, pos as Reg);
        self.vals.pop();
        self.push_kind(class);

        let code = [Code::LdN, Code::LdI, Code::LdU, Code::LdB, Code::LdV][kind as usize];
        // Load through a pointer that was only loaded for this.
        if a == d
            && matches!(kind, Kind::N | Kind::V)
            && let Some(last) = self.last_setting(d)
            && last.code == Code::LdV
        {
            last.code = if kind == Kind::N {
                Code::LdN2
            } else {
                Code::LdV2
            };
            last.t = slot.try_into().ok()?;
            return Some(());
        }
        self.emit(code, d, a, NONE, slot, 0)
    }

    fn set_slot(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        op: &Op<'gc>,
        slot: usize,
    ) -> Option<()> {
        let pos = self.vals.len() - 2;
        let from = self.vals[pos + 1].kind;
        if !matches!(op, Op::SetSlotNoCoerce { .. }) {
            let kind = Kind::of(self.slot_class(activation, pos, slot));
            // Coercing a `Value` can run code, so leave that to the handler.
            if from == Kind::V || kind == Kind::V {
                return self.regular(op, 2);
            }
            self.coerce(pos + 1, kind)?;
        }
        let kind = self.vals[pos + 1].kind;
        let b = self.get(pos + 1, kind)?;
        let a = self.get(pos, Kind::V)?;
        self.vals.truncate(pos);
        let code = [Code::StN, Code::StI, Code::StU, Code::StB, Code::StV][kind as usize];
        self.emit(code, 0, a, b, slot, 0)
    }

    /// Coerces a value like the regular op does.
    fn coerce_class(&mut self, pos: usize, class: Option<Class<'gc>>) -> Option<()> {
        let kind = Kind::of(class);
        if kind != Kind::V {
            return self.coerce(pos, kind);
        }
        let Some(class) = class else {
            return self.coerce(pos, Kind::V);
        };
        let val = self.vals[pos];
        if matches!(val.place, Place::Const(Value::Null))
            || val.class.is_some_and(|c| c.has_class_in_chain(class))
        {
            return Some(());
        }
        let a = self.get(pos, Kind::V)?;
        let op = self.add_op(&Op::Coerce { class });
        self.emit(Code::CoerceV, pos as Reg, a, 0, op, 0)?;
        self.vals[pos] = Val {
            kind: Kind::V,
            class: Some(class),
            place: Place::Reg(pos as Reg),
        };
        Some(())
    }

    /// Coerces the top value, and removes the one below it.
    fn coerce_swap_pop(&mut self, class: Class<'gc>) -> Option<()> {
        let pos = self.vals.len() - 1;
        self.coerce_class(pos, Some(class))?;
        let val = self.vals.pop()?;
        self.vals[pos - 1] = val;
        if matches!(val.place, Place::Reg(r) if r as usize == pos) {
            self.settle(pos - 1, val.kind)?;
        }
        Some(())
    }

    /// Emits a regular call, which replaces the receiver at `base`.
    fn call(&mut self, code: Code, base: usize, s: usize) -> Option<()> {
        for pos in base..self.vals.len() {
            self.settle(pos, Kind::V)?;
        }
        let args = self.vals.len() - 1 - base;
        self.emit(code, 0, base as Reg, 0, s, args)?;
        self.vals.truncate(base);
        Some(())
    }

    /// Translates the construction of an object by including the constructor.
    /// Returns `None` if that's not possible.
    fn construct(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        slot: usize,
        num_args: usize,
    ) -> Option<()> {
        let base = self.vals.len().checked_sub(num_args + 1)?;
        let class = self.const_slot(base, slot)?.as_class_object()?;
        let method = class.init_method()?;
        let callee = self.inlinable(activation, method, base)?;
        if !class.has_plain_instances() || !callee.accepts(class.instance_scope()) {
            return None;
        }
        self.rc.consts.push(class.into());
        let own = base as Reg;
        self.emit(Code::ConstV, own, NONE, NONE, self.rc.consts.len() - 1, 0)?;
        self.emit(Code::Alloc, own, own, NONE, 0, 0)?;
        self.vals[base].place = Place::Reg(own);
        // There's no use for the result.
        self.inline(method, callee, base, 0, own + 1)?;
        self.vals.truncate(base);
        self.push(Kind::V, Some(class.inner_class_definition()));
        Some(())
    }

    fn call_method(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        index: usize,
        num_args: usize,
        push_result: bool,
    ) -> Option<()> {
        let base = self.vals.len().checked_sub(num_args + 1)?;
        let class = self.vals[base].class.filter(|c| !c.is_interface());
        let object = self.const_object(base);
        let bound = object.and_then(|o| o.vtable().get_full_method(index));
        let method = match bound {
            Some(bound) => Some(bound.method),
            None => class.and_then(|c| c.vtable().get_method(index)),
        };
        let mut result = None;
        if let Some(method) = method {
            method.resolve_info(activation).ok()?;
            result = method.resolved_return_type();
        }
        let callee = method.and_then(|m| Some((m, self.inlinable(activation, m, base)?)));
        if let Some((method, callee)) = callee
            && bound.is_none_or(|b| callee.accepts(b.scope()))
        {
            let vals = self.vals.clone();
            // Nothing overrides static methods.
            let is_static = class.is_some_and(|c| c.is_c_class())
                && matches!(vals[base].place, Place::Reg(0))
                && !callee.needs_scope;
            let needs_guard = bound.is_none() && !is_static;
            if needs_guard {
                let receiver = self.get(base, Kind::V)?;
                self.emit(Code::Guard, 0, receiver, NONE, self.rc.inlined.len(), 0)?;
            }
            let guard = self.rc.code.len().wrapping_sub(1);
            self.inline(method, callee, base, index, base as Reg)?;
            if needs_guard {
                // The regular call.
                let vals = replace(&mut self.vals, vals);
                let code = take(&mut self.rc.code);
                self.call(Code::Call, base, index)?;
                self.push_unboxed(result)?;
                self.emit(Code::Jmp, 0, NONE, NONE, 1, code.len())?;
                let call = replace(&mut self.rc.code, code);
                self.calls.push((guard, call));
                self.vals = vals;
            }
            self.vals.truncate(base);
            self.push_kind(result);
        } else {
            self.call(Code::Call, base, index)?;
            self.push_unboxed(result)?;
        }
        if !push_result {
            self.vals.pop();
        }
        Some(())
    }

    /// The code of a method if it can be inlined for the operands at `base`.
    fn inlinable(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        method: Method<'gc>,
        base: usize,
    ) -> Option<&'gc RegCode<'gc>> {
        self.inline?;
        let mut rc = method.regcode()?;
        if rc.code.len() <= MAX_INLINED && rc.calls_left.get() != 0 {
            rc.calls_left.set(1);
            rc = activation.optimize(method, rc);
        }
        let room = base + rc.first_const;
        if rc.code.len() > MAX_INLINED
            || !rc.is_leaf
            || rc.params.len() != self.vals.len() - base - 1
            || room > MAX_FRAME
            || self.rc.first_const + self.rc.nums.len() + rc.nums.len() > 250
        {
            return None;
        }
        if room > self.rc.first_const {
            *self.room += room - self.rc.first_const;
            self.rc.first_const = room;
            self.changed = true;
        }
        Some(rc)
    }

    /// Adds the code of a method, whose operands are at `base`. The result ends
    /// up in `d`.
    fn inline(
        &mut self,
        method: Method<'gc>,
        callee: &RegCode<'gc>,
        base: usize,
        index: usize,
        d: Reg,
    ) -> Option<()> {
        let code = &callee.code[callee.prologue..];
        // Maps the registers of the method.
        let mut map: Vec<_> = (0..=255)
            .map(|r: Reg| r.wrapping_add(base as Reg))
            .collect();
        for (i, pos) in (base..self.vals.len()).enumerate() {
            if i > 0 {
                self.coerce_class(pos, method.resolved_param_config()[i - 1].param_type)?;
            }
            // Operands can stay where they are if the method doesn't change them.
            let kind = self.vals[pos].kind;
            if code.iter().any(|c| c.sets(i)) {
                self.settle(pos, kind)?;
            }
            if code.iter().any(|c| [c.a, c.b].contains(&(i as Reg))) {
                map[i] = self.get(pos, kind)?;
            }
        }
        for (i, bits) in callee.nums.iter().enumerate() {
            map[callee.first_const + i] = self.num_const(*bits)?;
        }
        let start = self.rc.code.len();
        let last = code.len() - 1;
        // The last result can be put in the right place directly.
        let is_target = |c: &Ins| c.code >= Code::LeaveV && c.t as usize == callee.prologue + last;
        let is_direct = last > 0
            && code[last].code == Code::Ret
            && code[last - 1].sets(code[last].a as usize)
            && !code.iter().any(is_target);
        let end = start + code.len() - is_direct as usize;
        for ins in &code[..end - start] {
            let mut ins = Ins {
                d: map[ins.d as usize],
                a: map[ins.a as usize],
                b: map[ins.b as usize],
                ..*ins
            };
            if ins.code == Code::ConstV {
                ins.s += self.rc.consts.len() as u16;
            } else if ins.code == Code::Ret {
                (ins.d, ins.t) = (d, end as u16);
                ins.code = if callee.result == Kind::V {
                    Code::LeaveV
                } else {
                    Code::LeaveN
                };
            } else if ins.code >= Code::LeaveV {
                ins.t = ins.t - callee.prologue as u16 + start as u16;
            }
            self.rc.code.push(ins);
        }
        if is_direct {
            self.rc.code[end - 1].d = d;
        }
        self.rc.consts.extend(&callee.consts);
        self.rc.inlined.push(Inlined {
            method,
            index,
            scope: callee.needs_scope.then_some(callee.scope),
            start,
            end,
        });
        for call in &callee.inlined {
            self.rc.inlined.push(Inlined {
                start: call.start - callee.prologue + start,
                end: call.end - callee.prologue + start,
                ..*call
            });
        }
        self.barrier = end;
        Some(())
    }

    /// Translates an op. Returns whether the next one can be reached from it.
    fn op(&mut self, activation: &mut Activation<'_, 'gc>, op: &Op<'gc>) -> Option<bool> {
        let class_defs = activation.avm2().class_defs();
        let top = self.vals.len().wrapping_sub(1);
        // The kinds of the top values.
        let kind = |n| {
            self.vals
                .get(top.wrapping_sub(n))
                .map_or(Kind::V, |v| v.kind)
        };
        let (b, a) = (kind(0), kind(1));
        let is_number = a.is_numeric() && b.is_numeric();
        // If one side is a number, then relational comparisons are numeric.
        let is_relation = a.is_numeric() || b.is_numeric();
        let is_equality = is_number || (a, b) == (Kind::B, Kind::B);
        match *op {
            Op::Nop
            | Op::CoerceA
            | Op::Debug { .. }
            | Op::DebugFile { .. }
            | Op::DebugLine { .. } => {}

            Op::PushDouble { value } => self.push_const(value.into()),
            Op::PushInt { value } => self.push_const(value.into()),
            Op::PushUint { value } => self.push_const(value.into()),
            Op::PushTrue => self.push_const(true.into()),
            Op::PushFalse => self.push_const(false.into()),
            Op::PushNull => self.push_const(Value::Null),
            Op::PushUndefined => self.push_const(Value::Undefined),
            Op::PushString { string } => {
                self.push_object(activation, string.into());
            }
            Op::GetScriptGlobals { script } if let Some(globals) = script.initialized_globals() => {
                self.push_object(activation, globals.into())
            }
            // Function closures have a new scope chain every time.
            Op::GetOuterScope { index } if self.method.bound_class().is_some() => {
                self.rc.needs_scope = true;
                let scope = self.rc.scope.get_unchecked(index).values();
                self.push_object(activation, scope);
            }

            Op::Pop => drop(self.vals.pop()?),
            Op::Dup => {
                let val = self.vals[top];
                self.vals.push(val);
                if matches!(val.place, Place::Reg(r) if r as usize == top) {
                    self.settle(top + 1, val.kind)?;
                }
            }
            Op::Swap => {
                let (a, b) = (self.vals[top - 1], self.vals[top]);
                self.regular(op, 2)?;
                self.push(Kind::V, b.class);
                self.push(Kind::V, a.class);
                self.coerce(top - 1, b.kind)?;
                self.coerce(top, a.kind)?;
            }
            Op::GetLocal { index } => self.get_local(index)?,
            Op::SetLocal { index } => self.set_local(index)?,
            Op::StoreLocal { index } => {
                self.set_local(index)?;
                self.vals.push(self.vals[index as usize]);
            }
            Op::Kill { index } => {
                self.unset(index as usize)?;
            }
            Op::IncLocal { index } => self.add_to_local(index, 1, Kind::N)?,
            Op::DecLocal { index } => self.add_to_local(index, -1, Kind::N)?,
            Op::IncLocalI { index } => self.add_to_local(index, 1, Kind::I)?,
            Op::DecLocalI { index } => self.add_to_local(index, -1, Kind::I)?,

            Op::Add { .. } if is_number => self.binary(Kind::N, Kind::N, Code::AddN)?,
            Op::Subtract { .. } => self.binary(Kind::N, Kind::N, Code::SubN)?,
            Op::Multiply => {
                self.binary(Kind::N, Kind::N, Code::MulN)?;
                if a.is_int() && b.is_int() {
                    // Integers have no negative zero.
                    self.add(0, Kind::N)?;
                }
            }
            Op::Divide => self.binary(Kind::N, Kind::N, Code::DivN)?,
            Op::Modulo => self.binary(Kind::N, Kind::N, Code::RemN)?,
            Op::Negate => self.unary(Kind::N, Code::NegN)?,
            Op::Increment => self.add(1, Kind::N)?,
            Op::Decrement => self.add(-1, Kind::N)?,
            Op::IncrementI => self.add(1, Kind::I)?,
            Op::DecrementI => self.add(-1, Kind::I)?,
            // These coerce the first operand first, unlike the other binary ops.
            Op::AddI if a != Kind::V => self.binary(Kind::I, Kind::I, Code::AddI)?,
            Op::SubtractI if a != Kind::V => self.binary(Kind::I, Kind::I, Code::SubI)?,
            Op::MultiplyI => self.binary(Kind::I, Kind::I, Code::MulI)?,
            Op::BitAnd => self.binary(Kind::I, Kind::I, Code::And)?,
            Op::BitOr => self.binary(Kind::I, Kind::I, Code::Or)?,
            Op::BitXor => self.binary(Kind::I, Kind::I, Code::Xor)?,
            Op::LShift => self.binary(Kind::I, Kind::I, Code::Shl)?,
            Op::RShift => self.binary(Kind::I, Kind::I, Code::Shr)?,
            Op::URShift => self.binary(Kind::I, Kind::U, Code::UShr)?,
            Op::BitNot => self.unary(Kind::I, Code::NotI)?,
            Op::NegateI => self.unary(Kind::I, Code::NegI)?,
            Op::Not => self.unary(Kind::B, Code::NotB)?,

            Op::CoerceD => self.coerce(top, Kind::N)?,
            Op::CoerceI => self.coerce(top, Kind::I)?,
            Op::CoerceU => self.coerce(top, Kind::U)?,
            Op::CoerceB => self.coerce(top, Kind::B)?,
            Op::Coerce { class } => self.coerce_class(top, Some(class))?,
            Op::CoerceDSwapPop => self.coerce_swap_pop(class_defs.number)?,
            Op::CoerceISwapPop => self.coerce_swap_pop(class_defs.int)?,
            Op::CoerceUSwapPop => self.coerce_swap_pop(class_defs.uint)?,
            Op::CoerceSwapPop { class } => self.coerce_swap_pop(class)?,

            Op::LessThan if is_relation => self.compare(Code::LtN, Code::LtI, false)?,
            Op::GreaterThan if is_relation => self.compare(Code::LtN, Code::LtI, true)?,
            Op::LessEquals if is_relation => self.compare(Code::LeN, Code::LeI, false)?,
            Op::GreaterEquals if is_relation => self.compare(Code::LeN, Code::LeI, true)?,
            Op::Equals | Op::StrictEquals if is_equality => {
                self.compare(Code::EqN, Code::EqI, false)?
            }
            Op::Equals if self.is_null(activation)? => {}

            Op::GetSlot { index } => self.get_slot(activation, index)?,
            Op::SetSlot { index }
            | Op::SetSlotCoerceI { index }
            | Op::SetSlotNoCoerce { index } => self.set_slot(activation, op, index)?,
            Op::GetPropertyFast { .. } if matches!(b, Kind::I | Kind::N) => {
                let index = self.get(top, b)?;
                let a = self.get(top - 1, Kind::V)?;
                self.vals.truncate(top - 1);
                self.push(Kind::V, None);
                let op = self.add_op(op);
                let is_int = b == Kind::I;
                self.emit(Code::Index, top as Reg - 1, a, index, op, is_int as usize)?;
            }

            Op::ConstructSlot { index, num_args }
                if self
                    .construct(activation, index, num_args as usize)
                    .is_some() => {}
            Op::CallMethod {
                index,
                num_args,
                push_return_value,
            } => {
                self.call_method(activation, index, num_args as usize, push_return_value)?;
            }
            Op::CallNative {
                num_args,
                push_return_value,
                return_kind,
                ..
            } => {
                let base = self.vals.len().checked_sub(num_args as usize + 1)?;
                let op = self.add_op(op);
                self.call(Code::CallNative, base, op)?;
                if push_return_value {
                    self.push(Kind::V, None);
                    self.coerce(base, return_kind)?;
                }
            }

            Op::Jump { offset } | Op::PopJump { offset } => {
                if let Op::PopJump { .. } = op {
                    self.vals.pop()?;
                }
                self.enter(offset)?;
                self.jump(offset)?;
                return Some(false);
            }
            Op::IfTrue { offset } => self.condition(true, offset)?,
            Op::IfFalse { offset } => self.condition(false, offset)?,
            Op::LookupSwitch(switch) => {
                let a = self.get(top, Kind::I)?;
                self.vals.pop();
                for (case, offset) in switch.case_offsets.iter().enumerate() {
                    let b = self.num_const(case as u64)?;
                    self.branch(Code::JEqI, a, b, true, offset.get())?;
                }
                self.enter(switch.default_offset.get())?;
                self.jump(switch.default_offset.get())?;
                return Some(false);
            }
            Op::ReturnValue { return_type } => {
                // Without a type, the value is known to already have the right one.
                if return_type.is_some() {
                    self.coerce_class(top, return_type)?;
                }
                let a = self.get(top, self.rc.result)?;
                self.emit(Code::Ret, 0, a, NONE, 0, 0)?;
                return Some(false);
            }
            Op::ReturnVoid { return_type } => {
                self.vals.truncate(self.num_locals);
                self.push_const(Activation::return_void(return_type));
                let a = self.get(self.num_locals, self.rc.result)?;
                self.emit(Code::Ret, 0, a, NONE, 0, 0)?;
                return Some(false);
            }

            _ => {
                if let Op::HasNext2 {
                    object_register,
                    index_register,
                } = op
                {
                    for local in [*object_register as usize, *index_register as usize] {
                        self.before_change(local)?;
                        self.settle(local, Kind::V)?;
                        self.vals[local].class = None;
                    }
                }
                let (pops, result) = self.effect(activation, op)?;
                self.regular(op, pops)?;
                if let Some(class) = result {
                    self.push_unboxed(class)?;
                }
                return Some(!matches!(op, Op::Throw));
            }
        }
        Some(true)
    }

    /// How many values an op pops, and the class of its result, if it has one.
    fn effect(
        &self,
        activation: &mut Activation<'_, 'gc>,
        op: &Op<'gc>,
    ) -> Option<(usize, Option<Option<Class<'gc>>>)> {
        let defs = activation.avm2().class_defs();
        let any = Some(None);
        let boolean = Some(Some(defs.boolean));
        let int = Some(Some(defs.int));
        Some(match *op {
            Op::GetScriptGlobals { script } => (0, Some(Some(script.global_class()))),
            Op::GetOuterScope { index } => {
                let scope = self.rc.scope.get_unchecked(index).values();
                (0, Some(Some(scope.instance_class(activation))))
            }
            Op::HasNext2 { .. } => (0, boolean),
            Op::LessThan
            | Op::GreaterThan
            | Op::LessEquals
            | Op::GreaterEquals
            | Op::Equals
            | Op::StrictEquals => (2, boolean),
            Op::PushNamespace { .. }
            | Op::GetScopeObject { .. }
            | Op::FindDef { .. }
            | Op::NewFunction { .. } => (0, any),
            Op::NewActivation { activation_class } => (0, Some(Some(activation_class))),
            Op::PopScope => (0, None),
            Op::PushScope { .. } | Op::PushWith | Op::SetGlobalSlot { .. } | Op::Throw => (1, None),
            Op::CoerceO
            | Op::ConvertO
            | Op::CheckFilter
            | Op::TypeOf
            | Op::NewClass { .. }
            | Op::EscXAttr
            | Op::EscXElem => (1, any),
            Op::CoerceS | Op::ConvertS => (1, Some(Some(defs.string))),
            Op::AsType { class } => (1, Some((Kind::of(Some(class)) == Kind::V).then_some(class))),
            Op::IsType { .. } => (1, boolean),
            Op::In | Op::IsTypeLate | Op::InstanceOf => (2, boolean),
            Op::Add { .. } | Op::NextName | Op::NextValue | Op::AsTypeLate | Op::HasNext => {
                (2, any)
            }
            Op::AddI | Op::SubtractI => (2, int),
            Op::Li8 | Op::Li16 | Op::Li32 | Op::Sxi1 | Op::Sxi8 | Op::Sxi16 => (1, int),
            Op::Lf32 | Op::Lf64 => (1, Some(Some(defs.number))),
            Op::Si8 | Op::Si16 | Op::Si32 | Op::Sf32 | Op::Sf64 => (2, None),
            Op::NewObject { num_args } => (num_args as usize * 2, any),
            Op::NewArray { num_args } => (num_args as usize, Some(Some(defs.array))),
            Op::ApplyType { num_types } => (num_types as usize + 1, any),
            Op::Call { num_args } => (num_args as usize + 2, any),
            Op::CallStatic { num_args, .. } | Op::Construct { num_args } => {
                (num_args as usize + 1, any)
            }
            Op::ConstructSlot { index, num_args } => {
                let object = self.vals.len().checked_sub(num_args as usize + 1)?;
                let class = self.slot_class(activation, object, index);
                (num_args as usize + 1, Some(class.and_then(|c| c.i_class())))
            }
            Op::ConstructSuper { num_args } => (num_args as usize + 1, None),
            Op::CallProperty {
                multiname,
                num_args,
            }
            | Op::CallPropLex {
                multiname,
                num_args,
            }
            | Op::CallSuper {
                multiname,
                num_args,
            }
            | Op::ConstructProp {
                multiname,
                num_args,
            } => (num_args as usize + 1 + lazy(&multiname), any),
            Op::CallPropVoid {
                multiname,
                num_args,
            } => (num_args as usize + 1 + lazy(&multiname), None),
            Op::GetPropertyStatic { multiname }
            | Op::GetPropertyFast { multiname }
            | Op::GetPropertySlow { multiname }
            | Op::GetSuper { multiname }
            | Op::GetDescendants { multiname } => (1 + lazy(&multiname), any),
            Op::DeleteProperty { multiname } => (1 + lazy(&multiname), boolean),
            Op::SetPropertyStatic { multiname }
            | Op::SetPropertyFast { multiname }
            | Op::SetPropertySlow { multiname }
            | Op::InitProperty { multiname }
            | Op::SetSuper { multiname } => (2 + lazy(&multiname), None),
            Op::FindProperty { multiname } | Op::FindPropStrict { multiname } => {
                (lazy(&multiname), any)
            }

            _ => return None,
        })
    }
}
