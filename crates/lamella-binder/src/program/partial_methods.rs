//! Pair the two declarations of a partial method after each source file
//! has resolved its names (C# 3.0 spec 10.2.7, Partial methods).

use super::*;
use crate::symbols::{MethodSymbol, ParameterMode};
use alloc::collections::{BTreeMap, BTreeSet};
use core::{fmt, ops::Range};

mod extended;

/// A declaration or use of a partial method that the language disallows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialMethodError {
    /// An abstract method cannot supply a partial method body.
    Abstract,
    /// The declaring type lacks the partial modifier.
    EnclosingType,
    /// An explicit interface member has the partial modifier.
    ExplicitInterface,
    /// Only one declaration has an extension receiver.
    Receiver,
    /// Both declarations omit the body.
    TwoDefinitions,
    /// Both declarations supply a body.
    TwoImplementations,
    /// Only one declaration has a parameter array.
    Params,
    /// There is no matching definition for this body.
    MissingDefinition(Box<str>),
    /// A type parameter has different constraints on the two parts.
    Constraints(Box<str>),
    /// A delegate needs a method with an implementation.
    Delegate,
    /// Only one declaration is static.
    Static,
    /// Only one declaration is unsafe.
    Unsafe,
    /// The tuple element names differ.
    TupleNames,
    /// Only one declaration has a readonly receiver.
    Readonly,
    /// A result requires explicit accessibility.
    Result,
    /// An output parameter requires explicit accessibility.
    Out,
    /// A method modifier requires explicit accessibility.
    Dispatch,
    /// The async modifiers differ.
    AsyncMismatch,
    /// An explicit accessibility modifier requires an implementation
    /// (C# 9 proposal, Extending Partial Methods).
    MissingImplementation(Box<str>),
    /// The accessibility modifiers differ.
    Accessibility,
    /// The virtual, override, sealed or new modifiers differ.
    DispatchMismatch,
    /// The declarations have different return types.
    ReturnType,
    /// The declarations disagree on returning by reference.
    RefReturn,
}

impl PartialMethodError {
    pub(crate) fn code(&self) -> u16 {
        match self {
            Self::Abstract => 750,
            Self::EnclosingType => 751,
            Self::ExplicitInterface => 754,
            Self::Receiver => 755,
            Self::TwoDefinitions => 756,
            Self::TwoImplementations => 757,
            Self::Params => 758,
            Self::MissingDefinition(_) => 759,
            Self::Constraints(_) => 761,
            Self::Delegate => 762,
            Self::Static => 763,
            Self::Unsafe => 764,
            Self::TupleNames => 8142,
            Self::Readonly => 8663,
            Self::Result => 8796,
            Self::Out => 8797,
            Self::Dispatch => 8798,
            Self::AsyncMismatch => 8826,
            Self::MissingImplementation(_) => 8795,
            Self::Accessibility => 8799,
            Self::DispatchMismatch => 8800,
            Self::ReturnType => 8817,
            Self::RefReturn => 8818,
        }
    }
}

impl fmt::Display for PartialMethodError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Abstract => "A partial method cannot have the abstract modifier",
            Self::EnclosingType => "A partial method must be declared within a partial type",
            Self::ExplicitInterface => {
                "A partial method cannot explicitly implement an interface method"
            }
            Self::Receiver => {
                "Both partial method declarations must be extension methods or neither may be an extension method"
            }
            Self::TwoDefinitions => "A partial method may have only one defining declaration",
            Self::TwoImplementations => {
                "A partial method may have only one implementing declaration"
            }
            Self::Params => "Both partial method declarations must agree on the params modifier",
            Self::MissingDefinition(name) => {
                return write!(
                    f,
                    "No defining declaration found for implementing declaration of partial method '{name}'"
                );
            }
            Self::Constraints(name) => {
                return write!(
                    f,
                    "Partial method declarations have inconsistent constraints for type parameter '{name}'"
                );
            }
            Self::Delegate => {
                "Cannot create a delegate from a partial method without an implementing declaration"
            }
            Self::Static => "Both partial method declarations must agree on the static modifier",
            Self::Unsafe => "Both partial method declarations must agree on the unsafe modifier",
            Self::TupleNames => {
                "Both partial method declarations must use the same tuple element names"
            }
            Self::Readonly => {
                "Both partial method declarations must agree on the readonly modifier"
            }
            Self::Result => {
                "A partial method with a non-void return type must have accessibility modifiers"
            }
            Self::Out => "A partial method with out parameters must have accessibility modifiers",
            Self::Dispatch => {
                "A partial method with virtual, override, sealed, new or extern modifiers must have accessibility modifiers"
            }
            Self::AsyncMismatch => {
                "Both partial method declarations must agree on the async modifier"
            }
            Self::MissingImplementation(name) => return write!(f, "Partial method '{name}' must have an implementation part because it has accessibility modifiers"),
            Self::Accessibility => "Both partial member declarations must have identical accessibility modifiers",
            Self::DispatchMismatch => "Both partial member declarations must have identical combinations of 'virtual', 'override', 'sealed', and 'new' modifiers",
            Self::ReturnType => "Both partial method declarations must have the same return type",
            Self::RefReturn => "Partial member declarations must have matching ref return values",
        };
        f.write_str(message)
    }
}

