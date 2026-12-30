//! Evaluation stacks meet at instruction boundaries (ECMA-335 I.12.3.2.1).
//! A suspension preserves the operands below the helper argument and only
//! the slots that a continuation can still read (runtime async draft I.8.4.5).

use super::{AsyncMethod, Helper, Site, contract::Scope};
use crate::{SigType as Ty, StackClass, tables::table};
use alloc::{
    boxed::Box,
    collections::{BTreeSet, VecDeque},
    vec,
    vec::Vec,
};
use lamella_cil::{EhKind, Instruction, MethodBodyImage, Opcode::*, Operand};
use lamella_token::Token;

type Check<T> = Result<T, &'static str>;
type Slots = BTreeSet<usize>;

// Keep provenance separate from the stack type. Converting a managed
// address to a native integer does not extend its lifetime.
#[derive(Clone)]
struct Value {
    ty: Ty,
    address: bool,
}

#[derive(Clone, Default)]
struct State {
    stack: Vec<Value>,
    derived: Slots,
}

impl State {
    fn pop(&mut self) -> Check<Value> {
        self.stack.pop().ok_or("evaluation stack underflow")
    }

    fn push(&mut self, ty: Ty) {
        self.stack.push(Value { ty, address: false })
    }

    fn merge(&mut self, scope: &Scope<'_, '_>, other: &Self) -> Check<bool> {
        if self.stack.len() != other.stack.len() {
            return Err("inconsistent stack depth at join");
        }
        let before = self.derived.len();
        self.derived.extend(&other.derived);
        let mut changed = self.derived.len() != before;
        for (left, right) in self.stack.iter_mut().zip(&other.stack) {
            if !compatible(scope, &left.ty, &right.ty) {
                return Err("incompatible stack types at join");
            }
            if left.ty != right.ty
                && left.ty.stack_class() == Some(StackClass::ObjectRef)
                && left.ty != Ty::Object
            {
                left.ty = Ty::Object;
                changed = true;
            }
            if !left.address && right.address {
                left.address = true;
                changed = true;
            }
        }
        Ok(changed)
    }
}

// On the evaluation stack an enum has the representation of its single
// instance field (ECMA-335 II.14.3 and I.12.1.3).
fn stack_class(scope: &Scope<'_, '_>, ty: &Ty) -> Option<StackClass> {
    let Ty::ValueType(t) = ty else {
        return ty.stack_class();
    };
    let (a, def) = scope.resolve(*t)?;
    let base = a.type_token_name(def.extends())?;
    if base.namespace != "System" || base.name != "Enum" {
        return None;
    }
    def.fields()
        .find(|f| !f.is_static())?
        .signature()?
        .stack_class()
}

