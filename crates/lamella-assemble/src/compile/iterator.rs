//! Keeps the original method in its declaring type's method list. The
//! enumerator and the body that constructs it can then be emitted together.

use super::*;
use crate::EmitError;
use crate::iterlower::{BOOL, DISPOSING, IteratorMachine, iterator_forwarder, lower_iterator};
use lamella_binder::symbols::TypeParameterConstraints;

#[derive(Debug)]
pub(crate) struct PendingIterator {
    stub: Token,
    enclosing: TypeSymbol,
    result: TypeSymbol,
    params: Vec<(Box<str>, TypeSymbol)>,
    is_static: bool,
    flags: u16,
    machine: IteratorMachine,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn queue_iterator(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method_parameters: &[Box<str>],
    method_constraints: &[TypeParameterConstraints],
    name: &str,
    result: &TypeSymbol,
    params: &[(Box<str>, TypeSymbol)],
    is_static: bool,
    body: BoundStmt,
    flags: u16,
    sites: Vec<crate::lambdalower::LoweredLambda>,
    display: Option<crate::lambdalower::DisplayClass>,
    structs: Vec<crate::lambdalower::DisplayClass>,
) -> Result<Token, EmitError> {
    // The iterator needs the closure members before its body can refer
    // to them. Queue only those members here. The code that allocates
    // the display stays in the body so each traversal gets its own.
    if !sites.is_empty() || display.is_some() || !structs.is_empty() {
        tokens.pending_lambdas.push(PendingLambda {
            stub_token: None,
            body: BoundStmt {
                kind: lamella_binder::BoundStmtKind::Block(Vec::new()),
                span: body.span,
            },
            sites,
            display,
            structs,
            prologue: None,
            enclosing: enclosing.clone(),
            name: Box::from(name),
            params: params.to_vec(),
            byref_flags: Vec::new(),
            return_symbol: result.clone(),
            is_static,
            flags,
        });
    }
    let index = tokens.next_iterator_index(enclosing);
    let parameters = params.to_vec();
    let mut constraints = declared_constraints(binder, enclosing);
    constraints.extend_from_slice(method_constraints);
    let class_name =
        lamella_binder::metadata_type_name(&format!("<{name}>i__{index}"), method_parameters.len());
    let receiver = (!is_static).then(|| self_type_symbol(tokens, enclosing));
    let machine = lower_iterator(
        binder,
        class_name.into(),
        enclosing,
        method_parameters,
        constraints,
        result,
        receiver.as_ref(),
        &parameters,
        body,
    )?;
    let types = parameters
        .iter()
        .map(|(_, ty)| type_sig(tokens, ty))
        .collect::<Result<Vec<_>, _>>()?;
    let return_type = type_sig(tokens, result)?;
    let return_type = apply_return_modifiers(image, tokens, return_type)?;
    let signature = if method_parameters.is_empty() {
        method_signature(!is_static, &types, &return_type)
    } else {
        generic_method_signature(
            !is_static,
            method_parameters.len() as u32,
            &types,
            &return_type,
        )
    };
    let implementation = IL_MANAGED | core::mem::take(&mut tokens.next_impl_flags);
    let stub = image.add_method_deferred_body(
        name,
        &signature,
        flags,
        implementation,
        &by_value_parameter_names(&parameters),
    );
    emit_generic_parameters(image, tokens, stub, method_parameters, method_constraints);
    tokens.pending_iterators.push(PendingIterator {
        stub,
        enclosing: enclosing.clone(),
        result: result.clone(),
        params: params.to_vec(),
        is_static,
        flags,
        machine,
    });
    Ok(stub)
}

/// The closure pass allocates the local function's method and rewrites
/// its captures. Keep that method as the entry point and save its receiver
/// so the iterator can reach the same captured variables as the caller.
pub(super) fn queue_local_iterator(
    binder: &Binder,
    tokens: &mut Tokens,
    home: &TypeSymbol,
    stub: Token,
    site: &crate::lambdalower::LoweredLambda,
    params: Vec<(Box<str>, TypeSymbol)>,
    flags: u16,
) -> Result<(), EmitError> {
    debug_assert_eq!(params.len(), site.parameters.len());
    let index = tokens.next_iterator_index(home);
    let receiver = (!site.is_static()).then(|| self_type_symbol(tokens, home));
    let machine = lower_iterator(
        binder,
        format!("<{}>i__{index}", site.method_name).into(),
        home,
        &[],
        declared_constraints(binder, home),
        &site.return_type,
        receiver.as_ref(),
        &site.parameters,
        site.body.clone(),
    )?;
    tokens.pending_iterators.push(PendingIterator {
        stub,
        enclosing: home.clone(),
        result: site.return_type.clone(),
        params,
        is_static: site.is_static(),
        flags,
        machine,
    });
    Ok(())
}

pub(super) fn emit_pending_iterators(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
) -> Result<(), EmitError> {
    for pending in core::mem::take(&mut tokens.pending_iterators) {
        let machine = &pending.machine;
        let parent = tokens
            .type_token(&pending.enclosing)
            .ok_or(EmitError::Unsupported("an iterator with no enclosing type"))?;
        let base = system_base(image, tokens, "Object");
        let class = image.add_type("", &machine.name, base, 0x0003 | TYPE_SEALED);
        tokens.insert_type(&machine.symbol, class);
        image.add_nested_class(class, parent);
        let mut emitter = IteratorEmitter {
            image,
            binder,
            tokens,
            class,
            machine,
        };
        emitter.emit_iterator_class()?;
        emit_bound_body_into(
            pending.stub,
            image,
            tokens,
            &pending.enclosing,
            "<iterator stub>",
            &pending.result,
            &pending.params,
            &[],
            &machine.stub,
            pending.is_static,
            pending.flags,
            None,
            None,
        )?;
    }
    Ok(())
}

struct IteratorEmitter<'a> {
    image: &'a mut ImageBuilder,
    binder: &'a Binder,
    tokens: &'a mut Tokens,
    class: Token,
    machine: &'a IteratorMachine,
}

