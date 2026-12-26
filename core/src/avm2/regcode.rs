//! Register code: a compact form of verified methods that keeps `Number`,
//! `int`, `uint` and `Boolean` values unboxed.
//!
//! The optimizer's output is translated into three-address instructions over
//! two register files that share one numbering (locals first, then operand
//! stack slots): `u64` registers for unboxed values, and the method's regular
//! stack frame for everything else. Ops without a specialized instruction are
//! run by the regular interpreter handlers on that same frame (`Ins::Gen`).

mod compile;
mod inline;
mod run;

use crate::avm2::activation::Activation;
use crate::avm2::class::Class;
use crate::avm2::method::NativeMethodImpl;
use crate::avm2::object::TObject;
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::script::Script;
use crate::avm2::value::Value;

use gc_arena::Collect;
use std::cell::Cell;

pub use compile::compile;

type Reg = u8;

/// `d` is the destination register, `a` and `b` are the operands, and `t` is
/// a jump target.
#[derive(Clone, Copy)]
enum Ins {
    MovN {
        d: Reg,
        a: Reg,
    },
    MovV {
        d: Reg,
        a: Reg,
    },
    ConstV {
        d: Reg,
        k: u16,
    },

    AddN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    SubN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    MulN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    DivN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    RemN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    NegN {
        d: Reg,
        a: Reg,
    },
    /// Multiplication of integers, which never yields -0.
    MulInt {
        d: Reg,
        a: Reg,
        b: Reg,
    },

