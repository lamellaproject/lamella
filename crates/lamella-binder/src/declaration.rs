//! Collecting the types and members declared in source (ECMA-334 1st ed,
//! clauses 16-18).

use crate::bind::{bind_type, parameter_symbol};
use crate::bound::{Binder, cast_constant, integer_literal, literal_int_value};
use lamella_syntax::token::{IntegerSuffix, RealSuffix};
use crate::resolve::TypeTable;
use crate::special::SpecialType;
use crate::symbols::{
    Accessibility, ConstantKey, EventSymbol, FieldSymbol, MethodSymbol, Model,
    ObsoleteMember, ObsoleteTarget, ObsoleteUse, PropertySymbol, TypeInfo, TypeKind,
    TypeParameterConstraints, metadata_type_name,
};
use crate::types::{TypeParameterOwner, TypeParameterSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_syntax::ast::{
    AttributeArgument, AttributeSection, BinaryOperator, CompilationUnit, EnumDecl, Expr,
    ExprKind, Literal, Member, Modifier, NamespaceMember, Parameter, QualifiedName, TypeDecl,
    TypeKind as SyntaxTypeKind, TypeParameterConstraint as SyntaxConstraint, TypeRef, UnaryOperator,
    UsingDirective, auto_property_backing_field_name, explicit_interface_member_name,
    is_auto_property,
};
use lamella_syntax::version::LanguageVersion;

mod obsolete_indexers;
mod reference_delegates;

/// Builds the [`Model`] of every type and member declared in `unit`, resolving constants
/// at their declared types. Constants that need an external reference remain unresolved.
#[must_use]
pub fn collect_model(unit: &CompilationUnit) -> Model {
    let mut model = Model::new();
    let unit = &*crate::records::prepare_unit(unit, &model, LanguageVersion::DEFAULT);
    collect_into(&mut model, unit);
    model.link_bases();
    resolve_constants(&mut model, core::slice::from_ref(unit));
    model
}

/// Adds `unit`'s declared types to an existing model (e.g. one already holding the
/// reference assemblies). The caller links bases once the model is complete.
/// Collected constant and parameter-default values are provisional until
/// [`resolve_constants`] evaluates their bound expressions.
pub fn collect_into(model: &mut Model, unit: &CompilationUnit) {
    let unit = &*crate::records::prepare_unit(unit, model, LanguageVersion::DEFAULT);
    collect_declared(model, unit);
    model.source_units += 1;
    model.add_scoped_global_usings(unit);
    model.link_nested_type_parameters();
}

fn collect_declared(model: &mut Model, unit: &CompilationUnit) {
    for member in &unit.members {
        collect_namespace_member(member, "", &[], model);
    }
    // A top-level type defaults to internal accessibility (ECMA-334 2nd ed 10.5.1;
    // 4th ed 10.5.1; C# 3.0 spec, 3.5.1; C# 4.0 spec, 3.5.1; ECMA-334 5th ed 8.5.2;
    // 6th ed 7.5.2; 7th ed 7.5.2).
    model.default_toplevel_types_to_internal();
}

/// Builds a [`TypeTable`] of every type declared in `unit` (the existence-only
/// view derived from the full [`Model`]).
#[must_use]
pub fn collect_types(unit: &CompilationUnit) -> TypeTable {
    collect_model(unit).type_table()
}

// Inside its enclosing type, an enum member has the enum type constructed
// with the enclosing parameters (ECMA-334 4th ed 25.1.11, Nested types in
// generic classes).
fn enum_literal_type(
    namespace: &str,
    name: &str,
    enclosing: &[TypeParameterSymbol],
) -> TypeSymbol {
    match named_symbol(namespace, name) {
        TypeSymbol::Named(definition) if !enclosing.is_empty() => TypeSymbol::Instantiation {
            definition,
            arguments: enclosing.iter().map(TypeParameterSymbol::as_type).collect(),
        },
        ty => ty,
    }
}

fn record_declaration_modifiers(info: &mut TypeInfo, declaration: &TypeDecl) {
    info.is_static_class = info.kind == TypeKind::Class
        && declaration.modifiers.contains(&Modifier::Static);
    info.is_private_protected = crate::program::is_private_protected(&declaration.modifiers);
}

fn collect_namespace_member(
    member: &NamespaceMember,
    namespace: &str,
    enclosing_parameters: &[TypeParameterSymbol],
    model: &mut Model,
) {
    match member {
        NamespaceMember::Namespace(declaration) => {
            let inner = join_namespace(namespace, &declaration.name);
            model.declare_namespace(&inner);
            for inner_member in &declaration.members {
                collect_namespace_member(inner_member, &inner, enclosing_parameters, model);
            }
        }
        NamespaceMember::Type(declaration) => {
            let mut info = type_info(namespace, declaration, model.language_version, model.source_units);
            record_declaration_modifiers(&mut info, declaration);
            info.type_parameter_variance = crate::program::variance::interface_variance(declaration, enclosing_parameters.len());
            let mut parameters = enclosing_parameters.to_vec();
            parameters.extend_from_slice(&info.type_parameters);
            bind_collected_parameters(&mut info, &parameters);
            // Only parts that specify accessibility must agree on it (ECMA-334 4th ed
            // 17.1.1, C# 3.0 spec, 10.2.2, C# 4.0 spec, 10.2.2, ECMA-334 5th ed
            // 15.2.2.1, 6th ed 14.2.2.1, and 7th ed 15.2.2.1).
            if info.is_partial && !writes_accessibility(&declaration.modifiers) {
                if let Some(existing) = model.get(namespace, &info.name) {
                    info.accessibility = existing.accessibility;
                }
            }
            model.insert_type_part(info, Some((model.source_units, declaration.span.start)));
            if declaration.modifiers.contains(&Modifier::Partial) {
                let kinds = model.partial_kinds.entry(declared_full_name(namespace, declaration)).or_default();
                let kind = crate::symbols::NestedTypeKind::of(declaration);
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            collect_nested_types(declaration, namespace, &parameters, model);
        }
        NamespaceMember::Enum(declaration) => {
            let mut info = TypeInfo::new(namespace, &declaration.name, TypeKind::Enum);
            info.accessibility = accessibility_of(&declaration.modifiers);
            info.is_private_protected = crate::program::is_private_protected(&declaration.modifiers);
            info.is_sealed = true;
            let enum_base = named_symbol("System", "Enum");
            info.bases.push(enum_base.clone());
            info.base = Some(enum_base);
            let enum_ty = enum_literal_type(namespace, &declaration.name, enclosing_parameters);
            let numbering = enum_member_numbering(&declaration.members);
            for (member, (_, value)) in declaration.members.iter().zip(numbering) {
                info.fields.push(FieldSymbol {
                    name: member.name.clone(),
                    ty: enum_ty.clone(),
                    is_static: true,
                    is_readonly: false,
                    is_volatile: false,
                    accessibility: Accessibility::Public,
                    constant: Some(integer_literal(value)),
                    is_required: false,
                });
            }
            model.insert(info);
        }
        NamespaceMember::Delegate(declaration) => {
            let mut info =
                TypeInfo::new(namespace, &declared_delegate_name(declaration), TypeKind::Delegate);
            info.type_parameters = TypeParameterOwner::source_type(
                &qualified_type_name(namespace, &info.name), &declaration.type_parameters,
            );
            info.type_parameter_variance = crate::program::variance::declared_variance(&declaration.type_parameters, enclosing_parameters.len());
            info.type_parameter_constraints =
                constraints_by_parameter(&info.type_parameters, &declaration.constraints);
            info.accessibility = accessibility_of(&declaration.modifiers);
            info.is_private_protected = crate::program::is_private_protected(&declaration.modifiers);
            // Delegate types are implicitly sealed (ECMA-334 2nd ed 22.1, 4th ed 22.1,
            // C# 3.0 spec, 15.1, C# 4.0 spec, 15.1, ECMA-334 5th ed 20.2,
            // 6th ed 19.2, and 7th ed 20.2).
            info.is_sealed = true;
            let delegate_base = named_symbol("System", "MulticastDelegate");
            info.bases.push(delegate_base.clone());
            info.base = Some(delegate_base);
            info.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: false,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: "Invoke".into(),
                return_type: bind_type(&declaration.return_type),
                parameters: declaration
                    .parameters
                    .iter()
                    .map(parameter_symbol)
                    .collect(),
                parameter_info: crate::bind::parameter_infos(&declaration.parameters),
                is_static: false,
                is_params: has_params_array(&declaration.parameters),
                is_vararg: false,
                is_virtual: false,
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
            reference_delegates::record_invoke_result(&mut info, &declaration.return_type);
            let mut parameters = enclosing_parameters.to_vec();
            parameters.extend_from_slice(&info.type_parameters);
            bind_collected_parameters(&mut info, &parameters);
            model.insert(info);
        }
    }
}

/// Collects the class/struct types nested in `declaration`, each keyed under the
/// enclosing type's full name (so `Outer.Inner` resolves to it) and marked with its
/// enclosing type (driving the `NestedClass` row + empty namespace at emission). Recurses
/// for deeper nesting. Nested enums/delegates are a follow-up.
fn collect_nested_types(
    declaration: &TypeDecl,
    namespace: &str,
    parameters: &[TypeParameterSymbol],
    model: &mut Model,
) {
    let enclosing_full = declared_full_name(namespace, declaration);
    for member in &declaration.members {
        if let Member::NestedType(nested) = member {
            collect_namespace_member(nested, &enclosing_full, parameters, model);
            if let Some(name) = nested_member_name(nested) {
                model.set_enclosing(&enclosing_full, &name, &enclosing_full);
            }
        }
    }
}

/// Binds parameter mentions in a newly collected declaration, while qualified names and aliases
/// still have their source spelling. A method's parameters are in scope in its signature and
/// constraints. Its explicit interface qualifier is in the enclosing type's scope.
fn bind_collected_parameters(info: &mut TypeInfo, parameters: &[TypeParameterSymbol]) {
    fn bind(ty: &mut TypeSymbol, parameters: &[TypeParameterSymbol]) {
        match ty {
            TypeSymbol::Named(parts) if parts.len() == 1 => {
                if let Some(parameter) = parameters.iter().rev().find(|p| p.name == parts[0]) {
                    *ty = parameter.as_type();
                }
            }
            TypeSymbol::Instantiation { arguments, .. } => {
                for argument in arguments.iter_mut() {
                    bind(argument, parameters);
                }
            }
            TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element) | TypeSymbol::ByRef(element) => {
                bind(element, parameters);
            }
            TypeSymbol::Named(_) | TypeSymbol::Parameter(_) | TypeSymbol::Special(_) | TypeSymbol::Error => {}
        }
    }
    if !parameters.is_empty() {
        for ty in info.bases.iter_mut()
            .chain(info.fields.iter_mut().map(|field| &mut field.ty))
            .chain(info.properties.iter_mut().flat_map(|p| core::iter::once(&mut p.ty).chain(&mut p.explicit_interface)))
            .chain(info.events.iter_mut().flat_map(|e| core::iter::once(&mut e.ty).chain(&mut e.explicit_interface)))
            .chain(info.type_parameter_constraints.iter_mut().flat_map(|c| &mut c.types))
        {
            bind(ty, parameters);
        }
    }
    for method in info.methods.iter_mut().chain(&mut info.constructors) {
        if parameters.is_empty() && method.type_parameters.is_empty() {
            continue;
        }
        if let Some(interface) = &mut method.explicit_interface {
            bind(interface, parameters);
        }
        let mut scope = parameters.to_vec();
        scope.extend_from_slice(&method.type_parameters);
        for ty in core::iter::once(&mut method.return_type)
            .chain(&mut method.parameters)
            .chain(method.type_parameter_constraints.iter_mut().flat_map(|c| &mut c.types))
        {
            bind(ty, &scope);
        }
    }
}

/// The metadata name a type declaration is collected under: its declared name with generic arity
/// mangled in ([`crate::symbols::metadata_type_name`]). Every C# 1.0 declaration has no type
/// parameters, so this is the declared name unchanged for all of them.
pub(crate) fn declared_type_name(declaration: &TypeDecl) -> alloc::string::String {
    metadata_type_name(&declaration.name, declaration.type_parameters.len())
}

/// The metadata name a DELEGATE declaration is collected under, arity mangled in exactly as
/// [`declared_type_name`] does it for a class.
///
/// A delegate is a class in metadata, so its arity mangles by the same II.10.7.2 rule and there is
/// no second convention to keep straight -- the two functions differ only in the AST node they
/// read, which is why this one is three lines rather than a parameter on that one.
pub(crate) fn declared_delegate_name(
    declaration: &lamella_syntax::ast::DelegateDecl,
) -> alloc::string::String {
    metadata_type_name(&declaration.name, declaration.type_parameters.len())
}

/// The metadata name of a nested type member (a class/struct/interface/enum/delegate). An enum
/// cannot declare type parameters, so it alone is collected under its bare name here.
fn nested_member_name(member: &NamespaceMember) -> Option<alloc::string::String> {
    match member {
        NamespaceMember::Type(declaration) => Some(declared_type_name(declaration)),
        NamespaceMember::Enum(declaration) => Some(declaration.name.to_string()),
        NamespaceMember::Delegate(declaration) => Some(declared_delegate_name(declaration)),
        NamespaceMember::Namespace(_) => None,
    }
}

// Reference loading needs the source names before the declaration pass
// can bind any members. Use the same keys that pass will insert.
pub(crate) fn source_type_names(units: &[CompilationUnit]) -> BTreeSet<String> {
    fn visit_source_names(member: &NamespaceMember, scope: &str, names: &mut BTreeSet<String>) {
        if let NamespaceMember::Namespace(ns) = member {
            let path = join_namespace(scope, &ns.name);
            for child in &ns.members {
                visit_source_names(child, &path, names);
            }
        } else if let Some(name) = nested_member_name(member) {
            let full = qualified_type_name(scope, &name);
            if let NamespaceMember::Type(ty) = member {
                for child in &ty.members {
                    if let Member::NestedType(nested) = child {
                        visit_source_names(nested, &full, names);
                    }
                }
            }
            names.insert(full);
        }
    }
    let mut names = BTreeSet::new();
    for unit in units {
        for member in &unit.members {
            visit_source_names(member, "", &mut names);
        }
    }
    names
}

/// A declaration's own full name IN THE MODEL'S KEY SPACE: its namespace joined to its metadata
/// name, so `class Box<T>` is `` Box`1 `` and not `Box` ([`declared_type_name`]). The string form
/// of the symbol every consumer looks the declaration up by, and the scope its nested types and
/// its `const` fields are keyed under.
///
/// **CALL THIS WHEREVER A WALK DESCENDS INTO A TYPE, IN EITHER CRATE.** The model keys a nested
/// type under this exact string ([`collect_nested_types`]), so a walk that spells the enclosing
/// name any other way asks about a type that does not exist -- and the miss is silent, because
/// "no such type" and "a type with no members" are the same answer. A body bound under the
/// unmangled spelling reported `CS0103: the name 'index' does not exist in the current context`
/// for the nested type's OWN field, and an assembler that descended the same way emitted the
/// nested type as a TOP-LEVEL `TypeDef` while its use sites named the nested one -- an image that
/// compiles and cannot load.
///
/// A non-generic declaration mangles to itself, so this is the declared name unchanged for every
/// C# 1.0 program.
pub fn declared_full_name(namespace: &str, declaration: &TypeDecl) -> alloc::string::String {
    qualified_type_name(namespace, &declared_type_name(declaration))
}

/// The name the declaration pass stores a member under: an explicit interface implementation's
/// qualified `I.M`, so that simple-name lookup of `M` does not find it, and the plain name
/// otherwise.
///
/// One function for every reader of the model that has to find a member AGAIN from its
/// declaration -- the pass that folds its default arguments, and the emitter that writes them.
#[must_use]
pub fn declared_member_name(name: &str, explicit_interface: Option<&TypeRef>) -> Box<str> {
    match explicit_interface {
        Some(interface) => explicit_interface_member_name(interface, name).into(),
        None => name.into(),
    }
}

/// The name the declaration pass stores an indexer's accessor under: `get_Item` or `set_Item`
/// WHATEVER `[IndexerName]` says -- the emitter bridges the two spellings -- qualified as
/// [`declared_member_name`] qualifies any member.
#[must_use]
pub fn declared_indexer_accessor_name(
    prefix: &str,
    explicit_interface: Option<&TypeRef>,
) -> Box<str> {
    declared_member_name(&alloc::format!("{prefix}Item"), explicit_interface)
}

/// Joins a namespace (possibly empty) and a simple name into a dotted full name.
pub(crate) fn qualified_type_name(namespace: &str, name: &str) -> alloc::string::String {
    if namespace.is_empty() {
        alloc::string::String::from(name)
    } else {
        alloc::format!("{namespace}.{name}")
    }
}

/// A constant field's provisional value at its declared type (ECMA-334 2nd ed 17.3;
/// 4th ed 17.3). The binder contains only earlier constants in the same type, stored
/// as local constants so their types and converted values survive name lookup.
/// Initializers needing other declarations remain unresolved until [`resolve_constants`].
fn const_field_literal(binder: &mut Binder, expr: &Expr, target: &TypeSymbol) -> Option<Literal> {
    let diagnostics_before = binder.diagnostics().len();
    let value = binder.bind_constant_initializer(expr, target);
    if binder.diagnostics()[diagnostics_before..].iter().any(|diagnostic| {
        diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
    }) || !binder.assignable(&value, target) {
        return None;
    }
    binder.constant_value(&binder.convert(value, target))
}

/// An enum member's underlying value (21.4): its initializer folded as a constant expression,
/// with references to `prior` members resolved to their assigned values. `None` when the
/// initializer is not a constant expression, so the caller continues the auto-increment.
fn eval_enum_member(expr: &Expr, prior: &BTreeMap<Box<str>, i64>) -> Option<i64> {
    let value = fold_const(expr, &|name| prior.get(name).copied().map(integer_literal))?;
    literal_int_value(&value)
}

/// Numbers an enum's members (21.3), in declaration order, BY DEPENDENCY rather than by position.
///
/// A member initializer may name any other member of the same enum, including one declared LATER --
/// `enum E { Forward = Later, Later = 9 }` -- so a single forward walk cannot resolve it: `Later` is
/// simply not known when `Forward` is reached. Passes repeat until one resolves nothing new, which
/// terminates because every pass either fixes at least one of the finitely many members or stops.
///
/// An IMPLICIT member is its predecessor plus one, so it waits for that predecessor to resolve
/// rather than for the walk to reach it: `enum E { A = C, B, C = 5 }` gives B = 6.
///
/// These values are provisional. A member this walk cannot resolve -- one naming a constant outside
/// its enum, which needs the model -- takes the implicit sequence value, and [`resolve_constants`]
/// replaces every value here with the one folded from the member's bound initializer.
fn enum_member_numbering(members: &[lamella_syntax::ast::EnumMember]) -> Vec<(Box<str>, i64)> {
    let mut resolved: BTreeMap<Box<str>, i64> = BTreeMap::new();
    loop {
        let mut progressed = false;
        for (index, member) in members.iter().enumerate() {
            if resolved.contains_key(&member.name) {
                continue;
            }
            let value = match &member.value {
                Some(expr) => eval_enum_member(expr, &resolved),
                None => match index.checked_sub(1) {
                    None => Some(0),
                    Some(previous) => resolved.get(&members[previous].name).map(|v| v.wrapping_add(1)),
                },
            };
            if let Some(value) = value {
                resolved.insert(member.name.clone(), value);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    let mut next_value: i64 = 0;
    let mut numbered: Vec<(Box<str>, i64)> = Vec::new();
    for member in members {
        let value = resolved.get(&member.name).copied().unwrap_or(next_value);
        next_value = value.wrapping_add(1);
        numbered.push((member.name.clone(), value));
    }
    numbered
}

/// Folds supported constant-expression syntax to a [`Literal`]
/// (ECMA-334 2nd ed 14.15; 4th ed 14.16), using the caller's unqualified-name lookup.
/// Returns `None` for unsupported syntax or arithmetic faults. Expressions requiring
/// type information are resolved by the model-aware constant evaluator.
fn fold_const(expr: &Expr, lookup: &dyn Fn(&str) -> Option<Literal>) -> Option<Literal> {
    match &expr.kind {
        ExprKind::Literal(literal) => Some(literal.clone()),
        ExprKind::Parenthesized(inner) => fold_const(inner, lookup),
        ExprKind::Name { name, .. } => lookup(name),
        ExprKind::Unary { operator, operand } => {
            fold_const_unary(*operator, &fold_const(operand, lookup)?)
        }
        ExprKind::Binary {
            operator,
            left,
            right,
        } => fold_const_binary(
            *operator,
            &fold_const(left, lookup)?,
            &fold_const(right, lookup)?,
        ),
        ExprKind::Cast { target, operand } => {
            let operand = fold_const(operand, lookup)?;
            match bind_type(target) {
                TypeSymbol::Special(special) => cast_constant(&operand, special),
                // Keep a provisional enum value. A null cast to a named type needs
                // the model to resolve the target and apply the language version.
                TypeSymbol::Named(_) => match operand {
                    Literal::Integer { .. } | Literal::Character(_) => Some(operand),
                    _ => None,
                },
                _ => None,
            }
        }
        ExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => {
            let condition = fold_const(condition, lookup)?;
            // Selecting one arm does not make a conditional with a nonconstant arm constant
            // (ECMA-334 2nd ed 14.15; 4th ed 14.16).
            let when_true = fold_const(when_true, lookup)?;
            let when_false = fold_const(when_false, lookup)?;
            match condition {
                Literal::Boolean(true) => Some(when_true),
                Literal::Boolean(false) => Some(when_false),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A DEFAULT ARGUMENT's constant value (15.6.2.13), folded without the model.
///
/// The declaration-order half of the two-stage treatment a `const` field already gets: what folds
/// from the expression alone folds here, and `resolve_constants` fills what needs the whole model
/// (`PinMode.Input` names a type this pass may not have collected). `None` means "not yet known",
/// never "required" -- only the second pass settles that.
///
///
/// ```text
///     default(int)     Int32 0            the type's zero, as expected
///     default(string)  NullReference      as expected
///     default(S)       NullReference      MEASURED. A STRUCT, spelled as a null reference.
/// ```
///
pub fn fold_parameter_default(expr: &Expr) -> Option<Literal> {
    if let ExprKind::DefaultValue(Some(target)) = &expr.kind {
        return Some(default_value_literal(target));
    }
    fold_const(expr, &|_| None)
}

/// What `default(T)` contributes as a parameter's default: the zero of a predefined value type,
/// and `Literal::Null` for everything else. See [`fold_parameter_default`] for why a STRUCT lands
/// in the second group.
pub(crate) fn default_value_literal(target: &lamella_syntax::ast::TypeRef) -> Literal {
    use lamella_syntax::ast::{PredefinedType, TypeRefKind};
    let TypeRefKind::Predefined(predefined) = &target.kind else {
        return Literal::Null;
    };
    match predefined {
        PredefinedType::Bool => Literal::Boolean(false),
        PredefinedType::Char => Literal::Character(0),
        PredefinedType::Float => Literal::Real {
            bits: 0.0f64.to_bits(),
            suffix: lamella_syntax::token::RealSuffix::Float,
        },
        PredefinedType::Double => Literal::Real {
            bits: 0.0f64.to_bits(),
            suffix: lamella_syntax::token::RealSuffix::Double,
        },
        PredefinedType::Decimal => Literal::Decimal {
            lo: 0,
            mid: 0,
            hi: 0,
            scale: 0,
            negative: false,
        },
        PredefinedType::Sbyte
        | PredefinedType::Byte
        | PredefinedType::Short
        | PredefinedType::Ushort
        | PredefinedType::Int
        | PredefinedType::Uint
        | PredefinedType::Long
        | PredefinedType::Ulong => integer_literal(0),
        _ => Literal::Null,
    }
}

/// Returns the signed minimum for a matching magnitude and suffix. The int magnitude takes
/// no suffix. The long magnitude also permits L or l (ECMA-334 2nd ed 9.4.4.2, Integer literals).
///
///
///
/// The binder checks the token's spelling and position before assigning the returned type.
/// The declaration pass uses the value provisionally until the binder checks the initializer.
pub(crate) fn negated_integer_min_literal(operand: &Literal) -> Option<(Literal, SpecialType)> {
    match operand {
        Literal::Integer {
            value: 9_223_372_036_854_775_808,
            suffix: IntegerSuffix::None | IntegerSuffix::Long,
            ..
        } => Some((
            Literal::Integer {
                value: 9_223_372_036_854_775_808,
                decimal: false,
                suffix: IntegerSuffix::Long,
            },
            SpecialType::Int64,
        )),
        Literal::Integer {
            value: 2_147_483_648,
            suffix: IntegerSuffix::None,
            ..
        } => Some((
            Literal::Integer {
                value: (-2_147_483_648i64) as u64,
                decimal: false,
                suffix: IntegerSuffix::None,
            },
            SpecialType::Int32,
        )),
        _ => None,
    }
}

/// Folds a unary operator applied to a constant operand
/// (ECMA-334 2nd ed 14.6.1-14.6.4; 4th ed 14.6.1-14.6.4).
pub(crate) fn fold_const_unary(operator: UnaryOperator, operand: &Literal) -> Option<Literal> {
    match operator {
        UnaryOperator::Plus => Some(operand.clone()),
        UnaryOperator::Minus if negated_integer_min_literal(operand).is_some() => {
            negated_integer_min_literal(operand).map(|(literal, _)| literal)
        }
        UnaryOperator::Minus => match operand {
            Literal::Real { bits, suffix } => Some(real_constant(-f64::from_bits(*bits), *suffix)),
            Literal::Decimal { lo, mid, hi, scale, negative } => Some(Literal::Decimal {
                lo: *lo,
                mid: *mid,
                hi: *hi,
                scale: *scale,
                // Decimal negation subtracts from zero (ECMA-334 2nd ed 14.6.2;
                // 4th ed 14.6.2). Both editions require the scale before rounding
                // to be the larger operand scale (2nd ed 14.7.5; 4th ed 14.7.5).
                // Signed zeros are optional in C# 2 (ECMA-334 4th ed 11.1.7).
                // Callers must normalize zero's sign and scale to zero for C# 1
                // (ECMA-334 2nd ed 11.1.6).
                negative: (*lo != 0 || *mid != 0 || *hi != 0 || *scale != 0) && !negative,
            }),
            _ => Some(integer_literal(literal_int_value(operand)?.checked_neg()?)),
        },
        UnaryOperator::Complement => Some(integer_literal(!literal_int_value(operand)?)),
        UnaryOperator::Not => match operand {
            Literal::Boolean(value) => Some(Literal::Boolean(!value)),
            _ => None,
        },
        _ => None,
    }
}

/// The f64 value of a numeric constant literal -- a real's stored bits, or an integer widened to
/// double -- for folding floating-point constant arithmetic.
fn real_value(literal: &Literal) -> Option<f64> {
    match literal {
        Literal::Real { bits, .. } => Some(f64::from_bits(*bits)),
        Literal::Integer { .. } => Some(literal_int_value(literal)? as f64),
        _ => None,
    }
}

/// Whether a numeric literal is a `double` -- a real with no suffix or the `d`/`D` suffix. Binary
/// numeric promotion (14.7.2) makes an arithmetic result double when either operand is one.
fn is_double_literal(literal: &Literal) -> bool {
    matches!(
        literal,
        Literal::Real {
            suffix: RealSuffix::None | RealSuffix::Double,
            ..
        }
    )
}

/// .NET's NaN: the bits csc writes for every `double` NaN constant. It is the NaN x86 makes for
/// `0.0 / 0.0`, quiet, with no payload and the sign bit set. A `float` NaN is held at these bits
/// too, since [`SINGLE_NAN_BITS`] widens to exactly them.
const NAN_BITS: u64 = 0xFFF8_0000_0000_0000;

/// .NET's NaN as a `float`: the bits csc writes for every `float` NaN constant.
const SINGLE_NAN_BITS: u32 = 0xFFC0_0000;

/// A `float` or `double` constant of `value`: rounded to single precision when `suffix` is
/// [`RealSuffix::Float`], and held at [`NAN_BITS`] when it is a NaN, whichever NaN it is.
///
pub(crate) fn real_constant(value: f64, suffix: RealSuffix) -> Literal {
    let value = if suffix == RealSuffix::Float {
        f64::from(value as f32)
    } else {
        value
    };
    Literal::Real {
        bits: if value.is_nan() { NAN_BITS } else { value.to_bits() },
        suffix,
    }
}

/// The `float` a real constant of `bits` stands for, as csc writes it: the value narrowed to
/// single precision, which is exact for a `float` constant the binder made, and .NET's NaN,
/// `0xFFC00000`, for any NaN. That NaN is written here, not by the narrowing conversion, which
/// leaves the sign and payload of a NaN it narrows unspecified.
#[must_use]
pub fn single_constant(bits: u64) -> f32 {
    let value = f64::from_bits(bits);
    if value.is_nan() {
        f32::from_bits(SINGLE_NAN_BITS)
    } else {
        value as f32
    }
}

/// Compares the UTF-16 code units of two non-null string constants
/// (ECMA-334 2nd ed 14.9.7, String equality operators).
pub(crate) fn fold_string_equality(
    operator: BinaryOperator,
    left: &Literal,
    right: &Literal,
) -> Option<Literal> {
    let (Literal::String(left), Literal::String(right)) = (left, right) else { return None };
    match operator {
        BinaryOperator::Equal => Some(Literal::Boolean(left == right)),
        BinaryOperator::NotEqual => Some(Literal::Boolean(left != right)),
        _ => None,
    }
}

/// Folds supported binary operations on literal values without checking operand types or
/// whether the source expression is permitted in a constant expression
/// (ECMA-334 2nd ed 14.7-14.11, 14.15; 4th ed 14.7-14.11, 14.16).
/// Integral arithmetic uses checked i64 operations and returns `None` on overflow
/// or division by zero; a narrower or unsigned result is not checked or wrapped at that
/// width here, so callers needing an operand's declared width use the typed integral
/// evaluator. Floating-point results use [`real_constant`]; string `+` concatenates, and
/// decimal operations use the decimal constant evaluator.
pub(crate) fn fold_const_binary(
    operator: BinaryOperator,
    left: &Literal,
    right: &Literal,
) -> Option<Literal> {
    use BinaryOperator as Op;
    if let Some(value) = crate::decimal_constant::binary(operator, left, right) {
        return value.ok();
    }
    if let Some(value) = fold_string_equality(operator, left, right) {
        return Some(value);
    }
    // For C# 1-7.3, two null operands fold as equal: == to true and != to false.
    // Two null literals give that constant without overload resolution (ECMA-334
    // 4th ed 14.9; 5th ed 12.11.1; 6th ed 11.11.1; 7th ed 12.12.1). Null string
    // or reference constants give it through string equality (ECMA-334 2nd ed 14.9.7;
    // 4th ed 14.9.7; C# 3.0 spec, 7.9.7; C# 4.0 spec, 7.10.7; ECMA-334 5th ed
    // 12.11.8; 6th ed 11.11.8; 7th ed 12.12.8) or reference equality (ECMA-334
    // 2nd ed 14.9.6; 4th ed 14.9.6; C# 3.0 spec, 7.9.6; C# 4.0 spec, 7.10.6;
    // ECMA-334 5th ed 12.11.7; 6th ed 11.11.7; 7th ed 12.12.7).
    if matches!((left, right), (Literal::Null, Literal::Null)) {
        return match operator {
            Op::Equal => Some(Literal::Boolean(true)),
            Op::NotEqual => Some(Literal::Boolean(false)),
            _ => None,
        };
    }
    if operator == Op::Add
        && (matches!(left, Literal::String(_)) || matches!(right, Literal::String(_)))
    {
        let units = |lit: &Literal| match lit {
            Literal::String(s) => Some(s.to_vec()),
            Literal::Null => Some(Vec::new()),
            _ => None,
        };
        if let (Some(mut concatenated), Some(tail)) = (units(left), units(right)) {
            concatenated.extend_from_slice(&tail);
            return Some(Literal::String(concatenated.into()));
        }
    }
    if matches!(left, Literal::Real { .. }) || matches!(right, Literal::Real { .. }) {
        let (lv, rv) = (real_value(left)?, real_value(right)?);
        let result = match operator {
            Op::Add => lv + rv,
            Op::Subtract => lv - rv,
            Op::Multiply => lv * rv,
            Op::Divide => lv / rv,
            Op::Modulo => lv % rv,
            Op::LessThan => return Some(Literal::Boolean(lv < rv)),
            Op::GreaterThan => return Some(Literal::Boolean(lv > rv)),
            Op::LessThanOrEqual => return Some(Literal::Boolean(lv <= rv)),
            Op::GreaterThanOrEqual => return Some(Literal::Boolean(lv >= rv)),
            Op::Equal => return Some(Literal::Boolean(lv == rv)),
            Op::NotEqual => return Some(Literal::Boolean(lv != rv)),
            _ => return None,
        };
        let suffix = if is_double_literal(left) || is_double_literal(right) {
            RealSuffix::Double
        } else {
            RealSuffix::Float
        };
        return Some(real_constant(result, suffix));
    }
    let (left, right) = (literal_int_value(left)?, literal_int_value(right)?);
    let value = match operator {
        Op::Multiply => left.checked_mul(right)?,
        Op::Divide => left.checked_div(right)?,
        Op::Modulo => left.checked_rem(right)?,
        Op::Add => left.checked_add(right)?,
        Op::Subtract => left.checked_sub(right)?,
        Op::LeftShift => left.checked_shl(u32::try_from(right).ok()?)?,
        Op::RightShift => left.checked_shr(u32::try_from(right).ok()?)?,
        Op::BitwiseAnd => left & right,
        Op::BitwiseXor => left ^ right,
        Op::BitwiseOr => left | right,
        Op::LessThan => return Some(Literal::Boolean(left < right)),
        Op::GreaterThan => return Some(Literal::Boolean(left > right)),
        Op::LessThanOrEqual => return Some(Literal::Boolean(left <= right)),
        Op::GreaterThanOrEqual => return Some(Literal::Boolean(left >= right)),
        Op::Equal => return Some(Literal::Boolean(left == right)),
        Op::NotEqual => return Some(Literal::Boolean(left != right)),
        Op::LogicalAnd => return Some(Literal::Boolean(left != 0 && right != 0)),
        Op::LogicalOr => return Some(Literal::Boolean(left != 0 || right != 0)),
    };
    Some(integer_literal(value))
}

/// Resolves the values of constant fields and enum members from their bound initializers,
/// preserving their declared types (ECMA-334 2nd ed 14.15, 17.3, 21.3;
/// 4th ed 14.16, 17.3, 21.3; C# 3.0 spec, 7.18, 10.4, 14.3;
/// C# 4.0 spec, 7.19, 10.4, 14.3; ECMA-334 5th ed 12.20, 15.4, 19.4;
/// 6th ed 11.20, 14.4, 18.4; 7th ed 12.23, 15.4, 19.4).
///
/// Binding is what makes the value the language's. A name resolves through the scope its
/// declaration sees -- `int.MaxValue`, `nameof(Main)`, a `using` alias, an enclosing type's
/// constant, a constant declared later or in another file -- and every operation is computed at
/// its operands' own types, so `1 << 33` held at `int` is 2 and `~0u` held at `ulong` is
/// 4294967295. A `const` field's initializer is bound through the same entry point its validation
/// uses ([`Binder::bind_initializer_value`]) and read by the same evaluator
/// ([`Binder::constant_value`]), so a constant validation accepts is one this pass folds.
///
/// The values the declaration walk folded without a model are cleared first, so no constant is
/// folded against a value this pass did not compute. Constants then fold in rounds until a round
/// records no new value or initializer failure. A round folds every constant whose initializer
/// names only constants already folded, so the rounds follow dependencies in any declaration
/// order. An implicit enum member after the first is its predecessor plus one (ECMA-334 2nd ed
/// 21.3; 4th ed 21.3; C# 3.0 spec, 14.3; C# 4.0 spec, 14.3; ECMA-334 5th ed 19.4;
/// 6th ed 18.4; 7th ed 19.4), so it follows its predecessor.
///
/// Unresolved constants remain in the model without a value. Validation reports invalid
/// initializers, including circular dependencies (CS0110), unresolved names, nonconstant
/// expressions (CS0133), and constant overflow. Emission requires a value for every constant.
pub fn resolve_constants(model: &mut Model, units: &[CompilationUnit]) {
    crate::bound::caller_info::index_caller_units(model, units);
    // The binder uses the model's dialect. Its diagnostics are discarded because
    // declaration validation reports initializer errors separately.
    // Only declarations in these units can suppress dependent initializer errors;
    // an unresolved constant from a separately collected model has no diagnostic
    // in this compilation.
    model.unresolved_constants.clear();
    model.failed_constants.clear();
    model.constant_dependencies.clear();
    let mut binder = Binder::with_model(core::mem::take(model));
    for (index, unit) in units.iter().enumerate() {
        binder.set_source_unit(index);
        constant_namespace(&mut binder, &unit.usings, &unit.members, "", ConstantStep::Prepare);
    }
    loop {
        let mut progress = false;
        for (index, unit) in units.iter().enumerate() {
            binder.set_source_unit(index);
            progress |=
                constant_namespace(&mut binder, &unit.usings, &unit.members, "", ConstantStep::Fold);
        }
        if !progress {
            break;
        }
    }
    for (index, unit) in units.iter().enumerate() {
        binder.set_source_unit(index);
        constant_namespace(&mut binder, &unit.usings, &unit.members, "", ConstantStep::Defaults);
        if unit.members.iter().any(contains_fixed_buffer) {
            resolve_buffer_declarations(&mut binder, &unit.usings, &unit.members, "");
        }
    }
    *model = binder.into_model();
}

/// Reserve the storage name even for an invalid buffer. Using the declared
/// element type here would make a buffer of its own containing struct look
/// like a recursive field.
fn collect_buffer_field(
    namespace: &str,
    declaration: &TypeDecl,
    member: &Member,
    name: &str,
    field_ty: &TypeSymbol,
) -> TypeSymbol {
    if matches!(member, Member::Field { buffer: Some(_), .. }) {
        named_symbol(&declared_full_name(namespace, declaration), &buffer_storage_name(name))
    } else {
        field_ty.clone()
    }
}

fn buffer_storage_name(name: &str) -> String {
    alloc::format!("<{name}>e__FixedBuffer")
}

fn contains_fixed_buffer(member: &NamespaceMember) -> bool {
    match member {
        NamespaceMember::Namespace(ns) => ns.members.iter().any(contains_fixed_buffer),
        NamespaceMember::Type(ty) => ty.members.iter().any(|member| match member {
            Member::Field { buffer: Some(_), .. } => true,
            Member::NestedType(inner) => contains_fixed_buffer(inner),
            _ => false,
        }),
        _ => false,
    }
}

/// Each part of a type resolves its element names and lengths under its own
/// imports. The constants of every part are available by this point.
fn resolve_buffer_declarations(
    binder: &mut Binder,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
) {
    let scope = binder.import_scope();
    for using in usings {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    binder.enter_lookup_namespace(namespace);
    for member in members {
        match member {
            NamespaceMember::Namespace(ns) => {
                let inner = join_namespace(namespace, &ns.name);
                resolve_buffer_declarations(binder, &ns.usings, &ns.members, &inner);
            }
            NamespaceMember::Type(ty) => resolve_buffer_member(binder, namespace, ty),
            _ => {}
        }
    }
    binder.restore_import_scope(scope);
}

fn resolve_buffer_member(binder: &mut Binder, namespace: &str, declaration: &TypeDecl) {
    let type_name = declared_type_name(declaration);
    let enclosing = named_symbol(namespace, &type_name);
    let parameters = binder.enter_declared_type_parameters(
        &enclosing, &declaration.type_parameters, &declaration.constraints,
    );
    for member in &declaration.members {
        match member {
            Member::Field { buffer: Some(buffer), ty, declarators, .. } => {
                let Some((element, width)) = binder.resolve_buffer_element(&enclosing, ty) else {
                    continue;
                };
                for (item, size) in declarators.iter().zip(&buffer.sizes) {
                    if let Some(length) = binder.evaluate_buffer_length(
                        &enclosing, &item.name, size, Some((element, width)),
                    ) {
                        let layout = crate::symbols::FixedBufferInfo {
                            element, length, byte_size: length * width,
                        };
                        register_buffer_storage(
                            binder.model_mut(), namespace, &type_name, &item.name, layout,
                        );
                    }
                }
            }
            Member::NestedType(nested) => {
                if let NamespaceMember::Type(inner) = nested.as_ref() {
                    let full = qualified_type_name(namespace, &type_name);
                    resolve_buffer_member(binder, &full, inner);
                }
            }
            _ => {}
        }
    }
    binder.exit_type_parameters(parameters);
}

/// The first field supplies the element address and alignment. The layout
/// supplies the space for the remaining elements, which follow in sequence
/// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
fn register_buffer_storage(
    model: &mut Model,
    namespace: &str,
    type_name: &str,
    name: &str,
    layout: crate::symbols::FixedBufferInfo,
) {
    let Some(owner) = model.get_mut(namespace, type_name) else { return };
    let storage_name = buffer_storage_name(name);
    let Some(field) = owner.fields.iter_mut().find(|field| {
        &*field.name == name && match &field.ty {
            TypeSymbol::Named(parts) | TypeSymbol::Instantiation { definition: parts, .. } => {
                parts.last().is_some_and(|part| **part == storage_name)
            }
            _ => false,
        }
    }) else { return };
    // The enclosing name comes from the declaration. A namespace alias in
    // the source may have changed the provisional field type during lookup.
    let full = qualified_type_name(namespace, type_name);
    let mut storage = TypeInfo::new(&full, &storage_name, TypeKind::Struct);
    let definition: Box<[Box<str>]> = full.split('.').map(Box::from)
        .chain(core::iter::once(storage.name.clone())).collect();
    storage.enclosing = Some(full.into());
    storage.is_sealed = true;
    storage.type_parameters = owner.type_parameters.clone();
    storage.type_parameter_constraints = owner.type_parameter_constraints.clone();
    let base = named_symbol("System", "ValueType");
    storage.bases.push(base.clone());
    storage.base = Some(base);
    storage.fields.push(FieldSymbol {
        name: "FixedElementField".into(),
        ty: TypeSymbol::Special(layout.element),
        is_static: false,
        is_readonly: false,
        is_volatile: false,
        accessibility: Accessibility::Public,
        constant: None,
        is_required: false,
    });
    field.ty = if owner.type_parameters.is_empty() {
        TypeSymbol::Named(definition.clone())
    } else {
        TypeSymbol::Instantiation {
            definition: definition.clone(),
            arguments: owner.type_parameters.iter().map(TypeParameterSymbol::as_type).collect(),
        }
    };
    model.fixed_buffers.insert(definition, layout);
    model.insert(storage);
}

/// What one walk over the declarations does in [`resolve_constants`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConstantStep {
    /// Records each enum's underlying type and clears every constant the declaration walk folded.
    Prepare,
    /// Folds constants and propagates initializer failures. The walk answers whether either changed.
    Fold,
    /// Stores parameter defaults after constant resolution. Each default is bound in
    /// the declaration's scope (C# 4.0 spec, 10.6.1, ECMA-334 5th ed 15.6.2.1,
    /// 6th ed 14.6.2.1, and 7th ed 15.6.2.1).
    Defaults,
}

/// One namespace body for [`resolve_constants`], under the imports its declarations see: its
/// `using` directives and every enclosing namespace (10.8), as body binding applies them.
fn constant_namespace(
    binder: &mut Binder,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
    step: ConstantStep,
) -> bool {
    let scope = binder.import_scope();
    for using in usings {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    binder.enter_lookup_namespace(namespace);
    let mut folded = false;
    for member in members {
        folded |= match member {
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                constant_namespace(binder, &declaration.usings, &declaration.members, &inner, step)
            }
            _ => constant_member(binder, member, namespace, step),
        };
    }
    binder.restore_import_scope(scope);
    folded
}

/// An abstract or extern event has no delegate variable for the constructor
/// to assign (ECMA-334 2nd ed 17.7.1, Field-like events).
fn record_struct_constructor_fields(model: &mut Model, owner: &str, declaration: &TypeDecl) {
    for member in &declaration.members {
        match member {
            Member::EventField { modifiers, declarators, .. }
                if modifiers.contains(&Modifier::Abstract) || modifiers.contains(&Modifier::Extern) =>
            {
                model.struct_events_without_fields.entry(owner.into()).or_default()
                    .extend(declarators.iter().map(|d| d.name.clone()));
            }
            Member::Field { modifiers, declarators, .. }
            | Member::EventField { modifiers, declarators, .. }
                if !is_static(modifiers) && !modifiers.contains(&Modifier::Const) =>
            {
                for field in declarators.iter().filter(|d| d.initializer.is_some()) {
                    model.struct_field_initializers.entry(owner.into()).or_default()
                        .insert(field.name.clone());
                }
            }
            // A property initializer assigns the hidden field directly
            // (ECMA-334 6th ed 14.7.4, Automatically implemented properties).
            Member::Property {
                modifiers, getter, setter, name, explicit_interface, initializer: Some(_), ..
            } if !is_static(modifiers)
                && is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), false) =>
            {
                let field = auto_property_backing_field_name(explicit_interface.as_ref(), name);
                model.struct_field_initializers.entry(owner.into()).or_default().insert(field.into());
            }
            _ => {}
        }
    }
}

/// One type or enum for [`resolve_constants`]. A nested type is walked under its enclosing type's
/// full name, which is what the model keys it by, and inside its enclosing type's type parameters.
fn constant_member(
    binder: &mut Binder,
    member: &NamespaceMember,
    namespace: &str,
    step: ConstantStep,
) -> bool {
    match member {
        NamespaceMember::Type(declaration) => {
            let type_name = declared_type_name(declaration);
            let enclosing = named_symbol(namespace, &type_name);
            let full = qualified_type_name(namespace, &type_name);
            let type_parameters = binder.enter_declared_type_parameters(
                &enclosing,
                &declaration.type_parameters,
                &declaration.constraints,
            );
            if step == ConstantStep::Defaults && !declaration.attributes.is_empty() {
                record_attribute_class_metadata(
                    binder, &enclosing, namespace, &type_name, &declaration.attributes,
                );
            }
            if step == ConstantStep::Defaults && declaration.kind == SyntaxTypeKind::Struct {
                record_struct_constructor_fields(binder.model_mut(), &full, declaration);
            }
            let mut folded = false;
            for member in &declaration.members {
                match member {
                    Member::Field {
                        modifiers,
                        declarators,
                        ..
                    } if modifiers.contains(&Modifier::Const) && step != ConstantStep::Defaults => {
                        for declarator in declarators {
                            let field = ConstantField {
                                namespace,
                                type_name: &type_name,
                                enclosing: &enclosing,
                                name: &declarator.name,
                            };
                            folded |= constant_field(binder, &field, declarator.initializer.as_ref(), step);
                        }
                    }
                    Member::NestedType(nested) => {
                        folded |= constant_member(binder, nested, &full, step);
                    }
                    _ if step == ConstantStep::Defaults => {
                        let owner = DefaultsOwner {
                            namespace,
                            type_name: &type_name,
                            enclosing: &enclosing,
                        };
                        member_defaults(binder, &owner, member);
                    }
                    _ => {}
                }
            }
            binder.exit_type_parameters(type_parameters);
            folded
        }
        NamespaceMember::Enum(declaration) => constant_enum(binder, namespace, declaration, step),
        NamespaceMember::Delegate(declaration) if step == ConstantStep::Defaults => {
            delegate_defaults(binder, namespace, declaration);
            false
        }
        NamespaceMember::Delegate(_) | NamespaceMember::Namespace(_) => false,
    }
}

fn record_attribute_class_metadata(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    namespace: &str,
    name: &str,
    sections: &[AttributeSection],
) {
    use crate::bound::AttributeValue;

    let usage = named_symbol("System", "AttributeUsageAttribute");
    let conditional = named_symbol("System.Diagnostics", "ConditionalAttribute");
    for attribute in sections
        .iter()
        .filter(|section| matches!(section.target.as_deref(), None | Some("type")))
        .flat_map(|section| &section.attributes)
    {
        let Some(bound) = binder.bind_attribute(Some(enclosing), attribute) else {
            continue;
        };
        let Some(info) = binder.model_mut().get_mut(namespace, name) else {
            continue;
        };
        crate::task_types::record_task_builder(info, &bound);
        if bound.class == usage
            && let [AttributeValue::Constant(Literal::Integer { value, .. })] = bound.fixed.as_slice()
        {
            info.attribute_class.usage = Some(crate::symbols::AttributeUsage {
                targets: *value as u32,
                allow_multiple: bound.named.iter().any(|arg| {
                    &*arg.name == "AllowMultiple"
                        && matches!(arg.value, AttributeValue::Constant(Literal::Boolean(true)))
                }),
            });
        } else if bound.class == conditional
            && let [AttributeValue::Constant(Literal::String(units))] = bound.fixed.as_slice()
            && let Ok(symbol) = String::from_utf16(units)
        {
            info.attribute_class.conditions.push(symbol.into_boxed_str());
        } else if let Some(value) = obsolete_attribute_values(&bound) {
            info.obsolete.push((ObsoleteTarget::Type, value));
        }
    }
}

fn obsolete_attribute_values(bound: &crate::bound::BoundAttribute) -> Option<ObsoleteUse> {
    use crate::bound::AttributeValue::Constant;

    if bound.class != named_symbol("System", "ObsoleteAttribute") {
        return None;
    }
    let (message, error) = match bound.fixed.as_slice() {
        [] => (None, false),
        [Constant(message)] => (Some(message), false),
        [Constant(message), Constant(Literal::Boolean(error))] => (Some(message), *error),
        _ => return None,
    };
    let message = match message {
        None | Some(Literal::Null) => None,
        Some(Literal::String(units)) => Some(String::from_utf16_lossy(units).into_boxed_str()),
        _ => return None,
    };
    Some(ObsoleteUse { message, error, site: crate::symbols::ObsoleteSite::Member })
}

// The defaults pass can resolve aliases in the declaring file and read
// constants from every file before any caller needs the attribute.
fn obsolete_attribute(
    binder: &mut Binder,
    owner: &DefaultsOwner<'_>,
    sections: &[AttributeSection],
    target: &str,
    default: bool,
) -> Option<ObsoleteUse> {
    sections.iter()
        .filter(|section| section.target.as_deref().map_or(default, |t| t == target))
        .flat_map(|section| &section.attributes)
        .find_map(|attribute| {
            let bound = binder.bind_attribute(Some(owner.enclosing), attribute)?;
            obsolete_attribute_values(&bound)
        })
}

fn record_obsolete_method(
    binder: &mut Binder,
    owner: &DefaultsOwner<'_>,
    sections: &[AttributeSection],
    name: &str,
    arity: usize,
    parameters: &[Parameter],
) {
    let Some(value) = obsolete_attribute(binder, owner, sections, "method", true) else {
        return;
    };
    let outer = binder.replace_current_type(Some(owner.enclosing.clone()));
    let signature: Vec<_> = parameters.iter()
        .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
        .collect();
    binder.replace_current_type(outer);
    if let Some(info) = binder.model_mut().get_mut(owner.namespace, owner.type_name)
        && let Some(index) = info.declared_method_index(name, arity, &signature)
    {
        let target = if name == ".ctor" {
            ObsoleteTarget::Constructor(index)
        } else {
            ObsoleteTarget::Method(index)
        };
        info.obsolete.push((target, value));
    }
}

fn record_obsolete_named(
    binder: &mut Binder,
    owner: &DefaultsOwner<'_>,
    sections: &[AttributeSection],
    name: &str,
    member: ObsoleteMember,
) {
    use ObsoleteMember::*;
    let target = match member {
        Field => "field",
        Event => "event",
        Property => "property",
        Getter | Setter | Adder | Remover => "method",
    };
    if let Some(value) = obsolete_attribute(binder, owner, sections, target, true)
        && let Some(info) = binder.model_mut().get_mut(owner.namespace, owner.type_name)
    {
        info.obsolete.push((ObsoleteTarget::Named(member, name.into()), value));
    }
}

// On a field-like event an explicit target can select the field or both
// methods (ECMA-334 2nd ed 24.2, Attribute specification).
fn record_event_field_attributes(
    binder: &mut Binder,
    owner: &DefaultsOwner<'_>,
    sections: &[AttributeSection],
    declarators: &[lamella_syntax::ast::VariableDeclarator],
) {
    use ObsoleteMember::*;
    let event = obsolete_attribute(binder, owner, sections, "event", true);
    let field = obsolete_attribute(binder, owner, sections, "field", false);
    let method = obsolete_attribute(binder, owner, sections, "method", false);
    if let Some(info) = binder.model_mut().get_mut(owner.namespace, owner.type_name) {
        for (kind, value) in [(Event, event), (Field, field), (Adder, method.clone()), (Remover, method)] {
            if let Some(value) = value {
                for item in declarators {
                    info.obsolete.push((ObsoleteTarget::Named(kind, item.name.clone()), value.clone()));
                }
            }
        }
    }
}

/// The type whose members' DEFAULT ARGUMENTS [`ConstantStep::Defaults`] is storing: its model key,
/// and its symbol, which a default's simple names resolve against.
struct DefaultsOwner<'a> {
    namespace: &'a str,
    type_name: &'a str,
    enclosing: &'a TypeSymbol,
}

/// One type member's DEFAULT ARGUMENTS for [`ConstantStep::Defaults`], stored on the model entry
/// the declaration pass made for it -- found under the name that pass gave it: a constructor as
/// `.ctor`, an indexer as its `get_Item` and `set_Item` accessors, an operator as its `op_` method
/// and an explicit implementation under its qualified name.
///
/// **EVERY KIND THAT CAN DECLARE A DEFAULT, BECAUSE EVERY ONE OF THEM IS CALLED.**
fn member_defaults(binder: &mut Binder, owner: &DefaultsOwner<'_>, member: &Member) {
    use ObsoleteMember::*;
    match member {
        Member::Method {
            name,
            attributes,
            type_parameters,
            constraints,
            parameters,
            explicit_interface,
            ..
        } => {
            let name = declared_member_name(name, explicit_interface.as_ref());
            let scope = binder.enter_type_parameters(type_parameters, constraints);
            if !crate::program::partial_methods::is_implementation(member) { store_member_defaults(binder, owner, &name, type_parameters.len(), parameters, None); }
            record_obsolete_method(binder, owner, attributes, &name, type_parameters.len(), parameters);
            binder.exit_type_parameters(scope);
        }
        Member::Constructor {
            modifiers,
            parameters,
            attributes,
            ..
        } if !is_static(modifiers) => {
            store_member_defaults(binder, owner, ".ctor", 0, parameters, None);
            record_obsolete_method(binder, owner, attributes, ".ctor", 0, parameters);
        }
        Member::Field { declarators, attributes, .. } if !attributes.is_empty() => {
            for item in declarators {
                record_obsolete_named(binder, owner, attributes, &item.name, Field);
            }
        }
        Member::EventField { declarators, attributes, .. } if !attributes.is_empty() => {
            record_event_field_attributes(binder, owner, attributes, declarators);
        }
        Member::Property { name, getter, setter, attributes, explicit_interface: None, .. } => {
            record_obsolete_named(binder, owner, attributes, name, Property);
            if let Some(getter) = getter {
                record_obsolete_named(binder, owner, &getter.attributes, name, Getter);
            }
            if let Some(setter) = setter {
                record_obsolete_named(binder, owner, &setter.attributes, name, Setter);
            }
        }
        Member::Event { name, adder, remover, attributes, explicit_interface: None, .. } => {
            record_obsolete_named(binder, owner, attributes, name, Event);
            if let Some(adder) = adder {
                record_obsolete_named(binder, owner, &adder.attributes, name, Adder);
            }
            if let Some(remover) = remover {
                record_obsolete_named(binder, owner, &remover.attributes, name, Remover);
            }
        }
        Member::Indexer {
            ty,
            parameters,
            getter,
            setter,
            explicit_interface,
            ..
        } => {
            let accessor = |prefix: &str| {
                declared_indexer_accessor_name(prefix, explicit_interface.as_ref())
            };
            binder.record_caller_indexer(owner.enclosing, member);
            obsolete_indexers::record(binder, owner, member);
            if getter.is_some() {
                store_member_defaults(binder, owner, &accessor("get_"), 0, parameters, None);
            }
            if setter.is_some() {
                store_member_defaults(binder, owner, &accessor("set_"), 0, parameters, Some(ty));
            }
        }
        Member::Operator {
            operator,
            parameters,
            ..
        } => {
            let name = operator.method_name(parameters.len());
            store_member_defaults(binder, owner, name, 0, parameters, None);
        }
        Member::ConversionOperator {
            direction,
            parameters,
            ..
        } => {
            store_member_defaults(binder, owner, direction.method_name(), 0, parameters, None);
        }
        _ => {}
    }
}

/// Binds each default argument `parameters` declares and stores the value it gives its parameter
/// on the model entry [`TypeInfo::declared_method_mut`] finds for `name`. `trailing` is a
/// signature's synthesized last parameter, which the declaration does not list: an indexer
/// setter's `value`, of the element type.
///
/// **THE ENTRY IS FOUND BY ITS WHOLE SIGNATURE**, each parameter's type qualified here exactly as
/// signature qualification qualified the entry's -- in the type's scope, with the member's own type
/// parameters entered by the caller.
fn store_member_defaults(
    binder: &mut Binder,
    owner: &DefaultsOwner<'_>,
    name: &str,
    type_parameter_count: usize,
    parameters: &[Parameter],
    trailing: Option<&TypeRef>,
) {
    if parameters.iter().all(|parameter| parameter.default_value.is_none()) {
        return;
    }
    let outer = binder.replace_current_type(Some(owner.enclosing.clone()));
    let mut signature: Vec<TypeSymbol> = parameters
        .iter()
        .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
        .collect();
    signature.extend(trailing.map(|ty| binder.canonicalize(&bind_type(ty))));
    let values = bound_defaults(binder, owner.enclosing, parameters);
    let callers = binder.caller_declarations(owner.enclosing, parameters);
    binder.replace_current_type(outer);
    let Some(method) = binder
        .model_mut()
        .get_mut(owner.namespace, owner.type_name)
        .and_then(|info| info.declared_method_mut(name, type_parameter_count, &signature))
    else {
        return;
    };
    for (index, value) in values {
        if let Some(slot) = method.parameter_info.get_mut(index) {
            slot.default = value;
            slot.caller = callers.get(index).copied().flatten();
        }
    }
}

/// A delegate's DEFAULT ARGUMENTS for [`ConstantStep::Defaults`]. They belong to its `Invoke`,
/// which is the method a call through the delegate binds against.
fn delegate_defaults(
    binder: &mut Binder,
    namespace: &str,
    declaration: &lamella_syntax::ast::DelegateDecl,
) {
    let type_name = declared_delegate_name(declaration);
    let enclosing = named_symbol(namespace, &type_name);
    let owner = DefaultsOwner {
        namespace,
        type_name: &type_name,
        enclosing: &enclosing,
    };
    let scope = binder.enter_declared_type_parameters(
        &enclosing,
        &declaration.type_parameters,
        &declaration.constraints,
    );
    record_attribute_class_metadata(binder, &enclosing, namespace, &type_name, &declaration.attributes);
    store_member_defaults(binder, &owner, "Invoke", 0, &declaration.parameters, None);
    binder.exit_type_parameters(scope);
}

/// The value each default argument in `parameters` gives its parameter, bound through
/// [`Binder::bind_parameter_default`] in `enclosing`'s context and read by
/// [`Binder::parameter_default_value`], indexed by parameter. A failed fold returns `None`
/// for that parameter so the caller clears any provisional value from declaration collection.
fn bound_defaults(
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    parameters: &[Parameter],
) -> Vec<(usize, Option<Literal>)> {
    parameters
        .iter()
        .enumerate()
        .filter_map(|(index, parameter)| {
            let value = parameter.default_value.as_ref()?;
            let parameter_type = binder.canonicalize(&bind_type(&parameter.ty));
            let (bound, _) = binder.bind_parameter_default(enclosing, &parameter_type, value);
            Some((index, binder.parameter_default_value(&bound, &parameter_type)))
        })
        .collect()
}

/// Where a `const` field lives: the model key of its type, that type's symbol, and its own name.
struct ConstantField<'a> {
    namespace: &'a str,
    type_name: &'a str,
    enclosing: &'a TypeSymbol,
    name: &'a str,
}

/// A `const` field for [`resolve_constants`]: [`ConstantStep::Prepare`] clears it, and
/// [`ConstantStep::Fold`] gives it the value of its initializer converted to the field's type, as
/// an assignment converts it (ECMA-334 2nd ed 17.3; 4th ed 17.3), once that value is known.
/// A newly resolved value or initializer failure advances the resolution rounds.
fn constant_field(
    binder: &mut Binder,
    field: &ConstantField<'_>,
    initializer: Option<&Expr>,
    step: ConstantStep,
) -> bool {
    let Some(declared) = binder
        .model()
        .get(field.namespace, field.type_name)
        .filter(|info| info.kind != TypeKind::Enum)
        .and_then(|info| info.find_field(field.name))
    else {
        return false;
    };
    if step == ConstantStep::Prepare {
        set_constant(binder.model_mut(), field.namespace, field.type_name, field.name, None);
        binder.model_mut().unresolved_constants.insert((
            field.namespace.into(),
            field.type_name.into(),
            field.name.into(),
        ));
        return false;
    }
    let (Some(initializer), None) = (initializer, &declared.constant) else {
        return false;
    };
    let field_type = declared.ty.clone();
    let reads_before = binder.unresolved_constant_reads.len();
    let diagnostics_before = binder.diagnostics().len();
    let bound = binder.bind_initializer_value(field.enclosing, &field_type, initializer);
    binder.check_assignable(&bound, &field_type, initializer.span);
    let key = (field.namespace.into(), field.type_name.into(), field.name.into());
    let dependencies = binder.unresolved_constant_reads.split_off(reads_before);
    let failed = binder.diagnostics()[diagnostics_before..].iter().any(|diagnostic| {
        diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
    });
    let value = if failed {
        None
    } else {
        binder.constant_value(&binder.convert(bound, &field_type))
    };
    let Some(value) = value else {
        let changed = record_constant_failure(binder, &key, &dependencies, diagnostics_before);
        binder.model_mut().constant_dependencies.insert(key, dependencies);
        return changed;
    };
    binder.model_mut().unresolved_constants.remove(&key);
    binder.model_mut().failed_constants.remove(&key);
    binder.model_mut().constant_dependencies.remove(&key);
    set_constant(binder.model_mut(), field.namespace, field.type_name, field.name, Some(value))
}

/// Records the underlying type and clears provisional values before folding
/// members. An explicit initializer must convert implicitly to the underlying
/// type. The first implicit member is zero if it starts the enum. Each later
/// implicit member is its predecessor plus one, provided that value fits
/// (ECMA-334 2nd ed 21.3, 4th ed 21.3, C# 3.0 spec, 14.3, C# 4.0 spec, 14.3,
/// ECMA-334 5th ed 19.4, 6th ed 18.4, and 7th ed 19.4). A failed member has
/// no value for a dependent declaration to read.
fn constant_enum(
    binder: &mut Binder,
    namespace: &str,
    declaration: &EnumDecl,
    step: ConstantStep,
) -> bool {
    use crate::integral_constant;
    let name = &*declaration.name;
    if binder
        .model()
        .get(namespace, name)
        .is_none_or(|info| info.kind != TypeKind::Enum)
    {
        return false;
    }
    if step == ConstantStep::Defaults {
        let enclosing = named_symbol(namespace, name);
        record_attribute_class_metadata(binder, &enclosing, namespace, name, &declaration.attributes);
        let owner = DefaultsOwner { namespace, type_name: name, enclosing: &enclosing };
        for member in &declaration.members {
            record_obsolete_named(binder, &owner, &member.attributes, &member.name, ObsoleteMember::Field);
        }
        return false;
    }
    if step == ConstantStep::Prepare {
        let underlying = match &declaration.base {
            None => Some(SpecialType::Int32),
            Some(base) => match binder.canonicalize(&bind_type(base)) {
                TypeSymbol::Special(special)
                    if special != SpecialType::Char
                        && integral_constant::layout(special).is_some() =>
                {
                    Some(special)
                }
                _ => None,
            },
        };
        if let Some(info) = binder.model_mut().get_mut(namespace, name) {
            info.enum_underlying = underlying;
        }
        for member in &declaration.members {
            set_constant(binder.model_mut(), namespace, name, &member.name, None);
            binder.model_mut().unresolved_constants.insert((
                namespace.into(), name.into(), member.name.to_string(),
            ));
        }
        return false;
    }
    let underlying = binder
        .model()
        .get(namespace, name)
        .and_then(|info| info.enum_underlying)
        .unwrap_or(SpecialType::Int32);
    let enum_symbol = TypeSymbol::Named(
        qualified_type_name(namespace, name)
            .split('.')
            .map(Box::from)
            .collect(),
    );
    let mut progress = false;
    for (index, member) in declaration.members.iter().enumerate() {
        if enum_member_value(binder.model(), namespace, name, &member.name).is_some() {
            continue;
        }
        let key = (namespace.into(), name.into(), member.name.to_string());
        let reads_before = binder.unresolved_constant_reads.len();
        let diagnostics_before = binder.diagnostics().len();
        let value = match &member.value {
            Some(initializer) => {
                let (bound, failed) = binder.bind_enum_member_value(&enum_symbol, initializer);
                if failed || !binder.assignable(&bound, &TypeSymbol::Special(underlying)) {
                    None
                } else {
                    binder
                        .constant_value(&bound)
                        .zip(binder.integral_constant_type(&bound.ty))
                        .and_then(|(literal, ty)| integral_constant::value(&literal, ty))
                }
            }
            None => match index.checked_sub(1) {
                None => Some(0),
                Some(previous) => {
                    let previous = &declaration.members[previous].name;
                    let value = enum_member_value(binder.model(), namespace, name, previous);
                    if value.is_none() {
                        binder.unresolved_constant_reads.push((
                            namespace.into(), name.into(), previous.to_string(),
                        ));
                    }
                    value.map(|value| value + 1)
                }
            },
        };
        let dependencies = binder.unresolved_constant_reads.split_off(reads_before);
        let Some(literal) = value
            .filter(|&value| integral_constant::fits(value, underlying))
            .and_then(|value| integral_constant::literal(value, underlying))
        else {
            progress |= record_constant_failure(binder, &key, &dependencies, diagnostics_before);
            continue;
        };
        binder.model_mut().unresolved_constants.remove(&key);
        binder.model_mut().failed_constants.remove(&key);
        // A computed value advances the rounds only if its declaration can store it.
        // Otherwise a duplicate type declaration could prevent termination.
        progress |= set_constant(binder.model_mut(), namespace, name, &member.name, Some(literal));
    }
    progress
}

/// Reads a resolved enum member at the width and signedness of its underlying type.
pub(crate) fn enum_member_value(model: &Model, namespace: &str, name: &str, member: &str) -> Option<i128> {
    let info = model.get(namespace, name)?;
    let literal = info.find_field(member)?.constant.as_ref()?;
    crate::integral_constant::value(literal, info.enum_underlying.unwrap_or(SpecialType::Int32))
}

/// Records a constant's failure once its initializer or a dependency is known to be invalid.
/// A pending dependency alone is not a failure: it can resolve in another round or form a cycle
/// that declaration validation must still diagnose.
fn record_constant_failure(
    binder: &mut Binder,
    key: &ConstantKey,
    dependencies: &[ConstantKey],
    diagnostics_before: usize,
) -> bool {
    let failed = dependencies.is_empty()
        || dependencies.iter().any(|key| binder.model().failed_constants.contains(key))
        || binder.diagnostics()[diagnostics_before..].iter().any(|diagnostic| {
            diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
        });
    failed && binder.model_mut().failed_constants.insert(key.clone())
}

/// Sets the constant of the field `name` of the type keyed (`namespace`, `type_name`), answering
/// whether there was such a field to set.
fn set_constant(
    model: &mut Model,
    namespace: &str,
    type_name: &str,
    name: &str,
    constant: Option<Literal>,
) -> bool {
    let Some(field) = model
        .get_mut(namespace, type_name)
        .and_then(|info| info.fields.iter_mut().find(|field| &*field.name == name))
    else {
        return false;
    };
    field.constant = constant;
    true
}

/// Whether `expr` is a constant-expression FORM (14.15): built only from literals, names, member
/// accesses, and the constant operators / casts / conditionals -- never a method call, object
/// creation, element access, increment, or other form that can never be a compile-time constant. A
/// `true` result does NOT prove it folds (a name may be unresolved -- that is a separate CS0103); a
/// `false` result means the SHAPE alone rules it out, so the use site is non-constant.
///
/// ONE CALLER IS LEFT, and the shape is all it can have: an ATTRIBUTE ARGUMENT whose attribute
/// type did not resolve, where nothing was bound to ask about. Every position that HAS a bound
/// expression asks [`crate::bound::Binder::required_constant`] instead, because a name's shape
/// says nothing about what it resolves to.
pub(crate) fn is_constant_form(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Name { .. } | ExprKind::PredefinedType(_) => true,
        ExprKind::Parenthesized(inner) => is_constant_form(inner),
        ExprKind::MemberAccess { receiver, .. } => is_constant_form(receiver),
        ExprKind::Unary { operator, operand } => {
            matches!(
                operator,
                UnaryOperator::Plus
                    | UnaryOperator::Minus
                    | UnaryOperator::Not
                    | UnaryOperator::Complement
            ) && is_constant_form(operand)
        }
        ExprKind::Binary { left, right, .. } => is_constant_form(left) && is_constant_form(right),
        ExprKind::Cast { operand, .. } => is_constant_form(operand),
        ExprKind::Invocation {
            receiver,
            type_arguments,
            arguments,
        } => {
            receiver.contextual_keyword() == Some("nameof")
                && type_arguments.is_empty()
                && arguments.len() == 1
        }
        ExprKind::InterpolatedString(_) => false,
        ExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => {
            is_constant_form(condition)
                && is_constant_form(when_true)
                && is_constant_form(when_false)
        }
        _ => false,
    }
}

/// Matches `where` clauses to the type parameters they name, returning ONE entry per declared
/// parameter in declaration order -- the invariant [`TypeInfo::constraints_on`] reads through.
///
/// **A clause that names no declared parameter is DROPPED here, not reported here.** `where Q : T`
/// on a `Box<T>` is CS0699, and this function runs during model collection, where a diagnostic has
/// nowhere to go and no span budget; the check that reports it looks at the same clause list from
/// the binding pass. Dropping is the safe half of that split: an unmatched clause constrains
/// nothing, so nothing is enforced against a parameter that does not exist.
///
/// **A parameter named by TWO clauses takes the union.** The language forbids it (CS0409) and the
/// binding pass reports it; taking the union rather than the first means the reported program is
/// still checked against everything it wrote, so a diagnostic and a silent relaxation never
/// disagree.
pub fn constraints_by_parameter(
    parameters: &[impl AsRef<str>],
    clauses: &[lamella_syntax::ast::TypeParameterConstraintClause],
) -> Vec<TypeParameterConstraints> {
    let mut result = alloc::vec![TypeParameterConstraints::default(); parameters.len()];
    for clause in clauses {
        let Some(index) = parameters.iter().position(|name| name.as_ref() == &*clause.parameter) else {
            continue;
        };
        let slot = &mut result[index];
        for constraint in &clause.constraints {
            match constraint {
                SyntaxConstraint::ReferenceType { .. } => slot.reference_type = true,
                SyntaxConstraint::ValueType(_) => slot.value_type = true,
                SyntaxConstraint::DefaultConstructor(_) => slot.default_constructor = true,
                SyntaxConstraint::Type(reference) if is_notnull_constraint(reference) => {}
                // `unmanaged` (C# 7.3) is the value type constraint and more, and adds no type. A
                // type declared with that name turns it back into a type where the name is in
                // scope, which only the binder's scope can see (`Binder::unmanaged_names_a_type`).
                SyntaxConstraint::Type(reference) if is_unmanaged_constraint(reference) => {
                    slot.unmanaged = true;
                    slot.value_type = true;
                }
                SyntaxConstraint::Type(reference) => slot.types.push(bind_type(
                    match &reference.kind {
                        lamella_syntax::ast::TypeRefKind::Nullable(underlying) => underlying,
                        _ => reference,
                    },
                )),
            }
        }
    }
    result
}

/// Whether a written type constraint is the `notnull` constraint (C# 8.0): the bare name, not
/// verbatim. It is a contextual keyword there, so a program that declares a TYPE called
/// `notnull` and constrains to it is read as the keyword -- the one reading this compiler does
/// not share with csc, which binds the name first.
#[must_use]
pub fn is_notnull_constraint(reference: &lamella_syntax::ast::TypeRef) -> bool {
    is_contextual_constraint(reference, "notnull")
}

/// Whether a written type constraint is spelled as the `unmanaged` constraint (C# 7.3): the bare
/// name, not verbatim. It is that constraint unless a type named `unmanaged` is found where the
/// clause is written, which makes it a class type constraint (ECMA-334 7th ed, 15.2.5); the
/// binder's scope decides that ([`crate::Binder::unmanaged_names_a_type`]). It reaches the model as
/// [`TypeParameterConstraints::unmanaged`].
#[must_use]
pub fn is_unmanaged_constraint(reference: &lamella_syntax::ast::TypeRef) -> bool {
    is_contextual_constraint(reference, "unmanaged")
}

fn is_contextual_constraint(reference: &lamella_syntax::ast::TypeRef, keyword: &str) -> bool {
    !reference.verbatim_name
        && matches!(&reference.kind, lamella_syntax::ast::TypeRefKind::Name(parts)
            if parts.len() == 1 && &*parts[0] == keyword)
}

/// Builds the [`TypeInfo`] for one type declaration, collecting its fields and
/// methods.
/// Whether a declaration's modifiers state an accessibility at all (10.2.3), as opposed to
/// leaving it to the default. [`accessibility_of`] answers what the accessibility IS and cannot
/// answer this: an omitted modifier and a written `private` give the same result.
fn writes_accessibility(modifiers: &[Modifier]) -> bool {
    modifiers.iter().any(|modifier| {
        matches!(
            modifier,
            Modifier::Public | Modifier::Protected | Modifier::Internal | Modifier::Private
        )
    })
}

fn source_method_parameter_infos(parameters: &[Parameter]) -> Vec<crate::symbols::ParameterInfo> {
    let mut info = crate::bind::parameter_infos(parameters);
    if let Some(first) = info.first_mut() {
        first.is_receiver = parameters[0].receiver.is_some();
    }
    info
}

/// An automatic getter and an accessor covered by a readonly modifier
/// take a read-only receiver (C# 8.0 proposal, Readonly Instance Members,
/// Design). An init accessor can write the struct even on a readonly
/// property (C# 9.0 proposal, Init Only Setters, Readonly structs).
#[must_use]
pub fn is_readonly_accessor(
    modifiers: &[Modifier],
    accessor: &lamella_syntax::ast::Accessor,
    automatic_getter: bool,
) -> bool {
    !accessor.is_init && (automatic_getter
        || modifiers.contains(&Modifier::Readonly)
        || accessor.modifiers.contains(&Modifier::Readonly))
}

fn record_body_receiver(info: &mut TypeInfo, member: &Member, unit: usize) {
    use crate::symbols::BodyPermissions;
    use lamella_syntax::ast::TypeRefKind;

    if info.kind != TypeKind::Struct {
        return;
    }
    let (modifiers, first, second, ty) = match member {
        Member::Method { modifiers, body: Some(body), .. } => {
            if modifiers.contains(&Modifier::Readonly) {
                info.readonly.bodies.insert((unit, body.span.start), BodyPermissions {
                    receiver: Some(true), result: false,
                });
            }
            return;
        }
        Member::Property { modifiers, getter, setter, ty, .. }
        | Member::Indexer { modifiers, getter, setter, ty, .. } => (modifiers, getter, setter, Some(ty)),
        Member::Event { modifiers, adder, remover, .. } => (modifiers, adder, remover, None),
        _ => return,
    };
    for (accessor, result_type) in [(first, ty), (second, None)] {
        let Some(accessor) = accessor else { continue };
        let Some(body) = &accessor.body else { continue };
        let receiver = if accessor.is_init {
            Some(false)
        } else {
            is_readonly_accessor(modifiers, accessor, false).then_some(true)
        };
        let result = result_type.is_some_and(|ty| {
            matches!(ty.kind, TypeRefKind::ByRef { is_readonly: true, .. })
        });
        if receiver.is_some() || result {
            info.readonly.bodies.insert((unit, body.span.start), BodyPermissions { receiver, result });
        }
    }
}

fn record_source_readonly(info: &mut TypeInfo, member: &Member, unit: usize) {
    use crate::symbols::ReadOnlyMember;
    use lamella_syntax::ast::TypeRefKind;

    record_body_receiver(info, member, unit);
    if crate::program::partial_methods::is_implementation(member) { return; }
    let readonly = |ty: &TypeRef| matches!(ty.kind, TypeRefKind::ByRef { is_readonly: true, .. });
    match member {
        Member::Method { modifiers, return_type, .. } => {
            info.record_readonly_method(ReadOnlyMember {
                receiver: modifiers.contains(&Modifier::Readonly),
                result: readonly(return_type),
            });
        }
        Member::Property { modifiers, getter, setter, ty, .. } => {
            let auto = is_auto_property(
                modifiers, getter.as_ref(), setter.as_ref(), info.kind == TypeKind::Interface,
            );
            let get = ReadOnlyMember {
                receiver: getter.as_ref().is_some_and(|g| is_readonly_accessor(modifiers, g, auto)),
                result: readonly(ty),
            };
            let set = setter.as_ref().is_some_and(|s| is_readonly_accessor(modifiers, s, false));
            info.record_readonly_property(info.properties.len(), get, set);
        }
        Member::Event { modifiers, name, explicit_interface: None, .. }
            if modifiers.contains(&Modifier::Readonly) =>
        {
            info.readonly.events.insert(name.clone());
        }
        Member::Indexer { modifiers, getter, setter, ty, .. } => {
            if let Some(getter) = getter {
                info.record_readonly_method(ReadOnlyMember {
                    receiver: is_readonly_accessor(modifiers, getter, false),
                    result: readonly(ty),
                });
            }
            if let Some(setter) = setter {
                let index = info.methods.len() + usize::from(getter.is_some());
                info.record_readonly_method_at(index, ReadOnlyMember {
                    receiver: is_readonly_accessor(modifiers, setter, false),
                    result: false,
                });
            }
        }
        _ => {}
    }
}

fn type_info(namespace: &str, declaration: &TypeDecl, version: LanguageVersion, unit: usize) -> TypeInfo {
    let mut info = TypeInfo::new(
        namespace,
        &declared_type_name(declaration),
        map_kind(declaration.kind),
    );
    info.type_parameters = TypeParameterOwner::source_type(
        &qualified_type_name(namespace, &info.name), &declaration.type_parameters,
    );
    info.type_parameter_constraints =
        constraints_by_parameter(&info.type_parameters, &declaration.constraints);
    info.accessibility = accessibility_of(&declaration.modifiers);
    info.readonly.is_struct = info.kind == TypeKind::Struct && declaration.modifiers.contains(&Modifier::Readonly);
    info.is_partial = declaration
        .modifiers
        .iter()
        .any(|modifier| matches!(modifier, Modifier::Partial));
    info.is_sealed = declaration.modifiers.iter().any(|m| matches!(m, Modifier::Sealed))
        || matches!(declaration.kind, SyntaxTypeKind::Struct);
    info.is_by_ref_like = matches!(declaration.kind, SyntaxTypeKind::Struct)
        && declaration
            .modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Ref));
    info.is_abstract = declaration
        .modifiers
        .iter()
        .any(|m| matches!(m, Modifier::Abstract))
        || matches!(declaration.kind, SyntaxTypeKind::Interface);
    info.bases = declaration.bases.iter().map(bind_type).collect();
    if matches!(declaration.kind, SyntaxTypeKind::Struct) {
        info.bases.push(named_symbol("System", "ValueType"));
    }
    if matches!(declaration.kind, SyntaxTypeKind::Class)
        && !(namespace == "System" && &*declaration.name == "Object")
    {
        info.bases.push(named_symbol("System", "Object"));
    }
    let is_interface = matches!(declaration.kind, SyntaxTypeKind::Interface);
    let access = |modifiers: &[Modifier]| {
        if is_interface {
            Accessibility::Public
        } else {
            accessibility_of(modifiers)
        }
    };
    // Provisional constants retain their declared types for later initializers.
    let mut prior_consts = Binder::new();
    prior_consts.set_language_version(version);
    prior_consts.enter_scope();
    for member in &declaration.members {
        record_source_readonly(&mut info, member, unit);
        match member {
            Member::Field {
                modifiers,
                ty,
                declarators,
                ..
            } => {
                let field_ty = bind_type(ty);
                let is_const = modifiers.iter().any(|m| matches!(m, Modifier::Const));
                let is_static = is_static(modifiers) || is_const;
                let accessibility = access(modifiers);
                for declarator in declarators {
                    let constant = if is_const {
                        declarator
                            .initializer
                            .as_ref()
                            .and_then(|init| const_field_literal(&mut prior_consts, init, &field_ty))
                    } else {
                        None
                    };
                    if let Some(literal) = &constant {
                        prior_consts.declare_const_local(&declarator.name, Some(literal.clone()), field_ty.clone());
                    }
                    info.fields.push(FieldSymbol {
                        name: declarator.name.clone(),
                        ty: collect_buffer_field(namespace, declaration, member, &declarator.name, &field_ty),
                        is_static,
                        is_readonly: modifiers.iter().any(|m| matches!(m, Modifier::Readonly)),
                        is_volatile: modifiers.iter().any(|m| matches!(m, Modifier::Volatile)),
                        accessibility,
                        constant,
                        is_required: modifiers.iter().any(|m| matches!(m, Modifier::Required)),
                    });
                }
            }
            Member::EventField {
                modifiers,
                ty,
                declarators,
                ..
            } => {
                let field_ty = bind_type(ty);
                let is_static = is_static(modifiers);
                let accessibility = access(modifiers);
                // Interface lookup uses the field entry to track hiding. In a class
                // or struct, only a generated accessor needs a delegate field.
                let needs_field =
                    info.kind == TypeKind::Interface || event_has_generated_accessors(modifiers);
                for declarator in declarators {
                    if needs_field {
                        info.fields.push(FieldSymbol {
                            name: declarator.name.clone(),
                            ty: field_ty.clone(),
                            is_static,
                            is_readonly: false,
                            is_volatile: false,
                            accessibility,
                            constant: None,
                            is_required: false,
                        });
                    }
                    info.events.push(EventSymbol {
                        name: declarator.name.clone(),
                        explicit_interface: None,
                        ty: field_ty.clone(),
                        is_static,
                        accessibility,
                        is_abstract: is_abstract_member(modifiers, info.kind),
                        is_virtual: is_virtual(modifiers),
                        is_override: is_override(modifiers),
                        is_sealed: is_sealed_member(modifiers),
                    });
                }
            }
            Member::Event {
                modifiers,
                ty,
                name,
                explicit_interface,
                ..
            } => info.events.push(EventSymbol {
                name: declared_member_name(name, explicit_interface.as_ref()),
                explicit_interface: explicit_interface.as_ref().map(bind_type),
                ty: bind_type(ty),
                is_static: is_static(modifiers),
                accessibility: match explicit_interface {
                    Some(_) => Accessibility::Private,
                    None => access(modifiers),
                },
                is_abstract: is_abstract_member(modifiers, info.kind),
                is_virtual: is_virtual(modifiers),
                is_override: is_override(modifiers),
                is_sealed: is_sealed_member(modifiers),
            }),
            _ if crate::program::partial_methods::is_implementation(member) => {}
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                constraints,
                parameters,
                is_vararg,
                explicit_interface,
                attributes,
                ..
            } => info.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: false,
                return_required_modifiers: Vec::new(),
                name: declared_member_name(name, explicit_interface.as_ref()),
                explicit_interface: explicit_interface.as_ref().map(bind_type),
                return_type: bind_type(return_type),
                parameters: parameters.iter().map(parameter_symbol).collect(),
                parameter_info: source_method_parameter_infos(parameters),
                is_static: is_static(modifiers),
                is_params: has_params_array(parameters),
                is_vararg: *is_vararg,
                is_virtual: is_virtual(modifiers),
                is_abstract: is_abstract_member(modifiers, info.kind),
                is_override: is_override(modifiers),
                is_sealed: is_sealed_member(modifiers),
                accessibility: match explicit_interface {
                    Some(_) => Accessibility::Private,
                    None => access(modifiers),
                },
                conditional: conditional_symbols_from_attributes(attributes),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: TypeParameterOwner::source_method(unit, type_parameters),
                type_parameter_constraints: constraints_by_parameter(
                    &type_parameters
                        .iter()
                        .map(|parameter| parameter.name.clone())
                        .collect::<Vec<_>>(),
                    constraints,
                ),
            }),
            Member::Operator {
                return_type,
                operator,
                parameters,
                ..
            } => info.methods.push(MethodSymbol {
                is_accessor: false,
                is_operator: true,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: operator.method_name(parameters.len()).into(),
                return_type: bind_type(return_type),
                parameters: parameters.iter().map(parameter_symbol).collect(),
                parameter_info: crate::bind::parameter_infos(parameters),
                is_static: true,
                is_params: false,
                is_vararg: false,
                is_virtual: false,
                is_abstract: false,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::Public,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: Vec::new(),
                type_parameter_constraints: Vec::new(),
            }),
            Member::ConversionOperator {
                direction,
                target,
                parameters,
                ..
            } => info.push_conversion(MethodSymbol {
                is_accessor: false,
                is_operator: true,
                return_required_modifiers: Vec::new(),
                explicit_interface: None,
                name: direction.method_name().into(),
                return_type: bind_type(target),
                parameters: parameters.iter().map(parameter_symbol).collect(),
                parameter_info: crate::bind::parameter_infos(parameters),
                is_static: true,
                is_params: false,
                is_vararg: false,
                is_virtual: false,
                is_abstract: false,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::Public,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: Vec::new(),
                type_parameter_constraints: Vec::new(),
            }),
            Member::Property {
                modifiers,
                ty,
                name,
                getter,
                setter,
                explicit_interface,
                ..
            } => {
                if is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), is_interface) {
                    info.fields.push(FieldSymbol {
                        name: auto_property_backing_field_name(explicit_interface.as_ref(), name)
                            .into(),
                        ty: bind_type(ty),
                        is_static: is_static(modifiers),
                        is_readonly: setter.is_none(),
                        is_volatile: false,
                        accessibility: Accessibility::Private,
                        constant: None,
                        is_required: false,
                    });
                }
                info.properties.push(PropertySymbol {
                name: name.clone(),
                ty: bind_type(ty),
                is_static: is_static(modifiers),
                accessibility: access(modifiers),
                explicit_interface: explicit_interface.as_ref().map(bind_type),
                is_virtual: is_virtual(modifiers),
                is_abstract: is_abstract_member(modifiers, info.kind),
                is_override: is_override(modifiers),
                is_sealed: is_sealed_member(modifiers),
                has_getter: getter.is_some(),
                has_setter: setter.is_some(),
                is_init: setter.as_ref().is_some_and(|accessor| accessor.is_init),
                getter_accessibility: getter
                    .as_ref()
                    .map(|accessor| accessor_access(accessor, access(modifiers))),
                setter_accessibility: setter
                    .as_ref()
                    .map(|accessor| accessor_access(accessor, access(modifiers))),
                    is_required: modifiers.iter().any(|m| matches!(m, Modifier::Required)),
                });
            }
            Member::Indexer {
                modifiers,
                ty,
                parameters,
                getter,
                setter,
                explicit_interface,
                ..
            } => {
                let element = bind_type(ty);
                let indices: Vec<TypeSymbol> = parameters.iter().map(parameter_symbol).collect();
                let interface_symbol = explicit_interface.as_ref().map(bind_type);
                let accessor = |prefix: &str| {
                    declared_indexer_accessor_name(prefix, explicit_interface.as_ref())
                };
                let accessibility = match explicit_interface {
                    Some(_) => Accessibility::Private,
                    None => access(modifiers),
                };
                // A private accessor on a virtual indexer has no virtual slot
                // (ECMA-334 4th ed 17.6.3, Virtual, sealed, override, and abstract
                // accessors, and 17.8, Indexers).
                let indexer_is_virtual = is_virtual(modifiers);
                let indexer_is_abstract = is_abstract_member(modifiers, info.kind);
                let indexer_is_override = is_override(modifiers);
                let indexer_is_sealed = is_sealed_member(modifiers);
                if let Some(getter) = getter {
                    let getter_access = accessor_access(getter, accessibility);
                    info.methods.push(MethodSymbol {
                        is_accessor: true,
                        is_operator: false,
                        return_required_modifiers: Vec::new(),
                        explicit_interface: interface_symbol.clone(),
                        name: accessor("get_"),
                        return_type: element.clone(),
                        parameters: indices.clone(),
                        parameter_info: crate::bind::parameter_infos(parameters),
                        is_static: false,
                        is_params: has_params_array(parameters),
                        is_vararg: false,
                        is_virtual: indexer_is_virtual && getter_access != Accessibility::Private,
                        is_abstract: indexer_is_abstract,
                        is_override: indexer_is_override,
                        is_sealed: indexer_is_sealed,
                        accessibility: getter_access,
                        conditional: Vec::new(),
                        sets_required_members: false,
                        uninstantiated_parameters: None,
                        type_parameters: Vec::new(),
                        type_parameter_constraints: Vec::new(),
                    });
                }
                if let Some(setter) = setter {
                    let setter_access = accessor_access(setter, accessibility);
                    let mut info_with_value = crate::bind::parameter_infos(parameters);
                    info_with_value.push(crate::symbols::ParameterInfo::required(
                        "value".into(),
                        crate::symbols::ParameterMode::Value,
                    ));
                    let indexer_has_params = has_params_array(parameters);
                    let mut parameters = indices;
                    parameters.push(element);
                    info.methods.push(MethodSymbol {
                        is_accessor: true,
                        is_operator: false,
                        return_required_modifiers: Vec::new(),
                        explicit_interface: interface_symbol,
                        name: accessor("set_"),
                        return_type: TypeSymbol::Special(SpecialType::Void),
                        parameters,
                        parameter_info: info_with_value,
                        is_static: false,
                        is_params: indexer_has_params,
                        is_vararg: false,
                        is_virtual: indexer_is_virtual && setter_access != Accessibility::Private,
                        is_abstract: indexer_is_abstract,
                        is_override: indexer_is_override,
                        is_sealed: indexer_is_sealed,
                        accessibility: setter_access,
                        conditional: Vec::new(),
                        sets_required_members: false,
                        uninstantiated_parameters: None,
                        type_parameters: Vec::new(),
                        type_parameter_constraints: Vec::new(),
                    });
                }
            }
            Member::Constructor {
                modifiers,
                parameters,
                is_vararg,
                attributes,
                ..
            } if !is_static(modifiers) => {
                let mut ctor = constructor(parameters, access(modifiers));
                ctor.is_vararg = *is_vararg;
                ctor.sets_required_members = sets_required_members_from_attributes(attributes);
                info.constructors.push(ctor)
            }
            _ => {}
        }
    }
    let has_parameterless = info.constructors.iter().any(|c| c.parameters.is_empty());
    info.synthesized_constructor = true;
    match info.kind {
        TypeKind::Struct if !has_parameterless => {
            info.constructors.push(constructor(&[], Accessibility::Public))
        }
        TypeKind::Class
            if info.constructors.is_empty()
                && !declaration.modifiers.contains(&Modifier::Static) =>
        {
            info.constructors.push(constructor(&[], Accessibility::Public))
        }
        _ => info.synthesized_constructor = false,
    }
    info.record = crate::records::RecordInfo::from_part(declaration, &mut info.methods);
    info
}

