//! The text of reflection members and of the types in their signatures.

use super::{ASSEMBLY_ROW, METHOD_IS_VARARG, MODULE_ROW, alloc_str, array_or_pointer, element_handle, member_name, type_handle_text};
use crate::module::{CastElem, CastPrim, member_table};
use crate::{Module, Trap, Value, Vm};
use alloc::string::String;
use lamella_cil::Opcode;
use lamella_token::Token;

/// The type at one place of a member's signature. Zero is the type of a field or what a method returns, and the
/// parameters follow. .NET writes a primitive or nested type by its simple name, also in an array and behind a pointer,
/// and any other type by its full name. The loader has written it so where the type has no handle.
fn signature_type(module: &Module, member: u64, place: u16) -> Option<String> {
    let handle = match place.checked_sub(1) {
        None => module.member_type(member),
        Some(index) => module.method_params(member).get(usize::from(index)).map(|parameter| parameter.type_handle),
    };
    let Some(handle) = handle.filter(|&handle| handle != 0) else {
        return module.signature_type(member, place).map(String::from);
    };
    let (root, signs) = array_or_pointer(module, handle).unwrap_or((handle, String::new()));
    let full = type_handle_text(module, root as i64)?;
    let mut plain = (0..=u8::MAX).filter_map(CastPrim::from_code).map(CastElem::Prim).chain([CastElem::Void]);
    // A sign behind the bracket is that of a type argument.
    let nested = full.bytes().take_while(|&byte| byte != b'[').any(|byte| byte == b'+');
    let simple = nested || plain.any(|element| element_handle(module, &element) == Some(root));
    Some(if simple { String::from(member_name(module, root)?) } else { full } + &signs)
}

/// The text of an assembly, module, field, method or constructor.
/// `None` for a number that stands for none of them.
pub(super) fn display(module: &Module, handle: u64) -> Option<String> {
    if handle >> 40 != 0 {
        return None;
    }
    let token = Token(handle as u32);
    match u64::from(token.0) {
        ASSEMBLY_ROW => return module.assembly_name((handle >> 32) as u8).map(String::from),
        MODULE_ROW => return module.type_name_by_handle(handle).map(String::from),
        _ => {}
    }
    let table = member_table(token);
    if !matches!(table, 0x04 | 0x06) {
        return None;
    }
    let name = member_name(module, handle)?;
    // A constructor's name starts with a dot, and it returns nothing.
    let mut text = if name.starts_with('.') { String::from("Void") } else { signature_type(module, handle, 0)? };
    let mut add = |parts: &[&str]| parts.iter().for_each(|part| text.push_str(part));
    add(&[" ", name]);
    if table == 0x06 {
        if let Some(names) = module.type_parameters(handle) {
            add(&["[", names, "]"]);
        }
        let mut before = "(";
        for place in 1..=module.method_params(handle).len() as u16 {
            let ty = signature_type(module, handle, place)?;
            match ty.strip_suffix('&') {
                Some(inner) => add(&[before, inner, " ByRef"]),
                None => add(&[before, &ty]),
            }
            before = ", ";
        }
        if module.method_attrs(handle).is_some_and(|flags| flags & METHOD_IS_VARARG != 0) {
            add(&[before, "..."]);
            before = ", ";
        }
        add(&[if before == "(" { "()" } else { ")" }]);
    }
    Some(text)
}

/// The type in the signature of a parameter, property or event. Position minus one is what the method or getter returns.
///
/// # Errors
/// A receiver or position of the wrong kind gives a type mismatch.
pub fn method_signature_type_name(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let [Value::NativeInt(handle), Value::Int32(position)] = args else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let name = signature_type(module, *handle as u64, position.wrapping_add(1) as u16);
    alloc_str(vm, &name.ok_or(Trap::TypeMismatch(Opcode::Call))?).map(Some)
}
