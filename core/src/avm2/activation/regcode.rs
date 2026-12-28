//! Register code: a faster form of verified methods.
//!
//! Its instructions take their operands from any local or operand stack
//! position, so values don't have to be moved to the top of the stack and
//! back. Numbers, integers and booleans are kept unboxed, in registers next to
//! the stack frame. Other ops are run by the regular interpreter.

mod compile;

use crate::avm2::activation::Activation;
use crate::avm2::error::Error;
use crate::avm2::function::FunctionArgs;
use crate::avm2::index::ArrayIndex;
use crate::avm2::method::Method;
use crate::avm2::object::{ClassObject, Object, TObject, scriptobject_allocator};
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::value::Value;
use crate::ecma_conversions::f64_to_wrapping_i32;

use gc_arena::Collect;
use std::cell::Cell;

pub use compile::{Kind, compile};

/// An index of a stack frame slot and of the unboxed register next to it.
type Reg = u8;

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Code {
    // These set the frame slot `d`.
    MovV,
    /// Loads the constant `s`.
    ConstV,
    BoxN,
    BoxI,
    BoxU,
    BoxB,
    /// Loads slot `s` of the object `a`.
    LdV,
    /// Loads slot `t` of the object in slot `s` of the object `a`.
    LdV2,
    /// Coerces a value to the class of the op `s`.
    CoerceV,

    // These set the unboxed register `d`.
    MovN,
    AddN,
    SubN,
    MulN,
    DivN,
    RemN,
    NegN,
    AddI,
    SubI,
    MulI,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    UShr,
    NotI,
    NegI,
    IToN,
    UToN,
    NToI,
    NToB,
    IToB,
    NotB,
    VToN,
    VToI,
    VToU,
    VToB,
    LtN,
    LeN,
    EqN,
    LtI,
    LeI,
    EqI,
    IsNull,
    LdN,
    LdI,
    LdU,
    LdB,
    LdN2,
    /// Combines `a` with slot `s` (and then slot `t`) of the object `b`.
    AddLd,
    SubLd,
    MulLd,
    MulLd2,

    /// Stores `b` in slot `s` of the object `a`.
    StN,
    StI,
    StU,
    StB,
    StV,
    /// Creates an instance of the class `a`.
    Alloc,
    Ret,

    /// Runs the op `s` with its `t` operands, which start at `d`.
    Gen,
    /// Loads element `b`, an integer if `t` is set, of the array `a`. The op `s`
    /// is for other objects.
    Index,
    /// Calls method `s` of the object `a`, which the `t` arguments follow.
    Call,
    CallNative,

    /// Moves the result of an inlined method, and jumps to `t`.
    LeaveV,
    LeaveN,
    // These jump to `t`, if the result of the condition equals `s`.
    Jmp,
    JLtN,
    JLeN,
    JEqN,
    JLtI,
    JLeI,
    JEqI,
    JB,
    JV,
    JNull,
    /// Jumps if a call on `a` wouldn't run the inlined method `s`.
    Guard,
}

#[derive(Clone, Copy)]
struct Ins {
    code: Code,
    d: Reg,
    a: Reg,
    b: Reg,
    s: u16,
    t: u16,
}

const _: () = assert!(size_of::<Ins>() == 8);

impl Ins {
    /// Whether this sets a frame slot or an unboxed register.
    fn sets(self, reg: usize) -> bool {
        self.code <= Code::MulLd2 && self.d as usize == reg
    }
}

