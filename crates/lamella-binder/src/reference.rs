//! Loading a reference assembly's types into the binder's [`Model`].

use crate::bound::integer_literal;
use crate::declaration::{qualified_type_name, real_constant, source_type_names};
use crate::special::SpecialType;
use crate::symbols::{
    TypeParameterConstraints,
    Accessibility, AttributeClassMetadata, EventSymbol, FieldSymbol, MethodSymbol, Model, PropertySymbol, TypeInfo,
    ObsoleteMember, ObsoleteTarget, ObsoleteUse, TypeKind, Variance,
};
use crate::types::{TypeParameterOwner, TypeParameterSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use lamella_metadata::flags::{
    method_is_abstract, method_is_final, method_is_newslot, method_is_static, method_is_virtual,
};
use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, AttributeConstructors, ConstantValue, SigType, TypeName};
use lamella_syntax::ast::{CompilationUnit, Literal};

mod task_builders;

/// The attribute that carries `required` (C# 11) across an assembly boundary. There is no
/// FieldAttributes or PropertyAttributes bit for `required` -- this attribute IS the encoding, so a
/// reader that does not decode it answers "not required" for every imported member, which is an
/// answer that looks exactly like a correct one.
const REQUIRED_MEMBER_ATTRIBUTE_NAMESPACE: &str = "System.Runtime.CompilerServices";
const REQUIRED_MEMBER_ATTRIBUTE_NAME: &str = "RequiredMemberAttribute";
use lamella_syntax::token::RealSuffix;
use lamella_token::Token;

mod first;
mod obsolete_indexers;
pub(crate) mod ref_safety;
pub use first::FirstReferences;

/// Build a model of the references alone by calling [`load_assembly`] in order.
/// When two references define the same top-level type, keep the definition
/// visible to `compiling_assembly` if only one is visible. Otherwise, keep the
/// later definition. Take nested types only from the assembly that supplies
/// the chosen definition.
///
/// A compiler binds against a copy of this and emits from another, so the two resolve against the
/// same members and every reference is read once per compilation.
#[must_use]
pub fn load_references(references: &[Assembly], compiling_assembly: &str) -> Model {
    let mut model = Model::new();
    for reference in references {
        load_assembly(&mut model, reference, compiling_assembly);
    }
    settle_references(&mut model, references);
    model
}

/// What only all of the references together say, once each of them is in `model`.
fn settle_references(model: &mut Model, references: &[Assembly]) {
    model.buffer_element_assembly = buffer_element_identity(model, references);
    model.unreferenced_types = unreferenced_types(model, references);
    settle_init_markers(model, references);
}

/// The namespace and the name of the type that marks an `init` setter.
pub(crate) const INIT_MARKER: (&str, &str) = ("System.Runtime.CompilerServices", "IsExternalInit");

/// Chooses the `IsExternalInit` that this program's `init` setters name, and records each setter of a
/// reference that names another one. A library for .NET Standard 2.0 has to declare the type itself, and a
/// call finds the setter only by the type that stands in its signature (ECMA-335 1st ed II.7.1.1, modreq and
/// modopt). The core library's type comes before a public one of another library, and an internal one serves
/// only the library that has it.
fn settle_init_markers(model: &mut Model, references: &[Assembly]) {
    let (namespace, name) = INIT_MARKER;
    let declaring: Vec<_> = references.iter()
        .filter_map(|assembly| Some((assembly, assembly.find_type(namespace, name)?)))
        .collect();
    let chosen = declaring.iter().find(|(assembly, _)| assembly.is_core_library())
        .or_else(|| declaring.iter().find(|(_, marker)| marker.is_public()));
    let chosen = chosen.and_then(|(assembly, _)| assembly.assembly_name());
    if let Some(chosen) = chosen {
        model.take_init_marker_from(namespace, name, chosen);
    }
    let others: BTreeSet<&str> = declaring.iter()
        .filter_map(|(assembly, _)| assembly.assembly_name())
        .filter(|&assembly| Some(assembly) != chosen)
        .collect();
    if others.is_empty() {
        return;
    }
    for assembly in references {
        let Some(library) = assembly.assembly_name() else { continue };
        if !others.contains(library)
            && !assembly.assembly_refs().any(|used| used.name().is_some_and(|used| others.contains(used)))
        {
            continue;
        }
        for ty in assembly.type_defs() {
            for method in ty.methods() {
                let Some(setter) = method.name().filter(|setter| setter.starts_with("set_")) else { continue };
                let Some(signature) = method.signature() else { continue };
                let owner = signature.return_type_required_modifiers.iter()
                    .find(|&&modifier| {
                        assembly.type_token_full_name(modifier)
                            .is_some_and(|(space, simple)| space == namespace && simple == name)
                    })
                    .and_then(|&modifier| signature_owner(assembly, modifier));
                let Some(owner) = owner.filter(|owner| others.contains(owner)) else { continue };
                let Some((space, simple)) = assembly.type_token_full_name(ty.token()) else { continue };
                let declared = qualified_type_name(&space, &simple);
                model.init_markers.insert((library.into(), declared.into(), setter.into()), owner.into());
            }
        }
    }
}

/// The types that a signature of a reference can name and no reference defines, each with the full name of
/// the assembly that does. A type of a referenced assembly is none of them. Nor is one whose name another
/// reference has: an assembly that forwards its types can be left out where the one that defines them is there.
fn unreferenced_types(model: &Model, references: &[Assembly]) -> BTreeMap<Box<str>, Box<str>> {
    let referenced: BTreeSet<&str> = references.iter().filter_map(Assembly::assembly_name).collect();
    let mut types = BTreeMap::new();
    for assembly in references {
        // Most programs reference every assembly that their references need, and nothing is looked up for them.
        let needed = 1..=assembly.tables().row_count(table::ASSEMBLY_REF);
        let absent: BTreeSet<u32> = needed.filter(|&row| {
            assembly.assembly_ref(row).and_then(|owner| owner.name()).is_some_and(|name| !referenced.contains(name))
        }).collect();
        if absent.is_empty() {
            continue;
        }
        let rows = assembly.tables().row_count(table::TYPE_REF);
        for token in (1..=rows).map(|row| Token::new(table::TYPE_REF, row)) {
            let mut scope = token;
            for _ in 0..rows {
                if scope.table() != table::TYPE_REF {
                    break;
                }
                let Some(outer) = assembly.type_ref(scope.row()) else { break };
                scope = outer.resolution_scope();
            }
            if scope.table() != table::ASSEMBLY_REF || !absent.contains(&scope.row()) {
                continue;
            }
            let Some(owner) = assembly.assembly_ref(scope.row()) else { continue };
            let Some(owner_name) = owner.name() else { continue };
            let Some((namespace, name)) = assembly.type_token_full_name(token) else { continue };
            if special_for_named(&namespace, &name).is_some() || model.get(&namespace, &name).is_some() {
                continue;
            }
            types.entry(qualified_type_name(&namespace, &name).into()).or_insert_with(|| {
                let (major, minor, build, revision) = owner.version();
                let key = owner.public_key_or_token();
                // The reference has the token of the key, or no key at all (ECMA-335 1st ed II.21.5,
                // AssemblyRef). A whole key is left out: its token is a hash that nothing here computes.
                let token = if key.len() == 8 {
                    key.iter().map(|byte| alloc::format!("{byte:02x}")).collect()
                } else {
                    String::from("null")
                };
                alloc::format!(
                    "{owner_name}, Version={major}.{minor}.{build}.{revision}, Culture=neutral, PublicKeyToken={token}"
                ).into()
            });
        }
    }
    types
}

/// Each assembly contributes its own definitions. A private prefix can
/// distinguish some or all of them from other definitions with the same name.
#[derive(Debug, Default, Clone)]
pub(crate) struct ReferenceRoot {
    pub(crate) assemblies: BTreeMap<Box<str>, Option<Box<str>>>,
}

#[derive(Default)]
struct Bindings<'a> {
    global: bool,
    aliases: BTreeSet<&'a str>,
}

struct PrivateScope {
    prefix: Box<str>,
    // An alias-only reference keeps every type under the prefix. An
    // ordinary reference with an alias needs it only for these names.
    collisions: Option<BTreeSet<String>>,
}

impl PrivateScope {
    fn includes(&self, full_name: impl FnOnce() -> String) -> bool {
        self.collisions.as_ref().is_none_or(|names| {
            let full = full_name();
            // A nested type uses its enclosing type's key as its namespace.
            names.contains(&full) || full.match_indices('.').any(|(i, _)| names.contains(&full[..i]))
        })
    }
}

// Count each image once, regardless of the number of aliases for it.
// Generic arity belongs to the name (ECMA-334 4th ed 10.3, Declarations).
fn imported_name_collisions(
    references: &[Assembly],
    bindings: &BTreeMap<usize, Bindings<'_>>,
    units: &[CompilationUnit],
) -> BTreeMap<usize, BTreeSet<String>> {
    let mut collisions = BTreeMap::<usize, BTreeSet<String>>::new();
    if !bindings.values().any(|b| b.global && b.aliases.iter().any(|&alias| alias != "global")) {
        return collisions;
    }
    let source = source_type_names(units);
    let mut seen = BTreeMap::new();
    for (&index, binding) in bindings {
        if !binding.global {
            continue;
        }
        let assembly = &references[index];
        for ty in assembly.type_defs() {
            let Some(TypeName { namespace, name }) = ty.name() else { continue };
            if name == "<Module>" {
                continue;
            }
            let enclosing = ty.is_nested().then(|| enclosing_full_name(&ty)).flatten();
            let full = qualified_type_name(enclosing.as_deref().unwrap_or(namespace), name);
            if let Some(other) = seen.insert(full.clone(), index) {
                collisions.entry(other).or_default().insert(full.clone());
            } else if !source.contains(&full) {
                continue;
            }
            collisions.entry(index).or_default().insert(full);
        }
    }
    collisions
}

