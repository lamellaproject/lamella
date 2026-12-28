//! Locate each caller in its original declaration, including calls inside
//! anonymous functions (ECMA-334 5th ed 22.5.5.4, The CallerMemberName attribute).

use super::{
    AttributeValue, Binder, CallerUnit, LanguageVersion, Literal, Member, Span, TypeSymbol,
    bind_type,
};
use alloc::{boxed::Box, format, string::String};
use lamella_syntax::ast::{AttributeSection, Modifier};

impl CallerUnit {
    pub(super) fn member_name(&self, position: u32) -> Option<&str> {
        let (_, (end, name)) = self.members.range(..=position).next_back()?;
        (position < *end).then_some(name)
    }

    pub(super) fn index_member(&mut self, member: &Member) {
        match member {
            Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                for item in declarators {
                    if let Some(value) = &item.initializer {
                        self.record(value.span, &[], &item.name);
                    }
                }
            }
            Member::Method {
                name,
                attributes,
                span,
                ..
            }
            | Member::Property {
                name,
                attributes,
                span,
                ..
            }
            | Member::Event {
                name,
                attributes,
                span,
                ..
            } => self.record(*span, attributes, name),
            Member::Constructor {
                modifiers,
                attributes,
                span,
                ..
            } => {
                let name = if modifiers.contains(&Modifier::Static) {
                    ".cctor"
                } else {
                    ".ctor"
                };
                self.record(*span, attributes, name);
            }
            Member::Destructor {
                attributes, span, ..
            } => self.record(*span, attributes, "Finalize"),
            Member::Operator {
                operator,
                parameters,
                attributes,
                span,
                ..
            } => {
                self.record(*span, attributes, operator.method_name(parameters.len()));
            }
            Member::ConversionOperator {
                direction,
                attributes,
                span,
                ..
            } => {
                self.record(*span, attributes, direction.method_name());
            }
            // An indexer's name needs the imports and constants of its declaration.
            Member::Indexer { .. } | Member::NestedType(_) | Member::Error => {}
        }
    }

    fn record(&mut self, span: Span, attributes: &[AttributeSection], name: &str) {
        if !span.is_empty() {
            let start = attributes
                .first()
                .map_or(span.start, |a| a.span.start.min(span.start));
            self.members.insert(start, (span.end, name.into()));
        }
    }
}

impl Binder {
    pub(crate) fn record_caller_indexer(&mut self, enclosing: &TypeSymbol, member: &Member) {
        let Member::Indexer {
            explicit_interface,
            attributes,
            span,
            ..
        } = member
        else {
            return;
        };
        if self.language_version() < LanguageVersion::CSharp5 {
            return;
        }
        let name = if let Some(interface) = explicit_interface {
            if self.language_version() >= LanguageVersion::CSharp8 {
                let outer = self.replace_current_type(Some(enclosing.clone()));
                let mut ty = self.canonicalize(&bind_type(interface));
                self.replace_current_type(outer);
                expand_aliases(&mut ty);
                format!("{ty}.Item").into_boxed_str()
            } else {
                Box::from("Item")
            }
        } else {
            self.caller_indexer_name(enclosing, attributes)
        };
        if let Some(unit) = self.model.caller_units.get_mut(self.source_unit) {
            unit.record(*span, attributes, &name);
        }
    }

    fn caller_indexer_name(
        &mut self,
        enclosing: &TypeSymbol,
        sections: &[AttributeSection],
    ) -> Box<str> {
        let class = super::super::qualified_type_symbol(
            "System.Runtime.CompilerServices",
            "IndexerNameAttribute",
        );
        for section in sections {
            if !matches!(section.target.as_deref(), None | Some("property")) {
                continue;
            }
            for attribute in &section.attributes {
                if let Some(bound) = self.bind_attribute(Some(enclosing), attribute)
                    && bound.class == class
                    && let [AttributeValue::Constant(Literal::String(units))] =
                        bound.fixed.as_slice()
                    && let Ok(value) = String::from_utf16(units)
                {
                    return value.into_boxed_str();
                }
            }
        }
        Box::from("Item")
    }
}

fn expand_aliases(ty: &mut TypeSymbol) {
    match ty {
        TypeSymbol::Special(special) => {
            let (namespace, name) = special.full_name();
            *ty = super::super::qualified_type_symbol(namespace, name);
        }
        TypeSymbol::Instantiation { arguments, .. } => {
            for argument in arguments.iter_mut() {
                expand_aliases(argument);
            }
        }
        TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element) => expand_aliases(element),
        _ => {}
    }
}
