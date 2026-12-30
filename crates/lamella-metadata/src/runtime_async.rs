//! Read marked method definitions before generic substitution. A caller sees the
//! declared task type. Inside the body, ret consumes just the result, and only a
//! direct helper call can suspend execution (runtime async draft I.8.4.5).

mod contract;
mod flow;

use crate::{Assembly, LocalVar, Method, SigType, TypeDef, tables::table};
use alloc::{format, string::String, vec::Vec};
use contract::Scope;
pub use contract::{Helper, core_helpers, helper_reference};
use lamella_cil::{EhKind, Opcode, Operand, instruction_offsets};
use lamella_token::Token;

/// MethodDef.ImplFlags, runtime async draft II.23.1.11.
pub const ASYNC: u32 = 0x2000;

/// Types and tokens refer to the original assembly, including open type parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsyncMethod {
    /// The MethodDef that owns this body.
    pub method: Token,
    /// The task type visible to callers.
    pub return_type: SigType,
    /// The value consumed by ret, absent for a non-generic task.
    pub result: Option<SigType>,
    /// Whether the method returns a value task.
    pub value_task: bool,
    /// Declared argument types, with the receiver first.
    pub arguments: Vec<SigType>,
    /// Local slots, retaining pinning constraints.
    pub locals: Vec<LocalVar>,
    /// Direct helper calls in IL order.
    pub sites: Vec<Site>,
}

/// Both offsets are IL byte offsets. The stack is in bottom-to-top order
/// after removing the helper input and before pushing any result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    /// The call instruction, also the fault location.
    pub offset: u32,
    /// The instruction that receives the successful result.
    pub resume: u32,
    /// The original call operand, including any method instantiation.
    pub target: Token,
    /// The suspension operation selected by the open signature.
    pub helper: Helper,
    /// The type argument of the helper, including the awaiter for notification calls.
    pub argument: Option<SigType>,
    /// Indices into the method body's exception clauses in metadata order.
    pub protected_by: Vec<usize>,
    /// Types of operands evaluated before the helper input.
    pub stack: Vec<SigType>,
    /// Argument numbers include the receiver when present.
    pub live_arguments: Vec<usize>,
    /// Local indices that can be read before the next store.
    pub live_locals: Vec<usize>,
}

fn diagnostic(ty: TypeDef<'_>, m: Method<'_>, offset: Option<u32>, reason: &str) -> String {
    let owner = ty.name().map_or("?", |n| n.name);
    let name = m.name().unwrap_or("?");
    let at = offset.map_or_else(String::new, |n| format!(" at IL_{n:04x}"));
    format!("{owner}::{name}{at}: {reason}")
}

/// Validate an assembly and return the marked definitions in metadata order.
/// Pass the designated core library when loading a set of assemblies. The
/// references resolve constraints and stack-only types from other libraries.
pub fn decode<'p>(
    assembly: &Assembly<'p>,
    core: Option<&Assembly<'p>>,
    references: &[&Assembly<'p>],
) -> Result<Vec<AsyncMethod>, String> {
    let scope = Scope::new(assembly, core, references);
    let helpers = scope.helpers()?;
    let mut methods = Vec::new();
    // Ordinary programs need no body decoding. The bit is in the second
    // column of MethodDef (ECMA-335 II.22.26), irrespective of the name.
    if helpers.is_empty()
        && !(1..=assembly.tables().row_count(table::METHOD_DEF))
            .map_while(|i| assembly.tables().row(table::METHOD_DEF, i))
            .any(|row| row.raw(1) & ASYNC != 0)
    {
        return Ok(methods);
    }
    for ty in assembly.type_defs() {
        for method in ty.methods() {
            if helpers.contains_key(&method.token()) {
                continue;
            }
            let marked = method.impl_flags() & ASYNC != 0;
            if !marked && helpers.is_empty() {
                continue;
            }
            let error = |reason: &str| diagnostic(ty, method, None, reason);
            let mut definition = if marked {
                Some(scope.definition(ty, method).map_err(error)?)
            } else {
                None
            };
            let Some(body) = method.body() else {
                if marked || method.rva() != 0 && method.impl_flags() & 3 == 0 {
                    return Err(error("invalid or absent IL body"));
                }
                continue;
            };
            let offsets =
                instruction_offsets(&body.code).ok_or_else(|| error("invalid IL offsets"))?;
            for (index, instruction) in body.code.iter().enumerate() {
                let fail = |reason: &str| diagnostic(ty, method, Some(offsets[index]), reason);
                if marked {
                    match instruction.opcode {
                        Opcode::Tail => return Err(fail("tail. is forbidden in a marked method")),
                        Opcode::Localloc => {
                            return Err(fail("localloc is forbidden in a marked method"));
                        }
                        _ => {}
                    }
                }
                let Operand::Token(target) = instruction.operand else {
                    continue;
                };
                let open = assembly.method_spec_method(target).unwrap_or(target);
                let Some(helper) = helpers.get(&open) else {
                    continue;
                };
                let helper = (*helper).map_err(fail)?;
                let Some(definition) = &mut definition else {
                    return Err(fail("an unmarked method cannot call a suspension helper"));
                };
                if instruction.opcode != Opcode::Call {
                    return Err(fail("a suspension helper requires a direct call"));
                }
                let argument = scope.argument(ty, method, target, helper).map_err(fail)?;
                let mut protected_by = Vec::new();
                let ip = index as u32;
                for (i, c) in body.handlers.iter().enumerate() {
                    if (c.handler_range.start..c.handler_range.end).contains(&ip) {
                        return Err(fail("a handler cannot suspend"));
                    }
                    if let EhKind::Filter { filter_start } = c.kind
                        && (filter_start..c.handler_range.start).contains(&ip)
                    {
                        return Err(fail("a filter cannot suspend"));
                    }
                    if (c.try_range.start..c.try_range.end).contains(&ip) {
                        protected_by.push(i);
                    }
                }
                definition.sites.push(Site {
                    offset: offsets[index],
                    resume: offsets[index + 1],
                    target,
                    helper,
                    argument,
                    protected_by,
                    stack: Vec::new(),
                    live_arguments: Vec::new(),
                    live_locals: Vec::new(),
                });
            }
            if let Some(mut definition) = definition {
                flow::verify(&scope, &mut definition, &body, &offsets).map_err(
                    |(index, reason)| diagnostic(ty, method, offsets.get(index).copied(), reason),
                )?;
                methods.push(definition);
            }
        }
    }
    Ok(methods)
}