pub(crate) fn is_implementation(member: &Member) -> bool {
    matches!(member, Member::Method { modifiers, body, .. }
        if modifiers.contains(&Modifier::Partial) && (body.is_some() || modifiers.contains(&Modifier::Extern)))
}

pub(super) fn has_implicit_access(member: &Member) -> bool {
    matches!(member, Member::Method { modifiers, .. }
        if modifiers.contains(&Modifier::Partial) && written_accessibility(modifiers).is_none())
}

/// The defining declaration supplies the signature for overload resolution
/// (C# 3.0 spec 10.2.7, Partial methods).
pub fn is_definition(member: &Member) -> bool {
    matches!(member, Member::Method { modifiers, body: None, .. }
        if modifiers.contains(&Modifier::Partial) && !modifiers.contains(&Modifier::Extern))
}

type Owner = (String, String);
type Site = (usize, u32);

#[derive(Debug, Clone, Default)]
pub(crate) struct PartialMethods {
    pending: BTreeMap<Owner, Vec<Header>>,
    methods: BTreeMap<Owner, BTreeMap<usize, Method>>,
    definitions: BTreeMap<Site, (usize, Span)>,
    ignored_callers: BTreeSet<Site>,
    caller_names: BTreeMap<Site, Vec<Box<str>>>,
    errors: BTreeMap<Site, Vec<Diagnostic>>,
    duplicates: BTreeMap<Site, Vec<Applied>>,
}

/// Whether a partial method has an implementation, and whether that one is async.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PartialBody {
    pub present: bool,
    pub asynchronous: bool,
}

#[derive(Debug, Clone)]
struct Method {
    omitted: bool,
    asynchronous: bool,
}

#[derive(Debug, Clone)]
struct Header {
    part: Site,
    name: Span,
    slot: Option<usize>,
    signature: DeclaredSignature,
    modes: Vec<ParameterMode>,
    first_parameter: Option<Site>,
    parameter_names: Vec<Box<str>>,
    modifiers: Vec<Modifier>,
    receiver: bool,
    params: bool,
    bounds: Vec<TypeParameterConstraints>,
    attributes: Vec<Applied>,
    conditional: Vec<Box<str>>,
    result: Option<extended::ResultType>,
}

