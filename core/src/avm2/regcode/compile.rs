//! The translation of verified ops into register code.

use super::inline::{self, Body, Call, Candidate, Step};
use super::{Ins, Kind, Reg, RegCode, SwitchTable};
use crate::avm2::activation::Activation;
use crate::avm2::class::Class;
use crate::avm2::error::Error;
use crate::avm2::method::{Method, NativeMethodImpl};
use crate::avm2::multiname::Multiname;
use crate::avm2::object::{Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::script::Script;
use crate::avm2::value::Value;
use crate::ecma_conversions::f64_to_wrapping_i32;
use crate::string::AvmString;

use std::cell::Cell;
use std::collections::HashMap;
use std::num::TryFromIntError;

#[derive(Clone, Copy, PartialEq)]
struct Ty<'gc> {
    kind: Kind,
    /// The declared class of a `Kind::V`, if known. The value is an instance
    /// of it, or null.
    class: Option<Class<'gc>>,
    is_null: bool,
    non_null: bool,
}

impl<'gc> Ty<'gc> {
    const fn new(kind: Kind) -> Self {
        Self {
            kind,
            class: None,
            is_null: false,
            non_null: false,
        }
    }

    const ANY: Self = Self::new(Kind::V);

    fn of(class: Option<Class<'gc>>) -> Self {
        let kind = Kind::of(class);
        Self {
            class: class.filter(|c| kind == Kind::V && !c.is_builtin_void()),
            ..Self::new(kind)
        }
    }

    /// The type of a value that's boxed even if its class has an unboxed kind.
    fn boxed(class: Option<Class<'gc>>) -> Self {
        Self {
            class: Self::of(class).class,
            ..Self::ANY
        }
    }

    fn is_numeric(self) -> bool {
        matches!(self.kind, Kind::N | Kind::I | Kind::U)
    }

    fn is_int(self) -> bool {
        matches!(self.kind, Kind::I | Kind::U)
    }

    fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else if self.kind == Kind::Dead || other.kind == Kind::Dead {
            Self::new(Kind::Dead)
        } else if self.is_numeric() && other.is_numeric() {
            Self::new(Kind::N)
        } else if self.kind == Kind::V && other.kind == Kind::V {
            let ty = if self.is_null {
                other
            } else if other.is_null || self.class == other.class {
                self
            } else {
                Self::ANY
            };
            Self {
                non_null: self.non_null && other.non_null,
                ..ty
            }
        } else {
            Self::ANY
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Const {
    Num(f64),
    Int(i32),
    Uint(u32),
    Bool(bool),
    /// An index into `RegCode::val_consts`.
    Val(u16),
}

/// Where a stack entry's value currently is.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// In the register belonging to its stack position.
    Own,
    /// In another register, which won't change while this entry exists.
    Reg(Reg),
    Const(Const),
}

#[derive(Clone, PartialEq)]
struct State<'gc> {
    locals: Vec<Ty<'gc>>,
    stack: Vec<(Ty<'gc>, Place)>,
}

struct Block {
    start: usize,
    end: usize,
    live_in: Vec<bool>,
}

/// The method can't be translated, and has to be interpreted. Errors that
/// come up during translation are thrown again when interpreting it.
struct Unsupported;

impl From<Error<'_>> for Unsupported {
    fn from(_: Error<'_>) -> Self {
        Self
    }
}

impl From<TryFromIntError> for Unsupported {
    fn from(_: TryFromIntError) -> Self {
        Self
    }
}

type Res<T> = Result<T, Unsupported>;

struct Compiler<'c, 'gc> {
    steps: &'c [Step<'gc>],
    /// The index of the method's own op that each step belongs to.
    origins: &'c [u32],
    /// The calls that are inlined.
    calls: Vec<Call<'gc>>,
    /// The calls that could be inlined.
    candidates: Vec<Candidate<'gc>>,
    return_class: Option<Class<'gc>>,
    num_locals: usize,
    first_const: usize,
    blocks: Vec<Block>,
    block_at: HashMap<usize, usize>,

    st: State<'gc>,
    code: Vec<Ins>,
    /// Code before this index can't be changed by peephole optimizations.
    barrier: usize,
    /// The stack position of the current method's first local, if that method
    /// is inlined.
    locals_at: Option<usize>,
    /// Loads before this index can't be combined with other instructions, as
    /// those belong to another method.
    load_barrier: usize,
    /// The length of the code that unboxes the parameters.
    prologue: usize,
    num_consts: Vec<u64>,
    val_consts: Vec<Value<'gc>>,
    classes: Vec<Class<'gc>>,
    scripts: Vec<Script<'gc>>,
    outer_classes: Vec<(usize, Class<'gc>)>,
    /// Whether the code may rely on the exact scope chain.
    fixed_outer: bool,
    /// Whether it does.
    uses_fixed_outer: bool,
    /// The ops that use their regular handler.
    gen_ops: Vec<Op<'gc>>,
    natives: Vec<NativeMethodImpl>,
    switches: Vec<SwitchTable>,
    /// Conversions that are needed on the taken edge of a conditional jump.
    stubs: Vec<Vec<Ins>>,
}

/// The number of instructions up to which a method is considered small.
const SMALL: usize = 100;

/// Translates a method. With `inline`, small methods that it calls are included
/// in its code, if those were already translated themselves.
pub fn compile<'gc>(
    activation: &mut Activation<'_, 'gc>,
    method: Method<'gc>,
    ops: &[Op<'gc>],
    inline: bool,
) -> Option<RegCode<'gc>> {
    let body = method.body()?;
    let num_locals = body.num_locals as usize;
    let max_stack = body.max_stack as usize;

    let steps = ops.iter().map(|op| Step::Op(*op)).collect::<Vec<_>>();
    let origins: Vec<_> = (0..steps.len() as u32).collect();
    let mut c = Compiler::new(
        method,
        &steps,
        &origins,
        Vec::new(),
        num_locals,
        max_stack,
        inline,
    )?;
    c.run(activation).ok()?;
    // Larger stack frames would limit how deep a recursive method can go.
    let is_recursive = c.candidates.iter().any(|c| c.method == method);
    if inline && !c.candidates.is_empty() && !is_recursive {
        for callee in &c.candidates {
            // Methods can only be inlined once this was done for them too.
            if let Some(rc) = callee.method.regcode()
                && rc.calls_left.get() != 0
                && rc.code.len() <= SMALL
            {
                activation.optimize(callee.method, rc, rc.outer);
            }
        }
        let e = inline::expand(
            &steps,
            activation,
            method,
            &c.candidates,
            num_locals,
            max_stack,
        );
        let mut expanded = Compiler::new(
            method,
            &e.steps,
            &e.origins,
            e.calls,
            num_locals,
            e.max_stack,
            inline,
        );
        if let Some(c) = &mut expanded
            && c.run(activation).is_ok()
        {
            return Some(c.finish(activation, method, inline));
        }
    }
    Some(c.finish(activation, method, inline))
}