    AddI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    AddIK {
        d: Reg,
        a: Reg,
        k: i32,
    },
    SubI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    MulI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    And {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Or {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Xor {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Shl {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Shr {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    UShr {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    NotI {
        d: Reg,
        a: Reg,
    },
    NegI {
        d: Reg,
        a: Reg,
    },

    IToN {
        d: Reg,
        a: Reg,
    },
    UToN {
        d: Reg,
        a: Reg,
    },
    NToI {
        d: Reg,
        a: Reg,
    },
    NToB {
        d: Reg,
        a: Reg,
    },
    IToB {
        d: Reg,
        a: Reg,
    },
    NotB {
        d: Reg,
        a: Reg,
    },

    VToN {
        d: Reg,
        a: Reg,
    },
    VToI {
        d: Reg,
        a: Reg,
    },
    VToU {
        d: Reg,
        a: Reg,
    },
    VToB {
        d: Reg,
        a: Reg,
    },
    BoxN {
        d: Reg,
        a: Reg,
    },
    BoxI {
        d: Reg,
        a: Reg,
    },
    BoxU {
        d: Reg,
        a: Reg,
    },
    BoxB {
        d: Reg,
        a: Reg,
    },

    LtN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    LeN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    EqN {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    LtI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    LeI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    EqI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    IsNull {
        d: Reg,
        a: Reg,
    },

    Jmp {
        t: u32,
    },
    /// The following jump if the condition's result equals `on`.
    JLtN {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JLeN {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JEqN {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JLtI {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JLeI {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JEqI {
        a: Reg,
        b: Reg,
        on: bool,
        t: u32,
    },
    JB {
        a: Reg,
        on: bool,
        t: u32,
    },
    JV {
        a: Reg,
        on: bool,
        t: u32,
    },
    JNull {
        a: Reg,
        on: bool,
        t: u32,
    },
    Switch {
        a: Reg,
        table: u32,
    },

    /// Loads of slot `s` of object `a`.
    LdN {
        d: Reg,
        a: Reg,
        s: u16,
    },
    LdI {
        d: Reg,
        a: Reg,
        s: u16,
    },
    LdU {
        d: Reg,
        a: Reg,
        s: u16,
    },
    LdB {
        d: Reg,
        a: Reg,
        s: u16,
    },
    LdV {
        d: Reg,
        a: Reg,
        s: u16,
    },
    /// Loads of slot `s2` of the object in slot `s` of object `a`.
    LdN2 {
        d: Reg,
        a: Reg,
        s: u16,
        s2: u16,
    },
    LdV2 {
        d: Reg,
        a: Reg,
        s: u16,
        s2: u16,
    },

    /// `a` combined with slot `s` (and then slot `s2`) of object `o`.
    AddLd {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
    },
    SubLd {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
    },
    MulLd {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
    },
    AddLd2 {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
        s2: u16,
    },
    SubLd2 {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
        s2: u16,
    },
    MulLd2 {
        d: Reg,
        a: Reg,
        o: Reg,
        s: u16,
        s2: u16,
    },

    /// Stores of `b` to slot `s` of object `a`.
    StN {
        a: Reg,
        b: Reg,
        s: u16,
    },
    StI {
        a: Reg,
        b: Reg,
        s: u16,
    },
    StU {
        a: Reg,
        b: Reg,
        s: u16,
    },
    StB {
        a: Reg,
        b: Reg,
        s: u16,
    },
    StV {
        a: Reg,
        b: Reg,
        s: u16,
    },

    CoerceV {
        d: Reg,
        a: Reg,
        class: u16,
    },
    /// Calls a method of the receiver in `a`, which the arguments follow.
    /// The result replaces the receiver.
    CallMethod {
        a: Reg,
        args: u8,
        index: u32,
    },
    CallNative {
        a: Reg,
        args: u8,
        native: u16,
    },
    /// Creates an instance of the class that's the constant `k`.
    Alloc {
        d: Reg,
        k: u16,
    },
    /// Puts the inlined method `call` on the call stack.
    PushCall {
        call: u16,
    },
    PopCall,
    /// Throws if `a` is null.
    NullCheck {
        a: Reg,
    },
    /// Jumps if a call on `a` wouldn't run the inlined method `call`.
    Guard {
        a: Reg,
        call: u16,
        t: u32,
    },
    Globals {
        d: Reg,
        script: u16,
    },
    /// Loads element `b` of `a`, where `op` is the regular op to use if `a`
    /// isn't an array. The registers from `d` on are free.
    IndexI {
        d: Reg,
        a: Reg,
        b: Reg,
        op: u32,
    },
    IndexN {
        d: Reg,
        a: Reg,
        b: Reg,
        op: u32,
    },
    /// Runs a regular op with the stack pointer set to `sp`.
    Gen {
        sp: u8,
        op: u32,
    },
    Ret {
        a: Reg,
    },
}

const _: () = assert!(size_of::<Ins>() == 8);

#[derive(Collect)]
#[collect(no_drop)]
pub struct RegCode<'gc> {
    #[collect(require_static)]
    code: Box<[Ins]>,
    #[collect(require_static)]
    num_consts: Box<[u64]>,
    #[collect(require_static)]
    switches: Box<[SwitchTable]>,
    val_consts: Box<[Value<'gc>]>,
    classes: Box<[Class<'gc>]>,
    scripts: Box<[Script<'gc>]>,
    #[collect(require_static)]
    natives: Box<[NativeMethodImpl]>,
    first_const: usize,
    #[collect(require_static)]
    params: Box<[Kind]>,
    /// Whether the code doesn't depend on the activation it runs in.
    is_leaf: bool,
    is_variadic: bool,
    /// The scope chain and the classes of its values that the code relies on.
    outer: ScopeChain<'gc>,
    outer_classes: Box<[(usize, Class<'gc>)]>,
    /// Whether the code relies on the exact scope chain.
    uses_fixed_outer: bool,
    /// The number of calls until the method gets optimized further.
    #[collect(require_static)]
    calls_left: Cell<u32>,
    /// The calls that are inlined.
    calls: Box<[inline::Call<'gc>]>,
    /// Whether any of them have to be on the call stack.
    pushes_calls: bool,
    /// The ops for `Ins::Gen`.
    ops: Box<[Op<'gc>]>,
    /// The method's steps, if it can be inlined.
    body: Option<Box<inline::Body<'gc>>>,
}

struct SwitchTable {
    default: u32,
    cases: Box<[u32]>,
}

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
    /// A `Value`.
    V,
    /// A local that isn't read before it's written.
    Dead,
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
}

impl<'gc> RegCode<'gc> {
    /// Whether a call on this object would run the method that's inlined.
    #[inline(never)]
    fn is_inlined(&self, receiver: Value<'gc>, call: u16) -> bool {
        let Value::Object(object) = receiver else {
            return false;
        };
        let call = &self.calls[call as usize];
        let method = object.vtable().get_full_method(call.index as usize);
        method.is_some_and(|m| {
            m.method == call.method && call.outer.is_none_or(|outer| m.scope().ptr_eq(outer))
        })
    }

    pub fn frame_size(&self) -> usize {
        self.first_const
    }

    /// Whether a stack frame is large enough. It might not be if the code was
    /// replaced after the frame was created.
    pub fn fits(&self, frame: &[Cell<Value<'gc>>]) -> bool {
        frame.len() >= self.first_const
    }

    /// Whether `Activation::call_regcode` can be used with these arguments.
    pub fn accepts(
        &self,
        activation: &mut Activation<'_, 'gc>,
        outer: ScopeChain<'gc>,
        args: usize,
    ) -> bool {
        // `function::exec` has the profiling spans.
        !cfg!(feature = "tracy_avm")
            && !self.is_variadic
            && args == self.params.len()
            && self.accepts_scope(activation, outer)
    }

    /// Whether the outer scopes have the types that they had at verification.
    /// They can differ if a class was created more than once.
    #[inline]
    pub fn accepts_scope(
        &self,
        activation: &mut Activation<'_, 'gc>,
        outer: ScopeChain<'gc>,
    ) -> bool {
        if outer.ptr_eq(self.outer) {
            return true;
        }
        !self.uses_fixed_outer
            && self.outer_classes.iter().all(|&(index, class)| {
                outer
                    .get(index)
                    .is_some_and(|scope| scope.values().instance_class(activation) == class)
            })
    }
}

impl Ins {
    /// Combines this instruction with the preceding load, if the load is to
    /// one of the operands' own registers.
    fn with_load(self, load: Ins, own: (Reg, Reg)) -> Option<Ins> {
        let (Ins::AddN { d, a, b } | Ins::SubN { d, a, b } | Ins::MulN { d, a, b }) = self else {
            return None;
        };
        let (Ins::LdN { d: loaded, .. } | Ins::LdN2 { d: loaded, .. }) = load else {
            return None;
        };
        let a = if a == b {
            return None;
        } else if loaded == b && b == own.1 {
            a
        } else if loaded == a && a == own.0 && !matches!(self, Ins::SubN { .. }) {
            b
        } else {
            return None;
        };
        Some(match (self, load) {
            (Ins::AddN { .. }, Ins::LdN { a: o, s, .. }) => Ins::AddLd { d, a, o, s },
            (Ins::SubN { .. }, Ins::LdN { a: o, s, .. }) => Ins::SubLd { d, a, o, s },
            (Ins::MulN { .. }, Ins::LdN { a: o, s, .. }) => Ins::MulLd { d, a, o, s },
            (Ins::AddN { .. }, Ins::LdN2 { a: o, s, s2, .. }) => Ins::AddLd2 { d, a, o, s, s2 },
            (Ins::SubN { .. }, Ins::LdN2 { a: o, s, s2, .. }) => Ins::SubLd2 { d, a, o, s, s2 },
            (Ins::MulN { .. }, Ins::LdN2 { a: o, s, s2, .. }) => Ins::MulLd2 { d, a, o, s, s2 },
            _ => return None,
        })
    }

    fn target(&mut self) -> Option<&mut u32> {
        match self {
            Ins::Jmp { t }
            | Ins::JLtN { t, .. }
            | Ins::JLeN { t, .. }
            | Ins::JEqN { t, .. }
            | Ins::JLtI { t, .. }
            | Ins::JLeI { t, .. }
            | Ins::JEqI { t, .. }
            | Ins::JB { t, .. }
            | Ins::JV { t, .. }
            | Ins::JNull { t, .. }
            | Ins::Guard { t, .. } => Some(t),
            _ => None,
        }
    }

    fn negate(&mut self) {
        match self {
            Ins::JLtN { on, .. }
            | Ins::JLeN { on, .. }
            | Ins::JEqN { on, .. }
            | Ins::JLtI { on, .. }
            | Ins::JLeI { on, .. }
            | Ins::JEqI { on, .. }
            | Ins::JB { on, .. }
            | Ins::JV { on, .. }
            | Ins::JNull { on, .. } => *on = !*on,
            _ => unreachable!("Not a conditional jump"),
        }
    }

    /// The register this writes, and whether that's a frame slot.
    fn dest(&mut self) -> Option<(&mut Reg, bool)> {
        match self {
            Ins::MovV { d, .. }
            | Ins::ConstV { d, .. }
            | Ins::BoxN { d, .. }
            | Ins::BoxI { d, .. }
            | Ins::BoxU { d, .. }
            | Ins::BoxB { d, .. }
            | Ins::LdV { d, .. }
            | Ins::LdV2 { d, .. }
            | Ins::CoerceV { d, .. }
            | Ins::Globals { d, .. } => Some((d, true)),
            Ins::MovN { d, .. }
            | Ins::AddN { d, .. }
            | Ins::SubN { d, .. }
            | Ins::MulN { d, .. }
            | Ins::DivN { d, .. }
            | Ins::RemN { d, .. }
            | Ins::NegN { d, .. }
            | Ins::MulInt { d, .. }
            | Ins::AddI { d, .. }
            | Ins::AddIK { d, .. }
            | Ins::SubI { d, .. }
            | Ins::MulI { d, .. }
            | Ins::And { d, .. }
            | Ins::Or { d, .. }
            | Ins::Xor { d, .. }
            | Ins::Shl { d, .. }
            | Ins::Shr { d, .. }
            | Ins::UShr { d, .. }
            | Ins::NotI { d, .. }
            | Ins::NegI { d, .. }
            | Ins::IToN { d, .. }
            | Ins::UToN { d, .. }
            | Ins::NToI { d, .. }
            | Ins::NToB { d, .. }
            | Ins::IToB { d, .. }
            | Ins::NotB { d, .. }
            | Ins::VToN { d, .. }
            | Ins::VToI { d, .. }
            | Ins::VToU { d, .. }
            | Ins::VToB { d, .. }
            | Ins::LtN { d, .. }
            | Ins::LeN { d, .. }
            | Ins::EqN { d, .. }
            | Ins::LtI { d, .. }
            | Ins::LeI { d, .. }
            | Ins::EqI { d, .. }
            | Ins::IsNull { d, .. }
            | Ins::LdN { d, .. }
            | Ins::LdI { d, .. }
            | Ins::LdU { d, .. }
            | Ins::LdB { d, .. }
            | Ins::LdN2 { d, .. }
            | Ins::AddLd { d, .. }
            | Ins::SubLd { d, .. }
            | Ins::MulLd { d, .. }
            | Ins::AddLd2 { d, .. }
            | Ins::SubLd2 { d, .. }
            | Ins::MulLd2 { d, .. } => Some((d, false)),
            _ => None,
        }
    }
}