impl Header {
    fn matches(&self, other: &Self) -> bool {
        self.signature == other.signature && self.modes == other.modes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Method,
    Return,
    Parameter(usize),
    TypeParameter(usize),
}

#[derive(Debug, Clone)]
struct Applied {
    target: Target,
    class: TypeSymbol,
    spelling: Box<str>,
    span: Span,
}

fn applications(
    binder: &mut Binder,
    sections: &[AttributeSection],
    target: Target,
    out: &mut Vec<Applied>,
) {
    for section in sections {
        let target = match (section.target.as_deref(), target) {
            (None, any) => any,
            (Some("return"), Target::Method) => Target::Return,
            (Some("method"), Target::Method)
            | (Some("param"), Target::Parameter(_))
            | (Some("typevar"), Target::TypeParameter(_)) => target,
            _ => continue,
        };
        for attr in &section.attributes {
            if let crate::bound::AttributeClass::Resolved(class) =
                binder.lookup_attribute_class(&attr.name)
            {
                out.push(Applied {
                    target,
                    class,
                    spelling: attr.name.parts.last().cloned().unwrap_or_default(),
                    span: attr.span,
                });
            }
        }
    }
}

pub(super) fn collect(
    binder: &mut Binder,
    namespace: &str,
    name: &str,
    declaration: &TypeDecl,
    methods: Range<usize>,
) {
    if !declaration.members.iter().any(|member| matches!(member, Member::Method { modifiers, .. } if modifiers.contains(&Modifier::Partial))) {
        return;
    }
    let Some(info) = binder.model().get(namespace, name) else {
        return;
    };
    let indices: Vec<_> = methods
        .filter(|&i| !info.methods[i].is_accessor && !info.methods[i].is_operator)
        .collect();
    let mut slots = indices.into_iter();
    let part = (binder.source_unit, declaration.span.start);
    let mut headers = Vec::new();
    for member in &declaration.members {
        let Member::Method {
            modifiers,
            name,
            name_span,
            parameters,
            type_parameters,
            attributes,
            constraints,
            ..
        } = member
        else {
            continue;
        };
        let slot = if is_implementation(member) {
            None
        } else {
            slots.next()
        };
        if !modifiers.contains(&Modifier::Partial) {
            continue;
        }
        let signature =
            DeclaredSignature::bind(binder, name, type_parameters, constraints, parameters);
        let entered = binder.enter_type_parameters(type_parameters, constraints);
        let result = extended::result_type(binder, member);
        let bounds = type_parameters
            .iter()
            .map(|ty| {
                binder
                    .constraints_in_scope(&ty.name)
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        binder.exit_type_parameters(entered);
        let (applied, conditional) = binder.quietly(|binder| {
            let mut applied = Vec::new();
            applications(binder, attributes, Target::Method, &mut applied);
            for (i, p) in parameters.iter().enumerate() {
                applications(binder, &p.attributes, Target::Parameter(i), &mut applied);
            }
            for (i, p) in type_parameters.iter().enumerate() {
                applications(
                    binder,
                    &p.attributes,
                    Target::TypeParameter(i),
                    &mut applied,
                );
            }
            let conditional = attributes
                .iter()
                .filter(|s| s.target.as_deref().is_none_or(|name| name == "method"))
                .flat_map(|s| &s.attributes)
                .filter(|attr| binder.is_conditional_attribute(attr))
                .filter_map(crate::bound::conditional_methods::conditional_symbol)
                .collect();
            (applied, conditional)
        });
        let table = &mut binder.model_mut().partial_methods;
        if slot.is_none() {
            table.ignored_callers.extend(
                parameters
                    .iter()
                    .filter(|p| !p.attributes.is_empty())
                    .map(|p| (part.0, p.span.start)),
            );
        }
        headers.push(Header {
            part,
            name: *name_span,
            slot,
            signature,
            modes: parameter_modes(parameters),
            first_parameter: parameters.first().map(|p| (part.0, p.span.start)),
            parameter_names: parameters.iter().map(|p| p.name.clone()).collect(),
            modifiers: modifiers.clone(),
            receiver: parameters.first().is_some_and(|p| p.receiver.is_some()),
            params: parameters
                .last()
                .is_some_and(|p| p.modifier == Some(ParameterModifier::Params)),
            bounds,
            attributes: applied,
            conditional,
            result,
        });
    }
    binder
        .model_mut()
        .partial_methods
        .pending
        .entry((namespace.into(), name.into()))
        .or_default()
        .extend(headers);
}

pub(super) fn pair(binder: &mut Binder) {
    let mut table = core::mem::take(&mut binder.model_mut().partial_methods);
    for (owner, headers) in core::mem::take(&mut table.pending) {
        let mut unique: Vec<&Header> = Vec::new();
        for header in &headers {
            if unique
                .iter()
                .any(|h| h.slot.is_some() == header.slot.is_some() && h.matches(header))
            {
                let error = if header.slot.is_none() {
                    PartialMethodError::TwoImplementations
                } else {
                    PartialMethodError::TwoDefinitions
                };
                table.error(header, error);
            } else {
                unique.push(header);
            }
        }
        let mut methods = BTreeMap::new();
        for header in &unique {
            let Some(slot) = header.slot else {
                if !unique
                    .iter()
                    .any(|other| other.slot.is_some() && other.matches(header))
                {
                    table.error(
                        header,
                        PartialMethodError::MissingDefinition(header.signature.name.clone()),
                    );
                }
                continue;
            };
            let body = unique
                .iter()
                .find(|other| other.slot.is_none() && other.matches(header));
            extended::check_pair(&mut table, &owner.1, header, body.copied());
            methods.insert(
                slot,
                Method {
                    omitted: body.is_none(),
                    asynchronous: body.is_some_and(|h| h.modifiers.contains(&Modifier::Async)),
                },
            );
            if let Some(body) = body {
                table.compare(header, body, binder.language_version());
                table
                    .definitions
                    .insert((body.part.0, body.name.start), (header.part.0, header.name));
                if let Some(info) = binder.model_mut().info_mut(&owner.0, &owner.1) {
                    info.methods[slot]
                        .conditional
                        .extend(body.conditional.iter().cloned());
                }
            }
        }
        table.methods.insert(owner, methods);
    }
    binder.model_mut().partial_methods = table;
}

impl PartialMethods {
    fn error(&mut self, header: &Header, error: PartialMethodError) {
        self.errors
            .entry(header.part)
            .or_default()
            .push(Diagnostic::new(
                DiagnosticKind::PartialMethod(error),
                header.name,
            ));
    }

    fn compare(&mut self, definition: &Header, body: &Header, version: LanguageVersion) {
        use PartialMethodError as Error;
        if version >= LanguageVersion::CSharp8
            && definition.parameter_names != body.parameter_names
            && let Some(site) = definition.first_parameter
            && definition
                .attributes
                .iter()
                .any(|a| matches!(a.target, Target::Parameter(_)))
        {
            self.caller_names.insert(site, body.parameter_names.clone());
        }
        for (modifier, error) in [
            (Modifier::Static, Error::Static),
            (Modifier::Unsafe, Error::Unsafe),
            (Modifier::Readonly, Error::Readonly),
        ] {
            if definition.modifiers.contains(&modifier) != body.modifiers.contains(&modifier) {
                self.error(body, error);
            }
        }
        // ECMA-334 5th ed 15.6.9, Partial methods, requires matching modifiers.
        if (LanguageVersion::CSharp5..LanguageVersion::CSharp8).contains(&version)
            && body.modifiers.contains(&Modifier::Async)
            && !definition.modifiers.contains(&Modifier::Async)
        {
            self.error(body, Error::AsyncMismatch);
        }
        if definition.receiver != body.receiver {
            self.error(body, Error::Receiver);
        }
        if definition.params != body.params {
            self.error(body, Error::Params);
        }
        if !definition
            .signature
            .parameters
            .iter()
            .zip(&body.signature.parameters)
            .all(|(a, b)| a.has_element_names_of(b))
        {
            self.error(body, Error::TupleNames);
        }
        let args: Vec<_> = definition
            .signature
            .slots
            .iter()
            .map(TypeParameterSymbol::as_type)
            .collect();
        for ((a, b), parameter) in definition
            .bounds
            .iter()
            .zip(&body.bounds)
            .zip(&body.signature.slots)
        {
            if !crate::partial_parts::method_constraints_agree(
                a,
                b.substituted(&body.signature.slots, &args),
            ) {
                self.error(body, Error::Constraints(parameter.name.clone()));
            }
        }
        // Resolve each attribute in its own scope. The order of the combined
        // list is unspecified (C# 3.0 spec 10.2.7, Partial methods).
        for attr in &body.attributes {
            if let Some(other) = definition
                .attributes
                .iter()
                .find(|a| a.class == attr.class && a.target == attr.target)
            {
                let (site, duplicate) = match attr.target {
                    Target::Parameter(_) | Target::TypeParameter(_) => (definition.part, other),
                    _ => (body.part, attr),
                };
                self.duplicates
                    .entry(site)
                    .or_default()
                    .push(duplicate.clone());
            }
        }
    }

    fn for_type(&self, info: &TypeInfo) -> Option<&BTreeMap<usize, Method>> {
        if info.is_external || self.methods.is_empty() {
            return None;
        }
        self.methods
            .get(&(info.namespace.to_string(), info.name.to_string()))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }

    pub(crate) fn omitted(&self, info: &TypeInfo, index: usize) -> Option<bool> {
        self.for_type(info)
            .and_then(|m| m.get(&index))
            .map(|m| m.omitted)
    }

    /// What the implementation of the partial method at `index` says, or `None` for an ordinary method.
    pub(crate) fn body(&self, info: &TypeInfo, index: usize) -> Option<PartialBody> {
        let method = self.for_type(info)?.get(&index)?;
        Some(PartialBody { present: !method.omitted, asynchronous: method.asynchronous })
    }

    pub(crate) fn ignores_caller(&self, unit: usize, parameter: &Parameter) -> bool {
        self.ignored_callers.contains(&(unit, parameter.span.start))
    }

    // Use the body's parameter names for both diagnostics and argument
    // lookup. Keep the definition's attributes, defaults and source spans.
    pub(crate) fn caller_parameters<'a>(
        &self,
        unit: usize,
        parameters: &'a [Parameter],
    ) -> alloc::borrow::Cow<'a, [Parameter]> {
        let mut list = alloc::borrow::Cow::Borrowed(parameters);
        if let Some(first) = parameters.first()
            && let Some(names) = self.caller_names.get(&(unit, first.span.start))
        {
            for (parameter, name) in list.to_mut().iter_mut().zip(names) {
                parameter.name.clone_from(name);
            }
        }
        list
    }

    /// The methods of an interface that a type has to implement, each with its place in the interface.
    pub(crate) fn required_methods<'a>(
        &self,
        info: &'a TypeInfo,
    ) -> impl Iterator<Item = (usize, &'a MethodSymbol)> {
        let partial = self.for_type(info);
        info.methods
            .iter()
            .enumerate()
            .filter(move |(i, _)| !partial.is_some_and(|methods| methods.contains_key(i)))
    }