fn reference_bindings<'a>(
    references: &[Assembly],
    aliases: &[Option<&'a str>],
) -> BTreeMap<usize, Bindings<'a>> {
    let mut images = BTreeMap::new();
    let mut bindings = BTreeMap::<usize, Bindings<'_>>::new();
    for (index, assembly) in references.iter().enumerate() {
        let first = if let Some(name) = assembly.assembly_name() {
            let identity = (name, assembly.assembly_version(), assembly.assembly_culture(), assembly.assembly_public_key());
            *images.entry(identity).or_insert(index)
        } else {
            index
        };
        let binding = bindings.entry(first).or_default();
        let alias = aliases.get(index).copied().flatten();
        binding.global |= matches!(alias, None | Some("global"));
        if let Some(alias) = alias {
            binding.aliases.insert(alias);
        }
    }
    bindings
}

/// Check the identities before the binder and image writer use simple names
/// as keys. Distinct versions of an assembly can require separate references
/// (ECMA-335 1st ed II.6.3, Referencing Assemblies). An alias on an unrelated
/// assembly leaves ordinary references alone.
#[must_use]
pub fn aliased_reference_conflicts(
    references: &[Assembly],
    aliases: &[Option<&str>],
    version: lamella_syntax::version::LanguageVersion,
) -> Vec<crate::Diagnostic> {
    use crate::DiagnosticKind;
    use lamella_syntax::span::Span;

    if !aliases.iter().flatten().any(|&name| name != "global") {
        return Vec::new();
    }
    #[derive(Default)]
    struct ReferenceCounts {
        total: usize,
        unsigned: usize,
        aliased: bool,
        unsigned_alias: bool,
    }
    let mut groups = BTreeMap::<_, ReferenceCounts>::new();
    for (index, binding) in reference_bindings(references, aliases) {
        let assembly = &references[index];
        let Some(name) = assembly.assembly_name() else { continue };
        let counts = groups.entry(name).or_default();
        let aliased = binding.aliases.iter().any(|&alias| alias != "global");
        counts.total += 1;
        counts.aliased |= aliased;
        if assembly.assembly_public_key().is_empty() {
            counts.unsigned += 1;
            counts.unsigned_alias |= aliased;
        }
    }
    let mut diagnostics = Vec::new();
    for (name, counts) in groups {
        if counts.total < 2 || !counts.aliased {
            continue;
        }
        let kind = if counts.unsigned >= 2 && counts.unsigned_alias {
            DiagnosticKind::UnsignedAssemblyConflict(name.into())
        } else {
            DiagnosticKind::FeatureNotInThisBuild {
                feature: alloc::format!("aliased references to distinct assemblies named {name}").into(),
                permitted_by: version,
                instead: None,
            }
        };
        diagnostics.push(crate::Diagnostic::new(kind, Span::empty_at(0)));
    }
    diagnostics
}

/// Loads each image once, even when several options name it. An extern
/// directive introduces a name for an external namespace (ECMA-334 4th ed
/// 16.3, Extern alias directives). References without aliases and those with
/// the explicit alias `global` also participate in ordinary lookup.
#[must_use]
pub fn load_scoped_references(
    references: &[Assembly],
    compiling_assembly: &str,
    aliases: &[Option<&str>],
    units: &[CompilationUnit],
) -> Model {
    let bindings = reference_bindings(references, aliases);

    // Declarations in distinct programs can share a name (ECMA-334 4th ed
    // 10.3, Declarations). A private first component keeps their keys distinct
    // and cannot be mistaken for a C# identifier. Build the whole index before
    // loading any signatures because a dependency can follow its caller.
    let mut model = Model::new();
    let mut private = BTreeMap::new();
    let mut conflicts = imported_name_collisions(references, &bindings, units);
    for (&index, binding) in &bindings {
        let name = references[index].assembly_name().unwrap_or_default();
        let collisions = conflicts.remove(&index);
        let mixed = collisions.is_some() && binding.aliases.iter().any(|&alias| alias != "global");
        let prefix: Option<Box<str>> = (!binding.global || mixed).then(|| alloc::format!("<ref:{index}>").into());
        if let Some(prefix) = &prefix {
            private.insert(name, PrivateScope { prefix: prefix.clone(), collisions });
        }
        for &alias in &binding.aliases {
            let root = model.reference_roots.entry(alias.into()).or_default();
            root.assemblies.insert(name.into(), prefix.clone());
        }
    }
    for index in bindings.into_keys() {
        model.references = index;
        load_assembly_in_scope(&mut model, &references[index], compiling_assembly, &private);
    }
    model.references = references.len();
    model.buffer_element_assembly = buffer_element_identity(&model, references);
    model.unreferenced_types = unreferenced_types(&model, references);
    settle_init_markers(&mut model, references);
    model
}

pub(crate) fn is_scoped_namespace(namespace: &str) -> bool {
    namespace.starts_with("<ref:")
}

/// Returns the metadata namespace when lookup added a private assembly key.
/// For a nested type the namespace slot holds its enclosing type's full name.
#[must_use]
pub fn unscoped_namespace(namespace: &str) -> Option<&str> {
    is_scoped_namespace(namespace).then(|| namespace.split_once('.').map_or("", |(_, path)| path))
}

/// Removes the private assembly keys, `<ref:` and a number and `>`, from a name or
/// a message that is about to leave the compiler. Only lookup uses them.
#[must_use]
pub fn without_private_keys(text: String) -> String {
    let mut rest = text.as_str();
    if !rest.contains("<ref:") {
        return text;
    }
    let mut out = String::with_capacity(rest.len());
    while let Some((before, key)) = rest.split_once("<ref:") {
        out.push_str(before);
        rest = match key.split_once('>') {
            Some((number, after)) if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) => {
                after.strip_prefix('.').unwrap_or(after)
            }
            _ => {
                out.push_str("<ref:");
                key
            }
        };
    }
    out.push_str(rest);
    out
}

// A reference names a type by its full name and resolution scope (ECMA-335
// 1st ed II.7.3, References to User-defined Types (<typeReference>)).
// Follow the enclosing types to find the assembly of a nested type. Limit
// the walk so a cycle in malformed metadata cannot keep it running.
fn signature_owner<'a>(assembly: &Assembly<'a>, mut token: Token) -> Option<&'a str> {
    for _ in 0..assembly.tables().row_count(table::TYPE_REF) {
        if token.table() != table::TYPE_REF {
            break;
        }
        token = assembly.type_ref(token.row())?.resolution_scope();
    }
    match token.table() {
        table::ASSEMBLY_REF => assembly.assembly_ref(token.row())?.name(),
        table::TYPE_DEF | table::MODULE | table::MODULE_REF => assembly.assembly_name(),
        _ => None,
    }
}

// Resolve each occurrence separately. Two parameters of one method can
// have the same full name and refer to different assemblies.
fn scope_signature_type(ty: &mut TypeSymbol, private: &BTreeMap<&str, PrivateScope>) {
    let (parts, arity) = match ty {
        TypeSymbol::Named(parts) => (parts, None),
        TypeSymbol::Instantiation { definition, arguments } => {
            for argument in arguments.iter_mut() {
                scope_signature_type(argument, private);
            }
            (definition, Some(arguments.len()))
        }
        TypeSymbol::Array { element, .. } | TypeSymbol::ByRef(element) | TypeSymbol::Pointer(element) => {
            return scope_signature_type(element, private);
        }
        _ => return,
    };
    let Some(owner) = parts.first().and_then(|part| part.strip_prefix('\0')) else { return };
    if let Some(scope) = private.get(owner)
        && scope.includes(|| {
            let definition = &parts[1..];
            if let Some(arity) = arity {
                let name = crate::symbols::definition_metadata_name(definition, arity);
                qualified_type_name(&definition[..definition.len() - 1].join("."), &name)
            } else {
                definition.join(".")
            }
        })
    {
        parts[0] = scope.prefix.clone();
    } else {
        let mut ordinary = core::mem::take(parts).into_vec();
        ordinary.remove(0);
        *parts = ordinary.into();
    }
}

/// An attribute can include the assembly identity in a type argument
/// (ECMA-335 1st ed II.22.3, Custom Attributes). Qualify the buffer element
/// type with the core library that supplies the primitive types so a reader
/// can distinguish that version from others.
fn buffer_element_identity(model: &Model, references: &[Assembly]) -> Option<(Box<str>, Box<str>)> {
    use core::fmt::Write;
    let name = model.get("System", "Object")?.assembly.as_deref()?;
    let core = references.iter().rev().find(|r| r.assembly_name() == Some(name))?;
    let (major, minor, build, revision) = core.assembly_version();
    let culture = core.assembly_culture().filter(|s| !s.is_empty()).unwrap_or("neutral");
    let mut full = alloc::format!("{name}, Version={major}.{minor}.{build}.{revision}, Culture={culture}");
    let key = core.assembly_public_key();
    if key.is_empty() {
        full.push_str(", PublicKeyToken=null");
    } else {
        full.push_str(", PublicKey=");
        for byte in key {
            write!(full, "{byte:02x}").ok()?;
        }
    }
    Some((name.into(), full.into()))
}

/// Adds every type defined in `assembly` to `model`, as they are VISIBLE to an assembly named
/// `compiling_assembly`.
///
///
/// `compiling_assembly` names the assembly being built, so an `[assembly: InternalsVisibleTo]` on
/// the reference can grant it the `internal` half. Pass `""` where there is no output assembly
/// (a diagnostics-only bind): no friend declaration can match it, which is the strict answer.
pub fn load_assembly(model: &mut Model, assembly: &Assembly, compiling_assembly: &str) {
    load_assembly_in_scope(model, assembly, compiling_assembly, &BTreeMap::new());
}

