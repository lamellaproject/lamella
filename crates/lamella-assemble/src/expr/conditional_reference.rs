//! Branch to the selected variable before loading it or taking its address
//! (ECMA-334 7th ed 12.18, Conditional operator).

use super::*;

pub(crate) struct Choice<'a> {
    pub(crate) condition: &'a BoundExpr,
    pub(crate) yes: &'a BoundExpr,
    pub(crate) no: &'a BoundExpr,
}

pub(crate) fn choice(address: &BoundExpr) -> Option<Choice<'_>> {
    let BoundExprKind::Conditional { condition, when_true, when_false } = &address.kind
        else { return None };
    arms(condition, when_true, when_false)
}

pub(super) fn arms<'a>(
    condition: &'a BoundExpr, left: &'a BoundExpr, right: &'a BoundExpr,
) -> Option<Choice<'a>> {
    let BoundExprKind::Ref { out: false, operand: yes } = &left.kind else { return None };
    let BoundExprKind::Ref { out: false, operand: no } = &right.kind else { return None };
    Some(Choice { condition, yes, no })
}

// Reading a covariant array element must not request a writable address.
// That address requires a run-time type check (ECMA-334 7th ed 12.6.2.3,
// Run-time evaluation of argument lists).
pub(super) fn emit_choice_read(
    choice: Choice<'_>, frame: &Frame, tokens: &Tokens, out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_conditional(choice.condition, choice.yes, choice.no, frame, tokens, out)
}

pub(super) fn emit_choice_address(
    choice: Choice<'_>, input: bool, frame: &Frame, tokens: &Tokens, out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let address = if input { emit_input_address } else { emit_ref_argument };
    emit_expression(choice.condition, frame, tokens, out)?;
    let to_else = out.len();
    out.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
    address(choice.yes, frame, tokens, out)?;
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
    out[to_else].operand = Operand::Target(out.len() as u32);
    address(choice.no, frame, tokens, out)?;
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}
