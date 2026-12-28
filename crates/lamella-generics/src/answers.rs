//! Which method runs when a virtual method, or an interface's, is called, by the type of the receiver:
//! for every type of a program ([`Program::answers`]), and for one closed type ([`Program::answer_on`]).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, Method, MethodSig, SigType, TypeDef};
use lamella_token::Token;

use crate::methods::type_parameter_count;
use crate::{
    Instantiation, METHOD_NEWSLOT, PATH_BACKSTOP, Program, Refusal, SpelledSignature, TypeArg, csharp_spelling, same_types,
    type_def_full_name, without_assemblies,
};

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

/// `mdMemberAccessMask` (ECMA-335 6th ed II.23.1.10, Flags for methods), and its values for who can call a method:
/// the derived classes of the same assembly, that assembly, the derived classes, either of the two, and everyone.
const ACCESS_MASK: u32 = 0x0007;
const FAMILY_AND_ASSEMBLY: u32 = 0x0002;
const ASSEMBLY: u32 = 0x0003;
const FAMILY: u32 = 0x0004;
const FAMILY_OR_ASSEMBLY: u32 = 0x0005;
const PUBLIC: u32 = 0x0006;

/// `mdVarianceMask` (ECMA-335 6th ed II.23.1.7, Flags for generic parameters): the parameter is covariant or contravariant.
const VARIANCE_MASK: u32 = 0x0003;

/// A type of a program: its declaration, and what its type parameters stand for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAt {
    /// The `TypeDef` row that declares it.
    pub at: RowAt,
    /// Its arguments, none for a type that has no type parameter. In a line of base types that begins at an open type
    /// they are in terms of that one's parameters.
    pub arguments: Vec<TypeArg>,
}

/// A method's name and signature as a virtual call matches them (ECMA-335 6th ed II.9.9, Inheritance and
/// overriding), with the declaring type's arguments in place and each type by what the program calls it: two types of
/// one name are two in a program that tells them apart.
#[derive(PartialEq, Eq)]
struct Shape {
    name: String,
    signature: SpelledSignature,
    /// The required custom modifiers, which are part of a signature (ECMA-335 6th ed II.7.1.1): a property's `init`
    /// accessor and its `set` accessor differ in one, and so do `ref int` and `ref readonly int`.
    modifiers: Vec<String>,
}

/// The slot of a virtual method in a line of base types (ECMA-335 6th ed II.10.3.1, Introducing a virtual method).
struct Slot {
    /// The method that begins it, whose name and signature an override of it has, and the place in the line of the type
    /// that declares it.
    begins: (usize, RowAt),
    /// The methods that have it: that one, and what overrides it by its signature.
    methods: Vec<RowAt>,
    /// The methods below the first that have its name and signature and another slot.
    others: Vec<RowAt>,
}

