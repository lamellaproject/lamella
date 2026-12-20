//! Which uses of a `typeof` can ask the type for its members.
//!
//! Where a program looks members up, each type that a lookup can be asked about keeps its members, and `string` alone
//! has some hundred, whose bodies come with all that they reach. Most `typeof`s lead to no lookup:
//! `value.GetType() == typeof(string)`, `writers.Add(typeof(int), writer)`, `GetMethod("Add", new Type[] { typeof(int) })`.
//! So the value of a `typeof` is followed to what takes it, through locals and into the program's own methods. A use
//! that cannot be followed counts as one that can ask.
//!
//! A member of the class library that is given a type asks nothing of it. A collection can hand it back, though: a
//! program that takes one of the library's own types out of an `ArrayList`, and names it nowhere else, finds no members
//! on it. An array of types is followed, and what hands its elements out counts as a use that can ask.

use lamella_cil::{Instruction, Opcode, Operand};
use lamella_metadata::{Assembly, MethodKind, MethodSig, SigType, TypeName};

use super::{MEMBER_REF, METHOD_SPEC, METHOD_VIRTUAL, TYPE_SPEC};

/// How many locals and parameters one value is followed through.
const STEPS: u32 = 4;

/// How far before the store of a list's element the `dup` of the list is looked for.
const ELEMENT_LENGTH: usize = 12;

/// The members of a type that answer which type it is, and lead to none of its members and to no other type.
const SAYS_WHICH: [&str; 24] = [
    "Equals",
    "GetHashCode",
    "ToString",
    "IsAssignableFrom",
    "IsInstanceOfType",
    "IsDefined",
    "GetCustomAttributes",
    "get_Assembly",
    "get_AssemblyQualifiedName",
    "get_ContainsGenericParameters",
    "get_FullName",
    "get_IsAbstract",
    "get_IsArray",
    "get_IsClass",
    "get_IsEnum",
    "get_IsGenericType",
    "get_IsGenericTypeDefinition",
    "get_IsInterface",
    "get_IsNotPublic",
    "get_IsPointer",
    "get_IsPublic",
    "get_IsValueType",
    "get_Name",
    "get_Namespace",
];

/// Whether the type that the `ldtoken` at `position` of `code`, in `assembly`, names can be asked for its members.
pub(super) fn typeof_can_ask(assembly: &Assembly<'_>, code: &[Instruction], position: usize) -> bool {
    let makes_type = code
        .get(position + 1)
        .and_then(|next| Callee::of(assembly, next))
        .is_some_and(|callee| callee.is_of("System", "Type") && callee.name == "GetTypeFromHandle");
    !makes_type || can_ask(assembly, code, position + 2, Held::Type, STEPS)
}

/// What the followed value is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// The type.
    Type,
    /// An array that holds it.
    List,
}

/// Whether the value on top of the stack before the instruction at `at`, which is what `held` says, leads to a lookup of
/// members.
fn can_ask(assembly: &Assembly<'_>, code: &[Instruction], at: usize, held: Held, steps: u32) -> bool {
    let Some((taker, operand)) = taken_by(assembly, code, at) else {
        return true;
    };
    let instruction = &code[taker];
    match instruction.opcode {
        // Compared, tested for null, counted or dropped.
        Opcode::Ceq
        | Opcode::CgtUn
        | Opcode::Beq
        | Opcode::BeqS
        | Opcode::BneUn
        | Opcode::BneUnS
        | Opcode::Brtrue
        | Opcode::BrtrueS
        | Opcode::Brfalse
        | Opcode::BrfalseS
        | Opcode::Ldlen
        | Opcode::Pop => false,
        // An element of a list in the making: `dup`, its index, the element, this store. The list is then on top.
        Opcode::StelemRef if operand == 2 => {
            let in_the_making = (0..taker)
                .rev()
                .take(ELEMENT_LENGTH)
                .any(|dup| code[dup].opcode == Opcode::Dup && taken_by(assembly, code, dup + 1) == Some((taker, 0)));
            !in_the_making || can_ask(assembly, code, taker + 1, Held::List, steps)
        }
        // That list, before its next element.
        Opcode::Dup => match taken_by(assembly, code, taker + 1) {
            Some((store, 0)) if code[store].opcode == Opcode::StelemRef => can_ask(assembly, code, store + 1, held, steps),
            _ => true,
        },
        Opcode::Call | Opcode::Callvirt | Opcode::Newobj => {
            Callee::of(assembly, instruction)
                .is_none_or(|callee| callee.can_ask(assembly, instruction.opcode, operand, held, steps))
        }
        _ => match Slot::stored_by(instruction) {
            Some(local) if steps > 0 => local.can_ask(assembly, code, held, steps - 1),
            _ => true,
        },
    }
}

