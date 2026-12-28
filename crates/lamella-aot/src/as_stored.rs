//! Calls that copy or store the elements of an array and cannot convert one.
//!
//! `Array.Copy`, `Array.CopyTo` and `Array.SetValue` widen a number where the element types differ, and `Array.Copy` takes
//! boxes apart. A program pays for that code in flash, and most programs copy between arrays of one type. So the class
//! library has a second method behind each of the three, which moves and stores elements as they are, and a call goes there
//! when the static types of its arguments leave nothing to convert.
//!
//! Where the types do not say so, the call stays as it was written.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use lamella_cil::{Instruction, MethodBodyImage, Opcode, Operand};
use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, Method, SigType, TypeDef, TypeName};
use lamella_token::Token;

/// Set in the token of a call that goes to the second method. No metadata table has a number this high (ECMA-335 II.22).
const MARK: u32 = 0x4000_0000;

/// The token as the call was written, for a marked one.
pub(crate) fn unmarked(token: Token) -> Option<Token> {
    let plain = Token(token.0 & !MARK);
    (plain != token && matches!(plain.table(), table::METHOD_DEF | table::MEMBER_REF)).then_some(plain)
}

/// The row of the method that does what the method `name` of `array`, the class library's `System.Array`, does and converts
/// nothing.
pub(crate) fn counterpart(array: &TypeDef<'_>, name: &str, arity: usize) -> Option<u32> {
    let wanted = match (name, arity) {
        ("Copy", 3 | 5) => "CopyAsStored",
        ("CopyTo", 2) => "CopyToAsStored",
        ("SetValue", 2) => "SetAsStored",
        _ => return None,
    };
    array
        .methods()
        .find(|method| {
            method.name() == Some(wanted) && method.signature().is_some_and(|signature| signature.parameters.len() == arity)
        })
        .map(|method| method.rid())
}

/// Marks each call in `body`, the body of `method` in `assembly`, whose arguments leave nothing to convert. `reaches` says
/// whether a marked token stands for a method: not where the program has a `System.Array` of its own, and not where the
/// class library at hand lacks the second method.
pub(crate) fn mark(assembly: &Assembly<'_>, method: &Method<'_>, body: &mut MethodBodyImage, reaches: &dyn Fn(Token) -> bool) {
    let mut found = Vec::new();
    let mut types = None;
    for (at, instruction) in body.code.iter().enumerate() {
        let (Opcode::Call | Opcode::Callvirt, &Operand::Token(token)) = (instruction.opcode, &instruction.operand) else {
            continue;
        };
        let Some(depths) = operands_of(assembly, token) else { continue };
        let types = types.get_or_insert_with(|| StaticTypes::of(assembly, method, &body.code));
        let marked = Token(token.0 | MARK);
        if types.leave_nothing_to_convert(at, depths) && reaches(marked) {
            found.push((at, marked));
        }
    }
    for (at, marked) in found {
        body.code[at].operand = Operand::Token(marked);
    }
}

/// How far below the top of the stack a call finds what it reads and what it writes to.
#[derive(Clone, Copy)]
enum Depths {
    Copy { source: usize, destination: usize },
    Store { array: usize, value: usize },
}

fn operands_of(assembly: &Assembly<'_>, token: Token) -> Option<Depths> {
    if !matches!(token.table(), table::METHOD_DEF | table::MEMBER_REF) {
        return None;
    }
    let method = assembly.resolve_method(token)?;
    let TypeName { namespace: "System", name: "Array" } = method.declaring_type? else {
        return None;
    };
    let parameters = method.signature?.parameters;
    if parameters.last() != Some(&SigType::I4) {
        return None;
    }
    Some(match (method.name?, parameters.len()) {
        ("Copy", 3) => Depths::Copy { source: 2, destination: 1 },
        ("Copy", 5) => Depths::Copy { source: 4, destination: 2 },
        ("CopyTo", 2) => Depths::Copy { source: 2, destination: 1 },
        ("SetValue", 2) => Depths::Store { array: 2, value: 1 },
        _ => return None,
    })
}

