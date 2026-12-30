//! Specialize the class library's Activator templates for a single closed T.
//! Resolve T in the calling module before lowering the template in the core
//! library. Only the template's Object constructor or its message changes.

use super::*;
use crate::cil::TypeInitThunk;
use crate::generics::{BodyOwner, spell_sig};

#[derive(Clone)]
pub(super) enum Substitution {
    Constructor { token: Token, ctor: Constructor },
    Message(Box<[u16]>),
}

#[derive(Clone)]
pub(super) struct Constructor {
    pub target: CallTarget,
    pub initializer: Option<TypeInitThunk>,
    pub value_type: Option<MirType>,
    pub layout: Option<ReferenceLayout>,
}

enum Action {
    Zero,
    Construct(Constructor),
    Refuse(&'static str, String),
}

impl<'a> MetadataResolver<'a> {
    pub(super) fn activation_constructor(&self, operand: &Operand) -> Option<&Constructor> {
        let Substitution::Constructor { token, ctor } = self.activation.as_deref()? else {
            return None;
        };
        matches!(operand, Operand::Token(t) if t == token).then_some(ctor)
    }

    /// The returned method belongs to the core library. None denotes the
    /// zero of the caller's slot, with no method or template to execute.
    pub(crate) fn activation_template(
        &mut self,
        caller: &Self,
        argument: &SigType,
    ) -> Option<(MirType, Option<Method<'a>>)> {
        let mut slot = caller.slot_type(argument)?;
        let mut action = caller.activation_action(argument, slot)?;
        if matches!(action, Action::Zero) {
            return Some((slot, None));
        }
        // T was resolved entirely by the caller. Preserve its rows through
        // rebase_identities, including the result of a struct constructor.
        if self.reference_owner.is_some() {
            if let MirType::ValueType { handle, .. } = &mut slot {
                handle.0 |= ARGUMENT_WORLD_BIT;
            }
            if let Action::Construct(ctor) = &mut action {
                if let Some(layout) = &mut ctor.layout {
                    layout.handle.0 |= ARGUMENT_WORLD_BIT;
                } else {
                    ctor.value_type = Some(slot);
                }
            }
        }
        let templates = self.assembly.find_type("System", "Activator")?;
        let template = |name: &str| {
            templates.methods().find(|m| {
                m.is_static()
                    && m.name() == Some(name)
                    && m.signature()
                        .is_some_and(|s| s.parameters.is_empty() && s.return_type == SigType::Object)
            })
        };
        let (method, substitution) = match action {
            Action::Construct(ctor) => {
                let method = template("Construct")?;
                let object = self.assembly.find_type("System", "Object")?;
                let token = object.methods().find(parameterless_constructor)?.token();
                let body = method.body()?;
                if body
                    .code
                    .iter()
                    .filter(|i| {
                        i.opcode == Opcode::Newobj && matches!(i.operand, Operand::Token(t) if t == token)
                    })
                    .count()
                    != 1
                {
                    return None;
                }
                (method, Substitution::Constructor { token, ctor })
            }
            Action::Refuse(name, message) => {
                let method = template(name)?;
                if method
                    .body()?
                    .code
                    .iter()
                    .filter(|i| i.opcode == Opcode::Ldstr)
                    .count()
                    != 1
                {
                    return None;
                }
                (method, Substitution::Message(message.encode_utf16().collect()))
            }
            Action::Zero => return None,
        };
        self.activation = Some(Box::new(substitution));
        Some((slot, Some(method)))
    }

    fn activation_action(&self, ty: &SigType, slot: MirType) -> Option<Action> {
        let name = spell_sig(self.assembly, ty)?;
        let refuse = |template, reason: &str| {
            Some(Action::Refuse(
                template,
                alloc::format!("Cannot dynamically create an instance of type '{name}'. Reason: {reason}"),
            ))
        };
        let (ordinal, owner, td) = match ty {
            SigType::Class(t) | SigType::ValueType(t) => self.type_home(self.assembly, *t)?,
            SigType::GenericInst { definition, .. } => match **definition {
                SigType::Class(t) | SigType::ValueType(t) => self.type_home(self.assembly, t)?,
                _ => return None,
            },
            SigType::Object => {
                let (ordinal, core) = self.exception_owner()?;
                (ordinal, core, core.find_type("System", "Object")?)
            }
            SigType::String => return refuse("Refuse", "Uninitialized Strings cannot be created."),
            SigType::SzArray(_) | SigType::Array { .. } => return refuse("Refuse", "Type is not supported."),
            _ if primitive_sig_name(ty).is_some() => return Some(Action::Zero),
            _ => return None,
        };
        if td.is_interface() {
            return refuse("Refuse", "Cannot create an instance of an interface.");
        }
        if td.is_abstract() {
            return refuse("Refuse", "Cannot create an abstract class.");
        }
        if td.is_delegate() {
            return refuse("RefuseDelegate", "Type is not supported.");
        }
        let constructor = td.methods().find(parameterless_constructor);
        // MemberAccessMask and Public, ECMA-335 II.23.1.10.
        let Some(ctor) = constructor.as_ref().filter(|m| m.flags() & 7 == 6) else {
            if td.is_value_type() {
                return Some(Action::Zero);
            }
            if constructor.is_some() {
                return Some(Action::Refuse(
                    "Refuse",
                    alloc::format!("No parameterless constructor defined for type '{name}'."),
                ));
            }
            return refuse("Refuse", "No parameterless constructor defined.");
        };
        let value = td.is_value_type();
        let (target, layout, initializer) = if matches!(ty, SigType::GenericInst { .. }) {
            let home = match ordinal {
                Some(n) => BodyOwner::Reference(u8::try_from(n).ok()?),
                None => BodyOwner::Own,
            };
            let body = self.mono.bodies().iter().find(|b| {
                &*b.instantiation == name && b.owner == home && b.rid == ctor.rid() && !b.declaration_only
            })?;
            let layout = if value {
                None
            } else {
                Some(self.instantiated_reference_layout_named(&name, body.spec)?)
            };
            (
                CallTarget::Internal(body.index),
                layout,
                self.closed_type_init_thunk(&name),
            )
        } else {
            let mut layout = if value {
                None
            } else {
                Some(self.reference_layout_of(owner, td)?)
            };
            if let Some(n) = ordinal {
                if let Some(layout) = &mut layout {
                    layout.handle = reference_handle(n, td.token().0);
                }
                let symbol = reference_method_symbol(owner, &symbol_type_name(owner, td.token()), ctor);
                let init = cross_assembly_type_init(owner, &td).map(|(_, name)| TypeInitThunk::Extern(name));
                (CallTarget::External(symbol.into()), layout, init)
            } else {
                let init =
                    self.type_init_thunk(&Operand::Token(ctor.token()), crate::cil::InitTrigger::Method);
                (self.own_call_target(ctor.rid())?, layout, init)
            }
        };
        let initializer = initializer.filter(|_| !td.is_before_field_init());
        Some(Action::Construct(Constructor {
            target,
            initializer,
            layout,
            value_type: value.then_some(slot),
        }))
    }
}

fn parameterless_constructor(method: &Method<'_>) -> bool {
    method.name() == Some(".ctor")
        && !method.is_static()
        && method
            .signature()
            .is_some_and(|s| s.has_this && s.parameters.is_empty())
}