/// A local or a parameter of a method.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Argument(u16),
    Local(u16),
}

impl Slot {
    /// Whether a value held here leads to a lookup of members from some use of it in `code`.
    fn can_ask(self, assembly: &Assembly<'_>, code: &[Instruction], held: Held, steps: u32) -> bool {
        code.iter().enumerate().any(|(at, instruction)| {
            Slot::addressed_by(instruction) == Some(self)
                || (Slot::loaded_by(instruction) == Some(self) && can_ask(assembly, code, at + 1, held, steps))
        })
    }

    fn loaded_by(instruction: &Instruction) -> Option<Slot> {
        Some(match (instruction.opcode, &instruction.operand) {
            (Opcode::Ldarg0, _) => Slot::Argument(0),
            (Opcode::Ldarg1, _) => Slot::Argument(1),
            (Opcode::Ldarg2, _) => Slot::Argument(2),
            (Opcode::Ldarg3, _) => Slot::Argument(3),
            (Opcode::LdargS | Opcode::Ldarg, &Operand::Variable(slot)) => Slot::Argument(slot),
            (Opcode::Ldloc0, _) => Slot::Local(0),
            (Opcode::Ldloc1, _) => Slot::Local(1),
            (Opcode::Ldloc2, _) => Slot::Local(2),
            (Opcode::Ldloc3, _) => Slot::Local(3),
            (Opcode::LdlocS | Opcode::Ldloc, &Operand::Variable(slot)) => Slot::Local(slot),
            _ => return None,
        })
    }

    fn addressed_by(instruction: &Instruction) -> Option<Slot> {
        Some(match (instruction.opcode, &instruction.operand) {
            (Opcode::LdargaS | Opcode::Ldarga, &Operand::Variable(slot)) => Slot::Argument(slot),
            (Opcode::LdlocaS | Opcode::Ldloca, &Operand::Variable(slot)) => Slot::Local(slot),
            _ => return None,
        })
    }

    fn stored_by(instruction: &Instruction) -> Option<Slot> {
        Some(match (instruction.opcode, &instruction.operand) {
            (Opcode::Stloc0, _) => Slot::Local(0),
            (Opcode::Stloc1, _) => Slot::Local(1),
            (Opcode::Stloc2, _) => Slot::Local(2),
            (Opcode::Stloc3, _) => Slot::Local(3),
            (Opcode::StlocS | Opcode::Stloc, &Operand::Variable(slot)) => Slot::Local(slot),
            _ => return None,
        })
    }
}

/// The method that a call names.
struct Callee<'a> {
    /// The type that declares it; for a constructed type its generic definition.
    owner: Option<TypeName<'a>>,
    name: &'a str,
    signature: MethodSig,
    /// Its row in the `MethodDef` table, where the assembly that calls it declares it.
    definition: Option<u32>,
}

