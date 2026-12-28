//! Match a positional parameter with an instance field (C# 10 proposal,
//! Record structs, Allow user-defined positional members to be fields).

use super::inherited_positions::Position;
use crate::bound::MemberResolution;
use crate::symbols::TypeInfo;
use crate::{Binder, TypeSymbol};
use alloc::vec::Vec;
use lamella_syntax::ast::Parameter;
use lamella_syntax::version::{Feature, LanguageVersion};

pub(super) fn inherited(
    binder: &Binder,
    own: &TypeSymbol,
    owner: &TypeSymbol,
    info: &TypeInfo,
    name: &str,
    ty: &TypeSymbol,
) -> Option<Position> {
    let field = info.find_field(name)?;
    if info.find_event(name).is_some() || !binder.record_member_accessible(own, owner, field.accessibility) {
        return None;
    }
    Some(if field.is_static || field.ty != *ty {
        Position::Mismatch(owner.clone())
    } else {
        Position::Reused
    })
}

// After member selection, lookup sees the same field that Deconstruct
// reads. A mismatched field gets CS8866 at the name instead of a version
// error at the start of the parameter (C# 9 proposal, Records, Properties,
// and C# 10 proposal, Record structs, Allow user-defined positional members to be fields).
pub(super) fn check_version(binder: &mut Binder, parameters: &[Parameter]) {
    if binder.language_version() != LanguageVersion::CSharp9 {
        return;
    }
    let own = binder.current_type_as_value();
    let Some(info) = binder.model().get_by_symbol(&binder.current_type_or_error()) else {
        return;
    };
    let Some(primary) = info.record_primary() else {
        return;
    };
    let mut spans = Vec::new();
    for (parameter, input) in parameters.iter().zip(&primary.parameters) {
        let ty = match input {
            TypeSymbol::ByRef(element) => element.as_ref(),
            _ => input,
        };
        if let MemberResolution::Field(field) = binder.resolve_member(&own, &parameter.name)
            && !field.is_static && field.ty == *ty
        {
            spans.push(parameter.span);
        }
    }
    for span in spans {
        binder.gate_feature(Feature::PositionalRecordFields, span);
    }
}