/// What a value on the stack is.
#[derive(Clone)]
enum Value {
    /// A value of the type, or of one that is assignable to it.
    Typed(SigType),
    /// A box that a `box` instruction made of the type.
    Boxed(SigType),
}

/// The static types of the values in one body.
struct StaticTypes<'m, 'a> {
    assembly: &'m Assembly<'a>,
    code: &'m [Instruction],
    arguments: Vec<Option<SigType>>,
    locals: Vec<SigType>,
    /// Where a branch leads to, so that the instruction before is not the only one that comes before.
    targets: BTreeSet<usize>,
}

impl<'m, 'a> StaticTypes<'m, 'a> {
    fn of(assembly: &'m Assembly<'a>, method: &Method<'_>, code: &'m [Instruction]) -> Self {
        let mut arguments = Vec::new();
        if let Some(signature) = method.signature() {
            if signature.has_this {
                arguments.push(None);
            }
            arguments.extend(signature.parameters.into_iter().map(Some));
        }
        let mut targets = BTreeSet::new();
        for instruction in code {
            match &instruction.operand {
                Operand::Target(target) => {
                    targets.insert(*target as usize);
                }
                Operand::Switch(cases) => targets.extend(cases.iter().map(|&target| target as usize)),
                _ => {}
            }
        }
        StaticTypes { assembly, code, arguments, locals: method.local_variables(), targets }
    }

    fn leave_nothing_to_convert(&self, call: usize, depths: Depths) -> bool {
        match depths {
            Depths::Copy { source, destination } => {
                let (Some(Value::Typed(from)), Some(Value::Typed(to))) =
                    (self.value(call, source), self.value(call, destination))
                else {
                    return false;
                };
                let (Some(element), Some(taken)) = (element_of(&from), element_of(&to)) else {
                    return false;
                };
                // Two arrays of one static type can still differ at run time, as int[] and uint[] do, or string[] and
                // object[]. Neither pair is converted. An array of references takes a box of any value.
                element == taken || (is_reference(taken) && !matches!(element, SigType::Pointer(_)))
            }
            Depths::Store { array, value } => {
                let Some(Value::Typed(array)) = self.value(call, array) else { return false };
                let Some(taken) = element_of(&array) else { return false };
                is_reference(taken) || matches!(self.value(call, value), Some(Value::Boxed(of)) if of == *taken)
            }
        }
    }

    /// The value that lies `depth` below the top of the stack before the instruction at `at`: found backwards, at the
    /// instruction that put it there. Nothing where another path could have put a different one there.
    fn value(&self, at: usize, depth: usize) -> Option<Value> {
        let mut depth = depth;
        for position in (0..at).rev() {
            if self.targets.contains(&(position + 1)) {
                return None;
            }
            let instruction = &self.code[position];
            let (taken, given) = self.stack_effect(instruction)?;
            if depth < given {
                return self.result(position);
            }
            depth = depth - given + taken;
        }
        None
    }

    /// What the instruction at `position` puts on the stack.
    fn result(&self, position: usize) -> Option<Value> {
        let instruction = &self.code[position];
        let token = match instruction.operand {
            Operand::Token(token) => Some(token),
            _ => None,
        };
        let argument = |number: usize| self.arguments.get(number).cloned().flatten();
        let local = |number: usize| self.locals.get(number).cloned();
        let typed = match (instruction.opcode, &instruction.operand) {
            (Opcode::Dup, _) => return self.value(position, 0),
            (Opcode::Box, _) => return self.named(token?).map(Value::Boxed),
            (Opcode::Ldarg0, _) => argument(0),
            (Opcode::Ldarg1, _) => argument(1),
            (Opcode::Ldarg2, _) => argument(2),
            (Opcode::Ldarg3, _) => argument(3),
            (Opcode::LdargS | Opcode::Ldarg, &Operand::Variable(number)) => argument(usize::from(number)),
            (Opcode::Ldloc0, _) => local(0),
            (Opcode::Ldloc1, _) => local(1),
            (Opcode::Ldloc2, _) => local(2),
            (Opcode::Ldloc3, _) => local(3),
            (Opcode::LdlocS | Opcode::Ldloc, &Operand::Variable(number)) => local(usize::from(number)),
            (Opcode::Ldfld | Opcode::Ldsfld, _) => self.field(token?),
            (Opcode::Call | Opcode::Callvirt, _) => self.returned(token?),
            (Opcode::Newarr, _) => self.named(token?).map(|element| SigType::SzArray(Box::new(element))),
            (Opcode::Castclass, _) => self.named(token?),
            (Opcode::LdelemRef, _) => match self.value(position, 1)? {
                Value::Typed(array) => element_of(&array).cloned(),
                Value::Boxed(_) => None,
            },
            _ => None,
        };
        typed.map(Value::Typed)
    }