/// A method whose code is part of another method's.
#[derive(Clone, Collect, Copy)]
#[collect(no_drop)]
struct Inlined<'gc> {
    method: Method<'gc>,
    /// The method's index in the vtable of the receiver.
    index: usize,
    /// The scope that the code only works with.
    scope: Option<ScopeChain<'gc>>,
    /// Where the code is.
    start: usize,
    end: usize,
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct RegCode<'gc> {
    #[collect(require_static)]
    code: Vec<Ins>,
    ops: Vec<Op<'gc>>,
    consts: Vec<Value<'gc>>,
    /// Unboxed constants, which are kept in the registers from `first_const` on.
    #[collect(require_static)]
    nums: Vec<u64>,
    first_const: usize,
    /// The length of the code that unboxes the parameters.
    prologue: usize,
    #[collect(require_static)]
    params: Vec<Kind>,
    #[collect(require_static)]
    result: Kind,
    /// Whether the code doesn't depend on the activation it runs in.
    is_leaf: bool,
    scope: ScopeChain<'gc>,
    /// Whether the code only works with that exact scope.
    needs_scope: bool,
    inlined: Vec<Inlined<'gc>>,
    /// The number of calls until the methods that this one calls get inlined.
    #[collect(require_static)]
    calls_left: Cell<u32>,
}

impl<'gc> RegCode<'gc> {
    pub fn frame_size(&self) -> usize {
        self.first_const
    }

    /// Whether the code can be used for a call with this scope.
    fn accepts(&self, scope: ScopeChain<'gc>) -> bool {
        !self.needs_scope || scope.ptr_eq(self.scope)
    }
}

