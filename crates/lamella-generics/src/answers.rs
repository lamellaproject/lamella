//! Which method runs when a virtual method, or an interface's, is called, by the type of the receiver
//! ([`Program::answers`]).

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, SigType, TypeDef};
use lamella_token::Token;

use crate::methods::type_parameter_count;
use crate::{METHOD_NEWSLOT, PATH_BACKSTOP, Program, TypeArg, sig_to_type_arg};

/// A row of one of the assemblies that a [`Program`] was built with: the assembly, by its position there, and
/// the row's number.
pub type RowAt = (usize, u32);

/// What runs when a virtual method, or an interface's, is called on a receiver of one type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    /// The receiver's type, a `TypeDef` row.
    pub receiver: RowAt,
    /// The method that runs, a `MethodDef` row. It is an abstract one where an abstract class leaves the
    /// method to the classes below it, and no object is of that class.
    pub method: RowAt,
    /// Whether a type implements the interface's method explicitly here: a `MethodImpl` row says so, and the
    /// method's own name (`ITag.Tag`) is not the interface method's.
    pub explicit: bool,
}

/// `mdMemberAccessMask` and `mdPublic` (ECMA-335 6th ed II.23.1.10, Flags for methods): who can call a method,
/// and everyone.
const ACCESS_MASK: u32 = 0x0007;
const PUBLIC: u32 = 0x0006;

/// A type in a line of base types, which begins at one type and goes up ([`Program::line_of`]).
struct Above {
    at: RowAt,
    /// What its type parameters stand for, in terms of those of the first type in the line.
    arguments: Vec<TypeArg>,
}

/// A method's name and signature as a virtual call matches them (ECMA-335 6th ed II.9.9, Inheritance and
/// overriding): each type by its full name, the declaring type's arguments in place, and a type parameter of
/// the method by its number.
#[derive(PartialEq, Eq)]
struct Shape {
    name: String,
    arity: u32,
    /// The return type, then the parameters.
    signature: Vec<String>,
}

impl<'a> Program<'a> {
    /// Which method runs when `declaration`, a virtual method or an interface's, is called on a receiver of each
    /// type that has it. `declaration` is a `MethodDef` row. The types are the classes and structs of every
    /// given assembly, in the order of the assemblies and of their rows.
    ///
    /// - **A class's method** is answered by the last override on the way down from the class that declares it
    ///   to the receiver's. A `new virtual` method of the same name and signature begins another slot, and what
    ///   overrides that one overrides nothing here (ECMA-335 6th ed II.10.3.1, Introducing a virtual method).
    /// - **An interface's method** is answered as ECMA-335 6th ed II.12.2 says (Implementing virtual methods on
    ///   interfaces). The class nearest to the receiver's that names the interface decides: its explicit
    ///   implementation, and else a public virtual method of the name and signature that it declares or inherits.
    ///
    /// Each is settled in the class that names the interface, or that declares the override, by the signatures
    /// as they read there. `Tag(T, U)` and `Tag(int, U)` of a `Base<T>` are two methods for a class below
    /// `Base<int>` as well, where both read `Tag(int, U)`.
    ///
    /// **OF A GENERIC TYPE THIS IS ABOUT THE DECLARATION AND NO INSTANTIATION.** Whether a receiver is a
    /// `Base<int>` or a `Base<string>` is not looked at, so a caller that has a method of a constructed type
    /// cannot use the answer as it stands.
    #[must_use]
    pub fn answers(&self, declaration: RowAt) -> Vec<Answer> {
        let Some(declaring) = self.declaring_type(declaration) else {
            return Vec::new();
        };
        let of_interface = self.type_at(declaring).is_some_and(|ty| ty.is_interface());
        let mut answers = Vec::new();
        for (position, assembly) in self.assemblies.iter().enumerate() {
            for type_def in assembly.type_defs() {
                if type_def.is_interface() {
                    continue;
                }
                let receiver = (position, type_def.token().row());
                let line = self.line_of(receiver);
                let answer = if of_interface {
                    self.implementation(&line, declaring, declaration)
                } else {
                    line.iter()
                        .position(|class| class.at == declaring)
                        .map(|holder| (self.last_override(&line, holder, declaration), false))
                };
                if let Some((method, explicit)) = answer {
                    answers.push(Answer {
                        receiver,
                        method,
                        explicit,
                    });
                }
            }
        }
        answers
    }

