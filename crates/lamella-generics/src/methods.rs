//! The generic METHODS that a program calls, each at closed type arguments: the set of them, with the
//! constructed types ([`Program::closed`]), and the one function that says which of them a call names
//! ([`Program::callee`]).

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use lamella_cil::{MethodBodyImage, Operand};
use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, Method, SigType};
use lamella_token::Token;

use crate::answers::{TypeAt, constructed};
use crate::{
    Call, Definition, Edges, Instantiation, Program, Refusal, RowAt, Rule, TypeArg, Walk, member_named,
    type_def_full_name, undecodable,
};

/// One generic method at closed type arguments: the unit that a tier makes a body for.
///
/// Two of these are one method when all their parts are equal. The arguments are NAMES ([`TypeArg`]),
/// because a token means something in one assembly only, and the arguments of a method that a library
/// calls in its own code can come from the library and from the program at once.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MethodInstantiation {
    /// The assembly that declares the method, by its position among those the [`Program`] was built with.
    /// 0 is the program.
    pub owner: usize,
    /// The method's `MethodDef` row in that assembly.
    pub rid: u32,
    /// The full name of the type that declares it.
    pub declaring: Box<str>,
    /// The type arguments of the declaring type when it is a constructed one, `Box<int>`. Empty for any
    /// other type.
    pub type_arguments: Vec<TypeArg>,
    /// The method's own type arguments.
    pub arguments: Vec<TypeArg>,
    /// The canonical spelling, `` Program+Pick``1[System.Int32] ``. A method of a constructed type has the
    /// type's arguments before its own, `` Box`1+With``1[System.Int32,System.String] ``.
    /// [`csharp_spelling`](crate::csharp_spelling) reads the two as `Program.Pick<int>` and
    /// `Box<int>.With<string>`.
    ///
    /// **TWO OVERLOADS CAN BE SPELLED ALIKE.** The name is for a message. A symbol needs the method's row
    /// beside it.
    pub name: Box<str>,
}

impl MethodInstantiation {
    /// The method `method` that `declaring` declares at `MethodDef` row `rid` of assembly `owner`, at these
    /// arguments.
    pub(super) fn new(
        owner: usize,
        rid: u32,
        declaring: &str,
        method: &str,
        type_arguments: Vec<TypeArg>,
        arguments: Vec<TypeArg>,
    ) -> MethodInstantiation {
        let mut name = method_name(declaring, method, arguments.len());
        name.push('[');
        for (index, argument) in type_arguments.iter().chain(&arguments).enumerate() {
            if index > 0 {
                name.push(',');
            }
            argument.spell(&mut name);
        }
        name.push(']');
        MethodInstantiation {
            owner,
            rid,
            declaring: Box::from(declaring),
            type_arguments,
            arguments,
            name: name.into_boxed_str(),
        }
    }
}

/// A generic method's name with its number of type parameters and without arguments: `` Program+Pick``1 ``.
pub(crate) fn method_name(declaring: &str, method: &str, arity: usize) -> String {
    format!("{declaring}+{method}``{arity}")
}

/// What a call of a generic method means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callee {
    /// This body, which the call runs whatever its receiver is.
    Method(MethodInstantiation),
    /// A virtual method, or an interface's. The receiver's type chooses the body, among the one that this
    /// method has, when it is not abstract, and those of the methods that override or implement it at the
    /// same arguments. A call that is not virtual (`base.Tag<int>(x)`) runs this method's own.
    ///
    /// **THE OVERRIDES ARE NOT NAMED HERE, BECAUSE A CALL SITE CANNOT KNOW THEM.** A generic class that
    /// overrides the method has a body for each of its instantiations, and which instantiations a program
    /// has is a question for the whole set.
    Dispatched(MethodInstantiation),
    /// A runtime seam, at these arguments of the method. It has no body to copy.
    Seam(Seam, Vec<TypeArg>),
}

/// A generic method of the class library that each tier serves itself, because the class library has only a
/// placeholder for its body, or does not declare it. No walk hands out a placeholder.
///
/// **THIS LIST IS THE ONLY ONE.** A generic method that is marked `[RuntimeProvided]` and is not on it is
/// refused by name ([`Refusal::UnservedSeam`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Seam {
    /// `System.Threading.Interlocked.CompareExchange<T>`. It exchanges a reference and never reads `T`.
    CompareExchange,
    /// `System.Activator.CreateInstance<T>`. Its body is made for each `T`: a call of `T`'s constructor
    /// without parameters, or the zero of a value type that declares none.
    CreateInstance,
    /// `System.Array.Empty<T>`. Every call at one `T` gives the same array.
    Empty,
    /// `System.Array.Reverse<T>(T[])`. It moves elements and never reads one.
    Reverse,
    /// `System.Array.Reverse<T>(T[], int, int)`, which does so for a part of the array.
    ReverseRange,
}

impl Seam {
    /// Every seam.
    pub const ALL: [Seam; 5] = [
        Seam::CompareExchange,
        Seam::CreateInstance,
        Seam::Empty,
        Seam::Reverse,
        Seam::ReverseRange,
    ];

    /// The full name of the type that declares the method, the method's name, and how many parameters it
    /// has, which tells the two overloads of `Array.Reverse<T>` apart.
    #[must_use]
    pub fn method(self) -> (&'static str, &'static str, usize) {
        match self {
            Seam::CompareExchange => ("System.Threading.Interlocked", "CompareExchange", 3),
            Seam::CreateInstance => ("System.Activator", "CreateInstance", 0),
            Seam::Empty => ("System.Array", "Empty", 0),
            Seam::Reverse => ("System.Array", "Reverse", 1),
            Seam::ReverseRange => ("System.Array", "Reverse", 3),
        }
    }

