//! Check explicit names against the tuple conversion that precedes the
//! stores (ECMA-334 7th ed 12.21.2, Simple assignment, and 10.2.13,
//! Implicit tuple conversions).

use super::*;

#[derive(Default)]
pub(super) struct SourceNames {
    first_diagnostic: usize,
    nested: BTreeSet<u32>,
    converts_elements: bool,
}

impl SourceNames {
    fn collect_nested(&mut self, syntax: &Expr) {
        if let ExprKind::Tuple { elements } = &without_parentheses(syntax).kind {
            for element in elements {
                if let Some(name) = &element.name {
                    self.nested.insert(name.span.start);
                }
                self.collect_nested(&element.value);
            }
        }
    }

    pub(super) fn note_conversion(&mut self, source: &TypeSymbol, target: &TypeSymbol) {
        if !self.nested.is_empty() && !self.converts_elements {
            self.converts_elements = if crate::bound::is_tuple_expression(source) {
                crate::bound::tuple_expression_type(source).as_ref() != Some(target)
            } else {
                source != target
            };
        }
    }
}

impl Binder {
    pub(super) fn source_binding(&self, written: &[TupleElementExpr]) -> ElementBinding {
        let mut binding = ElementBinding::default();
        binding.names.first_diagnostic = self.diagnostic_count();
        for element in written {
            binding.names.collect_nested(&element.value);
        }
        binding
    }

    /// An inner tuple can have the same type as its destination despite
    /// different element names (ECMA-334 7th ed 8.3.11, Tuple types).
    /// Keep its own type until the conversion is checked. A lambda or a
    /// target-typed creation still needs its destination while binding.
    pub(super) fn bind_source_toward(
        &mut self,
        syntax: &Expr,
        target: &TypeSymbol,
        binding: &mut ElementBinding,
    ) -> Option<BoundExpr> {
        if !binding.names.nested.is_empty()
            && let ExprKind::Tuple { elements } = &without_parentheses(syntax).kind
            && elements.iter().all(|element| independent(&element.value))
        {
            return None;
        }
        let value = self.bind_target_typed(syntax, target)?;
        binding.names.converts_elements = true;
        Some(value)
    }

    pub(super) fn check_source_names(
        &mut self,
        value: &Expr,
        written: &[TupleElementExpr],
        types: Option<Vec<TypeSymbol>>,
        names: SourceNames,
    ) -> Option<Vec<TypeSymbol>> {
        let first = names.first_diagnostic;
        let outer = written.iter().any(|element| element.name.is_some());
        if !outer && names.nested.is_empty() {
            return types;
        }

        // The tuple binder checks a typed leaf in isolation. Replace only
        // warnings on names in this conversion. A cast or call inside an
        // element checks its own tuple and keeps its diagnostics.
        let valid = !self.errors_since(first);
        let later = self.take_diagnostics_since(first);
        if valid && let Some(types) = &types {
            let target = crate::bind::value_tuple(types);
            if names.converts_elements && !names.nested.is_empty() {
                self.report_ignored_names(value, &target);
            } else if outer {
                let typed = written.iter().all(|element| !has_no_type(&element.value));
                self.report_ignored_tuple_names(written, typed, &target);
            }
        }
        for diagnostic in later {
            if !matches!(diagnostic.kind, DiagnosticKind::TupleElementNameIgnored { .. })
                || !names.nested.contains(&diagnostic.span.start)
            {
                self.report(diagnostic);
            }
        }
        types
    }
}

fn independent(syntax: &Expr) -> bool {
    match &without_parentheses(syntax).kind {
        ExprKind::Tuple { elements } => elements.iter().all(|element| independent(&element.value)),
        ExprKind::Conditional { when_true, when_false, .. } => independent(when_true) && independent(when_false),
        _ => !has_no_type(syntax),
    }
}