fn compatible(scope: &Scope<'_, '_>, a: &Ty, b: &Ty) -> bool {
    use StackClass::{Float32, Float64};
    if a == b {
        return true;
    }
    match (stack_class(scope, a), stack_class(scope, b)) {
        (Some(Float32 | Float64), Some(Float32 | Float64)) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

#[derive(Default)]
struct Edges {
    normal: Vec<usize>,
    // Exception dispatch supplies its own stack. Only the slot contents
    // flow from the protected instruction to a handler (I.12.4.2).
    exceptional: Vec<(usize, bool)>,
}

fn graph(body: &MethodBodyImage) -> Result<Vec<Edges>, (usize, &'static str)> {
    let count = body.code.len();
    if count == 0 {
        return Err((0, "empty IL body"));
    }
    let mut edges = Vec::with_capacity(count);
    for (i, ins) in body.code.iter().enumerate() {
        let mut out = Edges::default();
        match &ins.operand {
            Operand::Target(t) => out.normal.push(*t as usize),
            Operand::Switch(ts) => out.normal.extend(ts.iter().map(|&t| t as usize)),
            _ => {}
        }
        if !matches!(
            ins.opcode,
            Br | BrS | Leave | LeaveS | Throw | Rethrow | Ret | Endfilter | Endfinally | Jmp
        ) {
            out.normal.push(i + 1);
        }
        if out.normal.iter().any(|&t| t >= count) {
            return Err((i, "invalid branch or fallthrough"));
        }
        edges.push(out)
    }
    for c in &body.handlers {
        let handler = c.handler_range.start as usize;
        let start = c.try_range.start as usize;
        let end = c.try_range.end as usize;
        let handler_end = c.handler_range.end as usize;
        if handler >= handler_end || handler_end > count || start >= end || end > count {
            return Err((start, "invalid exception range"));
        }
        for edge in &mut edges[start..end] {
            if let EhKind::Filter { filter_start } = c.kind {
                if filter_start as usize >= handler {
                    return Err((start, "invalid filter range"));
                }
                edge.exceptional.push((filter_start as usize, true));
            }
            edge.exceptional.push((
                handler,
                matches!(c.kind, EhKind::Filter { .. } | EhKind::Catch(_)),
            ));
        }
    }
    Ok(edges)
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Address,
    Write,
}

// Slots consist of all arguments followed by all locals. As in the IL,
// the implicit receiver, when present, has argument number zero.
fn slot(ins: &Instruction, argc: usize) -> Check<Option<(usize, Access)>> {
    use Access::*;
    let n = match ins.operand {
        Operand::Variable(i) => i as usize,
        _ => 0,
    };
    let argument = match ins.opcode {
        Ldarg0 => (0, Read),
        Ldarg1 => (1, Read),
        Ldarg2 => (2, Read),
        Ldarg3 => (3, Read),
        Ldarg | LdargS => (n, Read),
        Ldarga | LdargaS => (n, Address),
        Starg | StargS => (n, Write),
        _ => {
            return Ok(Some(match ins.opcode {
                Ldloc0 => (argc, Read),
                Ldloc1 => (argc + 1, Read),
                Ldloc2 => (argc + 2, Read),
                Ldloc3 => (argc + 3, Read),
                Ldloc | LdlocS => (argc + n, Read),
                Ldloca | LdlocaS => (argc + n, Address),
                Stloc0 => (argc, Write),
                Stloc1 => (argc + 1, Write),
                Stloc2 => (argc + 2, Write),
                Stloc3 => (argc + 3, Write),
                Stloc | StlocS => (argc + n, Write),
                _ => return Ok(None),
            }));
        }
    };
    if argument.0 >= argc {
        return Err("invalid argument index");
    }
    Ok(Some(argument))
}

fn liveness(accesses: &[Option<(usize, Access)>], edges: &[Edges]) -> Vec<Slots> {
    let mut live = vec![Slots::new(); edges.len()];
    let mut predecessors = vec![Vec::new(); edges.len()];
    for (i, edge) in edges.iter().enumerate() {
        for &to in &edge.normal {
            predecessors[to].push(i)
        }
        for &(to, _) in &edge.exceptional {
            predecessors[to].push(i)
        }
    }
    let mut work: VecDeque<_> = (0..edges.len()).rev().collect();
    while let Some(i) = work.pop_front() {
        let mut needed = Slots::new();
        for &to in &edges[i].normal {
            needed.extend(&live[to]);
        }
        if let Some((n, access)) = accesses[i] {
            match access {
                Access::Write => {
                    needed.remove(&n);
                }
                Access::Read | Access::Address => {
                    needed.insert(n);
                }
            }
        }
        for &(to, _) in &edges[i].exceptional {
            needed.extend(&live[to]);
        }
        if needed != live[i] {
            live[i] = needed;
            work.extend(&predecessors[i]);
        }
    }
    live
}

pub(super) fn verify(
    scope: &Scope<'_, '_>,
    m: &mut AsyncMethod,
    body: &MethodBodyImage,
    offsets: &[u32],
) -> Result<(), (usize, &'static str)> {
    let edges = graph(body)?;
    let argc = m.arguments.len();
    let slots: Vec<_> = m
        .arguments
        .iter()
        .chain(m.locals.iter().map(|v| &v.ty))
        .collect();
    let unsafe_slots: Slots = slots
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            (scope.stack_only(t) || i >= argc && m.locals[i - argc].pinned).then_some(i)
        })
        .collect();
    let accesses = body
        .code
        .iter()
        .enumerate()
        .map(|(i, ins)| slot(ins, argc).map_err(|e| (i, e)))
        .collect::<Result<Vec<_>, _>>()?;
    let live = liveness(&accesses, &edges);
    let mut incoming = vec![None; edges.len()];
    incoming[0] = Some(State::default());
    let mut work = VecDeque::from([0]);
    while let Some(i) = work.pop_front() {
        let mut state = incoming[i].clone().unwrap();
        let exceptional = state.derived.clone();
        let ins = &body.code[i];
        let action = if let Ok(n) = m.sites.binary_search_by_key(&offsets[i], |s| s.offset) {
            suspend(
                scope,
                &mut m.sites[n],
                &mut state,
                &live[i],
                &unsafe_slots,
                argc,
            )
        } else if let Some((n, access)) = accesses[i] {
            access_slot(&mut state, &slots, &unsafe_slots, n, access)
        } else {
            step(scope, &mut state, ins, m.result.as_ref())
        };
        action.map_err(|e| (i, e))?;
        if state.stack.len() > usize::from(body.max_stack) {
            return Err((i, "evaluation stack exceeds maxstack"));
        }
        let mut send = |to: usize, frame: &State| -> Result<(), (usize, &'static str)> {
            if let Some(old) = &mut incoming[to] {
                if !old.merge(scope, frame).map_err(|e| (to, e))? {
                    return Ok(());
                }
            } else {
                incoming[to] = Some(frame.clone())
            }
            work.push_back(to);
            Ok(())
        };
        for &to in &edges[i].normal {
            send(to, &state)?;
        }
        for &(to, exception) in &edges[i].exceptional {
            let mut handler = State {
                stack: Vec::new(),
                derived: exceptional.clone(),
            };
            if exception {
                handler.push(Ty::Object);
            }
            send(to, &handler)?;
        }
    }
    for site in &m.sites {
        let i = offsets.binary_search(&site.offset).unwrap();
        if incoming[i].is_none() {
            return Err((i, "unreachable suspension has no verifiable stack"));
        }
    }
    Ok(())
}