fn load_assembly_in_scope(
    model: &mut Model,
    assembly: &Assembly,
    compiling_assembly: &str,
    private: &BTreeMap<&str, PrivateScope>,
) {
    let scope = assembly.assembly_name().and_then(|name| private.get(name));
    let reference = model.references;
    model.references += 1;
    let friends = assembly.friend_assemblies();
    let internals_visible = !compiling_assembly.is_empty()
        && friends.iter().any(|friend| friend.eq_ignore_ascii_case(compiling_assembly));
    if let Some(name) = assembly.assembly_name().filter(|_| !friends.is_empty()) {
        model.friends.insert(name.into(), friends.into_iter().map(Box::from).collect());
    }
    crate::accessibility::remember_friend(model, assembly, internals_visible);
    let param_array = assembly.param_array_params();
    let conditional = assembly.conditional_symbols();
    let type_parameters = assembly.type_parameter_names();
    let method_type_parameters = assembly.method_type_parameter_names();
    let constraints = assembly.generic_param_constraints();
    let required_members = assembly.tokens_with_attribute(
        REQUIRED_MEMBER_ATTRIBUTE_NAMESPACE,
        REQUIRED_MEMBER_ATTRIBUTE_NAME,
    );
    let sets_required = assembly.tokens_with_attribute(
        "System.Diagnostics.CodeAnalysis",
        "SetsRequiredMembersAttribute",
    );
    let by_ref_like = assembly.tokens_with_attribute(
        "System.Runtime.CompilerServices",
        "IsByRefLikeAttribute",
    );
    let mut constructors = assembly.attribute_constructors();
    let (mut attribute_classes, mut obsolete) = attribute_class_metadata(assembly, &by_ref_like, &mut constructors);
    let markers = imported_method_markers(assembly, &mut constructors);
    let constants = assembly.constants();
    let decimal_constants = decimal_field_constants(assembly, &mut constructors);
    let tuple_names = tuple_names(assembly);
    // Keep the associated property or event so that its attributes stay
    // separate from the accessor's (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18).
    let accessor_methods: BTreeMap<u32, Token> =
        (1..=assembly.tables().row_count(table::METHOD_SEMANTICS))
            .filter_map(|row| assembly.tables().row(table::METHOD_SEMANTICS, row))
            .filter(|row| row.raw(0) & 0x001B != 0) // Getter, setter, event add or remove.
            .map(|row| (row.raw(1), row.token(2)))
            .collect();
    for type_def in assembly.type_defs() {
        let token = type_def.token();
        let owner = TypeParameterOwner::Metadata { reference, declaration: token };
        let own_parameters = owner.parameters(0,
            type_parameters.get(&token.row()).into_iter().flatten().copied(),
        );
        if let Some(info) = type_info(
            assembly,
            &type_def,
            &param_array,
            &conditional,
            &method_type_parameters,
            &constraints,
            reference,
            &own_parameters,
            &required_members,
            &sets_required,
            &by_ref_like,
            &markers,
            &constants,
            &decimal_constants,
            &tuple_names,
            &accessor_methods,
            &mut obsolete,
            internals_visible,
        ) {
            let mut info = info;
            if let Some(attributes) = attribute_classes.remove(&token) {
                info.attribute_class = attributes;
            }
            if !own_parameters.is_empty() {
                let owner = type_def.token().row() << 1;
                info.type_parameter_variance = (0..own_parameters.len())
                    .map(|number| match constraints.get(&(owner, number as u32)).map(|entry| entry.0 & 3) {
                        Some(1) => Variance::Covariant,
                        Some(2) => Variance::Contravariant,
                        _ => Variance::Invariant,
                    })
                    .collect();
                info.type_parameter_constraints = (0..own_parameters.len())
                    .map(|number| {
                        decode_constraints(assembly, constraints.get(&(owner, number as u32)), &[], &own_parameters)
                    })
                    .collect();
                info.type_parameters = own_parameters;
            }
            if let Some(scope) = scope
                && scope.includes(|| qualified_type_name(&info.namespace, &info.name))
            {
                let prefix = &scope.prefix;
                info.namespace = if info.namespace.is_empty() {
                    prefix.clone()
                } else {
                    alloc::format!("{prefix}.{}", info.namespace).into()
                };
                if info.enclosing.is_some() {
                    info.enclosing = Some(info.namespace.clone());
                }
            }
            crate::symbols::map_imported_types(&mut info, |ty| scope_signature_type(ty, private));
            model.insert(info);
        }
    }
    let core_library = assembly.assembly_name().filter(|_| {
        assembly.find_type("System", "Object")
            .is_some_and(|object| !object.is_interface() && object.extends().is_nil())
    });
    model.record_array_bases(core_library);
    task_builders::import_task_builders(model, assembly, private, &mut constructors);
}

/// The element names that an assembly records for the tuple types in its declarations, by the declaration.
type TupleNames = BTreeMap<Token, Vec<Option<Box<str>>>>;

/// Reads every `[TupleElementNames]`. A signature says `System.ValueTuple<...>` and nothing about names (ECMA-334 7th ed 8.3.11, Tuple
/// types), so the compiler that wrote the assembly put them there.
fn tuple_names(assembly: &Assembly) -> TupleNames {
    use lamella_metadata::{AttrArg, decode_custom_attribute, signature::element};

    let strings = [SigType::SzArray(Box::new(SigType::String))];
    assembly
        .attribute_values("System.Runtime.CompilerServices", "TupleElementNamesAttribute")
        .into_iter()
        .filter_map(|(declaration, value)| {
            let decoded = decode_custom_attribute(value, &strings, &|_| element::I4)?;
            let [AttrArg::Array(_, names)] = decoded.fixed.as_slice() else {
                return None;
            };
            let names = names.iter().map(|name| match name {
                AttrArg::Str(name) => Some((*name).into()),
                _ => None,
            });
            Some((declaration, names.collect()))
        })
        .collect()
}

fn with_tuple_names(ty: TypeSymbol, names: &TupleNames, declaration: Token) -> TypeSymbol {
    match names.get(&declaration) {
        Some(names) => ty.with_names_in_order(&mut names.iter().cloned()),
        None => ty,
    }
}

// The parent token identifies the declaration. The constructor identifies
// the attribute class and gives the types of its fixed arguments
// (ECMA-335 1st ed II.21.10, CustomAttribute : 0x0C, and II.22.3, Custom Attributes).
fn attribute_class_metadata(
    assembly: &Assembly,
    by_ref_like: &BTreeSet<Token>,
    constructors: &mut AttributeConstructors,
) -> (BTreeMap<Token, AttributeClassMetadata>, BTreeMap<Token, ObsoleteUse>) {
    use lamella_metadata::{AttrArg, decode_custom_attribute, signature::element};

    let mut result = BTreeMap::<Token, AttributeClassMetadata>::new();
    let mut obsolete = Vec::new();
    let mut guards = BTreeMap::new();
    for (parent, attribute) in assembly.all_custom_attributes() {
        if !matches!(parent.table(),
            table::TYPE_DEF | table::FIELD | table::METHOD_DEF | table::PROPERTY | table::EVENT
        ) {
            continue;
        }
        let Some(ctor) = constructors.resolve(attribute.constructor) else {
            continue;
        };
        if ctor.name != Some(".ctor") {
            continue;
        }
        let Some(signature) = &ctor.signature else { continue };
        let parameters = signature.parameters.as_slice();
        match (parent.table(), ctor.declaring_type, parameters) {
            (table::TYPE_DEF, Some(TypeName { namespace: "System", name: "AttributeUsageAttribute" }),
             [SigType::ValueType(targets)])
                if matches!(assembly.type_token_name(*targets), Some(TypeName {
                    namespace: "System", name: "AttributeTargets",
                })) =>
            {
                if let Some(usage) = decode_custom_attribute(attribute.value, parameters, &|_| element::I4)
                    && let [AttrArg::Int(targets)] = usage.fixed.as_slice()
                {
                    result.entry(parent).or_default().usage = Some(crate::symbols::AttributeUsage {
                        targets: *targets as u32,
                        allow_multiple: usage.named.iter().any(|arg| {
                            !arg.is_field && arg.name == "AllowMultiple" && arg.value == AttrArg::Bool(true)
                        }),
                    });
                }
            }
            (table::TYPE_DEF, Some(TypeName { namespace: "System.Diagnostics", name: "ConditionalAttribute" }),
             [SigType::String]) =>
            {
                if let Some(condition) = decode_custom_attribute(attribute.value, parameters, &|_| element::I4)
                    && let [AttrArg::Str(symbol)] = condition.fixed.as_slice()
                {
                    result.entry(parent).or_default().conditions.push((*symbol).into());
                }
            }
            // The error flag is independent of a null or empty message
            // (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).
            (_, Some(TypeName { namespace: "System", name: "ObsoleteAttribute" }),
             [] | [SigType::String] | [SigType::String, SigType::Boolean]) =>
            {
                if let Some(value) = decode_custom_attribute(attribute.value, parameters, &|_| element::I4) {
                    let message = match value.fixed.first() {
                        Some(AttrArg::Str(text)) => Some((*text).into()),
                        _ => None,
                    };
                    let error = matches!(value.fixed.get(1), Some(AttrArg::Bool(true)));
                    obsolete.push((parent, ObsoleteUse { message, error, site: crate::symbols::ObsoleteSite::Member }));
                }
            }
            (_, Some(TypeName {
                namespace: "System.Runtime.CompilerServices", name: "CompilerFeatureRequiredAttribute",
            }), [SigType::String]) => {
                let Some(value) = decode_custom_attribute(attribute.value, parameters, &|_| element::I4)
                    else { continue };
                let message = match value.fixed.as_slice() {
                    [AttrArg::Str("RefStructs")] if by_ref_like.contains(&parent) =>
                        "Types with embedded references are not supported in this version of your compiler.",
                    [AttrArg::Str("RequiredMembers")] if parent.table() == table::METHOD_DEF
                        && assembly.method(parent.row()).and_then(|m| m.name()) == Some(".ctor") =>
                        "Constructors of types with required members are not supported in this version of your compiler.",
                    _ => continue,
                };
                guards.insert(parent, message);
            }
            _ => {}
        }
    }
    // A feature guard, as .NET's compilers write it, pairs CompilerFeatureRequired
    // with an Obsolete error to keep older compilers from using the declaration.
    // Match the exact error on the same token after reading both attributes in
    // either order. Keep any separate warning or error from the author.
    let obsolete = obsolete.into_iter().filter(|(parent, value)| {
        !value.error || !guards.get(parent).is_some_and(|text| value.message.as_deref() == Some(*text))
    }).collect();
    (result, obsolete_indexers::associate(assembly, obsolete))
}

