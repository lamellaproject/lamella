//! Resolve caller attributes on parameters and check whether each parameter
//! can receive the requested value (ECMA-334 5th ed 22.5.5, Caller-info
//! attributes, and C# 10 proposal, CallerArgumentExpression).

mod constructors;
mod disposal;
mod elements;
mod imports;
mod indexers;
mod members;
mod substitution;

use super::{
    AttributeValue, Binder, Diagnostic, DiagnosticKind, LanguageVersion, Literal, Model,
    Parameter, Span, SpecialType, TypeSymbol, bind_type, constant_converts_to,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use core::fmt;
pub(crate) use imports::ImportedCallers;
use lamella_syntax::ast::{CompilationUnit, Member, NamespaceMember};
use lamella_syntax::caller_source::CallerSource;
pub(crate) use substitution::CallerKind;

/// The parameter check also runs on delegates. Keep the few declarations
/// that cannot use optional arguments here so the check needs only the list
/// of parameters and the current file (ECMA-334 5th ed 15.6.2.1, General).
#[derive(Debug, Clone, Default)]
pub(crate) struct CallerUnit {
    ignored_parameters: BTreeSet<u32>,
    source: Option<CallerSource>,
    members: BTreeMap<u32, (u32, Box<str>)>,
}

pub(crate) fn index_caller_units(model: &mut Model, units: &[CompilationUnit]) {
    model.caller_units = units
        .iter()
        .map(|unit| {
            let mut context = CallerUnit {
                source: unit.caller_source.clone(),
                ..CallerUnit::default()
            };
            if model.language_version >= LanguageVersion::CSharp5 {
                for declaration in &unit.members {
                    context.index_declaration(declaration);
                }
            }
            context
        })
        .collect();
}

impl CallerUnit {
    fn index_declaration(&mut self, declaration: &NamespaceMember) {
        match declaration {
            NamespaceMember::Namespace(ns) => {
                for child in &ns.members {
                    self.index_declaration(child);
                }
            }
            NamespaceMember::Type(ty) => {
                for member in &ty.members {
                    self.index_member(member);
                    match member {
                        Member::Method {
                            explicit_interface: Some(_),
                            parameters,
                            ..
                        }
                        | Member::Indexer {
                            explicit_interface: Some(_),
                            parameters,
                            ..
                        }
                        | Member::Operator { parameters, .. }
                        | Member::ConversionOperator { parameters, .. } => {
                            self.ignored_parameters.extend(
                                parameters
                                    .iter()
                                    .filter(|p| !p.attributes.is_empty())
                                    .map(|p| p.span.start),
                            );
                        }
                        Member::NestedType(child) => self.index_declaration(child),
                        _ => {}
                    }
                }
            }
            NamespaceMember::Enum(_) | NamespaceMember::Delegate(_) => {}
        }
    }
}

/// The declaration order here is the priority order, independent of the
/// order of the attributes in source (ECMA-334 5th ed 22.5.5.1, General,
/// and C# 10 proposal, CallerArgumentExpression).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Kind {
    Line,
    File,
    Member,
    Expression,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Line => "CallerLineNumberAttribute",
            Self::File => "CallerFilePathAttribute",
            Self::Member => "CallerMemberNameAttribute",
            Self::Expression => "CallerArgumentExpressionAttribute",
        }
    }

    fn source(self) -> SpecialType {
        if self == Self::Line {
            SpecialType::Int32
        } else {
            SpecialType::String
        }
    }

    // Test the full range of possible line numbers. A constant conversion
    // to uint is sufficient, but a user conversion cannot qualify (ECMA-334
    // 5th ed 22.5.5.2, The CallerLineNumber attribute, 11.2.10, Implicit
    // constant expression conversions, and 11.4.2, Standard implicit conversions).
    fn converts(self, binder: &Binder, target: &TypeSymbol) -> bool {
        let source = TypeSymbol::Special(self.source());
        binder.standard_implicit_conversion(&source, target)
            || (self == Self::Line
                && constant_converts_to(&source, Some(i64::from(i32::MAX)), target))
    }
}

struct Marker {
    kind: Kind,
    span: Span,
    argument: Option<String>,
}

impl Binder {
    // Resolve the name in the declaration's scope. An alias can name the
    // caller attribute and a class in another namespace can have the same
    // name (ECMA-334 2nd ed 24.2, Attribute specification).
    fn caller_markers(&mut self, enclosing: &TypeSymbol, parameter: &Parameter) -> Vec<Marker> {
        let mut markers = Vec::new();
        for section in &parameter.attributes {
            if !matches!(section.target.as_deref(), None | Some("param")) {
                continue;
            }
            for attribute in &section.attributes {
                let Some(bound) = self.bind_attribute(Some(enclosing), attribute) else {
                    continue;
                };
                let TypeSymbol::Named(parts) = &bound.class else {
                    continue;
                };
                let [system, runtime, services, name] = parts.as_ref() else {
                    continue;
                };
                if &**system != "System"
                    || &**runtime != "Runtime"
                    || &**services != "CompilerServices"
                    || self.namespace_part_count(&bound.class) != 3
                {
                    continue;
                }
                let (kind, argument) = match (&**name, bound.fixed.as_slice()) {
                    ("CallerLineNumberAttribute", []) => (Kind::Line, None),
                    ("CallerFilePathAttribute", []) => (Kind::File, None),
                    ("CallerMemberNameAttribute", []) => (Kind::Member, None),
                    ("CallerArgumentExpressionAttribute", [AttributeValue::Constant(value)])
                        if self.language_version() >= LanguageVersion::CSharp8 =>
                    {
                        let argument = match value {
                            Literal::String(units) => String::from_utf16(units).ok(),
                            Literal::Null => None,
                            _ => continue,
                        };
                        (Kind::Expression, argument)
                    }
                    _ => continue,
                };
                markers.push(Marker {
                    kind,
                    span: attribute.span,
                    argument,
                });
            }
        }
        markers
    }