    /// The seam that the generic method `method` of the type `declaring` is, with that many parameters, if it
    /// is one.
    #[must_use]
    pub fn named(declaring: &str, method: &str, parameters: usize) -> Option<Seam> {
        Seam::ALL
            .into_iter()
            .find(|seam| seam.method() == (declaring, method, parameters))
    }
}

/// How deep one generic type may nest inside itself, and arrays inside arrays, in the arguments of a generic
/// that instantiates itself without end.
///
/// `Depth<T>` that calls `Depth<Gate<T>>` needs one more body for every body it has. A tier that makes its
/// bodies before the program runs has to stop somewhere: [`Program::closed`] makes the ones that nest `Gate`
/// up to four deep, and leaves out the one that nests it five deep.
///
/// It binds on such a cycle only ([`Program::endless`]). A type that a program writes itself can nest deeper than this, and so can
/// one that a finite chain of generic code makes.
pub const CYCLE_DEPTH: usize = 4;

/// How many levels deeper than the code that is not generic writes its types [`Program::closed`] follows generic
/// code, whether or not it saw a generic come back. No program that has an end comes near it.
pub(crate) const MOST_LEVELS: u32 = 64;

/// The largest set that [`Program::closed`] makes. Only a generic that instantiates itself in several ways
/// at once comes near it, because each way multiplies the others.
const MOST_INSTANTIATIONS: usize = 1 << 14;

/// Whether one generic type stands more than [`CYCLE_DEPTH`] times inside itself in `ty`, or arrays nest
/// deeper than that. `within` holds the generic types that `ty` stands inside.
pub(crate) fn nests_too_deep<'t>(ty: &'t TypeArg, within: &mut Vec<&'t str>) -> bool {
    match ty {
        TypeArg::Instance {
            definition,
            arguments,
            ..
        } => {
            let outside = within.iter().filter(|&&outer| *outer == **definition);
            if outside.count() >= CYCLE_DEPTH {
                return true;
            }
            within.push(definition);
            let deep = arguments
                .iter()
                .any(|argument| nests_too_deep(argument, within));
            within.pop();
            deep
        }
        TypeArg::SzArray(_) | TypeArg::Array { .. } => {
            let (mut element, mut nested) = (ty, 0);
            while let TypeArg::SzArray(inner) | TypeArg::Array { element: inner, .. } = element {
                element = inner;
                nested += 1;
            }
            nested > CYCLE_DEPTH || nests_too_deep(element, within)
        }
        TypeArg::Pointer(inner) | TypeArg::ByRef(inner) => nests_too_deep(inner, within),
        TypeArg::Primitive(_) | TypeArg::Named { .. } | TypeArg::Var(_) | TypeArg::MVar(_) => false,
    }
}

/// Every constructed type and every generic method that some code reaches, each once
/// ([`Program::closed`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closed {
    /// The constructed types, in the order they were found.
    pub types: Vec<Instantiation>,
    /// The generic methods, in the order they were found: each that a call names, and each that overrides
    /// or implements one whose body the receiver's type chooses, at the same arguments. All of them have a
    /// body. A method of a type in [`types`](Self::types) that is not generic itself is not here, because
    /// the type's definition lists it.
    pub methods: Vec<MethodInstantiation>,
    /// The types left out because a generic that instantiates itself without end would have gone past
    /// [`CYCLE_DEPTH`] at them, by their canonical spelling.
    pub cut_types: Vec<Box<str>>,
    /// The runtime seams that some code reaches, each at its arguments, once, in the order they were found.
    /// None has a body here. A tier that makes one for each `T`, as `CreateInstance<T>` needs, makes these.
    pub seams: Vec<(Seam, Vec<TypeArg>)>,
    /// Each method that a call in the set names and that has no body in [`methods`](Self::methods), or, when
    /// it is virtual or an interface's, has none for some receiver, or one that its name does not lead to;
    /// with the reason. The method itself can be in [`methods`](Self::methods) too.
    ///
    /// **A TIER REFUSES A CALL OF ONE OF THESE, OR MAKES IT THROW,** unless it knows better for that reason. A
    /// dispatch with one body missing is a wrong answer and not a missing one: a compiled program's table
    /// would hold another function for that receiver.
    pub unanswered: Vec<(MethodInstantiation, Unanswered)>,
    /// What answers the calls that [`Program::closed_beside`] was given, once for each method: the place of the called method in that list, and
    /// the method that some object runs for it. It is in [`methods`](Self::methods) too, unless it instantiates itself without end.
    pub answers_beside: Vec<(usize, MethodInstantiation)>,
}

impl Closed {
    /// Why a call of `method` has no answer in the set, or none for every receiver, if that is so.
    #[must_use]
    pub fn why_unanswered(&self, method: &MethodInstantiation) -> Option<Unanswered> {
        self.unanswered
            .iter()
            .find(|(unanswered, _)| unanswered == method)
            .map(|&(_, why)| why)
    }
}

/// Why a method stands in [`Closed::unanswered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswered {
    /// It instantiates itself without end, and the walk stopped at it ([`CYCLE_DEPTH`]). Or it is virtual,
    /// and the walk stopped at a method that overrides or implements it.
    Endless,
    /// It is a constructed interface's, and some type implements the interface at other arguments that .NET can take for these by variance
    /// (ECMA-335 6th ed II.9.5, Generics variance): an object that is an `IOut<string>` can be called as an `IOut<object>`. The set has
    /// no body for it at the arguments of this call.
    ByVariance,
    /// It is an interface's, and a type implements it explicitly. The set has that body, but the method's name
    /// does not lead to it: `ITag.Tag`, and not `Tag`. [`Program::answers`] says which types have it.
    Explicit,
}

