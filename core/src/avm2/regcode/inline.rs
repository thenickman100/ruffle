//! Inlining of small methods into the methods that call them.

use crate::avm2::activation::Activation;
use crate::avm2::class::Class;
use crate::avm2::method::Method;
use crate::avm2::object::{ClassObject, Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::value::Value;
use crate::tag_utils::SwfMovie;

use gc_arena::Collect;

/// Methods with more steps than this aren't inlined.
const MAX_BODY: usize = 100;
/// Methods with more steps than this don't get any more calls inlined.
const MAX_STEPS: usize = 8000;

/// The largest stack frame that inlining can lead to.
const MAX_FRAME: usize = 160;

/// What the compiler translates: the ops of a method and those of the methods
/// that are inlined into it.
///
/// The locals of an inlined method are the operands of the call, which stay on
/// the caller's operand stack.
#[derive(Clone, Collect, Copy)]
#[collect(no_drop)]
pub enum Step<'gc> {
    Op(Op<'gc>),
    /// An op that accesses a local of an inlined method. The first local is at
    /// `base` on the operand stack.
    LocalOp {
        op: Op<'gc>,
        base: u32,
    },
    /// Pushes an object that's always the same.
    Object(Value<'gc>),
    /// Creates the receiver of a constructor.
    Alloc {
        call: u16,
    },
    /// Jumps to a regular call if the call would run another method.
    Guard {
        call: u16,
    },
    Enter {
        call: u16,
    },
    Return {
        call: u16,
        class: Option<Class<'gc>>,
        is_void: bool,
    },
}

/// An inlined call.
#[derive(Clone, Collect, Copy)]
#[collect(no_drop)]
pub struct Call<'gc> {
    pub method: Method<'gc>,
    /// The method's index in the receiver's vtable.
    pub index: u32,
    /// The class that's constructed, if the method is a constructor.
    pub constructs: Option<ClassObject<'gc>>,
    /// The scope chain that the method needs, if it matters.
    pub outer: Option<ScopeChain<'gc>>,
    /// Whether the method can't call others. Otherwise it needs to be on the
    /// call stack.
    pub is_leaf: bool,
    /// The number of locals, including the receiver.
    pub num_locals: usize,
    /// The stack position of the receiver.
    pub base: usize,
    pub uses_receiver: bool,
    pub push_result: bool,
    /// The step after the inlined ones.
    pub end: usize,
    /// The instructions of the inlined method.
    pub code_start: u32,
    pub code_end: u32,
}

/// The steps of a method that can be inlined.
#[derive(Collect)]
#[collect(no_drop)]
pub struct Body<'gc> {
    pub steps: Box<[Step<'gc>]>,
    pub calls: Vec<Call<'gc>>,
    pub outer: Option<ScopeChain<'gc>>,
    pub is_leaf: bool,
    pub num_locals: usize,
    pub max_stack: usize,
}

impl<'gc> Body<'gc> {
    /// Whether native code that's called by an inlined method would still see
    /// the same caller.
    fn can_move_to(
        &self,
        activation: &Activation<'_, 'gc>,
        caller: Method<'gc>,
        method: Method<'gc>,
    ) -> bool {
        self.is_leaf
            || (SwfMovie::ptr_eq(&method.owner_movie(), &caller.owner_movie())
                && self.outer.is_some_and(|o| {
                    std::ptr::eq(o.domain().as_ptr(), activation.domain().as_ptr())
                }))
    }
}

/// A call that can be inlined.
#[derive(Clone, Copy)]
pub struct Candidate<'gc> {
    pub step: usize,
    pub method: Method<'gc>,
    index: u32,
    constructs: Option<ClassObject<'gc>>,
    base: usize,
    /// Whether subclasses can override the method.
    is_virtual: bool,
    /// The scope chain that the method is known to have.
    outer: Option<ScopeChain<'gc>>,
    push_result: bool,
}

impl<'gc> Candidate<'gc> {
    /// A method call. `object` is the receiver, if it's always the same.
    pub fn call(
        step: usize,
        receiver: Option<Class<'gc>>,
        object: Option<Object<'gc>>,
        index: usize,
        num_args: u32,
        base: usize,
        push_result: bool,
    ) -> Option<Self> {
        let bound = object.and_then(|o| o.vtable().get_full_method(index));
        let (method, is_virtual) = if let Some(bound) = bound {
            (bound.method, false)
        } else {
            let class = receiver.filter(|c| !c.is_interface())?;
            let is_virtual = !class.is_final() && !class.is_c_class();
            (class.vtable().get_method(index)?, is_virtual)
        };
        accepts_args(method, num_args).then_some(Self {
            step,
            method,
            index: index as u32,
            constructs: None,
            base,
            is_virtual,
            outer: bound.map(|b| b.scope()),
            push_result,
        })
    }

