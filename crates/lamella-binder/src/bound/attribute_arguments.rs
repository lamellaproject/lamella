//! Match an attribute's constructor arguments in source order and keep the
//! parameter names available to both validation and metadata emission.

use super::{
    Accessibility, ArgumentConstant, Binder, BoundExpr, Diagnostic, DiagnosticKind, Expr, Judged,
    LanguageVersion, MethodSymbol, OverloadResult, Span, TypeSymbol, Vec, arg_applicable,
    map_arguments, qualified_method_with_modes, resolve_overload, simple_type_name,
    unfilled_parameter,
};
use lamella_syntax::ast::{Attribute, AttributeArgument};

pub(crate) struct AttributeActuals<'a> {
    pub(crate) values: Vec<&'a Expr>,
    /// This list stays empty until a parameter name appears. Each entry then
    /// describes the value at the same source position.
    pub(crate) names: Vec<Option<(&'a str, Span)>>,
}

impl<'a> AttributeActuals<'a> {
    pub(crate) fn new(attribute: &'a Attribute) -> Self {
        let mut values = Vec::new();
        let mut names = Vec::new();
        for argument in &attribute.arguments {
            match argument {
                AttributeArgument::Named { .. } => {}
                AttributeArgument::ConstructorNamed { name, value } => {
                    names.resize(values.len(), None);
                    names.push(Some((name.text.as_ref(), name.span)));
                    values.push(value);
                }
                AttributeArgument::Positional(value) => values.push(value),
            }
        }
        if !names.is_empty() {
            names.resize(values.len(), None);
        }
        Self { values, names }
    }
}

/// Keep the overloads that account for the longest prefix of argument names.
/// If several do, the diagnostic must not name a missing parameter that only
/// one of them requires.
fn closest_attribute_constructor<'a>(
    methods: &'a [MethodSymbol],
    names: &[Option<(&str, Span)>],
) -> Option<(&'a MethodSymbol, bool)> {
    let mut remaining: Vec<_> = methods.iter().collect();
    let last_unnamed = names.iter().rposition(Option::is_none);
    for (index, entry) in names.iter().enumerate() {
        let Some((name, _)) = entry else { continue };
        let matches = |method: &&MethodSymbol| {
            if last_unnamed.is_some_and(|last| index < last) {
                method.parameter_name(index) == Some(*name)
            } else {
                (0..method.parameters.len()).any(|i| method.parameter_name(i) == Some(*name))
            }
        };
        if !remaining.iter().any(matches) {
            break;
        }
        remaining.retain(matches);
    }
    Some((*remaining.first()?, remaining.len() == 1))
}

/// Before the last unnamed argument, each name must be in position and
/// designate a fixed parameter (ECMA-334 7th ed 12.6.2.2, Corresponding parameters).
fn attribute_order_fits(method: &MethodSymbol, names: &[Option<(&str, Span)>]) -> bool {
    let Some(last) = names.iter().rposition(Option::is_none) else {
        return true;
    };
    names[..last].iter().enumerate().all(|(i, name)| {
        name.is_none_or(|(name, _)| {
            method.parameter_name(i) == Some(name)
                && !(method.is_params && i + 1 == method.parameters.len())
        })
    })
}