impl IteratorEmitter<'_> {
    fn emit_iterator_generic_rows(&mut self) -> Result<Option<Token>, EmitError> {
        let instance = &self.machine.instance;
        let TypeSymbol::Instantiation {
            definition,
            arguments,
        } = instance
        else {
            return Ok(None);
        };
        let mut names = Vec::new();
        for argument in arguments {
            let TypeSymbol::Parameter(parameter) = argument else {
                return Err(EmitError::Unsupported(
                    "an iterator class with a closed argument",
                ));
            };
            names.push(parameter.name.clone());
            // The body can use any slot as an instruction operand, even
            // one that appears in no constraint or parameter signature.
            constraint_type_token(self.image, self.tokens, argument);
        }
        emit_generic_parameters(
            self.image,
            self.tokens,
            self.class,
            &names,
            &self.machine.constraints,
        );
        let parent = mint_type_spec(instance, definition, arguments, self.image, self.tokens)
            .ok_or(EmitError::Unsupported(
                "an iterator class without a type specification",
            ))?;
        Ok(Some(parent))
    }

    fn emit_iterator_class(&mut self) -> Result<(), EmitError> {
        let parent = self.emit_iterator_generic_rows()?;
        let machine = self.machine;
        let owner = &machine.symbol;
        for (name, ty) in &machine.fields {
            mint_signature_type(self.binder, ty, self.image, self.tokens)?;
            let signature = field_signature(&type_sig(self.tokens, ty)?);
            let token = self.image.add_field(name, &signature, FIELD_PRIVATE);
            let reference = match parent {
                Some(parent) => self.image.member_ref(parent, name, &signature),
                None => token,
            };
            self.tokens.insert_field(&machine.instance, name, reference);
        }
        let prologue = ConstructorPrologue {
            ctor: object_base_ctor(self.image, self.tokens),
            span: None,
            arguments: Vec::new(),
            spilled: Vec::new(),
            leading_body: 0,
            zero_initialize: None,
        };
        let parameters: Vec<_> = machine
            .constructor_parameters
            .iter()
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect();
        let ctor = emit_bound_body(
            self.image,
            self.tokens,
            owner,
            &[],
            &[],
            ".ctor",
            &TypeSymbol::Special(SpecialType::Void),
            &parameters,
            &[],
            &machine.constructor,
            false,
            false,
            ctor_flags(&[Modifier::Public]),
            Some(&prologue),
            None,
        )?;
        self.tokens
            .insert_method(owner, ".ctor", &param_symbols(&parameters), ctor);

        let advance = emit_bound_body(
            self.image,
            self.tokens,
            owner,
            &[],
            &[],
            "Advance",
            &BOOL,
            &[(DISPOSING.into(), BOOL)],
            &[],
            &machine.advance,
            false,
            false,
            METHOD_PRIVATE | METHOD_HIDEBYSIG,
            None,
            None,
        )?;
        self.tokens
            .insert_method(owner, "Advance", &[BOOL], advance);
        self.emit_interface_members()
    }

    fn add_iterator_interface(&mut self, interface: &TypeSymbol) -> Result<(), EmitError> {
        mint_named_type_token(interface, self.image, self.tokens);
        let token = self
            .tokens
            .instruction_type_token(interface)
            .ok_or(EmitError::Unsupported(
                "an iterator interface without a metadata token",
            ))?;
        self.image.add_interface_impl(self.class, token);
        Ok(())
    }

    fn iterator_interfaces(&mut self, name: &str) -> Result<[TypeSymbol; 2], EmitError> {
        let typed = TypeSymbol::Instantiation {
            definition: [
                "System".into(),
                "Collections".into(),
                "Generic".into(),
                name.into(),
            ]
            .into(),
            arguments: [self.machine.element.clone()].into(),
        };
        let plain = named_symbol("System.Collections", name);
        self.add_iterator_interface(&typed)?;
        self.add_iterator_interface(&plain)?;
        Ok([typed, plain])
    }

    /// Both enumerator interfaces use the same state and value, even when
    /// the source returns the nongeneric interface (ECMA-334 4th ed 26.2,
    /// Enumerator objects).
    fn emit_interface_members(&mut self) -> Result<(), EmitError> {
        let machine = self.machine;
        let [typed, plain] = self.iterator_interfaces("IEnumerator")?;
        let disposable = named_symbol("System", "IDisposable");
        self.add_iterator_interface(&disposable)?;

        let void = TypeSymbol::Special(SpecialType::Void);
        self.emit_iterator_override(&plain, "MoveNext", &BOOL, &machine.move_next)?;
        self.emit_iterator_override(&plain, "Reset", &void, &machine.reset)?;
        self.emit_iterator_override(&disposable, "Dispose", &void, &machine.dispose)?;
        let first = self.emit_iterator_property(&typed, &machine.element, &machine.current)?;
        self.emit_iterator_property(
            &plain,
            &TypeSymbol::Special(SpecialType::Object),
            &machine.object_current,
        )?;
        self.image.add_property_map(self.class, first);
        if let Some(body) = &machine.get_enumerator {
            // Route the nongeneric request through the typed implementation
            // (ECMA-334 4th ed 26.3.1, The GetEnumerator method).
            let [sequence, untyped] = self.iterator_interfaces("IEnumerable")?;
            let method = self.emit_iterator_override(&sequence, "GetEnumerator", &typed, body)?;
            let name = format!("{sequence}.GetEnumerator");
            self.tokens
                .insert_method(&machine.symbol, &name, &[], method);
            let forward = iterator_forwarder(&machine.instance, &name, &typed, body.span);
            self.emit_iterator_override(&untyped, "GetEnumerator", &plain, &forward)?;
        }
        Ok(())
    }

    fn emit_iterator_property(
        &mut self,
        interface: &TypeSymbol,
        result: &TypeSymbol,
        body: &BoundStmt,
    ) -> Result<Token, EmitError> {
        let signature = property_signature(true, &[], &type_sig(self.tokens, result)?);
        let property = self
            .image
            .add_property(&format!("{interface}.Current"), &signature, 0);
        let getter = self.emit_iterator_override(interface, "get_Current", result, body)?;
        self.image
            .add_method_semantics(SEMANTICS_GETTER, getter, property);
        Ok(property)
    }

    fn emit_iterator_override(
        &mut self,
        interface: &TypeSymbol,
        slot: &str,
        result: &TypeSymbol,
        body: &BoundStmt,
    ) -> Result<Token, EmitError> {
        let owner = &self.machine.symbol;
        let name = format!("{interface}.{slot}");
        let mut flags =
            METHOD_PRIVATE | METHOD_HIDEBYSIG | METHOD_VIRTUAL | METHOD_FINAL | METHOD_NEWSLOT;
        if slot == "get_Current" {
            flags |= SPECIAL_NAME;
        }
        let method = emit_bound_body(
            self.image,
            self.tokens,
            owner,
            &[],
            &[],
            &name,
            result,
            &[],
            &[],
            body,
            false,
            false,
            flags,
            None,
            None,
        )?;
        emit_interface_override(
            self.image,
            self.binder,
            self.tokens,
            owner,
            interface,
            slot,
            &[],
            &[],
            result,
            None,
            method,
        )?;
        Ok(method)
    }
}
