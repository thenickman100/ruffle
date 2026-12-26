//! The execution of register code.

use super::{Ins, Kind, Reg, RegCode, compile};
use crate::avm2::activation::Activation;
use crate::avm2::error::{Error, make_null_or_undefined_error};
use crate::avm2::function::FunctionArgs;
use crate::avm2::index::ArrayIndex;
use crate::avm2::method::Method;
use crate::avm2::object::{ClassObject, Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::stack::StackFrame;
use crate::avm2::value::Value;
use crate::ecma_conversions::f64_to_wrapping_i32;

use std::cell::Cell;
use std::mem::DropGuard;

impl<'gc> Activation<'_, 'gc> {
    pub fn run_regcode(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        if !rc.pushes_calls {
            return self.run_regcode_inner(method, rc, frame);
        }
        // An error can leave inlined methods on the call stack.
        let calls = self.avm2().call_stack().borrow().len();
        let result = self.run_regcode_inner(method, rc, frame);
        if result.is_err() {
            let mc = self.gc();
            self.avm2().call_stack().borrow_mut(mc).truncate(calls);
        }
        result
    }

    fn run_regcode_inner(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        // Use the smallest register file that fits.
        match rc.first_const + rc.num_consts.len() {
            0..=16 => self.run_regcode_sized::<16>(method, rc, frame),
            17..=32 => self.run_regcode_sized::<32>(method, rc, frame),
            33..=64 => self.run_regcode_sized::<64>(method, rc, frame),
            65..=128 => self.run_regcode_sized::<128>(method, rc, frame),
            _ => self.run_regcode_sized::<256>(method, rc, frame),
        }
    }

    fn run_regcode_sized<const N: usize>(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        let mut regs = [0u64; N];
        regs[rc.first_const..rc.first_const + rc.num_consts.len()].copy_from_slice(&rc.num_consts);
        let code = &*rc.code;
        let ops = &*rc.ops;
        let mut pc = 0;

        // Masking the index removes the bounds check.
        macro_rules! reg {
            ($r:expr) => {
                regs[$r as usize & (N - 1)]
            };
        }
        macro_rules! n {
            ($r:expr) => {
                f64::from_bits(reg!($r))
            };
        }
        macro_rules! i {
            ($r:expr) => {
                reg!($r) as i32
            };
        }
        macro_rules! set_n {
            ($r:expr, $v:expr) => {
                reg!($r) = f64::to_bits($v)
            };
        }
        macro_rules! set_i {
            ($r:expr, $v:expr) => {
                reg!($r) = ($v) as u32 as u64
            };
        }
        macro_rules! set_b {
            ($r:expr, $v:expr) => {
                reg!($r) = ($v) as u64
            };
        }
        macro_rules! v {
            ($r:expr) => {
                frame[$r as usize]
            };
        }
        macro_rules! object {
            ($value:expr) => {
                match $value {
                    Value::Object(object) => object,
                    value => return Err(self.slot_on_null(rc, pc, value)),
                }
            };
        }
        macro_rules! as_n {
            ($value:expr) => {
                match $value {
                    Value::Number(n) => n,
                    value => value.coerce_to_number(self)?,
                }
            };
        }
        macro_rules! to_n {
            ($d:expr, $value:expr) => {{
                let value = as_n!($value);
                set_n!($d, value)
            }};
        }
        macro_rules! ld {
            ($o:expr, $s:expr) => {
                as_n!(object!(v!($o).get()).get_slot($s as usize))
            };
        }
        macro_rules! ld2 {
            ($o:expr, $s:expr, $s2:expr) => {{
                let object = object!(object!(v!($o).get()).get_slot($s as usize));
                as_n!(object.get_slot($s2 as usize))
            }};
        }
        macro_rules! store_primitive {
            ($a:expr, $s:expr, $value:expr) => {{
                let value = $value;
                object!(v!($a).get())
                    .base()
                    .set_slot_primitive($s as usize, value);
            }};
        }
        macro_rules! store {
            ($a:expr, $s:expr, $value:expr) => {{
                let value = $value;
                object!(v!($a).get()).set_slot_no_coerce($s as usize, value, self.gc());
            }};
        }
        macro_rules! jump {
            ($t:expr) => {{
                let target = $t as usize;
                if target < pc {
                    self.timeout_check()?;
                }
                pc = target;
            }};
        }

        loop {
            let ins = code[pc];
            pc += 1;
            match ins {
                Ins::MovN { d, a } => reg!(d) = reg!(a),
                Ins::MovV { d, a } => v!(d).set(v!(a).get()),
                Ins::ConstV { d, k } => v!(d).set(rc.val_consts[k as usize]),

                Ins::AddN { d, a, b } => set_n!(d, n!(a) + n!(b)),
                Ins::SubN { d, a, b } => set_n!(d, n!(a) - n!(b)),
                Ins::MulN { d, a, b } => set_n!(d, n!(a) * n!(b)),
                Ins::DivN { d, a, b } => set_n!(d, n!(a) / n!(b)),
                Ins::RemN { d, a, b } => set_n!(d, n!(a) % n!(b)),
                Ins::NegN { d, a } => set_n!(d, -n!(a)),
                Ins::MulInt { d, a, b } => set_n!(d, n!(a) * n!(b) + 0.0),

                Ins::AddI { d, a, b } => set_i!(d, i!(a).wrapping_add(i!(b))),
                Ins::AddIK { d, a, k } => set_i!(d, i!(a).wrapping_add(k)),
                Ins::SubI { d, a, b } => set_i!(d, i!(a).wrapping_sub(i!(b))),
                Ins::MulI { d, a, b } => set_i!(d, i!(a).wrapping_mul(i!(b))),
                Ins::And { d, a, b } => set_i!(d, i!(a) & i!(b)),
                Ins::Or { d, a, b } => set_i!(d, i!(a) | i!(b)),
                Ins::Xor { d, a, b } => set_i!(d, i!(a) ^ i!(b)),
                Ins::Shl { d, a, b } => set_i!(d, i!(a) << (i!(b) & 0x1F)),
                Ins::Shr { d, a, b } => set_i!(d, i!(a) >> (i!(b) & 0x1F)),
                Ins::UShr { d, a, b } => set_i!(d, i!(a) as u32 >> (i!(b) & 0x1F)),
                Ins::NotI { d, a } => set_i!(d, !i!(a)),
                Ins::NegI { d, a } => set_i!(d, i!(a).wrapping_neg()),

                Ins::IToN { d, a } => set_n!(d, i!(a) as f64),
                Ins::UToN { d, a } => set_n!(d, i!(a) as u32 as f64),
                Ins::NToI { d, a } => set_i!(d, f64_to_wrapping_i32(n!(a))),
                Ins::NToB { d, a } => set_b!(d, !n!(a).is_nan() && n!(a) != 0.0),
                Ins::IToB { d, a } => set_b!(d, i!(a) != 0),
                Ins::NotB { d, a } => set_b!(d, reg!(a) == 0),

                Ins::VToN { d, a } => to_n!(d, v!(a).get()),
                Ins::VToI { d, a } => set_i!(d, v!(a).get().coerce_to_i32(self)?),
                Ins::VToU { d, a } => set_i!(d, v!(a).get().coerce_to_u32(self)?),
                Ins::VToB { d, a } => set_b!(d, v!(a).get().coerce_to_boolean()),
                Ins::BoxN { d, a } => v!(d).set(Value::Number(n!(a))),
                Ins::BoxI { d, a } => v!(d).set(Value::Integer(i!(a))),
                Ins::BoxU { d, a } => v!(d).set((i!(a) as u32).into()),
                Ins::BoxB { d, a } => v!(d).set(Value::Bool(reg!(a) != 0)),

                Ins::LtN { d, a, b } => set_b!(d, n!(a) < n!(b)),
                Ins::LeN { d, a, b } => set_b!(d, n!(a) <= n!(b)),
                Ins::EqN { d, a, b } => set_b!(d, n!(a) == n!(b)),
                Ins::LtI { d, a, b } => set_b!(d, i!(a) < i!(b)),
                Ins::LeI { d, a, b } => set_b!(d, i!(a) <= i!(b)),
                Ins::EqI { d, a, b } => set_b!(d, i!(a) == i!(b)),
                Ins::IsNull { d, a } => {
                    set_b!(d, matches!(v!(a).get(), Value::Null | Value::Undefined))
                }

                Ins::Jmp { t } => jump!(t),
                Ins::JLtN { a, b, on, t } => {
                    if (n!(a) < n!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JLeN { a, b, on, t } => {
                    if (n!(a) <= n!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JEqN { a, b, on, t } => {
                    if (n!(a) == n!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JLtI { a, b, on, t } => {
                    if (i!(a) < i!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JLeI { a, b, on, t } => {
                    if (i!(a) <= i!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JEqI { a, b, on, t } => {
                    if (i!(a) == i!(b)) == on {
                        jump!(t)
                    }
                }
                Ins::JB { a, on, t } => {
                    if (reg!(a) != 0) == on {
                        jump!(t)
                    }
                }
                Ins::JV { a, on, t } => {
                    if v!(a).get().coerce_to_boolean() == on {
                        jump!(t)
                    }
                }
                Ins::JNull { a, on, t } => {
                    if matches!(v!(a).get(), Value::Null | Value::Undefined) == on {
                        jump!(t)
                    }
                }
                Ins::Switch { a, table } => {
                    let table = &rc.switches[table as usize];
                    let target = table.cases.get(i!(a) as usize).unwrap_or(&table.default);
                    jump!(*target)
                }

                Ins::LdN { d, a, s } => to_n!(d, object!(v!(a).get()).get_slot(s as usize)),
                Ins::LdI { d, a, s } => {
                    let value = object!(v!(a).get()).get_slot(s as usize);
                    set_i!(d, value.coerce_to_i32(self)?)
                }
                Ins::LdU { d, a, s } => {
                    let value = object!(v!(a).get()).get_slot(s as usize);
                    set_i!(d, value.coerce_to_u32(self)?)
                }
                Ins::LdB { d, a, s } => {
                    let value = object!(v!(a).get()).get_slot(s as usize);
                    set_b!(d, value.coerce_to_boolean())
                }
                Ins::LdV { d, a, s } => {
                    let value = object!(v!(a).get()).get_slot(s as usize);
                    v!(d).set(value)
                }
                Ins::LdN2 { d, a, s, s2 } => {
                    let object = object!(object!(v!(a).get()).get_slot(s as usize));
                    to_n!(d, object.get_slot(s2 as usize))
                }
                Ins::LdV2 { d, a, s, s2 } => {
                    let object = object!(object!(v!(a).get()).get_slot(s as usize));
                    v!(d).set(object.get_slot(s2 as usize))
                }

                Ins::StN { a, b, s } => store_primitive!(a, s, Value::Number(n!(b))),
                Ins::StI { a, b, s } => store_primitive!(a, s, Value::Integer(i!(b))),
                Ins::StU { a, b, s } => store_primitive!(a, s, (i!(b) as u32).into()),
                Ins::StB { a, b, s } => store_primitive!(a, s, Value::Bool(reg!(b) != 0)),
                Ins::StV { a, b, s } => store!(a, s, v!(b).get()),

                Ins::CoerceV { d, a, class } => {
                    let class = rc.classes[class as usize];
                    let value = match v!(a).get() {
                        value @ Value::Object(o) if o.instance_class() == class => value,
                        value => value.coerce_to_type(self, class)?,
                    };
                    v!(d).set(value)
                }
                Ins::AddLd { d, a, o, s } => set_n!(d, n!(a) + ld!(o, s)),
                Ins::SubLd { d, a, o, s } => set_n!(d, n!(a) - ld!(o, s)),
                Ins::MulLd { d, a, o, s } => set_n!(d, n!(a) * ld!(o, s)),
                Ins::AddLd2 { d, a, o, s, s2 } => set_n!(d, n!(a) + ld2!(o, s, s2)),
                Ins::SubLd2 { d, a, o, s, s2 } => set_n!(d, n!(a) - ld2!(o, s, s2)),
                Ins::MulLd2 { d, a, o, s, s2 } => set_n!(d, n!(a) * ld2!(o, s, s2)),

                Ins::Alloc { d, k } => v!(d).set(self.alloc(rc.val_consts[k as usize])?),
                Ins::PushCall { call } => self.push_inlined(rc, call),
                Ins::PopCall => self.pop_inlined(),
                Ins::NullCheck { a } => {
                    let value = v!(a).get();
                    if matches!(value, Value::Null | Value::Undefined) {
                        return Err(self.slot_on_null(rc, pc, value));
                    }
                }
                Ins::Guard { a, call, t } => {
                    if !rc.is_inlined(v!(a).get(), call) {
                        jump!(t)
                    }
                }
                Ins::CallMethod { a, args, index } => {
                    let first = a as usize + 1;
                    let args = FunctionArgs::from_cell_slice(&frame[first..first + args as usize]);
                    let receiver = v!(a).get();
                    let value = if let Value::Object(object) = receiver
                        && let Some(callee) = object.vtable().get_full_method(index as usize)
                        && let Some(rc) = callee.method.regcode()
                        && rc.accepts(self, callee.scope(), args.len())
                    {
                        let (scope, superclass) = (callee.scope(), callee.super_class_obj);
                        self.call_regcode(callee.method, rc, scope, receiver, superclass, args)?
                    } else {
                        let receiver = receiver.null_check(self, None)?;
                        receiver.call_method_with_args(index as usize, args, self)?
                    };
                    v!(a).set(value)
                }
                Ins::CallNative { a, args, native } => {
                    let first = a as usize + 1;
                    let args = FunctionArgs::from_cell_slice(&frame[first..first + args as usize]);
                    let receiver = v!(a).get().null_check(self, None)?;
                    let value = rc.natives[native as usize](self, receiver, args)
                        .expect("FastCall methods should not return Err");
                    v!(a).set(value)
                }
                Ins::Globals { d, script } => {
                    let globals = rc.scripts[script as usize].globals(self.context)?;
                    v!(d).set(globals.into())
                }
                Ins::IndexI { d, a, b, op } => {
                    let index = i!(b);
                    if let Value::Object(Object::ArrayObject(array)) = v!(a).get()
                        && let Some(index) = ArrayIndex::from_i32(index)
                        && let Some(value) = array.get_index_property(index)
                    {
                        v!(d).set(value)
                    } else {
                        self.index_slow(method, ops, frame, d, v!(a).get(), index.into(), op)?;
                    }
                }
                Ins::IndexN { d, a, b, op } => {
                    let index = n!(b);
                    if let Value::Object(Object::ArrayObject(array)) = v!(a).get()
                        && let Some(index) = ArrayIndex::from_f64(index)
                        && let Some(value) = array.get_index_property(index)
                    {
                        v!(d).set(value)
                    } else {
                        self.index_slow(method, ops, frame, d, v!(a).get(), index.into(), op)?;
                    }
                }
                Ins::Gen { sp, op } => {
                    self.run_op_at(method, &ops[op as usize], sp as usize)?;
                }
                Ins::Ret { a } => return Ok(v!(a).get()),
            }
        }
    }

    #[inline(never)]
    fn alloc(&mut self, class: Value<'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let class = class.as_object().and_then(|o| o.as_class_object());
        let class = class.expect("Constructors belong to a class");
        Ok(class.instance_allocator()(class, self)?.into())
    }

    #[inline(never)]
    fn push_inlined(&mut self, rc: &RegCode<'gc>, call: u16) {
        let method = rc.calls[call as usize].method;
        self.context.avm2.push_call(self.gc(), method);
    }

    #[inline(never)]
    fn pop_inlined(&mut self) {
        self.context.avm2.pop_call(self.gc());
    }

    /// Gets an element using the regular `GetPropertyFast` op.
    #[inline(never)]
    #[expect(clippy::too_many_arguments)]
    fn index_slow(
        &mut self,
        method: Method<'gc>,
        ops: &[Op<'gc>],
        frame: &[Cell<Value<'gc>>],
        d: Reg,
        object: Value<'gc>,
        index: Value<'gc>,
        op: u32,
    ) -> Result<(), Error<'gc>> {
        let d = d as usize;
        frame[d].set(object);
        frame[d + 1].set(index);
        self.run_op_at(method, &ops[op as usize], d + 2)
    }

    /// Calls a method that has register code. This is equivalent to
    /// `function::exec`, but skips the work that was already done when the
    /// method was verified. `rc.accepts` must hold for the arguments, and the
    /// receiver must be an instance of the method's class.
    pub fn call_regcode(
        &mut self,
        method: Method<'gc>,
        rc: &'gc RegCode<'gc>,
        scope: ScopeChain<'gc>,
        receiver: Value<'gc>,
        superclass: Option<ClassObject<'gc>>,
        args: FunctionArgs<'_, 'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let calls_left = rc.calls_left.get();
        let rc = if calls_left == 1 {
            self.optimize(method, rc, scope)
        } else {
            if calls_left != 0 {
                rc.calls_left.set(calls_left - 1);
            }
            rc
        };

        let stack = self.context.avm2.stack;
        let frame = stack.get_frame(rc.first_const);
        let data = frame.data();
        data[0].set(receiver);

        if rc.is_leaf {
            // Clean up on every exit, including unwinding after a panic.
            let _frame = DropGuard::new(frame, |frame| stack.dispose_stack_frame(frame));
            self.run_call(method, rc, data, args)
        } else {
            let mut activation = Activation::for_regcode(self, method, scope, superclass, frame);
            let mut activation = DropGuard::new(&mut activation, |activation| activation.cleanup());
            activation.run_call(method, rc, data, args)
        }
    }

    /// Translates a method again now that the methods it calls were probably
    /// translated too, and can be inlined.
    #[cold]
    #[inline(never)]
    pub fn optimize(
        &mut self,
        method: Method<'gc>,
        rc: &'gc RegCode<'gc>,
        scope: ScopeChain<'gc>,
    ) -> &'gc RegCode<'gc> {
        // Don't do this again, even when it's recursive.
        rc.calls_left.set(0);
        let frame = StackFrame::empty();
        let mut activation = Activation::for_regcode(self, method, scope, None, frame);
        let ops = &method.get_verified_info().parsed_code;
        match compile(&mut activation, method, ops, true) {
            Some(new) => method.set_regcode(activation.gc(), new),
            None => rc,
        }
    }

    fn run_call(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
        args: FunctionArgs<'_, 'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let signature = method.resolved_param_config();
        for (i, (kind, param)) in rc.params.iter().zip(signature).enumerate() {
            let arg = args.get_at(i);
            let arg = match (kind, arg, param.param_type) {
                (Kind::N, Value::Number(_) | Value::Integer(_), _)
                | (Kind::I, Value::Integer(_), _)
                | (_, _, None) => arg,
                (Kind::V, Value::Object(o), Some(class)) if o.instance_class() == class => arg,
                (_, _, Some(class)) => arg.coerce_to_type(self, class)?,
            };
            frame[i + 1].set(arg);
        }

        let mc = self.gc();
        self.context.avm2.push_call(mc, method);
        let result = match self.timeout_check() {
            Ok(()) => self.run_regcode(method, rc, frame),
            Err(e) => Err(e),
        };
        self.context.avm2.pop_call(mc);
        result
    }

    #[cold]
    #[inline(never)]
    fn slot_on_null(&mut self, rc: &RegCode<'gc>, pc: usize, value: Value<'gc>) -> Error<'gc> {
        if matches!(value, Value::Null | Value::Undefined) {
            // Make the inlined methods show up in the error's stack trace.
            let mc = self.gc();
            let at = pc as u32 - 1;
            let calls = rc.calls.iter();
            let inlined = calls.filter(|c| (c.code_start..c.code_end).contains(&at));
            for call in inlined.clone() {
                self.context.avm2.push_call(mc, call.method);
            }
            let error = make_null_or_undefined_error(self, value, None);
            for _ in inlined {
                self.context.avm2.pop_call(mc);
            }
            error
        } else {
            unreachable!("Cannot access a slot on a primitive")
        }
    }
}