/// A constructor symbol from its parameters and declared accessibility. The return type is
/// unused (a `new` expression takes the created type), so it is left as `void`.
fn constructor(
    parameters: &[lamella_syntax::ast::Parameter],
    accessibility: Accessibility,
) -> MethodSymbol {
    MethodSymbol {
        is_accessor: false,
        is_operator: false,
        return_required_modifiers: Vec::new(),
        explicit_interface: None,
        name: ".ctor".into(),
        return_type: TypeSymbol::Special(SpecialType::Void),
        parameters: parameters.iter().map(parameter_symbol).collect(),
        parameter_info: crate::bind::parameter_infos(parameters),
        is_static: false,
        is_params: has_params_array(parameters),
        is_vararg: false,
        is_virtual: false,
        is_abstract: false,
        is_override: false,
        is_sealed: false,
        accessibility,
        conditional: Vec::new(),
        sets_required_members: false,
        uninstantiated_parameters: None,
        type_parameters: Vec::new(),
        type_parameter_constraints: Vec::new(),
    }
}

/// The `[Conditional("X")]` symbols declared on a source member (24.4.2): the attribute name is
/// matched as written (`Conditional` or the `Attribute`-suffixed form) and the symbol is its
/// first positional string-literal argument. A call to a source method marked this way is
/// omitted unless `X` is defined at the call site, like a BCL `Debug`/`Trace` method.
fn conditional_symbols_from_attributes(sections: &[AttributeSection]) -> Vec<Box<str>> {
    let mut symbols = Vec::new();
    for section in sections {
        if section.target.is_some() {
            continue;
        }
        for attribute in &section.attributes {
            let last = attribute.name.parts.last().map(|part| &**part);
            if last != Some("Conditional") && last != Some("ConditionalAttribute") {
                continue;
            }
            if let Some(expr) = attribute.arguments.first().and_then(AttributeArgument::constructor_argument) {
                if let ExprKind::Literal(Literal::String(units)) = &expr.kind {
                    if let Ok(symbol) = String::from_utf16(units) {
                        symbols.push(symbol.into_boxed_str());
                    }
                }
            }
        }
    }
    symbols
}

