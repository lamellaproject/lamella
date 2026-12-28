//! Parse the optional reference kind of a foreach variable
//! (ECMA-334 7th ed 13.9.5, The foreach statement).

use super::*;

impl Parser {
    pub(super) fn parse_iteration_type(&mut self) -> TypeRef {
        let start = self.current().span;
        if !self.eat_keyword(Keyword::Ref) {
            return self.parse_type();
        }
        self.gate_feature(Feature::RefForeachIterationVariables, start);
        let is_readonly = self.eat_keyword(Keyword::Readonly);
        let referent = self.parse_type();
        if Self::type_is_void(&referent) {
            self.report(DiagnosticKind::VoidByReference, referent.span);
        }
        let span = Span::new(start.start, referent.span.end);
        TypeRef::new(
            TypeRefKind::ByRef {
                referent: Box::new(referent),
                is_readonly,
            },
            span,
        )
    }
}
