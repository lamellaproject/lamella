//! Generate the synchronous method that waits for a task-returning Main
//! (ECMA-334 7th ed 7.1, Application startup).

use super::{
    Binder, CompilationUnit, DebugContext, Expr, ExprKind, Identifier, ImageBuilder, LanguageVersion,
    Member, Model, Modifier, NamespaceMember, OutputKind, Parameter, SPECIAL_NAME, Span, Stmt,
    StmtKind, TOP_LEVEL_ASYNC_ENTRY_POINT, Token, Tokens, TypeDecl, TypeKind, TypeRef, TypeSymbol,
    emit_debugger_step_through, emit_one_method, reference_model,
};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_binder::program::async_entry::{TaskEntry, task_entry};
use lamella_syntax::ast::{Argument, PredefinedType, TypeRefKind};
use lamella_syntax::version::Feature;

fn selected(
    units: &[CompilationUnit],
    imported: &Model,
    version: LanguageVersion,
    target: OutputKind,
) -> Option<TaskEntry> {
    if !version.supports(Feature::AsyncMain) {
        return None;
    }
    task_entry(units, target, || reference_model(units, imported, version))
}

pub(super) fn prepare_unit<'a>(
    unit: &'a CompilationUnit,
    imported: &Model,
    version: LanguageVersion,
    target: OutputKind,
) -> Cow<'a, CompilationUnit> {
    let mut source = Cow::Borrowed(unit);
    if let Some(entry) = selected(core::slice::from_ref(unit), imported, version, target) {
        append(source.to_mut(), entry);
    }
    source
}

pub(super) fn prepare_units(
    units: &mut [CompilationUnit],
    imported: &Model,
    version: LanguageVersion,
    target: OutputKind,
) {
    if let Some(entry) = selected(units, imported, version, target) {
        append(&mut units[entry.unit], entry);
    }
}

// Add the method to the part that declares Main. The diagnostic and emission
// passes then see the same imports, overloads and order of method definitions.
fn append(unit: &mut CompilationUnit, entry: TaskEntry) {
    fn visit(member: &mut NamespaceMember, entry: &TaskEntry) -> bool {
        match member {
            NamespaceMember::Namespace(ns) => ns.members.iter_mut().any(|m| visit(m, entry)),
            NamespaceMember::Type(ty) => {
                for member in &mut ty.members {
                    match member {
                        Member::Method { name_span, parameters, .. } if *name_span == entry.name => {
                            // Leave the diagnostic on the source body when the binder
                            // would reject a generated body in this interface too.
                            if ty.kind == TypeKind::Interface
                                && !Feature::DefaultInterfaceImplementation.is_implemented()
                            {
                                return true;
                            }
                            let wrapper = synchronous_main(entry, &ty.name, parameters.first());
                            ty.members.push(wrapper);
                            return true;
                        }
                        Member::NestedType(nested) => {
                            if visit(nested, entry) {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
                false
            }
            NamespaceMember::Enum(_) | NamespaceMember::Delegate(_) => false,
        }
    }
    let found = unit.members.iter_mut().any(|m| visit(m, &entry));
    debug_assert!(found);
}

// Bind the calls in the usual way, including the lookup of GetAwaiter.
// An exception from either Main or GetResult propagates to the caller
// (ECMA-334 7th ed 7.1, Application startup).
fn synchronous_main(entry: &TaskEntry, owner: &str, parameter: Option<&Parameter>) -> Member {
    let at = Span::empty_at(entry.name.start);
    let predefined = |ty| TypeRef::new(TypeRefKind::Predefined(ty), at);
    let mut parameters = Vec::new();
    let mut arguments = Vec::new();
    let mut main = Expr::name("Main", at);
    if let Some(parameter) = parameter {
        // Keep the source name for reflection. Qualify the call when the
        // parameter would hide the method.
        if &*parameter.name == "Main" {
            main = Expr::new(
                ExprKind::MemberAccess {
                    receiver: Box::new(Expr::name(owner, at)),
                    name: Identifier { text: "Main".into(), span: at },
                },
                at,
            );
        }
        let element = Box::new(predefined(PredefinedType::String));
        parameters.push(Parameter {
            attributes: Vec::new(),
            receiver: None,
            modifier: None,
            ty: TypeRef::new(TypeRefKind::Array { element, rank: 1 }, at),
            name: parameter.name.clone(),
            name_span: at,
            default_value: None,
            span: at,
        });
        arguments.push(Argument::positional(Expr::name(parameter.name.clone(), at)));
    }
    let call = |receiver, arguments| Expr::new(
        ExprKind::Invocation {
            receiver: Box::new(receiver),
            type_arguments: Vec::new(),
            arguments,
        },
        at,
    );
    let mut value = call(main, arguments);
    for method in ["GetAwaiter", "GetResult"] {
        let access = Expr::new(
            ExprKind::MemberAccess {
                receiver: Box::new(value),
                name: Identifier { text: method.into(), span: at },
            },
            at,
        );
        value = call(access, Vec::new());
    }
    let (result, statement) = if entry.returns_int {
        (PredefinedType::Int, StmtKind::Return(Some(value)))
    } else {
        (PredefinedType::Void, StmtKind::Expression(value))
    };
    let body = StmtKind::Block(alloc::vec![Stmt::new(statement, at)]);
    Member::Method {
        modifiers: alloc::vec![Modifier::Private, Modifier::Static],
        return_type: predefined(result),
        name: TOP_LEVEL_ASYNC_ENTRY_POINT.into(),
        name_span: at,
        type_parameters: Vec::new(),
        constraints: Vec::new(),
        parameters,
        is_vararg: false,
        body: Some(Stmt::new(body, at)),
        explicit_interface: None,
        attributes: Vec::new(),
        span: at,
    }
}

pub(super) fn is_wrapper(ty: &TypeDecl, member: &Member) -> bool {
    !ty.from_top_level_statements
        && matches!(member, Member::Method { name, .. } if &**name == TOP_LEVEL_ASYNC_ENTRY_POINT)
}

pub(super) fn emit(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    tokens: &mut Tokens,
    wrapper: &Member,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let Member::Method {
        modifiers, name, return_type, parameters, body: Some(body), ..
    } = wrapper else { unreachable!() };
    let token = emit_one_method(
        image, binder, enclosing, tokens, modifiers, name, return_type, &[], &[], parameters,
        false, body, None, SPECIAL_NAME, debug,
    )?;
    emit_debugger_step_through(image, tokens, token);
    Ok(token)
}
