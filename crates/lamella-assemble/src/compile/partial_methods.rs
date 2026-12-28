//! A partial method has one body and combines the attributes of both
//! declarations (C# 3.0 spec 10.2.7, Partial methods).

use super::*;
pub(super) use lamella_binder::program::partial_methods::is_definition;

/// Keep the names used by callers separate from the local names in the body.
#[derive(Debug)]
pub(crate) struct Names {
    parameters: Vec<Box<str>>,
    type_parameters: Vec<Box<str>>,
}

pub(super) struct Definition<'p, 'src> {
    part: Option<&'p PartialPart<'src>>,
    member: &'p Member,
}

// Follow the binder's pair by file and source location. Looking up the
// method by its written parameter types would miss aliases in another file.
pub(super) fn prepare<'p, 'src: 'p>(
    binder: &Binder,
    tokens: &mut Tokens,
    partials: &'p PartialIndex<'src>,
    namespace: &str,
    declaration: &'p TypeDecl,
    member: &Member,
    attributes: &[AttributeSection],
) -> Result<Option<Definition<'p, 'src>>, crate::EmitError> {
    tokens.next_impl_flags = method_impl_flags(attributes);
    let Member::Method {
        name_span,
        modifiers,
        ..
    } = member
    else {
        return Ok(None);
    };
    if !modifiers.contains(&Modifier::Partial) {
        return Ok(None);
    }
    let parts = every_part(partials, namespace, declaration).unwrap_or_default();
    let unit = parts
        .iter()
        .find(|part| core::ptr::eq(part.declaration, declaration))
        .map_or(0, |part| part.unit);
    let (file, location) = binder
        .model()
        .partial_method_definition(unit, *name_span)
        .ok_or(crate::EmitError::Unsupported("missing partial method pair"))?;
    let find = |ty: &'p TypeDecl| {
        ty.members.iter().find(|m| {
            matches!(m, Member::Method { name_span, .. } if *name_span == location)
                && is_definition(m)
        })
    };
    let definition = (unit == file)
        .then(|| find(declaration))
        .flatten()
        .map(|member| Definition { part: None, member })
        .or_else(|| {
            parts
                .iter()
                .filter(|part| part.unit == file)
                .find_map(|part| {
                    find(part.declaration).map(|member| Definition {
                        part: Some(part),
                        member,
                    })
                })
        })
        .ok_or(crate::EmitError::Unsupported(
            "missing partial method declaration",
        ))?;
    let Member::Method {
        attributes,
        parameters,
        type_parameters,
        ..
    } = definition.member
    else {
        unreachable!()
    };
    tokens.next_impl_flags |= method_impl_flags(attributes);
    tokens.partial_method = Some(Names {
        parameters: parameters.iter().map(|p| p.name.clone()).collect(),
        type_parameters: type_parameters.iter().map(|p| p.name.clone()).collect(),
    });
    Ok(Some(definition))
}

pub(super) fn type_parameter_names(
    tokens: &Tokens,
    slots: &[TypeParameterSymbol],
) -> Vec<Box<str>> {
    match &tokens.partial_method {
        Some(names) => names.type_parameters.clone(),
        None => slots.iter().map(|slot| slot.name.clone()).collect(),
    }
}

pub(super) fn parameter_rows(tokens: &Tokens, mut rows: Vec<ParamRow>) -> Vec<ParamRow> {
    if let Some(names) = &tokens.partial_method {
        for (row, name) in rows.iter_mut().zip(&names.parameters) {
            row.name = name.clone();
        }
    }
    rows
}

// The ordinary parameter writer will run once in the definition's scope.
// Only explicit attributes come from the implementation. Writing defaults
// or inferred markers here as well would give a parameter two copies.
pub(super) fn implementation_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method: Token,
    parameters: &[Parameter],
) -> bool {
    if tokens.partial_method.is_none() {
        return false;
    }
    for (parameter, row) in parameters.iter().zip(image.method_parameters(method)) {
        if parameter.attributes.is_empty() {
            continue;
        }
        let mut sections = parameter_sections(parameter);
        let flags = param_attribute_flags(&sections);
        if flags != 0 {
            image.set_param_flags(row, image.param_flags(row) | flags);
        }
        if let Some(spec) = interop::marshal_spec(binder, enclosing, &sections) {
            image.add_field_marshal(row, &spec.encode());
        }
        for section in &mut sections {
            section.attributes.retain(|a| {
                !is_pseudo_custom_parameter_attribute(a.name.parts.last().map(|part| &**part))
            });
        }
        emit_attributes(image, binder, tokens, enclosing, row, &sections);
    }
    true
}

pub(super) fn finish(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method: Token,
    attributes: &[AttributeSection],
    definition: Option<Definition<'_, '_>>,
) -> Result<(), crate::EmitError> {
    emit_attributes(image, binder, tokens, enclosing, method, attributes);
    let Some(definition) = definition else {
        return Ok(());
    };
    tokens.partial_method = None;
    let Member::Method {
        name,
        type_parameters,
        constraints,
        parameters,
        attributes,
        ..
    } = definition.member
    else {
        unreachable!()
    };
    let scope = definition.part.map(|part| enter_part(binder, part));
    let entered = binder.enter_type_parameters(type_parameters, constraints);
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        enclosing,
        method,
        DeclaredMember {
            name,
            type_parameter_count: type_parameters.len(),
            trailing: None,
        },
        parameters,
    );
    let result =
        emit_type_parameter_attributes(image, binder, tokens, enclosing, method, type_parameters);
    binder.exit_type_parameters(entered);
    emit_attributes(image, binder, tokens, enclosing, method, attributes);
    if let Some(scope) = scope {
        leave_part(binder, scope);
    }
    result.map(|_| ())
}