    /// Whether a class or a structure of the given assemblies implements the interface that declares `declaration`,
    /// a `MethodDef` row, and has no method for it, so that no answer of [`Self::answers`] tells of the type. A call on
    /// an object of it runs a body that an interface declares (C# 8.0, Default interface methods). An abstract class
    /// does not count, because no object is of it.
    #[must_use]
    pub fn is_left_to_an_interface(&self, declaration: RowAt) -> bool {
        let Some(interface) = self.declaring_type(declaration) else {
            return false;
        };
        self.assemblies.iter().enumerate().any(|(position, assembly)| {
            assembly.type_defs().filter(|declared| !declared.is_interface() && !declared.is_abstract()).any(|declared| {
                let line = self.line_of((position, declared.token().row()));
                line.iter().any(|class| self.listed(class, interface).is_some())
                    && self.implementation(&line, interface, declaration).is_none()
            })
        })
    }

    /// What answers the method `declaration` of `interface` on a receiver of the first type in `line`, and
    /// whether a class implements it explicitly there.
    fn implementation(
        &self,
        line: &[Above],
        interface: RowAt,
        declaration: RowAt,
    ) -> Option<(RowAt, bool)> {
        let deciding = line.iter().position(|class| {
            self.listed(class, interface).is_some() || self.explicit(class.at, declaration).is_some()
        })?;
        let own = self.line_of(line[deciding].at);
        let arguments = self.listed(&own[0], interface).unwrap_or_default();
        let wanted = self.shape(declaration, &arguments);
        for (above, class) in own.iter().enumerate() {
            let holder = deciding + above;
            if let Some(method) = self.explicit(class.at, declaration) {
                return Some((self.last_override(line, holder, method), true));
            }
            let public = wanted
                .as_ref()
                .and_then(|wanted| self.declared_virtual_at(class, wanted, true));
            if let Some((method, _)) = public {
                return Some((self.last_override(line, holder, method), false));
            }
        }
        None
    }

    /// The last override of `method`, which the type at `holder` in `line` declares, on the way from there to
    /// the first type in `line`. It is `method` itself when nothing overrides it.
    fn last_override(&self, line: &[Above], holder: usize, method: RowAt) -> RowAt {
        let mut last = method;
        let (mut begins, mut holder) = (method, holder);
        for index in (0..holder).rev() {
            let own = self.line_of(line[index].at);
            let (class, Some(held)) = (&own[0], own.get(holder - index)) else {
                break;
            };
            if let Some(explicit) = self.explicit(class.at, last) {
                last = explicit;
                (begins, holder) = (explicit, index);
                continue;
            }
            let wanted = self.shape(begins, &held.arguments);
            match wanted.and_then(|wanted| self.declared_virtual_at(class, &wanted, false)) {
                Some((_, true)) => break,
                Some((found, false)) => last = found,
                None => {}
            }
        }
        last
    }

    /// The virtual method of the shape `wanted` that `class` declares, and whether it is a `newslot` one. With
    /// `public`, a public method alone.
    fn declared_virtual_at(
        &self,
        class: &Above,
        wanted: &Shape,
        public: bool,
    ) -> Option<(RowAt, bool)> {
        self.type_at(class.at)?.methods().find_map(|method| {
            let at = (class.at.0, method.rid());
            let matches = method.is_virtual()
                && (!public || method.flags() & ACCESS_MASK == PUBLIC)
                && method.name() == Some(&*wanted.name)
                && self.shape(at, &class.arguments).as_ref() == Some(wanted);
            matches.then(|| (at, method.flags() & METHOD_NEWSLOT != 0))
        })
    }

    /// The method that a `MethodImpl` row of `class` puts in the place of `declaration` (ECMA-335 6th ed
    /// II.22.27, MethodImpl).
    fn explicit(&self, class: RowAt, declaration: RowAt) -> Option<RowAt> {
        let declared = |token| self.named_method(class.0, token).ok()?.declared;
        self.type_at(class)?
            .method_impls()
            .find(|&(_, replaced)| declared(replaced) == Some(declaration))
            .and_then(|(body, _)| declared(body))
    }