/// The code that a closed set starts from. Each tier starts from the code that it holds, and the walk is the
/// same for all of them.
#[derive(Debug, Clone, Copy)]
pub enum Roots<'r> {
    /// Every row of the program, which is assembly 0. A tier that builds each assembly by itself asks this
    /// for each of them: what a library's own code reaches is built with the library.
    Program,
    /// Every row of each assembly from this position on: the code of the references that a tier holds
    /// whole beside the program's.
    From(usize),
    /// Some rows of one assembly, by its position: the code of a reference that a tier brings in member by
    /// member. The caller lists every method and type that the listed ones reach.
    Rows {
        /// The assembly's position.
        assembly: usize,
        /// `MethodDef` rows.
        methods: &'r [u32],
        /// `TypeDef` rows.
        types: &'r [u32],
    },
}

impl<'a> Program<'a> {
    /// Every constructed type and every generic method that the code `roots` names reaches, each found once.
    ///
    /// **THE TWO SETS ARE FOUND TOGETHER, BECAUSE NEITHER ENDS BEFORE THE OTHER.** `Relay<int>` builds a
    /// `Gate<int>`, and a method of `Gate<int>` calls `Same<int>`. Each type is walked at its arguments and
    /// each method's body at its own, in whichever assembly it stands, and [`callee`](Self::callee) says
    /// what a call in it means.
    ///
    /// **WHAT CANNOT BE MADE IS LEFT OUT, AND THE REST IS NOT.** A call that [`callee`](Self::callee)
    /// refuses adds nothing, and the same refusal meets whoever binds that call. A signature that does not
    /// decode leaves out what it names. A generic that instantiates itself without end is followed to
    /// [`CYCLE_DEPTH`].
    ///
    /// **A VIRTUAL METHOD BRINGS ITS OVERRIDES**, which no call names: every method that
    /// [`answers`](Self::answers) says a receiver runs, in any of the given assemblies, once for each
    /// instantiation of a generic class. For a virtual method of a constructed type, `Box<int>.Tag<string>`, that is asked of
    /// each class and of each instantiation found, with the type's arguments in the place of its parameters: a class below
    /// `Box<string>` brings nothing. [`Closed::unanswered`] lists the methods whose calls these bodies do not answer.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooMany`]. Two types whose names give one handle are both in the set. A tier that has
    /// handles asks about that itself.
    pub fn closed(&self, roots: Roots<'_>) -> Result<Closed, Refusal> {
        self.closed_deriving(roots, &|_| Vec::new())
    }

    /// [`closed`](Self::closed) for the first assembly, whose types answer calls that other assemblies make. `called` has those: virtual generic
    /// methods, each at closed arguments, that the assembly which declares the method calls in its own code.
    ///
    /// Each assembly is compiled by itself, so a library has the bodies of its own ordinary types, and for every call that it makes. What is left
    /// to the first assembly is the answer of each class of its own, and that of each constructed type in the set, whoever declares it.
    ///
    /// # Errors
    ///
    /// As [`closed`](Self::closed)'s.
    pub fn closed_beside(&self, called: &[MethodInstantiation]) -> Result<Closed, Refusal> {
        self.closed_with(Roots::Program, called, &|_| Vec::new())
    }

    /// [`closed`](Self::closed), widened by what a consumer DERIVES from it, as
    /// [`instantiations_deriving`](Self::instantiations_deriving) widens the set of the types: each type found
    /// is offered to `derive`, and each closed type that `derive` answers is walked as a root of its own.
    ///
    /// # Errors
    ///
    /// As [`closed`](Self::closed)'s.
    pub fn closed_deriving(
        &self,
        roots: Roots<'_>,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Closed, Refusal> {
        self.closed_with(roots, &[], derive)
    }