fn access_slot(
    state: &mut State,
    slots: &[&Ty],
    unsafe_slots: &Slots,
    n: usize,
    access: Access,
) -> Check<()> {
    let ty = *slots.get(n).ok_or("invalid argument or local index")?;
    match access {
        Access::Write => {
            let v = state.pop()?;
            if v.address {
                state.derived.insert(n);
            } else {
                state.derived.remove(&n);
            }
        }
        Access::Read => state.stack.push(Value {
            ty: ty.clone(),
            address: unsafe_slots.contains(&n) || state.derived.contains(&n),
        }),
        Access::Address => state.stack.push(Value {
            ty: Ty::ByRef(Box::new(ty.clone())),
            address: true,
        }),
    }
    Ok(())
}

fn suspend(
    scope: &Scope<'_, '_>,
    site: &mut Site,
    state: &mut State,
    live: &Slots,
    unsafe_slots: &Slots,
    argc: usize,
) -> Check<()> {
    if state
        .stack
        .iter()
        .any(|v| v.address || scope.stack_only(&v.ty))
        || !live.is_disjoint(unsafe_slots)
        || !live.is_disjoint(&state.derived)
    {
        return Err("an address, pinned value or stack-only value is live across suspension");
    }
    let input = state.pop()?;
    let (params, _) = call_signature(scope, site.target)?;
    // Task<T> is invariant. Its instantiations occupy the same stack
    // class, but Await<T> must produce the exact T supplied by its input.
    let mismatched_task = match (site.helper, scope.shape(&input.ty)) {
        (Helper::TaskOfT, Ok((kind, arg))) => kind != Helper::TaskOfT || arg != site.argument,
        (Helper::TaskOfT | Helper::Task, _) => {
            matches!(input.ty, Ty::String | Ty::SzArray(_) | Ty::Array { .. })
        }
        _ => false,
    };
    if mismatched_task || !compatible(scope, &params[0], &input.ty) {
        return Err("invalid helper argument on the stack");
    }
    site.live_arguments = live.range(..argc).copied().collect();
    site.live_locals = live.range(argc..).map(|&i| i - argc).collect();
    site.stack = state.stack.iter().map(|v| v.ty.clone()).collect();
    if site.helper.returns_value() {
        state.push(
            site.argument
                .clone()
                .ok_or("missing result type argument")?,
        );
    }
    Ok(())
}

