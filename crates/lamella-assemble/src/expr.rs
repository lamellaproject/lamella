//! Lowering a bound expression to CIL (ECMA-335 1st ed, Partition III).

use crate::frame::{Frame, Slot};
use crate::tokens::Tokens;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_binder::{
    BoundExpr, BoundExprKind, BoundInitializer, BoundInitializerTarget, BoundMemberInitializer,
    BoundMemberInitializerValue, BoundSwitchArm, ConversionKind, FieldReference, MethodReference,
    SpecialType,
    TypeSymbol,
};
use lamella_cil::{Instruction, Opcode, Operand};
use lamella_syntax::ast::{BinaryOperator, Literal, PostfixOperator, UnaryOperator};
use lamella_token::Token;

mod deconstruction;
pub(crate) mod conditional_reference;
pub(crate) mod receiver;

/// Why an expression could not be lowered to CIL yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitError {
    /// A construct the emitter does not handle yet, with a short reason.
    Unsupported(&'static str),
    /// [`EmitError::Unsupported`] with the containing method named, so a compilation
    /// large enough that the reason alone cannot locate the construct still points at it.
    UnsupportedIn {
        /// The unhandled construct.
        reason: &'static str,
        /// The method whose body carries it.
        method: alloc::string::String,
    },
    /// A `MethodDef` row was written somewhere other than the row its member was numbered for.
    /// Every method is numbered before any body is written, and a call names its target by that
    /// number, so an image built past this would run a different method from the one a call was
    /// written against. A fault in the compiler, never in the program.
    MethodRowMismatch {
        /// The 1-based `MethodDef` row.
        row: u32,
        /// The member numbered for the row, as `Type.Name`, or empty when none was.
        numbered: alloc::string::String,
        /// The name the row was written with, or empty when none was written.
        written: alloc::string::String,
    },
}

impl core::fmt::Display for EmitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EmitError::Unsupported(reason) => f.write_str(reason),
            EmitError::UnsupportedIn { reason, method } => {
                write!(f, "{reason} (in method '{method}')")
            }
            EmitError::MethodRowMismatch {
                row,
                numbered,
                written,
            } => {
                let either = |text: &str, absent: &'static str| -> alloc::string::String {
                    if text.is_empty() {
                        alloc::string::String::from(absent)
                    } else {
                        alloc::format!("'{text}'")
                    }
                };
                write!(
                    f,
                    "method row {row} was numbered for {} but written for {}, so a call naming that \
                     row would run another method",
                    either(numbered, "no member"),
                    either(written, "nothing"),
                )
            }
        }
    }
}

impl EmitError {
    /// What a driver should say BEFORE the message: an unsupported construct is a gap in what the
    /// compiler builds, and a row mismatch is a fault in the compiler, and the two read alike
    /// without it.
    #[must_use]
    pub fn headline(&self) -> &'static str {
        match self {
            EmitError::Unsupported(_) | EmitError::UnsupportedIn { .. } => {
                "this construct is not yet supported by lcsc"
            }
            EmitError::MethodRowMismatch { .. } => "internal compiler error in lcsc",
        }
    }

    /// This error carrying the containing method's name; an error already attributed
    /// to a method keeps its original site.
    #[must_use]
    pub fn in_method(self, method: &str) -> EmitError {
        match self {
            EmitError::Unsupported(reason) => EmitError::UnsupportedIn {
                reason,
                method: alloc::string::String::from(method),
            },
            other => other,
        }
    }
}

/// The `__arglist` marker pseudo-parameter that KEYS a vararg member in the token
/// table: appended after the fixed parameters on the DEF key, and followed by the
/// extra argument types on a non-empty call-site key. It mirrors the binder's marker
/// type; user code cannot spell it (`__arglist` lexes as a keyword under the knob).
pub(crate) fn arglist_marker_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("__arglist")].into())
}

/// Splits a bound argument list at its trailing `__arglist(...)` pack: `(fixed,
/// Some(extras))` for a vararg call site, `(all, None)` otherwise.
pub(crate) fn split_vararg_arguments(
    arguments: &[BoundExpr],
) -> (&[BoundExpr], Option<&[BoundExpr]>) {
    if let Some((last, fixed)) = arguments.split_last() {
        if let BoundExprKind::ArgListLiteral(extras) = &last.kind {
            return (fixed, Some(extras));
        }
    }
    (arguments, None)
}

/// A variable argument's type as the call-site signature records it: its static type,
/// with the null literal folded to `object` (`ELEMENT_TYPE_OBJECT`, `0x1C`) -- the literal has
/// no type of its own and the signature must record one a callee can bind against -- and a
/// `ref`/`out` element as a byref of its referent.
pub(crate) fn vararg_extra_symbol(extra: &BoundExpr) -> TypeSymbol {
    if matches!(extra.kind, BoundExprKind::Ref { .. }) {
        return TypeSymbol::ByRef(Box::new(extra.ty.clone()));
    }
    if matches!(extra.ty, TypeSymbol::Special(SpecialType::Null)) {
        return TypeSymbol::Special(SpecialType::Object);
    }
    extra.ty.clone()
}

/// The token-table key for a vararg CALL SITE: the fixed parameters, the `__arglist`
/// marker, then each extra argument's signature type. An EMPTY `__arglist()` yields
/// exactly the DEF key (fixed + marker), so it resolves to the MethodDef token -- the
/// same lowering csc uses.
pub(crate) fn vararg_lookup_params(
    fixed: &[TypeSymbol],
    extras: &[BoundExpr],
) -> Vec<TypeSymbol> {
    let mut params = fixed.to_vec();
    params.push(arglist_marker_symbol());
    params.extend(extras.iter().map(vararg_extra_symbol));
    params
}

/// The marker pseudo-parameter that separates a generic CALL SITE's key from its definition's,
/// exactly as [`arglist_marker_symbol`] does for a vararg site. Not a spellable type: a C#
/// identifier cannot contain `<`.
fn method_instantiation_marker_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("<instantiation>")].into())
}

/// The token-table key for a generic CALL SITE: the definition's OPEN parameters, the marker,
/// then the type arguments the site named.
///
/// **THE TYPE ARGUMENTS MUST BE IN THE KEY, AND THE SUBSTITUTED PARAMETERS ARE NOT A
/// SUBSTITUTE FOR THEM.** A generic method need not mention its own type parameter in its
/// signature -- `T Make<T>(int seed)` closes to `Make(int)` for EVERY `T` -- so keying a site by
/// what it resolved to would give `Make<int>(0)` and `Make<string>(0)` one row, one `MethodSpec`,
/// and whichever argument was minted first. That is the same collapse a shared `TypeSpec` would
/// be, reached through the method table instead of the type one.
///
/// The OPEN parameters lead rather than the closed ones so that a site key can never coincide
/// with another method's DEF key (which has no marker) or a vararg site's (whose marker differs).
pub(crate) fn generic_site_lookup_params(
    open_parameters: &[TypeSymbol],
    type_arguments: &[TypeSymbol],
) -> Vec<TypeSymbol> {
    let mut params = open_parameters.to_vec();
    params.push(method_instantiation_marker_symbol());
    params.extend(type_arguments.iter().cloned());
    params
}

/// The parameters that name a generic method's DEFINITION in the token table: the open signature
/// the binder recorded for the member it resolved, which also spells the declaring type's
/// parameters when the method was named through an instantiated generic type.
///
/// Two methods of one generic type can read alike once its arguments are substituted: through
/// `BP<int>`, `M<T>(X x, T tag)` and `M<T>(int n, T tag)` of `class BP<X>` are both
/// `M<T>(int, T)`, and both remain members (ECMA-334 4th ed 25.5.4, 5th ed 15.3.3, 6th ed 14.3.3,
/// 7th ed 15.3.3). Keyed by the parameters closed over the type, a call to one would name the
/// `MethodSpec` row (ECMA-335 6th ed II.22.29) minted for the other; the definitions' own
/// parameters, `(X, T)` and `(int, T)`, keep them apart.
pub(crate) fn generic_definition_parameters<'a>(
    method: &'a lamella_binder::MethodReference,
    instantiation: &'a lamella_binder::MethodInstantiation,
) -> &'a [TypeSymbol] {
    match method.declaring_instantiation.as_deref() {
        Some(declaring) => &declaring.parameters,
        None => &instantiation.parameters,
    }
}

/// The token-table key of the member that `method` names: the call-site key when the binder keyed
/// the reference by the member's declaration or by a generic method's type arguments, and the
/// parameter types otherwise. Every lookup of such a reference goes through this, so two members of
/// a constructed type whose parameter types read alike keep two tokens.
pub(crate) fn reference_lookup_params(method: &lamella_binder::MethodReference) -> Vec<TypeSymbol> {
    match method.instantiation.as_deref() {
        Some(instantiation) => generic_site_lookup_params(
            generic_definition_parameters(method, instantiation),
            &instantiation.arguments,
        ),
        None => method.parameters.clone(),
    }
}

/// Lowers `expr` to CIL, appending the instructions that leave its value on the
/// evaluation stack. `frame` resolves variable names to slots, `tokens` resolves a
/// called method or accessed field to its token.
pub fn emit_expression(
    expr: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some(result) = crate::method::reference_assignment::reassignment(expr) { return crate::method::reference_assignment::emit_reassignment_result(result, frame, tokens, out); }
    match &expr.kind {
        BoundExprKind::PatternTest(test) => emit_pattern_test(test, frame, tokens, out),
        BoundExprKind::OmittedCall(_) => crate::method::emit_statement_expression(expr, frame, tokens, out),
        BoundExprKind::Literal(literal) => emit_literal(literal, &expr.ty, tokens, out),
        BoundExprKind::Local(name) => emit_local(name, frame, tokens, out),
        BoundExprKind::Sequence { spilled, value } => {
            open_sequence(spilled, Some(value), frame, tokens, out)?;
            let result = emit_expression(value, frame, tokens, out);
            frame.close_temp_scope();
            result
        }
        BoundExprKind::Temp(index) => {
            let slot = frame
                .temp_slot(*index)
                .ok_or(EmitError::Unsupported("a Temp outside its Sequence"))?;
            out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
            Ok(())
        }
        BoundExprKind::Binary { .. } if concat_call(expr, &tokens.constant_model).is_some() => {
            emit_concat(expr, frame, tokens, out)
        }
        BoundExprKind::Binary {
            operator,
            left,
            right,
            checked,
        } => match operator {
            BinaryOperator::LogicalAnd => {
                emit_short_circuit(left, right, false, frame, tokens, out)
            }
            BinaryOperator::LogicalOr => emit_short_circuit(left, right, true, frame, tokens, out),
            _ => {
                if emit_pointer_arithmetic(*operator, left, right, frame, tokens, out)? {
                    return Ok(());
                }
                let reference_equality =
                    matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual);
                emit_expression(left, frame, tokens, out)?;
                if reference_equality {
                    box_type_parameter(&left.ty, tokens, out)?;
                }
                let right_start = out.len();
                emit_expression(right, frame, tokens, out)?;
                if reference_equality {
                    box_type_parameter(&right.ty, tokens, out)?;
                }
                let is_string =
                    |ty: &TypeSymbol| matches!(ty, TypeSymbol::Special(SpecialType::String));
                if matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual)
                    && is_string(&left.ty)
                    && is_string(&right.ty)
                {
                    emit_string_equality(*operator == BinaryOperator::NotEqual, tokens, out)
                } else {
                    let operand_ty = if tokens.is_enum(&right.ty) && !tokens.is_enum(&left.ty) {
                        &right.ty
                    } else {
                        &left.ty
                    };
                    emit_binary(*operator, operand_ty, *checked, right_start, tokens, out)
                }
            }
        },
        BoundExprKind::Unary {
            operator: operator @ (UnaryOperator::PreIncrement | UnaryOperator::PreDecrement),
            operand,
            checked,
        } => emit_step_expression(
            operand,
            None,
            false,
            *operator == UnaryOperator::PreIncrement,
            *checked,
            frame,
            tokens,
            out,
        ),
        BoundExprKind::Unary { operator, operand, checked } => {
            emit_expression(operand, frame, tokens, out)?;
            emit_unary(*operator, out)?;
            // Enum complement returns the underlying width (ECMA-334 editions 2/4, 14.6.4).
            // For sub-int enums, `not` flips a promoted 32-bit stack value; narrowing prevents
            // its complemented high bits from leaking into the narrow unsigned result.
            // Editions 1/2 retain the checked context; edition 4 requires unchecked narrowing.
            if *operator == UnaryOperator::Complement {
                if let Some(underlying) = tokens.enum_underlying(&operand.ty) {
                    match checked_overflow_conversion(underlying, false) {
                        Some(opcode)
                            if *checked
                                && tokens.language_version.enum_complement_uses_checked_context()
                                && is_subint(underlying) =>
                        {
                            out.push(Instruction::simple(opcode));
                        }
                        _ => narrow_subint(&TypeSymbol::Special(underlying), out),
                    }
                }
            }
            Ok(())
        }
        BoundExprKind::Postfix {
            operator,
            operand,
            step,
            checked,
        } => {
            let increment = *operator == PostfixOperator::Increment;
            emit_step_expression(operand, step.as_deref(), true, increment, *checked, frame, tokens, out)
        }
        BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => {
            emit_expression(inner, frame, tokens, out)
        }
        BoundExprKind::Conversion {
            operand,
            conversion,
        } => {
            emit_expression(operand, frame, tokens, out)?;
            if matches!(conversion, ConversionKind::Boxing) {
                let token = tokens
                    .instruction_type_token(&operand.ty)
                    .ok_or(EmitError::Unsupported(
                        "boxing a value type with no metadata token",
                    ))?;
                out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
                Ok(())
            } else {
                emit_conversion(*conversion, &operand.ty, &expr.ty, out)
            }
        }
        BoundExprKind::Cast { operand, checked } => {
            emit_expression(operand, frame, tokens, out)?;
            emit_cast(&operand.ty, &expr.ty, *checked, tokens, out)
        }
        BoundExprKind::Call {
            callee,
            arguments,
            method,
        } => emit_call(method.as_ref(), callee, arguments, frame, tokens, out),
        BoundExprKind::FieldAccess {
            receiver, field, ..
        } => emit_field_load(field.as_ref(), receiver, frame, tokens, out),
        BoundExprKind::PropertyAccess {
            receiver,
            declaring_type,
            name,
            ..
        } => emit_property_load(receiver, declaring_type, name, frame, tokens, out),
        BoundExprKind::This | BoundExprKind::Base => {
            out.push(Instruction::new(Opcode::Ldarg, Operand::Variable(0)));
            if is_value_type(&expr.ty, tokens) {
                emit_load_indirect(&expr.ty, tokens, out)?;
            }
            Ok(())
        }
        BoundExprKind::BaseOf(instance) => emit_expression(instance, frame, tokens, out),
        BoundExprKind::Initialize {
            target,
            initializer,
        } => {
            let addressed = is_value_type(&target.ty, tokens);
            let mut path = Vec::new();
            if addressed {
                emit_value_type_receiver(target, frame, tokens, &mut path)?;
            } else {
                emit_expression(target, frame, tokens, &mut path)?;
            }
            let target = InitTarget {
                root: InitRoot::Path,
                steps: path,
                addressed,
            };
            emit_initializer(initializer, &target, frame, tokens, out)
        }
        BoundExprKind::ObjectCreation {
            arguments,
            constructor,
            initializer,
        } => {
            let Some(initializer) = initializer else {
                return emit_new(constructor.as_ref(), arguments, frame, tokens, out);
            };
            if is_value_type(&expr.ty, tokens) {
                let slot = frame.reserve_local(&expr.ty);
                if arguments.is_empty() {
                    let type_token = tokens.instruction_type_token(&expr.ty).ok_or(
                        EmitError::Unsupported("a value type with no metadata token for initobj"),
                    )?;
                    out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
                    out.push(Instruction::new(Opcode::Initobj, Operand::Token(type_token)));
                } else {
                    let Some(constructor) = constructor.as_ref() else {
                        return Err(EmitError::Unsupported(
                            "an object creation that did not resolve",
                        ));
                    };
                    out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
                    let token =
                        emit_constructor_arguments(constructor, arguments, frame, tokens, out)?;
                    out.push(Instruction::new(Opcode::Call, Operand::Token(token)));
                }
                emit_initializer(initializer, &InitTarget::address(slot), frame, tokens, out)?;
                out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
                return Ok(());
            }
            emit_new(constructor.as_ref(), arguments, frame, tokens, out)?;
            emit_initializer(initializer, &InitTarget::stack(), frame, tokens, out)
        }
        BoundExprKind::DelegateCreation {
            delegate_type,
            target,
            receiver,
            virtual_slot,
        } => emit_delegate_creation(
            delegate_type,
            target,
            receiver.as_deref(),
            *virtual_slot,
            frame,
            tokens,
            out,
        ),
        BoundExprKind::CachedDelegate {
            cache,
            singleton,
            target,
            delegate_type,
        } => emit_cached_delegate(cache, singleton, target, delegate_type, tokens, out),
        BoundExprKind::ArrayCreation { lengths, elements } => {
            emit_array_creation(&expr.ty, lengths, elements, frame, tokens, out)
        }
        BoundExprKind::ElementAccess { receiver, indices } => {
            emit_element_load(&expr.ty, receiver, indices, frame, tokens, out)
        }
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => emit_conditional(condition, when_true, when_false, frame, tokens, out),
        BoundExprKind::NullCoalescing { left, right } => {
            emit_null_coalescing(left, right, frame, tokens, out)
        }
        BoundExprKind::Throw(operand) => {
            emit_expression(operand, frame, tokens, out)?;
            out.push(Instruction::simple(Opcode::Throw));
            Ok(())
        }
        BoundExprKind::TypeOf(target) => emit_typeof(target, tokens, out),
        BoundExprKind::SizeOf(target) => emit_sizeof(target, tokens, out),
        BoundExprKind::DefaultValue(target) => emit_default_value(target, frame, tokens, out),
        BoundExprKind::MakeRef(operand) => emit_makeref(operand, frame, tokens, out),
        BoundExprKind::ArgListValue => {
            out.push(Instruction::simple(Opcode::Arglist));
            Ok(())
        }
        BoundExprKind::ArgListLiteral(_) => Err(EmitError::Unsupported(
            "an __arglist expression outside a call or new expression",
        )),
        BoundExprKind::RefType(reference) => emit_reftype(reference, frame, tokens, out),
        BoundExprKind::RefValue { reference, target } => {
            emit_refvalue(reference, target, frame, tokens, out)
        }
        BoundExprKind::StackAlloc {
            element,
            count,
            span_constructor: None,
            initializer,
        } => {
            emit_expression(count, frame, tokens, out)?;
            emit_sizeof(element, tokens, out)?;
            out.push(Instruction::simple(Opcode::Mul));
            out.push(Instruction::simple(Opcode::Localloc));
            emit_stackalloc_elements(element, initializer, frame, tokens, out)
        }
        BoundExprKind::StackAlloc {
            element,
            count,
            span_constructor: Some(constructor),
            initializer,
        } => emit_stackalloc_span(element, count, initializer, constructor, frame, tokens, out),
        BoundExprKind::Dereference { operand } if let Some(choice) = conditional_reference::choice(operand) => conditional_reference::emit_choice_read(choice, frame, tokens, out),
        BoundExprKind::Dereference { operand } => {
            emit_expression(operand, frame, tokens, out)?;
            let (TypeSymbol::Pointer(element) | TypeSymbol::ByRef(element)) = &operand.ty else {
                return Err(EmitError::Unsupported("dereference of a non-pointer"));
            };
            emit_load_indirect(element, tokens, out)?;
            Ok(())
        }
        BoundExprKind::AddressOf { operand } => match &operand.kind {
            BoundExprKind::This if is_value_type(&operand.ty, tokens) => emit_variable_storage(operand, frame, tokens, out).map(|_| ()),
            BoundExprKind::Dereference { operand: pointer } => {
                emit_expression(pointer, frame, tokens, out)
            }
            BoundExprKind::Local(_)
            | BoundExprKind::FieldAccess { .. }
            | BoundExprKind::ElementAccess { .. } => {
                emit_variable_storage(operand, frame, tokens, out).map(|_| ())
            }
            _ => Err(EmitError::Unsupported(
                "address-of a non-addressable expression",
            )),
        },
        BoundExprKind::SwitchExpression {
            governing,
            subject,
            arms,
            fallback,
        } => emit_switch_expression(
            governing,
            subject,
            arms,
            fallback.as_deref(),
            frame,
            tokens,
            out,
        ),
        BoundExprKind::TypeTest {
            operand,
            target,
            declares: Some(name),
            ..
        } => emit_declaration_pattern(operand, target, name, frame, tokens, out),
        BoundExprKind::TypeTest {
            operation,
            operand,
            target,
            ..
        } => {
            emit_expression(operand, frame, tokens, out)?;
            if operand.ty.is_void() {
                out.push(load_i4(0));
                return Ok(());
            }
            // isinst takes an object reference (ECMA-335 1st ed III.4.6; 4th ed III.4.6).
            // Value types need box (both editions III.4.1). Type parameters also use box,
            // which leaves reference instantiations unchanged (4th ed III.4.1).
            if boxes_to_a_reference(&operand.ty, tokens) {
                let box_token =
                    tokens
                        .instruction_type_token(&operand.ty)
                        .ok_or(EmitError::Unsupported(
                            "boxing a type-test operand with no metadata token",
                        ))?;
                out.push(Instruction::new(Opcode::Box, Operand::Token(box_token)));
            }
            let token = tokens.instruction_type_token(target).ok_or(EmitError::Unsupported(
                "a type test against a type with no metadata token",
            ))?;
            out.push(Instruction::new(Opcode::Isinst, Operand::Token(token)));
            if matches!(operation, lamella_syntax::ast::TypeTestOperation::Is) {
                out.push(Instruction::simple(Opcode::Ldnull));
                out.push(Instruction::simple(Opcode::CgtUn));
            } else if boxes_to_a_reference(target, tokens) {
                // `o as T`: `isinst !T` leaves a boxed T, and the expression's type is T
                // (ECMA-335 4th ed III.4.6 and III.4.33).
                out.push(Instruction::new(Opcode::UnboxAny, Operand::Token(token)));
            }
            Ok(())
        }
        BoundExprKind::Assignment {
            operator: lamella_syntax::ast::AssignmentOperator::Assign,
            target,
            value,
            ..
        } => match &target.kind {
            BoundExprKind::Local(name) if frame.byref(name).is_none() => {
                emit_expression(value, frame, tokens, out)?;
                out.push(Instruction::simple(Opcode::Dup));
                crate::method::store_to(frame, name, out)
            }
            BoundExprKind::Local(name) => {
                let (slot, element) = frame.byref(name).expect("byref checked above");
                out.push(slot.load());
                emit_expression(value, frame, tokens, out)?;
                let kept = keep_assigned(true, &value.ty, frame, out);
                emit_store_indirect(&element, tokens, out)?;
                load_kept(kept, out);
                Ok(())
            }
            BoundExprKind::FieldAccess {
                receiver, field, ..
            } => emit_field_store(field.as_ref(), receiver, value, true, frame, tokens, out),
            BoundExprKind::ElementAccess { receiver, indices } => {
                emit_element_store(&target.ty, receiver, indices, value, true, frame, tokens, out)
            }
            BoundExprKind::IndexerAccess {
                receiver,
                indices,
                setter,
            } => emit_indexer_store(receiver, indices, setter, value, true, frame, tokens, out),
            BoundExprKind::PropertyAccess {
                receiver,
                setter_declaring_type,
                name,
                ..
            } => emit_property_store(
                &target.ty,
                receiver,
                setter_declaring_type,
                name,
                value,
                true,
                frame,
                tokens,
                out,
            ),
            BoundExprKind::Dereference { operand } => {
                emit_expression(operand, frame, tokens, out)?;
                emit_expression(value, frame, tokens, out)?;
                let kept = keep_assigned(true, &value.ty, frame, out);
                emit_store_indirect(&target.ty, tokens, out)?;
                load_kept(kept, out);
                Ok(())
            }
            BoundExprKind::This => {
                out.push(Instruction::new(Opcode::Ldarg, Operand::Variable(0)));
                emit_expression(value, frame, tokens, out)?;
                let kept = keep_assigned(true, &value.ty, frame, out);
                let token = tokens.instruction_type_token(&target.ty).ok_or(EmitError::Unsupported(
                    "`this =` on a value type with no token",
                ))?;
                out.push(Instruction::new(Opcode::Stobj, Operand::Token(token)));
                load_kept(kept, out);
                Ok(())
            }
            _ => Err(EmitError::Unsupported(
                "this assignment target is not lowered as an expression yet",
            )),
        },
        // A compound assignment yields the converted value sent to the store
        // (ECMA-334 2nd ed 14.13.2, Compound assignment, and 14.13.1, Simple assignment).
        BoundExprKind::Assignment { operator, target, value, checked } => {
            let binary = crate::method::compound_binary_operator(*operator)
                .expect("simple assignment handled above");
            crate::method::emit_compound(
                target, binary, Some(value), None, None, *checked, frame, tokens, out,
                crate::method::Leave::New,
            )
        }
        BoundExprKind::Await { .. } => Err(EmitError::Unsupported(
            "an await expression is not lowered yet (the async state machine is in flight)",
        )),
        BoundExprKind::Lambda { .. } => Err(EmitError::Unsupported(
            "a lambda in this position was not reached by the closure lowering",
        )),
        _ => Err(EmitError::Unsupported(
            "this expression form is not lowered yet",
        )),
    }
}