impl Binder {
    /// Match names against each constructor before comparing conversions (C# 4.0
    /// spec, 17.3.1, Compilation of an attribute, and 7.5.1.1, Corresponding
    /// parameters). Different overloads can name the same parameter position
    /// differently. From C# 7.2, a named argument before a positional one must name
    /// the fixed parameter at that position (ECMA-334 7th ed 22.4.2, Compilation of
    /// an attribute, and 12.6.2.2, Corresponding parameters).
    pub(crate) fn select_attribute_constructor(
        &mut self,
        target: &TypeSymbol,
        accessible: &[MethodSymbol],
        all: &[MethodSymbol],
        types: &[TypeSymbol],
        constants: &[ArgumentConstant],
        names: &[Option<(&str, Span)>],
        arguments: &[BoundExpr],
        span: Span,
        values: &[&Expr],
    ) -> Option<MethodSymbol> {
        if names.is_empty() {
            return self.check_constructor(
                target, accessible, all, types, constants, names, arguments, span,
            );
        }
        if types.iter().any(TypeSymbol::is_error) {
            return None;
        }
        let resolve = |methods: &[MethodSymbol]| {
            let filtered;
            let candidates = if methods.iter().all(|m| attribute_order_fits(m, names)) {
                methods
            } else {
                filtered = methods
                    .iter()
                    .filter(|m| attribute_order_fits(m, names))
                    .cloned()
                    .collect::<Vec<_>>();
                &filtered
            };
            resolve_overload(
                self,
                candidates,
                types,
                constants,
                names,
                self.language_version,
            )
        };
        let failure = match resolve(accessible) {
            OverloadResult::Resolved(method) => {
                if self.language_version < LanguageVersion::CSharp8
                    && method.accessibility != Accessibility::Public
                {
                    self.report_attribute_access(target, &method, span);
                    return None;
                }
                self.check_call_conversions(&method, types, constants, names, arguments, span);
                return Some(method);
            }
            failure => failure,
        };
        if accessible.len() != all.len()
            && let OverloadResult::Resolved(method) = resolve(all)
        {
            self.report_attribute_access(target, &method, span);
            return None;
        }

        // A failed conversion identifies a parameter. Recover every failing
        // argument in source order, skipping the parameters with no expression.
        if matches!(
            failure,
            OverloadResult::BadArgument { .. } | OverloadResult::WrongArgumentCount
        ) && let Some((method, map)) = accessible
            .iter()
            .filter(|m| attribute_order_fits(m, names))
            .find_map(|m| map_arguments(m, names).map(|map| (m, map)))
        {
            let targets = Judged::mapped(method, &map, names.len(), !method.is_params).types;
            let mut reported = false;
            for (index, to) in targets.into_iter().enumerate() {
                let from = &types[index];
                if !arg_applicable(self, from, constants[index], &to, self.language_version) {
                    self.report_constructor_failure(
                        target,
                        accessible,
                        types,
                        values[index].span,
                        OverloadResult::BadArgument {
                            index,
                            from: from.clone(),
                            to,
                        },
                    );
                    reported = true;
                }
            }
            if reported {
                return None;
            }
        }
        if matches!(failure, OverloadResult::WrongArgumentCount)
            && self.attribute_argument_name_error(target, accessible, names, span)
        {
            return None;
        }
        self.report_constructor_failure(target, accessible, types, span, failure);
        None
    }

    fn report_attribute_access(&mut self, target: &TypeSymbol, method: &MethodSymbol, span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::Inaccessible {
                member: qualified_method_with_modes(target, &simple_type_name(target), method),
            },
            span,
        ));
    }

    fn attribute_argument_name_error(
        &mut self,
        target: &TypeSymbol,
        methods: &[MethodSymbol],
        names: &[Option<(&str, Span)>],
        span: Span,
    ) -> bool {
        let Some((method, unique)) = closest_attribute_constructor(methods, names) else {
            return false;
        };
        let member = simple_type_name(target);
        if self.check_named_arguments(&member, method, names, names.len()) {
            return true;
        }
        for (index, name) in names.iter().enumerate() {
            let Some((name, site)) = name else { continue };
            if (0..index).any(|i| names[i].is_none() && method.parameter_name(i) == Some(*name)) {
                self.report(Diagnostic::new(
                    DiagnosticKind::NamedArgumentUsedPositionally {
                        name: (*name).into(),
                    },
                    *site,
                ));
                return true;
            }
        }
        if unique
            && let Some(index) = unfilled_parameter(method, names)
            && let Some(name) = method.parameter_name(index)
        {
            self.report(Diagnostic::new(
                DiagnosticKind::MissingArgumentForParameter {
                    parameter: name.into(),
                    method: qualified_method_with_modes(target, &member, method),
                },
                span,
            ));
            return true;
        }
        for (index, name) in names.iter().enumerate() {
            let Some((name, site)) = name else { continue };
            if names[..index]
                .iter()
                .flatten()
                .any(|(other, _)| other == name)
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateNamedArgument((*name).into()),
                    *site,
                ));
                return true;
            }
        }
        false
    }
}