    pub(crate) fn entry_methods<'a>(
        &self,
        info: &'a TypeInfo,
    ) -> impl Iterator<Item = &'a MethodSymbol> {
        let partial = self.for_type(info);
        info.methods
            .iter()
            .enumerate()
            .filter_map(move |(i, method)| {
                let eligible = partial
                    .and_then(|p| p.get(&i))
                    .is_none_or(|m| !m.omitted && !m.asynchronous);
                eligible.then_some(method)
            })
    }
}

impl Model {
    /// Locate the defining name in its source unit for a partial method body.
    pub fn partial_method_definition(&self, unit: usize, name: Span) -> Option<(usize, Span)> {
        self.partial_methods
            .definitions
            .get(&(unit, name.start))
            .copied()
    }
}

pub(super) fn report(binder: &mut Binder, declaration: &TypeDecl) {
    let key = (binder.source_unit, declaration.span.start);
    if let Some(errors) = binder.model().partial_methods.errors.get(&key).cloned() {
        binder.extend_diagnostics(errors);
    }
    if let Some(duplicates) = binder.model().partial_methods.duplicates.get(&key).cloned() {
        for attr in duplicates {
            if !attribute_usage(binder, &attr.class).is_some_and(|usage| usage.allow_multiple) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateAttribute {
                        name: attr.spelling,
                    },
                    attr.span,
                ));
            }
        }
    }
    for member in &declaration.members {
        let Member::Method {
            modifiers,
            name_span,
            return_type,
            explicit_interface,
            parameters,
            ..
        } = member
        else {
            continue;
        };
        if !modifiers.contains(&Modifier::Partial) {
            continue;
        }
        use PartialMethodError as Error;
        let mut reject = |error| {
            binder.report(Diagnostic::new(
                DiagnosticKind::PartialMethod(error),
                *name_span,
            ))
        };
        if !declaration.modifiers.contains(&Modifier::Partial) {
            reject(Error::EnclosingType);
        }
        if explicit_interface.is_some() {
            reject(Error::ExplicitInterface);
        }
        if modifiers.contains(&Modifier::Abstract) {
            reject(Error::Abstract);
        }
        if written_accessibility(modifiers).is_none() {
            if !bind_type(return_type).is_void() {
                reject(Error::Result);
            }
            if parameters
                .iter()
                .any(|p| p.modifier == Some(ParameterModifier::Out))
            {
                reject(Error::Out);
            }
            if modifiers.iter().any(|m| {
                matches!(
                    m,
                    Modifier::New
                        | Modifier::Virtual
                        | Modifier::Override
                        | Modifier::Sealed
                        | Modifier::Extern
                )
            }) {
                reject(Error::Dispatch);
            }
        }
    }
}