pub(crate) fn reserve_pattern_slots(test: &lamella_binder::bound::PatternTest, frame: &Frame) {
    for slot in &test.slots {
        frame.declare_expression_local(&slot.name, &slot.ty);
    }
}

fn emit_pattern_test(
    test: &lamella_binder::bound::PatternTest,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    reserve_pattern_slots(test, frame);
    for effect in deconstruction::positional_effects(&test.effects, frame).iter() {
        crate::method::emit_statement_expression(effect, frame, tokens, out)?;
    }
    emit_expression(&test.predicate, frame, tokens, out)
}

/// Lowers `a && b` (or `a || b`): evaluate `a`, and short-circuit to the constant
/// result (`false` for `&&`, `true` for `||`) when `a` already decides it.
fn emit_short_circuit(
    left: &BoundExpr,
    right: &BoundExpr,
    is_or: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(left, frame, tokens, out)?;
    let short = out.len();
    let branch = if is_or {
        Opcode::Brtrue
    } else {
        Opcode::Brfalse
    };
    out.push(Instruction::new(branch, Operand::Target(0)));
    emit_expression(right, frame, tokens, out)?;
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
    out[short].operand = Operand::Target(out.len() as u32);
    out.push(load_i4(i32::from(is_or)));
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}

/// Lowers `x is T t`, a DECLARATION PATTERN (C# 7.0): the type test, and the converted value
/// stored in `name` on the branch where it succeeded.
///
///
/// ```text
///     REFERENCE TARGET                   VALUE TARGET
///     <operand>                          <operand>
///     isinst T                           stloc tmp        the operand, evaluated ONCE
///     stloc t                            ldloc tmp
///     ldloc t                            isinst T
///     ldnull                             brfalse no
///     cgt.un                             ldloc tmp
///                                        unbox.any T
///                                        stloc t
///                                        ldc.i4.1
///                                        br end
///                                    no: ldc.i4.0
///                                   end:
/// ```
///
/// **THE TEMPORARY IS NOT AN OPTIMIZATION, IT IS THE ONE-EVALUATION RULE.** The value shape needs
/// the operand twice -- once to test, once to unbox -- and `M() is int i` must call `M` once.
fn emit_declaration_pattern(
    operand: &BoundExpr,
    target: &TypeSymbol,
    name: &str,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let token = tokens
        .instruction_type_token(target)
        .ok_or(EmitError::Unsupported(
            "a declaration pattern against a type with no metadata token",
        ))?;
    let variable = frame.declare_expression_local(name, target);
    if is_value_type(&operand.ty, tokens) && operand.ty == *target {
        emit_expression(operand, frame, tokens, out)?;
        out.push(variable.store());
        out.push(load_i4(1));
        return Ok(());
    }
    // Boxing a nullable input gives us null or the boxed underlying
    // value (ECMA-334 7th ed 10.2.9, Boxing conversions). Keep that
    // same reference for the test and the successful unbox.
    let needs_box = boxes_to_a_reference(&operand.ty, tokens);
    let spilled = boxes_to_a_reference(target, tokens).then(|| {
        let object = TypeSymbol::Special(SpecialType::Object);
        Slot::Local(frame.reserve_local(if needs_box { &object } else { &operand.ty }))
    });
    emit_expression(operand, frame, tokens, out)?;
    if needs_box {
        let box_token = tokens
            .instruction_type_token(&operand.ty)
            .ok_or(EmitError::Unsupported(
                "boxing a declaration pattern operand with no metadata token",
            ))?;
        out.push(Instruction::new(Opcode::Box, Operand::Token(box_token)));
    }
    let Some(spilled) = spilled else {
        out.push(Instruction::new(Opcode::Isinst, Operand::Token(token)));
        out.push(variable.store());
        out.push(variable.load());
        out.push(Instruction::simple(Opcode::Ldnull));
        out.push(Instruction::simple(Opcode::CgtUn));
        return Ok(());
    };
    out.push(spilled.store());
    out.push(spilled.load());
    out.push(Instruction::new(Opcode::Isinst, Operand::Token(token)));
    let to_false = out.len();
    out.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
    out.push(spilled.load());
    out.push(Instruction::new(Opcode::UnboxAny, Operand::Token(token)));
    out.push(variable.store());
    out.push(load_i4(1));
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
    out[to_false].operand = Operand::Target(out.len() as u32);
    out.push(load_i4(0));
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}

/// Lowers a SWITCH EXPRESSION: spill the governing value, then test each arm in order.
///
/// ```text
/// <governing>
/// stloc  subject          THE SPILL, and it is the one-evaluation rule
/// -- per arm --
/// <test>                  omitted for a discard, which tests nothing
/// brfalse next
/// <guard>                 omitted when there is no `when`
/// brfalse next
/// <value>
/// br     end
/// next:
/// -- after the last arm --
/// <fallback>              omitted if the arms cover every input
/// end:
/// ```
///
/// **EVERY ARM LEAVES EXACTLY ONE VALUE AND THE FALLBACK LEAVES NONE**, which is what makes the
/// merge at `end` well formed: the throw does not reach it. The binder converted every arm to the
/// switch's type, so the values agree as well as the depths.
///
/// **THE TESTS ARE SEQUENTIAL**, so a switch expression over n constants costs up to n
/// comparisons. A large STRING switch is where that shows: the usual implementation hashes the
/// governing string once and jumps, which is constant in the number of arms. The answers are the
/// same either way -- this is a cost, not a difference in meaning.
fn emit_switch_expression(
    governing: &BoundExpr,
    subject: &str,
    arms: &[BoundSwitchArm],
    fallback: Option<&BoundExpr>,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let slot = frame.declare_expression_local(subject, &governing.ty);
    emit_expression(governing, frame, tokens, out)?;
    out.push(slot.store());

    let mut to_end = Vec::with_capacity(arms.len());
    for (index, arm) in arms.iter().enumerate() {
        let mut to_next = Vec::with_capacity(2);
        let last_match = fallback.is_none() && index + 1 == arms.len();
        frame.in_pattern_arm(arm, || {
            for condition in arm.test.iter().chain(&arm.guard) {
                emit_expression(condition, frame, tokens, out)?;
                if last_match {
                    // Keep the stores. A branch past the last value would
                    // reach the end of the switch with an empty stack.
                    out.push(Instruction::simple(Opcode::Pop));
                } else {
                    to_next.push(out.len());
                    out.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
                }
            }
            emit_expression(&arm.value, frame, tokens, out)
        })?;
        to_end.push(out.len());
        out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
        let next = out.len() as u32;
        for index in to_next {
            out[index].operand = Operand::Target(next);
        }
    }
    if let Some(fallback) = fallback {
        emit_expression(fallback, frame, tokens, out)?;
    }
    let end = out.len() as u32;
    for index in to_end {
        out[index].operand = Operand::Target(end);
    }
    Ok(())
}

/// Lowers `c ? a : b`: evaluate `c`, branch to `b` when false, else `a` then jump
/// past `b`. Both arms leave their value on the stack.
fn emit_conditional(
    condition: &BoundExpr,
    when_true: &BoundExpr,
    when_false: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some(choice) = conditional_reference::arms(condition, when_true, when_false) { return conditional_reference::emit_choice_address(choice, false, frame, tokens, out); }
    emit_expression(condition, frame, tokens, out)?;
    let to_else = out.len();
    out.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
    emit_expression(when_true, frame, tokens, out)?;
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
    out[to_else].operand = Operand::Target(out.len() as u32);
    emit_expression(when_false, frame, tokens, out)?;
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}

/// Evaluate the left operand of `??` once and keep it when it is non-null
/// (ECMA-334 4th ed 14.12, The null coalescing operator).
///
/// The left operand can be an unconstrained type parameter (C# 8 proposal,
/// Null coalescing assignment, Detailed design). Box only the copy used for
/// the test so that zero survives and an empty nullable selects the fallback
/// (ECMA-334 4th ed 11.3.1, Boxing conversions).
///
/// ```text
/// <left>          the value under test
/// dup             a copy for the test, so the value survives it
/// box T           only for a type parameter from C# 8 on
/// brtrue  end     not null: the copy on the stack IS the result
/// pop             null: drop it
/// <right>
/// end:
/// ```
///
/// **THE `dup` IS WHAT MAKES THIS ONE EVALUATION**, which is the whole difference from the
/// desugaring `left != null ? left : right`: that one emits `left` twice, so any side effect in it
/// happens twice. The binder converted both operands to the result type already, and for a
/// reference type that conversion emits nothing -- which is why the duplicated value needs no
/// further work on the non-null path.
fn emit_null_coalescing(
    left: &BoundExpr,
    right: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(left, frame, tokens, out)?;
    out.push(Instruction::simple(Opcode::Dup));
    if tokens.language_version >= lamella_syntax::version::LanguageVersion::CSharp8 { box_type_parameter(&left.ty, tokens, out)?; }
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Brtrue, Operand::Target(0)));
    out.push(Instruction::simple(Opcode::Pop));
    emit_expression(right, frame, tokens, out)?;
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}

/// Native integers have their own element instructions (ECMA-335 1st ed
/// III.4.7, `ldelem.<type>` - load an element of an array, and III.4.25,
/// `stelem.<type>` - store an element of an array). Taking the address for a
/// simple store would check the array before evaluating the value.
fn element_by_address(element: &TypeSymbol, tokens: &Tokens) -> bool {
    match element {
        TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt) => false,
        TypeSymbol::Special(SpecialType::Decimal) => true,
        _ => tokens.is_struct(element) || tokens.is_enum(element),
    }
}

/// Lowers `new T[n]`: the length is pushed, then `newarr` names the element type.
fn emit_array_creation(
    array_ty: &TypeSymbol,
    lengths: &[BoundExpr],
    elements: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let TypeSymbol::Array { element, rank } = array_ty else {
        return Err(EmitError::Unsupported("array creation of a non-array type"));
    };
    if *rank >= 2 {
        for length in lengths {
            emit_native_index(length, frame, tokens, out)?;
        }
        let ctor = tokens
            .method(array_ty, ".ctor", &array_int_params(lengths.len()))
            .ok_or(EmitError::Unsupported("array .ctor was not minted"))?;
        out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor)));
        if !elements.is_empty() {
            emit_rectangular_initializer(array_ty, element, lengths, elements, frame, tokens, out)?;
        }
        return Ok(());
    }
    let element_token = tokens
        .instruction_type_token(element)
        .ok_or(EmitError::Unsupported("array element type has no token"))?;
    if !elements.is_empty() || lengths.is_empty() {
        if let Some(length) = lengths.first() {
            emit_native_index(length, frame, tokens, out)?;
        } else {
            out.push(Instruction::new(
                Opcode::LdcI4,
                Operand::Int32(elements.len() as i32),
            ));
        }
        out.push(Instruction::new(Opcode::Newarr, Operand::Token(element_token)));
        let by_address = element_by_address(element, tokens);
        for (index, value) in elements.iter().enumerate() {
            out.push(Instruction::simple(Opcode::Dup));
            out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(index as i32)));
            if by_address {
                out.push(Instruction::new(Opcode::Ldelema, Operand::Token(element_token)));
                emit_expression(value, frame, tokens, out)?;
                out.push(Instruction::new(Opcode::Stobj, Operand::Token(element_token)));
            } else {
                emit_expression(value, frame, tokens, out)?;
                out.push(stelem_instruction(element, tokens)?);
            }
        }
        return Ok(());
    }
    if lengths.len() != 1 {
        return Err(EmitError::Unsupported(
            "a single-dimension array takes one length",
        ));
    }
    emit_native_index(&lengths[0], frame, tokens, out)?;
    out.push(Instruction::new(Opcode::Newarr, Operand::Token(element_token)));
    Ok(())
}

/// Stores a rectangular array's initializer elements (19.6) with the new array already on
/// the stack: each flattened element, in row-major order, is written through the array
/// type's `Set` method at the multi-dimensional index its flat position decodes to. The
/// array is left on the stack (each `Set` consumes a duplicate). The dimension lengths are
/// read from the constant length expressions the constructor received.
fn emit_rectangular_initializer(
    array_ty: &TypeSymbol,
    element: &TypeSymbol,
    lengths: &[BoundExpr],
    elements: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let dimensions = lengths
        .iter()
        .map(constant_length)
        .collect::<Option<Vec<i32>>>()
        .ok_or(EmitError::Unsupported(
            "a rectangular array initializer needs constant dimension lengths",
        ))?;
    let mut set_params = array_int_params(lengths.len());
    set_params.push(element.clone());
    let set = tokens
        .method(array_ty, "Set", &set_params)
        .ok_or(EmitError::Unsupported("array Set was not minted"))?;
    for (position, value) in elements.iter().enumerate() {
        out.push(Instruction::simple(Opcode::Dup));
        for index in row_major_indices(position, &dimensions) {
            out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(index)));
        }
        emit_expression(value, frame, tokens, out)?;
        out.push(Instruction::new(Opcode::Call, Operand::Token(set)));
    }
    Ok(())
}

/// The multi-dimensional index a flat position decodes to in row-major order (last axis
/// varying fastest, II.14.2), given each dimension's length.
fn row_major_indices(position: usize, dimensions: &[i32]) -> Vec<i32> {
    let mut indices = alloc::vec![0i32; dimensions.len()];
    let mut remainder = position;
    for axis in (0..dimensions.len()).rev() {
        let size = (dimensions[axis].max(1)) as usize;
        indices[axis] = (remainder % size) as i32;
        remainder /= size;
    }
    indices
}

/// Lowers `stackalloc T[count]` into a `Span<T>` as csc does: the block's byte size, `localloc`,
/// then `newobj Span<T>(void*, int)` over the block and the count.
///
/// The size is the count widened with `conv.u` and multiplied by `sizeof(T)` with `mul.ovf.un`, so
/// a count too large for the frame overflows rather than wrapping to a small block; a one-byte
/// element needs no multiply. The count is read twice, so one that is not a constant goes through
/// a temporary. A constant one is folded, byte size and all, when `T`'s size is a constant.
fn emit_stackalloc_span(
    element: &TypeSymbol,
    count: &BoundExpr,
    initializer: &[BoundExpr],
    constructor: &lamella_binder::MethodReference,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    // A constant zero count needs no storage (ECMA-334 7th ed 12.8.21,
    // Stack allocation). Initialize the native span without a constructor.
    if matches!(element, TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt))
        && constant_length(count) == Some(0)
    {
        return emit_default_value(&constructor.declaring_type, frame, tokens, out);
    }
    let ctor = tokens
        .method(
            &constructor.declaring_type,
            &constructor.name,
            &constructor.parameters,
        )
        .ok_or(EmitError::Unsupported("a span constructor that was not minted"))?;
    if !matches!(constructor.parameters.first(), Some(TypeSymbol::Pointer(_))) {
        let array = BoundExpr {
            ty: TypeSymbol::Array {
                element: alloc::boxed::Box::new(element.clone()),
                rank: 1,
            },
            kind: BoundExprKind::ArrayCreation {
                lengths: alloc::vec![count.clone()],
                elements: initializer.to_vec(),
            },
        };
        emit_expression(&array, frame, tokens, out)?;
        out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor)));
        return Ok(());
    }
    let size = constant_size_of(element, tokens);
    let ldc = |value: i32| Instruction::new(Opcode::LdcI4, Operand::Int32(value));
    let count_slot = match constant_length(count) {
        Some(value) => {
            let folded = u64::from(value as u32) * u64::from(size.unwrap_or(0) as u32);
            match size {
                Some(_) if folded < u64::from(u32::MAX) => {
                    out.push(ldc(folded as u32 as i32));
                    out.push(Instruction::simple(Opcode::ConvU));
                }
                _ => {
                    out.push(ldc(value));
                    out.push(Instruction::simple(Opcode::ConvU));
                    emit_element_size(element, size, tokens, out)?;
                    out.push(Instruction::simple(Opcode::MulOvfUn));
                }
            }
            None
        }
        None => {
            emit_expression(count, frame, tokens, out)?;
            let slot = frame.reserve_local(&TypeSymbol::Special(SpecialType::Int32));
            out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
            out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
            out.push(Instruction::simple(Opcode::ConvU));
            if size != Some(1) {
                emit_element_size(element, size, tokens, out)?;
                out.push(Instruction::simple(Opcode::MulOvfUn));
            }
            Some(slot)
        }
    };
    out.push(Instruction::simple(Opcode::Localloc));
    emit_stackalloc_elements(element, initializer, frame, tokens, out)?;
    match (count_slot, constant_length(count)) {
        (Some(slot), _) => out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot))),
        (None, Some(value)) => out.push(ldc(value)),
        (None, None) => return Err(EmitError::Unsupported("a stackalloc count with no value")),
    }
    out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor)));
    Ok(())
}

/// Stores a `stackalloc` initializer's elements into the block whose address is on the stack,
/// leaving the address there: for each, `dup`, the element's byte offset added (none for the
/// first), the value, and the indirect store its type takes.
fn emit_stackalloc_elements(
    element: &TypeSymbol,
    initializer: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let size = constant_size_of(element, tokens);
    for (index, value) in initializer.iter().enumerate() {
        let mut nested = false;
        crate::awaitlower::visit_expr(value, &mut |node| {
            nested |= matches!(node.kind, BoundExprKind::StackAlloc { .. });
        });
        if nested {
            return Err(EmitError::Unsupported(
                "a stackalloc inside a stackalloc's initializer",
            ));
        }
        out.push(Instruction::simple(Opcode::Dup));
        if index > 0 {
            match size {
                Some(size) => out.push(Instruction::new(
                    Opcode::LdcI4,
                    Operand::Int32(index as i32 * size),
                )),
                None => {
                    out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(index as i32)));
                    emit_sizeof(element, tokens, out)?;
                    out.push(Instruction::simple(Opcode::Mul));
                }
            }
            out.push(Instruction::simple(Opcode::Add));
        }
        emit_expression(value, frame, tokens, out)?;
        emit_store_indirect(element, tokens, out)?;
    }
    Ok(())
}

/// `sizeof(element)` for a `stackalloc`'s multiply: the constant where there is one, else the
/// `sizeof` opcode naming the type.
fn emit_element_size(
    element: &TypeSymbol,
    size: Option<i32>,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match size {
        Some(size) => {
            out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(size)));
            Ok(())
        }
        None => emit_sizeof(element, tokens, out),
    }
}

