//! Binds Conditional attributes and checks the methods selected by interface mapping.

use super::{AttributeClass, Binder, named_symbol_from_dotted};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::symbols::{MethodSymbol, ParameterMode, TypeInfo, TypeKind};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;
use core::ops::Range;
use lamella_syntax::ast::{Attribute, AttributeArgument, ExprKind, Literal, Member, TypeDecl};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

#[derive(Debug)]
pub(super) struct SourceMethod {
    index: usize,
    name: Span,
    conditional: bool,
    errors: Vec<Diagnostic>,
}

/// The symbol a Conditional attribute names: its first positional argument, a string literal.
fn conditional_symbol(attribute: &Attribute) -> Option<Box<str>> {
    let Some(AttributeArgument::Positional(expr)) = attribute.arguments.first() else {
        return None;
    };
    let ExprKind::Literal(Literal::String(units)) = &expr.kind else {
        return None;
    };
    String::from_utf16(units).ok().map(String::into_boxed_str)
}

/// Applies ECMA-334 2nd ed 24.4.2, ECMA-334 4th ed 24.4.2.1,
/// C# 3.0 spec, 17.4.2.1, C# 4.0 spec, 17.4.2.1, ECMA-334 5th ed 22.5.3.2,
/// ECMA-334 6th ed 21.5.3.2, and ECMA-334 7th ed 22.5.3.2.
pub(crate) fn validate_conditional_methods(binder: &mut Binder, declaration: &TypeDecl) {
    // ECMA-334 5th ed 22.5.3.2 adds the out restriction (6th ed 21.5.3.2, 7th ed 22.5.3.2);
    // 2nd ed 24.4.2, 4th ed 24.4.2.1 and C# 3.0 spec and C# 4.0 spec 17.4.2.1 list a
    // conditional method's restrictions without it. The version is the compiled one only here:
    // the methods are recorded while signatures are qualified, before the options apply.
    let out_restricted = binder.language_version() >= LanguageVersion::CSharp5;
    if let Some(methods) = binder
        .conditional_methods
        .get(&(binder.source_unit, declaration.span.start))
    {
        for method in methods {
            binder
                .diagnostics
                .extend(method.errors.iter().cloned().filter(|error| {
                    out_restricted
                        || !matches!(error.kind, DiagnosticKind::ConditionalOutParameter(_))
                }));
        }
    }
}