fn substitute(ty: &mut Ty, class: &[Ty], method: &[Ty]) {
    match ty {
        Ty::MVar(i) => {
            if let Some(t) = method.get(*i as usize) {
                *ty = t.clone()
            }
        }
        Ty::Var(i) => {
            if let Some(t) = class.get(*i as usize) {
                *ty = t.clone()
            }
        }
        Ty::ByRef(t) | Ty::Pointer(t) | Ty::SzArray(t) | Ty::Array { element: t, .. } => {
            substitute(t, class, method)
        }
        Ty::GenericInst { arguments, .. } => {
            for t in arguments {
                substitute(t, class, method)
            }
        }
        _ => {}
    }
}

fn call_signature(scope: &Scope<'_, '_>, target: Token) -> Check<(Vec<Ty>, Ty)> {
    let a = scope.assembly;
    let mut sig;
    let mut class = Vec::new();
    let mut method = Vec::new();
    if target.table() == table::STAND_ALONE_SIG {
        let blob = a
            .tables()
            .row(target.table(), target.row())
            .and_then(|row| a.image().blob().get(row.raw(0)).ok());
        sig = blob
            .and_then(|b| crate::parse_method(b).ok())
            .ok_or("invalid calli signature")?;
    } else {
        let open = a.method_spec_method(target).unwrap_or(target);
        if open != target {
            method = a
                .method_spec_instantiation(target)
                .ok_or("invalid generic call")?;
        }
        sig = a
            .resolve_method(open)
            .and_then(|m| m.signature)
            .ok_or("invalid call signature")?;
        if open.table() == table::MEMBER_REF
            && let Some(Ty::GenericInst { arguments, .. }) = a
                .member_ref(open.row())
                .and_then(|r| a.type_spec_signature(r.parent()))
        {
            class = arguments
        }
    }
    for t in &mut sig.parameters {
        substitute(t, &class, &method)
    }
    substitute(&mut sig.return_type, &class, &method);
    if sig.has_this {
        sig.parameters.insert(0, Ty::Object);
    }
    Ok((sig.parameters, sig.return_type))
}

fn instance_type(scope: &Scope<'_, '_>, token: Token, result: Option<&Ty>) -> Ty {
    let a = scope.assembly;
    if let Some(ty) = a.type_spec_signature(token) {
        return ty;
    }
    // A TypeRef operand carries no class/value bit (II.22.38). The
    // signature supplies it even when the defining assembly is absent.
    if result == Some(&Ty::ValueType(token))
        || scope
            .resolve(token)
            .is_some_and(|(_, ty)| ty.is_value_type())
    {
        return Ty::ValueType(token);
    }
    if let Some(n) = a.type_token_name(token)
        && n.namespace == "System"
    {
        match n.name {
            "Int32" => return Ty::I4,
            "UInt32" => return Ty::U4,
            "Boolean" => return Ty::Boolean,
            "Int64" => return Ty::I8,
            "UInt64" => return Ty::U8,
            "Single" => return Ty::R4,
            "Double" => return Ty::R8,
            "IntPtr" => return Ty::IntPtr,
            "UIntPtr" => return Ty::UIntPtr,
            "Int16" => return Ty::I2,
            "UInt16" => return Ty::U2,
            "Char" => return Ty::Char,
            "SByte" => return Ty::I1,
            "Byte" => return Ty::U1,
            _ => {}
        }
    }
    Ty::Class(token)
}