/// Turns one imported parameter's `(flags, constraint tokens)` into the binder's model.
///
///
/// **AN UNREADABLE CONSTRAINT BECOMES ABSENCE, WHICH UNDER-REPORTS.** A token whose type this
/// binder cannot name yields nothing rather than a guess, so a call that violates it is a MISSED
/// diagnostic and never a false one.
fn decode_constraints(
    assembly: &Assembly,
    entry: Option<&(u32, Vec<lamella_token::Token>)>,
    method_parameters: &[TypeParameterSymbol],
    type_parameters: &[TypeParameterSymbol],
) -> TypeParameterConstraints {
    let mut result = TypeParameterConstraints::default();
    let Some((flags, tokens)) = entry else {
        return result;
    };
    result.reference_type = flags & 0x0004 != 0;
    result.value_type = flags & 0x0008 != 0;
    result.default_constructor = flags & 0x0010 != 0 && !result.value_type;
    for &token in tokens {
        // `unmanaged` is the `struct` flag with a row of its own, which takes the place of the
        // `System.ValueType` row `struct` writes.
        if result.value_type && is_unmanaged_constraint_row(assembly, token) {
            result.unmanaged = true;
            continue;
        }
        let symbol = signature_token_type(assembly, token, method_parameters, type_parameters);
        if symbol.is_error() {
            continue;
        }
        if result.value_type && matches!(&symbol, TypeSymbol::Named(parts)
            if parts.len() == 2 && &*parts[0] == "System" && &*parts[1] == "ValueType")
        {
            continue;
        }
        result.types.push(symbol);
    }
    result
}

/// Whether the `GenericParamConstraint` row naming `token` records `where T : unmanaged`: a
/// `TypeSpec` of `System.ValueType` under a required modifier naming
/// `System.Runtime.InteropServices.UnmanagedType`.
fn is_unmanaged_constraint_row(assembly: &Assembly, token: lamella_token::Token) -> bool {
    let Some((SigType::Class(class), required)) = assembly.type_spec_signature_with_modifiers(token)
    else {
        return false;
    };
    let names = |named: lamella_token::Token, namespace: &str, name: &str| {
        assembly
            .type_token_full_name(named)
            .is_some_and(|(found_namespace, found)| found_namespace == namespace && found == name)
    };
    names(class, "System", "ValueType")
        && required
            .iter()
            .any(|&modifier| names(modifier, "System.Runtime.InteropServices", "UnmanagedType"))
}

/// The full dotted name of the type `type_def` is nested in, walking outward through the
/// `NestedClass` chain (II.22.32) so a doubly-nested `A.B.C` reports `A.B`. `None` when the type is
/// not nested, or when the chain does not resolve.
fn enclosing_full_name(type_def: &lamella_metadata::TypeDef) -> Option<Box<str>> {
    let outer = type_def.enclosing_type()?;
    let TypeName { namespace, name } = outer.name()?;
    Some(match enclosing_full_name(&outer) {
        Some(grandparent) => alloc::format!("{grandparent}.{name}").into(),
        None if namespace.is_empty() => name.into(),
        None => alloc::format!("{namespace}.{name}").into(),
    })
}

fn import_obsolete_named(
    info: &mut TypeInfo,
    obsolete: &mut BTreeMap<Token, ObsoleteUse>,
    token: Token,
    kind: ObsoleteMember,
    name: &str,
) {
    if let Some(value) = obsolete.remove(&token) {
        info.obsolete.push((ObsoleteTarget::Named(kind, name.into()), value));
    }
}

fn record_imported_readonly(info: &mut TypeInfo, method: &MethodSymbol, receiver: bool) {
    let member = crate::symbols::ReadOnlyMember {
        receiver,
        result: matches!(method.return_type, TypeSymbol::ByRef(_))
            && method.return_required_modifiers.contains(
                &named_symbol("System.Runtime.InteropServices", "InAttribute"),
            ),
    };
    if (member.receiver || member.result) && method.is_accessor && method.parameters.is_empty()
        && let Some(name) = method.name.strip_prefix("get_")
        && let Some(index) = info.properties.iter().position(|p| &*p.name == name)
    {
        info.record_readonly_property(index, member, false);
    } else if receiver && method.is_accessor && method.parameters.len() == 1
        && let Some(name) = method.name.strip_prefix("set_")
        && let Some(index) = info.properties.iter().position(|p| &*p.name == name)
    {
        info.record_readonly_property(index, Default::default(), true);
    }
    info.record_readonly_method(member);
}