impl<'gc> Activation<'_, 'gc> {
    /// Calls a method, if it has code that can be used for that.
    #[inline]
    pub fn call_regcode(
        &mut self,
        method: Method<'gc>,
        scope: ScopeChain<'gc>,
        receiver: Value<'gc>,
        superclass: Option<ClassObject<'gc>>,
        args: FunctionArgs<'_, 'gc>,
    ) -> Option<Result<Value<'gc>, Error<'gc>>> {
        let rc = self.optimize(method, method.regcode()?);
        if method.is_variadic() || args.len() != rc.params.len() || !rc.accepts(scope) {
            return None;
        }
        let stack = self.context.avm2.stack;
        let frame = stack.get_frame(rc.first_const);
        let data = frame.data();
        data[0].set(receiver);
        if rc.is_leaf {
            let result = self.run_call(method, rc, data, args);
            stack.dispose_stack_frame(frame);
            return Some(result);
        }
        let mut activation = Activation {
            outer: scope,
            caller_domain: Some(scope.domain()),
            caller_movie: Some(method.owner_movie()),
            bound_superclass_object: superclass,
            stack: frame,
            num_locals: 0,
            scope_depth: self.context.avm2.scope_stack.len(),
            is_interpreter: false,
            default_xml_namespace: self.default_xml_namespace.filter(|_| !method.sets_dxns()),
            context: self.context,
        };
        let result = activation.run_call(method, rc, data, args);
        activation.cleanup();
        Some(result)
    }

    /// Coerces the arguments of a call, and runs it in the stack frame.
    fn run_call(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
        args: FunctionArgs<'_, 'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        for (i, param) in method.resolved_param_config().iter().enumerate() {
            let arg = args.get_at(i);
            frame[i + 1].set(match (arg, param.param_type) {
                (Value::Number(_), Some(class)) if class.is_builtin_number() => arg,
                (Value::Object(o), Some(class)) if o.instance_class() == class => arg,
                (_, Some(class)) => arg.coerce_to_type(self, class)?,
                _ => arg,
            });
        }
        let mc = self.gc();
        self.context.avm2.push_call(mc, method);
        let result = self.timeout_check();
        let result = result.and_then(|()| self.run_regcode(method, rc, frame));
        self.context.avm2.pop_call(mc);
        result
    }

    /// Inlines the methods that a method calls, once it was called a few times.
    #[inline]
    pub fn optimize(&mut self, method: Method<'gc>, rc: &'gc RegCode<'gc>) -> &'gc RegCode<'gc> {
        match rc.calls_left.get() {
            0 => rc,
            1 => {
                rc.calls_left.set(0);
                let ops = &method.get_verified_info().parsed_code;
                match compile(self, method, ops, Some(rc.scope)) {
                    Some(rc) => method.set_regcode(self.gc(), rc),
                    None => rc,
                }
            }
            calls => {
                rc.calls_left.set(calls - 1);
                rc
            }
        }
    }

    /// Runs the code of the current method, if there is any for it.
    pub fn try_regcode(&mut self, method: Method<'gc>) -> Option<Result<Value<'gc>, Error<'gc>>> {
        let rc = method.regcode()?;
        let frame = self.stack.data();
        // The code might have been replaced after the frame was created.
        (rc.accepts(self.outer) && frame.len() >= rc.first_const)
            .then(|| self.run_regcode(method, rc, frame))
    }

    fn run_regcode(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        // Use the smallest register file that fits.
        match rc.first_const + rc.nums.len() {
            0..=16 => self.run_sized::<16>(method, rc, frame),
            17..=32 => self.run_sized::<32>(method, rc, frame),
            33..=64 => self.run_sized::<64>(method, rc, frame),
            _ => self.run_sized::<256>(method, rc, frame),
        }
    }

    fn run_sized<const N: usize>(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        frame: &[Cell<Value<'gc>>],
    ) -> Result<Value<'gc>, Error<'gc>> {
        let mut regs = [0u64; N];
        regs[rc.first_const..][..rc.nums.len()].copy_from_slice(&rc.nums);
        let code = &*rc.code;
        let mut pc = 0;

        loop {
            let Ins {
                code: op,
                d,
                a,
                b,
                s,
                t,
            } = code[pc];
            let (s, t) = (s as usize, t as usize);
            pc += 1;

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
            macro_rules! v {
                ($r:expr) => {
                    frame[$r as usize]
                };
            }
            macro_rules! set_n {
                ($v:expr) => {{
                    let value: f64 = $v;
                    reg!(d) = value.to_bits()
                }};
            }
            macro_rules! set_i {
                ($v:expr) => {{
                    let value = $v;
                    reg!(d) = value as u32 as u64
                }};
            }
            macro_rules! set_v {
                ($v:expr) => {{
                    let value = $v;
                    v!(d).set(value)
                }};
            }
            macro_rules! object {
                ($value:expr) => {
                    match $value {
                        Value::Object(object) => object,
                        value => return Err(self.slot_on_null(rc, pc, value)),
                    }
                };
            }
            macro_rules! ld {
                ($r:expr) => {
                    object!(v!($r).get()).get_slot(s)
                };
            }
            macro_rules! ld2 {
                ($r:expr) => {
                    object!(ld!($r)).get_slot(t)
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
            macro_rules! st {
                ($value:expr) => {
                    object!(v!(a).get()).base().set_slot_primitive(s, $value)
                };
            }
            macro_rules! jump_if {
                ($condition:expr) => {
                    if $condition == (s != 0) {
                        if t < pc {
                            self.timeout_check()?;
                        }
                        pc = t;
                    }
                };
            }

            match op {
                Code::MovV => set_v!(v!(a).get()),
                Code::ConstV => set_v!(rc.consts[s]),
                Code::BoxN => set_v!(Value::Number(n!(a))),
                Code::BoxI => set_v!(Value::Integer(i!(a))),
                Code::BoxU => set_v!((i!(a) as u32).into()),
                Code::BoxB => set_v!(Value::Bool(reg!(a) != 0)),
                Code::LdV => set_v!(ld!(a)),
                Code::LdV2 => set_v!(ld2!(a)),
                Code::CoerceV => {
                    if let Op::Coerce { class } = rc.ops[s] {
                        set_v!(match v!(a).get() {
                            value @ Value::Object(o) if o.instance_class() == class => value,
                            value => value.coerce_to_type(self, class)?,
                        })
                    }
                }

                Code::MovN => reg!(d) = reg!(a),
                Code::AddN => set_n!(n!(a) + n!(b)),
                Code::SubN => set_n!(n!(a) - n!(b)),
                Code::MulN => set_n!(n!(a) * n!(b)),
                Code::DivN => set_n!(n!(a) / n!(b)),
                Code::RemN => set_n!(n!(a) % n!(b)),
                Code::NegN => set_n!(-n!(a)),
                Code::AddI => set_i!(i!(a).wrapping_add(i!(b))),
                Code::SubI => set_i!(i!(a).wrapping_sub(i!(b))),
                Code::MulI => set_i!(i!(a).wrapping_mul(i!(b))),
                Code::And => set_i!(i!(a) & i!(b)),
                Code::Or => set_i!(i!(a) | i!(b)),
                Code::Xor => set_i!(i!(a) ^ i!(b)),
                Code::Shl => set_i!(i!(a) << (i!(b) & 0x1F)),
                Code::Shr => set_i!(i!(a) >> (i!(b) & 0x1F)),
                Code::UShr => set_i!(i!(a) as u32 >> (i!(b) & 0x1F)),
                Code::NotI => set_i!(!i!(a)),
                Code::NegI => set_i!(i!(a).wrapping_neg()),
                Code::IToN => set_n!(i!(a).into()),
                Code::UToN => set_n!((i!(a) as u32).into()),
                Code::NToI => set_i!(f64_to_wrapping_i32(n!(a))),
                Code::NToB => set_i!(!n!(a).is_nan() && n!(a) != 0.0),
                Code::IToB => set_i!(i!(a) != 0),
                Code::NotB => set_i!(reg!(a) == 0),
                Code::VToN => set_n!(as_n!(v!(a).get())),
                Code::VToI => set_i!(v!(a).get().coerce_to_i32(self)?),
                Code::VToU => set_i!(v!(a).get().coerce_to_u32(self)?),
                Code::VToB => set_i!(v!(a).get().coerce_to_boolean()),
                Code::LtN => set_i!(n!(a) < n!(b)),
                Code::LeN => set_i!(n!(a) <= n!(b)),
                Code::EqN => set_i!(n!(a) == n!(b)),
                Code::LtI => set_i!(i!(a) < i!(b)),
                Code::LeI => set_i!(i!(a) <= i!(b)),
                Code::EqI => set_i!(i!(a) == i!(b)),
                Code::IsNull => set_i!(matches!(v!(a).get(), Value::Null | Value::Undefined)),
                Code::LdN => set_n!(as_n!(ld!(a))),
                Code::LdI => set_i!(ld!(a).coerce_to_i32(self)?),
                Code::LdU => set_i!(ld!(a).coerce_to_u32(self)?),
                Code::LdB => set_i!(ld!(a).coerce_to_boolean()),
                Code::LdN2 => set_n!(as_n!(ld2!(a))),
                Code::AddLd => set_n!(n!(a) + as_n!(ld!(b))),
                Code::SubLd => set_n!(n!(a) - as_n!(ld!(b))),
                Code::MulLd => set_n!(n!(a) * as_n!(ld!(b))),
                Code::MulLd2 => set_n!(n!(a) * as_n!(ld2!(b))),

                Code::StN => st!(Value::Number(n!(b))),
                Code::StI => st!(Value::Integer(i!(b))),
                Code::StU => st!((i!(b) as u32).into()),
                Code::StB => st!(Value::Bool(reg!(b) != 0)),
                Code::StV => {
                    object!(v!(a).get()).set_slot_no_coerce(s, v!(b).get(), self.gc());
                }
                Code::Alloc => {
                    let class = object!(v!(a).get()).as_class_object();
                    let class = class.expect("Constructors belong to a class");
                    set_v!(scriptobject_allocator(class, self)?.into())
                }
                Code::Ret => {
                    return Ok(match rc.result {
                        Kind::N => Value::Number(n!(a)),
                        Kind::I => Value::Integer(i!(a)),
                        Kind::U => (i!(a) as u32).into(),
                        Kind::B => Value::Bool(reg!(a) != 0),
                        _ => v!(a).get(),
                    });
                }

                Code::Gen => self.run_op(method, rc, s, d as usize + t)?,
                Code::Index => {
                    let (index, name) = if t != 0 {
                        (ArrayIndex::from_i32(i!(b)), i!(b).into())
                    } else {
                        (ArrayIndex::from_f64(n!(b)), n!(b).into())
                    };
                    if let Value::Object(Object::ArrayObject(array)) = v!(a).get()
                        && let Some(index) = index
                        && let Some(value) = array.get_index_property(index)
                    {
                        set_v!(value)
                    } else {
                        set_v!(v!(a).get());
                        v!(d + 1).set(name);
                        self.run_op(method, rc, s, d as usize + 2)?;
                    }
                }
                Code::Call => {
                    let first = a as usize + 1;
                    let args = FunctionArgs::from_cell_slice(&frame[first..first + t]);
                    let receiver = v!(a).get();
                    let result = match receiver {
                        Value::Object(object) => object.vtable().get_full_method(s).and_then(|m| {
                            self.call_regcode(
                                m.method,
                                m.scope(),
                                receiver,
                                m.super_class_obj,
                                args,
                            )
                        }),
                        _ => None,
                    };
                    v!(a).set(match result {
                        Some(result) => result?,
                        None => receiver
                            .null_check(self, None)?
                            .call_method_with_args(s, args, self)?,
                    });
                }
                Code::CallNative => {
                    let first = a as usize + 1;
                    let args = FunctionArgs::from_cell_slice(&frame[first..first + t]);
                    let receiver = v!(a).get().null_check(self, None)?;
                    if let Op::CallNative { method, .. } = rc.ops[s] {
                        let result = method(self, receiver, args);
                        v!(a).set(result.expect("FastCall methods should not return Err"));
                    }
                }

                Code::LeaveV => {
                    set_v!(v!(a).get());
                    pc = t;
                }
                Code::LeaveN => {
                    reg!(d) = reg!(a);
                    pc = t;
                }
                Code::Jmp => jump_if!(true),
                Code::JLtN => jump_if!((n!(a) < n!(b))),
                Code::JLeN => jump_if!((n!(a) <= n!(b))),
                Code::JEqN => jump_if!((n!(a) == n!(b))),
                Code::JLtI => jump_if!((i!(a) < i!(b))),
                Code::JLeI => jump_if!((i!(a) <= i!(b))),
                Code::JEqI => jump_if!((i!(a) == i!(b))),
                Code::JB => jump_if!((reg!(a) != 0)),
                Code::JV => jump_if!(v!(a).get().coerce_to_boolean()),
                Code::JNull => {
                    jump_if!(matches!(v!(a).get(), Value::Null | Value::Undefined))
                }
                Code::Guard => {
                    if !is_inlined(&rc.inlined[s], v!(a).get()) {
                        pc = t;
                    }
                }
            }
        }
    }

    /// Runs a regular op with this stack pointer.
    #[inline(never)]
    fn run_op(
        &mut self,
        method: Method<'gc>,
        rc: &RegCode<'gc>,
        op: usize,
        stack_pointer: usize,
    ) -> Result<(), Error<'gc>> {
        self.stack.set_stack_pointer(stack_pointer);
        self.run_ops(method, &rc.ops, op, true).map(drop)
    }

    #[cold]
    #[inline(never)]
    fn slot_on_null(&mut self, rc: &RegCode<'gc>, pc: usize, value: Value<'gc>) -> Error<'gc> {
        // Make the inlined methods show up in the error's stack trace.
        let mc = self.gc();
        let calls = rc.inlined.iter().filter(|c| c.start < pc && pc <= c.end);
        for call in calls.clone() {
            self.context.avm2.push_call(mc, call.method);
        }
        let error = value.null_check(self, None).err();
        for _ in calls {
            self.context.avm2.pop_call(mc);
        }
        error.expect("Cannot access a slot on a primitive")
    }
}

/// Whether a call on this object would run the inlined method.
#[inline(never)]
fn is_inlined<'gc>(call: &Inlined<'gc>, receiver: Value<'gc>) -> bool {
    if let Value::Object(object) = receiver
        && let Some(m) = object.vtable().get_full_method(call.index)
    {
        m.method == call.method && call.scope.is_none_or(|scope| m.scope().ptr_eq(scope))
    } else {
        false
    }
}
