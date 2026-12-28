//! Build the stack check and member reads for PrintMembers.

use super::{RecordMemberChoices, state::RecordState};
use crate::parser::{
    Box, Expr, ExprKind, Literal, PredefinedType, Span, Stmt, StmtKind, Vec, synth_block, synth_call,
    synth_member, synth_predefined,
};

impl RecordMemberChoices<'_> {
    // Only the root checks the stack. An empty level forwards its base's
    // result. A level that adds text needs that result before it prints
    // its first name (C# 9 proposal, Records, Printing members).
    pub(in crate::parser) fn print_base(
        &self,
        printed: &[&str],
        span: Span,
        separator: impl FnOnce() -> Stmt,
    ) -> (Vec<Stmt>, Expr) {
        let result = Expr::new(ExprKind::Literal(Literal::Boolean(!printed.is_empty())), span);
        if self.derived.is_none() {
            return (stack_guard(self, printed, span), result);
        }
        let call = synth_call(
            synth_member(Expr::new(ExprKind::Base, span), "PrintMembers", span),
            alloc::vec![Expr::name(Box::from("builder"), span)],
            span,
        );
        if printed.is_empty() {
            return (Vec::new(), call);
        }
        let prefix = Stmt::new(
            StmtKind::If {
                condition: call,
                then_branch: Box::new(synth_block(alloc::vec![separator()], span)),
                else_branch: None,
            },
            span,
        );
        (alloc::vec![prefix], result)
    }
}

impl RecordState<'_> {
    // Keep a mutable value receiver at its field address. Append(object)
    // handles null references and prints a pointer property's unsigned
    // address after conversion (C# 9 proposal, Records, Printing members).
    pub(in crate::parser) fn print_value(&self, receiver: Expr, name: &str, span: Span) -> Expr {
        let mut value = synth_member(receiver, name, span);
        if self.mutable_print_fields.contains(name) {
            return synth_call(synth_member(value, "ToString", span), Vec::new(), span);
        }
        if self.pointer_properties.contains(name) {
            value = Expr::new(
                ExprKind::Cast {
                    target: synth_predefined(PredefinedType::Ulong, span),
                    operand: Box::new(value),
                },
                span,
            );
        }
        Expr::new(
            ExprKind::Cast {
                target: synth_predefined(PredefinedType::Object, span),
                operand: Box::new(value),
            },
            span,
        )
    }
}

// Printing a member can call another record's ToString. Check the stack
// before the first such call if the library supplies the check (C# 9
// proposal, Records, Printing members: PrintMembers and ToString methods).
pub(in crate::parser) fn stack_guard(choices: &RecordMemberChoices<'_>, printed: &[&str], span: Span) -> Vec<Stmt> {
    if !choices.has_stack_guard || printed.is_empty() {
        return Vec::new();
    }
    let mut method = choices.system_namespace(span);
    for name in [
        "Runtime",
        "CompilerServices",
        "RuntimeHelpers",
        "EnsureSufficientExecutionStack",
    ] {
        method = synth_member(method, name, span);
    }
    alloc::vec![Stmt::new(
        StmtKind::Expression(synth_call(method, Vec::new(), span)),
        span,
    )]
}