fn type_info(
    assembly: &Assembly,
    type_def: &lamella_metadata::TypeDef,
    param_array: &BTreeSet<u32>,
    conditional: &BTreeMap<u32, Vec<Box<str>>>,
    method_type_parameters: &BTreeMap<u32, Vec<&str>>,
    constraints: &BTreeMap<(u32, u32), (u32, Vec<Token>)>,
    reference: usize,
    own_parameters: &[TypeParameterSymbol],
    required_members: &BTreeSet<lamella_token::Token>,
    sets_required: &BTreeSet<lamella_token::Token>,
    by_ref_like: &BTreeSet<lamella_token::Token>,
    markers: &ImportedMethodMarkers,
    constants: &BTreeMap<lamella_token::Token, ConstantValue>,
    decimal_constants: &BTreeMap<Token, Literal>,
    tuple_names: &TupleNames,
    accessor_methods: &BTreeMap<u32, Token>,
    obsolete: &mut BTreeMap<Token, ObsoleteUse>,
    internals_visible: bool,
) -> Option<TypeInfo> {
    use ObsoleteMember::*;

    let TypeName { namespace, name } = type_def.name()?;
    if name == "<Module>" {
        return None;
    }
    let (namespace, enclosing) = if type_def.is_nested() {
        match enclosing_full_name(type_def) {
            None => return None,
            Some(outer) => (outer.clone(), Some(outer)),
        }
    } else {
        (Box::from(namespace), None)
    };
    let namespace: &str = &namespace;
    let extends = type_def.extends();
    let base = (!extends.is_nil())
        .then(|| signature_token_type(assembly, extends, &[], own_parameters))
        .filter(|symbol| !symbol.is_error())
        .map(|symbol| with_tuple_names(symbol, tuple_names, type_def.token()));
    // Every enum type derives from the class System.Enum (ECMA-334 2nd ed 21.4),
    // which is not itself an enum type (ECMA-334 4th ed 21.4; C# 3.0 spec, 14.4;
    // C# 4.0 spec, 14.4; ECMA-334 5th ed 19.5; 6th ed 18.5; 7th ed 19.5).
    // These clauses cover C# 1-7.3. System.Enum's immediate base is System.ValueType, whereas
    // an enum type's immediate base is System.Enum (ECMA-335 1st ed II.13.3;
    // 4th ed II.14.3).
    let kind = if type_def.is_interface() {
        TypeKind::Interface
    } else if is_base(&base, "System", "Enum") {
        TypeKind::Enum
    } else if is_base(&base, "System", "ValueType")
        && !(namespace == "System" && name == "Enum")
    {
        TypeKind::Struct
    } else if is_base(&base, "System", "MulticastDelegate") || is_base(&base, "System", "Delegate") {
        TypeKind::Delegate
    } else {
        TypeKind::Class
    };

    let mut info = TypeInfo::new(namespace, name, kind);
    if let Some(value) = obsolete.remove(&type_def.token()) {
        info.obsolete.push((ObsoleteTarget::Type, value));
    }
    info.is_external = true;
    info.internals_visible = internals_visible;
    info.is_sealed = type_def.is_sealed();
    info.is_abstract = type_def.is_abstract();
    info.is_by_ref_like = by_ref_like.contains(&type_def.token());
    info.readonly.is_struct = kind == TypeKind::Struct && markers.readonly.contains(&type_def.token());
    info.accessibility = type_visibility(type_def.flags());
    info.is_private_protected = type_def.flags() & 0x0000_0007 == 0x0000_0006;
    info.enclosing = enclosing;
    info.assembly = assembly.assembly_name().map(Box::from);
    if let Some(base) = base {
        info.bases.push(base.clone());
        info.base = Some(base);
    }
    for (implementation, interface) in type_def.interface_impls() {
        let symbol = signature_token_type(assembly, interface, &[], own_parameters);
        if !symbol.is_error() {
            info.bases.push(with_tuple_names(symbol, tuple_names, implementation));
        }
    }
    for field in type_def.fields() {
        let flags = field.flags();
        if !member_is_imported(flags, internals_visible) {
            if info.kind == TypeKind::Struct
                && flags & 0x0010 == 0
                && let Some(signature) = field.signature()
            {
                info.hidden_instance_field_types
                    .push(sigtype_to_symbol(assembly, &signature, &[], own_parameters));
            }
            continue;
        }
        if let (Some(field_name), Some(signature)) = (field.name(), field.signature()) {
            import_obsolete_named(&mut info, obsolete, field.token(), Field, field_name);
            let ty = with_tuple_names(
                sigtype_to_symbol(assembly, &signature, &[], own_parameters),
                tuple_names,
                field.token(),
            );
            let constant = constants
                .get(&field.token())
                .cloned()
                .and_then(constant_to_literal)
                .or_else(|| {
                    // This importer reads DecimalConstantAttribute as a constant only
                    // on a static initonly field: Static and InitOnly set, Literal clear
                    // (ECMA-335 1st ed II.22.1.5; 4th ed II.23.1.5). Mutable and
                    // instance fields retain their variable semantics
                    // (ECMA-334 2nd ed 17.4; 4th ed 17.4).
                    (ty == TypeSymbol::Special(SpecialType::Decimal)
                        && flags & 0x0070 == 0x0030)
                        .then(|| decimal_constants.get(&field.token()).cloned())
                        .flatten()
                });
            info.fields.push(FieldSymbol {
                name: field_name.into(),
                ty,
                is_static: flags & 0x0010 != 0
                    && (flags & 0x0040 == 0 || constant.is_some()),
                is_readonly: flags & 0x0020 != 0,
                is_volatile: false,
                accessibility: member_accessibility(flags),
                constant,
                is_required: required_members.contains(&field.token()),
            });
        }
    }
    let required_properties: Vec<&str> = type_def
        .properties()
        .filter(|property| required_members.contains(&property.token()))
        .filter_map(|property| property.name())
        .collect();
    let mut parameter_arrays = BTreeSet::new();
    if !param_array.is_empty() {
        for method in type_def.methods().filter(|m| method_is_imported(m.flags(), internals_visible)) {
            if let Some(name) = method.name()
                && method.params().any(|p| param_array.contains(&p.token().row()))
            {
                parameter_arrays.insert(crate::symbols::overload_name(name, accessor_methods.contains_key(&method.rid())));
            }
        }
    }
    for method in type_def.methods() {
        let association = accessor_methods.get(&method.rid()).copied();
        let flags = method.flags();
        let imported = method_is_imported(flags, internals_visible);
        if !imported {
            info.hidden_constructors |= method.name() == Some(".ctor");
            if !method.name().is_some_and(|name| parameter_arrays.contains(
                &crate::symbols::overload_name(name, association.is_some()),
            )) {
                continue;
            }
        }
        let Some(method_name) = method.name() else {
            continue;
        };
        let Some(signature) = method.signature() else {
            if imported {
                info.undecodable_members.push(method_name.into());
            }
            continue;
        };
        let owner = TypeParameterOwner::Metadata { reference, declaration: method.token() };
        let method_own_parameters = owner.parameters(0,
            method_type_parameters.get(&method.rid()).into_iter().flatten().copied(),
        );
        let returns_init_only = signature
            .return_type_required_modifiers
            .iter()
            .any(|modifier| {
                token_type_symbol(assembly, *modifier)
                    == named_symbol("System.Runtime.CompilerServices", "IsExternalInit")
            });
        let return_required_modifiers = signature
            .return_type_required_modifiers
            .iter()
            .map(|modifier| token_type_symbol(assembly, *modifier))
            .collect();
        let parameter_rows: BTreeMap<u32, Token> = if tuple_names.is_empty() {
            BTreeMap::new()
        } else {
            method.params().map(|parameter| (parameter.sequence(), parameter.token())).collect()
        };
        // The names in a parameter's type stand on its row, and those in the return type on the row of sequence 0
        // (ECMA-335 6th ed II.22.33, Param).
        let named = |ty: TypeSymbol, sequence: usize| match parameter_rows.get(&(sequence as u32)) {
            Some(row) => with_tuple_names(ty, tuple_names, *row),
            None => ty,
        };
        let symbol = MethodSymbol {
            is_accessor: association.is_some(),
            // CLI operators carry SpecialName as well as their operator name
            // (ECMA-335 1st ed I.9.3 and 4th ed I.10.3).
            is_operator: flags & 0x0800 != 0
                && method_is_static(flags)
                && method_name.starts_with("op_"),
            explicit_interface: None,
            return_required_modifiers,
            name: method_name.into(),
            return_type: named(
                sigtype_to_symbol(assembly, &signature.return_type, &method_own_parameters, own_parameters),
                0,
            ),
            parameters: signature
                .parameters
                .iter()
                .enumerate()
                .map(|(index, parameter)| {
                    named(sigtype_to_symbol(assembly, parameter, &method_own_parameters, own_parameters), index + 1)
                })
                .collect(),
            parameter_info: imported_method_parameters(
                &method,
                &signature,
                constants,
                markers,
                type_def,
                own_parameters,
                param_array,
            ),
            is_static: !signature.has_this,
            is_params: method
                .params()
                .any(|parameter| param_array.contains(&parameter.token().row())),
            is_vararg: signature.is_vararg,
            is_virtual: method_is_virtual(flags),
            is_abstract: method_is_abstract(flags),
            is_override: method_is_virtual(flags) && !method_is_newslot(flags),
            is_sealed: method_is_final(flags),
            accessibility: member_accessibility(flags),
            uninstantiated_parameters: None,
            type_parameter_constraints: method_own_parameters.iter().map(|slot| {
                let owner = (method.rid() << 1) | 1;
                decode_constraints(assembly, constraints.get(&(owner, slot.position)), &method_own_parameters, own_parameters)
            }).collect(),
            type_parameters: method_own_parameters,
            conditional: conditional.get(&method.rid()).cloned().unwrap_or_default(),
            sets_required_members: sets_required.contains(&method.token()),
        };
        if !imported {
            info.hidden_parameter_overloads.push(symbol);
            continue;
        }
        ref_safety::record_ref_safety(&mut info, &markers.safety, &method, &symbol, association);
        let property = method_name
            .strip_prefix("get_")
            .filter(|_| signature.parameters.is_empty())
            .map(|name| (name, symbol.return_type.clone()))
            .or_else(|| {
                method_name
                    .strip_prefix("set_")
                    .filter(|_| symbol.parameters.len() == 1)
                    .map(|name| (name, symbol.parameters[0].clone()))
            });
        if let (Some((property_name, ty)), Some(parent)) = (property, association) {
            let accessor = if method_name.starts_with("get_") { Getter } else { Setter };
            import_obsolete_named(&mut info, obsolete, parent, Property, property_name);
            import_obsolete_named(&mut info, obsolete, method.token(), accessor, property_name);
            if let Some(existing) = info
                .properties
                .iter_mut()
                .find(|property| &*property.name == property_name)
            {
                if method_name.starts_with("get_") {
                    existing.has_getter = true;
                    existing.getter_accessibility.get_or_insert(symbol.accessibility);
                } else if method_name.starts_with("set_") {
                    existing.has_setter = true;
                    existing.is_init = returns_init_only;
                    existing.setter_accessibility.get_or_insert(symbol.accessibility);
                }
            }
            if info.find_property(property_name).is_none() {
                info.properties.push(PropertySymbol {
                    name: property_name.into(),
                    ty,
                    is_static: symbol.is_static,
                    accessibility: Accessibility::Public,
                    explicit_interface: None,
                    is_virtual: symbol.is_virtual,
                    is_abstract: symbol.is_abstract,
                    is_override: symbol.is_override,
                    is_sealed: symbol.is_sealed,
                    has_getter: method_name.starts_with("get_"),
                    has_setter: method_name.starts_with("set_"),
                    is_init: method_name.starts_with("set_") && returns_init_only,
                    getter_accessibility: method_name
                        .starts_with("get_")
                        .then_some(symbol.accessibility),
                    setter_accessibility: method_name
                        .starts_with("set_")
                        .then_some(symbol.accessibility),
                    is_required: required_properties.contains(&property_name),
                });
            }
        }
        let event = method_name
            .strip_prefix("add_")
            .or_else(|| method_name.strip_prefix("remove_"))
            .filter(|_| symbol.parameters.len() == 1)
            .map(|name| (name, symbol.parameters[0].clone()));
        if let (Some((event_name, ty)), Some(parent)) = (event, association) {
            let accessor = if method_name.starts_with("add_") { Adder } else { Remover };
            import_obsolete_named(&mut info, obsolete, parent, Event, event_name);
            import_obsolete_named(&mut info, obsolete, method.token(), accessor, event_name);
            if info.find_event(event_name).is_none() {
                info.events.push(EventSymbol {
                    explicit_interface: None,
                    name: event_name.into(),
                    ty,
                    is_static: symbol.is_static,
                    accessibility: symbol.accessibility,
                    is_abstract: symbol.is_abstract,
                    is_virtual: symbol.is_virtual,
                    is_override: symbol.is_override,
                    is_sealed: symbol.is_sealed,
                });
            }
        }
        if method_name == ".ctor" {
            if let Some(value) = obsolete.remove(&method.token()) {
                info.obsolete.push((ObsoleteTarget::Constructor(info.constructors.len()), value));
            }
            info.constructors.push(symbol);
        } else if matches!(method_name, "op_Implicit" | "op_Explicit")
            && symbol.accessibility == Accessibility::Public
            && symbol.is_static
            // SpecialName (ECMA-335 1st ed II.22.1.9; 4th ed II.23.1.10).
            && flags & 0x0800 != 0
        {
            info.push_conversion(symbol);
        } else {
            if let Some(value) = obsolete.remove(&method.token()) {
                info.obsolete.push((ObsoleteTarget::Method(info.methods.len()), value));
            }
            record_imported_readonly(&mut info, &symbol, markers.readonly.contains(&method.token()));
            info.methods.push(symbol);
        }
    }
    record_imported_modifiers(&mut info);
    Some(info)
}

fn record_imported_modifiers(info: &mut TypeInfo) {
    info.is_static_class = info.kind == TypeKind::Class && info.is_abstract && info.is_sealed;
    crate::records::inheritance::mark_imported_clone_override(info);
    crate::accessibility::family_property_access(info);
}

/// Each set belongs to one assembly. A token includes its table, so a method
/// and a type can share a row number without sharing their attributes.
struct ImportedMethodMarkers {
    readonly: BTreeSet<Token>,
    extensions: BTreeSet<Token>,
    callers: crate::bound::caller_info::ImportedCallers,
    safety: ref_safety::RefSafetyIndex,
}

