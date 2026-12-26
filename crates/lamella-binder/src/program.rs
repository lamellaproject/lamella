//! Binding a whole compilation unit (ECMA-334 1st ed, clause 16).

use crate::bind::{bind_type, parameter_symbol};
use crate::bound::Binder;
use crate::bound::conditional_methods::validate_conditional_methods;
use crate::declaration::{
    accessibility_of, collect_into, declared_full_name, declared_type_name, enum_member_value, is_constant_form,
    qualified_type_name, resolve_constants,
};
use crate::diagnostic::{CodeNamespace, Diagnostic, DiagnosticKind, DiagnosticPhase, SignaturePosition};
use lamella_syntax::lexer::OutputKind;
use lamella_syntax::version::{Feature, LanguageVersion};
use crate::reference::load_references;
use crate::special::SpecialType;
use crate::symbols::{Accessibility, DeclaredMembers, Model, TypeInfo, TypeParameterConstraints};
use crate::types::{IdentifierStyle, TypeParameterSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_metadata::Assembly;
use lamella_syntax::ast::{
    AttributeSection, CompilationUnit, ConversionDirection, DelegateDecl, EnumDecl, ExprKind, Member, Modifier,
    NamespaceMember, OverloadableOperator, Parameter, ParameterModifier, QualifiedName, RecordParts, TypeDecl,
    TypeKind, TypeParameter, TypeParameterConstraint as SyntaxConstraint,
    TypeParameterConstraintClause, TypeRef, TypeRefKind, UsingAliasTarget, UsingDirective, UsingKind,
    VariableDeclarator, auto_property_backing_field_name, is_auto_property,
};
use crate::resolve::quote_candidate;
use lamella_syntax::span::Span;

/// The command-line policy a compilation binds under: everything the DRIVER decided that the
/// binder must honour, in one value.
///
/// **A STRUCT RATHER THAN A GROWING PARAMETER LIST, BECAUSE BOTH OF ITS FIELDS WERE THREADED TO
/// THE SINGLE-UNIT PATH AND NOT TO THE MULTI-UNIT ONE -- ONCE EACH, MONTHS APART.** `/unsafe` was
/// found against a real program whose entry-point file was safe; `/langversion` was found because
/// generics compiled in one file and drew `CS8022` the moment an entry-point file joined them.
/// Two paths, two options, two identical misses -- so the repair is not a third careful call but a
/// single value that [`apply_bind_options`] applies in ONE place. A new option becomes a field
/// here and reaches every path by construction rather than by whoever adds it remembering.
///
/// [`Default`] is "no command line behind this compilation": nothing was omitted, and the dialect
/// is [`LanguageVersion::DEFAULT`]. Only a driver that actually parsed options departs from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindOptions<'a> {
    /// Whether the command line OMITTED `/unsafe`, in which case `unsafe` in the source is
    /// `CS0227`. Inverted at the driver rather than at the report site, so the binder reads the
    /// question it actually asks.
    pub unsafe_option_missing: bool,
    /// The dialect `/langversion` selected. The LEXER already gates on it, and the binder must
    /// gate on the SAME one -- two sources for one selection is how a `??` gets lexed under C# 2
    /// and then bound under C# 1.
    pub language_version: LanguageVersion,
    /// The simple name of the assembly being BUILT, which a reference's
    /// `[assembly: InternalsVisibleTo]` may name -- the one fact that decides whether that
    /// reference's `internal` members are imported at all. `""` where the compilation produces no
    /// assembly (a diagnostics-only bind), which no friend declaration can match.
    pub compiling_assembly: &'a str,
    /// What the compilation produces -- csc's `/target:`. It decides the entry-point rules and
    /// nothing else here; see [`report_entry_point_rules`].
    pub target: OutputKind,
}

impl Default for BindOptions<'_> {
    fn default() -> BindOptions<'static> {
        BindOptions {
            unsafe_option_missing: false,
            language_version: LanguageVersion::DEFAULT,
            compiling_assembly: "",
            target: OutputKind::Inferred,
        }
    }
}

/// Applies `options` to `binder`. **THE ONLY PLACE EITHER OPTION IS APPLIED**, which is the whole
/// point of [`BindOptions`]: a path that builds a binder without coming through here is the defect
/// this function exists to make impossible to reintroduce quietly.
fn apply_bind_options(binder: &mut Binder, options: BindOptions<'_>) {
    binder.set_unsafe_option_missing(options.unsafe_option_missing);
    binder.set_language_version(options.language_version);
}

/// Resolves source constants under the requested dialect, including its decimal
/// zero rules (ECMA-334 2nd ed 11.1.6; 4th ed 11.1.7).
fn resolve_constants_with_options(
    binder: &mut Binder,
    units: &[CompilationUnit],
    options: BindOptions<'_>,
) {
    apply_bind_options(binder, options);
    resolve_constants(binder.model_mut(), units);
}

/// Binds `unit` against its own declared types, returning every semantic
/// diagnostic.
#[must_use]
pub fn bind_compilation_unit(unit: &CompilationUnit) -> Vec<Diagnostic> {
    bind_compilation_unit_with_model(unit, Model::new())
}

/// Binds `unit` against the types in `references` (the BCL / the parity reference
/// set) plus its own declared types.
#[must_use]
pub fn bind_compilation_unit_with_references(
    unit: &CompilationUnit,
    references: &[Assembly],
) -> Vec<Diagnostic> {
    bind_compilation_unit_with_references_and_options(unit, references, false)
}

/// Like [`bind_compilation_unit_with_references`], but told whether the driver's command line
/// OMITTED `/unsafe`, in which case any `unsafe` in the source is `CS0227`. Only a caller that
/// actually parsed options passes `true`; every other entry point leaves the policy unapplied,
/// because a compilation with no command line behind it has no option to have omitted.
#[must_use]
pub fn bind_compilation_unit_with_references_and_options(
    unit: &CompilationUnit,
    references: &[Assembly],
    unsafe_option_missing: bool,
) -> Vec<Diagnostic> {
    bind_compilation_unit_with_dialect(
        unit,
        references,
        unsafe_option_missing,
        LanguageVersion::DEFAULT,
    )
}

/// Like [`bind_compilation_unit_with_references_and_options`], but compiling `language_version`
/// rather than the default dialect.
///
/// A separate entry point rather than a fourth parameter on the old one, so that every existing
/// caller keeps compiling ECMA-334 1st edition without being edited -- the default is a conformance
/// decision and it should take a deliberate act to move off it, not a parameter someone can pass by
/// position. **Only a driver that parsed `/langversion` calls this.**
#[must_use]
pub fn bind_compilation_unit_with_dialect(
    unit: &CompilationUnit,
    references: &[Assembly],
    unsafe_option_missing: bool,
    language_version: LanguageVersion,
) -> Vec<Diagnostic> {
    bind_compilation_unit_with_options(
        unit,
        references,
        BindOptions {
            unsafe_option_missing,
            language_version,
            compiling_assembly: "",
            target: OutputKind::Inferred,
        },
    )
}

/// Binds one `unit` against `references` under `options` -- the single-unit twin of
/// [`bind_compilation_units_with_options`], and the one both of the older single-unit entry points
/// now reach. See [`BindOptions`] for why the policy travels as one value.
#[must_use]
pub fn bind_compilation_unit_with_options(
    unit: &CompilationUnit,
    references: &[Assembly],
    options: BindOptions<'_>,
) -> Vec<Diagnostic> {
    let model = load_references(references, options.compiling_assembly);
    bind_compilation_unit_with_reference_model(unit, model, options)
}

/// [`bind_compilation_unit_with_options`] over references a caller has already loaded with
/// [`load_references`], for a caller that needs that model again: a compiler emits from a copy of
/// the one it bound against, so it reads its references once.
///
/// `model` holds the references alone, loaded under `options.compiling_assembly`, since a
/// reference's `[assembly: InternalsVisibleTo]` decides which of its members exist.
#[must_use]
pub fn bind_compilation_unit_with_reference_model(
    unit: &CompilationUnit,
    model: Model,
    options: BindOptions<'_>,
) -> Vec<Diagnostic> {
    bind_unit_and_generated_types(unit, model, options).0
}

/// Return the definitions discovered while checking this unit so the assembler
/// can assign their rows before it emits any of the method bodies.
#[must_use]
pub fn bind_unit_and_generated_types(
    unit: &CompilationUnit,
    mut model: Model,
    options: BindOptions<'_>,
) -> (Vec<Diagnostic>, crate::symbols::GeneratedTypes) {
    collect_into(&mut model, unit);
    let mut binder = Binder::with_model(model);
    binder.set_language_version(options.language_version);
    qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
    binder.model_mut().link_bases();
    let target = options.target;
    resolve_constants_with_options(&mut binder, core::slice::from_ref(unit), options);
    let units = core::slice::from_ref(unit);
    declare_top_level_statements(&mut binder, units);
    let mut declared_types: DeclaredTypes = DeclaredTypes::new();
    bind_unit(&mut binder, unit, &mut declared_types);
    binder.report_unused_fields();
    let (entry_points, top_level) = program_entry_point_reports(binder.model(), units, target);
    let generated = binder.model().generated_types().to_vec();
    let mut diagnostics = binder.into_diagnostics();
    diagnostics.extend(entry_points);
    let mut per_unit = [diagnostics];
    withhold_body_diagnostics_after_declaration_error(&mut per_unit);
    attach_top_level_reports(&mut per_unit, top_level);
    withhold_emission_diagnostics_after_language_error(&mut per_unit);
    let [diagnostics] = per_unit;
    (diagnostics, generated)
}

/// Binds `unit` against an already-built reference `model`, into which the unit's
/// own declared types are merged. The base-class chain is linked over the whole.
#[must_use]
pub fn bind_compilation_unit_with_model(
    unit: &CompilationUnit,
    mut model: Model,
) -> Vec<Diagnostic> {
    collect_into(&mut model, unit);
    let mut binder = Binder::with_model(model);
    qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
    binder.model_mut().link_bases();
    resolve_constants(binder.model_mut(), core::slice::from_ref(unit));
    let units = core::slice::from_ref(unit);
    declare_top_level_statements(&mut binder, units);
    let mut declared_types: DeclaredTypes = DeclaredTypes::new();
    bind_unit(&mut binder, unit, &mut declared_types);
    binder.report_unused_fields();
    let (entry_points, top_level) =
        program_entry_point_reports(binder.model(), units, OutputKind::Inferred);
    let mut diagnostics = binder.into_diagnostics();
    diagnostics.extend(entry_points);
    let mut per_unit = [diagnostics];
    withhold_body_diagnostics_after_declaration_error(&mut per_unit);
    attach_top_level_reports(&mut per_unit, top_level);
    withhold_emission_diagnostics_after_language_error(&mut per_unit);
    let [diagnostics] = per_unit;
    diagnostics
}

/// The earlier declarations of one type name in a namespace, for the next one to be judged against.
struct DeclaredType {
    declarations: SameName,
    /// The name csc quotes for a repeated member: `W`, or `W<T>` for a generic type.
    quoted: Box<str>,
    /// The members that the parts so far declare. A class and a struct of one name are two types,
    /// so each kind has its own.
    members: Vec<(crate::symbols::NestedTypeKind, DeclaredMemberNames)>,
}

/// The declaration space of a type that is declared in several parts.
#[derive(Default)]
struct DeclaredMemberNames {
    /// The FIELD, PROPERTY and EVENT names the parts so far declare -- the space in which nothing
    /// overloads (10.3), so a repeat in a later part is CS0102.
    names: alloc::collections::BTreeSet<Box<str>>,
    /// The signatures already contributed by parts of this type.
    signatures: Vec<DeclaredSignature>,
}

/// The type names already declared in each namespace, with what each stated. Keyed by the dotted
/// namespace (empty for the global namespace) then by the type's METADATA name; spans the whole
/// compilation (a namespace may be reopened, and a partial type may span files).
///
/// **THE INNER KEY IS THE ARITY-MANGLED NAME.** Arity is part of a type's identity (25.5.1), so
/// `W<T>`, `W<T,U>` and `W` are THREE types in one namespace and each has its own entry. It is also
/// what keeps `partial class W<T>` from merging into `partial class W<T,U>`.
type DeclaredTypes = alloc::collections::BTreeMap<String, NamespaceDeclarations>;

#[derive(Default)]
struct NamespaceDeclarations {
    types: alloc::collections::BTreeMap<String, DeclaredType>,
    partial_reservations: alloc::collections::BTreeMap<String, ReservedSignatures>,
    /// Errors that stand in the file of an earlier part.
    earlier_unit_reports: Vec<(usize, Diagnostic)>,
}

#[derive(Default)]
struct ReservedSignatures {
    declared: Vec<(DeclaredSignature, (usize, Span))>,
    reserved: Vec<(DeclaredSignature, (usize, Span))>,
    non_method_names: alloc::collections::BTreeSet<Box<str>>,
    operators: Vec<DeclaredSignature>,
    first_type_site: Option<(usize, Span)>,
    explicit_members: Vec<ExplicitSignature>,
    first_conversion_group: Option<ConversionDirection>,
    conversions: Vec<ConversionSignature>,
    earlier_unit_reports: Vec<(usize, Diagnostic)>,
    nested_types: alloc::collections::BTreeMap<String, SameName>,
    partial_nested_names: alloc::collections::BTreeSet<Box<str>>,
}

/// The declarations so far of one type name with one number of type parameters.
#[derive(Default)]
struct SameName {
    /// Whether the first of them is a part of a type, or `None` before there is one.
    first_is_part: Option<bool>,
    parts: crate::partial_parts::Parts,
}

/// How a declaration stands to the earlier ones of its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// There is no earlier one.
    First,
    /// It is one more part of a type that has been declared.
    Part,
    /// It is a part of a type of another kind, which has been reported.
    OtherKind,
    /// It declares the name again, which the caller reports: the error depends on what contains it.
    Repeated,
}

struct ConversionSignature {
    source: TypeSymbol,
    target: TypeSymbol,
    second_group_site: Option<(usize, Span)>,
}

/// Checks type names against the source namespaces and other types in the same declaration space.
/// Partial declarations contribute to a single type.
///
/// The namespace map spans reopened namespaces and source files. For nested types, the
/// collected model identifies parts declared in the same containing type (ECMA-334 4th ed
/// 17.1.4, Partial declarations).
///
fn report_duplicate_types(
    binder: &mut Binder,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
    declared: &mut DeclaredTypes,
) {
    let scope = enter_namespace_imports(binder, namespace, usings);
    let is_top_level = |member: &&NamespaceMember| {
        matches!(member, NamespaceMember::Type(declaration) if declaration.from_top_level_statements)
    };
    let ordered = members
        .iter()
        .filter(|member| !is_top_level(member))
        .chain(members.iter().filter(is_top_level));
    for member in ordered {
        let (name, name_span, key) = match member {
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                report_duplicate_types(binder, &declaration.usings, &declaration.members, &inner, declared);
                continue;
            }
            NamespaceMember::Type(declaration) => (
                declaration.name.clone(),
                declaration.name_span,
                crate::symbols::metadata_type_name(
                    &declaration.name,
                    declaration.type_parameters.len(),
                ),
            ),
            NamespaceMember::Enum(declaration) => (
                declaration.name.clone(),
                declaration.name_span,
                String::from(&*declaration.name),
            ),
            NamespaceMember::Delegate(declaration) => (
                declaration.name.clone(),
                declaration.name_span,
                crate::symbols::metadata_type_name(
                    &declaration.name,
                    declaration.type_parameters.len(),
                ),
            ),
        };
        let space = declared.entry(String::from(namespace)).or_default();
        let contributed = match member {
            NamespaceMember::Type(declaration) => {
                check_type_member_declarations(
                    binder, namespace, declaration, &mut space.partial_reservations, &[],
                );
                let declaring = declared_symbol(namespace, declaration);
                let parameters = binder.enter_type_signature(&declaring);
                binder.enter_type(declaring);
                let members = part_members(binder, declaration);
                binder.exit_type();
                binder.exit_type_parameters(parameters);
                members
            }
            NamespaceMember::Delegate(declaration) => {
                check_delegate_parameter_names(binder, declaration, "", &[]);
                Vec::new()
            }
            _ => Vec::new(),
        };
        let conflicts_with_namespace = key == *name
            && binder.model().source_declares_namespace(qualified_type_name(namespace, &key));
        let duplicate = |span| {
            let scope = if namespace.is_empty() { "<global namespace>" } else { namespace };
            Diagnostic::new(
                DiagnosticKind::DuplicateTypeInNamespace { namespace: scope.into(), name: name.clone() },
                span,
            )
        };
        let declaration = match member {
            NamespaceMember::Type(declaration) => Some(declaration),
            _ => None,
        };
        let earlier = space.types.entry(key.clone()).or_insert_with(|| DeclaredType {
            declarations: SameName::default(),
            quoted: quoted_type_name(
                &name, &declaration.map_or_else(Vec::new, type_parameter_names),
            ),
            members: Vec::new(),
        });
        let standing = judge_declaration(
            binder, &mut earlier.declarations, &mut space.earlier_unit_reports, namespace, &key, declaration,
        );
        if standing == Standing::Repeated || (standing == Standing::First && conflicts_with_namespace) {
            binder.report(duplicate(name_span));
        }
        // Only class, struct, and interface declarations can contribute parts to a single type.
        let Some(kind) = declaration.map(crate::symbols::NestedTypeKind::of) else { continue };
        if standing != Standing::Part {
            // The first part's own duplicates are `validate_type`'s to find.
            let mut first = DeclaredMemberNames::default();
            for member in contributed {
                match member {
                    PartMember::Name(name, _) => { first.names.insert(name); }
                    PartMember::Signature(signature, _) => first.signatures.push(signature),
                }
            }
            earlier.members.push((kind, first));
            continue;
        }
        let type_name = earlier.quoted.clone();
        let Some((_, earlier)) = earlier.members.iter_mut().find(|(one, _)| *one == kind) else { continue };
        for contribution in contributed {
            match contribution {
                PartMember::Name(name, span) => {
                    // Each part reports its own collisions with a nested
                    // type or a type parameter at the member's name.
                    if !earlier.names.insert(name.clone())
                        && !declaration.is_some_and(|ty| ty.type_parameters.iter().any(|p| p.name == name))
                        && !space.partial_reservations.get(&qualified_type_name(namespace, &key))
                            .is_some_and(|s| s.partial_nested_names.contains(&name))
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::DuplicateMember {
                                type_name: type_name.clone(),
                                member: name,
                            },
                            span,
                        ));
                    }
                }
                PartMember::Signature(signature, span) => {
                    if earlier.signatures.contains(&signature) {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::DuplicateMethod {
                                type_name: type_name.clone(),
                                member: signature.name,
                            },
                            span,
                        ));
                    } else {
                        earlier.signatures.push(signature);
                    }
                }
            }
        }
    }
    binder.restore_import_scope(scope);
}

// A nested type's parameter list in the model includes the enclosing
// types' parameters. Look only at the last entries for each type so
// the warning identifies the type that actually declares the name.
fn shadowed_type_parameter(binder: &mut Binder, mut enclosing: &str, name: &str) -> Option<Box<str>> {
    while enclosing.contains('`') {
        let (scope, ty) = enclosing.rsplit_once('.').unwrap_or(("", enclosing));
        let info = binder.model().get(scope, ty)?;
        let own = crate::symbols::mangled_arity(ty);
        if info.type_parameters.iter().rev().take(own).any(|p| &*p.name == name) {
            let previous = binder.replace_current_type(Some(named_symbol(scope, ty)));
            let display = escaped_current_type_name(binder);
            binder.replace_current_type(previous);
            return Some(display);
        }
        enclosing = scope;
    }
    None
}

// The names in each list must be distinct, and a type parameter cannot
// have the name of its declaring type (ECMA-334 4th ed 25.1.1, Type
// parameters, and 17.5, Methods). Each part needs the ambiguous names
// for its own signatures. Report the common list once (25.7, Constraints).
fn check_type_parameter_names<'a>(
    binder: &mut Binder,
    enclosing: &str,
    type_name: Option<&str>,
    parameters: &'a [TypeParameter],
    outer: &[&'a str],
    report_list: bool,
) -> Vec<&'a str> {
    // A nested declaration can hide an outer parameter (ECMA-334
    // 4th ed 25.1.11, Nested types in generic classes).
    let mut ambiguous: Vec<_> = outer.iter().copied()
        .filter(|name| !parameters.iter().any(|p| &*p.name == *name))
        .collect();
    for (index, parameter) in parameters.iter().enumerate() {
        let name = &*parameter.name;
        let repeated = parameters[..index].iter().any(|p| &*p.name == name);
        if repeated {
            if report_list {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateTypeParameter(parameter.name.clone()),
                    parameter.span,
                ));
            }
            if !ambiguous.contains(&name) {
                ambiguous.push(name);
            }
        }
        if report_list && type_name == Some(name) {
            binder.report(Diagnostic::new(
                DiagnosticKind::TypeParameterNamedLikeType(parameter.name.clone()),
                parameter.span,
            ));
        }
        if report_list && (!repeated || type_name.is_none())
            && let Some(outer) = shadowed_type_parameter(binder, enclosing, name)
        {
            binder.report(Diagnostic::new(
                DiagnosticKind::TypeParameterHidesOuter { name: parameter.name.clone(), outer },
                parameter.span,
            ));
        }
    }
    ambiguous
}

// A signature needs a unique meaning for each type name. Only the first
// component of a qualified name can refer to a type parameter. Each type
// argument starts a new lookup (ECMA-334 4th ed 10.8, Namespace and type
// names).
fn check_ambiguous_type_parameter_use(binder: &mut Binder, names: &[&str], ty: &TypeRef) {
    let first = match &ty.kind {
        TypeRefKind::Name(parts) => parts.first().map(|p| &**p),
        TypeRefKind::Generic { parts } => {
            for argument in parts.iter().flat_map(|p| &p.arguments) {
                check_ambiguous_type_parameter_use(binder, names, argument);
            }
            parts.first().filter(|p| p.arguments.is_empty()).map(|p| &*p.name)
        }
        TypeRefKind::Nullable(element) | TypeRefKind::Pointer(element)
        | TypeRefKind::Array { element, .. } | TypeRefKind::ByRef { referent: element, .. } => {
            return check_ambiguous_type_parameter_use(binder, names, element);
        }
        TypeRefKind::Tuple(elements) => {
            for element in elements {
                check_ambiguous_type_parameter_use(binder, names, &element.ty);
            }
            return;
        }
        _ => return,
    };
    if let Some(name) = first.filter(|name| names.contains(name)) {
        let span = binder.identifier_spans.binary_search_by_key(&ty.span.start, |s| s.start)
            .map_or(ty.span, |index| binder.identifier_spans[index]);
        binder.report(Diagnostic::new(
            DiagnosticKind::AmbiguousMember { first: name.into(), second: name.into() },
            span,
        ));
    }
}

fn check_ambiguous_signature(
    binder: &mut Binder,
    names: &[&str],
    ty: Option<&TypeRef>,
    parameters: &[Parameter],
    clauses: &[TypeParameterConstraintClause],
) {
    if names.is_empty() {
        return;
    }
    for written in ty.into_iter().chain(parameters.iter().map(|p| &p.ty)) {
        check_ambiguous_type_parameter_use(binder, names, written);
    }
    for constraint in clauses.iter().flat_map(|clause| &clause.constraints) {
        if let SyntaxConstraint::Type(written) = constraint {
            check_ambiguous_type_parameter_use(binder, names, written);
        }
    }
}

fn check_delegate_parameter_names(
    binder: &mut Binder,
    declaration: &DelegateDecl,
    enclosing: &str,
    outer: &[&str],
) {
    let names = check_type_parameter_names(
        binder, enclosing, Some(&declaration.name), &declaration.type_parameters, outer, true,
    );
    // The C# 4.0 spec, 3.3, Declarations, puts both lists in the
    // delegate's declaration space. Earlier versions give the type
    // parameters a separate space (ECMA-334 4th ed 25.4, Generic
    // delegate declarations). The ordinary parameter check already
    // reports each subsequent use of the same name.
    if (LanguageVersion::CSharp4..LanguageVersion::CSharp8).contains(&binder.language_version()) {
        for (index, parameter) in declaration.parameters.iter().enumerate() {
            if declaration.type_parameters.iter().any(|p| p.name == parameter.name)
                && !declaration.parameters[..index].iter().any(|p| p.name == parameter.name)
            {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateParameterName { name: parameter.name.clone() },
                    parameter.name_span,
                ));
            }
        }
    }
    check_ambiguous_signature(
        binder, &names, Some(&declaration.return_type), &declaration.parameters, &declaration.constraints,
    );
}

/// Checks reserved signatures in this type and its nested types. The model includes all
/// source files, so it also identifies a nested declaration that needs the `partial`
/// modifier (ECMA-334 4th ed 17.1.4, Partial declarations).
fn check_type_member_declarations(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    partial: &mut alloc::collections::BTreeMap<String, ReservedSignatures>,
    outer_names: &[&str],
) {
    let name = declared_type_name(declaration);
    let enclosing = qualified_type_name(namespace, &name);
    let first_part = !partial.contains_key(&enclosing);
    let mut ambiguous = check_type_parameter_names(
        binder, namespace, Some(&declaration.name), &declaration.type_parameters, outer_names,
        first_part,
    );
    // A nested type of arity zero wins over an outer parameter of the
    // same name (ECMA-334 4th ed 10.8, Namespace and type names).
    ambiguous.retain(|name| {
        !outer_names.contains(name) || binder.model().get(&enclosing, name).is_none()
            || declaration.type_parameters.iter().any(|p| &*p.name == *name)
    });
    if !ambiguous.is_empty() {
        for base in &declaration.bases {
            check_ambiguous_type_parameter_use(binder, &ambiguous, base);
        }
        check_ambiguous_signature(binder, &ambiguous, None, &[], &declaration.constraints);
    }
    let mut local = ReservedSignatures::default();
    let signatures = if binder.model().get(namespace, &name).is_some_and(|ty| ty.is_partial) {
        partial.entry(enclosing.clone()).or_insert_with(|| ReservedSignatures {
            partial_nested_names: binder.model().source_nested_type_names(&enclosing),
            ..ReservedSignatures::default()
        })
    } else {
        &mut local
    };
    let outer = binder.replace_current_type(Some(declared_symbol(namespace, declaration)));
    if first_part && binder.language_version().supports(Feature::Generics) {
        check_interface_unification(binder, declaration.name_span);
    }
    let parameters = member_parameter_names(binder, &binder.current_type_or_error(), declaration);
    check_explicit_duplicates(binder, declaration, signatures);
    check_reserved_member_signatures(binder, declaration, signatures, &parameters);
    check_operator_duplicates(binder, declaration, &mut signatures.operators);
    check_conversion_duplicates(binder, namespace, declaration, signatures);
    check_nested_member_names(binder, declaration, &enclosing, signatures, &parameters);
    binder.replace_current_type(outer);
    for member in &declaration.members {
        if !ambiguous.is_empty() {
            match member {
                Member::Method { explicit_interface: Some(ty), .. }
                | Member::Property { explicit_interface: Some(ty), .. }
                | Member::Event { explicit_interface: Some(ty), .. }
                | Member::Indexer { explicit_interface: Some(ty), .. } => {
                    check_ambiguous_type_parameter_use(binder, &ambiguous, ty);
                }
                _ => {}
            }
        }
        match member {
            Member::NestedType(nested) => match nested.as_ref() {
                NamespaceMember::Type(ty) => {
                    check_type_member_declarations(binder, &enclosing, ty, partial, &ambiguous);
                }
                NamespaceMember::Delegate(ty) => check_delegate_parameter_names(binder, ty, &enclosing, &ambiguous),
                _ => {}
            },
            Member::Method { return_type, type_parameters, parameters, constraints, .. } => {
                let names = check_type_parameter_names(binder, &enclosing, None, type_parameters, &ambiguous, true);
                check_ambiguous_signature(binder, &names, Some(return_type), parameters, constraints);
            }
            _ if ambiguous.is_empty() => {}
            Member::Field { ty, .. } | Member::Property { ty, .. }
            | Member::Event { ty, .. } | Member::EventField { ty, .. } => {
                check_ambiguous_type_parameter_use(binder, &ambiguous, ty);
            }
            Member::Constructor { parameters, .. } => {
                check_ambiguous_signature(binder, &ambiguous, None, parameters, &[]);
            }
            Member::Indexer { ty, parameters, .. }
            | Member::Operator { return_type: ty, parameters, .. }
            | Member::ConversionOperator { target: ty, parameters, .. } => {
                check_ambiguous_signature(binder, &ambiguous, Some(ty), parameters, &[]);
            }
            _ => {}
        }
    }
}

fn declared_interfaces(model: &Model, bases: &[TypeSymbol]) -> Vec<TypeSymbol> {
    let mut pending: Vec<_> = bases.iter().rev().cloned().map(|base| (base, 0)).collect();
    let mut path = Vec::new();
    let mut interfaces = Vec::new();
    while let Some((base, depth)) = pending.pop() {
        path.truncate(depth);
        if interfaces.contains(&base) {
            continue;
        }
        // An invalid cycle can return to the same definition with a
        // larger argument at each step. Stop at that definition even
        // when the constructed interfaces differ.
        let definition = match &base {
            TypeSymbol::Instantiation { definition, arguments } => {
                crate::symbols::definition_symbol(definition, arguments.len())
            }
            TypeSymbol::Named(_) => base.clone(),
            _ => continue,
        };
        if path.contains(&definition) || !model.get_by_symbol(&definition)
            .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
        {
            continue;
        }
        path.push(definition);
        pending.extend(model.listed_bases(&base).into_iter().rev().map(|ty| (ty, depth + 1)));
        interfaces.push(base);
    }
    interfaces
}

struct ExplicitSignature {
    interface: TypeSymbol,
    is_static: bool,
    kind: core::mem::Discriminant<Member>,
    signature: DeclaredSignature,
    modes: Vec<crate::symbols::ParameterMode>,
    result: TypeSymbol,
}

impl ExplicitSignature {
    fn bind(binder: &mut Binder, member: &Member) -> Option<Self> {
        let (qualifier, name, result, modifiers, parameters, type_parameters, constraints) = match member {
            Member::Method {
                explicit_interface: Some(q), name, return_type, modifiers, parameters,
                type_parameters, constraints, ..
            } => (q, name.as_ref(), return_type, modifiers, parameters.as_slice(),
                type_parameters.as_slice(), constraints.as_slice()),
            Member::Property { explicit_interface: Some(q), name, ty, modifiers, .. }
            | Member::Event { explicit_interface: Some(q), name, ty, modifiers, .. } => {
                (q, name.as_ref(), ty, modifiers, &[][..], &[][..], &[][..])
            }
            Member::Indexer { explicit_interface: Some(q), ty, modifiers, parameters, .. } => {
                (q, "this", ty, modifiers, parameters.as_slice(), &[][..], &[][..])
            }
            _ => return None,
        };
        let is_static = modifiers.contains(&Modifier::Static);
        if is_static && (matches!(member, Member::Indexer { .. })
            || !binder.language_version().supports(Feature::StaticAbstractMembersInInterfaces))
        {
            return None;
        }
        let interface = binder.resolve_type_ref(qualifier);
        if interface.is_error() {
            return None;
        }
        let signature = DeclaredSignature::bind(binder, name, type_parameters, constraints, parameters);
        let entered = binder.enter_type_parameters(type_parameters, constraints);
        let result = binder.canonicalize(&bind_type(result));
        binder.exit_type_parameters(entered);
        Some(Self {
            interface, is_static, kind: core::mem::discriminant(member), signature,
            modes: parameter_modes(parameters), result,
        })
    }

    fn same_result(&self, other: &Self) -> bool {
        self.result.same_signature_type(&other.result, &self.signature.slots, &other.signature.slots)
    }
}

/// Compare qualified declarations across all parts of a class or struct.
/// Each interface member can have only one implementation (ECMA-334
/// 4th ed 17.1.2.2, Interface implementations). A third copy repeats the
/// declaration error but does not introduce a second conflict on the type.
fn check_explicit_duplicates(binder: &mut Binder, declaration: &TypeDecl, signatures: &mut ReservedSignatures) {
    if !matches!(declaration.kind, TypeKind::Class | TypeKind::Struct) {
        return;
    }
    let (unit, site) = *signatures.first_type_site.get_or_insert((binder.source_unit, declaration.name_span));
    let mut interfaces = None;
    for member in &declaration.members {
        let Some(span) = explicit_member_name_span(member) else { continue };
        let Some(current) = binder.quietly(|binder| {
            let entered = binder.enter_type_signature(&binder.current_type_or_error());
            let bound = ExplicitSignature::bind(binder, member);
            binder.exit_type_parameters(entered);
            bound
        }) else { continue };
        let mut duplicate = false;
        let mut matches = 0;
        for previous in &signatures.explicit_members {
            if previous.kind != current.kind || previous.interface != current.interface
                || previous.signature != current.signature || previous.modes != current.modes
            {
                continue;
            }
            // A static member and an instance member cannot implement the
            // same interface member (C# 11 proposal, Static abstract members in interfaces).
            if previous.is_static == current.is_static && previous.same_result(&current) {
                matches += 1;
            }
            duplicate = true;
        }
        let method = matches!(member, Member::Method { .. });
        let indexer = matches!(member, Member::Indexer { .. });
        if duplicate && (!method || matches != 0) {
            let member = if indexer {
                "this".into()
            } else {
                let interface = binder.short_type_display_with(&current.interface, IdentifierStyle::EscapeKeywords);
                alloc::format!("{interface}.{}", current.signature.name).into()
            };
            let type_name = escaped_current_type_name(binder);
            let error = if method || indexer {
                DiagnosticKind::DuplicateMethod { type_name, member }
            } else {
                DiagnosticKind::DuplicateMember { type_name, member }
            };
            binder.report(Diagnostic::new(error, span));
        }
        if matches == 1 {
            let model = binder.model();
            let listed = interfaces.get_or_insert_with(|| {
                model.get_by_symbol(&binder.current_type_as_value())
                    .map_or_else(Vec::new, |owner| declared_interfaces(model, &owner.bases))
            });
            if listed.contains(&current.interface)
                && let Some(info) = model.get_by_symbol(&current.interface)
                && let Some(target) = crate::bound::explicit_implementation_target(
                    &current.interface, &info, member, &current.signature.parameters,
                    &current.signature.slots, &current.result, current.is_static,
                )
            {
                let error = Diagnostic::new(DiagnosticKind::DuplicateExplicitImplementation(target), site);
                if unit == binder.source_unit {
                    binder.report(error);
                } else {
                    signatures.earlier_unit_reports.push((unit, error));
                }
            }
        }
        signatures.explicit_members.push(current);
    }
}

/// Check the merged list of direct interfaces and their bases. Interfaces
/// inherited through a class belong to that class's check (ECMA-334 4th ed
/// 25.3.1, Uniqueness of implemented interfaces).
fn check_interface_unification(binder: &mut Binder, name_span: Span) {
    let Some(owner) = binder.model().get_by_symbol(&binder.current_type_or_error()) else {
        return;
    };
    if owner.type_parameters.is_empty() || owner.bases.is_empty() {
        return;
    }
    let interfaces = declared_interfaces(binder.model(), &owner.bases);
    for (index, left) in interfaces.iter().enumerate() {
        let TypeSymbol::Instantiation { definition, arguments } = left else { continue };
        for right in &interfaces[index + 1..] {
            let TypeSymbol::Instantiation { definition: other, arguments: args } = right else { continue };
            if definition == other && arguments.len() == args.len() && unify_interface_types(arguments, args) {
                let style = IdentifierStyle::EscapeKeywords;
                binder.report(Diagnostic::new(
                    DiagnosticKind::InterfacesMayUnify {
                        owner: escaped_current_type_name(binder),
                        left: binder.short_type_display_with(left, style),
                        right: binder.short_type_display_with(right, style),
                    },
                    name_span,
                ));
            }
        }
    }
}

/// One substitution must make every corresponding pair equal. Parameter
/// identity includes the declaring type, so an enclosing parameter keeps
/// its own slot. Constraints play no part in this test (ECMA-334 4th ed
/// 25.3.1, Uniqueness of implemented interfaces).
fn unify_interface_types<'a>(left: &'a [TypeSymbol], right: &'a [TypeSymbol]) -> bool {
    let mut pending: Vec<_> = left.iter().zip(right).collect();
    let mut bindings = Vec::new();
    // A parameter leads to the same type wherever it is written, so one pair can come up again and
    // again, twice as often at each level of nesting. A pair that was taken apart is decided by the
    // pairs it left behind. A type is known by its address: it stands in one place of the program.
    let mut taken = alloc::collections::BTreeSet::new();
    while let Some((a, b)) = pending.pop() {
        let a = substituted_parameter(a, &bindings);
        let b = substituted_parameter(b, &bindings);
        if !taken.insert((core::ptr::from_ref(a), core::ptr::from_ref(b))) || a == b {
            continue;
        }
        match (a, b) {
            (TypeSymbol::Parameter(p), ty) | (ty, TypeSymbol::Parameter(p)) => {
                if occurs_in_type(p, ty, &bindings) {
                    return false;
                }
                bindings.push((p, ty));
            }
            (TypeSymbol::Array { rank, element }, TypeSymbol::Array { rank: r, element: e }) if rank == r => {
                pending.push((element, e));
            }
            (TypeSymbol::Pointer(referent), TypeSymbol::Pointer(other)) => pending.push((referent, other)),
            (TypeSymbol::Instantiation { definition, arguments },
             TypeSymbol::Instantiation { definition: other, arguments: args })
                if definition == other && arguments.len() == args.len() =>
            {
                pending.extend(arguments.iter().zip(args));
            }
            _ => return false,
        }
    }
    true
}

fn substituted_parameter<'a>(
    mut ty: &'a TypeSymbol,
    bindings: &[(&TypeParameterSymbol, &'a TypeSymbol)],
) -> &'a TypeSymbol {
    while let TypeSymbol::Parameter(p) = ty {
        let Some((_, replacement)) = bindings.iter().find(|(bound, _)| *bound == p.as_ref()) else { break };
        ty = replacement;
    }
    ty
}

/// A parameter cannot stand for a type containing itself. Follow earlier
/// bindings too, so that T = U and U = T[] cannot form a cycle.
fn occurs_in_type<'a>(
    parameter: &TypeParameterSymbol,
    ty: &'a TypeSymbol,
    bindings: &[(&TypeParameterSymbol, &'a TypeSymbol)],
) -> bool {
    let mut pending = alloc::vec![ty];
    let mut seen = Vec::new();
    while let Some(ty) = pending.pop() {
        if let TypeSymbol::Parameter(p) = ty {
            if seen.contains(&p) {
                continue;
            }
            seen.push(p);
        }
        match substituted_parameter(ty, bindings) {
            TypeSymbol::Parameter(p) if p.as_ref() == parameter => return true,
            TypeSymbol::Instantiation { arguments, .. } => pending.extend(arguments),
            TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element)
            | TypeSymbol::ByRef(element) => pending.push(element),
            _ => {}
        }
    }
    false
}

// Use the merged type's own parameters. A nested type also carries its
// enclosing type's parameters, which belong to a different declaration
// space (ECMA-334 4th ed 25.1.1, Type parameters, and 25.1.11, Nested
// types in generic classes).
fn member_parameter_names(
    binder: &Binder,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
) -> alloc::collections::BTreeSet<Box<str>> {
    let count = declaration.type_parameters.len();
    if count != 0 && let Some(info) = binder.model().get_by_symbol(enclosing) {
        return info.type_parameters.iter().rev().take(count).map(|p| p.name.clone()).collect();
    }
    alloc::collections::BTreeSet::new()
}

fn report_duplicate_member(binder: &mut Binder, name: &str, span: Span) {
    binder.report(Diagnostic::new(
        DiagnosticKind::DuplicateMember {
            type_name: escaped_current_type_name(binder),
            member: name.into(),
        },
        span,
    ));
}

/// A nested type shares its container's declaration space with other types
/// and ordinary members (ECMA-334 2nd ed 10.3, Declarations, 17.2, Class
/// members, and 18.2, Struct members). Collect the types first so a collision
/// with an ordinary member points to that member in either source order.
fn check_nested_member_names(
    binder: &mut Binder,
    declaration: &TypeDecl,
    enclosing: &str,
    signatures: &mut ReservedSignatures,
    parameters: &alloc::collections::BTreeSet<Box<str>>,
) {
    let mut names = alloc::collections::BTreeMap::<&str, Option<bool>>::new();
    for name in parameters {
        names.insert(name, None);
    }
    for name in &signatures.partial_nested_names {
        names.insert(name, None);
    }
    for member in &declaration.members {
        let Member::NestedType(nested) = member else { continue };
        let (name, span, key) = match nested.as_ref() {
            NamespaceMember::Type(ty) => (&ty.name, ty.name_span, declared_type_name(ty)),
            NamespaceMember::Enum(ty) => (&ty.name, ty.name_span, ty.name.to_string()),
            NamespaceMember::Delegate(ty) => {
                (&ty.name, ty.name_span, crate::declaration::declared_delegate_name(ty))
            }
            NamespaceMember::Namespace(_) => continue,
        };
        names.insert(&**name, None);
        let ty = match nested.as_ref() {
            NamespaceMember::Type(ty) => Some(ty),
            _ => None,
        };
        let earlier = signatures.nested_types.entry(key.clone()).or_default();
        let standing =
            judge_declaration(binder, earlier, &mut signatures.earlier_unit_reports, enclosing, &key, ty);
        if standing == Standing::Repeated || (standing == Standing::First && parameters.contains(name)) {
            report_duplicate_member(binder, name, span);
        }
    }
    if names.is_empty() {
        return;
    }

    for member in &declaration.members {
        let mut check = |name: &str, span| {
            let Some(previous) = names.get_mut(name) else { return };
            // The ordinary check leaves methods and properties named
            // after a type parameter to this pass, which has the exact
            // name span. It still reports repeated field declarators.
            if parameters.contains(name) && matches!(member, Member::Method { .. } | Member::Property { .. }) {
                return report_duplicate_member(binder, name, span);
            }
            // Events with accessors bypass the ordinary check as well.
            if !matches!(member, Member::Event { .. }) {
                let method = matches!(member, Member::Method { .. });
                if let Some(only_methods) = previous {
                    *only_methods &= method;
                    if !*only_methods {
                        return;
                    }
                } else {
                    *previous = Some(method);
                }
            }
            report_duplicate_member(binder, name, span);
        };
        match member {
            Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                for declarator in declarators {
                    check(&declarator.name, declarator.span);
                }
            }
            Member::Method { name, name_span, explicit_interface: None, .. }
            | Member::Property { name, name_span, explicit_interface: None, .. }
            | Member::Event { name, name_span, explicit_interface: None, .. } => {
                check(name, *name_span);
            }
            _ => {}
        }
    }
}

fn escaped_current_type_name(binder: &Binder) -> Box<str> {
    binder.short_type_display_with(&binder.current_type_as_value(), IdentifierStyle::EscapeKeywords)
}

/// Judges one declaration of a type against the earlier ones of its name in the namespace or the
/// type `container`. `ty` is `None` for an enum and a delegate, which have no parts.
///
/// Declarations of one name, one number of type parameters and one kind are parts of one type as
/// soon as any of them has the modifier `partial`, and then each of them needs it (ECMA-334 4th ed
/// 17.1.4, Partial declarations). The model has collected every file, so an early declaration is
/// already judged by a later one's modifier.
fn judge_declaration(
    binder: &mut Binder,
    earlier: &mut SameName,
    earlier_unit_reports: &mut Vec<(usize, Diagnostic)>,
    container: &str,
    key: &str,
    ty: Option<&TypeDecl>,
) -> Standing {
    let part = ty.map(|ty| (ty, crate::symbols::NestedTypeKind::of(ty))).filter(|(_, kind)| {
        binder.model().partial_kinds.get(&qualified_type_name(container, key))
            .is_some_and(|kinds| kinds.contains(kind))
    });
    let Some((ty, kind)) = part else {
        return match earlier.first_is_part {
            None => {
                earlier.first_is_part = Some(false);
                Standing::First
            }
            Some(_) => Standing::Repeated,
        };
    };
    if !ty.modifiers.contains(&Modifier::Partial) {
        binder.report(Diagnostic::new(
            DiagnosticKind::MissingPartialModifier { name: ty.name.clone() },
            ty.name_span,
        ));
    }
    let has_part = earlier.parts.holds(kind);
    let stated = crate::partial_parts::StatedPart::of(binder, container, ty);
    for (unit, disagreement) in earlier.parts.add(stated) {
        if unit == binder.source_unit {
            binder.report(disagreement);
        } else {
            earlier_unit_reports.push((unit, disagreement));
        }
    }
    if has_part {
        return Standing::Part;
    }
    match earlier.first_is_part {
        None => {
            earlier.first_is_part = Some(true);
            Standing::First
        }
        Some(true) => {
            binder.report(Diagnostic::new(
                DiagnosticKind::PartialDeclarationsDifferentKinds { name: part_name(binder, ty) },
                ty.name_span,
            ));
            Standing::OtherKind
        }
        Some(false) => Standing::Repeated,
    }
}

/// The names of a declaration's type parameters.
pub(crate) fn type_parameter_names(ty: &TypeDecl) -> Vec<Box<str>> {
    ty.type_parameters.iter().map(|parameter| parameter.name.clone()).collect()
}

/// A part's name as a message quotes it: with the types around it, which are the binder's current
/// ones, with the names that this part gives its type parameters, and with an `@` where a name is a
/// keyword.
pub(crate) fn part_name(binder: &Binder, ty: &TypeDecl) -> Box<str> {
    let mut display = String::new();
    let container = binder.current_type_as_value();
    if !container.is_error() {
        display.push_str(&binder.short_type_display(&container));
        display.push('.');
    }
    display.push_str(&quoted_type_name(&ty.name, &type_parameter_names(ty)));
    let separators = ['.', '<', '>', ',', ' '];
    let mut escaped = String::new();
    for segment in display.split_inclusive(separators) {
        if lamella_syntax::token::Keyword::from_text(segment.trim_end_matches(separators)).is_some() {
            escaped.push('@');
        }
        escaped.push_str(segment);
    }
    escaped.into_boxed_str()
}

/// Each ordinary operator needs a unique signature in its class or struct
/// (ECMA-334 2nd ed 17.2, Class members, and 18.2, Struct members). The
/// method name distinguishes the token and its unary or binary use. Only
/// the operand types complete the signature (ECMA-334 2nd ed 17.9.1,
/// Unary operators, and 17.9.2, Binary operators).
fn check_operator_duplicates(
    binder: &mut Binder,
    declaration: &TypeDecl,
    seen: &mut Vec<DeclaredSignature>,
) {
    if !matches!(declaration.kind, TypeKind::Class | TypeKind::Struct)
        || !declaration.members.iter().any(|m| matches!(m, Member::Operator { .. }))
    {
        return;
    }
    let entered = binder.enter_type_signature(&binder.current_type_or_error());
    for member in &declaration.members {
        let Member::Operator { operator, operator_span, parameters, .. } = member else {
            continue;
        };
        if !valid_operator_arity(*operator, parameters.len()) {
            continue;
        }
        let name = operator.method_name(parameters.len());
        let signature = DeclaredSignature::bind(binder, name, &[], &[], parameters);
        if seen.contains(&signature) {
            let type_name = binder.short_type_display_with(
                &binder.current_type_as_value(), IdentifierStyle::EscapeKeywords,
            );
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateMethod { type_name, member: signature.name },
                *operator_span,
            ));
        } else {
            seen.push(signature);
        }
    }
    binder.exit_type_parameters(entered);
}

/// Each conversion in a class or struct needs a distinct source and target pair
/// (ECMA-334 2nd ed 17.2, Class members, and 18.2, Struct members). The return
/// type supplies the target. The implicit or explicit keyword has no part in
/// the signature (ECMA-334 2nd ed 17.9.3, Conversion operators).
fn check_conversion_duplicates(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    signatures: &mut ReservedSignatures,
) {
    // All parts contribute to the same declaration space (ECMA-334 4th ed
    // 17.2, Class members). To choose the diagnostic site, give precedence
    // to the group whose name appears first in any part. An ordinary method
    // named op_Explicit or op_Implicit can establish that order.
    let by_name = |name: &str| {
        [ConversionDirection::Implicit, ConversionDirection::Explicit]
            .into_iter()
            .find(|d| d.method_name() == name)
    };
    let mut conversions = Vec::new();
    for member in &declaration.members {
        if signatures.first_conversion_group.is_none() {
            signatures.first_conversion_group = match member {
                Member::ConversionOperator { direction, .. } => Some(*direction),
                Member::Method { name, explicit_interface: None, .. }
                | Member::Property { name, explicit_interface: None, .. }
                | Member::Event { name, explicit_interface: None, .. } => by_name(name),
                Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                    declarators.iter().find_map(|d| by_name(&d.name))
                }
                _ => None,
            };
        }
        if let Member::ConversionOperator { direction, parameters, target, .. } = member
            && let [parameter] = parameters.as_slice()
        {
            let second = Some(*direction) != signatures.first_conversion_group;
            conversions.push((second, &parameter.ty, target));
        }
    }
    if conversions.is_empty() {
        return;
    }
    conversions.sort_by_key(|(second, ..)| *second);

    // The definition supplies the type parameters in scope for the conversion
    // (ECMA-334 4th ed 25.1.1, Type parameters). The instance type supplies
    // the name shown in the diagnostic.
    let entered = binder.enter_type_signature(&declared_symbol(namespace, declaration));
    for (second, source, target) in conversions {
        let from = binder.quietly(|b| b.resolve_type_ref(source));
        let to = binder.quietly(|b| b.resolve_type_ref(target));
        if !binder.names_a_known_type(&from) || !binder.names_a_known_type(&to) {
            continue;
        }
        let site = (binder.source_unit, target.span);
        let previous = signatures.conversions.iter_mut().find(|s| s.source == from && s.target == to);
        let Some(previous) = previous else {
            signatures.conversions.push(ConversionSignature {
                source: from,
                target: to,
                second_group_site: second.then_some(site),
            });
            continue;
        };
        // If only the second group has this pair so far, a match in the
        // first group makes the earlier declaration a duplicate. Report
        // that site once, then report each new duplicate at its own site.
        let (unit, span) = if second {
            site
        } else {
            previous.second_group_site.take().unwrap_or(site)
        };
        let diagnostic = Diagnostic::new(
            DiagnosticKind::DuplicateConversion(escaped_current_type_name(binder)),
            span,
        );
        if unit == binder.source_unit {
            binder.report(diagnostic);
        } else {
            signatures.earlier_unit_reports.push((unit, diagnostic));
        }
    }
    binder.exit_type_parameters(entered);
}

fn is_accessor_name(name: &str) -> bool {
    ["get_", "set_", "add_", "remove_"].iter().any(|p| name.starts_with(p))
}

fn report_accessor_conflict(
    binder: &mut Binder,
    earlier: &mut Vec<(usize, Diagnostic)>,
    (unit, span): (usize, Span),
    member: Box<str>,
    method: bool,
) {
    let type_name = binder.short_type_display_with(
        &binder.current_type_as_value(), IdentifierStyle::EscapeKeywords,
    );
    let kind = if method {
        DiagnosticKind::ReservedAccessor { type_name, member }
    } else {
        DiagnosticKind::DuplicateMember { type_name, member }
    };
    let diagnostic = Diagnostic::new(kind, span);
    if unit == binder.source_unit {
        binder.report(diagnostic);
    } else {
        earlier.push((unit, diagnostic));
    }
}

// Check each new name against earlier parts, then check this part's
// reservations against all the names. Recording each simple name once
// avoids duplicate reports for nested types that differ only in arity.
fn check_reserved_accessor_names(
    binder: &mut Binder,
    declaration: &TypeDecl,
    signatures: &mut ReservedSignatures,
    first_new: usize,
    parameter_names: &alloc::collections::BTreeSet<Box<str>>,
) {
    let (earlier, current) = signatures.reserved.split_at(first_new);
    let mut report = |signature: &DeclaredSignature, site| {
        report_accessor_conflict(
            binder, &mut signatures.earlier_unit_reports, site, signature.name.clone(), false,
        );
    };
    let mut declare = |name: &str| {
        // A matching type parameter already accounts for the accessor.
        if is_accessor_name(name) && !parameter_names.contains(name)
            && signatures.non_method_names.insert(name.into())
        {
            for (signature, site) in earlier {
                if &*signature.name == name {
                    report(signature, *site);
                }
            }
        }
    };
    for member in &declaration.members {
        match member {
            Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                for declarator in declarators {
                    declare(&declarator.name);
                }
            }
            Member::Property { name, explicit_interface: None, .. }
            | Member::Event { name, explicit_interface: None, .. } => declare(name),
            Member::NestedType(nested) => {
                if let Some((name, _)) = nested_type_name_span(nested) {
                    declare(name);
                }
            }
            _ => {}
        }
    }
    for (signature, site) in current {
        if signatures.non_method_names.contains(&signature.name) {
            report(signature, *site);
        }
    }
}

/// Checks methods against the signatures reserved in the same type (ECMA-334
/// 2nd ed 17.2.7, Reserved member names). CS0082 points to the accessor even
/// when the conflicting method comes later. A collision with the destructor's
/// Finalize signature gets CS0111 at the later declaration (ECMA-334 2nd ed
/// 17.2.7.4, Member Names Reserved for Destructors).
fn check_reserved_member_signatures(
    binder: &mut Binder,
    declaration: &TypeDecl,
    signatures: &mut ReservedSignatures,
    parameter_names: &alloc::collections::BTreeSet<Box<str>>,
) {
    // The type definition supplies the parameters in scope. The constructed
    // type supplies the arguments shown in the diagnostic.
    let entered = binder.enter_type_signature(&binder.current_type_or_error());
    let first_new = signatures.reserved.len();
    let mut pending = Vec::new();
    for member in &declaration.members {
        if binder.language_version() >= LanguageVersion::CSharp8 && !parameter_names.is_empty() {
            let generated = match member {
                Member::Destructor { name_span, .. } => Some(("Finalize", *name_span)),
                Member::Operator { operator, operator_span, parameters, .. }
                    if valid_operator_arity(*operator, parameters.len()) => {
                        Some((operator.method_name(parameters.len()), *operator_span))
                    }
                Member::ConversionOperator { direction, target, .. } => {
                    Some((direction.method_name(), target.span))
                }
                _ => None,
            };
            if let Some((name, span)) = generated && parameter_names.contains(name) {
                report_duplicate_member(binder, name, span);
            }
        }
        let is_method = match member {
            Member::Destructor { name_span, .. } if declaration.kind == TypeKind::Class => {
                let signature = DeclaredSignature::bind(binder, "Finalize", &[], &[], &[]);
                pending.push((signature, *name_span));
                false
            }
            Member::Method {
                name,
                name_span,
                type_parameters,
                constraints,
                parameters,
                explicit_interface: None,
                ..
            } => {
                if &**name != "Finalize" && !is_accessor_name(name) {
                    continue;
                }
                let mut signature = DeclaredSignature::bind(
                    binder, name, type_parameters, constraints, parameters,
                );
                // Method signatures include the type parameter count (ECMA-334
                // 4th ed 10.6, Signatures and overloading). From C# 8 the
                // accessor check ignores that count. Bind the parameters
                // first so a method type parameter keeps its own identity.
                if binder.language_version() >= LanguageVersion::CSharp8 && &**name != "Finalize" {
                    signature.slots.clear();
                }
                pending.push((signature, *name_span));
                true
            }
            _ => {
                reserve_accessor_signatures(binder, member, &mut pending, parameter_names);
                false
            }
        };
        let (same_kind, other_kind) = if is_method {
            (&mut signatures.declared, &signatures.reserved)
        } else {
            (&mut signatures.reserved, &signatures.declared)
        };
        for (signature, span) in pending.drain(..) {
            if same_kind.iter().any(|(s, _)| *s == signature) {
                continue;
            }
            let site = (binder.source_unit, span);
            if let Some((_, other_site)) = other_kind.iter().find(|(s, _)| *s == signature) {
                let member = signature.name.clone();
                if &*member == "Finalize" {
                    let type_name = escaped_current_type_name(binder);
                    binder.report(Diagnostic::new(
                        DiagnosticKind::DuplicateMethod { type_name, member },
                        span,
                    ));
                } else {
                    let accessor = if is_method { *other_site } else { site };
                    report_accessor_conflict(
                        binder, &mut signatures.earlier_unit_reports, accessor, member, true,
                    );
                }
            }
            same_kind.push((signature, site));
        }
    }
    if binder.language_version() >= LanguageVersion::CSharp8 {
        check_reserved_accessor_names(binder, declaration, signatures, first_new, parameter_names);
    }
    binder.exit_type_parameters(entered);
}

/// Both signatures are reserved even if one accessor is absent (ECMA-334
/// 2nd ed 17.2.7.1, Member Names Reserved for Properties, and 17.2.7.3,
/// Member Names Reserved for Indexers). Each event reserves add and remove
/// with the event's delegate type (ECMA-334 2nd ed 17.2.7.2, Member Names
/// Reserved for Events).
fn reserve_accessor_signatures(
    binder: &mut Binder,
    member: &Member,
    pending: &mut Vec<(DeclaredSignature, Span)>,
    parameter_names: &alloc::collections::BTreeSet<Box<str>>,
) {
    // IndexerName replaces the default name Item (C# 3.0 spec, 17.5.2.1,
    // The IndexerName attribute). ECMA-334 2nd and 4th editions do not
    // mention the attribute. Only sections that apply to the indexer can
    // rename it (ECMA-334 2nd ed 24.2, Attribute specification).
    fn indexer_name(binder: &mut Binder, attributes: &[AttributeSection]) -> String {
        use crate::bound::AttributeValue;
        use lamella_syntax::ast::Literal;

        for section in attributes {
            if AttributeTarget::for_section(section, &[AttributeTarget::Property]).is_none() {
                continue;
            }
            let enclosing = binder.current_type_as_value();
            let class = named_symbol("System.Runtime.CompilerServices", "IndexerNameAttribute");
            for attribute in &section.attributes {
                if let Some(bound) = binder.bind_attribute(Some(&enclosing), attribute)
                    && bound.class == class
                    && let [AttributeValue::Constant(Literal::String(units))] = &bound.fixed[..]
                    && let Ok(value) = String::from_utf16(units)
                {
                    return value;
                }
            }
        }
        String::from("Item")
    }

    let mut reserve = |binder: &mut Binder, prefix: &str, name: &str, parameters, span, present: bool| {
        let signature = DeclaredSignature {
            name: accessor_name(prefix, name).into(),
            slots: Vec::new(),
            parameters,
        };
        // Even a missing accessor reserves its signature (ECMA-334
        // 4th ed 17.2.7.1, Member names reserved for properties).
        if present && binder.language_version() >= LanguageVersion::CSharp8
            && parameter_names.contains(&signature.name)
        {
            report_duplicate_member(binder, &signature.name, span);
        }
        pending.push((signature, span));
    };
    let indexer;
    let (name, indices, ty, getter, setter, name_span) = match member {
        Member::Property {
            name, ty, getter, setter, name_span, explicit_interface: None, ..
        } => (&**name, Vec::new(), ty, getter, setter, name_span),
        Member::Indexer {
            attributes, parameters, ty, getter, setter, name_span, explicit_interface: None, ..
        } => {
            indexer = indexer_name(binder, attributes);
            // The language reserves Item separately from the accessor
            // signatures (C# 4.0 spec, 10.3.9.3, Member names reserved
            // for indexers).
            let reserved = if binder.language_version() >= LanguageVersion::CSharp8 {
                indexer.as_str()
            } else {
                "Item"
            };
            if binder.language_version() >= LanguageVersion::CSharp4 && parameter_names.contains(reserved) {
                report_duplicate_member(binder, reserved, *name_span);
            }
            let indices = parameters.iter()
                .map(|p| binder.canonicalize(&parameter_symbol(p)))
                .collect();
            (indexer.as_str(), indices, ty, getter, setter, name_span)
        }
        Member::EventField { ty, declarators, .. } => {
            let handler = binder.canonicalize(&bind_type(ty));
            for event in declarators {
                for prefix in ["add_", "remove_"] {
                    reserve(binder, prefix, &event.name, alloc::vec![handler.clone()], event.span, true);
                }
            }
            return;
        }
        Member::Event {
            name, ty, adder, remover, name_span, explicit_interface: None, ..
        } => {
            let handler = binder.canonicalize(&bind_type(ty));
            for (prefix, accessor) in [("add_", adder), ("remove_", remover)] {
                let span = accessor.as_ref().map_or(*name_span, |a| a.keyword_span);
                reserve(binder, prefix, name, alloc::vec![handler.clone()], span, accessor.is_some());
            }
            return;
        }
        _ => return,
    };
    let get_span = getter.as_ref().map_or(*name_span, |a| {
        use lamella_syntax::ast::StmtKind;

        // For a synthesized getter the accessor and its block both start
        // at the arrow. Point to the expression, including a leading ref
        // or throw. A written get has its own keyword before the body.
        if let Some(body) = &a.body
            && body.span.start == a.keyword_span.start
            && let StmtKind::Block(statements) = &body.kind
            && let [statement] = statements.as_slice()
        {
            return match &statement.kind {
                StmtKind::Return(Some(expression)) => expression.span,
                _ => statement.span,
            };
        }
        a.keyword_span
    });
    let set_span = setter.as_ref().map_or(*name_span, |a| a.keyword_span);
    reserve(binder, "get_", name, indices.clone(), get_span, getter.is_some());
    // A ref return still reserves a setter that takes the variable's
    // type by value (ECMA-334 7th ed 15.3.10.2, Member names reserved
    // for properties, and 15.3.10.4, Member names reserved for indexers).
    let value_type = match &ty.kind {
        TypeRefKind::ByRef { referent, .. } => referent.as_ref(),
        _ => ty,
    };
    let mut parameters = indices;
    parameters.push(binder.canonicalize(&bind_type(value_type)));
    reserve(binder, "set_", name, parameters, set_span, setter.is_some());
}

/// An explicit implementation must name a listed interface or one of its base
/// interfaces (ECMA-334 2nd ed 20.4.1, Explicit interface member implementations).
/// Inheriting an implementation from a base class does not permit replacing it
/// without listing the interface again (20.4.4, Interface re-implementation).
pub(crate) fn check_explicit_member_headers(
    binder: &mut Binder,
    declaration: &TypeDecl,
    declaring: &TypeSymbol,
    interfaces: &[TypeSymbol],
) {
    for member in &declaration.members {
        let (qualifier, name) = match member {
            Member::Method { explicit_interface: Some(q), name, .. }
            | Member::Property { explicit_interface: Some(q), name, .. }
            | Member::Event { explicit_interface: Some(q), name, .. } => (q, &**name),
            Member::Indexer { explicit_interface: Some(q), .. } => (q, "this"),
            _ => continue,
        };
        let interface = binder.resolve_type_ref(qualifier);
        if interfaces.contains(&interface) {
            continue;
        }
        let is_interface = binder.model().get_by_symbol(&interface)
            .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface);
        let style = IdentifierStyle::EscapeKeywords;
        let error = if is_interface {
            let interface = binder.short_type_display_with(&interface, style);
            let owner = alloc::format!("{}.{interface}", binder.short_type_display_with(declaring, style));
            let member = match member {
                Member::Method { type_parameters, constraints, parameters, .. } => {
                    diagnostic_method_signature_with(
                        binder, &owner, name, type_parameters, constraints, parameters, style,
                    )
                }
                Member::Indexer { parameters, .. } => {
                    let arguments = diagnostic_parameter_list_with(binder, parameters, style);
                    alloc::format!("{owner}.this[{arguments}]").into()
                }
                _ => alloc::format!("{owner}.{name}").into(),
            };
            DiagnosticKind::ExplicitInterfaceNotImplemented { member, interface }
        } else {
            let ty = if interface.is_error() { bind_type(qualifier) } else { interface };
            DiagnosticKind::ExplicitQualifierNotInterface(binder.short_type_display_with(&ty, style))
        };
        binder.report(Diagnostic::new(error, qualifier.span));
    }
}

/// Check each explicit declaration against the interface that declares the
/// method, even if a public method supplies the implementation (ECMA-334
/// 2nd ed 20.4.1, Explicit interface member implementations). The parameter
/// types and passing modes select the overload (10.6, Signatures and
/// overloading). Its return type must also match (20.4.2, Interface mapping).
fn validate_explicit_method_signature(
    binder: &mut Binder,
    interface: &TypeSymbol,
    name: &str,
    parameters: &[Parameter],
    type_parameters: &[TypeParameter],
    return_type: &TypeRef,
    is_static: bool,
    span: Span,
) {
    let Some(info) = binder.model().get_by_symbol(interface) else { return };
    if info.kind != crate::symbols::TypeKind::Interface
        || info.undecodable_members.iter().any(|member| &**member == name)
    {
        return;
    }
    let slots = binder.method_type_parameters(type_parameters);
    let types: Vec<_> = parameters.iter().map(|p| binder.canonicalize(&parameter_symbol(p))).collect();
    let result = binder.canonicalize(&bind_type(return_type));
    let modes = parameter_modes(parameters);
    let style = IdentifierStyle::EscapeKeywords;
    let mut matching = None;
    let mut required = None;
    for method in info.methods_named(name) {
        if method.is_accessor || method.is_operator || method.is_static != is_static
            || !crate::symbols::same_parameter_list(&method.parameters, &method.type_parameters, &types, &slots)
            || method.signature_parameter_modes().ne(modes.iter().copied())
        {
            continue;
        }
        if method.return_type.same_signature_type(&result, &method.type_parameters, &slots) {
            matching = Some(method);
            break;
        }
        required.get_or_insert_with(|| binder.short_type_display_with(&method.return_type, style));
    }
    if let Some(method) = matching {
        if let Some(error) = check_explicit_parameter_array(
            binder, interface, method, parameters, &types, &slots, span,
        ) {
            binder.report(error);
        }
        return;
    }

    let accessor = if required.is_none() && slots.is_empty()
        && modes.iter().all(|mode| *mode == crate::symbols::ParameterMode::Value)
    {
        crate::bound::explicit_method_accessor(&info, name, &types, is_static)
    } else {
        None
    };
    let declaring = escaped_current_type_name(binder);
    let names: Vec<_> = type_parameters.iter().map(|p| p.name.clone()).collect();
    let method = quoted_type_name(name, &names);
    let arguments = diagnostic_parameter_list_with(binder, parameters, style);
    let member = alloc::format!("{declaring}.{method}({arguments})").into();
    let error = match (required, accessor) {
        (Some(return_type), _) => {
            let interface = binder.short_type_display_with(interface, style);
            DiagnosticKind::ExplicitMethodReturnType {
                member,
                interface_member: alloc::format!("{interface}.{method}({arguments})").into(),
                return_type,
            }
        }
        (None, Some((accessor, ty))) => {
            let interface = binder.short_type_display_with(interface, style);
            let interface_member = alloc::format!("{interface}.{accessor}").into();
            if ty.same_signature_type(&result, &[], &[]) {
                DiagnosticKind::ExplicitMethodForAccessor { member, interface_member }
            } else {
                DiagnosticKind::ExplicitMethodReturnType {
                    member,
                    interface_member,
                    return_type: binder.short_type_display_with(&ty, style),
                }
            }
        }
        (None, None) => DiagnosticKind::ExplicitMethodNotInInterface { member },
    };
    binder.report(Diagnostic::new(error, span));
}

/// Check the parameter array after the signature has selected the interface
/// member. An explicit implementation may omit `params`, but adding it is
/// an error in C# 2 and again from C# 5 (ECMA-334 4th ed 20.4.1 and
/// 5th ed 18.6.2, Explicit interface member implementations).
pub(crate) fn check_explicit_parameter_array(
    binder: &Binder,
    interface: &TypeSymbol,
    target: &crate::symbols::MethodSymbol,
    parameters: &[Parameter],
    types: &[TypeSymbol],
    slots: &[TypeParameterSymbol],
    span: Span,
) -> Option<Diagnostic> {
    if target.is_params || parameters.last()?.modifier != Some(ParameterModifier::Params) {
        return None;
    }
    // These versions exclude `params` from the signature and impose no
    // separate restriction (ECMA-334 2nd ed 10.6, C# 3.0 spec, 3.6, and
    // C# 4.0 spec, 3.6, Signatures and overloading).
    if matches!(
        binder.language_version(),
        LanguageVersion::CSharp1 | LanguageVersion::CSharp3 | LanguageVersion::CSharp4
    ) {
        return None;
    }

    let style = IdentifierStyle::EscapeKeywords;
    let declaring = binder.short_type_display_with(&binder.current_type_as_value(), style);
    let interface = binder.short_type_display_with(interface, style);
    let signature = |types: &[TypeSymbol], slots: &[TypeParameterSymbol], with_params: bool| {
        let mut list = String::new();
        // Use the written parameter count to exclude the setter's extra
        // value parameter (ECMA-334 2nd ed 17.8, Indexers).
        for (index, (parameter, ty)) in parameters.iter().zip(types).enumerate() {
            if index != 0 {
                list.push_str(", ");
            }
            let ty = match (ty, &parameter.modifier) {
                (TypeSymbol::ByRef(inner), Some(ParameterModifier::Out)) => {
                    list.push_str("out ");
                    inner
                }
                _ => ty,
            };
            if with_params && index + 1 == parameters.len() {
                list.push_str("params ");
            }
            list.push_str(&binder.short_type_display_with(ty, style));
        }
        if target.is_accessor {
            return alloc::format!("{interface}.this[{list}]");
        }
        let names = slots.iter().map(|p| style.identifier(&p.name).into_owned().into_boxed_str())
            .collect::<Vec<_>>();
        let name = quoted_type_name(&style.identifier(&target.name), &names);
        alloc::format!("{interface}.{name}({list})")
    };
    let member = alloc::format!("{declaring}.{}", signature(types, slots, true)).into();
    let interface_member = signature(&target.parameters, &target.type_parameters, false).into();
    Some(Diagnostic::new(
        DiagnosticKind::ExplicitImplementationAddsParams { member, interface_member },
        span,
    ))
}

/// One member of a type, as the cross-part duplicate check compares them: a name that does not
/// overload, or a signature that does.
enum PartMember {
    /// A field, property or event: a name in the space where nothing overloads (10.3).
    Name(Box<str>, Span),
    /// A method or constructor and the location of its declaration.
    Signature(DeclaredSignature, Span),
}

struct DeclaredSignature {
    name: Box<str>,
    slots: Vec<TypeParameterSymbol>,
    parameters: Vec<TypeSymbol>,
}

impl DeclaredSignature {
    fn bind(
        binder: &mut Binder,
        name: &str,
        type_parameters: &[TypeParameter],
        constraints: &[TypeParameterConstraintClause],
        parameters: &[Parameter],
    ) -> Self {
        let slots = binder.method_type_parameters(type_parameters);
        let entered = binder.enter_type_parameters(type_parameters, constraints);
        let parameters = parameters.iter()
            .map(|p| binder.canonicalize_parameter_type(&parameter_symbol(p), p.receiver.is_some()))
            .collect();
        binder.exit_type_parameters(entered);
        Self { name: name.into(), slots, parameters }
    }
}

impl PartialEq for DeclaredSignature {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && crate::symbols::same_parameter_list(
            &self.parameters, &self.slots, &other.parameters, &other.slots,
        )
    }
}

/// The members one declaration contributes to its type's declaration space, for the CROSS-PART
/// duplicate check.
///
fn part_members(binder: &mut Binder, declaration: &TypeDecl) -> Vec<PartMember> {
    let mut members = Vec::new();
    let mut has_finalizer = false;
    for member in &declaration.members {
        match member {
            Member::Field { declarators, .. } => {
                for declarator in declarators {
                    members.push(PartMember::Name(declarator.name.clone(), declarator.span));
                }
            }
            Member::Property {
                name,
                span,
                explicit_interface: None,
                ..
            } => members.push(PartMember::Name(name.clone(), *span)),
            Member::EventField { declarators, .. } => {
                for declarator in declarators {
                    members.push(PartMember::Name(declarator.name.clone(), declarator.span));
                }
            }
            Member::Method {
                name,
                parameters,
                type_parameters,
                constraints,
                name_span,
                explicit_interface: None,
                ..
            } => {
                let signature = DeclaredSignature::bind(binder, name, type_parameters, constraints, parameters);
                members.push(PartMember::Signature(signature, *name_span));
            }
            Member::Constructor {
                modifiers,
                parameters,
                span,
                ..
            } if !modifiers.iter().any(|m| matches!(m, Modifier::Static)) => {
                let signature = DeclaredSignature::bind(binder, &declaration.name, &[], &[], parameters);
                members.push(PartMember::Signature(signature, *span));
            }
            Member::Destructor { name_span, .. } if !has_finalizer => {
                // The first finalizer in this part can duplicate one in an earlier part
                // (ECMA-334 4th ed 17.2, Class members). The declaration check reports
                // every subsequent finalizer within this part.
                has_finalizer = true;
                let name = alloc::format!("~{}", declaration.name);
                let signature = DeclaredSignature::bind(binder, &name, &[], &[], &[]);
                members.push(PartMember::Signature(signature, *name_span));
            }
            _ => {}
        }
    }
    members
}

/// The name csc quotes for a type in a partial-declaration diagnostic: `W` for a non-generic one
/// and `W<T>` for a generic one, with the parameters as DECLARED.
///
/// [`quote_candidate`] alone cannot serve: it exists for CS0305, where the type is generic by
/// construction, so it always writes the angle brackets and a non-generic type comes out `W<>` --
/// a spelling that names nothing.
fn quoted_type_name(name: &str, type_parameters: &[Box<str>]) -> Box<str> {
    if type_parameters.is_empty() {
        return Box::from(name);
    }
    quote_candidate(name, type_parameters.len(), type_parameters)
}

/// The accessibility a declaration's modifiers STATE, or `None` when they state none. Distinct
/// from `accessibility_of`, which answers what the accessibility IS and so cannot tell an omitted
/// modifier from a written `private` -- the difference 17.1.4 turns on.
pub(crate) fn written_accessibility(modifiers: &[Modifier]) -> Option<Accessibility> {
    let mut stated: Option<Accessibility> = None;
    for modifier in modifiers {
        let one = match modifier {
            Modifier::Public => Accessibility::Public,
            Modifier::Private => Accessibility::Private,
            Modifier::Internal => Accessibility::Internal,
            Modifier::Protected => Accessibility::Protected,
            _ => continue,
        };
        stated = Some(match (stated, one) {
            (Some(Accessibility::Protected), Accessibility::Internal)
            | (Some(Accessibility::Internal), Accessibility::Protected) => {
                Accessibility::ProtectedInternal
            }
            (_, one) => one,
        });
    }
    stated
}

/// CS0017: a program declares more than one entry point when two or more of its types have a
/// valid `static Main` (10.1). lcsc has no `/main` selector, so any second entry point is an error.
/// The CLI's RESTRICTED TYPES, by the simple name csc quotes in the message.
///
/// A value of one of these carries a managed pointer into the frame that created it, so it must
/// never outlive that frame. The language enforces that by PLACEMENT rather than by analysis:
/// a local and a by-value parameter are legal (both die with the frame), and returning one,
/// storing it in a field or an array element, or passing it by reference are each refused --
/// those are the four ways out. `System.RuntimeArgumentHandle` is restricted for the same reason
/// even though it is not itself a pointer: it names a frame's argument list.
///
/// Matched on the LAST segment so `TypedReference`, `System.TypedReference` and a `using`-aliased
/// spelling all resolve alike. That over-matches a user type of the same simple name in another
/// namespace; the tighter form wants the resolved symbol, and this position runs before the
/// member's type is bound.
pub(crate) fn restricted_type_name(ty: &TypeRef) -> Option<&'static str> {
    let TypeRefKind::Name(parts) = &ty.kind else {
        return None;
    };
    restricted_name(parts.last().map(alloc_str)?)
}

fn restricted_name(name: &str) -> Option<&'static str> {
    match name {
        "TypedReference" => Some("TypedReference"),
        "ArgIterator" => Some("ArgIterator"),
        "RuntimeArgumentHandle" => Some("RuntimeArgumentHandle"),
        _ => None,
    }
}

/// `&Box<str>` -> `&str`, so the match above reads as string literals.
fn alloc_str(part: &Box<str>) -> &str {
    part
}

/// The type an ARRAY's element names that may not BE an array element, at any nesting depth --
/// `TypedReference[][]` is refused the same as `TypedReference[]`.
///
/// **TWO FAMILIES, ONE ANSWER, AND THAT IS THE POINT.** The three restricted types are matched
/// by NAME; a `ref struct` (C# 7.2) cannot be, because being by-ref-like is a property of the
/// resolved type rather than of its spelling. They are asked together here because the RULE is
/// the same one -- the doc on [`restricted_type_name`] gives the reason, that such a value never
/// outlives its frame, and storing it in an array element is one of the four ways out.
///
/// Answering both here rather than at the call sites is what makes the new family reach every
/// position: there are four (a parameter, a delegate's return, a member's return or indexer, and
/// a local), they all already ask this one function, and a rule added beside them instead would
/// have landed in whichever subset the repro happened to exercise.
pub(crate) fn restricted_array_element(binder: &Binder, ty: &TypeRef) -> Option<Box<str>> {
    let TypeRefKind::Array { element, .. } = &ty.kind else {
        return None;
    };
    if let Some(name) = restricted_type_name(element) {
        return Some(name.into());
    }
    let bound = binder.canonicalize(&bind_type(element));
    if binder.type_is_by_ref_like(&bound) {
        return Some(bound.to_string().into());
    }
    restricted_array_element(binder, element)
}

/// Checks arrays and the `ref` and `out` modes. The binder checks `in` in
/// [`report_restricted_input`] when the parameter's type names are in scope.
fn report_restricted_parameter(binder: &mut Binder, parameter: &Parameter) {
    if matches!(
        parameter.modifier,
        Some(ParameterModifier::Ref | ParameterModifier::Out)
    ) {
        if parameter.receiver.is_some() {
            if let TypeSymbol::Named(parts) = binder.canonicalize(&bind_type(&parameter.ty))
                && let [namespace, name] = parts.as_ref()
                && namespace.as_ref() == "System"
                && matches!(name.as_ref(), "TypedReference" | "ArgIterator" | "RuntimeArgumentHandle")
            {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RestrictedTypeByReference { ty: name.clone() },
                    parameter.span,
                ));
            }
        } else if let Some(name) = restricted_type_name(&parameter.ty) {
            binder.report(Diagnostic::new(
                DiagnosticKind::RestrictedTypeByReference { ty: name.into() },
                parameter.ty.span,
            ));
        }
    }
    if let Some(name) = restricted_array_element(binder, &parameter.ty) {
        binder.report(Diagnostic::new(
            DiagnosticKind::RestrictedTypeArrayElement { ty: name.clone() },
            parameter.ty.span,
        ));
    }
}

/// An input parameter is a reference variable (ECMA-334 7th ed 9.2.8,
/// Input parameters). A parameter cannot combine the by-ref and typed
/// reference conventions (ECMA-335 1st ed I.11.4.1.5.4, Parameter Interactions).
fn report_restricted_input(binder: &mut Binder, parameter: &Parameter) {
    if parameter.modifier == Some(ParameterModifier::In)
        && let TypeSymbol::Named(parts) = binder.canonicalize(&bind_type(&parameter.ty))
        && let [namespace, name] = parts.as_ref()
        && &**namespace == "System"
        && let Some(name) = restricted_name(name)
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::RestrictedTypeByReference { ty: name.into() },
            parameter.span,
        ));
    }
}

/// The whole-program entry-point rules: `CS0017` for more than one, `CS5001` for none where one is
/// required. Both are conditions on the FINISHED model, so both belong here rather than at any
/// declaration site.
///
/// **ONE FUNCTION FOR THREE CALLERS, AND THE SPLIT IS WHY IT IS ONE.** The `CS0017` half had two
/// implementations -- this helper and an inline copy in the multi-unit path -- so the target rule
/// below would have reached whichever one the next reader happened to edit. Extracting it makes
/// "every bind checks its entry points the same way" true by construction.
///
/// **`CS5001` NEEDS AN EXPLICIT EXECUTABLE TARGET AND `CS0017` DOES NOT**, which is the one
/// asymmetry here and it is not arbitrary:
///
/// ```text
///     /target:library, two Mains     csc OK      -- a library has no entry point to be ambiguous
///     /target:library, no Main       csc OK      -- nor one to be missing
///     /target:exe,     no Main       csc CS5001
///     no /target:,     two Mains     csc CS0017  -- csc defaults to exe, and the inference
///                                                   agrees: two Mains is an executable either way
/// ```
///
/// So `CS0017` fires wherever an executable is being produced -- asked for, or inferred -- and
/// `CS5001` only where one was ASKED for. An inferred kind cannot demand what it read off the
/// sources: [`OutputKind::Inferred`] with no `Main` is a library, and a library is not missing
/// anything.
fn entry_point_diagnostics(model: &Model, target: OutputKind) -> Vec<Diagnostic> {
    let mut into = Vec::new();
    let count = model.entry_point_count();
    let produces_executable = match target {
        OutputKind::Executable => true,
        OutputKind::Library => false,
        OutputKind::Inferred => count > 0,
    };
    let at = lamella_syntax::span::Span::new(0, 0);
    if produces_executable && count > 1 {
        into.push(Diagnostic::new(DiagnosticKind::MultipleEntryPoints, at));
    }
    if matches!(target, OutputKind::Executable) && count == 0 {
        into.push(Diagnostic::new(DiagnosticKind::NoEntryPoint, at));
    }
    into
}


/// Binds several compilation units as ONE program (a multi-file compilation, 16.1):
/// every unit's declared types enter one model first -- so each file names the others'
/// types -- then each unit's bodies are bound against the whole. Returns one diagnostic
/// list per unit, in order, so a driver attributes each to its own source file.
#[must_use]
pub fn bind_compilation_units_with_references(
    units: &[CompilationUnit],
    references: &[Assembly],
) -> Vec<Vec<Diagnostic>> {
    bind_compilation_units_with_references_and_options(units, references, false)
}

/// Like [`bind_compilation_units_with_references`], but told whether the driver's command line
/// OMITTED `/unsafe` -- the multi-unit twin of
/// [`bind_compilation_unit_with_references_and_options`].
///
/// `/unsafe` is a capability boundary rather than a style flag, so it is enforced over the whole
/// compilation: every unit is bound with the same policy, and CS0227 does not depend on how many
/// source files a program is spread across.
#[must_use]
pub fn bind_compilation_units_with_references_and_options(
    units: &[CompilationUnit],
    references: &[Assembly],
    unsafe_option_missing: bool,
) -> Vec<Vec<Diagnostic>> {
    bind_compilation_units_with_options(
        units,
        references,
        BindOptions {
            unsafe_option_missing,
            ..BindOptions::default()
        },
    )
}

/// Binds every unit of a multi-file compilation against `references` under `options`.
///
/// **THE DIALECT REACHES THIS PATH, AND FOR MOST OF GENERICS' LIFE IT DID NOT.** `/langversion` was
/// read into a local in the driver's multi-source arm and never passed on, so a program that
/// compiled as C# 2 in one file drew `CS8022` the moment a second file joined it -- which is every
/// real program, because the entry point usually lives in its own. `rustc` reported the dead local
/// on every build; the warning is not a substitute for the option arriving. See [`BindOptions`].
#[must_use]
pub fn bind_compilation_units_with_options(
    units: &[CompilationUnit],
    references: &[Assembly],
    options: BindOptions<'_>,
) -> Vec<Vec<Diagnostic>> {
    let model = load_references(references, options.compiling_assembly);
    bind_compilation_units_with_reference_model(units, model, options)
}

/// [`bind_compilation_units_with_options`] over references a caller has already loaded with
/// [`load_references`] -- the multi-unit twin of [`bind_compilation_unit_with_reference_model`],
/// and `model` holds the same thing: the references alone, loaded under
/// `options.compiling_assembly`.
#[must_use]
pub fn bind_compilation_units_with_reference_model(
    units: &[CompilationUnit],
    model: Model,
    options: BindOptions<'_>,
) -> Vec<Vec<Diagnostic>> {
    bind_units_and_generated_types(units, model, options).0
}

/// Bind all files against one model and return their shared definitions in
/// discovery order alongside the diagnostics for each file.
#[must_use]
pub fn bind_units_and_generated_types(
    units: &[CompilationUnit],
    mut model: Model,
    options: BindOptions<'_>,
) -> (Vec<Vec<Diagnostic>>, crate::symbols::GeneratedTypes) {
    let trimmed = crate::top_level::without_later_top_level_statements(units);
    let (units, several_units) = match &trimmed {
        Some((kept, reports)) => (kept.as_slice(), reports.clone()),
        None => (units, Vec::new()),
    };
    for unit in units {
        collect_into(&mut model, unit);
    }
    let target = options.target;
    let mut binder = Binder::with_model(model);
    binder.set_language_version(options.language_version);
    qualify_compilation_signatures(&mut binder, units);
    resolve_constants_with_options(&mut binder, units, options);
    declare_top_level_statements(&mut binder, units);
    let mut declared_types: DeclaredTypes = DeclaredTypes::new();
    let mut per_unit: Vec<Vec<Diagnostic>> = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            binder.set_source_unit(index);
            bind_unit(&mut binder, unit, &mut declared_types);
            binder.settle_unit_fields();
            binder.take_diagnostics()
        })
        .collect();
    for (unit, warning) in binder.unused_field_warnings() {
        per_unit[unit].push(warning);
    }
    for namespace in declared_types.into_values() {
        for (unit, diagnostic) in namespace.earlier_unit_reports {
            per_unit[unit].push(diagnostic);
        }
        for signatures in namespace.partial_reservations.into_values() {
            for (unit, diagnostic) in signatures.earlier_unit_reports {
                per_unit[unit].push(diagnostic);
            }
        }
    }
    let (entry_points, top_level) = program_entry_point_reports(binder.model(), units, target);
    if let Some(first) = per_unit.first_mut() {
        first.extend(entry_points);
    }
    withhold_body_diagnostics_after_declaration_error(&mut per_unit);
    let mut reports = several_units;
    reports.extend(top_level);
    attach_top_level_reports(&mut per_unit, reports);
    withhold_emission_diagnostics_after_language_error(&mut per_unit);
    (per_unit, binder.model().generated_types().to_vec())
}

/// Return program-wide diagnostics separately from those with a source location.
/// An explicit choice takes precedence over the implicit entry point.
fn program_entry_point_reports(
    model: &Model,
    units: &[CompilationUnit],
    target: OutputKind,
) -> (Vec<Diagnostic>, Vec<(usize, Diagnostic)>) {
    if let Some(name) = model.entry_request() {
        return (Vec::new(), selected_entry_reports(model, units, name));
    }
    match crate::top_level::top_level_entry_point_diagnostics(units, target) {
        Some(reports) => (Vec::new(), reports),
        None => (entry_point_diagnostics(model, target), Vec::new()),
    }
}

/// Collects every part of the named type before deciding whether its Main is
/// unique (ECMA-334 2nd ed 10.1, Application startup).
fn selected_entry_reports(
    model: &Model,
    units: &[CompilationUnit],
    name: &str,
) -> Vec<(usize, Diagnostic)> {
    let mut owner = None;
    let mut invalid = None;
    let mut candidates = EntryCandidates::default();
    // Each class or struct can have only one qualifying Main, even when the
    // driver selects another type (ECMA-334 2nd ed 10.1, Application startup).
    // From C# 5 only the selected type needs an unambiguous entry point
    // (ECMA-334 5th ed 8.1, Application startup).
    let check_others = model.language_version < LanguageVersion::CSharp5;
    let mut others = alloc::collections::BTreeMap::<String, EntryCandidates>::new();
    for (unit, source) in units.iter().enumerate() {
        for member in &source.members {
            visit_entry_types(member, "", false, &mut |namespace, simple, span, declaration| {
                let qualified = qualified_type_name(namespace, simple);
                if qualified != name {
                    if check_others && let Some(ty) = declaration {
                        others.entry(qualified).or_default().add_part(model, unit, namespace, ty);
                    }
                    return;
                }
                let Some(declaration) = declaration else {
                    invalid.get_or_insert((unit, span, simple.to_string()));
                    return;
                };
                owner.get_or_insert((unit, span, simple.to_string()));
                candidates.add_part(model, unit, namespace, declaration);
            });
        }
    }
    let mut reports = Vec::new();
    for group in others.values().chain(core::iter::once(&candidates)) {
        if let [(first, at), _, ..] = group.methods.as_slice() {
            reports.push((*first, Diagnostic::new(DiagnosticKind::MultipleEntryPoints, *at)));
        }
    }
    if let Some((unit, span, simple)) = owner {
        if candidates.methods.is_empty() && !candidates.task {
            reports.extend(candidates.warnings);
            let kind = DiagnosticKind::NoMainInEntryType(simple.into());
            reports.push((unit, Diagnostic::new(kind, span)));
        }
    } else if let Some((unit, span, simple)) = invalid {
        reports.push((unit, Diagnostic::new(DiagnosticKind::InvalidEntryType(simple.into()), span)));
    } else {
        let kind = DiagnosticKind::EntryTypeNotFound(name.into());
        reports.push((0, Diagnostic::new(kind, Span::new(0, 0))));
    }
    reports
}

/// Compare source names even when a generic declaration has the requested
/// spelling. It can explain a failed lookup but cannot hide a non-generic type
/// of the same name (ECMA-334 4th ed 10.1, Application startup).
fn visit_entry_types(
    member: &NamespaceMember,
    namespace: &str,
    generic_parent: bool,
    visit: &mut impl FnMut(&str, &str, Span, Option<&TypeDecl>),
) {
    match member {
        NamespaceMember::Namespace(ns) => {
            let inner = join_namespace(namespace, &ns.name);
            for member in &ns.members {
                visit_entry_types(member, &inner, false, visit);
            }
        }
        NamespaceMember::Enum(e) => visit(namespace, &e.name, e.name_span, None),
        NamespaceMember::Delegate(d) => visit(namespace, &d.name, d.name_span, None),
        NamespaceMember::Type(ty) => {
            let generic = generic_parent || !ty.type_parameters.is_empty();
            visit(namespace, &ty.name, ty.name_span, (!generic).then_some(ty));
            let inner = qualified_type_name(namespace, &ty.name);
            for member in &ty.members {
                if let Member::NestedType(nested) = member {
                    visit_entry_types(nested, &inner, generic, visit);
                }
            }
        }
    }
}

#[derive(Default)]
struct EntryCandidates {
    methods: Vec<(usize, Span)>,
    task: bool,
    warnings: Vec<(usize, Diagnostic)>,
}

impl EntryCandidates {
    fn add_part(&mut self, model: &Model, unit: usize, namespace: &str, ty: &TypeDecl) {
        let mut methods = model.entry_point_candidates(namespace, &ty.name, unit, ty.span.start);
        for member in &ty.members {
            let Member::Method {
                name, name_span, modifiers, type_parameters, parameters, explicit_interface: None,
                body, ..
            } = member else { continue };
            if &**name != "Main" {
                continue;
            }
            let Some(method) = methods.next() else { continue };
            if !method.is_static || body.is_none() {
                continue;
            }
            if crate::symbols::is_entry_point_method(method) {
                if !modifiers.contains(&Modifier::Async) {
                    self.methods.push((unit, *name_span));
                }
            } else if method.type_parameters.is_empty() && !method.is_vararg
                && crate::symbols::entry_point_parameters(&method.parameters)
                && entry_point_task(&method.return_type)
            {
                self.task = model.language_version.supports(Feature::AsyncMain);
            } else {
                let names: Vec<_> = type_parameters.iter().map(|p| p.name.clone()).collect();
                let method_name = quoted_type_name(name, &names);
                let signature = method_signature(&ty.name, &method_name, parameters);
                let kind = if names.is_empty() {
                    DiagnosticKind::WrongMainSignature(signature)
                } else {
                    DiagnosticKind::GenericMain(signature)
                };
                self.warnings.push((unit, Diagnostic::new(kind, *name_span)));
            }
        }
    }
}

fn entry_point_task(result: &TypeSymbol) -> bool {
    crate::bound::is_system_task(result)
        || matches!(crate::bound::task_result_type(result), Some(TypeSymbol::Special(SpecialType::Int32)))
}

/// Tells the binder the program has TOP-LEVEL STATEMENTS (C# 9), and which names they declare at
/// their outermost level, before any body is bound -- so `CS8801` does not depend on the order the
/// bodies are bound in. Only the first unit's count: [`bind_compilation_units_with_reference_model`]
/// has already removed any later ones.
fn declare_top_level_statements(binder: &mut Binder, units: &[CompilationUnit]) {
    if let Some(part) = units.iter().find_map(crate::top_level::top_level_part) {
        binder.set_top_level_statements(crate::top_level::top_level_local_names(part));
    }
}

/// Adds the top-level statements' whole-program reports to the lists of the units they belong to:
/// `CS8802` and `CS8805` first, where csc lists them, and each `CS7022` after the unit's other
/// diagnostics.
///
fn attach_top_level_reports(per_unit: &mut [Vec<Diagnostic>], reports: Vec<(usize, Diagnostic)>) {
    for (index, diagnostic) in reports {
        let Some(unit) = per_unit.get_mut(index) else {
            continue;
        };
        if matches!(
            diagnostic.kind,
            DiagnosticKind::TopLevelStatementsInSeveralUnits
                | DiagnosticKind::TopLevelStatementsNeedExecutable
        ) {
            unit.insert(0, diagnostic);
        } else {
            unit.push(diagnostic);
        }
    }
}

/// Qualifies every SOURCE-DECLARED signature type in the model to the full name it means in ITS
/// OWN DECLARATION'S SCOPE (10.8) -- the enclosing type, the current namespace, the global
/// namespace, and the file's `using`s, through [`Binder::canonicalize`]'s scope walk.
///
///
/// Runs after [`collect_into`]. Base types are qualified and linked before member signatures,
/// so an inherited nested type retains its declaring type's identity. The walk reports nothing;
/// declaration and body binding report invalid names and directives. A multi-file compilation
/// uses [`qualify_compilation_signatures`] to link every file's bases before any file's members.
pub fn qualify_declared_signatures(
    binder: &mut Binder,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
) {
    qualify_signatures(binder, |binder, bases| {
        qualify_namespace_signatures(binder, usings, members, namespace, bases)
    });
}

/// Qualifies and links all source declarations while preserving each file's import scopes.
pub fn qualify_compilation_signatures(binder: &mut Binder, units: &[CompilationUnit]) {
    qualify_signatures(binder, |binder, mut bases| {
        for (index, unit) in units.iter().enumerate() {
            binder.set_source_unit(index);
            qualify_namespace_signatures(binder, &unit.usings, &unit.members, "", bases.as_deref_mut());
        }
    });
}

type DeclaredBases = alloc::collections::BTreeMap<(String, String), Vec<TypeSymbol>>;

fn qualify_signatures(
    binder: &mut Binder,
    walk: impl Fn(&mut Binder, Option<&mut DeclaredBases>),
) {
    // A base name can itself name an inherited nested type. Re-read the original names after
    // linking, so an early global match cannot conceal an enclosing type's inherited member.
    // A valid dependency path visits at most every declaration; the bound also ends cycles.
    let source_types = binder.model().source_parts.len();
    for round in 0..=source_types.max(1) {
        let mut bases = DeclaredBases::new();
        walk(binder, Some(&mut bases));
        let mut changed = false;
        for ((namespace, name), resolved) in bases {
            if let Some(info) = binder.model_mut().info_mut(&namespace, &name)
                && info.bases != resolved
            {
                info.bases = resolved;
                info.base = None;
                changed = true;
            }
        }
        binder.model_mut().link_bases();
        // The first link can make a previously unqualified inherited name visible even when
        // every written base name stayed the same during that first walk.
        if !changed && round != 0 {
            break;
        }
    }
    walk(binder, None);
    binder.link_inherited_method_constraints();
}

fn enter_namespace_imports(
    binder: &mut Binder,
    namespace: &str,
    usings: &[UsingDirective],
) -> crate::bound::ImportScope {
    let scope = binder.import_scope();
    for using in usings {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    binder.enter_lookup_namespace(namespace);
    scope
}

fn qualify_namespace_signatures(
    binder: &mut Binder,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
    mut bases: Option<&mut DeclaredBases>,
) {
    let scope = enter_namespace_imports(binder, namespace, usings);
    for member in members {
        match member {
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                qualify_namespace_signatures(
                    binder, &declaration.usings, &declaration.members, &inner, bases.as_deref_mut(),
                );
            }
            NamespaceMember::Type(declaration) => {
                qualify_type_declaration(binder, namespace, declaration, bases.as_deref_mut());
            }
            NamespaceMember::Delegate(declaration) if bases.is_none() => {
                qualify_delegate_declaration(binder, namespace, declaration);
            }
            NamespaceMember::Enum(declaration) if bases.is_none() => {
                qualify_model_info(binder, namespace, &declaration.name, None);
            }
            NamespaceMember::Delegate(_) | NamespaceMember::Enum(_) => {}
        }
    }
    binder.restore_import_scope(scope);
}

/// Qualifies a delegate's `Invoke` signature with the delegate's OWN type parameters in scope.
///
/// **WITHOUT THE SCOPE, `T` QUALIFIES INTO A TYPE NAME.** `qualify_model_info` canonicalizes every
/// signature name against the imports in force, and a bare `T` that nothing declares is exactly
/// what an unqualified type name looks like -- so `delegate T D<T>(T value)` would come out of the
/// model naming a type `T` in the enclosing namespace, and every use of `D<int>` would then bind
/// its `Invoke` against a type that does not exist. The class path has entered the scope here
/// since generics landed ([`qualify_type_declaration`]); the delegate path had no scope to enter.
fn qualify_delegate_declaration(
    binder: &mut Binder,
    namespace: &str,
    declaration: &DelegateDecl,
) {
    let name = crate::declaration::declared_delegate_name(declaration);
    store_inherited_constraints(binder, namespace, &name);
    let entered = binder.enter_declared_type_parameters(
        &named_symbol(namespace, &name),
        &declaration.type_parameters,
        &declaration.constraints,
    );
    store_resolved_constraints(
        binder,
        namespace,
        &name,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    qualify_model_info(binder, namespace, &name, None);
    binder.exit_type_parameters(entered);
}

/// Writes the constraint types one declaration's `where` clauses resolved to -- read back from the
/// scope [`Binder::enter_declared_type_parameters`] has just entered for it -- into its model row,
/// so a use of the type checks its arguments against the types the declaration meant, and the
/// emitter writes those types.
///
/// Only the parameters THESE clauses name are written. A partial type may state its constraints on
/// one part alone, and the model's row already holds them from that part; the part that states them
/// is the one whose scope resolves them.
/// Fills a NESTED declaration's inherited type parameters (ECMA-335 II.9.2) with the constraints
/// their declaring types' clauses resolved to, so the nested type's row states them as its
/// metadata does: a redeclared parameter carries its declaring type's flags and constraint rows.
///
/// Read from the scope, where every enclosing declaration's parameters are entered while its nested
/// types are qualified -- and called BEFORE the nested declaration enters its own, which may
/// redeclare an enclosing parameter's name (CS0693) and would hide the enclosing one.
fn store_inherited_constraints(binder: &mut Binder, namespace: &str, name: &str) {
    let Some(info) = binder.model().get(namespace, name) else {
        return;
    };
    let inherited = info
        .type_parameters
        .len()
        .saturating_sub(crate::symbols::mangled_arity(name));
    let parameters = &info.type_parameters[..inherited];
    let resolved: Vec<Option<crate::symbols::TypeParameterConstraints>> = parameters
        .iter()
        .map(|parameter| binder.constraints_of_type_parameter(&parameter.as_type()).cloned())
        .collect();
    let Some(info) = binder.model_mut().info_mut(namespace, name) else {
        return;
    };
    for (slot, constraints) in resolved.into_iter().enumerate() {
        if let (Some(constraints), Some(entry)) =
            (constraints, info.type_parameter_constraints.get_mut(slot))
        {
            *entry = crate::symbols::TypeParameterConstraints {
                known_non_nullable_reference: false,
                ..constraints
            };
        }
    }
}

fn store_resolved_constraints(
    binder: &mut Binder,
    namespace: &str,
    name: &str,
    parameters: &[TypeParameter],
    clauses: &[TypeParameterConstraintClause],
) {
    let resolved: Vec<(usize, crate::symbols::TypeParameterConstraints)> = parameters
        .iter()
        .enumerate()
        .filter(|(_, parameter)| clauses.iter().any(|clause| *clause.parameter == *parameter.name))
        .filter_map(|(index, parameter)| {
            binder
                .constraints_in_scope(&parameter.name)
                .map(|constraints| (index, constraints.clone()))
        })
        .collect();
    let Some(info) = binder.model_mut().info_mut(namespace, name) else {
        return;
    };
    let first = info.type_parameters.len().saturating_sub(parameters.len());
    // The whole set and not only its types: whether a bare `unmanaged` is the constraint or a type
    // is decided in the scope too (`Binder::unmanaged_names_a_type`).
    for (index, constraints) in resolved {
        if let Some(slot) = info.type_parameter_constraints.get_mut(first + index) {
            *slot = crate::symbols::TypeParameterConstraints {
                known_non_nullable_reference: false,
                ..constraints
            };
        }
    }
}

/// Qualifies one type declaration's model signatures under its scope, then recurses into its
/// nested type declarations -- which are keyed under the enclosing type's FULL NAME standing in
/// for the namespace, exactly as `collect_nested_types` registered them.
fn qualify_type_declaration(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    mut bases: Option<&mut DeclaredBases>,
) {
    let declaring = declared_symbol(namespace, declaration);
    let name = declared_type_name(declaration);
    if bases.is_none() {
        store_inherited_constraints(binder, namespace, &name);
    }
    let type_parameters = binder.enter_declared_type_parameters(
        &declaring,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    let key = (String::from(namespace), name.clone());
    if bases.is_none() && declaration.kind == TypeKind::Class
        && declaration.modifiers.contains(&Modifier::Partial)
        && declaration.modifiers.contains(&Modifier::Static)
    {
        binder.static_partial_classes.insert(key.clone());
    }
    let part = binder.model().source_parts.get(&key)
        .and_then(|parts| parts.get(&(binder.source_unit, declaration.span.start))).cloned();
    if let Some(bases) = bases.as_deref_mut() {
        if let Some(part) = &part {
            let resolved: Vec<TypeSymbol> = binder.in_type_header(&declaring, |binder| {
                part.bases.iter().map(|base| binder.canonicalize(base)).collect()
            });
            match bases.entry(key) {
                alloc::collections::btree_map::Entry::Vacant(entry) => { entry.insert(resolved); }
                alloc::collections::btree_map::Entry::Occupied(mut entry) => {
                    crate::symbols::merge_part_bases(entry.get_mut(), resolved);
                }
            }
        }
    } else if let Some(part) = part {
        if declaration.kind == TypeKind::Class
            && declaration.modifiers.contains(&Modifier::Static)
            && let Some(info) = binder.model_mut().info_mut(namespace, &name)
        {
            info.declared_static = true;
        }
        store_resolved_constraints(
            binder, namespace, &name, &declaration.type_parameters, &declaration.constraints,
        );
        // Member signatures see their declaring type's own and inherited nested types.
        binder.enter_type(declaring.clone());
        let methods = part.members.methods.clone();
        if let Some(info) = binder.model_mut().info_mut(namespace, &name) {
            info.record_readonly_returns(declaration, &part.members);
        }
        qualify_model_info(binder, namespace, &name, Some(part.members));
        binder.record_conditional_methods(namespace, &name, declaration, methods);
        binder.exit_type();
    }
    let enclosing_full = declared_full_name(namespace, declaration);
    for member in &declaration.members {
        if let Member::NestedType(nested) = member {
            match nested.as_ref() {
                NamespaceMember::Type(inner) => {
                    if bases.is_none() && inner.modifiers.contains(&Modifier::Partial)
                        && inner.modifiers.contains(&Modifier::New)
                    {
                        binder.new_partial_types.insert((enclosing_full.clone(), declared_type_name(inner)));
                    }
                    qualify_type_declaration(binder, &enclosing_full, inner, bases.as_deref_mut());
                }
                NamespaceMember::Delegate(inner) if bases.is_none() => {
                    // So does the signature of a delegate that the type declares.
                    let outer = binder.replace_current_type(Some(declaring.clone()));
                    qualify_delegate_declaration(binder, &enclosing_full, inner);
                    binder.replace_current_type(outer);
                }
                NamespaceMember::Enum(inner) if bases.is_none() => {
                    store_inherited_constraints(binder, &enclosing_full, &inner.name);
                    qualify_model_info(binder, &enclosing_full, &inner.name, None);
                }
                NamespaceMember::Namespace(_) | NamespaceMember::Delegate(_) | NamespaceMember::Enum(_) => {}
            }
        }
    }
    binder.exit_type_parameters(type_parameters);
}

/// Rewrites the signature positions of the model type at `(namespace, name)` through the scoped
/// [`Binder::canonicalize`]: field/property/event types, and every method's and
/// constructor's return and parameter types -- with the METHOD's own type parameters entered
/// around its rewrite, so `T Id<T>(T x)` keeps its `T`s raw rather than capturing a model type
/// spelled the same way.
fn qualify_model_info(binder: &mut Binder, namespace: &str, name: &str, members: Option<DeclaredMembers>) {
    let Some(mut info) = binder.model().get(namespace, name).cloned() else {
        return;
    };
    let members = members.unwrap_or_else(|| DeclaredMembers::of(&info, None));
    for field in &mut info.fields[members.fields] {
        field.ty = binder.canonicalize(&field.ty);
    }
    for property in &mut info.properties[members.properties] {
        property.ty = binder.canonicalize(&property.ty);
        if let Some(explicit) = &property.explicit_interface {
            property.explicit_interface = Some(binder.canonicalize(explicit));
        }
    }
    for event in &mut info.events[members.events] {
        event.ty = binder.canonicalize(&event.ty);
        event.explicit_interface = event.explicit_interface.as_ref().map(|ty| binder.canonicalize(ty));
    }
    for method in &mut info.methods[members.methods] {
        method.explicit_interface = method.explicit_interface.as_ref().map(|ty| binder.canonicalize(ty));
        let constraint_scope = binder.enter_model_type_parameters(
            &method.type_parameters,
            &method.type_parameter_constraints,
        );
        for constraints in &mut method.type_parameter_constraints {
            for ty in &mut constraints.types {
                *ty = binder.canonicalize(ty);
            }
        }
        // A bare `unmanaged` is a type where one of that name is found from the clause. The row
        // keeps no syntax, but the flag says the name was written; with `struct` beside it the
        // clause is CS0449 whichever way the name reads, so `struct` is taken as not written.
        if method
            .type_parameter_constraints
            .iter()
            .any(|constraints| constraints.unmanaged)
            && let Some(named) = binder.unmanaged_names_a_type()
        {
            for constraints in &mut method.type_parameter_constraints {
                constraints.read_unmanaged_as_type(named.clone(), false);
            }
        }
        binder.exit_type_parameters(constraint_scope);
        let method_parameters = binder.enter_model_type_parameters(
            &method.type_parameters,
            &method.type_parameter_constraints,
        );
        method.return_type = binder.canonicalize(&method.return_type);
        for (index, parameter) in method.parameters.iter_mut().enumerate() {
            let receiver = method.parameter_info.get(index).is_some_and(|p| p.is_receiver);
            *parameter = binder.canonicalize_parameter_type(parameter, receiver);
        }
        binder.exit_type_parameters(method_parameters);
    }
    for constructor in &mut info.constructors[members.constructors] {
        for parameter in &mut constructor.parameters {
            *parameter = binder.canonicalize(parameter);
        }
    }
    if let Some(slot) = binder.model_mut().info_mut(namespace, name) {
        *slot = info;
    }
}

fn bind_unit(binder: &mut Binder, unit: &CompilationUnit, declared: &mut DeclaredTypes) {
    binder.identifier_spans.clone_from(&unit.identifier_spans);
    binder.callback_operators.clone_from(&unit.callback_operators);
    if binder.language_version() >= LanguageVersion::CSharp8 {
        collect_alias_directives(&mut binder.obsolete_regions, &unit.global_usings, &[]);
        collect_alias_directives(&mut binder.obsolete_regions, &unit.usings, &unit.members);
    }
    let start = binder.diagnostic_count();
    report_duplicate_types(binder, &unit.usings, &unit.members, "", declared);
    let signatures = binder.diagnostic_count();
    bind_unit_body(binder, unit);
    // When the first identifier in T.N names two type parameters, the
    // signature already reports the ambiguity. A second lookup of T.N
    // as an ordinary type can otherwise add a spurious missing type.
    let ambiguous: alloc::collections::BTreeSet<_> = binder.diagnostics()[start..signatures].iter()
        .filter(|d| matches!(&d.kind, DiagnosticKind::AmbiguousMember { first, second } if first == second))
        .map(|d| d.span.start)
        .collect();
    if !ambiguous.is_empty() {
        let mut reports = binder.take_diagnostics_since(signatures);
        reports.retain(|d| !matches!(d.kind, DiagnosticKind::TypeNotFound { .. })
            || !ambiguous.contains(&d.span.start));
        binder.extend_diagnostics(reports);
    }
    if !unit.global_attributes.is_empty() {
        let scope = enter_namespace_imports(binder, "", &unit.usings);
        for section in &unit.global_attributes {
            for attribute in &section.attributes {
                binder.bind_attribute_with_obsolete_uses(None, attribute);
            }
        }
        binder.restore_import_scope(scope);
    }
    binder.obsolete_regions.clear();
    binder.identifier_spans.clear();
    binder.callback_operators.clear();
}

// Keep the directive's range separate from later uses of its alias.
fn collect_alias_directives(regions: &mut Vec<Span>, usings: &[UsingDirective], members: &[NamespaceMember]) {
    for using in usings {
        if matches!(using.kind, UsingKind::Alias { .. }) {
            regions.push(using.span);
        }
    }
    for member in members {
        if let NamespaceMember::Namespace(inner) = member {
            collect_alias_directives(regions, &inner.usings, &inner.members);
        }
    }
}

/// Binds one unit's declarations and bodies, under that unit's own nullable context.
///
/// **THE CONTEXT IS A FACT ABOUT ONE FILE**, like its pragmas: a `#nullable enable` in one file says
/// nothing about the next, and a multi-file compilation binds them all with one binder. Every
/// path that binds a unit comes through here, so none of them can bind one under its neighbor's.
fn bind_unit_body(binder: &mut Binder, unit: &CompilationUnit) {
    binder.set_nullable_context(unit.nullable.clone());
    binder.set_defined_symbols(unit.defined_symbols.clone());
    binder.set_unsafe_regions(unsafe_regions(unit));
    if binder.unsafe_option_missing() {
        for block in &unit.unsafe_blocks {
            binder.report(Diagnostic {
                kind: DiagnosticKind::UnsafeCodeRequiresOption,
                span: Span::new(block.start, block.start + "unsafe".len() as u32),
                phase: DiagnosticPhase::Body,
            });
        }
    }
    bind_namespace_body(binder, Some(unit), &unit.usings, &unit.members, "");
}

/// The byte ranges of one unit that are unsafe contexts (18.1): each type and member declared
/// `unsafe`, and each `unsafe` block. The context is lexical, so a lambda written in one is in it
/// and a nested type inherits its container's.
fn unsafe_regions(unit: &CompilationUnit) -> Vec<Span> {
    let mut regions = unit.unsafe_blocks.clone();
    for member in &unit.members {
        collect_unsafe_regions(member, &mut regions);
    }
    regions
}

fn collect_unsafe_regions(member: &NamespaceMember, regions: &mut Vec<Span>) {
    let is_unsafe =
        |modifiers: &[Modifier]| modifiers.iter().any(|m| matches!(m, Modifier::Unsafe));
    match member {
        NamespaceMember::Namespace(namespace) => {
            for inner in &namespace.members {
                collect_unsafe_regions(inner, regions);
            }
        }
        NamespaceMember::Type(declaration) => {
            if is_unsafe(&declaration.modifiers) {
                regions.push(declaration.span);
            }
            for member in &declaration.members {
                match member {
                    Member::NestedType(nested) => collect_unsafe_regions(nested, regions),
                    Member::Method { modifiers, span, .. }
                    | Member::Field { modifiers, span, .. }
                    | Member::Property { modifiers, span, .. }
                    | Member::Indexer { modifiers, span, .. }
                    | Member::Constructor { modifiers, span, .. }
                    | Member::Destructor { modifiers, span, .. }
                    | Member::Operator { modifiers, span, .. }
                    | Member::ConversionOperator { modifiers, span, .. }
                    | Member::EventField { modifiers, span, .. }
                    | Member::Event { modifiers, span, .. } => {
                        if is_unsafe(modifiers) {
                            regions.push(*span);
                        }
                    }
                    Member::Error => {}
                }
            }
        }
        // A delegate's `unsafe` makes its declaration -- its signature, all it has -- an unsafe
        // context (ECMA-334 2nd ed 25.1, Unsafe contexts).
        NamespaceMember::Delegate(declaration) => {
            if is_unsafe(&declaration.modifiers) {
                regions.push(declaration.span);
            }
        }
        NamespaceMember::Enum(_) => {}
    }
}

/// Binds one namespace body: what its directives draw, then its members, under its scope.
///
/// Only the outermost call receives the compilation unit. Its using directives
/// apply to its global attributes (ECMA-334 2nd ed 16.1, Compilation units).
fn bind_namespace_body(
    binder: &mut Binder,
    unit: Option<&CompilationUnit>,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
) {
    let scope = binder.import_scope();
    let mut list = DirectiveList::default();
    // The extern directives also govern this file's global usings
    // (ECMA-334 4th ed 16.3, Extern alias directives).
    let is_extern = |kind: &UsingKind| matches!(
        kind, UsingKind::Alias { target: UsingAliasTarget::Extern(_), .. }
    );
    for using in usings.iter().take_while(|using| is_extern(&using.kind)) {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    let check = |binder: &mut Binder, using: &UsingDirective| {
        if let Some(conflict) = binder.extern_import_conflict(&using.kind, namespace) {
            // Before static imports, this directive has no type name
            // that can conflict with a member (ECMA-334 4th ed 16.4,
            // Using directives, and 6th ed 13.5.4, Using static directives).
            let unavailable = matches!(using.kind, UsingKind::Static(_))
                && !binder.language_version().supports(Feature::UsingStatic);
            if !unavailable || !matches!(conflict.kind, DiagnosticKind::AliasConflictsWithMember { .. }) {
                binder.report(conflict);
            }
            return None;
        }
        check_using_directive(binder, using, namespace)
    };
    if let Some(unit) = unit {
        for using in &unit.global_usings {
            let imported = check(binder, using);
            if let UsingKind::Alias { name, name_span, .. } = &using.kind {
                if !binder.declare_global_alias(name) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::DuplicateUsingAlias { alias: name.clone() },
                        *name_span,
                    ));
                }
            }
            list.note_import(binder, imported, using);
        }
        for kind in binder.model().global_usings() {
            if let UsingKind::Alias { name, .. } = kind {
                list.aliases.insert(name.clone());
            }
        }
    }
    // Extern and using aliases share a declaration space (ECMA-334 4th ed
    // 16.4.1, Using alias directives). Report a repeated extern name once
    // at its first declaration. A using that conflicts with an extern
    // alias gets CS1537 at the start of the directive.
    let mut externs = alloc::collections::BTreeMap::<&str, Option<Span>>::new();
    for using in usings {
        let imported = check(binder, using);
        if let UsingKind::Alias { name, name_span, .. } = &using.kind {
            let duplicate = if is_extern(&using.kind) {
                if let Some(first) = externs.get_mut(name.as_ref()) {
                    first.take()
                } else {
                    externs.insert(name, Some(*name_span));
                    // Point to this file's global directive if present.
                    // Otherwise, underline the extern alias here.
                    list.aliases.contains(name).then(|| {
                        unit.and_then(|unit| unit.global_usings.iter().find(|global| {
                            matches!(&global.kind, UsingKind::Alias { name: other, .. } if other == name)
                        })).map_or(*name_span, |global| global.span)
                    })
                }
            } else if !list.aliases.insert(name.clone()) {
                Some(*name_span)
            } else {
                externs.contains_key(name.as_ref()).then_some(using.span)
            };
            if let Some(at) = duplicate {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateUsingAlias { alias: name.clone() },
                    at,
                ));
            }
        }
        list.note_import(binder, imported, using);
        if !is_extern(&using.kind) {
            binder.import_using_in_namespace(&using.kind, namespace);
        }
    }
    binder.enter_lookup_namespace(namespace);
    if let Some(unit) = unit {
        validate_attributes(
            binder, &unit.global_attributes, &[AttributeTarget::Assembly, AttributeTarget::Module], 1,
        );
    }
    for member in members {
        let (modifiers, name_span) = match member {
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                bind_namespace_body(
                    binder,
                    None,
                    &declaration.usings,
                    &declaration.members,
                    &inner,
                );
                continue;
            }
            NamespaceMember::Type(ty) => (&ty.modifiers, ty.name_span),
            NamespaceMember::Delegate(ty) => (&ty.modifiers, ty.name_span),
            NamespaceMember::Enum(ty) => (&ty.modifiers, ty.name_span),
        };
        // A namespace type can be public or internal. Each modifier selects
        // a different accessibility (ECMA-334 2nd ed 16.5, Type declarations,
        // and 10.5.1, Declared accessibility). Nested types receive the
        // member check in their containing type.
        if modifiers.contains(&Modifier::Public) && modifiers.contains(&Modifier::Internal) {
            binder.report(Diagnostic::new(DiagnosticKind::ConflictingAccessModifiers, name_span));
        }
        bind_namespace_member(binder, namespace, member);
    }
    binder.restore_import_scope(scope);
}

/// What a `using` directive imports when it names what it should, compared for `CS0105`.
enum UsingImport {
    /// A namespace, by its full name.
    Namespace(String),
    /// A type, and the name `CS0105` shows for it: the type as written after its namespace.
    Type { ty: TypeSymbol, display: String },
}

/// One list of `using` directives as far as it has been read, for the two rules about a repeat.
#[derive(Default)]
struct DirectiveList {
    /// The alias names it declares -- and at a file's level every global alias (`CS1537`).
    aliases: alloc::collections::BTreeSet<Box<str>>,
    /// The namespaces its namespace directives import (`CS0105`).
    namespaces: alloc::collections::BTreeSet<(Option<Box<str>>, String)>,
    /// The types its `using static` directives import (`CS0105`).
    types: Vec<TypeSymbol>,
}

impl DirectiveList {
    /// `CS0105`, at the directive's name, when what it imports an earlier directive of the list
    /// already imports. A directive that named nothing it should is not compared: what it drew is
    /// about its name, and a repeat of it is reported as itself again.
    fn note_import(
        &mut self,
        binder: &mut Binder,
        imported: Option<UsingImport>,
        using: &UsingDirective,
    ) {
        let span = match &using.kind {
            UsingKind::Namespace(name) | UsingKind::Static(name) => name.span,
            UsingKind::Alias { .. } => return,
        };
        let repeated = match imported {
            None => return,
            Some(UsingImport::Namespace(namespace)) => {
                if self.namespaces.insert(binder.model().namespace_import_key(&namespace)) {
                    return;
                }
                Binder::namespace_display(&namespace).into_string()
            }
            Some(UsingImport::Type { ty, display }) => {
                if !self.types.contains(&ty) {
                    self.types.push(ty);
                    return;
                }
                display
            }
        };
        binder.report(Diagnostic::new(
            DiagnosticKind::RepeatedUsingDirective {
                name: repeated.into(),
            },
            span,
        ));
    }
}

fn check_extern_alias(
    binder: &mut Binder,
    keyword: Span,
    name: &str,
    name_span: Span,
) -> Option<UsingImport> {
    binder.gate_feature(Feature::ExternAlias, keyword);
    if !binder.model().has_extern_alias(name) {
        binder.report(Diagnostic::new(DiagnosticKind::MissingExternAlias(name.into()), name_span));
    }
    // The identifier rules remove a verbatim prefix, Unicode escapes and formatting
    // characters before comparison (ECMA-334 4th ed 9.4.2, Identifiers, and 16.3,
    // Extern alias directives). Any of those spellings occupies more source bytes.
    let version = binder.language_version();
    if name == "global"
        && (name_span.len() == 6 || (LanguageVersion::CSharp2..LanguageVersion::CSharp8).contains(&version))
    {
        binder.report(Diagnostic::new(DiagnosticKind::GlobalExternAlias, name_span));
    }
    None
}

/// What one `using` directive draws wherever it is written, ordinary or `global`, and what it
/// imports when it names what it should. An alias imports neither a namespace nor a type here: a
/// second one is `CS1537`, the list's rule.
///
/// `namespace` is the body the directive is written in, `""` for a file: a namespace directive's
/// first name is looked up there and outward (16.3.2).
fn check_using_directive(
    binder: &mut Binder,
    using: &UsingDirective,
    namespace: &str,
) -> Option<UsingImport> {
    if let UsingKind::Alias { name, name_span, target: UsingAliasTarget::Extern(keyword) } = &using.kind {
        return check_extern_alias(binder, *keyword, name, *name_span);
    }
    // A C# 1 alias must have a unique name among the source members of its enclosing
    // namespace (ECMA-334 2nd ed 16.3.1, Using alias directives). C# 2 gives aliases
    // their own declaration space (ECMA-334 4th ed 16.4.1, Using alias directives).
    if binder.language_version() == LanguageVersion::CSharp1
        && let UsingKind::Alias { name, name_span, .. } = &using.kind
    {
        let model = binder.model();
        if model.get(namespace, name).is_some_and(|ty| !ty.is_external)
            || model.source_declares_namespace(qualified_type_name(namespace, name))
        {
            let scope = if namespace.is_empty() { "<global namespace>" } else { namespace };
            binder.report(Diagnostic::new(
                DiagnosticKind::AliasConflictsWithMember { namespace: scope.into(), alias: name.clone() },
                *name_span,
            ));
        }
    }
    let gate_qualifier = |binder: &mut Binder, name: &QualifiedName| {
        if name.parts.first().is_some_and(|part| lamella_syntax::ast::alias_qualifier(part).is_some()) {
            binder.gate_feature(Feature::NamespaceAlias, Span::empty_at(name.span.start));
        }
    };
    // A name that does not resolve after `global::` or an alias has an error of its own, so the
    // lookup that reports it keeps the qualifier.
    let for_lookup = |name: &QualifiedName, target: &TypeSymbol| match name.parts.first() {
        Some(part) if lamella_syntax::ast::alias_qualifier(part).is_some() => {
            TypeSymbol::Named(name.parts.clone().into())
        }
        _ => target.clone(),
    };
    match &using.kind {
        UsingKind::Namespace(name) => {
            gate_qualifier(binder, name);
            namespace_using_target(binder, name, namespace).map(UsingImport::Namespace)
        }
        UsingKind::Static(target) => {
            let imported = binder.using_directive_target(target, namespace);
            let written = for_lookup(target, &imported);
            let resolved = binder.as_using_directive(namespace, |binder| {
                if binder.resolve_named_type_quietly(&imported, target.span).is_error()
                    && let Some(name) = binder.aliased_namespace(&imported)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::UsingStaticNamesANamespace { name: name.into() },
                        target.span,
                    ));
                    return TypeSymbol::Error;
                }
                binder.resolve_named_type(&written, target.span)
            });
            if resolved.is_error() {
                return None;
            }
            Some(UsingImport::Type {
                ty: resolved,
                display: type_name_after_namespace(binder, target),
            })
        }
        UsingKind::Alias { target: UsingAliasTarget::Extern(_), .. } => unreachable!("checked before using aliases"),
        UsingKind::Alias { target: UsingAliasTarget::Constructed(ty), name_span, .. } => {
            binder.constructed_using_alias(ty, namespace, *name_span);
            None
        }
        UsingKind::Alias { target: UsingAliasTarget::Name(target), .. } => {
            let named = binder.using_directive_target(target, namespace);
            if binder.aliased_namespace(&named).is_some() {
                gate_qualifier(binder, target);
            } else {
                let written = for_lookup(target, &named);
                binder.as_using_directive(namespace, |binder| binder.resolve_named_type(&written, target.span));
            }
            None
        }
    }
}

/// The namespace a namespace `using` directive names, by its full name -- or `None`, having
/// reported what the name is instead: `CS0138` for a type, and for a part that names nothing,
/// `CS0246` when it is the first, `CS0400` when it follows `global::`, `CS0234` when a namespace
/// before it holds nothing by that name, at that part.
///
/// The first name is looked up in the namespace body `enclosing` and then outward to the global
/// namespace (16.3.2), so `using B;` inside `namespace A` names `A.B` when there is one; after
/// `global::`, in the global namespace alone. It can be an alias of an enclosing scope, or a type
/// that a using directive there imports, but not one that stands beside the directive (ECMA-334
/// 2nd ed 16.3, Using directives).
///
/// **A TYPE IS ASKED FOR FIRST AT EVERY PART**, for the reason `using static` asks for one first:
/// a type that declares a nested one is keyed the way a namespace is, so asking for a namespace
/// first reads `using System.Environment;` as the import of a namespace.
fn namespace_using_target(
    binder: &mut Binder,
    name: &QualifiedName,
    enclosing: &str,
) -> Option<String> {
    let qualifier = name
        .parts
        .first()
        .and_then(|part| lamella_syntax::ast::alias_qualifier(part));
    let outer_alias = match (qualifier, name.parts.first()) {
        (None, Some(head)) => {
            binder.as_using_directive(enclosing, |binder| binder.visible_alias_target(head))
        }
        _ => None,
    };
    let first = usize::from(qualifier.is_some() || outer_alias.is_some());
    let part_span = |index: usize| name.part_spans.get(index).copied().unwrap_or(name.span);
    let names_member = |binder: &Binder, namespace: &str, part: &str| {
        binder.type_named_in(namespace, part)
            || binder.names_a_namespace(&namespace_member_name(namespace, part))
    };
    let mut namespace = if let Some(alias) = qualifier {
        binder.namespace_for_alias(alias, part_span(0), Some(enclosing))?
    } else if let Some(target) = outer_alias {
        let Some(namespace) = binder.aliased_namespace(&target) else {
            let ty = binder.using_directive_target(name, enclosing);
            if !binder.resolve_named_type(&ty, name.span).is_error() {
                binder.report(Diagnostic::new(
                    DiagnosticKind::UsingNamespaceNamesAType { name: name.parts.join(".").into() },
                    name.span,
                ));
            }
            return None;
        };
        namespace
    } else {
        let head = name.parts.first()?;
        let found = binder.as_using_directive(enclosing, |binder| binder.using_target_namespace(head, enclosing));
        let Some(found) = found else {
            // Nothing has the name, two using directives bring it, or only a type has it that it cannot mean. The
            // lookup of a type reports each of them.
            let ty = TypeSymbol::Named([head.clone()].into());
            binder.as_using_directive(enclosing, |binder| binder.resolve_named_type(&ty, part_span(0)));
            return None;
        };
        String::from(found)
    };
    if namespace.is_empty() && let Some(head) = name.parts.get(first) && !names_member(binder, "", head) {
        let kind = if qualifier.is_some() {
            DiagnosticKind::GlobalNamespaceMemberNotFound { name: head.clone() }
        } else {
            DiagnosticKind::TypeNotFound { name: head.clone() }
        };
        binder.report(Diagnostic::new(kind, part_span(first)));
        return None;
    }
    for index in first..name.parts.len() {
        let part = &name.parts[index];
        let member = namespace_member_name(&namespace, part);
        // A namespace and a type with type parameters can have one name, and without type arguments it is the
        // namespace's. So is the name of a type that is not accessible.
        let beside_a_namespace = binder.means_the_namespace(&namespace, part)
            || binder.model().namespace_type(&namespace, part).is_none() && binder.names_a_namespace(&member);
        if binder.type_named_in(&namespace, part) && !beside_a_namespace {
            let mut parts: Vec<Box<str>> = namespace
                .split('.')
                .filter(|part| !part.is_empty())
                .map(Box::from)
                .collect();
            parts.extend(name.parts[index..].iter().cloned());
            let ty = TypeSymbol::Named(parts.into());
            if binder.resolve_named_type_quietly(&ty, name.span).is_error() {
                binder.resolve_named_type(&ty, name.span);
            } else {
                binder.report(Diagnostic::new(
                    DiagnosticKind::UsingNamespaceNamesAType {
                        name: name.parts[index..].join(".").into(),
                    },
                    name.span,
                ));
            }
            return None;
        }
        if !binder.names_a_namespace(&member) {
            binder.report(Diagnostic::new(
                DiagnosticKind::NamespaceMemberNotFound {
                    namespace: Binder::namespace_display(&namespace),
                    name: part.clone(),
                },
                part_span(index),
            ));
            return None;
        }
        namespace = member;
    }
    Some(namespace)
}

/// `namespace.part`, or `part` in the global namespace.
fn namespace_member_name(namespace: &str, part: &str) -> String {
    if namespace.is_empty() {
        String::from(part)
    } else {
        alloc::format!("{namespace}.{part}")
    }
}

/// A `using static` directive's type as written after its namespace -- `Math` for
/// `System.Math`, `Environment.SpecialFolder` for a nested type -- the name `CS0105` shows.
fn type_name_after_namespace(binder: &Binder, target: &QualifiedName) -> String {
    let parts = qualified_parts(target);
    let mut namespace = String::new();
    let mut index = 0;
    if let Some(alias) = parts.first().and_then(|part| lamella_syntax::ast::alias_qualifier(part)) {
        let alias = alias.strip_prefix('@').unwrap_or(alias);
        if let Some(target) = binder.visible_alias_target(alias)
            && let Some(root) = binder.aliased_namespace(&target)
        {
            namespace = root;
        }
        index = 1;
    }
    while index + 1 < parts.len()
        && !binder.type_named_in(&namespace, &parts[index])
        && binder.names_a_namespace(&namespace_member_name(&namespace, &parts[index]))
    {
        namespace = namespace_member_name(&namespace, &parts[index]);
        index += 1;
    }
    parts[index..].join(".")
}

/// A class, interface or delegate cannot have a `readonly` modifier
/// (ECMA-334 2nd ed 17.1.1, Class modifiers, 20.1.1, Interface modifiers,
/// and 22.1, Delegate declarations). Enum and struct declarations have
/// separate modifier checks.
fn check_readonly_type_modifier(
    binder: &mut Binder,
    namespace: &str,
    member: &NamespaceMember,
    name_span: Span,
) {
    match member {
        NamespaceMember::Type(ty) if matches!(ty.kind, TypeKind::Class | TypeKind::Interface) => {
            if ty.modifiers.contains(&Modifier::Partial)
                && !binder.reported_readonly_partial_types.insert(declared_full_name(namespace, ty))
            {
                return;
            }
        }
        NamespaceMember::Delegate(_) => {}
        _ => return,
    }
    binder.report(Diagnostic::new(
        DiagnosticKind::ModifierNotValidForItem { modifier: "readonly".into() },
        name_span,
    ));
}

/// The validations a namespace member receives, WHEREVER IT IS DECLARED.
///
///
/// The `Namespace` arm is absent because a namespace cannot be declared inside a type; the
/// namespace walk handles its own recursion, which is a different question (an import scope).
fn bind_namespace_member(binder: &mut Binder, namespace: &str, member: &NamespaceMember) {
    let (modifiers, name_span) = match member {
        NamespaceMember::Type(declaration) => (&declaration.modifiers, declaration.name_span),
        NamespaceMember::Delegate(declaration) => (&declaration.modifiers, declaration.name_span),
        NamespaceMember::Enum(declaration) => (&declaration.modifiers, declaration.name_span),
        NamespaceMember::Namespace(_) => return,
    };
    if is_private_protected(modifiers) {
        binder.gate_feature(Feature::PrivateProtected, name_span);
    }
    if modifiers.contains(&Modifier::Readonly) {
        check_readonly_type_modifier(binder, namespace, member, name_span);
    }
    let outer = binder.in_obsolete_type;
    let regions = binder.obsolete_regions.len();
    if !outer && binder.language_version() >= LanguageVersion::CSharp8 {
        // Use the merged symbol so an attribute on another part also
        // applies here (ECMA-334 4th ed 24.2, Attribute specification).
        let name = match member {
            NamespaceMember::Type(declaration) => declared_type_name(declaration),
            NamespaceMember::Delegate(declaration) => crate::declaration::declared_delegate_name(declaration),
            NamespaceMember::Enum(declaration) => declaration.name.to_string(),
            NamespaceMember::Namespace(_) => return,
        };
        binder.in_obsolete_type = binder.model().get(namespace, &name).is_some_and(|info| {
            info.obsolete.iter().any(|(key, _)| *key == crate::symbols::ObsoleteTarget::Type)
        });
    }
    match member {
        NamespaceMember::Type(declaration) => bind_type_bodies(binder, namespace, declaration),
        NamespaceMember::Delegate(declaration) => {
            check_delegate_accessibility(binder, namespace, declaration);
            let enclosing = named_symbol(
                namespace,
                &crate::declaration::declared_delegate_name(declaration),
            );
            let scope = binder.enter_declared_type_parameters(
                &enclosing,
                &declaration.type_parameters,
                &declaration.constraints,
            );
            let outer = binder.replace_current_type(Some(enclosing.clone()));
            validate_declaration_attributes(
                binder, &declaration.attributes, &[AttributeTarget::Delegate, AttributeTarget::ReturnValue],
            );
            validate_type_parameter_attributes(binder, &declaration.type_parameters, None);
            check_optional_parameters(binder, &enclosing, &declaration.parameters);
            for parameter in &declaration.parameters {
                validate_declaration_attributes(binder, &parameter.attributes, &[AttributeTarget::Parameter]);
            }
            binder.check_pointer_types(&declaration.return_type);
            check_obsolete_delegate_type(binder, &declaration.return_type);
            for parameter in &declaration.parameters {
                binder.check_pointer_types(&parameter.ty);
                check_obsolete_delegate_type(binder, &parameter.ty);
            }
            binder.replace_current_type(outer);
            binder.exit_type_parameters(scope);
        }
        NamespaceMember::Enum(declaration) => {
            let enclosing = named_symbol(namespace, &declaration.name);
            let outer = binder.replace_current_type(Some(enclosing.clone()));
            validate_declaration_attributes(binder, &declaration.attributes, &[AttributeTarget::Enum]);
            for member in &declaration.members {
                validate_declaration_attributes(binder, &member.attributes, &[AttributeTarget::Field]);
                if let Some(value) = &member.value
                    && has_obsolete_attribute(binder, &enclosing, &member.attributes, AttributeTarget::Field)
                {
                    binder.obsolete_regions.push(value.span);
                }
            }
            binder.replace_current_type(outer);
            validate_enum_members(binder, namespace, declaration);
        }
        NamespaceMember::Namespace(_) => {}
    }
    binder.obsolete_regions.truncate(regions);
    binder.in_obsolete_type = outer;
}

fn check_obsolete_delegate_type(binder: &mut Binder, ty: &TypeRef) {
    crate::bind::bind_type_nodes(ty, &mut |node, symbol| {
        binder.check_obsolete_type_node(node, &symbol);
        symbol
    });
}

/// Validates each `enum` member's initializer (21.4): its name must resolve, its type must convert
/// to the enum's underlying type (CS0029), it must be a compile-time constant (CS0133), and its
/// value must fit that type (CS0031). A member with no initializer auto-numbers and is not checked
/// here (an auto-increment overflow is a distinct rule). An initializer whose BINDING drew an error
/// stops there, so a member cannot draw two complaints about one expression.
/// Whether `ty` is one of the eight integer types an enum's underlying type may be (21.1).
fn is_valid_enum_underlying(ty: &TypeSymbol) -> bool {
    matches!(
        ty,
        TypeSymbol::Special(
            SpecialType::SByte
                | SpecialType::Byte
                | SpecialType::Int16
                | SpecialType::UInt16
                | SpecialType::Int32
                | SpecialType::UInt32
                | SpecialType::Int64
                | SpecialType::UInt64
        )
    )
}

fn validate_enum_members(binder: &mut Binder, namespace: &str, declaration: &EnumDecl) {
    for modifier in &declaration.modifiers {
        let modifier = match modifier {
            Modifier::New
            | Modifier::Public
            | Modifier::Protected
            | Modifier::Internal
            | Modifier::Private
            | Modifier::Unsafe => continue,
            Modifier::Abstract => "abstract",
            Modifier::Sealed => "sealed",
            Modifier::Static => "static",
            Modifier::Partial => "partial",
            Modifier::Readonly => "readonly",
            Modifier::Volatile => "volatile",
            Modifier::Virtual => "virtual",
            Modifier::Override => "override",
            Modifier::Extern => "extern",
            Modifier::Const => "const",
            Modifier::Required => "required",
            Modifier::Async => "async",
            Modifier::Ref => "ref",
        };
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: modifier.into(),
            },
            declaration.span,
        ));
    }
    let underlying = declaration
        .base
        .as_ref()
        .map(|base| binder.native_type_at(base, true).unwrap_or_else(|| bind_type(base)))
        .map(|ty| binder.canonicalize(&ty))
        .unwrap_or(TypeSymbol::Special(SpecialType::Int32));
    if let Some(base) = &declaration.base {
        // The enum base must be a keyword (ECMA-334 2nd ed 21.1, Enum declarations,
        // and 11.1, Value types). C# 6 also allows a type name that resolves to
        // one of the same eight types (ECMA-334 6th ed 18.2, Enum declarations).
        let missing_keyword = binder.language_version() < LanguageVersion::CSharp6
            && !matches!(base.kind, TypeRefKind::Predefined(_));
        if missing_keyword || !is_valid_enum_underlying(&underlying) {
            binder.report(Diagnostic::new(
                DiagnosticKind::EnumUnderlyingTypeExpected,
                base.span,
            ));
            return;
        }
    }
    let enum_full = qualified_type_name(namespace, &declaration.name);
    let mut seen_members: alloc::collections::BTreeSet<&str> = alloc::collections::BTreeSet::new();
    for member in &declaration.members {
        if !seen_members.insert(&member.name) {
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateMember {
                    type_name: declaration.name.clone(),
                    member: member.name.clone(),
                },
                member.span,
            ));
        }
    }
    let enum_symbol = TypeSymbol::Named(enum_full.split('.').map(Box::from).collect());
    let TypeSymbol::Special(underlying_type) = underlying else { return };
    for (index, member) in declaration.members.iter().enumerate() {
        let Some(initializer) = &member.value else {
            let previous = index.checked_sub(1).and_then(|i| {
                enum_member_value(binder.model(), namespace, &declaration.name, &declaration.members[i].name)
            });
            if previous.is_some_and(|value| !crate::integral_constant::fits(value + 1, underlying_type)) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::ImplicitEnumValueOverflow {
                        member: alloc::format!("{enum_full}.{}", member.name).into(),
                    },
                    member.span,
                ));
            }
            continue;
        };
        let (bound, failed) = binder.bind_enum_member_value(&enum_symbol, initializer);
        if failed {
            continue;
        }
        if binder.required_constant(initializer, &bound).is_some() {
            binder.check_assignable(&bound, &underlying, initializer.span);
        } else {
            binder.report(Diagnostic::new(
                DiagnosticKind::NonConstantEnumMember {
                    member: alloc::format!("{enum_full}.{}", member.name).into(),
                },
                initializer.span,
            ));
        }
    }
}

/// CS0058 / CS0059: a delegate's return type and parameter types must each be at least as
/// accessible as the delegate itself (10.5.4). The delegate's effective accessibility comes from
/// its declared modifiers (a top-level delegate defaults to `internal`); an unresolved, reference,
/// or predefined signature type never fires, so this never false-flags a valid program.
/// The keyword of a modifier that is not valid on a delegate declaration (CS0106) -- the
/// inheritance/instance modifiers -- or `None` for a valid one (accessibility, `new`) or a modifier
/// this conservatively does not flag, so a valid delegate is never rejected.
fn invalid_delegate_modifier(modifier: &Modifier) -> Option<&'static str> {
    match modifier {
        Modifier::Abstract => Some("abstract"),
        Modifier::Sealed => Some("sealed"),
        Modifier::Virtual => Some("virtual"),
        Modifier::Override => Some("override"),
        Modifier::Static => Some("static"),
        Modifier::Async => Some("async"),
        _ => None,
    }
}

fn check_delegate_accessibility(binder: &mut Binder, namespace: &str, declaration: &DelegateDecl) {
    validate_parameter_names(binder, &declaration.parameters);
    binder.gate_generic_use_including_elements(
        &bind_type(&declaration.return_type),
        declaration.return_type.span,
    );
    for parameter in &declaration.parameters {
        binder.gate_generic_use_including_elements(
            &bind_type(&parameter.ty),
            parameter.ty.span,
        );
    }
    let delegate_symbol =
        named_symbol(namespace, &crate::declaration::declared_delegate_name(declaration));
    let entered = binder.enter_declared_type_parameters(
        &delegate_symbol,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    let quoted = quote_candidate(
        &declaration.name,
        declaration.type_parameters.len(),
        &declaration
            .type_parameters
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect::<Vec<_>>(),
    );
    binder.in_type_header(&delegate_symbol, |binder| {
        validate_constraint_clauses(
            binder,
            &quoted,
            &delegate_symbol,
            ACCESS_FULL,
            &declaration.type_parameters,
            &declaration.constraints,
        );
        binder.bind_annotated_type(&declaration.return_type, true);
        for parameter in &declaration.parameters {
            binder.bind_annotated_type(&parameter.ty, true);
        }
        // Each constructed type the signature writes must satisfy its declaration's constraints
        // (ECMA-334 4th ed 25.7.1, Satisfying constraints), with the delegate's own type
        // parameters' constraints in scope.
        let result = binder.check_written_type_arguments(&declaration.return_type);
        if binder.language_version() < LanguageVersion::CSharp8
            && let Some(name) = binder.invalid_static_signature_type(&result)
        {
            binder.report(Diagnostic::new(
                DiagnosticKind::StaticReturnType(name),
                declaration.return_type.span,
            ));
        }
        for parameter in &declaration.parameters {
            let ty = binder.check_written_type_arguments(&parameter.ty);
            binder.check_static_parameter_type(&ty, parameter.ty.span);
        }
    });
    if let Some(name) = restricted_array_element(binder, &declaration.return_type) {
        binder.report(Diagnostic::new(
            DiagnosticKind::RestrictedTypeArrayElement { ty: name.clone() },
            declaration.return_type.span,
        ));
    } else if let Some(name) = restricted_type_name(&declaration.return_type) {
        binder.report(Diagnostic::new(
            DiagnosticKind::RestrictedTypeReturn { ty: name.into() },
            declaration.return_type.span,
        ));
    }
    for parameter in &declaration.parameters {
        report_restricted_parameter(binder, parameter);
    }
    if declaration.modifiers.contains(&Modifier::New)
        && binder
            .model()
            .get_by_symbol(&delegate_symbol)
            .is_some_and(|info| info.enclosing.is_none())
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem { modifier: "new".into() },
            declaration.name_span,
        ));
    }
    for modifier in &declaration.modifiers {
        if let Some(name) = invalid_delegate_modifier(modifier) {
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem {
                    modifier: name.into(),
                },
                declaration.span,
            ));
        }
    }
    let delegate_mask = {
        let model = binder.model();
        model
            .get_by_symbol(&delegate_symbol)
            .map_or(ACCESS_FULL, |info| effective_info_mask(model, &info))
    };
    // A nested delegate can name a sibling type in its signature
    // (ECMA-334 2nd ed 10.7, Scopes). Compare the accessibility of
    // the type that the name denotes in the delegate's header.
    let signature_type = |binder: &mut Binder, ty: &TypeRef| {
        binder.in_type_header(&delegate_symbol, |binder| binder.canonicalize(&bind_type(ty)))
    };
    let return_ty = signature_type(binder, &declaration.return_type);
    if exposes_less_accessible(effective_type_mask(binder.model(), &return_ty), delegate_mask) {
        binder.report(Diagnostic::new(
            DiagnosticKind::InconsistentAccessibility {
                position: SignaturePosition::DelegateReturnType,
                type_name: return_ty.to_string().into(),
                member: declaration.name.clone(),
            },
            declaration.span,
        ));
    }
    for parameter in &declaration.parameters {
        let param_ty = signature_type(binder, &parameter.ty);
        if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), delegate_mask) {
            binder.report(Diagnostic::new(
                DiagnosticKind::InconsistentAccessibility {
                    position: SignaturePosition::DelegateParameterType,
                    type_name: param_ty.to_string().into(),
                    member: declaration.name.clone(),
                },
                declaration.span,
            ));
        }
    }
    binder.exit_type_parameters(entered);
}

/// Validates each `volatile` field's type (17.4.3): it must be a reference type, one of
/// byte/sbyte/short/ushort/int/uint/char/float/bool, or an enum with one of those underlying
/// bases. Any other type -- long, ulong, double, decimal, a struct, an enum with a 64-bit base --
/// is CS0677. Conservative: a pointer or an unresolved type is never flagged, so a valid program
/// is never rejected.
/// Reports every way a `where` clause list can be ill-formed (25.7), for ONE declaration.
///
///
fn validate_constraint_clauses(
    binder: &mut Binder,
    quoted: &str,
    owner: &TypeSymbol,
    member_mask: u8,
    parameters: &[TypeParameter],
    clauses: &[TypeParameterConstraintClause],
) {
    if clauses.is_empty() {
        return;
    }
    let domain = ConstraintDomain { quoted, owner, member_mask };
    let positions: alloc::collections::BTreeMap<_, _> = parameters.iter().enumerate()
        .map(|(index, parameter)| (parameter.name.as_ref(), index))
        .collect();
    let mut bounds = alloc::vec![TypeParameterConstraints::default(); parameters.len()];
    let mut seen = alloc::collections::BTreeSet::new();
    for clause in clauses {
        let position = positions.get(clause.parameter.as_ref()).copied();
        let first = seen.insert(clause.parameter.as_ref());
        if position.is_none() {
            binder.report(Diagnostic::new(
                DiagnosticKind::UnknownConstrainedTypeParameter {
                    declaration: quoted.into(),
                    parameter: clause.parameter.clone(),
                },
                clause.parameter_span,
            ));
        } else if !first {
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateConstraintClause {
                    parameter: clause.parameter.clone(),
                },
                clause.parameter_span,
            ));
        }
        let declared = position.map(|index| parameters[index].span);
        let validated = validate_constraint_order(binder, clause, declared, first.then_some(&domain));
        if first && let Some(index) = position {
            bounds[index] = validated;
        }
    }
    validate_constraint_dependencies(binder, parameters, &positions, &bounds);
}

/// The class constraints inherited by a type parameter must be related by identity
/// or implicit reference conversion (ECMA-334 4th ed 25.7, Constraints).
fn validate_constraint_consistency(
    binder: &mut Binder,
    parameter: &TypeParameter,
    constraints: &TypeParameterConstraints,
    positions: &alloc::collections::BTreeMap<&str, usize>,
    bases: &[Option<TypeSymbol>],
) -> Option<TypeSymbol> {
    let mut base = constraints.value_type.then(|| named_symbol("System", "ValueType"));
    for constraint in &constraints.types {
        let candidate = if let TypeSymbol::Parameter(target) = constraint
            && let Some(&index) = positions.get(target.name.as_ref())
        {
            bases[index].clone()
        } else {
            inherited_class_constraint(binder, constraint)
        };
        let Some(candidate) = candidate else { continue };
        if let Some(previous) = &base {
            let conversions = crate::conversion::ReferenceConversions::in_scope(binder);
            if conversions.implicit(previous, &candidate) {
                continue;
            }
            if !conversions.implicit(&candidate, previous) {
                if matches!(constraint, TypeSymbol::Parameter(_)) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ConflictingParameterConstraints {
                            parameter: parameter.name.clone(),
                            inherited: binder.short_type_display(&candidate),
                            previous: binder.short_type_display(previous),
                        },
                        parameter.span,
                    ));
                }
                continue;
            }
        }
        base = Some(candidate);
    }
    if constraints.value_type { None } else { base }
}

/// Finds the most derived class reached through one constraint. Each parameter is
/// visited once, including when two dependency paths meet.
fn inherited_class_constraint(binder: &Binder, constraint: &TypeSymbol) -> Option<TypeSymbol> {
    let mut pending = alloc::vec![constraint];
    let mut visited = Vec::new();
    let mut base: Option<&TypeSymbol> = None;
    let conversions = crate::conversion::ReferenceConversions::in_scope(binder);
    while let Some(ty) = pending.pop() {
        if let Some(bounds) = binder.constraints_of_type_parameter(ty) {
            if !bounds.value_type && !visited.contains(&ty) {
                visited.push(ty);
                pending.extend(bounds.types.iter().rev());
            }
        } else if binder.model().get_by_symbol(ty)
            .is_some_and(|info| info.kind == crate::symbols::TypeKind::Class)
            && base.is_none_or(|previous| conversions.implicit(ty, previous))
        {
            base = Some(ty);
        }
    }
    base.cloned()
}

/// Only a type parameter used directly as a constraint establishes a dependency
/// (ECMA-334 4th ed 25.7, Constraints).
fn validate_constraint_dependencies(
    binder: &mut Binder,
    parameters: &[TypeParameter],
    positions: &alloc::collections::BTreeMap<&str, usize>,
    bounds: &[TypeParameterConstraints],
) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit { Unseen, Active, Complete }

    let mut visits = alloc::vec![Visit::Unseen; parameters.len()];
    let mut bases = alloc::vec![None; parameters.len()];
    let mut stack = Vec::new();
    for start in 0..parameters.len() {
        if visits[start] != Visit::Unseen {
            continue;
        }
        visits[start] = Visit::Active;
        stack.push((start, bounds[start].types.iter()));
        while let Some((from, constraints)) = stack.last_mut() {
            let Some(constraint) = constraints.next() else {
                // A completed dependency supplies its base. A dependency still on the stack
                // closes a reported cycle and contributes no second constraint conflict.
                bases[*from] = validate_constraint_consistency(
                    binder, &parameters[*from], &bounds[*from], positions, &bases,
                );
                visits[*from] = Visit::Complete;
                stack.pop();
                continue;
            };
            let TypeSymbol::Parameter(target) = constraint else { continue };
            let Some(&to) = positions.get(target.name.as_ref()) else { continue };
            match visits[to] {
                Visit::Unseen => {
                    visits[to] = Visit::Active;
                    stack.push((to, bounds[to].types.iter()));
                }
                Visit::Active => binder.report(Diagnostic::new(
                    DiagnosticKind::CircularConstraintDependency {
                        parameter: parameters[to].name.clone(),
                        dependent: parameters[*from].name.clone(),
                    },
                    parameters[to].span,
                )),
                Visit::Complete => {}
            }
        }
    }
}

/// The primary constraint a clause has written before the constraint being read (ECMA-334 7th ed,
/// 15.2.5: `class`, `struct`, `unmanaged`, or a class type; at most one, and first).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryConstraint {
    Class,
    Struct,
    Unmanaged,
}

/// The ORDER rules inside one clause (25.7): `class`/`struct`/`unmanaged` first and never two of
/// them, `new()` last and never with `struct` or `unmanaged`. `declared` is the span of the type
/// parameter the clause constrains, `None` when the declaration has no such parameter.
fn validate_constraint_order(
    binder: &mut Binder,
    clause: &TypeParameterConstraintClause,
    declared: Option<Span>,
    domain: Option<&ConstraintDomain<'_>>,
) -> TypeParameterConstraints {
    let mut primary: Option<PrimaryConstraint> = None;
    let mut bounds = TypeParameterConstraints::default();
    let unmanaged_is_a_type = clause.constraints.iter().any(|constraint| {
        matches!(constraint, SyntaxConstraint::Type(reference)
            if crate::declaration::is_unmanaged_constraint(reference))
    }) && binder.unmanaged_names_a_type().is_some();
    for (index, constraint) in clause.constraints.iter().enumerate() {
        match constraint {
            SyntaxConstraint::ReferenceType { span, .. } | SyntaxConstraint::ValueType(span) => {
                if let SyntaxConstraint::ReferenceType {
                    question: Some(question),
                    ..
                } = constraint
                {
                    binder.report_nullable_annotation(*question);
                }
                if index > 0 {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ClassOrStructConstraintMustBeFirst,
                        *span,
                    ));
                }
                primary.get_or_insert(if matches!(constraint, SyntaxConstraint::ValueType(_)) {
                    bounds.value_type = true;
                    PrimaryConstraint::Struct
                } else {
                    PrimaryConstraint::Class
                });
            }
            SyntaxConstraint::DefaultConstructor(span) => {
                match primary {
                    Some(PrimaryConstraint::Struct) => binder.report(Diagnostic::new(
                        DiagnosticKind::NewConstraintWithStructConstraint,
                        *span,
                    )),
                    Some(PrimaryConstraint::Unmanaged) => binder.report(Diagnostic::new(
                        DiagnosticKind::NewConstraintWithUnmanagedConstraint,
                        *span,
                    )),
                    Some(PrimaryConstraint::Class) | None => {}
                }
                if index + 1 != clause.constraints.len() {
                    binder
                        .report(Diagnostic::new(DiagnosticKind::NewConstraintMustBeLast, *span));
                }
            }
            SyntaxConstraint::Type(reference)
                if crate::declaration::is_notnull_constraint(reference) =>
            {
                binder.gate_feature(Feature::NotNullConstraint, reference.span);
            }
            SyntaxConstraint::Type(reference)
                if crate::declaration::is_unmanaged_constraint(reference) && !unmanaged_is_a_type =>
            {
                if index > 0 {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ClassOrStructConstraintMustBeFirst,
                        reference.span,
                    ));
                } else {
                    bounds.value_type = true;
                }
                binder.gate_feature(Feature::UnmanagedConstraint, reference.span);
                // The constraint's metadata names `System.Runtime.InteropServices.UnmanagedType`,
                // so a reference set without that type cannot express it.
                if binder
                    .model()
                    .get("System.Runtime.InteropServices", "UnmanagedType")
                    .is_none()
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::PredefinedTypeMissing {
                            full_name: "System.Runtime.InteropServices.UnmanagedType".into(),
                        },
                        reference.span,
                    ));
                }
                primary.get_or_insert(PrimaryConstraint::Unmanaged);
            }
            SyntaxConstraint::Type(reference) => {
                validate_constraint_type(
                    binder, reference, clause, declared, domain, primary, &mut bounds.types,
                );
            }
        }
    }
    bounds
}

/// The rules a named constraint obeys where it is written (ECMA-334 7th ed, 15.2.5): an
/// interface, a non-sealed class or a type parameter (CS0701), never `object`, `System.Array` or
/// `System.ValueType` (CS0702), no class type beside a primary constraint (CS0450, CS8380), and
/// no type parameter that has the `struct` or `unmanaged` constraint (CS0456, CS8379).
/// `primary` is the primary constraint written before this one.
///
/// **Silence when the model does not know the type.** `is_sealed` defaults to `false` for a
/// referenced or synthetic type, so a type we failed to decode is not reported -- the same safe
/// under-report the flag itself documents. A false CS0701 would refuse a legal program against an
/// assembly we merely could not read.
fn validate_constraint_type(
    binder: &mut Binder,
    reference: &lamella_syntax::ast::TypeRef,
    clause: &TypeParameterConstraintClause,
    declared: Option<Span>,
    domain: Option<&ConstraintDomain<'_>>,
    primary: Option<PrimaryConstraint>,
    named: &mut Vec<TypeSymbol>,
) {
    let annotated = binder.bind_annotated_type(reference, true);
    // A static class cannot be a constraint (ECMA-334 4th ed 17.1.1.3,
    // Static classes). Keep it out of the list used for class ordering
    // and duplicate checks, even when the class comes from metadata.
    let symbol = match binder.resolve_constraint_type(&annotated, reference, declared) {
        Ok(symbol) => symbol,
        Err(name) => {
            if domain.is_some() && declared.is_some() {
                binder.report(Diagnostic::new(DiagnosticKind::StaticClassConstraint(name), reference.span));
            }
            return;
        }
    };
    if symbol.is_error() {
        named.push(symbol);
        return;
    }
    if named.contains(&symbol) {
        binder.report(Diagnostic::new(
            DiagnosticKind::DuplicateConstraintType {
                constraint: binder.short_type_display(&symbol),
                parameter: clause.parameter.clone(),
            },
            reference.span,
        ));
        return;
    }
    // A type parameter that must be a value type is effectively sealed: the parameter it would
    // constrain could only ever be the same type. Reported at that parameter, where the
    // dependency is declared.
    if let TypeSymbol::Parameter(parameter) = &symbol {
        if let Some(constraints) = binder.constraints_of_type_parameter(&symbol)
            && constraints.value_type
            && let Some(dependent) = declared
        {
            binder.report(Diagnostic::new(
                DiagnosticKind::ValueTypeParameterAsConstraint {
                    parameter: parameter.name.clone(),
                    dependent: clause.parameter.clone(),
                    unmanaged: constraints.unmanaged,
                },
                dependent,
            ));
        }
        named.push(symbol);
        return;
    }
    let invalid = if binder.is_value_type(&symbol) {
        true
    } else {
        binder
            .model()
            .get_by_symbol(&symbol)
            .is_some_and(|info| info.is_sealed)
    };
    if invalid {
        binder.report(Diagnostic::new(
            DiagnosticKind::InvalidConstraintType {
                constraint: alloc::format!("{symbol}").into(),
            },
            reference.span,
        ));
        return;
    }
    let system_name = match &symbol {
        TypeSymbol::Special(SpecialType::Object) => Some("Object"),
        TypeSymbol::Named(parts) => match &parts[..] {
            [namespace, name] if &**namespace == "System" => Some(&**name),
            _ => None,
        },
        _ => None,
    };
    match system_name {
        Some("Object" | "Array" | "ValueType") => {
            binder.report(Diagnostic::new(
                DiagnosticKind::SpecialClassConstraint {
                    constraint: symbol.short_name().into(),
                },
                reference.span,
            ));
            return;
        }
        Some("Enum") => binder.gate_feature(Feature::EnumConstraint, reference.span),
        Some("Delegate" | "MulticastDelegate") => {
            binder.gate_feature(Feature::DelegateConstraint, reference.span);
        }
        _ => {}
    }
    let kind = binder.model().get_by_symbol(&symbol).map(|info| info.kind);
    if declared.is_some()
        && let Some(domain) = domain
        && matches!(kind, Some(crate::symbols::TypeKind::Interface | crate::symbols::TypeKind::Class))
        && !domain.can_expose(binder.model(), &symbol)
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::InaccessibleConstraint {
                constraint: binder.short_type_display(&symbol),
                declaration: domain.quoted.into(),
            },
            reference.span,
        ));
    }
    if kind == Some(crate::symbols::TypeKind::Interface) {
        named.push(symbol);
        return;
    }
    if kind != Some(crate::symbols::TypeKind::Class) {
        return;
    }
    if !named.is_empty() {
        binder.report(Diagnostic::new(
            DiagnosticKind::ClassTypeConstraintMustBeFirst {
                constraint: binder.short_type_display(&symbol),
            },
            reference.span,
        ));
        return;
    }
    // A class type is a primary constraint itself, so one written after another is refused --
    // except `System.Enum` beside any of them, and `System.Delegate` or `System.MulticastDelegate`
    // beside `class`, which narrow it rather than compete with it.
    let narrows = match primary {
        None => true,
        Some(PrimaryConstraint::Class) => {
            matches!(system_name, Some("Enum" | "Delegate" | "MulticastDelegate"))
        }
        Some(PrimaryConstraint::Struct | PrimaryConstraint::Unmanaged) => {
            system_name == Some("Enum")
        }
    };
    if !narrows {
        binder.report(Diagnostic::new(
            DiagnosticKind::ClassTypeConstraintWithPrimary {
                constraint: symbol.short_name().into(),
                unmanaged: primary == Some(PrimaryConstraint::Unmanaged),
            },
            reference.span,
        ));
    } else {
        named.push(symbol);
    }
}

/// `CS8345`: a field or an auto-implemented property whose type is BY-REF-LIKE, where it is not an
/// INSTANCE member of a `ref struct` (C# 7.2). The auto-property's case is the same rule: its
/// backing field is a field of that type.
///
/// **THE IMPORTED CASE IS THE ONE THAT MATTERS FIRST.** `System.Span<T>` is a `ref struct`, so
/// `class Buffer { Span<byte> data; }` is the shape this rule exists to refuse -- and it needs no
/// `ref struct` declared in this compilation to arise. Before the rule, that compiled clean and
/// stored a stack reference in a heap object.
///
///
///
///
///
/// What the language asks of a member a record declares in the place of one it would generate:
/// `GetHashCode()` and `ToString()` must override `object`'s, and `Equals(R)` must be an instance member,
/// public, return `bool` and, in a record that is not sealed, allow overriding. The parser has already
/// left out the generated member of that signature, so a member that fails here would otherwise go
/// unreached by a call through `object`. Called in the type's scope.
fn validate_record_members(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let Some(record) = &declaration.record else {
        return;
    };
    let has = |modifiers: &[Modifier], wanted: fn(&Modifier) -> bool| modifiers.iter().any(wanted);
    let sealed = has(&declaration.modifiers, |m| matches!(m, Modifier::Sealed));
    let own = declared_symbol(namespace, declaration);
    let mut written_equals = None;
    let mut written_hash = false;
    for member in &declaration.members {
        validate_record_member_name(binder, record, member);
        if let Member::Constructor { modifiers, parameters, initializer, name_span, .. } = member {
            if declaration.kind != TypeKind::Class || record.parameters.is_none()
                || *name_span == record.keyword_span || modifiers.contains(&Modifier::Static)
            {
                continue;
            }
            // A secondary constructor in a positional record class must chain through this
            // unless it is a copy constructor (C# 9.0 proposal, Records, Primary Constructor).
            let span = match initializer {
                Some(init) if init.kind == lamella_syntax::ast::ConstructorInitializerKind::This => continue,
                Some(init) => init.span,
                None => *name_span,
            };
            let copy = matches!(parameters.as_slice(), [other] if other.modifier.is_none()
                && binder.canonicalize(&parameter_symbol(other)) == binder.current_type_as_value());
            if !copy {
                binder.report(Diagnostic::new(DiagnosticKind::RecordConstructorMustChainToThis, span));
            }
            continue;
        }
        let Member::Method {
            modifiers,
            return_type,
            name,
            type_parameters,
            parameters,
            is_vararg: false,
            explicit_interface: None,
            name_span,
            ..
        } = member
        else {
            continue;
        };
        if !type_parameters.is_empty() {
            continue;
        }
        let signature = || method_signature(&declaration.name, name, parameters);
        let is_static = has(modifiers, |m| matches!(m, Modifier::Static));
        if parameters.is_empty() && (&**name == "GetHashCode" || &**name == "ToString") {
            if &**name == "GetHashCode" && *name_span != record.keyword_span {
                written_hash = true;
            }
            if is_static || !has(modifiers, |m| matches!(m, Modifier::Override)) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RecordMemberNotOverriding { member: signature() },
                    *name_span,
                ));
            }
            continue;
        }
        if &**name == "Deconstruct" && is_static {
            let positional = declaration.record.as_ref().and_then(|record| record.parameters.as_ref());
            let same = positional.is_some_and(|positional| {
                positional.len() == parameters.len()
                    && positional.iter().zip(parameters).all(|(positional, declared)| {
                        matches!(declared.modifier, Some(ParameterModifier::Out))
                            && binder.canonicalize(&bind_type(&positional.ty)) == binder.canonicalize(&bind_type(&declared.ty))
                    })
            });
            if same {
                binder.report(Diagnostic::new(DiagnosticKind::RecordMemberStatic { member: signature() }, *name_span));
            }
            continue;
        }
        let [only] = &parameters[..] else {
            continue;
        };
        if &**name != "Equals" || only.modifier.is_some() {
            continue;
        }
        let parameter_type = binder.canonicalize(&parameter_symbol(only));
        if *name_span != record.keyword_span && parameter_type == binder.current_type_as_value() {
            written_equals = Some(*name_span);
        }
        if parameter_type != own {
            continue;
        }
        let overridable = has(modifiers, |m| matches!(m, Modifier::Virtual | Modifier::Abstract | Modifier::Override))
            && !has(modifiers, |m| matches!(m, Modifier::Sealed));
        if !sealed && !overridable {
            binder.report(Diagnostic::new(
                DiagnosticKind::RecordMemberNotOverridable { member: signature() },
                *name_span,
            ));
        } else if is_static {
            binder.report(Diagnostic::new(DiagnosticKind::RecordMemberStatic { member: signature() }, *name_span));
        }
        if !has(modifiers, |m| matches!(m, Modifier::Public)) {
            binder.report(Diagnostic::new(DiagnosticKind::RecordMemberNotPublic { member: signature() }, *name_span));
        }
        if binder.canonicalize(&bind_type(return_type)) != TypeSymbol::Special(SpecialType::Boolean) {
            binder.report(Diagnostic::new(
                DiagnosticKind::RecordMemberReturn { member: signature(), expected: "bool" },
                *name_span,
            ));
        }
    }
    if let Some(span) = written_equals.filter(|_| !written_hash) {
        binder.report(Diagnostic::new(
            DiagnosticKind::RecordEqualsWithoutGetHashCode { name: declaration.name.clone() },
            span,
        ));
    }
}

/// Reports a record member named `Clone` at its declaration (C# 9.0 proposal, Records).
fn validate_record_member_name(binder: &mut Binder, record: &RecordParts, member: &Member) {
    let mut check = |name: &str, span: Span| {
        if name == "Clone" {
            // A generated positional property gets its name from the corresponding parameter.
            let span = if span == record.keyword_span {
                record.parameters.as_deref().unwrap_or_default().iter()
                    .find(|p| &*p.name == name).map_or(span, |p| p.name_span)
            } else {
                span
            };
            binder.report(Diagnostic::new(DiagnosticKind::RecordMemberNamedClone, span));
        }
    };
    match member {
        Member::Method { name, name_span, explicit_interface: None, .. }
        | Member::Property { name, name_span, explicit_interface: None, .. }
        | Member::Event { name, name_span, explicit_interface: None, .. } => check(name, *name_span),
        Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
            for declarator in declarators {
                check(&declarator.name, declarator.span);
            }
        }
        Member::NestedType(nested) => match nested.as_ref() {
            NamespaceMember::Type(ty) => check(&ty.name, ty.name_span),
            NamespaceMember::Enum(ty) => check(&ty.name, ty.name_span),
            NamespaceMember::Delegate(ty) => check(&ty.name, ty.name_span),
            NamespaceMember::Namespace(_) => {}
        },
        _ => {}
    }
}

/// The language-version error at each interface a `ref struct` names in its base list, in every part of a partial
/// declaration, as csc reports it: C# 13's "ref struct interfaces", which is above every version this build
/// selects, so the error for the version being compiled is always given. A base that is not an interface is CS0527's
/// matter, and one that does not resolve is CS0246's.
fn gate_ref_struct_interfaces(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let is_ref_struct = matches!(declaration.kind, TypeKind::Struct)
        && declaration.modifiers.iter().any(|m| matches!(m, Modifier::Ref));
    if !is_ref_struct || declaration.bases.is_empty() {
        return;
    }
    binder.enter_type(declared_symbol(namespace, declaration));
    for reference in &declaration.bases {
        let base = binder.canonicalize(&bind_type(reference));
        let is_interface = binder
            .model()
            .get_by_symbol(&base)
            .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface);
        if is_interface {
            let current = binder.language_version();
            binder.report(Diagnostic::new(
                DiagnosticKind::FeatureRequiresLaterVersion {
                    feature: "ref struct interfaces".into(),
                    required: "13.0".into(),
                    current,
                },
                reference.span,
            ));
        }
    }
    binder.exit_type();
}

fn validate_by_ref_like_fields(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    binder.enter_type(declared_symbol(namespace, declaration));
    let declaring_is_by_ref_like = matches!(declaration.kind, TypeKind::Struct)
        && declaration
            .modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Ref));
    for member in &declaration.members {
        let Member::Field { modifiers, ty, .. } = member else {
            continue;
        };
        if restricted_type_name(ty).is_some() {
            continue;
        }
        let field_ty = binder.canonicalize(&bind_type(ty));
        if !binder.type_is_by_ref_like(&field_ty) {
            continue;
        }
        let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static));
        if declaring_is_by_ref_like && !is_static {
            continue;
        }
        binder.report(Diagnostic::new(
            DiagnosticKind::ByRefLikeFieldType {
                ty: field_ty.to_string().into(),
            },
            ty.span,
        ));
    }
    let is_interface = matches!(declaration.kind, TypeKind::Interface);
    for member in &declaration.members {
        let Member::Property {
            modifiers,
            ty,
            getter,
            setter,
            ..
        } = member
        else {
            continue;
        };
        if !is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), is_interface)
            || restricted_type_name(ty).is_some()
        {
            continue;
        }
        let property_ty = binder.canonicalize(&bind_type(ty));
        if !binder.type_is_by_ref_like(&property_ty) {
            continue;
        }
        let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static));
        if declaring_is_by_ref_like && !is_static {
            continue;
        }
        binder.report(Diagnostic::new(
            DiagnosticKind::ByRefLikeFieldType {
                ty: property_ty.to_string().into(),
            },
            ty.span,
        ));
    }
    binder.exit_type();
}

/// The modifiers and unsafe context apply to the whole list. Each name declares a
/// separate member (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
fn validate_buffer_declarations(binder: &mut Binder, enclosing: &TypeSymbol, declaration: &TypeDecl) {
    use lamella_syntax::ast::BufferModifierError;

    for member in &declaration.members {
        let Member::Field { buffer: Some(buffer), ty, declarators, .. } = member else {
            continue;
        };
        let Some(first) = declarators.first() else { continue };
        binder.require_unsafe_context(first.name_span);
        if declaration.kind != TypeKind::Struct {
            for item in declarators {
                binder.report(Diagnostic::new(DiagnosticKind::BufferOutsideStruct, item.name_span));
            }
        }
        for error in &buffer.modifier_errors {
            let (kind, span) = match error {
                BufferModifierError::Duplicate(modifier, span) => {
                    (DiagnosticKind::DuplicateBufferModifier(modifier.clone()), *span)
                }
                BufferModifierError::Invalid(modifier) if &**modifier == "abstract" => {
                    (DiagnosticKind::AbstractBufferField, first.name_span)
                }
                BufferModifierError::Invalid(modifier) => (
                    DiagnosticKind::ModifierNotValidForItem { modifier: modifier.clone() },
                    first.name_span,
                ),
            };
            binder.report(Diagnostic::new(kind, span));
        }
        let element = binder.resolve_buffer_element(enclosing, ty);
        for (item, size) in declarators.iter().zip(&buffer.sizes) {
            binder.evaluate_buffer_length(enclosing, &item.name, size, element);
        }
    }
}

/// Check each member where it is written. Any part of the struct can supply
/// the readonly modifier (ECMA-334 7th ed 16.2.2, Struct modifiers, and
/// 16.2.4, Partial modifier).
fn check_readonly_declarations(binder: &mut Binder, enclosing: &TypeSymbol, declaration: &TypeDecl) {
    if declaration.kind != TypeKind::Struct
        || !binder.model().get_by_symbol(enclosing).is_some_and(|info| info.readonly.is_struct)
    {
        return;
    }
    let seventh_edition = matches!(
        binder.language_version(), LanguageVersion::CSharp7_2 | LanguageVersion::CSharp7_3
    );
    for member in &declaration.members {
        match member {
            Member::Field { modifiers, declarators, buffer, .. } => {
                // The grammar distinguishes a fixed-size buffer from a field
                // (ECMA-334 7th ed 16.3, Struct members).
                if (seventh_edition && buffer.is_some())
                    || modifiers.iter().any(|m| matches!(m, Modifier::Const | Modifier::Static | Modifier::Readonly))
                {
                    continue;
                }
                for field in declarators {
                    binder.report(Diagnostic::new(DiagnosticKind::ReadonlyStructField, field.name_span));
                }
            }
            Member::Property { modifiers, getter, setter: Some(setter), name_span, .. }
                if !setter.is_init && !modifiers.contains(&Modifier::Static) =>
            {
                let automatic = is_auto_property(modifiers, getter.as_ref(), Some(setter), false);
                if automatic || seventh_edition {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ReadonlyStructSetter { automatic }, *name_span,
                    ));
                }
            }
            Member::EventField { modifiers, declarators, .. } => {
                // The definition of a field-like event excludes external and
                // abstract events (ECMA-334 7th ed 15.8.2, Field-like events).
                let forbidden = if seventh_edition {
                    !modifiers.contains(&Modifier::Extern) && !modifiers.contains(&Modifier::Abstract)
                } else {
                    !modifiers.contains(&Modifier::Static)
                };
                if forbidden {
                    for event in declarators {
                        binder.report(Diagnostic::new(DiagnosticKind::ReadonlyStructEvent, event.name_span));
                    }
                }
            }
            _ => {}
        }
    }
}

fn validate_volatile_fields(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let type_full = qualified_type_name(namespace, &declaration.name);
    binder.enter_type(declared_symbol(namespace, declaration));
    for member in &declaration.members {
        let Member::Field {
            modifiers,
            ty,
            declarators,
            ..
        } = member
        else {
            continue;
        };
        if !modifiers.iter().any(|m| matches!(m, Modifier::Volatile)) {
            continue;
        }
        if modifiers.contains(&Modifier::Readonly) {
            for declarator in declarators {
                binder.report(Diagnostic::new(
                    DiagnosticKind::ReadonlyVolatileField(
                        alloc::format!("{type_full}.{}", declarator.name).into(),
                    ),
                    declarator.span,
                ));
            }
        }
        let field_ty = binder.native_type_at(ty, false)
            .unwrap_or_else(|| binder.canonicalize(&bind_type(ty)));
        if is_permitted_volatile_type(binder, &field_ty) {
            continue;
        }
        let rendered = field_ty.to_string();
        for declarator in declarators {
            binder.report(Diagnostic::new(
                DiagnosticKind::VolatileFieldType {
                    field: alloc::format!("{type_full}.{}", declarator.name).into(),
                    ty: rendered.clone().into(),
                },
                declarator.span,
            ));
        }
    }
    binder.exit_type();
}

/// The declaration rules for a `required` member (C# 11), measured against csc one compilation per
/// row. Three diagnostics, and which one a member draws depends on WHY it cannot be required:
///
///
/// **THE VISIBILITY RULE IS NOT THE ACCESSIBILITY-DOMAIN MASK, AND A MEASURED ROW PROVES IT.**
/// `protected class C { protected required int F; }` draws `CS9032` even though the member and the
/// type have the SAME declared accessibility -- because a `protected` MEMBER is reachable from
/// types derived from `C`, while a `protected` TYPE is reachable from types derived from its
/// ENCLOSING type, and those are different sets. [`access_mask`] collapses both to one "derived"
/// bit and so cannot express it. So `protected` and `protected internal` are refused outright, and
/// only the `internal`/`public` half is compared by domain.
///
/// The rule this all serves: **whoever can construct the type must be able to set the member**,
/// since an object initializer is one of only two ways to satisfy one.
fn validate_required_members(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    if declaration.modifiers.iter().any(|m| matches!(m, Modifier::Required)) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: "required".into(),
            },
            declaration.span,
        ));
    }
    let type_full = qualified_type_name(namespace, &declaration.name);
    let type_mask = effective_type_mask(binder.model(), &declared_symbol(namespace, declaration));
    for member in &declaration.members {
        if matches!(member, Member::Destructor { .. }) {
            continue;
        }
        let Some(modifiers) = member_modifiers(member) else {
            continue;
        };
        if !modifiers.iter().any(|m| matches!(m, Modifier::Required)) {
            continue;
        }
        let settable = match member {
            Member::Field {
                modifiers,
                declarators,
                ..
            } => {
                let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static))
                    || modifiers.iter().any(|m| matches!(m, Modifier::Const));
                let is_readonly = modifiers.iter().any(|m| matches!(m, Modifier::Readonly));
                if is_static {
                    None
                } else {
                    Some(
                        declarators
                            .iter()
                            .map(|declarator| (declarator.name.clone(), !is_readonly))
                            .collect::<Vec<_>>(),
                    )
                }
            }
            Member::Property {
                modifiers,
                name,
                setter,
                ..
            } => {
                if modifiers.iter().any(|m| matches!(m, Modifier::Static)) {
                    None
                } else {
                    Some(alloc::vec![(name.clone(), setter.is_some())])
                }
            }
            _ => None,
        };
        let Some(members) = settable else {
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem {
                    modifier: "required".into(),
                },
                member_span(member),
            ));
            continue;
        };
        let accessibility = crate::declaration::accessibility_of(modifiers);
        for (name, is_settable) in members {
            let qualified = alloc::format!("{type_full}.{name}");
            if !is_settable {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RequiredMemberMustBeSettable {
                        member: qualified.clone().into(),
                    },
                    member_span(member),
                ));
            }
            if !required_member_is_visible_enough(accessibility, type_mask) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RequiredMemberLessVisible {
                        member: qualified.into(),
                        containing_type: type_full.clone().into(),
                    },
                    member_span(member),
                ));
            }
        }
    }
}

/// Whether a `required` member declared with `accessibility` is reachable from everywhere its
/// containing type is (whose effective domain is `type_mask`). See
/// [`validate_required_members`] for why `protected` cannot be answered by the mask alone.
fn required_member_is_visible_enough(accessibility: Accessibility, type_mask: u8) -> bool {
    match accessibility {
        Accessibility::Public => true,
        Accessibility::Internal => type_mask & access_mask(Accessibility::Internal) == type_mask,
        Accessibility::Protected | Accessibility::ProtectedInternal | Accessibility::Private => {
            false
        }
    }
}

/// A member's modifier list, for the checks that care about one regardless of member kind.
/// `None` for a member kind that has none of its own.
fn member_modifiers(member: &Member) -> Option<&[Modifier]> {
    match member {
        Member::Field { modifiers, .. }
        | Member::Method { modifiers, .. }
        | Member::Constructor { modifiers, .. }
        | Member::Property { modifiers, .. }
        | Member::EventField { modifiers, .. }
        | Member::Indexer { modifiers, .. }
        | Member::Operator { modifiers, .. }
        | Member::Destructor { modifiers, .. } => Some(modifiers),
        _ => None,
    }
}

/// Whether `modifiers` write `private protected`, in either order.
pub(crate) fn is_private_protected(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Private) && modifiers.contains(&Modifier::Protected)
}

/// Refuses `private protected` (C# 7.2) on the members of `declaration` and their accessors below C# 7.2, with the
/// language-version error where csc reports it: see [`private_protected_sites`]. A nested type is refused at its
/// name where its own declaration is bound (`bind_namespace_member`), as a top-level one is.
fn gate_private_protected_members(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        for span in private_protected_sites(member) {
            binder.gate_feature(Feature::PrivateProtected, span);
        }
    }
}

/// Where csc reports a `private protected` member, member by member: at the name of a method, a
/// constructor, a property or an event with accessors; at the first declarator of a field; at each declarator of a
/// field-like event; at `this` for an indexer; at the operator token of an operator; at the target type of a
/// conversion operator; and at the keyword of an accessor of a property or an indexer. A destructor and an explicit
/// interface member have no site: csc refuses any modifier on either with CS0106, at every version.
fn private_protected_sites(member: &Member) -> Vec<Span> {
    let mut sites = Vec::new();
    let (modifiers, own): (&[Modifier], Vec<Span>) = match member {
        Member::Field { modifiers, declarators, .. } => {
            (modifiers, declarators.first().map(|declarator| declarator.span).into_iter().collect())
        }
        Member::EventField { modifiers, declarators, .. } => {
            (modifiers, declarators.iter().map(|declarator| declarator.span).collect())
        }
        Member::Method { modifiers, name_span, explicit_interface: None, .. }
        | Member::Constructor { modifiers, name_span, .. }
        | Member::Property { modifiers, name_span, explicit_interface: None, .. }
        | Member::Event { modifiers, name_span, explicit_interface: None, .. }
        | Member::Indexer { modifiers, name_span, explicit_interface: None, .. } => (modifiers, alloc::vec![*name_span]),
        Member::Operator { modifiers, operator_span, .. } => (modifiers, alloc::vec![*operator_span]),
        Member::ConversionOperator { modifiers, target, .. } => (modifiers, alloc::vec![target.span]),
        _ => return sites,
    };
    if is_private_protected(modifiers) {
        sites.extend(own);
    }
    if let Member::Property { getter, setter, explicit_interface: None, .. }
    | Member::Indexer { getter, setter, explicit_interface: None, .. } = member
    {
        for accessor in [getter, setter].into_iter().flatten() {
            if is_private_protected(&accessor.modifiers) {
                sites.push(accessor.keyword_span);
            }
        }
    }
    sites
}

/// The span a member-level diagnostic lands on.
fn member_span(member: &Member) -> Span {
    match member {
        Member::Field { span, .. }
        | Member::Method { span, .. }
        | Member::Constructor { span, .. }
        | Member::Property { span, .. }
        | Member::EventField { span, .. }
        | Member::Indexer { span, .. }
        | Member::Operator { span, .. }
        | Member::Destructor { span, .. } => *span,
        _ => Span::empty_at(0),
    }
}

/// Checks the type of a volatile field (ECMA-334 2nd ed 17.4.3, Volatile fields).
/// An unresolved type leaves the diagnostic to name resolution.
fn is_permitted_volatile_type(binder: &Binder, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Parameter(_) => binder.satisfies_reference_type_constraint(ty),
        TypeSymbol::Special(special) => matches!(
            special,
            SpecialType::SByte
                | SpecialType::NInt
                | SpecialType::NUInt
                | SpecialType::Byte
                | SpecialType::Int16
                | SpecialType::UInt16
                | SpecialType::Int32
                | SpecialType::UInt32
                | SpecialType::Char
                | SpecialType::Single
                | SpecialType::Boolean
                | SpecialType::String
                | SpecialType::Object
        ),
        TypeSymbol::Array { .. } => true,
        TypeSymbol::Named(_) => match binder.model().get_by_symbol(ty) {
            Some(info) => match info.kind {
                crate::symbols::TypeKind::Class
                | crate::symbols::TypeKind::Interface
                | crate::symbols::TypeKind::Delegate => true,
                crate::symbols::TypeKind::Enum => enum_underlying_permitted(binder.model(), ty),
                crate::symbols::TypeKind::Struct => false,
            },
            None => true,
        },
        TypeSymbol::Instantiation { definition, arguments } => {
            let declared_type = crate::symbols::definition_symbol(definition, arguments.len());
            is_permitted_volatile_type(binder, &declared_type)
        }
        TypeSymbol::Pointer(_) | TypeSymbol::ByRef(_) | TypeSymbol::Error => true,
    }
}

/// Checks the enum's underlying type against the six integer types permitted for a
/// volatile enum field (ECMA-334 2nd ed 17.4.3, Volatile fields).
fn enum_underlying_permitted(model: &Model, ty: &TypeSymbol) -> bool {
    matches!(
        model.enum_underlying(ty),
        Some(
            SpecialType::SByte
                | SpecialType::Byte
                | SpecialType::Int16
                | SpecialType::UInt16
                | SpecialType::Int32
                | SpecialType::UInt32
        )
    )
}

/// Operators cannot hide another operator with `new`. Class and struct operators also require
/// both `public` and `static` (ECMA-334 2nd ed 17.9, ECMA-334 4th ed 17.9, C# 3.0 spec, 10.10,
/// C# 4.0 spec, 10.10, ECMA-334 5th ed 15.10.1, ECMA-334 6th ed 14.10.1, ECMA-334 7th ed 15.10.1).
fn validate_operator_modifiers(binder: &mut Binder, declaration: &TypeDecl) {
    let requires_public_static = matches!(declaration.kind, TypeKind::Class | TypeKind::Struct);
    for member in &declaration.members {
        let (modifiers, span, name_span, signature) = match member {
            Member::Operator {
                operator,
                operator_span,
                parameters,
                modifiers,
                span,
                ..
            } => (
                modifiers,
                *span,
                *operator_span,
                alloc::format!(
                    "{}.operator {}({})",
                    declaration.name,
                    operator_source_symbol(*operator),
                    parameter_type_list(parameters)
                ),
            ),
            Member::ConversionOperator {
                direction,
                target,
                parameters,
                modifiers,
                span,
                ..
            } => {
                let keyword = match direction {
                    ConversionDirection::Implicit => "implicit",
                    ConversionDirection::Explicit => "explicit",
                };
                let target_ty = binder.canonicalize(&bind_type(target));
                (
                    modifiers,
                    *span,
                    target.span,
                    alloc::format!(
                        "{}.{} operator {}({})",
                        declaration.name,
                        keyword,
                        target_ty,
                        parameter_type_list(parameters)
                    ),
                )
            }
            _ => continue,
        };
        if modifiers.contains(&Modifier::New) {
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem { modifier: "new".into() },
                name_span,
            ));
        }
        let public_and_static = modifiers.iter().any(|m| matches!(m, Modifier::Public))
            && modifiers.iter().any(|m| matches!(m, Modifier::Static));
        if requires_public_static && !public_and_static && !static_operator_container(binder, declaration) {
            binder.report(Diagnostic::new(
                DiagnosticKind::OperatorMustBeStaticAndPublic {
                    signature: signature.into(),
                },
                span,
            ));
        }
    }
}

// The modifier check runs before the binder enters the declaring type.
// Identify its part by file and offset so an unrelated class with the
// same name cannot suppress a modifier error.
fn static_operator_container(binder: &Binder, declaration: &TypeDecl) -> bool {
    if declaration.kind != TypeKind::Class {
        return false;
    }
    let origin = (binder.source_unit, declaration.span.start);
    declaration.modifiers.contains(&Modifier::Static)
        || (declaration.modifiers.contains(&Modifier::Partial)
            && binder.static_partial_classes.iter().any(|key| {
                binder.model().source_parts.get(key).is_some_and(|parts| parts.contains_key(&origin))
            }))
}

fn explicit_member_name_span(member: &Member) -> Option<Span> {
    match member {
        Member::Method { name_span, explicit_interface: Some(_), .. }
        | Member::Property { name_span, explicit_interface: Some(_), .. }
        | Member::Event { name_span, explicit_interface: Some(_), .. }
        | Member::Indexer { name_span, explicit_interface: Some(_), .. } => Some(*name_span),
        _ => None,
    }
}

/// An explicit implementation cannot set its own accessibility or declare
/// a virtual, abstract or overriding member (ECMA-334 2nd ed 20.4.1,
/// Explicit interface member implementations). This also rules out
/// `sealed`, which requires `override` (17.5, Methods).
fn check_explicit_member_modifiers(binder: &mut Binder, modifiers: &[Modifier], span: Span) {
    let has = |modifier| modifiers.contains(&modifier);
    let public = has(Modifier::Public);
    let protected = has(Modifier::Protected);
    let internal = has(Modifier::Internal);
    let private = has(Modifier::Private);
    let paired = protected && !public && (internal != private);
    for (invalid, name) in [
        (has(Modifier::Abstract), "abstract"),
        (has(Modifier::Sealed), "sealed"),
        (public, "public"),
        (protected && !paired, "protected"),
        (internal && !paired, "internal"),
        (private && !paired, "private"),
        (internal && paired, "protected internal"),
        (private && paired, "private protected"),
        (has(Modifier::Virtual), "virtual"),
        (has(Modifier::Override), "override"),
    ] {
        if invalid {
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem { modifier: name.into() },
                span,
            ));
        }
    }
}

/// An explicit implementation declared `static` implements a static abstract member, which C# 11
/// admits. Below C# 11 an explicit implementation cannot be static (ECMA-334 2nd ed 20.4.1, Explicit
/// interface member implementations), and csc reports the modifier with CS8703 against C# 11.
fn gate_static_explicit_implementation(binder: &mut Binder, modifiers: &[Modifier], span: Span) {
    let current = binder.language_version();
    let required = Feature::StaticAbstractMembersInInterfaces.introduced_in();
    if modifiers.contains(&Modifier::Static) && current < required {
        binder.report(Diagnostic::new(
            DiagnosticKind::InterfaceMemberModifier { modifier: "static".into(), current, required },
            span,
        ));
    }
}

/// Checks method modifier combinations (ECMA-334 2nd ed 17.5, Methods).
/// Properties, events and indexers follow the method rules for virtual dispatch
/// (ECMA-334 2nd ed 17.6, Properties, 17.7, Events, and 17.8, Indexers).
fn validate_inheritance_modifier_pairs(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.kind == TypeKind::Class
        && (declaration.modifiers.contains(&Modifier::Static)
            || (declaration.modifiers.contains(&Modifier::Partial)
                && binder.is_static_class(&binder.current_type_as_value())))
    {
        validate_static_class_members(binder, declaration);
    }
    let interface = declaration.kind == TypeKind::Interface;
    for member in &declaration.members {
        let (kind, modifiers) = match member {
            Member::Method { modifiers, .. } => ("method", modifiers),
            Member::Property { modifiers, .. } | Member::Indexer { modifiers, .. } => ("property", modifiers),
            Member::Event { modifiers, .. }
            | Member::EventField { modifiers, .. } => ("event", modifiers),
            _ => continue,
        };
        if let Some(span) = explicit_member_name_span(member) {
            if !interface {
                if !matches!(member, Member::Indexer { .. }) {
                    gate_static_explicit_implementation(binder, modifiers, span);
                }
                check_explicit_member_modifiers(binder, modifiers, span);
            }
            continue;
        }
        let has = |m| modifiers.contains(&m);
        let bad_override =
            has(Modifier::Override) && (has(Modifier::New) || has(Modifier::Virtual));
        let bad_abstract = has(Modifier::Abstract)
            && (has(Modifier::Extern) || has(Modifier::Sealed) || has(Modifier::Virtual));
        let check_pairs = interface || !has(Modifier::Static);
        let private = if interface {
            written_accessibility(modifiers) == Some(Accessibility::Private)
        } else {
            accessibility_of(modifiers) == Accessibility::Private
        };
        let virtual_or_abstract = has(Modifier::Virtual) || has(Modifier::Abstract);
        let struct_method = kind == "method" && declaration.kind == TypeKind::Struct;
        let bad_private = !interface && private
            && ((check_pairs && (virtual_or_abstract || has(Modifier::Override)))
                || (struct_method && virtual_or_abstract));
        if !bad_private && !(check_pairs && (bad_override || bad_abstract)) {
            continue;
        }
        let declaring = binder.short_type_display(&binder.current_type_as_value());
        let report = |binder: &mut Binder, name: Box<str>, span| {
            let error = if private {
                DiagnosticKind::VirtualOrAbstractMemberIsPrivate { member: name }
            } else if bad_override {
                DiagnosticKind::OverrideIsNewOrVirtual(name)
            } else if has(Modifier::Extern) {
                DiagnosticKind::AbstractExternMember(name)
            } else if has(Modifier::Sealed) {
                DiagnosticKind::AbstractSealedMember(name)
            } else {
                DiagnosticKind::AbstractVirtualMember { kind, member: name }
            };
            binder.report(Diagnostic::new(error, span));
        };
        match member {
            Member::Method {
                name,
                name_span,
                type_parameters,
                constraints,
                parameters,
                span,
                ..
            } => {
                if check_pairs {
                    let method = diagnostic_method_signature(
                        binder, &declaring, name, type_parameters, constraints, parameters,
                    );
                    report(binder, method, *name_span);
                } else {
                    report(binder, method_signature(&declaration.name, name, parameters), *span);
                }
            }
            Member::Property {
                name, name_span, ..
            }
            | Member::Event {
                name, name_span, ..
            } => {
                report(
                    binder,
                    alloc::format!("{declaring}.{name}").into(),
                    *name_span,
                );
            }
            Member::Indexer {
                parameters,
                name_span,
                ..
            } => {
                let arguments = diagnostic_parameter_list(binder, parameters);
                report(
                    binder,
                    alloc::format!("{declaring}.this[{arguments}]").into(),
                    *name_span,
                );
            }
            Member::EventField { declarators, .. } => {
                for event in declarators {
                    report(
                        binder,
                        alloc::format!("{declaring}.{}", event.name).into(),
                        event.span,
                    );
                }
            }
            _ => {}
        }
    }
}

fn diagnostic_parameter_list(binder: &mut Binder, parameters: &[Parameter]) -> String {
    diagnostic_parameter_list_with(binder, parameters, IdentifierStyle::Plain)
}

fn diagnostic_parameter_list_with(
    binder: &mut Binder,
    parameters: &[Parameter],
    style: IdentifierStyle,
) -> String {
    let mut list = String::new();
    for (index, parameter) in parameters.iter().enumerate() {
        if index != 0 {
            list.push_str(", ");
        }
        list.push_str(match parameter.modifier {
            Some(ParameterModifier::Ref) => "ref ",
            Some(ParameterModifier::Out) => "out ",
            Some(ParameterModifier::In | ParameterModifier::ConflictingInput { .. }) => "in ",
            Some(ParameterModifier::Params) => "params ",
            None => "",
        });
        let ty = binder.quietly(|b| b.resolve_type_ref(&parameter.ty));
        list.push_str(&binder.short_type_display_with(&ty, style));
    }
    list
}

fn diagnostic_method_signature(
    binder: &mut Binder,
    declaring: &str,
    name: &str,
    type_parameters: &[TypeParameter],
    constraints: &[TypeParameterConstraintClause],
    parameters: &[Parameter],
) -> Box<str> {
    diagnostic_method_signature_with(
        binder, declaring, name, type_parameters, constraints, parameters, IdentifierStyle::Plain,
    )
}

fn diagnostic_method_signature_with(
    binder: &mut Binder,
    declaring: &str,
    name: &str,
    type_parameters: &[TypeParameter],
    constraints: &[TypeParameterConstraintClause],
    parameters: &[Parameter],
    style: IdentifierStyle,
) -> Box<str> {
    let names: Vec<_> = type_parameters.iter().map(|p| p.name.clone()).collect();
    let method = quoted_type_name(name, &names);
    let arguments = binder.quietly(|b| {
        let entered = b.enter_type_parameters(type_parameters, constraints);
        let list = diagnostic_parameter_list_with(b, parameters, style);
        b.exit_type_parameters(entered);
        list
    });
    alloc::format!("{declaring}.{method}({arguments})").into()
}

/// Checks members written in a static class (ECMA-334 4th ed 17.1.1.3, Static classes).
fn validate_static_class_members(binder: &mut Binder, declaration: &TypeDecl) {
    let declaring = binder.short_type_display(&binder.current_type_as_value());
    let report = |binder: &mut Binder, member, span| {
        binder.report(Diagnostic::new(DiagnosticKind::InstanceMemberInStaticClass { member }, span));
    };
    for member in &declaration.members {
        validate_static_member_accessibility(binder, &declaring, member);
        match member {
            Member::Operator { operator, operator_span, parameters, modifiers, .. } => {
                let token = operator_source_symbol(*operator);
                let name = alloc::format!("{declaring}.operator {token}");
                check_static_operator(binder, name, parameters, modifiers, *operator_span);
            }
            Member::ConversionOperator { direction, target, parameters, modifiers, .. } => {
                let keyword = match direction {
                    ConversionDirection::Implicit => "implicit",
                    ConversionDirection::Explicit => "explicit",
                };
                let ty = binder.quietly(|b| b.resolve_type_ref(target));
                let name = alloc::format!("{declaring}.{keyword} operator {}", binder.short_type_display(&ty));
                check_static_operator(binder, name, parameters, modifiers, target.span);
            }
            Member::Destructor { name_span, .. } => {
                binder.report(Diagnostic::new(DiagnosticKind::DestructorInStaticClass, *name_span));
            }
            Member::Indexer { parameters, name_span, .. } => {
                let name = static_indexer_name(binder, &declaring, parameters);
                binder.report(Diagnostic::new(DiagnosticKind::IndexerInStaticClass(name), *name_span));
            }
            Member::Constructor { name, name_span, modifiers, .. }
                if *name == declaration.name && !modifiers.contains(&Modifier::Static) =>
            {
                binder.report(Diagnostic::new(DiagnosticKind::InstanceConstructorInStaticClass, *name_span));
            }
            Member::Field { modifiers, declarators, .. }
                if !modifiers.contains(&Modifier::Static) && !modifiers.contains(&Modifier::Const) =>
            {
                for field in declarators {
                    report(binder, alloc::format!("{declaring}.{}", field.name).into(), field.span);
                }
            }
            Member::Property { modifiers, name, name_span, .. }
                if !modifiers.contains(&Modifier::Static) =>
            {
                report(binder, alloc::format!("{declaring}.{name}").into(), *name_span);
            }
            Member::Method { modifiers, name, name_span, .. }
            | Member::Event { modifiers, name, name_span, .. }
                if !modifiers.contains(&Modifier::Static) =>
            {
                report(binder, name.clone(), *name_span);
            }
            Member::EventField { modifiers, declarators, .. }
                if !modifiers.contains(&Modifier::Static) =>
            {
                for event in declarators {
                    report(binder, event.name.clone(), event.span);
                }
            }
            _ => {}
        }
    }
}

fn check_static_operator(
    binder: &mut Binder,
    name: String,
    parameters: &[Parameter],
    modifiers: &[Modifier],
    span: Span,
) {
    let arguments = binder.quietly(|b| diagnostic_parameter_list(b, parameters));
    let member: Box<str> = alloc::format!("{name}({arguments})").into();
    if modifiers.contains(&Modifier::Protected) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ProtectedMemberInStaticClass { member: member.clone() },
            span,
        ));
    }
    binder.report(Diagnostic::new(DiagnosticKind::OperatorInStaticClass(member), span));
}

fn static_indexer_name(binder: &mut Binder, declaring: &str, parameters: &[Parameter]) -> Box<str> {
    let arguments = binder.quietly(|b| diagnostic_parameter_list(b, parameters));
    alloc::format!("{declaring}.this[{arguments}]").into()
}

/// Checks the declared accessibility of a static class member and its accessors
/// (ECMA-334 4th ed 17.1.1.3, Static classes).
fn validate_static_member_accessibility(binder: &mut Binder, declaring: &str, member: &Member) {
    let report = |binder: &mut Binder, member, span| {
        binder.report(Diagnostic::new(DiagnosticKind::ProtectedMemberInStaticClass { member }, span));
    };
    let (modifiers, accessors) = match member {
        Member::NestedType(nested) => {
            if !(LanguageVersion::CSharp2..LanguageVersion::CSharp8).contains(&binder.language_version()) {
                return;
            }
            let (modifiers, name, span, parameters): (_, _, _, &[TypeParameter]) = match nested.as_ref() {
                NamespaceMember::Type(ty) => (&ty.modifiers, &ty.name, ty.name_span, &ty.type_parameters),
                NamespaceMember::Enum(ty) => (&ty.modifiers, &ty.name, ty.name_span, &[]),
                NamespaceMember::Delegate(ty) => (&ty.modifiers, &ty.name, ty.name_span, &ty.type_parameters),
                NamespaceMember::Namespace(_) => return,
            };
            if modifiers.contains(&Modifier::Protected) {
                let names = parameters.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
                let nested = quoted_type_name(name, &names);
                report(binder, alloc::format!("{declaring}.{nested}").into(), span);
            }
            return;
        }
        Member::Property { modifiers, getter, setter, .. }
        | Member::Indexer { modifiers, getter, setter, .. } => {
            (&modifiers[..], [("get", getter.as_ref()), ("set", setter.as_ref())])
        }
        Member::Event { modifiers, adder, remover, .. } => {
            (&modifiers[..], [("add", adder.as_ref()), ("remove", remover.as_ref())])
        }
        _ => {
            let Some(modifiers) = member_modifiers(member) else { return };
            (modifiers, [("", None), ("", None)])
        }
    };
    let protected = modifiers.contains(&Modifier::Protected);
    if !protected && !accessors.iter().any(|(_, a)| a.is_some_and(|a| a.modifiers.contains(&Modifier::Protected))) {
        return;
    }
    let (name, span) = match member {
        Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
            let suffixes: &[&str] = if matches!(member, Member::EventField { .. }) {
                &["", ".add", ".remove"]
            } else {
                &[""]
            };
            for field in declarators {
                for suffix in suffixes {
                    report(binder, alloc::format!("{declaring}.{}{suffix}", field.name).into(), field.span);
                }
            }
            return;
        }
        Member::Method { name, name_span, type_parameters, constraints, parameters, .. } => (
            diagnostic_method_signature(binder, declaring, name, type_parameters, constraints, parameters),
            *name_span,
        ),
        Member::Property { name, name_span, .. } | Member::Event { name, name_span, .. } => {
            (alloc::format!("{declaring}.{name}").into(), *name_span)
        }
        Member::Indexer { parameters, name_span, .. } => {
            (static_indexer_name(binder, declaring, parameters), *name_span)
        }
        Member::Constructor { name, name_span, parameters, .. } => (
            diagnostic_method_signature(binder, declaring, name, &[], &[], parameters),
            *name_span,
        ),
        _ => return,
    };
    if protected {
        report(binder, name.clone(), span);
    }
    for (kind, accessor) in accessors {
        let Some(accessor) = accessor else { continue };
        if accessor.modifiers.contains(&Modifier::Protected) || (accessor.modifiers.is_empty() && protected) {
            report(binder, alloc::format!("{name}.{kind}").into(), accessor.keyword_span);
        }
    }
}

/// Reports CS0112 when a static class member declares virtual dispatch.
fn validate_static_member_modifiers(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.kind != TypeKind::Class {
        return;
    }
    for member in &declaration.members {
        let (modifiers, span) = match member {
            Member::Method { modifiers, span, .. }
            | Member::Property { modifiers, span, .. }
            | Member::Indexer { modifiers, span, .. }
            | Member::EventField { modifiers, span, .. }
            | Member::Event {
                modifiers,
                name_span: span,
                explicit_interface: None,
                ..
            } => (modifiers, *span),
            _ => continue,
        };
        if !modifiers.iter().any(|m| matches!(m, Modifier::Static)) {
            continue;
        }
        let offending = modifiers.iter().filter_map(|m| match m {
            Modifier::Virtual => Some("virtual"),
            Modifier::Abstract => Some("abstract"),
            Modifier::Override => Some("override"),
            _ => None,
        });
        for modifier in offending {
            let mut report = |span| {
                binder.report(Diagnostic::new(
                    DiagnosticKind::StaticMemberCannotBeVirtual {
                        modifier: modifier.into(),
                    },
                    span,
                ));
            };
            match member {
                Member::EventField { declarators, .. } => {
                    for declarator in declarators {
                        report(declarator.span);
                    }
                }
                Member::Event { .. } => report(span),
                _ => {
                    report(span);
                    break;
                }
            }
        }
    }
}

/// Whether an event's type resolves to something that is definitely NOT a delegate (a predefined
/// type, or a class/struct/interface/enum) -- CS0066. Conservative: an unresolved named type (which
/// may be a BCL delegate such as `EventHandler`), and array/pointer types, are not flagged, so a
/// valid event is never rejected.
fn event_type_is_non_delegate(model: &Model, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Special(_) => true,
        TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => matches!(
            model.get_by_symbol(ty).map(|info| info.kind),
            Some(
                crate::symbols::TypeKind::Class
                    | crate::symbols::TypeKind::Struct
                    | crate::symbols::TypeKind::Interface
                    | crate::symbols::TypeKind::Enum
            )
        ),
        _ => false,
    }
}

/// Checks the delegate type and each initializer in an event declaration without
/// accessors (ECMA-334 2nd ed 17.7, Events).
fn validate_event_types(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let type_full = qualified_type_name(namespace, &declaration.name);
    binder.enter_type(declared_symbol(namespace, declaration));
    for member in &declaration.members {
        // An event declared with accessors has its type checked as a field-like event's is: a type
        // that names nothing, a type that is not a delegate, and a failed constraint, which csc
        // reports at the event's name.
        if let Member::Event { ty, name, name_span, .. } = member {
            let resolved = binder.resolve_declared_type(ty, &[*name_span]);
            if !resolved.is_error() {
                if event_type_is_non_delegate(binder.model(), &resolved) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::EventTypeMustBeDelegate {
                            event: alloc::format!("{type_full}.{name}").into(),
                        },
                        *name_span,
                    ));
                }
            }
            continue;
        }
        let Member::EventField {
            modifiers, ty, declarators, ..
        } = member
        else {
            continue;
        };
        let is_abstract = modifiers.contains(&Modifier::Abstract);
        // An instance interface event cannot have an initializer even when
        // it has no modifiers (ECMA-334 2nd ed 20.2.3, Interface events).
        let instance_interface_event =
            declaration.kind == TypeKind::Interface && !is_static_member(modifiers);
        if instance_interface_event || is_abstract || modifiers.contains(&Modifier::Extern) {
            for declarator in declarators {
                if declarator.initializer.is_none() {
                    continue;
                }
                let owner = binder.short_type_display(&binder.current_type_as_value());
                let member = alloc::format!("{owner}.{}", declarator.name).into();
                let error = if instance_interface_event {
                    DiagnosticKind::InstanceInterfaceEventInitializer(member)
                } else if is_abstract {
                    DiagnosticKind::AbstractEventInitializer(member)
                } else {
                    DiagnosticKind::ExternEventInitializer(member)
                };
                binder.report(Diagnostic::new(error, declarator.span));
            }
        }
        let names: Vec<Span> = declarators.iter().map(|declarator| declarator.name_span).collect();
        let resolved = binder.resolve_declared_type(ty, &names);
        if resolved.is_error() {
            continue;
        }
        // Only events with storage introduce a field (ECMA-334 2nd ed
        // 17.7.1, Field-like events).
        if !instance_interface_event && !is_abstract && !modifiers.contains(&Modifier::Extern) {
            check_static_field_types(binder, &resolved, declarators);
        }
        if event_type_is_non_delegate(binder.model(), &resolved) {
            for declarator in declarators {
                binder.report(Diagnostic::new(
                    DiagnosticKind::EventTypeMustBeDelegate {
                        event: alloc::format!("{type_full}.{}", declarator.name).into(),
                    },
                    declarator.span,
                ));
            }
        }
    }
    binder.exit_type();
}

/// Whether an overloadable operator can only be unary (17.9.1) -- it takes one operand, so a
/// two-parameter declaration of one is CS1020. `+` and `-` are dual (unary or binary) and are not
/// here.
fn is_unary_only_operator(operator: OverloadableOperator) -> bool {
    use OverloadableOperator as O;
    matches!(
        operator,
        O::LogicalNot | O::BitwiseNot | O::Increment | O::Decrement | O::True | O::False
    )
}

/// Each section applies to the first target by default. A specifier can select
/// another target on the same declaration (ECMA-334 2nd ed 24.2, Attribute specification).
fn validate_member_attributes(binder: &mut Binder, member: &Member, is_interface: bool) {
    use AttributeTarget::*;

    let (attributes, targets, count): (_, &[AttributeTarget], _) = match member {
        Member::Method { attributes, .. }
        | Member::Operator { attributes, .. }
        | Member::ConversionOperator { attributes, .. } => (attributes, &[Method, ReturnValue], 1),
        Member::Constructor { attributes, .. } => (attributes, &[Constructor], 1),
        Member::Destructor { attributes, .. } => (attributes, &[Method], 1),
        Member::Field { attributes, declarators, .. } => (attributes, &[Field], declarators.len()),
        // A field target can name the backing field of an automatically implemented
        // property (ECMA-334 7th ed 22.3, Attribute specification).
        Member::Property { attributes, modifiers, getter, setter, .. }
            if is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), is_interface) =>
        {
            (attributes, &[Property, Field], 1)
        }
        Member::Property { attributes, .. }
        | Member::Indexer { attributes, .. } => (attributes, &[Property], 1),
        Member::EventField { attributes, declarators, modifiers, .. } => {
            let targets: &[_] = if is_interface || modifiers.contains(&Modifier::Abstract) {
                &[Event, Method]
            } else {
                &[Event, Method, Field]
            };
            (attributes, targets, declarators.len())
        }
        Member::Event { attributes, .. } => (attributes, &[Event], 1),
        _ => return,
    };
    with_member_attributes(binder, |binder| {
        if let Member::Method { type_parameters, constraints, .. } = member
            && type_parameters.iter().any(|parameter| !parameter.attributes.is_empty())
        {
            let scope = binder.enter_type_parameters(type_parameters, constraints);
            validate_type_parameter_attributes(binder, type_parameters, None);
            binder.exit_type_parameters(scope);
        }
        validate_attributes(binder, attributes, targets, count);
    });
}

// Check the attributes in the containing type's context. The declaration
// they decorate controls the signature and body.
fn with_member_attributes<T>(binder: &mut Binder, check: impl FnOnce(&mut Binder) -> T) -> T {
    let regions = core::mem::take(&mut binder.obsolete_regions);
    let result = check(binder);
    binder.obsolete_regions = regions;
    result
}

/// Positional attribute arguments precede named member assignments under ECMA-334 2nd ed 24.2,
/// ECMA-334 4th ed 24.2, C# 3.0 spec, 17.2, C# 4.0 spec, 17.2, ECMA-334 5th ed 22.3,
/// ECMA-334 6th ed 21.3, and ECMA-334 7th ed 22.3.
fn validate_attribute_order(binder: &mut Binder, sections: &[AttributeSection]) {
    use lamella_syntax::ast::AttributeArgument;

    for attribute in sections.iter().flat_map(|section| &section.attributes) {
        let mut saw_named = false;
        let non_trailing = if binder.language_version() < LanguageVersion::CSharp7_2 {
            AttributeArgument::first_unnamed_after_name(&attribute.arguments)
        } else {
            None
        };
        for argument in &attribute.arguments {
            let value = match argument {
                AttributeArgument::Named { .. } => {
                    saw_named = true;
                    continue;
                }
                AttributeArgument::ConstructorNamed { name, value } => {
                    if non_trailing.is_some() {
                        binder.gate_feature(Feature::NamedArguments, Span::empty_at(name.span.start));
                    }
                    value
                }
                AttributeArgument::Positional(value) => {
                    if non_trailing == Some(value.span) {
                        binder.report(Diagnostic::new(DiagnosticKind::NonTrailingNamedArgument, value.span));
                    }
                    value
                }
            };
            if saw_named {
                binder.report(Diagnostic::new(DiagnosticKind::NamedAttributeArgumentExpected, value.span));
            }
        }
    }
}

/// Withholds every BODY-phase diagnostic when the DECLARATION phase reported an error anywhere in
/// the compilation -- csc's behavior, and the reason a program with one bad signature reports that
/// signature and nothing else.
///
///
/// IT IS COMPILATION-WIDE, NOT PER-MEMBER, and the consequence is easy to miss: a bad
/// signature in one class withholds an unrelated definite-assignment error in a DIFFERENT class,
/// in a different file. The two passes are over the whole compilation, so the gate is too -- which
/// is why this takes every unit's diagnostics at once rather than filtering each as it finishes.
///
///
/// THIS CANNOT CHANGE ANY PROGRAM'S VERDICT, which is what makes it safe to apply so broadly. It
/// fires only when a declaration ERROR is already present, so the compilation was failing before
/// and fails after; all that changes is how many diagnostics accompany the one that matters.
pub fn withhold_body_diagnostics_after_declaration_error(units: &mut [Vec<Diagnostic>]) {
    let declaration_error = units.iter().flatten().any(|diagnostic| {
        diagnostic.phase == DiagnosticPhase::Declaration
            && diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
    });
    if !declaration_error {
        return;
    }
    for unit in units {
        unit.retain(|diagnostic| diagnostic.phase == DiagnosticPhase::Declaration);
    }
}

/// A language-invalid program is rejected before deferred emission capabilities are considered.
/// This check spans every source file and runs after all language diagnostics are collected, so
/// source order cannot turn a language error into a refusal of an otherwise permitted program.
/// Warnings do not defer emission checks, and a valid unsupported program retains its refusal.
fn withhold_emission_diagnostics_after_language_error(units: &mut [Vec<Diagnostic>]) {
    let language_error = units.iter().flatten().any(|diagnostic| {
        diagnostic.namespace() == CodeNamespace::Cs
            && diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
    });
    if language_error {
        for unit in units {
            unit.retain(|diagnostic| diagnostic.phase != DiagnosticPhase::Emission);
        }
    }
}

/// CS0415: `[IndexerName("X")]` on an EXPLICIT interface implementation, which csc refuses.
///
/// **THE REFUSAL IS LOAD-BEARING, NOT COSMETIC PARITY.** The attribute renames an indexer's
/// accessors, and an explicit implementation's accessors take the name of the INTERFACE member
/// they implement -- so honoring it emitted `I.get_Chars` against an interface declaring
/// `get_Item`, and the `MethodImpl` then named a member no interface has. Measured: the assembly
/// compiled clean and threw `TypeLoadException` at the first use, which is the worst shape a
/// defect can take. Refusing at the attribute makes the whole class unreachable.
///
fn validate_indexer_name_attribute(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        let Member::Indexer {
            attributes,
            explicit_interface: Some(_),
            ..
        } = member
        else {
            continue;
        };
        for section in attributes {
            for attribute in &section.attributes {
                let Some(last) = attribute.name.parts.last() else {
                    continue;
                };
                if &**last != "IndexerName" && &**last != "IndexerNameAttribute" {
                    continue;
                }
                binder.report(Diagnostic::new(
                    DiagnosticKind::IndexerNameOnExplicitImplementation,
                    attribute.span,
                ));
            }
        }
    }
}

/// Checks attributes on methods, constructors and properties for version and member restrictions.
///
/// Through C# 7.3, the following attributes are ordinary attributes
/// (ECMA-334 2nd ed 24.4 and 7th ed 22.5, both Reserved attributes).
///
/// - `[MemberNotNull]` and `[MemberNotNullWhen]` receive a version error only at C# 8.
///   Neither applies to a constructor.
/// - `[OverloadResolutionPriority]` receives a version error from C# 8 until C# 13.
///
/// An attribute applies to a method, a constructor or a property when it is written on a method, an operator, a
/// conversion operator, a destructor, a constructor, a property, an indexer or an accessor, with no target or with
/// the target that names that declaration, and when it is written on a field-like event with the `method` target,
/// which names the event's accessors. Written anywhere else, the attribute's usage excludes the declaration, or its
/// target does not apply, and csc does not read it, so it is not refused here. Neither is an attribute that does
/// not bind, or one whose class is not the one csc reads the meaning from.
fn gate_attribute_features(binder: &mut Binder, enclosing: &TypeSymbol, declaration: &TypeDecl) {
    let on_method = |target: Option<&str>| matches!(target, None | Some("method"));
    let on_property = |target: Option<&str>| matches!(target, None | Some("property"));
    let on_accessors = |target: Option<&str>| target == Some("method");
    for member in &declaration.members {
        match member {
            Member::Method { attributes, .. }
            | Member::Operator { attributes, .. }
            | Member::ConversionOperator { attributes, .. }
            | Member::Constructor { attributes, .. }
            | Member::Destructor { attributes, .. } => {
                gate_attribute_sections(binder, enclosing, member, attributes, on_method, false);
            }
            Member::Property { attributes, getter, setter, .. }
            | Member::Indexer { attributes, getter, setter, .. } => {
                gate_attribute_sections(binder, enclosing, member, attributes, on_property, false);
                for accessor in [getter, setter].into_iter().flatten() {
                    gate_attribute_sections(binder, enclosing, member, &accessor.attributes, on_method, true);
                }
            }
            Member::Event { adder, remover, .. } => {
                for accessor in [adder, remover].into_iter().flatten() {
                    gate_attribute_sections(binder, enclosing, member, &accessor.attributes, on_method, true);
                }
            }
            Member::EventField { attributes, .. } => {
                gate_attribute_sections(binder, enclosing, member, attributes, on_accessors, true);
            }
            _ => {}
        }
    }
}

/// Checks each attribute in the sections whose target `applies` accepts. Keep the enclosing member when
/// checking an accessor so the diagnostic can distinguish an indexer from its getter and setter.
fn gate_attribute_sections(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    member: &Member,
    sections: &[AttributeSection],
    applies: impl Fn(Option<&str>) -> bool,
    on_accessor: bool,
) {
    let on_constructor = matches!(member, Member::Constructor { .. });
    for section in sections.iter().filter(|section| applies(section.target.as_deref())) {
        for attribute in &section.attributes {
            let Some(bound) = binder.bind_attribute(Some(enclosing), attribute) else {
                continue;
            };
            if on_accessor && binder.language_version() >= LanguageVersion::CSharp8
                && matches!(member, Member::Event { .. } | Member::EventField { .. })
                && bound.class == named_symbol("System", "ObsoleteAttribute")
            {
                let count = match member {
                    Member::EventField { declarators, .. } => declarators.len(),
                    _ => 1,
                };
                for _ in 0..count {
                    binder.report(Diagnostic::new(DiagnosticKind::ObsoleteEventAccessor, attribute.name.span));
                }
            } else if binder.language_version() == LanguageVersion::CSharp8
                && !on_constructor
                && is_member_not_null_contract(&bound)
            {
                binder.gate_feature(Feature::MemberNotNullAttribute, attribute.span);
            } else if binder.language_version() >= LanguageVersion::CSharp8 && is_overload_resolution_priority(&bound) {
                let current = binder.language_version();
                binder.report(Diagnostic::new(
                    DiagnosticKind::FeatureRequiresLaterVersion {
                        feature: "overload resolution priority".into(),
                        required: "13.0".into(),
                        current,
                    },
                    attribute.span,
                ));
                let invalid_member = match member {
                    Member::ConversionOperator { .. } | Member::Destructor { .. } => true,
                    Member::Constructor { modifiers, .. } => modifiers.contains(&Modifier::Static),
                    Member::Method { explicit_interface, .. } => explicit_interface.is_some(),
                    Member::Indexer { explicit_interface, modifiers, .. } => {
                        (explicit_interface.is_some() || on_accessor) && !modifiers.contains(&Modifier::Override)
                    }
                    Member::Property { modifiers, .. }
                    | Member::Event { modifiers, .. }
                    | Member::EventField { modifiers, .. } => !modifiers.contains(&Modifier::Override),
                    _ => false,
                };
                if invalid_member {
                    binder.report(Diagnostic::new(DiagnosticKind::PriorityNotAllowed, attribute.span));
                }
            }
        }
    }
}

/// Whether `bound` applies `System.Runtime.CompilerServices.OverloadResolutionPriorityAttribute` through its one
/// constructor, which takes the priority as an `int`.
fn is_overload_resolution_priority(bound: &crate::bound::BoundAttribute) -> bool {
    matches!(&bound.class, TypeSymbol::Named(parts)
        if matches!(&parts[..], [system, runtime, compiler_services, name]
            if &**system == "System" && &**runtime == "Runtime" && &**compiler_services == "CompilerServices"
                && &**name == "OverloadResolutionPriorityAttribute"))
        && matches!(bound.constructor.parameters.as_slice(), [TypeSymbol::Special(SpecialType::Int32)])
}

/// Whether `bound` applies the class and the constructor csc reads a member's null-state contract from:
/// `System.Diagnostics.CodeAnalysis.MemberNotNullAttribute` with one `string` or `string[]` parameter, or
/// `MemberNotNullWhenAttribute` of that namespace with a `bool` and then a `string` or `string[]` parameter. A class
/// of either name in another namespace, or with another constructor, carries no contract.
fn is_member_not_null_contract(bound: &crate::bound::BoundAttribute) -> bool {
    let TypeSymbol::Named(parts) = &bound.class else {
        return false;
    };
    let [system, diagnostics, code_analysis, name] = &parts[..] else {
        return false;
    };
    if &**system != "System" || &**diagnostics != "Diagnostics" || &**code_analysis != "CodeAnalysis" {
        return false;
    }
    let string = TypeSymbol::Special(SpecialType::String);
    let names_members = |ty: &TypeSymbol| {
        *ty == string || matches!(ty, TypeSymbol::Array { element, rank: 1 } if **element == string)
    };
    match (&**name, bound.constructor.parameters.as_slice()) {
        ("MemberNotNullAttribute", [members]) => names_members(members),
        ("MemberNotNullWhenAttribute", [TypeSymbol::Special(SpecialType::Boolean), members]) => names_members(members),
        _ => false,
    }
}

/// Each value selects the corresponding bit in the `System.AttributeTargets` mask.
#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum AttributeTarget {
    Assembly = 0x0001,
    Module = 0x0002,
    Class = 0x0004,
    Struct = 0x0008,
    Enum = 0x0010,
    Constructor = 0x0020,
    Method = 0x0040,
    Property = 0x0080,
    Field = 0x0100,
    Event = 0x0200,
    Interface = 0x0400,
    Parameter = 0x0800,
    Delegate = 0x1000,
    ReturnValue = 0x2000,
    GenericParameter = 0x4000,
}

impl AttributeTarget {
    /// Resolve a specifier only among the targets the declaration offers.
    /// For example, `method:` on a constructor still names a constructor
    /// (ECMA-334 2nd ed 24.2, Attribute specification).
    fn for_section(section: &AttributeSection, targets: &[Self]) -> Option<Self> {
        let Some(specifier) = section.target.as_deref() else {
            return targets.first().copied();
        };
        targets.iter().copied().find(|target| {
            specifier == match target {
                Self::Assembly => "assembly",
                Self::Module => "module",
                Self::Class | Self::Struct | Self::Enum | Self::Interface | Self::Delegate => "type",
                Self::Constructor | Self::Method => "method",
                Self::Field => "field",
                Self::Property => "property",
                Self::Event => "event",
                Self::Parameter => "param",
                Self::ReturnValue => "return",
                Self::GenericParameter => "typevar",
            }
        })
    }

    fn check(
        self,
        binder: &mut Binder,
        attribute: &lamella_syntax::ast::Attribute,
        class: &TypeSymbol,
        usage: crate::symbols::AttributeUsage,
        count: usize,
    ) {
        if usage.targets & self as u32 != 0 {
            reject_written_extension_attribute(binder, self, attribute, class);
            return;
        }
        if !binder.type_is_accessible_here(class) {
            return;
        }
        let names = [
            "assembly", "module", "class", "struct", "enum", "constructor", "method",
            "property, indexer", "field", "event", "interface", "parameter", "delegate",
            "return", "type parameter",
        ];
        let allowed = names.iter().enumerate()
            .filter_map(|(bit, name)| (usage.targets & (1 << bit) != 0).then_some(*name))
            .collect::<Vec<_>>().join(", ");
        // An empty mask supplies no valid usage for checking the application.
        if allowed.is_empty() {
            return;
        }
        for _ in 0..count {
            binder.report(Diagnostic::new(
                DiagnosticKind::InvalidAttributeTarget {
                    name: dotted(&attribute.name).into(),
                    allowed: allowed.as_str().into(),
                },
                attribute.span,
            ));
        }
    }
}

/// The compiler reserves the parameterless marker for extension
/// methods (C# 3.0 spec, 10.6.9, Extension methods). Check the constructor
/// after resolving aliases so other overloads remain usable.
fn reject_written_extension_attribute(
    binder: &mut Binder,
    target: AttributeTarget,
    attribute: &lamella_syntax::ast::Attribute,
    class: &TypeSymbol,
) {
    use AttributeTarget::*;
    if !matches!(target, Assembly | Class | Struct | Enum | Interface | Delegate | Method | Constructor)
        || !matches!(class, TypeSymbol::Named(parts)
            if matches!(&parts[..], [system, runtime, services, name]
                if &**system == "System" && &**runtime == "Runtime"
                    && &**services == "CompilerServices" && &**name == "ExtensionAttribute"))
    {
        return;
    }
    if binder.diagnostics().last().is_some_and(|d| {
        d.span == attribute.span && matches!(d.kind, DiagnosticKind::DuplicateAttribute { .. })
    }) {
        return;
    }
    let enclosing = binder.current_type_or_error();
    if binder.type_is_accessible_here(class)
        && let Some(bound) = binder.bind_attribute(Some(&enclosing), attribute)
        && bound.constructor.parameters.is_empty()
        && !bound.constructor.is_vararg
    {
        binder.report(Diagnostic::new(DiagnosticKind::ExplicitExtensionAttribute, attribute.span));
    }
}

fn attribute_usage(binder: &Binder, class: &TypeSymbol) -> Option<crate::symbols::AttributeUsage> {
    binder.model().base_class_chain(class).resolved().find_map(|(_, info)| info.attribute_class.usage)
}

/// Diagnose the class name at the declaration. The emitter can then look it
/// up quietly when it writes the attribute (ECMA-334 2nd ed 24.2, Attribute specification).
fn validate_attribute_class(
    binder: &mut Binder,
    attribute: &lamella_syntax::ast::Attribute,
) -> TypeSymbol {
    use crate::bound::AttributeClass;
    let kind = match binder.lookup_attribute_class(&attribute.name) {
        AttributeClass::Resolved(class) => {
            // A using alias or a nested class can supply type arguments even
            // when the attribute name has none. The C# 11 proposal Generic
            // attributes requires a closed type at the point of use.
            if matches!(class, TypeSymbol::Instantiation { .. }) {
                if let Some(parameter) = Binder::first_open_type_parameter(&class) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::TypeParameterInAttributeType(parameter.into()),
                        attribute.name.span,
                    ));
                }
                let current = binder.language_version();
                if current < LanguageVersion::CSharp11 {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::FeatureRequiresLaterVersion {
                            feature: "generic attributes".into(),
                            required: "11.0".into(),
                            current,
                        },
                        attribute.name.span,
                    ));
                }
            }
            return class;
        }
        AttributeClass::Ambiguous { written, suffixed } => DiagnosticKind::AmbiguousAttribute {
            name: dotted(&attribute.name).into(),
            written: written.to_string().into(),
            suffixed: suffixed.to_string().into(),
        },
        AttributeClass::NotFound { not_an_attribute: Some((_, suffixed)) } => {
            let mut name = dotted(&attribute.name);
            if suffixed {
                name.push_str("Attribute");
            }
            DiagnosticKind::NotAnAttributeClass { type_name: name.into() }
        }
        AttributeClass::NotFound { not_an_attribute: None } => return TypeSymbol::Error,
    };
    binder.report(Diagnostic::new(kind, attribute.span));
    TypeSymbol::Error
}

/// Checks the attributes of a delegate, an enum, a parameter, an accessor or an enum member. An
/// `[Obsolete]` on that declaration does not cover them.
fn validate_declaration_attributes(
    binder: &mut Binder,
    attributes: &[AttributeSection],
    targets: &[AttributeTarget],
) {
    with_member_attributes(binder, |binder| validate_attributes(binder, attributes, targets, 1));
}

/// Check the target and repeated applications against the class's usage
/// (ECMA-334 2nd ed 24.1.1, Attribute usage) and validate the arguments
/// (ECMA-334 2nd ed 24.2, Attribute specification).
fn validate_attributes(
    binder: &mut Binder,
    attributes: &[AttributeSection],
    targets: &[AttributeTarget],
    count: usize,
) {
    validate_attributes_with_partial_type(binder, attributes, targets, count, None);
}

fn validate_attributes_with_partial_type(
    binder: &mut Binder,
    attributes: &[AttributeSection],
    targets: &[AttributeTarget],
    count: usize,
    partial_type: Option<&TypeSymbol>,
) {
    validate_attributes_on_entity(binder, attributes, targets, count, partial_type.map(|ty| (ty, None)));
}

fn validate_type_parameter_attributes(
    binder: &mut Binder,
    parameters: &[TypeParameter],
    partial_type: Option<&TypeSymbol>,
) {
    for (index, parameter) in parameters.iter().enumerate() {
        if !parameter.attributes.is_empty() {
            validate_attributes_on_entity(
                binder,
                &parameter.attributes,
                &[AttributeTarget::GenericParameter],
                1,
                partial_type.map(|ty| (ty, Some(index))),
            );
        }
    }
}

/// A partial declaration shares the single-use check across files. The optional index
/// identifies a parameter of the type. An absent index identifies the type itself.
fn validate_attributes_on_entity(
    binder: &mut Binder,
    attributes: &[AttributeSection],
    targets: &[AttributeTarget],
    count: usize,
    partial: Option<(&TypeSymbol, Option<usize>)>,
) {
    validate_attribute_order(binder, attributes);
    let mut seen = alloc::collections::BTreeSet::new();
    for section in attributes {
        let Some(target) = AttributeTarget::for_section(section, targets) else { continue };
        for attribute in &section.attributes {
            let resolved = validate_attribute_class(binder, attribute);
            let usage = attribute_usage(binder, &resolved);
            // A single-use class can appear on both a method and its return
            // value. Each entity has its own limit (ECMA-334 2nd ed 24.2,
            // Attribute specification).
            let repeated = if resolved.is_error() || usage.is_some_and(|usage| usage.allow_multiple) {
                false
            } else if matches!(target, AttributeTarget::Assembly | AttributeTarget::Module) {
                !binder.record_global_attribute(target, &resolved)
            } else if let Some((declaring, Some(index))) = partial {
                !binder.record_partial_parameter_attribute(declaring, index, &resolved)
            } else if let Some((declaring, None)) = partial {
                !binder.record_partial_type_attribute(declaring, &resolved)
            } else {
                !seen.insert((target, resolved.to_string()))
            };
            if repeated {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateAttribute {
                        name: attribute
                            .name
                            .parts
                            .last()
                            .cloned()
                            .unwrap_or_else(|| Box::from("")),
                    },
                    attribute.span,
                ));
            }
            let positional = crate::bound::attribute_arguments::AttributeActuals::new(attribute);
            let outer = binder.anonymous_constant_context(Some(binder.diagnostic_count()));
            let (constructor_resolved, bound_positional) =
                validate_attribute_arguments(
                    binder, &resolved, &positional.values, attribute.span, &positional.names,
                );
            if constructor_resolved && let Some(usage) = usage {
                target.check(binder, attribute, &resolved, usage, count);
            }
            if constructor_resolved
                && matches!(target, AttributeTarget::Class)
                && resolved == named_symbol("System", "AttributeUsageAttribute")
                && binder.type_is_accessible_here(&resolved)
            {
                // Include the class itself because the core library declares the
                // default usage on System.Attribute. Its descendants can specify
                // their own usage (ECMA-334 2nd ed 24.4.1, The AttributeUsage attribute).
                let root = named_symbol("System", "Attribute");
                let declaring = binder.current_type_or_error();
                if !binder.model().base_class_chain(&declaring).any(|link| link.ty == root) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::AttributeUsageOnNonAttributeClass(dotted(&attribute.name).into()),
                        attribute.span,
                    ));
                }
            }
            let mut position = 0usize;
            let mut names = alloc::collections::BTreeSet::new();
            for argument in &attribute.arguments {
                let mut named_in_error = false;
                let (value, bound, target_resolved) = match argument {
                    lamella_syntax::ast::AttributeArgument::Positional(value)
                    | lamella_syntax::ast::AttributeArgument::ConstructorNamed { value, .. } => {
                        let bound = bound_positional.as_ref()
                            .and_then(|args| args.get(position)).cloned();
                        position += 1;
                        (value, bound, constructor_resolved)
                    }
                    lamella_syntax::ast::AttributeArgument::Named { name, value } => {
                        // Earlier versions apply named arguments in order (ECMA-334 2nd ed
                        // 24.3.2, Run-time retrieval of an attribute instance). From C# 8
                        // we reject a repeated name as .NET's compilers do.
                        if binder.language_version() >= LanguageVersion::CSharp8
                            && !names.insert(&name.text)
                        {
                            binder.report(Diagnostic::new(
                                DiagnosticKind::DuplicateNamedAttributeArgument(name.text.clone()),
                                name.span,
                            ));
                        }
                        // The value follows simple assignment rules (ECMA-334 2nd ed 24.2,
                        // Attribute specification).
                        let start = binder.diagnostic_count();
                        let target = validate_named_attribute_argument(binder, &resolved, name);
                        let bound = target.as_ref().and_then(|ty| binder.bind_target_typed(value, ty))
                            .unwrap_or_else(|| binder.bind_expression(value));
                        let member_accepts_value = target.is_some_and(|ty| {
                            let before = binder.diagnostic_count();
                            binder.check_assignable(&bound, &ty, value.span);
                            binder.diagnostic_count() == before
                        });
                        named_in_error = binder.errors_since(start);
                        (value, Some(bound), constructor_resolved && member_accepts_value)
                    }
                };
                if target_resolved && let Some(bound) = &bound {
                    binder.report_open_attribute_types(value, bound);
                }
                let positional_without_a_constructor =
                    !constructor_resolved && argument.constructor_argument().is_some();
                if !positional_without_a_constructor
                    && !named_in_error
                    && !is_attribute_argument_form(binder, value, bound.as_ref())
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::NonConstantAttributeArgument,
                        value.span,
                    ));
                }
            }
            binder.anonymous_constant_context(outer);
        }
    }
}

/// CS0246: a named attribute argument `Name = value` whose `Name` matches NO member of the
/// attribute class. csc reports this as an unfound TYPE rather than an unfound member -- the
/// message is the ordinary "The type or namespace name 'Name' could not be found", measured
/// against csc rather than predicted, since CS0117 is what the shape suggests.
///
///
/// CS0181 identifies a parameter of the selected constructor whose type is outside the
/// language's list (ECMA-334 2nd ed 24.1.3, Attribute parameter types).
///
///
///
///
/// SILENT WHEN THE PARAMETER HAS NO KNOWN NAME. The message quotes the name, and a method whose
/// source could not supply one has no honest way to fill that slot -- a blank or invented name in
/// an otherwise authoritative sentence is worse than no diagnostic. This is the case
/// [`MethodSymbol::parameter_name`] returns `None` for.
/// Returns whether a constructor was resolved -- which the caller needs, because `CS0182` on a
/// POSITIONAL argument is a question about a parameter and there is no parameter when no
/// constructor matched -- and the BOUND positional arguments, so the caller can ask whether each
/// one is a constant without binding it a second time. `None` for the arguments where nothing was
/// bound at all (an attribute type this compilation cannot resolve), which leaves the caller on
/// its syntactic test rather than inventing an answer from expressions it does not have.
fn validate_attribute_arguments(
    binder: &mut Binder,
    attribute_type: &TypeSymbol,
    positional: &[&lamella_syntax::ast::Expr],
    span: Span,
    names: &[Option<(&str, Span)>],
) -> (bool, Option<Vec<crate::bound::BoundExpr>>) {
    if attribute_type.is_error() {
        return (true, None);
    }
    let Some(info) = binder.model().get_by_symbol(attribute_type) else {
        return (true, None);
    };
    let constructors = info.constructors.clone();
    let start = binder.diagnostic_count();
    let arguments: Vec<crate::bound::BoundExpr> = positional
        .iter()
        .map(|argument| binder.bind_expression(argument))
        .collect();
    if binder.errors_since_outside_anonymous_constants(start) {
        // A failed lookup leaves no argument type to check for a conversion. An anonymous object,
        // reported here because an attribute argument must be a constant, is not one.
        return (false, Some(arguments));
    }
    let accessible: Vec<crate::symbols::MethodSymbol> = constructors
        .iter()
        .filter(|constructor| {
            binder.constructor_is_accessible(attribute_type, constructor.accessibility)
        })
        .cloned()
        .collect();
    let argument_types: Vec<TypeSymbol> = arguments
        .iter()
        .zip(positional)
        .map(|(argument, value)| binder.attribute_argument_type(argument, value))
        .collect();
    let arg_constants: Vec<crate::bound::ArgumentConstant> = arguments
        .iter()
        .map(|value| binder.argument_constant(value))
        .collect();
    let before = binder.diagnostic_count();
    let Some(constructor) = binder.select_attribute_constructor(
        attribute_type,
        &accessible,
        &constructors,
        &argument_types,
        &arg_constants,
        names,
        &arguments,
        span,
        positional,
    ) else {
        binder.locate_attribute_argument_error(before, positional);
        binder.drop_conversions_at_anonymous_constants(before);
        return (false, Some(arguments));
    };
    let offenders: Vec<(Box<str>, Box<str>)> = constructor
        .parameters
        .iter()
        .enumerate()
        .filter(|(_, ty)| !binder.valid_attribute_parameter_type(ty))
        .filter_map(|(index, ty)| {
            constructor
                .parameter_name(index)
                .map(|name| (Box::from(name), Box::from(ty.to_string().as_str())))
        })
        .collect();
    for (parameter, type_name) in offenders {
        binder.report(Diagnostic::new(
            DiagnosticKind::InvalidAttributeParameterType {
                parameter,
                type_name,
            },
            span,
        ));
    }
    (true, Some(arguments))
}

/// Tests whether the custom attribute writer can encode a value of this type.
pub(crate) fn is_attribute_serialization_type(model: &Model, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Parameter(_) => false,
        TypeSymbol::Special(special) => !matches!(
            special,
            SpecialType::Decimal | SpecialType::Void | SpecialType::Null
        ),
        TypeSymbol::Named(_) => {
            if qualified_type_name_of(ty) == "System.Type" {
                return true;
            }
            model
                .get_by_symbol(ty)
                .is_some_and(|info| info.kind == crate::symbols::TypeKind::Enum)
        }
        TypeSymbol::Array { element, rank } => {
            *rank == 1
                && !matches!(**element, TypeSymbol::Array { .. })
                && is_attribute_serialization_type(model, element)
        }
        TypeSymbol::Instantiation { .. }
        | TypeSymbol::Pointer(_)
        | TypeSymbol::ByRef(_)
        | TypeSymbol::Error => false,
    }
}

/// The dotted spelling of a named type symbol, for comparing against a known BCL name.
fn qualified_type_name_of(ty: &TypeSymbol) -> String {
    ty.to_string()
}

/// THREE FAILURES SHARE THIS SYNTAX AND csc GIVES EACH ITS OWN CODE, because the repairs differ:
/// CS0246 when nothing of that name exists (rename it), CS0122 when it exists but is not reachable
/// from here (widen it), CS0617 when it is reachable but can never be assigned in an attribute
/// (pick a different member). Classified by [`Binder::named_attribute_argument_target`], which
/// keeps the member knowledge next to the rest of the member lookup.
fn validate_named_attribute_argument(
    binder: &mut Binder,
    attribute_type: &TypeSymbol,
    argument: &lamella_syntax::ast::ArgumentName,
) -> Option<TypeSymbol> {
    if attribute_type.is_error() {
        return None;
    }
    let name = &*argument.text;
    let target = binder.named_attribute_argument_target(attribute_type, name);
    if let crate::bound::NamedArgumentTarget::Valid(declaring)
    | crate::bound::NamedArgumentTarget::Inaccessible(declaring)
    | crate::bound::NamedArgumentTarget::NotAValidTarget(declaring) = &target
    {
        binder.record_attribute_named_argument(&declaring.clone(), name);
    }
    let kind = match target {
        crate::bound::NamedArgumentTarget::Valid(declaring) => {
            let info = binder.model().get_by_symbol(&declaring)?;
            let ty = info.find_field(name).map(|f| &f.ty)
                .or_else(|| info.find_property(name).map(|p| &p.ty))?;
            if !binder.names_a_known_type(ty) {
                return None;
            }
            if binder.valid_attribute_parameter_type(ty) {
                let ty = ty.clone();
                let field = info.find_field(name).is_some();
                binder.check_obsolete_attribute_argument(&declaring, name, field, argument.span);
                return Some(ty);
            }
            binder.report(Diagnostic::new(
                DiagnosticKind::InvalidNamedAttributeParameterType { name: name.into() },
                argument.span,
            ));
            return None;
        }
        crate::bound::NamedArgumentTarget::Missing => {
            DiagnosticKind::TypeNotFound { name: name.into() }
        }
        crate::bound::NamedArgumentTarget::Inaccessible(declaring) => DiagnosticKind::Inaccessible {
            member: qualified_type_name(&declaring.to_string(), name).into(),
        },
        crate::bound::NamedArgumentTarget::NotAValidTarget(_) => {
            binder.report(Diagnostic::new(
                DiagnosticKind::NotAValidNamedAttributeArgument { name: name.into() },
                argument.span,
            ));
            return None;
        }
    };
    binder.report(Diagnostic::new(kind, argument.span));
    None
}

/// A `typeof` is accepted by its syntax, and so is an array creation or initializer once each of
/// its elements is checked ([`check_attribute_array_elements`]), subject to the check on cast
/// `typeof` values from C# 8. Other bound values use the emission resolver, including
/// conversions to `object`. An attribute argument can resolve to a type or array as well as a
/// constant (ECMA-334 2nd ed 24.2, 4th ed 24.2, C# 3.0 spec, 17.2, C# 4.0 spec, 17.2, ECMA-334
/// 5th ed 22.3, 6th ed 21.3 and 7th ed 22.3). An unresolved attribute type leaves only the
/// syntax check.
fn is_attribute_argument_form(
    binder: &mut Binder,
    value: &lamella_syntax::ast::Expr,
    bound: Option<&crate::bound::BoundExpr>,
) -> bool {
    if binder.anonymous_constant_error(value.span) {
        return true;
    }
    if binder.language_version() >= LanguageVersion::CSharp8
        && bound.is_some_and(crate::bound::contains_cast_typeof)
    {
        return false;
    }
    match &value.kind {
        ExprKind::TypeOf(_) => true,
        ExprKind::ArrayCreation { .. } | ExprKind::ArrayInitializer(_) => {
            if let Some(bound) = bound {
                check_attribute_array_elements(binder, value, bound);
            }
            true
        }
        _ => match bound {
            Some(bound) => binder.required_attribute_value(value, bound).is_some(),
            None => is_constant_form(value),
        },
    }
}

/// Each element of an attribute argument that is a one-dimensional array is an attribute argument
/// expression in turn: a constant, a `typeof` or such an array (ECMA-334 2nd ed 24.1.3 and 24.2;
/// 4th ed 24.1.3 and 24.2; 7th ed 22.2.4 and 22.3). CS0182 is reported at each element that is
/// not one, and each element's interpolated strings get the C# 10 version gate
/// ([`Binder::required_attribute_element`]). The array itself stays an attribute argument
/// expression, so its caller reports nothing more for it.
fn check_attribute_array_elements(
    binder: &mut Binder,
    value: &lamella_syntax::ast::Expr,
    bound: &crate::bound::BoundExpr,
) {
    for (item, element) in crate::bound::attribute_array_elements(value, bound) {
        let accepted = match &item.kind {
            ExprKind::TypeOf(_) => true,
            ExprKind::ArrayCreation { .. } | ExprKind::ArrayInitializer(_) => {
                check_attribute_array_elements(binder, item, element);
                true
            }
            _ => binder.required_attribute_element(item, element).is_some(),
        };
        if !accepted {
            binder.report(Diagnostic::new(DiagnosticKind::NonConstantAttributeArgument, item.span));
        }
    }
}

fn input_collision_span(
    member: &Member,
    current: &[crate::symbols::ParameterMode],
    previous: &[crate::symbols::ParameterMode],
    fallback: Span,
) -> Span {
    use crate::symbols::ParameterMode::In;
    if current.contains(&In) || previous.contains(&In) {
        match member {
            Member::Method { name_span, .. }
            | Member::Constructor { name_span, .. }
            | Member::Indexer { name_span, .. } => return *name_span,
            _ => {}
        }
    }
    fallback
}

/// The `ref`/`out`/by-value mode of each declared parameter, in order.
pub(crate) fn parameter_modes(parameters: &[Parameter]) -> alloc::vec::Vec<crate::symbols::ParameterMode> {
    crate::bind::parameter_infos(parameters)
        .iter()
        .map(|info| info.mode)
        .collect()
}

/// Point CS0111 at the written method name. Its span includes any escapes
/// and formatting characters removed for comparison (ECMA-334 2nd ed 9.4.2,
/// Identifiers, and 17.5, Methods).
fn at_duplicate_method_name(member: &Member, mut diagnostic: Diagnostic) -> Diagnostic {
    if let (Member::Method { name_span, .. }, DiagnosticKind::DuplicateMethod { .. }) =
        (member, &diagnostic.kind)
    {
        diagnostic.span = *name_span;
    }
    diagnostic
}

/// Which duplicate-member code two same-signature members earn: `CS0663` when they differ only in
/// a by-reference parameter's MODE, `CS0111` otherwise.
///
fn duplicate_or_modifier_clash(
    type_name: &str,
    member: &str,
    member_kind: &'static str,
    current: &[crate::symbols::ParameterMode],
    previous: &[crate::symbols::ParameterMode],
) -> DiagnosticKind {
    let keyword = |mode: crate::symbols::ParameterMode| match mode {
        crate::symbols::ParameterMode::In => "in",
        crate::symbols::ParameterMode::Ref => "ref",
        crate::symbols::ParameterMode::Out => "out",
        crate::symbols::ParameterMode::Value => "",
    };
    match current
        .iter()
        .zip(previous)
        .find(|(mine, theirs)| mine != theirs)
    {
        Some((mine, theirs)) => DiagnosticKind::OverloadDiffersOnlyByRefOut {
            type_name: type_name.into(),
            member_kind,
            current: keyword(*mine).into(),
            previous: keyword(*theirs).into(),
        },
        None => DiagnosticKind::DuplicateMethod {
            type_name: type_name.into(),
            member: member.into(),
        },
    }
}

/// Binds a constructor's initializer and follows the constructor that a `this(...)` selects. Returns the
/// call as [`Binder::bind_constructor_chain`] does.
fn bind_constructor_initializer(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
    parameters: &[Parameter],
    initializer: &lamella_syntax::ast::ConstructorInitializer,
) -> Option<(crate::bound::MethodReference, Vec<crate::bound::BoundExpr>, Vec<crate::bound::BoundExpr>)> {
    let call = binder.bind_chain_with_parameters(enclosing, &bound_parameters(parameters), parameters, initializer)?;
    if initializer.kind == lamella_syntax::ast::ConstructorInitializerKind::This {
        let caller: Vec<TypeSymbol> = parameters.iter().map(parameter_symbol).collect();
        let constructor = method_signature(&declaration.name, &declaration.name, parameters);
        binder.check_constructor_call(enclosing, &caller, &call.0.parameters, constructor, initializer);
    }
    Some(call)
}

/// CS0227: `unsafe` written in a compilation the driver did not give `/unsafe`. csc gates unsafe
/// code behind that option and so does lcsc -- the language supports all of it, but a compilation
/// opts IN to containing it. Reported at each `unsafe` the source writes (the type's own modifier
/// and each member's), which is where csc reports it too.
fn validate_unsafe_permitted(binder: &mut Binder, declaration: &TypeDecl) {
    if !binder.unsafe_option_missing() {
        return;
    }
    let is_unsafe = |modifiers: &[Modifier]| modifiers.iter().any(|m| matches!(m, Modifier::Unsafe));
    if is_unsafe(&declaration.modifiers) {
        let has_buffer = declaration.members.iter().any(|member| {
            matches!(member, Member::Field { buffer: Some(_), .. })
        });
        binder.report(Diagnostic::new(
            DiagnosticKind::UnsafeCodeRequiresOption,
            if has_buffer { declaration.name_span } else { declaration.span },
        ));
    }
    for member in &declaration.members {
        let (modifiers, span) = match member {
            Member::Field { modifiers, buffer: Some(_), declarators, span, .. } => {
                (modifiers, declarators.first().map_or(span, |d| &d.name_span))
            }
            Member::Method { modifiers, span, .. }
            | Member::Field { modifiers, span, .. }
            | Member::Property { modifiers, span, .. }
            | Member::Indexer { modifiers, span, .. }
            | Member::Constructor { modifiers, span, .. }
            | Member::Destructor { modifiers, span, .. }
            | Member::Operator { modifiers, span, .. }
            | Member::ConversionOperator { modifiers, span, .. }
            | Member::EventField { modifiers, span, .. }
            | Member::Event { modifiers, span, .. } => (modifiers, span),
            _ => continue,
        };
        if is_unsafe(modifiers) {
            binder.report(Diagnostic::new(
                DiagnosticKind::UnsafeCodeRequiresOption,
                *span,
            ));
        }
    }
}

/// Checks the parameter list of each conversion operator. The scoped signature check
/// resolves the parameter and target types for a declaration with one parameter.
fn validate_conversion_operators(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        if let Member::ConversionOperator { parameters, span, .. } = member {
            if parameters.len() != 1 {
                binder.report(Diagnostic::new(
                    DiagnosticKind::OverloadableUnaryOperatorExpected,
                    *span,
                ));
            }
        }
    }
}

/// Checks conversions under ECMA-334 2nd ed 17.9.3, ECMA-334 4th ed 17.9.3 and
/// 25.1.10, C# 3.0 spec, 10.10.3, C# 4.0 spec, 10.10.3, ECMA-334 5th ed 15.10.4,
/// ECMA-334 6th ed 14.10.4, and ECMA-334 7th ed 15.10.4.
fn validate_conversion_signature(
    binder: &mut Binder,
    declaring_kind: TypeKind,
    direction: ConversionDirection,
    target: &TypeRef,
    parameter: &Parameter,
) {
    let from = binder.quietly(|b| b.resolve_type_ref(&parameter.ty));
    let to = binder.quietly(|b| b.resolve_type_ref(target));
    if from.is_error() || to.is_error() {
        return;
    }
    let enclosing = binder.current_type_as_value();
    let source = crate::conversion::nullable_underlying(&from).unwrap_or(&from);
    let destination = crate::conversion::nullable_underlying(&to).unwrap_or(&to);
    // A side written by the enclosing type's own name is that type. Only a struct declared as
    // `System.Nullable<T>` reads otherwise once its nullable is removed: written by name, a side
    // is the struct itself, while a side written `T?` is the nullable type, whose underlying
    // type is `T`.
    let named = |resolved: &TypeSymbol, written: &TypeRef| {
        resolved == &enclosing
            && !matches!(written.kind, lamella_syntax::ast::TypeRefKind::Nullable(_))
    };
    let (other, same) = if source == &enclosing {
        (destination, source == destination)
    } else if destination == &enclosing {
        (source, source == destination)
    } else if named(&from, &parameter.ty) {
        (destination, from == to)
    } else if named(&to, target) {
        (source, from == to)
    } else {
        binder.report(Diagnostic::new(
            DiagnosticKind::ConversionMustInvolveEnclosingType,
            target.span,
        ));
        return;
    };
    if !matches!(declaring_kind, TypeKind::Class | TypeKind::Struct) {
        return;
    }
    let signature = || {
        let keyword = match direction {
            ConversionDirection::Implicit => "implicit",
            ConversionDirection::Explicit => "explicit",
        };
        alloc::format!(
            "{}.{keyword} operator {}({})",
            binder.short_type_display(&enclosing),
            binder.short_type_display(&to),
            binder.short_type_display(&from),
        )
        .into()
    };
    let model = binder.model();
    let error = if same {
        DiagnosticKind::ConversionToSameType
    } else if model
        .get_by_symbol(other)
        .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
    {
        DiagnosticKind::ConversionWithInterface(signature())
    } else if *other == TypeSymbol::Special(SpecialType::Object)
        || model.base_class_chain(&enclosing).any(|link| &link.ty == other)
    {
        DiagnosticKind::ConversionWithBaseType(signature())
    } else if model.base_class_chain(other).any(|link| link.ty == enclosing) {
        DiagnosticKind::ConversionWithDerivedType(signature())
    } else {
        return;
    };
    binder.report(Diagnostic::new(error, target.span));
}

fn valid_operator_arity(operator: OverloadableOperator, count: usize) -> bool {
    match count {
        1 => is_unary_only_operator(operator)
            || matches!(operator, OverloadableOperator::Plus | OverloadableOperator::Minus),
        2 => !is_unary_only_operator(operator),
        _ => false,
    }
}

fn validate_operator_arity(binder: &mut Binder, declaration: &TypeDecl) {
    // Operators cannot take ref, out or params parameters (ECMA-334 2nd ed
    // 17.9, Operators, and 17.5.1, Method parameters). CS0631 identifies the
    // operator once, while CS1670 identifies each params keyword.
    fn check_operand_modes(binder: &mut Binder, parameters: &[Parameter], span: Span, static_class: bool) {
        if !static_class && parameters.iter().any(|p| {
            matches!(p.modifier, Some(ParameterModifier::Ref | ParameterModifier::Out))
        }) {
            binder.report(Diagnostic::new(DiagnosticKind::OperatorRefOrOut, span));
        }
        for parameter in parameters {
            if parameter.modifier == Some(ParameterModifier::Params) {
                let start = parameter.span.start;
                binder.report(Diagnostic::new(
                    DiagnosticKind::OperatorParameterArray,
                    Span::new(start, start + "params".len() as u32),
                ));
            }
        }
    }

    for member in &declaration.members {
        if let Member::Operator {
            operator,
            operator_span,
            parameters,
            return_type,
            span,
            ..
        } = member
        {
            let static_class = binder.is_static_class(&binder.current_type_as_value());
            if valid_operator_arity(*operator, parameters.len()) {
                check_operand_modes(binder, parameters, *operator_span, static_class);
            }
            // The static class already has an error on the operator itself
            // (ECMA-334 4th ed 17.1.1.3, Static classes).
            if static_class {
                continue;
            }
            if parameters.len() == 2 && is_unary_only_operator(*operator) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::OverloadableBinaryOperatorExpected,
                    *span,
                ));
            } else if matches!(declaration.kind, TypeKind::Class | TypeKind::Struct) {
                validate_operator_signature(
                    binder, declaration, *operator, parameters, return_type, *operator_span,
                );
            }
            // Second edition 14.8 requires the containing type as the first operand and
            // int as the count. Fourth edition 17.9.2 also admits the nullable containing
            // type and an int? count. Seventh edition 15.10.3 keeps both; C# 11 removes
            // only the count restriction.
            if matches!(
                operator,
                OverloadableOperator::LeftShift | OverloadableOperator::RightShift
            ) && parameters.len() == 2
            {
                let first = binder.canonicalize(&bind_type(&parameters[0].ty));
                let enclosing = binder.current_type_as_value();
                let nullable_first = binder.language_version() >= LanguageVersion::CSharp2;
                if first != enclosing
                    && !(nullable_first
                        && crate::conversion::nullable_underlying(&first) == Some(&enclosing))
                    && binder.names_a_known_type(&first)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ShiftFirstOperandMustBeContainingType {
                            nullable_allowed: nullable_first,
                        },
                        parameters[0].ty.span,
                    ));
                }
                let count = binder.canonicalize(&bind_type(&parameters[1].ty));
                let int = TypeSymbol::Special(SpecialType::Int32);
                let nullable_allowed = binder.language_version() >= LanguageVersion::CSharp2;
                if binder.language_version() < LanguageVersion::CSharp11
                    && count != int
                    && !(nullable_allowed
                        && crate::conversion::nullable_underlying(&count) == Some(&int))
                {
                    if binder.language_version() >= LanguageVersion::CSharp3 {
                        binder.gate_feature(Feature::RelaxedShiftOperators, parameters[1].ty.span);
                    } else {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ShiftCountMustBeInt { nullable_allowed },
                            parameters[1].ty.span,
                        ));
                    }
                }
            }
        } else if let Member::ConversionOperator { direction, target, parameters, .. } = member {
            let static_class = binder.is_static_class(&binder.current_type_as_value());
            check_operand_modes(binder, parameters, target.span, static_class);
            if !static_class && let [parameter] = parameters.as_slice() {
                validate_conversion_signature(binder, declaration.kind, *direction, target, parameter);
            }
        }
    }
}

/// Checks class and struct operator signatures under ECMA-334 2nd ed 17.9.1 and 17.9.2,
/// ECMA-334 4th ed 17.9.1 and 17.9.2, C# 3.0 spec, 10.10.1 and 10.10.2, C# 4.0 spec,
/// 10.10.1 and 10.10.2, ECMA-334 5th ed 15.10.2 and 15.10.3, ECMA-334 6th ed 14.10.2
/// and 14.10.3, and ECMA-334 7th ed 15.10.2 and 15.10.3.
fn validate_operator_signature(
    binder: &mut Binder,
    declaration: &TypeDecl,
    op: OverloadableOperator,
    parameters: &[Parameter],
    return_type: &TypeRef,
    span: Span,
) {
    use OverloadableOperator as O;

    let step = matches!(op, O::Increment | O::Decrement);
    let unary_only = is_unary_only_operator(op);
    let version = binder.language_version();
    let enclosing = binder.current_type_as_value();
    let contains_operand = |ty: &TypeSymbol| {
        ty == &enclosing
            || (version >= LanguageVersion::CSharp2
                && crate::conversion::nullable_underlying(ty) == Some(&enclosing))
    };
    let signature_type =
        |binder: &mut Binder, ty: &TypeRef| binder.quietly(|b| b.resolve_type_ref(ty));
    let error = match parameters {
        [] if step => DiagnosticKind::FeatureRequiresLaterVersion {
            feature: "user-defined compound assignment operators".into(),
            required: "14.0".into(),
            current: version,
        },
        [_] if !unary_only && !matches!(op, O::Plus | O::Minus) => {
            DiagnosticKind::OverloadableUnaryOperatorExpected
        }
        [parameter] => {
            let operand = signature_type(binder, &parameter.ty);
            if matches!(op, O::True | O::False) {
                let result = signature_type(binder, return_type);
                if !result.is_error() && result != TypeSymbol::Special(SpecialType::Boolean) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::TruthOperatorReturnType,
                        span,
                    ));
                }
            }
            if operand.is_error() {
                return;
            }
            if !contains_operand(&operand) {
                if step {
                    DiagnosticKind::StepOperatorParameterType
                } else {
                    DiagnosticKind::UnaryOperatorParameterType
                }
            } else if step {
                let result = signature_type(binder, return_type);
                // From C# 3 the result of `++` or `--` may be a type derived from the containing
                // type (C# 3.0 spec, 10.10.1, Unary operators). In C# 2 that holds only in a generic
                // class (ECMA-334 4th ed 25.1.10, Operators in generic classes), and an ordinary
                // class returns its own type (4th ed 17.9.1, Unary operators).
                let derived_allowed = version >= LanguageVersion::CSharp3
                    || (version == LanguageVersion::CSharp2
                        && declaration.kind == TypeKind::Class
                        && binder.has_type_parameters_in_scope());
                if result.is_error() || result == operand {
                    return;
                }
                if derived_allowed && declaration.kind == TypeKind::Class {
                    let derived = match &result {
                        TypeSymbol::Parameter(_) | TypeSymbol::Array { .. } => {
                            crate::conversion::ReferenceConversions::in_scope(binder)
                                .implicit(&result, &operand)
                        }
                        _ => binder
                            .model()
                            .base_class_chain(&result)
                            .any(|link| link.ty == operand),
                    };
                    if derived {
                        return;
                    }
                }
                DiagnosticKind::StepOperatorReturnType { derived_allowed }
            } else {
                return;
            }
        }
        [_, _] if matches!(op, O::LeftShift | O::RightShift) => return,
        [left, right] => {
            let left = signature_type(binder, &left.ty);
            let right = signature_type(binder, &right.ty);
            if left.is_error()
                || right.is_error()
                || contains_operand(&left)
                || contains_operand(&right)
            {
                return;
            }
            DiagnosticKind::BinaryOperatorParameterType
        }
        _ if unary_only => DiagnosticKind::UnaryOperatorArity(operator_source_symbol(op)),
        _ => DiagnosticKind::BinaryOperatorArity(operator_source_symbol(op)),
    };
    binder.report(Diagnostic::new(error, span));
}

/// The operator a pairable operator requires alongside it (17.9.2), or `None` for one that
/// stands alone. A type cannot support one direction of a comparison without the other, nor
/// `true` without `false`, because the language uses each pair together.
fn required_operator_partner(operator: OverloadableOperator) -> Option<OverloadableOperator> {
    use OverloadableOperator as O;
    Some(match operator {
        O::Equality => O::Inequality,
        O::Inequality => O::Equality,
        O::LessThan => O::GreaterThan,
        O::GreaterThan => O::LessThan,
        O::LessThanOrEqual => O::GreaterThanOrEqual,
        O::GreaterThanOrEqual => O::LessThanOrEqual,
        O::True => O::False,
        O::False => O::True,
        _ => return None,
    })
}

/// Checks operator pairs across all declarations of the type. Binary partners have matching
/// return and parameter types (ECMA-334 2nd ed 17.9.2, ECMA-334 4th ed 17.9.2, C# 3.0 spec,
/// 10.10.2, C# 4.0 spec, 10.10.2, ECMA-334 5th ed 15.10.3, ECMA-334 6th ed 14.10.3,
/// and ECMA-334 7th ed 15.10.3).
fn validate_operator_pairs(binder: &mut Binder, declaration: &TypeDecl) {
    if !matches!(declaration.kind, TypeKind::Class | TypeKind::Struct) {
        return;
    }
    let declarations = declaration.members.iter().filter(|member| {
        matches!(member, Member::Operator { .. } | Member::ConversionOperator { .. })
    });
    if !declarations.clone().any(|member| {
        matches!(member, Member::Operator { operator, .. } if required_operator_partner(*operator).is_some())
    }) {
        return;
    }
    let origin = (binder.source_unit, declaration.span.start);
    let model = binder.model();
    let Some((owner, part)) = model.source_parts.iter().find_map(|((ns, name), parts)| {
        let part = parts.get(&origin)?;
        Some((model.get(ns, name)?, part))
    }) else {
        return;
    };
    // Each operator declaration, including a conversion, contributes one method in source order.
    let methods = owner.methods[part.members.methods.clone()]
        .iter()
        .filter(|m| m.is_operator);
    let mut missing = Vec::new();
    for (member, method) in declarations.zip(methods) {
        let Member::Operator {
            operator,
            parameters,
            operator_span,
            ..
        } = member
        else {
            continue;
        };
        let Some(partner) = required_operator_partner(*operator) else {
            continue;
        };
        // The unary rule requires both tokens (ECMA-334 2nd ed 17.9.1, ECMA-334 4th ed 17.9.1,
        // C# 3.0 spec, 10.10.1, C# 4.0 spec, 10.10.1, ECMA-334 5th ed 15.10.2,
        // ECMA-334 6th ed 14.10.2, and ECMA-334 7th ed 15.10.2).
        let tokens_suffice = matches!(operator, OverloadableOperator::True | OverloadableOperator::False)
            && binder.language_version() < LanguageVersion::CSharp8;
        if owner.methods.iter().any(|other| {
            other.is_operator
                && &*other.name == partner.method_name(parameters.len())
                && (tokens_suffice
                    || (other.parameters == method.parameters && other.return_type == method.return_type))
        }) {
            continue;
        }
        missing.push(Diagnostic::new(
            DiagnosticKind::OperatorRequiresMatchingOperator {
                operator: alloc::format!(
                    "{}.operator {}({})",
                    declaration.name,
                    operator_source_symbol(*operator),
                    parameter_type_list(parameters)
                )
                .into(),
                partner: operator_source_symbol(partner),
            },
            *operator_span,
        ));
    }
    for diagnostic in missing {
        binder.report(diagnostic);
    }
}

/// Check class and struct headers at every nesting depth. Only top-level types
/// need the namespace restrictions on accessibility and `new` (ECMA-334 2nd ed
/// 10.5.1, Declared accessibility, and 17.2.6.3, Hiding).
fn validate_top_level_type_modifiers(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let symbol = declared_symbol(namespace, declaration);
    let static_part = declaration.modifiers.contains(&Modifier::Partial)
        && binder.static_partial_classes.contains(&(namespace.to_string(), declared_type_name(declaration)));
    if declaration.kind == TypeKind::Class
        && (declaration.modifiers.contains(&Modifier::Static) || static_part)
    {
        binder.in_type_header(&symbol, |binder| {
            check_static_modifiers(binder, namespace, declaration);
        });
    }
    // A struct is never abstract and is implicitly sealed, so its declaration
    // permits neither modifier (ECMA-334 2nd ed 18.3.2, Inheritance).
    if declaration.kind == TypeKind::Struct {
        for (modifier, name) in [(Modifier::Abstract, "abstract"), (Modifier::Sealed, "sealed")] {
            if declaration.modifiers.contains(&modifier) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::ModifierNotValidForItem { modifier: name.into() },
                    declaration.name_span,
                ));
            }
        }
    }
    let is_nested = binder
        .model()
        .get_by_symbol(&symbol)
        .is_some_and(|info| info.enclosing.is_some());
    if is_nested {
        return;
    }
    if declaration
        .modifiers
        .iter()
        .any(|m| matches!(m, Modifier::Private | Modifier::Protected))
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::NamespaceElementBadAccessibility,
            declaration.span,
        ));
    }
    if declaration.modifiers.iter().any(|m| matches!(m, Modifier::New)) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: "new".into(),
            },
            declaration.span,
        ));
    }
}

/// Check the first entry for a prohibited direct base (ECMA-334 2nd ed
/// 17.1.2, Class base specification, and 17.1.2.1, Base classes).
/// A class derived through MulticastDelegate would also derive from
/// Delegate without a delegate declaration (ECMA-334 2nd ed 22.1,
/// Delegate declarations).
fn check_special_class_base(binder: &mut Binder, declaration: &TypeDecl) {
    let Some(reference) = declaration.bases.first() else {
        return;
    };
    if declaration.kind != TypeKind::Class || binder.is_top_level_annotation(reference) {
        return;
    }
    let ty = binder.quietly(|b| b.resolve_type_ref(reference));
    if let Some(base) = special_base_name(binder, &ty) {
        binder.report(Diagnostic::new(
            DiagnosticKind::DeriveFromSpecialClass { derived: escaped_current_type_name(binder), base },
            reference.span,
        ));
    }
}

/// The name of `ty` if it is one of the core library's five classes that no class can name as its base
/// (ECMA-334 4th ed 17.1.2.1, Base classes).
pub(crate) fn special_base_name(binder: &Binder, ty: &TypeSymbol) -> Option<Box<str>> {
    let TypeSymbol::Named(parts) = ty else {
        return None;
    };
    let [namespace, name] = &parts[..] else {
        return None;
    };
    if &**namespace != "System"
        || !matches!(&**name, "Array" | "Delegate" | "MulticastDelegate" | "Enum" | "ValueType")
    {
        return None;
    }
    let model = binder.model();
    let (Some(base), Some(object)) = (model.get("System", name), model.get("System", "Object")) else {
        return None;
    };
    // A source declaration can hide even System.Object. The model records
    // the core library's System.Array before it adds source declarations.
    let core = model
        .array_base_types
        .first()
        .and_then(|(_, owner)| owner.as_deref())
        .or(object.assembly.as_deref());
    if base.assembly.as_deref() != core || base.enclosing.is_some() {
        return None;
    }
    // The core library itself defines these two links in the type hierarchy.
    if core.is_none() && !object.is_external && !base.is_external {
        let declaring = binder.current_type_or_error();
        if (&**name == "ValueType" && declaring == named_symbol("System", "Enum"))
            || (&**name == "Delegate" && declaring == named_symbol("System", "MulticastDelegate"))
        {
            return None;
        }
    }
    Some(name.clone())
}

/// A static class cannot be abstract or sealed. Combine the modifiers
/// from all parts and report each conflict at the first declaration
/// (ECMA-334 4th ed 17.1.1.3, Static classes).
fn check_static_modifiers(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let mut abstract_class = declaration.modifiers.contains(&Modifier::Abstract);
    let mut sealed = declaration.modifiers.contains(&Modifier::Sealed);
    if declaration.modifiers.contains(&Modifier::Partial) {
        let key = (namespace.to_string(), declared_type_name(declaration));
        let model = binder.model();
        if let Some((first, _)) = model.source_parts.get(&key).and_then(|parts| parts.first_key_value())
            && *first != (binder.source_unit, declaration.span.start)
        {
            return;
        }
        if let Some(info) = model.get(&key.0, &key.1) {
            abstract_class |= info.is_abstract;
            sealed |= info.is_sealed;
        }
    }
    if abstract_class {
        binder.report(Diagnostic::new(
            DiagnosticKind::AbstractTypeSealedOrStatic {
                type_name: binder.short_type_display(&binder.current_type_as_value()),
            },
            declaration.name_span,
        ));
    }
    if sealed {
        binder.report(Diagnostic::new(
            DiagnosticKind::StaticClassSealed {
                type_name: binder.short_type_display(&binder.current_type_as_value()),
            },
            declaration.name_span,
        ));
    }
}

/// Resolve names in the header before classifying bases. Return true
/// when the class check handles the whole list, including sealed bases.
fn check_base_class_kind(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
) -> bool {
    let bases: Vec<_> = declaration.bases.iter()
        .map(|base| binder.quietly(|b| b.resolve_type_ref(base)).fold_builtin())
        .collect();
    check_duplicate_interfaces(binder, declaration, &bases);
    let has_parameter = check_base_parameters(binder, declaration, &bases);
    if declaration.kind != TypeKind::Class {
        return false;
    }
    let static_class = binder.is_static_class(&binder.current_type_as_value());
    // A class base must precede the interfaces (ECMA-334 2nd ed
    // 17.1.2, Class base specification). A misplaced class still
    // determines whether the declaration is an attribute class.
    if !static_class && bases.len() > 1
        && binder.model().get_by_symbol(&bases[0]).is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
        && let Some(index) = bases.iter().position(|base| {
            binder.model().get_by_symbol(base).is_some_and(|info| info.kind == crate::symbols::TypeKind::Class)
        })
    {
        validate_static_class_header(binder, namespace, declaration, false, &bases);
        check_generic_attribute_base(binder, namespace, declaration, &bases, index);
        return true;
    }
    if !has_parameter && !static_class && !bases.iter().any(|base| binder.is_static_class(base)) {
        return check_generic_attribute_base(binder, namespace, declaration, &bases, 0);
    }
    validate_static_class_header(binder, namespace, declaration, static_class, &bases);
    true
}

/// A class nested in a generic class is itself generic (ECMA-334 4th ed
/// 25.1.11, Nested types in generic classes). Include the enclosing
/// parameters when checking for a direct or indirect attribute base
/// (ECMA-334 4th ed 24.1, Attribute classes). The C# 11 proposal
/// Generic attributes lifts the restriction on generic classes.
/// Return true only when this check handles a sealed base.
fn check_generic_attribute_base(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    bases: &[TypeSymbol],
    index: usize,
) -> bool {
    let Some(base) = bases.get(index) else { return false };
    let model = binder.model();
    let current = binder.language_version();
    // A misplaced base already has the order error at its name.
    let sealed = index == 0 && model.get_by_symbol(base).is_some_and(|info| info.is_sealed);
    if (current >= LanguageVersion::CSharp11 && !sealed)
        || model.get_by_symbol(&binder.current_type_or_error())
            .is_none_or(|owner| owner.type_parameters.is_empty())
    {
        return false;
    }
    let attribute = named_symbol("System", "Attribute");
    if !model.base_class_chain(base).any(|link| link.ty == attribute) {
        return false;
    }
    if declaration.modifiers.contains(&Modifier::Partial)
        && !binder.reported_attribute_bases.insert((namespace.to_string(), declared_type_name(declaration)))
    {
        return sealed;
    }
    if sealed {
        validate_static_class_header(binder, namespace, declaration, false, bases);
        return true;
    }
    binder.report(Diagnostic::new(
        DiagnosticKind::FeatureRequiresLaterVersion {
            feature: "generic attributes".into(),
            required: "11.0".into(),
            current,
        },
        declaration.bases[index].span,
    ));
    false
}

/// A written base of a declaration and the type that it means.
struct ResolvedBase {
    name: Box<str>,
    kind: crate::symbols::TypeKind,
    is_sealed: bool,
    span: Span,
}

/// The bases of `declaration` that are found, in the order in which they are written. An annotated base, `B?`, has its own
/// error and is left out.
fn resolved_bases(binder: &mut Binder, enclosing: &TypeSymbol, declaration: &TypeDecl) -> Vec<ResolvedBase> {
    binder.in_type_header(enclosing, |binder| {
        let mut found = Vec::new();
        for reference in &declaration.bases {
            if binder.is_top_level_annotation(reference) {
                continue;
            }
            let ty = binder.quietly(|binder| binder.resolve_type_ref(reference)).fold_builtin();
            let Some((kind, is_sealed)) = binder.model().get_by_symbol(&ty).map(|info| (info.kind, info.is_sealed)) else {
                continue;
            };
            found.push(ResolvedBase { name: binder.short_type_display(&ty), kind, is_sealed, span: reference.span });
        }
        found
    })
}

/// Check each part's written list because the merged list loses
/// repetitions (ECMA-334 4th ed 17.1.2.2, Interface implementations,
/// 18.1.2, Struct interfaces, and 20.1.2, Base interfaces).
fn check_duplicate_interfaces(binder: &mut Binder, declaration: &TypeDecl, bases: &[TypeSymbol]) {
    for (index, (reference, ty)) in declaration.bases.iter().zip(bases).enumerate() {
        if bases[..index].contains(ty)
            && binder.model().get_by_symbol(ty).is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
        {
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateBaseInterface(
                    binder.short_type_display_with(ty, IdentifierStyle::EscapeKeywords),
                ),
                reference.span,
            ));
        }
    }
}

/// A base can use a type parameter in an argument, but the parameter
/// alone cannot be a base (ECMA-334 4th ed 17.1.2.1, Base classes,
/// 17.1.2.2, Interface implementations, 18.1.2, Struct interfaces,
/// and 20.1.2, Base interfaces). Keep a parameter out of the lookup
/// for a class that happens to have the same name.
fn check_base_parameters(binder: &mut Binder, declaration: &TypeDecl, bases: &[TypeSymbol]) -> bool {
    let mut found = false;
    for (reference, ty) in declaration.bases.iter().zip(bases) {
        if let TypeSymbol::Parameter(parameter) = ty {
            binder.report(Diagnostic::new(
                DiagnosticKind::TypeParameterAsBaseClass { name: parameter.name.clone() },
                reference.span,
            ));
            found = true;
        }
    }
    found
}

/// A static class can neither inherit explicitly nor serve as a base
/// (ECMA-334 4th ed 17.1.1.3, Static classes). The class entry must
/// precede any interfaces (ECMA-334 2nd ed 17.1.2, Class base specification).
fn validate_static_class_header(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    static_class: bool,
    bases: &[TypeSymbol],
) {
    use crate::symbols::TypeKind as Kind;
    let derived = binder.short_type_display(&binder.current_type_as_value());
    let mut first_class = None;
    for (index, (base, ty)) in declaration.bases.iter().zip(bases).enumerate() {
        let info = binder.model().get_by_symbol(ty);
        let kind = info.as_ref().map(|info| info.kind);
        let sealed = info.as_ref().is_some_and(|info| info.is_sealed && !info.is_static_class);
        let name = if ty.is_error() {
            bind_type(base).to_string().into_boxed_str()
        } else {
            binder.short_type_display(ty)
        };
        let diagnostic = match (ty, kind) {
            (_, Some(Kind::Interface)) if static_class => {
                DiagnosticKind::StaticClassImplementsInterface { type_name: derived.clone() }
            }
            (_, Some(Kind::Interface)) => continue,
            (TypeSymbol::Parameter(_), _) => continue,
            (_, Some(Kind::Enum)) => DiagnosticKind::BaseTypeNotInterface { base: name },
            (_, Some(Kind::Struct | Kind::Delegate)) if index > 0 => {
                DiagnosticKind::BaseTypeNotInterface { base: name }
            }
            _ if index == 0 && static_class => {
                first_class = Some(name.clone());
                let object = *ty == TypeSymbol::Special(SpecialType::Object);
                let version = binder.language_version();
                if (object && !(LanguageVersion::CSharp2..LanguageVersion::CSharp8).contains(&version))
                    || special_base_name(binder, ty).is_some()
                {
                    continue;
                }
                DiagnosticKind::StaticClassWithBaseClass {
                    type_name: derived.clone(),
                    base: (!object).then_some(name),
                }
            }
            _ if index == 0 && sealed => {
                DiagnosticKind::DeriveFromSealed { derived: derived.clone(), base: name }
            }
            _ if index > 0 && ty.is_error() => continue,
            _ => {
                if let Some(first) = &first_class {
                    DiagnosticKind::MultipleClassBases {
                        type_name: derived.clone(), first: first.clone(), second: name,
                    }
                } else {
                    first_class = Some(name.clone());
                    if binder.is_static_class(ty)
                        && (!declaration.modifiers.contains(&Modifier::Partial)
                            || binder.reported_static_bases.insert((namespace.to_string(), declared_type_name(declaration))))
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::DeriveFromStatic { derived: derived.clone(), base: name.clone() },
                            declaration.name_span,
                        ));
                    }
                    if index == 0 {
                        continue;
                    }
                    DiagnosticKind::ClassBaseAfterInterface(name)
                }
            }
        };
        binder.report(Diagnostic::new(diagnostic, base.span));
    }
}

/// The modifiers written on an interface member. Through C# 7.3 a member takes none but `new` (ECMA-334 2nd ed
/// 20.2, Interface members), and C# 8 admits an accessibility, `abstract`, `sealed`, `virtual`, `static`, `extern`
/// and `async` there, for default interface methods. So below C# 8 csc reports each of those modifiers with CS8703
/// at the member's name, a two-word accessibility as one, and a field-like event at each of its names. From C# 8 an
/// accessibility other than `public`, `public` on a static member, or a static property whose accessors have no
/// bodies (an automatically implemented one, with a static field behind it) belongs to default interface methods,
/// which this build does not implement, so it is refused by that feature's gate at the member's name. A member that
/// lacks a body it needs is csc's CS0501 instead, and draws no gate.
///
/// `static` with `abstract`, `virtual` or `sealed` declares a static abstract member, which C# 11 admits. Below C# 11
/// csc reports only that modifier, with CS8703 against C# 11 at the member's name, and none of the member's other
/// modifiers. From C# 11 the declaration is valid and draws nothing here.
fn check_interface_member_modifiers(binder: &mut Binder, member: &Member, modifiers: &[Modifier]) {
    let names: Vec<Span> = match member {
        Member::Method { name_span, .. }
        | Member::Property { name_span, .. }
        | Member::Indexer { name_span, .. }
        | Member::Event { name_span, .. } => alloc::vec![*name_span],
        Member::EventField { declarators, .. } => declarators.iter().map(|declarator| declarator.span).collect(),
        _ => return,
    };
    let has = |modifier: Modifier| modifiers.contains(&modifier);
    let current = binder.language_version();
    if is_static_abstract_form(modifiers) {
        let required = Feature::StaticAbstractMembersInInterfaces.introduced_in();
        if current < required {
            for span in names {
                for (modifier, name) in [(Modifier::Abstract, "abstract"), (Modifier::Sealed, "sealed"), (Modifier::Virtual, "virtual")] {
                    if has(modifier) {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InterfaceMemberModifier { modifier: name.into(), current, required },
                            span,
                        ));
                    }
                }
            }
        }
        return;
    }
    let feature = Feature::DefaultInterfaceImplementation;
    if current.supports(feature) {
        if lacks_needed_body(member, modifiers) {
            return;
        }
        let other_access = has(Modifier::Private) || has(Modifier::Protected) || has(Modifier::Internal);
        if other_access || (has(Modifier::Public) && has(Modifier::Static)) || is_static_auto_property(member) {
            for span in names {
                binder.gate_feature(feature, span);
            }
        }
        return;
    }
    let mut written: Vec<&str> = Vec::new();
    for (modifier, name) in [
        (Modifier::Abstract, "abstract"),
        (Modifier::Sealed, "sealed"),
        (Modifier::Static, "static"),
        (Modifier::Public, "public"),
    ] {
        if has(modifier) {
            written.push(name);
        }
    }
    match (has(Modifier::Private), has(Modifier::Protected), has(Modifier::Internal)) {
        (true, true, _) => written.push("private protected"),
        (false, true, true) => written.push("protected internal"),
        (private, protected, internal) => {
            if protected {
                written.push("protected");
            }
            if internal {
                written.push("internal");
            }
            if private {
                written.push("private");
            }
        }
    }
    for (modifier, name) in [(Modifier::Extern, "extern"), (Modifier::Virtual, "virtual"), (Modifier::Async, "async")] {
        if has(modifier) {
            written.push(name);
        }
    }
    for span in names {
        for name in &written {
            binder.report(Diagnostic::new(
                DiagnosticKind::InterfaceMemberModifier {
                    modifier: (*name).into(),
                    current,
                    required: feature.introduced_in(),
                },
                span,
            ));
        }
    }
}

/// Whether an interface member written with `modifiers` is not implicitly abstract and so needs a body: one that is
/// `private` (not `private protected`, which derived interfaces reach), `static`, `sealed` or `virtual`, and neither
/// `abstract` nor `extern`.
fn interface_member_needs_body(modifiers: &[Modifier]) -> bool {
    let has = |modifier: Modifier| modifiers.contains(&modifier);
    let private = has(Modifier::Private) && !has(Modifier::Protected);
    !has(Modifier::Abstract)
        && !has(Modifier::Extern)
        && (private || has(Modifier::Static) || has(Modifier::Sealed) || has(Modifier::Virtual))
}

/// Whether `member` is a static, non-abstract property of an interface whose accessors have no bodies: an
/// automatically implemented property, which C# 8 admits, with a static field behind it.
fn is_static_auto_property(member: &Member) -> bool {
    let Member::Property { modifiers, getter, setter, .. } = member else {
        return false;
    };
    modifiers.contains(&Modifier::Static)
        && !modifiers.contains(&Modifier::Abstract)
        && !modifiers.contains(&Modifier::Extern)
        && (getter.is_some() || setter.is_some())
        && [getter, setter].into_iter().flatten().all(|accessor| accessor.body.is_none())
}

/// Whether an interface method or property lacks a body that it needs (see [`interface_member_needs_body`]).
fn lacks_needed_body(member: &Member, modifiers: &[Modifier]) -> bool {
    if !interface_member_needs_body(modifiers) || is_static_auto_property(member) {
        return false;
    }
    match member {
        Member::Method { body, .. } => body.is_none(),
        Member::Property { getter, setter, .. } => {
            [getter, setter].into_iter().flatten().any(|accessor| accessor.body.is_none())
        }
        _ => false,
    }
}

/// csc's CS0501 for an interface member that lacks a body it needs: at a method's name, and at each bodiless
/// accessor of a property, at every version.
fn report_missing_interface_bodies(binder: &mut Binder, declaration: &TypeDecl, member: &Member, modifiers: &[Modifier]) {
    if !lacks_needed_body(member, modifiers) {
        return;
    }
    match member {
        Member::Method { name, name_span, parameters, .. } => binder.report(Diagnostic::new(
            DiagnosticKind::MethodMustHaveBody { method: method_signature(&declaration.name, name, parameters) },
            *name_span,
        )),
        Member::Property { name, getter, setter, .. } => {
            for (accessor, word) in [(getter, "get"), (setter, "set")] {
                if let Some(accessor) = accessor
                    && accessor.body.is_none()
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::MethodMustHaveBody {
                            method: alloc::format!("{}.{name}.{word}", declaration.name).into(),
                        },
                        accessor.keyword_span,
                    ));
                }
            }
        }
        _ => {}
    }
}

/// Whether an interface member's modifiers are `static` with `abstract`, `virtual` or `sealed`, the forms C# 11
/// admits for static abstract members.
fn is_static_abstract_form(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Static)
        && [Modifier::Abstract, Modifier::Virtual, Modifier::Sealed].iter().any(|modifier| modifiers.contains(modifier))
}

/// Checks interface member declarations under ECMA-334 2nd ed 20.2, ECMA-334 4th ed 20.2,
/// C# 3.0 spec, 13.2, C# 4.0 spec, 13.2, ECMA-334 5th ed 18.4.1, ECMA-334 6th ed 17.4.1,
/// and ECMA-334 7th ed 18.4.1, with version gates for later member forms.
fn validate_interface_members(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.kind != TypeKind::Interface {
        return;
    }
    let feature = Feature::DefaultInterfaceImplementation;
    let default_implementation = |binder: &mut Binder, span| binder.gate_feature(feature, span);
    for member in &declaration.members {
        let modifiers = match member {
            Member::Method { modifiers, .. }
            | Member::Property { modifiers, .. }
            | Member::Indexer { modifiers, .. }
            | Member::EventField { modifiers, .. }
            | Member::Event { modifiers, .. } => Some(modifiers),
            _ => None,
        };
        if let Some(modifiers) = modifiers {
            check_interface_member_modifiers(binder, member, modifiers);
            report_missing_interface_bodies(binder, declaration, member, modifiers);
            if is_static_abstract_form(modifiers)
                && !binder.language_version().supports(Feature::StaticAbstractMembersInInterfaces)
            {
                continue;
            }
        }
        match member {
            Member::Constructor { modifiers, name_span, .. }
                if !modifiers.contains(&Modifier::Static) =>
            {
                binder.report(Diagnostic::new(DiagnosticKind::InterfaceInstanceConstructor, *name_span));
            }
            Member::Field { modifiers, declarators, .. }
                if modifiers.contains(&Modifier::Const) && !binder.language_version().supports(feature) =>
            {
                for declarator in declarators {
                    default_implementation(binder, declarator.span);
                }
            }
            Member::Method {
                body: Some(body), ..
            } => default_implementation(binder, body.span),
            Member::Property { getter, setter, .. } | Member::Indexer { getter, setter, .. } => {
                for accessor in [getter, setter].into_iter().flatten() {
                    if let Some(body) = &accessor.body {
                        default_implementation(binder, body.span);
                    }
                }
            }
            Member::Event { adder, remover, .. } => {
                for accessor in [adder, remover].into_iter().flatten() {
                    default_implementation(binder, accessor.span);
                }
            }
            Member::Operator { span, .. } | Member::ConversionOperator { span, .. } => {
                default_implementation(binder, *span);
            }
            Member::NestedType(_) => default_implementation(binder, declaration.span),
            _ => {}
        }
    }
}

/// Before C# 10 a struct may initialize only static fields at their declaration
/// (ECMA-334 2nd ed 18.3.7, Field initializers). A field-like event stores its
/// delegate in a field (ECMA-334 2nd ed 17.7.1, Field-like events).
fn gate_struct_field_initializers(binder: &mut Binder, declaration: &TypeDecl) {
    let feature = Feature::StructFieldInitializers;
    if declaration.kind != TypeKind::Struct || binder.language_version().supports(feature) {
        return;
    }
    for member in &declaration.members {
        match member {
            Member::Field { modifiers, declarators, .. }
            | Member::EventField { modifiers, declarators, .. }
                if !is_static_member(modifiers) && !modifiers.contains(&Modifier::Const) =>
            {
                for declarator in declarators {
                    if declarator.initializer.is_some() {
                        binder.gate_feature(feature, declarator.span);
                    }
                }
            }
            // A property initializer initializes the backing field directly
            // (ECMA-334 6th ed 14.7.4, Automatically implemented properties).
            // Check the initializer independently of any accessor errors.
            // Before C# 6 the parser already reports the error at the equals sign.
            Member::Property { modifiers, initializer: Some(_), name_span, .. }
                if !is_static_member(modifiers)
                    && binder.language_version().supports(Feature::AutoPropertyInitializer) =>
            {
                binder.gate_feature(feature, *name_span);
            }
            _ => {}
        }
    }
}

/// A constructor's own declaration rules. A STATIC constructor is run by the runtime and never
/// called, so an accessibility modifier on it means nothing (`CS0515`, 17.11). And a constructor
/// is recognized by repeating the enclosing type's name, so one that does not is not a
/// constructor at all -- csc reads it as a method missing its return type (`CS1520`).
fn validate_constructors(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        let Member::Constructor {
            modifiers,
            name,
            parameters,
            span,
            ..
        } = member
        else {
            continue;
        };
        if **name != *declaration.name {
            binder.report(Diagnostic::new(
                DiagnosticKind::MethodMustHaveReturnType,
                *span,
            ));
            continue;
        }
        if declaration.kind == TypeKind::Struct
            && parameters.is_empty()
            && !modifiers.iter().any(|m| matches!(m, Modifier::Static))
        {
            binder.gate_feature(
                lamella_syntax::version::Feature::ParameterlessStructConstructor,
                *span,
            );
        }
        if !modifiers.iter().any(|m| matches!(m, Modifier::Static)) {
            continue;
        }
        if modifiers.iter().any(|m| {
            matches!(
                m,
                Modifier::Public | Modifier::Protected | Modifier::Internal | Modifier::Private
            )
        }) {
            binder.report(Diagnostic::new(
                DiagnosticKind::StaticConstructorAccessibility {
                    member: method_signature(&declaration.name, &declaration.name, parameters),
                },
                *span,
            ));
        }
    }
}

/// Checks explicit initializers under ECMA-334 2nd ed 17.11 and 18.3.8,
/// ECMA-334 4th ed 17.11 and 18.3.8, C# 3.0 spec, 10.12 and 11.3.8,
/// C# 4.0 spec, 10.12 and 11.3.8, ECMA-334 5th ed 15.12 and 16.4.9,
/// ECMA-334 6th ed 14.12 and 15.4.9, and ECMA-334 7th ed 15.12 and 16.4.9.
fn validate_constructor_initializers(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        let Member::Constructor {
            modifiers, name, name_span, initializer: Some(initializer), ..
        } = member else {
            continue;
        };
        if is_static_member(modifiers) {
            binder.report(Diagnostic {
                kind: DiagnosticKind::StaticConstructorInitializer(name.clone()),
                span: initializer.span,
                phase: DiagnosticPhase::Body,
            });
        }
        if declaration.kind == TypeKind::Struct
            && initializer.kind == lamella_syntax::ast::ConstructorInitializerKind::Base
        {
            let owner = binder.short_type_display(&binder.current_type_as_value());
            binder.report(Diagnostic {
                kind: DiagnosticKind::StructBaseConstructorCall(owner),
                span: *name_span,
                phase: DiagnosticPhase::Body,
            });
        }
    }
}

/// CS0106 for `async` anywhere but a method (15.15: the modifier belongs to methods and
/// anonymous functions alone). MEASURED on a field, a property and a delegate declaration --
/// each is exactly `The modifier 'async' is not valid for this item` -- and a constructor never
/// reaches here, because `async C()` parses as a method `C` of type `async` (also measured,
/// CS0246 + CS0542). A method's own async validity (CS1983's return-type rule, CS1988) is the
/// binder's method checking, not this walk.
/// The async method DECLARATION rules of 15.15.1, each measured against csc: the return type is
/// `void`, `Task` or `Task<T>` (CS1983 otherwise, csc's current text), no `ref` or `out`
/// parameters (CS1988) and no ref struct parameter (CS4012), and the phase-split refusal by name
/// -- a generic async method is permitted-but-unbuilt (LAM0001). A `Task<T>` return takes its
/// feature's version gate. Lives HERE, on
/// the AST, because a parameter's mode and a method's own type-parameter list are declaration
/// facts `bind_method`'s signature never carries. Guarded on the dialect supporting async at
/// all: below C# 5 the parser's one modifier gate is the whole report (measured).
fn validate_async_method_signatures(binder: &mut Binder, declaration: &TypeDecl) {
    if !binder.language_version().supports(Feature::AsyncFunction) {
        return;
    }
    for member in &declaration.members {
        let Member::Method {
            modifiers,
            return_type,
            type_parameters,
            parameters,
            span,
            ..
        } = member
        else {
            continue;
        };
        if !modifiers.iter().any(|m| matches!(m, Modifier::Async)) {
            continue;
        }
        if check_async_iterator_method(binder, declaration, member) {
            continue;
        }
        let return_symbol = binder.canonicalize(&bind_type(return_type));
        if !return_symbol.is_void() {
            if crate::bound::is_system_task_of_t(&return_symbol) {
                binder.gate_feature(Feature::AsyncTaskOfT, *span);
            } else if !binder.names_a_known_type(&return_symbol) {
                if written_as_task_of_t(return_type) {
                    binder.gate_feature(Feature::AsyncTaskOfT, *span);
                }
            } else if !crate::bound::is_system_task(&return_symbol) {
                binder.report(Diagnostic::new(DiagnosticKind::AsyncReturnType, *span));
            }
        }
        check_async_parameter_modes(binder, parameters, *span);
        for parameter in parameters {
            let ty = binder.canonicalize(&bind_type(&parameter.ty));
            if crate::conversion::is_by_ref_like(binder.model(), &ty) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AsyncByRefLikeParameter {
                        ty: ty.to_string().into(),
                    },
                    parameter.span,
                ));
            }
        }
        if !type_parameters.is_empty() || !declaration.type_parameters.is_empty() {
            binder.gate_feature(Feature::AsyncGenericMethod, *span);
        }
    }
}

/// An async function cannot have input, reference or output parameters
/// (ECMA-334 7th ed 15.15.1, General).
fn check_async_parameter_modes(binder: &mut Binder, parameters: &[Parameter], span: Span) {
    use ParameterModifier::{In, Out, Ref};
    let has_input = parameters.iter().any(|p| p.modifier == Some(In));
    for parameter in parameters {
        if matches!(parameter.modifier, Some(In | Ref | Out)) {
            if !has_input {
                binder.report(Diagnostic::new(DiagnosticKind::AsyncByRefParameter, span));
                break;
            }
            binder.report(Diagnostic::new(DiagnosticKind::AsyncByRefParameter, parameter.name_span));
        }
    }
}

fn check_async_iterator_method(binder: &mut Binder, declaration: &TypeDecl, member: &Member) -> bool {
    let Member::Method {
        name, name_span, body: Some(body), return_type, type_parameters, constraints, parameters, ..
    } = member else {
        return false;
    };
    if name.as_ref() == lamella_syntax::ast::TOP_LEVEL_ENTRY_POINT || body.first_yield().is_none() {
        return false;
    }
    let names: Vec<_> = declaration.type_parameters.iter().map(|p| p.name.clone()).collect();
    let declaring = quoted_type_name(&declaration.name, &names);
    let signature = diagnostic_method_signature(binder, &declaring, name, type_parameters, constraints, parameters);
    let result = binder.quietly(|b| {
        let entered = b.enter_type_parameters(type_parameters, constraints);
        let result = b.canonicalize(&bind_type(return_type));
        b.exit_type_parameters(entered);
        result
    });
    binder.check_async_iterator(&result, signature, *name_span);
    true
}

fn iterator_owner(binder: &Binder, interface: Option<&TypeRef>) -> Box<str> {
    let owner = binder.short_type_display(&binder.current_type_as_value());
    if let Some(interface) = interface {
        let qualifier = binder.short_type_display(&binder.canonicalize(&bind_type(interface)));
        alloc::format!("{owner}.{qualifier}").into()
    } else {
        owner
    }
}

/// Check each body at its own declaration. In particular, the getter of
/// a property can return an iterator even though its setter returns void
/// (ECMA-334 4th ed 26.1, Iterator blocks).
fn validate_iterator_signatures(binder: &mut Binder, enclosing: &TypeSymbol, declaration: &TypeDecl) {
    use lamella_syntax::ast::{Stmt, TOP_LEVEL_ENTRY_POINT};
    let yields = |body: &Option<Stmt>| body.as_ref().is_some_and(|body| body.first_yield().is_some());
    let outer = binder.replace_current_type(Some(enclosing.clone()));
    let void = TypeSymbol::Special(SpecialType::Void);
    for member in &declaration.members {
        let (result, signature, site, modifiers) = match member {
            Member::Method {
                name, name_span, return_type, type_parameters, constraints, parameters,
                explicit_interface, modifiers, body, ..
            } if name.as_ref() != TOP_LEVEL_ENTRY_POINT && !modifiers.contains(&Modifier::Async) && yields(body) => {
                let owner = iterator_owner(binder, explicit_interface.as_ref());
                let signature = diagnostic_method_signature(binder, &owner, name, type_parameters, constraints, parameters);
                let result = binder.quietly(|b| {
                    let entered = b.enter_type_parameters(type_parameters, constraints);
                    let result = b.canonicalize(&bind_type(return_type));
                    b.exit_type_parameters(entered);
                    result
                });
                (result, signature, *name_span, modifiers)
            }
            Member::Constructor { name, name_span, parameters, modifiers, body, .. } if yields(body) => {
                let owner = iterator_owner(binder, None);
                let signature = diagnostic_method_signature(binder, &owner, name, &[], &[], parameters);
                (void.clone(), signature, *name_span, modifiers)
            }
            Member::Destructor { name, name_span, modifiers, body, .. } if yields(body) => {
                let owner = iterator_owner(binder, None);
                (void.clone(), alloc::format!("{owner}.~{name}()").into(), *name_span, modifiers)
            }
            Member::Operator { operator, operator_span, parameters, return_type, modifiers, body, .. } if yields(body) => {
                let owner = iterator_owner(binder, None);
                let name = alloc::format!("operator {}", operator_source_symbol(*operator));
                let signature = diagnostic_method_signature(binder, &owner, &name, &[], &[], parameters);
                (binder.canonicalize(&bind_type(return_type)), signature, *operator_span, modifiers)
            }
            Member::ConversionOperator { direction, target, parameters, modifiers, body, .. } if yields(body) => {
                let owner = iterator_owner(binder, None);
                let keyword = match direction {
                    ConversionDirection::Implicit => "implicit",
                    ConversionDirection::Explicit => "explicit",
                };
                let result = binder.canonicalize(&bind_type(target));
                let name = alloc::format!("{keyword} operator {}", binder.short_type_display(&result));
                let signature = diagnostic_method_signature(binder, &owner, &name, &[], &[], parameters);
                (result, signature, target.span, modifiers)
            }
            Member::Property { getter, setter, ty, explicit_interface, modifiers, .. }
            | Member::Indexer { getter, setter, ty, explicit_interface, modifiers, .. } => {
                let mut checked_parameters = false;
                for (kind, accessor) in [("get", getter), ("set", setter)] {
                    let Some(accessor) = accessor else { continue };
                    let Some(body) = &accessor.body else { continue };
                    if body.first_yield().is_none() {
                        continue;
                    }
                    let owner = iterator_owner(binder, explicit_interface.as_ref());
                    let name = match member {
                        Member::Property { name, .. } => name.clone(),
                        Member::Indexer { parameters, .. } => {
                            if !checked_parameters {
                                binder.check_iterator_parameters(parameters, body);
                                checked_parameters = true;
                            }
                            let args = binder.quietly(|b| diagnostic_parameter_list(b, parameters));
                            alloc::format!("this[{args}]").into()
                        }
                        _ => unreachable!(),
                    };
                    let kind = if accessor.is_init { "init" } else { kind };
                    let signature = alloc::format!("{owner}.{name}.{kind}").into();
                    let result = if kind == "get" { binder.canonicalize(&bind_type(ty)) } else { void.clone() };
                    binder.check_iterator_signature(&result, signature, accessor.keyword_span, modifiers);
                }
                continue;
            }
            Member::Event { name, adder, remover, explicit_interface, modifiers, .. } => {
                for (kind, accessor) in [("add", adder), ("remove", remover)] {
                    let Some(accessor) = accessor else { continue };
                    if yields(&accessor.body) {
                        let owner = iterator_owner(binder, explicit_interface.as_ref());
                        let signature = alloc::format!("{owner}.{name}.{kind}").into();
                        binder.check_iterator_signature(&void, signature, accessor.keyword_span, modifiers);
                    }
                }
                continue;
            }
            _ => continue,
        };
        if let Member::Method { parameters, body: Some(body), .. }
            | Member::Constructor { parameters, body: Some(body), .. }
            | Member::Operator { parameters, body: Some(body), .. }
            | Member::ConversionOperator { parameters, body: Some(body), .. } = member
        {
            binder.check_iterator_parameters(parameters, body);
        }
        let signature = if let Member::Method { is_vararg: true, parameters, .. }
            | Member::Constructor { is_vararg: true, parameters, .. } = member
        {
            binder.report(Diagnostic {
                kind: DiagnosticKind::IteratorVariableArguments,
                span: site,
                phase: DiagnosticPhase::Body,
            });
            // The parser stores the marker separately from the fixed parameters.
            let mut display = signature.into_string();
            display.pop();
            if !parameters.is_empty() {
                display.push_str(", ");
            }
            display.push_str("__arglist)");
            display.into()
        } else {
            signature
        };
        binder.check_iterator_signature(&result, signature, site, modifiers);
    }
    binder.replace_current_type(outer);
}

/// Whether a return type is WRITTEN `Task<T>` -- `Task<int>`, or qualified as
/// `System.Threading.Tasks.Task<int>` -- whatever it resolves to.
fn written_as_task_of_t(ty: &lamella_syntax::ast::TypeRef) -> bool {
    let lamella_syntax::ast::TypeRefKind::Generic { parts } = &ty.kind else {
        return false;
    };
    let Some((last, qualifiers)) = parts.split_last() else {
        return false;
    };
    &*last.name == "Task"
        && last.arguments.len() == 1
        && qualifiers.iter().all(|part| part.arguments.is_empty())
}

/// Check async entry points in the selected type. A method that returns Task
/// can qualify even without an async modifier (ECMA-334 7th ed 7.1, Application startup).
/// Without a selection, keep the ordinary checks for async methods and the
/// implicit entry point for top-level statements.
fn validate_async_entry_points(binder: &mut Binder, declaration: &TypeDecl, enclosing: &TypeSymbol) {
    let selected = binder.model().entry_request().is_some();
    if selected {
        if !binder.model().entry_type_matches(enclosing) {
            return;
        }
    } else if !binder.language_version().supports(Feature::AsyncFunction)
        || binder.has_top_level_statements()
    {
        return;
    }
    for member in &declaration.members {
        let Member::Method {
            modifiers,
            return_type,
            name,
            name_span,
            type_parameters,
            is_vararg,
            parameters,
            span,
            ..
        } = member
        else {
            continue;
        };
        if &**name != "Main"
            || !modifiers.iter().any(|m| matches!(m, Modifier::Static))
            || (!selected && !modifiers.contains(&Modifier::Async))
            || (selected && (!type_parameters.is_empty() || *is_vararg))
        {
            continue;
        }
        let entry_shaped = if selected {
            let parameter = parameters.first().map(|p| binder.canonicalize(&parameter_symbol(p)));
            parameters.len() <= 1 && crate::symbols::entry_point_parameters(parameter.as_slice())
        } else {
            parameters.is_empty()
                || (parameters.len() == 1
                    && matches!(&bind_type(&parameters[0].ty),
                        TypeSymbol::Array { element, rank: 1 }
                            if matches!(&**element, TypeSymbol::Special(SpecialType::String))))
        };
        if !entry_shaped {
            continue;
        }
        let return_symbol = binder.canonicalize(&bind_type(return_type));
        if return_symbol.is_void() || matches!(return_symbol, TypeSymbol::Special(SpecialType::Int32))
        {
            if modifiers.contains(&Modifier::Async) {
                let at = if selected { *name_span } else { *span };
                binder.report(Diagnostic::new(DiagnosticKind::AsyncVoidEntryPoint, at));
            }
        } else if entry_point_task(&return_symbol) {
            // A synchronous Main has priority over a task-returning method
            // (ECMA-334 7th ed 7.1, Application startup).
            if selected && binder.model().get_by_symbol(enclosing)
                .is_some_and(|ty| ty.methods.iter().any(crate::symbols::is_entry_point_method))
            {
                continue;
            }
            binder.gate_feature(Feature::AsyncMain, if selected { return_type.span } else { *span });
        }
    }
}

fn validate_async_modifiers(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.modifiers.iter().any(|m| matches!(m, Modifier::Async)) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: "async".into(),
            },
            declaration.span,
        ));
    }
    for member in &declaration.members {
        let (modifiers, span) = match member {
            Member::Method { .. } => continue,
            Member::Field { modifiers, span, .. }
            | Member::Property { modifiers, span, .. }
            | Member::Indexer { modifiers, span, .. }
            | Member::EventField { modifiers, span, .. }
            | Member::Event { modifiers, span, .. }
            | Member::Constructor { modifiers, span, .. } => (modifiers, span),
            Member::NestedType(_) => continue,
            _ => continue,
        };
        if modifiers.iter().any(|m| matches!(m, Modifier::Async)) {
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem {
                    modifier: "async".into(),
                },
                *span,
            ));
        }
    }
}

/// Checks a class's single destructor, its name and its modifiers
/// (ECMA-334 2nd ed 17.12, Destructors).
fn validate_destructors(binder: &mut Binder, declaration: &TypeDecl) {
    let mut has_finalizer = false;
    for member in &declaration.members {
        let Member::Destructor {
            modifiers,
            name,
            name_span,
            span,
            ..
        } = member
        else {
            continue;
        };
        if has_finalizer {
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateMethod {
                    type_name: binder.short_type_display(&binder.current_type_as_value()),
                    member: alloc::format!("~{}", declaration.name).into(),
                },
                *name_span,
            ));
        }
        has_finalizer = true;
        if declaration.kind != TypeKind::Class {
            binder.report(Diagnostic::new(DiagnosticKind::DestructorNotInClass, *span));
        } else if **name != *declaration.name {
            binder.report(Diagnostic::new(DiagnosticKind::DestructorNameMismatch, *span));
        }
        for modifier in modifiers {
            let name = match modifier {
                Modifier::Extern | Modifier::Unsafe => continue,
                Modifier::Public => "public",
                Modifier::Private => "private",
                Modifier::Protected => "protected",
                Modifier::Internal => "internal",
                Modifier::Static => "static",
                Modifier::Virtual => "virtual",
                Modifier::Override => "override",
                Modifier::Abstract => "abstract",
                Modifier::Sealed => "sealed",
                Modifier::New => "new",
                Modifier::Readonly => "readonly",
                Modifier::Volatile => "volatile",
                Modifier::Const => "const",
                Modifier::Required => "required",
                Modifier::Partial => "partial",
                Modifier::Async => "async",
                Modifier::Ref => "ref",
            };
            binder.report(Diagnostic::new(
                DiagnosticKind::ModifierNotValidForItem {
                    modifier: name.into(),
                },
                *span,
            ));
        }
    }
}

/// CS0100: reports each parameter name a parameter list declares more than once. A member's
/// parameters share one declaration space (10.3), so the repeat names nothing new -- and the body
/// could not tell the two apart. Every member kind that takes parameters is covered; the report
/// lands on the SECOND declaration, as csc's does.
/// The `extern` modifier's two diagnostics, over every member kind that can carry it.
///
///
///
/// **`CS0179` IS THE OTHER DIRECTION AND IS AN ERROR**: `extern` says the implementation comes
/// from elsewhere, so a body is a second answer to the question the modifier already answered.
fn check_extern_members(binder: &mut Binder, declaration: &TypeDecl) {
    fn is_extern(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|m| matches!(m, Modifier::Extern))
    }
    for member in &declaration.members {
        match member {
            Member::Constructor { modifiers, body, attributes, span, .. }
            | Member::Operator { modifiers, body, attributes, span, .. }
            | Member::ConversionOperator { modifiers, body, attributes, span, .. }
            | Member::Destructor { modifiers, body, attributes, span, .. }
                if is_extern(modifiers) =>
            {
                let rendered = match member {
                    Member::Constructor { name, parameters, .. } =>
                        method_signature(&declaration.name, name, parameters),
                    Member::Operator { operator, parameters, .. } =>
                        method_signature(&declaration.name, operator.method_name(parameters.len()), parameters),
                    Member::ConversionOperator { direction, parameters, .. } =>
                        method_signature(&declaration.name, direction.method_name(), parameters),
                    _ => alloc::format!("{}.~{}()", declaration.name, declaration.name).into(),
                };
                let kind = if body.is_some() {
                    Some(DiagnosticKind::ExternMemberHasBody { member: rendered })
                } else if matches!(member, Member::Constructor { .. }) {
                    Some(DiagnosticKind::ExternConstructor { member: rendered })
                } else if attributes.is_empty() {
                    Some(DiagnosticKind::ExternMemberHasNoAttributes { member: rendered })
                } else {
                    None
                };
                if let Some(kind) = kind {
                    binder.report(Diagnostic::new(kind, *span));
                }
            }
            Member::Method {
                modifiers,
                name,
                name_span,
                parameters,
                body,
                attributes,
                ..
            } if is_extern(modifiers) => {
                let rendered = method_signature(&declaration.name, name, parameters);
                if body.is_some() {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ExternMemberHasBody {
                            member: rendered.clone(),
                        },
                        *name_span,
                    ));
                } else if attributes.is_empty() {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ExternMemberHasNoAttributes { member: rendered },
                        *name_span,
                    ));
                }
            }
            Member::Property {
                modifiers,
                name,
                getter,
                setter,
                attributes,
                span,
                ..
            } if is_extern(modifiers) => {
                for (accessor, suffix) in [(getter, "get"), (setter, "set")] {
                    let Some(accessor) = accessor else { continue };
                    let rendered: Box<str> =
                        alloc::format!("{}.{}.{}", declaration.name, name, suffix).into();
                    if accessor.body.is_some() {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ExternMemberHasBody { member: rendered },
                            accessor.span,
                        ));
                    } else if attributes.is_empty() {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ExternMemberHasNoAttributes { member: rendered },
                            accessor.span,
                        ));
                    }
                }
            }
            Member::Event { modifiers, name, explicit_interface, adder, remover, .. }
                if is_extern(modifiers) =>
            {
                let event_name = crate::declaration::declared_member_name(name, explicit_interface.as_ref());
                for (accessor, suffix) in [(adder, "add"), (remover, "remove")] {
                    if let Some(accessor) = accessor && accessor.body.is_some() {
                        let member = alloc::format!("{}.{event_name}.{suffix}", declaration.name).into();
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ExternMemberHasBody { member },
                            accessor.keyword_span,
                        ));
                    }
                }
            }
            Member::Indexer {
                modifiers,
                getter,
                setter,
                attributes,
                span,
                ..
            } if is_extern(modifiers) => {
                for (accessor, suffix) in [(getter, "get"), (setter, "set")] {
                    let Some(accessor) = accessor else { continue };
                    let rendered: Box<str> =
                        alloc::format!("{}.this[].{}", declaration.name, suffix).into();
                    if accessor.body.is_some() {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ExternMemberHasBody { member: rendered },
                            accessor.span,
                        ));
                    } else if attributes.is_empty() {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ExternMemberHasNoAttributes { member: rendered },
                            accessor.span,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

/// A method's type parameters are declared in its local variable declaration space beside its
/// parameters (ECMA-334 4th ed 10.3, Declarations), so a parameter named after one is `CS0412`,
/// reported at the parameter's name, whether or not the method has a body.
/// [`check_delegate_parameter_names`] checks the separate rule for delegates.
fn check_parameters_against_type_parameters(
    binder: &mut Binder,
    type_parameters: &[TypeParameter],
    parameters: &[Parameter],
) {
    for parameter in parameters {
        if type_parameters.iter().any(|type_parameter| type_parameter.name == parameter.name) {
            binder.report(Diagnostic::new(
                DiagnosticKind::LocalConflictsWithMethodTypeParameter {
                    name: parameter.name.clone(),
                },
                parameter.name_span,
            ));
        }
    }
}

fn validate_parameter_names(binder: &mut Binder, parameters: &[Parameter]) {
    let mut seen: alloc::collections::BTreeSet<&str> = alloc::collections::BTreeSet::new();
    for parameter in parameters {
        if bind_type(&parameter.ty).is_void() {
            binder.report(Diagnostic::new(
                DiagnosticKind::VoidParameter,
                parameter.ty.span,
            ));
        }
        if !seen.insert(&parameter.name) {
            binder.report(Diagnostic::new(
                DiagnosticKind::DuplicateParameterName {
                    name: parameter.name.clone(),
                },
                parameter.span,
            ));
        }
    }
}

/// The setter adds `value` to the indexer's parameter list. All parameter
/// names must be distinct (ECMA-334 2nd ed 17.8, Indexers, and 17.5.1,
/// Method parameters).
fn check_indexer_value_parameter(binder: &mut Binder, member: &Member) {
    let Member::Indexer { parameters, setter: Some(_), .. } = member else { return };
    for parameter in parameters {
        if &*parameter.name == "value" {
            binder.report(Diagnostic::new(
                DiagnosticKind::IndexerValueParameter,
                parameter.name_span,
            ));
        }
    }
}

fn check_static_field_types(binder: &mut Binder, ty: &TypeSymbol, declarators: &[VariableDeclarator]) {
    if binder.is_static_class(ty) {
        for declarator in declarators {
            binder.report(Diagnostic::new(
                DiagnosticKind::StaticPatternType(binder.short_type_display(ty)),
                declarator.name_span,
            ));
        }
    }
}

fn check_declaration_types(binder: &mut Binder, member: &Member, ty: &TypeSymbol) {
    if let Member::Field { declarators, buffer, .. } = member {
        // CS1663 already names every buffer element type outside the list of primitive types
        // (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
        if buffer.is_none() {
            check_static_field_types(binder, ty, declarators);
        }
        return;
    }
    let span = match member {
        Member::Property { ty: written, getter: None, setter: Some(_), .. }
        | Member::Indexer { ty: written, getter: None, setter: Some(_), .. } => {
            return binder.check_static_parameter_type(ty, written.span);
        }
        Member::Method { name_span, .. } => *name_span,
        Member::Property { ty, .. } | Member::Indexer { ty, .. }
        | Member::Operator { return_type: ty, .. }
        | Member::ConversionOperator { target: ty, .. } => ty.span,
        _ => return,
    };
    if let Some(name) = binder.invalid_static_signature_type(ty) {
        binder.report(Diagnostic::new(DiagnosticKind::StaticReturnType(name), span));
    }
}

fn has_obsolete_attribute(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    sections: &[AttributeSection],
    target: AttributeTarget,
) -> bool {
    binder.language_version() >= LanguageVersion::CSharp8 && !binder.in_obsolete_type
        && sections.iter()
            .filter(|section| AttributeTarget::for_section(section, &[target]).is_some())
            .flat_map(|section| &section.attributes)
            .any(|attribute| binder.bind_attribute(Some(enclosing), attribute)
                .is_some_and(|bound| bound.class == named_symbol("System", "ObsoleteAttribute")))
}

// Signature checks, initializers and bodies run in separate passes. Keep
// the range of each obsolete member available to every pass.
fn obsolete_member_regions(binder: &mut Binder, enclosing: &TypeSymbol, member: &Member) {
    use AttributeTarget::*;
    let (attributes, span, target) = match member {
        Member::Field { attributes, span, .. } => (attributes, span, Field),
        Member::Constructor { attributes, span, .. } => (attributes, span, Constructor),
        Member::Method { attributes, span, .. }
        | Member::Operator { attributes, span, .. }
        | Member::ConversionOperator { attributes, span, .. }
        | Member::Destructor { attributes, span, .. } => (attributes, span, Method),
        Member::EventField { attributes, span, .. }
        | Member::Event { attributes, span, .. } => (attributes, span, Event),
        Member::Property { attributes, span, getter, setter, .. }
        | Member::Indexer { attributes, span, getter, setter, .. } => {
            for accessor in [getter, setter].into_iter().flatten() {
                if has_obsolete_attribute(binder, enclosing, &accessor.attributes, Method) {
                    binder.obsolete_regions.push(accessor.span);
                }
            }
            (attributes, span, Property)
        }
        Member::NestedType(_) | Member::Error => return,
    };
    if has_obsolete_attribute(binder, enclosing, attributes, target) {
        binder.obsolete_regions.push(*span);
    }
}

fn bind_type_bodies(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let enclosing = declared_symbol(namespace, declaration);
    let type_parameters = binder.enter_declared_type_parameters(
        &enclosing,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    let outer = binder.replace_current_type(Some(enclosing.clone()));
    binder.check_member_hiding(namespace, &enclosing, declaration);
    validate_inheritance_modifier_pairs(binder, declaration);
    validate_constructor_initializers(binder, declaration);
    let getter_targets: &[_] = &[AttributeTarget::Method, AttributeTarget::ReturnValue];
    let value_targets: &[_] = &[AttributeTarget::Method, AttributeTarget::Parameter, AttributeTarget::ReturnValue];
    for member in &declaration.members {
        obsolete_member_regions(binder, &enclosing, member);
        let accessors = match member {
            Member::Property { getter, setter, .. } | Member::Indexer { getter, setter, .. } => {
                [(getter, getter_targets), (setter, value_targets)]
            }
            Member::Event { adder, remover, .. } => [(adder, value_targets), (remover, value_targets)],
            _ => continue,
        };
        for (accessor, targets) in accessors {
            let Some(accessor) = accessor else { continue };
            validate_declaration_attributes(binder, &accessor.attributes, targets);
        }
    }
    binder.replace_current_type(outer);
    bind_type_bodies_inner(binder, namespace, declaration);
    binder.exit_type_parameters(type_parameters);
}

/// A pointer cannot be a receiver (C# 3.0 spec, 10.6.9, Extension methods).
/// Both by-reference modes accept value types. Only `ref` also accepts a
/// type parameter with a value type constraint (ECMA-334 7th ed 15.6.10,
/// Extension methods).
fn check_extension_receiver(
    binder: &Binder,
    parameter: &Parameter,
    name: &str,
    at: Span,
) -> Option<Diagnostic> {
    parameter.receiver.as_ref()?;
    // ECMA-334 5th ed 9.7, The dynamic type, excludes dynamic as the
    // receiver type of an extension method.
    if binder.language_version() >= LanguageVersion::CSharp5 && binder.is_dynamic_receiver(parameter) {
        return Some(Diagnostic::new(
            DiagnosticKind::InvalidExtensionReceiver("dynamic".into()),
            parameter.ty.span,
        ));
    }
    let ty = binder.canonicalize(&bind_type(&parameter.ty));
    if matches!(ty, TypeSymbol::Pointer(_)) {
        return Some(Diagnostic::new(
            DiagnosticKind::InvalidExtensionReceiver(binder.short_type_display(&ty)),
            parameter.ty.span,
        ));
    }
    let is_input = parameter.modifier == Some(ParameterModifier::In);
    if !(is_input || parameter.modifier == Some(ParameterModifier::Ref)) || binder.is_value_type(&ty) {
        return None;
    }
    let kind = if is_input {
        DiagnosticKind::InvalidInputReceiver(name.into())
    } else if binder.constraints_of_type_parameter(&ty).is_some_and(|c| c.value_type) {
        return None;
    } else {
        DiagnosticKind::InvalidRefReceiver(name.into())
    };
    Some(Diagnostic::new(kind, at))
}

/// The Type column identifies a specific constructor (ECMA-335 1st ed
/// II.21.10, CustomAttribute : 0x0C). The marker uses one with no parameters.
/// An optional parameter is still part of the signature even when a call
/// omits its argument (C# 4.0 spec, 10.6.1, Method parameters).
fn check_extension_attribute_type(binder: &mut Binder, at: Span) {
    let class = named_symbol("System.Runtime.CompilerServices", "ExtensionAttribute");
    if binder.type_is_accessible_here(&class)
        && binder.model().get_by_symbol(&class).is_some_and(|info| {
            info.constructors.iter().any(|ctor| {
                ctor.parameters.is_empty()
                    && !ctor.is_vararg
                    && binder.constructor_is_accessible(&class, ctor.accessibility)
            })
        })
    {
        return;
    }
    binder.report(Diagnostic::new(DiagnosticKind::MissingExtensionAttribute, at));
}

/// An extension method must be static and must belong to a non-generic,
/// non-nested static class (C# 3.0 spec, 10.6.1, Method parameters, and
/// 10.6.9, Extension methods).
fn check_extension_declarations(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    enclosing: &TypeSymbol,
) {
    let mut methods = declaration
        .members
        .iter()
        .filter_map(|member| {
            let Member::Method {
                parameters, modifiers, name, name_span, type_parameters, constraints, ..
            } = member else {
                return None;
            };
            let parameter = parameters.first()?;
            parameter.receiver?;
            Some((modifiers, name, *name_span, parameter, type_parameters, constraints))
        })
        .peekable();
    if methods.peek().is_none() {
        return;
    }
    let nested = binder.model().get_by_symbol(enclosing).is_some_and(|info| info.enclosing.is_some());
    let written_static = declaration.modifiers.contains(&Modifier::Static);
    let static_part = declaration.modifiers.contains(&Modifier::Partial)
        && binder.static_partial_classes.contains(&(namespace.to_string(), declared_type_name(declaration)));
    let static_class = declaration.kind == TypeKind::Class && (written_static || static_part);
    let mut reported_container = false;
    for (modifiers, name, at, parameter, type_parameters, constraints) in methods {
        let instance = !modifiers.contains(&Modifier::Static);
        let entered = binder.enter_type_parameters(type_parameters, constraints);
        let error = check_extension_receiver(binder, parameter, name, at);
        binder.exit_type_parameters(entered);
        if let Some(error) = error {
            binder.report(error);
        } else if nested {
            binder.report(Diagnostic::new(
                DiagnosticKind::NestedExtensionMethod(declaration.name.clone()),
                at,
            ));
        } else if !static_class || !declaration.type_parameters.is_empty() {
            if !reported_container {
                binder.report(Diagnostic::new(
                    DiagnosticKind::InvalidExtensionContainer,
                    declaration.name_span,
                ));
                reported_container = true;
            }
        } else if instance {
            binder.report(Diagnostic::new(DiagnosticKind::ExtensionMethodMustBeStatic, at));
        } else if let Some(receiver) = parameter.receiver {
            check_extension_attribute_type(binder, receiver.this_span);
        }
    }
}

fn bind_type_bodies_inner(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let enclosing = declared_symbol(namespace, declaration);
    gate_private_protected_members(binder, declaration);
    for member in &declaration.members {
        let parameters = match member {
            Member::Method { parameters, .. }
            | Member::Constructor { parameters, .. }
            | Member::Indexer { parameters, .. }
            | Member::Operator { parameters, .. } => parameters,
            _ => continue,
        };
        validate_parameter_names(binder, parameters);
        if let Member::Method { type_parameters, .. } = member {
            check_parameters_against_type_parameters(binder, type_parameters, parameters);
        }
    }
    let quoted = quote_candidate(
        &declaration.name,
        declaration.type_parameters.len(),
        &declaration
            .type_parameters
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect::<Vec<_>>(),
    );
    binder.in_type_header(&enclosing, |binder| {
        validate_constraint_clauses(
            binder,
            &quoted,
            &enclosing,
            ACCESS_FULL,
            &declaration.type_parameters,
            &declaration.constraints,
        );
    });
    for member in &declaration.members {
        if let Member::Method {
            name,
            type_parameters,
            constraints,
            modifiers,
            ..
        } = member
        {
            if constraints.is_empty() {
                continue;
            }
            let quoted = alloc::format!(
                "{}.{}",
                declaration.name,
                quote_candidate(
                    name,
                    type_parameters.len(),
                    &type_parameters
                        .iter()
                        .map(|parameter| parameter.name.clone())
                        .collect::<Vec<_>>(),
                )
            );
            let outer = binder.replace_current_type(Some(enclosing.clone()));
            let entered = binder.enter_type_parameters(type_parameters, constraints);
            let access = constraint_method_mask(declaration.kind, modifiers);
            validate_constraint_clauses(binder, &quoted, &enclosing, access, type_parameters, constraints);
            binder.exit_type_parameters(entered);
            binder.replace_current_type(outer);
        }
    }
    validate_buffer_declarations(binder, &enclosing, declaration);
    check_readonly_declarations(binder, &enclosing, declaration);
    validate_volatile_fields(binder, namespace, declaration);
    validate_by_ref_like_fields(binder, namespace, declaration);
    gate_ref_struct_interfaces(binder, namespace, declaration);
    validate_required_members(binder, namespace, declaration);
    validate_operator_modifiers(binder, declaration);
    let outer = binder.replace_current_type(Some(enclosing.clone()));
    validate_operator_arity(binder, declaration);
    binder.replace_current_type(outer);
    validate_conversion_operators(binder, declaration);
    validate_unsafe_permitted(binder, declaration);
    binder.with_type_header_access(&enclosing, |binder| {
        let target = match declaration.kind {
            TypeKind::Class => AttributeTarget::Class,
            TypeKind::Struct => AttributeTarget::Struct,
            TypeKind::Interface => AttributeTarget::Interface,
        };
        let partial_type = (declaration.modifiers.contains(&Modifier::Partial)
            && binder.language_version().supports(Feature::PartialTypes))
            .then_some(&enclosing);
        validate_attributes_with_partial_type(binder, &declaration.attributes, &[target], 1, partial_type);
        validate_type_parameter_attributes(binder, &declaration.type_parameters, partial_type);
    });
    let outer = binder.replace_current_type(Some(enclosing.clone()));
    for member in &declaration.members {
        validate_member_attributes(binder, member, declaration.kind == TypeKind::Interface);
    }
    gate_attribute_features(binder, &enclosing, declaration);
    check_extension_declarations(binder, namespace, declaration, &enclosing);
    validate_destructors(binder, declaration);
    binder.replace_current_type(outer);
    validate_indexer_name_attribute(binder, declaration);
    validate_operator_pairs(binder, declaration);
    validate_conditional_methods(binder, declaration);
    validate_top_level_type_modifiers(binder, namespace, declaration);
    validate_static_member_modifiers(binder, declaration);
    validate_async_modifiers(binder, declaration);
    validate_async_method_signatures(binder, declaration);
    validate_iterator_signatures(binder, &enclosing, declaration);
    validate_async_entry_points(binder, declaration, &enclosing);
    gate_struct_field_initializers(binder, declaration);
    validate_constructors(binder, declaration);
    validate_interface_members(binder, declaration);
    validate_event_types(binder, namespace, declaration);
    let mut seen_names: alloc::collections::BTreeSet<&str> = alloc::collections::BTreeSet::new();
    let mut method_names: alloc::collections::BTreeSet<&str> = alloc::collections::BTreeSet::new();
    let mut duplicate_field_names: alloc::collections::BTreeSet<&str> =
        alloc::collections::BTreeSet::new();
    let parameter_names = member_parameter_names(binder, &enclosing, declaration);
    for member in &declaration.members {
        if matches!(member, Member::Method { name, .. } | Member::Property { name, .. }
            if parameter_names.contains(name))
        {
            continue;
        }
        match member {
            Member::Field { declarators, .. } => {
                for declarator in declarators {
                    if !seen_names.insert(&declarator.name)
                        || method_names.contains(&*declarator.name)
                    {
                        duplicate_field_names.insert(&declarator.name);
                        binder.report(Diagnostic::new(
                            DiagnosticKind::DuplicateMember {
                                type_name: declaration.name.clone(),
                                member: declarator.name.clone(),
                            },
                            declarator.span,
                        ));
                    }
                }
            }
            Member::Property {
                name,
                span,
                explicit_interface: None,
                ..
            } => {
                if !seen_names.insert(name) || method_names.contains(&**name) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::DuplicateMember {
                            type_name: declaration.name.clone(),
                            member: name.clone(),
                        },
                        *span,
                    ));
                }
            }
            Member::EventField { declarators, .. } => {
                for declarator in declarators {
                    if !seen_names.insert(&declarator.name)
                        || method_names.contains(&*declarator.name)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::DuplicateMember {
                                type_name: declaration.name.clone(),
                                member: declarator.name.clone(),
                            },
                            declarator.span,
                        ));
                    }
                }
            }
            Member::Method {
                name,
                span,
                explicit_interface: None,
                ..
            } => {
                if seen_names.contains(&**name) {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::DuplicateMember {
                            type_name: declaration.name.clone(),
                            member: name.clone(),
                        },
                        *span,
                    ));
                }
                method_names.insert(name);
            }
            _ => {}
        }
    }
    binder.enter_type(declared_symbol(namespace, declaration));
    let mut seen_methods: Vec<(DeclaredSignature, Vec<crate::symbols::ParameterMode>)> = Vec::new();
    for member in &declaration.members {
        let named = match member {
            Member::Method {
                name,
                type_parameters,
                constraints,
                parameters,
                explicit_interface: None,
                span,
                ..
            } => Some((name.clone(), &type_parameters[..], &constraints[..], parameters, span)),
            Member::Indexer {
                parameters,
                explicit_interface: None,
                span,
                ..
            } => Some((Box::from("this"), &[][..], &[][..], parameters, span)),
            _ => None,
        };
        if let Some((name, type_parameters, constraints, parameters, span)) = named {
            let key = DeclaredSignature::bind(binder, &name, type_parameters, constraints, parameters);
            let modes = parameter_modes(parameters);
            if let Some((_, previous)) = seen_methods.iter().find(|(seen, _)| *seen == key) {
                binder.report(at_duplicate_method_name(member, Diagnostic::new(
                    duplicate_or_modifier_clash(
                        &declaration.name,
                        &name,
                        "method",
                        &modes,
                        previous,
                    ),
                    input_collision_span(member, &modes, previous, *span),
                )));
            } else {
                seen_methods.push((key, modes));
            }
        }
    }
    #[allow(clippy::type_complexity)]
    let mut seen_constructors: alloc::vec::Vec<(
        alloc::vec::Vec<TypeSymbol>,
        alloc::vec::Vec<crate::symbols::ParameterMode>,
    )> = alloc::vec::Vec::new();
    for member in &declaration.members {
        if let Member::Constructor {
            modifiers,
            parameters,
            span,
            ..
        } = member
        {
            if modifiers.iter().any(|m| matches!(m, Modifier::Static)) {
                continue;
            }
            let key: alloc::vec::Vec<TypeSymbol> =
                parameters.iter().map(|parameter| binder.canonicalize(&parameter_symbol(parameter))).collect();
            let modes = parameter_modes(parameters);
            if let Some((_, previous)) = seen_constructors.iter().find(|(seen, _)| *seen == key) {
                binder.report(Diagnostic::new(
                    duplicate_or_modifier_clash(
                        &declaration.name,
                        &declaration.name,
                        "constructor",
                        &modes,
                        previous,
                    ),
                    input_collision_span(member, &modes, previous, *span),
                ));
            } else {
                seen_constructors.push((key, modes));
            }
        }
    }
    check_abstract_accessors_in_class(binder, &enclosing, declaration);
    check_protected_struct_declarations(binder, declaration);
    validate_record_members(binder, namespace, declaration);
    binder.exit_type();
    let abstract_member = |modifiers: &[Modifier]| {
        modifiers
            .iter()
            .any(|modifier| matches!(modifier, Modifier::Abstract))
    };
    for member in &declaration.members {
        match member {
            Member::Method {
                modifiers,
                name,
                parameters,
                body: Some(_),
                span,
                ..
            } if abstract_member(modifiers) => {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AbstractMethodWithBody {
                        member: method_signature(&declaration.name, name, parameters),
                    },
                    *span,
                ));
            }
            Member::Property {
                modifiers,
                name,
                getter,
                setter,
                ..
            } if abstract_member(modifiers) => {
                report_abstract_accessor_bodies(
                    binder,
                    &alloc::format!("{}.{}", declaration.name, name),
                    getter.as_ref(),
                    setter.as_ref(),
                );
            }
            Member::Indexer {
                modifiers,
                parameters,
                getter,
                setter,
                ..
            } if abstract_member(modifiers) => {
                report_abstract_accessor_bodies(
                    binder,
                    &alloc::format!(
                        "{}.this[{}]",
                        declaration.name,
                        parameter_type_list(parameters)
                    ),
                    getter.as_ref(),
                    setter.as_ref(),
                );
            }
            Member::Event {
                modifiers,
                name,
                span,
                ..
            } if abstract_member(modifiers) => {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AbstractEventWithAccessors {
                        member: alloc::format!("{}.{}", declaration.name, name).into(),
                    },
                    *span,
                ));
            }
            _ => {}
        }
    }
    check_extern_members(binder, declaration);
    if declaration.kind != TypeKind::Interface {
        for member in &declaration.members {
            if let Member::Method {
                modifiers,
                name,
                parameters,
                body: None,
                span,
                ..
            } = member
            {
                let bodyless_allowed = modifiers
                    .iter()
                    .any(|modifier| matches!(modifier, Modifier::Abstract | Modifier::Extern));
                if !bodyless_allowed {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::MethodMustHaveBody {
                            method: method_signature(&declaration.name, name, parameters),
                        },
                        *span,
                    ));
                }
            }
        }
    }
    for member in &declaration.members {
        let Member::Property {
            modifiers,
            getter,
            setter,
            initializer: Some(_),
            span,
            ..
        } = member
        else {
            continue;
        };
        let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static));
        if declaration.kind == TypeKind::Interface {
            if !is_static {
                binder.report(Diagnostic::new(
                    DiagnosticKind::InstancePropertyInitializerInInterface,
                    *span,
                ));
            }
        } else if !is_auto_property(
            modifiers,
            getter.as_ref(),
            setter.as_ref(),
            declaration.kind == TypeKind::Interface,
        ) {
            binder.report(Diagnostic::new(DiagnosticKind::InitializerOnNonAutoProperty, *span));
        }
    }
    if declaration.kind != TypeKind::Interface {
        for member in &declaration.members {
            let (modifiers, getter, setter, span, name) = match member {
                Member::Property {
                    modifiers,
                    getter,
                    setter,
                    span,
                    name,
                    ..
                } => (
                    modifiers,
                    getter,
                    setter,
                    span,
                    alloc::format!("{}.{name}", declaration.name),
                ),
                Member::Indexer {
                    modifiers,
                    getter,
                    setter,
                    span,
                    parameters,
                    ..
                } => (
                    modifiers,
                    getter,
                    setter,
                    span,
                    alloc::format!(
                        "{}.this[{}]",
                        declaration.name,
                        parameter_type_list(parameters)
                    ),
                ),
                _ => continue,
            };
            let bodyless_allowed = modifiers
                .iter()
                .any(|modifier| matches!(modifier, Modifier::Abstract | Modifier::Extern));
            if bodyless_allowed {
                continue;
            }
            let bodyless = |accessor: &Option<lamella_syntax::ast::Accessor>| {
                accessor
                    .as_ref()
                    .is_some_and(|accessor| accessor.body.is_none())
            };
            let (bodyless_get, bodyless_set) = (bodyless(getter), bodyless(setter));
            if !bodyless_get && !bodyless_set {
                continue;
            }
            let is_indexer = matches!(member, Member::Indexer { .. });
            let auto = !is_indexer
                && bodyless_get == getter.is_some()
                && bodyless_set == setter.is_some();
            if auto {
                let feature = if getter.is_some() && setter.is_some() {
                    Feature::AutoProperties
                } else if setter.is_none() {
                    Feature::ReadonlyAutoProperty
                } else {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::AutoPropertyMustHaveGetAccessor,
                        *span,
                    ));
                    Feature::AutoProperties
                };
                binder.gate_feature(feature, *span);
                continue;
            }
            for (is_bodyless, accessor) in [(bodyless_get, "get"), (bodyless_set, "set")] {
                if is_bodyless {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::MethodMustHaveBody {
                            method: alloc::format!("{name}.{accessor}").into(),
                        },
                        *span,
                    ));
                }
            }
        }
    }
    {
        for member in &declaration.members {
            let (modifiers, getter, setter, explicit_interface, name) = match member {
                Member::Property {
                    modifiers,
                    getter,
                    setter,
                    explicit_interface,
                    name,
                    ..
                } => (
                    modifiers,
                    getter,
                    setter,
                    explicit_interface.as_ref(),
                    alloc::format!("{}.{name}", declaration.name),
                ),
                Member::Indexer {
                    modifiers,
                    getter,
                    setter,
                    parameters,
                    explicit_interface,
                    ..
                } => (
                    modifiers,
                    getter,
                    setter,
                    explicit_interface.as_ref(),
                    alloc::format!(
                        "{}.this[{}]",
                        declaration.name,
                        parameter_type_list(parameters)
                    ),
                ),
                _ => continue,
            };
            let modified = [(getter, "get"), (setter, "set")]
                .into_iter()
                .filter_map(|(accessor, which)| {
                    accessor
                        .as_ref()
                        .filter(|accessor| !accessor.modifiers.is_empty())
                        .map(|accessor| (accessor, which))
                })
                .collect::<Vec<_>>();
            let Some((accessor, which)) = modified.first().copied() else {
                continue;
            };
            binder.gate_feature(Feature::AccessorAccessibility, accessor.span);
            if explicit_interface.is_some() {
                binder.report(Diagnostic::new(
                    DiagnosticKind::ModifierNotValidForItem {
                        modifier: accessibility_of(&accessor.modifiers).keyword().into(),
                    },
                    accessor.span,
                ));
                continue;
            }
            let restriction_error = |which: &str, span| {
                Diagnostic::new(
                    DiagnosticKind::AccessorAccessibilityNotMoreRestrictive {
                        accessor: alloc::format!("{name}.{which}").into(),
                        property: name.clone().into(),
                    },
                    span,
                )
            };
            // Check each written pair before accessibility_of can read
            // `private internal` as `internal`. A conflicting pair cannot
            // narrow the accessibility of a property or indexer (ECMA-334
            // 4th ed 17.6.2, Accessors, and 17.8, Indexers).
            let mut conflict = false;
            if binder.language_version().supports(Feature::AccessorAccessibility) {
                for &(candidate, kind) in &modified {
                    if conflicting_access_modifiers(&candidate.modifiers) {
                        let span = candidate.keyword_span;
                        let keyword = if candidate.is_init { "init" } else { kind };
                        binder.report(Diagnostic::new(DiagnosticKind::ConflictingAccessModifiers, span));
                        binder.report(restriction_error(keyword, span));
                        conflict = true;
                    }
                }
            }
            if modified.len() > 1 {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AccessorAccessibilityOnBothAccessors {
                        property: name.clone().into(),
                    },
                    accessor.span,
                ));
                continue;
            }
            if getter.is_none() || setter.is_none() {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AccessorAccessibilityNeedsBothAccessors {
                        property: name.clone().into(),
                    },
                    accessor.span,
                ));
                continue;
            }
            if conflict {
                continue;
            }
            let declared = accessibility_of(&accessor.modifiers);
            if declared == Accessibility::Private
                && (modifiers.contains(&Modifier::Abstract)
                    || declaration.kind == TypeKind::Interface)
            {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AbstractPropertyHasPrivateAccessor {
                        accessor: alloc::format!("{name}.{which}").into(),
                    },
                    accessor.span,
                ));
                continue;
            }
            if !is_more_restrictive_than(declared, accessibility_of(modifiers)) {
                binder.report(restriction_error(which, accessor.span));
            }
        }
    }
    if !declaration.type_parameters.is_empty() {
        binder.gate_feature(Feature::Generics, declaration.span);
    }
    for member in &declaration.members {
        if let Member::Method {
            type_parameters,
            span,
            ..
        } = member
            && !type_parameters.is_empty()
        {
            binder.gate_feature(Feature::Generics, *span);
        }
    }
    if declaration.kind == TypeKind::Class
        && declaration
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, Modifier::Static))
    {
        binder.gate_feature(Feature::StaticClasses, declaration.span);
    }
    // A static class gets its modifier diagnostics from check_static_modifiers.
    if declaration.kind == TypeKind::Class
        && declaration.modifiers.iter().any(|m| matches!(m, Modifier::Abstract))
        && declaration.modifiers.iter().any(|m| matches!(m, Modifier::Sealed))
        && !binder.is_static_class(&enclosing)
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::AbstractTypeSealedOrStatic {
                type_name: declaration.name.clone(),
            },
            declaration.span,
        ));
    }
    if !declaration.bases.is_empty()
        && !binder.in_type_header(&enclosing, |b| check_base_class_kind(b, namespace, declaration))
        && declaration.kind == TypeKind::Class
    {
        // The checks ask about the types that the bases mean, each found once by the rules for names. Another type of the
        // same simple name, a private one inside a library too, says nothing about them.
        let bases = resolved_bases(binder, &enclosing, declaration);
        let mut classes = bases.iter().filter(|base| base.kind == crate::symbols::TypeKind::Class);
        let first = classes.next();
        if let (Some(first), Some(second)) = (first, classes.next()) {
            binder.report(Diagnostic::new(
                DiagnosticKind::MultipleClassBases {
                    type_name: declaration.name.clone(),
                    first: first.name.clone(),
                    second: second.name.clone(),
                },
                second.span,
            ));
        }
        // A class cannot derive from a sealed type (ECMA-334 2nd ed 17.1.2.1, Base classes). A struct, an enum and a
        // delegate are sealed as well, and one of them counts where no class is named.
        if let Some(base) = first.or_else(|| bases.iter().find(|base| base.is_sealed)).filter(|base| base.is_sealed) {
            binder.report(Diagnostic::new(
                DiagnosticKind::DeriveFromSealed { derived: declaration.name.clone(), base: base.name.clone() },
                base.span,
            ));
        }
    }
    // The base list of a struct and of an interface names interfaces alone (ECMA-334 2nd ed 18.1.2, Struct interfaces, and
    // 20.1.2, Base interfaces). A base that is not found has its own error.
    if matches!(declaration.kind, TypeKind::Struct | TypeKind::Interface) {
        for base in resolved_bases(binder, &enclosing, declaration) {
            if base.kind != crate::symbols::TypeKind::Interface {
                binder.report(Diagnostic::new(DiagnosticKind::BaseTypeNotInterface { base: base.name }, base.span));
            }
        }
    }
    if declaration.kind == TypeKind::Class && !declaration.modifiers.contains(&Modifier::Abstract) {
        for member in &declaration.members {
            if let Member::Method {
                modifiers,
                name,
                name_span,
                parameters,
                ..
            } = member
                && modifiers.contains(&Modifier::Abstract)
                && accessibility_of(modifiers) != Accessibility::Private
            {
                binder.report(Diagnostic::new(
                    DiagnosticKind::AbstractMemberInNonAbstractType {
                        member: method_signature(&declaration.name, name, parameters),
                        type_name: declaration.name.clone(),
                    },
                    *name_span,
                ));
            }
        }
    }
    if matches!(declaration.kind, TypeKind::Class | TypeKind::Struct) {
        let is_struct = declaration.kind == TypeKind::Struct;
        for member in &declaration.members {
            validate_member_access_modifiers(binder, member);
            match member {
                Member::Method {
                    modifiers,
                    name,
                    parameters,
                    span,
                    ..
                } => check_member_modifier_validity(
                    binder,
                    is_struct,
                    member,
                    modifiers,
                    &method_signature(&declaration.name, name, parameters),
                    *span,
                ),
                Member::Property {
                    modifiers,
                    name,
                    span,
                    ..
                } => check_member_modifier_validity(
                    binder,
                    is_struct,
                    member,
                    modifiers,
                    &alloc::format!("{}.{}", declaration.name, name),
                    *span,
                ),
                Member::Field { modifiers, .. }
                    if is_private_protected(modifiers)
                        && !binder.language_version().supports(Feature::PrivateProtected) => {}
                Member::Field {
                    modifiers,
                    declarators,
                    ..
                } => {
                    for declarator in declarators {
                        check_member_modifier_validity(
                            binder,
                            is_struct,
                            member,
                            modifiers,
                            &alloc::format!("{}.{}", declaration.name, declarator.name),
                            declarator.span,
                        );
                    }
                }
                Member::Indexer {
                    modifiers,
                    parameters,
                    span,
                    ..
                } => {
                    if modifiers.iter().any(|m| matches!(m, Modifier::Static)) {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ModifierNotValidForItem {
                                modifier: "static".into(),
                            },
                            explicit_member_name_span(member).unwrap_or(*span),
                        ));
                    } else {
                        check_member_modifier_validity(
                            binder,
                            is_struct,
                            member,
                            modifiers,
                            &alloc::format!(
                                "{}.this[{}]",
                                declaration.name,
                                parameter_type_list(parameters)
                            ),
                            *span,
                        );
                    }
                }
                Member::EventField {
                    modifiers,
                    declarators,
                    ..
                } => {
                    for declarator in declarators {
                        check_member_modifier_validity(
                            binder,
                            is_struct,
                            member,
                            modifiers,
                            &alloc::format!("{}.{}", declaration.name, declarator.name),
                            declarator.span,
                        );
                    }
                }
                Member::Event {
                    modifiers,
                    name,
                    explicit_interface: None,
                    span,
                    ..
                } => check_member_modifier_validity(
                    binder,
                    is_struct,
                    member,
                    modifiers,
                    &alloc::format!("{}.{}", declaration.name, name),
                    *span,
                ),
                _ => {}
            }
        }
    }
    if matches!(declaration.kind, TypeKind::Class | TypeKind::Struct) {
        for member in &declaration.members {
            match member {
                Member::Method { name, span, .. }
                | Member::Property { name, span, .. }
                | Member::Event { name, span, .. } => {
                    check_member_name_vs_type(binder, &declaration.name, name, *span);
                }
                Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                    for declarator in declarators {
                        check_member_name_vs_type(
                            binder,
                            &declaration.name,
                            &declarator.name,
                            declarator.span,
                        );
                    }
                }
                Member::NestedType(inner) => {
                    if let Some((name, span)) = nested_type_name_span(inner) {
                        check_member_name_vs_type(binder, &declaration.name, name, span);
                    }
                }
                _ => {}
            }
            if let Member::Constructor {
                modifiers,
                name,
                parameters,
                span,
                ..
            } = member
            {
                if modifiers.iter().any(|m| matches!(m, Modifier::Static))
                    && !parameters.is_empty()
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::StaticConstructorHasParameters {
                            constructor: method_signature(&declaration.name, name, parameters),
                        },
                        *span,
                    ));
                }
            }
            if let Member::Field {
                ty, declarators, ..
            } = member
            {
                if bind_type(ty).is_void() {
                    for declarator in declarators {
                        binder
                            .report(Diagnostic::new(DiagnosticKind::VoidField, declarator.span));
                    }
                }
            }
        }
    }
    for member in &declaration.members {
        let parameters = match member {
            Member::Method { parameters, .. }
            | Member::Constructor { parameters, .. }
            | Member::Indexer { parameters, .. }
            | Member::Operator { parameters, .. }
            | Member::ConversionOperator { parameters, .. } => parameters.as_slice(),
            _ => continue,
        };
        check_params_usage(binder, parameters);
        let outer = binder.replace_current_type(Some(enclosing.clone()));
        let method_type_parameters = match member {
            Member::Method {
                type_parameters,
                constraints,
                ..
            } => binder.enter_type_parameters(type_parameters, constraints),
            _ => Vec::new(),
        };
        check_optional_parameters(binder, &enclosing, parameters);
        let positional = matches!(member, Member::Constructor { name_span, .. }
            if declaration.record.as_ref().is_some_and(|record| record.keyword_span == *name_span));
        let targets: &[_] = if positional {
            &[AttributeTarget::Parameter, AttributeTarget::Property, AttributeTarget::Field]
        } else {
            &[AttributeTarget::Parameter]
        };
        for parameter in parameters {
            validate_declaration_attributes(binder, &parameter.attributes, targets);
        }
        binder.replace_current_type(outer);
        binder.exit_type_parameters(method_type_parameters);
    }
    binder.enter_type(enclosing.clone());
    let container_mask = {
        let model = binder.model();
        model
            .get_by_symbol(&enclosing)
            .map_or(ACCESS_FULL, |info| effective_info_mask(model, &info))
    };
    if declaration.kind == TypeKind::Class {
        if let Some(base) = binder
            .model()
            .get_by_symbol(&enclosing)
            .and_then(|info| info.base.clone())
        {
            if exposes_less_accessible(effective_type_mask(binder.model(), &base), container_mask) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::InconsistentAccessibility {
                        position: SignaturePosition::BaseClass,
                        type_name: base.to_string().into(),
                        member: declaration.name.clone(),
                    },
                    declaration.span,
                ));
            }
        }
    }
    if declaration.kind == TypeKind::Interface {
        let bases = binder
            .model()
            .get_by_symbol(&enclosing)
            .map(|info| info.bases.clone())
            .unwrap_or_default();
        for base in &bases {
            if exposes_less_accessible(effective_type_mask(binder.model(), base), container_mask) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::InconsistentAccessibility {
                        position: SignaturePosition::BaseInterface,
                        type_name: base.to_string().into(),
                        member: declaration.name.clone(),
                    },
                    declaration.span,
                ));
            }
        }
    }
    for member in &declaration.members {
        let member_modifiers = match member {
            Member::Method { modifiers, .. }
            | Member::Constructor { modifiers, .. }
            | Member::Field { modifiers, .. }
            | Member::Property { modifiers, .. }
            | Member::Event { modifiers, .. }
            | Member::EventField { modifiers, .. }
            | Member::Indexer { modifiers, .. }
            | Member::Operator { modifiers, .. }
            | Member::ConversionOperator { modifiers, .. } => modifiers.as_slice(),
            _ => continue,
        };
        let member_access = if declaration.kind == TypeKind::Interface {
            Accessibility::Public
        } else {
            accessibility_of(member_modifiers)
        };
        let member_mask =
            constraint_mask(member_access, is_private_protected(member_modifiers)) & container_mask;
        if member_mask == 0 {
            continue;
        }
        match member {
            Member::Method {
                return_type,
                name,
                parameters,
                span,
                ..
            } => {
                let signature = method_signature(&declaration.name, name, parameters);
                let return_ty = binder.canonicalize(&bind_type(return_type));
                if exposes_less_accessible(effective_type_mask(binder.model(), &return_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::ReturnType,
                            type_name: return_ty.to_string().into(),
                            member: signature.clone(),
                        },
                        *span,
                    ));
                }
                for parameter in parameters {
                    let param_ty = binder.canonicalize(&bind_type(&parameter.ty));
                    if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), member_mask)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::ParameterType,
                                type_name: param_ty.to_string().into(),
                                member: signature.clone(),
                            },
                            *span,
                        ));
                    }
                }
            }
            Member::Constructor {
                name,
                parameters,
                span,
                ..
            } => {
                let signature = method_signature(&declaration.name, name, parameters);
                for parameter in parameters {
                    let param_ty = binder.canonicalize(&bind_type(&parameter.ty));
                    if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), member_mask)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::ParameterType,
                                type_name: param_ty.to_string().into(),
                                member: signature.clone(),
                            },
                            *span,
                        ));
                    }
                }
            }
            Member::Field {
                ty, declarators, ..
            } => {
                let field_ty = binder.canonicalize(&bind_type(ty));
                if exposes_less_accessible(effective_type_mask(binder.model(), &field_ty), member_mask)
                {
                    for declarator in declarators {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::FieldType,
                                type_name: field_ty.to_string().into(),
                                member: alloc::format!("{}.{}", declaration.name, declarator.name)
                                    .into(),
                            },
                            declarator.span,
                        ));
                    }
                }
            }
            Member::Property {
                ty, name, span, ..
            } => {
                let property_ty = binder.canonicalize(&bind_type(ty));
                if exposes_less_accessible(effective_type_mask(binder.model(), &property_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::PropertyType,
                            type_name: property_ty.to_string().into(),
                            member: alloc::format!("{}.{}", declaration.name, name).into(),
                        },
                        *span,
                    ));
                }
            }
            Member::Event {
                ty, name, span, ..
            } => {
                let event_ty = binder.canonicalize(&bind_type(ty));
                if exposes_less_accessible(effective_type_mask(binder.model(), &event_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::EventType,
                            type_name: event_ty.to_string().into(),
                            member: alloc::format!("{}.{}", declaration.name, name).into(),
                        },
                        *span,
                    ));
                }
            }
            Member::EventField {
                ty, declarators, ..
            } => {
                let event_ty = binder.canonicalize(&bind_type(ty));
                if exposes_less_accessible(effective_type_mask(binder.model(), &event_ty), member_mask)
                {
                    for declarator in declarators {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::EventType,
                                type_name: event_ty.to_string().into(),
                                member: alloc::format!("{}.{}", declaration.name, declarator.name)
                                    .into(),
                            },
                            declarator.span,
                        ));
                    }
                }
            }
            Member::Indexer {
                ty, parameters, span, ..
            } => {
                let signature =
                    alloc::format!("{}.this[{}]", declaration.name, parameter_type_list(parameters));
                let element_ty = binder.canonicalize(&bind_type(ty));
                if exposes_less_accessible(effective_type_mask(binder.model(), &element_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::IndexerType,
                            type_name: element_ty.to_string().into(),
                            member: signature.clone().into(),
                        },
                        *span,
                    ));
                }
                for parameter in parameters {
                    let param_ty = binder.canonicalize(&bind_type(&parameter.ty));
                    if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), member_mask)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::IndexerParameterType,
                                type_name: param_ty.to_string().into(),
                                member: signature.clone().into(),
                            },
                            *span,
                        ));
                    }
                }
            }
            Member::Operator {
                return_type,
                operator,
                parameters,
                span,
                ..
            } => {
                let signature = alloc::format!(
                    "{}.operator {}({})",
                    declaration.name,
                    operator_source_symbol(*operator),
                    parameter_type_list(parameters)
                );
                let return_ty = binder.canonicalize(&bind_type(return_type));
                if exposes_less_accessible(effective_type_mask(binder.model(), &return_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::OperatorReturnType,
                            type_name: return_ty.to_string().into(),
                            member: signature.clone().into(),
                        },
                        *span,
                    ));
                }
                for parameter in parameters {
                    let param_ty = binder.canonicalize(&bind_type(&parameter.ty));
                    if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), member_mask)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::OperatorParameterType,
                                type_name: param_ty.to_string().into(),
                                member: signature.clone().into(),
                            },
                            *span,
                        ));
                    }
                }
            }
            Member::ConversionOperator {
                direction,
                target,
                parameters,
                span,
                ..
            } => {
                let target_ty = binder.canonicalize(&bind_type(target));
                let keyword = match direction {
                    ConversionDirection::Implicit => "implicit",
                    ConversionDirection::Explicit => "explicit",
                };
                let signature = alloc::format!(
                    "{}.{} operator {}({})",
                    declaration.name,
                    keyword,
                    target_ty,
                    parameter_type_list(parameters)
                );
                if exposes_less_accessible(effective_type_mask(binder.model(), &target_ty), member_mask)
                {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::InconsistentAccessibility {
                            position: SignaturePosition::OperatorReturnType,
                            type_name: target_ty.to_string().into(),
                            member: signature.clone().into(),
                        },
                        *span,
                    ));
                }
                for parameter in parameters {
                    let param_ty = binder.canonicalize(&bind_type(&parameter.ty));
                    if exposes_less_accessible(effective_type_mask(binder.model(), &param_ty), member_mask)
                    {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InconsistentAccessibility {
                                position: SignaturePosition::OperatorParameterType,
                                type_name: param_ty.to_string().into(),
                                member: signature.clone().into(),
                            },
                            *span,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    for member in &declaration.members {
        if let Member::Field {
            modifiers,
            declarators,
            ..
        } = member
        {
            if modifiers
                .iter()
                .any(|modifier| matches!(modifier, Modifier::Const))
            {
                if modifiers.contains(&Modifier::Static) && let Some(first) = declarators.first() {
                    binder.report(Diagnostic::new(
                        DiagnosticKind::ConstantCannotBeStatic { name: first.name.clone() },
                        first.span,
                    ));
                }
                for declarator in declarators {
                    if declarator.initializer.is_none() {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::ConstFieldRequiresValue,
                            declarator.span,
                        ));
                    }
                }
            }
        }
    }
    if declaration.kind == TypeKind::Interface {
        for member in &declaration.members {
            if let Member::Field {
                modifiers,
                declarators,
                ..
            } = member
            {
                if !modifiers
                    .iter()
                    .any(|modifier| matches!(modifier, Modifier::Const))
                {
                    for declarator in declarators {
                        binder.report(Diagnostic::new(
                            DiagnosticKind::InterfaceCannotContainInstanceField,
                            declarator.span,
                        ));
                    }
                }
            }
        }
    }
    binder.enter_type(enclosing.clone());
    binder.in_type_header(&enclosing, |binder| {
        check_special_class_base(binder, declaration);
        for base in &declaration.bases {
            if binder.is_top_level_annotation(base) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::InvalidBaseType,
                    Span::empty_at(base.span.start),
                ));
            }
            // csc checks a base class's and each interface's constraints once the type is
            // declared, and reports a failure at the type's name.
            binder.resolve_declared_type(base, &[declaration.name_span]);
        }
    });
    for member in &declaration.members {
        let explicit_interface = match member {
            Member::Method { explicit_interface: Some(qualifier), .. } => Some(binder.canonicalize(&bind_type(qualifier))),
            _ => None,
        };
        let signature_parameters = match member {
            Member::Method {
                type_parameters,
                constraints,
                explicit_interface,
                modifiers,
                ..
            } => {
                let entered = binder.enter_type_parameters(type_parameters, constraints);
                if !constraints.is_empty() && (explicit_interface.is_some() || modifiers.contains(&Modifier::Override)) {
                    binder.check_inherited_constraint_clauses(type_parameters, constraints);
                }
                entered
            }
            _ => alloc::vec::Vec::new(),
        };
        if let (Some(interface), Member::Method { name, parameters, type_parameters, return_type, span, .. }) =
            (explicit_interface, member)
        {
            validate_explicit_method_signature(
                binder, &interface, name, parameters, type_parameters, return_type,
                member_modifiers(member).is_some_and(is_static_member),
                explicit_member_name_span(member).unwrap_or(*span),
            );
        }
        match member {
            Member::Field { ty, .. }
            | Member::Indexer { ty, .. }
            | Member::Method { return_type: ty, .. }
            | Member::Property { ty, .. }
            | Member::Operator { return_type: ty, .. }
            | Member::ConversionOperator { target: ty, .. } => {
                // csc checks a member's declared type once the member is declared, and reports a
                // failed constraint anywhere in it at the member's name: at each of a field's
                // declarators, at an indexer's `this`, at an operator's token, and at a conversion
                // operator's target type, the only name it has.
                let names: Vec<Span> = match member {
                    Member::Field { declarators, .. } => {
                        declarators.iter().map(|declarator| declarator.name_span).collect()
                    }
                    Member::Indexer { name_span, .. }
                    | Member::Method { name_span, .. }
                    | Member::Property { name_span, .. } => alloc::vec![*name_span],
                    Member::Operator { operator_span, .. } => alloc::vec![*operator_span],
                    _ => alloc::vec![ty.span],
                };
                let resolved = binder.resolve_declared_type(ty, &names);
                check_declaration_types(binder, member, &resolved);
                if let Member::Field { const_span: Some(span), .. } = member {
                    binder.check_constant_declaration_type(&resolved, *span);
                }
            }
            Member::Event {
                modifiers,
                name,
                name_span,
                explicit_interface,
                adder,
                remover,
                ..
            } if !abstract_member(modifiers) && (adder.is_none() || remover.is_none()) => {
                let owner = binder.short_type_display(&binder.current_type_as_value());
                let member = if let Some(qualifier) = explicit_interface {
                    let interface = binder.short_type_display(&binder.canonicalize(&bind_type(qualifier)));
                    alloc::format!("{owner}.{interface}.{name}")
                } else {
                    alloc::format!("{owner}.{name}")
                };
                binder.report(Diagnostic::new(
                    DiagnosticKind::EventMissingAccessor(member.into()),
                    *name_span,
                ));
            }
            _ => {}
        }
        let restricted_position = match member {
            Member::Field { ty, .. } | Member::Property { ty, .. } => Some((ty, true)),
            Member::Method { return_type: ty, .. }
            | Member::Operator { return_type: ty, .. }
            | Member::Indexer { ty, .. } => Some((ty, false)),
            _ => None,
        };
        if let Some((ty, stores)) = restricted_position {
            if let Some(name) = restricted_array_element(binder, ty) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RestrictedTypeArrayElement { ty: name.clone() },
                    ty.span,
                ));
            } else if let Some(name) = restricted_type_name(ty) {
                let kind = if stores {
                    DiagnosticKind::RestrictedTypeField { ty: name.into() }
                } else {
                    DiagnosticKind::RestrictedTypeReturn { ty: name.into() }
                };
                binder.report(Diagnostic::new(kind, ty.span));
            }
        }
        check_indexer_value_parameter(binder, member);
        match member {
            Member::Method { parameters, .. }
            | Member::Constructor { parameters, .. }
            | Member::Operator { parameters, .. }
            | Member::ConversionOperator { parameters, .. }
            | Member::Indexer { parameters, .. } => {
                for parameter in parameters {
                    binder.resolve_parameter_type(parameter);
                    report_restricted_parameter(binder, parameter);
                }
            }
            _ => {}
        }
        binder.exit_type_parameters(signature_parameters);
    }
    binder.exit_type();
    let circular_constants = check_constant_cycles(binder, declaration, &enclosing);
    for member in &declaration.members {
        match member {
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                constraints,
                parameters,
                is_vararg,
                body: Some(body),
                ..
            } => {
                let outer = binder.replace_current_type(Some(enclosing.clone()));
                let method_parameters =
                    binder.enter_type_parameters(type_parameters, constraints);
                binder.replace_current_type(outer);
                let params = bound_parameters(parameters);
                let params = set_source_method_parameters(binder, &enclosing, return_type, parameters, params);
                if *is_vararg {
                    binder.set_next_method_vararg();
                }
                binder.bind_method(
                    Some(enclosing.clone()),
                    name,
                    bind_type(return_type),
                    &params,
                    &out_parameter_names(parameters),
                    is_static_member(modifiers),
                    modifiers.iter().any(|m| matches!(m, Modifier::Async)),
                    body,
                );
                binder.exit_type_parameters(method_parameters);
            }
            Member::Operator {
                return_type,
                operator,
                parameters,
                body: Some(body),
                ..
            } => {
                let params = bound_parameters(parameters);
                binder.set_next_method_ref_parameters(by_reference_parameter_names(parameters));
                queue_source_inputs(binder, parameters, None);
                binder.bind_method(
                    Some(enclosing.clone()),
                    operator.method_name(parameters.len()),
                    bind_type(return_type),
                    &params,
                    &[],
                    true,
                    false,
                    body,
                );
            }
            Member::ConversionOperator {
                direction,
                target,
                parameters,
                body: Some(body),
                ..
            } => {
                let params = bound_parameters(parameters);
                binder.set_next_method_ref_parameters(by_reference_parameter_names(parameters));
                queue_source_inputs(binder, parameters, None);
                binder.bind_method(
                    Some(enclosing.clone()),
                    direction.method_name(),
                    bind_type(target),
                    &params,
                    &[],
                    true,
                    false,
                    body,
                );
            }
            Member::Constructor {
                modifiers,
                parameters,
                initializer: Some(initializer),
                body: None,
                ..
            } if !is_static_member(modifiers) => {
                // An external implementation does not exempt an explicit initializer from binding.
                queue_source_inputs(binder, parameters, None);
                bind_constructor_initializer(binder, &enclosing, declaration, parameters, initializer);
            }
            Member::Constructor {
                modifiers,
                parameters,
                is_vararg,
                initializer,
                body: Some(body),
                ..
            } => {
                let params = bound_parameters(parameters);
                if let Some(initializer) = initializer {
                    // A struct's empty this() zero-initializes its storage without a constructor call.
                    let zero_initialize = declaration.kind == TypeKind::Struct
                        && initializer.kind == lamella_syntax::ast::ConstructorInitializerKind::This
                        && initializer.arguments.is_empty();
                    if !zero_initialize && !is_static_member(modifiers) {
                        queue_source_inputs(binder, parameters, None);
                        let call = bind_constructor_initializer(binder, &enclosing, declaration, parameters, initializer);
                        binder.set_next_initializer_call(call, initializer);
                    }
                }
                binder.set_next_method_ref_parameters(by_reference_parameter_names(parameters));
                queue_source_inputs(binder, parameters, None);
                if *is_vararg {
                    binder.set_next_method_vararg();
                }
                binder.set_next_struct_constructor(declaration, member);
                binder.bind_method(
                    Some(enclosing.clone()),
                    ".ctor",
                    TypeSymbol::Special(SpecialType::Void),
                    &params,
                    &out_parameter_names(parameters),
                    is_static_member(modifiers),
                    false,
                    body,
                );
            }
            Member::Property {
                modifiers,
                ty,
                name,
                getter,
                setter,
                explicit_interface,
                initializer,
                ..
            } => {
                binder.enter_type(enclosing.clone());
                let property_ty = binder.canonicalize(&bind_type(ty));
                binder.exit_type();
                let is_static = is_static_member(modifiers);
                if let Some(body) = getter.as_ref().and_then(|accessor| accessor.body.as_ref()) {
                    queue_source_inputs(binder, &[], Some(ty));
                    binder.bind_resolved_method(
                        Some(enclosing.clone()),
                        &accessor_name("get_", name),
                        property_ty.clone(),
                        &[],
                        &[],
                        is_static,
                        false,
                        body,
                    );
                }
                if let Some(body) = setter.as_ref().and_then(|accessor| accessor.body.as_ref()) {
                    binder.bind_resolved_method(
                        Some(enclosing.clone()),
                        &accessor_name("set_", name),
                        TypeSymbol::Special(SpecialType::Void),
                        &[(Box::from("value"), property_ty.clone())],
                        &[],
                        is_static,
                        false,
                        body,
                    );
                }
                if let Some(initializer) = initializer {
                    binder.bind_field_initializer(
                        enclosing.clone(),
                        &auto_property_backing_field_name(explicit_interface.as_ref(), name),
                        &property_ty,
                        initializer,
                        false,
                        false,
                    );
                }
            }
            Member::Event {
                modifiers,
                ty,
                name,
                adder,
                remover,
                ..
            } => {
                let event_ty = bind_type(ty);
                let is_static = is_static_member(modifiers);
                let value = [(Box::from("value"), event_ty)];
                let accessors = [("add_", adder), ("remove_", remover)];
                for (prefix, accessor) in accessors {
                    if let Some(body) = accessor.as_ref().and_then(|accessor| accessor.body.as_ref())
                    {
                        binder.bind_method(
                            Some(enclosing.clone()),
                            &accessor_name(prefix, name),
                            TypeSymbol::Special(SpecialType::Void),
                            &value,
                            &[],
                            is_static,
                            false,
                            body,
                        );
                    }
                }
            }
            Member::Indexer {
                ty,
                parameters,
                getter,
                setter,
                ..
            } => {
                let element = bind_type(ty);
                let indices = bound_parameters(parameters);
                binder.set_next_method_ref_parameters(by_reference_parameter_names(parameters));
                if let Some(body) = getter.as_ref().and_then(|accessor| accessor.body.as_ref()) {
                    queue_source_inputs(binder, parameters, Some(ty));
                    binder.bind_method(
                        Some(enclosing.clone()),
                        "get_Item",
                        element.clone(),
                        &indices,
                        &[],
                        false,
                        false,
                        body,
                    );
                }
                if let Some(body) = setter.as_ref().and_then(|accessor| accessor.body.as_ref()) {
                    let mut indices = indices.clone();
                    indices.push((Box::from("value"), element.clone()));
                    queue_source_inputs(binder, parameters, None);
                    binder.bind_method(
                        Some(enclosing.clone()),
                        "set_Item",
                        TypeSymbol::Special(SpecialType::Void),
                        &indices,
                        &[],
                        false,
                        false,
                        body,
                    );
                }
            }
            Member::Field {
                ty,
                declarators,
                modifiers,
                span: member_span,
                ..
            } => {
                binder.enter_type(enclosing.clone());
                let field_ty = binder.canonicalize(&bind_type(ty));
                binder.exit_type();
                let is_const = modifiers.iter().any(|m| matches!(m, Modifier::Const));
                for declarator in declarators {
                    let access = binder
                        .model()
                        .get_by_symbol(&enclosing)
                        .and_then(|info| {
                            info.find_field(&declarator.name)
                                .map(|field| field.accessibility)
                        })
                        .unwrap_or(Accessibility::Private);
                    let is_candidate = !is_const
                        && !field_ty.is_void()
                        && declarator.name != declaration.name
                        && !declarator.initializer.as_ref()
                            .is_some_and(|value| matches!(value.kind, ExprKind::ArrayInitializer(_)));
                    if is_candidate {
                        let eligible_never_used = !is_const
                            && type_is_resolvable(binder.model(), &field_ty)
                            && declarator.initializer.is_none()
                            && !duplicate_field_names.contains(&*declarator.name);
                        let default_value = default_value_string(binder.model(), &field_ty);
                        let shared_prefix = Span {
                            start: member_span.start,
                            end: declarators
                                .first()
                                .map_or(member_span.end, |first| first.span.start),
                        };
                        binder.record_private_field(
                            &enclosing,
                            &declarator.name,
                            declarator.span,
                            shared_prefix,
                            eligible_never_used,
                            access,
                            default_value,
                        );
                    }
                    if let Some(initializer) = &declarator.initializer {
                        binder.bind_field_initializer(
                            enclosing.clone(),
                            &declarator.name,
                            &field_ty,
                            initializer,
                            is_const && !circular_constants.contains(&declarator.name),
                            is_const,
                        );
                    }
                }
            }
            Member::Destructor { body: Some(body), .. } => {
                binder.bind_method(
                    Some(enclosing.clone()),
                    "Finalize",
                    TypeSymbol::Special(SpecialType::Void),
                    &[],
                    &[],
                    false,
                    false,
                    body,
                );
            }
            Member::NestedType(nested) => {
                let enclosing_full = crate::declaration::declared_full_name(namespace, declaration);
                bind_namespace_member(binder, &enclosing_full, nested.as_ref());
            }
            Member::EventField { modifiers, ty, declarators, .. } => {
                bind_event_initializers(binder, &enclosing, declaration.kind, modifiers, ty, declarators);
            }
            _ => {}
        }
    }
    binder.check_base_cycle(&enclosing, declaration);
    match declaration.kind {
        TypeKind::Interface => binder.check_interface_cycle(&enclosing, declaration),
        TypeKind::Struct => binder.check_struct_layout_cycle(&enclosing, declaration),
        _ => {}
    }
    binder.check_base_constructor_call(&enclosing, declaration);
    let signature_scope = binder.enter_declared_type_parameters(
        &enclosing,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    binder.enter_type(enclosing.clone());
    binder.check_interface_implementations(&enclosing, declaration);
    binder.check_explicit_interface_accessors(declaration);
    binder.check_overrides_have_base(&enclosing, declaration);
    binder.check_property_overrides_have_base(&enclosing, declaration);
    binder.check_event_overrides_have_base(&enclosing, declaration);
    binder.check_abstract_implementations(&enclosing, declaration);
    binder.exit_type();
    binder.exit_type_parameters(signature_scope);
}

/// Reports circular constant dependencies across the program (ECMA-334 2nd ed 17.3;
/// 4th ed 17.3). Dependencies use resolved member identities, so qualification,
/// inheritance, and source-file boundaries do not change which fields form a cycle.
/// One CS0110 is emitted per cycle, at its first declaration in binding order.
fn check_constant_cycles(
    binder: &mut Binder,
    declaration: &TypeDecl,
    enclosing: &TypeSymbol,
) -> alloc::collections::BTreeSet<Box<str>> {
    use alloc::collections::{BTreeMap, BTreeSet};
    use crate::symbols::ConstantKey;

    fn reaches(
        from: &ConstantKey,
        to: &ConstantKey,
        edges: &BTreeMap<ConstantKey, Vec<ConstantKey>>,
    ) -> bool {
        let mut pending = alloc::vec![from];
        let mut visited = BTreeSet::new();
        while let Some(current) = pending.pop() {
            if let Some(dependencies) = edges.get(current) {
                for dependency in dependencies {
                    if dependency == to {
                        return true;
                    }
                    if visited.insert(dependency) {
                        pending.push(dependency);
                    }
                }
            }
        }
        false
    }

    let mut circular = BTreeSet::new();
    for member in &declaration.members {
        if let Member::Field {
            modifiers,
            declarators,
            ..
        } = member
        {
            if !modifiers.iter().any(|m| matches!(m, Modifier::Const)) {
                continue;
            }
            for declarator in declarators {
                let Some(key) = binder.model().unresolved_constant(enclosing, &declarator.name) else {
                    continue;
                };
                let edges = &binder.model().constant_dependencies;
                if !reaches(&key, &key, edges) {
                    continue;
                }
                circular.insert(declarator.name.clone());
                if binder.reported_constant_cycles.iter().any(|reported| {
                    reaches(&key, reported, edges) && reaches(reported, &key, edges)
                }) {
                    continue;
                }
                binder.report(Diagnostic::new(
                    DiagnosticKind::CircularConstant {
                        member: alloc::format!("{enclosing}.{}", declarator.name).into(),
                    },
                    declarator.span,
                ));
                binder.reported_constant_cycles.insert(key);
            }
        }
    }
    circular
}

/// The accessor method name (`get_Name` / `set_Name`), for diagnostics.
fn accessor_name(prefix: &str, property: &str) -> String {
    let mut name = String::from(prefix);
    name.push_str(property);
    name
}

fn set_source_method_parameters(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    return_type: &TypeRef,
    parameters: &[Parameter],
    mut bound: Vec<(Box<str>, TypeSymbol)>,
) -> Vec<(Box<str>, TypeSymbol)> {
    binder.set_next_method_ref_parameters(by_reference_parameter_names(parameters));
    queue_source_inputs(binder, parameters, Some(return_type));
    if let Some(first) = parameters.first().filter(|p| p.receiver.is_some()) {
        let outer = binder.replace_current_type(Some(enclosing.clone()));
        if binder.is_dynamic_receiver(first) {
            bound[0].1 = TypeSymbol::Special(SpecialType::Object);
        }
        binder.replace_current_type(outer);
    }
    bound
}

fn bound_parameters(
    parameters: &[lamella_syntax::ast::Parameter],
) -> Vec<(Box<str>, TypeSymbol)> {
    parameters.iter().map(|parameter| (parameter.name.clone(), bind_type(&parameter.ty))).collect()
}


pub(crate) fn queue_source_inputs(
    binder: &mut Binder, parameters: &[Parameter], return_type: Option<&TypeRef>,
) {
    let inputs = parameters.iter()
        .filter(|p| p.modifier == Some(ParameterModifier::In))
        .map(|p| p.name.clone())
        .collect();
    let readonly = return_type.is_some_and(|ty| {
        matches!(ty.kind, TypeRefKind::ByRef { is_readonly: true, .. })
    });
    binder.set_next_inputs(inputs, readonly);
}

/// The names of the `ref` parameters in a list. `return ref x;` naming one is legal, because that
/// storage is the CALLER's, where naming a by-value parameter is `CS8166`.
///
///
/// **IT CANNOT BE DERIVED FROM WHAT `bound_parameters` PRODUCES**, which is the reason it is its
/// own function rather than a filter over that: a `ref int x` is recorded as `int` there, on
/// purpose, because that is the type reading `x` in the body yields. The modifier lives only on the
/// syntax.
fn by_reference_parameter_names(
    parameters: &[lamella_syntax::ast::Parameter],
) -> Vec<Box<str>> {
    parameters
        .iter()
        .filter(|parameter| {
            matches!(
                parameter.modifier,
                Some(lamella_syntax::ast::ParameterModifier::Ref)
            )
        })
        .map(|parameter| parameter.name.clone())
        .collect()
}

/// The names of the `out` parameters in a list. An out parameter starts unassigned and must be
/// assigned before control leaves the method (CS0177), unlike an ordinary by-value parameter.
fn out_parameter_names(parameters: &[lamella_syntax::ast::Parameter]) -> Vec<Box<str>> {
    parameters
        .iter()
        .filter(|parameter| {
            parameter.modifier == Some(lamella_syntax::ast::ParameterModifier::Out)
        })
        .map(|parameter| parameter.name.clone())
        .collect()
}

/// Binds the initializer of each event that one field-like event declaration of `enclosing` declares. Such an event
/// keeps its handlers in a field (ECMA-334 2nd ed 17.7.1, Field-like events), so its initializer is bound as a field's
/// is (17.4.5, Variable initializers). An abstract event, an external event and an instance event of an interface may
/// have no initializer. The check of the declaration reports one there, so this reports nothing more about it.
fn bind_event_initializers(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    kind: TypeKind,
    modifiers: &[Modifier],
    ty: &TypeRef,
    declarators: &[VariableDeclarator],
) {
    let allowed = !modifiers.iter().any(|modifier| matches!(modifier, Modifier::Abstract | Modifier::Extern))
        && (kind != TypeKind::Interface || is_static_member(modifiers));
    if !allowed || declarators.iter().all(|declarator| declarator.initializer.is_none()) {
        return;
    }
    // A nested delegate type's simple name resolves only inside the type that declares it.
    binder.enter_type(enclosing.clone());
    let event_ty = binder.canonicalize(&bind_type(ty));
    binder.exit_type();
    for declarator in declarators {
        if let Some(initializer) = &declarator.initializer {
            binder.bind_field_initializer(enclosing.clone(), &declarator.name, &event_ty, initializer, false, false);
        }
    }
}

/// Whether a member's modifiers declare it `static` -- so its body has no `this`, and an
/// unqualified instance-member access or the `this` keyword inside it is `CS0120`/`CS0026`.
fn is_static_member(modifiers: &[lamella_syntax::ast::Modifier]) -> bool {
    modifiers
        .iter()
        .any(|modifier| matches!(modifier, lamella_syntax::ast::Modifier::Static))
}

/// A named-type symbol from a namespace (empty or dotted) and a simple name; a
/// `System` built-in folds to its special form.
/// The qualified signature csc names a method by in a member diagnostic: `Type.Method(paramtypes)`.
/// Reports the struct/sealed member-modifier errors CS0106 / CS0238 / CS0666 for one member.
/// csc reports at most one, in this precedence: a struct member marked `virtual`/`abstract`
/// with any explicit accessibility is CS0106 (a private one is CS0621, reported by the
/// abstract/virtual-soundness pass); a `sealed` member that is not an `override` is CS0238, in
/// a class or a struct; a struct's `protected` (or `protected internal`) member is CS0666.
/// `CS0500` for each accessor of an `abstract` property or indexer that carries a body. csc names
/// the accessor rather than the member (`C.P.get`), so the two accessors of one declaration give
/// two diagnostics -- which is why this takes both and reports per accessor rather than once.
fn report_abstract_accessor_bodies(
    binder: &mut Binder,
    member: &str,
    getter: Option<&lamella_syntax::ast::Accessor>,
    setter: Option<&lamella_syntax::ast::Accessor>,
) {
    for (suffix, accessor) in [("get", getter), ("set", setter)] {
        let Some(accessor) = accessor else { continue };
        let Some(body) = &accessor.body else { continue };
        binder.report(Diagnostic::new(
            DiagnosticKind::AbstractMethodWithBody {
                member: alloc::format!("{member}.{suffix}").into(),
            },
            body.span,
        ));
    }
}

/// Abstract properties and events require an abstract class (ECMA-334 2nd ed
/// 17.6.3 and 17.7.4, Virtual, sealed, override, and abstract accessors).
/// Indexers follow the property rules (ECMA-334 2nd ed 17.8, Indexers).
fn check_abstract_accessors_in_class(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
) {
    if declaration.kind != TypeKind::Class
        || declaration.modifiers.contains(&Modifier::Abstract)
        || (declaration.modifiers.contains(&Modifier::Partial)
            && binder.model().get_by_symbol(enclosing).is_some_and(|info| info.is_abstract))
    {
        return;
    }
    let abstract_instance = |modifiers: &[Modifier]| {
        modifiers.contains(&Modifier::Abstract) && !is_static_member(modifiers)
    };
    // An event follows the method rules for combining modifiers (ECMA-334
    // 2nd ed 17.7, Events, and 17.5, Methods). Give a modifier error on the
    // event name precedence over CS0513. Property and indexer accessors
    // each have their own location.
    let abstract_event = |modifiers: &[Modifier]| {
        abstract_instance(modifiers)
            && accessibility_of(modifiers) != Accessibility::Private
            && !modifiers.iter().any(|m| {
                matches!(m, Modifier::Virtual | Modifier::Sealed | Modifier::Extern)
            })
    };
    let report = |binder: &mut Binder, name: &str, span| {
        let type_name = escaped_current_type_name(binder);
        binder.report(Diagnostic::new(
            DiagnosticKind::AbstractMemberInNonAbstractType {
                member: alloc::format!("{type_name}.{name}").into(),
                type_name,
            },
            span,
        ));
    };
    for member in &declaration.members {
        let (name, getter, setter) = match member {
            Member::Property { modifiers, name, getter, setter, explicit_interface: None, .. }
                if abstract_instance(modifiers) => (name.to_string(), getter, setter),
            Member::Indexer { modifiers, parameters, getter, setter, explicit_interface: None, .. }
                if abstract_instance(modifiers) =>
            {
                let indices = diagnostic_parameter_list_with(binder, parameters, IdentifierStyle::EscapeKeywords);
                (alloc::format!("this[{indices}]"), getter, setter)
            }
            Member::EventField { modifiers, declarators, .. } if abstract_event(modifiers) => {
                for event in declarators {
                    report(binder, &event.name, event.span);
                }
                continue;
            }
            Member::Event { modifiers, name, name_span, explicit_interface: None, .. }
                if abstract_event(modifiers) =>
            {
                report(binder, name, *name_span);
                continue;
            }
            _ => continue,
        };
        for (suffix, accessor) in [("get", getter), ("set", setter)] {
            if let Some(accessor) = accessor {
                let suffix = if accessor.is_init { "init" } else { suffix };
                report(binder, &alloc::format!("{name}.{suffix}"), accessor.keyword_span);
            }
        }
    }
}

/// A struct cannot introduce protected or protected internal members (ECMA-334
/// 2nd ed 18.3.2, Inheritance). This also applies to private protected members
/// (ECMA-334 7th ed 16.4.3, Inheritance). Check the declarations and accessors
/// outside the ordinary member checks in `check_member_modifier_validity`.
fn check_protected_struct_declarations(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.kind != TypeKind::Struct {
        return;
    }
    let protected = |modifiers: &[Modifier]| {
        matches!(accessibility_of(modifiers), Accessibility::Protected | Accessibility::ProtectedInternal)
    };
    // Check a nested type's accessibility independently of any version
    // error on its name (ECMA-334 2nd ed 17.2.6.2, Declared accessibility).
    let allows_private_protected = binder.language_version().supports(Feature::PrivateProtected);
    let protected_member = |modifiers: &[Modifier]| {
        protected(modifiers) && (allows_private_protected || !is_private_protected(modifiers))
    };
    let style = IdentifierStyle::EscapeKeywords;
    let report = |binder: &mut Binder, name: &str, span| {
        let owner = binder.short_type_display_with(&binder.current_type_as_value(), style);
        binder.report(Diagnostic::new(
            DiagnosticKind::ProtectedMemberInStruct {
                member: alloc::format!("{owner}.{name}").into(),
            },
            span,
        ));
    };
    for member in &declaration.members {
        let (name, parameters, getter, setter) = match member {
            Member::NestedType(nested) => {
                let (modifiers, name, span, parameters): (_, _, _, &[TypeParameter]) = match nested.as_ref() {
                    NamespaceMember::Type(ty) => (&ty.modifiers, &ty.name, ty.name_span, &ty.type_parameters),
                    NamespaceMember::Enum(ty) => (&ty.modifiers, &ty.name, ty.name_span, &[]),
                    NamespaceMember::Delegate(ty) => (&ty.modifiers, &ty.name, ty.name_span, &ty.type_parameters),
                    NamespaceMember::Namespace(_) => continue,
                };
                if protected(modifiers) {
                    let names = parameters
                        .iter()
                        .map(|p| style.identifier(&p.name).into_owned().into_boxed_str())
                        .collect::<Vec<_>>();
                    report(binder, &quoted_type_name(&style.identifier(name), &names), span);
                }
                continue;
            }
            Member::Constructor { modifiers, name, name_span, parameters, .. }
                if !is_static_member(modifiers) && protected_member(modifiers) =>
            {
                let arguments = diagnostic_parameter_list_with(binder, parameters, style);
                report(binder, &alloc::format!("{}({arguments})", style.identifier(name)), *name_span);
                continue;
            }
            Member::Property { name, getter, setter, explicit_interface: None, .. } => {
                (name.as_ref(), None, getter, setter)
            }
            Member::Indexer { parameters, getter, setter, explicit_interface: None, .. } => {
                ("this", Some(parameters), getter, setter)
            }
            _ => continue,
        };
        for (kind, accessor) in [("get", getter), ("set", setter)] {
            let Some(accessor) = accessor else { continue };
            if !protected_member(&accessor.modifiers) {
                continue;
            }
            let name = if let Some(parameters) = parameters {
                let indices = diagnostic_parameter_list_with(binder, parameters, style);
                alloc::format!("{name}[{indices}]")
            } else {
                style.identifier(name).into_owned()
            };
            let kind = if accessor.is_init { "init" } else { kind };
            report(binder, &alloc::format!("{name}.{kind}"), accessor.keyword_span);
        }
    }
}

fn conflicting_access_modifiers(modifiers: &[Modifier]) -> bool {
    if modifiers.len() < 2 {
        return false;
    }
    let private = modifiers.contains(&Modifier::Private);
    let internal = modifiers.contains(&Modifier::Internal);
    (private && internal)
        || (modifiers.contains(&Modifier::Public)
            && (private || internal || modifiers.contains(&Modifier::Protected)))
}

/// A class member can combine `protected` with `internal` (ECMA-334 2nd ed
/// 17.2.3, Access modifiers). Struct members have additional restrictions
/// on `protected` (ECMA-334 2nd ed 10.5.1, Declared accessibility).
/// C# 7.2 also allows `private protected` (ECMA-334 7th ed 15.3.6, Access modifiers).
/// The version check for that pair runs separately. Every other combination
/// includes either `public` with another access modifier or both `private` and `internal`.
fn validate_member_access_modifiers(binder: &mut Binder, member: &Member) {
    let mut check = |modifiers: &[Modifier], span: Span| {
        if conflicting_access_modifiers(modifiers) {
            binder.report(Diagnostic::new(DiagnosticKind::ConflictingAccessModifiers, span));
        }
    };
    match member {
        Member::Field { modifiers, declarators, .. }
        | Member::EventField { modifiers, declarators, .. } => {
            for declarator in declarators {
                check(modifiers, declarator.span);
            }
        }
        Member::Method { modifiers, name_span, explicit_interface: None, .. }
        | Member::Property { modifiers, name_span, explicit_interface: None, .. }
        | Member::Event { modifiers, name_span, explicit_interface: None, .. }
        | Member::Indexer { modifiers, name_span, explicit_interface: None, .. } => check(modifiers, *name_span),
        Member::Constructor { modifiers, name_span, .. } if !is_static_member(modifiers) => {
            check(modifiers, *name_span);
        }
        Member::Operator { modifiers, operator_span, .. } => check(modifiers, *operator_span),
        Member::ConversionOperator { modifiers, target, .. } => check(modifiers, target.span),
        Member::NestedType(nested) => match nested.as_ref() {
            NamespaceMember::Type(ty) => check(&ty.modifiers, ty.name_span),
            NamespaceMember::Enum(ty) => check(&ty.modifiers, ty.name_span),
            NamespaceMember::Delegate(ty) => check(&ty.modifiers, ty.name_span),
            NamespaceMember::Namespace(_) => {}
        },
        _ => {}
    }
}

/// `display` is the member's qualified name/signature, used by CS0238 and CS0666.
fn check_member_modifier_validity(
    binder: &mut Binder,
    is_struct: bool,
    member: &Member,
    modifiers: &[Modifier],
    display: &str,
    span: Span,
) {
    if explicit_member_name_span(member).is_some() {
        return;
    }
    let has = |target: fn(&Modifier) -> bool| modifiers.iter().any(target);
    let is_abstract = has(|m| matches!(m, Modifier::Abstract));
    let is_virtual = has(|m| matches!(m, Modifier::Virtual));
    let effectively_private = !has(|m| {
        matches!(
            m,
            Modifier::Public | Modifier::Protected | Modifier::Internal
        )
    });
    if is_struct && (is_virtual || is_abstract) && !effectively_private {
        let modifier = if is_abstract { "abstract" } else { "virtual" };
        binder.report(Diagnostic::new(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: modifier.into(),
            },
            span,
        ));
        return;
    }
    if has(|m| matches!(m, Modifier::Sealed))
        && !has(|m| matches!(m, Modifier::Override))
        && !is_virtual
        && !is_abstract
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::SealedMemberIsNotOverride {
                member: display.into(),
            },
            span,
        ));
        return;
    }
    if is_struct && has(|m| matches!(m, Modifier::Protected)) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ProtectedMemberInStruct {
                member: display.into(),
            },
            span,
        ));
    }
}

/// Reports CS0231 / CS0225 for a `params` parameter that is not the last in its list, or is not a
/// single-dimensional array (17.5.1.4) -- the trailing single-dimensional array is the only valid
/// C# 1.0 `params` form.
fn check_params_usage(binder: &mut Binder, parameters: &[Parameter]) {
    for (index, parameter) in parameters.iter().enumerate() {
        if !matches!(parameter.modifier, Some(ParameterModifier::Params)) {
            continue;
        }
        if index + 1 != parameters.len() {
            // CS0231 concerns the position of the whole parameter in the list
            // (ECMA-334 2nd ed 17.5.1.4, Parameter arrays). Include its attributes
            // even when the operand span starts at the params keyword.
            let span = parameter.attributes.first()
                .map_or(parameter.span, |first| first.span.cover(parameter.span));
            binder.report(Diagnostic::new(DiagnosticKind::ParamsNotLast, span));
        } else if !matches!(parameter.ty.kind, TypeRefKind::Array { rank: 1, .. }) {
            binder.report(Diagnostic::new(DiagnosticKind::ParamsNotArray, parameter.span));
        }
    }
}

/// The declaration rules a DEFAULT ARGUMENT has to obey (15.6.2.13), each measured against csc.
/// **Every one of them fails as an ACCEPTS-INVALID rather than a wrong diagnostic**, which is the
/// direction that compiles clean and is discovered by the reader.
///
/// ```text
///     CS1737  int a = 1, int b        a required parameter after an optional one
///     CS1741  ref int a = 1           a byref parameter with a default
///     CS1751  params int[] a = null   a parameter collection with a default
/// ```
///
/// and then the rules about the VALUE, which [`Binder::parameter_default_problem`] asks of the
/// default as [`Binder::bind_parameter_default`] binds it -- the binding the pass that folds the
/// value uses too.
///
/// **CS1737 EXEMPTS A `params` ARRAY**: `M(int a = 1, params int[] rest)` is legal, because the
/// trailing array is not a parameter a call has to supply.
///
/// The caller has entered the declaration's scope: the type, and a generic method's own type
/// parameters. A local function's parameters get the same checks from
/// [`crate::local_function`], through [`check_default_shape`] and [`check_default_value`].
fn check_optional_parameters(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    parameters: &[Parameter],
) {
    let mut seen_optional = false;
    for (index, parameter) in parameters.iter().enumerate() {
        let Some(expr) = check_default_shape(binder, parameter, &mut seen_optional) else {
            continue;
        };
        let declared = binder.canonicalize(&bind_type(&parameter.ty));
        let (bound, failed) = binder.bind_parameter_default(enclosing, &declared, expr);
        if failed {
            continue;
        }
        check_default_value(binder, parameter, index == 0, expr, &bound, &declared);
    }
}

/// Report the extra modifiers and keep the first passing mode for comparison
/// with the delegate. A fixed parameter and an explicitly typed lambda parameter
/// each take one mode (ECMA-334 7th ed 15.6.2.1, General, and 12.19.1, General).
pub(crate) fn check_input_modifiers(
    binder: &mut Binder,
    first: lamella_syntax::token::Keyword,
    conflicts: &[(lamella_syntax::token::Keyword, Span)],
) -> crate::symbols::ParameterMode {
    use crate::symbols::ParameterMode;
    use lamella_syntax::token::Keyword;

    for &(second, span) in conflicts {
        let kind = match (first, second) {
            (Keyword::In, Keyword::In) => DiagnosticKind::DuplicateInputModifier,
            (Keyword::Params, Keyword::In) => DiagnosticKind::ParamsWithInputModifier,
            (Keyword::In, Keyword::Readonly) => DiagnosticKind::ReadonlyWithoutRef,
            _ => DiagnosticKind::ConflictingInputModifiers {
                first: first.as_str(),
                second: second.as_str(),
            },
        };
        binder.report(Diagnostic::new(kind, span));
    }
    match first {
        Keyword::Ref => ParameterMode::Ref,
        Keyword::Out => ParameterMode::Out,
        _ => ParameterMode::In,
    }
}

/// The rules of a parameter list's SHAPE, asked of one parameter in order: CS1737 for a required parameter after
/// an optional one (a `params` array is exempt), and CS1741 and CS1751 for a default on a `ref`, `out` or `params`
/// parameter. Returns the default whose value is to be judged, and `None` where there is none or where the
/// parameter may not have one. `seen_optional` carries the list's state from one parameter to the next.
pub(crate) fn check_default_shape<'p>(
    binder: &mut Binder,
    parameter: &'p Parameter,
    seen_optional: &mut bool,
) -> Option<&'p lamella_syntax::ast::Expr> {
    if let Some(ParameterModifier::ConflictingInput { first, conflicts }) = &parameter.modifier {
        check_input_modifiers(binder, *first, conflicts);
    }
    report_restricted_input(binder, parameter);
    let is_params = matches!(parameter.modifier, Some(ParameterModifier::Params));
    let Some(expr) = &parameter.default_value else {
        if *seen_optional && !is_params {
            binder.report(Diagnostic::new(
                DiagnosticKind::RequiredAfterOptionalParameter,
                parameter.span,
            ));
        }
        return None;
    };
    *seen_optional = true;
    // Bind a receiver's default before checking its modifiers. If a name
    // in the expression is missing, report that error alone.
    if parameter.receiver.is_some() {
        return Some(expr);
    }
    if matches!(
        parameter.modifier,
        Some(ParameterModifier::Ref | ParameterModifier::Out)
    ) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ByRefParameterWithDefault,
            parameter.span,
        ));
        return None;
    }
    if is_params {
        binder.report(Diagnostic::new(
            DiagnosticKind::ParamsParameterWithDefault,
            parameter.span,
        ));
        return None;
    }
    Some(expr)
}

/// C# 4.0 spec, 10.6.1, Method parameters, allows a default on a value
/// receiver. ECMA-334 5th ed 15.6.2.1, General, excludes parameters with
/// `this`. The restriction still applies when `in` accompanies `this`
/// (ECMA-334 7th ed 15.6.2.1, General).
fn receiver_default_error(
    parameter: &Parameter,
    first: bool,
    version: LanguageVersion,
) -> Option<Diagnostic> {
    let receiver = parameter.receiver?;
    let modifier = receiver.modifier_span.unwrap_or(parameter.span);
    match parameter.modifier {
        Some(ParameterModifier::Ref | ParameterModifier::Out) => {
            Some(Diagnostic::new(DiagnosticKind::ByRefParameterWithDefault, modifier))
        }
        Some(ParameterModifier::Params) => {
            Some(Diagnostic::new(DiagnosticKind::ParamsParameterWithDefault, modifier))
        }
        _ if first && (parameter.modifier == Some(ParameterModifier::In) || version != LanguageVersion::CSharp4) => {
            Some(Diagnostic::new(DiagnosticKind::ReceiverWithDefault, receiver.this_span))
        }
        _ => None,
    }
}

/// The rules of a default's VALUE, asked of `bound`, the default `expr` as
/// [`Binder::bind_parameter_default`] bound it for a parameter of type `declared`, when its binding drew no error:
/// the C# 10 gate for an interpolated string in it ([`Binder::gate_constant_interpolated_strings`]), CS1736 for a
/// value that is not constant (at the value), and the conversion rules (at the parameter's name).
pub(crate) fn check_default_value(
    binder: &mut Binder,
    parameter: &Parameter,
    first: bool,
    expr: &lamella_syntax::ast::Expr,
    bound: &crate::bound::BoundExpr,
    declared: &TypeSymbol,
) {
    if let Some(error) = receiver_default_error(parameter, first, binder.language_version()) {
        binder.report(error);
        return;
    }
    binder.gate_constant_interpolated_strings(expr, declared);
    if let Some(kind) = binder.parameter_default_problem(bound, &parameter.name, declared) {
        let span = match kind {
            DiagnosticKind::DefaultValueNotConstant { .. } => expr.span,
            _ => parameter.name_span,
        };
        binder.report(Diagnostic::new(kind, span));
    }
}

/// Reports CS0542 when a member's name repeats its enclosing type's -- illegal for every member
/// except a constructor (a destructor and an indexer have no simple name to collide). `type_name`
/// is the enclosing type; `name`/`span` the member.
fn check_member_name_vs_type(binder: &mut Binder, type_name: &str, name: &str, span: Span) {
    if name == type_name {
        binder.report(Diagnostic::new(
            DiagnosticKind::MemberNamedLikeType {
                type_name: type_name.into(),
            },
            span,
        ));
    }
}

/// The simple name and span of a type nested in another type (class/struct/interface/enum/
/// delegate), for the CS0542 member-name check. A nested namespace cannot occur (grammar).
fn nested_type_name_span(member: &NamespaceMember) -> Option<(&str, Span)> {
    match member {
        NamespaceMember::Type(declaration) => Some((&declaration.name, declaration.span)),
        NamespaceMember::Enum(declaration) => Some((&declaration.name, declaration.span)),
        NamespaceMember::Delegate(declaration) => Some((&declaration.name, declaration.span)),
        NamespaceMember::Namespace(_) => None,
    }
}

pub(crate) fn method_signature(type_name: &str, method: &str, parameters: &[Parameter]) -> Box<str> {
    let mut signature = String::from(type_name);
    signature.push('.');
    signature.push_str(method);
    signature.push('(');
    for (index, parameter) in parameters.iter().enumerate() {
        if index > 0 {
            signature.push_str(", ");
        }
        signature.push_str(&alloc::format!("{}", parameter_symbol(parameter)));
    }
    signature.push(')');
    signature.into()
}

/// The comma-separated parameter-type list for an indexer/operator signature message (the `int` in
/// `C.this[int]`, the `C, int` in `C.operator +(C, int)`). Uses `parameter_symbol`, so a nested
/// type is under-qualified exactly like a CS0051 method signature.
pub(crate) fn parameter_type_list(parameters: &[Parameter]) -> String {
    let mut list = String::new();
    for (index, parameter) in parameters.iter().enumerate() {
        if index > 0 {
            list.push_str(", ");
        }
        list.push_str(&alloc::format!("{}", parameter_symbol(parameter)));
    }
    list
}

/// The SOURCE symbol of a user-defined operator (`+`, `==`, `true`, ...) for a CS0056/CS0057
/// signature message (`C.operator +(C, int)`), distinct from its `op_*` metadata name.
fn operator_source_symbol(operator: OverloadableOperator) -> &'static str {
    use OverloadableOperator as O;
    match operator {
        O::Plus => "+",
        O::Minus => "-",
        O::LogicalNot => "!",
        O::BitwiseNot => "~",
        O::Increment => "++",
        O::Decrement => "--",
        O::True => "true",
        O::False => "false",
        O::Multiply => "*",
        O::Divide => "/",
        O::Remainder => "%",
        O::BitwiseAnd => "&",
        O::BitwiseOr => "|",
        O::ExclusiveOr => "^",
        O::LeftShift => "<<",
        O::RightShift => ">>",
        O::Equality => "==",
        O::Inequality => "!=",
        O::GreaterThan => ">",
        O::LessThan => "<",
        O::GreaterThanOrEqual => ">=",
        O::LessThanOrEqual => "<=",
    }
}

/// The model symbol for a TYPE DECLARATION, which is [`named_symbol`] over its METADATA name.
///
/// **`collect_into` keys the model by `declared_type_name`, so a generic declaration is registered
/// as `` Box`1 `` and NOTHING resolves it under `Box`.** Every consumer that reaches back into the
/// model for a declaration it is currently walking has to spell it the same way; a lookup by the
/// source name silently finds nothing, and "nothing" is indistinguishable from "no members" -- which
/// is how `class Box<T> { public T Value; public T Get() { return Value; } }` reported that `Value`
/// does not exist in the current context. Non-generic declarations mangle to themselves, so this is
/// the declared name unchanged for every C# 1.0 program.
fn declared_symbol(namespace: &str, declaration: &TypeDecl) -> TypeSymbol {
    named_symbol(namespace, &declared_type_name(declaration))
}

pub(crate) fn named_symbol(namespace: &str, name: &str) -> TypeSymbol {
    let mut parts: Vec<Box<str>> = Vec::new();
    if !namespace.is_empty() {
        for part in namespace.split('.') {
            parts.push(part.into());
        }
    }
    parts.push(name.into());
    TypeSymbol::Named(parts.into_boxed_slice()).fold_builtin()
}

/// Whether a (canonicalized) type resolves to a known type: a keyword/special type, a type in
/// the model, or an array/pointer whose element does. An unresolved named type -- e.g. an
/// undefined `Widget` -- is `Named` (not the `Error` sentinel), so it needs this model check.
/// Used to gate CS0169, which csc suppresses when a field's type does not resolve (CS0246).
/// The default value of a field's type as csc renders it in the CS0649 message: `0` for a numeric
/// type, `false` for `bool`, `null` for a reference type (string, class, interface, delegate,
/// array), and empty for a `char`, an enum, or a struct.
fn default_value_string(model: &Model, ty: &TypeSymbol) -> Box<str> {
    let value = match ty {
        TypeSymbol::Special(special) => {
            if matches!(special, SpecialType::Boolean) {
                "false"
            } else if matches!(special, SpecialType::Char) {
                ""
            } else if special.is_numeric() {
                "0"
            } else if matches!(special, SpecialType::String | SpecialType::Object) {
                "null"
            } else {
                ""
            }
        }
        TypeSymbol::Array { .. } => "null",
        TypeSymbol::Named(_) => match model.get_by_symbol(ty).map(|info| info.kind) {
            Some(crate::symbols::TypeKind::Struct | crate::symbols::TypeKind::Enum) => "",
            Some(_) => "null",
            None => "",
        },
        _ => "",
    };
    value.into()
}

/// The accessibility DOMAIN (10.5.3) as a bitmask of the outer contexts a type or member reaches
/// (the declaring type itself always reaches it, so it needs no bit): bit 0 = a derived type in
/// this assembly, bit 1 = a derived type in another assembly, bit 2 = a non-derived type in this
/// assembly, bit 3 = a non-derived type in another assembly. Intersection -- down a nesting chain,
/// and to combine a member with its container -- is `&`; "at least as accessible" is bucket-superset
/// (`a & b == b`). This encodes the `protected`/`internal` incomparability exactly: their masks
/// (`0b0011`, `0b0101`) share only the derived-in-this-assembly bit, so neither covers the other.
const ACCESS_FULL: u8 = 0b1111;

/// The accessibility domain mask of a single declared accessibility.
fn access_mask(accessibility: Accessibility) -> u8 {
    match accessibility {
        Accessibility::Public => ACCESS_FULL,
        Accessibility::ProtectedInternal => 0b0111,
        Accessibility::Protected => 0b0011,
        Accessibility::Internal => 0b0101,
        Accessibility::Private => 0b0000,
    }
}

/// Whether a signature type (`exposed`) is NOT at least as accessible as the member exposing it
/// (`member`) -- its domain misses a context the member reaches, so the member could hand a consumer
/// a type it cannot name and the accessibility-consistency diagnostic fires (10.5.4).
fn exposes_less_accessible(exposed: u8, member: u8) -> bool {
    exposed & member != member
}

// Private protected combines the family and assembly restrictions
// (ECMA-334 7th ed 7.5.3, Accessibility domains).
fn constraint_mask(access: Accessibility, private_protected: bool) -> u8 {
    if private_protected {
        access_mask(Accessibility::Protected) & access_mask(Accessibility::Internal)
    } else {
        access_mask(access)
    }
}

fn constraint_method_mask(kind: TypeKind, modifiers: &[Modifier]) -> u8 {
    if kind == TypeKind::Interface && !modifiers.iter().any(|m| matches!(
        m, Modifier::Public | Modifier::Private | Modifier::Protected | Modifier::Internal
    )) {
        ACCESS_FULL
    } else {
        constraint_mask(accessibility_of(modifiers), is_private_protected(modifiers))
    }
}

struct ConstraintDomain<'a> {
    quoted: &'a str,
    owner: &'a TypeSymbol,
    member_mask: u8,
}

impl ConstraintDomain<'_> {
    // A constraint must be accessible throughout the declaration's
    // domain (ECMA-334 4th ed 25.7, Constraints). Check the definition
    // and each argument separately so each nested type keeps its own
    // declaring scope (25.5.5, Accessibility of a constructed type).
    fn can_expose(&self, model: &Model, ty: &TypeSymbol) -> bool {
        match ty {
            TypeSymbol::Special(_) | TypeSymbol::Parameter(_) | TypeSymbol::Error => true,
            TypeSymbol::Array { element, .. }
            | TypeSymbol::Pointer(element)
            | TypeSymbol::ByRef(element) => self.can_expose(model, element),
            TypeSymbol::Instantiation { definition, arguments } => {
                let generic = crate::symbols::definition_symbol(definition, arguments.len());
                self.can_expose(model, &generic)
                    && arguments.iter().all(|argument| self.can_expose(model, argument))
            }
            TypeSymbol::Named(_) => {
                let Some(info) = model.get_by_symbol(ty) else { return true };
                let mut component = &*info;
                loop {
                    if component.accessibility != Accessibility::Public {
                        let exposed = constraint_mask(component.accessibility, component.is_private_protected);
                        let required = self.mask_in(model, component.enclosing.as_deref());
                        if exposes_less_accessible(exposed, required) {
                            return false;
                        }
                    }
                    let Some(parent) = component.enclosing.as_deref() else { return true };
                    let (namespace, name) = parent.rsplit_once('.').unwrap_or(("", parent));
                    let Some(outer) = model.get(namespace, name) else { return true };
                    component = outer;
                }
            }
        }
    }

    // A private member is visible inside its declaring type. Protected
    // access also reaches derived types (ECMA-334 2nd ed 10.5.2,
    // Accessibility domains). A restriction on an outer type can limit
    // access to this assembly without limiting it to the inner family.
    fn mask_in(&self, model: &Model, family: Option<&str>) -> u8 {
        let internal = access_mask(Accessibility::Internal);
        let mut mask = ACCESS_FULL;
        let target = family.map(|family| {
            let (namespace, name) = family.rsplit_once('.').unwrap_or(("", family));
            named_symbol(namespace, name)
        });
        let mut owner = self.owner.clone();
        let mut access = self.member_mask;
        let mut private = false;
        while let Some(info) = model.get_by_symbol(&owner) {
            private |= access == 0;
            if access & !internal == 0 {
                mask &= internal;
            }
            if let Some(target) = &target {
                if &owner == target {
                    mask &= if private { 0 } else { access };
                } else if (private || access != ACCESS_FULL)
                    && model.base_class_chain(&owner).skip(1)
                        .any(|base| crate::symbols::same_type_definition(&base.ty, target))
                {
                    mask &= if private { access_mask(Accessibility::Protected) } else { access };
                }
            }
            access = constraint_mask(info.accessibility, info.is_private_protected);
            let Some(parent) = info.enclosing.as_deref() else { return mask & access };
            let (namespace, name) = parent.rsplit_once('.').unwrap_or(("", parent));
            owner = named_symbol(namespace, name);
        }
        mask
    }
}

/// The effective accessibility (domain mask) of a type: its own declared accessibility intersected
/// down its nesting chain. A predefined, unresolved, reference, or error type is treated as fully
/// public (a safe under-report -- it never makes a signature look less accessible than it is); an
/// array, pointer, or byref is as accessible as its element.
fn effective_type_mask(model: &Model, ty: &TypeSymbol) -> u8 {
    match ty {
        TypeSymbol::Special(_) | TypeSymbol::Parameter(_) | TypeSymbol::Error => ACCESS_FULL,
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => effective_type_mask(model, element),
        TypeSymbol::Named(_) => model
            .get_by_symbol(ty)
            .map_or(ACCESS_FULL, |info| effective_info_mask(model, &info)),
        // The definition and every argument must be accessible (ECMA-334
        // 4th ed 25.5.5, Accessibility of a constructed type). Looking up
        // the definition avoids substituting arguments into its members.
        TypeSymbol::Instantiation { definition, arguments } => {
            let generic = crate::symbols::definition_symbol(definition, arguments.len());
            arguments.iter().fold(effective_type_mask(model, &generic), |mask, argument| {
                mask & effective_type_mask(model, argument)
            })
        }
    }
}

/// The effective accessibility of a resolved type: its own accessibility intersected with its
/// enclosing type's effective accessibility, walking the nesting chain outward.
fn effective_info_mask(model: &Model, info: &TypeInfo) -> u8 {
    let own = constraint_mask(info.accessibility, info.is_private_protected);
    match &info.enclosing {
        None => own,
        Some(enclosing) => own & enclosing_mask(model, enclosing),
    }
}

/// The effective accessibility of the type named by a nested type's `enclosing` full name (e.g.
/// `"N.Outer"`), found by splitting off the last name segment. An unresolved enclosing name imposes
/// no restriction (a safe under-report).
fn enclosing_mask(model: &Model, enclosing: &str) -> u8 {
    let info = match enclosing.rfind('.') {
        Some(dot) => model.get(&enclosing[..dot], &enclosing[dot + 1..]),
        None => model.get("", enclosing),
    };
    info.map_or(ACCESS_FULL, |info| effective_info_mask(model, info))
}

/// CS0169 applies only when the field's type resolved. A bound type parameter qualifies
/// even when the model has no named type of the same spelling.
fn type_is_resolvable(model: &Model, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Special(_) | TypeSymbol::Parameter(_) => true,
        TypeSymbol::Named(_) => model.get_by_symbol(ty).is_some(),
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => type_is_resolvable(model, element),
        TypeSymbol::Instantiation { arguments, .. } => {
            model.get_by_symbol(ty).is_some()
                && arguments
                    .iter()
                    .all(|argument| type_is_resolvable(model, argument))
        }
        TypeSymbol::Error => false,
    }
}

/// Whether `accessor` is STRICTLY more restrictive than `property`, which is what 10.7.2 requires of
/// an accessor's own access modifier.
///
pub(crate) fn is_more_restrictive_than(accessor: Accessibility, property: Accessibility) -> bool {
    fn rank(accessibility: Accessibility) -> u8 {
        match accessibility {
            Accessibility::Public => 4,
            Accessibility::ProtectedInternal => 3,
            Accessibility::Protected | Accessibility::Internal => 2,
            Accessibility::Private => 0,
        }
    }
    rank(accessor) < rank(property)
}

/// Appends a (possibly dotted) namespace declaration name to the enclosing one.
fn join_namespace(outer: &str, name: &QualifiedName) -> String {
    let mut joined = String::from(outer);
    for part in &name.parts {
        if !joined.is_empty() {
            joined.push('.');
        }
        joined.push_str(part);
    }
    joined
}

/// The parts of a name without an explicit `global::` qualifier, for absolute-name consumers.
/// Namespace-relative alias qualification must retain the original parts.
pub(crate) fn qualified_parts(name: &QualifiedName) -> Box<[Box<str>]> {
    match name.parts.split_first() {
        Some((first, rest)) if lamella_syntax::ast::alias_qualifier(first) == Some("global") => {
            rest.into()
        }
        _ => name.parts.iter().cloned().collect(),
    }
}

pub(crate) fn dotted(name: &QualifiedName) -> String {
    let mut text = String::new();
    let parts = match name.parts.split_first() {
        Some((first, rest)) if lamella_syntax::ast::alias_qualifier(first) == Some("global") => {
            rest
        }
        _ => &name.parts[..],
    };
    for part in parts {
        if !text.is_empty() {
            text.push('.');
        }
        text.push_str(part);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::CodeNamespace;
    use alloc::vec::Vec;
    use lamella_syntax::parser::parse_compilation_unit;

    // Decimal arithmetic zero has sign and scale zero in ECMA-334 2nd ed 11.1.6.
    // The 4th edition permits signed zero and preserves subtraction's operand scale
    // (11.1.7, 14.7.5). Negation follows 14.6.2 in both editions.
    fn check_constant_resolution_dialect(requested: LanguageVersion) {
        use lamella_syntax::ast::Literal;
        // The class library is a test file of another crate. A source tree without that file checks nothing here.
        let Ok(framework) = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"), "/../lamella-wasm/tests/fixtures/System.Runtime.dll"
        )) else {
            return;
        };
        for initial in [LanguageVersion::CSharp1, LanguageVersion::CSharp2] {
            for several in [false, true] {
                let mut units = alloc::vec![parse_compilation_unit(
                    "class P { public const decimal Zero = 1.20m - 1.20m; \
                     public const decimal NegZero = -Zero; }"
                ).unit];
                if several {
                    units.push(parse_compilation_unit(
                        "class Q { public const decimal Value = P.Zero; }"
                    ).unit);
                }
                let reference = Assembly::read(&framework).unwrap();
                let mut binder = Binder::with_model(load_references(&[reference], "test"));
                binder.set_language_version(initial);
                for unit in &units {
                    collect_into(binder.model_mut(), unit);
                }
                qualify_compilation_signatures(&mut binder, &units);
                resolve_constants_with_options(&mut binder, &units, BindOptions {
                    language_version: requested, ..BindOptions::default()
                });
                let csharp1 = requested == LanguageVersion::CSharp1;
                for (owner, field_name) in [("P", "Zero"), ("P", "NegZero"), ("Q", "Value")] {
                    if owner == "Q" && !several {
                        continue;
                    }
                    let field = binder.model().get("", owner).unwrap().fields.iter()
                        .find(|field| &*field.name == field_name).unwrap();
                    assert_eq!(field.constant, Some(Literal::Decimal {
                        lo: 0, mid: 0, hi: 0,
                        scale: if csharp1 { 0 } else { 2 },
                        negative: !csharp1 && field_name == "NegZero",
                    }), "initial={initial:?}, requested={requested:?}, several={several}, {field_name}");
                }
            }
        }
    }

    #[test]
    fn constant_resolution_uses_requested_csharp1_dialect() {
        check_constant_resolution_dialect(LanguageVersion::CSharp1);
    }

    #[test]
    fn constant_resolution_uses_requested_csharp2_dialect() {
        check_constant_resolution_dialect(LanguageVersion::CSharp2);
    }

    #[test]
    fn inherited_nested_type_signatures_use_the_linked_base_classes() {
        for (source, namespace, name, expected) in [
            ("class Reader { static Derived.Inner Read() { return null; } } \
              class Derived : Root { } class Root { public class Inner { } }",
             "", "Reader", "Root.Inner"),
            ("class Base { } namespace N { class Reader { \
              static Child.Inner Read() { return null; } } class Child : Base { } \
              class Base { public class Inner { } } }",
             "N", "Reader", "N.Base.Inner"),
            ("class Hidden { } class Vault { protected class Hidden { } } \
              class Open : Vault { class Nest { static Hidden Read() { return null; } } }",
             "Open", "Nest", "Vault.Hidden"),
        ] {
            let unit = parse_compilation_unit(source).unit;
            let mut model = Model::new();
            collect_into(&mut model, &unit);
            let mut binder = Binder::with_model(model);
            qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
            let info = binder.model().get(namespace, name).expect("reader type");
            let method = info.methods.iter().find(|m| &*m.name == "Read").expect("reader method");
            assert_eq!(method.return_type.to_string(), expected, "{source}");
        }
    }

    #[test]
    fn inherited_nested_type_base_lists_keep_the_enclosing_inherited_identity() {
        let source = "interface IProtected { } class Open : Vault { \
            class Item : IProtected { } } class Vault { protected interface IProtected { } }";
        let unit = parse_compilation_unit(source).unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        let mut binder = Binder::with_model(model);
        qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
        let info = binder.model().get("Open", "Item").expect("nested type");
        assert_eq!(info.bases[0].to_string(), "Vault.IProtected");
    }

    #[test]
    fn inherited_nested_type_lexical_lookup_skips_inaccessible_members() {
        let source = "class Hidden { } class Vault { private class Hidden { } } \
            class Open : Vault { class Nest { static Hidden Read() { return null; } } }";
        let unit = parse_compilation_unit(source).unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        let mut binder = Binder::with_model(model);
        qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
        let info = binder.model().get("Open", "Nest").expect("nested type");
        assert_eq!(info.methods[0].return_type.to_string(), "Hidden");
        assert_eq!(sorted_codes(source), []);
    }

    #[test]
    fn inherited_nested_type_lookup_preserves_hiding_access_and_cycle_checks() {
        for source in [
            "class Root { protected class Hidden { } } class Derived : Root { } \
             class Reader { static object Read() { return new Derived.Hidden(); } }",
            "class Root { public class Inner { } } class Derived : Root { \
             private new class Inner { } } \
             class Reader { static object Read() { return new Derived.Inner(); } }",
        ] {
            assert!(sorted_codes(source).contains(&122), "{source}");
        }
        let hidden = "class Root { public class Inner { public class Leaf { } } } \
            class Derived : Root { public new class Inner { } } \
            class Reader { static Derived.Inner.Leaf Read() { return null; } }";
        assert!(!sorted_codes(hidden).is_empty());
        let cycle = "class A : B { } class B : A { } \
            class Reader { static A.Missing Read() { return null; } }";
        assert!(sorted_codes(cycle).contains(&146));
    }

    #[test]
    fn inherited_nested_type_lookup_does_not_import_nested_namespaces() {
        let source = "using N; namespace N.Inner { public class Item { } } \
            class Reader { static Inner.Item Read() { return null; } }";
        assert!(sorted_codes(source).contains(&246));
        let qualified = "using N; namespace N.Inner { public class Item { } } \
            class Reader { static N.Inner.Item Read() { return null; } }";
        assert_eq!(sorted_codes(qualified), []);
    }

    #[test]
    fn inherited_nested_type_signatures_bind_across_files_in_either_order() {
        let sources = [
            "namespace N { class Reader { static Base.Inner Accept(Child.Inner value) { return value; } } }",
            "class Base { } namespace N { class Child : Base { } }",
            "namespace N { class Base { public class Inner { } } }",
        ];
        for reverse in [false, true] {
            let mut ordered = sources;
            if reverse {
                ordered.reverse();
            }
            let diagnostics = codes_per_unit(&ordered);
            assert!(diagnostics.iter().all(Vec::is_empty), "{diagnostics:?}");
        }
    }

    #[test]
    fn inherited_nested_type_names_bind_in_signatures_and_construction() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in [
                "class Root { public class Inner { } } class Derived : Root { } \
                 class Reader { static Derived.Inner Read() { return new Derived.Inner(); } }",
                "namespace N { class Root { public class Inner { } } class Derived : Root { } } \
                 class Reader { static N.Derived.Inner Read() { return new N.Derived.Inner(); } }",
                "class Root { public class Middle { public class Leaf { } } } \
                 class Derived : Root { } class Reader { \
                 static Derived.Middle.Leaf Read() { return new Derived.Middle.Leaf(); } }",
            ] {
                assert_eq!(sorted_codes_at(source, version), [], "{version:?}: {source}");
            }
        }
    }

    #[test]
    fn inherited_nested_type_names_are_visible_inside_nested_declarations() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in [
                "class Vault { protected interface IProtected { } } \
                 class Open : Vault { class Item : IProtected { } \
                 public bool Works() { return new Item() is IProtected; } }",
                "class Vault { protected class Hidden { } } \
                 class Open : Vault { class Nested { \
                 static Hidden Read() { return new Hidden(); } } }",
            ] {
                assert_eq!(sorted_codes_at(source, version), [], "{version:?}: {source}");
            }
        }
    }

    #[test]
    fn global_using_alias_is_checked_in_the_global_namespace() {
        for directive in [
            "using Item = global::Inner.Beacon;",
            "using Scope = global::Inner;",
        ] {
            let source = alloc::format!(
                "namespace Inner {{ class Beacon {{ }} }} \
                 namespace Harbor {{ {directive} namespace Inner {{ class Marker {{ }} }} }}"
            );
            assert_eq!(sorted_codes(&source), [], "{source}");
        }
        let missing = "namespace Inner { class Marker { } } \
            namespace Harbor { using Item = global::Inner.Beacon; \
            namespace Inner { class Beacon { } } }";
        assert!(!sorted_codes(missing).is_empty(), "a nearer type cannot satisfy a global target");
    }

    #[test]
    fn namespace_alias_target_resolves_in_its_declaring_namespace() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in [
                "namespace Harbor { using Scope = Inner; \
                 namespace Inner { class Beacon { public const int Code = 29; } } \
                 class Reader { static int Read() { return Scope.Beacon.Code; } } }",
                "namespace Harbor { namespace Inner { class Beacon { } } \
                 namespace Deep { using Scope = Inner; \
                 class Reader { static Scope.Beacon Read() { return new Scope.Beacon(); } } } }",
                "namespace Harbor { using Item = Inner.Beacon; \
                 namespace Inner { class Beacon { } } \
                 class Reader { static Item Read() { return new Item(); } } }",
            ] {
                assert_eq!(sorted_codes_at(source, version), [], "{version:?}: {source}");
            }
            for source in [
                "namespace Inner { class Beacon { } } \
                 namespace Harbor { using Scope = Inner.Beacon; \
                 namespace Inner { class Marker { } } }",
                "namespace Inner.More { class Beacon { } } \
                 namespace Harbor { using Scope = Inner.More; class Inner { } }",
            ] {
                let unit = parse_compilation_unit(source).unit;
                let diagnostics = bind_compilation_unit_with_dialect(&unit, &[], false, version);
                assert!(diagnostics.iter().any(|d| d.severity() == lamella_syntax::diagnostic::Severity::Error),
                    "a nearer declaration must prevent outer fallback: {source}");
            }
        }
    }

    /// **A TYPE'S OWN ACCESSIBILITY IS ENFORCED AT A USE SITE (10.5.4), AND IT HAS TWO HALVES.**
    /// Naming a `private` nested type from outside its enclosing class is `CS0122` under csc, and so
    /// is naming ANY non-public type of a referenced assembly. The second half is undetectable
    /// unless `reference.rs` reads a `TypeDef`'s visibility bits: unread, every imported type
    /// arrives claiming to be public.
    ///
    ///
    /// `internal` is ACCESSIBLE in the same assembly, which is why those rows are clean rather than
    /// diagnosed: a rule that fired on every non-public type would pass the private rows and refuse
    /// every ordinary program.
    #[test]
    fn a_type_that_cannot_be_named_here_is_cs0122() {
        assert_eq!(
            sorted_codes(
                "class Outer { private class Buried { } } \
                 class P { static void M() { Outer.Buried b = null; } }"
            ),
            [122]
        );
        assert_eq!(
            sorted_codes(
                "namespace N { public class Outer { private class Buried { } } } \
                 namespace Q { class P { static void M() { N.Outer.Buried b = null; } } }"
            ),
            [122]
        );
        assert_eq!(
            sorted_codes(
                "namespace N { public class Outer { protected class Guarded { } } } \
                 namespace Q { class P { static void M() { N.Outer.Guarded g = null; } } }"
            ),
            [122]
        );

        assert_eq!(
            sorted_codes(
                "namespace N { internal class Hidden { } } \
                 namespace Q { class P { static void M() { N.Hidden h = null; } } }"
            ),
            [219]
        );
        assert_eq!(
            sorted_codes(
                "class Outer { private class Buried { } \
                 void M() { Outer.Buried b = null; if (b == null) { } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "namespace N { public class Outer { public class Shown { } } } \
                 namespace Q { class P { static void M() { N.Outer.Shown s = null; if (s == null) { } } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class Outer { protected class Guarded { } } \
                 class D : Outer { void M() { Outer.Guarded g = null; if (g == null) { } } }"
            ),
            []
        );
    }

    /// **A TYPE NAMED AS THE RECEIVER OF A MEMBER ACCESS IS NAMED TOO, AND SO IS A CONSTRUCTED
    /// ONE.** csc reports `CS0122` for each row below. The cross-assembly half, an `internal` type
    /// of a reference, is `lcsc`'s `internal_types_of_a_reference` test.
    #[test]
    fn a_type_named_in_an_expression_or_constructed_is_cs0122_too() {
        let outer = "namespace M { public class O { private class I \
                     { public static int X = 1; public const int K = 2; public static int Get() { return 3; } } } } ";
        for body in [
            "return M.O.I.X;",
            "return M.O.I.K;",
            "return M.O.I.Get();",
            "M.O.I.X += 1; return 0;",
        ] {
            assert_eq!(
                sorted_codes(&format!("{outer}class P {{ static int Go() {{ {body} }} }}")),
                [122],
                "{body}"
            );
        }
        let generic = "namespace M { public class O { private class I<V> { public static int X = 1; } } } ";
        for body in [
            "M.O.I<int> i = null; return i == null ? 0 : 1;",
            "return M.O.I<int>.X;",
        ] {
            assert_eq!(
                sorted_codes(&format!("{generic}class P {{ static int Go() {{ {body} }} }}")),
                [122],
                "{body}"
            );
        }

        assert_eq!(
            sorted_codes(
                "namespace M { public class O { private class I<V> { public static int X = 1; } \
                 private class J { public static int Y = 2; } \
                 static int Go() { M.O.I<int> i = null; return M.O.I<int>.X + M.O.J.Y + (i == null ? 0 : 1); } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "namespace M { public class O { protected class I<V> { public static int X = 1; } } } \
                 class D : M.O { static int Go() { M.O.I<int> i = null; return M.O.I<int>.X + (i == null ? 0 : 1); } }"
            ),
            []
        );
    }

    /// `+=` and `-=` on a member access bind the receiver once to ask whether the member is an
    /// event, and again with the whole target when it is not: what the receiver reports is
    /// reported once, as csc reports it.
    #[test]
    fn a_compound_assignment_reports_its_receiver_once() {
        for body in ["nope.F += 1;", "nope.F -= 1;", "nope.F *= 1;"] {
            assert_eq!(
                sorted_codes(&format!("class P {{ static void Go() {{ {body} }} }}")),
                [103],
                "{body}"
            );
        }
    }

    /// [`sorted_codes`] at the ISO-1 rung, for the rows whose subject IS that rung.
    ///
    fn sorted_codes_iso1(unit: &str) -> Vec<u16> {
        let unit = parse_compilation_unit(unit).unit;
        let mut codes: Vec<u16> =
            bind_compilation_unit_with_dialect(&unit, &[], false, LanguageVersion::CSharp1)
                .iter()
                .map(Diagnostic::code)
                .collect();
        codes.sort_unstable();
        codes
    }

    /// `using static` (13.5.4) imports a TYPE's directly declared static members and nested types.
    ///
    /// **THE ROWS THAT MATTER ARE THE ONES THAT MUST *NOT* RESOLVE**, because every "it compiles"
    /// row here also passes under a base-chain walk, an instance-member walk, or an
    /// accessibility-blind one. Forcing each of those three wrong designs in turn is what moved a
    /// row.
    #[test]
    fn using_static_imports_what_the_type_declares_and_nothing_else() {
        assert!(
            sorted_codes(
                "using static N1.A;                  namespace N1 { public class A { public static int F = 1;                                                  public class B { }                                                  public static int M() { return 2; } } }                  namespace N2 { class P { static int Go() { B b = null; return F + M() + (b == null ? 0 : 1); } } }"
            )
            .is_empty()
        );
        assert_eq!(
            sorted_codes(
                "using static N1.B;                  namespace N1 { public class A { public static int M() { return 1; } }                                 public class B : A { public static int M2() { return 2; } } }                  namespace N2 { class P { static int Go() { return M(); } } }"
            ),
            [103]
        );
        assert!(
            sorted_codes(
                "using static N1.B;                  namespace N1 { public class A { public static int M() { return 1; } }                                 public class B : A { public static int M2() { return 2; } } }                  namespace N2 { class P { static int Go() { return M2(); } } }"
            )
            .is_empty()
        );
        assert_eq!(
            sorted_codes(
                "using static N1.A;                  namespace N1 { public class A { public int F = 1; } }                  namespace N2 { class P { static int Go() { return F; } } }"
            ),
            [103]
        );
        assert_eq!(
            sorted_codes(
                "using static N1.A;                  namespace N1 { public class A { private static int F = 1;                                                  public static int Keep() { return F; } } }                  namespace N2 { class P { static int Go() { return F; } } }"
            ),
            [122]
        );
    }

    #[test]
    fn static_import_directive_checks_use_the_declaring_namespace() {
        assert_eq!(sorted_codes(
            "namespace Harbor { using static Inner.M; \
             namespace Inner { class M { public static int F() { return 2; } } } \
             class Reader { static int Read() { return F(); } } }"
        ), []);
        assert_eq!(sorted_codes(
            "namespace Harbor { using static Inner; namespace Inner { class M { } } }"
        ), [7007]);
        assert_eq!(sorted_codes(
            "namespace Harbor { using static Inner.M; using static global::Harbor.Inner.M; \
             namespace Inner { class M { } } }"
        ), [105]);
        for shadow in ["namespace Inner { class Other { } }", "class Inner { }"] {
            let source = alloc::format!(
                "namespace Inner {{ class M {{ }} }} \
                 namespace Harbor {{ using static Inner.M; {shadow} }}"
            );
            let unit = parse_compilation_unit(&source).unit;
            assert!(bind_compilation_unit(&unit).iter().any(|diagnostic|
                diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error),
                "a nearer first part must prevent global fallback: {source}");
        }
    }

    /// The directive names a `type_name`, and the scope it opens closes with its namespace body.
    #[test]
    fn using_static_names_a_type_and_is_scoped_to_its_block() {
        assert_eq!(
            sorted_codes("using static N1; namespace N1 { public class A { } } class P { }"),
            [7007]
        );
        assert_eq!(
            sorted_codes(
                "namespace N1 { public class A { public static int M() { return 1; } } }                  namespace N2 { using static N1.A; class Q { static int Go() { return M(); } } }                  namespace N3 { class P { static int Go() { return M(); } } }"
            ),
            [103]
        );
        assert_eq!(
            sorted_codes(
                "using static N1.A; using static N1.A;                  namespace N1 { public class A { public static int M() { return 1; } } }                  namespace N2 { class P { static int Go() { return M(); } } }"
            ),
            [105]
        );
        assert_eq!(
            sorted_codes(
                "using static N1.A; using static N1.B;                  namespace N1 { public class A { public static int M() { return 1; } }                                 public class B { public static int M() { return 2; } } }                  namespace N2 { class P { static int Go() { return M(); } } }"
            ),
            [121]
        );
        assert_eq!(
            sorted_codes(
                "using static N1.A; using static N1.B;                  namespace N1 { public class A { public static int F = 1; }                                 public class B { public static int F = 2; } }                  namespace N2 { class P { static int Go() { return F; } } }"
            ),
            [229]
        );
        assert!(
            sorted_codes(
                "using static N1.A; using static N1.B;                  namespace N1 { public class A { public static int F = 1; }                                 public class B { public static int F = 2; } }                  namespace N2 { class P { static int Go() { return 0; } } }"
            )
            .is_empty()
        );
    }

    /// A restricted type is `CS0610` and NOT also `CS8345`, although it satisfies both rules.
    ///
    ///
    /// The second row is the guard on the first: it holds the `CS8345` rule to still firing on a
    /// genuine `ref struct`, so a stand-down that went too far and silenced the rule outright
    /// cannot pass here.
    #[test]
    fn a_restricted_type_field_is_cs0610_alone_although_it_is_also_by_ref_like() {
        assert_eq!(
            sorted_codes(
                "namespace System { ref struct TypedReference { } } \
                 class C { static System.TypedReference f; }"
            ),
            [610]
        );
        assert_eq!(
            sorted_codes("ref struct R { } class C { static R f; }"),
            [8345]
        );
    }

    /// An auto-implemented property of a by-ref-like type is `CS8345` wherever a field of that
    /// type would be, because its backing field is one; and csc puts the diagnostic on the
    /// declaration's TYPE, once per declaration, a type's fields before its properties.
    ///
    #[test]
    fn a_by_ref_like_auto_property_is_cs8345_at_its_type_as_a_field_is() {
        let source = "ref struct R { } \
                      class C { R P { get; set; } static R Q { get; } R a, b; \
                      R B { get { return default(R); } } } \
                      ref struct S { R I { get; set; } static R T { get; set; } }";
        let unit = parse_compilation_unit(source).unit;
        let found: Vec<usize> = bind_compilation_unit(&unit)
            .iter()
            .filter(|d| d.code() == 8345)
            .map(|d| d.span.start as usize)
            .collect();
        let at = |text: &str, skip: usize| source.find(text).unwrap() + skip;
        assert_eq!(
            found,
            [
                at("R a, b", 0),
                at("R P {", 0),
                at("static R Q", 7),
                at("static R T", 7),
            ]
        );
    }

    /// A DECLARED delegate reaches the members it inherits, not only the `Invoke` it declares.
    ///
    /// The delegate path set no base at all, so `GetType`, `ToString`, `Equals` and `GetHashCode`
    /// were each `CS1061` on a delegate declared in source while `Invoke` resolved -- everything it
    /// declares reachable and everything it inherits missing. An IMPORTED delegate was unaffected,
    /// its base arriving in metadata, so `System.Action` worked in the same compilation that
    /// refused the delegate declared beside it. That asymmetry is why no corpus program caught it:
    /// the corpus reaches for `System.Action` far more often than it declares a delegate and then
    /// asks it a question.
    ///
    /// The base member here is a made-up `Tag` rather than `GetType`, so the test asserts the
    /// LOOKUP WALKED rather than that some name happened to resolve -- there is no second route to
    /// a method that exists nowhere else.
    #[test]
    fn a_declared_delegate_inherits_through_system_multicast_delegate() {
        let corlib = "namespace System { public class MulticastDelegate { public int Tag() { return 1; } } } ";
        assert_eq!(
            sorted_codes(&alloc::format!(
                "{corlib}delegate int D(int v); \
                 class P {{ static int F(int v) {{ return v; }} \
                 static int M() {{ D d = new D(F); return d.Tag(); }} }}"
            )),
            []
        );
        assert_eq!(
            sorted_codes(&alloc::format!(
                "{corlib}delegate int D(int v); \
                 class P {{ static int F(int v) {{ return v; }} \
                 static int M() {{ D d = new D(F); return d.Invoke(3); }} }}"
            )),
            []
        );
        assert_eq!(
            sorted_codes(&alloc::format!("{corlib}delegate int D(int v); class Q : D {{ }}")),
            [509]
        );
    }

    /// The declarations the `global using` tests name, a unit of their own: two namespaces with a
    /// type `T` each, a static member to import, a nested namespace and an empty one.
    const GLOBAL_USING_LIBRARY: &str = "namespace N1 { public class A { public static int F = 1; } \
        public class T { public static int M() { return 1; } } } \
        namespace N2 { public class T { public static int M() { return 2; } } public class B { } } \
        namespace N1.Inner { public class C { } } namespace Empty { }";

    /// Each unit's diagnostics as `(code, offset)` pairs, the units bound as ONE compilation in the
    /// order given.
    fn codes_per_unit(sources: &[&str]) -> Vec<Vec<(u16, usize)>> {
        let units: Vec<CompilationUnit> =
            sources.iter().map(|source| parse_compilation_unit(source).unit).collect();
        bind_compilation_units_with_references(&units, &[])
            .iter()
            .map(|diagnostics| {
                diagnostics.iter().map(|d| (d.code(), d.span.start as usize)).collect()
            })
            .collect()
    }

    /// A `global using` directive of each kind is in scope in every unit of the compilation --
    /// in a unit that writes none, and inside its namespaces -- and nowhere when it is not written.
    #[test]
    fn a_global_using_is_in_scope_in_every_unit() {
        let program = "class P { static int Go() { AB b = null; T t = null; \
                       return F + (b == null ? 0 : 1) + (t == null ? 0 : 1); } }";
        let nested = "namespace Z { class Q { static int Go() { return F + T.M(); } } }";
        let globals = "global using N1; global using static N1.A; global using AB = N2.B;";
        let bound = codes_per_unit(&[globals, GLOBAL_USING_LIBRARY, program, nested]);
        assert!(bound.iter().all(Vec::is_empty), "{bound:?}");
        let bound = codes_per_unit(&["", GLOBAL_USING_LIBRARY, program, nested]);
        assert!(!bound[2].is_empty() && !bound[3].is_empty(), "{bound:?}");
    }

    /// A global directive stands beside a file's own at the same level, as one list: a type both
    /// import by one name is ambiguous, CS0104, whichever file wrote the global one.
    #[test]
    fn a_global_using_and_a_files_own_are_one_level() {
        let program = "using N2; class P { static int Go() { return T.M(); } }";
        let bound = codes_per_unit(&["global using N1;", GLOBAL_USING_LIBRARY, program]);
        assert_eq!(bound[2], [(104, program.find("T.M").unwrap())], "{bound:?}");
    }

    /// The repeats csc reports, where it reports them (each measured): a second global alias of one
    /// name is CS1537 in the unit that wrote it second; a file's own alias of a global alias's name
    /// is CS1537 at the file's, whichever file comes first; a namespace or a type imported twice by
    /// one FILE's list -- its global directives, then its own -- is the warning CS0105, and across
    /// files it is nothing.
    #[test]
    fn a_repeated_directive_is_reported_where_csc_reports_it() {
        let lib = GLOBAL_USING_LIBRARY;
        let second = "global using X = N2.B;";
        assert_eq!(
            codes_per_unit(&[second, lib, second])[2],
            [(1537, second.find('X').unwrap())]
        );
        let own = "using X = N2.B; class Q { }";
        assert_eq!(codes_per_unit(&[second, lib, own])[2], [(1537, own.find('X').unwrap())]);
        assert_eq!(codes_per_unit(&[own, lib, second])[0], [(1537, own.find('X').unwrap())]);
        let twice = "global using N1; global using static N1.A; using N1; using static N1.A;";
        assert_eq!(
            codes_per_unit(&[twice, lib])[0],
            [(105, twice.find("N1; using static").unwrap()), (105, twice.rfind("N1.A").unwrap())]
        );
        let block = "namespace Z { using N1; using N1; }";
        assert_eq!(codes_per_unit(&[block, lib])[0], [(105, block.rfind("N1").unwrap())]);
        let third = "global using N1; using N1; class Q { }";
        let bound = codes_per_unit(&["global using N1;", lib, third]);
        assert_eq!(bound[2], [(105, third.rfind("N1").unwrap())], "the file's own list repeats: {bound:?}");
        let bound = codes_per_unit(&["global using N1;", lib, "using N1; class Q { }"]);
        assert!(bound.iter().all(Vec::is_empty), "across files a repeat is nothing: {bound:?}");
    }

    /// A namespace directive, ordinary or global, has to name a namespace, and csc's codes say
    /// what it names instead, at csc's positions (each measured): nothing at all is CS0246 at the
    /// name, nothing after `global::` CS0400 at the part, nothing inside a namespace CS0234 at the
    /// part, and a type CS0138 at the name. An empty namespace is a namespace, and a first name is
    /// looked up from the body the directive is written in outward (16.3.2).
    #[test]
    fn a_namespace_directive_names_a_namespace() {
        let lib = GLOBAL_USING_LIBRARY;
        let rows: &[(&str, u16, &str)] = &[
            ("using Nope; class Q { }", 246, "Nope"),
            ("global using Nope; class Q { }", 246, "Nope"),
            ("using N1.Nope; class Q { }", 234, "Nope"),
            ("using global::Nope; class Q { }", 400, "Nope"),
            ("using N1.A; class Q { }", 138, "N1.A"),
            ("global using N1.A; class Q { }", 138, "N1.A"),
        ];
        for (source, code, at) in rows {
            assert_eq!(
                codes_per_unit(&[source, lib])[0],
                [(*code, source.find(at).unwrap())],
                "{source}"
            );
        }
        for clean in [
            "using N1.Inner; using Empty; using global::N1; class Q { }",
            "namespace N1 { using Inner; class Q { } }",
            "namespace N1.Inner { using Inner; class Q { } }",
        ] {
            assert!(codes_per_unit(&[clean, lib]).iter().all(Vec::is_empty), "{clean}");
        }
    }

    fn sorted_codes(unit: &str) -> Vec<u16> {
        let unit = parse_compilation_unit(unit).unit;
        let mut codes: Vec<u16> = bind_compilation_unit(&unit)
            .iter()
            .map(Diagnostic::code)
            .collect();
        codes.sort_unstable();
        codes
    }

    /// Like [`sorted_codes`], but compiling `version` rather than the default dialect. Returns each
    /// diagnostic's namespace with its number, because under a selected dialect the two gate
    /// failures are told apart by the PREFIX and a bare `u16` would not distinguish `CS0001` from
    /// `LAM0001`.
    fn sorted_codes_at(unit: &str, version: LanguageVersion) -> Vec<(CodeNamespace, u16)> {
        let unit = parse_compilation_unit(unit).unit;
        let mut codes: Vec<(CodeNamespace, u16)> =
            bind_compilation_unit_with_dialect(&unit, &[], false, version)
                .iter()
                .map(|d| (d.namespace(), d.code()))
                .collect();
        codes.sort_unstable_by_key(|&(_, code)| code);
        codes
    }

    /// Like [`sorted_codes_at`], but PARSING under `version` as well as binding under it.
    ///
    /// **The two are not interchangeable and one feature proves it: `required` is a CONTEXTUAL
    /// modifier, so whether the word is a modifier at all is decided by the PARSER's dialect.**
    /// Parsed at the default version, `public required static int S;` is not a required member at
    /// any binding dialect -- the word is read as a type name. A test that parsed by default and
    /// bound at 11 would be asserting against a program the compiler never sees.
    fn sorted_codes_parsed_at(unit: &str, version: LanguageVersion) -> Vec<(CodeNamespace, u16)> {
        let options = lamella_syntax::lexer::LexOptions {
            version,
            ..lamella_syntax::lexer::LexOptions::default()
        };
        let unit = lamella_syntax::parser::parse_compilation_unit_with(unit, options).unit;
        let mut codes: Vec<(CodeNamespace, u16)> =
            bind_compilation_unit_with_dialect(&unit, &[], false, version)
                .iter()
                .map(|d| (d.namespace(), d.code()))
                .collect();
        codes.sort_unstable_by_key(|&(_, code)| code);
        codes
    }

    ///
    #[test]
    fn an_accessor_carries_its_own_accessibility_under_the_property_s() {
        use crate::diagnostic::CodeNamespace;
        let v2 = LanguageVersion::CSharp2;
        let clean: Vec<(CodeNamespace, u16)> = Vec::new();
        let property = |property: &str, accessor: &str| {
            alloc::format!(
                "public class C {{ int f; {property} int P {{ get {{ return f; }} \
                 {accessor} set {{ f = value; }} }} }}"
            )
        };
        for (declared, accessor) in [
            ("public", "private"),
            ("public", "protected"),
            ("public", "internal"),
            ("protected internal", "protected"),
        ] {
            assert_eq!(
                sorted_codes_parsed_at(&property(declared, accessor), v2),
                clean,
                "{accessor} under {declared} narrows and is legal"
            );
        }
        assert_eq!(
            sorted_codes_parsed_at(&property("protected", "internal"), v2),
            [(CodeNamespace::Cs, 273)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&property("internal", "protected"), v2),
            [(CodeNamespace::Cs, 273)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&property("public", "public"), v2),
            [(CodeNamespace::Cs, 273)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&property("private", "public"), v2),
            [(CodeNamespace::Cs, 273)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { int f; public int P { private get { return f; } \
                 protected set { f = value; } } }",
                v2
            ),
            [(CodeNamespace::Cs, 274)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { int f; public int P { private get { return f; } } }",
                v2
            ),
            [(CodeNamespace::Cs, 276)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public interface I { int P { get; private set; } }", v2),
            [(CodeNamespace::Cs, 442)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public interface I { int P { get; set; } } \
                 public class C : I { int f; int I.P { get { return f; } \
                 private set { f = value; } } }",
                v2
            ),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class B { public abstract int P { get; protected set; } } \
                 public class D : B { int f; public override int P { get { return f; } \
                 protected set { f = value; } } }",
                v2
            ),
            clean,
            "matching the base accessor is legal"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class B { public abstract int P { get; protected set; } } \
                 public class D : B { int f; public override int P { get { return f; } \
                 set { f = value; } } }",
                v2
            ),
            [(CodeNamespace::Cs, 507)],
            "an override that omits the base's modifier WIDENS the accessor"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class B { public abstract int P { get; set; } } \
                 public class D : B { int f; public override int P { get { return f; } \
                 private set { f = value; } } }",
                v2
            ),
            [(CodeNamespace::Cs, 507)],
            "and one that adds a modifier NARROWS it"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { int f; public int P { get { return f; } set { f = value; } } }",
                v2
            ),
            clean
        );
    }

    #[test]
    fn an_exception_filter_is_a_condition_on_the_clause_and_not_a_statement_in_it() {
        use crate::diagnostic::CodeNamespace;
        let v6 = LanguageVersion::CSharp6;
        let clean: Vec<(CodeNamespace, u16)> = Vec::new();
        let program = |body: &str| {
            alloc::format!(
                "namespace System {{ public class Exception {{ public string Message; }} }} \
                 public class C {{ static int n; static void Use() {{ n = n + 1; }} \
                 public void M() {{ {body} }} }}"
            )
        };
        for body in [
            "try { } catch (System.Exception e) when (e.Message != null) { }",
            "try { } catch (System.Exception) when (n > 0) { }",
            "try { } catch when (n > 0) { }",
        ] {
            assert_eq!(sorted_codes_parsed_at(&program(body), v6), clean, "{body}");
        }
        assert_eq!(
            sorted_codes_parsed_at(&program("try { } catch when (n > 0) { } catch { }"), v6),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at(&program("try { } catch { } catch (System.Exception) { }"), v6),
            [(CodeNamespace::Cs, 1017)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&program("try { } catch (System.Exception) when (n) { }"), v6),
            [(CodeNamespace::Cs, 29)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&program("try { } catch (System.Exception) when (true) { }"), v6),
            [(CodeNamespace::Cs, 7095)]
        );
        assert_eq!(
            sorted_codes_parsed_at(&program("try { } catch (System.Exception) when (false) { }"), v6),
            [(CodeNamespace::Cs, 8360)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &program("int x; try { x = 1; } catch (System.Exception) when (x > 0) { }"),
                v6
            ),
            [(CodeNamespace::Cs, 165)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "namespace System { public class Exception { } } \
                 public class C { static int n = 5; \
                 public void M() { try { } catch (System.Exception) when (n > 0) { } } }",
                v6
            ),
            clean,
            "a field read only from a filter is still a read (CS0414)"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &program("int y = 3; try { } catch (System.Exception) when (y > 0) { }"),
                v6
            ),
            clean,
            "a local read only from a filter is still a read (CS0219)"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &program("try { } catch (System.Exception when) { n = when.Message.Length; }"),
                v6
            ),
            clean
        );
    }

    #[test]
    fn where_an_auto_property_initializer_may_be_written_and_where_it_may_be_assigned() {
        use crate::diagnostic::CodeNamespace;
        let v6 = LanguageVersion::CSharp6;
        let clean: Vec<(CodeNamespace, u16)> = Vec::new();
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int P { get; set; } = 5; }", v6),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int P { get; } = 5; }", v6),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class C { public abstract int P { get; set; } = 5; }",
                v6
            ),
            [(CodeNamespace::Cs, 8050)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public int P { get { return 1; } } = 5; }",
                v6
            ),
            [(CodeNamespace::Cs, 8050)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public interface I { int P { get; set; } = 5; }", v6),
            [(CodeNamespace::Cs, 8053)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public int F = 1; public int P { get; set; } = F; }",
                v6
            ),
            [(CodeNamespace::Cs, 236)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public int F = 1; public int P { get; set; } = this.F; }",
                v6
            ),
            [(CodeNamespace::Cs, 27)]
        );
        for source in [
            "public class C { public int P { get; } public void M() { P = 9; } }",
            "public class C { public int P { get; } public C(C o) { o.P = 9; } }",
            "public class B { public int P { get; } } public class D : B { public D() { P = 9; } }",
            "public class C { public static int P { get; } public C() { P = 9; } }",
            "public class C { public int P { get { return 1; } } public C() { P = 9; } }",
        ] {
            assert_eq!(
                sorted_codes_parsed_at(source, v6),
                [(CodeNamespace::Cs, 200)],
                "{source}"
            );
        }
        for source in [
            "public class C { public int P { get; } public C() { P = 9; } }",
            "public class C { public int P { get; } public C() { this.P = 9; } }",
            "public class C { public static int P { get; } static C() { P = 9; } }",
        ] {
            assert_eq!(sorted_codes_parsed_at(source, v6), clean, "{source}");
        }
    }

    #[test]
    fn a_bodyless_accessor_is_an_auto_property_only_in_the_shape_that_is_one() {
        use crate::diagnostic::CodeNamespace;
        let v3 = LanguageVersion::CSharp3;
        let clean: Vec<(CodeNamespace, u16)> = Vec::new();
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int P { get; set; } }", v3),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int P { get; } }", v3),
            [(CodeNamespace::Cs, 8024)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int P { set; } }", v3),
            [(CodeNamespace::Cs, 8051)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { int f; public int P { get; set { f = value; } } }",
                v3
            ),
            [(CodeNamespace::Cs, 501)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public int this[int i] { get; set; } }", v3),
            [(CodeNamespace::Cs, 501), (CodeNamespace::Cs, 501)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class C { public abstract int P { get; set; } }",
                v3
            ),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public interface I { int P { get; set; } }", v3),
            clean
        );
    }

    #[test]
    fn null_coalescing_types_its_result_from_the_operand_conversions() {
        use crate::diagnostic::CodeNamespace;
        let v2 = LanguageVersion::CSharp2;
        let clean: Vec<(CodeNamespace, u16)> = Vec::new();
        assert_eq!(
            sorted_codes_parsed_at("public class P { public string Go(string s) { return s ?? \"x\"; } }", v2),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public class P { public object Go(int n) { object o = null; return o ?? n; } }", v2),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public class P { public object Go(string s) { return s ?? new object(); } }", v2),
            clean
        );
        assert_eq!(
            sorted_codes_parsed_at("public class P { public string Go(object o) { return o ?? \"x\"; } }", v2),
            [(CodeNamespace::Cs, 266)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class P { public int Go(int a) { return a ?? 2; } }", v2),
            [(CodeNamespace::Cs, 19)]
        );
    }

    /// A member's legality is not a property of WHERE it is declared, so the nested walk must not make
    /// it one: a walk that recursed into nested TYPE declarations only would leave a nested delegate
    /// and a nested enum with no validation at all while the identical declaration one scope out was
    /// reported. An `abstract` delegate or enum is CS0106 at either depth, and the legal spellings
    /// pass at both, because a walk that reported everywhere would pass the illegal half alone.
    #[test]
    fn a_nested_delegate_and_a_nested_enum_are_validated_like_top_level_ones() {
        assert_eq!(sorted_codes("public abstract delegate void D();"), [106]);
        assert_eq!(sorted_codes("class C { public abstract delegate void D(); }"), [106]);
        assert_eq!(sorted_codes("public abstract enum E { A }"), [106]);
        assert_eq!(sorted_codes("class C { public abstract enum E { A } }"), [106]);
        assert_eq!(sorted_codes("public delegate void D();"), []);
        assert_eq!(sorted_codes("class C { public delegate void D(); }"), []);
        assert_eq!(sorted_codes("public enum E { A }"), []);
        assert_eq!(sorted_codes("class C { public enum E { A } }"), []);
    }

    #[test]
    fn an_async_method_binds_clean_at_a_dialect_that_permits_it() {
        use crate::diagnostic::CodeNamespace;
        let v4 = LanguageVersion::CSharp4;
        let v5 = LanguageVersion::CSharp5;

        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public object x; public async void M() { await this.x; } }",
                v5
            ),
            [(CodeNamespace::Cs, 1061)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public async void M() { } }", v4),
            []
        );
    }

    #[test]
    fn async_is_cs0106_on_everything_that_is_not_a_method() {
        use crate::diagnostic::CodeNamespace;
        let v5 = LanguageVersion::CSharp5;

        assert_eq!(
            sorted_codes_parsed_at("public class C { async int f; }", v5),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { async int P { get { return 1; } } }", v5),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { async delegate void D(); }", v5),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public delegate void H(); public class C { async event H E; }",
                v5
            ),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public async class D { }", v5),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { async class D { } }", v5),
            [(CodeNamespace::Cs, 106)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public async void M() { } }", v5),
            []
        );
    }

    /// The corlib shapes the async rows bind against, declared IN-PROGRAM because these tests
    /// bind with no references: the non-generic `Task`, the two completion interfaces, and
    /// `Action`. Shaped like the real corlib's (`Task.GetAwaiter()` returning a struct awaiter
    /// that implements `ICriticalNotifyCompletion`, which INHERITS `INotifyCompletion` -- the
    /// inheritance is load-bearing: 12.8.8.2 asks for `INotifyCompletion` and the corlib's `TaskAwaiter`
    /// only names the critical one).
    const ASYNC_WORLD: &str = "
        namespace System { public delegate void Action(); }
        namespace System.Runtime.CompilerServices {
            public interface INotifyCompletion { void OnCompleted(System.Action continuation); }
            public interface ICriticalNotifyCompletion : INotifyCompletion {
                void UnsafeOnCompleted(System.Action continuation);
            }
            public struct TaskAwaiter : ICriticalNotifyCompletion {
                public bool IsCompleted { get { return true; } }
                public void GetResult() { }
                public void OnCompleted(System.Action continuation) { }
                public void UnsafeOnCompleted(System.Action continuation) { }
            }
        }
        namespace System.Threading.Tasks {
            public class Task {
                public System.Runtime.CompilerServices.TaskAwaiter GetAwaiter() {
                    return new System.Runtime.CompilerServices.TaskAwaiter();
                }
            }
        }
    ";

    fn async_program(body: &str) -> String {
        let mut program = String::from(ASYNC_WORLD);
        program.push_str(body);
        program
    }

    #[test]
    fn an_async_method_checks_its_declaration_against_15_15_1() {
        use crate::diagnostic::CodeNamespace;
        let v5 = LanguageVersion::CSharp5;
        let lam = (CodeNamespace::Lam, 1);

        assert_eq!(
            sorted_codes_parsed_at("public class C { public async int M() { return 1; } }", v5),
            [(CodeNamespace::Cs, 1983)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class C { public async System.Threading.Tasks.Task M() { return 1; } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 1997)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class C { public async System.Threading.Tasks.Task M() { if (1 == 1) { return; } } }"
                ),
                v5
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class C { public async System.Threading.Tasks.Task M(ref int x) { } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 1988)]
        );
        assert_eq!(
            sorted_codes_parsed_at("public class C { public async void M() { return 1; } }", v5),
            [(CodeNamespace::Cs, 127)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program("public class C { public async System.Threading.Tasks.Task M<T>() { } }"),
                v5
            ),
            [lam]
        );
    }

    #[test]
    fn an_await_binds_the_awaiter_pattern_and_refuses_with_measured_codes() {
        use crate::diagnostic::CodeNamespace;
        let v5 = LanguageVersion::CSharp5;
        let lam = (CodeNamespace::Lam, 1);

        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class C { public async void M() { await new System.Threading.Tasks.Task(); } }"
                ),
                v5
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class W { public A GetAwaiter() { return new A(); } }
                     public class A : System.Runtime.CompilerServices.INotifyCompletion {
                         public bool IsCompleted { get { return true; } }
                         public void OnCompleted(System.Action continuation) { }
                         public int GetResult() { return 42; }
                     }
                     public class C { public async void M() { int x = await new W(); x = x + 1; } }"
                ),
                v5
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program("public class C { public async void M() { await 5; } }"),
                v5
            ),
            [(CodeNamespace::Cs, 1061)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class W { public static int GetAwaiter() { return 0; } }
                     public class C { public async void M() { await new W(); } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 1986)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class W { public A GetAwaiter() { return new A(); } }
                     public class A {
                         public bool IsCompleted { get { return true; } }
                         public void GetResult() { }
                     }
                     public class C { public async void M() { await new W(); } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 4027)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class W { public A GetAwaiter() { return new A(); } }
                     public class A : System.Runtime.CompilerServices.INotifyCompletion {
                         public void OnCompleted(System.Action continuation) { }
                         public void GetResult() { }
                     }
                     public class C { public async void M() { await new W(); } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 117)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class W { public A GetAwaiter() { return new A(); } }
                     public class A : System.Runtime.CompilerServices.INotifyCompletion {
                         public void OnCompleted(System.Action continuation) { }
                         public bool IsCompleted { get { return true; } }
                     }
                     public class C { public async void M() { await new W(); } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 117)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class C { public static void V() { } public async void M() { await V(); } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 4008)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program("public class C { public async void M() { await null; } }"),
                v5
            ),
            [(CodeNamespace::Cs, 4001)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public static object T() { return null; } public static void N() { await T(); } }",
                v5
            ),
            [(CodeNamespace::Cs, 1061)]
        );
    }

    #[test]
    fn an_await_refuses_the_measured_statement_contexts() {
        use crate::diagnostic::CodeNamespace;
        let v5 = LanguageVersion::CSharp5;
        let v6 = LanguageVersion::CSharp6;
        let lam = (CodeNamespace::Lam, 1);
        let task_await = "await new System.Threading.Tasks.Task();";

        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(&alloc::format!(
                    "public class C {{ public async void M() {{ try {{ }} catch {{ {task_await} }} }} }}"
                )),
                v5
            ),
            [(CodeNamespace::Cs, 1985)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(&alloc::format!(
                    "public class C {{ public async void M() {{ try {{ }} finally {{ {task_await} }} }} }}"
                )),
                v5
            ),
            [(CodeNamespace::Cs, 1984)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(&alloc::format!(
                    "public class C {{ public async void M() {{ object o = new object(); lock (o) {{ {task_await} }} }} }}"
                )),
                v5
            ),
            [(CodeNamespace::Cs, 1996)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(&alloc::format!(
                    "public class C {{ public async void M() {{ try {{ }} catch {{ {task_await} }} }} }}"
                )),
                v6
            ),
            [lam]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(&alloc::format!(
                    "public class C {{ public async void M() {{ try {{ {task_await} }} finally {{ }} }} }}"
                )),
                v5
            ),
            []
        );
    }

    #[test]
    fn an_async_entry_point_draws_the_measured_pair() {
        use crate::diagnostic::CodeNamespace;
        let v5 = LanguageVersion::CSharp5;
        let lam = (CodeNamespace::Lam, 1);

        assert_eq!(
            sorted_codes_parsed_at(
                "public class P { public static async void Main() { } }",
                v5
            ),
            [(CodeNamespace::Cs, 4009)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &async_program(
                    "public class P { public static async System.Threading.Tasks.Task Main() { } }"
                ),
                v5
            ),
            [(CodeNamespace::Cs, 8026)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class P { public static async void Main(int x) { } }",
                v5
            ),
            []
        );
    }

    #[test]
    fn a_type_parameter_is_a_type_inside_its_declaration_and_nowhere_else() {
        use crate::diagnostic::CodeNamespace;
        let v2 = LanguageVersion::CSharp2;

        assert_eq!(
            sorted_codes_parsed_at("public class Box<T> { public T Value; }", v2),
            []
        );

        assert_eq!(
            sorted_codes_parsed_at(
                "public class Box<T> { public T Value; } public class Other { public T Leaked; }",
                v2
            ),
            [(CodeNamespace::Cs, 246)]
        );

        assert_eq!(
            sorted_codes_parsed_at(
                "public class T { } public class Box<T> { public T Value; } public class After { public T Kept; }",
                v2
            ),
            []
        );
    }

    /// Every syntactic position a type reference can occupy, as a `{}`-substituted program
    /// fragment. Used by the use-site gate table below and by its control, which puts a
    /// NON-generic type through the identical list -- so a row that passes for the wrong reason
    /// (a binder that refuses every type, or one that never binds that position at all) fails the
    /// control instead of passing quietly.
    const TYPE_POSITIONS: &[(&str, &str)] = &[
        ("field", "class U {{ {0} f; }}"),
        ("static field", "class U {{ static {0} f; }}"),
        ("array field", "class U {{ {0}[] f; }}"),
        ("return type", "class U {{ {0} M() {{ return null; }} }}"),
        ("parameter", "class U {{ void M({0} p) {{ }} }}"),
        ("ref parameter", "class U {{ void M(ref {0} p) {{ }} }}"),
        ("local", "class U {{ void M() {{ {0} x; }} }}"),
        ("local with initializer", "class U {{ void M() {{ {0} x = null; }} }}"),
        ("property", "class U {{ {0} P {{ get {{ return null; }} }} }}"),
        ("indexer", "class U {{ {0} this[int i] {{ get {{ return null; }} }} }}"),
        ("indexer parameter", "class U {{ int this[{0} i] {{ get {{ return 0; }} }} }}"),
        ("base list", "class U : {0} {{ }}"),
        ("object creation", "class U {{ void M() {{ object o = new {0}(); }} }}"),
        ("array creation", "class U {{ void M() {{ object o = new {0}[2]; }} }}"),
        ("cast", "class U {{ void M(object o) {{ object x = ({0})o; }} }}"),
        ("is", "class U {{ void M(object o) {{ bool b = o is {0}; }} }}"),
        ("as", "class U {{ void M(object o) {{ object x = o as {0}; }} }}"),
        ("typeof", "class U {{ void M() {{ object t = typeof({0}); }} }}"),
        ("catch", "class U {{ void M() {{ try {{ }} catch ({0} e) {{ }} }} }}"),
        ("foreach", "class U {{ void M(object[] c) {{ foreach ({0} x in c) {{ }} }} }}"),
        ("delegate return", "delegate {0} D();"),
        ("delegate parameter", "delegate void D({0} p);"),
        ("operator parameter", "class U {{ public static bool operator !({0} a) {{ return false; }} }}"),
    ];

    /// Substitutes `ty` into a [`TYPE_POSITIONS`] template. (The templates double their braces so
    /// C#'s own braces survive; this is the only substitution they need.)
    fn at_position(template: &str, ty: &str) -> alloc::string::String {
        template.replace("{0}", ty).replace("{{", "{").replace("}}", "}")
    }

    /// How many times `source` draws the not-built refusal, and every code it drew.
    fn refusal_count(source: &str, version: LanguageVersion) -> (usize, Vec<(CodeNamespace, u16)>) {
        let codes = sorted_codes_parsed_at(source, version);
        let count = codes
            .iter()
            .filter(|&&(namespace, code)| namespace == CodeNamespace::Lam && code == 1)
            .count();
        (count, codes)
    }

    #[test]
    fn a_generic_use_is_accepted_in_every_position_a_type_can_appear() {
        let v2 = LanguageVersion::CSharp2;

        let mut refused = Vec::new();
        let mut wrong_message = Vec::new();
        let mut unbound = Vec::new();
        for (position, template) in TYPE_POSITIONS {
            let program = at_position(template, "Nope<int>");
            let (refusals, codes) = refusal_count(&program, v2);
            if refusals != 0 {
                refused.push(alloc::format!("{position}: {refusals} refusals, {codes:?}"));
            }
            if codes.contains(&(CodeNamespace::Cs, 8022)) {
                wrong_message.push(alloc::format!("{position}: {codes:?}"));
            }
            if !codes.contains(&(CodeNamespace::Cs, 246)) {
                unbound.push(alloc::format!("{position}: {codes:?}"));
            }
        }
        assert!(
            refused.is_empty(),
            "a constructed type must be ACCEPTED in every position: {refused:#?}"
        );
        assert_eq!(
            unbound,
            ["delegate return: []", "delegate parameter: []"],
            "the set of positions that never resolve their type has changed"
        );
        assert!(
            wrong_message.is_empty(),
            "a use site told a C# 2 compilation to raise its language version: {wrong_message:#?}"
        );
    }

    #[test]
    fn the_use_site_gate_fires_on_the_generic_use_and_not_on_the_position() {
        let v2 = LanguageVersion::CSharp2;

        let mut wrong = Vec::new();
        let mut unbound = Vec::new();
        for (position, template) in TYPE_POSITIONS {
            let program = at_position(template, "Nope");
            let (refusals, codes) = refusal_count(&program, v2);
            if refusals != 0 {
                wrong.push(alloc::format!("{position}: {codes:?}"));
            }
            if !codes.contains(&(CodeNamespace::Cs, 246)) {
                unbound.push(alloc::format!("{position}: {codes:?}"));
            }
        }
        assert!(wrong.is_empty(), "ordinary types drew a refusal: {wrong:#?}");
        assert_eq!(
            unbound,
            ["delegate return: []", "delegate parameter: []"],
            "the set of positions that never resolve their type has changed"
        );
    }

    #[test]
    fn a_declaration_phase_refusal_stops_the_body_from_being_bound() {
        let v2 = LanguageVersion::CSharp2;

        assert_eq!(
            sorted_codes_parsed_at("class U { void M() { Undeclared q; } }", v2),
            [(CodeNamespace::Cs, 246)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "class D { public int P { get; set; } } class U { void M() { Undeclared q; } }",
                v2
            ),
            [(CodeNamespace::Cs, 8023)]
        );
    }

    #[test]
    fn a_nested_or_array_generic_use_reports_once_and_not_once_per_level() {
        let v2 = LanguageVersion::CSharp2;
        let absences = |source: &str| {
            sorted_codes_parsed_at(source, v2)
                .into_iter()
                .filter(|&(namespace, code)| namespace == CodeNamespace::Cs && code == 246)
                .count()
        };

        assert_eq!(absences("class U { Nope<int> f; }"), 1);
        assert_eq!(absences("class U { Nope<int>[] f; }"), 1);
        assert_eq!(absences("class U { Nope<int>[][] f; }"), 1);
        assert_eq!(absences("class U { Nope<Nope<int>> f; }"), 2);
        assert_eq!(absences("class U { Nope<int> f; Nope<int> g; }"), 2);
        assert_eq!(
            absences("public class Box<T> { } class U { Box<int> f; Box<int>[] g; Box<Box<int>> h; }"),
            0
        );
    }

    #[test]
    fn a_nested_type_argument_list_closes_on_a_right_shift_token() {
        let v2 = LanguageVersion::CSharp2;

        let absences = |source: &str| {
            sorted_codes_parsed_at(source, v2)
                .into_iter()
                .filter(|&(namespace, code)| namespace == CodeNamespace::Cs && code == 246)
                .count()
        };
        assert_eq!(absences("class U { Nope<Nope<int>> f; }"), 2);
        assert_eq!(absences("class U { Nope<Nope<Nope<int>>> f; }"), 3);
        assert_eq!(absences("class U { Nope<int, Nope<int>> f; }"), 2);
        assert_eq!(
            absences("public class Box<T> { } public class Two<A,B> { } class U { Box<Box<int>> f; Two<int, Box<int>> g; }"),
            0
        );
    }

    #[test]
    fn a_right_shift_in_an_expression_survives_the_declaration_speculation() {
        let v2 = LanguageVersion::CSharp2;

        assert_eq!(
            sorted_codes_parsed_at(
                "class U { void M() { int a = 1, b = 8, c = 2; bool x = a<b>>c; } }",
                v2
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "class U { void M() { int a = 1, b = 8, c = 2; bool x = a < (b >> c); } }",
                v2
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "class U { void M() { int a = 1, b = 8, c = 2; int x = a<b>>c; } }",
                v2
            ),
            [(CodeNamespace::Cs, 29)]
        );
    }

    #[test]
    fn a_generic_declaration_is_accepted_where_permitted_and_refused_below() {
        let v2 = LanguageVersion::CSharp2;

        assert_eq!(sorted_codes_parsed_at("public class C<T> { }", v2), []);
        assert_eq!(
            sorted_codes_parsed_at("public class E { public int M<T>(int x) { return x; } }", v2),
            []
        );

        assert_eq!(
            sorted_codes_parsed_at("public class C<T> { }", LanguageVersion::CSharp1),
            []
        );

        assert_eq!(sorted_codes_parsed_at("public class C { }", v2), []);
        assert_eq!(
            sorted_codes_parsed_at("public class E { public int M(int x) { return x; } }", v2),
            []
        );
    }

    #[test]
    fn an_object_initializer_binds_its_members_against_the_type_being_created() {
        let v3 = LanguageVersion::CSharp3;

        assert_eq!(
            sorted_codes_at(
                "public class C { static C M(){ return new C { Nope = 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 117)]
        );
        assert_eq!(
            sorted_codes_at(
                "public class C { public readonly int F; static C M(){ return new C { F = 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 191)]
        );
        assert_eq!(
            sorted_codes_at(
                "public class C { public int P { get { return 1; } } \
                 static C M(){ return new C { P = 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 200)]
        );
        assert_eq!(
            sorted_codes_at(
                "public class C { public static int F; static C M(){ return new C { F = 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 1914)]
        );
        assert_eq!(
            sorted_codes_at(
                "public class C { public int F; static C M(){ return new C { F = \"s\" }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 29)]
        );

        assert_eq!(
            sorted_codes_at(
                "public class C { public int F; static C M(){ return new C { F = 1 }; } }",
                v3
            ),
            []
        );
    }

    #[test]
    fn a_collection_initializer_needs_both_the_interface_and_the_method() {
        let v3 = LanguageVersion::CSharp3;

        assert_eq!(
            sorted_codes_at(
                "public class C { public void Add(int x){} static C M(){ return new C { 1, 2 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 1922)]
        );
        assert_eq!(
            sorted_codes_at(
                "public interface IEnumerable { } \
                 public class C : IEnumerable { static C M(){ return new C { 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 1061)]
        );
        assert_eq!(
            sorted_codes_at(
                "public interface IEnumerable { } \
                 public class C : IEnumerable { public void Add(int x){} \
                 static C M(){ return new C { 1 }; } }",
                v3
            ),
            []
        );

        assert_eq!(
            sorted_codes_at(
                "public class C { public int GetEnumerator(){ return 0; } public void Add(int x){} \
                 static C M(){ return new C { 1 }; } }",
                v3
            ),
            [(CodeNamespace::Cs, 1922)]
        );
    }

    #[test]
    fn an_object_initializer_assigns_the_members_it_names() {
        let v3 = LanguageVersion::CSharp3;
        assert!(
            !sorted_codes_at(
                "class C { public int F; C M(){ return new C { F = 1 }; } }",
                v3
            )
            .iter()
            .any(|&(_, code)| code == 649),
            "an initialized field must not be reported never-assigned"
        );
        assert!(
            sorted_codes_at("class C { public int F; C M(){ return new C(); } }", v3)
                .iter()
                .any(|&(_, code)| code == 649),
            "the control must still report the field as never assigned"
        );

        assert_eq!(
            sorted_codes_at(
                "public class D { public int G; } \
                 public class C { public D F = new D(); \
                 static C M(){ return new C { F = { G = 1 } }; } }",
                v3
            ),
            []
        );
    }

    #[test]
    fn a_required_members_declaration_rules_are_csc_s() {
        let v11 = LanguageVersion::CSharp11;

        for source in [
            "public class C { public required void M() { } }",
            "public class C { public required static int S; }",
            "public class C { public required const int K = 1; }",
            "public class C { public required C() { } }",
            "public class C { public required int this[int i] { get { return 0; } set { } } }",
            "public delegate void H(); public class C { public required event H E; }",
            "public required class C { }",
        ] {
            assert!(
                sorted_codes_parsed_at(source, v11)
                    .iter()
                    .any(|&(_, code)| code == 106),
                "expected CS0106 for {source}"
            );
        }

        assert_eq!(
            sorted_codes_parsed_at("public class C { public required readonly int F; }", v11),
            [(CodeNamespace::Cs, 9034)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public required int P { get { return 0; } } }",
                v11
            ),
            [(CodeNamespace::Cs, 9034)]
        );

        for source in [
            "public class C { private required int F; }",
            "public class C { internal required int F; }",
            "public class C { protected required int F; }",
            "public class C { protected internal required int F; }",
            "internal class C { protected required int F; }",
            "public class Outer { protected class C { protected required int F; } }",
            "public class Outer { protected class C { internal required int F; } }",
        ] {
            assert!(
                sorted_codes_parsed_at(source, v11)
                    .iter()
                    .any(|&(_, code)| code == 9032),
                "expected CS9032 for {source}"
            );
        }

        assert_eq!(
            sorted_codes_parsed_at("public class C { public required int F; }", v11),
            []
        );
        for source in [
            "internal class C { internal required int F; }",
            "internal class C { public required int F; }",
        ] {
            assert!(
                !sorted_codes_parsed_at(source, v11)
                    .iter()
                    .any(|&(_, code)| code == 106 || (9030..=9036).contains(&code)),
                "expected no required-member diagnostic for {source}"
            );
        }
    }

    #[test]
    fn a_required_member_must_be_set_where_the_object_is_created() {
        let v11 = LanguageVersion::CSharp11;

        for source in [
            "public class C { public required int P; \
             static C M(){ return new C(); } }",
            "public class C { public required int P; public C() { P = 1; } \
             static C M(){ return new C(); } }",
            "public struct S { public required int P; } \
             public class U { static S M(){ return new S(); } }",
            "public class B { public required int P; } public class D : B { } \
             public class U { static D M(){ return new D { }; } }",
        ] {
            assert!(
                sorted_codes_parsed_at(source, v11)
                    .iter()
                    .any(|&(_, code)| code == 9035),
                "expected CS9035 for {source}"
            );
        }

        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public required int P; public required int Q; \
                 static C M(){ return new C { P = 1 }; } }",
                v11
            ),
            [(CodeNamespace::Cs, 9035)]
        );

        assert_eq!(
            sorted_codes_parsed_at(
                "public class D { public int G; } \
                 public class C { public required D F; \
                 static C M(){ return new C { F = { G = 1 } }; } }",
                v11
            ),
            [(CodeNamespace::Cs, 9036)]
        );

        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public required int P; static C M(){ return new C { P = 1 }; } }",
                v11
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class C { public int P; static C M(){ return new C(); } }",
                v11
            ),
            []
        );
    }

    #[test]
    fn sets_required_members_exempts_a_creation_and_an_abstract_type_reports_only_cs0144() {
        let v11 = LanguageVersion::CSharp11;
        let attribute = "namespace System { public class Attribute { } } \
                         namespace System.Diagnostics.CodeAnalysis { \
                         public class SetsRequiredMembersAttribute : Attribute { } } ";

        assert_eq!(
            sorted_codes_parsed_at(
                &format!(
                    "{attribute} public class C {{ public required int P; \
                     [System.Diagnostics.CodeAnalysis.SetsRequiredMembers] public C(int p) {{ P = p; }} \
                     static C M(){{ return new C(1); }} }}"
                ),
                v11
            ),
            []
        );

        assert_eq!(
            sorted_codes_parsed_at(
                &format!(
                    "{attribute} public class B {{ public required int P; }} \
                     public class D : B {{ \
                     [System.Diagnostics.CodeAnalysis.SetsRequiredMembers] public D() {{ P = 1; }} }} \
                     public class U {{ static D M(){{ return new D(); }} }}"
                ),
                v11
            ),
            []
        );

        assert!(
            sorted_codes_parsed_at(
                &format!(
                    "{attribute} public class C {{ public required int P; \
                     public C(int p) {{ P = p; }} \
                     static C M(){{ return new C(1); }} }}"
                ),
                v11
            )
            .iter()
            .any(|&(_, code)| code == 9035),
            "a constructor WITHOUT [SetsRequiredMembers] must still draw CS9035"
        );

        assert!(
            sorted_codes_parsed_at(
                &format!(
                    "{attribute} public class C {{ public required int P; \
                     public C() {{ }} \
                     [System.Diagnostics.CodeAnalysis.SetsRequiredMembers] public C(int p) {{ P = p; }} \
                     static C M(){{ return new C(); }} }}"
                ),
                v11
            )
            .iter()
            .any(|&(_, code)| code == 9035),
            "the exemption belongs to the chosen constructor, not to the type"
        );

        assert_eq!(
            sorted_codes_parsed_at(
                "public abstract class A { public required int P; } \
                 public class U { static object M(){ return new A(); } }",
                v11
            ),
            [(CodeNamespace::Cs, 144)]
        );
    }

    #[test]
    fn an_override_may_not_drop_required() {
        let v11 = LanguageVersion::CSharp11;
        assert!(
            sorted_codes_parsed_at(
                "public class B { public virtual required int P { get { return 0; } set { } } } \
                 public class D : B { public override int P { get { return 0; } set { } } }",
                v11
            )
            .iter()
            .any(|&(_, code)| code == 9030),
            "an override that drops `required` must draw CS9030"
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "public class B { public virtual required int P { get { return 0; } set { } } } \
                 public class D : B { public override required int P { get { return 0; } set { } } }",
                v11
            ),
            []
        );
    }

    #[test]
    fn a_selected_dialect_admits_what_it_permits_and_we_built() {
        const STATIC_CLASS: &str = "static class S { public static int F() { return 1; } }";
        const SWITCH_ON_BOOL: &str =
            "public class C { public int M(bool b) { switch (b) { default: return 0; } } }";

        assert_eq!(
            sorted_codes_at(STATIC_CLASS, LanguageVersion::CSharp1),
            [(CodeNamespace::Cs, 8022)]
        );
        assert_eq!(
            sorted_codes_at(SWITCH_ON_BOOL, LanguageVersion::CSharp1),
            [(CodeNamespace::Cs, 8022)]
        );

        assert_eq!(sorted_codes_at(STATIC_CLASS, LanguageVersion::CSharp2), []);
        // Even a switch with only a default label needs a governing type.
        // The list in ECMA-334 2nd ed 15.7.2, The switch statement, excludes
        // bool until the C# 4.0 spec, 8.7.2, The switch statement.
        for version in [LanguageVersion::CSharp2, LanguageVersion::CSharp3] {
            assert_eq!(sorted_codes_at(SWITCH_ON_BOOL, version), [(CodeNamespace::Cs, 151)]);
        }
        assert_eq!(sorted_codes_at(SWITCH_ON_BOOL, LanguageVersion::CSharp4), []);

        assert_eq!(sorted_codes_iso1(STATIC_CLASS), [8022]);
    }

    /// Like [`sorted_codes`], but scanned under the typedref knob so `__arglist` (and the
    /// other csc typed-reference operators) tokenize.
    fn sorted_codes_typedref(unit: &str) -> Vec<u16> {
        let options = lamella_syntax::lexer::LexOptions {
            typedref: true,
            ..lamella_syntax::lexer::LexOptions::default()
        };
        let unit = lamella_syntax::parser::parse_compilation_unit_with(unit, options).unit;
        let mut codes: Vec<u16> = bind_compilation_unit(&unit)
            .iter()
            .map(Diagnostic::code)
            .collect();
        codes.sort_unstable();
        codes
    }

    #[test]
    fn a_base_constructor_call_with_no_matching_constructor_is_reported() {
        assert_eq!(
            sorted_codes("class B { public B(int value) { } } class D : B { public D() { } }"),
            [7036]
        );
        assert_eq!(
            sorted_codes("class B { public B(int value) { } } class D : B { }"),
            [7036]
        );
        assert_eq!(
            sorted_codes("class B { public B(int value) { } } class D : B { public D() : base() { } }"),
            [7036]
        );
        assert_eq!(
            sorted_codes(
                "class B { public B(int a) { } public B(string s) { } } \
                 class D : B { public D() { } }"
            ),
            [1729]
        );
        assert!(sorted_codes("class B { public B() { } } class D : B { public D() { } }").is_empty());
        assert!(sorted_codes(
            "class B { public B(int value) { } } class D : B { public D() : base(1) { } }"
        )
        .is_empty());
        assert!(sorted_codes(
            "class B { public B(int value) { } } \
             class D : B { public D() : this(1) { } public D(int v) : base(v) { } }"
        )
        .is_empty());
    }

    #[test]
    fn too_few_arguments_with_one_candidate_names_the_parameter_cs7036() {
        assert_eq!(
            sorted_codes("class C { static void M(int a, string b) { } static void Go() { M(1); } }"),
            [7036]
        );
        assert_eq!(
            sorted_codes(
                "class C { static void M(int a) { } static void M(int a, string b) { } \
                 static void Go() { M(); } }"
            ),
            [1501]
        );
        assert_eq!(
            sorted_codes("class C { static void M(int a) { } static void Go() { M(1, 2); } }"),
            [1501]
        );
        assert_eq!(
            sorted_codes(
                "class B { public B(int value) { } } class C { static void Go() { B b = new B(); } }"
            ),
            [7036]
        );
    }

    #[test]
    fn a_modifier_the_parameter_does_not_take_is_cs1615() {
        assert_eq!(
            sorted_codes("class C { static void T(int x) { } static void M() { int v = 1; T(ref v); } }"),
            [1615]
        );
        assert_eq!(
            sorted_codes("class C { static void T(int x) { } static void M() { int v = 1; T(out v); } }"),
            [1615]
        );
        assert_eq!(
            sorted_codes("class C { static void T(ref int x) { } static void M() { int v = 1; T(v); } }"),
            [1620]
        );
        assert_eq!(
            sorted_codes("class C { static void T(int x) { } static void M() { string s = null; T(ref s); } }"),
            [1615]
        );
        assert_eq!(
            sorted_codes(
                "class C { static void T(int a, int b) { } \
                 static void M() { string s = null; int v = 1; T(v, ref s); } }"
            ),
            [1615]
        );
        assert_eq!(
            sorted_codes(
                "class C { static void T(ref int x) { } static void T(int y) { } \
                 static void M() { string s = null; T(ref s); } }"
            ),
            [1503]
        );
    }

    #[test]
    fn members_differing_only_by_ref_and_out_are_cs0663() {
        assert_eq!(
            sorted_codes("class C { static void T(ref int x) { } static void T(out int x) { x = 0; } }"),
            [663]
        );
        assert_eq!(
            sorted_codes("class C { static void T(out int x) { x = 0; } static void T(ref int x) { } }"),
            [663]
        );
        assert_eq!(
            sorted_codes("class C { public C(ref int x) { } public C(out int x) { x = 0; } }"),
            [663]
        );
        assert_eq!(
            sorted_codes("class C { static void T(ref int x) { } static void T(ref int y) { } }"),
            [111]
        );
        assert!(sorted_codes(
            "class C { static void T(ref int x) { } static void T(out string y) { y = null; } }"
        )
        .is_empty());
    }

    #[test]
    fn a_byref_argument_under_the_wrong_modifier_is_cs1620() {
        assert_eq!(
            sorted_codes("class C { static void T(ref int x) { } static void M() { int v = 1; T(out v); } }"),
            [1620]
        );
        assert_eq!(
            sorted_codes("class C { static void T(out int x) { x = 1; } static void M() { int v = 1; T(ref v); } }"),
            [1620]
        );
        assert_eq!(
            sorted_codes(
                "class C { static void T(ref int x) { } static void T(int x) { } \
                 static void M() { int v = 1; T(out v); } }"
            ),
            [1620]
        );
        assert!(sorted_codes(
            "class C { static void T(ref int x) { } static void T(int x) { } \
             static void M() { int v = 1; T(v); } }"
        )
        .is_empty());
        assert!(sorted_codes(
            "class C { static void T(ref int x) { } static void T(int x) { } \
             static void M() { int v = 1; T(ref v); } }"
        )
        .is_empty());
    }

    #[test]
    fn a_name_declared_twice_in_one_declaration_space_is_cs0102_or_cs0111() {
        assert_eq!(
            sorted_codes("class C { int P { get { return 0; } } int P() { return 0; } }"),
            [102]
        );
        assert_eq!(
            sorted_codes(
                "delegate void H(); \
                 class C { int E { get { return 0; } } event H E; }"
            ),
            [102]
        );
        assert_eq!(sorted_codes("class C { int F; int F; }"), [102]);
        assert_eq!(sorted_codes("enum E { A, A }"), [102]);
        assert_eq!(
            sorted_codes("class C { int P() { return 0; } int P { get { return 0; } } }"),
            [102]
        );
        assert_eq!(
            sorted_codes(
                "class C { int this[int i] { get { return i; } } \
                 int this[int i] { get { return i; } } }"
            ),
            [111]
        );
        assert_eq!(
            sorted_codes("class C { static void M(int value, int value) { } }"),
            [100]
        );
        assert_eq!(sorted_codes("delegate void H(int a, int a);"), [100]);

        for clean in [
            "class C { int M() { return 0; } int M(int i) { return i; } }",
            "class C { int this[int i] { get { return i; } } \
             int this[string s] { get { return 0; } } }",
            "class C { int P { get { return 0; } } int this[int i] { get { return i; } } }",
            "class C { public int F = 1; public int G = 2; static void M(int a, int b) { } }",
            "enum E { A, B }",
        ] {
            assert_eq!(sorted_codes(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    /// These need a `System.Attribute` / `System.IDisposable` to exist, so they run against a
    /// model carrying them -- which is what a real compilation has and what the harness now gives
    /// lcsc. Both rules are PROVEN-only, so a model without those types reports nothing.
    #[test]
    fn attribute_classes_and_using_resources_must_be_what_they_claim() {
        use crate::symbols::{Model, TypeInfo, TypeKind};
        fn bcl() -> Model {
            let mut model = Model::new();
            model.insert(TypeInfo::new("System", "Object", TypeKind::Class));
            model.insert(TypeInfo::new("System", "Attribute", TypeKind::Class));
            model.insert(TypeInfo::new("System", "IDisposable", TypeKind::Interface));
            model
        }
        let codes = |source: &str| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, bcl())
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("class NotOne { } [NotOne] class C { }"), [616]);
        assert_eq!(
            codes("class R { } class C { static void M(R r) { using (R x = r) { } } }"),
            [1674]
        );
        assert_eq!(
            codes("class A : System.Attribute { } [A, A] class C { }"),
            [579]
        );
        assert_eq!(
            codes(
                "class A : System.Attribute { } \
                 [A(C.V())] class C { public static int V() { return 1; } }"
            ),
            [1729]
        );
        assert_eq!(
            codes(
                "class A : System.Attribute { public A(int x) { } } [A(C.V())] class C { public static int V() { return 1; } }"
            ),
            [182]
        );

        assert_eq!(
            codes("class A : System.Attribute { } [A] class C { }"),
            []
        );
        assert_eq!(
            codes(
                "class R : System.IDisposable { public void Dispose() { } } \
                 class C { static void M(R r) { using (R x = r) { } } }"
            ),
            []
        );
    }

    #[test]
    fn an_undefined_type_in_declaration_position_is_cs0246() {
        assert_eq!(
            sorted_codes("abstract class C { public abstract Missing M(); }"),
            [246]
        );
        assert_eq!(
            sorted_codes("abstract class C { public abstract Missing P { get; } }"),
            [246]
        );
        assert_eq!(sorted_codes("class C : Missing { }"), [246]);
        assert_eq!(sorted_codes("using X = Missing.Type; class C { }"), [246]);
        assert_eq!(sorted_codes("class C { event Missing E; }"), [246]);

        for clean in [
            "class B { } class C { B M() { return null; } }",
            "class B { } class C { B P { get { return null; } } }",
            "class B { } class C : B { }",
            "delegate void H(); class C { public event H E; }",
        ] {
            assert_eq!(sorted_codes(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    #[test]
    fn constructor_chains_attributes_and_foreach_variables() {
        assert_eq!(sorted_codes("class C { public C(int v) : this(v) { } }"), [516]);
        assert_eq!(
            sorted_codes("class C { public C() : this(0) { } public C(int v) : this() { } }"),
            [768]
        );
        assert_eq!(
            sorted_codes(
                "class C { static void M(int[] vs) { foreach (int v in vs) { v = 1; } } }"
            ),
            [1656]
        );

        for clean in [
            "class C { public C() : this(0) { } public C(int v) { } }",
            "class C { static int M(int[] vs) { int t = 0; foreach (int v in vs) { t = v; } return t; } }",
        ] {
            assert_eq!(sorted_codes(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    #[test]
    fn a_thrown_type_parameter_can_have_an_exception_constraint() {
        let source = "namespace System { public class Exception { } } \
                      class C { void F<T>(T value) where T : System.Exception { throw value; } }";
        for version in [LanguageVersion::CSharp2, LanguageVersion::CSharp3, LanguageVersion::CSharp4] {
            assert_eq!(sorted_codes_parsed_at(source, version), [], "{version:?}");
        }
    }

    #[test]
    fn throwing_an_implicitly_convertible_value_depends_on_the_dialect() {
        let source = "namespace System { public class Exception { } } \
                      struct Notice { public static implicit operator System.Exception(Notice n) \
                      { return new System.Exception(); } } \
                      class E : System.Exception { } \
                      class C { void F(Notice n, E e) { throw n; } \
                      void G(Notice n) { throw (System.Exception)n; } \
                      void H(E e) { throw e; } }";
        for version in LanguageVersion::ALL_SELECTABLE {
            let expected: &[(CodeNamespace, u16)] = if version < LanguageVersion::CSharp5 {
                &[(CodeNamespace::Cs, 155)]
            } else {
                &[]
            };
            assert_eq!(sorted_codes_parsed_at(source, version), expected, "{version:?}");
        }
    }

    #[test]
    fn catch_variable_conflicts_with_an_enclosing_local() {
        use lamella_syntax::diagnostic::Severity;
        use lamella_syntax::lexer::LexOptions;
        use lamella_syntax::parser::parse_compilation_unit_with;

        let source = "namespace System { public class Exception { } } \
                      class C { void M(int parameter) { int local = 0; \
                      try { } catch (System.Exception /* name */ @local) { } \
                      try { } catch (System.Exception parameter) { } \
                      try { } catch (System.Exception sibling) { } \
                      try { } catch (System.Exception sibling) { } } }";
        let expected = ["@local", "parameter) { }"]
            .map(|name| (136, source.find(name).unwrap()));
        for version in [LanguageVersion::CSharp1, LanguageVersion::CSharp2] {
            let options = LexOptions { version, ..LexOptions::default() };
            let parsed = parse_compilation_unit_with(source, options);
            assert!(parsed.diagnostics.is_empty());
            let diagnostics = bind_compilation_unit_with_dialect(&parsed.unit, &[], false, version);
            let errors: Vec<_> = diagnostics.iter()
                .filter(|d| d.severity() == Severity::Error)
                .map(|d| (d.code(), d.span.start as usize))
                .collect();
            assert_eq!(errors, expected, "{version:?}");
        }
    }

    #[test]
    fn vector_initializer_elements_must_be_expressions() {
        use lamella_syntax::diagnostic::Severity;
        use lamella_syntax::lexer::LexOptions;
        use lamella_syntax::parser::parse_compilation_unit_with;

        let source = "class C { int[][] field = { { 1 } }; \
                      int[] M() { int[] a = { { 2 }, { 3 } }; return new int[] { { 4 } }; } \
                      int[] flat = { 1, 2 }; int[,] grid = { { 5, 6 }, { 7, 8 } }; \
                      int[][] jagged = { new int[] { 9 } }; }";
        let expected = ["{ 1 }", "{ 2 }", "{ 3 }", "{ 4 }"]
            .map(|element| (623, source.find(element).unwrap()));
        for version in LanguageVersion::ALL_SELECTABLE {
            let options = LexOptions { version, ..LexOptions::default() };
            let parsed = parse_compilation_unit_with(source, options);
            assert!(parsed.diagnostics.is_empty(), "{version:?}: {:?}", parsed.diagnostics);
            let diagnostics = bind_compilation_unit_with_dialect(&parsed.unit, &[], false, version);
            assert!(diagnostics.iter().all(|d| d.code() != 414), "{version:?}: {diagnostics:?}");
            let mut errors: Vec<_> = diagnostics.iter()
                .filter(|d| d.severity() == Severity::Error)
                .map(|d| (d.code(), d.span.start as usize))
                .collect();
            errors.sort_by_key(|&(_, start)| start);
            assert_eq!(errors, expected, "{version:?}");
        }
    }

    #[test]
    fn fixed_pointer_is_readonly_in_its_body() {
        use lamella_syntax::diagnostic::Severity;
        use lamella_syntax::lexer::LexOptions;
        use lamella_syntax::parser::parse_compilation_unit_with;

        for version in LanguageVersion::ALL_SELECTABLE {
            for (body, code) in [
                ("p = null;", Some(1656)),
                ("p += 1;", Some(1656)),
                ("++p;", Some(1656)),
                ("p--;", Some(1656)),
                ("Read(ref p);", Some(1657)),
                ("Set(out p);", Some(1657)),
                ("*p = 1; Read(ref *p);", None),
            ] {
                let source = alloc::format!(
                    "unsafe class C {{ static void Read(ref int x) {{}} static void Read(ref int* x) {{}} \
                     static void Set(out int* x) {{ x = null; }} void M(int[] a) {{ \
                     fixed (int* p = a) {{ {body} }} {{ int* p = null; p++; }} }} }}"
                );
                let options = LexOptions { version, ..LexOptions::default() };
                let parsed = parse_compilation_unit_with(&source, options);
                assert!(parsed.diagnostics.is_empty());
                let diagnostics = bind_compilation_unit_with_dialect(&parsed.unit, &[], false, version);
                let actual: Vec<_> = diagnostics.iter()
                    .filter(|d| d.severity() == Severity::Error)
                    .map(|d| (d.code(), d.span.start as usize))
                    .collect();
                let expected = code.map(|code| (code, source.find(body).unwrap() + body.find('p').unwrap()));
                assert_eq!(actual, expected.as_slice(), "{version:?}: {body}");
            }
        }
    }

    #[test]
    fn a_nested_function_parameter_can_shadow_a_fixed_pointer() {
        use lamella_syntax::diagnostic::Severity;
        use lamella_syntax::lexer::LexOptions;
        use lamella_syntax::parser::parse_compilation_unit_with;

        let source = "unsafe class C { delegate int D(int x); void M(int[] a) { \
                      fixed (int* p = a) { D f = p => ++p; int F(int p) { return ++p; } F(f(1)); } } }";
        for version in LanguageVersion::ALL_SELECTABLE {
            if version >= LanguageVersion::CSharp8 {
                let options = LexOptions { version, ..LexOptions::default() };
                let parsed = parse_compilation_unit_with(source, options);
                assert!(parsed.diagnostics.is_empty());
                let diagnostics = bind_compilation_unit_with_dialect(&parsed.unit, &[], false, version);
                let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity() == Severity::Error).collect();
                assert!(errors.is_empty(), "{version:?}: {errors:?}");
            }
        }
    }

    #[test]
    fn unsafe_statement_requires_the_option_at_each_keyword() {
        use lamella_syntax::lexer::LexOptions;
        use lamella_syntax::parser::parse_compilation_unit_with;

        let source = "class C { void M() { unsafe { unsafe { } } unsafe { } } }";
        let keywords: Vec<_> = source.match_indices("unsafe").map(|(i, _)| (227, i as u32)).collect();
        for version in LanguageVersion::ALL_SELECTABLE {
            let options = LexOptions { version, ..LexOptions::default() };
            let parsed = parse_compilation_unit_with(source, options);
            assert!(parsed.diagnostics.is_empty());
            for missing in [false, true] {
                let diagnostics = bind_compilation_unit_with_dialect(&parsed.unit, &[], missing, version);
                let mut locations: Vec<_> = diagnostics.iter().map(|d| (d.code(), d.span.start)).collect();
                locations.sort_unstable();
                let expected = if missing { keywords.as_slice() } else { &[] };
                assert_eq!(locations, expected, "{version}, unsafe option missing = {missing}");
            }
        }
    }

    #[test]
    fn unsafe_code_is_cs0227_only_when_the_driver_omitted_the_option() {
        use lamella_syntax::parser::parse_compilation_unit;
        let codes = |source: &str, unsafe_option_missing: bool| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = crate::bind_compilation_unit_with_references_and_options(
                &unit,
                &[],
                unsafe_option_missing,
            )
            .iter()
            .map(Diagnostic::code)
            .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("unsafe class C { }", true), [227]);
        assert_eq!(
            codes("class C { unsafe static void M() { } }", true),
            [227]
        );
        assert_eq!(codes("unsafe class C { }", false), []);
        assert_eq!(
            codes("class C { unsafe static void M() { } }", false),
            []
        );
        assert_eq!(codes("class C { static void M() { } }", true), []);
    }

    #[test]
    fn interface_and_operator_member_forms_that_are_not_csharp_1() {
        assert_eq!(
            sorted_codes_iso1("interface I { int M() { return 1; } }"),
            [8022]
        );
        assert_eq!(
            sorted_codes_iso1("interface I { int P { get { return 1; } } }"),
            [8022]
        );
        assert_eq!(sorted_codes_iso1("interface I { class N { } }"), [8022]);
        assert_eq!(sorted_codes_iso1("interface I { public int M(); }"), [8703]);
        assert_eq!(sorted_codes_iso1("struct S { public S() { } }"), [8022]);
        assert_eq!(
            sorted_codes_iso1(
                "class A { } class B { } \
                 class C { public static implicit operator A(B v) { return null; } }"
            ),
            [556]
        );
        assert_eq!(
            sorted_codes_iso1(
                "class C { static void M() { try { } catch { } catch { } } }"
            ),
            [1017]
        );
        assert_eq!(
            sorted_codes_iso1("class C { const int V = G(); static int G() { return 1; } }"),
            [133]
        );

        for clean in [
            "interface I { int M(); int P { get; } }",
            "struct S { public S(int v) { } }",
            "class A { public static implicit operator int(A v) { return 1; } }",
            "class C { static void M() { try { } catch { } } }",
            "class C { const int V = 1 + 2; }",
        ] {
            assert_eq!(sorted_codes_iso1(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    #[test]
    fn external_constructor_initializers_bind_arguments_and_targets() {
        for (source, expected) in [
            ("class B { public B(int n) { } } class D : B { public extern D() : base(Undefined()); }", 103),
            ("class B { public B(int n) { } } class D : B { public extern D() : base(\"bad\"); }", 1503),
            ("class B { public B(int n) { } } class D : B { public extern D() : base(); }", 7036),
            ("class B { private B(int n) { } } class D : B { public extern D() : base(1); }", 122),
            ("class D { public D(int n) { } public extern D() : this(\"bad\"); }", 1503),
        ] {
            let parsed = parse_compilation_unit(source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let diagnostics = bind_compilation_unit_with_dialect(
                &parsed.unit, &[], false, LanguageVersion::CSharp1,
            );
            assert!(diagnostics.iter().any(|d| d.code() == expected),
                "expected CS{expected:04} for {source}: {diagnostics:?}");
        }
    }

    #[test]
    fn external_constructor_initializers_accept_valid_explicit_chains() {
        for source in [
            "class B { protected B(int n) { } } class D : B { public extern D(int n) : base(n); }",
            "class D { private D(int n) { } public extern D() : this(1); }",
            "class B { public B(int n) { } } class D : B { public extern D(); }",
        ] {
            let parsed = parse_compilation_unit(source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let diagnostics = bind_compilation_unit_with_dialect(
                &parsed.unit, &[], false, LanguageVersion::CSharp1,
            );
            assert!(diagnostics.iter().all(|d| d.severity() != lamella_syntax::diagnostic::Severity::Error),
                "{source}: {diagnostics:?}");
        }
    }

    /// A class derived from any construction of a generic class reaches its protected members
    /// (ECMA-334 4th ed 10.5.3): its constructors through `base(...)` and the implicit `base()`, its
    /// methods and fields by simple name, and an instance member through a qualifier of any
    /// construction of the deriving class -- csc compiles all of these.
    #[test]
    fn protected_members_of_a_generic_base_are_reachable_from_derived_classes() {
        for source in [
            "class B<T> { protected B(int n) { } } class D<T> : B<T> { public D() : base(1) { } }",
            "class B<T> { protected B() { } } class D<T> : B<T> { }",
            "class B<T> { protected B() { } } class D<T> : B<T> { public D(int n) { } }",
            "class B<T> { protected B(int n) { } } class D<U> : B<U[]> { public D() : base(1) { } }",
            "class B<T> { protected B(int n) { } } class D : B<string> { public D() : base(1) { } }",
            "class B<T> { protected int M() { return 3; } } class D<T> : B<T> { int N() { return M(); } }",
            "class B<T> { protected int F = 4; } class D<T> : B<T> { int N(D<T> other) { return other.F; } }",
            "class B<T> { protected int F = 4; } class D<T> : B<T> { int N(D<int> other) { return other.F; } }",
        ] {
            assert_eq!(sorted_codes(source), [], "{source}");
        }
        for (source, code) in [
            ("class B<T> { private B(int n) { } } class D<T> : B<T> { public D() : base(1) { } }", 122),
            ("class B<T> { protected int F = 4; } class D<T> : B<T> { int N(B<T> other) { return other.F; } }", 1540),
            ("class B<T> { protected int F = 4; } class D<T> : B<T> { int N(B<int> other) { return other.F; } }", 1540),
            ("class B<T> { protected int M() { return 3; } } class C { int N(B<int> b) { return b.M(); } }", 122),
        ] {
            assert!(sorted_codes(source).contains(&code), "CS{code:04}: {source}");
        }
    }

    #[test]
    fn destructor_and_constructor_declaration_rules() {
        assert_eq!(sorted_codes("class C { ~D() { } }"), [574]);
        assert_eq!(sorted_codes("struct S { ~S() { } }"), [575]);
        assert_eq!(sorted_codes("class C { public ~C() { } }"), [106]);
        assert_eq!(sorted_codes("class C { static ~C() { } }"), [106]);
        assert_eq!(sorted_codes("class C { D() { } }"), [1520]);
        assert_eq!(sorted_codes("class C { public static C() { } }"), [515]);
        assert_eq!(sorted_codes("abstract enum E { A }"), [106]);
        assert_eq!(sorted_codes("class C { extern ~C(); }"), [626]);

        for clean in [
            "class C { ~C() { } }",
            "class C { C() { } }",
            "class C { static C() { } }",
            "public enum E { A }",
        ] {
            assert_eq!(sorted_codes(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    #[test]
    fn a_base_list_may_name_only_what_can_be_derived_from() {
        assert_eq!(sorted_codes("struct S { } class C : S { }"), [509]);
        assert_eq!(sorted_codes("class B { } struct S : B { }"), [527]);
        assert_eq!(sorted_codes("class B { } interface I : B { }"), [527]);

        for clean in [
            "interface I { } struct S : I { }",
            "interface I { } interface J : I { }",
            "class B { } class D : B { }",
            "interface I { } class D : I { }",
        ] {
            assert_eq!(sorted_codes(clean), [], "expected no diagnostic for: {clean}");
        }
    }

    #[test]
    fn predefined_type_with_no_backing_type_is_cs0518() {
        let prelude = "namespace System { public class Object { } public struct Void { } \
             public struct Boolean { } public struct Int32 { } public class String { } \
             public abstract class ValueType { } public abstract class Enum { } } ";
        let float_use = alloc::format!(
            "{prelude}class P {{ static void M() {{ double x = 1.0; if (x == x) {{ }} }} }}"
        );
        assert_eq!(sorted_codes(&float_use), [518, 518]);
        let single_use = alloc::format!(
            "{prelude}class P {{ static void M() {{ float f = 1.5f; if (f == f) {{ }} }} }}"
        );
        assert_eq!(sorted_codes(&single_use), [518, 518]);
        let bare_literal = alloc::format!(
            "{prelude}class P {{ static void M() {{ object o = 1.0; if (o == o) {{ }} }} }}"
        );
        assert_eq!(sorted_codes(&bare_literal), [518]);
        let int_only = alloc::format!(
            "{prelude}class P {{ static void M() {{ int fine = 2; if (fine == fine) {{ }} }} }}"
        );
        assert_eq!(sorted_codes(&int_only), []);
    }

    #[test]
    fn vararg_members_accept_arglist_packs() {
        let codes = sorted_codes_typedref(
            "class T { public T(__arglist) { } } \
             class P { \
                static int Sum(int seed, __arglist) { return seed; } \
                static void Main() { \
                    T t = new T(__arglist()); \
                    T u = new T(__arglist(1, \"s\", null, 2.2)); \
                    int s = Sum(2, __arglist(10, 20)); \
                    if (t == u) { } \
                    if (s > 0) { } \
                } \
             }",
        );
        assert_eq!(codes, []);
    }

    #[test]
    fn vararg_call_missing_its_arglist_is_cs7036() {
        let codes = sorted_codes_typedref(
            "class T { public T(__arglist) { } } \
             class P { \
                static void M(int a, __arglist) { } \
                static void Main() { M(1); T t = new T(); if (t == null) { } } \
             }",
        );
        assert_eq!(codes, [7036, 7036]);
    }

    #[test]
    fn arglist_pack_to_a_non_vararg_method_is_cs1503() {
        let codes = sorted_codes_typedref(
            "class P { static void N(int a) { } static void Main() { N(__arglist(1)); } }",
        );
        assert_eq!(codes, [1503]);
    }

    #[test]
    fn bare_arglist_outside_a_vararg_member_is_cs0190() {
        let codes = sorted_codes_typedref(
            "class P { static void M() { object o = __arglist; if (o == null) { } } \
             static void Main() { } }",
        );
        assert_eq!(codes, [190]);
    }

    #[test]
    fn arglist_pack_as_a_value_is_cs0226() {
        let codes = sorted_codes_typedref(
            "class P { static void M(__arglist) { object x = __arglist(1); if (x == null) { } } \
             static void Main() { } }",
        );
        assert_eq!(codes, [226]);
    }

    #[test]
    fn binds_every_method_body_and_collects_diagnostics() {
        let codes = sorted_codes(
            "class C { \
                int Unassigned() { int x; return x; } \
                int WrongType() { return \"s\"; } \
                void Void() { return 1; } \
                int Ok(int n) { return n; } \
             }",
        );
        assert_eq!(codes, [29, 127, 165]);
    }

    #[test]
    fn binds_property_accessor_bodies() {
        let codes = sorted_codes(
            "class Box { \
                int Bad { get { return \"s\"; } } \
                int Sink { set { if (value > 0) { } } } \
                int Oops { set { return 1; } } \
             }",
        );
        assert_eq!(codes, [29, 127]);
    }

    #[test]
    fn duplicate_field_name_is_cs0102() {
        assert_eq!(sorted_codes("class C { int x; int x; }"), [102]);
        assert_eq!(
            sorted_codes("class C { int x; int y; int Sum() { x = 1; y = 2; return x + y; } }"),
            []
        );
    }

    #[test]
    fn a_non_permitted_volatile_field_type_is_cs0677() {
        assert_eq!(sorted_codes("class C { public volatile long a; }"), [677]);
        assert_eq!(sorted_codes("class C { public volatile ulong a; }"), [677]);
        assert_eq!(sorted_codes("class C { public volatile double a; }"), [677]);
        assert_eq!(sorted_codes("class C { public volatile decimal a; }"), [677]);
        assert_eq!(
            sorted_codes("struct S { public int x; } class C { public volatile S a; }"),
            [677]
        );
        assert!(sorted_codes("class C { public volatile int a = 1; }").is_empty());
        assert!(sorted_codes("class C { public volatile bool a = false; }").is_empty());
        assert!(sorted_codes("class C { public volatile char a = (char)0; }").is_empty());
        assert!(sorted_codes("class C { public volatile float a = 0f; }").is_empty());
        assert!(sorted_codes("class C { public volatile string a = null; }").is_empty());
    }

    #[test]
    fn a_static_indexer_is_cs0106() {
        assert_eq!(
            sorted_codes("class C { public static int this[int i] { get { return i; } } }"),
            [106]
        );
        assert!(sorted_codes("class C { public int this[int i] { get { return i; } } }").is_empty());
    }

    #[test]
    fn an_operator_that_is_not_public_static_is_cs0558() {
        assert_eq!(sorted_codes("class C { C operator +(C a, C b) { return a; } }"), [558]);
        assert_eq!(sorted_codes("class C { public C operator +(C a, C b) { return a; } }"), [558]);
        assert_eq!(sorted_codes("class C { static C operator +(C a, C b) { return a; } }"), [558]);
        assert_eq!(sorted_codes("class C { explicit operator int(C c) { return 0; } }"), [558]);
        assert!(
            sorted_codes("class C { public static C operator +(C a, C b) { return a; } }").is_empty()
        );
    }

    #[test]
    fn an_abstract_sealed_class_is_cs0418() {
        assert_eq!(sorted_codes("abstract sealed class C { }"), [418]);
        assert_eq!(sorted_codes("sealed abstract class C { }"), [418]);
        assert!(sorted_codes("abstract class C { }").is_empty());
        assert!(sorted_codes("sealed class C { }").is_empty());
    }

    #[test]
    fn a_static_member_marked_virtual_is_cs0112() {
        assert_eq!(sorted_codes("class C { public static virtual void M() { } }"), [112]);
        assert!(sorted_codes("class C { public static void M() { } }").is_empty());
    }

    #[test]
    fn enum_initializer_member_types_admit_underlying_integral_operators() {
        for source in [
            "enum E : uint { High = 0x80000000U, Half = High >> 1 }",
            "enum E : uint { High = 0x80000000U, Half = E.High >> 1 }",
            "enum Source : uint { High = 0x80000000U } \
             enum Target : uint { Half = Source.High >> 1 }",
            "enum E : sbyte { Low = -8, Half = Low / 2, Product = Half * 3 }",
            "enum E { First = 3, Positive = +First, Negative = -First }",
        ] {
            assert_eq!(sorted_codes_iso1(source), [], "{source}");
        }
    }

    #[test]
    fn enum_initializer_member_types_leave_other_contexts_and_fields_unchanged() {
        for source in [
            "enum E : uint { High = 0x80000000U } \
             class C { public static uint M() { return E.High >> 1; } }",
            "enum E : uint { High = 0x80000000U } \
             class C { public const uint Half = E.High >> 1; }",
            "enum E : uint { High = 0x80000000U } \
             class C { public uint Half = E.High >> 1; }",
            "enum E : uint { High = 0x80000000U } \
             class C { public const E Saved = E.High; } \
             enum Other : uint { Half = C.Saved >> 1 }",
        ] {
            assert_eq!(sorted_codes_iso1(source), [19], "{source}");
        }
        assert_eq!(sorted_codes_iso1(
            "enum E : uint { High = 0x80000000U, Half = High >> 1 } \
             class C { public const E Saved = E.Half; \
                       public static E Get() { return Saved; } }"
        ), []);
    }

    #[test]
    fn an_enum_with_a_non_integer_underlying_is_cs1008() {
        assert_eq!(sorted_codes("enum E : bool { A }"), [1008]);
        assert_eq!(sorted_codes("enum E : char { A }"), [1008]);
        assert_eq!(sorted_codes("enum E : string { A }"), [1008]);
        assert!(sorted_codes("enum E : byte { A }").is_empty());
        assert!(sorted_codes("enum E : long { A }").is_empty());
        assert!(sorted_codes("enum E { A }").is_empty());
    }

    #[test]
    fn an_invalid_delegate_modifier_is_cs0106() {
        assert_eq!(sorted_codes("abstract delegate void D();"), [106]);
        assert_eq!(sorted_codes("sealed delegate void D();"), [106]);
        assert_eq!(sorted_codes("static delegate void D();"), [106]);
        assert!(sorted_codes("delegate void D();").is_empty());
        assert!(sorted_codes("public delegate void D();").is_empty());
    }

    #[test]
    fn new_on_a_delegate_requires_an_enclosing_type() {
        for version in LanguageVersion::ALL_SELECTABLE {
            for source in [
                "public new delegate void D();",
                "namespace A.B { new public delegate void D(); }",
            ] {
                assert_eq!(sorted_codes_parsed_at(source, version), [(CodeNamespace::Cs, 106)]);
            }
            let nested = "class A { public delegate void D(); } class B : A { public new delegate void D(); }";
            assert!(sorted_codes_parsed_at(nested, version).is_empty(), "{version:?}");
        }
    }

    #[test]
    fn a_class_with_two_class_bases_is_cs1721() {
        assert_eq!(sorted_codes("class A { } class B { } class C : A, B { }"), [1721]);
        assert!(sorted_codes("class A { } interface I { } class C : A, I { }").is_empty());
        assert!(sorted_codes("class A { } class C : A { }").is_empty());
    }

    #[test]
    fn an_event_of_non_delegate_type_is_cs0066() {
        assert_eq!(sorted_codes("class C { public event int E; }"), [66]);
        assert_eq!(sorted_codes("class C { public event string E; }"), [66]);
        assert!(sorted_codes("delegate void D(); class C { public event D E; }").is_empty());
    }

    #[test]
    fn an_events_type_resolves_in_the_same_scope_every_other_members_type_does() {
        let nested = "public delegate void H(int x);";
        let unresolved = |source: &str| sorted_codes(source).contains(&246);
        for position in [
            "public event H E;",
            "public H Field;",
            "public H Prop { get { return null; } }",
            "public H M() { return null; }",
            "public void P(H h) { }",
        ] {
            let source = alloc::format!("class C {{ {nested} {position} }}");
            assert!(
                !unresolved(&source),
                "{position} should resolve the nested delegate: {:?}",
                sorted_codes(&source)
            );
        }
        assert!(!unresolved("delegate void H(int x); class C { public event H E; }"));
        assert!(!unresolved(
            "class D { public delegate void H(int x); } class C { public event D.H E; }"
        ));
        assert_eq!(sorted_codes("class C { public event Missing E; }"), [246]);
    }

    #[test]
    fn a_duplicate_property_is_cs0102() {
        assert_eq!(
            sorted_codes(
                "class C { public int P { get { return 0; } } public int P { get { return 1; } } }"
            ),
            [102]
        );
        assert!(sorted_codes(
            "class C { public int P { get { return 0; } } public int Q { get { return 1; } } }"
        )
        .is_empty());
    }

    #[test]
    fn a_duplicate_constructor_is_cs0111() {
        assert_eq!(sorted_codes("class C { C(int v) { } C(int v) { } }"), [111]);
        assert!(sorted_codes("class C { C(int v) { } C(string v) { } }").is_empty());
        assert!(sorted_codes("class C { C() { } static C() { } }").is_empty());
    }

    #[test]
    fn a_unary_only_operator_with_two_parameters_is_cs1020() {
        assert_eq!(
            sorted_codes("class C { public static C operator !(C a, C b) { return a; } }"),
            [1020]
        );
        assert_eq!(
            sorted_codes("class C { public static C operator ~(C a, C b) { return a; } }"),
            [1020]
        );
        assert!(
            sorted_codes("class C { public static C operator +(C a, C b) { return a; } }").is_empty()
        );
        assert!(sorted_codes("class C { public static C operator !(C a) { return a; } }").is_empty());
    }

    #[test]
    fn a_conditional_method_with_a_nonvoid_return_is_cs0578() {
        let codes = |method: &str| sorted_codes(&alloc::format!(
            "namespace System {{ public class Attribute {{ }} }}
             namespace System.Diagnostics {{
                 public class ConditionalAttribute : System.Attribute {{
                     public ConditionalAttribute(string symbol) {{ }}
                 }}
             }}
             class C {{ [System.Diagnostics.Conditional(\"TRACE\")] {method} }}"
        ));
        assert_eq!(codes("public static int M() { return 1; }"), [578]);
        assert!(codes("public static void M() { }").is_empty());
        assert!(sorted_codes("class C { public static int M() { return 1; } }").is_empty());
    }

    #[test]
    fn deriving_from_a_sealed_class_is_cs0509() {
        assert_eq!(sorted_codes("sealed class B { } class C : B { }"), [509]);
        assert!(sorted_codes("class B { } class C : B { }").is_empty());
    }

    #[test]
    fn invalid_modifiers_on_a_top_level_type() {
        assert_eq!(sorted_codes("private class C { }"), [1527]);
        assert_eq!(sorted_codes("protected class C { }"), [1527]);
        assert_eq!(sorted_codes("new class C { }"), [106]);
        assert!(sorted_codes("internal class C { }").is_empty());
        assert!(sorted_codes("class O { private class N { } }").is_empty());
    }

    #[test]
    fn field_never_used_is_cs0169() {
        assert_eq!(sorted_codes("class C { private int f; }"), [169]);
        assert_eq!(sorted_codes("class C { int f; }"), [169]);
        assert_eq!(sorted_codes("class C { int f; int Get() { return f; } }"), [649]);
        assert_eq!(sorted_codes("class C { int f; void Set() { f = 1; } }"), [414]);
        assert_eq!(sorted_codes("class C { public int f; }"), [649]);
        assert_eq!(sorted_codes("class C { const int F = 1; }"), []);
        assert_eq!(sorted_codes("class C { const int F; }"), [145]);
        assert_eq!(sorted_codes("class C { int f = 5; }"), [414]);
        assert_eq!(sorted_codes("class C { Widget w; }"), [246]);
        assert_eq!(sorted_codes("class C { int f; int f; }"), [102]);

        assert_eq!(sorted_codes("class C { Missing f; }"), [246]);
        assert_eq!(sorted_codes("class C { volatile long f; }"), [677]);
        assert_eq!(
            sorted_codes("class C { int a = Missing.Value, b; int Get() { return a; } }"),
            [103, 169]
        );
    }

    #[test]
    fn struct_virtual_or_abstract_member_is_cs0106() {
        assert_eq!(sorted_codes("struct S { public virtual void M() { } }"), [106]);
        assert_eq!(sorted_codes("struct S { public abstract void M(); }"), [106]);
        assert_eq!(
            sorted_codes("struct S { public virtual int P { get { return 0; } } }"),
            [106]
        );
        assert_eq!(sorted_codes("struct S { protected virtual void M() { } }"), [106]);
        assert_eq!(sorted_codes("struct S { public static void M() { } }"), []);
        assert_eq!(sorted_codes("class C { public virtual void M() { } }"), []);
    }

    #[test]
    fn sealed_non_override_member_is_cs0238() {
        assert_eq!(sorted_codes("class C { public sealed void M() { } }"), [238]);
        assert_eq!(sorted_codes("struct S { public sealed void M() { } }"), [238]);
        assert_eq!(
            sorted_codes("class C { public sealed int P { get { return 0; } } }"),
            [238]
        );
        assert_eq!(sorted_codes("class C { public void M() { } }"), []);
    }

    #[test]
    fn protected_member_in_struct_is_cs0666() {
        assert_eq!(sorted_codes("struct S { protected int x; }"), [666]);
        assert_eq!(sorted_codes("struct S { protected internal int x; }"), [666]);
        assert_eq!(sorted_codes("struct S { protected void M() { } }"), [666]);
        assert_eq!(
            sorted_codes("struct S { protected int P { get { return 0; } } }"),
            [666]
        );
        assert_eq!(sorted_codes("struct S { protected const int X = 1; }"), [666]);
        assert_eq!(
            sorted_codes("class C { protected int x = 0; int Get() { return x; } }"),
            []
        );
    }

    #[test]
    fn an_attribute_constructor_parameter_of_an_illegal_type_is_cs0181() {
        use crate::symbols::{Model, TypeInfo, TypeKind};
        let codes = |source: &str| {
            let mut model = Model::new();
            model.insert(TypeInfo::new("System", "Object", TypeKind::Class));
            model.insert(TypeInfo::new("System", "Attribute", TypeKind::Class));
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, model)
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };
        assert_eq!(
            codes(
                "class Item { } class A : System.Attribute { public A(Item item) { } } \
                 [A(null)] class C { }"
            ),
            [181]
        );
        assert_eq!(
            codes("class A : System.Attribute { public A(decimal d) { } } [A(1)] class C { }"),
            [181]
        );
        assert_eq!(
            codes("class A : System.Attribute { public A(int[] a) { } } [A(null)] class C { }"),
            []
        );
        for bad in [
            "class A : System.Attribute { public A(int[,] a) { } } [A(null)] class C { }",
            "class A : System.Attribute { public A(int[][] a) { } } [A(null)] class C { }",
            "interface I { } class A : System.Attribute { public A(I i) { } } [A(null)] class C { }",
        ] {
            assert_eq!(codes(bad), [181], "for: {bad}");
        }
        assert_eq!(
            codes("class Item { } class A : System.Attribute { public A(Item item) { } } class C { }"),
            []
        );
        assert_eq!(
            codes(
                "class Item { } class A : System.Attribute { public A(Item i) { } public A() { } } \
                 [A()] class C { }"
            ),
            []
        );
        assert_eq!(
            codes(
                "class Item { } \
                 class A : System.Attribute { public A(Item a) { } public A(string s) { } } \
                 [A(null)] class C { }"
            ),
            [121]
        );
    }

    /// Needs a real `System.Attribute` to derive from, so it runs against a model carrying one --
    /// the same reason the CS0616/CS1674 test does. Without it every attribute class here would
    /// draw CS0246 for its own base plus CS0616, and the rule under test would be invisible
    /// underneath them.
    #[test]
    fn a_declaration_error_withholds_every_body_diagnostic() {
        assert_eq!(
            sorted_codes("class C { static void M(out Missing t) { t = t; } }"),
            [246]
        );
        assert_eq!(
            sorted_codes(
                "class Bad { void M(out Missing t) { } } \
                 class Good { void N() { int u; int v = u; } }"
            ),
            [246]
        );
        for (source, code) in [
            ("class Bad { void M() { } void M() { } } class Good { void N() { int u; int v = u; } }", 111),
            ("class C { static void M(int a, int a) { int u; int v = u; } }", 100),
            ("class C { static void M(void a) { int u; int v = u; } }", 1536),
            ("class Bad { const int f = \"s\"; } class Good { void N() { int u; int v = u; } }", 29),
        ] {
            assert_eq!(sorted_codes(source), [code], "for: {source}");
        }
        assert_eq!(
            sorted_codes(
                "class Bad { void M(void a) { } } class Good { void N() { return; int u = 1; } }"
            ),
            [1536]
        );
    }

    #[test]
    fn the_declaration_gate_stays_shut_when_it_should() {

        assert_eq!(
            sorted_codes("class A { void M() { int u; int v = u; } } class B { void N() { Nope(); } }"),
            [103, 165]
        );
        assert_eq!(
            sorted_codes("class Bad { int f; } class Good { void N() { int u; int v = u; } }"),
            [165, 169]
        );
        assert_eq!(
            sorted_codes("class Bad { int f = \"s\"; } class Good { void N() { int u; int v = u; } }"),
            [29, 165]
        );
    }

    #[test]
    fn a_named_attribute_argument_naming_no_member_is_cs0246() {
        use crate::symbols::{Model, TypeInfo, TypeKind};
        let codes = |source: &str| {
            let mut model = Model::new();
            model.insert(TypeInfo::new("System", "Object", TypeKind::Class));
            model.insert(TypeInfo::new("System", "Attribute", TypeKind::Class));
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, model)
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };
        assert_eq!(
            codes("class A : System.Attribute { public A() { } } [A(Missing = 1)] class C { }"),
            [246]
        );
        assert_eq!(
            codes("class A : System.Attribute { public A() { } } [A(Zqxjkw = 1)] class C { }"),
            [246]
        );
        assert_eq!(
            codes(
                "class A : System.Attribute { public A() { } public int F; } \
                 [A(F = 1)] class C { }"
            ),
            []
        );
        assert_eq!(
            codes(
                "class A : System.Attribute { public A() { } \
                 public int P { get { return 1; } set { } } } [A(P = 1)] class C { }"
            ),
            []
        );
        assert_eq!(
            codes(
                "class Base : System.Attribute { public int Inherited; } \
                 class A : Base { public A() { } } [A(Inherited = 1)] class C { }"
            ),
            []
        );
        assert_eq!(codes("[Nope(Missing = 1)] class C { }"), [246]);


        for source in [
            "class A : System.Attribute { public A() { } protected int F; } [A(F = 1)] class C { }",
            "class A : System.Attribute { public A() { } int P { get { return 1; } set { } } } \
             [A(P = 1)] class C { }",
        ] {
            assert_eq!(codes(source), [122], "for: {source}");
        }
        assert_eq!(
            codes("class A : System.Attribute { public A() { } int F; } [A(F = 1)] class C { }"),
            [122]
        );

        for source in [
            "class A : System.Attribute { public A() { } internal int F; } [A(F = 1)] class C { }",
            "class A : System.Attribute { public A() { } public static int F; } [A(F = 1)] class C { }",
            "class A : System.Attribute { public A() { } public readonly int F; } [A(F = 1)] class C { }",
            "class A : System.Attribute { public A() { } public const int F = 0; } [A(F = 1)] class C { }",
            "class A : System.Attribute { public A() { } public int P { get { return 1; } } } \
             [A(P = 1)] class C { }",
            "class A : System.Attribute { public A() { } public int P { set { } } } [A(P = 1)] class C { }",
            "class A : System.Attribute { public A() { } internal int P { get { return 1; } set { } } } \
             [A(P = 1)] class C { }",
            "class A : System.Attribute { public A() { } public int M() { return 1; } } [A(M = 1)] class C { }",
            "class A : System.Attribute { public A() { } public class N { } } [A(N = 1)] class C { }",
        ] {
            assert_eq!(codes(source), [617], "for: {source}");
        }
    }

    #[test]
    fn protected_member_through_a_base_typed_qualifier_is_cs1540() {
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { static int M(B other) { return other.value; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { int M(B other) { return other.value; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { static void M(B other) { other.value = 1; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { static int M(S other) { return other.value; } } \
                 class S : B { }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class M : B { } \
                 class D : M { static int F(M other) { return other.value; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { int F() { return ((B)this).value; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int P { get { return 1; } } } \
                 class D : B { static int M(B other) { return other.P; } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int F() { return 1; } } \
                 class D : B { static int M(B other) { return other.F(); } }"
            ),
            [1540]
        );
    }

    #[test]
    fn protected_access_that_csc_accepts_draws_no_cs1540() {
        let cases = [
            "class B { protected int value = 0; } class D : B { int M() { return this.value; } }",
            "class B { protected int value = 0; } class D : B { int M() { return base.value; } }",
            "class B { protected int value = 0; } class D : B { int M() { return value; } }",
            "class B { protected int value = 0; } \
             class D : B { static int M(D other) { return other.value; } }",
            "class B { protected int value = 0; } \
             class D : B { static int M(E other) { return other.value; } } class E : D { }",
            "class B { protected int value = 0; static int M(B other) { return other.value; } }",
            "class B { protected int value = 0; static int F(D other) { return other.value; } } \
             class D : B { }",
            "class B { protected static int value = 0; } \
             class D : B { static int M() { return B.value; } }",
            "class B { protected internal int value = 0; } \
             class D : B { static int M(B other) { return other.value; } }",
            "class B { protected int F() { return 1; } } class D : B { int M() { return this.F(); } }",
            "class B { protected int F() { return 1; } } \
             class D : B { static int M(D other) { return other.F(); } }",
        ];
        for case in cases {
            assert_eq!(sorted_codes(case), [], "expected no diagnostic for: {case}");
        }
    }

    #[test]
    fn a_nested_type_reaches_its_enclosing_class_protected_members() {
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { class N { static int M(D other) { return other.value; } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { class N { class Q { static int F(D other) { return other.value; } } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class D : B { class N { static int M(B other) { return other.value; } } }"
            ),
            [1540]
        );
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; class N { static int F(B other) { return other.value; } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class B { private int value = 1; class N { static int F(B other) { return other.value; } } }"
            ),
            []
        );
    }

    #[test]
    fn an_unrelated_class_still_gets_cs0122_not_cs1540() {
        assert_eq!(
            sorted_codes(
                "class B { protected int value = 0; } \
                 class U { static int M(B other) { return other.value; } }"
            ),
            [122]
        );
    }

    #[test]
    fn constant_overflow_in_checked_context_is_cs0220() {
        assert_eq!(sorted_codes("class C { static int M() { return 2147483647 + 1; } }"), [220]);
        assert_eq!(sorted_codes("class C { static int M() { return 100000 * 100000; } }"), [220]);
        assert_eq!(sorted_codes("class C { static int M() { return -2147483648 - 1; } }"), [220]);
        assert_eq!(
            sorted_codes("class C { static long M() { return 9223372036854775807 + 1; } }"),
            [220]
        );
        assert_eq!(
            sorted_codes("class C { static int M() { checked { return 2147483647 + 1; } } }"),
            [220]
        );
        assert_eq!(
            sorted_codes("class C { static int M() { unchecked { return 2147483647 + 1; } } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { static int M() { return unchecked(2147483647 + 1); } }"),
            []
        );
        assert_eq!(sorted_codes("class C { static int M() { return 2000000000 + 100; } }"), []);
        assert_eq!(sorted_codes("class C { static byte M() { return 200 + 100; } }"), [31]);
        assert_eq!(sorted_codes("class C { const int X = int.MinValue / -1; }"), [220]);
        assert_eq!(sorted_codes("class C { const long Y = long.MinValue / -1L; }"), [220]);
        assert_eq!(sorted_codes("enum E { A = int.MinValue / -1 }"), [220]);
        assert_eq!(sorted_codes("class C { const int X = unchecked(int.MinValue / -1); }"), []);
        assert_eq!(sorted_codes("class C { const long Z = long.MinValue % -1L; }"), []);
    }

    /// **A CONSTANT COMPUTED AT ITS OWN TYPE IS NOT AN ERROR, AND EACH OF THESE WAS ONE** while
    /// constants were computed as signed 64-bit values. csc accepts every line, measured.
    #[test]
    fn a_constant_computed_at_its_own_type_draws_no_false_error() {
        assert_eq!(
            sorted_codes(
                "class C { const long H = 1L << 64; const int P = 1 << -1; const long O = -1 >> 70; }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class C { static int M(ulong v) { switch (v) { case ~0u: return 1; \
                     case ulong.MaxValue: return 2; } return 0; } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "class C { static int M(uint v) { switch (v) { case ~0u - 1: return 1; } return 0; } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes("enum M : ulong { High = 0x8000000000000000, All = ulong.MaxValue }"),
            []
        );
        assert_eq!(sorted_codes("enum U : uint { A = 1, NotA = ~A }"), []);
        assert_eq!(
            sorted_codes(
                "class C { const int Offset = unchecked((int)2166136261); \
                     const int Wrap = unchecked(int.MaxValue + 1); }"
            ),
            []
        );
    }

    #[test]
    fn member_named_like_type_is_cs0542() {
        assert_eq!(sorted_codes("class C { int C() { return 0; } }"), [542]);
        assert_eq!(sorted_codes("class C { int C { get { return 0; } } }"), [542]);
        assert_eq!(sorted_codes("class C { const int C = 1; }"), [542]);
        assert_eq!(sorted_codes("class C { int C; }"), [542]);
        assert_eq!(sorted_codes("class C { class C {} }"), [542]);
        assert_eq!(sorted_codes("class C { public C() {} }"), []);
    }

    #[test]
    fn static_constructor_with_parameters_is_cs0132() {
        assert_eq!(sorted_codes("class C { static C(int x) {} }"), [132]);
        assert_eq!(sorted_codes("class C { static C() {} public C(int x) {} }"), []);
    }

    #[test]
    fn void_field_is_cs0670() {
        assert_eq!(sorted_codes("class C { void x; }"), [670]);
    }

    #[test]
    fn void_local_is_cs1547() {
        assert_eq!(
            sorted_codes("class C { static void M() { void value; } }"),
            [1547]
        );
    }

    #[test]
    fn switch_governing_types_before_and_after_pattern_matching() {
        use LanguageVersion::{CSharp1, CSharp2, CSharp6, CSharp7, CSharp7_3, CSharp11};

        let class = "class C { static void M(C x) { switch (x) { default: break; } } }";
        let integer = "class C { static void M(int x) { switch (x) { default: break; } } }";
        let enumeration = "enum E { A } class C { static void M(E x) { switch (x) { default: break; } } }";

        // ECMA-334 2nd ed 15.7.2, 4th ed 15.7.2, and 6th ed 12.8.3 require a governing
        // conversion for this class. The 7th ed 13.8.3 permits the class itself to govern.
        for version in [CSharp1, CSharp2, CSharp6] {
            assert_eq!(sorted_codes_at(class, version), [(CodeNamespace::Cs, 151)]);
        }
        for version in [CSharp7, CSharp7_3, CSharp11] {
            assert!(sorted_codes_at(class, version).is_empty());
        }
        for version in [CSharp1, CSharp2, CSharp6, CSharp7, CSharp7_3, CSharp11] {
            assert!(sorted_codes_at(integer, version).is_empty());
            assert!(sorted_codes_at(enumeration, version).is_empty());
        }
    }

    #[test]
    fn field_initializer_referencing_an_instance_member_is_cs0236() {
        assert_eq!(sorted_codes("class C { int a = 1; int b = a; }"), [236]);
        assert_eq!(sorted_codes("class C { int a = M(); int M() { return 1; } }"), [236]);
        assert_eq!(sorted_codes("class C { int a = P; int P { get { return 1; } } }"), [236]);
        assert_eq!(
            sorted_codes("class B { public int f = 1; } class C : B { int a = f; }"),
            [236]
        );
        assert_eq!(sorted_codes("class C { int a = 1; static int s = a; }"), [236]);
        assert_eq!(sorted_codes("class C { int a = 1; const int k = a; }"), [236]);

        assert!(!sorted_codes("class C { static int s = 1; int x = s; }").contains(&236));
        assert!(
            !sorted_codes("class C { static int SM() { return 1; } int x = SM(); }").contains(&236)
        );
        assert!(!sorted_codes(
            "class C { static int SP { get { return 1; } } int x = SP; }"
        )
        .contains(&236));
        assert!(!sorted_codes("class C { int x = 1 + 2; }").contains(&236));
        assert!(!sorted_codes(
            "class C { static C other; int first = 1; int x = other.first; }"
        )
        .contains(&236));
        assert!(sorted_codes(
            "class C { static int s = 1; int x = s; int Get() { return x; } }"
        )
        .is_empty());
    }

    #[test]
    fn switch_case_label_must_convert_to_the_governing_type() {
        assert_eq!(
            sorted_codes("class C { static void M(string x) { switch (x) { case 1: break; } } }"),
            [29]
        );
        assert_eq!(
            sorted_codes("class C { static void M(byte x) { switch (x) { case 300: break; } } }"),
            [31]
        );
        assert_eq!(
            sorted_codes("class C { static void M(char x) { switch (x) { case 65: break; } } }"),
            [266]
        );
        assert_eq!(
            sorted_codes(
                "enum E { A } class C { static void M(E x) { switch (x) { case 1: break; } } }"
            ),
            [266]
        );
        for ok in [
            "class C { static void M(int x) { switch (x) { case 5: break; } } }",
            "class C { static void M(long x) { switch (x) { case 5: break; } } }",
            "class C { static void M(byte x) { switch (x) { case 200: break; } } }",
            "class C { static void M(char x) { switch (x) { case 'a': break; } } }",
            "class C { static void M(string x) { switch (x) { case \"y\": break; case null: break; } } }",
            "enum E { A } class C { static void M(E x) { switch (x) { case E.A: break; } } }",
            "enum E { A } class C { static void M(E x) { switch (x) { case 0: break; } } }",
        ] {
            assert!(sorted_codes(ok).is_empty(), "false positive on: {ok}");
        }
    }

    #[test]
    fn field_read_but_never_assigned_is_cs0649() {
        assert_eq!(sorted_codes("class C { private int x; int Get() { return x; } }"), [649]);
        assert_eq!(sorted_codes("class C { string s; string Get() { return s; } }"), [649]);
        assert_eq!(sorted_codes("class C { int x = 5; int Get() { return x; } }"), []);
        assert_eq!(
            sorted_codes("class C { int x; void Set() { x = 1; } int Get() { return x; } }"),
            []
        );
        assert_eq!(sorted_codes("class C { int x; }"), [169]);
    }

    #[test]
    fn cs0649_keys_on_effective_accessibility_not_the_field_modifier() {

        assert_eq!(sorted_codes("public class C { public int F; int Get() { return F; } }"), []);
        assert_eq!(sorted_codes("public class C { protected int F; int Get() { return F; } }"), []);
        assert_eq!(
            sorted_codes("public class C { protected internal int F; int Get() { return F; } }"),
            []
        );
        assert_eq!(sorted_codes("public class C { internal int F; int Get() { return F; } }"), [649]);
        assert_eq!(sorted_codes("public class C { private int F; int Get() { return F; } }"), [649]);

        assert_eq!(sorted_codes("internal class C { public int F; int Get() { return F; } }"), [649]);

        assert_eq!(sorted_codes("class C { public int F; int Get() { return F; } }"), [649]);

        assert_eq!(
            sorted_codes(
                "internal class Outer { public class Inner { public int F; int Get() { return F; } } }"
            ),
            [649]
        );
        assert_eq!(
            sorted_codes(
                "public class Outer { public class Inner { public int F; int Get() { return F; } } }"
            ),
            []
        );

        assert_eq!(sorted_codes("internal class C { public int F; }"), [649]);
        assert_eq!(sorted_codes("internal class C { private int F; }"), [169]);
    }

    #[test]
    fn a_field_an_event_accessor_assigns_is_assigned() {
        assert_eq!(
            sorted_codes(
                "delegate void D(); class C { D _h; public event D E { add { _h = value; } remove { _h = null; } } public void Raise() { if (_h != null) _h(); } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "delegate void D(); class C { D _h; public event D E { add { _h = value; } remove { _h = null; } } }"
            ),
            [414]
        );
    }

    #[test]
    fn inconsistent_accessibility_is_cs0050_to_cs0053() {
        assert_eq!(
            sorted_codes("public class C { private class Priv {} public Priv Get() { return null; } }"),
            [50]
        );
        assert_eq!(
            sorted_codes("public class C { private class Priv {} public void M(Priv p) {} }"),
            [51]
        );
        assert_eq!(
            sorted_codes("public class C { private class Priv {} public Priv f; }"),
            [52]
        );
        assert_eq!(
            sorted_codes("public class C { private class Priv {} public Priv P { get { return null; } } }"),
            [53]
        );
        assert_eq!(sorted_codes("internal class Base {} public class C : Base {}"), [60]);
        assert_eq!(
            sorted_codes("public class C { private class Priv {} public C(Priv p) {} }"),
            [51]
        );
        assert_eq!(sorted_codes("public class Base {} public class C : Base {}"), []);
        assert_eq!(
            sorted_codes("public class C { public class Pub {} public Pub Get() { return null; } }"),
            []
        );
        assert_eq!(sorted_codes("public class C { public int Get() { return 0; } }"), []);
        assert_eq!(
            sorted_codes("public class C { private class Priv {} private Priv Get() { return null; } }"),
            []
        );
    }

    #[test]
    fn inconsistent_accessibility_lattice() {
        assert_eq!(
            sorted_codes("public class C { protected class P {} internal void M(P x) {} }"),
            [51]
        );
        assert_eq!(
            sorted_codes("public class C { internal class I {} protected void M(I x) {} }"),
            [51]
        );
        assert_eq!(
            sorted_codes("public class C { internal class I {} protected internal void M(I x) {} }"),
            [51]
        );
        assert_eq!(
            sorted_codes("public class C { internal class I {} internal void M(I x) {} }"),
            []
        );
        assert_eq!(
            sorted_codes("public class C { protected class P {} protected void M(P x) {} }"),
            []
        );
        assert_eq!(
            sorted_codes("public class C { internal class I {} private void M(I x) {} }"),
            []
        );
        assert_eq!(
            sorted_codes(
                "public class Outer { private class S {} public class Pub { public void M(S x) {} } }"
            ),
            [51]
        );
        assert_eq!(
            sorted_codes("internal class T { private class H {} public void M(H x) {} }"),
            [51]
        );
        assert_eq!(
            sorted_codes("internal class T { public class Pub {} public Pub M() { return null; } }"),
            []
        );
    }

    #[test]
    fn top_level_type_defaults_to_internal_accessibility() {
        assert_eq!(
            sorted_codes("class Plain {} public class C { public Plain M() { return null; } }"),
            [50]
        );
        assert_eq!(
            sorted_codes("class Plain {} internal class D { public Plain M() { return null; } }"),
            []
        );
        assert_eq!(
            sorted_codes("internal delegate void H(); public class C { public H f; }"),
            [52]
        );
        assert_eq!(
            sorted_codes("internal enum E { A } public class C { public E f; }"),
            [52]
        );
        assert_eq!(
            sorted_codes("public delegate void H(); public class C { public H f = null; }"),
            []
        );
    }

    #[test]
    fn circular_type_dependencies_are_detected_not_looped() {
        assert_eq!(sorted_codes("class A : B {} class B : A {}"), [146, 146]);
        assert_eq!(sorted_codes("interface I : J {} interface J : I {}"), [529, 529]);
        assert_eq!(sorted_codes("struct S { public S f; }"), [523]);
        assert_eq!(
            sorted_codes("struct A { public B b; } struct B { public A a; }"),
            [523, 523]
        );
        assert_eq!(
            sorted_codes("interface I : J {} interface J {} class C : I {}"),
            []
        );
        assert_eq!(
            sorted_codes("struct Inner {} struct Outer { public Inner x = new Inner(); }"),
            []
        );
        assert_eq!(sorted_codes("struct S { public static S s = new S(); }"), []);
    }

    #[test]
    fn circular_constants_are_cs0110_once_per_cycle() {
        assert_eq!(
            sorted_codes("class C { const int A = B; const int B = A; }"),
            [110]
        );
        assert_eq!(sorted_codes("class C { const int A = A; }"), [110]);
        assert_eq!(
            sorted_codes("class C { const int A = B; const int B = D; const int D = A; }"),
            [110]
        );
        assert_eq!(
            sorted_codes("class C { const int B = A; const int A = 5; }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { const int A = 5; const int B = A + 1; }"),
            []
        );
        assert_eq!(sorted_codes("class C { const int Unused = 7; }"), []);
    }

    #[test]
    fn static_member_through_explicit_this_is_cs0176() {
        assert_eq!(
            sorted_codes("class C { static int P { get { return 0; } } int M() { return this.P; } }"),
            [176]
        );
        assert_eq!(
            sorted_codes("class C { int P { get { return 0; } } int M() { return this.P; } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { static int P { get { return 0; } } int M() { return P; } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { static int S() { return 0; } int M() { return this.S(); } }"),
            [176]
        );
        assert_eq!(
            sorted_codes("class C { static int S() { return 0; } int M() { return S(); } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { int I() { return 0; } int M() { return this.I(); } }"),
            []
        );
        assert_eq!(
            sorted_codes(
                "class B { public static int S() { return 0; } } \
                 class C : B { int M() { return base.S(); } }"
            ),
            [176]
        );
    }

    #[test]
    fn inconsistent_accessibility_indexer_operator() {
        assert_eq!(
            sorted_codes("public class C { private class Sec {} public Sec this[int i] { get { return null; } } }"),
            [54]
        );
        assert_eq!(
            sorted_codes("public class C { private class Sec {} public int this[Sec s] { get { return 0; } } }"),
            [55]
        );
        assert_eq!(
            sorted_codes("public class C { private class Sec {} public static Sec operator +(C a, int b) { return null; } }"),
            [56]
        );
        assert_eq!(
            sorted_codes("public class C { private class Sec {} public static C operator +(C a, Sec b) { return null; } }"),
            [57]
        );
        assert_eq!(
            sorted_codes("public class C { private class Sec {} public static implicit operator Sec(C c) { return null; } }"),
            [56]
        );
        assert_eq!(
            sorted_codes("public class C { public class Pub {} public Pub this[int i] { get { return null; } } }"),
            []
        );
        assert_eq!(
            sorted_codes("public class C { public static C operator +(C a, C b) { return null; } }"),
            []
        );
    }

    #[test]
    fn inconsistent_accessibility_delegate_event_interface() {
        assert_eq!(sorted_codes("internal class S {} public delegate S D();"), [58]);
        assert_eq!(
            sorted_codes("internal class S {} public delegate void D(S x);"),
            [59]
        );
        assert_eq!(sorted_codes("internal class S {} internal delegate S D();"), []);
        assert_eq!(
            sorted_codes("internal delegate void H(); public class C { public event H E; }"),
            [7025]
        );
        assert_eq!(
            sorted_codes("internal interface I {} public interface J : I {}"),
            [61]
        );
        assert_eq!(
            sorted_codes("public interface I {} public interface J : I {}"),
            []
        );
        assert_eq!(
            sorted_codes("internal class Sec {} public interface I { void M(Sec s); }"),
            [51]
        );
        assert_eq!(
            sorted_codes("internal class Sec {} internal interface I { void M(Sec s); }"),
            []
        );
    }

    #[test]
    fn params_misuse_is_cs0225_or_cs0231() {
        assert_eq!(sorted_codes("class C { void M(params int[] a, int b) {} }"), [231]);
        assert_eq!(sorted_codes("class C { void M(params int a) {} }"), [225]);
        assert_eq!(sorted_codes("class C { void M(params int[,] a) {} }"), [225]);
        assert_eq!(sorted_codes("class C { void M(int b, params int[] a) {} }"), []);
        assert_eq!(sorted_codes("class C { void M(params int[][] a) {} }"), []);
    }

    #[test]
    fn out_parameter_not_assigned_is_cs0177() {
        assert_eq!(sorted_codes("class C { static void M(out int x) { } }"), [177]);
        assert_eq!(sorted_codes("class C { static void M(out int x) { x = 5; } }"), []);
        assert_eq!(
            sorted_codes("class C { static void M(bool b, out int x) { if (b) x = 1; else x = 2; } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { static void M(bool b, out int x) { if (b) x = 5; } }"),
            [177]
        );
        assert_eq!(
            sorted_codes("class C { static void M(out int x) { throw null; } }"),
            []
        );
        assert_eq!(
            sorted_codes(
                "class C { static int M(bool b, out int x) { if (b) { x = 1; return 1; } return 2; } }"
            ),
            [177]
        );
    }

    #[test]
    fn goto_target_label_is_not_unreachable_cs0162() {
        assert_eq!(
            sorted_codes("class C { static int M() { goto done; done: return 0; } }"),
            []
        );
        assert_eq!(sorted_codes("class C { static void M() { return; return; } }"), [162]);
    }

    #[test]
    fn unused_local_value_is_cs0219_only_for_a_constant() {
        assert_eq!(sorted_codes("class C { void M() { int a = 5; } }"), [219]);
        assert_eq!(sorted_codes("class C { void M() { string s = \"x\"; } }"), [219]);
        assert_eq!(
            sorted_codes("class C { int S() { return 0; } void M() { int a = S(); } }"),
            []
        );
        assert_eq!(
            sorted_codes("class C { void M(int p) { int a = p + 1; } }"),
            []
        );
        assert_eq!(sorted_codes("class C { void M() { int a; } }"), [168]);
    }

    #[test]
    fn multiple_entry_points_is_cs0017() {
        assert_eq!(
            sorted_codes("class A { static void Main() {} } class B { static void Main() {} }"),
            [17]
        );
        assert_eq!(
            sorted_codes("class A { static void Main() {} static void Main(int x) {} }"),
            []
        );
        assert_eq!(
            sorted_codes("class A { void Main() {} } class B { static void Main() {} }"),
            []
        );
    }

    /// The entry-point rules the TARGET decides: `CS5001` for none where one was asked for, and
    /// `CS0017` only where an executable is actually being produced.
    ///
    #[test]
    fn the_target_decides_the_entry_point_rules() {
        let codes = |unit: &str, target: OutputKind| {
            let parsed = parse_compilation_unit(unit).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_options(
                &parsed,
                &[],
                BindOptions {
                    target,
                    ..BindOptions::default()
                },
            )
            .iter()
            .map(Diagnostic::code)
            .collect();
            codes.sort_unstable();
            codes
        };
        let good = "class P { static void Main() {} }";
        let none = "class P { static void Go() {} }";
        let two = "class A { static void Main() {} } class B { static void Main() {} }";

        assert_eq!(codes(good, OutputKind::Executable), []);
        assert_eq!(codes(none, OutputKind::Executable), [5001]);
        assert_eq!(codes(two, OutputKind::Executable), [17]);

        assert_eq!(codes(good, OutputKind::Library), []);
        assert_eq!(codes(none, OutputKind::Library), []);
        assert_eq!(codes(two, OutputKind::Library), []);

        assert_eq!(codes(none, OutputKind::Inferred), []);
        assert_eq!(codes(two, OutputKind::Inferred), [17]);

        assert_eq!(codes("class P<T> { static void Main() {} }", OutputKind::Executable), [5001]);
        assert_eq!(
            codes("class O<T> { class I { static void Main() {} } }", OutputKind::Executable),
            [5001]
        );
        assert_eq!(codes("class P { static void Main<T>() {} }", OutputKind::Executable), [5001]);
        assert_eq!(
            codes("class O { class I { static void Main() {} } }", OutputKind::Executable),
            []
        );
        assert_eq!(
            codes(
                "class G<T> { static void Main() {} } class P { static void Main() {} }",
                OutputKind::Executable
            ),
            []
        );
    }

    #[test]
    fn instance_member_in_static_method_is_cs0120() {
        assert_eq!(
            sorted_codes("class C { int x = 0; static int M() { return x; } }"),
            [120]
        );
        assert_eq!(
            sorted_codes("class C { void Foo() {} static void M() { Foo(); } }"),
            [120]
        );
        assert_eq!(
            sorted_codes("class C { int P { get { return 1; } } static int M() { return P; } }"),
            [120]
        );
        assert_eq!(
            sorted_codes(
                "class C { static int x = 0; static int Foo() { return 1; } \
                 static int M() { return x + Foo(); } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes("class C { int x = 0; int M() { return x; } }"),
            []
        );
    }

    #[test]
    fn calling_what_is_not_a_method_is_cs0149_cs1955_or_cs0118() {
        assert_eq!(sorted_codes("class C { static void M() { int x = 1; x(); } }"), [149]);
        assert_eq!(sorted_codes("class C { static void M(int p) { p(); } }"), [149]);
        assert_eq!(sorted_codes("class C { static void M() { 1(); } }"), [149]);
        assert_eq!(
            sorted_codes("class C { static int G() { return 1; } static void M() { G()(); } }"),
            [149]
        );
        assert_eq!(
            sorted_codes("class C { static void M(int[] a) { a[0](); } }"),
            [149]
        );
        assert_eq!(sorted_codes("class C { static void M() { const int c = 1; c(); } }"), [149]);
        assert_eq!(sorted_codes("class C { static int F = 0; static void M() { F(); } }"), [1955]);
        assert_eq!(
            sorted_codes("class C { static int F = 0; static void M() { C.F(); } }"),
            [1955]
        );
        assert_eq!(sorted_codes("class C { int f = 0; void M() { this.f(); } }"), [1955]);
        assert_eq!(
            sorted_codes("class C { static int P { get { return 1; } } static void M() { P(); } }"),
            [1955]
        );
        assert_eq!(sorted_codes("class C { static void M() { C(); } }"), [1955]);
        assert_eq!(
            sorted_codes("namespace N { class D { } } class C { static void M() { N(); } }"),
            [118]
        );
        assert_eq!(sorted_codes("class C { static void M() { int x = 1; x<int>(); } }"), [307]);
        assert_eq!(
            sorted_codes("class C { static int F = 0; static void M() { F<int>(); } }"),
            [307]
        );
        assert_eq!(sorted_codes("class C { static void M() { C<int>(); } }"), [308]);
        assert_eq!(
            sorted_codes("namespace N { class D { } } class C { static void M() { N<int>(); } }"),
            [307]
        );
        assert_eq!(
            sorted_codes("class C { static void M() { int x = 1; x(missing); } }"),
            [103, 149]
        );
        assert_eq!(sorted_codes("class C { static void M() { var x = missing; x(); } }"), [103]);
    }

    #[test]
    fn this_in_static_method_is_cs0026() {
        assert_eq!(
            sorted_codes("class C { static object M() { return this; } }"),
            [26]
        );
        assert_eq!(
            sorted_codes("class C { int x = 0; int R() { return x; } static int M() { return this.x; } }"),
            [26]
        );
        assert_eq!(
            sorted_codes("class C { int x = 0; int M() { return this.x; } }"),
            []
        );
    }

    #[test]
    fn undefined_type_in_declaration_position_is_cs0246() {
        assert_eq!(sorted_codes("class C { Widget w; }"), [246]);
        assert_eq!(sorted_codes("class C { void M(Widget w) {} }"), [246]);
        assert_eq!(
            sorted_codes(
                "namespace N { class Helper {} \
                 class C { Helper h = null; class Inner {} Inner i = null; \
                 Helper GetH() { return h; } Inner GetI() { return i; } \
                 void M(Helper x, Inner y) {} } }"
            ),
            []
        );
    }

    #[test]
    fn a_simple_name_shared_by_two_namespaces_binds_the_scope_local_type_in_every_position() {
        assert_eq!(
            sorted_codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public enum Marker { B = 0 } \
                 public class User { \
                     private Marker _field; \
                     public Marker Prop { get { return _field; } } \
                     public Marker Give() { return _field; } \
                     public void Take(Marker m) { _field = m; } \
                     public static int Core(out Marker r) { r = Marker.B; return 1; } \
                     public int Use() { Marker r; return Core(out r); } } }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public class User { private Marker _field; } }"
            ),
            [246]
        );
    }

    #[test]
    fn an_override_signature_qualifies_a_simple_name_by_scope_not_by_world_uniqueness() {
        use crate::symbols::{Accessibility, MethodSymbol, Model, TypeInfo, TypeKind};

        fn object_model() -> Model {
            let mut model = Model::new();
            let object = TypeInfo::new("System", "Object", TypeKind::Class);
            model.insert(object);
            model
        }
        let codes = |unit: &str| {
            let unit = parse_compilation_unit(unit).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, object_model())
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes
        };

        assert_eq!(
            codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public enum Marker { B = 0 } \
                 public abstract class Base { \
                     public abstract bool Take(Marker m); \
                     public abstract Marker Give(); } \
                 public class Derived : Base { \
                     public override bool Take(Marker m) { return m == Marker.B; } \
                     public override Marker Give() { return Marker.B; } } }"
            ),
            []
        );
        assert_eq!(
            codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public enum Marker { B = 0 } \
                 public class Base { public virtual bool Take(Marker m) { return false; } } \
                 public class Derived : Base { \
                     public override bool Take(Marker m) { return m == Marker.B; } } }"
            ),
            []
        );
        assert_eq!(
            codes(
                "namespace Some.Where { public enum Kind { A = 0 } } \
                 public abstract class Base { public abstract bool Use(Derived.Kind k); } \
                 public class Derived : Base { \
                     public enum Kind { P = 0 } \
                     public override bool Use(Kind k) { return k == Kind.P; } }"
            ),
            []
        );
        assert_eq!(
            codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public enum Marker { B = 0 } \
                 public class Base { public virtual bool Take(Marker m) { return false; } } \
                 public class Derived : Base { \
                     public override bool Take(int m) { return m == 0; } } }"
            ),
            [115]
        );
        assert_eq!(
            codes(
                "namespace Some.Where { public enum Marker { A = 0 } } \
                 namespace Other.Place { public enum Marker { B = 0 } \
                 public class Base { public virtual Marker Give() { return Marker.B; } } \
                 public class Derived : Base { \
                     public override int Give() { return 0; } } }"
            ),
            [508]
        );
    }

    #[test]
    fn duplicate_type_in_namespace_is_cs0101() {
        assert_eq!(sorted_codes("class C {} class C {}"), [101]);
        assert_eq!(sorted_codes("class C {} struct C {}"), [101]);
        assert_eq!(sorted_codes("enum E { A } class E {}"), [101]);
        assert_eq!(sorted_codes("namespace N { class C {} class C {} }"), [101]);
        assert_eq!(
            sorted_codes("namespace N { class C {} } namespace N { class C {} }"),
            [101]
        );
        assert_eq!(
            sorted_codes("namespace A { class C {} } namespace B { class C {} }"),
            []
        );
    }

    #[test]
    fn void_as_operator_is_cs0039() {
        assert_eq!(
            sorted_codes("class P { static void V() {} static object M() { return V() as object; } }"),
            [39]
        );
        assert_eq!(
            sorted_codes("class P { static string M(object o) { return o as string; } }"),
            []
        );
    }

    #[test]
    fn out_of_range_constant_is_cs0031() {
        assert_eq!(sorted_codes("class C { byte M() { byte b = 256; return b; } }"), [31]);
        assert_eq!(sorted_codes("class C { short M() { short s = 100000; return s; } }"), [31]);
        assert_eq!(sorted_codes("class C { ulong M() { ulong u = -1; return u; } }"), [31]);
        assert_eq!(
            sorted_codes("class C { byte M() { byte b; b = 256; return b; } }"),
            [31]
        );
        assert_eq!(sorted_codes("class C { byte M() { byte b = 200; return b; } }"), []);
        assert_eq!(
            sorted_codes("class C { byte M(int p) { byte b = p; return b; } }"),
            [266]
        );
        assert_eq!(
            sorted_codes("class C { int M() { int i = 2147483648; return i; } }"),
            [266]
        );
    }

    #[test]
    fn binds_field_initializers() {
        let codes = sorted_codes("class C { public int x = \"s\"; public int y = 1; public long n = 2; }");
        assert_eq!(codes, [29]);
    }

    #[test]
    fn extern_declaration_bodies_do_not_require_returns_or_out_assignments() {
        let source = "class C { public extern C(out int value); \
            static extern C(); extern ~C(); \
            public static extern int operator +(C value); \
            public static extern implicit operator int(C value); }";
        let unit = parse_compilation_unit(source).unit;
        let errors: Vec<_> = bind_compilation_unit(&unit).into_iter()
            .filter(|diagnostic| diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error)
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn extern_declaration_bodies_have_no_implicit_base_call() {
        let source = "class Base { protected Base(int value) { } } \
            class C : Base { public extern C(); }";
        assert_eq!(sorted_codes(source), [824]);
        assert!(sorted_codes(&source.replace("extern C();", "C() { }")).contains(&7036));
    }

    #[test]
    fn external_events_cannot_supply_accessor_bodies() {
        for version in LanguageVersion::ALL_SELECTABLE {
            let source = "delegate void D(); class C { public extern event D E { add { } remove { } } }";
            assert_eq!(
                sorted_codes_parsed_at(source, version),
                [(CodeNamespace::Cs, 179), (CodeNamespace::Cs, 179)],
                "{version:?}"
            );
            for member in ["public extern event D E;", "public event D E { add { } remove { } }"] {
                let valid = alloc::format!("delegate void D(); class C {{ {member} }}");
                assert!(sorted_codes_parsed_at(&valid, version).is_empty(), "{version:?}: {member}");
            }
        }
    }

    #[test]
    fn extern_declaration_bodies_cannot_supply_managed_implementations() {
        for member in [
            "public extern C() { }",
            "static extern C() { }",
            "extern ~C() { }",
            "public static extern int operator +(C value) { return 1; }",
            "public static extern implicit operator int(C value) { return 1; }",
        ] {
            let source = alloc::format!("class C {{ {member} }}");
            assert_eq!(sorted_codes(&source), [179], "{member}");
        }
    }

    #[test]
    fn member_soundness_diagnostics() {
        assert_eq!(sorted_codes("class C { void M(); }"), [501]);
        assert_eq!(sorted_codes("struct S { void M(); }"), [501]);
        assert_eq!(
            sorted_codes("abstract class C { public abstract void M(); }"),
            []
        );
        assert_eq!(sorted_codes("class C { static extern int E(); }"), [626]);
        assert_eq!(sorted_codes("interface I { void M(); }"), []);
        assert_eq!(sorted_codes("class C { void M() {} }"), []);
        assert_eq!(sorted_codes("class C { const int X; }"), [145]);
        assert_eq!(sorted_codes("class C { const int X = 5; }"), []);
        assert_eq!(sorted_codes("interface I { int x; }"), [525]);
        assert_eq!(sorted_codes("interface I { const int X = 5; }"), []);
    }

    #[test]
    fn auto_implemented_property_is_cs8022() {
        assert_eq!(sorted_codes_iso1("class C { int P { get; set; } }"), [8022]);
        assert_eq!(sorted_codes_iso1("struct S { int P { get; } }"), [8022]);
        assert_eq!(
            sorted_codes("abstract class C { public abstract int P { get; set; } }"),
            []
        );
        assert_eq!(sorted_codes("interface I { int P { get; set; } }"), []);
        assert_eq!(sorted_codes("class C { extern int P { get; set; } }"), [626, 626]);
        assert_eq!(
            sorted_codes("class C { int _f; int P { get { return _f; } set { _f = value; } } }"),
            []
        );
    }

    #[test]
    fn static_class_is_gated_cs8022() {
        assert_eq!(sorted_codes_iso1("static class C { }"), [8022]);
        assert_eq!(
            sorted_codes_iso1("static class C { public static int F() { return 1; } }"),
            [8022]
        );
        assert_eq!(sorted_codes("sealed class C { }"), []);
        assert_eq!(sorted_codes("abstract class C { }"), []);
    }

    #[test]
    fn abstract_and_virtual_member_soundness() {
        assert_eq!(sorted_codes("class C { public abstract void M(); }"), [513]);
        assert_eq!(
            sorted_codes("abstract class C { protected abstract void M(); }"),
            []
        );
        assert_eq!(sorted_codes("interface I { void M(); }"), []);
        assert_eq!(sorted_codes("class C { private virtual void M() {} }"), [621]);
        assert_eq!(sorted_codes("class C { virtual void M() {} }"), [621]);
        assert_eq!(sorted_codes("class C { abstract void M(); }"), [621]);
        assert_eq!(sorted_codes("class C { public virtual void M() {} }"), []);
        assert_eq!(sorted_codes("class C { protected virtual void M() {} }"), []);
        assert_eq!(sorted_codes("struct S { virtual void M() {} }"), [621]);
        assert_eq!(sorted_codes("struct S { abstract void M(); }"), [621]);
    }

    #[test]
    fn cs0534_unimplemented_inherited_abstract_member() {
        assert_eq!(
            sorted_codes("abstract class B { public abstract void M(); } class D : B {}"),
            [534]
        );
        assert_eq!(
            sorted_codes(
                "abstract class B { public abstract void M(); } \
                 class D : B { public override void M() {} }"
            ),
            []
        );
        assert_eq!(
            sorted_codes(
                "abstract class B { public abstract void M(); public abstract int N(int x); } \
                 class D : B {}"
            ),
            [534, 534]
        );
        assert_eq!(
            sorted_codes("abstract class B { public abstract void M(); } abstract class D : B {}"),
            []
        );
        assert_eq!(
            sorted_codes(
                "abstract class A { public abstract void M(); } \
                 class B : A { public override void M() {} } \
                 class C : B {}"
            ),
            []
        );
    }

    #[test]
    fn cs0115_override_matches_no_base_method() {
        use crate::symbols::{Accessibility, MethodSymbol, Model, TypeInfo, TypeKind};

        fn object_model() -> Model {
            let mut model = Model::new();
            let mut object = TypeInfo::new("System", "Object", TypeKind::Class);
            object.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: false,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: "ToString".into(),
                return_type: TypeSymbol::Special(SpecialType::String),
                parameters: Vec::new(),
                parameter_info: Vec::new(),
                is_static: false,
                is_params: false,
                is_vararg: false,
                is_virtual: true,
                is_abstract: false,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::Public,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: Vec::new(),
                type_parameter_constraints: Vec::new(),
            });
            model.insert(object);
            model
        }
        let codes = |unit: &str| {
            let unit = parse_compilation_unit(unit).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, object_model())
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes
        };

        assert_eq!(codes("class C { public override void M() {} }"), [115]);
        assert_eq!(
            codes(
                "class B { public virtual void M() {} } \
                 class D : B { public override void M() {} }"
            ),
            []
        );
        assert_eq!(
            codes("class C { public override string ToString() { return null; } }"),
            []
        );
        assert_eq!(
            codes(
                "class B { public virtual void M(int x) {} } \
                 class D : B { public override void M(string x) {} }"
            ),
            [115]
        );
    }

    #[test]
    fn an_endless_loop_with_a_reachable_break_completes_and_a_conditional_assigns_on_both_arms() {
        let codes = |source: &str| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit(&unit)
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("class C { static int M() { while (true) { break; } } }"), [161]);
        assert_eq!(codes("class C { static int M() { for (;;) { break; } } }"), [161]);
        assert_eq!(
            codes("class C { static int M() { int v; while (true) { break; } return v; } }"),
            [165]
        );
        assert_eq!(codes("class C { static int M() { while (true) { return 1; } } }"), []);
        assert_eq!(
            codes("class C { static int M(int x) { while (true) { switch (x) { default: break; } } } }"),
            []
        );
        assert_eq!(codes("class C { static int M() { while (true) { return 1; break; } } }"), [162]);

        assert_eq!(
            codes("class C { static int M(bool c) { int v; int t = c ? (v = 1) : 0; return v + t; } }"),
            [165]
        );
        assert_eq!(
            codes("class C { static int M(bool c) { int v; return c ? (v = 1) : v; } }"),
            [165]
        );
        assert_eq!(
            codes("class C { static int M(bool c) { int v; int t = c ? (v = 1) : (v = 2); return v + t; } }"),
            []
        );
        assert_eq!(
            codes("class C { static int M(bool c) { int v; return (v = 1) == 1 ? v : v; } }"),
            []
        );
    }

    #[test]
    fn the_unsafe_gate_covers_every_unit_of_a_multi_file_compilation() {
        let bind = |sources: &[&str], option_missing: bool| {
            let units: Vec<_> = sources
                .iter()
                .map(|s| parse_compilation_unit(s).unit)
                .collect();
            let mut codes: Vec<u16> =
                bind_compilation_units_with_references_and_options(&units, &[], option_missing)
                    .iter()
                    .flatten()
                    .map(Diagnostic::code)
                    .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };
        const SAFE: &str = "class Main2 { static int Main() { return 42; } }";
        const UNSAFE: &str = "class Poke { static unsafe void P() { } }";

        assert_eq!(bind(&[UNSAFE], true), [227]);
        assert_eq!(bind(&[SAFE, UNSAFE], true), [227]);
        assert_eq!(bind(&[UNSAFE, SAFE], true), [227]);
        assert_eq!(bind(&[UNSAFE], false), []);
        assert_eq!(bind(&[SAFE, UNSAFE], false), []);
        assert_eq!(bind(&[SAFE, "class Other { }"], true), []);
    }

    #[test]
    fn a_local_constant_does_not_outlive_its_block() {
        let codes = |body: &str| {
            let source = alloc::format!("class C {{ static int M() {{ {body} }} }}");
            let unit = parse_compilation_unit(&source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit(&unit)
                .iter()
                .map(Diagnostic::code)
                .filter(|code| *code == 103)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("{ const int hidden = 42; } return hidden;"), [103]);
        assert_eq!(codes("const int k = 42; return k;"), []);
        assert_eq!(codes("const int k = 42; { return k; } "), []);
        assert_eq!(codes("{ const int k = 42; return k; } "), []);
        assert_eq!(codes("{ const int a = 1; } { const int b = 2; return b; }"), []);
        assert_eq!(
            codes("int t = 0; for (int i = 0; i < 2; i++) { const int s = 5; t += s; } return t;"),
            []
        );
    }

    #[test]
    fn a_compound_assignment_to_an_indexer_is_a_read_modify_write() {
        const INDEXER: &str = "class C { public int this[int i] { get { return 0; } set { } } \
                               static C Next() { return null; } ";

        let codes = |body: &str| {
            let source = alloc::format!("{INDEXER} static void M() {{ {body} }} }}");
            let unit = parse_compilation_unit(&source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit(&unit)
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("C c = new C(); c[0] += 1;"), []);
        assert_eq!(
            codes("C c = new C(); c[0] -= 1; c[0] *= 2; c[0] /= 2; c[0] %= 2;"),
            []
        );
        assert_eq!(
            codes("C c = new C(); c[0] |= 1; c[0] &= 1; c[0] ^= 1; c[0] <<= 1; c[0] >>= 1;"),
            []
        );
        assert_eq!(codes("C c = new C(); int x = (c[0] += 1); x = x;"), []);
        assert_eq!(
            codes("C c = new C(); int k = 1; c[k] += 1; c[k - 1] += 1; c[-k] += 1;"),
            []
        );

        assert_eq!(codes("Next()[0] += 1;"), []);
        assert_eq!(codes("C c = new C(); c[c[0]] += 1;"), []);
    }

    #[test]
    fn a_nested_type_of_a_referenced_type_is_nameable() {
        use crate::symbols::{Model, TypeInfo, TypeKind};

        let model_with_nested = || {
            let mut model = Model::new();
            model.insert(TypeInfo::new("System", "Object", TypeKind::Class));
            let mut outer = TypeInfo::new("Lib", "Outer", TypeKind::Class);
            outer.is_external = true;
            model.insert(outer);
            let mut nested = TypeInfo::new("Lib.Outer", "Inner", TypeKind::Class);
            nested.is_external = true;
            nested.enclosing = Some("Lib.Outer".into());
            model.insert(nested);
            model
        };
        let codes = |source: &str| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, model_with_nested())
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };

        assert_eq!(codes("class C { void M(Lib.Outer.Inner x) { } }"), []);
        assert_eq!(codes("class C { void M(Lib.Outer x) { } }"), []);
        assert_eq!(codes("using Lib; class C { void M(Outer.Inner x) { } }"), []);
        assert_eq!(codes("class C { void M(Inner x) { } }"), [246]);
    }

    #[test]
    fn cs0507_a_protected_internal_base_takes_a_different_override_spelling_across_assemblies() {
        use crate::symbols::{Accessibility, MethodSymbol, Model, TypeInfo, TypeKind};

        fn model_with(seam_is_external: bool) -> Model {
            let mut model = Model::new();
            let mut object = TypeInfo::new("System", "Object", TypeKind::Class);
            object.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: false,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: "ToString".into(),
                return_type: TypeSymbol::Special(SpecialType::String),
                parameters: Vec::new(),
                parameter_info: Vec::new(),
                is_static: false,
                is_params: false,
                is_vararg: false,
                is_virtual: true,
                is_abstract: false,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::Public,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: Vec::new(),
                type_parameter_constraints: Vec::new(),
            });
            model.insert(object);
            let mut seam = TypeInfo::new("", "Seam", TypeKind::Class);
            seam.is_external = seam_is_external;
            seam.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: false,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: "Read".into(),
                return_type: TypeSymbol::Special(SpecialType::Int32),
                parameters: vec![TypeSymbol::Special(SpecialType::Int32)],
                parameter_info: Vec::new(),
                is_static: false,
                is_params: false,
                is_vararg: false,
                is_virtual: false,
                is_abstract: true,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::ProtectedInternal,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: Vec::new(),
                type_parameter_constraints: Vec::new(),
            });
            model.insert(seam);
            model
        }
        let codes = |source: &str, seam_is_external: bool| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> =
                bind_compilation_unit_with_model(&unit, model_with(seam_is_external))
                    .iter()
                    .map(Diagnostic::code)
                    .collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };
        let drv = |spelling: &str| {
            format!("class Drv : Seam {{ {spelling} override int Read(int ch) {{ return ch; }} }}")
        };

        assert_eq!(codes(&drv("protected"), true), []);
        assert_eq!(codes(&drv("protected internal"), true), [507]);
        assert_eq!(codes(&drv("public"), true), [507]);

        assert_eq!(codes(&drv("protected internal"), false), []);
        assert_eq!(codes(&drv("protected"), false), [507]);
        assert_eq!(codes(&drv("public"), false), [507]);
    }

    #[test]
    fn assign_to_a_method_group_is_cs1656() {
        assert_eq!(
            sorted_codes("class C { void M() {} void S() { M = null; } }"),
            [1656]
        );
    }

    #[test]
    fn null_to_a_value_type_is_cs0037() {
        assert_eq!(sorted_codes("class C { int x = null; }"), [37]);
        assert_eq!(sorted_codes("struct P {} class C { public P p = null; }"), [37]);
        assert_eq!(sorted_codes("class C { public object o = null; }"), []);
        assert_eq!(sorted_codes("class C { public int x = \"s\"; }"), [29]);
    }

    #[test]
    fn a_type_used_as_a_value_is_cs0119() {
        assert_eq!(
            sorted_codes("class C { static int Run() { int y = C; return 0; } }"),
            [119]
        );
    }

    #[test]
    fn a_clean_program_has_no_diagnostics() {
        let codes = sorted_codes(
            "namespace App { \
                class Math { int Twice(int n) { return n + n; } } \
             }",
        );
        assert_eq!(codes, []);
    }

    #[test]
    fn binds_a_program_against_a_reference_model() {
        use crate::symbols::{MethodSymbol, Model, TypeInfo, TypeKind};

        let mut bcl = Model::new();
        let mut console = TypeInfo::new("System", "Console", TypeKind::Class);
        console.methods.push(MethodSymbol {
            is_accessor: false,
            is_operator: false,
            return_required_modifiers: Vec::new(),
            explicit_interface: None,
            name: "WriteLine".into(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            parameters: alloc::vec![TypeSymbol::Special(SpecialType::String)],
            parameter_info: Vec::new(),
            is_static: true,
            is_params: false,
            is_vararg: false,
            is_virtual: false,
            is_abstract: false,
            is_override: false,
            is_sealed: false,
            accessibility: crate::symbols::Accessibility::Public,
            conditional: Vec::new(),
            sets_required_members: false,
            uninstantiated_parameters: None,
            type_parameters: Vec::new(),
            type_parameter_constraints: Vec::new(),
        });
        bcl.insert(console);

        let bind = |source: &str| {
            let unit = parse_compilation_unit(source).unit;
            let mut codes: Vec<u16> = bind_compilation_unit_with_model(&unit, bcl.clone())
                .iter()
                .map(Diagnostic::code)
                .collect();
            codes.sort_unstable();
            codes
        };

        assert_eq!(
            bind("using System; class P { void M() { Console.WriteLine(\"hi\"); } }"),
            []
        );
        assert_eq!(
            bind("using System; class P { void M() { Console.WriteLine(123); } }"),
            [1503]
        );
        assert_eq!(
            bind("class P { void M() { Console.WriteLine(\"hi\"); } }"),
            [103]
        );
    }

    /// The diagnostic half of implicitly typed locals (C# 3.0 spec, 8.5.1 and 8.8.4).
    ///
    /// **THE OTHER HALF IS A PARITY HARNESS, AND NEITHER INSTRUMENT CAN DO THIS ONE'S JOB.** A
    /// harness that compiles and RUNS each probe is the only way to see which type was inferred --
    /// but when both compilers reject a program it scores them SAME, and cannot tell `CS0818` from
    /// the `CS0246` this feature exists to stop reporting. So the codes are pinned here and the
    /// inferred types are pinned there.
    ///
    #[test]
    fn implicitly_typed_locals_report_cscs_codes() {
        use crate::diagnostic::CodeNamespace;
        let v3 = LanguageVersion::CSharp3;
        let cs = |code| (CodeNamespace::Cs, code);

        assert_eq!(
            sorted_codes_parsed_at("class P { static int M() { var x = 5; return x; } }", v3),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "class P { static int M() { var t = 0; for (var i = 0; i < 2; i++) { t = t + i; } return t; } }",
                v3
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                "class P { static int M(int[] a) { var t = 0; foreach (var n in a) { t = t + n; } return t; } }",
                v3
            ),
            []
        );

        assert_eq!(
            sorted_codes_parsed_at("class P { static void M() { var x; } }", v3),
            [cs(818)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static int M() { var x = 1, y = 2; return x + y; } }", v3),
            [cs(819)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static void M() { var y = { 1, 2, 3 }; } }", v3),
            [cs(820)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static void M() { var z = null; } }", v3),
            [cs(815)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static void N() { } static void M() { var v = N(); } }", v3),
            [cs(815)]
        );

        assert_eq!(
            sorted_codes_parsed_at("class P { static void M() { const var c = 1; } }", v3),
            [cs(822)]
        );

        assert_eq!(
            sorted_codes_parsed_at("class P { static var f = 1; }", v3),
            [cs(825)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static void N(var p) { } }", v3),
            [cs(825)]
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static var N() { return 1; } }", v3),
            [cs(825)]
        );

        assert_eq!(
            sorted_codes_parsed_at("class var { } class P { static var M() { return new var(); } }", v3),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at("class var { } class P { public static var f = null; }", v3),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at("class P { static int M() { int var = 3; var x = 5; return var + x; } }", v3),
            []
        );
    }

    /// `using` accepts a resource whose `IDisposable` comes from a BASE CLASS (15.13 / CS1674).
    ///
    ///
    /// **THE LAST TWO ROWS ARE THE POINT.** Widening a walk until the failing case passes also
    /// makes every case pass, and a table of things that should compile cannot tell the two apart.
    /// A type that implements nothing must STILL be refused, and so must one whose base implements
    /// some other interface.
    #[test]
    fn using_accepts_a_resource_that_inherits_idisposable() {
        use crate::diagnostic::CodeNamespace;
        let corlib = "namespace System { public interface IDisposable { void Dispose(); } } ";
        let v1 = LanguageVersion::CSharp1;

        assert_eq!(
            sorted_codes_parsed_at(
                &alloc::format!(
                    "{corlib} class R : System.IDisposable {{ public void Dispose() {{ }} }} \
                     class P {{ static void M() {{ using (R r = new R()) {{ }} }} }}"
                ),
                v1
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &alloc::format!(
                    "{corlib} class B : System.IDisposable {{ public void Dispose() {{ }} }} \
                     class R : B {{ }} \
                     class P {{ static void M() {{ using (R r = new R()) {{ }} }} }}"
                ),
                v1
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &alloc::format!(
                    "{corlib} class B : System.IDisposable {{ public void Dispose() {{ }} }} \
                     class M1 : B {{ }} class R : M1 {{ }} \
                     class P {{ static void M() {{ using (R r = new R()) {{ }} }} }}"
                ),
                v1
            ),
            []
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &alloc::format!(
                    "{corlib} class R {{ }} \
                     class P {{ static void M() {{ using (R r = new R()) {{ }} }} }}"
                ),
                v1
            ),
            [(CodeNamespace::Cs, 1674)]
        );
        assert_eq!(
            sorted_codes_parsed_at(
                &alloc::format!(
                    "{corlib} interface IOther {{ void Other(); }} \
                     class B : IOther {{ public void Other() {{ }} }} \
                     class R : B {{ }} \
                     class P {{ static void M() {{ using (R r = new R()) {{ }} }} }}"
                ),
                v1
            ),
            [(CodeNamespace::Cs, 1674)]
        );
    }

    /// The rung gate for implicitly typed locals: C# 3.0, refused below it by NAME.
    ///
    ///
    #[test]
    fn implicitly_typed_locals_are_gated_below_csharp3() {
        use crate::diagnostic::CodeNamespace;
        let local = "class P { static int M() { var x = 5; return x; } }";
        let each = "class P { static int M(int[] a) { int t = 0; foreach (var n in a) { t = t + n; } return t; } }";

        assert_eq!(
            sorted_codes_parsed_at(local, LanguageVersion::CSharp1),
            [(CodeNamespace::Cs, 8022)]
        );
        assert_eq!(
            sorted_codes_parsed_at(local, LanguageVersion::CSharp2),
            [(CodeNamespace::Cs, 8023)]
        );
        assert_eq!(sorted_codes_parsed_at(local, LanguageVersion::CSharp3), []);
        assert_eq!(
            sorted_codes_parsed_at(each, LanguageVersion::CSharp1),
            [(CodeNamespace::Cs, 8022)]
        );
        assert_eq!(sorted_codes_parsed_at(each, LanguageVersion::CSharp3), []);

        assert_eq!(
            sorted_codes_parsed_at(
                "class var { } class P { static var M() { return new var(); } }",
                LanguageVersion::CSharp1
            ),
            []
        );
    }

    /// A lambda converts to a compatible delegate type even when a method or
    /// constructor parameter supplies that type (C# 3.0 spec, 6.5, Anonymous
    /// function conversions, and 7.4.3.1, Applicable function member).
    #[test]
    fn a_lambda_takes_the_delegate_type_of_its_destination() {
        let v11 = LanguageVersion::CSharp11;
        let program = |body: &str| {
            alloc::format!(
                "delegate void D();                  class B {{ public event D E; public void Raise() {{ E(); }} }}                  class T {{ public T(D d) {{ }} }}                  class P {{ static void Run(D d) {{ d(); }} void M(B b) {{ {body} }} }}"
            )
        };
        for body in [
            "D d = new D(() => { });",
            "D d = new D((() => { }));",
            "b.E += () => { };",
            "b.E -= () => { };",
            "D d = null; d += () => { };",
            "Run(() => { });",
            "Run((() => { }));",
            "new T(() => { });",
        ] {
            assert_eq!(sorted_codes_parsed_at(&program(body), v11), [], "{body}");
        }
    }

    /// An async method's return type that does not RESOLVE is not the wrong type: its own
    /// diagnostic is the report and csc adds no CS1983 to it -- a `Task<T>` written there too,
    /// which draws nothing else. A type that resolves and is not task-like keeps its CS1983.
    #[test]
    fn an_unresolved_async_return_type_draws_no_cs1983() {
        let v11 = LanguageVersion::CSharp11;
        let codes = sorted_codes_parsed_at(
            "class P { static async Task<int> F() { return 1; } }",
            v11,
        );
        assert!(!codes.is_empty(), "the unresolved type reports itself");
        assert!(!codes.contains(&(CodeNamespace::Lam, 1)), "{codes:?}");
        assert!(!codes.iter().any(|&(_, code)| code == 1983), "{codes:?}");
        let codes = sorted_codes_parsed_at("class P { static async Nope F() { } }", v11);
        assert!(!codes.iter().any(|&(_, code)| code == 1983), "{codes:?}");
        assert!(!codes.contains(&(CodeNamespace::Lam, 1)), "{codes:?}");
        let codes = sorted_codes_parsed_at("class P { static async int F() { return 1; } }", v11);
        assert!(codes.contains(&(CodeNamespace::Cs, 1983)), "{codes:?}");
    }
}