/// Returns the byte width the emitter can use to scale a pointer offset.
/// When the width depends on runtime layout, the caller emits a size instruction.
fn constant_size_of(ty: &TypeSymbol, tokens: &Tokens) -> Option<i32> {
    match ty {
        TypeSymbol::Special(special) => primitive_byte_size(*special),
        _ if tokens.is_enum(ty) => {
            primitive_byte_size(tokens.enum_underlying(ty).unwrap_or(SpecialType::Int32))
        }
        _ => None,
    }
}

/// The constant `int32` value of an array-dimension length, when it is an integer literal
/// (a rectangular initializer's inferred or constant lengths always are).
fn constant_length(length: &BoundExpr) -> Option<i32> {
    match &length.kind {
        BoundExprKind::Literal(Literal::Integer { value, .. }) => i32::try_from(*value).ok(),
        _ => None,
    }
}

/// The `int32` parameter-key types of an array's `.ctor`/`Get`/`Set` (one per
/// dimension), matching how the member tokens are recorded in the pre-pass.
pub(crate) fn array_int_params(rank: usize) -> Vec<TypeSymbol> {
    (0..rank)
        .map(|_| TypeSymbol::Special(SpecialType::Int32))
        .collect()
}

/// Compute the address of `pointer[index]` by scaling the index by the
/// element size and adding it to the pointer (ECMA-334 2nd ed 25.5.3,
/// Pointer element access, and 25.5.6, Pointer arithmetic).
pub(crate) fn emit_pointer_element_address(
    element_ty: &TypeSymbol,
    pointer: &BoundExpr,
    index: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(pointer, frame, tokens, out)?;
    if index.native_offset().is_some() {
        emit_scaled_pointer_offset(index, element_ty, frame, tokens, out)?;
    } else {
        emit_expression(index, frame, tokens, out)?;
        widen_pointer_offset(&index.ty, out);
        emit_sizeof(element_ty, tokens, out)?;
        out.push(Instruction::simple(Opcode::Mul));
    }
    out.push(Instruction::simple(Opcode::Add));
    Ok(())
}

// The array instructions take a native integer or an int32 (ECMA-335 1st ed
// III.4.7, ldelem.<type>, and III.4.21, newarr). Convert an index or a length
// of 64 bits before evaluating the next operand. The binder widens a native
// index to long or ulong, so it takes this path as well. For ulong this checks
// the upper half of the range (III.3.29, conv.ovf.<to type>.un - unsigned data
// conversion with overflow detection).
pub(crate) fn native_index_conversion(index: &BoundExpr) -> Option<Opcode> {
    match index.ty {
        TypeSymbol::Special(SpecialType::Int64) => Some(Opcode::ConvOvfI),
        TypeSymbol::Special(SpecialType::UInt64) => Some(Opcode::ConvOvfIUn),
        _ => None,
    }
}

pub(crate) fn emit_native_index(
    index: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(index, frame, tokens, out)?;
    if let Some(opcode) = native_index_conversion(index) {
        out.push(Instruction::simple(opcode));
    }
    Ok(())
}

fn emit_element_load(
    element_ty: &TypeSymbol,
    receiver: &BoundExpr,
    indices: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if indices.len() >= 2 {
        emit_expression(receiver, frame, tokens, out)?;
        for index in indices {
            emit_native_index(index, frame, tokens, out)?;
        }
        let get = tokens
            .method(&receiver.ty, "Get", &array_int_params(indices.len()))
            .ok_or(EmitError::Unsupported("array Get was not minted"))?;
        out.push(Instruction::new(Opcode::Call, Operand::Token(get)));
        return Ok(());
    }
    if indices.len() != 1 {
        return Err(EmitError::Unsupported("element access needs an index"));
    }
    if matches!(receiver.ty, TypeSymbol::Pointer(_)) {
        emit_pointer_element_address(element_ty, receiver, &indices[0], frame, tokens, out)?;
        emit_load_indirect(element_ty, tokens, out)?;
        return Ok(());
    }
    emit_expression(receiver, frame, tokens, out)?;
    emit_native_index(&indices[0], frame, tokens, out)?;
    if matches!(receiver.ty, TypeSymbol::Special(SpecialType::String)) {
        let token = tokens
            .method(
                &receiver.ty,
                "get_Chars",
                &[TypeSymbol::Special(SpecialType::Int32)],
            )
            .ok_or(EmitError::Unsupported("String::get_Chars was not minted"))?;
        out.push(Instruction::new(Opcode::Callvirt, Operand::Token(token)));
        return Ok(());
    }
    if element_by_address(element_ty, tokens) {
        let token = tokens
            .instruction_type_token(element_ty)
            .ok_or(EmitError::Unsupported("array element type has no token"))?;
        out.push(Instruction::new(Opcode::Ldelema, Operand::Token(token)));
        out.push(Instruction::new(Opcode::Ldobj, Operand::Token(token)));
    } else {
        out.push(ldelem_instruction(element_ty, tokens)?);
    }
    Ok(())
}

/// Lowers `a[i] = v`: array, index, and value are pushed, then `stelem.*` (a value-type
/// element stores through its address). Shared by assignment emission.
pub(crate) fn emit_element_store(
    element_ty: &TypeSymbol,
    receiver: &BoundExpr,
    indices: &[BoundExpr],
    value: &BoundExpr,
    leave: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if indices.len() >= 2 {
        emit_expression(receiver, frame, tokens, out)?;
        for index in indices {
            emit_native_index(index, frame, tokens, out)?;
        }
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        let mut set_params = array_int_params(indices.len());
        set_params.push(element_ty.clone());
        let set = tokens
            .method(&receiver.ty, "Set", &set_params)
            .ok_or(EmitError::Unsupported("array Set was not minted"))?;
        out.push(Instruction::new(Opcode::Call, Operand::Token(set)));
        load_kept(kept, out);
        return Ok(());
    }
    if indices.len() != 1 {
        return Err(EmitError::Unsupported("element access needs an index"));
    }
    if matches!(receiver.ty, TypeSymbol::Pointer(_)) {
        emit_pointer_element_address(element_ty, receiver, &indices[0], frame, tokens, out)?;
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        emit_store_indirect(element_ty, tokens, out)?;
        load_kept(kept, out);
        return Ok(());
    }
    emit_expression(receiver, frame, tokens, out)?;
    emit_native_index(&indices[0], frame, tokens, out)?;
    let kept = if element_by_address(element_ty, tokens) {
        let token = tokens
            .instruction_type_token(element_ty)
            .ok_or(EmitError::Unsupported("array element type has no token"))?;
        out.push(Instruction::new(Opcode::Ldelema, Operand::Token(token)));
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        out.push(Instruction::new(Opcode::Stobj, Operand::Token(token)));
        kept
    } else {
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        out.push(stelem_instruction(element_ty, tokens)?);
        kept
    };
    load_kept(kept, out);
    Ok(())
}

/// The `ldelem.*` opcode for reading an element of the given type.
/// The instruction that READS `array[index]` for an element of this type.
///
pub(crate) fn ldelem_instruction(
    element_ty: &TypeSymbol,
    tokens: &Tokens,
) -> Result<Instruction, EmitError> {
    if let Some(spec) = tokens.type_parameter_spec(element_ty) {
        return Ok(Instruction::new(Opcode::Ldelem, Operand::Token(spec)));
    }
    Ok(Instruction::simple(ldelem_opcode(element_ty)?))
}

/// The instruction that WRITES `array[index]` for an element of this type. The `stelem` twin of
/// [`ldelem_instruction`], and the same rule for the same reason -- `stelem.ref` storing a `T`
/// closed over `int` writes an integer where a reference is expected, which faults at the next read
/// rather than at the store.
pub(crate) fn stelem_instruction(
    element_ty: &TypeSymbol,
    tokens: &Tokens,
) -> Result<Instruction, EmitError> {
    if let Some(spec) = tokens.type_parameter_spec(element_ty) {
        return Ok(Instruction::new(Opcode::Stelem, Operand::Token(spec)));
    }
    Ok(Instruction::simple(stelem_opcode(element_ty)?))
}

fn ldelem_opcode(element_ty: &TypeSymbol) -> Result<Opcode, EmitError> {
    Ok(match element_ty {
        TypeSymbol::Parameter(_) => return Err(EmitError::Unsupported("ldelem requires a type parameter token")),
        TypeSymbol::Special(special) => match special {
            SpecialType::SByte => Opcode::LdelemI1,
            SpecialType::Byte | SpecialType::Boolean => Opcode::LdelemU1,
            SpecialType::Int16 => Opcode::LdelemI2,
            SpecialType::UInt16 | SpecialType::Char => Opcode::LdelemU2,
            SpecialType::Int32 => Opcode::LdelemI4,
            SpecialType::UInt32 => Opcode::LdelemU4,
            SpecialType::Int64 | SpecialType::UInt64 => Opcode::LdelemI8,
            SpecialType::NInt | SpecialType::NUInt => Opcode::LdelemI,
            SpecialType::Single => Opcode::LdelemR4,
            SpecialType::Double => Opcode::LdelemR8,
            SpecialType::String | SpecialType::Object => Opcode::LdelemRef,
            _ => {
                return Err(EmitError::Unsupported(
                    "element type not lowered for ldelem",
                ));
            }
        },
        TypeSymbol::Named(_) | TypeSymbol::Array { .. } => Opcode::LdelemRef,
        TypeSymbol::Pointer(_) => Opcode::LdelemI,
        TypeSymbol::ByRef(_) => return Err(EmitError::Unsupported("ldelem on a byref")),
        TypeSymbol::Instantiation { .. } => Opcode::LdelemRef,
        TypeSymbol::Error => return Err(EmitError::Unsupported("element access of an error type")),
    })
}

/// The `stelem.*` opcode for writing an element of the given type.
fn stelem_opcode(element_ty: &TypeSymbol) -> Result<Opcode, EmitError> {
    Ok(match element_ty {
        TypeSymbol::Parameter(_) => return Err(EmitError::Unsupported("stelem requires a type parameter token")),
        TypeSymbol::Special(special) => match special {
            SpecialType::SByte | SpecialType::Byte | SpecialType::Boolean => Opcode::StelemI1,
            SpecialType::Int16 | SpecialType::UInt16 | SpecialType::Char => Opcode::StelemI2,
            SpecialType::Int32 | SpecialType::UInt32 => Opcode::StelemI4,
            SpecialType::Int64 | SpecialType::UInt64 => Opcode::StelemI8,
            SpecialType::NInt | SpecialType::NUInt => Opcode::StelemI,
            SpecialType::Single => Opcode::StelemR4,
            SpecialType::Double => Opcode::StelemR8,
            SpecialType::String | SpecialType::Object => Opcode::StelemRef,
            _ => {
                return Err(EmitError::Unsupported(
                    "element type not lowered for stelem",
                ));
            }
        },
        TypeSymbol::Named(_) | TypeSymbol::Array { .. } => Opcode::StelemRef,
        TypeSymbol::Pointer(_) => Opcode::StelemI,
        TypeSymbol::ByRef(_) => return Err(EmitError::Unsupported("stelem on a byref")),
        TypeSymbol::Instantiation { .. } => Opcode::StelemRef,
        TypeSymbol::Error => return Err(EmitError::Unsupported("element store of an error type")),
    })
}

/// Lowers object creation: each constructor argument is pushed, then `newobj`
/// names the constructor by token and leaves the new instance on the stack.
fn emit_new(
    constructor: Option<&lamella_binder::MethodReference>,
    arguments: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let Some(constructor) = constructor else {
        return Err(EmitError::Unsupported(
            "an object creation that did not resolve",
        ));
    };
    if arguments.is_empty() && is_value_type(&constructor.declaring_type, tokens) {
        let type_token = tokens
            .instruction_type_token(&constructor.declaring_type)
            .ok_or(EmitError::Unsupported(
                "a value type with no metadata token for initobj",
            ))?;
        let slot = frame.reserve_local(&constructor.declaring_type);
        out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
        out.push(Instruction::new(Opcode::Initobj, Operand::Token(type_token)));
        out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
        return Ok(());
    }
    let token = emit_constructor_arguments(constructor, arguments, frame, tokens, out)?;
    out.push(Instruction::new(Opcode::Newobj, Operand::Token(token)));
    Ok(())
}

/// Pushes a constructor's arguments and answers the token that names it.
///
/// **SHARED BY THE TWO WAYS A CONSTRUCTOR IS RUN**, which is why it is a function rather than a
/// passage inside one of them: a reference type is constructed with `newobj`, and a value type
/// being built in place is constructed by CALLING the constructor on its address. The arguments
/// and the member lookup are identical in both, and vararg handling in particular is the kind of
/// detail a second copy acquires late or not at all.
fn emit_constructor_arguments(
    constructor: &lamella_binder::MethodReference,
    arguments: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<lamella_token::Token, EmitError> {
    let (fixed_args, extras) = split_vararg_arguments(arguments);
    for argument in fixed_args {
        emit_argument(argument, frame, tokens, out)?;
    }
    if let Some(extras) = extras {
        for element in extras {
            emit_argument(element, frame, tokens, out)?;
        }
    }
    let lookup_params = match extras {
        Some(extras) => vararg_lookup_params(&constructor.parameters, extras),
        None => reference_lookup_params(constructor),
    };
    tokens
        .method(&constructor.declaring_type, &constructor.name, &lookup_params)
        .ok_or(EmitError::Unsupported("constructor outside this module"))
}

/// Pushes the value or address that the binder selected for one argument.
pub(crate) fn emit_argument(
    argument: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let BoundExprKind::Ref { out: is_out, operand } = &argument.kind {
        if *is_out && let BoundExprKind::Local(name) = &operand.kind {
            frame.reserve_out_local(name, &operand.ty);
        }
        if matches!(argument.ty, TypeSymbol::ByRef(_)) {
            emit_input_address(operand, frame, tokens, out)
        } else {
            emit_ref_argument(operand, frame, tokens, out)
        }
    } else {
        emit_expression(argument, frame, tokens, out)
    }
}

/// An input takes the address of the variable or of a fresh local holding
/// the converted value (ECMA-334 7th ed 12.6.2.3, Run-time evaluation of
/// argument lists). Follow a readonly field all the way to its storage.
/// Copying its containing struct would lose changes made by later arguments.
///
/// Below C# 7.2 there is no read-only reference, and a readonly field's address is not taken outside
/// a constructor: the value of the outermost one is copied, which keeps the code verifiable
/// (ECMA-335 1st ed III.4.10, ldflda).
fn emit_input_address(
    operand: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match &operand.kind {
        BoundExprKind::Dereference { operand } if let Some(choice) = conditional_reference::choice(operand) => conditional_reference::emit_choice_address(choice, true, frame, tokens, out),
        BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => {
            emit_input_address(inner, frame, tokens, out)
        }
        BoundExprKind::FieldAccess { receiver, field: Some(field), .. }
            if field.constant.is_none()
                && !(field.is_readonly
                    && tokens.language_version < lamella_syntax::version::LanguageVersion::CSharp7_2) =>
        {
            let token = tokens.field(&field.declaring_type, &field.name)
                .ok_or(EmitError::Unsupported("input field has no metadata token"))?;
            if field.is_static {
                out.push(Instruction::new(Opcode::Ldsflda, Operand::Token(token)));
            } else {
                if is_value_type(&receiver.ty, tokens) {
                    emit_input_address(receiver, frame, tokens, out)?;
                } else {
                    emit_expression(receiver, frame, tokens, out)?;
                }
                out.push(Instruction::new(Opcode::Ldflda, Operand::Token(token)));
            }
            Ok(())
        }
        BoundExprKind::ElementAccess { receiver, indices }
            if matches!(receiver.ty, TypeSymbol::Array { .. }) =>
        {
            emit_expression(receiver, frame, tokens, out)?;
            for index in indices {
                emit_native_index(index, frame, tokens, out)?;
            }
            // A read through a covariant array needs no element type check
            // (ECMA-335 3rd ed III.2.3, readonly. (prefix) - following
            // instruction returns a controlled-mutability managed pointer).
            out.push(Instruction::simple(Opcode::Readonly));
            let (opcode, token) = if indices.len() == 1 {
                (Opcode::Ldelema, tokens.instruction_type_token(&operand.ty))
            } else {
                (Opcode::Call, tokens.method(&receiver.ty, "Address", &array_int_params(indices.len())))
            };
            let token = token.ok_or(EmitError::Unsupported("input array address has no metadata token"))?;
            out.push(Instruction::new(opcode, Operand::Token(token)));
            Ok(())
        }
        BoundExprKind::RefValue { reference, target } => {
            emit_refvalue_address(reference, target, frame, tokens, out)
        }
        BoundExprKind::This if !is_value_type(&operand.ty, tokens) => {
            emit_expression(operand, frame, tokens, out)?;
            let slot = frame.reserve_local(&operand.ty);
            out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
            out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
            Ok(())
        }
        _ => emit_value_type_receiver(operand, frame, tokens, out),
    }
}

/// Lowers `new D(method)`: push the target object (`ldnull` for a static target, else the
/// receiver), the function pointer, then `newobj D::.ctor`. A target in a virtual slot
/// (`virtual_slot`, the binder's answer from the bound method) reached through an object loads
/// the pointer from the object's runtime type (`dup; ldvirtftn`, III.4.18), so an override is
/// honored; a static, `base`-qualified, value-type, or non-virtual target binds the exact method
/// named by the token (`ldftn`).
fn emit_delegate_creation(
    delegate_type: &TypeSymbol,
    target: &lamella_binder::MethodReference,
    receiver: Option<&BoundExpr>,
    virtual_slot: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let target_token = tokens
        .method(&target.declaring_type, &target.name, &reference_lookup_params(target))
        .ok_or(EmitError::Unsupported(
            "delegate target outside this module",
        ))?;
    let through_object = matches!(receiver, Some(r)
        if !is_base(r) && !is_value_type(&r.ty, tokens));
    let virtual_target = !target.is_static && through_object && virtual_slot;
    match receiver {
        Some(receiver) => {
            emit_expression(receiver, frame, tokens, out)?;
            if !target.is_static
                && !is_base(receiver)
                && (is_value_type(&receiver.ty, tokens) || matches!(receiver.ty, TypeSymbol::Parameter(_)))
            {
                let box_token = tokens.instruction_type_token(&receiver.ty).ok_or(EmitError::Unsupported(
                    "boxing a delegate receiver with no type token",
                ))?;
                out.push(Instruction::new(Opcode::Box, Operand::Token(box_token)));
            }
        }
        None => out.push(Instruction::simple(Opcode::Ldnull)),
    }
    if virtual_target {
        out.push(Instruction::simple(Opcode::Dup));
        out.push(Instruction::new(
            Opcode::Ldvirtftn,
            Operand::Token(target_token),
        ));
    } else {
        if through_object && !target.is_static
            && tokens.language_version < lamella_syntax::version::LanguageVersion::CSharp8
        {
            // A null instance target throws at delegate creation (ECMA-334 2nd ed 14.5.10.3,
            // Delegate creation expressions). ldftn takes no receiver, so check the copy here.
            out.push(Instruction::simple(Opcode::Dup));
            let non_null = out.len();
            out.push(Instruction::new(Opcode::Brtrue, Operand::Target(0)));
            out.push(Instruction::simple(Opcode::Pop));
            out.push(Instruction::simple(Opcode::Ldnull));
            out.push(Instruction::simple(Opcode::Throw));
            out[non_null].operand = Operand::Target(out.len() as u32);
        }
        out.push(Instruction::new(
            Opcode::Ldftn,
            Operand::Token(target_token),
        ));
    }
    let ctor_token = tokens
        .method(delegate_type, ".ctor", &[])
        .ok_or(EmitError::Unsupported(
            "delegate constructor was not emitted",
        ))?;
    out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor_token)));
    Ok(())
}

/// Lowers a non-capturing lambda's site: read the cached delegate, and create it on the first
/// evaluation only.
///
/// ```text
///     ldsfld  <>9__N_M          the cache
///     dup
///     brtrue  L                 already created -- the copy on the stack IS the value
///     pop
///     ldsfld  <>9               the singleton the body method hangs off
///     ldftn   <>c::<M>b__N_M
///     newobj  D::.ctor(object, native int)
///     dup
///     stsfld  <>9__N_M
///   L:
/// ```
///
///
/// The store leaves its value on the stack with a bare `dup` rather than the temp-local round
/// trip [`keep_assigned`] takes for an assignment written in source: there is no user expression
/// here whose result could be observed mid-store, so the shorter form is exact.
fn emit_cached_delegate(
    cache: &FieldReference,
    singleton: &FieldReference,
    target: &lamella_binder::MethodReference,
    delegate_type: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let cache_token = tokens
        .field(&cache.declaring_type, &cache.name)
        .ok_or(EmitError::Unsupported("a lambda cache field was not emitted"))?;
    let singleton_token = tokens
        .field(&singleton.declaring_type, &singleton.name)
        .ok_or(EmitError::Unsupported(
            "the closure singleton field was not emitted",
        ))?;
    let target_token = tokens
        .method(&target.declaring_type, &target.name, &target.parameters)
        .ok_or(EmitError::Unsupported(
            "a synthesized lambda body was not emitted",
        ))?;
    let ctor_token = tokens
        .method(delegate_type, ".ctor", &[])
        .ok_or(EmitError::Unsupported(
            "delegate constructor was not emitted",
        ))?;
    out.push(Instruction::new(
        Opcode::Ldsfld,
        Operand::Token(cache_token),
    ));
    out.push(Instruction::simple(Opcode::Dup));
    let to_end = out.len();
    out.push(Instruction::new(Opcode::Brtrue, Operand::Target(0)));
    out.push(Instruction::simple(Opcode::Pop));
    out.push(Instruction::new(
        Opcode::Ldsfld,
        Operand::Token(singleton_token),
    ));
    out.push(Instruction::new(
        Opcode::Ldftn,
        Operand::Token(target_token),
    ));
    out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor_token)));
    out.push(Instruction::simple(Opcode::Dup));
    out.push(Instruction::new(
        Opcode::Stsfld,
        Operand::Token(cache_token),
    ));
    out[to_end].operand = Operand::Target(out.len() as u32);
    Ok(())
}