fn imported_method_markers(assembly: &Assembly, constructors: &mut AttributeConstructors) -> ImportedMethodMarkers {
    let namespace = "System.Runtime.CompilerServices";
    ImportedMethodMarkers {
        readonly: assembly.tokens_with_attribute(namespace, "IsReadOnlyAttribute"),
        extensions: assembly.tokens_with_attribute(namespace, "ExtensionAttribute"),
        callers: crate::bound::caller_info::ImportedCallers::read(assembly, constructors),
        safety: ref_safety::index_ref_safety(assembly),
    }
}

/// The first parameter of an extension method supplies the receiver
/// (C# 3.0 spec, 10.6.9, Extension methods). Check the markers on the
/// declaring type and the method even if the assembly has no marker.
fn imported_method_parameters(
    method: &lamella_metadata::Method,
    signature: &lamella_metadata::MethodSig,
    constants: &BTreeMap<Token, ConstantValue>,
    markers: &ImportedMethodMarkers,
    type_def: &lamella_metadata::TypeDef,
    own_parameters: &[TypeParameterSymbol],
    param_array: &BTreeSet<u32>,
) -> Vec<crate::symbols::ParameterInfo> {
    use crate::symbols::{ParameterInfo, ParameterMode};
    let count = signature.parameters.len();
    let mut info = imported_parameter_info(method, count, constants, &markers.readonly);
    markers.callers.apply(method, &mut info);
    if !markers.extensions.contains(&method.token())
        || !markers.extensions.contains(&type_def.token())
        || !method.is_static()
        || signature.has_this
        || signature.explicit_this
        || !own_parameters.is_empty()
        || type_def.is_nested()
        || type_def.is_interface()
    {
        return info;
    }
    let Some(receiver) = signature.parameters.first() else {
        return info;
    };
    if matches!(receiver, SigType::Pointer(_))
        || method
            .params()
            .any(|p| p.sequence() == 1 && param_array.contains(&p.token().row()))
    {
        return info;
    }
    // The signature supplies the receiver type (ECMA-335 1st ed II.22.2.1,
    // MethodDefSig). Its Param row can be absent or have no name (II.21.30,
    // Param : 0x08).
    info.resize_with(count, || {
        ParameterInfo::required("".into(), ParameterMode::Value)
    });
    let first = &mut info[0];
    first.mode = match (receiver, first.mode) {
        (SigType::ByRef(_), ParameterMode::Out) => return info,
        (SigType::ByRef(_), ParameterMode::In) => ParameterMode::In,
        (SigType::ByRef(_), _) => ParameterMode::Ref,
        _ => ParameterMode::Value,
    };
    first.is_receiver = true;
    info
}

/// The names, passing modes, and defaults of an imported method's parameters. The
/// `Param` row carries the flags (ECMA-335 4th ed II.22.33 and 6th ed II.22.33).
/// A by-reference input marked with `IsReadOnlyAttribute` represents an `in` parameter.
///
/// TWO DETAILS THAT ARE NOT OPTIONAL. **`Sequence` 0 is the RETURN value**, not the first
/// parameter, and parameters are numbered from 1 -- so the rows are placed BY SEQUENCE rather than
/// by iteration order, or every name would be off by one for any method whose return value carries
/// a row. A by-reference parameter is an output parameter when its `Out` bit is set and its
/// `In` bit is clear. A by-reference parameter with both bits set matches `ref` in an
/// interface implementation.
///
/// A row may be absent or unnamed -- a reference assembly is not obliged to carry names -- so any
/// slot it does not fill stays empty, and [`MethodSymbol::parameter_name`] reports that as "not
/// known" rather than as a name. Returns EMPTY when no row supplied anything, which keeps the
/// vector's invariant honest: absent, not fabricated.
fn imported_parameter_info(
    method: &lamella_metadata::Method,
    count: usize,
    constants: &BTreeMap<lamella_token::Token, ConstantValue>,
    readonly: &BTreeSet<Token>,
) -> Vec<crate::symbols::ParameterInfo> {
    use crate::symbols::{ParameterInfo, ParameterMode};
    const PARAM_IN: u32 = 0x0001;
    const PARAM_OUT: u32 = 0x0002;
    let mut info = alloc::vec![ParameterInfo::required("".into(), ParameterMode::Value); count];
    let mut any = false;
    for param in method.params() {
        let sequence = param.sequence();
        if sequence == 0 {
            continue;
        }
        let Some(slot) = info.get_mut(sequence as usize - 1) else {
            continue;
        };
        if let Some(name) = param.name() {
            slot.name = name.into();
            any = true;
        }
        let flags = param.flags() & (PARAM_IN | PARAM_OUT);
        if flags == PARAM_OUT {
            slot.mode = ParameterMode::Out;
            any = true;
        } else if flags == PARAM_IN && readonly.contains(&param.token()) {
            slot.mode = ParameterMode::In;
            any = true;
        }
        if let Some(value) = constants.get(&param.token()).cloned() {
            slot.default_type = integer_constant_type(&value);
            slot.default = constant_to_literal(value);
            any = true;
        }
    }
    if any { info } else { Vec::new() }
}

/// Whether a referenced assembly's member is IMPORTED at all, given whether that assembly has
/// named this compilation a friend. Reads the same `MemberAccess` mask as [`member_accessibility`]
/// (II.23.1.5 / II.23.1.10).
///
///
///
/// A METHOD asks [`method_is_imported`] instead, which adds the one exemption a field cannot need.
/// A `TypeDef`'s visibility bits distinguish top-level types from nested types
/// (ECMA-335 1st ed II.22.1.14, Flags for Types [TypeAttributes]). Top-level
/// types can be public or internal. Nested types can have any member access level.
fn type_visibility(flags: u32) -> Accessibility {
    match flags & 0x0000_0007 {
        0x0000_0001 | 0x0000_0002 => Accessibility::Public,
        0x0000_0003 => Accessibility::Private,
        0x0000_0004 => Accessibility::Protected,
        0x0000_0007 => Accessibility::ProtectedInternal,
        0x0000_0006 => Accessibility::PrivateProtected,
        _ => Accessibility::Internal,
    }
}

fn member_is_imported(flags: u32, internals_visible: bool) -> bool {
    match flags & 0x0007 {
        0x0000 => false,
        0x0001 => false,
        0x0002 => true,
        0x0003 => internals_visible,
        _ => true,
    }
}

/// Whether a referenced assembly's METHOD is imported: [`member_is_imported`], except that a
/// VIRTUAL method is imported whatever its access.
///
///
///
/// A FIELD is never virtual, so the field walk keeps asking [`member_is_imported`] directly.
fn method_is_imported(flags: u32, internals_visible: bool) -> bool {
    flags & 0x0040 != 0 || member_is_imported(flags, internals_visible)
}

fn member_accessibility(flags: u32) -> Accessibility {
    match flags & 0x0007 {
        0x0000 => Accessibility::Private,
        0x0001 => Accessibility::Private,
        0x0002 => Accessibility::PrivateProtected,
        0x0003 => Accessibility::Internal,
        0x0004 => Accessibility::Protected,
        0x0005 => Accessibility::ProtectedInternal,
        _ => Accessibility::Public,
    }
}

/// Indexes decimal values carried by DecimalConstantAttribute (ECMA-335 1st ed
/// II.20.2.5; 4th ed II.21.2.5). Decimal is not a Constant-table type (1st ed
/// II.21.9; 4th ed II.22.9); field import checks whether the field can be constant.
fn decimal_field_constants(assembly: &Assembly, constructors: &mut AttributeConstructors) -> BTreeMap<Token, Literal> {
    let mut constants = BTreeMap::new();
    for (parent, attribute) in assembly.all_custom_attributes() {
        if parent.table() != table::FIELD {
            continue;
        }
        let Some(constructor) = constructors.resolve(attribute.constructor) else {
            continue;
        };
        if constructor.name != Some(".ctor")
            || !matches!(constructor.declaring_type, Some(TypeName {
                namespace: "System.Runtime.CompilerServices",
                name: "DecimalConstantAttribute",
            }))
        {
            continue;
        }
        let Some(signature) = &constructor.signature else {
            continue;
        };
        if !signature.has_this
            || signature.return_type != SigType::Void
            || signature.generic_param_count != 0
            || !matches!(signature.parameters.as_slice(),
                [SigType::U1, SigType::U1, SigType::I4, SigType::I4, SigType::I4]
                | [SigType::U1, SigType::U1, SigType::U4, SigType::U4, SigType::U4])
        {
            continue;
        }
        // Fixed arguments use the constructor's types and little-endian encoding
        // (ECMA-335 1st ed II.22.3; 4th ed II.23.3). The unsigned-word constructor
        // defines scale, sign, and high/middle/low coefficient words; any nonzero
        // sign byte is negative (4th ed IV.7.1, library XML,
        // System.Runtime.CompilerServices.DecimalConstantAttribute constructor).
        let blob = attribute.value;
        if blob.len() != 18 || blob[..2] != [1, 0] || blob[2] > 28 || blob[16..] != [0, 0] {
            continue;
        }
        let word = |at: usize| u32::from_le_bytes([blob[at], blob[at + 1], blob[at + 2], blob[at + 3]]);
        constants.insert(parent, Literal::Decimal {
            lo: word(12),
            mid: word(8),
            hi: word(4),
            scale: blob[2],
            negative: blob[3] != 0,
        });
    }
    constants
}

