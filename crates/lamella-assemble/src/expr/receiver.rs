//! An instance call evaluates its receiver before its arguments. A reference type
//! supplies the object and a value type supplies the variable (ECMA-334 4th ed
//! 14.4.3, Function member invocation).

use super::*;
use BoundExprKind as E;
use lamella_binder::{BoundStmt, BoundStmtKind as S};

// Reordered arguments save the receiver first. Only the address used as the
// instance of the call can take a copy here. A ref argument keeps its address.
pub(super) fn saved_receiver<'a>(
    first: &'a BoundExpr, value: Option<&BoundExpr>,
) -> Option<&'a BoundExpr> {
    let E::Ref { out: false, operand: place } = &first.kind else { return None };
    if !matches!(place.ty, TypeSymbol::Parameter(_)) {
        return None;
    }
    let E::Call { callee, method: Some(method), .. } = &value?.kind else { return None };
    let E::MethodGroup { receiver, .. } = &callee.kind else { return None };
    let E::Dereference { operand } = &receiver.kind else { return None };
    (!method.is_static && matches!(operand.kind, E::Temp(0))).then_some(place)
}

pub(super) fn emit_receiver(
    receiver: &BoundExpr, arguments: &[BoundExpr], frame: &Frame, tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let ty = &receiver.ty;
    // An array can have a more specific element type at run time. A
    // writable reference to its element would fail as a store of another
    // type does (ECMA-335 3rd ed III.2.3, readonly. prefix).
    let storage = if matches!(&receiver.kind, E::ElementAccess { receiver: array, .. }
        if matches!(array.ty, TypeSymbol::Array { .. }))
    {
        emit_input_address(receiver, frame, tokens, out)?;
        ReceiverStorage::Variable
    } else {
        emit_value_type_receiver_storage(receiver, frame, tokens, out)?
    };
    if storage == ReceiverStorage::FreshTemporary
        || !may_replace(receiver, arguments, frame, tokens)
        || matches!(ty, TypeSymbol::Parameter(p)
            if tokens.constant_model.source_parameter_constraints(p).is_some_and(|c| c.value_type))
    {
        return Ok(());
    }

    // A constrained call expects an address in either case. A boxed default
    // distinguishes a non-nullable value type, which keeps the original address.
    // Otherwise reuse the local for the value read through that address.
    let token = tokens.type_parameter_spec(ty).ok_or(EmitError::Unsupported(
        "a receiver type parameter with no metadata token",
    ))?;
    let slot = frame.reserve_local(ty);
    out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
    out.push(Instruction::new(Opcode::Initobj, Operand::Token(token)));
    out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
    out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
    let keep_address = out.len();
    out.push(Instruction::new(Opcode::Brtrue, Operand::Target(0)));
    out.push(Instruction::new(Opcode::Ldobj, Operand::Token(token)));
    out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
    out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
    out[keep_address].operand = Operand::Target(out.len() as u32);
    Ok(())
}

// Captured variables and iterator variables are fields here. A call can
// change such a field, an array element or the target of a reference. A
// local in this frame needs a write or an address that can carry one.
// The copy allocates when the type parameter is a value type, so it is
// left out wherever no argument can change the variable.
fn may_replace(receiver: &BoundExpr, arguments: &[BoundExpr], frame: &Frame, tokens: &Tokens) -> bool {
    let local = match &receiver.kind {
        E::Temp(_) => return false,
        E::Dereference { operand } if matches!(operand.kind, E::Temp(_)) => return false,
        E::Local(name) if frame.byref(name).is_none() => Some(name),
        _ => None,
    };
    let aliases = |place: &BoundExpr| match &place.kind {
        // No variable of a simple type holds an object.
        _ if matches!(place.ty, TypeSymbol::Special(_)) && is_value_type(&place.ty, tokens) => false,
        E::Local(name) => local.is_none_or(|own| own == name) || frame.byref(name).is_some(),
        E::Dereference { .. } | E::RefValue { .. } => true,
        _ => local.is_none(),
    };
    arguments.iter().any(|argument| {
        // The method called here writes to a ref or out argument, and by
        // then the receiver has been read.
        let argument = if let E::Ref { operand, .. } = &argument.kind { operand } else { argument };
        if only_reads_arguments(argument, tokens) {
            return false;
        }
        let mut changes = false;
        crate::awaitlower::visit_expr(argument, &mut |expr| {
            changes |= match &expr.kind {
                E::Assignment { target, .. } | E::Initialize { target, .. } => aliases(target),
                E::Ref { operand, .. } | E::AddressOf { operand } | E::MakeRef(operand)
                | E::Postfix { operand, .. }
                | E::Unary { operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement, operand, .. }
                    => aliases(operand),
                // The length of an array or a string and the value of a nullable run no code of the program.
                E::PropertyAccess { receiver, .. } => local.is_none()
                    && !matches!(receiver.ty, TypeSymbol::Array { .. } | TypeSymbol::Special(SpecialType::String))
                    && lamella_binder::nullable_underlying(&receiver.ty).is_none(),
                E::Call { .. } | E::IndexerAccess { .. } | E::ObjectCreation { .. } | E::Await { .. } => local.is_none(),
                // A concatenation asks an object for its text, but not a number.
                E::Binary { left, right, .. } if matches!(expr.ty, TypeSymbol::Special(SpecialType::String)) => {
                    local.is_none() && [left, right].into_iter().any(|part| {
                        let part = if let E::Conversion { operand, .. } = &part.kind { operand } else { part };
                        !matches!(part.ty, TypeSymbol::Special(special) if special != SpecialType::Object)
                    })
                }
                _ => false,
            };
        });
        changes
    })
}

// Two reference parameters can name the same variable even if their type
// parameters differ. We can omit the copy when a static helper only reads
// its inputs. Creating a delegate does not invoke its target (ECMA-334
// 4th ed 14.5.10.3, Delegate creation expressions).
pub(crate) fn record_helper(tokens: &mut Tokens, method: Token, body: &BoundStmt) {
    fn reads_only(stmt: &BoundStmt) -> bool {
        match &stmt.kind {
            S::Block(items) => items.iter().all(reads_only),
            S::Local { declarators, .. } => declarators.iter()
                .all(|d| d.initializer.as_ref().is_none_or(simple_value)),
            S::Return(value) => value.as_ref().is_none_or(simple_value),
            S::Empty => true,
            _ => false,
        }
    }
    if reads_only(body) {
        tokens.read_only_helpers.insert(method);
    }
}

fn simple_value(expr: &BoundExpr) -> bool {
    match &expr.kind {
        E::Local(_) | E::Literal(_) => true,
        E::Conversion { operand, .. } => simple_value(operand),
        E::DelegateCreation { receiver, .. } => receiver.as_deref().is_none_or(simple_value),
        _ => false,
    }
}

fn only_reads_arguments(expr: &BoundExpr, tokens: &Tokens) -> bool {
    let E::Call { method: Some(method), arguments, .. } = &expr.kind else { return false };
    method.is_static && !method.is_vararg
        && arguments.iter().all(|arg| match &arg.kind {
            E::Ref { out: false, operand } => matches!(operand.kind, E::Local(_)),
            _ => simple_value(arg),
        })
        && tokens.method(&method.declaring_type, ".cctor", &[]).is_none()
        && tokens.method(&method.declaring_type, &method.name, &reference_lookup_params(method))
            .is_some_and(|token| tokens.read_only_helpers.contains(&token))
}