/// Lowers a call. An instance call pushes the receiver first and dispatches with
/// `callvirt`; a static call uses `call`. Then the arguments are pushed and the
/// target named by token. Same-module targets only for now; external calls follow.
fn emit_call(
    method: Option<&lamella_binder::MethodReference>,
    callee: &BoundExpr,
    arguments: &[BoundExpr],
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let Some(method) = method else {
        return Err(EmitError::Unsupported("a call that did not resolve"));
    };
    let receiver = match &callee.kind {
        BoundExprKind::MethodGroup { receiver, .. } => Some(&**receiver),
        _ => None,
    };
    let value_type_receiver = match receiver {
        Some(r) if is_value_type(&r.ty, tokens) => Some(&r.ty),
        _ => None,
    };
    let type_parameter_receiver = match receiver {
        Some(r) if matches!(&r.ty, TypeSymbol::Parameter(_)) => Some(&r.ty),
        _ => None,
    };
    let is_base_call = receiver.is_some_and(is_base);
    // An inherited instance member is named on Object, ValueType or Enum. Edition 2 requires a
    // boxed receiver; edition 4 uses constrained dispatch. A member declared on the
    // value type takes its address directly. The comparison normalizes predefined
    // types such as int against the binder's System.Int32 spelling. The box/callvirt
    // form also works with first-edition CIL, which has no constrained prefix.
    let inherited_value_call = !method.is_static
        && matches!(value_type_receiver, Some(ty) if !same_type(&method.declaring_type, ty));
    let boxed_receiver = value_type_receiver.filter(|_| {
        inherited_value_call && tokens.language_version.inherited_object_call_boxes_receiver()
    });
    // Where the value type declares the override itself, that override is called on a copy of
    // the value instead of a boxed copy; see `own_override_target`.
    let own_override = boxed_receiver.and_then(|_| own_override_target(method, receiver, tokens));
    let mut receiver_storage = ReceiverStorage::Variable;
    // An instance call evaluates its receiver first: value types use an address and
    // reference types use a value. Inherited calls keep that address until arguments
    // are evaluated, then box at ISO-1 or use constrained dispatch at later versions.
    let mut constrained_token = None;
    if !method.is_static {
        match &callee.kind {
            BoundExprKind::MethodGroup { receiver, .. } => {
                if type_parameter_receiver.is_some() {
                    receiver::emit_receiver(receiver, arguments, frame, tokens, out)?;
                    constrained_token = Some(tokens.instruction_type_token(&receiver.ty).ok_or(
                        EmitError::Unsupported(
                            "a call on a type parameter with no metadata token",
                        ),
                    )?);
                } else if inherited_value_call {
                    receiver_storage =
                        emit_value_type_receiver_storage(receiver, frame, tokens, out)?;
                    if boxed_receiver.is_none() {
                        constrained_token =
                            Some(tokens.instruction_type_token(&receiver.ty).ok_or(
                                EmitError::Unsupported(
                                    "a virtual call on a value type with no metadata token",
                                ),
                            )?);
                    }
                } else if value_type_receiver.is_some() && readonly_field_path(receiver, tokens)
                    && (tokens.constant_model.get_by_symbol(&receiver.ty).is_some_and(|info| info.is_readonly_struct())
                        || tokens.language_version >= lamella_syntax::version::LanguageVersion::CSharp8
                            && method.has_readonly_receiver(&tokens.constant_model))
                {
                    // The async lowering keeps a field path across a suspension.
                    // Only a readonly call can use its address directly.
                    emit_input_address(receiver, frame, tokens, out)?;
                } else if value_type_receiver.is_some() {
                    emit_value_type_receiver(receiver, frame, tokens, out)?;
                } else {
                    emit_expression(receiver, frame, tokens, out)?;
                }
            }
            _ => emit_expression(callee, frame, tokens, out)?,
        }
    }
    let (fixed_args, extras) = split_vararg_arguments(arguments);
    // A temporary only this call holds cannot be written by its arguments, so its value is
    // already the copy 14.4.3 would make after them, and the arguments need not wait.
    let copy_after_arguments = boxed_receiver.is_some()
        && !(own_override.is_some() && receiver_storage == ReceiverStorage::FreshTemporary);
    let mut argument_slots = Vec::new();
    for argument in fixed_args.iter().chain(extras.into_iter().flatten()) {
        emit_argument(argument, frame, tokens, out)?;
        if copy_after_arguments {
            let ty = match &argument.kind {
                BoundExprKind::Ref { operand, .. } => TypeSymbol::ByRef(Box::new(operand.ty.clone())),
                _ => argument.ty.clone(),
            };
            let slot = frame.reserve_local(&ty);
            out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
            argument_slots.push(slot);
        }
    }
    if let Some(receiver_type) = boxed_receiver {
        // Edition 2, 14.4.3, evaluates arguments before boxing. Keep the receiver's
        // address across their evaluation so their writes are visible in the copy;
        // a readonly field or rvalue already has its own temporary receiver storage.
        if own_override.is_none() {
            emit_load_indirect(receiver_type, tokens, out)?;
            let token =
                tokens
                    .instruction_type_token(receiver_type)
                    .ok_or(EmitError::Unsupported(
                        "boxing an inherited method receiver with no metadata token",
                    ))?;
            out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
        } else if receiver_storage == ReceiverStorage::Variable {
            // The copy the box would hold, in a temporary only this call names: the override's
            // writes to `this` reach the copy, never the variable.
            emit_load_indirect(receiver_type, tokens, out)?;
            let copy = frame.reserve_local(receiver_type);
            out.push(Instruction::new(Opcode::Stloc, Operand::Variable(copy)));
            out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(copy)));
        }
        for slot in argument_slots {
            out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
        }
    }
    let token = match (own_override, method.instantiation.as_deref()) {
        (Some(value_type), _) => tokens
            .method(value_type, &method.name, &method.parameters)
            .ok_or(EmitError::Unsupported(
                "a value type's own override that the pre-pass did not mint",
            ))?,
        (None, Some(instantiation)) => tokens
            .method(
                &method.declaring_type,
                &method.name,
                &generic_site_lookup_params(
                    generic_definition_parameters(method, instantiation),
                    &instantiation.arguments,
                ),
            )
            .ok_or(EmitError::Unsupported(
                "a generic call whose instantiation could not be minted",
            ))?,
        (None, None) => {
            let lookup_params = match extras {
                Some(extras) => vararg_lookup_params(&method.parameters, extras),
                None => method.parameters.clone(),
            };
            tokens
                .method(
                    &method.declaring_type,
                    &crate::tokens::conversion_key_name(&method.name, &method.return_type),
                    &lookup_params,
                )
                .or_else(|| tokens.method(&method.declaring_type, &method.name, &lookup_params))
                .ok_or(EmitError::Unsupported(
                    "call to a method outside this module",
                ))?
        }
    };
    let opcode = if own_override.is_some() {
        Opcode::Call
    } else if inherited_value_call || type_parameter_receiver.is_some() {
        Opcode::Callvirt
    } else if method.is_static || value_type_receiver.is_some() || is_base_call {
        Opcode::Call
    } else {
        Opcode::Callvirt
    };
    if let Some(constrained) = constrained_token {
        out.push(Instruction::new(
            Opcode::Constrained,
            Operand::Token(constrained),
        ));
    }
    out.push(Instruction::new(opcode, Operand::Token(token)));
    Ok(())
}

/// Pushes the address of a `ref`/`out` argument variable: a byref parameter's slot
/// already holds the address (`ldarg`), otherwise it is the variable's address
/// (`ldloca`/`ldarga`/`ldflda`).
pub(crate) fn emit_ref_argument(
    operand: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let BoundExprKind::Local(name) = &operand.kind
        && let Some((slot, _)) = frame.byref(name)
    {
        out.push(slot.load());
        return Ok(());
    }
    // A read-only local must keep the field's address (ECMA-334 7th ed
    // 9.7.1, General, and 13.6.2.4, Ref local variable declarations).
    // Copying even an enclosing struct would hide later changes to the field.
    let mut source = operand;
    while let BoundExprKind::FieldAccess { receiver, field: Some(field), .. } = &source.kind
        && field.constant.is_none()
    {
        if !addressable_in_place(field, receiver, frame) {
            return emit_input_address(operand, frame, tokens, out);
        }
        if field.is_static || !is_value_type(&receiver.ty, tokens) {
            break;
        }
        source = receiver;
    }
    emit_value_type_receiver(operand, frame, tokens, out)
}

/// Lowers a field read: `ldsfld` for a static field, the receiver then `ldfld`
/// for an instance field.
fn emit_field_load(
    field: Option<&FieldReference>,
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let Some(field) = field else {
        return Err(EmitError::Unsupported(
            "a field access that did not resolve",
        ));
    };
    if let Some(value) = &field.constant {
        if let Literal::Integer { value, .. } = value
            && matches!(field.ty, TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt))
            && !tokens.is_local_definition(&field.declaring_type)
        {
            out.push(integer_constant(*value as i64, &field.ty, tokens));
            return Ok(());
        }
        return emit_literal(value, &field.ty, tokens, out);
    }
    let token = tokens
        .field(&field.declaring_type, &field.name)
        .ok_or(EmitError::Unsupported("field outside this module"))?;
    if field.is_static {
        if field.is_volatile {
            out.push(Instruction::simple(Opcode::Volatile));
        }
        out.push(Instruction::new(Opcode::Ldsfld, Operand::Token(token)));
    } else {
        emit_field_receiver(field, receiver, frame, tokens, out)?;
        if field.is_volatile {
            out.push(Instruction::simple(Opcode::Volatile));
        }
        out.push(Instruction::new(Opcode::Ldfld, Operand::Token(token)));
    }
    Ok(())
}

/// After an assignment's value is on the stack and before the store consumes it, saves a copy to
/// a fresh temp when the assignment is used as an EXPRESSION (`leave`), so its value survives the
/// store; [`load_kept`] reloads it afterward. A statement-position store passes `leave = false`
/// and this emits nothing. (14.14: an assignment expression's value is the value assigned.)
fn keep_assigned(
    leave: bool,
    value_ty: &TypeSymbol,
    frame: &Frame,
    out: &mut Vec<Instruction>,
) -> Option<u16> {
    if !leave {
        return None;
    }
    out.push(Instruction::simple(Opcode::Dup));
    let temp = frame.reserve_local(value_ty);
    out.push(Instruction::new(Opcode::Stloc, Operand::Variable(temp)));
    Some(temp)
}

/// Reloads the value [`keep_assigned`] saved, leaving it as the assignment expression's result.
fn load_kept(kept: Option<u16>, out: &mut Vec<Instruction>) {
    if let Some(temp) = kept {
        out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(temp)));
    }
}

/// Lowers a field write: the value (and receiver, if an instance field) are on the
/// stack, then `stsfld`/`stfld` stores. Shared by assignment emission. `leave` keeps the
/// assigned value on the stack (the assignment used as an expression, 14.14).
pub(crate) fn emit_field_store(
    field: Option<&FieldReference>,
    receiver: &BoundExpr,
    value: &BoundExpr,
    leave: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let Some(field) = field else {
        return Err(EmitError::Unsupported("a field store that did not resolve"));
    };
    let token = tokens
        .field(&field.declaring_type, &field.name)
        .ok_or(EmitError::Unsupported("field outside this module"))?;
    let kept = if field.is_static {
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        if field.is_volatile {
            out.push(Instruction::simple(Opcode::Volatile));
        }
        out.push(Instruction::new(Opcode::Stsfld, Operand::Token(token)));
        kept
    } else {
        emit_field_receiver(field, receiver, frame, tokens, out)?;
        emit_expression(value, frame, tokens, out)?;
        let kept = keep_assigned(leave, &value.ty, frame, out);
        if field.is_volatile {
            out.push(Instruction::simple(Opcode::Volatile));
        }
        out.push(Instruction::new(Opcode::Stfld, Operand::Token(token)));
        kept
    };
    load_kept(kept, out);
    Ok(())
}

/// The instruction that calls a property or indexer accessor on `receiver`: `call` for a static
/// accessor, for a value-type receiver (whose accessor takes `this` by address) and for a `base`
/// receiver, which names the base class's accessor and must not dispatch to an override of it
/// (ECMA-334 14.5.8); `callvirt` for every other instance receiver.
///
/// One rule for every accessor call: a property read, a property write, an indexer write, and both
/// calls of a compound assignment's read-modify-write.
pub(crate) fn accessor_call_opcode(
    is_static: bool,
    value_type_receiver: bool,
    receiver: &BoundExpr,
) -> Opcode {
    if is_static || value_type_receiver || is_base(receiver) {
        Opcode::Call
    } else {
        Opcode::Callvirt
    }
}

/// Lowers a property read: the receiver (for an instance property) then a call to
/// the `get_Name` accessor. A static property is accessed through its type.
fn emit_property_load(
    receiver: &BoundExpr,
    declaring_type: &TypeSymbol,
    name: &str,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if name == "Length" && matches!(&receiver.ty, TypeSymbol::Array { rank: 1, .. }) {
        emit_expression(receiver, frame, tokens, out)?;
        out.push(Instruction::simple(Opcode::Ldlen));
        out.push(Instruction::simple(Opcode::ConvI4));
        return Ok(());
    }
    let is_static = matches!(receiver.kind, BoundExprKind::TypeReference(_));
    let value_type_receiver = !is_static && is_value_type(&receiver.ty, tokens);
    if !is_static {
        if value_type_receiver {
            emit_value_type_receiver(receiver, frame, tokens, out)?;
        } else {
            emit_expression(receiver, frame, tokens, out)?;
        }
    }
    let token = tokens
        .method(declaring_type, &accessor_name("get_", name), &[])
        .ok_or(EmitError::Unsupported(
            "property getter outside this module",
        ))?;
    let opcode = accessor_call_opcode(is_static, value_type_receiver, receiver);
    out.push(Instruction::new(opcode, Operand::Token(token)));
    Ok(())
}

/// Lowers a property write: the receiver (for an instance property) and value,
/// then a call to the `set_Name` accessor. Shared by assignment emission.
pub(crate) fn emit_property_store(
    property_ty: &TypeSymbol,
    receiver: &BoundExpr,
    declaring_type: &TypeSymbol,
    name: &str,
    value: &BoundExpr,
    leave: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let is_static = matches!(receiver.kind, BoundExprKind::TypeReference(_));
    let value_type_receiver = !is_static && is_value_type(&receiver.ty, tokens);
    if !is_static {
        if value_type_receiver {
            emit_value_type_receiver(receiver, frame, tokens, out)?;
        } else {
            emit_expression(receiver, frame, tokens, out)?;
        }
    }
    emit_expression(value, frame, tokens, out)?;
    let kept = keep_assigned(leave, &value.ty, frame, out);
    let token = tokens
        .method(
            declaring_type,
            &accessor_name("set_", name),
            core::slice::from_ref(property_ty),
        )
        .ok_or(EmitError::Unsupported(
            "property setter outside this module",
        ))?;
    let opcode = accessor_call_opcode(is_static, value_type_receiver, receiver);
    out.push(Instruction::new(opcode, Operand::Token(token)));
    load_kept(kept, out);
    Ok(())
}

/// Lowers an indexer write `obj[indices] = value`: the receiver, the indices, then the value,
/// then a call to the resolved `set_` accessor. Mirrors [`emit_property_store`] with the index
/// arguments pushed between the receiver and the value. `leave` keeps the assigned value on the
/// stack (the assignment used as an expression, 14.14) via the same dup-to-temp/reload as the
/// other stores -- exactly csc's `dup; stloc; callvirt set_Item; ldloc`.
pub(crate) fn emit_indexer_store(
    receiver: &BoundExpr,
    indices: &[BoundExpr],
    setter: &MethodReference,
    value: &BoundExpr,
    leave: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let value_type_receiver = is_value_type(&receiver.ty, tokens);
    if value_type_receiver && readonly_field_path(receiver, tokens)
        && (tokens.constant_model.get_by_symbol(&receiver.ty).is_some_and(|info| info.is_readonly_struct())
            || tokens.language_version >= lamella_syntax::version::LanguageVersion::CSharp8
                && setter.has_readonly_receiver(&tokens.constant_model))
    {
        // The async lowering keeps a field path across a suspension, as for a call: a readonly
        // setter uses the field's address, so the store sees what the index's evaluation wrote.
        emit_input_address(receiver, frame, tokens, out)?;
    } else if value_type_receiver {
        emit_value_type_receiver(receiver, frame, tokens, out)?;
    } else {
        emit_expression(receiver, frame, tokens, out)?;
    }
    for index in indices {
        emit_argument(index, frame, tokens, out)?;
    }
    emit_expression(value, frame, tokens, out)?;
    let kept = keep_assigned(leave, &value.ty, frame, out);
    let token = tokens
        .method(&setter.declaring_type, &setter.name, &reference_lookup_params(setter))
        .ok_or(EmitError::Unsupported("indexer setter outside this module"))?;
    let opcode = accessor_call_opcode(false, value_type_receiver, receiver);
    out.push(Instruction::new(opcode, Operand::Token(token)));
    load_kept(kept, out);
    Ok(())
}

/// How an initializer's members reach the object they store into.
///
/// **THE PATH IS RE-EMITTED FOR EVERY MEMBER RATHER THAN PUSHED ONCE, AND THAT IS WHAT MAKES THE
/// VALUE-TYPE CASE EXPRESSIBLE AT ALL.** A reference could sit on the stack across a whole member
/// list, but a value type's members store through a managed pointer, and that pointer has to be
/// taken again for each store. Re-pushing serves both kinds, so one rule covers them and the
/// nested cases fall out of it. It is also why no member list ends in a `pop`: each member's push
/// is consumed exactly by its own store.
#[derive(Clone)]
struct InitTarget {
    /// Where the path starts.
    root: InitRoot,
    /// The steps from the root down to the object being initialized -- a field load, a field
    /// ADDRESS load, or a property read -- in order.
    steps: Vec<Instruction>,
    /// Whether the path leaves a managed POINTER rather than an object reference, which is what
    /// chooses how an accessor on it is called.
    addressed: bool,
}

/// Where an initializer's target path begins.
#[derive(Clone, Copy)]
enum InitRoot {
    /// A reference type's newly constructed object, left on the stack beneath the initializer.
    Stack,
    /// A value type being built in a local, addressed with `ldloca`.
    Address(u16),
    /// Nothing: the steps reach the object from the start.
    Path,
}

impl InitTarget {
    /// The object a `newobj` left on the stack.
    fn stack() -> InitTarget {
        InitTarget {
            root: InitRoot::Stack,
            steps: Vec::new(),
            addressed: false,
        }
    }

    /// A value type being built in local `slot`.
    fn address(slot: u16) -> InitTarget {
        InitTarget {
            root: InitRoot::Address(slot),
            steps: Vec::new(),
            addressed: true,
        }
    }

    /// This path with one more step -- the member an inner initializer targets. `addressed` says
    /// whether that step leaves a pointer or a reference.
    fn stepped(&self, step: Instruction, addressed: bool) -> InitTarget {
        let mut steps = self.steps.clone();
        steps.push(step);
        InitTarget {
            root: self.root,
            steps,
            addressed,
        }
    }

    /// Pushes the object this path names, ready for one member's store.
    fn push(&self, out: &mut Vec<Instruction>) {
        match self.root {
            InitRoot::Stack => out.push(Instruction::simple(Opcode::Dup)),
            InitRoot::Address(slot) => {
                out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
            }
            InitRoot::Path => {}
        }
        out.extend(self.steps.iter().cloned());
    }

    /// The opcode that calls an accessor on the object this path names. A value type's accessor
    /// is called directly on its address; there is no receiver to dispatch on.
    fn accessor_call(&self) -> Opcode {
        if self.addressed {
            Opcode::Call
        } else {
            Opcode::Callvirt
        }
    }
}

/// Whether `receiver` is a `base` access, whose member is called without a virtual dispatch.
fn is_base(receiver: &BoundExpr) -> bool {
    matches!(receiver.kind, BoundExprKind::Base | BoundExprKind::BaseOf(_))
}

/// Lowers an object or collection initializer against `target`, the path to the object its
/// members store into. Leaves the stack as it found it.
///
/// ```text
/// <target> ; <value> ; stfld C::F           a field
/// <target> ; <value> ; callvirt C::set_P    a property
/// <target> ; <value> ; callvirt C::Add      a collection element
/// <target> ; ldfld C::F ; <members...>      a NESTED initializer on a reference member
/// <target> ; ldflda C::F ; <members...>     a NESTED initializer on a value-type member
/// ```
///
/// **A NESTED INITIALIZER LOADS THE MEMBER AND ASSIGNS INTO IT -- IT CONSTRUCTS NOTHING.**
/// Emitting a `newobj` there would be the natural misreading, and it would silently replace
/// whatever the member already referred to.
fn emit_initializer(
    initializer: &BoundInitializer,
    target: &InitTarget,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match initializer {
        BoundInitializer::Collection(elements) => {
            for element in elements {
                let add = element
                    .add
                    .as_ref()
                    .ok_or(EmitError::Unsupported("collection element with no resolved Add"))?;
                let site = add.instantiation.as_deref().map(|instantiation| {
                    generic_site_lookup_params(
                        generic_definition_parameters(add, instantiation),
                        &instantiation.arguments,
                    )
                });
                let token = tokens
                    .method(
                        &add.declaring_type,
                        &add.name,
                        site.as_deref().unwrap_or(&add.parameters),
                    )
                    .ok_or(EmitError::Unsupported("collection Add outside this module"))?;
                target.push(out);
                for argument in &element.arguments {
                    emit_argument(argument, frame, tokens, out)?;
                }
                out.push(Instruction::new(target.accessor_call(), Operand::Token(token)));
                if !add.return_type.is_void() {
                    out.push(Instruction::simple(Opcode::Pop));
                }
            }
            Ok(())
        }
        BoundInitializer::Object(members) => {
            for member in members {
                emit_member_initializer(member, target, frame, tokens, out)?;
            }
            Ok(())
        }
    }
}

