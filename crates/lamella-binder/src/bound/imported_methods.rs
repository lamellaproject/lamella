//! Resolve a method group supplied by one or more static imports.

use super::{
    Binder, BoundExpr, BoundExprKind, CandidateSet, Diagnostic, DiagnosticKind, InferenceArguments,
    LanguageVersion, MemberLookupWalk, MemberResolution, MethodSymbol, Span, TypeSymbol,
};
use alloc::{boxed::Box, vec::Vec};

impl Binder {
    pub(super) fn static_import_level(&self, owner: &TypeSymbol, name: &str) -> usize {
        Self::type_scope_key(owner).map_or(0, |key| self.import_level(&key, name, true))
    }

    // Only direct declarations participate. Extension methods have their own
    // lookup (ECMA-334 6th ed 13.5.4, Using static directives).
    fn imported_method(&self, owner: &TypeSymbol, method: &MethodSymbol) -> bool {
        method.is_static
            && !method.is_accessor
            && !Self::is_extension_method(method)
            && self.is_accessible(owner, method.accessibility)
    }

    /// Leave type lookup intact unless an invocation can reach an imported method.
    pub(super) fn expression_type_hits(
        &self,
        name: &str,
        invoked_arity: Option<usize>,
    ) -> Vec<(Box<str>, bool)> {
        let hits = self.type_namespaces_containing(name);
        if invoked_arity.is_some()
            && self.language_version >= LanguageVersion::CSharp8
            && !hits.is_empty()
            && self.imported_static_types.iter().any(|owner| {
                self.type_info_of(owner).is_some_and(|info| {
                    info.methods_named(name)
                        .any(|m| self.imported_method(owner, m))
                })
            })
        {
            return Vec::new();
        }
        hits
    }

    /// Through C# 7.3 a name supplied by distinct imports at the same level
    /// is ambiguous (ECMA-334 6th ed 13.5.3, Using namespace directives).
    /// For a combined group we keep one receiver to identify the level.
    /// Prefer a generic declaration so a written type argument list can
    /// identify the group before we have a delegate signature.
    pub(super) fn combine_imported_methods(
        &self,
        name: &str,
        members: &mut Vec<(TypeSymbol, MemberResolution)>,
    ) -> bool {
        if self.language_version < LanguageVersion::CSharp8 {
            return false;
        }
        let mut selected = None;
        for (index, (owner, member)) in members.iter().enumerate() {
            if !matches!(member, MemberResolution::MethodGroup) {
                continue;
            }
            let Some(info) = self.type_info_of(owner) else {
                continue;
            };
            for method in info
                .methods_named(name)
                .filter(|m| self.imported_method(owner, m))
            {
                selected.get_or_insert(index);
                if !method.type_parameters.is_empty() {
                    selected = Some(index);
                    break;
                }
            }
        }
        let Some(index) = selected else { return false };
        members.swap(0, index);
        members.truncate(1);
        true
    }

    /// A qualified call and a member of the enclosing type have their own lookup.
    pub(super) fn is_imported_overload_group(&self, group: &BoundExpr) -> bool {
        let BoundExprKind::MethodGroup { receiver, .. } = &group.kind else {
            return false;
        };
        self.language_version >= LanguageVersion::CSharp8
            && self.is_imported_group(group)
            && !self
                .current_type
                .as_ref()
                .is_some_and(|ty| self.within_private_scope(ty, &receiver.ty))
    }

    /// Point a failed conversion at the name that denotes the imported group.
    pub(super) fn imported_conversion_span(&self, group: &BoundExpr, span: Span) -> Span {
        if let Some((context, written)) = self.delegate_operand_span
            && context == span
            && self.is_imported_overload_group(group)
        {
            return written;
        }
        span
    }

    /// Recover the methods in scope when the binder knows how the group is used.
    pub(super) fn imported_declarations(
        &self,
        group: &BoundExpr,
    ) -> Option<Vec<(TypeSymbol, Vec<MethodSymbol>)>> {
        if !self.is_imported_overload_group(group) {
            return None;
        }
        let BoundExprKind::MethodGroup { receiver, name, .. } = &group.kind else {
            return None;
        };
        let level = self.static_import_level(&receiver.ty, name);
        let mut declarations = Vec::new();
        for owner in &self.imported_static_types {
            if self.static_import_level(owner, name) != level {
                continue;
            }
            let Some(info) = self.type_info_of(owner) else {
                continue;
            };
            let methods: Vec<_> = info
                .methods_named(name)
                .filter(|m| self.imported_method(owner, m))
                .cloned()
                .collect();
            if !methods.is_empty() {
                declarations.push((owner.clone(), methods));
            }
        }
        (!declarations.is_empty()).then_some(declarations)
    }

    /// Give both signature checks the same declarations as overload resolution.
    pub(super) fn group_declarations(
        &self,
        group: &BoundExpr,
        receiver: &TypeSymbol,
        name: &str,
        walk: MemberLookupWalk<'_>,
    ) -> Vec<(TypeSymbol, Vec<MethodSymbol>)> {
        self.imported_declarations(group)
            .unwrap_or_else(|| self.invocable_method_tiers(receiver, name, walk))
    }

    /// Preserve the declaring type through substitution, constraint checking
    /// and ranking, just as we do for candidates from unrelated interfaces.
    pub(super) fn imported_call_candidates(
        &mut self,
        group: &BoundExpr,
        type_arguments: &[TypeSymbol],
        inference: &InferenceArguments<'_>,
        span: Span,
        applicable: impl Fn(&Self, &MethodSymbol) -> bool,
    ) -> Option<CandidateSet> {
        if !inference.static_import {
            return None;
        }
        let declarations = self.imported_declarations(group)?;
        let mut set = CandidateSet::default();
        for (owner, methods) in &declarations {
            if !type_arguments.is_empty()
                && !methods
                    .iter()
                    .any(|m| m.type_parameters.len() == type_arguments.len())
            {
                continue;
            }
            let part =
                self.candidates_for_type_arguments(methods, type_arguments, inference, owner, span);
            set.interface_owners
                .extend(part.candidates.iter().map(|_| owner.clone()));
            set.candidates.extend(part.candidates);
            set.origins.extend(part.origins);
            set.uninferable.extend(part.uninferable);
        }
        if set.candidates.is_empty()
            && !type_arguments.is_empty()
            && !type_arguments.iter().any(TypeSymbol::is_error)
        {
            let (owner, methods) = declarations
                .iter()
                .find(|(_, methods)| methods.iter().any(|m| !m.type_parameters.is_empty()))
                .unwrap_or(&declarations[0]);
            self.report_method_arity(owner, methods, span);
        }
        self.exclude_invalid_parameter_types(&mut set);
        self.retain_constraint_candidates(&mut set, applicable);
        Some(set)
    }

    /// Report the method name before member lookup discards a typeless receiver.
    pub(super) fn check_imported_qualifier(&mut self, receiver: &BoundExpr, mut span: Span) {
        let Some(declarations) = self.imported_declarations(receiver) else {
            return;
        };
        let (owner, methods) = &declarations[0];
        let method = self.conditional_method_display(owner, &methods[0]);
        if let Ok(index) = self
            .identifier_spans
            .binary_search_by_key(&span.start, |s| s.start)
        {
            span.end = self.identifier_spans[index].end;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::ImportedMethodAsReceiver(method),
            span,
        ));
    }
}