pub(super) fn check_inheritance_modifiers(binder: &mut Binder, declaration: &TypeDecl) {
    let first = binder.diagnostic_count();
    validate_inheritance_modifier_pairs(binder, declaration);
    if first == binder.diagnostic_count() {
        return;
    }
    // A partial method with implicit access already has a more specific
    // diagnostic for a dispatch modifier (C# 9 proposal, Extending Partial Methods).
    let mut reports = binder.take_diagnostics_since(first);
    reports.retain(|d| !matches!(d.kind, DiagnosticKind::VirtualOrAbstractMemberIsPrivate { .. })
        || !declaration.members.iter().any(|member| matches!(member, Member::Method { name_span, modifiers, .. }
            if *name_span == d.span && modifiers.contains(&Modifier::Partial) && written_accessibility(modifiers).is_none())));
    binder.extend_diagnostics(reports);
}

pub(super) fn check_parameters(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    member: &Member,
    parameters: &[Parameter],
) {
    check_optional_parameters(binder, enclosing, parameters);
    // Calls use the defining parameter list. A default on the implementation
    // therefore warrants a warning (C# 4.0 spec 7.5.1.1, Corresponding
    // parameters, and 10.6.1, Method parameters).
    if is_implementation(member) && binder.language_version() >= LanguageVersion::CSharp4 {
        for parameter in parameters.iter().filter(|p| p.default_value.is_some()) {
            binder.report(Diagnostic::new(
                DiagnosticKind::PartialImplementationDefault(parameter.name.clone()),
                parameter.name_span,
            ));
        }
    }
}