/// Maps a metadata constant to the literal the binder folds a `const` field or enum member
/// to at its use site (instead of an `ldsfld` on a storageless slot), and that an omitted
/// argument passes for a parameter's default: the integral, char, bool, float and string values,
/// and the NULL constant (II.22.9: `ELEMENT_TYPE_CLASS` with a 4-byte zero value).
///
///
fn constant_to_literal(value: ConstantValue) -> Option<Literal> {
    Some(match value {
        ConstantValue::Bool(b) => Literal::Boolean(b),
        ConstantValue::Char(c) => Literal::Character(c),
        ConstantValue::I1(n) => integer_literal(i64::from(n)),
        ConstantValue::U1(n) => integer_literal(i64::from(n)),
        ConstantValue::I2(n) => integer_literal(i64::from(n)),
        ConstantValue::U2(n) => integer_literal(i64::from(n)),
        ConstantValue::I4(n) => integer_literal(i64::from(n)),
        ConstantValue::U4(n) => integer_literal(i64::from(n)),
        ConstantValue::I8(n) => integer_literal(n),
        ConstantValue::U8(n) => integer_literal(n as i64),
        ConstantValue::R4(f) => real_constant(f64::from(f), RealSuffix::Float),
        ConstantValue::R8(f) => real_constant(f, RealSuffix::Double),
        ConstantValue::String(units) => Literal::String(units.into_boxed_slice()),
        ConstantValue::Null => Literal::Null,
    })
}

/// The integer type that a constant's row states (ECMA-335 1st ed II.21.9, Constant). A literal of
/// any other type shows its own.
fn integer_constant_type(value: &ConstantValue) -> Option<SpecialType> {
    Some(match value {
        ConstantValue::I1(_) => SpecialType::SByte,
        ConstantValue::U1(_) => SpecialType::Byte,
        ConstantValue::I2(_) => SpecialType::Int16,
        ConstantValue::U2(_) => SpecialType::UInt16,
        ConstantValue::I4(_) => SpecialType::Int32,
        ConstantValue::U4(_) => SpecialType::UInt32,
        ConstantValue::I8(_) => SpecialType::Int64,
        ConstantValue::U8(_) => SpecialType::UInt64,
        _ => return None,
    })
}

/// Maps a metadata signature element to a [`TypeSymbol`].
///
/// `method_parameters` names the enclosing METHOD's `!!n`; `declaring_parameters` names the
/// DECLARING TYPE's `!n`. **They are separate numbering spaces and a signature may mention both**,
/// so neither list may stand in for the other -- `Dictionary<TKey,TValue>.TryGetValue(TKey, out
/// TValue)` is `!0` and `!1` while a `TryGetValue<T>` beside it would be `!!0`.
fn sigtype_to_symbol(
    assembly: &Assembly,
    sig: &SigType,
    method_parameters: &[TypeParameterSymbol],
    declaring_parameters: &[TypeParameterSymbol],
) -> TypeSymbol {
    if let Some(special) = primitive_symbol(sig) {
        return special;
    }
    let recur = |inner: &SigType| {
        sigtype_to_symbol(assembly, inner, method_parameters, declaring_parameters)
    };
    match sig {
        SigType::IntPtr => named_symbol("System", "IntPtr"),
        SigType::UIntPtr => named_symbol("System", "UIntPtr"),
        SigType::TypedByRef => named_symbol("System", "TypedReference"),
        SigType::Class(token) | SigType::ValueType(token) => token_type_symbol(assembly, *token),
        SigType::SzArray(element) => recur(element).into_array(1),
        SigType::Array { element, rank } => recur(element).into_array(*rank),
        SigType::ByRef(referent) => TypeSymbol::ByRef(Box::new(recur(referent))),
        SigType::Pointer(referent) => TypeSymbol::Pointer(Box::new(recur(referent))),
        SigType::MVar(index) => method_parameters.get(*index as usize)
            .map_or(TypeSymbol::Error, TypeParameterSymbol::as_type),
        SigType::Var(index) => declaring_parameters.get(*index as usize)
            .map_or(TypeSymbol::Error, TypeParameterSymbol::as_type),
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let named = match definition.as_ref() {
                SigType::Class(token) | SigType::ValueType(token) => {
                    token_type_symbol(assembly, *token)
                }
                _ => return TypeSymbol::Error,
            };
            let TypeSymbol::Named(parts) = named else {
                return TypeSymbol::Error;
            };
            let mut parts = parts.into_vec();
            let Some(last) = parts.last_mut() else {
                return TypeSymbol::Error;
            };
            *last = crate::symbols::unmangled_type_name(&last[..]);
            let decoded: Vec<TypeSymbol> = arguments.iter().map(|a| recur(a)).collect();
            if decoded.is_empty() || decoded.iter().any(|a| a.is_error()) {
                return TypeSymbol::Error;
            }
            TypeSymbol::Instantiation {
                definition: parts.into(),
                arguments: decoded.into(),
            }
        }
        SigType::Void
        | SigType::Boolean
        | SigType::Char
        | SigType::I1
        | SigType::U1
        | SigType::I2
        | SigType::U2
        | SigType::I4
        | SigType::U4
        | SigType::I8
        | SigType::U8
        | SigType::R4
        | SigType::R8
        | SigType::String
        | SigType::Object => primitive_symbol(sig).unwrap_or(TypeSymbol::Error),
    }
}

/// The [`TypeSymbol`] for a primitive signature element, or `None` for the
/// composite ones (those need the assembly to resolve).
fn primitive_symbol(sig: &SigType) -> Option<TypeSymbol> {
    let special = match sig {
        SigType::Void => SpecialType::Void,
        SigType::Boolean => SpecialType::Boolean,
        SigType::Char => SpecialType::Char,
        SigType::I1 => SpecialType::SByte,
        SigType::U1 => SpecialType::Byte,
        SigType::I2 => SpecialType::Int16,
        SigType::U2 => SpecialType::UInt16,
        SigType::I4 => SpecialType::Int32,
        SigType::U4 => SpecialType::UInt32,
        SigType::I8 => SpecialType::Int64,
        SigType::U8 => SpecialType::UInt64,
        SigType::R4 => SpecialType::Single,
        SigType::R8 => SpecialType::Double,
        SigType::String => SpecialType::String,
        SigType::Object => SpecialType::Object,
        _ => return None,
    };
    Some(TypeSymbol::Special(special))
}

/// Resolves a token in a type's BASE LIST -- `extends` (II.22.37) or an `InterfaceImpl`
/// (II.22.23) -- to a symbol, **following a `TypeSpec` instead of dropping it**.
///
/// [`token_type_symbol`] answers the error type for a `TypeSpec` by design: it maps a NAME, and a
/// spec row has none. **A constructed generic base can only be spelled as a spec**, so a base list
/// read through names alone silently loses every generic base class and every generic interface --
/// `` List`1 `` implements `` IList`1<!0> `` through a spec, so `IList<int> il = someList;` was
/// CS0266 on a correct program while every non-generic interface on the same type resolved.
///
/// **THIS IS THE SAME MISSING CAPABILITY THAT BREAKS THE AOT TIER'S INTERFACE TAG AND A `catch`
/// ON A GENERIC TYPE** -- three consumers of "name a `TypeSpec`", each found separately, each read
/// as its own feature. The repair is the same in all of them: decode the spec's signature rather
/// than asking for a name that does not exist.
///
/// `own_parameters` names the DECLARING type's `!n`, which a base's arguments mention.
fn signature_token_type(
    assembly: &Assembly,
    token: Token,
    method_parameters: &[TypeParameterSymbol],
    own_parameters: &[TypeParameterSymbol],
) -> TypeSymbol {
    if token.table() == table::TYPE_SPEC {
        return match assembly.type_spec_signature(token) {
            Some(signature) => sigtype_to_symbol(assembly, &signature, method_parameters, own_parameters),
            None => TypeSymbol::Error,
        };
    }
    token_type_symbol(assembly, token)
}

/// Resolves a `TypeDef`/`TypeRef` token to a named type symbol (the error type for
/// a `TypeSpec` or an unresolved token).
///
/// **A NESTED TYPE IS NAMED BY ITS ENCLOSING TYPE, NOT BY ITS OWN NAMESPACE, WHICH IS EMPTY**
/// (II.22.37), so the name comes from [`Assembly::type_token_full_name`] rather than off the row.
/// Reading the row directly yields a bare `Enumerator`, and a bare name is then resolved by a
/// unique-simple-name search across every referenced assembly -- which answered
/// `List<T>.Enumerator` with `System.Diagnostics.Activity.Enumerator`1` out of a diagnostics
/// package, because that one happened to be found first.
///
/// **The walk is the shared one on purpose.** [`type_info`] applies the same rule when it
/// REGISTERS a nested type, and `lamella-load` applies it again when it INDEXES one; the three
/// have to agree or a signature naming a nested type resolves to something the model never
/// registered. It is one function in `lamella-metadata` for that reason, not three walks that
/// happen to match today.
fn token_type_symbol(assembly: &Assembly, token: Token) -> TypeSymbol {
    let Some((namespace, name)) = assembly.type_token_full_name(token) else {
        return TypeSymbol::Error;
    };
    if let Some(special) = special_for_named(&namespace, &name) {
        return TypeSymbol::Special(special);
    }
    // The importer recognizes these runtime types before it publishes a
    // declaration. Keep their canonical spelling for those checks.
    if (namespace == "System" && (matches!(name.as_str(),
        "ValueType" | "Enum" | "Delegate" | "MulticastDelegate") || name.starts_with("ValueTuple`")))
        || (namespace == "System.Runtime.CompilerServices" && name == "IsExternalInit")
        || (namespace == "System.Runtime.InteropServices" && name == "InAttribute")
    {
        return named_symbol(&namespace, &name);
    }
    // A temporary first component carries the owner until the model can
    // select its namespace. The null character distinguishes it from any
    // component read from the metadata string heap.
    let owner = signature_owner(assembly, token);
    let path = || namespace.split('.').filter(|part| !part.is_empty());
    let mut parts: Vec<Box<str>> = Vec::with_capacity(usize::from(owner.is_some()) + path().count() + 1);
    if let Some(owner) = owner {
        parts.push(["\0", owner].concat().into_boxed_str());
    }
    parts.extend(path().map(Box::from));
    parts.push(name.into_boxed_str());
    TypeSymbol::Named(parts.into())
}

