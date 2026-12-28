//! Parse a reference local in a for initializer and recover from an
//! unexpected ref in a using resource.

use super::*;

impl Parser {
    pub(super) fn parse_reference_for(&mut self) -> ForInitializer {
        self.gate_feature(Feature::RefForLoopVariables, self.current().span);
        let (ty, declarators) = self.reference_declarators();
        ForInitializer::Declaration { ty, declarators }
    }

    /// Consume the entire declaration so the closing parenthesis or
    /// semicolon still belongs to the surrounding using statement.
    pub(super) fn parse_reference_resource(&mut self) -> UsingResource {
        self.report(DiagnosticKind::UnexpectedToken { token: "ref".into() }, self.current().span);
        let (ty, declarators) = self.reference_declarators();
        UsingResource::Declaration { ty, declarators }
    }

    /// The leading ref kind applies to every declarator. Each initializer
    /// supplies its own reference (ECMA-334 7th ed 13.6.2.4, Ref local
    /// variable declarations).
    fn reference_declarators(&mut self) -> (TypeRef, Vec<VariableDeclarator>) {
        let start = self.current().span.start;
        self.bump();
        let is_readonly = self.eat_keyword(Keyword::Readonly);
        let referent = self.parse_type();
        if Self::type_is_void(&referent) {
            self.report(DiagnosticKind::VoidByReference, referent.span);
        }
        let span = Span::new(start, referent.span.end);
        let ty = TypeRef::new(
            TypeRefKind::ByRef { referent: Box::new(referent), is_readonly },
            span,
        );
        let declarators = self.parse_variable_declarators(InitializerRefs::ByRefLocal { is_readonly });
        if !self.version.supports(Feature::ByRefLocalsAndReturns) {
            for declarator in &declarators {
                if let Some(value) = &declarator.initializer
                    && matches!(value.kind, ExprKind::RefArgument { .. })
                {
                    self.gate_feature(Feature::ByRefLocalsAndReturns, Span::empty_at(value.span.start));
                }
            }
        }
        (ty, declarators)
    }
}