/// Lowers one `name = value` against `target`, leaving the stack as it found it.
fn emit_member_initializer(
    member: &BoundMemberInitializer,
    target: &InitTarget,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match (&member.target, &member.value) {
        (BoundInitializerTarget::Field(field), BoundMemberInitializerValue::Expression(value)) => {
            let token = tokens
                .field(&field.declaring_type, &field.name)
                .ok_or(EmitError::Unsupported("initializer field outside this module"))?;
            target.push(out);
            emit_expression(value, frame, tokens, out)?;
            if field.is_volatile {
                out.push(Instruction::simple(Opcode::Volatile));
            }
            out.push(Instruction::new(Opcode::Stfld, Operand::Token(token)));
            Ok(())
        }
        (
            BoundInitializerTarget::Property {
                setter_declaring_type,
                ty,
                ..
            },
            BoundMemberInitializerValue::Expression(value),
        ) => {
            let token = tokens
                .method(
                    setter_declaring_type,
                    &accessor_name("set_", &member.name),
                    core::slice::from_ref(ty),
                )
                .ok_or(EmitError::Unsupported(
                    "initializer property setter outside this module",
                ))?;
            target.push(out);
            emit_expression(value, frame, tokens, out)?;
            out.push(Instruction::new(target.accessor_call(), Operand::Token(token)));
            Ok(())
        }
        (BoundInitializerTarget::Field(field), BoundMemberInitializerValue::Nested(nested)) => {
            let token = tokens
                .field(&field.declaring_type, &field.name)
                .ok_or(EmitError::Unsupported("initializer field outside this module"))?;
            let addressed = is_value_type(&field.ty, tokens);
            let step = Instruction::new(
                if addressed {
                    Opcode::Ldflda
                } else {
                    Opcode::Ldfld
                },
                Operand::Token(token),
            );
            emit_initializer(nested, &target.stepped(step, addressed), frame, tokens, out)
        }
        (
            BoundInitializerTarget::Property {
                setter_declaring_type,
                ty,
                ..
            },
            BoundMemberInitializerValue::Nested(nested),
        ) => {
            if is_value_type(ty, tokens) {
                return Err(EmitError::Unsupported(
                    "a nested initializer on a value-typed property",
                ));
            }
            let token = tokens
                .method(setter_declaring_type, &accessor_name("get_", &member.name), &[])
                .ok_or(EmitError::Unsupported(
                    "initializer property getter outside this module",
                ))?;
            let step = Instruction::new(target.accessor_call(), Operand::Token(token));
            emit_initializer(nested, &target.stepped(step, false), frame, tokens, out)
        }
        (BoundInitializerTarget::Unresolved, _) => Err(EmitError::Unsupported(
            "an initializer member that did not resolve",
        )),
    }
}

/// The `get_`/`set_` accessor method name for a property.
pub(crate) fn accessor_name(prefix: &str, property: &str) -> String {
    let mut name = String::from(prefix);
    name.push_str(property);
    name
}

// A pointer has the range of nuint. A checked conversion to or from nint
// tests the sign bit (C# 9.0 proposal, Native-sized integers, Conversions).
fn emit_native_pointer_cast(
    from: &TypeSymbol,
    to: &TypeSymbol,
    checked: bool,
    out: &mut Vec<Instruction>,
) -> Result<bool, EmitError> {
    use TypeSymbol::{Pointer, Special};
    let unsigned = Special(SpecialType::NUInt);
    match (from, to) {
        (Pointer(_), Special(SpecialType::NUInt)) | (Special(SpecialType::NUInt), Pointer(_)) => {
            Ok(true)
        }
        (Pointer(_), Special(SpecialType::NInt)) => emit_native_conversion(&unsigned, to, checked, out),
        (Special(SpecialType::NInt), Pointer(_)) => emit_native_conversion(from, &unsigned, checked, out),
        _ => Ok(false),
    }
}

/// Emits an explicit cast from `from` to `to`. Numeric casts use the underlying
/// types of any participating enums (ECMA-334 2nd ed 13.2.2; 4th ed 13.2.2).
/// Identity conversions emit nothing, including the steps between an unboxed
/// enum and its underlying type (ECMA-335 1st ed II.13.3; 4th ed II.14.3).
/// Reference casts, boxing, and unboxing retain the declared types.
fn emit_cast(
    from: &TypeSymbol,
    to: &TypeSymbol,
    checked: bool,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if from == to {
        return Ok(());
    }
    if emit_native_pointer_cast(from, to, checked, out)? {
        return Ok(());
    }
    if matches!(to, TypeSymbol::Pointer(_)) {
        match from {
            TypeSymbol::Pointer(_) => {}
            TypeSymbol::Special(
                SpecialType::UInt32 | SpecialType::UInt64 | SpecialType::UInt16 | SpecialType::Byte,
            ) => out.push(Instruction::simple(Opcode::ConvU)),
            _ => out.push(Instruction::simple(Opcode::ConvI)),
        }
        return Ok(());
    }
    if matches!(from, TypeSymbol::Pointer(_)) {
        if let TypeSymbol::Special(target) = to {
            let opcode = match target {
                SpecialType::UInt64 | SpecialType::Int64 => Opcode::ConvU8,
                SpecialType::UInt32 => Opcode::ConvU4,
                SpecialType::Int32 => Opcode::ConvI4,
                SpecialType::SByte => Opcode::ConvI1,
                SpecialType::Byte => Opcode::ConvU1,
                SpecialType::Int16 => Opcode::ConvI2,
                SpecialType::UInt16 => Opcode::ConvU2,
                _ => return Err(EmitError::Unsupported("this pointer cast is not lowered")),
            };
            out.push(Instruction::simple(opcode));
            return Ok(());
        }
        return Err(EmitError::Unsupported("this pointer cast is not lowered"));
    }
    if is_value_type(to, tokens) && !is_value_type(from, tokens) {
        let token = tokens.instruction_type_token(to).ok_or(EmitError::Unsupported(
            "unboxing to a value type with no metadata token",
        ))?;
        out.push(Instruction::new(Opcode::Unbox, Operand::Token(token)));
        out.push(Instruction::new(Opcode::Ldobj, Operand::Token(token)));
        return Ok(());
    }
    // A cast TO A TYPE PARAMETER is `unbox.any`, whatever the parameter's constraints: its
    // instantiation decides at run time whether the value is unboxed or the reference is cast
    // (ECMA-335 4th ed III.4.33). `unbox` cannot name a type parameter at all, and `castclass !T` leaves a
    // value-type instantiation's value boxed. A source that travels as a box itself -- a value, or
    // another type parameter -- is boxed first, so `(U)t` is `box !T; unbox.any !U`.
    if matches!(to, TypeSymbol::Parameter(_)) {
        if boxes_to_a_reference(from, tokens) {
            let box_token = tokens.instruction_type_token(from).ok_or(EmitError::Unsupported(
                "boxing the source of a cast to a type parameter with no metadata token",
            ))?;
            out.push(Instruction::new(Opcode::Box, Operand::Token(box_token)));
        }
        let token = tokens.instruction_type_token(to).ok_or(EmitError::Unsupported(
            "a cast to a type parameter with no metadata token",
        ))?;
        out.push(Instruction::new(Opcode::UnboxAny, Operand::Token(token)));
        return Ok(());
    }
    if matches!(to, TypeSymbol::Special(SpecialType::String)) {
        let token = tokens.instruction_type_token(to).ok_or(EmitError::Unsupported(
            "a cast to string with no metadata token",
        ))?;
        out.push(Instruction::new(Opcode::Castclass, Operand::Token(token)));
        return Ok(());
    }
    if matches!(to, TypeSymbol::Special(SpecialType::Object)) {
        if boxes_to_a_reference(from, tokens) {
            let token = tokens.instruction_type_token(from).ok_or(EmitError::Unsupported(
                "boxing to object with no metadata token",
            ))?;
            out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
        }
        return Ok(());
    }
    let target_special = match to {
        TypeSymbol::Special(special) => Some(*special),
        _ if tokens.is_enum(to) => Some(tokens.enum_underlying(to).unwrap_or(SpecialType::Int32)),
        _ => None,
    };
    if let Some(target_special) = target_special {
        let source = conversion_operand_type(from, tokens);
        let target = TypeSymbol::Special(target_special);
        if source == target {
            return Ok(());
        }
        if checked && emit_native_conversion(&source, &target, true, out)? {
            return Ok(());
        }
        // A checked conversion to an integral type throws when the value is outside
        // the target range (ECMA-334 2nd ed 13.2.1; 4th ed 13.2.1). The `.un` form
        // treats the source as unsigned (ECMA-335 1st ed III.3.29; 4th ed III.3.29).
        if checked {
            let unsigned_source =
                matches!(&source, TypeSymbol::Special(special) if special.is_unsigned());
            if let Some(ovf) = checked_overflow_conversion(target_special, unsigned_source) {
                out.push(Instruction::simple(ovf));
                return Ok(());
            }
        }
        return emit_numeric_conversion(&source, &target, out);
    }
    if boxes_to_a_reference(from, tokens) {
        let token = tokens.instruction_type_token(from).ok_or(EmitError::Unsupported(
            "boxing to an interface with no metadata token",
        ))?;
        out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
        return Ok(());
    }
    let to_reference = matches!(to, TypeSymbol::Array { .. })
        || (matches!(to, TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. })
            && !is_value_type(to, tokens));
    if to_reference {
        let token = tokens.instruction_type_token(to).ok_or(EmitError::Unsupported(
            "a cast to a reference type with no metadata token",
        ))?;
        out.push(Instruction::new(Opcode::Castclass, Operand::Token(token)));
        return Ok(());
    }
    Err(EmitError::Unsupported("this cast is not lowered yet"))
}

/// Evaluates a [`BoundExprKind::Sequence`]'s spilled operands left to right into fresh locals, then
/// opens the scope in which the sequence's value names them as `Temp`s. The caller emits the value,
/// as an expression or as a statement, and then closes the scope with [`Frame::close_temp_scope`].
///
/// Every operand is evaluated before the scope opens, so an operand may name an OUTER sequence's
/// temporaries and never its own sequence's.
pub(crate) fn open_sequence(
    spilled: &[BoundExpr],
    value: Option<&BoundExpr>,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let mut slots = Vec::with_capacity(spilled.len());
    for operand in spilled {
        if deconstruction::emit_holder(operand, frame, tokens, out)? { continue; }
        if slots.is_empty() && let Some(place) = receiver::saved_receiver(operand, value) {
            receiver::emit_receiver(place, &spilled[1..], frame, tokens, out)?;
        } else {
            emit_argument(operand, frame, tokens, out)?;
        }
        // A setter runs in order with the other operands but supplies no temporary.
        if operand.ty.is_void() {
            continue;
        }
        let ty = match &operand.kind {
            BoundExprKind::Ref { operand, .. } => TypeSymbol::ByRef(Box::new(operand.ty.clone())),
            _ => operand.ty.clone(),
        };
        let slot = frame.reserve_local(&ty);
        out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
        slots.push(slot);
    }
    frame.open_temp_scope();
    for slot in slots {
        frame.bind_temp(slot);
    }
    Ok(())
}

/// Emits `box !T` when `ty` is a bare type parameter of the body being emitted, and nothing
/// otherwise. A reference comparison converts its operand to `object`, and for a type parameter
/// that conversion is a box.
///
/// It is keyed on the bound type parameter rather than on [`is_value_type`], which answers
/// NO for a type parameter: a `T` is neither a struct nor an enum in the token tables, so a box
/// gated on that predicate is skipped for exactly the types that need one.
fn box_type_parameter(
    ty: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if !matches!(ty, TypeSymbol::Parameter(_)) {
        return Ok(());
    }
    let token = tokens
        .instruction_type_token(ty)
        .ok_or(EmitError::Unsupported(
            "boxing a type parameter for a reference comparison with no metadata token",
        ))?;
    out.push(Instruction::new(Opcode::Box, Operand::Token(token)));
    Ok(())
}

/// Whether converting `ty` to `object` or to an interface must emit `box`.
///
/// **A TYPE PARAMETER BOXES HERE EVEN THOUGH IT IS NOT A VALUE TYPE**, and that is the difference
/// between a program that runs and one the runtime refuses to load. `T` is decided per
/// instantiation, so the compiler cannot know which conversion it is -- and `box !n` is the answer
/// for BOTH: it copies a value type onto the heap and is a no-op returning the same reference for a
/// reference type (III.4.1). Omitting it leaves a `!0` on the stack where the callee's signature
/// says `object`, which is not a type error the emitter can see and IS one the verifier reports as
/// `InvalidProgramException` at the first call.
///
/// Stated once and used at every boxing site, because the value-type test and the parameter test
/// answer the same question and a site that asks only the first one silently emits the shorter,
/// wrong sequence.
fn boxes_to_a_reference(ty: &TypeSymbol, tokens: &Tokens) -> bool {
    is_value_type(ty, tokens) || matches!(ty, TypeSymbol::Parameter(_))
}

/// Whether `ty` is a value type that boxes/unboxes by token: a numeric/`bool`/`char`
/// primitive, or a module struct or enum (an enum boxes/unboxes as its own type, so
/// `(Color)someObject` is `unbox.any Color`).
pub(crate) fn is_value_type(ty: &TypeSymbol, tokens: &Tokens) -> bool {
    match ty {
        TypeSymbol::Special(special) => !matches!(
            special,
            SpecialType::Object | SpecialType::String | SpecialType::Void | SpecialType::Null
        ),
        _ => tokens.is_struct(ty) || tokens.is_enum(ty),
    }
}

/// The value type whose OWN override a call of an inherited `object` member is emitted against:
/// `Some` when the language version invokes that member on a copy of a value receiver and the
/// receiver's type declares the override itself.
///
/// ECMA-334 2nd edition 14.3 leaves overrides out of member lookup, so such a call names the
/// inherited `object` declaration, and 14.4.3 invokes it on a boxed copy of the value, made after
/// the arguments are evaluated, through the most derived implementation (17.5.3). A struct is
/// sealed, so an override it declares IS that implementation, and 14.4.3.1 makes the boxed copy's
/// variable `this`. Nothing can reach the box once the call returns, so calling the override
/// directly on a copy of the value, made at the same point, is the same invocation without the
/// allocation. A member the struct inherits from `System.ValueType`, `System.Enum` or
/// `System.Object` has no implementation in the struct and keeps the box, and so does a `base`
/// call, which names its base's member on purpose.
pub(crate) fn own_override_target<'a>(
    method: &lamella_binder::MethodReference,
    receiver: Option<&BoundExpr>,
    tokens: &'a Tokens,
) -> Option<&'a TypeSymbol> {
    let receiver = receiver?;
    if !tokens
        .language_version
        .inherited_object_call_boxes_receiver()
        || method.is_static
        || method.instantiation.is_some()
        || method.declaring_instantiation.is_some()
        || is_base(receiver)
        || !is_value_type(&receiver.ty, tokens)
        || matches!(&receiver.ty, TypeSymbol::Parameter(_))
        || same_type(&method.declaring_type, &receiver.ty)
    {
        return None;
    }
    tokens.value_override(&receiver.ty, &method.name, &method.parameters)
}