impl<'a> Program<'a> {
    /// Which method runs when `declaration`, a virtual method or an interface's, is called on a receiver of each
    /// type that has it. `declaration` is a `MethodDef` row. The types are the classes and structs of every
    /// given assembly, in the order of the assemblies and of their rows.
    ///
    /// - **A class's method** is answered by the last override on the way down from the class that declares it
    ///   to the receiver's. A `new virtual` method of the same name and signature begins another slot, and what
    ///   overrides that one overrides nothing here (ECMA-335 6th ed II.10.3.1, Introducing a virtual method). A
    ///   class overrides the nearest of those methods that it may see: an internal one is passed over by a class of
    ///   another assembly.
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
    /// cannot use the answer as it stands, and asks [`Self::answer_on`].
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
                    self.implementation(&line, declaring, None, declaration)
                } else {
                    line.iter()
                        .position(|class| class.at == declaring)
                        .map(|holder| (self.last_override(&line, holder, declaration), false))
                };
                if let Some(((_, method), explicit)) = answer {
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

    /// Which method runs when `declaration`, a virtual method that `of` declares, is called on an object of the class
    /// or structure `receiver`, by the rule of [`Self::answers`], and how many types above `receiver` the one that
    /// declares that method is. `of` is `receiver`, a class above it, or an interface that it implements. Both types
    /// are closed, and an interface's arguments tell which of its implementations is meant: a class can implement
    /// `IRead<int>` and `IRead<string>`, each with a method of its own.
    ///
    /// `None` where the receiver has no method for it: a type that is none of those, and a member that is left to the
    /// body which the interface itself declares (C# 8.0, Default interface methods).
    #[must_use]
    pub fn answer_on(&self, receiver: &TypeAt, of: &TypeAt, declaration: RowAt) -> Option<(usize, RowAt)> {
        let line = self.line_from(receiver.clone());
        if self.type_at(of.at)?.is_interface() {
            let (answer, _) = self.implementation(&line, of.at, Some(&of.arguments), declaration)?;
            return Some(answer);
        }
        let holder = line.iter().position(|class| class.at == of.at)?;
        Some(self.last_override(&line, holder, declaration))
    }

    /// What an object of `receiver`, a class or a structure, runs for `declaration`, a virtual method that `of` declares, by the rule of
    /// [`Self::answers`]: the type that declares the method that runs, with its arguments, that method's `MethodDef` row, and whether
    /// the type implements an interface's method explicitly there. `None` where `receiver` is no `of`: a class below `Box<string>` is
    /// no `Box<int>`.
    pub(crate) fn answer_for(&self, receiver: TypeAt, of: &TypeAt, declaration: RowAt) -> Option<(TypeAt, RowAt, bool)> {
        let mut line = self.line_from(receiver);
        let ((place, method), explicit) = if self.type_at(of.at)?.is_interface() {
            self.implementation(&line, of.at, Some(&of.arguments), declaration)?
        } else {
            let holder = line.iter().position(|class| class == of)?;
            (self.last_override(&line, holder, declaration), false)
        };
        Some((line.swap_remove(place), method, explicit))
    }

    /// Each method that some class or structure runs when `declaration`, a virtual method, is called, whatever arguments the type that
    /// declares it has. A class that implements `IMap<int>` and `IMap<string>` has a method for each of them, where [`Self::answers`]
    /// says one.
    pub(crate) fn answers_at_any_arguments(&self, declaration: RowAt) -> Vec<RowAt> {
        let Some(declaring) = self.declaring_type(declaration) else {
            return Vec::new();
        };
        let mut found: Vec<RowAt> = self.answers(declaration).into_iter().map(|answer| answer.method).collect();
        let constructed = type_parameter_count(&self.assemblies[declaring.0], declaring.1) > 0;
        if constructed && self.type_at(declaring).is_some_and(|ty| ty.is_interface()) {
            for receiver in self.classes() {
                let line = self.line_of(receiver);
                let mut all: Vec<Vec<TypeArg>> = Vec::new();
                for class in &line {
                    self.find_listing(class, declaring, &mut |of| {
                        if !all.iter().any(|known| known == of) {
                            all.push(of.to_vec());
                        }
                        false
                    });
                }
                let methods = all.iter().filter_map(|of| self.implementation(&line, declaring, Some(of), declaration));
                found.extend(methods.map(|((_, method), _)| method));
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The classes and structures of the given assemblies, in the order of the assemblies and of their rows.
    pub(crate) fn classes(&self) -> impl Iterator<Item = RowAt> + '_ {
        self.assemblies.iter().enumerate().flat_map(|(position, assembly)| {
            assembly.type_defs().filter(|declared| !declared.is_interface()).map(move |declared| (position, declared.token().row()))
        })
    }

    /// Whether the type at `at` is a class or a structure.
    pub(crate) fn is_class(&self, at: RowAt) -> bool {
        self.type_at(at).is_some_and(|ty| !ty.is_interface())
    }

    /// Whether the class or structure at `class` is the type at `of` or below it, or implements it, at any arguments.
    pub(crate) fn is_of(&self, class: RowAt, of: RowAt) -> bool {
        let is_interface = self.type_at(of).is_some_and(|ty| ty.is_interface());
        self.line_of(class).iter().any(|class| if is_interface { self.names_interface(class.at, of) } else { class.at == of })
    }

    /// Whether the interface at `at` has a covariant or contravariant type parameter (ECMA-335 6th ed II.9.5, Generics variance).
    #[must_use]
    pub fn is_variant(&self, at: RowAt) -> bool {
        self.variant_parameters(at).next().is_some()
    }

    /// The numbers of the covariant and contravariant type parameters of the type at `at`.
    fn variant_parameters(&self, at: RowAt) -> impl Iterator<Item = u32> + '_ {
        let coded = at.1 << 1; // a TypeOrMethodDef coded index, whose clear low bit names a TypeDef (II.24.2.6)
        let parameters = self.assemblies[at.0].generic_params();
        parameters.filter(move |&(_, flags, owner, _)| owner == coded && flags & VARIANCE_MASK != 0).map(|(number, ..)| number)
    }

    /// The other instantiations of the interface `of` that `receiver`, a class or a structure, implements and that .NET can take for `of` by the
    /// interface's variance (ECMA-335 6th ed II.9.5, Generics variance): an `IOut<string>` for an `IOut<object>`. The nearest to `receiver` is
    /// the first.
    ///
    /// **THE TYPES THAT DIFFER ARE NOT COMPARED,** except that each has to be a reference type: a value type never stands for another one
    /// (I.8.7.1). Whether a `Dog` is an `Animal` is left to whoever has to know, so of two instantiations one may be no `of`.
    #[must_use]
    pub fn variants_of(&self, receiver: &TypeAt, of: &TypeAt) -> Vec<TypeAt> {
        let varying: Vec<u32> = self.variant_parameters(of.at).collect();
        let mut variants: Vec<TypeAt> = Vec::new();
        if varying.is_empty() {
            return variants;
        }
        let stands_for = |one: &TypeArg, other: &TypeArg| one.is_reference_type() && other.is_reference_type();
        for class in self.line_from(receiver.clone()) {
            self.find_listing(&class, of.at, &mut |found| {
                let mut places = (0u32..).zip(found.iter().zip(&of.arguments));
                let is_variant = places.all(|(number, (one, other))| one == other || varying.contains(&number) && stands_for(one, other));
                if is_variant && found != of.arguments && variants.iter().all(|known| known.arguments != found) {
                    variants.push(TypeAt { at: of.at, arguments: found.to_vec() });
                }
                false
            });
        }
        variants
    }

    /// The other instantiation of the interface `of` by which an object of `receiver` answers when `declaration`, a method that the interface
    /// declares, is called on it as an `of`. `stands_for` says of an instantiation, by its arguments, whether it stands for `of` by variance.
    ///
    /// The classes are asked from `receiver` up. In one class the very interface counts first, and then the first one that stands for it, in the
    /// order in which the class lists them. So an `IOut<Cat>` that a class adds answers for the `IOut<Animal>` of the class above it (ECMA-335
    /// 6th ed II.12.2, Implementing virtual methods on interfaces). A class that lists an interface again, and has the method for it from above,
    /// adds nothing.
    ///
    /// `None` where the object answers as the `of` that it is, and where it is none.
    #[must_use]
    pub fn meant_by_variance(
        &self,
        receiver: &TypeAt,
        of: &TypeAt,
        declaration: RowAt,
        stands_for: &dyn Fn(&[TypeArg]) -> bool,
    ) -> Option<TypeAt> {
        let line = self.line_from(receiver.clone());
        for (place, class) in line.iter().enumerate() {
            let answer = |from: usize, arguments: &[TypeArg]| {
                let ((above, method), _) = self.implementation(&line[from..], of.at, Some(arguments), declaration)?;
                Some((from + above, method))
            };
            let mut added = self.instantiations_listed(class, of.at);
            added.retain(|arguments| {
                (*arguments == of.arguments || stands_for(arguments))
                    && answer(place, arguments).is_some_and(|own| answer(place + 1, arguments) != Some(own))
            });
            if added.contains(&of.arguments) {
                return None;
            }
            if let Some(arguments) = added.into_iter().next() {
                return Some(TypeAt { at: of.at, arguments });
            }
        }
        None
    }

    /// The arguments of each instantiation of `interface` that `class` lists itself, or that an interface which it lists extends, in that order.
    fn instantiations_listed(&self, class: &TypeAt, interface: RowAt) -> Vec<Vec<TypeArg>> {
        let mut found = Vec::new();
        if !self.names_interface(class.at, interface) {
            return found;
        }
        let mut seen: Vec<TypeAt> = Vec::new();
        let mut waiting = self.interfaces_of(class);
        waiting.reverse();
        while let Some(listed) = waiting.pop() {
            if seen.contains(&listed) {
                continue;
            }
            if listed.at == interface {
                found.push(listed.arguments.clone());
            }
            waiting.extend(self.interfaces_of(&listed).into_iter().rev());
            seen.push(listed);
        }
        found
    }

    /// What this program calls the type `ty`, as the assembly at the position `assembly` writes it. `None` where a name in
    /// it does not decode.
    #[must_use]
    pub fn type_named(&self, assembly: usize, ty: &SigType) -> Option<TypeArg> {
        self.from_sig(self.assemblies.get(assembly)?, ty).ok()
    }

    /// What this program calls the structure `ty`: the answer of [`Self::type_named`] for a signature that names it.
    #[must_use]
    pub fn structure_named(&self, ty: &TypeAt) -> Option<TypeArg> {
        let name = self.name_of(self.assemblies.get(ty.at.0)?, self.type_at(ty.at)?.token())?.into_boxed_str();
        Some(if ty.arguments.is_empty() {
            TypeArg::Named { name, value_type: true }
        } else {
            TypeArg::Instance { definition: name, value_type: true, arguments: ty.arguments.clone() }
        })
    }

    /// The method that `token`, a `MethodDef` or `MemberRef` row of the assembly at the position `assembly`, names, where
    /// one of the given assemblies declares it.
    #[must_use]
    pub fn method_named_by(&self, assembly: usize, token: Token) -> Option<RowAt> {
        self.named_method(assembly, token).ok()?.declared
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
                line.iter().any(|class| self.listed(class, interface, None).is_some())
                    && self.implementation(&line, interface, None, declaration).is_none()
            })
        })
    }

    /// What answers the method `declaration` of `interface` on a receiver of the first type in `line`: the place in
    /// `line` of the type that declares it, its row, and whether that type implements it explicitly. With `of`, the
    /// interface with those arguments is meant.
    fn implementation(
        &self,
        line: &[TypeAt],
        interface: RowAt,
        of: Option<&[TypeArg]>,
        declaration: RowAt,
    ) -> Option<((usize, RowAt), bool)> {
        let deciding = line.iter().position(|class| {
            self.listed(class, interface, of).is_some() || self.explicit(class, &[declaration], of).is_some()
        })?;
        let own = self.line_of(line[deciding].at);
        let arguments = self.listed(&line[deciding], interface, of).unwrap_or_default();
        let wanted = self.shape(declaration, &arguments);
        for (above, class) in own.iter().enumerate() {
            let holder = deciding + above;
            if let Some(method) = self.explicit(&line[holder], &[declaration], of) {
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

    /// The method that a call of `method`, which the type at `holder` in `line` declares, runs on an object of the first
    /// type in `line`, and the place of the type that declares it. It is `method` itself when nothing overrides it.
    ///
    /// A class overrides it by a method of its signature, or by a `MethodImpl` row that names a method with its slot:
    /// the one that begins the slot, or any that overrides that one (ECMA-335 6th ed II.10.3.2, The .override
    /// directive). In one class the row counts.
    ///
    /// The method that a row puts there has a slot of its own. What overrides it there runs here too, up to the class
    /// that overrides this slot again. So an override with a more derived return type is overridden in its turn
    /// (C# 9.0, Covariant returns).
    fn last_override(&self, line: &[TypeAt], holder: usize, method: RowAt) -> (usize, RowAt) {
        let mut last = (holder, method);
        let has_row = line[..=holder].iter().any(|class| self.rows_naming(class.at, method).next().is_some());
        let mut slot = self.slot_of(line, last, has_row);
        let mut is_put = false;
        for index in (0..=holder).rev() {
            if index < holder
                && let Some(found) = self.takes(line, index, &mut slot)
            {
                (last, is_put) = ((index, found), false);
            }
            if has_row
                && (index < holder || slot.begins.0 > holder)
                && let Some(body) = self.explicit(&line[index], &slot.methods, None)
            {
                (last, is_put) = ((index, body), true);
            }
        }
        while is_put {
            let from = last.0;
            slot = self.slot_of(line, last, true);
            is_put = false;
            for index in (0..from).rev() {
                if let Some(found) = self.takes(line, index, &mut slot) {
                    last = (index, found);
                }
                if let Some(body) = self.explicit(&line[index], &slot.methods, None) {
                    (last, is_put) = ((index, body), true);
                    break;
                }
            }
        }
        last
    }

    /// The slot of `method`, a virtual method and the place in `line` of the type that declares it. With `whole`, from the
    /// method above that begins it, where `method` is an override by its signature; and else from `method` on.
    fn slot_of(&self, line: &[TypeAt], method: (usize, RowAt), whole: bool) -> Slot {
        let mut slot = Slot { begins: method, methods: alloc::vec![method.1], others: Vec::new() };
        let overrides = |(owner, rid): RowAt| {
            self.assemblies[owner].method(rid).is_some_and(|method| method.flags() & METHOD_NEWSLOT == 0)
        };
        while whole && overrides(slot.begins.1) {
            let (place, method) = slot.begins;
            let own = self.line_of(line[place].at);
            let wanted = self.shape(method, &own[0].arguments);
            let above = wanted.and_then(|wanted| {
                own.iter().enumerate().skip(1).take(line.len() - place - 1).find_map(|(up, class)| {
                    let (found, _) = self.declared_virtual_at(class, &wanted, false)?;
                    self.may_override(own[0].at.0, found).then_some((place + up, found))
                })
            });
            let Some(above) = above else {
                break;
            };
            slot.begins = above;
            slot.methods.push(above.1);
        }
        slot
    }

    /// The method by which the class at `index` in `line` overrides `slot`, by its name and signature. It has the slot from
    /// there on.
    fn takes(&self, line: &[TypeAt], index: usize, slot: &mut Slot) -> Option<RowAt> {
        let begins = self.assemblies[slot.begins.1.0].method(slot.begins.1.1)?.name();
        if !self.type_at(line[index].at)?.methods().any(|method| method.is_virtual() && method.name() == begins) {
            return None;
        }
        let own = self.line_of(line[index].at);
        let wanted = self.shape(slot.begins.1, &own.get(slot.begins.0 - index)?.arguments)?;
        let (found, newslot) = self.declared_virtual_at(&own[0], &wanted, false)?;
        let sees = |other: RowAt| self.may_override(line[index].at.0, other);
        let is_other = slot.others.iter().any(|&other| sees(other));
        if newslot || (!is_other && !sees(slot.begins.1)) {
            slot.others.push(found);
            return None;
        }
        if is_other {
            return None;
        }
        slot.methods.push(found);
        Some(found)
    }

    /// Whether a class of the assembly at `from` may override `method`: not where the method is only for its own
    /// assembly and that is another one (ECMA-335 6th ed II.10.3.3, Accessibility and overriding).
    fn may_override(&self, from: usize, method: RowAt) -> bool {
        let declaring = &self.assemblies[method.0];
        let access = declaring.method(method.1).map_or(0, |method| method.flags() & ACCESS_MASK);
        from == method.0
            || matches!(access, FAMILY | FAMILY_OR_ASSEMBLY | PUBLIC)
            || (matches!(access, FAMILY_AND_ASSEMBLY | ASSEMBLY)
                && self.assemblies[from].assembly_name().is_some_and(|name| declaring.friend_assemblies().contains(&name)))
    }

    /// The virtual method of the shape `wanted` that `class` declares, and whether it is a `newslot` one. With
    /// `public`, a public method alone.
    fn declared_virtual_at(
        &self,
        class: &TypeAt,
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

    /// The method that a `MethodImpl` row of `class` puts in the place of one of `declarations`, methods of one name
    /// (ECMA-335 6th ed II.22.27, MethodImpl). With `of`, in the place of the one that the type with those arguments
    /// declares.
    fn explicit(&self, class: &TypeAt, declarations: &[RowAt], of: Option<&[TypeArg]>) -> Option<RowAt> {
        self.rows_naming(class.at, *declarations.first()?).find_map(|(body, replaced)| {
            let named = self.named_method(class.at.0, replaced).ok()?;
            let meant = named.declared.is_some_and(|declared| declarations.contains(&declared))
                && of.is_none_or(|of| self.standing_for(class, &named.type_arguments).as_deref() == Some(of));
            if meant { self.named_method(class.at.0, body).ok()?.declared } else { None }
        })
    }

    /// The `MethodImpl` rows of the type at `class` that replace a method with the name of `method`: each by its body and
    /// by the method that it replaces.
    fn rows_naming(&self, class: RowAt, method: RowAt) -> impl Iterator<Item = (Token, Token)> {
        let assembly = &self.assemblies[class.0];
        let wanted = self.assemblies[method.0].method(method.1).and_then(|method| method.name());
        let name_of = |token: Token| match token.table() {
            table::METHOD_DEF => assembly.method(token.row())?.name(),
            _ => assembly.member_ref(token.row())?.name(),
        };
        let rows: Vec<(Token, Token)> = self.type_at(class).map(|class| class.method_impls().collect()).unwrap_or_default();
        rows.into_iter().filter(move |&(_, replaced)| wanted.is_some() && name_of(replaced) == wanted)
    }

    /// The arguments with which the type of `class` names `interface` among the interfaces it implements, or among
    /// those that these extend, in terms of its own parameters. `None` when it does not name it. With `of`, the
    /// arguments that are `of` where the type's parameters stand for those of `class`.
    fn listed(&self, class: &TypeAt, interface: RowAt, of: Option<&[TypeArg]>) -> Option<Vec<TypeArg>> {
        self.find_listing(class, interface, &mut |found| of.is_none_or(|of| found == of))
    }

    /// The arguments of `interface` among the interfaces that the type of `class` names, and among those that these extend, in terms of the
    /// type's own parameters: the first that `is_meant` takes. It is asked with the arguments of `class` in their place.
    fn find_listing(
        &self,
        class: &TypeAt,
        interface: RowAt,
        is_meant: &mut dyn FnMut(&[TypeArg]) -> bool,
    ) -> Option<Vec<TypeArg>> {
        if !self.names_interface(class.at, interface) {
            return None;
        }
        let stands_for = |open: &[TypeArg]| -> Option<Vec<TypeArg>> {
            open.iter().map(|argument| argument.substitute(&class.arguments, &[])).collect()
        };
        let mut seen: Vec<TypeAt> = Vec::new();
        let mut waiting = self.interfaces_of(&self.open(class.at));
        while let Some(found) = waiting.pop() {
            if seen.contains(&found) {
                continue;
            }
            if found.at == interface && stands_for(&found.arguments).is_some_and(|arguments| is_meant(&arguments)) {
                return Some(found.arguments);
            }
            waiting.extend(self.interfaces_of(&found));
            seen.push(found);
        }
        None
    }

    /// Whether the type `at` names `interface`, with any arguments, or an interface that extends it.
    fn names_interface(&self, at: RowAt, interface: RowAt) -> bool {
        let mut seen: Vec<RowAt> = Vec::new();
        let mut waiting = alloc::vec![at];
        while let Some(from) = waiting.pop() {
            let Some(type_def) = self.type_at(from) else {
                continue;
            };
            for token in type_def.interfaces() {
                let definition = match token.table() {
                    table::TYPE_SPEC => constructed(&self.assemblies[from.0], token).map(|(definition, _)| definition),
                    _ => Some(token),
                };
                let Some(named) = definition.and_then(|definition| self.type_declared(from.0, definition)) else {
                    continue;
                };
                if named == interface {
                    return true;
                }
                if !seen.contains(&named) {
                    seen.push(named);
                    waiting.push(named);
                }
            }
        }
        false
    }

    fn interfaces_of(&self, ty: &TypeAt) -> Vec<TypeAt> {
        self.type_at(ty.at)
            .into_iter()
            .flat_map(|type_def| type_def.interfaces().collect::<Vec<_>>())
            .filter_map(|token| self.named_by(ty, token))
            .collect()
    }

    /// The type that the row `at` declares, with its own parameters for arguments.
    fn open(&self, at: RowAt) -> TypeAt {
        let parameters = type_parameter_count(&self.assemblies[at.0], at.1);
        TypeAt { at, arguments: (0..parameters).map(TypeArg::Var).collect() }
    }

    /// `arguments`, as a row of the assembly that declares `class` has them, where that type's parameters stand for
    /// the arguments of `class`.
    fn standing_for(&self, class: &TypeAt, arguments: &[SigType]) -> Option<Vec<TypeArg>> {
        let assembly = &self.assemblies[class.at.0];
        arguments
            .iter()
            .map(|argument| self.from_sig(assembly, argument).ok()?.substitute(&class.arguments, &[]))
            .collect()
    }

    /// The classes above the constructed type `ty`, the nearest first, up to the last one that the given assemblies declare: each by its
    /// `TypeDef` row, and with its canonical spelling where it is a constructed type itself.
    #[must_use]
    pub fn classes_above(&self, ty: &Instantiation) -> Vec<(RowAt, Option<String>)> {
        let Some(&at) = self.declarations(&ty.definition).first() else {
            return Vec::new();
        };
        let mut last = TypeAt {
            at,
            arguments: ty.arguments.clone(),
        };
        let mut found = Vec::new();
        while found.len() < PATH_BACKSTOP {
            let base = self.type_at(last.at).map(|class| class.extends()).filter(|base| base.0 != 0);
            let Some(base) = base.and_then(|base| self.named_by(&last, base)) else {
                break;
            };
            let definition = type_def_full_name(&self.assemblies[base.at.0], Token::new(table::TYPE_DEF, base.at.1));
            let constructed = definition.filter(|_| !base.arguments.is_empty()).map(|definition| {
                self.canonical(&TypeArg::Instance {
                    definition: definition.into_boxed_str(),
                    value_type: false,
                    arguments: base.arguments.clone(),
                })
            });
            found.push((base.at, constructed));
            last = base;
        }
        found
    }

    /// Refuses the first assembly where a dispatch table would have one entry for two of its methods ([`Refusal::OneTableEntry`]). It is asked of a
    /// program that tells names apart ([`telling_names_apart`](Self::telling_names_apart)).
    pub(crate) fn refuse_one_table_entry(&self) -> Result<(), Refusal> {
        let Some(own) = self.assemblies.first().filter(|_| !self.later_declarations.is_empty()) else {
            return Ok(());
        };
        for type_def in own.type_defs() {
            let mut methods: Vec<(RowAt, (String, SpelledSignature))> = Vec::new();
            for class in self.line_of((0, type_def.token().row())) {
                let Some(declaring) = self.type_at(class.at) else { continue };
                for method in declaring.methods().filter(Method::is_virtual) {
                    let at = (class.at.0, method.rid());
                    let Some(entry) = self.table_entry(at, &class.arguments) else { continue };
                    let alike = methods.iter().filter(|(_, other)| *other == entry);
                    if let Some((first, second)) = alike.into_iter().find_map(|&(other, _)| self.differing_types(at, other)) {
                        let name = type_def_full_name(own, type_def.token()).unwrap_or_default();
                        let method = format!("{}.{}", csharp_spelling(&without_assemblies(&name)), entry.0);
                        return Err(Refusal::OneTableEntry { method: method.into_boxed_str(), first, second });
                    }
                    methods.push((at, entry));
                }
            }
        }
        Ok(())
    }

    /// The first two types that stand in one place of the signatures of the `MethodDef` rows `one` and `other`, which are spelled alike, and that two
    /// assemblies declare: each by its assembly and its full name.
    fn differing_types(&self, one: RowAt, other: RowAt) -> Option<(Box<str>, Box<str>)> {
        let signature = |(owner, rid): RowAt| self.assemblies[owner].method(rid)?.signature();
        let differing = Cell::new(None);
        let same = |first, second| {
            let (first, second) = (self.type_declared(one.0, first), self.type_declared(other.0, second));
            if first != second {
                differing.set(first.zip(second));
            }
            first == second
        };
        if same_types(&signature(one)?, &signature(other)?, &same) {
            return None;
        }
        let (first, second) = differing.get()?;
        let named = |(owner, row): RowAt| {
            let assembly = &self.assemblies[owner];
            let name = type_def_full_name(assembly, Token::new(table::TYPE_DEF, row))?;
            Some(format!("{}::{}", assembly.assembly_name()?, without_assemblies(&name)).into_boxed_str())
        };
        Some((named(first)?, named(second)?))
    }

    /// The type `first` and its base types, up to the last one that the given assemblies declare.
    fn line_of(&self, first: RowAt) -> Vec<TypeAt> {
        self.line_from(self.open(first))
    }

    /// [`Self::line_of`] for a type with the arguments that it has.
    fn line_from(&self, first: TypeAt) -> Vec<TypeAt> {
        let mut line = alloc::vec![first];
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
    fn named_by(&self, ty: &TypeAt, token: Token) -> Option<TypeAt> {
        let assembly = &self.assemblies[ty.at.0];
        let (definition, arguments) = if token.table() == table::TYPE_SPEC {
            constructed(assembly, token)?
        } else {
            (token, Vec::new())
        };
        Some(TypeAt {
            at: self.type_declared(ty.at.0, definition)?,
            arguments: self.standing_for(ty, &arguments)?,
        })
    }

    /// The name and the signature of the `MethodDef` row `method`, with `arguments` in the place of the
    /// declaring type's parameters. `None` when a type in it does not decode.
    fn shape(&self, method: RowAt, arguments: &[TypeArg]) -> Option<Shape> {
        let assembly = &self.assemblies[method.0];
        let method = assembly.method(method.1)?;
        let signature = method.signature()?;
        let modifiers = signature.required_modifiers.iter().map(|&token| self.name_of(assembly, token));
        Some(Shape {
            name: String::from(method.name()?),
            signature: self.spelled(assembly, &signature, arguments, TypeArg::name)?,
            modifiers: modifiers.collect::<Option<Vec<String>>>()?,
        })
    }

    /// The name and the signature of the `MethodDef` row `method` as a compiled program's tables have them: as
    /// [`Self::shape`] says, but no type with its assembly, and no modifier.
    fn table_entry(&self, method: RowAt, arguments: &[TypeArg]) -> Option<(String, SpelledSignature)> {
        let assembly = &self.assemblies[method.0];
        let method = assembly.method(method.1)?;
        let signature = self.spelled(assembly, &method.signature()?, arguments, |ty| self.canonical(ty))?;
        Some((String::from(method.name()?), signature))
    }

    /// `signature`, of a method that `assembly` declares, with `arguments` in the place of the declaring type's
    /// parameters, a type parameter of the method by its number, and each type as `name` spells it.
    fn spelled(
        &self,
        assembly: &Assembly<'a>,
        signature: &MethodSig,
        arguments: &[TypeArg],
        name: impl Fn(&TypeArg) -> String,
    ) -> Option<SpelledSignature> {
        let own: Vec<TypeArg> = (0..signature.generic_param_count).map(TypeArg::MVar).collect();
        SpelledSignature::spelled_by(signature, |ty| {
            let ty = self.from_sig(assembly, ty).ok()?;
            Some(name(&ty.substitute(arguments, &own)?))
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