/// Whether a source constructor carries `[System.Diagnostics.CodeAnalysis.SetsRequiredMembers]`.
///
/// Matched on the last name part with and without the `Attribute` suffix, exactly as
/// [`conditional_symbols_from_attributes`] matches its own, and skipping a TARGETED section: a
/// `[return: ...]` or `[assembly: ...]` attribute is not on the constructor even though it is
/// written next to it.
fn sets_required_members_from_attributes(sections: &[AttributeSection]) -> bool {
    sections.iter().any(|section| {
        section.target.is_none()
            && section.attributes.iter().any(|attribute| {
                let last = attribute.name.parts.last().map(|part| &**part);
                last == Some("SetsRequiredMembers") || last == Some("SetsRequiredMembersAttribute")
            })
    })
}

/// Whether a parameter list ends in a `params` array.
fn has_params_array(parameters: &[lamella_syntax::ast::Parameter]) -> bool {
    parameters.last().is_some_and(|parameter| {
        parameter.modifier == Some(lamella_syntax::ast::ParameterModifier::Params)
    })
}

/// A named-type symbol from a namespace and simple name, e.g. `"A.B"` + `Color`
/// gives `A.B.Color`; a `System` built-in folds to its special form.
fn named_symbol(namespace: &str, name: &str) -> TypeSymbol {
    let mut parts: alloc::vec::Vec<alloc::boxed::Box<str>> = alloc::vec::Vec::new();
    if !namespace.is_empty() {
        for part in namespace.split('.') {
            parts.push(part.into());
        }
    }
    parts.push(name.into());
    TypeSymbol::Named(parts.into_boxed_slice()).fold_builtin()
}

