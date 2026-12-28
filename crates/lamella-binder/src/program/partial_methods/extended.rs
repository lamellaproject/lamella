//! A partial method with explicit accessibility requires a matching
//! implementation (C# 9 proposal, Extending Partial Methods).

use super::*;

#[derive(Debug, Clone)]
pub(super) struct ResultType {
    ty: TypeSymbol,
    readonly: Option<bool>,
}

// Resolve each result in its own source file and type parameter scope.
// The ordinary declaration checks already report errors in the type.
pub(super) fn result_type(binder: &mut Binder, member: &Member) -> Option<ResultType> {
    let Member::Method {
        modifiers,
        return_type,
        ..
    } = member
    else {
        return None;
    };
    written_accessibility(modifiers)?;
    let (ty, readonly) = match &return_type.kind {
        TypeRefKind::ByRef {
            referent,
            is_readonly,
        } => (referent.as_ref(), Some(*is_readonly)),
        _ => (return_type, None),
    };
    Some(ResultType {
        ty: binder.quietly(|b| b.canonicalize(&bind_type(ty))),
        readonly,
    })
}

fn display_name(owner: &str, header: &Header) -> Box<str> {
    let signature = &header.signature;
    let names: Vec<_> = signature.slots.iter().map(|p| p.name.clone()).collect();
    let method = quoted_type_name(&signature.name, &names);
    let mut name = alloc::format!("{owner}.{method}(");
    for (i, (ty, mode)) in signature.parameters.iter().zip(&header.modes).enumerate() {
        if i != 0 {
            name.push_str(", ");
        }
        let ty = match (mode, ty) {
            (ParameterMode::Out, TypeSymbol::ByRef(inner)) => {
                name.push_str("out ");
                inner.as_ref()
            }
            (ParameterMode::In, TypeSymbol::ByRef(inner)) => {
                name.push_str("in ");
                inner.as_ref()
            }
            _ => ty,
        };
        name.push_str(&alloc::format!("{ty}"));
    }
    name.push(')');
    name.into()
}

pub(super) fn check_pair(
    table: &mut PartialMethods,
    owner: &str,
    definition: &Header,
    body: Option<&Header>,
) {
    use PartialMethodError as Error;
    let Some(body) = body else {
        if definition.result.is_some() {
            table.error(
                definition,
                Error::MissingImplementation(display_name(owner, definition)),
            );
        }
        return;
    };
    if definition.result.is_none() && body.result.is_none() {
        return;
    }
    let differs = |m: &Modifier| definition.modifiers.contains(m) != body.modifiers.contains(m);
    if [
        Modifier::Public,
        Modifier::Private,
        Modifier::Protected,
        Modifier::Internal,
    ]
    .iter()
    .any(differs)
    {
        table.error(body, Error::Accessibility);
    }
    if [
        Modifier::Virtual,
        Modifier::Override,
        Modifier::Sealed,
        Modifier::New,
    ]
    .iter()
    .any(differs)
    {
        table.error(body, Error::DispatchMismatch);
    }
    if let (Some(a), Some(b)) = (&definition.result, &body.result) {
        if a.readonly != b.readonly {
            table.error(body, Error::RefReturn);
        }
        if !a
            .ty
            .same_signature_type(&b.ty, &definition.signature.slots, &body.signature.slots)
        {
            table.error(body, Error::ReturnType);
        } else if !a.ty.has_element_names_of(&b.ty) {
            table.error(body, Error::TupleNames);
        }
    }
}