    pub fn construct(
        step: usize,
        class: ClassObject<'gc>,
        num_args: u32,
        base: usize,
    ) -> Option<Self> {
        if class.custom_constructor().is_some() {
            return None;
        }
        let method = class.init_method()?;
        accepts_args(method, num_args).then_some(Self {
            step,
            method,
            index: 0,
            constructs: Some(class),
            base,
            is_virtual: false,
            outer: Some(class.instance_scope()),
            push_result: true,
        })
    }
}

/// Whether a translated method can be called with this number of arguments.
fn accepts_args(method: Method<'_>, num_args: u32) -> bool {
    method.regcode().is_some()
        && method
            .resolved_param_config()
            .get(num_args as usize..)
            .is_some_and(|rest| rest.iter().all(|p| p.default_value.is_some()))
}

pub struct Expanded<'gc> {
    pub steps: Vec<Step<'gc>>,
    pub origins: Vec<u32>,
    pub calls: Vec<Call<'gc>>,
    pub max_stack: usize,
}

/// Whether a method consisting of these steps can be inlined.
pub fn can_inline(steps: &[Step<'_>]) -> bool {
    let size = steps
        .iter()
        .filter(|s| {
            !matches!(
                s,
                Step::Op(Op::Nop | Op::Debug { .. } | Op::DebugLine { .. })
            )
        })
        .count();
    size <= MAX_BODY
        && matches!(
            steps.last(),
            Some(Step::Op(Op::ReturnValue { .. } | Op::ReturnVoid { .. }))
        )
        && steps.iter().enumerate().all(|(i, step)| match step {
            Step::Op(
                Op::HasNext2 { .. }
                | Op::LookupSwitch(_)
                // Nothing expects the receiver to change.
                | Op::SetLocal { index: 0 }
                | Op::StoreLocal { index: 0 }
                | Op::Kill { index: 0 }
                | Op::IncLocal { index: 0 }
                | Op::IncLocalI { index: 0 }
                | Op::DecLocal { index: 0 }
                | Op::DecLocalI { index: 0 },
            ) => false,
            Step::Op(
                Op::Jump { offset }
                | Op::PopJump { offset }
                | Op::IfTrue { offset }
                | Op::IfFalse { offset },
            ) => *offset > i,
            _ => true,
        })
}

/// Whether an op's regular handler also works in the activation of a method
/// that the op's method was inlined into. It can't use the scope stack or the
/// superclass, for example.
pub fn can_move(op: &Op<'_>) -> bool {
    matches!(
        op,
        Op::Add { .. }
            | Op::AddI
            | Op::SubtractI
            | Op::Equals
            | Op::StrictEquals
            | Op::LessThan
            | Op::LessEquals
            | Op::GreaterThan
            | Op::GreaterEquals
            | Op::CoerceS
            | Op::ConvertS
            | Op::Construct { .. }
            | Op::ConstructSlot { .. }
            | Op::GetPropertyStatic { .. }
            | Op::GetPropertyFast { .. }
            | Op::SetPropertyStatic { .. }
            | Op::SetPropertyFast { .. }
            | Op::SetSlot { .. }
            | Op::IsTypeLate
            | Op::AsTypeLate
            | Op::CallProperty { .. }
            | Op::CallPropVoid { .. }
    )
}

/// The steps to use for a method when it's inlined.
pub fn body_steps<'gc>(
    activation: &mut Activation<'_, 'gc>,
    steps: &[Step<'gc>],
) -> Box<[Step<'gc>]> {
    let step = |step: &Step<'gc>| match *step {
        // This would get the scope of the other method.
        Step::Op(Op::GetOuterScope { index }) => {
            Step::Object(activation.outer().get_unchecked(index).values())
        }
        step => step,
    };
    steps.iter().map(step).collect()
}

/// Whether an op accesses locals.
fn uses_locals(op: &Op<'_>) -> bool {
    matches!(
        op,
        Op::GetLocal { .. }
            | Op::SetLocal { .. }
            | Op::StoreLocal { .. }
            | Op::Kill { .. }
            | Op::IncLocal { .. }
            | Op::IncLocalI { .. }
            | Op::DecLocal { .. }
            | Op::DecLocalI { .. }
    )
}