/// Whether two type symbols denote the same type, treating a predefined `Special`
/// type and its `System.<Name>` spelling as equal. The binder names a method's
/// declaring type by its model identity (`System.Int32`) while a value's static type
/// is a `Special` (`Int32`); a value-type call must see those as one type to pick a
/// direct `call` on the value's address over a needless box.
fn same_type(a: &TypeSymbol, b: &TypeSymbol) -> bool {
    if a == b {
        return true;
    }
    match (canonical_name(a), canonical_name(b)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// A type's `(namespace, name)`, mapping a `Special` to its `System.<Name>` identity
/// and a simple `Named` to its parts. `None` for arrays, byrefs, and the error type.
fn canonical_name(ty: &TypeSymbol) -> Option<(String, String)> {
    match ty {
        TypeSymbol::Special(special) => {
            let (namespace, name) = special.full_name();
            Some((namespace.into(), name.into()))
        }
        TypeSymbol::Named(parts) => {
            let (name, namespace_parts) = parts.split_last()?;
            let mut namespace = String::new();
            for part in namespace_parts {
                if !namespace.is_empty() {
                    namespace.push('.');
                }
                namespace.push_str(part);
            }
            Some((namespace, String::from(&**name)))
        }
        _ => None,
    }
}

/// Emits the instruction (if any) for a conversion from `from` to `target`.
fn emit_conversion(
    conversion: ConversionKind,
    from: &TypeSymbol,
    target: &TypeSymbol,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match conversion {
        ConversionKind::ImplicitNumeric => emit_numeric_conversion(from, target, out),
        ConversionKind::ImplicitReference => Ok(()),
        ConversionKind::Boxing => Err(EmitError::Unsupported("boxing (needs a metadata token)")),
    }
}

/// The type a numeric conversion actually operates on: an enum's UNDERLYING integral type, and
/// `ty` unchanged otherwise.
///
/// **ONE IMPLEMENTATION, CALLED FOR BOTH ENDS OF A CONVERSION.** An enum is its underlying type on
/// the source side exactly as it is on the target side (ECMA-335 II.14.3). Deciding the two ends
/// separately -- the target by an arm that hardcodes `conv.i4`, the source by a signedness test
/// that only recognizes a primitive -- makes a `uint`-backed enum widening to `long` sign-extend.
fn conversion_operand_type(ty: &TypeSymbol, tokens: &Tokens) -> TypeSymbol {
    match tokens.enum_underlying(ty) {
        Some(underlying) => TypeSymbol::Special(underlying),
        None => ty.clone(),
    }
}

/// Emits the `conv.*` that produces numeric `target` from a value of numeric `source` on the
/// stack. An unsigned source widens to a wider integer without sign extension (`uint` to `long`
/// is `conv.u8`, III.3.19), and a `uint` or `ulong` reaches a floating-point type through
/// `conv.r.un` -- which reads the source integer as unsigned (III.3.31) -- before narrowing; a
/// signed source, and any same-or-narrowing integral target, use the plain width-keyed `conv.*`
/// (III.3.17).
///
///
/// The one rule for a numeric conversion: a cast, an implicit conversion the binder inserts and the
/// widened right-hand side of a compound assignment all reach it, so the source's signedness is
/// asked in one place.
pub(crate) fn emit_numeric_conversion(
    source: &TypeSymbol,
    target: &TypeSymbol,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if emit_native_conversion(source, target, false, out)? {
        return Ok(());
    }
    let unsigned_source = matches!(source, TypeSymbol::Special(s) if s.is_unsigned());
    let top_bit_unsigned = matches!(
        source,
        TypeSymbol::Special(SpecialType::UInt32 | SpecialType::UInt64)
    );
    if unsigned_source {
        if let TypeSymbol::Special(target) = target {
            match target {
                SpecialType::Int64 => {
                    out.push(Instruction::simple(Opcode::ConvU8));
                    return Ok(());
                }
                SpecialType::Single if top_bit_unsigned => {
                    out.push(Instruction::simple(Opcode::ConvRUn));
                    out.push(Instruction::simple(Opcode::ConvR4));
                    return Ok(());
                }
                SpecialType::Double if top_bit_unsigned => {
                    out.push(Instruction::simple(Opcode::ConvRUn));
                    out.push(Instruction::simple(Opcode::ConvR8));
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    // THE MIRROR OF THE ARM ABOVE, AND THE SOURCE'S SIGNEDNESS IS WHAT PICKS IT. An UNSIGNED source
    // widening to `long` takes `conv.u8` so it zero-extends; a SIGNED source widening to `ulong`
    // must take `conv.i8` so it SIGN-extends. A width-keyed table chosen by the TARGET alone cannot
    // express that: `ulong` would reach `conv.u8` whatever it converted from, zero-extending the
    // int32 on the stack, and `unchecked((ulong)(sbyte)-1)` would answer 0x00000000FFFFFFFF where
    // C# requires ulong.MaxValue.
    //
    // THE 32-BIT TARGET NEEDS NO SUCH ARM. `(uint)(sbyte)-1` is already correct: the sbyte sits on
    // the stack sign-extended to int32, and `conv.u4` keeps its low 32 bits.
    //
    // INTEGRAL SOURCES ONLY, named rather than inferred from "not unsigned": a `double` or `float`
    // converting to `ulong` must still truncate through `conv.u8`, and sign-extending one would be
    // its own wrong answer.
    if let (TypeSymbol::Special(source), TypeSymbol::Special(SpecialType::UInt64)) = (source, target)
    {
        if matches!(
            source,
            SpecialType::SByte | SpecialType::Int16 | SpecialType::Int32 | SpecialType::Int64
        ) {
            out.push(Instruction::simple(Opcode::ConvI8));
            return Ok(());
        }
    }

    out.push(Instruction::simple(numeric_conversion(target)?));
    Ok(())
}

fn emit_native_conversion(
    source: &TypeSymbol,
    target: &TypeSymbol,
    checked: bool,
    out: &mut Vec<Instruction>,
) -> Result<bool, EmitError> {
    use lamella_binder::NativeConversionStep::{Convert, DecimalOperator, KeepBits, UnsignedReal};
    let (TypeSymbol::Special(from), TypeSymbol::Special(to)) = (source, target) else {
        return Ok(false);
    };
    let Some(conversion) = lamella_binder::native_conversion(*from, *to) else {
        return Ok(false);
    };
    let opcode = match conversion.step {
        DecimalOperator(_) => {
            return Err(EmitError::Unsupported("native decimal conversion without its operator"));
        }
        _ if checked && !conversion.implicit => checked_overflow_conversion(*to, from.is_unsigned())
            .ok_or(EmitError::Unsupported("checked native integer conversion"))?,
        KeepBits => return Ok(true),
        Convert(ty) => numeric_conversion(&TypeSymbol::Special(ty))?,
        UnsignedReal(ty) => {
            out.push(Instruction::simple(Opcode::ConvRUn));
            numeric_conversion(&TypeSymbol::Special(ty))?
        }
    };
    out.push(Instruction::simple(opcode));
    Ok(true)
}

/// The `conv.*` opcode that produces a value of the numeric `target` type.
pub(crate) fn numeric_conversion(target: &TypeSymbol) -> Result<Opcode, EmitError> {
    let TypeSymbol::Special(special) = target else {
        return Err(EmitError::Unsupported(
            "numeric conversion to a non-primitive",
        ));
    };
    Ok(match special {
        SpecialType::SByte => Opcode::ConvI1,
        SpecialType::Byte => Opcode::ConvU1,
        SpecialType::Int16 => Opcode::ConvI2,
        SpecialType::UInt16 | SpecialType::Char => Opcode::ConvU2,
        SpecialType::Int32 => Opcode::ConvI4,
        SpecialType::UInt32 => Opcode::ConvU4,
        SpecialType::NInt => Opcode::ConvI,
        SpecialType::NUInt => Opcode::ConvU,
        SpecialType::Int64 => Opcode::ConvI8,
        SpecialType::UInt64 => Opcode::ConvU8,
        SpecialType::Single => Opcode::ConvR4,
        SpecialType::Double => Opcode::ConvR8,
        _ => {
            return Err(EmitError::Unsupported(
                "numeric conversion to a non-numeric type",
            ));
        }
    })
}

/// Narrows an int-width stack value back to a sub-int type's width (`conv.u1`/`conv.i2`/...),
/// so an operation defined in the narrower type wraps correctly (e.g. a `byte`-backed enum at
/// 256). A no-op for int/uint/long/ulong (already the right width) and any non-sub-int type.
fn narrow_subint(ty: &TypeSymbol, out: &mut Vec<Instruction>) {
    if matches!(ty, TypeSymbol::Special(special) if is_subint(*special)) {
        if let Ok(op) = numeric_conversion(ty) {
            out.push(Instruction::simple(op));
        }
    }
}

/// Whether `special` is narrower than `int` -- `sbyte`, `byte`, `short`, `ushort` or `char` -- so its
/// arithmetic runs on the 32-bit stack and a result narrows back to its width.
pub(crate) fn is_subint(special: SpecialType) -> bool {
    matches!(
        special,
        SpecialType::SByte
            | SpecialType::Byte
            | SpecialType::Int16
            | SpecialType::UInt16
            | SpecialType::Char
    )
}

/// Emits the address of a local or parameter (`ldloca`/`ldarga`), for accessing a
/// field of a value type in place.
fn emit_local_address(
    name: &str,
    frame: &Frame,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some((slot, _)) = frame.byref(name) {
        out.push(slot.load());
        return Ok(());
    }
    match frame.slot(name) {
        Some(Slot::Argument(slot)) => {
            out.push(Instruction::new(Opcode::Ldarga, Operand::Variable(slot)));
        }
        Some(Slot::Local(slot)) => {
            out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
        }
        None => {
            return Err(EmitError::Unsupported(
                "address of a name with no frame slot",
            ));
        }
    }
    Ok(())
}

/// Emits a field-access receiver. A field of a value type (a struct) held in a local
/// or parameter is reached through its address (`ldloca`/`ldarga`), so a read avoids a
/// copy and a write stores back in place; every other receiver is emitted as a value.
pub(crate) fn emit_field_receiver(
    field: &FieldReference,
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if tokens.is_struct(&field.declaring_type) {
        return emit_variable_storage(receiver, frame, tokens, out).map(|_| ());
    }
    emit_expression(receiver, frame, tokens, out)
}

/// Emits the receiver of a value-type member (a field or method) as an address: a
/// local or parameter is taken by `ldloca`/`ldarga`; a nested value-type field is the
/// address of its container then `ldflda`, so a write stores in place; `this`/`base`
/// is already a managed pointer (`ldarg.0`), so it is emitted as a value.
/// Whether a field may be addressed IN PLACE here, rather than through a copy of its value.
///
/// A `readonly` field is a variable only in a constructor of the class that DECLARES it (17.4.2);
/// everywhere else it is a value, so a method called on it is handed the address of a copy and an
/// `initonly` field's address is never taken where the CLI forbids it.
///
/// **COPYING TAKES POSITIVE EVIDENCE, and the asymmetry is deliberate**, because the two mistakes
/// are not the same size. A needless copy inside a constructor LOSES the write it was meant to
/// make -- silently, since the program still compiles and runs. A needless in-place address only
/// mutates a readonly field that should have been copied. So the answer is "copy" only when the
/// field is known to belong to another type; a constructor whose owner does not match stays where
/// it was.
///
fn addressable_in_place(field: &FieldReference, receiver: &BoundExpr, frame: &Frame) -> bool {
    if !field.is_readonly {
        return true;
    }
    match frame.constructor_of() {
        None => false,
        Some((owner, in_static_constructor)) => {
            in_static_constructor == field.is_static
                && (field.is_static || matches!(receiver.kind, BoundExprKind::This))
                && lamella_binder::symbols::same_type_definition(owner, &field.declaring_type)
        }
    }
}

fn readonly_field_path(mut place: &BoundExpr, tokens: &Tokens) -> bool {
    while let BoundExprKind::FieldAccess { receiver, field: Some(field), .. } = &place.kind {
        if field.is_readonly {
            return true;
        }
        if field.is_static || !is_value_type(&receiver.ty, tokens) {
            break;
        }
        place = receiver;
    }
    false
}

pub(crate) fn emit_value_type_receiver(
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_value_type_receiver_storage(receiver, frame, tokens, out).map(|_| ())
}

/// Where [`emit_value_type_receiver`] found the storage whose address it pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceiverStorage {
    /// A variable, or storage a later read may see: a write through the address is observable.
    Variable,
    /// A compiler temporary that holds the receiver's value and is read by nothing else.
    FreshTemporary,
}

/// Copy a mutable struct before evaluating the arguments of an instance call
/// on an input parameter or a readonly reference to it
/// (ECMA-334 7th ed 12.6.6, Function member invocation).
/// A field read or a reference to the same storage still needs the original address.
fn emit_value_type_receiver_storage(
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<ReceiverStorage, EmitError> {
    emit_variable_storage(receiver, frame, tokens, out)
}

fn emit_variable_storage(
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<ReceiverStorage, EmitError> {
    const VARIABLE: ReceiverStorage = ReceiverStorage::Variable;
    match &receiver.kind {
        BoundExprKind::Local(name) => emit_local_address(name, frame, out).map(|()| VARIABLE),
        BoundExprKind::Temp(index) => {
            let slot = frame
                .temp_slot(*index)
                .ok_or(EmitError::Unsupported("a Temp outside its Sequence"))?;
            out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
            Ok(VARIABLE)
        }
        BoundExprKind::FieldAccess {
            receiver: container,
            field: Some(field),
            ..
        } if field.constant.is_none() && addressable_in_place(field, container, frame) => {
            let token =
                tokens
                    .field(&field.declaring_type, &field.name)
                    .ok_or(EmitError::Unsupported(
                        "address of a field outside this module",
                    ))?;
            if field.is_static {
                out.push(Instruction::new(Opcode::Ldsflda, Operand::Token(token)));
            } else {
                if tokens.is_struct(&container.ty) {
                    emit_variable_storage(container, frame, tokens, out)?;
                } else {
                    emit_expression(container, frame, tokens, out)?;
                }
                out.push(Instruction::new(Opcode::Ldflda, Operand::Token(token)));
            }
            Ok(VARIABLE)
        }
        BoundExprKind::This | BoundExprKind::Base => {
            out.push(Instruction::new(Opcode::Ldarg, Operand::Variable(0)));
            Ok(VARIABLE)
        }
        BoundExprKind::ElementAccess {
            receiver: pointer,
            indices,
        } if matches!(pointer.ty, TypeSymbol::Pointer(_) | TypeSymbol::ByRef(_)) => {
            let [index] = &indices[..] else {
                return Err(EmitError::Unsupported("a pointer element access with more than one index"));
            };
            emit_pointer_element_address(&receiver.ty, pointer, index, frame, tokens, out)
                .map(|()| VARIABLE)
        }
        BoundExprKind::ElementAccess {
            receiver: array,
            indices,
        } if !matches!(array.ty, TypeSymbol::Special(SpecialType::String)) => {
            emit_expression(array, frame, tokens, out)?;
            for index in indices {
                emit_native_index(index, frame, tokens, out)?;
            }
            if indices.len() == 1 {
                let element = tokens
                    .instruction_type_token(&receiver.ty)
                    .ok_or(EmitError::Unsupported("ldelema element type has no token"))?;
                out.push(Instruction::new(Opcode::Ldelema, Operand::Token(element)));
            } else {
                let token = tokens
                    .method(&array.ty, "Address", &array_int_params(indices.len()))
                    .ok_or(EmitError::Unsupported(
                        "rectangular-array Address method (ref a[i,j])",
                    ))?;
                out.push(Instruction::new(Opcode::Call, Operand::Token(token)));
            }
            Ok(VARIABLE)
        }
        BoundExprKind::Dereference { operand } => {
            emit_expression(operand, frame, tokens, out).map(|()| VARIABLE)
        }
        // A receiver that is saved for this use alone lies in a temporary of its own already, so
        // the call runs on that one and takes no second copy.
        BoundExprKind::Sequence { spilled, value } if matches!(value.kind, BoundExprKind::Temp(_)) => {
            open_sequence(spilled, Some(value), frame, tokens, out)?;
            emit_variable_storage(value, frame, tokens, out)?;
            frame.close_temp_scope();
            Ok(ReceiverStorage::FreshTemporary)
        }
        _ => emit_temporary_receiver(receiver, frame, tokens, out),
    }
}

fn emit_temporary_receiver(
    receiver: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<ReceiverStorage, EmitError> {
    emit_expression(receiver, frame, tokens, out)?;
    let slot = frame.reserve_local(&receiver.ty);
    out.push(Instruction::new(Opcode::Stloc, Operand::Variable(slot)));
    out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
    Ok(ReceiverStorage::FreshTemporary)
}

pub(crate) fn emit_local(
    name: &str,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some((slot, element)) = frame.byref(name) {
        out.push(slot.load());
        return emit_load_indirect(&element, tokens, out);
    }
    match frame.slot(name) {
        Some(Slot::Argument(slot)) => {
            out.push(Instruction::new(Opcode::Ldarg, Operand::Variable(slot)));
        }
        Some(Slot::Local(slot)) => {
            out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
        }
        None => return Err(EmitError::Unsupported("read of a name with no frame slot")),
    }
    Ok(())
}

/// Lowers `x++`/`x--`/`++x`/`--x` used in EXPRESSION position (leaving its value) for a
/// local: load; (postfix) dup; step; (prefix) dup; store. Other targets use the shared
/// read-modify-write path. Postfix leaves the old value on the stack, prefix the new.
fn emit_step_expression(
    operand: &BoundExpr,
    step: Option<&lamella_binder::ConvertingStep>,
    postfix: bool,
    increment: bool,
    checked: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let (user_step, result_conversion) = crate::method::step_tokens(step, operand, increment, tokens);
    if step.is_some() && user_step.is_none() {
        return Err(EmitError::Unsupported("resolved step operator has no token"));
    }
    if step.is_some_and(|step| step.result_conversion.is_some()) && result_conversion.is_none() {
        return Err(EmitError::Unsupported("step result conversion has no token"));
    }
    let name = match &operand.kind {
        BoundExprKind::Local(name) if frame.byref(name).is_none() => name,
        _ => {
            // Fields, elements, properties and byref variables keep the result in a temporary
            // across the store. Their receiver/address is evaluated once by emit_compound.
            let leave = if postfix {
                crate::method::Leave::Old
            } else {
                crate::method::Leave::New
            };
            return crate::method::emit_compound(
                operand,
                crate::method::step_operator(increment),
                None,
                user_step,
                result_conversion,
                checked,
                frame,
                tokens,
                out,
                leave,
            );
        }
    };
    let store = match frame.slot(name) {
        Some(Slot::Local(slot)) => Instruction::new(Opcode::Stloc, Operand::Variable(slot)),
        Some(Slot::Argument(slot)) => Instruction::new(Opcode::Starg, Operand::Variable(slot)),
        None => return Err(EmitError::Unsupported("++/-- of a name with no frame slot")),
    };
    if let Some(token) = user_step {
        if postfix {
            emit_local(name, frame, tokens, out)?;
        }
        emit_local(name, frame, tokens, out)?;
        out.push(Instruction::new(Opcode::Call, Operand::Token(token)));
        if let Some(conversion) = result_conversion {
            out.push(Instruction::new(Opcode::Call, Operand::Token(conversion)));
        }
        out.push(store);
        if !postfix {
            emit_local(name, frame, tokens, out)?;
        }
        return Ok(());
    }
    emit_local(name, frame, tokens, out)?;
    if postfix {
        out.push(Instruction::simple(Opcode::Dup));
    }
    emit_step(&operand.ty, increment, checked, frame, tokens, out)?;
    if !postfix {
        out.push(Instruction::simple(Opcode::Dup));
    }
    out.push(store);
    Ok(())
}

/// Steps the value on the stack, lifting through nullable values when necessary.
/// A numeric, enum or pointer `++`/`--` pushes a step of the
/// operand's own type, adds or subtracts it, and narrows a result narrower than `int` back to its
/// width, so the value a prefix step leaves is already narrowed. In a `checked` context integral
/// arithmetic and narrowing check for overflow in the operand's own signedness. Floating and
/// pointer steps never check (ECMA-334, 2nd edition, 14.5.12, 25.5.5 and 25.5.6). Every position
/// a step can take lowers through this.
pub(crate) fn emit_step(
    operand_ty: &TypeSymbol,
    increment: bool,
    checked: bool,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some(underlying) = lamella_binder::nullable_underlying(operand_ty) {
        // A lifted step preserves null and calls the underlying operator only for a value
        // (ECMA-334 fourth edition 14.2.7). The caller owns the target and old/new result.
        let has_value = tokens
            .method(operand_ty, "get_HasValue", &[])
            .ok_or(EmitError::Unsupported("nullable step HasValue token"))?;
        let value = tokens
            .method(operand_ty, "GetValueOrDefault", &[])
            .ok_or(EmitError::Unsupported("nullable step GetValueOrDefault token"))?;
        let ctor = tokens
            .method(operand_ty, ".ctor", core::slice::from_ref(underlying))
            .ok_or(EmitError::Unsupported("nullable step constructor token"))?;
        let saved = frame.reserve_local(operand_ty);
        out.push(Instruction::new(Opcode::Stloc, Operand::Variable(saved)));
        out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(saved)));
        out.push(Instruction::new(Opcode::Call, Operand::Token(has_value)));
        let to_null = out.len();
        out.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
        out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(saved)));
        out.push(Instruction::new(Opcode::Call, Operand::Token(value)));
        let name = if increment { "op_Increment" } else { "op_Decrement" };
        if let Some(operator) = tokens.method(underlying, name, core::slice::from_ref(underlying)) {
            out.push(Instruction::new(Opcode::Call, Operand::Token(operator)));
        } else if tokens.is_enum(underlying)
            || matches!(underlying, TypeSymbol::Special(s) if s.is_numeric() && *s != SpecialType::Decimal)
        {
            emit_step(underlying, increment, checked, frame, tokens, out)?;
        } else {
            return Err(EmitError::Unsupported("nullable step underlying operator token"));
        }
        out.push(Instruction::new(Opcode::Newobj, Operand::Token(ctor)));
        let to_end = out.len();
        out.push(Instruction::new(Opcode::Br, Operand::Target(0)));
        out[to_null].operand = Operand::Target(out.len() as u32);
        out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(saved)));
        out[to_end].operand = Operand::Target(out.len() as u32);
        return Ok(());
    }
    let step_ty = tokens
        .enum_underlying(operand_ty)
        .map_or_else(|| operand_ty.clone(), TypeSymbol::Special);
    if !matches!(&step_ty, TypeSymbol::Pointer(_))
        && !matches!(&step_ty, TypeSymbol::Special(s) if s.is_numeric() && *s != SpecialType::Decimal)
    {
        return Err(EmitError::Unsupported("a step operator with no metadata token"));
    }
    match &step_ty {
        TypeSymbol::Pointer(element) => emit_sizeof(element, tokens, out)?,
        TypeSymbol::Special(SpecialType::Single) => {
            out.push(Instruction::new(Opcode::LdcR4, Operand::Float32(1.0)));
        }
        TypeSymbol::Special(SpecialType::Double) => {
            out.push(Instruction::new(Opcode::LdcR8, Operand::Float64(1.0)));
        }
        _ => {
            out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(1)));
            if matches!(step_ty, TypeSymbol::Special(SpecialType::Int64 | SpecialType::UInt64)) {
                out.push(Instruction::simple(Opcode::ConvI8));
            }
        }
    }
    let overflow = match &step_ty {
        TypeSymbol::Special(SpecialType::Single | SpecialType::Double) => Overflow::Never,
        TypeSymbol::Special(special) if special.is_unsigned() => Overflow::Unsigned,
        TypeSymbol::Pointer(_) => Overflow::Never,
        _ => Overflow::Signed,
    };
    out.push(Instruction::simple(if increment {
        checked_or(checked, overflow, Opcode::AddOvfUn, Opcode::AddOvf, Opcode::Add)
    } else {
        checked_or(checked, overflow, Opcode::SubOvfUn, Opcode::SubOvf, Opcode::Sub)
    }));
    if let TypeSymbol::Special(special) = step_ty {
        if is_subint(special) {
            let narrow = if checked {
                checked_overflow_conversion(special, overflow == Overflow::Unsigned)
            } else {
                numeric_conversion(&step_ty).ok()
            };
            if let Some(opcode) = narrow {
                out.push(Instruction::simple(opcode));
            }
        }
    }
    Ok(())
}

/// Loads the value a managed or unmanaged pointer points AT, choosing the instruction by what the
/// referent IS: the width `ldind.*` for a primitive, `ldind.ref` for an object reference, and
/// `ldobj <token>` for everything [`whole_referent_token`] names.
///
pub(crate) fn emit_load_indirect(
    ty: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some(token) = whole_referent_token(ty, tokens)? {
        out.push(Instruction::new(Opcode::Ldobj, Operand::Token(token)));
        return Ok(());
    }
    out.push(Instruction::simple(ldind_opcode(ty)));
    Ok(())
}

/// Stores a value THROUGH a pointer, choosing the instruction by what the referent is. The store
/// half of [`emit_load_indirect`], and wrong in the same way for the same reason.
pub(crate) fn emit_store_indirect(
    ty: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let Some(token) = whole_referent_token(ty, tokens)? {
        out.push(Instruction::new(Opcode::Stobj, Operand::Token(token)));
        return Ok(());
    }
    out.push(Instruction::simple(stind_opcode(ty)));
    Ok(())
}

/// The token naming a referent that no `ldind`/`stind` moves, which is then moved whole with
/// `ldobj`/`stobj`; `None` when the width table's instruction is the right one.
///
/// **A STRUCT OR AN ENUM IS NOT A WIDTH, AND `ldind` ONLY KNOWS WIDTHS.** `ldind.*` covers the
/// primitives and `ldind.ref` covers an object reference, so a value type the table does not
/// cover is named by its token. The test is exactly that, rather than `is_struct`, which knows only
/// the types THIS MODULE declares: `decimal*` and a pointer to any imported struct reached
/// `ldind.ref` that way, and the runtime refused the method on entry.
///
fn whole_referent_token(ty: &TypeSymbol, tokens: &Tokens) -> Result<Option<Token>, EmitError> {
    if matches!(ty, TypeSymbol::Parameter(_)) {
        return tokens.type_parameter_spec(ty).map(Some).ok_or(EmitError::Unsupported(
            "a type parameter reached through a reference with no TypeSpec minted for its position",
        ));
    }
    if is_value_type(ty, tokens) && matches!(ldind_opcode(ty), Opcode::LdindRef) {
        return tokens.instruction_type_token(ty).map(Some).ok_or(EmitError::Unsupported(
            "a value type reached through a reference with no metadata token",
        ));
    }
    Ok(None)
}

pub(crate) fn ldind_opcode(ty: &TypeSymbol) -> Opcode {
    match ty {
        TypeSymbol::Special(SpecialType::Boolean | SpecialType::Byte) => Opcode::LdindU1,
        TypeSymbol::Special(SpecialType::SByte) => Opcode::LdindI1,
        TypeSymbol::Special(SpecialType::Int16) => Opcode::LdindI2,
        TypeSymbol::Special(SpecialType::UInt16 | SpecialType::Char) => Opcode::LdindU2,
        TypeSymbol::Special(SpecialType::Int32) => Opcode::LdindI4,
        TypeSymbol::Special(SpecialType::UInt32) => Opcode::LdindU4,
        TypeSymbol::Special(SpecialType::Int64 | SpecialType::UInt64) => Opcode::LdindI8,
        TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt) => Opcode::LdindI,
        TypeSymbol::Special(SpecialType::Single) => Opcode::LdindR4,
        TypeSymbol::Special(SpecialType::Double) => Opcode::LdindR8,
        _ => Opcode::LdindRef,
    }
}

/// The `stind.*` opcode that stores a value of `ty` through a managed pointer (a
/// size-keyed store, sign-agnostic).
pub(crate) fn stind_opcode(ty: &TypeSymbol) -> Opcode {
    match ty {
        TypeSymbol::Special(
            SpecialType::Boolean | SpecialType::Byte | SpecialType::SByte,
        ) => Opcode::StindI1,
        TypeSymbol::Special(SpecialType::Int16 | SpecialType::UInt16 | SpecialType::Char) => {
            Opcode::StindI2
        }
        TypeSymbol::Special(SpecialType::Int32 | SpecialType::UInt32) => Opcode::StindI4,
        TypeSymbol::Special(SpecialType::Int64 | SpecialType::UInt64) => Opcode::StindI8,
        TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt) => Opcode::StindI,
        TypeSymbol::Special(SpecialType::Single) => Opcode::StindR4,
        TypeSymbol::Special(SpecialType::Double) => Opcode::StindR8,
        _ => Opcode::StindRef,
    }
}