impl<'a> Callee<'a> {
    fn of(assembly: &Assembly<'a>, instruction: &Instruction) -> Option<Callee<'a>> {
        let Operand::Token(mut token) = instruction.operand else {
            return None;
        };
        if !matches!(instruction.opcode, Opcode::Call | Opcode::Callvirt | Opcode::Newobj) {
            return None;
        }
        if token.table() == METHOD_SPEC {
            token = assembly.method_spec_method(token)?;
        }
        let method = assembly.resolve_method(token)?;
        let owner = method.declaring_type.or_else(|| {
            let parent = (token.table() == MEMBER_REF).then(|| assembly.member_ref(token.row()))??.parent();
            let spelled = (parent.table() == TYPE_SPEC).then(|| assembly.type_spec_signature(parent))??;
            let SigType::GenericInst { definition, .. } = spelled else {
                return None;
            };
            match *definition {
                SigType::Class(named) | SigType::ValueType(named) => assembly.type_token_name(named),
                _ => None,
            }
        });
        let definition = match method.kind {
            MethodKind::Definition(row) => Some(row),
            MethodKind::Reference => None,
        };
        Some(Callee { owner, name: method.name?, signature: method.signature?, definition })
    }

    fn is_of(&self, namespace: &str, name: &str) -> bool {
        self.owner.is_some_and(|owner| (owner.namespace, owner.name) == (namespace, name))
    }

    /// Whether the call leads from its operand `operand`, the first being 0, to a lookup of members.
    fn can_ask(&self, assembly: &Assembly<'_>, opcode: Opcode, operand: usize, held: Held, steps: u32) -> bool {
        let takes_object = self.signature.has_this && opcode != Opcode::Newobj;
        let of_type = self.is_of("System", "Type")
            || self.is_of("System.Reflection", "MemberInfo")
            || self.is_of("System", "Object");
        if of_type {
            return takes_object && operand == 0 && !SAYS_WHICH.contains(&self.name);
        }
        if let Some(method) = self.definition.and_then(|row| assembly.method(row)) {
            let body = method.body().filter(|_| steps > 0 && method.flags() & METHOD_VIRTUAL == 0);
            let slot = operand + usize::from(opcode == Opcode::Newobj);
            return body.is_none_or(|body| {
                u16::try_from(slot).map_or(true, |slot| Slot::Argument(slot).can_ask(assembly, &body.code, held, steps - 1))
            });
        }
        held == Held::List || !self.owner.is_some_and(|owner| owner.namespace == "System" || owner.namespace.starts_with("System."))
    }
}

/// Which instruction of `code` takes the value on top of the stack before the one at `at`, and as which of its operands,
/// the first being 0. Nothing where the code branches before that.
fn taken_by(assembly: &Assembly<'_>, code: &[Instruction], at: usize) -> Option<(usize, usize)> {
    let mut above = 0usize;
    for (position, instruction) in code.iter().enumerate().skip(at) {
        let (taken, given) = stack_effect(assembly, instruction)?;
        if taken > above {
            return Some((position, taken - 1 - above));
        }
        above = above - taken + given;
        if matches!(instruction.operand, Operand::Target(_) | Operand::Switch(_)) {
            return None;
        }
    }
    None
}

/// How many values `instruction` takes from the stack and how many it puts there (ECMA-335 6th ed III), for what stands
/// between a value and its use; nothing for any other.
fn stack_effect(assembly: &Assembly<'_>, instruction: &Instruction) -> Option<(usize, usize)> {
    Some(match instruction.opcode {
        Opcode::Nop
        | Opcode::Br
        | Opcode::BrS
        | Opcode::Constrained
        | Opcode::Readonly
        | Opcode::Tail
        | Opcode::Unaligned
        | Opcode::Volatile => (0, 0),
        Opcode::Ldnull
        | Opcode::Ldstr
        | Opcode::Ldtoken
        | Opcode::Ldftn
        | Opcode::Ldsfld
        | Opcode::Ldsflda
        | Opcode::Sizeof
        | Opcode::LdcI4M1
        | Opcode::LdcI40
        | Opcode::LdcI41
        | Opcode::LdcI42
        | Opcode::LdcI43
        | Opcode::LdcI44
        | Opcode::LdcI45
        | Opcode::LdcI46
        | Opcode::LdcI47
        | Opcode::LdcI48
        | Opcode::LdcI4S
        | Opcode::LdcI4
        | Opcode::LdcI8
        | Opcode::LdcR4
        | Opcode::LdcR8 => (0, 1),
        Opcode::Dup => (1, 2),
        Opcode::Box
        | Opcode::Castclass
        | Opcode::Isinst
        | Opcode::Ldfld
        | Opcode::Ldflda
        | Opcode::Ldlen
        | Opcode::Ldobj
        | Opcode::Newarr
        | Opcode::Unbox
        | Opcode::UnboxAny
        | Opcode::ConvI
        | Opcode::ConvI1
        | Opcode::ConvI2
        | Opcode::ConvI4
        | Opcode::ConvI8
        | Opcode::ConvU1
        | Opcode::ConvU2
        | Opcode::ConvU4
        | Opcode::ConvU8
        | Opcode::ConvR4
        | Opcode::ConvR8 => (1, 1),
        Opcode::Add
        | Opcode::And
        | Opcode::Ceq
        | Opcode::Cgt
        | Opcode::CgtUn
        | Opcode::Clt
        | Opcode::CltUn
        | Opcode::Ldelem
        | Opcode::LdelemI4
        | Opcode::LdelemRef
        | Opcode::Mul
        | Opcode::Or
        | Opcode::Sub
        | Opcode::Xor => (2, 1),
        Opcode::Brfalse
        | Opcode::BrfalseS
        | Opcode::Brtrue
        | Opcode::BrtrueS
        | Opcode::Pop
        | Opcode::Stsfld
        | Opcode::Switch
        | Opcode::Throw => (1, 0),
        Opcode::Beq | Opcode::BeqS | Opcode::BneUn | Opcode::BneUnS | Opcode::Stfld => (2, 0),
        Opcode::Stelem | Opcode::StelemI4 | Opcode::StelemRef => (3, 0),
        Opcode::Call | Opcode::Callvirt | Opcode::Newobj => {
            let signature = Callee::of(assembly, instruction)?.signature;
            let makes = instruction.opcode == Opcode::Newobj;
            let object = usize::from(signature.has_this && !makes);
            let result = usize::from(makes || !matches!(signature.return_type, SigType::Void));
            (signature.parameters.len() + object, result)
        }
        _ if Slot::stored_by(instruction).is_some() => (1, 0),
        _ if Slot::loaded_by(instruction).or(Slot::addressed_by(instruction)).is_some() => (0, 1),
        _ => return None,
    })
}