/// The [`SpecialType`] of a core BCL type named `System.<name>` (`Object`, `String`,
/// or a numeric/`bool`/`char` primitive), or `None` for any other named type.
pub(crate) fn special_for_named(namespace: &str, name: &str) -> Option<SpecialType> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Object" => SpecialType::Object,
        "String" => SpecialType::String,
        "Boolean" => SpecialType::Boolean,
        "Char" => SpecialType::Char,
        "SByte" => SpecialType::SByte,
        "Byte" => SpecialType::Byte,
        "Int16" => SpecialType::Int16,
        "UInt16" => SpecialType::UInt16,
        "Int32" => SpecialType::Int32,
        "UInt32" => SpecialType::UInt32,
        "Int64" => SpecialType::Int64,
        "UInt64" => SpecialType::UInt64,
        "Single" => SpecialType::Single,
        "Double" => SpecialType::Double,
        "Decimal" => SpecialType::Decimal,
        _ => return None,
    })
}

/// A named-type symbol from a namespace (empty or dotted) and a simple name.
fn named_symbol(namespace: &str, name: &str) -> TypeSymbol {
    let mut parts: Vec<Box<str>> = Vec::new();
    if !namespace.is_empty() {
        for part in namespace.split('.') {
            parts.push(part.into());
        }
    }
    parts.push(name.into());
    TypeSymbol::Named(parts.into_boxed_slice())
}

/// Whether `base` is the named type `namespace.name`.
fn is_base(base: &Option<TypeSymbol>, namespace: &str, name: &str) -> bool {
    matches!(base, Some(symbol) if *symbol == named_symbol(namespace, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_events_require_accessor_metadata() {
        use lamella_pe::{ImageBuilder, TypeSig, method_signature};

        let mut image = ImageBuilder::new("events.dll", "events");
        let object = image.object_type();
        let handler = image.type_ref("System", "Action");
        let ty = image.add_type("", "Members", object, 0x81);
        let signature = method_signature(true, &[TypeSig::Class(handler)], &TypeSig::Void);
        for (name, flags) in [("Ordinary", 0x446), ("SpecialNameOnly", 0xc46)] {
            image.add_abstract_method(&alloc::format!("add_{name}"), &signature, flags, &[]);
            image.add_abstract_method(&alloc::format!("remove_{name}"), &signature, flags, &[]);
        }
        let add = image.add_abstract_method("add_Actual", &signature, 0xc46, &[]);
        let remove = image.add_abstract_method("remove_Actual", &signature, 0xc46, &[]);
        let event = image.add_event("Actual", handler);
        image.add_event_map(ty, event);
        image.add_method_semantics(0x8, add, event);
        image.add_method_semantics(0x10, remove, event);
        let bytes = image.finish(Token::new(0, 0), true);
        let assembly = Assembly::read(&bytes).expect("metadata image");
        let mut model = Model::new();
        load_assembly(&mut model, &assembly, "consumer");
        let info = model.get("", "Members").expect("imported type");
        for name in ["Ordinary", "SpecialNameOnly"] {
            assert!(info.find_event(name).is_none(), "{name} has no event association");
            assert!(info.methods.iter().filter(|method| method.name.ends_with(name))
                .all(|method| !method.is_accessor));
        }
        assert!(info.find_event("Actual").is_some(), "the declared event remains available");
        assert_eq!(info.methods.iter().filter(|method| method.is_accessor).count(), 2);
    }

    #[test]
    fn imported_properties_require_accessor_metadata() {
        use lamella_pe::{ImageBuilder, TypeSig, method_signature, property_signature};

        let mut image = ImageBuilder::new("members.dll", "members");
        let object = image.object_type();
        let ty = image.add_type("", "Members", object, 0x81);
        let getter_sig = method_signature(true, &[], &TypeSig::Int32);
        let setter_sig = method_signature(true, &[TypeSig::Int32], &TypeSig::Void);
        image.add_abstract_method("get_Ordinary", &getter_sig, 0x446, &[]);
        image.add_abstract_method("set_Ordinary", &setter_sig, 0x446, &[]);
        let getter = image.add_abstract_method("get_Actual", &getter_sig, 0xc46, &[]);
        let setter = image.add_abstract_method("set_Actual", &setter_sig, 0xc46, &[]);
        let property = image.add_property("Actual", &property_signature(true, &[], &TypeSig::Int32), 0);
        image.add_property_map(ty, property);
        image.add_method_semantics(0x2, getter, property);
        image.add_method_semantics(0x1, setter, property);
        let bytes = image.finish(Token::new(0, 0), true);
        let assembly = Assembly::read(&bytes).expect("metadata image");
        let mut model = Model::new();
        load_assembly(&mut model, &assembly, "consumer");
        let info = model.get("", "Members").expect("imported type");
        assert!(info.find_property("Ordinary").is_none(), "an ordinary method is not a property");
        let actual = info.find_property("Actual").expect("declared property");
        assert!(actual.has_getter && actual.has_setter);
        assert!(info.methods.iter().filter(|method| method.name.ends_with("Ordinary"))
            .all(|method| !method.is_accessor));
    }

    #[test]
    fn imported_signature_slots_keep_their_declaring_type_and_method() {
        use lamella_pe::{ImageBuilder, TypeSig, generic_method_signature};

        let mut image = ImageBuilder::new("library.dll", "library");
        let object = image.object_type();
        let global = image.add_type("", "T", object, 1);
        let owner = image.add_type("", "Host`1", object, 0x81);
        image.add_generic_param(owner, 0, 0, "T");
        for extra in [TypeSig::Int32, TypeSig::String] {
            let signature = generic_method_signature(true, 1, &[
                TypeSig::Var(0), TypeSig::MVar(0), TypeSig::Class(global), extra,
            ], &TypeSig::MVar(0));
            let method = image.add_abstract_method("Mix", &signature, 0x446, &[]);
            image.add_generic_param(method, 0, 0, "T");
        }
        let bytes = image.finish(Token::new(0, 0), true);
        let assembly = Assembly::read(&bytes).expect("generic reference");
        let model = load_references(&[assembly], "consumer");
        let info = model.get("", "Host`1").unwrap();
        let first = &info.methods[0];
        let second = &info.methods[1];
        assert_ne!(first.parameters[0], first.parameters[1]);
        assert_ne!(first.parameters[0], first.parameters[2]);
        assert_ne!(first.parameters[1], first.parameters[2]);
        assert_eq!(first.parameters[0], second.parameters[0]);
        assert_ne!(first.parameters[1], second.parameters[1]);

        let int = TypeSymbol::special(SpecialType::Int32);
        let string = TypeSymbol::special(SpecialType::String);
        let closed = info.instantiate(core::slice::from_ref(&int)).unwrap();
        let method = closed.methods[0].instantiate(core::slice::from_ref(&string)).unwrap();
        assert_eq!(method.return_type, string);
        assert_eq!(method.parameters, [int.clone(), string, named_symbol("", "T"), int]);
    }

    #[test]
    fn primitive_signature_elements_map_to_special_types() {
        assert_eq!(
            primitive_symbol(&SigType::I4),
            Some(TypeSymbol::Special(SpecialType::Int32))
        );
        assert_eq!(
            primitive_symbol(&SigType::String),
            Some(TypeSymbol::Special(SpecialType::String))
        );
        assert_eq!(
            primitive_symbol(&SigType::Void),
            Some(TypeSymbol::Special(SpecialType::Void))
        );
        assert_eq!(
            primitive_symbol(&SigType::R8),
            Some(TypeSymbol::Special(SpecialType::Double))
        );
        assert_eq!(
            primitive_symbol(&SigType::Object),
            Some(TypeSymbol::Special(SpecialType::Object))
        );
        assert_eq!(primitive_symbol(&SigType::IntPtr), None);
        assert_eq!(
            primitive_symbol(&SigType::SzArray(Box::new(SigType::I4))),
            None
        );
    }

    #[test]
    fn named_symbol_joins_namespace_and_name() {
        assert_eq!(
            named_symbol("System", "String").to_string(),
            "System.String"
        );
        assert_eq!(
            named_symbol("System.IO", "Stream").to_string(),
            "System.IO.Stream"
        );
        assert_eq!(named_symbol("", "Widget").to_string(), "Widget");
    }

    /// A referenced constant that is a NaN is read as .NET's NaN, whatever its bits: csc writes
    /// `0xFFF8000000000000` and `0xFFC00000` for a use of one with a payload, of the positive NaN
    /// and of a signaling one, measured. Every other value is read exactly.
    #[test]
    fn a_referenced_nan_constant_is_read_as_dotnets_nan() {
        let real = |bits: u64, suffix| Some(Literal::Real { bits, suffix });
        let doubles: [u64; 4] = [
            0x7FF8_0000_0000_0000,
            0x7FF8_0000_0000_0123,
            0xFFF0_0000_0000_0789,
            0x7FF0_0000_0000_0001,
        ];
        for bits in doubles {
            assert_eq!(
                constant_to_literal(ConstantValue::R8(f64::from_bits(bits))),
                real(0xFFF8_0000_0000_0000, RealSuffix::Double),
                "{bits:#018X}"
            );
        }
        for bits in [0x7FC0_0000u32, 0x7FC0_0123, 0xFF80_0789, 0x7F80_0001] {
            assert_eq!(
                constant_to_literal(ConstantValue::R4(f32::from_bits(bits))),
                real(0xFFF8_0000_0000_0000, RealSuffix::Float),
                "{bits:#010X}"
            );
        }
        assert_eq!(
            constant_to_literal(ConstantValue::R8(-0.0)),
            real((-0.0f64).to_bits(), RealSuffix::Double)
        );
        assert_eq!(
            constant_to_literal(ConstantValue::R4(f32::MAX)),
            real(f64::from(f32::MAX).to_bits(), RealSuffix::Float)
        );
    }
}
