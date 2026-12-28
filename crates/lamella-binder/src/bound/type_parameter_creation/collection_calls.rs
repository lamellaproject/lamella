//! Bind each element as a call to the selected Add method (C# 3.0 spec
//! 7.5.10.3, Collection initializers).

use super::*;
use crate::symbols::ObsoleteTarget;
use alloc::borrow::Cow;

struct AddDeclaration<'a> {
    owner: Cow<'a, TypeSymbol>,
    info: Cow<'a, TypeInfo>,
    index: usize,
}

impl Binder {
    // Use separate effects when a call can disappear along with its receiver
    // and arguments (C# 3.0 spec 17.4.2.1, Conditional methods), or the
    // collection is a static call's first argument (ECMA-334 6th ed
    // 11.7.15.4, Collection initializers).
    pub(super) fn needs_add_effects(&self, initializer: &BoundInitializer) -> bool {
        match initializer {
            BoundInitializer::Object(members) => members.iter().any(|member| {
                matches!(&member.value, BoundMemberInitializerValue::Nested(inner)
                    if self.needs_add_effects(inner))
            }),
            BoundInitializer::Collection(elements) => elements.iter().any(|element| {
                element
                    .add
                    .as_ref()
                    .is_some_and(|add| add.is_static || self.omits_add(add))
            }),
        }
    }

    fn omits_add(&self, add: &MethodReference) -> bool {
        if let Some(omitted) = self.partial_call_omitted(add) { return omitted; }
        let Some(slot) = self.add_declaration(add) else {
            return self.conditions_omit_call(&self.introducing_conditional(add));
        };
        self.conditions_omit_call(&slot.info.methods[slot.index].conditional)
    }

    // The element uses the method even if its call will be omitted
    // (C# 3.0 spec 17.4.3, The Obsolete attribute). Name the declaration
    // that introduced the slot (ECMA-334 2nd ed 17.5.4, Override methods).
    pub(in crate::bound) fn check_obsolete_add(&mut self, add: &MethodReference, span: Span) {
        let Some(slot) = self.add_declaration(add) else {
            return;
        };
        let key = ObsoleteTarget::Method(slot.index);
        let Some((_, value)) = slot.info.obsolete.iter().find(|(target, _)| *target == key) else {
            return;
        };
        let method = &slot.info.methods[slot.index];
        let member = qualified_method_with_modes(&slot.owner, &method.name, method);
        let message = value.message.clone();
        let error =
            value.error && (message.is_some() || self.language_version < LanguageVersion::CSharp8);
        self.report_obsolete_diagnostic(
            DiagnosticKind::ObsoleteCollectionAdd {
                member,
                message,
                error,
            },
            span,
        );
    }

    // In Bag<int>, Add(T) and Add(int) can have the same parameter
    // types. Find the selected method before substitution. An override
    // inherits the condition of the original slot (C# 3.0 spec 17.4.2.1,
    // Conditional methods), even if its type parameter names differ.
    fn add_declaration<'a>(&'a self, add: &'a MethodReference) -> Option<AddDeclaration<'a>> {
        let owner = &add.declaring_type;
        let info = self.type_info_of(owner)?;
        let (arity, parameters) = add
            .instantiation
            .as_deref()
            .map_or((0, &add.parameters), |open| {
                (open.type_parameters.len(), &open.parameters)
            });
        let index = if let Some(open) = &add.declaring_instantiation {
            let (definition, _) = self.model.open_declaration(owner)?;
            definition.declared_method_index(&add.name, arity, &open.parameters)?
        } else {
            info.declared_method_index(&add.name, arity, parameters)?
        };
        let method = info.methods.get(index)?;
        if !method.is_override {
            return Some(AddDeclaration {
                owner: Cow::Borrowed(owner),
                info,
                index,
            });
        }
        let modes: Vec<_> = method.signature_parameter_modes().collect();
        for (declaring, base) in self.model.base_class_chain(owner).resolved().skip(1) {
            if let Some(index) = base.methods.iter().position(|candidate| {
                !candidate.is_override
                    && Self::method_matches_signature(
                        candidate,
                        &method.name,
                        &method.parameters,
                        &modes,
                        &method.type_parameters,
                    )
            }) {
                return Some(AddDeclaration {
                    owner: Cow::Owned(declaring),
                    info: base,
                    index,
                });
            }
        }
        None
    }

    pub(super) fn collection_call_effect(
        &self,
        receiver: &BoundExpr,
        add: MethodReference,
        mut arguments: Vec<BoundExpr>,
    ) -> BoundExpr {
        let omitted = self.omits_add(&add);
        let call = if add.is_static {
            // Convert the actual storage on every use. A reference receiver
            // can change a struct in place (ECMA-334 7th ed 15.6.10,
            // Extension methods).
            arguments.insert(0, self.convert(receiver.clone(), &add.parameters[0]));
            let owner = BoundExpr {
                kind: BoundExprKind::TypeReference(add.declaring_type.clone()),
                ty: add.declaring_type.clone(),
            };
            parameter_initializer_call(&owner, add, arguments)
        } else {
            parameter_initializer_call(receiver, add, arguments)
        };
        if omitted {
            self.omitted_invocation(call)
        } else {
            call
        }
    }
}