    fn field(&self, token: Token) -> Option<SigType> {
        if token.table() != table::MEMBER_REF {
            return self.assembly.field_signature(token);
        }
        let member = self.assembly.member_ref(token.row())?;
        self.closed_by(member.parent(), member.field_type()?)
    }

    fn returned(&self, token: Token) -> Option<SigType> {
        let returned = match token.table() {
            table::METHOD_DEF | table::MEMBER_REF => self.assembly.resolve_method(token)?.signature?.return_type,
            _ => return None,
        };
        if token.table() == table::METHOD_DEF {
            return Some(returned);
        }
        self.closed_by(self.assembly.member_ref(token.row())?.parent(), returned)
    }

    /// `ty`, from the signature of a member of `parent`, with the arguments of a constructed parent in the place of its
    /// parameters.
    fn closed_by(&self, parent: Token, ty: SigType) -> Option<SigType> {
        if parent.table() != table::TYPE_SPEC {
            return Some(ty);
        }
        match self.assembly.type_spec_signature(parent)? {
            SigType::GenericInst { arguments, .. } => crate::generics::substitute_sig(&ty, &arguments),
            _ => Some(ty),
        }
    }

    /// The type at `token`, spelled as a signature spells it. Nothing for a type of another assembly that is no primitive,
    /// because its row does not say whether it is a value type.
    fn named(&self, token: Token) -> Option<SigType> {
        match token.table() {
            table::TYPE_SPEC => self.assembly.type_spec_signature(token),
            table::TYPE_DEF | table::TYPE_REF => {
                let name = self.assembly.type_token_name(token)?;
                if let Some(primitive) = crate::resolver::sig_type_of_a_core_name(name.namespace, name.name) {
                    return Some(primitive);
                }
                let type_def = (token.table() == table::TYPE_DEF).then(|| self.assembly.type_def(token.row()))??;
                Some(if type_def.is_value_type() { SigType::ValueType(token) } else { SigType::Class(token) })
            }
            _ => None,
        }
    }

