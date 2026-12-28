//! Assign the attribute sections of a record header to their declarations.

use super::{
    BTreeMap, Binder, Diagnostic, DiagnosticKind, Member, RecordLayout, RecordRole, Span, String, TypeDecl,
    TypeSymbol,
};
use lamella_syntax::ast::auto_property_backing_field_name;
use lamella_syntax::parser::records::IgnoredRecordTarget;

// Move each section once so the ordinary declaration checks see it on
// exactly one target. The parameter list in the written header stays intact
// (C# 9 proposal, Records, Properties).
pub(super) fn record_attributes(declaration: &mut TypeDecl) {
    let Some(record) = declaration.record.as_mut() else {
        return;
    };
    let Some(layout) = record.layout.as_mut() else {
        return;
    };
    let generated = &layout.roles[layout.written..];
    let Some(index) = generated
        .iter()
        .position(|role| *role == Some(RecordRole::Primary))
    else {
        return;
    };
    // Expansion places the positional properties before their constructor.
    let (properties, constructors) = declaration.members[layout.written..].split_at_mut(index);
    let Member::Constructor { parameters, .. } = &mut constructors[0] else {
        return;
    };
    let mut positions = properties
        .iter_mut()
        .filter_map(|member| match member {
            Member::Property { name, attributes, .. } => Some((&**name, attributes)),
            _ => None,
        })
        .peekable();
    for parameter in parameters {
        let position = positions.next_if(|(name, _)| *name == parameter.name.as_ref());
        let generated = position.is_some();
        if let Some((_, attributes)) = position {
            attributes.extend(parameter.attributes.extract_if(.., |section| {
                matches!(section.target.as_deref(), Some("property" | "field"))
            }));
        }
        // A written member has its own attributes. Discard the entire
        // ignored section before name lookup and duplicate checks.
        parameter.attributes.retain(|section| {
            let Some(target) = section.target.as_deref() else {
                return true;
            };
            if target == "param" {
                return true;
            }
            if let Some(&(span, verbatim)) = record.parameter_spans.targets.get(&section.span) {
                let recognized = matches!(
                    target,
                    "assembly"
                        | "module"
                        | "event"
                        | "field"
                        | "method"
                        | "property"
                        | "return"
                        | "type"
                        | "typevar"
                );
                let name = if recognized && verbatim {
                    alloc::format!("@{target}").into_boxed_str()
                } else {
                    target.into()
                };
                layout.ignored_targets.push(IgnoredRecordTarget {
                    name,
                    span,
                    recognized,
                    generated,
                });
            }
            false
        });
    }
}

pub(super) fn check_targets(binder: &mut Binder, layout: &RecordLayout) {
    for target in &layout.ignored_targets {
        binder.report(Diagnostic::new(
            DiagnosticKind::IgnoredRecordAttributeTarget {
                target: target.name.clone(),
                recognized: target.recognized,
                generated: target.generated,
            },
            target.span,
        ));
    }
}

pub(super) fn field_targets(
    declaration: &TypeDecl,
    layout: &RecordLayout,
) -> BTreeMap<(usize, Span), String> {
    let mut targets = BTreeMap::new();
    for (member, role) in declaration.members.iter().zip(&layout.roles) {
        if let (Member::Property { name, attributes, .. }, Some(RecordRole::Position)) = (member, role) {
            for section in attributes {
                if section.target.as_deref() == Some("field") {
                    targets.insert(
                        (layout.unit, section.span),
                        auto_property_backing_field_name(None, name),
                    );
                }
            }
        }
    }
    targets
}

impl Binder {
    /// Return the generated field named by a positional parameter's field
    /// target. Two parts can have identical spans in different files.
    #[must_use]
    pub fn record_attribute_field(&self, enclosing: &TypeSymbol, span: Span) -> Option<String> {
        let info = self.model().get_by_symbol(enclosing)?;
        info.record
            .as_ref()?
            .field_targets
            .get(&(self.source_unit, span))
            .cloned()
    }
}