fn emit_literal(
    literal: &Literal,
    ty: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    match literal {
        Literal::Integer { value, .. } => emit_typed_integer(*value as i64, ty, tokens, out),
        Literal::Boolean(value) => out.push(load_i4(i32::from(*value))),
        Literal::Character(value) => out.push(load_i4(i32::from(*value))),
        Literal::Null if matches!(ty, TypeSymbol::Pointer(_)) => {
            out.push(load_i4(0));
            out.push(Instruction::simple(Opcode::ConvU));
        }
        Literal::Null => out.push(Instruction::simple(Opcode::Ldnull)),
        Literal::String(text) => {
            let token = tokens.string(text).ok_or(EmitError::Unsupported(
                "string literal was not interned before emission",
            ))?;
            out.push(Instruction::new(Opcode::Ldstr, Operand::Token(token)));
        }
        Literal::Real { bits, .. } => {
            let value = f64::from_bits(*bits);
            match ty {
                TypeSymbol::Special(SpecialType::Single) => {
                    out.push(Instruction::new(
                        Opcode::LdcR4,
                        Operand::Float32(lamella_binder::single_constant(*bits)),
                    ));
                }
                TypeSymbol::Special(SpecialType::Double) => {
                    out.push(Instruction::new(Opcode::LdcR8, Operand::Float64(value)));
                }
                _ => {
                    return Err(EmitError::Unsupported(
                        "a real literal of a non-float type",
                    ));
                }
            }
        }
        Literal::Decimal {
            lo,
            mid,
            hi,
            scale,
            negative,
        } => {
            let decimal_ty = TypeSymbol::Special(SpecialType::Decimal);
            let ctor_params = [
                TypeSymbol::Special(SpecialType::Int32),
                TypeSymbol::Special(SpecialType::Int32),
                TypeSymbol::Special(SpecialType::Int32),
                TypeSymbol::Special(SpecialType::Boolean),
                TypeSymbol::Special(SpecialType::Byte),
            ];
            let token = tokens.method(&decimal_ty, ".ctor", &ctor_params).ok_or(
                EmitError::Unsupported("the System.Decimal constructor was not minted"),
            )?;
            out.push(load_i4(*lo as i32));
            out.push(load_i4(*mid as i32));
            out.push(load_i4(*hi as i32));
            out.push(load_i4(i32::from(*negative)));
            out.push(load_i4(i32::from(*scale)));
            out.push(Instruction::new(Opcode::Newobj, Operand::Token(token)));
        }
    }
    Ok(())
}

/// Lowers `typeof(T)`: `ldtoken T` pushes a RuntimeTypeHandle, then
/// `System.Type::GetTypeFromHandle` turns it into the `System.Type`.
fn emit_typeof(
    target: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let type_token = tokens
        .instruction_type_token(target)
        .ok_or(EmitError::Unsupported("typeof of a type with no token"))?;
    out.push(Instruction::new(Opcode::Ldtoken, Operand::Token(type_token)));
    let method = tokens
        .method(
            &system_type_symbol(),
            "GetTypeFromHandle",
            &[runtime_type_handle_symbol()],
        )
        .ok_or(EmitError::Unsupported("Type::GetTypeFromHandle was not minted"))?;
    out.push(Instruction::new(Opcode::Call, Operand::Token(method)));
    Ok(())
}

/// Lowers `sizeof(T)`: a struct/enum emits the `sizeof` opcode over its token (the runtime
/// computes the size from the shared value-type layout); a primitive is its constant byte
/// size (csc likewise folds `sizeof(primitive)`).
/// Lowers `default(T)` (14.5.13): the target type's zero.
///
/// Three shapes, chosen by what the type IS rather than by what it is called:
///
/// - a REFERENCE type -- `ldnull`;
/// - a PRIMITIVE -- its zero literal, at the right width (`ldc.i4.0`, `ldc.i8 0`, `ldc.r4 0`);
/// - a VALUE type OR a TYPE PARAMETER -- a temporary, `ldloca; initobj; ldloc`.
///
/// **THE TYPE PARAMETER IS THE CASE THE OPERATOR EXISTS FOR, AND IT IS WHY THE VALUE CANNOT BE
/// FOLDED EARLIER.** `T` may close over a reference type, where the answer is `null`, or a struct,
/// where it is an all-zero value -- and one `default(T)` is both, decided per instantiation. So the
/// lowering is the one form that is correct for either: `initobj` over a token naming `!n`, which
/// the runtime resolves against the instantiation in hand.
///
/// **A BARE `T` HAS NO ORDINARY TOKEN, DELIBERATELY** -- minting one would invent a `TypeRef` to
/// a type called `T` that no assembly declares, which is a defect this compiler had and removed. It
/// is named instead by a `TypeSpec` whose blob is `ELEMENT_TYPE_VAR n` for the declaring type's
/// parameter and `ELEMENT_TYPE_MVAR n` for the method's own, pre-minted per POSITION (see
/// `Tokens::var_spec`) because emission cannot mint.
///
/// **THE BODY'S SCOPE ANSWERS WHICH ONE, AND IT IS THE ONLY LIST THAT KNOWS BOTH.** Asked of the
/// declaring type's list alone, a method's `T` was not a parameter at all: it fell through to the
/// reference-type arm, so `default(T)` in `M<T>()` was `ldnull`, and at `M<int>` a null stood where
/// 0 belongs.
fn emit_default_value(
    target: &TypeSymbol,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if matches!(target, TypeSymbol::Parameter(_)) {
        let spec = tokens.type_parameter_spec(target).ok_or(EmitError::Unsupported(
            "default of a type parameter with no TypeSpec minted for its position",
        ))?;
        let slot = frame.reserve_local(target);
        out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
        out.push(Instruction::new(Opcode::Initobj, Operand::Token(spec)));
        out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
        return Ok(());
    }
    if let TypeSymbol::Special(special) = target {
        match special {
            SpecialType::Boolean
            | SpecialType::Char
            | SpecialType::SByte
            | SpecialType::Byte
            | SpecialType::Int16
            | SpecialType::UInt16
            | SpecialType::Int32
            | SpecialType::UInt32 => {
                out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(0)));
                return Ok(());
            }
            SpecialType::NInt | SpecialType::NUInt => {
                emit_typed_integer(0, target, tokens, out);
                return Ok(());
            }
            SpecialType::Int64 | SpecialType::UInt64 => {
                out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(0)));
                out.push(Instruction::new(Opcode::ConvI8, Operand::None));
                return Ok(());
            }
            SpecialType::Single => {
                out.push(Instruction::new(Opcode::LdcR4, Operand::Float32(0.0)));
                return Ok(());
            }
            SpecialType::Double => {
                out.push(Instruction::new(Opcode::LdcR8, Operand::Float64(0.0)));
                return Ok(());
            }
            _ => {}
        }
    }
    if is_value_type(target, tokens) {
        let type_token = tokens.instruction_type_token(target).ok_or(EmitError::Unsupported(
            "default of a value type with no metadata token",
        ))?;
        let slot = frame.reserve_local(target);
        out.push(Instruction::new(Opcode::Ldloca, Operand::Variable(slot)));
        out.push(Instruction::new(Opcode::Initobj, Operand::Token(type_token)));
        out.push(Instruction::new(Opcode::Ldloc, Operand::Variable(slot)));
        return Ok(());
    }
    out.push(Instruction::new(Opcode::Ldnull, Operand::None));
    Ok(())
}

pub(crate) fn emit_sizeof(
    target: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    if let TypeSymbol::Special(special) = target
        && !matches!(special, SpecialType::NInt | SpecialType::NUInt)
    {
        let size = primitive_byte_size(*special)
            .ok_or(EmitError::Unsupported("sizeof of this primitive type"))?;
        out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(size)));
        return Ok(());
    }
    // The runtime supplies the size of a native integer from its backing type
    // (C# 9.0 proposal, Native-sized integers, Miscellaneous).
    let token = tokens
        .instruction_type_token(target)
        .ok_or(EmitError::Unsupported("sizeof of a type with no token"))?;
    out.push(Instruction::new(Opcode::Sizeof, Operand::Token(token)));
    Ok(())
}

/// Returns the storage width in bytes for a fixed-width primitive.
fn primitive_byte_size(special: SpecialType) -> Option<i32> {
    use SpecialType as S;
    Some(match special {
        S::Boolean | S::SByte | S::Byte => 1,
        S::Int16 | S::UInt16 | S::Char => 2,
        S::Int32 | S::UInt32 | S::Single => 4,
        S::Int64 | S::UInt64 | S::Double => 8,
        S::Decimal => 16,
        _ => return None,
    })
}

/// `System.Type` -- the result of `typeof` and the receiver of `GetTypeFromHandle`.
pub(crate) fn system_type_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("System"), Box::from("Type")].into())
}

/// `System.RuntimeTypeHandle` -- the value `ldtoken` pushes for a type.
pub(crate) fn runtime_type_handle_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("System"), Box::from("RuntimeTypeHandle")].into())
}

/// Whether `ty` is `System.TypedReference`, the special byref-like type whose signature element
/// is `TYPEDBYREF` (it is not a value type named by a token).
pub(crate) fn is_typed_reference(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Named(parts)
        if parts.len() == 2 && &*parts[0] == "System" && &*parts[1] == "TypedReference")
}

/// Whether `ty` is `System.IntPtr`. In a signature it is the `native int` (ELEMENT_TYPE_I)
/// primitive -- the encoding the BCL uses -- so a MemberRef to a method taking or returning it
/// (e.g. `Marshal.AllocHGlobal(int) -> IntPtr`, `IntPtr.Zero`) resolves. It is the same type
/// either way (II.14.4.3 deems `System.IntPtr` and `native int` interchangeable), but only the
/// primitive form matches the BCL's own signatures.
pub(crate) fn is_native_int(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Named(parts)
        if parts.len() == 2 && &*parts[0] == "System" && &*parts[1] == "IntPtr")
}

/// Whether `ty` is `System.UIntPtr` -- the `native uint` (ELEMENT_TYPE_U) primitive, the unsigned
/// companion to [`is_native_int`].
pub(crate) fn is_native_uint(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Named(parts)
        if parts.len() == 2 && &*parts[0] == "System" && &*parts[1] == "UIntPtr")
}

/// Lowers `__makeref(variable)`: take the variable's address (a managed pointer), then
/// `mkrefany <variable type>` pairs it with the type into a `TypedReference`.
fn emit_makeref(
    operand: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_variable_storage(operand, frame, tokens, out)?;
    let token = tokens
        .instruction_type_token(&operand.ty)
        .ok_or(EmitError::Unsupported("__makeref operand type has no token"))?;
    out.push(Instruction::new(Opcode::Mkrefany, Operand::Token(token)));
    Ok(())
}

/// Lowers `__refvalue(reference, T)` in value position: `refanyval <T>` recovers the managed
/// pointer (trapping if the reference was not made over `T`), then it is loaded through.
fn emit_refvalue(
    reference: &BoundExpr,
    target: &TypeSymbol,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_refvalue_address(reference, target, frame, tokens, out)?;
    emit_load_indirect(target, tokens, out)
}

fn emit_refvalue_address(
    reference: &BoundExpr,
    target: &TypeSymbol,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(reference, frame, tokens, out)?;
    let token = tokens
        .instruction_type_token(target)
        .ok_or(EmitError::Unsupported("__refvalue type has no token"))?;
    out.push(Instruction::new(Opcode::Refanyval, Operand::Token(token)));
    Ok(())
}

/// Lowers `__reftype(reference)`: `refanytype` recovers the referent's type as a
/// RuntimeTypeHandle, then `System.Type::GetTypeFromHandle` turns it into a `System.Type`.
fn emit_reftype(
    reference: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(reference, frame, tokens, out)?;
    out.push(Instruction::simple(Opcode::Refanytype));
    let method = tokens
        .method(
            &system_type_symbol(),
            "GetTypeFromHandle",
            &[runtime_type_handle_symbol()],
        )
        .ok_or(EmitError::Unsupported("Type::GetTypeFromHandle was not minted"))?;
    out.push(Instruction::new(Opcode::Call, Operand::Token(method)));
    Ok(())
}

/// Emits string value comparison: `call bool String::op_Equality(string, string)`,
/// negated (`ldc.i4.0; ceq`) for `!=`. The operands are already on the stack.
pub(crate) fn emit_string_equality(
    negate: bool,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let string = TypeSymbol::Special(SpecialType::String);
    let token = tokens
        .method(&string, "op_Equality", &[string.clone(), string.clone()])
        .ok_or(EmitError::Unsupported("String.op_Equality was not minted"))?;
    out.push(Instruction::new(Opcode::Call, Operand::Token(token)));
    if negate {
        out.push(Instruction::new(Opcode::LdcI4, Operand::Int32(0)));
        out.push(Instruction::simple(Opcode::Ceq));
    }
    Ok(())
}

/// Widens a pointer-arithmetic offset to native width before it joins the address math
/// (18.5.6): an unsigned offset zero-extends (`conv.u`), a signed one sign-extends
/// (`conv.i`). Without this a 32-bit unsigned offset >= 2^31 would ride the i4 add
/// sign-extended and land 4 GB away on a 64-bit host.
fn widen_pointer_offset(offset_ty: &TypeSymbol, out: &mut Vec<Instruction>) {
    let opcode = match offset_ty {
        TypeSymbol::Special(SpecialType::UInt32 | SpecialType::UInt64) => Opcode::ConvU,
        _ => Opcode::ConvI,
    };
    out.push(Instruction::simple(opcode));
}

/// Scale the offset before converting the byte count to the address width.
/// Native offsets arrive as long or ulong (C# 9.0 proposal, Native-sized
/// integers, Pointer arithmetic). The enclosing operation determines whether
/// to check the product, even if the operand has its own overflow context.
fn emit_scaled_pointer_offset(
    offset: &BoundExpr,
    element: &TypeSymbol,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_expression(offset, frame, tokens, out)?;
    let native = offset.native_offset();
    let checked = matches!(native, Some((_, true)));
    let wide = matches!(offset.ty, TypeSymbol::Special(
        SpecialType::UInt32 | SpecialType::Int64 | SpecialType::UInt64
    ));
    let unsigned = offset.ty == TypeSymbol::Special(SpecialType::UInt64);
    if offset.ty == TypeSymbol::Special(SpecialType::UInt32) {
        out.push(Instruction::simple(Opcode::ConvU8));
    } else if !wide {
        out.push(Instruction::simple(Opcode::ConvI));
    }
    let byte = matches!(element, TypeSymbol::Special(s) if primitive_byte_size(*s) == Some(1));
    if native.is_none() || !byte {
        emit_sizeof(element, tokens, out)?;
        if wide {
            out.push(Instruction::simple(if checked && unsigned {
                Opcode::ConvOvfU8
            } else {
                Opcode::ConvI8
            }));
        }
        out.push(Instruction::simple(match (checked, unsigned) {
            (true, true) => Opcode::MulOvfUn,
            (true, false) => Opcode::MulOvf,
            _ => Opcode::Mul,
        }));
    }
    if wide {
        out.push(Instruction::simple(if unsigned { Opcode::ConvU } else { Opcode::ConvI }));
    }
    Ok(())
}