fn map_kind(kind: SyntaxTypeKind) -> TypeKind {
    match kind {
        SyntaxTypeKind::Class => TypeKind::Class,
        SyntaxTypeKind::Struct => TypeKind::Struct,
        SyntaxTypeKind::Interface => TypeKind::Interface,
    }
}

/// For a class or struct event declared without an accessor list, the
/// compiler supplies the bodies unless the event is abstract or external
/// (ECMA-334 2nd ed 17.7, Events).
#[must_use]
pub fn event_has_generated_accessors(modifiers: &[Modifier]) -> bool {
    !modifiers.contains(&Modifier::Abstract) && !modifiers.contains(&Modifier::Extern)
}

fn is_static(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Static)
}

fn is_virtual(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Virtual)
}

fn is_override(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Override)
}

/// Whether a member is declared `sealed`. On a member this only ever accompanies `override`
/// (17.5.5): it CLOSES the slot, so no further derived class may override it.
fn is_sealed_member(modifiers: &[Modifier]) -> bool {
    modifiers.contains(&Modifier::Sealed)
}

/// Whether a member declared with `modifiers` in a type of `kind` is abstract: an `abstract`
/// modifier, or -- implicitly -- any instance member of an interface (17.2.2 / 20.2). A static
/// member of an interface is abstract only when it says so, as a static abstract member does.
fn is_abstract_member(modifiers: &[Modifier], kind: TypeKind) -> bool {
    modifiers.contains(&Modifier::Abstract)
        || (kind == TypeKind::Interface && !modifiers.contains(&Modifier::Static))
}

