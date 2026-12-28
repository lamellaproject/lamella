//! Resolve the static call for one collection element (ECMA-334 6th ed
//! 11.7.15.4, Collection initializers, and 11.7.8.3, Extension method
//! invocations).

use super::*;
use lamella_syntax::ast::CollectionElement;

impl Binder {
    // The feature table gives ExtensionCollectionAdd the version of the
    // initializer syntax (C# 3.0 spec 7.5.10.3, Collection initializers).
    // The collection must supply its own Add until C# 6 permits extension
    // lookup (ECMA-334 6th ed 11.7.15.4, Collection initializers).
    pub(in crate::bound) fn extension_add_allowed(&self) -> bool {
        self.language_version >= LanguageVersion::CSharp6
    }

    // An ambiguous call already has applicable methods.
    pub(in crate::bound) fn try_extension_add(
        &mut self,
        collection: &BoundExpr,
        at: Span,
        element: &CollectionElement,
        arguments: &[BoundExpr],
        trials: &arguments::CallTrials<'_>,
        mark: usize,
    ) -> Option<BoundCollectionElement> {
        if !self.extension_add_allowed()
            || self.static_add_ends_the_search(mark)
            || self.diagnostics[mark..]
                .iter()
                .any(|d| matches!(d.kind, DiagnosticKind::AmbiguousCall { .. }))
        {
            return None;
        }
        let span = element.span;
        self.with_extension_call(
            collection,
            "Add",
            &element.arguments,
            arguments,
            trials,
            at,
            |binder, tiers, inference, names| {
                let choice = tiers
                    .iter()
                    .map(|tier| binder.probe_extension_tier(tier, &[], inference, names, span))
                    .find(|(set, _)| !set.candidates.is_empty());
                let failed = || BoundCollectionElement {
                    arguments: arguments.to_vec(),
                    add: None,
                };
                let Some((mut set, mut owners)) = choice else {
                    if binder.diagnostic_count() == mark
                        && binder.report_extension_failure(
                            tiers,
                            "Add",
                            &[],
                            inference,
                            names,
                            span,
                        )
                    {
                        binder.explain_extension_add(tiers, element, mark);
                        return Some(failed());
                    }
                    return None;
                };
                binder.truncate_diagnostics(mark);
                let mut values = inference.arguments.to_vec();
                let Some((index, method)) = trials.resolve_extension(
                    binder,
                    "Add",
                    &set.candidates,
                    &mut values,
                    names,
                    &[],
                    span,
                ) else {
                    return Some(failed());
                };
                let owner = owners.swap_remove(index);
                let chosen = CandidateSet {
                    candidates: alloc::vec![set.candidates.swap_remove(index)],
                    origins: alloc::vec![set.origins.swap_remove(index)],
                    ..CandidateSet::default()
                };
                let open = binder.instantiation_of(&method, &chosen, &owner, span, span);
                let method = binder.caller_add_defaults(method, names, &values, span);
                let (mut add, omitted, params) =
                    binder.collection_add_reference(method, owner, open, values.len());
                add.is_static = true;
                binder.check_obsolete_add(&add, span);
                for (index, (syntax, value)) in
                    element.arguments.iter().zip(&values[1..]).enumerate()
                {
                    if typeless_kind(&value.ty).is_some() {
                        binder.report_target_typed_conditionals(value, syntax);
                    }
                    if let Some(target) = add.parameters.get(index + 1) {
                        binder.report_ignored_names(syntax, target);
                    }
                }
                for (parameter, literal) in omitted {
                    values.push(binder.default_argument(&parameter, &literal));
                }
                // Only the type of the first argument is known during
                // lookup. Supply its storage when building the call.
                let arguments = if params {
                    binder
                        .bind_params_arguments(&add, values)
                        .into_iter()
                        .skip(1)
                        .collect()
                } else {
                    values
                        .into_iter()
                        .zip(&add.parameters)
                        .skip(1)
                        .map(|(value, target)| binder.convert(value, target))
                        .collect()
                };
                Some(BoundCollectionElement {
                    arguments,
                    add: Some(add),
                })
            },
        )?
    }

    // For a failed conversion, name the overload at the element and
    // point to the argument that failed. The first argument of the
    // static call is the collection (ECMA-334 6th ed 11.7.8.3,
    // Extension method invocations).
    fn explain_extension_add(
        &mut self,
        tiers: &[ExtensionTier],
        element: &CollectionElement,
        mark: usize,
    ) {
        let [error] = &self.diagnostics[mark..] else {
            return;
        };
        let name = match &error.kind {
            DiagnosticKind::ExtensionReceiverMismatch { method, .. } => method.clone(),
            DiagnosticKind::ArgumentConversion { .. }
            | DiagnosticKind::ArgumentModeRequired { .. } => {
                let count = element.arguments.len() + 1;
                let Some((owner, method)) = tiers.iter().flatten().find_map(|(ty, methods)| {
                    methods
                        .iter()
                        .find(|m| m.accepts_argument_count(count))
                        .map(|m| (ty, m))
                }) else {
                    return;
                };
                let name = qualified_method_with_modes(owner, "Add", method);
                if matches!(error.kind, DiagnosticKind::ArgumentModeRequired { .. }) {
                    self.diagnostics[mark] =
                        Diagnostic::new(DiagnosticKind::ByRefCollectionAdd(name), element.span);
                    return;
                }
                if let DiagnosticKind::ArgumentConversion { index, .. } = error.kind
                    && let Some(value) = element.arguments.get((index as usize).saturating_sub(2))
                {
                    self.diagnostics[mark].span = without_parentheses(value).span;
                }
                name
            }
            _ => return,
        };
        self.diagnostics.insert(
            mark,
            Diagnostic::new(
                DiagnosticKind::InvalidCollectionArguments(name),
                element.span,
            ),
        );
    }
}