fn step(scope: &Scope<'_, '_>, s: &mut State, ins: &Instruction, result: Option<&Ty>) -> Check<()> {
    let a = scope.assembly;
    let token = match ins.operand {
        Operand::Token(t) => t,
        _ => Token(0),
    };
    match ins.opcode {
        Ret => {
            if s.stack.len() != usize::from(result.is_some()) {
                return Err("incorrect stack depth at marked return");
            }
            if let Some(expected) = result {
                let v = s.pop()?;
                if v.address || !compatible(scope, &v.ty, expected) {
                    return Err("incorrect marked return value");
                }
            }
        }
        Call | Callvirt | Calli | Newobj => {
            let (args, mut ret) = call_signature(scope, token)?;
            let constructor = ins.opcode == Newobj;
            if constructor {
                let owner = match token.table() {
                    table::METHOD_DEF => a.method_def_owner(token).map(|d| d.token()),
                    table::MEMBER_REF => a.member_ref(token.row()).map(|r| r.parent()),
                    _ => None,
                }
                .ok_or("invalid constructor")?;
                ret = instance_type(scope, owner, result);
            }
            let n = args
                .len()
                .checked_sub(usize::from(constructor))
                .ok_or("invalid constructor signature")?
                + usize::from(ins.opcode == Calli);
            let top = s.stack.len().checked_sub(n).ok_or("call stack underflow")?;
            let address = s.stack[top..].iter().any(|v| v.address);
            s.stack.truncate(top);
            if ret != Ty::Void {
                let alias = scope.stack_only(&ret)
                    || address && ret.stack_class() == Some(StackClass::NativeInt);
                s.stack.push(Value {
                    ty: ret,
                    address: alias,
                });
            }
        }
        Ldnull => s.push(Ty::Object),
        Ldstr => s.push(Ty::String),
        LdcI4M1 | LdcI40 | LdcI41 | LdcI42 | LdcI43 | LdcI44 | LdcI45 | LdcI46 | LdcI47
        | LdcI48 | LdcI4S | LdcI4 | Sizeof => s.push(Ty::I4),
        LdcI8 => s.push(Ty::I8),
        LdcR4 => s.push(Ty::R4),
        LdcR8 => s.push(Ty::R8),
        Dup => s
            .stack
            .push(s.stack.last().ok_or("dup stack underflow")?.clone()),
        Leave | LeaveS => s.stack.clear(),
        Pop | Brfalse | BrfalseS | Brtrue | BrtrueS | Switch | Throw | Endfilter | Stsfld
        | Initobj => {
            s.pop()?;
        }
        Beq | BeqS | Bge | BgeS | Bgt | BgtS | Ble | BleS | Blt | BltS | BneUn | BneUnS | BgeUn
        | BgeUnS | BgtUn | BgtUnS | BleUn | BleUnS | BltUn | BltUnS | Stfld | Stobj | Cpobj
        | StindI | StindI1 | StindI2 | StindI4 | StindI8 | StindR4 | StindR8 | StindRef => {
            s.pop()?;
            s.pop()?;
        }
        Stelem | StelemI | StelemI1 | StelemI2 | StelemI4 | StelemI8 | StelemR4 | StelemR8
        | StelemRef | Cpblk | Initblk => {
            s.pop()?;
            s.pop()?;
            s.pop()?;
        }
        Ceq | Cgt | CgtUn | Clt | CltUn => {
            s.pop()?;
            s.pop()?;
            s.push(Ty::I4);
        }
        Add | Sub | Mul | Div | DivUn | Rem | RemUn | And | Or | Xor | Shl | Shr | ShrUn
        | AddOvf | AddOvfUn | MulOvf | MulOvfUn | SubOvf | SubOvfUn => {
            let b = s.pop()?;
            let mut v = s.pop()?;
            v.address |= b.address;
            if b.ty.stack_class() == Some(StackClass::NativeInt) {
                v.ty = b.ty;
            }
            s.stack.push(v);
        }
        ConvI | ConvU | ConvOvfI | ConvOvfU | ConvOvfIUn | ConvOvfUUn | ConvI1 | ConvI2
        | ConvI4 | ConvI8 | ConvR4 | ConvR8 | ConvU4 | ConvU8 | ConvU1 | ConvU2 | ConvRUn
        | ConvOvfI1 | ConvOvfI2 | ConvOvfI4 | ConvOvfI8 | ConvOvfU1 | ConvOvfU2 | ConvOvfU4
        | ConvOvfU8 | ConvOvfI1Un | ConvOvfI2Un | ConvOvfI4Un | ConvOvfI8Un | ConvOvfU1Un
        | ConvOvfU2Un | ConvOvfU4Un | ConvOvfU8Un => {
            let v = s.stack.last_mut().ok_or("conversion stack underflow")?;
            v.ty = match ins.opcode {
                ConvI | ConvU | ConvOvfI | ConvOvfU | ConvOvfIUn | ConvOvfUUn => Ty::IntPtr,
                ConvI8 | ConvU8 | ConvOvfI8 | ConvOvfU8 | ConvOvfI8Un | ConvOvfU8Un => Ty::I8,
                ConvR4 => Ty::R4,
                ConvR8 | ConvRUn => Ty::R8,
                _ => Ty::I4,
            }
        }
        Newarr => {
            s.pop()?;
            s.push(Ty::SzArray(Box::new(instance_type(scope, token, result))));
        }
        Ldlen => {
            s.pop()?;
            s.push(Ty::UIntPtr);
        }
        Ldelem | LdelemI | LdelemI1 | LdelemI2 | LdelemI4 | LdelemI8 | LdelemR4 | LdelemR8
        | LdelemU1 | LdelemU2 | LdelemU4 | LdelemRef | LdindI | LdindI1 | LdindI2 | LdindI4
        | LdindI8 | LdindU1 | LdindU2 | LdindU4 | LdindR4 | LdindR8 | LdindRef | Ldobj
        | UnboxAny => {
            if !matches!(
                ins.opcode,
                LdindI
                    | LdindI1
                    | LdindI2
                    | LdindI4
                    | LdindI8
                    | LdindU1
                    | LdindU2
                    | LdindU4
                    | LdindR4
                    | LdindR8
                    | LdindRef
                    | Ldobj
                    | UnboxAny
            ) {
                s.pop()?;
            }
            let base = s.pop()?;
            s.push(match ins.opcode {
                Ldelem | Ldobj | UnboxAny => instance_type(scope, token, result),
                LdelemI | LdindI => Ty::IntPtr,
                LdelemI8 | LdindI8 => Ty::I8,
                LdelemR4 | LdindR4 => Ty::R4,
                LdelemR8 | LdindR8 => Ty::R8,
                LdelemRef | LdindRef => match base.ty {
                    Ty::SzArray(t) | Ty::ByRef(t) => *t,
                    _ => Ty::Object,
                },
                _ => Ty::I4,
            });
        }
        Ldfld | Ldsfld => {
            if ins.opcode == Ldfld {
                s.pop()?;
            }
            let ty = if token.table() == table::MEMBER_REF {
                let r = a.member_ref(token.row()).ok_or("invalid field reference")?;
                let mut t = r.field_type().ok_or("invalid field signature")?;
                if let Some(Ty::GenericInst { arguments, .. }) = a.type_spec_signature(r.parent()) {
                    substitute(&mut t, &arguments, &[]);
                }
                t
            } else {
                a.field_signature(token).ok_or("invalid field signature")?
            };
            s.push(ty);
        }
        Ldelema | Ldflda | Ldsflda | Unbox | Mkrefany | Refanyval | Ldftn | Ldvirtftn | Arglist => {
            if ins.opcode == Ldelema {
                s.pop()?;
            }
            if !matches!(ins.opcode, Ldsflda | Ldftn | Arglist) {
                s.pop()?;
            }
            s.stack.push(Value {
                ty: Ty::IntPtr,
                address: true,
            });
        }
        Box | Castclass | Isinst => {
            s.pop()?;
            s.push(Ty::Object);
        }
        Refanytype => {
            s.pop()?;
            s.push(Ty::IntPtr);
        }
        Ldtoken => s.push(Ty::IntPtr),
        Neg | Not | Ckfinite => {
            if s.stack.is_empty() {
                return Err("unary operation stack underflow");
            }
        }
        Nop | Break | Br | BrS | Rethrow | Endfinally | Unaligned | Volatile | Constrained
        | Readonly => {}
        _ => return Err("unsupported instruction in a marked body"),
    }
    Ok(())
}