/// Returns the accessor's declared accessibility. When the accessor omits a modifier, it
/// takes the property's accessibility (ECMA-334 4th ed 17.6.2, Accessors). The caller
/// supplies the effective accessibility for interface members.
pub(crate) fn accessor_access(
    accessor: &lamella_syntax::ast::Accessor,
    property: Accessibility,
) -> Accessibility {
    if accessor.modifiers.is_empty() {
        property
    } else {
        accessibility_of(&accessor.modifiers)
    }
}

/// The accessibility a member's modifiers declare; a class member with none is
/// `private` (10.5.1).
pub(crate) fn accessibility_of(modifiers: &[Modifier]) -> Accessibility {
    if let Some(access) = crate::accessibility::paired_access(modifiers) { return access; }
    let protected = modifiers.contains(&Modifier::Protected);
    let internal = modifiers.contains(&Modifier::Internal);
    if modifiers.contains(&Modifier::Public) {
        Accessibility::Public
    } else if protected && internal {
        Accessibility::ProtectedInternal
    } else if protected {
        Accessibility::Protected
    } else if internal {
        Accessibility::Internal
    } else {
        Accessibility::Private
    }
}

/// Appends a (possibly dotted) namespace declaration name to the enclosing
/// namespace, e.g. `"A"` and `B.C` give `"A.B.C"`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use lamella_syntax::parser::parse_compilation_unit;

    /// Parses at C# 2, which is the only dialect whose parser produces a type-parameter list --
    /// below it the parser reports CS8022 and hands back a declaration with none, so a test that
    /// parsed at the default would measure a NON-generic declaration and pass for the wrong reason.
    fn parse_at_v2(source: &str) -> lamella_syntax::ast::CompilationUnit {
        let options = lamella_syntax::lexer::LexOptions {
            version: lamella_syntax::version::LanguageVersion::CSharp2,
            ..lamella_syntax::lexer::LexOptions::default()
        };
        lamella_syntax::parser::parse_compilation_unit_with(source, options).unit
    }

    /// ECMA-335 II.10.7.2: a generic type's metadata name carries its arity, so a definition
    /// collected from SOURCE must be keyed the same way one read from a reference assembly is.
    ///
    /// **THE SECOND HALF IS THE POINT, AND THE FIRST HALF ALONE WOULD PASS WITHOUT IT.** Keying
    /// by the bare name does not merely spell the key differently -- it COLLAPSES three unrelated
    /// types that C# lets one namespace declare together. `insert` replaces on a repeated key, so
    /// under the bare spelling `Box`, `Box<T>` and `Box<T,U>` are one row and the last one collected
    /// wins; the wrong arity then resolves to whichever survived. Asserting all three coexist is
    /// what measures the collapse rather than the spelling.
    #[test]
    fn a_generic_definition_is_collected_under_its_arity_mangled_name() {
        let unit = parse_at_v2(
            "namespace N { public class Box { } \
                 public class Box<T> { } \
                 public class Box<T, U> { } }",
        );
        let mut model = Model::new();
        collect_into(&mut model, &unit);

        assert!(model.get("N", "Box").is_some(), "the non-generic Box");
        assert!(model.get("N", "Box`1").is_some(), "Box<T>");
        assert!(model.get("N", "Box`2").is_some(), "Box<T,U>");

        let boxes = model
            .type_keys()
            .filter(|(namespace, name)| *namespace == "N" && name.starts_with("Box"))
            .count();
        assert_eq!(boxes, 3, "three arities of one name are three types");
    }

    /// A generic type ENCLOSING a nested one is keyed by its mangled name, so the nested type's
    /// own key must be built from the mangled enclosing name too. Measured separately because
    /// nesting builds the key through a different path (`qualified_type_name` over the enclosing
    /// declaration) -- one that can keep the bare spelling while `type_info` mangles, and would then
    /// leave the nested type reachable under a name its enclosing type does not have.
    #[test]
    fn a_type_nested_in_a_generic_one_is_keyed_under_the_mangled_enclosing_name() {
        let unit = parse_at_v2("namespace N { public class Outer<T> { public class Inner { } } }");
        let mut model = Model::new();
        collect_into(&mut model, &unit);

        assert!(model.get("N", "Outer`1").is_some(), "the enclosing Outer<T>");
        assert!(
            model.get("N.Outer`1", "Inner").is_some(),
            "Inner, under the mangled enclosing name; got {:?}",
            model.type_keys().collect::<Vec<_>>()
        );
        assert!(
            model.get("N.Outer", "Inner").is_none(),
            "Inner must not also be reachable under the bare enclosing name"
        );
    }

    /// **THE SEAM, AND IT NEEDS ITS OWN INSTRUMENT.** `resolve.rs` proves CS0305 against a table
    /// built BY HAND, and `collect_into` proves the mangled key against the model -- and both pass
    /// for a build where the two never meet. What joins them is `Model::type_table`, which has to
    /// carry the mangled name AND the declared parameter names through; a version that dropped the
    /// names would leave every hand-built test green and print `Box<>` to every real programmer.
    ///
    #[test]
    fn a_source_declared_generic_reaches_cs0305_through_the_real_type_table() {
        use crate::diagnostic::Diagnostic;
        use crate::resolve::resolve_type;
        use crate::special::SpecialType;
        use crate::types::TypeSymbol;
        use lamella_syntax::span::Span;

        let unit = parse_at_v2("namespace N { public class Box<T> { } }");
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        let table = model.type_table();

        let wrong_arity = TypeSymbol::Instantiation {
            definition: ["N".into(), "Box".into()].into(),
            arguments: [
                TypeSymbol::special(SpecialType::Int32),
                TypeSymbol::special(SpecialType::Int32),
            ]
            .into(),
        };
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let resolved = resolve_type(&table, &wrong_arity, &mut diagnostics, Span::empty_at(0));

        assert!(resolved.is_error());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code(), 305);
        assert_eq!(
            diagnostics[0].kind.to_string(),
            "Using the generic type 'Box<T>' requires 1 type arguments"
        );
    }

    /// `Box<int>` has the members `Box<T>` declares, with `T` replaced -- driven from SOURCE
    /// through the real model, because that is the join `get_by_symbol` now has to make.
    ///
    /// **EVERY CLAIM IS MADE TWICE, AT `int` AND AT `string`, AND THE SECOND IS WHAT MAKES THE
    /// FIRST MEAN ANYTHING.** A substitution that always answered `int`, one that answered the
    /// FIRST argument whatever the position, and one that left `T` alone all pass an `int`-only
    /// test in some position; only asking two instantiations for the same member separates them.
    #[test]
    fn an_instantiation_has_the_definitions_members_with_t_substituted() {
        use crate::special::SpecialType;
        use crate::types::TypeSymbol;

        let unit = parse_at_v2(
            "namespace N { \
                 public class Base<T> { } \
                 public class Widget { } \
                 public class Box<T> : Base<T> { \
                     public T Item; \
                     public Widget Tool; \
                     public T[] Many; \
                     public Box<T> Inner; \
                     public T Get() { return Item; } \
                     public void Put(T value, Widget w) { } } }",
        );
        let mut model = Model::new();
        collect_into(&mut model, &unit);

        let boxed = |argument: TypeSymbol| TypeSymbol::Instantiation {
            definition: ["N".into(), "Box".into()].into(),
            arguments: [argument].into(),
        };
        let int = TypeSymbol::special(SpecialType::Int32);
        let string = TypeSymbol::special(SpecialType::String);
        let widget = TypeSymbol::Named(["Widget".into()].into());

        for argument in [int.clone(), string.clone()] {
            let info = model
                .get_by_symbol(&boxed(argument.clone()))
                .unwrap_or_else(|| panic!("no type info for Box<{argument:?}>"));

            assert_eq!(info.find_field("Item").unwrap().ty, argument, "a T field");
            assert_eq!(
                info.find_field("Many").unwrap().ty,
                argument.clone().into_array(1),
                "T[] substitutes its ELEMENT and stays an array"
            );
            assert_eq!(
                info.find_field("Inner").unwrap().ty,
                TypeSymbol::Instantiation {
                    definition: ["Box".into()].into(),
                    arguments: [argument.clone()].into(),
                },
                "Box<T> nested inside the definition closes to Box<argument>"
            );
            let get = info.methods.iter().find(|m| &*m.name == "Get").unwrap();
            assert_eq!(get.return_type, argument, "a T return");
            let put = info.methods.iter().find(|m| &*m.name == "Put").unwrap();
            assert_eq!(put.parameters[0], argument, "a T parameter");

            assert_eq!(info.find_field("Tool").unwrap().ty, widget, "a plain field");
            assert_eq!(put.parameters[1], widget, "a plain parameter");
            assert!(info.type_parameters.is_empty(), "closed: no parameters left");
            assert_eq!(
                info.bases.first(),
                Some(&TypeSymbol::Instantiation {
                    definition: ["Base".into()].into(),
                    arguments: [argument.clone()].into(),
                }),
                "Box<T> : Base<T> closes its base too"
            );
        }

        assert!(
            model
                .get_by_symbol(&TypeSymbol::Instantiation {
                    definition: ["N".into(), "Box".into()].into(),
                    arguments: [int, string].into(),
                })
                .is_none(),
            "a wrong arity must not produce a partially substituted type"
        );
    }

    #[test]
    fn constant_imports_keep_the_namespace_where_the_using_is_declared() {
        for (directive, reference, expected) in [
            ("using B;", "K", 2),
            ("using KA = B.K;", "KA", 2),
            ("using KA = global::B.K;", "KA", 1),
        ] {
            let source = alloc::format!(
                "namespace B {{ public class K {{ public const int V = 1; }} }} \
                 namespace A {{ {directive} \
                   namespace B {{ public class K {{ public const int V = 2; }} }} \
                   namespace Deep {{ \
                     namespace B {{ public class K {{ public const int V = 3; }} }} \
                     public enum E {{ Value = {reference}.V }} \
                     public class P {{ public const int C = {reference}.V; \
                       public static void F(int value = {reference}.V) {{ }} }} }} }} \
                 namespace S {{ using B; public class P {{ public const int C = K.V; }} }}"
            );
            let model = resolved(&source);
            let constant = |namespace: &str, ty: &str, field: &str| {
                model.get(namespace, ty).unwrap().fields.iter()
                    .find(|item| &*item.name == field).unwrap().constant.as_ref()
                    .and_then(literal_int_value)
            };
            assert_eq!(constant("A.Deep", "P", "C"), Some(expected), "{directive}");
            assert_eq!(constant("A.Deep", "E", "Value"), Some(expected), "{directive}");
            let method = model.get("A.Deep", "P").unwrap().methods.iter()
                .find(|method| &*method.name == "F").unwrap();
            assert_eq!(method.parameter_info[0].default.as_ref().and_then(literal_int_value),
                Some(expected), "{directive}");
            assert_eq!(constant("S", "P", "C"), Some(1), "{directive}: sibling scope");
        }
    }

    /// DIAGNOSTIC probe for the const-of-const mis-fold: does the second
    /// pass actually fold these four shapes into the model, or is the loss downstream of it?
    #[test]
    fn resolve_constants_folds_a_const_that_names_another_const() {
        let unit = parse_compilation_unit(
            "namespace G { public sealed class Facts { \
                 public const uint IDENTITY_REG = 0xD0; \
                 public const uint DIG_P9_WIDTH = 16; \
                 public const uint OSRS_T_LSB = 5; } } \
             namespace P { using G; public sealed class C { \
                 private const byte CROSS = (byte)Facts.IDENTITY_REG; \
                 private const int ARITH = (int)(Facts.DIG_P9_WIDTH + Facts.OSRS_T_LSB + 3); \
                 private const int LOCAL_SRC = 208; \
                 private const int LOCAL = LOCAL_SRC; } }",
        )
        .unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));

        let constant = |ty: &str, field: &str| {
            model
                .get("P", ty)
                .and_then(|info| {
                    info.fields
                        .iter()
                        .find(|f| &*f.name == field)
                        .map(|f| f.constant.clone())
                })
                .expect("the type and field exist")
        };
        assert!(constant("C", "CROSS").is_some(), "cast of a cross-class const");
        assert!(constant("C", "ARITH").is_some(), "arithmetic over cross-class consts");
        assert!(constant("C", "LOCAL").is_some(), "a const naming a same-class const");
    }

    #[test]
    fn an_enum_member_takes_its_value_from_a_cross_class_const() {
        let unit = parse_compilation_unit(
            "namespace G { public sealed class Facts { \
                 public const uint MODE_NORMAL = 3; \
                 public const uint MODE_FORCED = 1; } } \
             namespace P { using G; \
                 public enum Mode { Normal = (int)Facts.MODE_NORMAL, Next, \
                                    Forced = (int)Facts.MODE_FORCED } }",
        )
        .unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));

        let value = |member: &str| {
            model
                .get("P", "Mode")
                .and_then(|info| info.fields.iter().find(|f| &*f.name == member).cloned())
                .and_then(|f| f.constant)
                .and_then(|literal| literal_int_value(&literal))
                .expect("the member exists and has a constant")
        };
        assert_eq!(value("Normal"), 3, "folded from the cross-class const");
        assert_eq!(value("Next"), 4, "auto-numbered from the resolved member");
        assert_eq!(value("Forced"), 1, "a later explicit member re-anchors");
    }

    /// **A CONSTANT IS THE VALUE OF ITS BOUND INITIALIZER, HELD AT ITS OWN TYPE.** Folded from the
    /// SYNTAX as signed 64-bit values, each row would read a wrong value with no diagnostic: a
    /// member access through a keyword type and `nameof` would not fold at all, so the field would be
    /// written as a plain static reading 0, and an operation would be computed at 64 bits and
    /// truncated where it is stored. Every expected value is csc's.
    #[test]
    fn a_const_takes_the_value_its_bound_initializer_has_at_its_own_type() {
        let unit = parse_compilation_unit(
            "class P { const int Big = int.MaxValue; const long Widened = int.MinValue; \
                 const uint UBig = uint.MaxValue; const char CBig = char.MaxValue; \
                 const string Name = nameof(Main); const int Forward = Later.Value * 2; \
                 const int A = 1 << 33; const long B = 1 << 31; const long H = 1L << 64; \
                 const ulong T = 0x8000000000000000; const ulong C = T >> 1; \
                 const ulong D = ~0u; const long J = 0x80000000 << 1; \
                 const bool F = 0xFFFFFFFFFFFFFFFF > 1; const double R = uint.MaxValue; \
                 static void Main() { } } \
             class Later { public const int Value = int.MaxValue / 1000; }",
        )
        .unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));

        let constant = |field: &str| {
            model
                .get("", "P")
                .and_then(|info| info.find_field(field))
                .and_then(|field| field.constant.clone())
                .unwrap_or_else(|| panic!("P.{field} has a value"))
        };
        let int = |value: i64| integer_literal(value);
        assert_eq!(constant("Big"), int(i64::from(i32::MAX)));
        assert_eq!(constant("Widened"), int(i64::from(i32::MIN)));
        assert_eq!(constant("UBig"), int(i64::from(u32::MAX)));
        assert_eq!(constant("CBig"), Literal::Character(u16::MAX));
        assert_eq!(constant("Name"), Literal::String("Main".encode_utf16().collect()));
        assert_eq!(constant("Forward"), int(4_294_966));
        assert_eq!(constant("A"), int(2));
        assert_eq!(constant("B"), int(i64::from(i32::MIN)));
        assert_eq!(constant("H"), int(1));
        assert_eq!(constant("C"), int(4_611_686_018_427_387_904));
        assert_eq!(constant("D"), int(i64::from(u32::MAX)));
        assert_eq!(constant("J"), int(0));
        assert_eq!(constant("F"), Literal::Boolean(true));
        assert_eq!(
            constant("R"),
            Literal::Real {
                bits: 4_294_967_295f64.to_bits(),
                suffix: RealSuffix::Double,
            }
        );
    }

    /// **AN ENUM MEMBER IS THE VALUE ITS INITIALIZER BINDS TO, AT THE UNDERLYING TYPE.** An
    /// initializer the syntactic fold cannot read gets a provisional number from the implicit
    /// sequence, and binding replaces it: the bound value of `All = uint.MaxValue` is
    /// `uint.MaxValue`, not 1, and `S.Next` after `Min = sbyte.MinValue` is -127. Inside its enum a
    /// member is read at the underlying type (21.3), so `~A` in a `uint` enum is a `uint` complement.
    #[test]
    fn an_enum_member_takes_its_bound_value_at_the_underlying_type() {
        let unit = parse_compilation_unit(
            "enum E : uint { None, All = uint.MaxValue } \
             enum S : sbyte { Min = sbyte.MinValue, Next } \
             enum U : uint { A = 1, NotA = ~A } \
             enum L : long { Low = long.MinValue, AfterLow } \
             enum M : ulong { High = 0x8000000000000000, AfterHigh, All = ulong.MaxValue }",
        )
        .unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));

        let value = |ty: &str, member: &str| {
            model
                .get("", ty)
                .and_then(|info| info.find_field(member))
                .and_then(|field| field.constant.as_ref())
                .and_then(literal_int_value)
                .unwrap_or_else(|| panic!("{ty}.{member} has a value"))
        };
        assert_eq!(value("E", "All"), i64::from(u32::MAX));
        assert_eq!(value("S", "Min"), -128);
        assert_eq!(value("S", "Next"), -127);
        assert_eq!(value("U", "NotA"), 4_294_967_294);
        assert_eq!(value("L", "AfterLow"), i64::MIN + 1);
        assert_eq!(value("M", "AfterHigh") as u64, 0x8000_0000_0000_0001);
        assert_eq!(value("M", "All") as u64, u64::MAX);
    }

    #[test]
    fn enum_initializer_member_types_preserve_unsigned_values_and_field_identity() {
        let unit = parse_compilation_unit(
            "enum E : uint { High = 0x80000000U, Half = High >> 1, Quarter = E.High >> 2 } \
             enum Other : uint { Half = E.High >> 1 } \
             enum Forward : uint { Half = High >> 1, High = 0x80000000U } \
             enum Small : sbyte { Low = -8, Half = Low / 2 } \
             enum Byte : byte { High = 240, Half = High >> 1 } \
             enum Short : short { Low = -32768, Half = Low / 2 } \
             enum Ushort : ushort { High = 0x8000, Half = High >> 1 } \
             enum Int : int { Low = -2147483648, Half = Low >> 1 } \
             enum Long : long { Low = -9223372036854775808L, Half = Low >> 1 } \
             enum Ulong : ulong { High = 0x8000000000000000UL, Half = High >> 1 }",
        ).unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));
        for (name, member, expected) in [
            ("E", "Half", 0x40000000),
            ("E", "Quarter", 0x20000000),
            ("Other", "Half", 0x40000000),
            ("Forward", "Half", 0x40000000),
            ("Small", "Half", -4),
            ("Byte", "Half", 120),
            ("Short", "Half", -16384),
            ("Ushort", "Half", 16384),
            ("Int", "Half", -1073741824),
            ("Long", "Half", -4611686018427387904),
            ("Ulong", "Half", 4611686018427387904),
        ] {
            let field = model.get("", name).unwrap().find_field(member).unwrap();
            assert_eq!(field.ty.to_string(), name, "the declared field keeps its enum type");
            assert_eq!(field.constant.as_ref().and_then(literal_int_value), Some(expected),
                "{name}.{member}");
        }
    }

    #[test]
    fn collects_top_level_namespaced_and_nested_namespace_types() {
        let unit = parse_compilation_unit(
            "class Bar {} enum E { A } \
             namespace A.B { class Foo {} delegate void D(); \
                namespace C { struct S {} } }",
        )
        .unit;
        let table = collect_types(&unit);
        assert!(table.contains("", "Bar"));
        assert!(table.contains("", "E"));
        assert!(table.contains("A.B", "Foo"));
        assert!(table.contains("A.B", "D"));
        assert!(table.contains("A.B.C", "S"));
        assert!(!table.contains("", "Foo"));
        assert!(!table.contains("", "Missing"));
    }

    #[test]
    fn collects_fields_and_methods_of_a_source_type() {
        let unit = parse_compilation_unit(
            "namespace N { class Widget { \
                int count; \
                static int Make(int n, string s) { } \
                double Area() { } \
             } }",
        )
        .unit;
        let model = collect_model(&unit);
        let widget = model
            .get("N", "Widget")
            .expect("Widget should be collected");
        assert_eq!(widget.kind, TypeKind::Class);
        assert_eq!(
            widget.find_field("count").map(|field| field.ty.to_string()),
            Some("int".to_string())
        );
        let make = widget.methods_named("Make").next().expect("Make");
        assert!(make.is_static);
        assert_eq!(make.parameters.len(), 2);
        assert_eq!(make.return_type.to_string(), "int");
        let area = widget.methods_named("Area").next().expect("Area");
        assert!(!area.is_static);
        assert!(area.return_type.to_string() == "double");
    }

    /// The model after [`resolve_constants`], for the default-argument rows below -- built by the
    /// pipeline the emitter uses, signature qualification included, because a default is stored
    /// on the member whose QUALIFIED signature its declaration names.
    fn resolved(source: &str) -> Model {
        let unit = parse_compilation_unit(source).unit;
        let mut model = Model::new();
        collect_into(&mut model, &unit);
        let mut binder = Binder::with_model(model);
        crate::program::qualify_declared_signatures(&mut binder, &unit.usings, &unit.members, "");
        let mut model = binder.into_model();
        model.link_bases();
        resolve_constants(&mut model, core::slice::from_ref(&unit));
        model
    }

    /// The integer each default of the members `members` picks out holds, in parameter order.
    fn default_values<'a>(
        members: impl Iterator<Item = &'a MethodSymbol>,
    ) -> Vec<Vec<Option<u64>>> {
        members
            .map(|method| {
                method
                    .parameter_info
                    .iter()
                    .map(|info| match &info.default {
                        Some(Literal::Integer { value, .. }) => Some(*value),
                        _ => None,
                    })
                    .collect()
            })
            .collect()
    }

    /// TWO OVERLOADS OF ONE ARITY KEEP THEIR OWN DEFAULTS.
    #[test]
    fn a_default_is_stored_on_the_overload_that_declares_it() {
        let model = resolved(
            "namespace N { public enum E1 { A, B, C } public enum E2 { X, Y, Z } \
             public class P { \
             public static void F(int i, E1 e = E1.C) { } \
             public static void F(string s, E2 e = E2.Y) { } } }",
        );
        let p = model.get("N", "P").expect("P");
        assert_eq!(
            default_values(p.methods_named("F")),
            [[None, Some(2)], [None, Some(1)]]
        );
    }

    /// A constructor, a delegate's `Invoke` and both accessors of an indexer take a default that
    /// names an enum member, in a namespace -- three member kinds that are not declared as methods,
    /// so a pass over method declarations alone would not reach them.
    #[test]
    fn every_member_kind_that_is_called_has_its_default_folded() {
        let model = resolved(
            "namespace N { public enum E { A, B, C } \
             public delegate void D(E e = E.C); \
             public class P { \
             public P(int n, E e = E.B) { } \
             public int this[int i, E e = E.B] { get { return i; } set { } } } }",
        );
        let p = model.get("N", "P").expect("P");
        assert_eq!(default_values(p.constructors.iter()), [[None, Some(1)]]);
        assert_eq!(
            default_values(p.methods_named("get_Item").chain(p.methods_named("set_Item"))),
            [vec![None, Some(1)], vec![None, Some(1), None]]
        );
        let d = model.get("N", "D").expect("D");
        assert_eq!(default_values(d.methods_named("Invoke")), [[Some(2)]]);
    }

    /// The bits csc writes for every NaN constant, `double` or `float`, as a constant is held.
    const DOTNET_NAN: u64 = 0xFFF8_0000_0000_0000;

    /// **THE NaN STEP HOLDS EVERY NaN AT .NET's BITS**: the NaN each kind of processor makes, and
    /// NaNs with a payload, either sign or the signaling bit, at every suffix; and a `float`
    /// constant narrows each of them to .NET's `float` NaN.
    ///
    /// The first row is the NaN an AArch64 build host makes for `0.0 / 0.0`. It is fed in by its
    /// bits, so a host whose processor never makes it still runs the path an AArch64 host takes.
    #[test]
    fn the_nan_step_holds_every_nan_at_dotnets_bits() {
        let nans: [u64; 6] = [
            0x7FF8_0000_0000_0000,
            0xFFF8_0000_0000_0000,
            0x7FF8_0000_0000_0123,
            0xFFF8_0000_0000_0456,
            0x7FF0_0000_0000_0001,
            0xFFFF_FFFF_FFFF_FFFF,
        ];
        for bits in nans {
            for suffix in [RealSuffix::None, RealSuffix::Double, RealSuffix::Float] {
                assert_eq!(
                    real_constant(f64::from_bits(bits), suffix),
                    Literal::Real { bits: DOTNET_NAN, suffix },
                    "{bits:#018X} at {suffix:?}"
                );
            }
            assert_eq!(single_constant(bits).to_bits(), 0xFFC0_0000, "{bits:#018X} narrowed");
        }
        for single in [0x7FC0_0000u32, 0xFFC0_0000, 0x7FC0_0123, 0x7F80_0001] {
            let held = f64::from(f32::from_bits(single)).to_bits();
            assert_eq!(single_constant(held).to_bits(), 0xFFC0_0000, "{single:#010X}");
        }
        for value in [0.0, -0.0, 1.5, -2.25, f64::INFINITY, f64::NEG_INFINITY, f64::MAX, 5e-324] {
            assert_eq!(
                real_constant(value, RealSuffix::Double),
                Literal::Real { bits: value.to_bits(), suffix: RealSuffix::Double },
                "{value:e}"
            );
        }
        assert_eq!(
            real_constant(0.1, RealSuffix::Float),
            Literal::Real { bits: f64::from(0.1f32).to_bits(), suffix: RealSuffix::Float }
        );
        assert_eq!(single_constant(f64::from(0.1f32).to_bits()), 0.1f32);
        assert_eq!(single_constant((-0.0f64).to_bits()).to_bits(), (-0.0f32).to_bits());
        assert_eq!(single_constant(f64::NEG_INFINITY.to_bits()), f32::NEG_INFINITY);
    }

    /// **EVERY FOLD THAT MAKES A NaN MAKES .NET's**, in `double`, in `float` and mixed: from
    /// operands that are not NaN (`0 / 0`, `inf - inf`, `inf * 0`, `inf / inf`, `x % 0`, `inf % y`),
    /// from a NaN operand of either sign or with a payload, by negating a NaN and by converting one.
    /// Every expected value is the one csc writes for that constant expression, measured; csc writes
    /// no other NaN.
    #[test]
    fn every_fold_that_makes_a_nan_makes_dotnets() {
        use BinaryOperator as Op;
        let double = |value: f64| Literal::Real { bits: value.to_bits(), suffix: RealSuffix::Double };
        let single = |value: f32| Literal::Real {
            bits: f64::from(value).to_bits(),
            suffix: RealSuffix::Float,
        };
        let dotnet = |suffix| Some(Literal::Real { bits: DOTNET_NAN, suffix });
        let positive = f64::from_bits(0x7FF8_0000_0000_0000);
        let payload = f64::from_bits(0xFFF8_0000_0000_0456);
        let inf = f64::INFINITY;
        let rows = [
            (Op::Divide, 0.0, 0.0),
            (Op::Divide, -0.0, 0.0),
            (Op::Divide, 0.0, -0.0),
            (Op::Subtract, inf, inf),
            (Op::Add, inf, -inf),
            (Op::Add, -inf, inf),
            (Op::Multiply, inf, 0.0),
            (Op::Multiply, 0.0, -inf),
            (Op::Divide, inf, inf),
            (Op::Divide, -inf, inf),
            (Op::Modulo, 1.0, 0.0),
            (Op::Modulo, -1.0, 0.0),
            (Op::Modulo, 0.0, 0.0),
            (Op::Modulo, 1.0, -0.0),
            (Op::Modulo, inf, 1.0),
            (Op::Modulo, -inf, -2.5),
            (Op::Modulo, inf, 0.0),
            (Op::Modulo, inf, inf),
            (Op::Add, positive, 1.0),
            (Op::Subtract, 1.0, positive),
            (Op::Multiply, positive, payload),
            (Op::Divide, payload, positive),
            (Op::Modulo, positive, 1.0),
            (Op::Modulo, 1.0, positive),
            (Op::Modulo, payload, 0.0),
            (Op::Add, inf, positive),
        ];
        for (operator, left, right) in rows {
            let row = alloc::format!("{left} {operator:?} {right}");
            assert_eq!(
                fold_const_binary(operator, &double(left), &double(right)),
                dotnet(RealSuffix::Double),
                "{row}"
            );
            assert_eq!(
                fold_const_binary(operator, &single(left as f32), &single(right as f32)),
                dotnet(RealSuffix::Float),
                "{row}, float"
            );
            assert_eq!(
                fold_const_binary(operator, &single(left as f32), &double(right)),
                dotnet(RealSuffix::Double),
                "{row}, float with double"
            );
        }
        for bits in [0x7FF8_0000_0000_0000, DOTNET_NAN, 0x7FF8_0000_0000_0123] {
            for suffix in [RealSuffix::Double, RealSuffix::Float] {
                let nan = Literal::Real { bits, suffix };
                let held = real_constant(f64::from_bits(bits), suffix);
                assert_eq!(fold_const_unary(UnaryOperator::Minus, &nan), dotnet(suffix), "-{bits:#018X}");
                assert_eq!(fold_const_unary(UnaryOperator::Plus, &held), dotnet(suffix), "+{bits:#018X}");
                assert_eq!(cast_constant(&nan, SpecialType::Single), dotnet(RealSuffix::Float));
                assert_eq!(cast_constant(&nan, SpecialType::Double), dotnet(RealSuffix::Double));
            }
        }
        assert_eq!(fold_const_binary(Op::Divide, &double(1.0), &double(0.0)), Some(double(inf)));
        assert_eq!(fold_const_binary(Op::Divide, &double(-1.0), &double(0.0)), Some(double(-inf)));
        assert_eq!(fold_const_binary(Op::Modulo, &double(5.5), &double(2.0)), Some(double(1.5)));
        assert_eq!(fold_const_binary(Op::Modulo, &double(-0.0), &double(inf)), Some(double(-0.0)));
        assert_eq!(fold_const_binary(Op::Multiply, &single(-0.0), &single(1.0)), Some(single(-0.0)));
        assert_eq!(fold_const_unary(UnaryOperator::Minus, &double(0.0)), Some(double(-0.0)));
    }
}