    /// How many values `instruction` takes from the stack and how many it puts there (ECMA-335 III). Nothing for one that
    /// control does not leave for the next instruction, and for the few that no argument of these calls stands behind.
    fn stack_effect(&self, instruction: &Instruction) -> Option<(usize, usize)> {
        use Opcode as O;
        Some(match instruction.opcode {
            O::Nop | O::Constrained | O::Readonly | O::Tail | O::Unaligned | O::Volatile => (0, 0),
            O::Ldarg0 | O::Ldarg1 | O::Ldarg2 | O::Ldarg3 | O::LdargS | O::Ldarg | O::LdargaS | O::Ldarga
            | O::Ldloc0 | O::Ldloc1 | O::Ldloc2 | O::Ldloc3 | O::LdlocS | O::Ldloc | O::LdlocaS | O::Ldloca
            | O::Ldnull | O::Ldstr | O::Ldtoken | O::Ldftn | O::Ldsfld | O::Ldsflda | O::Sizeof
            | O::LdcI4M1 | O::LdcI40 | O::LdcI41 | O::LdcI42 | O::LdcI43 | O::LdcI44 | O::LdcI45 | O::LdcI46
            | O::LdcI47 | O::LdcI48 | O::LdcI4S | O::LdcI4 | O::LdcI8 | O::LdcR4 | O::LdcR8 => (0, 1),
            O::Dup => (1, 2),
            O::Box | O::Castclass | O::Isinst | O::Ldfld | O::Ldflda | O::Ldlen | O::Ldobj | O::Newarr | O::Unbox
            | O::UnboxAny | O::Neg | O::Not
            | O::LdindI1 | O::LdindU1 | O::LdindI2 | O::LdindU2 | O::LdindI4 | O::LdindU4 | O::LdindI8 | O::LdindI
            | O::LdindR4 | O::LdindR8 | O::LdindRef
            | O::ConvI1 | O::ConvI2 | O::ConvI4 | O::ConvI8 | O::ConvR4 | O::ConvR8 | O::ConvU1 | O::ConvU2
            | O::ConvU4 | O::ConvU8 | O::ConvI | O::ConvU | O::ConvRUn => (1, 1),
            O::Add | O::Sub | O::Mul | O::Div | O::DivUn | O::Rem | O::RemUn | O::And | O::Or | O::Xor | O::Shl
            | O::Shr | O::ShrUn | O::AddOvf | O::AddOvfUn | O::SubOvf | O::SubOvfUn | O::MulOvf | O::MulOvfUn
            | O::Ceq | O::Cgt | O::CgtUn | O::Clt | O::CltUn | O::Ldelem | O::Ldelema
            | O::LdelemI1 | O::LdelemU1 | O::LdelemI2 | O::LdelemU2 | O::LdelemI4 | O::LdelemU4 | O::LdelemI8
            | O::LdelemI | O::LdelemR4 | O::LdelemR8 | O::LdelemRef => (2, 1),
            O::Pop | O::Stloc0 | O::Stloc1 | O::Stloc2 | O::Stloc3 | O::StlocS | O::Stloc | O::StargS | O::Starg
            | O::Stsfld | O::Brfalse | O::BrfalseS | O::Brtrue | O::BrtrueS | O::Initobj => (1, 0),
            O::Stfld | O::Stobj | O::StindRef | O::StindI1 | O::StindI2 | O::StindI4 | O::StindI8 | O::StindI
            | O::StindR4 | O::StindR8
            | O::Beq | O::BeqS | O::BneUn | O::BneUnS | O::Bge | O::BgeS | O::BgeUn | O::BgeUnS | O::Bgt | O::BgtS
            | O::BgtUn | O::BgtUnS | O::Ble | O::BleS | O::BleUn | O::BleUnS | O::Blt | O::BltS | O::BltUn
            | O::BltUnS => (2, 0),
            O::Stelem | O::StelemI | O::StelemI1 | O::StelemI2 | O::StelemI4 | O::StelemI8 | O::StelemR4
            | O::StelemR8 | O::StelemRef => (3, 0),
            O::Call | O::Callvirt | O::Newobj => {
                let Operand::Token(token) = instruction.operand else { return None };
                let token = match token.table() {
                    table::METHOD_SPEC => self.assembly.method_spec_method(token)?,
                    _ => token,
                };
                let signature = self.assembly.resolve_method(token)?.signature?;
                let makes = instruction.opcode == O::Newobj;
                let receiver = usize::from(signature.has_this && !makes);
                let given = usize::from(makes || !matches!(signature.return_type, SigType::Void));
                (signature.parameters.len() + receiver, given)
            }
            _ => return None,
        })
    }
}

fn element_of(array: &SigType) -> Option<&SigType> {
    match array {
        SigType::SzArray(element) | SigType::Array { element, .. } => Some(element),
        _ => None,
    }
}

/// Whether every value of the type is a reference. A type parameter can stand for either.
fn is_reference(ty: &SigType) -> bool {
    match ty {
        SigType::String | SigType::Object | SigType::Class(_) | SigType::SzArray(_) | SigType::Array { .. } => true,
        SigType::GenericInst { definition, .. } => matches!(**definition, SigType::Class(_)),
        _ => false,
    }
}