impl Binder {
    pub(crate) fn record_conditional_methods(
        &mut self,
        namespace: &str,
        name: &str,
        declaration: &TypeDecl,
        methods: Range<usize>,
    ) {
        let Some(info) = self.model.get(namespace, name) else {
            return;
        };
        let ordinary =
            methods.filter(|&i| !info.methods[i].is_accessor && !info.methods[i].is_operator);
        let syntax = declaration.members.iter().filter_map(|m| match m {
            Member::Method {
                name,
                name_span,
                attributes,
                ..
            } => Some((name, *name_span, attributes)),
            _ => None,
        });
        // Each part contributes its methods in declaration order, including synthesized members.
        // Only ordinary method declarations participate in this pairing.
        let candidates: Vec<_> = syntax
            .zip(ordinary)
            .filter_map(|((member_name, span, attributes), index)| {
                let method = &info.methods[index];
                (!attributes.is_empty() || method.is_override)
                    .then(|| (index, member_name, span, attributes, method.clone()))
            })
            .collect();
        let mut sites = Vec::new();
        let mut symbols_by_method = Vec::new();
        for (index, member_name, name_span, attributes, method) in candidates {
            let applied: Vec<_> = attributes
                .iter()
                .filter(|s| s.target.as_deref().is_none_or(|t| t == "method"))
                .flat_map(|s| &s.attributes)
                .filter(|a| self.is_conditional_attribute(a))
                .collect();
            let spans: Vec<_> = applied.iter().map(|a| a.span).collect();
            // A call is omitted for the symbols of the Conditional attribute these checks resolve,
            // so a program's own `ConditionalAttribute`, an alias and a `method:` section answer
            // alike in both. A pairing whose names differ leaves the method's symbols as declared.
            let symbols: Vec<Box<str>> = applied
                .iter()
                .filter_map(|a| conditional_symbol(a))
                .collect();
            if method.explicit_interface.is_none()
                && method.name == *member_name
                && method.conditional != symbols
            {
                symbols_by_method.push((index, symbols));
            }
            if spans.is_empty() && !method.is_override {
                continue;
            }
            let mut errors = Vec::new();
            if !spans.is_empty() {
                let display =
                    || self.conditional_method_display(&self.current_type_as_value(), &method);
                let kind = if declaration.kind == lamella_syntax::ast::TypeKind::Interface {
                    Some(DiagnosticKind::ConditionalInterfaceMember)
                } else if method.explicit_interface.is_some() {
                    Some(DiagnosticKind::ConditionalOnExplicitImplementation(
                        display(),
                    ))
                } else if method.is_override {
                    Some(DiagnosticKind::ConditionalOverride(display()))
                } else if !method.return_type.is_void() {
                    Some(DiagnosticKind::ConditionalMethodMustReturnVoid { method: display() })
                } else if method
                    .signature_parameter_modes()
                    .any(|m| m == ParameterMode::Out)
                {
                    Some(DiagnosticKind::ConditionalOutParameter(display()))
                } else {
                    None
                };
                if let Some(kind) = kind {
                    errors.extend(
                        spans
                            .iter()
                            .map(|span| Diagnostic::new(kind.clone(), *span)),
                    );
                }
            }
            sites.push(SourceMethod {
                index,
                name: name_span,
                conditional: !spans.is_empty(),
                errors,
            });
        }
        if !sites.is_empty() {
            self.conditional_methods
                .insert((self.source_unit, declaration.span.start), sites);
        }
        if !symbols_by_method.is_empty()
            && let Some(info) = self.model_mut().info_mut(namespace, name)
        {
            for (index, symbols) in symbols_by_method {
                info.methods[index].conditional = symbols;
            }
        }
    }

    fn is_conditional_attribute(&mut self, attribute: &Attribute) -> bool {
        const NAME: &str = "System.Diagnostics.ConditionalAttribute";
        match self.resolve_attribute_class(&attribute.name) {
            AttributeClass::Resolved(ty) => ty == named_symbol_from_dotted(NAME),
            AttributeClass::NotFound {
                not_an_attribute: None,
            } => {
                // A diagnostics-only bind can lack the framework reference assembly.
                matches!(attribute.name.parts.as_slice(), [system, diagnostics, name]
                    if &**system == "System" && &**diagnostics == "Diagnostics" &&
                    (&**name == "ConditionalAttribute" || (&**name == "Conditional" && !attribute.name.last_verbatim)))
            }
            _ => false,
        }
    }

    fn conditional_site(
        &self,
        info: &TypeInfo,
        index: usize,
    ) -> Option<((usize, u32), &SourceMethod)> {
        let key = (info.namespace.to_string(), info.name.to_string());
        let (origin, _) = self
            .model
            .source_parts
            .get(&key)?
            .iter()
            .find(|(_, part)| part.members.methods.contains(&index))?;
        let site = self
            .conditional_methods
            .get(origin)?
            .iter()
            .find(|m| m.index == index)?;
        Some((*origin, site))
    }

    fn declares_conditional_method(&self, info: &TypeInfo, index: usize) -> bool {
        if info.is_external {
            !info.methods[index].conditional.is_empty()
        } else {
            self.conditional_site(info, index)
                .is_some_and(|(_, site)| site.conditional)
        }
    }

