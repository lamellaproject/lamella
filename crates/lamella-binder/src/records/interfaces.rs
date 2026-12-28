//! Distinguish the class base from the interfaces in a record header
//! (C# 9 proposal, Records, Inheritance and Equality members).

use crate::symbols::{TypeInfo, TypeKind};
use crate::{Binder, Model, SpecialType, TypeSymbol};
use lamella_syntax::ast::{TypeDecl, TypeRef};
use lamella_syntax::parser::records::RecordMemberChoices;

fn is_class(model: &Model, base: &TypeSymbol) -> bool {
    model
        .get_by_symbol(base)
        .is_some_and(|info| info.kind == TypeKind::Class)
}

pub(crate) fn self_interface(own: &TypeSymbol, interface: &TypeSymbol) -> bool {
    matches!(interface, TypeSymbol::Instantiation { definition, arguments }
        if matches!(&**definition, [ns, name] if &**ns == "System" && &**name == "IEquatable")
            && matches!(&**arguments, [argument] if argument == own))
}

// The class link accounts for the implicit object base. Use the resolved
// interfaces from every part so an alias for IEquatable<R> counts and
// IEquatable<string> leaves room for IEquatable<R> (C# 9 proposal, Records,
// Equality members).
pub(super) fn record_bases(info: &TypeInfo, own: &TypeSymbol, choices: &mut RecordMemberChoices<'_>) {
    choices.has_class_base = info
        .base
        .as_ref()
        .is_some_and(|base| base.clone().fold_builtin() != TypeSymbol::Special(SpecialType::Object));
    choices.written_equatable = info.bases.iter().any(|base| self_interface(own, base));
}

pub(super) fn resolve_base(binder: &mut Binder, base: &TypeRef) -> TypeSymbol {
    binder.in_type_header(&binder.current_type_or_error(), |b| {
        b.quietly(|b| b.resolve_type_ref(base))
    })
}

pub(super) fn class_base(binder: &mut Binder, declaration: &TypeDecl) -> Option<(usize, TypeSymbol)> {
    // Only the written list has the order and locations needed for a
    // misplaced class base. The generated interface uses the keyword span.
    for (index, base) in declaration.bases.iter().enumerate() {
        if declaration.record.as_ref().is_some_and(|r| base.span == r.keyword_span)
            || binder.is_top_level_annotation(base)
        {
            continue;
        }
        let ty = resolve_base(binder, base);
        if ty == TypeSymbol::Special(SpecialType::Object) || is_class(binder.model(), &ty) {
            return Some((index, ty));
        }
    }
    None
}