    /// The arguments with which `class` names `interface` among the interfaces it implements, or among those
    /// that these extend. `None` when it does not name it.
    fn listed(&self, class: &Above, interface: RowAt) -> Option<Vec<TypeArg>> {
        let mut seen: BTreeSet<RowAt> = BTreeSet::new();
        let mut waiting = self.interfaces_of(class);
        while let Some(found) = waiting.pop() {
            if found.at == interface {
                return Some(found.arguments);
            }
            if seen.insert(found.at) {
                waiting.extend(self.interfaces_of(&found));
            }
        }
        None
    }

    fn interfaces_of(&self, ty: &Above) -> Vec<Above> {
        self.type_at(ty.at)
            .into_iter()
            .flat_map(|type_def| type_def.interfaces().collect::<Vec<_>>())
            .filter_map(|token| self.named_by(ty, token))
            .collect()
    }

    /// The type `first` and its base types, up to the last one that the given assemblies declare.
    fn line_of(&self, first: RowAt) -> Vec<Above> {
        let parameters = type_parameter_count(&self.assemblies[first.0], first.1);
        let mut line = alloc::vec![Above {
            at: first,
            arguments: (0..parameters).map(TypeArg::Var).collect(),
        }];
        while line.len() < PATH_BACKSTOP {
            let Some(base) = line.last().and_then(|last| {
                let extends = self.type_at(last.at)?.extends();
                (extends.0 != 0).then(|| self.named_by(last, extends))?
            }) else {
                break;
            };
            line.push(base);
        }
        line
    }

    /// The type that `token`, a row of the assembly that declares `ty`, names as `ty`'s base or interface.
    fn named_by(&self, ty: &Above, token: Token) -> Option<Above> {
        let assembly = &self.assemblies[ty.at.0];
        let (definition, arguments) = if token.table() == table::TYPE_SPEC {
            constructed(assembly, token)?
        } else {
            (token, Vec::new())
        };
        let arguments = arguments
            .iter()
            .map(|argument| sig_to_type_arg(assembly, argument).ok()?.substitute(&ty.arguments, &[]))
            .collect::<Option<Vec<TypeArg>>>()?;
        Some(Above {
            at: self.type_declared(ty.at.0, definition)?,
            arguments,
        })
    }

    /// The name and the signature of the `MethodDef` row `method`, with `arguments` in the place of the
    /// declaring type's parameters. `None` when a type in it does not decode.
    fn shape(&self, method: RowAt, arguments: &[TypeArg]) -> Option<Shape> {
        let assembly = &self.assemblies[method.0];
        let method = assembly.method(method.1)?;
        let signature = method.signature()?;
        let own: Vec<TypeArg> = (0..signature.generic_param_count)
            .map(TypeArg::MVar)
            .collect();
        let spelled = core::iter::once(&signature.return_type)
            .chain(&signature.parameters)
            .map(|ty| {
                let ty = sig_to_type_arg(assembly, ty).ok()?;
                Some(ty.substitute(arguments, &own)?.name())
            })
            .collect::<Option<Vec<String>>>()?;
        Some(Shape {
            name: String::from(method.name()?),
            arity: signature.generic_param_count,
            signature: spelled,
        })
    }

    /// The type that declares the `MethodDef` row `method`, a `TypeDef` row of the same assembly.
    pub(crate) fn declaring_type(&self, method: RowAt) -> Option<RowAt> {
        let assembly = self.assemblies.get(method.0)?;
        let declaring = assembly.method_def_owner(Token::new(table::METHOD_DEF, method.1))?;
        Some((method.0, declaring.token().row()))
    }

    fn type_at(&self, at: RowAt) -> Option<TypeDef<'a>> {
        self.assemblies.get(at.0)?.type_def(at.1)
    }
}

/// The definition and the arguments of the constructed type that the `TypeSpec` row `token` is. `None` for an
/// array or a pointer.
pub(crate) fn constructed(assembly: &Assembly<'_>, token: Token) -> Option<(Token, Vec<SigType>)> {
    let SigType::GenericInst {
        definition,
        arguments,
    } = assembly.type_spec_signature(token)?
    else {
        return None;
    };
    match *definition {
        SigType::Class(token) | SigType::ValueType(token) => Some((token, arguments)),
        _ => None,
    }
}