    pub(crate) fn check_caller_parameters(
        &mut self,
        enclosing: &TypeSymbol,
        parameters: &[Parameter],
    ) {
        if self.language_version() < LanguageVersion::CSharp5 {
            return;
        }
        let parameters = self.model.partial_methods.caller_parameters(self.source_unit, parameters);
        for parameter in parameters.iter().filter(|p| !p.attributes.is_empty()) {
            let markers = self.caller_markers(enclosing, parameter);
            let Some(first) = markers.iter().min_by_key(|m| m.kind) else {
                continue;
            };
            let target = self.canonicalize(&bind_type(&parameter.ty));
            if target.is_error() {
                continue;
            }
            let unused = self
                .model
                .caller_units
                .get(self.source_unit)
                .is_some_and(|unit| unit.ignored_parameters.contains(&parameter.span.start));
            let mut seen = BTreeSet::new();
            for marker in &markers {
                let kind = marker.kind;
                if !seen.insert(kind) {
                    continue;
                }
                let converts = kind.converts(self, &target);
                let warning = if self.model.partial_methods.ignores_caller(self.source_unit, parameter) || (unused && self.language_version() >= LanguageVersion::CSharp8) {
                    Some(Reason::Unused)
                } else if !converts || parameter.default_value.is_none() {
                    let destination = (!converts).then(|| self.short_type_display(&target));
                    let error = InvalidCallerParameter { kind, destination };
                    self.report(Diagnostic::new(
                        DiagnosticKind::InvalidCallerParameter(error),
                        marker.span,
                    ));
                    continue;
                } else if unused {
                    Some(Reason::Unused)
                } else if kind != first.kind {
                    Some(Reason::Overridden(first.kind))
                } else if kind == Kind::Expression {
                    match marker.argument.as_deref() {
                        Some(name) if name == &*parameter.name => Some(Reason::SelfReference),
                        Some(name) if parameters.iter().any(|p| &*p.name == name) => None,
                        _ => Some(Reason::UnknownName),
                    }
                } else {
                    None
                };
                if let Some(reason) = warning {
                    let warning = IneffectiveCallerAttribute {
                        kind,
                        name: parameter.name.clone(),
                        reason,
                    };
                    self.report(Diagnostic::new(
                        DiagnosticKind::IneffectiveCallerAttribute(warning),
                        marker.span,
                    ));
                }
            }
        }
    }
}

/// An incompatible parameter type or a missing default argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCallerParameter {
    kind: Kind,
    destination: Option<Box<str>>,
}

impl InvalidCallerParameter {
    pub(crate) fn code(&self) -> u16 {
        match (self.kind, self.destination.is_some()) {
            (Kind::Line, true) => 4017,
            (Kind::File, true) => 4018,
            (Kind::Member, true) => 4019,
            (Kind::Expression, true) => 8959,
            (Kind::Line, false) => 4020,
            (Kind::File, false) => 4021,
            (Kind::Member, false) => 4022,
            (Kind::Expression, false) => 8964,
        }
    }
}

impl fmt::Display for InvalidCallerParameter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.kind.name();
        if let Some(target) = &self.destination {
            let source = TypeSymbol::Special(self.kind.source());
            write!(
                f,
                "{name} cannot be applied because there are no standard conversions from type '{source}' to type '{target}'"
            )
        } else {
            write!(
                f,
                "The {name} may only be applied to parameters with default values"
            )
        }
    }
}

/// A caller attribute that cannot supply a value at any call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IneffectiveCallerAttribute {
    kind: Kind,
    name: Box<str>,
    reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Unused,
    Overridden(Kind),
    UnknownName,
    SelfReference,
}

impl IneffectiveCallerAttribute {
    pub(crate) fn code(&self) -> u16 {
        use Kind::*;
        match (self.kind, self.reason) {
            (Line, Reason::Unused) => 4024,
            (File, Reason::Unused) => 4025,
            (Member, Reason::Unused) => 4026,
            (Expression, Reason::Unused) => 8966,
            (Member, Reason::Overridden(File)) => 7080,
            (Member, Reason::Overridden(Line)) => 7081,
            (File, Reason::Overridden(Line)) => 7082,
            (Expression, Reason::Overridden(Line)) => 8960,
            (Expression, Reason::Overridden(File)) => 8961,
            (Expression, Reason::Overridden(Member)) => 8962,
            (Expression, Reason::UnknownName) => 8963,
            (Expression, Reason::SelfReference) => 8965,
            _ => unreachable!("the warning must describe a possible caller attribute conflict"),
        }
    }
}

impl fmt::Display for IneffectiveCallerAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The {} applied to parameter '{}' will have no effect",
            self.kind.name(),
            self.name
        )?;
        match self.reason {
            Reason::Unused => f.write_str(" because it applies to a member that is used in contexts that do not allow optional arguments"),
            Reason::Overridden(by) => write!(f, ". It is overridden by the {}.", by.name()),
            Reason::UnknownName => f.write_str(". It is applied with an invalid parameter name."),
            Reason::SelfReference => f.write_str(" because it's self-referential."),
        }
    }
}