    pub(super) fn closed_with(
        &self,
        roots: Roots<'_>,
        called: &[MethodInstantiation],
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Closed, Refusal> {
        self.close_edges(self.rooted(roots), called, derive)
    }

    /// The program's closed set, including types named outside its signatures and instructions.
    /// A custom attribute, for example, can name a constructed type in a string.
    ///
    /// # Errors
    ///
    /// As for [`closed`](Self::closed).
    pub fn closed_including(
        &self,
        types: Vec<TypeArg>,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Closed, Refusal> {
        let (mut edges, calls) = self.rooted(Roots::Program);
        edges.types.extend(types);
        self.close_edges((edges, calls), &[], derive)
    }

    fn close_edges(
        &self,
        (edges, calls): (Edges, Vec<Call>),
        called: &[MethodInstantiation],
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Closed, Refusal> {
        let mut set = Closing {
            types: Walk::new(self, Rule::LeaveOut),
            methods: Vec::new(),
            held: BTreeSet::new(),
            dispatched: Vec::new(),
            declared: BTreeSet::new(),
            overriders: BTreeMap::new(),
            ordinary: BTreeMap::new(),
            below: RefCell::default(),
            seams: Vec::new(),
            served: BTreeSet::new(),
            cut: Vec::new(),
            answers_beside: Vec::new(),
        };
        for root in edges.closed() {
            set.types.visit(&root, None)?;
        }
        set.types.calls.extend(calls);
        let (mut next_type, mut next_dispatched, mut next_method) = (0, 0, 0);
        let mut beside = called.iter().enumerate();
        loop {
            if next_type < set.types.found.len() {
                for root in derive(&set.types.found[next_type]) {
                    debug_assert!(
                        root.is_closed(),
                        "a derived root must be closed: {}",
                        root.name()
                    );
                    set.types.visit_derived(&root, next_type)?;
                }
                set.types.expand_found(next_type)?;
                set.hold_overrides_in(next_type, next_dispatched);
                next_type += 1;
            } else if let Some(call) = set.types.calls.pop_front() {
                set.follow(&call);
            } else if let Some((place, declaration)) = beside.next() {
                set.dispatch(declaration, None, Some(place));
            } else if next_dispatched < set.dispatched.len() {
                set.hold_overrides_of(next_dispatched);
                next_dispatched += 1;
            } else if next_method < set.methods.len() {
                set.expand(next_method)?;
                next_method += 1;
            } else {
                break;
            }
            let count = set.types.found.len() + set.methods.len();
            if count > MOST_INSTANTIATIONS {
                return Err(Refusal::TooMany { count, most: set.most_of() });
            }
        }

        let unanswered = set.unanswered();
        let Closing {
            types,
            methods,
            seams,
            answers_beside,
            ..
        } = set;
        let Walk {
            seen, found, cut, ..
        } = types;
        Ok(Closed {
            types: found,
            methods: methods.into_iter().map(|(method, _)| method).collect(),
            cut_types: cut
                .into_iter()
                .filter(|name| !seen.contains(name))
                .collect(),
            seams,
            unanswered,
            answers_beside,
        })
    }

    /// Whether [`closed`](Self::closed) leaves out the generic method `method`, a `MethodDef` row, at `arguments`, because it
    /// instantiates itself without end and they nest past [`CYCLE_DEPTH`].
    ///
    /// It is for a tier that finds its bodies from call to call and does not ask for the set. Both then end at one body.
    #[must_use]
    pub fn is_cut(&self, method: RowAt, arguments: &[TypeArg]) -> bool {
        let far = |argument: &TypeArg| argument.levels() > MOST_LEVELS;
        arguments.iter().any(|argument| nests_too_deep(argument, &mut Vec::new()))
            && (arguments.iter().any(far) || self.endless(&Definition::Method(method.0, method.1)))
    }

    /// The definition that a method of the set is an instantiation of, in the assembly that declares it.
    #[must_use]
    pub fn definition(&self, method: &MethodInstantiation) -> Option<Method<'a>> {
        self.assemblies.get(method.owner)?.method(method.rid)
    }

    /// The types and the calls of generic methods that `roots` name.
    fn rooted(&self, roots: Roots<'_>) -> (Edges, Vec<Call>) {
        let named_by = |assembly: usize, site: Token| Call {
            assembly,
            site,
            type_arguments: Vec::new(),
            arguments: Vec::new(),
            above: None,
        };
        let whole = |first: usize, assemblies: &[Assembly<'a>]| {
            let mut calls = Vec::new();
            for (offset, assembly) in assemblies.iter().enumerate() {
                for row in 1..=assembly.tables().row_count(table::METHOD_SPEC) {
                    calls.push(named_by(
                        first + offset,
                        Token::new(table::METHOD_SPEC, row),
                    ));
                }
            }
            (self.roots_in(assemblies), calls)
        };
        match roots {
            Roots::Program => whole(0, self.assemblies.get(..1).unwrap_or_default()),
            Roots::From(first) => whole(first, self.assemblies.get(first..).unwrap_or_default()),
            Roots::Rows {
                assembly,
                methods,
                types,
            } => {
                let Some(owner) = self.assemblies.get(assembly) else {
                    return (Edges::default(), Vec::new());
                };
                let calls = methods
                    .iter()
                    .filter_map(|&row| owner.method(row)?.body())
                    .flat_map(|body| called_in(&body))
                    .map(|site| named_by(assembly, site))
                    .collect();
                (self.roots_in_rows(owner, methods, types), calls)
            }
        }
    }

    /// The methods that a receiver of some type runs in the place of the virtual method `declaration`, a
    /// `MethodDef` row, each once ([`answers`](Self::answers)).
    fn overriders(&self, declaration: RowAt) -> Overriders {
        let mut found = Overriders::default();
        let mut taken = BTreeSet::from([declaration]);
        for answer in self.answers(declaration) {
            found.explicit |= answer.explicit;
            if taken.insert(answer.method) {
                found.methods.extend(self.overrider(answer.method));
            }
        }
        found
    }

    /// The classes and structures without type parameters that are below the type at `of` or implement it, at any arguments.
    fn ordinary_classes_of(&self, of: RowAt) -> Vec<RowAt> {
        let generic: Vec<BTreeSet<u32>> = self.assemblies.iter().map(|assembly| assembly.type_parameter_names().into_keys().collect()).collect();
        self.classes().filter(|&(owner, row)| !generic[owner].contains(&row) && self.is_of((owner, row), of)).collect()
    }

    fn overrider(&self, at: RowAt) -> Option<Overrider> {
        let (owner, rid) = at;
        let assembly = &self.assemblies[owner];
        let (_, row) = self.declaring_type(at)?;
        let declaring = Token::new(table::TYPE_DEF, row);
        Some(Overrider {
            owner,
            rid,
            generic: type_parameter_count(assembly, row) > 0,
            definition: self.name_of(assembly, declaring)?.into_boxed_str(),
            declaring: type_def_full_name(assembly, declaring)?.into_boxed_str(),
            method: Box::from(assembly.method(rid)?.name()?),
        })
    }
}

/// The `MethodSpec` row of each call of a generic method in `body`, in the order they stand.
fn called_in(body: &MethodBodyImage) -> Vec<Token> {
    body.code
        .iter()
        .filter_map(|instruction| match instruction.operand {
            Operand::Token(token) if token.table() == table::METHOD_SPEC => Some(token),
            _ => None,
        })
        .collect()
}

/// A method that overrides or implements a virtual one, before it has arguments.
struct Overrider {
    owner: usize,
    rid: u32,
    /// Whether the type that declares it has type parameters, so that it has a body for each of the type's
    /// instantiations.
    generic: bool,
    /// What the program calls that type ([`Program::name_of`]), which its instantiations are found by.
    definition: Box<str>,
    /// Its full name.
    declaring: Box<str>,
    method: Box<str>,
}

impl Overrider {
    fn at(&self, type_arguments: Vec<TypeArg>, arguments: &[TypeArg]) -> MethodInstantiation {
        MethodInstantiation::new(
            self.owner,
            self.rid,
            &self.declaring,
            &self.method,
            type_arguments,
            arguments.to_vec(),
        )
    }
}

/// A method that answers a call of a virtual one, at the arguments of the call.
struct Override {
    method: MethodInstantiation,
    /// The step to the constructed type that is the receiver, when it is one: the type gives the method the arguments that the call does not.
    receiver: Option<usize>,
    /// Whether it implements an interface's method explicitly, as far as [`Program::answer_for`] was asked.
    explicit: bool,
}

impl Override {
    fn new(method: MethodInstantiation) -> Override {
        Override { method, receiver: None, explicit: false }
    }
}

/// What can answer a call of one virtual method of an ordinary type, whatever its arguments are.
#[derive(Default)]
struct Overriders {
    methods: Vec<Overrider>,
    /// Whether one of them implements the method explicitly.
    explicit: bool,
}

/// A virtual method that a call in the set names, at closed arguments, with what can answer the call.
struct Dispatched {
    declaration: MethodInstantiation,
    /// The step to it.
    way: usize,
    answered_by: AnsweredBy,
    /// Whether a type implements the method explicitly, as far as the types are found.
    explicit: bool,
    /// The place of the method among those that other assemblies call ([`Program::closed_beside`]), when it is one of them.
    beside: Option<usize>,
}

/// What can answer a call of a virtual method.
#[derive(Clone)]
enum AnsweredBy {
    /// These, each at every instantiation of the type that declares it: the method is an ordinary type's.
    Overriders(Rc<Overriders>),
    /// What [`Program::answer_for`] says of each receiver by itself, because the method is that of a constructed type, this one. The rows
    /// are the classes without type parameters that are below the type's definition or implement it, at any arguments.
    Receivers(TypeAt, Rc<Vec<RowAt>>),
}

/// The state of [`Program::closed`].
struct Closing<'p, 'a> {
    /// The types, and the calls that are still to follow.
    types: Walk<'p, 'a>,
    /// The methods in the set, each with the step to it, and the same again to look one up.
    methods: Vec<(MethodInstantiation, usize)>,
    held: BTreeSet<MethodInstantiation>,
    /// The virtual methods that calls name, whether or not they have a body, and the same to look one up.
    dispatched: Vec<Dispatched>,
    declared: BTreeSet<MethodInstantiation>,
    /// What can answer each virtual method of an ordinary type that a call names, by its `MethodDef` row: it is the same at every
    /// argument list, and finding it goes through every type.
    overriders: BTreeMap<RowAt, Rc<Overriders>>,
    /// The classes without type parameters that are below a generic type or implement it, by its `TypeDef` row, for the same reason.
    ordinary: BTreeMap<RowAt, Rc<Vec<RowAt>>>,
    /// Whether the generic class at the first row is below the generic type at the second one, or implements it.
    below: RefCell<BTreeMap<(RowAt, RowAt), bool>>,
    /// The seams that calls name, and the same to look one up.
    seams: Vec<(Seam, Vec<TypeArg>)>,
    served: BTreeSet<(Seam, Vec<TypeArg>)>,
    /// The methods left out for having no end.
    cut: Vec<MethodInstantiation>,
    /// What [`Closed::answers_beside`] says.
    answers_beside: Vec<(usize, MethodInstantiation)>,
}

impl Closing<'_, '_> {
    /// Puts what a call means into the set. A call that names no method that can be made adds nothing.
    fn follow(&mut self, call: &Call) {
        let program = self.types.program;
        let callee = program.callee(
            call.assembly,
            call.site,
            &call.type_arguments,
            &call.arguments,
        );
        match callee {
            Ok(Callee::Method(method)) => self.hold(method, call.above, None),
            Ok(Callee::Dispatched(declaration)) => self.dispatch(&declaration, call.above, None),
            Ok(Callee::Seam(seam, arguments)) => {
                let served = (seam, arguments);
                if self.served.insert(served.clone()) {
                    self.seams.push(served);
                }
            }
            Err(_) => {}
        }
    }

    /// Takes `declaration`, a virtual method that some code calls, once. What answers the call goes into the set as the types are found.
    /// `above` is the way to the body with the call. `beside` is the method's place among those that other assemblies call, whose own objects
    /// have its body.
    fn dispatch(&mut self, declaration: &MethodInstantiation, above: Option<usize>, beside: Option<usize>) {
        let program = self.types.program;
        if self.declared.contains(declaration) {
            return;
        }
        let Some(way) = self.step_to(declaration, above, None) else {
            return;
        };
        self.declared.insert(declaration.clone());
        if beside.is_none() {
            self.hold(declaration.clone(), above, None);
        }
        let row = (declaration.owner, declaration.rid);
        let of = if declaration.type_arguments.is_empty() { None } else { program.declaring_type(row) };
        let (answered_by, explicit) = match of {
            Some(at) => {
                let ordinary = self.ordinary.entry(at).or_insert_with(|| Rc::new(program.ordinary_classes_of(at)));
                let of = TypeAt { at, arguments: declaration.type_arguments.clone() };
                (AnsweredBy::Receivers(of, Rc::clone(ordinary)), false)
            }
            None => {
                let known = self.overriders.entry(row);
                let overriders = Rc::clone(known.or_insert_with(|| Rc::new(program.overriders(row))));
                let explicit = overriders.explicit;
                (AnsweredBy::Overriders(overriders), explicit)
            }
        };
        self.dispatched.push(Dispatched { declaration: declaration.clone(), way, answered_by, explicit, beside });
    }

    /// Puts `method` into the set, when it has a body and is not there yet. `above` is the way to the body
    /// whose call needs it, and `receiver` that to the constructed type whose override it is.
    fn hold(
        &mut self,
        method: MethodInstantiation,
        above: Option<usize>,
        receiver: Option<usize>,
    ) {
        let has_body = |method: Method<'_>| method.body().is_some();
        if self.held.contains(&method)
            || !self.types.program.definition(&method).is_some_and(has_body)
        {
            return;
        }
        if let Some(way) = self.step_to(&method, above, receiver) {
            self.held.insert(method.clone());
            self.methods.push((method, way));
        }
    }

    /// The step to `method` below `above` and `receiver`, or `None` where the walk goes no further, which puts
    /// the method among those left out.
    fn step_to(
        &mut self,
        method: &MethodInstantiation,
        above: Option<usize>,
        receiver: Option<usize>,
    ) -> Option<usize> {
        let nesting = self
            .types
            .nesting(&method.type_arguments)
            .max(self.types.nesting(&method.arguments));
        let definition = Definition::Method(method.owner, method.rid);
        let step = self.types.ways.below(above, receiver, definition, nesting);
        let too_deep = || {
            let deep = |arguments: &[TypeArg], outside: Option<&str>| {
                arguments
                    .iter()
                    .any(|argument| nests_too_deep(argument, &mut outside.into_iter().collect()))
            };
            deep(&method.arguments, None) || deep(&method.type_arguments, Some(&*method.declaring))
        };
        if self.types.ends_at(&step, &method.name, too_deep) == Ok(false) {
            return Some(self.types.ways.hold(step));
        }
        if !self.cut.contains(method) {
            self.cut.push(method.clone());
        }
        None
    }

    /// What answers the virtual method dispatched at `index`: each method that overrides or implements it,
    /// once for each instantiation found so far of a generic type that has one, with the step to that
    /// instantiation.
    fn overrides_of(&self, index: usize) -> Vec<Override> {
        let dispatched = &self.dispatched[index];
        let arguments = &dispatched.declaration.arguments;
        let mut found = Vec::new();
        match &dispatched.answered_by {
            AnsweredBy::Overriders(overriders) => {
                for overrider in &overriders.methods {
                    if !overrider.generic {
                        found.push(Override::new(overrider.at(Vec::new(), arguments)));
                        continue;
                    }
                    for (ty, &receiver) in self.types.found.iter().zip(&self.types.steps_to) {
                        if ty.definition == overrider.definition {
                            let method = overrider.at(ty.arguments.clone(), arguments);
                            found.push(Override { receiver: Some(receiver), ..Override::new(method) });
                        }
                    }
                }
            }
            AnsweredBy::Receivers(of, ordinary) => {
                let ordinary = ordinary.iter().map(|&at| TypeAt { at, arguments: Vec::new() });
                found.extend(ordinary.filter_map(|receiver| self.answer_on(receiver, of, dispatched)));
                for index in 0..self.types.found.len() {
                    found.extend(self.overrides_in(index, dispatched));
                }
            }
        }
        found
    }

    /// What the type found at `index` answers to `dispatched`, with the step to that type, when a generic type declares it.
    fn overrides_in(&self, index: usize, dispatched: &Dispatched) -> Vec<Override> {
        let (ty, receiver) = (&self.types.found[index], self.types.steps_to[index]);
        let found: Vec<Override> = match &dispatched.answered_by {
            AnsweredBy::Overriders(overriders) => {
                let of_the_type = overriders.methods.iter().filter(|overrider| overrider.generic && overrider.definition == ty.definition);
                let at = |overrider: &Overrider| overrider.at(ty.arguments.clone(), &dispatched.declaration.arguments);
                of_the_type.map(|overrider| Override::new(at(overrider))).collect()
            }
            AnsweredBy::Receivers(of, _) => {
                let receivers = self.receivers(ty, of.at).into_iter();
                receivers.filter_map(|receiver| self.answer_on(receiver, of, dispatched)).collect()
            }
        };
        found.into_iter().map(|found| Override { receiver: Some(receiver), ..found }).collect()
    }

    /// The classes that `ty` can be a receiver as, where it is below the generic type at `of` or implements it: one, unless several assemblies
    /// declare its name and the program does not tell them apart.
    fn receivers(&self, ty: &Instantiation, of: RowAt) -> Vec<TypeAt> {
        let program = self.types.program;
        let is_below = |class: RowAt| {
            let known = self.below.borrow().get(&(class, of)).copied();
            known.unwrap_or_else(|| {
                let below = program.is_class(class) && program.is_of(class, of);
                self.below.borrow_mut().insert((class, of), below);
                below
            })
        };
        let declared = program.declarations(&ty.definition).into_iter().filter(|&at| is_below(at));
        declared.map(|at| TypeAt { at, arguments: ty.arguments.clone() }).collect()
    }

    /// What an object of `receiver` runs for `dispatched`, a method of the constructed type `of`, at the arguments of the call.
    fn answer_on(&self, receiver: TypeAt, of: &TypeAt, dispatched: &Dispatched) -> Option<Override> {
        let program = self.types.program;
        let declaration = &dispatched.declaration;
        let (declaring, method, explicit) = program.answer_for(receiver, of, (declaration.owner, declaration.rid))?;
        let method = program.overrider(method)?.at(declaring.arguments, &declaration.arguments);
        Some(Override { explicit, ..Override::new(method) })
    }

    /// Puts `found` into the set, which answers the virtual method dispatched at `index`.
    fn hold_overrides(&mut self, index: usize, found: Vec<Override>) {
        let (way, beside) = (self.dispatched[index].way, self.dispatched[index].beside);
        for Override { method, receiver, explicit } in found {
            self.dispatched[index].explicit |= explicit;
            if let Some(place) = beside {
                if method.owner != 0 && method.type_arguments.is_empty() {
                    continue;
                }
                let has_body = |method: Method<'_>| method.body().is_some();
                let answer = (place, method.clone());
                if self.types.program.definition(&method).is_some_and(has_body) && !self.answers_beside.contains(&answer) {
                    self.answers_beside.push(answer);
                }
            }
            self.hold(method, Some(way), receiver);
        }
    }

    /// Puts into the set what answers the virtual method dispatched at `index`.
    fn hold_overrides_of(&mut self, index: usize) {
        let found = self.overrides_of(index);
        self.hold_overrides(index, found);
    }

    /// Whether an object that implements the interface at other arguments can be the receiver of a call of `dispatched` ([`Unanswered::ByVariance`]).
    fn is_called_by_variance(&self, dispatched: &Dispatched) -> bool {
        let AnsweredBy::Receivers(of, ordinary) = &dispatched.answered_by else {
            return false;
        };
        let program = self.types.program;
        let ordinary = ordinary.iter().map(|&at| TypeAt { at, arguments: Vec::new() });
        let constructed = self.types.found.iter().flat_map(|ty| self.receivers(ty, of.at));
        ordinary.chain(constructed).any(|receiver| !program.variants_of(&receiver, of).is_empty() && self.answer_on(receiver, of, dispatched).is_none())
    }

    /// The name, without arguments, of the generic type or method that the set has the most instantiations of.
    fn most_of(&self) -> Box<str> {
        let types = self.types.found.iter().map(|ty| String::from(&*ty.definition));
        let methods = self.methods.iter().map(|(method, _)| {
            let own = method.name.find("``").map_or(&*method.name, |at| &method.name[..at]);
            format!("{own}``{}", method.arguments.len())
        });
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for name in types.chain(methods) {
            *counts.entry(name).or_default() += 1;
        }
        let most = counts.into_iter().max_by_key(|&(_, count)| count);
        most.map(|(name, _)| name).unwrap_or_default().into_boxed_str()
    }

    /// The methods whose calls the finished set does not answer for every receiver ([`Closed::unanswered`]).
    fn unanswered(&self) -> Vec<(MethodInstantiation, Unanswered)> {
        let endless: BTreeSet<&MethodInstantiation> = self
            .cut
            .iter()
            .filter(|method| !self.held.contains(*method) && !self.declared.contains(*method))
            .collect();
        let named = self.cut.iter().filter(|method| endless.contains(method));
        let mut unanswered: Vec<(MethodInstantiation, Unanswered)> = named
            .map(|method| (method.clone(), Unanswered::Endless))
            .collect();
        for (index, dispatched) in self.dispatched.iter().enumerate() {
            let cut = || {
                let overrides = self.overrides_of(index);
                overrides.iter().any(|found| endless.contains(&found.method))
            };
            let why = if !endless.is_empty() && cut() {
                Unanswered::Endless
            } else if self.is_called_by_variance(dispatched) {
                Unanswered::ByVariance
            } else if dispatched.explicit {
                Unanswered::Explicit
            } else {
                continue;
            };
            unanswered.push((dispatched.declaration.clone(), why));
        }
        unanswered
    }

    /// Puts into the set what the type found at `index` answers to the first `dispatched` virtual methods.
    fn hold_overrides_in(&mut self, index: usize, dispatched: usize) {
        for method in 0..dispatched {
            let found = self.overrides_in(index, &self.dispatched[method]);
            self.hold_overrides(method, found);
        }
    }

    /// Walks the body of the method at `index` at its arguments: the types that it names go into the set, and
    /// its calls are left to follow.
    fn expand(&mut self, index: usize) -> Result<(), Refusal> {
        let (method, way) = self.methods[index].clone();
        let program = self.types.program;
        let Some(definition) = program.definition(&method) else {
            return Ok(());
        };
        let (mut edges, mut calls) = (Edges::default(), Vec::new());
        let assembly = &program.assemblies[method.owner];
        program.body_edges(assembly, &definition, &mut edges, &mut calls);
        self.types.calls.extend(calls.into_iter().map(|site| Call {
            assembly: method.owner,
            site,
            type_arguments: method.type_arguments.clone(),
            arguments: method.arguments.clone(),
            above: Some(way),
        }));
        self.types
            .visit_edges(&edges, &method.type_arguments, &method.arguments, way)
    }
}

/// The method that a `MethodSpec` row instantiates, as the assembly that holds the row names it.
pub(crate) struct Named {
    /// The full name of the type that declares it.
    declaring: String,
    /// The method's name.
    method: String,
    /// How many parameters it has.
    parameters: usize,
    /// The declaring type's arguments when the reference names a constructed type. They can be type
    /// parameters of the body that the call stands in.
    pub(crate) type_arguments: Vec<SigType>,
    /// The assembly that declares it and its `MethodDef` row there, when one of the given assemblies does.
    pub(crate) declared: Option<RowAt>,
}

impl<'a> Program<'a> {
    /// Which generic method the call `site` means. `site` is a `MethodSpec` row (ECMA-335 6th ed II.22.29) of
    /// assembly `assembly`, by its position among those this `Program` was built with. `type_arguments` and
    /// `arguments` are the type's and the method's arguments that the body holding the call is made for, and
    /// both are empty for a body that is not generic.
    ///
    /// **THE METHOD IS FOUND BY ITS NAME, ITS NUMBER OF TYPE PARAMETERS AND ITS UNINSTANTIATED SIGNATURE**
    /// (ECMA-335 6th ed II.9.8), in the type that the call names. Each type in the signature is compared by its full name,
    /// and a type parameter by its number, so two assemblies' signatures compare, and two overloads that
    /// differ in one parameter's type are told apart: `Sort<T>(T[], IComparer<T>)` and
    /// `Sort<T>(T[], Comparison<T>)`.
    ///
    /// # Errors
    ///
    /// [`Refusal::NoSuchMethod`], [`Refusal::OpenCall`] and [`Refusal::UnservedSeam`], each naming the method,
    /// and [`Refusal::Undecodable`] for metadata that cannot be read.
    pub fn callee(
        &self,
        assembly: usize,
        site: Token,
        type_arguments: &[TypeArg],
        arguments: &[TypeArg],
    ) -> Result<Callee, Refusal> {
        let caller = self
            .assemblies
            .get(assembly)
            .ok_or_else(|| undecodable("calling assembly"))?;
        let (Some(method), Some(supplied)) = (
            caller.method_spec_method(site),
            caller.method_spec_instantiation(site),
        ) else {
            return Err(undecodable("MethodSpec"));
        };
        let named = self.named_method(assembly, method)?;
        let name = || method_name(&named.declaring, &named.method, supplied.len()).into_boxed_str();
        let closed = |open: &[SigType]| -> Result<Vec<TypeArg>, Refusal> {
            open.iter()
                .map(|argument| {
                    self.from_sig(caller, argument)?
                        .substitute(type_arguments, arguments)
                        .ok_or_else(|| Refusal::OpenCall { name: name() })
                })
                .collect()
        };
        let own = closed(&supplied)?;
        let of_type = closed(&named.type_arguments)?;

        let seam = Seam::named(&named.declaring, &named.method, named.parameters);
        let definition = named
            .declared
            .and_then(|(owner, rid)| Some((owner, self.assemblies[owner].method(rid)?)));
        let Some((owner, definition)) = definition else {
            return match seam {
                Some(seam) => Ok(Callee::Seam(seam, own)),
                None => Err(Refusal::NoSuchMethod { name: name() }),
            };
        };
        if self.assemblies[owner].is_runtime_provided(definition.token()) {
            return match seam {
                Some(seam) => Ok(Callee::Seam(seam, own)),
                None => Err(Refusal::UnservedSeam { name: name() }),
            };
        }
        let method = MethodInstantiation::new(
            owner,
            definition.rid(),
            &named.declaring,
            &named.method,
            of_type,
            own,
        );
        Ok(if definition.is_virtual() {
            Callee::Dispatched(method)
        } else {
            Callee::Method(method)
        })
    }

    /// What the `MethodDef` or `MemberRef` `method` of assembly `assembly` names.
    pub(crate) fn named_method(&self, assembly: usize, method: Token) -> Result<Named, Refusal> {
        let caller = &self.assemblies[assembly];
        let full_name = |token: Token| {
            type_def_full_name(caller, token).ok_or_else(|| undecodable("type name"))
        };
        if method.table() == table::METHOD_DEF {
            let definition = caller.method(method.row());
            let (Some(owner), Some(name), Some(signature)) = (
                caller.method_def_owner(method),
                definition.as_ref().and_then(|definition| definition.name()),
                definition.as_ref().and_then(|definition| definition.signature()),
            ) else {
                return Err(undecodable("MethodDef"));
            };
            let parameters = type_parameter_count(caller, owner.token().row());
            return Ok(Named {
                declaring: full_name(owner.token())?,
                method: String::from(name),
                parameters: signature.parameters.len(),
                type_arguments: (0..parameters).map(SigType::Var).collect(),
                declared: Some((assembly, method.row())),
            });
        }
        if method.table() != table::MEMBER_REF {
            return Err(undecodable("MethodSpec"));
        }
        let Some(reference) = caller.member_ref(method.row()) else {
            return Err(undecodable("MemberRef"));
        };
        let (Some(name), Some(signature)) = (reference.name(), reference.method_signature()) else {
            return Err(undecodable("MemberRef"));
        };
        let parent = reference.parent();
        let (declaring, type_arguments) = match parent.table() {
            table::TYPE_DEF | table::TYPE_REF => (parent, Vec::new()),
            table::TYPE_SPEC => {
                constructed(caller, parent).ok_or_else(|| undecodable("MemberRef parent"))?
            }
            _ => return Err(undecodable("MemberRef parent")),
        };
        let declared = self
            .type_declared(assembly, declaring)
            .and_then(|(owner, row)| {
                let declaring = &self.assemblies[owner];
                let same = |wanted, declared| self.type_declared(assembly, wanted) == self.type_declared(owner, declared);
                let found = member_named(declaring, &declaring.type_def(row)?, caller, name, &signature, &same)?;
                Some((owner, found.rid()))
            });
        Ok(Named {
            declaring: full_name(declaring)?,
            method: String::from(name),
            parameters: signature.parameters.len(),
            type_arguments,
            declared,
        })
    }

    /// Where the type that `token` names is declared, `token` being a `TypeDef` or `TypeRef` row of assembly
    /// `assembly`: the position of the assembly that declares it, and its `TypeDef` row there.
    ///
    /// **A NAME THAT SEVERAL ASSEMBLIES DECLARE IS SEVERAL TYPES**, and the reference means the one of the
    /// assembly it names, or of the one that this has forwarded the type to
    /// ([`Assembly::assembly_that_declares`]). Where none of them has that name, the reference was written against a reference
    /// assembly (`System.Runtime`), whose types are found in the class library and the libraries: the first
    /// of those that declares the type is meant.
    pub(crate) fn type_declared(&self, assembly: usize, token: Token) -> Option<RowAt> {
        if token.table() == table::TYPE_DEF {
            return Some((assembly, token.row()));
        }
        let caller = &self.assemblies[assembly];
        let name = type_def_full_name(caller, token)?;
        let first = *self.definitions.get(name.as_str())?;
        let Some(later) = self.later_declarations.get(name.as_str()) else {
            return Some(first);
        };
        let given = |name: &str| self.assemblies.iter().find(|assembly| assembly.assembly_name() == Some(name)).copied();
        let meant = caller.assembly_that_declares(token, &given);
        let declared = || core::iter::once(first).chain(later.iter().copied());
        declared()
            .find(|(owner, _)| meant.is_some() && self.assemblies[*owner].assembly_name() == meant)
            .or_else(|| declared().find(|(owner, _)| *owner != assembly && *owner != 0))
            .or(Some(first))
    }
}

/// How many type parameters the type at `TypeDef` row `row` has, those of the types it is nested in
/// included, from the `GenericParam` rows it owns (ECMA-335 6th ed II.22.20).
pub(crate) fn type_parameter_count(assembly: &Assembly<'_>, row: u32) -> u32 {
    let owned = assembly
        .generic_params()
        .filter(|&(_, _, owner, _)| owner & 1 == 0 && owner >> 1 == row);
    u32::try_from(owned.count()).unwrap_or(u32::MAX)
}