/// What a method with this return type returns without a value.
fn void_result(class: Option<Class<'_>>) -> Value<'_> {
    match class {
        Some(c) if c.is_builtin_void() => Value::Undefined,
        Some(c) if c.is_builtin_numeric() => 0.into(),
        Some(c) if c.is_builtin_boolean() => false.into(),
        Some(_) => Value::Null,
        None => Value::Undefined,
    }
}

/// The number of values an op with this multiname pops for its lazy parts.
fn lazy(multiname: &Multiname<'_>) -> usize {
    multiname.has_lazy_name() as usize + multiname.has_lazy_ns() as usize
}

impl<'c, 'gc> Compiler<'c, 'gc> {
    fn new(
        method: Method<'gc>,
        steps: &'c [Step<'gc>],
        origins: &'c [u32],
        calls: Vec<Call<'gc>>,
        num_locals: usize,
        max_stack: usize,
        inline: bool,
    ) -> Option<Self> {
        let first_const = num_locals + max_stack;
        if first_const > 200 || steps.is_empty() {
            return None;
        }

        let mut locals = vec![Ty::ANY; num_locals];
        locals[0] = Ty {
            non_null: method.bound_class().is_some(),
            ..Ty::boxed(method.bound_class())
        };
        for (i, param) in method.resolved_param_config().iter().enumerate() {
            locals[i + 1] = Ty::of(param.param_type);
        }

        Some(Compiler {
            steps,
            origins,
            calls,
            candidates: Vec::new(),
            return_class: method.resolved_return_type(),
            num_locals,
            first_const,
            blocks: Vec::new(),
            block_at: HashMap::new(),
            st: State {
                locals,
                stack: Vec::new(),
            },
            code: Vec::new(),
            barrier: 0,
            locals_at: None,
            load_barrier: 0,
            prologue: 0,
            num_consts: Vec::new(),
            val_consts: Vec::new(),
            classes: Vec::new(),
            scripts: Vec::new(),
            outer_classes: Vec::new(),
            // Function closures have a new scope chain every time.
            fixed_outer: inline && method.bound_class().is_some(),
            uses_fixed_outer: false,
            gen_ops: Vec::new(),
            natives: Vec::new(),
            switches: Vec::new(),
            stubs: Vec::new(),
        })
    }

    fn finish(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        method: Method<'gc>,
        inline: bool,
    ) -> RegCode<'gc> {
        let params = method.resolved_param_config();
        let is_leaf = !method.is_variadic()
            && self.code[self.prologue..].iter().all(|ins| {
                !matches!(
                    ins,
                    Ins::Gen { .. }
                        | Ins::Alloc { .. }
                        | Ins::PushCall { .. }
                        | Ins::PopCall
                        | Ins::CallMethod { .. }
                        | Ins::CallNative { .. }
                        | Ins::Globals { .. }
                        | Ins::IndexI { .. }
                        | Ins::IndexN { .. }
                        | Ins::CoerceV { .. }
                        | Ins::VToN { .. }
                        | Ins::VToI { .. }
                        | Ins::VToU { .. }
                )
            });
        // `Step::Object` can only stand in for a fixed scope.
        let can_inline = self.fixed_outer
            && !method.is_variadic()
            && !method.sets_dxns()
            && self.outer_classes.is_empty()
            && !self.blocks[0].live_in[params.len() + 1..].contains(&true)
            && self.gen_ops.iter().all(inline::can_move)
            && inline::can_inline(self.steps);
        let needs_outer = self.uses_fixed_outer || !is_leaf;
        let body = can_inline.then(|| {
            Box::new(Body {
                steps: inline::body_steps(activation, self.steps),
                calls: self.calls.clone(),
                outer: needs_outer.then(|| activation.outer()),
                is_leaf,
                num_locals: self.num_locals,
                max_stack: self.first_const - self.num_locals,
            })
        });

        RegCode {
            params: params.iter().map(|p| Kind::of(p.param_type)).collect(),
            is_leaf,
            is_variadic: method.is_variadic(),
            scripts: std::mem::take(&mut self.scripts).into(),
            natives: std::mem::take(&mut self.natives).into(),
            num_consts: std::mem::take(&mut self.num_consts).into(),
            switches: std::mem::take(&mut self.switches).into(),
            val_consts: std::mem::take(&mut self.val_consts).into(),
            classes: std::mem::take(&mut self.classes).into(),
            first_const: self.first_const,
            outer: activation.outer(),
            uses_fixed_outer: self.uses_fixed_outer,
            outer_classes: std::mem::take(&mut self.outer_classes).into(),
            calls_left: Cell::new(match self.code.len() {
                _ if inline => 0,
                ..=SMALL => 25,
                _ => 50,
            }),
            code: std::mem::take(&mut self.code).into(),
            pushes_calls: self.calls.iter().any(|c| !c.is_leaf),
            calls: std::mem::take(&mut self.calls).into(),
            ops: std::mem::take(&mut self.gen_ops).into(),
            body,
        }
    }

    fn run(&mut self, activation: &mut Activation<'_, 'gc>) -> Res<()> {
        self.find_blocks();
        self.find_live_locals();

        // Find the types at the start of each block.
        let mut entries: Vec<Option<State<'gc>>> = Vec::new();
        entries.resize_with(self.blocks.len(), || None);
        let mut initial = self.st.clone();
        self.kill_dead(0, &mut initial);
        // The first block may be a jump target too, so unbox the parameters
        // to where its entry state wants them.
        let params = self.st.clone();
        entries[0] = Some(initial);

        let mut worklist = vec![0];
        while let Some(b) = worklist.pop() {
            self.st = entries[b].clone().unwrap();
            self.barrier = self.code.len();
            self.load_barrier = self.code.len();
            let succs = self.block_body(activation, b)?;
            for s in succs {
                let st = self.st.clone();
                self.merge_entry(&mut entries, &mut worklist, s, st)?;
            }
            if let Step::Guard { call } = self.steps[self.blocks[b].end - 1] {
                // The regular call.
                self.after_call(activation, call)?;
                let end = self.block_at[&self.calls[call as usize].end];
                let st = self.st.clone();
                self.merge_entry(&mut entries, &mut worklist, end, st)?;
            }
            self.reset_output();
        }

        // Generate the code.
        self.st = params;
        for i in 0..self.num_locals {
            // Parameters arrive boxed, in the frame.
            let i = i as Reg;
            let entry = entries[0].as_ref().unwrap().locals[i as usize].kind;
            if self.st.locals[i as usize].kind != Kind::V && entry != Kind::V {
                self.unbox(i, i, entry);
            }
        }
        self.prologue = self.code.len();
        let mut offsets = vec![0; self.blocks.len()];
        for b in 0..self.blocks.len() {
            let Some(entry) = entries[b].clone() else {
                continue;
            };
            offsets[b] = self.code.len() as u32;
            self.barrier = self.code.len();
            self.load_barrier = self.code.len();
            self.st = entry;
            let succs = self.block_body(activation, b)?;
            self.finish_block(activation, b, &succs, &entries)?;
        }
        for stub in std::mem::take(&mut self.stubs) {
            offsets.push(self.code.len() as u32);
            self.code.extend(stub);
        }

        for ins in &mut self.code {
            if let Some(t) = ins.target() {
                *t = offsets[*t as usize];
            }
        }
        for table in &mut self.switches {
            table.default = offsets[table.default as usize];
            for case in &mut table.cases {
                *case = offsets[*case as usize];
            }
        }
        Ok(())
    }

    /// Adds a state in which a block can be entered.
    fn merge_entry(
        &self,
        entries: &mut [Option<State<'gc>>],
        worklist: &mut Vec<usize>,
        block: usize,
        mut new: State<'gc>,
    ) -> Res<()> {
        for (_, place) in &mut new.stack {
            *place = Place::Own;
        }
        self.kill_dead(block, &mut new);
        if let Some(old) = &entries[block] {
            for (n, o) in new.locals.iter_mut().zip(&old.locals) {
                *n = o.join(*n);
            }
            if new.stack.len() != old.stack.len() {
                return Err(Unsupported);
            }
            for (n, o) in new.stack.iter_mut().zip(&old.stack) {
                n.0 = o.0.join(n.0);
            }
            if new == *old {
                return Ok(());
            }
        }
        entries[block] = Some(new);
        worklist.push(block);
        Ok(())
    }

    fn reset_output(&mut self) {
        self.candidates.clear();
        self.gen_ops.clear();
        self.code.clear();
        self.num_consts.clear();
        self.val_consts.clear();
        self.classes.clear();
        self.scripts.clear();
        self.outer_classes.clear();
        self.natives.clear();
        self.switches.clear();
        self.stubs.clear();
    }

    fn find_blocks(&mut self) {
        let mut leader = vec![false; self.steps.len() + 1];
        leader[0] = true;
        for i in 0..self.steps.len() {
            let (targets, ends) = self.jumps(i);
            for t in targets {
                leader[t] = true;
            }
            if ends {
                leader[i + 1] = true;
            }
        }
        let starts: Vec<_> = (0..self.steps.len()).filter(|i| leader[*i]).collect();
        for (n, &start) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(self.steps.len());
            self.block_at.insert(start, n);
            self.blocks.push(Block {
                start,
                end,
                live_in: vec![false; self.num_locals],
            });
        }
    }

    /// The blocks that can run after a block. A fallthrough comes last.
    fn successors(&self, b: usize) -> Vec<usize> {
        let last = self.blocks[b].end - 1;
        let (targets, _) = self.jumps(last);
        let mut succs: Vec<_> = targets.iter().map(|t| self.block_at[t]).collect();
        if let Step::Guard { .. } = self.steps[last] {
            // The regular call is handled separately, as it changes the stack.
            succs.clear();
        }
        let falls_through = match self.steps[last] {
            Step::Op(op) => !matches!(
                op,
                Op::Jump { .. }
                    | Op::PopJump { .. }
                    | Op::LookupSwitch(_)
                    | Op::ReturnValue { .. }
                    | Op::ReturnVoid { .. }
                    | Op::Throw
            ),
            Step::Return { .. } => targets.is_empty(),
            Step::LocalOp { .. }
            | Step::Object(_)
            | Step::Alloc { .. }
            | Step::Guard { .. }
            | Step::Enter { .. } => true,
        };
        if falls_through && b + 1 < self.blocks.len() {
            succs.push(b + 1);
        }
        succs
    }

    fn find_live_locals(&mut self) {
        let mut changed = true;
        while changed {
            changed = false;
            for b in (0..self.blocks.len()).rev() {
                let mut live = vec![false; self.num_locals];
                for s in self.successors(b) {
                    for (l, s) in live.iter_mut().zip(&self.blocks[s].live_in) {
                        *l |= s;
                    }
                }
                for step in self.steps[self.blocks[b].start..self.blocks[b].end]
                    .iter()
                    .rev()
                {
                    let Step::Op(op) = *step else {
                        continue;
                    };
                    match op {
                        Op::SetLocal { index } | Op::StoreLocal { index } | Op::Kill { index } => {
                            live[index as usize] = false
                        }
                        Op::GetLocal { index }
                        | Op::IncLocal { index }
                        | Op::IncLocalI { index }
                        | Op::DecLocal { index }
                        | Op::DecLocalI { index } => live[index as usize] = true,
                        Op::HasNext2 {
                            object_register,
                            index_register,
                        } => {
                            live[object_register as usize] = true;
                            live[index_register as usize] = true;
                        }
                        _ => {}
                    }
                }
                if live != self.blocks[b].live_in {
                    self.blocks[b].live_in = live;
                    changed = true;
                }
            }
        }
    }

    fn kill_dead(&self, block: usize, st: &mut State<'gc>) {
        for (ty, live) in st.locals.iter_mut().zip(&self.blocks[block].live_in) {
            if !live {
                *ty = Ty::new(Kind::Dead);
            }
        }
    }

    // Registers and constants

    fn own(&self, pos: usize) -> Reg {
        (self.num_locals + pos) as Reg
    }

    fn emit(&mut self, ins: Ins) {
        self.code.push(ins);
    }

    /// The last instruction, if it can still be changed.
    fn last(&mut self) -> Option<&mut Ins> {
        if self.code.len() > self.barrier {
            self.code.last_mut()
        } else {
            None
        }
    }

    /// Like `last`, for combining it with another instruction.
    fn last_load(&mut self) -> Option<Ins> {
        if self.code.len() > self.load_barrier {
            self.last().copied()
        } else {
            None
        }
    }

    fn const_num(&mut self, bits: u64) -> Res<Reg> {
        let i = match self.num_consts.iter().position(|c| *c == bits) {
            Some(i) => i,
            None => {
                self.num_consts.push(bits);
                self.num_consts.len() - 1
            }
        };
        Ok(Reg::try_from(self.first_const + i)?)
    }

    /// The object at a stack position, if it's always the same.
    fn const_object(&self, pos: usize) -> Option<Object<'gc>> {
        match self.st.stack[pos].1 {
            Place::Const(Const::Val(k)) => self.val_consts[k as usize].as_object(),
            _ => None,
        }
    }

    /// The class in a slot of an object that's always the same. Class
    /// definitions don't change after they're created.
    fn const_slot(&self, pos: usize, slot: usize) -> Option<Object<'gc>> {
        let object = self.const_object(pos)?;
        let value = object
            .vtable()
            .is_const_slot(slot)
            .then(|| object.get_slot(slot));
        value?.as_object().filter(|o| o.as_class_object().is_some())
    }

    /// Pushes an object that's always the same.
    fn push_object(&mut self, object: Value<'gc>, class: Option<Class<'gc>>) -> Res<()> {
        let k = self.const_val(object)?;
        let ty = Ty {
            non_null: true,
            ..Ty::boxed(class)
        };
        self.push(ty, Place::Const(Const::Val(k)));
        Ok(())
    }

    /// Returns the index of a `Value` constant.
    fn const_val(&mut self, value: Value<'gc>) -> Res<u16> {
        self.val_consts.push(value);
        Ok(u16::try_from(self.val_consts.len() - 1)?)
    }

    fn unbox(&mut self, d: Reg, a: Reg, kind: Kind) {
        self.emit(match kind {
            Kind::N => Ins::VToN { d, a },
            Kind::I => Ins::VToI { d, a },
            Kind::U => Ins::VToU { d, a },
            Kind::B => Ins::VToB { d, a },
            Kind::V | Kind::Dead => return,
        });
    }

    fn convert(&mut self, d: Reg, a: Reg, from: Kind, to: Kind) {
        self.emit(match (from, to) {
            (Kind::I | Kind::B, Kind::N) => Ins::IToN { d, a },
            (Kind::U, Kind::N) => Ins::UToN { d, a },
            (Kind::N, Kind::I | Kind::U) => Ins::NToI { d, a },
            (Kind::N, Kind::B) => Ins::NToB { d, a },
            (Kind::I | Kind::U, Kind::B) => Ins::IToB { d, a },
            (Kind::V, to) => return self.unbox(d, a, to),
            (Kind::N, Kind::V) => Ins::BoxN { d, a },
            (Kind::I, Kind::V) => Ins::BoxI { d, a },
            (Kind::U, Kind::V) => Ins::BoxU { d, a },
            (Kind::B, Kind::V) => Ins::BoxB { d, a },
            // The representation is the same.
            _ if d != a => Ins::MovN { d, a },
            _ => return,
        });
    }

    fn copy(&mut self, d: Reg, a: Reg, kind: Kind) {
        self.emit(if kind == Kind::V {
            Ins::MovV { d, a }
        } else {
            Ins::MovN { d, a }
        });
    }

    // The operand stack

    fn push(&mut self, ty: Ty<'gc>, place: Place) {
        self.st.stack.push((ty, place));
    }

    /// Pushes an entry in its own register, and returns that register.
    fn push_own(&mut self, ty: Ty<'gc>) -> Reg {
        self.push(ty, Place::Own);
        self.own(self.st.stack.len() - 1)
    }

    fn drop_top(&mut self, count: usize) {
        self.st.stack.truncate(self.st.stack.len() - count);
    }

    /// The position of the `n`-th entry from the top.
    fn top(&self, n: usize) -> usize {
        self.st.stack.len() - 1 - n
    }

    fn ty(&self, pos: usize) -> Ty<'gc> {
        self.st.stack[pos].0
    }

    /// Returns a register holding the entry unboxed as `want`.
    fn num(&mut self, pos: usize, want: Kind) -> Res<Reg> {
        let (ty, place) = self.st.stack[pos];
        let own = self.own(pos);
        let reg = match place {
            Place::Const(c) => {
                let bits = match (c, want) {
                    (Const::Num(n), Kind::N) => n.to_bits(),
                    (Const::Num(n), Kind::I | Kind::U) => f64_to_wrapping_i32(n) as u32 as u64,
                    (Const::Num(n), _) => (!n.is_nan() && n != 0.0) as u64,
                    (Const::Int(i), Kind::N) => (i as f64).to_bits(),
                    (Const::Int(i), Kind::I | Kind::U) => i as u32 as u64,
                    (Const::Int(i), _) => (i != 0) as u64,
                    (Const::Uint(i), Kind::N) => (i as f64).to_bits(),
                    (Const::Uint(i), Kind::I | Kind::U) => i as u64,
                    (Const::Uint(i), _) => (i != 0) as u64,
                    (Const::Bool(b), Kind::N) => (b as u32 as f64).to_bits(),
                    (Const::Bool(b), _) => b as u64,
                    (Const::Val(k), _) => {
                        self.emit(Ins::ConstV { d: own, k });
                        self.unbox(own, own, want);
                        return Ok(own);
                    }
                };
                return self.const_num(bits);
            }
            Place::Own => own,
            Place::Reg(r) => r,
        };
        let same = ty.kind == want || (ty.is_int() && matches!(want, Kind::I | Kind::U));
        if same || (ty.kind == Kind::B && matches!(want, Kind::I | Kind::U)) {
            return Ok(reg);
        }
        self.convert(own, reg, ty.kind, want);
        Ok(own)
    }

    /// Returns a frame slot holding the entry as a `Value`.
    fn val(&mut self, pos: usize) -> Res<Reg> {
        let (ty, place) = self.st.stack[pos];
        let own = self.own(pos);
        match place {
            Place::Const(c) => {
                let k = match c {
                    Const::Num(n) => self.const_val(n.into())?,
                    Const::Int(i) => self.const_val(i.into())?,
                    Const::Uint(i) => self.const_val(i.into())?,
                    Const::Bool(b) => self.const_val(b.into())?,
                    Const::Val(k) => k,
                };
                self.emit(Ins::ConstV { d: own, k });
                Ok(own)
            }
            Place::Own | Place::Reg(_) => {
                let reg = if let Place::Reg(r) = place { r } else { own };
                if ty.kind == Kind::V {
                    Ok(reg)
                } else {
                    self.convert(own, reg, ty.kind, Kind::V);
                    Ok(own)
                }
            }
        }
    }

    /// Like `val`, but the value ends up in the entry's own frame slot.
    fn val_own(&mut self, pos: usize) -> Res<()> {
        let a = self.val(pos)?;
        let d = self.own(pos);
        if a != d {
            self.emit(Ins::MovV { d, a });
        }
        Ok(())
    }

    /// Moves an entry to its own register, keeping its kind.
    fn settle(&mut self, pos: usize) -> Res<()> {
        let (ty, place) = self.st.stack[pos];
        if ty.kind == Kind::Dead {
            return Ok(());
        }
        if place != Place::Own {
            if ty.kind == Kind::V {
                self.val_own(pos)?;
            } else {
                let a = self.num(pos, ty.kind)?;
                self.emit(Ins::MovN {
                    d: self.own(pos),
                    a,
                });
            }
            self.st.stack[pos].1 = Place::Own;
        }
        Ok(())
    }

    fn settle_all(&mut self) -> Res<()> {
        for pos in 0..self.st.stack.len() {
            self.settle(pos)?;
        }
        Ok(())
    }

    fn local_reg(&self, index: u32) -> Reg {
        match self.locals_at {
            Some(base) => self.own(base + index as usize),
            None => index as Reg,
        }
    }

    fn local(&self, index: u32) -> Res<(Ty<'gc>, Place)> {
        let (ty, place) = match self.locals_at {
            Some(base) => self.st.stack[base + index as usize],
            None => (self.st.locals[index as usize], Place::Own),
        };
        if ty.kind == Kind::Dead {
            return Err(Unsupported);
        }
        let place = match place {
            Place::Own => Place::Reg(self.local_reg(index)),
            place => place,
        };
        Ok((ty, place))
    }

    fn set_local(&mut self, index: u32, keep: bool) -> Res<()> {
        let pos = self.top(0);
        let (ty, place) = self.st.stack[pos];
        let d = self.local_reg(index);
        if place != Place::Reg(d) {
            let mut aliased = false;
            for p in 0..pos {
                if self.st.stack[p].1 == Place::Reg(d) {
                    self.settle(p)?;
                    aliased = true;
                }
            }
            let own = self.own(pos);
            let is_val = ty.kind == Kind::V;
            let retarget = place == Place::Own && !aliased;
            let def = self.last().and_then(|i| i.dest());
            if let (true, Some((def, def_val))) = (retarget, def)
                && *def == own
                && def_val == is_val
            {
                *def = d;
            } else if is_val {
                if let Place::Const(Const::Val(k)) = place {
                    self.emit(Ins::ConstV { d, k });
                } else {
                    let a = self.val(pos)?;
                    self.emit(Ins::MovV { d, a });
                }
            } else {
                let a = self.num(pos, ty.kind)?;
                self.emit(Ins::MovN { d, a });
            }
        }
        if let Some(base) = self.locals_at {
            self.st.stack[base + index as usize] = (ty, Place::Own);
        } else {
            self.st.locals[index as usize] = ty;
        }
        if !keep {
            self.drop_top(1);
        } else if !matches!(place, Place::Const(_)) {
            self.st.stack[pos].1 = Place::Reg(d);
        }
        Ok(())
    }

    /// Settles entries that refer to a local that is about to change.
    fn before_local_change(&mut self, index: u32) -> Res<()> {
        for p in 0..self.st.stack.len() {
            if self.st.stack[p].1 == Place::Reg(index as Reg) {
                self.settle(p)?;
            }
        }
        Ok(())
    }

    // Ops

    fn binary(&mut self, operands: Kind, result: Kind, ins: fn(Reg, Reg, Reg) -> Ins) -> Res<()> {
        // The second operand is coerced first.
        let b = self.num(self.top(0), operands)?;
        let a = self.num(self.top(1), operands)?;
        // Fuse with a load that was only needed for this.
        let owns = (self.own(self.top(1)), self.own(self.top(0)));
        self.drop_top(2);
        let d = self.push_own(Ty::new(result));
        let ins = ins(d, a, b);
        let ins = match self.last_load().and_then(|last| ins.with_load(last, owns)) {
            Some(fused) => {
                self.code.pop();
                fused
            }
            None => ins,
        };
        self.emit(ins);
        Ok(())
    }

    fn unary(&mut self, operand: Kind, result: Kind, ins: fn(Reg, Reg) -> Ins) -> Res<()> {
        let a = self.num(self.top(0), operand)?;
        self.drop_top(1);
        let d = self.push_own(Ty::new(result));
        self.emit(ins(d, a));
        Ok(())
    }

    /// Converts the top entry to an unboxed kind.
    fn coerce(&mut self, to: Kind) -> Res<()> {
        self.coerce_at(self.top(0), to)
    }

    fn coerce_at(&mut self, pos: usize, to: Kind) -> Res<()> {
        let (ty, place) = self.st.stack[pos];
        if ty.kind == to {
            return Ok(());
        }
        if let Place::Const(c) = place
            && !matches!(c, Const::Val(_))
        {
            let c = match (c, to) {
                (Const::Num(n), Kind::I) => Const::Int(f64_to_wrapping_i32(n)),
                (Const::Num(n), Kind::U) => Const::Uint(f64_to_wrapping_i32(n) as u32),
                (Const::Int(i), Kind::N) => Const::Num(i as f64),
                (Const::Int(i), Kind::U) => Const::Uint(i as u32),
                (Const::Uint(i), Kind::N) => Const::Num(i as f64),
                (Const::Uint(i), Kind::I) => Const::Int(i as i32),
                (Const::Bool(b), Kind::N) => Const::Num(b as u32 as f64),
                (Const::Bool(b), Kind::I) => Const::Int(b as i32),
                (Const::Bool(b), Kind::U) => Const::Uint(b as u32),
                (Const::Num(n), _) => Const::Bool(!n.is_nan() && n != 0.0),
                (Const::Int(i), _) => Const::Bool(i != 0),
                (Const::Uint(i), _) => Const::Bool(i != 0),
                (c, _) => c,
            };
            self.st.stack[pos] = (Ty::new(to), Place::Const(c));
            return Ok(());
        }
        let r = self.num(pos, to)?;
        let place = if r == self.own(pos) {
            Place::Own
        } else {
            Place::Reg(r)
        };
        self.st.stack[pos] = (Ty::new(to), place);
        Ok(())
    }

    /// Removes the entry below the top one.
    fn swap_pop(&mut self) -> Res<()> {
        let pos = self.top(0);
        let (ty, place) = self.st.stack[pos];
        self.st.stack.remove(pos - 1);
        if place == Place::Own {
            let (d, a) = (self.own(pos - 1), self.own(pos));
            self.copy(d, a, ty.kind);
        }
        Ok(())
    }

    /// Adds a step's op to the ones that use their regular handler.
    fn gen_op(&mut self, i: usize) -> Res<u32> {
        let Step::Op(op) = self.steps[i] else {
            return Err(Unsupported);
        };
        self.gen_ops.push(op);
        Ok(u32::try_from(self.gen_ops.len() - 1)?)
    }

    /// Runs an op using its regular handler.
    fn generic(&mut self, i: usize, pops: usize, result: Option<Ty<'gc>>) -> Res<()> {
        for n in (0..pops).rev() {
            self.val_own(self.top(n))?;
        }
        let sp = self.own(self.st.stack.len());
        let op = self.gen_op(i)?;
        self.emit(Ins::Gen { sp, op });
        self.drop_top(pops);
        if let Some(ty) = result {
            let d = self.push_own(ty);
            self.unbox(d, d, ty.kind);
        }
        Ok(())
    }

    /// Boxes and pops a receiver and arguments, and returns the register that
    /// the receiver is in.
    fn call_operands(&mut self, num_args: u32) -> Res<Reg> {
        let pops = num_args as usize + 1;
        for n in (0..pops).rev() {
            self.val_own(self.top(n))?;
        }
        self.drop_top(pops);
        Ok(self.own(self.st.stack.len()))
    }

    fn slot_ty(
        &self,
        activation: &mut Activation<'_, 'gc>,
        object: Ty<'gc>,
        slot: usize,
    ) -> Res<Option<Option<Class<'gc>>>> {
        let Some(class) = object.class.filter(|c| !c.is_interface()) else {
            return Ok(None);
        };
        let Some(mut slot_class) = class.vtable().slot_class(slot) else {
            return Ok(None);
        };
        Ok(Some(slot_class.get_class(activation)?))
    }

    fn get_slot(&mut self, activation: &mut Activation<'_, 'gc>, slot: usize) -> Res<()> {
        let pos = self.top(0);
        let (object, place) = self.st.stack[pos];
        let ty = Ty::of(self.slot_ty(activation, object, slot)?.flatten());

        if let Some(value) = self.const_slot(pos, slot) {
            self.drop_top(1);
            return self.push_object(value.into(), ty.class);
        }

        let s = u16::try_from(slot)?;
        let a = self.val(pos)?;
        let own = self.own(pos);

        // Load through a pointer that was just loaded from another object.
        if place == Place::Own
            && let Some(Ins::LdV { d, a, s: s1 }) = self.last_load()
            && d == own
            && matches!(ty.kind, Kind::N | Kind::V)
        {
            let (s, s2) = (s1, s);
            *self.last().unwrap() = if ty.kind == Kind::N {
                Ins::LdN2 { d, a, s, s2 }
            } else {
                Ins::LdV2 { d, a, s, s2 }
            };
            self.st.stack[pos] = (ty, Place::Own);
            return Ok(());
        }

        let d = own;
        self.emit(match ty.kind {
            Kind::N => Ins::LdN { d, a, s },
            Kind::I => Ins::LdI { d, a, s },
            Kind::U => Ins::LdU { d, a, s },
            Kind::B => Ins::LdB { d, a, s },
            Kind::V | Kind::Dead => Ins::LdV { d, a, s },
        });
        self.st.stack[pos] = (ty, Place::Own);
        Ok(())
    }

    fn set_slot(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        i: usize,
        slot: usize,
        coerce: bool,
    ) -> Res<()> {
        let (value, object) = (self.top(0), self.top(1));
        let class = self.slot_ty(activation, self.ty(object), slot)?;
        let kind = class.map(Kind::of);
        let from = self.ty(value).kind;
        let unboxed = matches!(kind, Some(Kind::N | Kind::I | Kind::U | Kind::B));
        // Coercing a `Value` can run code, so leave that to the handler.
        if coerce && (from == Kind::V || !unboxed) {
            return self.generic(i, 2, None);
        }
        let s = u16::try_from(slot)?;
        if unboxed && from != Kind::V {
            let kind = kind.unwrap();
            let b = self.num(value, kind)?;
            let a = self.val(object)?;
            self.emit(match kind {
                Kind::N => Ins::StN { a, b, s },
                Kind::I => Ins::StI { a, b, s },
                Kind::U => Ins::StU { a, b, s },
                _ => Ins::StB { a, b, s },
            });
        } else {
            let b = self.val(value)?;
            let a = self.val(object)?;
            self.emit(Ins::StV { a, b, s });
        }
        self.drop_top(2);
        Ok(())
    }

    fn compare(
        &mut self,
        i: usize,
        swap: bool,
        float: fn(Reg, Reg, Reg) -> Ins,
        int: fn(Reg, Reg, Reg) -> Ins,
        coerce: bool,
    ) -> Res<()> {
        let (b, a) = (self.ty(self.top(0)), self.ty(self.top(1)));
        let ok = if coerce {
            // If one side is a number, then the comparison is numeric.
            a.is_numeric() || b.is_numeric()
        } else {
            (a.is_numeric() && b.is_numeric()) || (a.kind == Kind::B && b.kind == Kind::B)
        };
        if !ok {
            return self.generic(i, 2, Some(Ty::new(Kind::B)));
        }
        let use_int = a.kind == b.kind && matches!(a.kind, Kind::I | Kind::B);
        let kind = if use_int { Kind::I } else { Kind::N };
        let ins = if use_int { int } else { float };
        let mut rb = self.num(self.top(0), kind)?;
        let mut ra = self.num(self.top(1), kind)?;
        if swap {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.drop_top(2);
        let d = self.push_own(Ty::new(Kind::B));
        self.emit(ins(d, ra, rb));
        Ok(())
    }

    fn equals(&mut self, activation: &mut Activation<'_, 'gc>, i: usize) -> Res<()> {
        let (x, y) = (self.top(1), self.top(0));
        for (null, other) in [(x, y), (y, x)] {
            let other_ty = self.ty(other);
            let defs = activation.avm2().class_defs();
            // XML objects have their own equality rules.
            let plain = other_ty
                .class
                .is_some_and(|c| !c.is_builtin_object() && c != defs.xml && c != defs.xml_list);
            if self.ty(null).is_null && other_ty.kind == Kind::V && plain {
                let a = self.val(other)?;
                self.drop_top(2);
                let d = self.push_own(Ty::new(Kind::B));
                self.emit(Ins::IsNull { d, a });
                return Ok(());
            }
        }
        self.compare(
            i,
            false,
            |d, a, b| Ins::EqN { d, a, b },
            |d, a, b| Ins::EqI { d, a, b },
            false,
        )
    }

    /// Whether the next op converts the result to an integer.
    fn next_is_int_coercion(&self, i: usize) -> bool {
        !self.block_at.contains_key(&(i + 1))
            && matches!(
                self.steps.get(i + 1),
                Some(Step::Op(
                    Op::CoerceI | Op::CoerceU | Op::SetSlotCoerceI { .. }
                ))
            )
    }

    fn method_return(
        &self,
        activation: &mut Activation<'_, 'gc>,
        receiver: Ty<'gc>,
        index: usize,
    ) -> Res<Ty<'gc>> {
        let method = receiver
            .class
            .filter(|c| !c.is_interface())
            .and_then(|c| c.vtable().get_method(index));
        let Some(method) = method else {
            return Ok(Ty::ANY);
        };
        method.resolve_info(activation)?;
        Ok(Ty::of(method.resolved_return_type()))
    }

    fn return_value(&mut self, class: Option<Class<'gc>>) -> Res<()> {
        let pos = self.top(0);
        let want = Kind::of(class.or(self.return_class));
        if want != Kind::V && (class.is_some() || self.ty(pos).kind != Kind::V) {
            self.coerce(want)?;
        } else if let Some(class) = class {
            self.coerce_class(class)?;
        }
        let a = self.val(pos)?;
        self.drop_top(1);
        self.emit(Ins::Ret { a });
        Ok(())
    }

    fn coerce_class(&mut self, class: Class<'gc>) -> Res<()> {
        self.coerce_class_at(self.top(0), class)
    }

    fn coerce_class_at(&mut self, pos: usize, class: Class<'gc>) -> Res<()> {
        let ty = Ty::of(Some(class));
        if ty.kind != Kind::V {
            return self.coerce_at(pos, ty.kind);
        }
        let a = self.val(pos)?;
        let i = match self.classes.iter().position(|c| *c == class) {
            Some(i) => i,
            None => {
                self.classes.push(class);
                self.classes.len() - 1
            }
        };
        let class = u16::try_from(i)?;
        let d = self.own(pos);
        self.emit(Ins::CoerceV { d, a, class });
        self.st.stack[pos] = (ty, Place::Own);
        Ok(())
    }

    /// Translates a block, except for entering its successors, which are
    /// returned.
    fn block_body(&mut self, activation: &mut Activation<'_, 'gc>, b: usize) -> Res<Vec<usize>> {
        let (start, end) = (self.blocks[b].start, self.blocks[b].end);
        for i in start..end {
            self.op(activation, i)?;
        }
        Ok(self.successors(b))
    }

    fn op(&mut self, activation: &mut Activation<'_, 'gc>, i: usize) -> Res<()> {
        let any = Some(Ty::ANY);
        let boolean = Some(Ty::new(Kind::B));
        let int = Some(Ty::new(Kind::I));
        let op = match self.steps[i] {
            Step::Op(op) => {
                self.locals_at = None;
                op
            }
            Step::LocalOp { op, base } => {
                self.locals_at = Some(base as usize);
                op
            }
            Step::Object(object) => {
                let class = object.instance_class(activation);
                return self.push_object(object, Some(class));
            }
            Step::Alloc { call } => return self.alloc(call),
            Step::Guard { call } => return self.guard(call),
            Step::Enter { call } => return self.enter_call(call),
            Step::Return {
                call,
                class,
                is_void,
            } => {
                if is_void {
                    let k = self.const_val(void_result(class))?;
                    self.push(Ty::ANY, Place::Const(Const::Val(k)));
                    return self.leave_call(call, None);
                }
                return self.leave_call(call, class);
            }
        };
        match op {
            Op::Nop
            | Op::CoerceA
            | Op::Debug { .. }
            | Op::DebugFile { .. }
            | Op::DebugLine { .. }
            | Op::BkptLine { .. } => {}

            Op::PushDouble { value } => {
                self.push(Ty::new(Kind::N), Place::Const(Const::Num(value)))
            }
            Op::PushInt { value } => self.push(Ty::new(Kind::I), Place::Const(Const::Int(value))),
            Op::PushUint { value } => self.push(Ty::new(Kind::U), Place::Const(Const::Uint(value))),
            Op::PushTrue => self.push(Ty::new(Kind::B), Place::Const(Const::Bool(true))),
            Op::PushFalse => self.push(Ty::new(Kind::B), Place::Const(Const::Bool(false))),
            Op::PushNull => {
                let k = self.const_val(Value::Null)?;
                let ty = Ty {
                    is_null: true,
                    ..Ty::ANY
                };
                self.push(ty, Place::Const(Const::Val(k)));
            }
            Op::PushUndefined => {
                let k = self.const_val(Value::Undefined)?;
                self.push(Ty::ANY, Place::Const(Const::Val(k)));
            }
            Op::PushString { string } => {
                let string: AvmString<'gc> = string.into();
                let k = self.const_val(string.into())?;
                let class = activation.avm2().class_defs().string;
                self.push(Ty::of(Some(class)), Place::Const(Const::Val(k)));
            }
            Op::PushNamespace { .. } => self.generic(i, 0, any)?,

            Op::Pop => self.drop_top(1),
            Op::Dup => {
                let pos = self.top(0);
                let (ty, place) = self.st.stack[pos];
                let place = match place {
                    Place::Own => Place::Reg(self.own(pos)),
                    place => place,
                };
                self.push(ty, place);
            }
            Op::Swap => {
                let (x, y) = (self.top(1), self.top(0));
                self.settle(x)?;
                self.settle(y)?;
                // Go through a third register, past the end of the stack.
                let (tx, ty) = (self.ty(x), self.ty(y));
                let temp = self.own(y + 1);
                if temp as usize >= self.first_const {
                    return Err(Unsupported);
                }
                let (rx, ry) = (self.own(x), self.own(y));
                for (d, a, t) in [(temp, rx, tx), (rx, ry, ty), (ry, temp, tx)] {
                    self.copy(d, a, t.kind);
                }
                self.st.stack[x].0 = ty;
                self.st.stack[y].0 = tx;
            }

            Op::GetLocal { index } => {
                let (ty, place) = self.local(index)?;
                self.push(ty, place);
            }
            Op::SetLocal { index } => self.set_local(index, false)?,
            Op::StoreLocal { index } => self.set_local(index, true)?,
            Op::Kill { index } => {
                let k = self.const_val(Value::Undefined)?;
                self.push(Ty::ANY, Place::Const(Const::Val(k)));
                self.set_local(index, false)?;
            }
            Op::IncLocal { index } | Op::DecLocal { index } => {
                let by = if matches!(op, Op::IncLocal { .. }) {
                    1.0
                } else {
                    -1.0
                };
                let (ty, place) = self.local(index)?;
                self.push(ty, place);
                self.push(Ty::new(Kind::N), Place::Const(Const::Num(by)));
                self.binary(Kind::N, Kind::N, |d, a, b| Ins::AddN { d, a, b })?;
                self.set_local(index, false)?;
            }
            Op::IncLocalI { index } | Op::DecLocalI { index } => {
                let k = if matches!(op, Op::IncLocalI { .. }) {
                    1
                } else {
                    -1
                };
                let (ty, place) = self.local(index)?;
                self.push(ty, place);
                self.add_int(k)?;
                self.set_local(index, false)?;
            }

            Op::Add { .. } => {
                let (b, a) = (self.ty(self.top(0)), self.ty(self.top(1)));
                if a.is_numeric() && b.is_numeric() {
                    self.binary(Kind::N, Kind::N, |d, a, b| Ins::AddN { d, a, b })?;
                } else {
                    self.generic(i, 2, any)?;
                }
            }
            Op::Subtract { .. } => {
                self.binary(Kind::N, Kind::N, |d, a, b| Ins::SubN { d, a, b })?
            }
            Op::Multiply => {
                let (b, a) = (self.ty(self.top(0)), self.ty(self.top(1)));
                if a.is_int() && b.is_int() {
                    self.binary(Kind::N, Kind::N, |d, a, b| Ins::MulInt { d, a, b })?;
                } else {
                    self.binary(Kind::N, Kind::N, |d, a, b| Ins::MulN { d, a, b })?;
                }
            }
            Op::Divide => self.binary(Kind::N, Kind::N, |d, a, b| Ins::DivN { d, a, b })?,
            Op::Modulo => self.binary(Kind::N, Kind::N, |d, a, b| Ins::RemN { d, a, b })?,
            Op::Negate => self.unary(Kind::N, Kind::N, |d, a| Ins::NegN { d, a })?,
            Op::Increment | Op::Decrement => {
                let by = if matches!(op, Op::Increment) { 1 } else { -1 };
                if self.ty(self.top(0)).is_int() && self.next_is_int_coercion(i) {
                    self.add_int(by)?;
                } else {
                    self.push(Ty::new(Kind::N), Place::Const(Const::Num(by as f64)));
                    self.binary(Kind::N, Kind::N, |d, a, b| Ins::AddN { d, a, b })?;
                }
            }
            Op::IncrementI => self.add_int(1)?,
            Op::DecrementI => self.add_int(-1)?,
            // Unlike the other binary ops, this coerces the first operand
            // first, so avoid the case where the order matters.
            Op::AddI if self.ty(self.top(1)).kind == Kind::V => self.generic(i, 2, int)?,
            Op::SubtractI if self.ty(self.top(1)).kind == Kind::V => self.generic(i, 2, int)?,
            Op::AddI => self.binary(Kind::I, Kind::I, |d, a, b| Ins::AddI { d, a, b })?,
            Op::SubtractI => self.binary(Kind::I, Kind::I, |d, a, b| Ins::SubI { d, a, b })?,
            Op::MultiplyI => self.binary(Kind::I, Kind::I, |d, a, b| Ins::MulI { d, a, b })?,
            Op::NegateI => self.unary(Kind::I, Kind::I, |d, a| Ins::NegI { d, a })?,
            Op::BitAnd => self.binary(Kind::I, Kind::I, |d, a, b| Ins::And { d, a, b })?,
            Op::BitOr => self.binary(Kind::I, Kind::I, |d, a, b| Ins::Or { d, a, b })?,
            Op::BitXor => self.binary(Kind::I, Kind::I, |d, a, b| Ins::Xor { d, a, b })?,
            Op::BitNot => self.unary(Kind::I, Kind::I, |d, a| Ins::NotI { d, a })?,
            Op::LShift => self.binary(Kind::I, Kind::I, |d, a, b| Ins::Shl { d, a, b })?,
            Op::RShift => self.binary(Kind::I, Kind::I, |d, a, b| Ins::Shr { d, a, b })?,
            Op::URShift => self.binary(Kind::I, Kind::U, |d, a, b| Ins::UShr { d, a, b })?,

            Op::CoerceD => self.coerce(Kind::N)?,
            Op::CoerceI => self.coerce(Kind::I)?,
            Op::CoerceU => self.coerce(Kind::U)?,
            Op::CoerceB => self.coerce(Kind::B)?,
            Op::CoerceDSwapPop => {
                self.coerce(Kind::N)?;
                self.swap_pop()?;
            }
            Op::CoerceISwapPop => {
                self.coerce(Kind::I)?;
                self.swap_pop()?;
            }
            Op::CoerceUSwapPop => {
                self.coerce(Kind::U)?;
                self.swap_pop()?;
            }
            Op::Coerce { class } => self.coerce_class(class)?,
            Op::CoerceSwapPop { class } => {
                self.coerce_class(class)?;
                self.swap_pop()?;
            }
            Op::CoerceO => self.generic(i, 1, any)?,
            Op::CoerceS | Op::ConvertS => {
                let class = activation.avm2().class_defs().string;
                self.generic(i, 1, Some(Ty::of(Some(class))))?;
            }
            Op::Not => {
                self.coerce(Kind::B)?;
                self.unary(Kind::B, Kind::B, |d, a| Ins::NotB { d, a })?;
            }

            Op::LessThan => self.compare(
                i,
                false,
                |d, a, b| Ins::LtN { d, a, b },
                |d, a, b| Ins::LtI { d, a, b },
                true,
            )?,
            Op::GreaterThan => self.compare(
                i,
                true,
                |d, a, b| Ins::LtN { d, a, b },
                |d, a, b| Ins::LtI { d, a, b },
                true,
            )?,
            Op::LessEquals => self.compare(
                i,
                false,
                |d, a, b| Ins::LeN { d, a, b },
                |d, a, b| Ins::LeI { d, a, b },
                true,
            )?,
            Op::GreaterEquals => self.compare(
                i,
                true,
                |d, a, b| Ins::LeN { d, a, b },
                |d, a, b| Ins::LeI { d, a, b },
                true,
            )?,
            Op::Equals => self.equals(activation, i)?,
            Op::StrictEquals => self.compare(
                i,
                false,
                |d, a, b| Ins::EqN { d, a, b },
                |d, a, b| Ins::EqI { d, a, b },
                false,
            )?,

            Op::GetSlot { index } => self.get_slot(activation, index)?,
            Op::SetSlot { index } => self.set_slot(activation, i, index, true)?,
            Op::SetSlotCoerceI { index } => self.set_slot(activation, i, index, true)?,
            Op::SetSlotNoCoerce { index } => self.set_slot(activation, i, index, false)?,

            Op::HasNext2 {
                object_register,
                index_register,
            } => {
                self.before_local_change(object_register)?;
                self.before_local_change(index_register)?;
                for local in [object_register, index_register] {
                    let kind = self.st.locals[local as usize].kind;
                    if kind == Kind::Dead {
                        return Err(Unsupported);
                    }
                    self.convert(local as Reg, local as Reg, kind, Kind::V);
                }
                self.generic(i, 0, boolean)?;
                self.st.locals[object_register as usize] = Ty::ANY;
                self.st.locals[index_register as usize] = Ty::new(Kind::N);
                self.unbox(index_register as Reg, index_register as Reg, Kind::N);
            }

            // Calls
            Op::Call { num_args } => self.generic(i, num_args as usize + 2, any)?,
            Op::CallMethod {
                index,
                num_args,
                push_return_value,
            } => {
                let receiver = self.ty(self.top(num_args as usize));
                let base = self.top(num_args as usize);
                self.candidates.extend(Candidate::call(
                    i,
                    receiver.class,
                    self.const_object(base),
                    index,
                    num_args,
                    base,
                    push_return_value,
                ));
                let ty = self.method_return(activation, receiver, index)?;
                let a = self.call_operands(num_args)?;
                self.emit(Ins::CallMethod {
                    a,
                    args: num_args as u8,
                    index: index as u32,
                });
                if push_return_value {
                    self.push_own(ty);
                    self.unbox(a, a, ty.kind);
                }
            }
            Op::CallNative {
                method,
                num_args,
                push_return_value,
                return_kind,
            } => {
                self.natives.push(method);
                let native = u16::try_from(self.natives.len() - 1)?;
                let a = self.call_operands(num_args)?;
                self.emit(Ins::CallNative {
                    a,
                    args: num_args as u8,
                    native,
                });
                if push_return_value {
                    self.push_own(Ty::new(return_kind));
                    self.unbox(a, a, return_kind);
                }
            }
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
            } => self.generic(i, num_args as usize + 1 + lazy(&multiname), any)?,
            Op::CallPropVoid {
                multiname,
                num_args,
            } => self.generic(i, num_args as usize + 1 + lazy(&multiname), None)?,
            Op::CallStatic { num_args, .. } => self.generic(i, num_args as usize + 1, any)?,
            Op::Construct { num_args } => self.generic(i, num_args as usize + 1, any)?,
            Op::ConstructSlot { index, num_args } => {
                let object = self.ty(self.top(num_args as usize));
                let base = self.top(num_args as usize);
                if let Some(class) = self
                    .const_slot(base, index)
                    .and_then(|o| o.as_class_object())
                {
                    self.candidates
                        .extend(Candidate::construct(i, class, num_args, base));
                }
                let class = self.slot_ty(activation, object, index)?.flatten();
                let ty = Ty::boxed(class.and_then(|c| c.i_class()));
                self.generic(i, num_args as usize + 1, Some(ty))?;
            }
            Op::ConstructSuper { num_args } => self.generic(i, num_args as usize + 1, None)?,

            // Properties
            Op::GetPropertyFast { .. }
                if matches!(self.ty(self.top(0)).kind, Kind::I | Kind::N) =>
            {
                let kind = self.ty(self.top(0)).kind;
                let b = self.num(self.top(0), kind)?;
                let a = self.val(self.top(1))?;
                self.drop_top(2);
                let d = self.push_own(Ty::ANY);
                let op = self.gen_op(i)?;
                self.emit(if kind == Kind::I {
                    Ins::IndexI { d, a, b, op }
                } else {
                    Ins::IndexN { d, a, b, op }
                });
            }
            Op::GetPropertyStatic { multiname }
            | Op::GetPropertyFast { multiname }
            | Op::GetPropertySlow { multiname }
            | Op::GetSuper { multiname }
            | Op::GetDescendants { multiname } => self.generic(i, 1 + lazy(&multiname), any)?,
            Op::DeleteProperty { multiname } => self.generic(i, 1 + lazy(&multiname), boolean)?,
            Op::SetPropertyStatic { multiname }
            | Op::SetPropertyFast { multiname }
            | Op::SetPropertySlow { multiname }
            | Op::InitProperty { multiname }
            | Op::SetSuper { multiname } => self.generic(i, 2 + lazy(&multiname), None)?,
            Op::In | Op::IsTypeLate | Op::InstanceOf => self.generic(i, 2, boolean)?,
            Op::NextName | Op::NextValue | Op::AsTypeLate => self.generic(i, 2, any)?,
            Op::HasNext => self.generic(i, 2, any)?,

            // Scopes
            Op::PushScope { .. } | Op::PushWith => self.generic(i, 1, None)?,
            Op::PopScope => self.generic(i, 0, None)?,
            Op::GetOuterScope { index } => {
                let scope = activation.outer().get_unchecked(index).values();
                let class = scope.instance_class(activation);
                if self.fixed_outer && matches!(scope, Value::Object(_)) {
                    self.uses_fixed_outer = true;
                    self.push_object(scope, Some(class))?;
                    return Ok(());
                }
                if !self.outer_classes.contains(&(index, class)) {
                    self.outer_classes.push((index, class));
                }
                let ty = Ty {
                    non_null: true,
                    ..Ty::boxed(Some(class))
                };
                self.generic(i, 0, Some(ty))?;
            }
            Op::GetScopeObject { .. } => self.generic(i, 0, any)?,
            Op::GetScriptGlobals { script } if let Some(globals) = script.initialized_globals() => {
                self.push_object(globals.into(), Some(script.global_class()))?
            }
            Op::GetScriptGlobals { script } => {
                self.scripts.push(script);
                let script_index = u16::try_from(self.scripts.len() - 1)?;
                let d = self.push_own(Ty::of(Some(script.global_class())));
                self.emit(Ins::Globals {
                    d,
                    script: script_index,
                });
            }
            Op::FindDef { .. } => self.generic(i, 0, any)?,
            Op::FindProperty { multiname } | Op::FindPropStrict { multiname } => {
                self.generic(i, lazy(&multiname), any)?
            }
            Op::SetGlobalSlot { .. } => self.generic(i, 1, None)?,

            // Other objects
            Op::NewActivation { activation_class } => {
                self.generic(i, 0, Some(Ty::of(Some(activation_class))))?
            }
            Op::NewObject { num_args } => self.generic(i, num_args as usize * 2, any)?,
            Op::NewArray { num_args } => {
                let class = activation.avm2().class_defs().array;
                self.generic(i, num_args as usize, Some(Ty::of(Some(class))))?
            }
            Op::NewFunction { .. } => self.generic(i, 0, any)?,
            Op::NewClass { .. } | Op::ConvertO | Op::CheckFilter | Op::TypeOf => {
                self.generic(i, 1, any)?
            }
            Op::ApplyType { num_types } => self.generic(i, num_types as usize + 1, any)?,
            Op::EscXAttr | Op::EscXElem => self.generic(i, 1, any)?,
            Op::IsType { .. } => self.generic(i, 1, boolean)?,
            Op::AsType { class } => {
                self.generic(i, 1, Some(Ty::boxed(Some(class))))?;
            }

            // Memory
            Op::Li8 | Op::Li16 | Op::Li32 | Op::Sxi1 | Op::Sxi8 | Op::Sxi16 => {
                self.generic(i, 1, int)?
            }
            Op::Lf32 | Op::Lf64 => self.generic(i, 1, Some(Ty::new(Kind::N)))?,
            Op::Si8 | Op::Si16 | Op::Si32 | Op::Sf32 | Op::Sf64 => self.generic(i, 2, None)?,

            Op::Throw => self.generic(i, 1, None)?,
            Op::ReturnValue { return_type } => self.return_value(return_type)?,
            Op::ReturnVoid { return_type } => {
                // There may be no stack, but there's always local 0.
                let k = self.const_val(void_result(return_type))?;
                self.emit(Ins::ConstV { d: 0, k });
                self.emit(Ins::Ret { a: 0 });
            }

            // Handled by `finish_block`; only take their operand here.
            Op::Jump { .. } => {}
            Op::PopJump { .. } => self.drop_top(1),
            Op::IfTrue { .. } | Op::IfFalse { .. } => self.condition()?,
            Op::LookupSwitch(ref switch) => {
                let a = self.num(self.top(0), Kind::I)?;
                self.drop_top(1);
                self.settle_all()?;
                let table = self.switches.len() as u32;
                self.switches.push(SwitchTable {
                    default: self.block_at[&self.step_of(switch.default_offset.get())] as u32,
                    cases: switch
                        .case_offsets
                        .iter()
                        .map(|t| self.block_at[&self.step_of(t.get())] as u32)
                        .collect(),
                });
                self.emit(Ins::Switch { a, table });
            }

            Op::Bkpt | Op::Dxns { .. } | Op::DxnsLate | Op::NewCatch { .. } | Op::Timestamp => {
                return Err(Unsupported);
            }
        }
        Ok(())
    }

    fn add_int(&mut self, k: i32) -> Res<()> {
        let kind = if self.ty(self.top(0)).kind == Kind::U {
            Kind::U
        } else {
            Kind::I
        };
        let a = self.num(self.top(0), kind)?;
        self.drop_top(1);
        let d = self.push_own(Ty::new(Kind::I));
        self.emit(Ins::AddIK { d, a, k });
        Ok(())
    }

    /// Emits a conditional jump whose `on` and target aren't set yet.
    fn condition(&mut self) -> Res<()> {
        let pos = self.top(0);
        let own = self.own(pos);
        let (ty, place) = self.st.stack[pos];
        let mut on = true;
        let mut jump = None;
        let t = 0;
        if place == Place::Own && ty.kind == Kind::B {
            while let Some(&mut Ins::NotB { d, a }) = self.last()
                && d == own
                && a == own
            {
                self.code.pop();
                on = !on;
            }
            jump = match self.last().copied() {
                Some(Ins::LtN { d, a, b }) if d == own => Some(Ins::JLtN { a, b, on, t }),
                Some(Ins::LeN { d, a, b }) if d == own => Some(Ins::JLeN { a, b, on, t }),
                Some(Ins::EqN { d, a, b }) if d == own => Some(Ins::JEqN { a, b, on, t }),
                Some(Ins::LtI { d, a, b }) if d == own => Some(Ins::JLtI { a, b, on, t }),
                Some(Ins::LeI { d, a, b }) if d == own => Some(Ins::JLeI { a, b, on, t }),
                Some(Ins::EqI { d, a, b }) if d == own => Some(Ins::JEqI { a, b, on, t }),
                Some(Ins::IsNull { d, a }) if d == own => Some(Ins::JNull { a, on, t }),
                _ => None,
            };
            if jump.is_some() {
                self.code.pop();
            }
        }
        let jump = match jump {
            Some(jump) => jump,
            None if ty.kind == Kind::V => Ins::JV {
                a: self.val(pos)?,
                on,
                t,
            },
            None => Ins::JB {
                a: self.num(pos, Kind::B)?,
                on,
                t,
            },
        };
        self.drop_top(1);
        self.settle_all()?;
        self.emit(jump);
        Ok(())
    }

    /// Emits the conversions needed to enter a block.
    fn enter(&mut self, entry: &State<'gc>) {
        for (i, ty) in entry.locals.iter().enumerate() {
            let from = self.st.locals[i].kind;
            if ty.kind != Kind::Dead && ty.kind != from {
                self.convert(i as Reg, i as Reg, from, ty.kind);
            }
        }
        for (pos, (ty, _)) in entry.stack.iter().enumerate() {
            let from = self.st.stack[pos].0.kind;
            if ty.kind != Kind::Dead && ty.kind != from {
                let r = self.own(pos);
                self.convert(r, r, from, ty.kind);
            }
        }
    }

    /// Jumps to the end of a block's code to another block.
    fn jump_to(&mut self, from: usize, to: usize) {
        if to != from + 1 {
            self.emit(Ins::Jmp { t: to as u32 });
        }
    }

    /// Sets the target of a conditional jump to a block, by way of the code
    /// that was emitted after the jump, if any.
    fn finish_stub(&mut self, jump: usize, block: usize) {
        let mut stub = self.code.split_off(jump + 1);
        let target = if stub.is_empty() {
            block
        } else {
            stub.push(Ins::Jmp { t: block as u32 });
            self.stubs.push(stub);
            self.blocks.len() + self.stubs.len() - 1
        };
        *self.code[jump].target().unwrap() = target as u32;
    }

    // Inlined calls

    /// Checks that a call would run the method that's inlined.
    fn guard(&mut self, call: u16) -> Res<()> {
        let base = self.calls[call as usize].base;
        self.val_own(base)?;
        self.st.stack[base].1 = Place::Own;
        self.settle_all()?;
        self.emit(Ins::Guard {
            a: self.own(base),
            call,
            t: 0,
        });
        self.st.stack[base].0.non_null = true;
        Ok(())
    }

    /// Changes the stack like a call does. Returns the kind of the result.
    fn after_call(&mut self, activation: &mut Activation<'_, 'gc>, call: u16) -> Res<Kind> {
        let Call { base, index, .. } = self.calls[call as usize];
        let push_result = self.calls[call as usize].push_result;
        let ty = self.method_return(activation, self.ty(base), index as usize)?;
        self.st.stack.truncate(base);
        if push_result {
            self.push_own(ty);
        }
        Ok(ty.kind)
    }

    /// Calls a method that isn't the one that's inlined.
    fn regular_call(&mut self, activation: &mut Activation<'_, 'gc>, call: u16) -> Res<()> {
        let Call { base, index, .. } = self.calls[call as usize];
        let push_result = self.calls[call as usize].push_result;
        let args = self.st.stack.len() - 1 - base;
        for pos in base..=base + args {
            self.val_own(pos)?;
        }
        let a = self.own(base);
        let args = args as u8;
        self.emit(Ins::CallMethod { a, args, index });
        let kind = self.after_call(activation, call)?;
        if push_result {
            self.unbox(a, a, kind);
        }
        Ok(())
    }

    /// Replaces the first operand of a constructor call with a new object.
    fn alloc(&mut self, call: u16) -> Res<()> {
        let base = self.calls[call as usize].base;
        let class = self.calls[call as usize].constructs.ok_or(Unsupported)?;
        let k = self.const_val(class.into())?;
        self.emit(Ins::Alloc {
            d: self.own(base),
            k,
        });
        let ty = Ty {
            non_null: true,
            ..Ty::boxed(Some(class.inner_class_definition()))
        };
        self.st.stack[base] = (ty, Place::Own);
        Ok(())
    }

    /// Turns the operands of a call into the locals of the inlined method.
    fn enter_call(&mut self, call: u16) -> Res<()> {
        let Call { method, base, .. } = self.calls[call as usize];
        if !self.ty(base).non_null {
            let a = self.val(base)?;
            self.emit(Ins::NullCheck { a });
            self.st.stack[base].0.non_null = true;
        }
        if !self.calls[call as usize].uses_receiver {
            self.st.stack[base] = (Ty::new(Kind::Dead), Place::Own);
        }
        for (i, param) in method.resolved_param_config().iter().enumerate() {
            let pos = base + 1 + i;
            if pos == self.st.stack.len() {
                let k = self.const_val(param.default_value.ok_or(Unsupported)?)?;
                self.push(Ty::ANY, Place::Const(Const::Val(k)));
            }
            let Some(class) = param.param_type else {
                continue;
            };
            let ty = self.ty(pos);
            let is_null = ty.is_null && Kind::of(Some(class)) == Kind::V;
            if !is_null && !ty.class.is_some_and(|c| c.has_class_in_chain(class)) {
                self.coerce_class_at(pos, class)?;
            }
        }
        while self.st.stack.len() < base + self.calls[call as usize].num_locals {
            self.push(Ty::new(Kind::Dead), Place::Own);
        }
        self.load_barrier = self.code.len();
        if self.calls[call as usize].is_leaf {
            self.calls[call as usize].code_start = self.code.len() as u32;
        } else {
            self.emit(Ins::PushCall { call });
        }
        Ok(())
    }

    /// Replaces the locals of an inlined method with its result.
    fn leave_call(&mut self, call: u16, class: Option<Class<'gc>>) -> Res<()> {
        let base = self.calls[call as usize].base;
        let return_class = self.calls[call as usize].method.resolved_return_type();
        let pos = self.top(0);
        let want = Kind::of(class.or(return_class));
        if want != Kind::V && self.calls[call as usize].push_result {
            self.coerce(want)?;
        } else if let Some(class) = class {
            self.coerce_class(class)?;
        }

        let is_leaf = self.calls[call as usize].is_leaf;
        if is_leaf {
            self.calls[call as usize].code_end = self.code.len() as u32;
        }
        if self.calls[call as usize].constructs.is_some() {
            self.st.stack.truncate(base + 1);
            if !is_leaf {
                self.emit(Ins::PopCall);
            }
            self.load_barrier = self.code.len();
            return Ok(());
        }

        let (ty, place) = self.st.stack[pos];
        self.st.stack.truncate(base);
        if self.calls[call as usize].push_result {
            let (from, to) = (self.own(pos), self.own(base));
            let place = match place {
                Place::Own => {
                    let is_val = ty.kind == Kind::V;
                    match self.last().and_then(|i| i.dest()) {
                        Some((d, val)) if *d == from && val == is_val => *d = to,
                        _ => self.copy(to, from, ty.kind),
                    }
                    Place::Own
                }
                // The other locals are gone after this.
                Place::Reg(r) if r >= to => {
                    if r != to {
                        self.copy(to, r, ty.kind);
                    }
                    Place::Own
                }
                place => place,
            };
            self.push(ty, place);
        }
        if !is_leaf {
            self.emit(Ins::PopCall);
        }
        self.load_barrier = self.code.len();
        Ok(())
    }

    fn finish_block(
        &mut self,
        activation: &mut Activation<'_, 'gc>,
        b: usize,
        succs: &[usize],
        entries: &[Option<State<'gc>>],
    ) -> Res<()> {
        let entry = |s: usize| entries[s].as_ref().ok_or(Unsupported);
        let last = self.steps[self.blocks[b].end - 1];
        match last {
            Step::Guard { call } => {
                let jump = self.code.len() - 1;
                let st = self.st.clone();
                self.regular_call(activation, call)?;
                let end = self.block_at[&self.calls[call as usize].end];
                self.enter(entry(end)?);
                self.finish_stub(jump, end);
                self.st = st;
                self.enter(entry(succs[0])?);
            }
            Step::Return { .. } if !self.jumps(self.blocks[b].end - 1).0.is_empty() => {
                self.settle_all()?;
                self.enter(entry(succs[0])?);
                self.jump_to(b, succs[0]);
            }
            Step::Op(Op::IfTrue { .. } | Op::IfFalse { .. }) => {
                let negate = matches!(last, Step::Op(Op::IfFalse { .. }));
                let jump = self.code.len() - 1;
                self.enter(entry(succs[0])?);
                self.finish_stub(jump, succs[0]);
                if negate {
                    self.code[jump].negate();
                }
                if let Some(&next) = succs.get(1) {
                    self.enter(entry(next)?);
                }
            }
            Step::Op(Op::LookupSwitch(_)) => {
                for &s in succs {
                    let before = self.code.len();
                    self.enter(entry(s)?);
                    if self.code.len() != before {
                        return Err(Unsupported);
                    }
                }
            }
            Step::Op(Op::ReturnValue { .. } | Op::ReturnVoid { .. } | Op::Throw) => {}
            Step::Op(Op::Jump { .. } | Op::PopJump { .. }) => {
                self.settle_all()?;
                self.enter(entry(succs[0])?);
                self.jump_to(b, succs[0]);
            }
            _ => {
                // Falls through to the next block.
                let &[next] = succs else {
                    return Err(Unsupported);
                };
                self.settle_all()?;
                self.enter(entry(next)?);
            }
        }
        Ok(())
    }

    /// The steps that a step can jump to, and whether it ends a block.
    fn jumps(&self, i: usize) -> (Vec<usize>, bool) {
        match self.steps[i] {
            Step::Op(
                Op::Jump { offset }
                | Op::PopJump { offset }
                | Op::IfTrue { offset }
                | Op::IfFalse { offset },
            ) => (vec![offset], true),
            Step::Op(Op::LookupSwitch(switch)) => {
                let targets = switch.case_offsets.iter().chain([&switch.default_offset]);
                (targets.map(|t| self.step_of(t.get())).collect(), true)
            }
            Step::Op(Op::ReturnValue { .. } | Op::ReturnVoid { .. } | Op::Throw) => (vec![], true),
            Step::Return { call, .. } => {
                let end = self.calls[call as usize].end;
                if end == i + 1 {
                    (vec![], false)
                } else {
                    (vec![end], true)
                }
            }
            // The regular call that this can fall back to continues at the end
            // of the inlined one.
            Step::Guard { call } => (vec![self.calls[call as usize].end], true),
            _ => (vec![], false),
        }
    }

    /// The first step that belongs to one of the method's own ops.
    fn step_of(&self, op: usize) -> usize {
        self.origins.partition_point(|o| (*o as usize) < op)
    }
}
