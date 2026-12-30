//! Choose the initialization flag for a method body.

use lamella_cil::{Instruction, Opcode};
use lamella_token::Token;

/// A caller can pass stack memory directly to another method without a local
/// to hold it. The flag also controls whether that memory starts out zeroed
/// (ECMA-335 1st ed III.3.47, localloc - allocate space in the local dynamic
/// memory pool). Request initialization in both cases (C# 9 proposal, Suppress
/// emitting of localsinit flag, Problem).
pub(super) fn needs_initialization(local_var_sig: Option<Token>, code: &[Instruction]) -> bool {
    local_var_sig.is_some() || code.iter().any(|i| i.opcode == Opcode::Localloc)
}