/// Preserve operand order for pointer addition and subtraction. A pointer
/// difference divides the byte difference by the element size (ECMA-334
/// 2nd ed 25.5.6, Pointer arithmetic).
fn emit_pointer_arithmetic(
    operator: BinaryOperator,
    left: &BoundExpr,
    right: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<bool, EmitError> {
    let pointer_element = |ty: &TypeSymbol| match ty {
        TypeSymbol::Pointer(element) => Some((**element).clone()),
        _ => None,
    };
    match operator {
        BinaryOperator::Add => {
            let (pointer, offset, element, reversed) = if let Some(element) = pointer_element(&left.ty) {
                (left, right, element, false)
            } else if let Some(element) = pointer_element(&right.ty) {
                (right, left, element, true)
            } else {
                return Ok(false);
            };
            if reversed {
                emit_scaled_pointer_offset(offset, &element, frame, tokens, out)?;
                emit_expression(pointer, frame, tokens, out)?;
            } else {
                emit_expression(pointer, frame, tokens, out)?;
                emit_scaled_pointer_offset(offset, &element, frame, tokens, out)?;
            }
            out.push(Instruction::simple(match offset.native_offset() {
                Some((SpecialType::NInt, true)) if reversed => Opcode::AddOvf,
                Some((_, true)) => Opcode::AddOvfUn,
                _ => Opcode::Add,
            }));
            Ok(true)
        }
        BinaryOperator::Subtract => {
            if let (Some(element), Some(_)) =
                (pointer_element(&left.ty), pointer_element(&right.ty))
            {
                emit_expression(left, frame, tokens, out)?;
                emit_expression(right, frame, tokens, out)?;
                out.push(Instruction::simple(Opcode::Sub));
                out.push(Instruction::simple(Opcode::ConvI8));
                emit_sizeof(&element, tokens, out)?;
                out.push(Instruction::simple(Opcode::ConvI8));
                out.push(Instruction::simple(Opcode::Div));
                return Ok(true);
            }
            if let Some(element) = pointer_element(&left.ty) {
                emit_expression(left, frame, tokens, out)?;
                emit_scaled_pointer_offset(right, &element, frame, tokens, out)?;
                out.push(Instruction::simple(match right.native_offset() {
                    Some((_, true)) => Opcode::SubOvfUn,
                    _ => Opcode::Sub,
                }));
                return Ok(true);
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub(crate) fn emit_binary(
    operator: BinaryOperator,
    operand_ty: &TypeSymbol,
    checked: bool,
    divisor_start: usize,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    use BinaryOperator as Op;
    let effective = tokens
        .enum_underlying(operand_ty)
        .map_or_else(|| operand_ty.clone(), TypeSymbol::Special);
    let unsigned = matches!(&effective, TypeSymbol::Special(special) if special.is_unsigned())
        || matches!(&effective, TypeSymbol::Pointer(_));
    let floating = matches!(
        &effective,
        TypeSymbol::Special(SpecialType::Single | SpecialType::Double)
    );
    let overflow = if floating {
        Overflow::Never
    } else if unsigned && !matches!(&effective, TypeSymbol::Special(special) if is_subint(*special)) {
        Overflow::Unsigned
    } else {
        Overflow::Signed
    };
    let opcode = match operator {
        Op::Add => checked_or(checked, overflow, Opcode::AddOvfUn, Opcode::AddOvf, Opcode::Add),
        Op::Subtract => checked_or(checked, overflow, Opcode::SubOvfUn, Opcode::SubOvf, Opcode::Sub),
        Op::Multiply => checked_or(checked, overflow, Opcode::MulOvfUn, Opcode::MulOvf, Opcode::Mul),
        Op::Divide => unsigned_or(unsigned, Opcode::DivUn, Opcode::Div),
        Op::Modulo => {
            if tokens.language_version == lamella_syntax::version::LanguageVersion::CSharp1
                && matches!(operand_ty, TypeSymbol::Special(SpecialType::Int32 | SpecialType::Int64))
            {
                prepare_remainder_divisor(operand_ty, divisor_start, tokens, out);
            }
            unsigned_or(unsigned, Opcode::RemUn, Opcode::Rem)
        }
        Op::BitwiseAnd => Opcode::And,
        Op::BitwiseOr => Opcode::Or,
        Op::BitwiseXor => Opcode::Xor,
        Op::LeftShift => Opcode::Shl,
        Op::RightShift => unsigned_or(unsigned, Opcode::ShrUn, Opcode::Shr),
        Op::Equal => Opcode::Ceq,
        Op::GreaterThan => unsigned_or(unsigned, Opcode::CgtUn, Opcode::Cgt),
        Op::LessThan => unsigned_or(unsigned, Opcode::CltUn, Opcode::Clt),
        Op::NotEqual => return emit_negated(Opcode::Ceq, out),
        Op::LessThanOrEqual => {
            let greater = if unsigned || floating { Opcode::CgtUn } else { Opcode::Cgt };
            return emit_negated(greater, out);
        }
        Op::GreaterThanOrEqual => {
            let less = if unsigned || floating { Opcode::CltUn } else { Opcode::Clt };
            return emit_negated(less, out);
        }
        Op::LogicalAnd | Op::LogicalOr => {
            return Err(EmitError::Unsupported(
                "short-circuit && / || (needs branches)",
            ));
        }
    };
    out.push(Instruction::simple(opcode));
    if matches!(
        operator,
        Op::Add
            | Op::Subtract
            | Op::Multiply
            | Op::Divide
            | Op::Modulo
            | Op::BitwiseAnd
            | Op::BitwiseOr
            | Op::BitwiseXor
            | Op::LeftShift
            | Op::RightShift
    ) {
        if let Some(underlying) = tokens.enum_underlying(operand_ty) {
            let arithmetic = matches!(operator, Op::Add | Op::Subtract | Op::Multiply);
            match checked_overflow_conversion(underlying, false) {
                Some(opcode) if checked && arithmetic && is_subint(underlying) => {
                    out.push(Instruction::simple(opcode));
                }
                _ => narrow_subint(&TypeSymbol::Special(underlying), out),
            }
        }
    }
    Ok(())
}

/// ECMA-334 1st ed 14.7.3 and ECMA-334 2nd ed 14.7.3 require an integer
/// remainder of zero for a divisor of -1 even when the dividend is the signed
/// minimum. Replacing that divisor with 1 gives the same remainder safely.
/// `divisor_start` is where the divisor's own instructions begin in `out`.
fn prepare_remainder_divisor(
    ty: &TypeSymbol,
    divisor_start: usize,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) {
    let minus_one = integer_constant(-1, ty, tokens);
    let join = out.len() as u32;
    let divisor = divisor_start.min(out.len().saturating_sub(1));
    if let Some((last, prefix)) = out.split_last_mut()
        && last.opcode == minus_one.opcode
        // A conditional divisor can branch past its final constant load. Only the divisor's own
        // instructions can branch to that point, which ends no statement, so only they are read.
        && !prefix[divisor..].iter().any(|instruction| match &instruction.operand {
            Operand::Target(target) => *target == join,
            Operand::Switch(targets) => targets.contains(&join),
            _ => false,
        })
    {
        if *last == minus_one {
            *last = integer_constant(1, ty, tokens);
        }
        return;
    }
    out.push(Instruction::simple(Opcode::Dup));
    out.push(minus_one);
    let remainder = out.len() as u32 + 2;
    out.push(Instruction::new(Opcode::BneUnS, Operand::Target(remainder)));
    out.push(Instruction::simple(Opcode::Neg));
}

/// Picks the unsigned opcode when the operands are unsigned, else the signed one.
fn unsigned_or(unsigned: bool, when_unsigned: Opcode, when_signed: Opcode) -> Opcode {
    if unsigned { when_unsigned } else { when_signed }
}

/// Which overflow check an arithmetic operation takes in a `checked` context.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Overflow {
    /// None: arithmetic whose overflow does not produce exceptions.
    Never,
    /// The signed `.ovf` forms.
    Signed,
    /// The unsigned `.ovf.un` forms.
    Unsigned,
}

/// Picks the overflow-throwing opcode in a `checked` context -- its `.un` variant for an unsigned
/// check -- else the plain form, which is also used for floating point and pointers.
fn checked_or(checked: bool, overflow: Overflow, ovf_un: Opcode, ovf: Opcode, plain: Opcode) -> Opcode {
    match (checked, overflow) {
        (true, Overflow::Signed) => ovf,
        (true, Overflow::Unsigned) => ovf_un,
        _ => plain,
    }
}

/// The `conv.ovf.*` opcode for a checked conversion to integral `target` (the `.un`
/// form for an unsigned source). `None` for a non-integral target (float/decimal),
/// which cannot overflow and uses the plain `conv.*`.
pub(crate) fn checked_overflow_conversion(target: SpecialType, unsigned_source: bool) -> Option<Opcode> {
    use SpecialType as S;
    Some(match (target, unsigned_source) {
        (S::SByte, false) => Opcode::ConvOvfI1,
        (S::SByte, true) => Opcode::ConvOvfI1Un,
        (S::Byte, false) => Opcode::ConvOvfU1,
        (S::Byte, true) => Opcode::ConvOvfU1Un,
        (S::Int16, false) => Opcode::ConvOvfI2,
        (S::Int16, true) => Opcode::ConvOvfI2Un,
        (S::UInt16 | S::Char, false) => Opcode::ConvOvfU2,
        (S::UInt16 | S::Char, true) => Opcode::ConvOvfU2Un,
        (S::Int32, false) => Opcode::ConvOvfI4,
        (S::Int32, true) => Opcode::ConvOvfI4Un,
        (S::UInt32, false) => Opcode::ConvOvfU4,
        (S::UInt32, true) => Opcode::ConvOvfU4Un,
        (S::NInt, false) => Opcode::ConvOvfI,
        (S::NInt, true) => Opcode::ConvOvfIUn,
        (S::NUInt, false) => Opcode::ConvOvfU,
        (S::NUInt, true) => Opcode::ConvOvfUUn,
        (S::Int64, false) => Opcode::ConvOvfI8,
        (S::Int64, true) => Opcode::ConvOvfI8Un,
        (S::UInt64, false) => Opcode::ConvOvfU8,
        (S::UInt64, true) => Opcode::ConvOvfU8Un,
        _ => return None,
    })
}

fn emit_unary(operator: UnaryOperator, out: &mut Vec<Instruction>) -> Result<(), EmitError> {
    match operator {
        UnaryOperator::Minus => out.push(Instruction::simple(Opcode::Neg)),
        UnaryOperator::Complement => out.push(Instruction::simple(Opcode::Not)),
        UnaryOperator::Not => push_logical_negation(out),
        UnaryOperator::Plus => {}
        UnaryOperator::PreIncrement | UnaryOperator::PreDecrement => {
            return Err(EmitError::Unsupported("++/-- (needs an lvalue store)"));
        }
    }
    Ok(())
}

/// Emits a comparison and then negates its boolean result.
fn emit_negated(comparison: Opcode, out: &mut Vec<Instruction>) -> Result<(), EmitError> {
    out.push(Instruction::simple(comparison));
    push_logical_negation(out);
    Ok(())
}

/// Negates the boolean on the stack: `value == 0`.
fn push_logical_negation(out: &mut Vec<Instruction>) {
    out.push(load_i4(0));
    out.push(Instruction::simple(Opcode::Ceq));
}

fn load_i4(value: i32) -> Instruction {
    Instruction::new(Opcode::LdcI4, Operand::Int32(value))
}

/// A native constant fits in 32 bits. Only an unsigned value with bit 31 set
/// needs zero extension to preserve its value on a wider machine
/// (C# 9.0 proposal, Native-sized integers, Constants and Conversions).
pub(crate) fn emit_typed_integer(
    value: i64,
    ty: &TypeSymbol,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) {
    out.push(integer_constant(value, ty, tokens));
    let op = match ty {
        TypeSymbol::Special(SpecialType::NUInt) if value as u32 > i32::MAX as u32 => Opcode::ConvU,
        TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt) => Opcode::ConvI,
        _ => return,
    };
    out.push(Instruction::simple(op));
}

/// The instruction that loads the integer constant `value` as a value of type `ty`: `ldc.i8` for a
/// `long` or `ulong`, and for an enum whose underlying type is one of them, since an enum's value IS
/// its underlying integer (ECMA-335 II.14.3); `ldc.i4`, with the low 32 bits, for every narrower type.
///
/// **A LITERAL AND A `switch`'s CASE LABEL LOAD THROUGH THIS ONE RULE**, so a case label of a
/// `long`-backed enum keeps its upper 32 bits exactly as the same constant does anywhere else.
pub(crate) fn integer_constant(value: i64, ty: &TypeSymbol, tokens: &Tokens) -> Instruction {
    match conversion_operand_type(ty, tokens) {
        TypeSymbol::Special(SpecialType::Int64 | SpecialType::UInt64) => {
            Instruction::new(Opcode::LdcI8, Operand::Int64(value))
        }
        _ => load_i4(value as i32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_binder::bind_expression;
    use lamella_syntax::parser::parse_expression;

    fn emit(source: &str) -> Vec<Instruction> {
        let expr = bind_expression(&parse_expression(source).expr);
        let mut out = Vec::new();
        emit_expression(&expr, &Frame::empty(), &Tokens::new(), &mut out).expect("should lower");
        out
    }

    fn i4(value: i32) -> Instruction {
        Instruction::new(Opcode::LdcI4, Operand::Int32(value))
    }
    fn op(opcode: Opcode) -> Instruction {
        Instruction::simple(opcode)
    }

    #[test]
    fn checked_context_uses_overflow_opcodes() {
        assert_eq!(emit("checked(1 + 2)"), [i4(1), i4(2), op(Opcode::AddOvf)]);
        assert_eq!(emit("checked(5 * 6)"), [i4(5), i4(6), op(Opcode::MulOvf)]);
        assert_eq!(*emit("checked((int)5L)").last().unwrap(), op(Opcode::ConvOvfI4));
        assert_eq!(emit("unchecked(1 + 2)"), [i4(1), i4(2), op(Opcode::Add)]);
        assert_eq!(emit("1 + 2"), [i4(1), i4(2), op(Opcode::Add)]);
        assert_eq!(*emit("(int)5L").last().unwrap(), op(Opcode::ConvI4));
    }

    #[test]
    fn checked_context_leaves_floating_arithmetic_alone() {
        let r8 = |value| Instruction::new(Opcode::LdcR8, Operand::Float64(value));
        let r4 = |value| Instruction::new(Opcode::LdcR4, Operand::Float32(value));
        assert_eq!(emit("checked(1.5 + 2.5)"), [r8(1.5), r8(2.5), op(Opcode::Add)]);
        assert_eq!(emit("checked(1.5 * 2.5)"), [r8(1.5), r8(2.5), op(Opcode::Mul)]);
        assert_eq!(emit("checked(1.5f - 2.5f)"), [r4(1.5), r4(2.5), op(Opcode::Sub)]);
    }

    #[test]
    fn a_step_has_its_operands_type_and_checks_in_its_own_signedness() {
        let step = |ty: TypeSymbol, increment: bool, checked: bool| {
            let mut out = Vec::new();
            emit_step(&ty, increment, checked, &Frame::empty(), &Tokens::new(), &mut out)
                .expect("should lower");
            out
        };
        let special = TypeSymbol::Special;
        assert_eq!(step(special(SpecialType::Byte), true, true), [i4(1), op(Opcode::AddOvfUn), op(Opcode::ConvOvfU1Un)]);
        assert_eq!(step(special(SpecialType::SByte), false, true), [i4(1), op(Opcode::SubOvf), op(Opcode::ConvOvfI1)]);
        assert_eq!(step(special(SpecialType::Byte), true, false), [i4(1), op(Opcode::Add), op(Opcode::ConvU1)]);
        assert_eq!(step(special(SpecialType::Int32), true, false), [i4(1), op(Opcode::Add)]);
        assert_eq!(step(special(SpecialType::Int64), true, true), [i4(1), op(Opcode::ConvI8), op(Opcode::AddOvf)]);
        assert_eq!(step(special(SpecialType::Double), true, true), [Instruction::new(Opcode::LdcR8, Operand::Float64(1.0)), op(Opcode::Add)]);
        assert_eq!(step(special(SpecialType::Single), false, true), [Instruction::new(Opcode::LdcR4, Operand::Float32(1.0)), op(Opcode::Sub)]);
    }

    #[test]
    fn pointer_steps_are_nonthrowing_in_checked_and_unchecked_contexts() {
        for (element, size) in [
            (SpecialType::Byte, 1),
            (SpecialType::Int16, 2),
            (SpecialType::Int32, 4),
            (SpecialType::Int64, 8),
        ] {
            let pointer = TypeSymbol::Pointer(Box::new(TypeSymbol::Special(element)));
            for checked in [false, true] {
                for (increment, opcode) in [(true, Opcode::Add), (false, Opcode::Sub)] {
                    let mut out = Vec::new();
                    emit_step(&pointer, increment, checked, &Frame::empty(), &Tokens::new(), &mut out)
                        .expect("pointer step lowers");
                    assert_eq!(out, [i4(size), op(opcode)],
                        "{element:?}, increment={increment}, checked={checked}");
                }
            }
        }
    }

    #[test]
    fn integer_arithmetic_lowers_left_right_operator() {
        assert_eq!(emit("7"), [i4(7)]);
        assert_eq!(emit("1 + 2"), [i4(1), i4(2), op(Opcode::Add)]);
        assert_eq!(
            emit("1 + 2 * 3"),
            [i4(1), i4(2), i4(3), op(Opcode::Mul), op(Opcode::Add)]
        );
        assert_eq!(
            emit("10L"),
            [Instruction::new(Opcode::LdcI8, Operand::Int64(10))]
        );
    }

    #[test]
    fn comparisons_use_ceq_cgt_clt_and_negation() {
        assert_eq!(emit("1 == 2"), [i4(1), i4(2), op(Opcode::Ceq)]);
        assert_eq!(emit("1 < 2"), [i4(1), i4(2), op(Opcode::Clt)]);
        assert_eq!(
            emit("1 != 2"),
            [i4(1), i4(2), op(Opcode::Ceq), i4(0), op(Opcode::Ceq)]
        );
        assert_eq!(
            emit("1 <= 2"),
            [i4(1), i4(2), op(Opcode::Cgt), i4(0), op(Opcode::Ceq)]
        );
    }

    #[test]
    fn floating_less_or_equal_negates_the_unordered_comparison() {
        let r8 = |value| Instruction::new(Opcode::LdcR8, Operand::Float64(value));
        let r4 = |value| Instruction::new(Opcode::LdcR4, Operand::Float32(value));
        assert_eq!(
            emit("1.0 <= 2.0"),
            [r8(1.0), r8(2.0), op(Opcode::CgtUn), i4(0), op(Opcode::Ceq)]
        );
        assert_eq!(
            emit("1.0 >= 2.0"),
            [r8(1.0), r8(2.0), op(Opcode::CltUn), i4(0), op(Opcode::Ceq)]
        );
        assert_eq!(
            emit("1.0f >= 2.0f"),
            [r4(1.0), r4(2.0), op(Opcode::CltUn), i4(0), op(Opcode::Ceq)]
        );
        assert_eq!(emit("1.0 < 2.0"), [r8(1.0), r8(2.0), op(Opcode::Clt)]);
        assert_eq!(emit("1.0 > 2.0"), [r8(1.0), r8(2.0), op(Opcode::Cgt)]);
        assert_eq!(
            emit("1 >= 2"),
            [i4(1), i4(2), op(Opcode::Clt), i4(0), op(Opcode::Ceq)]
        );
    }

    #[test]
    fn unary_and_bitwise() {
        assert_eq!(emit("-5"), [i4(5), op(Opcode::Neg)]);
        assert_eq!(emit("~3"), [i4(3), op(Opcode::Not)]);
        assert_eq!(emit("true"), [i4(1)]);
        assert_eq!(emit("!true"), [i4(1), i4(0), op(Opcode::Ceq)]);
        assert_eq!(emit("5 & 3"), [i4(5), i4(3), op(Opcode::And)]);
    }
}

/// Emits a string `+` chain as ONE `String.Concat` call (or one `ldstr`, when it all folded).
fn emit_concat(
    expr: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let Some(call) = concat_call(expr, &tokens.constant_model) else {
        return Err(EmitError::Unsupported("a string concatenation with no plan"));
    };
    match call {
        ConcatCall::Literal(text) => {
            emit_literal(&Literal::String(text), &expr.ty, tokens, out)
        }
        ConcatCall::Fixed {
            reference,
            arguments,
        } => {
            for argument in &arguments {
                emit_expression(argument, frame, tokens, out)?;
            }
            emit_concat_call(&reference, tokens, out)
        }
        ConcatCall::Packed { reference, array } => {
            emit_expression(&array, frame, tokens, out)?;
            emit_concat_call(&reference, tokens, out)
        }
    }
}

/// The `call` instruction for a resolved `String.Concat` overload.
pub(crate) fn emit_concat_call(
    reference: &MethodReference,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    let token = tokens
        .method(
            &reference.declaring_type,
            &reference.name,
            &reference.parameters,
        )
        .ok_or(EmitError::Unsupported("String.Concat was not minted"))?;
    out.push(Instruction::new(Opcode::Call, Operand::Token(token)));
    Ok(())
}

/// The single `String.Concat` call a string `+` chain lowers to.
///
/// **THE CHAIN IS ONE CALL, NOT ONE PER `+`.** `"a" + s + "b"` parses as `(("a" + s) + "b")`, and
/// emitting each `+` on its own would give `Concat(Concat("a", s), "b")` -- two calls and an
/// intermediate string that is thrown away. The chain is flattened instead and `Concat` is called
/// once, so an n-term concatenation allocates one string rather than n-1. On a part with 64 KB of
/// RAM that is not cosmetic.
///
pub(crate) enum ConcatCall {
    /// Every piece folded to text, so the whole chain is one `ldstr` and no call at all.
    Literal(Box<[u16]>),
    /// A fixed-arity overload: two to four `string`s, or two to three `object`s.
    Fixed {
        /// The overload to call.
        reference: MethodReference,
        /// Its arguments, in order.
        arguments: Vec<BoundExpr>,
    },
    /// The `params` overload past the fixed arities. The array is built here rather than left to
    /// `params` expansion, because this call is synthesized and never went through overload
    /// resolution -- the same reason the interpolation lowering builds its own.
    Packed {
        /// `Concat(string[])` or `Concat(object[])`.
        reference: MethodReference,
        /// The array creation that supplies its one argument.
        array: BoundExpr,
    },
}

/// Whether `ty` is `string`.
fn is_string_type(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Special(SpecialType::String))
}

/// The plan for `expr` when it is the TOP of a string `+` chain, else `None`.
///
/// Called from the minting pass and from emission, and it must be ONE function for both: the two
/// choose a `MemberRef` from the piece count, and a mint that counted differently from the emit
/// would leave the call naming a method the module does not carry.
pub(crate) fn concat_call(expr: &BoundExpr, model: &lamella_binder::Model) -> Option<ConcatCall> {
    if !is_string_type(&expr.ty) {
        return None;
    }
    let BoundExprKind::Binary {
        operator: BinaryOperator::Add,
        ..
    } = &expr.kind
    else {
        return None;
    };
    let mut operands: Vec<&BoundExpr> = Vec::new();
    flatten_concat(expr, &mut operands);
    let mut pieces: Vec<ConcatPiece> = Vec::with_capacity(operands.len());
    for operand in operands {
        match constant_text(operand, model) {
            Some(text) => match pieces.last_mut() {
                Some(ConcatPiece::Text(existing)) => {
                    let mut merged = existing.to_vec();
                    merged.extend_from_slice(&text);
                    *existing = merged.into_boxed_slice();
                }
                _ => pieces.push(ConcatPiece::Text(text)),
            },
            None => pieces.push(ConcatPiece::Value(operand.clone())),
        }
    }
    while pieces.len() > 2 {
        let Some(index) = pieces
            .iter()
            .position(|piece| matches!(piece, ConcatPiece::Text(text) if text.is_empty()))
        else {
            break;
        };
        pieces.remove(index);
    }
    if let [ConcatPiece::Text(text)] = pieces.as_slice() {
        return Some(ConcatCall::Literal(text.clone()));
    }
    if pieces.len() < 2 {
        return None;
    }
    let all_strings = pieces.iter().all(|piece| match piece {
        ConcatPiece::Text(_) => true,
        ConcatPiece::Value(value) => is_string_type(&value.ty),
    });
    let element = TypeSymbol::Special(if all_strings {
        SpecialType::String
    } else {
        SpecialType::Object
    });
    let string = TypeSymbol::Special(SpecialType::String);
    let arguments: Vec<BoundExpr> = pieces
        .into_iter()
        .map(|piece| match piece {
            ConcatPiece::Text(text) => BoundExpr {
                kind: BoundExprKind::Literal(Literal::String(text)),
                ty: string.clone(),
            },
            ConcatPiece::Value(value) => value,
        })
        .collect();
    let fixed_limit = if all_strings { 4 } else { 3 };
    if arguments.len() <= fixed_limit {
        let reference = concat_reference(alloc::vec![element; arguments.len()]);
        return Some(ConcatCall::Fixed {
            reference,
            arguments,
        });
    }
    let array_ty = TypeSymbol::Array {
        element: Box::new(element),
        rank: 1,
    };
    Some(ConcatCall::Packed {
        reference: concat_reference(alloc::vec![array_ty.clone()]),
        array: BoundExpr {
            kind: BoundExprKind::ArrayCreation {
                lengths: Vec::new(),
                elements: arguments,
            },
            ty: array_ty,
        },
    })
}

/// One operand of a flattened chain, before the arguments are built.
enum ConcatPiece {
    /// Literal text: one string constant, or a run of adjacent ones merged.
    Text(Box<[u16]>),
    /// A value the call takes as an argument, in the form the binder gave it.
    Value(BoundExpr),
}

/// Collects the operands of a string `+` chain, descending through every `+` that yields a string.
///
fn flatten_concat<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    if let BoundExprKind::Binary {
        operator: BinaryOperator::Add,
        left,
        right,
        ..
    } = &expr.kind
    {
        if is_string_type(&expr.ty) {
            flatten_concat(left, out);
            flatten_concat(right, out);
            return;
        }
    }
    out.push(expr);
}

/// The UTF-16 text of an operand that is a compile-time string constant, else `None`.
///
fn constant_text(operand: &BoundExpr, model: &lamella_binder::Model) -> Option<Box<[u16]>> {
    match lamella_binder::constant_value(operand, model) {
        Some(Literal::String(text)) => Some(text),
        _ => None,
    }
}

/// `string System.String::Concat(...)` for the given parameter list.
fn concat_reference(parameters: Vec<TypeSymbol>) -> MethodReference {
    let string = TypeSymbol::Special(SpecialType::String);
    MethodReference {
        declaring_type: string.clone(),
        name: "Concat".into(),
        parameters,
        return_type: string,
        is_static: true,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// The `String.Concat` call a string (or `object`) `op=` lowers to.
///
pub(crate) enum CompoundConcat {
    /// `Concat(a, b)`: the target's value and the right-hand side as one value. What a `+=` whose
    /// right-hand side is not a chain gets, and the fallback when a spliced one would not fit.
    Pairwise(MethodReference),
    /// The right-hand chain's pieces spliced in behind the target's value, as one call.
    Spliced {
        /// The overload the combined arity selects.
        reference: MethodReference,
        /// The right-hand pieces, in order. The target's value is already on the stack.
        arguments: Vec<BoundExpr>,
    },
}

/// Plans the concatenation for `target op= rhs`.
///
/// ONLY THE FIXED ARITIES SPLICE. Past them `Concat` takes an array, and the target's value is
/// already on the stack UNDER where that array would be built, so reordering it would need a
/// temporary. A chain too long to splice keeps the pairwise call.
pub(crate) fn compound_concat(
    target_ty: &TypeSymbol,
    rhs: Option<&BoundExpr>,
    model: &lamella_binder::Model,
) -> CompoundConcat {
    let value_is_string = rhs.is_some_and(|value| is_string_type(&value.ty));
    let pairwise_element = TypeSymbol::Special(
        if value_is_string && is_string_type(target_ty) {
            SpecialType::String
        } else {
            SpecialType::Object
        },
    );
    let pairwise = CompoundConcat::Pairwise(concat_reference(alloc::vec![
        pairwise_element.clone();
        2
    ]));
    let Some(value) = rhs else {
        return pairwise;
    };
    let Some(ConcatCall::Fixed {
        reference,
        arguments,
    }) = concat_call(value, model)
    else {
        return pairwise;
    };
    let element = match reference.parameters.first() {
        Some(element) if is_string_type(element) && is_string_type(target_ty) => element.clone(),
        _ => TypeSymbol::Special(SpecialType::Object),
    };
    let limit = if is_string_type(&element) { 4 } else { 3 };
    if arguments.len() + 1 > limit {
        return pairwise;
    }
    CompoundConcat::Spliced {
        reference: concat_reference(alloc::vec![element; arguments.len() + 1]),
        arguments,
    }
}