    pub(super) fn is_conditional_provider(
        &self,
        owner: &TypeSymbol,
        info: &TypeInfo,
        index: usize,
    ) -> bool {
        if self.declares_conditional_method(info, index) {
            return true;
        }
        if !info.methods[index].is_override {
            return false;
        }
        // The overridden base method is located from the class that declares the override
        // (ECMA-334 4th ed 17.5.4, C# 3.0 spec and C# 4.0 spec 10.6.4, ECMA-334 5th ed 15.6.5,
        // 6th ed 14.6.5 and 7th ed 15.6.5), so the search runs on the generic definition's own
        // instantiation: two base methods that read alike once the owner is constructed are two
        // slots there, and only the one the override names gives its conditionality.
        let definition = super::definition_of(owner);
        let open = self
            .model
            .get_by_symbol(&definition)
            .map(|declared| super::member_declaring_type(&definition, &declared));
        let open_info = open
            .as_ref()
            .and_then(|open| self.model.get_by_symbol(open));
        let (owner, method) = match (&open, &open_info) {
            (Some(open), Some(open_info)) if index < open_info.methods.len() => {
                (open, &open_info.methods[index])
            }
            _ => (owner, &info.methods[index]),
        };
        for (_, base) in self.model.base_class_chain(owner).resolved().skip(1) {
            let Some((i, slot)) = base.methods.iter().enumerate().find(|(_, m)| {
                m.name == method.name
                    && !m.is_static
                    && (m.is_virtual || m.is_abstract || m.is_override)
                    && m.same_signature_parameters(method)
                    && m.signature_parameter_modes()
                        .eq(method.signature_parameter_modes())
            }) else {
                continue;
            };
            if !slot.is_override {
                return self.declares_conditional_method(&base, i);
            }
        }
        false
    }

    pub(super) fn report_conditional_implementation(
        &mut self,
        ty: &TypeSymbol,
        declaration: &TypeDecl,
        interface: &TypeSymbol,
        member: &MethodSymbol,
        owner: &TypeSymbol,
        index: usize,
    ) {
        let Some(info) = self.model.get_by_symbol(owner) else {
            return;
        };
        let method = self.conditional_method_display(owner, &info.methods[index]);
        let span = if owner == ty {
            let Some((origin, site)) = self.conditional_site(&info, index) else {
                return;
            };
            if origin != (self.source_unit, declaration.span.start) {
                return;
            }
            site.name
        } else {
            let Some(base) = declaration.bases.iter().find(|base| {
                let written = self.quietly(|b| b.resolve_type_ref(base));
                &written == interface
                    || (self
                        .model
                        .get_by_symbol(&written)
                        .is_some_and(|i| i.kind == TypeKind::Interface)
                        && self.transitive_interfaces(&written).contains(interface))
            }) else {
                return;
            };
            base.span
        };
        self.report(Diagnostic::new(
            DiagnosticKind::ConditionalInterfaceImplementation {
                method,
                contract: self.conditional_method_display(interface, member),
                owner: self.short_type_display(ty),
            },
            span,
        ));
    }

    fn conditional_method_display(&self, owner: &TypeSymbol, method: &MethodSymbol) -> Box<str> {
        let mut text = String::from(&*self.short_type_display(owner));
        let _ = write!(text, ".{}", method.name);
        if !method.type_parameters.is_empty() {
            text.push('<');
            for (i, parameter) in method.type_parameters.iter().enumerate() {
                if i != 0 {
                    text.push_str(", ");
                }
                text.push_str(&parameter.name);
            }
            text.push('>');
        }
        text.push('(');
        for (i, (ty, mode)) in method
            .parameters
            .iter()
            .zip(method.signature_parameter_modes())
            .enumerate()
        {
            if i != 0 {
                text.push_str(", ");
            }
            text.push_str(match mode {
                ParameterMode::Out => "out ",
                ParameterMode::Ref => "ref ",
                ParameterMode::In => "in ",
                ParameterMode::Value if method.is_params && i + 1 == method.parameters.len() => {
                    "params "
                }
                ParameterMode::Value => "",
            });
            let ty = match ty {
                TypeSymbol::ByRef(inner) => inner,
                _ => ty,
            };
            text.push_str(&self.short_type_display(ty));
        }
        text.push(')');
        text.into()
    }
}