fn move_jump(op: Op<'_>, to: impl Fn(usize) -> usize) -> Op<'_> {
    match op {
        Op::Jump { offset } => Op::Jump { offset: to(offset) },
        Op::PopJump { offset } => Op::PopJump { offset: to(offset) },
        Op::IfTrue { offset } => Op::IfTrue { offset: to(offset) },
        Op::IfFalse { offset } => Op::IfFalse { offset: to(offset) },
        op => op,
    }
}

/// Replaces calls with the steps of the called methods.
pub fn expand<'gc>(
    steps: &[Step<'gc>],
    activation: &Activation<'_, 'gc>,
    caller: Method<'gc>,
    candidates: &[Candidate<'gc>],
    num_locals: usize,
    max_stack: usize,
) -> Expanded<'gc> {
    let mut out = Expanded {
        steps: Vec::new(),
        origins: Vec::new(),
        calls: Vec::new(),
        max_stack,
    };
    // Where each of the original steps ended up.
    let mut moved = Vec::with_capacity(steps.len());

    for (i, step) in steps.iter().enumerate() {
        moved.push(out.steps.len());
        let candidate = candidates.iter().find(|c| c.step == i);
        if let Some(c) = candidate
            && let Some(body) = c.method.regcode().and_then(|rc| rc.body.as_ref())
            && out.steps.len() < MAX_STEPS
            && body.can_move_to(activation, caller, c.method)
            && num_locals + c.base + body.num_locals + body.max_stack <= MAX_FRAME
            && (c.constructs.is_none() || has_scope(c, body))
        {
            out.inline(c, body);
        } else {
            out.steps.push(*step);
        }
        out.origins.resize(out.steps.len(), i as u32);
    }

    // The jumps of inlined methods are already correct.
    for (i, step) in steps.iter().enumerate() {
        if let Step::Op(op) = *step
            && let Step::Op(new) = &mut out.steps[moved[i]]
        {
            *new = move_jump(op, |t| moved[t]);
        }
    }
    out
}

/// Whether the method is known to have the scope chain it needs.
fn has_scope<'gc>(c: &Candidate<'gc>, body: &Body<'gc>) -> bool {
    body.outer
        .is_none_or(|needed| c.outer.is_some_and(|outer| outer.ptr_eq(needed)))
}

impl<'gc> Expanded<'gc> {
    fn inline(&mut self, c: &Candidate<'gc>, body: &Body<'gc>) {
        let call = self.calls.len() as u16;
        let first_nested = call + 1;
        if c.constructs.is_some() {
            self.steps.push(Step::Alloc { call });
        } else if c.is_virtual || !has_scope(c, body) {
            self.steps.push(Step::Guard { call });
        }
        self.steps.push(Step::Enter { call });

        let start = self.steps.len();
        let stack = c.base + body.num_locals;
        self.max_stack = self.max_stack.max(stack + body.max_stack);
        self.calls.push(Call {
            method: c.method,
            index: c.index,
            base: c.base,
            constructs: c.constructs,
            outer: body.outer,
            is_leaf: body.is_leaf,
            num_locals: body.num_locals,
            uses_receiver: c.constructs.is_some()
                || body
                    .steps
                    .iter()
                    .any(|s| matches!(s, Step::Op(Op::GetLocal { index: 0 }))),
            push_result: c.push_result,
            end: start + body.steps.len(),
            code_start: 0,
            code_end: 0,
        });
        self.calls.extend(body.calls.iter().map(|nested| Call {
            base: stack + nested.base,
            end: start + nested.end,
            ..*nested
        }));
        self.steps.extend(body.steps.iter().map(|step| match *step {
            Step::Op(op) if uses_locals(&op) => Step::LocalOp {
                op,
                base: c.base as u32,
            },
            Step::Op(Op::ReturnValue { return_type }) => Step::Return {
                call,
                class: return_type,
                is_void: false,
            },
            Step::Op(Op::ReturnVoid { return_type }) => Step::Return {
                call,
                class: return_type,
                is_void: true,
            },
            Step::Op(op) => Step::Op(move_jump(op, |t| start + t)),
            Step::LocalOp { op, base } => Step::LocalOp {
                op,
                base: stack as u32 + base,
            },
            Step::Object(object) => Step::Object(object),
            Step::Alloc { call } => Step::Alloc {
                call: first_nested + call,
            },
            Step::Guard { call } => Step::Guard {
                call: first_nested + call,
            },
            Step::Enter { call } => Step::Enter {
                call: first_nested + call,
            },
            Step::Return {
                call,
                class,
                is_void,
            } => Step::Return {
                call: first_nested + call,
                class,
                is_void,
            },
        }));
    }
}
