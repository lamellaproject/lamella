//! Test the symbols defined at the call site (ECMA-334 2nd ed 24.4.2,
//! The Conditional attribute).

use super::*;

impl Binder {
    pub(super) fn conditions_omit_call(&self, conditional: &[Box<str>]) -> bool {
        !conditional.is_empty()
            && !conditional
                .iter()
                .any(|symbol| self.defined_symbols.contains(symbol))
    }

    pub(super) fn omitted_invocation(&self, expr: BoundExpr) -> BoundExpr {
        if self.lacks_implementation(&expr) { return Self::erased_partial(expr); }
        let flow = (self.language_version < LanguageVersion::CSharp5).then(|| Box::new(expr));
        BoundExpr {
            kind: BoundExprKind::OmittedCall(OmittedCall::Direct(flow)),
            ty: TypeSymbol::Special(SpecialType::Void),
        }
    }
}
