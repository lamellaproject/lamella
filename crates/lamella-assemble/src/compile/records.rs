//! Emit the initializers and member attributes of a record.

use super::{ExprKind, Member, Stmt, StmtKind, TypeDecl, Vec, auto_property_backing_field_name};
use lamella_binder::bound::StatementContext;
use lamella_syntax::parser::records::RecordRole;

// A written replacement has the same role as the member it replaces.
// Only the suffix after the written members contains generated declarations
// (C# 9 proposal, Records, Members of a record type).
fn generated_role(declaration: &TypeDecl, member: &Member) -> Option<RecordRole> {
    let layout = declaration.record.as_ref()?.layout.as_ref()?;
    let generated = &declaration.members[layout.written..];
    let index = generated.iter().position(|candidate| core::ptr::eq(candidate, member))?;
    layout.roles[layout.written + index]
}

pub(super) fn emit_record_markers(
    image: &mut super::ImageBuilder,
    tokens: &mut super::Tokens,
    enclosing: &super::TypeSymbol,
    declaration: &TypeDecl,
    member: &Member,
    token: super::Token,
) {
    match generated_role(declaration, member) {
        None | Some(RecordRole::Primary | RecordRole::DefaultConstructor | RecordRole::Position) => return,
        Some(RecordRole::EqualityContract) => {
            // The contract getter has a body, so the emitter for automatic
            // properties does not mark it. Its token is already reserved.
            if let Some(getter) = tokens.method(enclosing, "get_EqualityContract", &[]) {
                super::emit_compiler_generated_marker(image, tokens, getter);
            }
        }
        _ => {}
    }
    super::emit_compiler_generated_marker(image, tokens, token);
}

// A clone with a more specific return type has its own slot. Connect it
// to the immediate base clone and preserve dispatch through earlier bases
// (C# 9 proposal, Records, Copy and Clone members).
pub(super) fn emit_record_method_markers(
    image: &mut super::ImageBuilder,
    binder: &super::Binder,
    tokens: &mut super::Tokens,
    enclosing: &super::TypeSymbol,
    declaration: &TypeDecl,
    member: &Member,
    token: super::Token,
) -> Result<(), crate::EmitError> {
    emit_record_markers(image, tokens, enclosing, declaration, member, token);
    let Some(layout) = declaration.record.as_ref().and_then(|record| record.layout.as_ref()) else {
        return Ok(());
    };
    if !layout.covariant_clone || generated_role(declaration, member) != Some(RecordRole::Clone) {
        return Ok(());
    }
    let class = tokens.type_token(enclosing).ok_or(crate::EmitError::Unsupported(
        "a record with no type token",
    ))?;
    let slot = binder.base_record_clone(enclosing).ok_or(crate::EmitError::Unsupported(
        "a covariant clone with no base method",
    ))?;
    super::mint_reference(&slot, image, tokens);
    let base = tokens.method(&slot.declaring_type, &slot.name, &[]).ok_or(crate::EmitError::Unsupported(
        "a base clone with no method token",
    ))?;
    let marker = super::synthesized_attribute_ctor(
        image,
        tokens,
        "System.Runtime.CompilerServices",
        "PreserveBaseOverridesAttribute",
        &[],
    ).ok_or(crate::EmitError::Unsupported("a covariant clone with no override marker"))?;
    image.add_method_impl(class, token, base);
    image.add_custom_attribute(token, marker, &[1, 0, 0, 0]);
    Ok(())
}

// A field target on a record parameter names the generated property's
// backing field (C# 9 proposal, Records, Properties). Its definition token
// is available by the time the emitter visits the property.
pub(super) fn emit_position_field_attributes(
    image: &mut super::ImageBuilder,
    binder: &mut super::Binder,
    tokens: &mut super::Tokens,
    enclosing: &super::TypeSymbol,
    section: &super::AttributeSection,
) {
    let Some(name) = binder.record_attribute_field(enclosing, section.span) else {
        return;
    };
    let Some(field) = tokens.field(enclosing, &name) else {
        return;
    };
    let sections = [super::AttributeSection {
        target: None,
        ..section.clone()
    }];
    if let Some(offset) = super::interop::field_offset(binder, enclosing, &sections) {
        image.add_field_layout(field, offset);
    }
    if let Some(spec) = super::interop::marshal_spec(binder, enclosing, &sections) {
        image.add_field_marshal(field, &spec.encode());
    }
    let custom =
        super::interop::without_pseudo_custom(&sections, super::interop::is_pseudo_custom_field_attribute);
    for attribute in custom.iter().flat_map(|s| &s.attributes) {
        super::emit_one_attribute(image, binder, tokens, Some(enclosing), field, attribute);
    }
}

pub(super) fn record_constructor_role(declaration: &TypeDecl, body: &Stmt) -> Option<RecordRole> {
    let layout = declaration.record.as_ref()?.layout.as_ref()?;
    let index = declaration.members.iter().position(|member| {
        matches!(member, Member::Constructor { body: Some(candidate), .. } if core::ptr::eq(candidate, body))
    })?;
    layout.roles[index]
}

// Store the original arguments before a written initializer or a base
// constructor argument can change a parameter
// (C# 9 proposal, Records, Primary Constructor and Properties).
pub(super) fn record_initializer_statements(
    role: Option<RecordRole>,
    body: &Stmt,
    initializers: Vec<Stmt>,
    mut contexts: Vec<StatementContext>,
) -> (Vec<Stmt>, Vec<StatementContext>, Option<Stmt>) {
    if role != Some(RecordRole::Primary) {
        return (initializers, contexts, None);
    }
    let StmtKind::Block(stores) = &body.kind else {
        unreachable!("the primary constructor contains the positional stores");
    };
    let mut statements = stores.clone();
    for statement in &mut statements {
        // These stores run before the base constructor. Use the backing
        // fields directly so no accessor runs on the uninitialized object.
        if let StmtKind::Expression(expr) = &mut statement.kind
            && let ExprKind::Assignment { target, .. } = &mut expr.kind
            && let ExprKind::MemberAccess { name, .. } = &mut target.kind
        {
            name.text = auto_property_backing_field_name(None, &name.text).into();
        }
    }
    for context in &mut contexts {
        context.statements.start += statements.len();
        context.statements.end += statements.len();
    }
    statements.extend(initializers);
    (
        statements,
        contexts,
        Some(Stmt::new(StmtKind::Block(Vec::new()), body.span)),
    )
}
