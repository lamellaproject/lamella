//! A partial method uses the ordinary method header and body
//! (C# 3.0 spec 10.2.7, Partial methods).

use super::*;

enum Placement {
    BeforeResult,
    BeforeModifier(Modifier),
    VoidField,
}

impl Parser {
    pub(super) fn modifier_after_async(&mut self) -> bool {
        self.async_is_a_modifier_here() || self.partial_method_ahead().is_some()
    }

    pub(super) fn partial_method_modifier(&mut self, preceding: &[Modifier]) -> bool {
        let Some(placement) = self.partial_method_ahead() else {
            return false;
        };
        let at = self.current().span;
        let misplaced = match placement {
            Placement::BeforeResult => false,
            Placement::VoidField => true,
            Placement::BeforeModifier(next) => {
                next != Modifier::Partial && !preceding.contains(&next)
            }
        };
        if misplaced {
            self.report(DiagnosticKind::PartialModifierPosition, at);
        } else if !preceding.contains(&Modifier::Partial) {
            self.gate_feature(Feature::PartialMethod, at);
            self.check_readonly_partial(preceding);
        }
        true
    }

    // A readonly partial method requires C# 8 (C# 8 proposal, Readonly
    // Instance Members). Each modifier
    // occupies one token immediately before the partial keyword.
    fn check_readonly_partial(&mut self, preceding: &[Modifier]) {
        if self.version < LanguageVersion::CSharp8
            && let Some(index) = preceding.iter().position(|m| *m == Modifier::Readonly)
        {
            let span = self.tokens[self.position - preceding.len() + index].span;
            self.report(
                DiagnosticKind::FeatureRequiresLaterVersion {
                    feature: "readonly members",
                    required: "8.0",
                    current: self.version,
                },
                span,
            );
        }
    }

    // The word can itself name the return type. Look for a separate type
    // and method name before consuming it as a modifier (C# 3.0 spec
    // 10.2.7, Partial methods, and C# 9 proposal, Extending Partial Methods).
    fn partial_method_ahead(&mut self) -> Option<Placement> {
        if self.current_contextual_keyword() != Some("partial") || self.partial_is_a_modifier_here()
        {
            return None;
        }
        let position = self.position;
        let diagnostics = self.diagnostics.len();
        self.bump();
        let placement = self.scan_partial_method();
        self.position = position;
        self.diagnostics.truncate(diagnostics);
        placement
    }

    fn scan_partial_method(&mut self) -> Option<Placement> {
        let mut first = None;
        loop {
            if let Some(modifier) = self.current_keyword().and_then(modifier_of) {
                first.get_or_insert(modifier);
                self.bump();
                continue;
            }
            let start = self.position;
            let ty = self.parse_member_type();
            if !matches!(ty.kind, TypeRefKind::Error)
                && matches!(self.current().kind, TokenKind::Identifier(_))
            {
                if self.next_is(Punctuator::OpenParen)
                    || self.next_is(Punctuator::LessThan)
                    || self.explicit_interface_qualifier_ahead()
                {
                    return Some(first.map_or(Placement::BeforeResult, Placement::BeforeModifier));
                }
                if Self::type_is_void(&ty) && self.next_is(Punctuator::Semicolon) {
                    return Some(Placement::VoidField);
                }
            }
            // A repeated contextual modifier can also be a type name.
            // Retry it as a modifier if the method header does not fit.
            self.position = start;
            let modifier = match self.current_contextual_keyword() {
                Some("partial") => Modifier::Partial,
                Some("async") => Modifier::Async,
                _ => return None,
            };
            first.get_or_insert(modifier);
            self.bump();
        }
    }

    pub(super) fn check_partial_header(&mut self, modifiers: &[Modifier], name: Span) {
        if modifiers.contains(&Modifier::Partial)
            && modifiers.iter().any(|m| {
                matches!(
                    m,
                    Modifier::Public | Modifier::Protected | Modifier::Internal | Modifier::Private
                )
            })
        {
            self.gate_feature(Feature::ExtendedPartialMethods, name);
        }
    }
}
