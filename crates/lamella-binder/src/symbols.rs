//! The type and member symbol model (ECMA-334 1st ed, clauses 17-18).

use crate::resolve::TypeTable;
use crate::special::SpecialType;
use crate::types::{TypeParameterOwner, TypeParameterSymbol, TypeSymbol};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use lamella_syntax::ast::Literal;
use lamella_syntax::version::{Feature, LanguageVersion};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

mod visible_types;
mod natural_delegates;
pub(crate) use natural_delegates::DelegateTrials;
pub use natural_delegates::NaturalDelegate;
mod reference_contracts;

/// The flavour of a declared type (17.1, 18, 21, 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKind {
    /// A `class`.
    Class,
    /// A `struct`.
    Struct,
    /// An `interface`.
    Interface,
    /// An `enum`.
    Enum,
    /// A `delegate`.
    Delegate,
}

/// A member's declared accessibility (10.5.1). The default for a class member is
/// [`Accessibility::Private`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accessibility {
    /// `public` -- accessible everywhere.
    Public,
    /// `protected` -- the declaring type and its derived types.
    Protected,
    /// `internal` -- the declaring assembly.
    Internal,
    /// `protected internal` -- protected or internal.
    ProtectedInternal,
    /// `private` -- the declaring type only.
    Private,
    /// Both family and assembly access are required (ECMA-334 7th ed 7.5.3, Accessibility domains).
    PrivateProtected,
}

impl Accessibility {
    /// The C# keyword, spelled as a diagnostic message quotes it.
    #[must_use]
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Accessibility::Public => "public",
            Accessibility::Protected => "protected",
            Accessibility::Internal => "internal",
            Accessibility::ProtectedInternal => "protected internal",
            Accessibility::Private => "private",
            Accessibility::PrivateProtected => "private protected",
        }
    }
}

/// A field of a type (17.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSymbol {
    /// The field's name.
    pub name: Box<str>,
    /// The field's type.
    pub ty: TypeSymbol,
    /// Whether the field is `static`.
    pub is_static: bool,
    /// Whether the field is `readonly` (assignable only in a constructor or initializer).
    pub is_readonly: bool,
    /// Whether the field is `volatile` (17.4.3): its reads and writes carry the `volatile.`
    /// prefix so the runtime does not reorder them.
    pub is_volatile: bool,
    /// The field's accessibility.
    pub accessibility: Accessibility,
    /// The compile-time constant value of a `const` field or enum member (folded at the use
    /// site instead of an `ldsfld`); `None` for an ordinary field.
    pub constant: Option<Literal>,
    /// Whether the field is `required` (C# 11): every object creation must assign it in an
    /// object initializer, or through a constructor carrying `[SetsRequiredMembers]`.
    ///
    /// Carried across an assembly boundary by a `RequiredMemberAttribute` (II.23.2), which the
    /// reference reader decodes: there is no FieldAttributes bit for `required`, so the attribute
    /// IS the encoding. Both halves closed together, as the earlier note here predicted they would
    /// -- this compiler emits the attribute and reads it.
    pub is_required: bool,
}

/// A property of a type (17.6), reduced to its name and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertySymbol {
    /// The property's name.
    pub name: Box<str>,
    /// The property's type.
    pub ty: TypeSymbol,
    /// Whether the property is `static`.
    pub is_static: bool,
    /// The property's accessibility.
    pub accessibility: Accessibility,
    /// The interface an EXPLICIT implementation names (`int I.P { get; }`), as written; `None`
    /// for an ordinary property.
    ///
    pub explicit_interface: Option<TypeSymbol>,
    /// Whether the property is declared `virtual` -- its accessors are overridable slots.
    pub is_virtual: bool,
    /// Whether the property is `abstract` (its accessors have no body and a concrete derived
    /// class must override them).
    pub is_abstract: bool,
    /// Whether the property is declared `override` -- it replaces a base slot rather than
    /// introducing a new one.
    pub is_override: bool,
    /// Whether the property is declared `sealed` -- an `override` that CLOSES its slot, so no
    /// further derived class may override it.
    pub is_sealed: bool,
    /// Whether this declaration provides a `get` accessor. A partially-overridden property may
    /// declare only one accessor and inherit the other, so each accessor is named on the type
    /// that declares it (14.5.4).
    pub has_getter: bool,
    /// Whether this declaration provides a `set` accessor.
    pub has_setter: bool,
    /// Whether that setter was spelled `init` rather than `set` (C# 9).
    ///
    ///
    /// For an IMPORTED property this is read from the `modreq(IsExternalInit)` on the `set_`
    /// accessor's return type, which is the only thing in metadata that distinguishes the two.
    pub is_init: bool,
    /// The `get` accessor's EFFECTIVE accessibility -- its own access modifier (C# 2.0's 10.7.2)
    /// when it carries one, else the property's. `None` when there is no `get` accessor.
    ///
    /// **KEPT PER ACCESSOR BECAUSE THE OVERRIDE RULE IS PER ACCESSOR.** An override must match the
    /// base ACCESSOR's accessibility, not the base property's, and the two differ exactly when the
    /// base wrote `private set`. Answering from [`PropertySymbol::accessibility`] there accepts an
    /// override that narrows a setter -- which the CLR then refuses to load, so it is not an error
    /// the runtime forgives.
    pub getter_accessibility: Option<Accessibility>,
    /// The `set` accessor's effective accessibility; see [`PropertySymbol::getter_accessibility`].
    pub setter_accessibility: Option<Accessibility>,
    /// Whether the property is `required` (C# 11); see [`FieldSymbol::is_required`].
    ///
    /// **An imported property's answer comes from the Property TABLE, not from its accessors.**
    /// The reference reader synthesizes a property from its `get_`/`set_` methods, and
    /// `RequiredMemberAttribute` sits on the property row -- so a walk over accessors can never
    /// find it, and would answer `false` for every imported required property without looking like
    /// it had missed anything.
    pub is_required: bool,
}

/// A field-like event of a type (17.7): its `add`/`remove` accessors combine/remove a
/// handler on a backing delegate field. Outside the declaring type, `+=`/`-=` route through
/// the accessors and any other use is `CS0070`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSymbol {
    /// The event's name. **MANGLED `I.E` for an explicit implementation**, unlike a
    /// [`PropertySymbol`], whose explicit form is stored under its PLAIN name -- the two member
    /// kinds really do differ here, and a rule written against one is wrong about the other.
    pub name: Box<str>,
    /// The interface an EXPLICIT implementation names (`event H I.E { ... }`), as written; `None`
    /// for an ordinary event.
    ///
    /// **THE FOURTH MEMBER KIND TO CARRY ONE, AND THE LAST.** [`MethodSymbol`] and
    /// [`PropertySymbol`] have had it for the reason each states: a rule that needs the interface
    /// cannot recover it from the name. Splitting the mangled name at its dots yields `IBox` and
    /// can never yield `IBox<int>`, and the arguments are the whole of what tells the two members
    /// of `class C : IBox<int>, IBox<string>` apart.
    ///
    /// Matching the mangled name by SUFFIX is not a substitute: that is the lenient credit
    /// [`Binder::explicitly_implements`] was written to stop giving, and it credits another
    /// interface's member.
    pub explicit_interface: Option<TypeSymbol>,
    /// The event's (delegate) type.
    pub ty: TypeSymbol,
    /// Whether the event is `static`.
    pub is_static: bool,
    /// The event's accessibility (the visibility of its `add`/`remove` accessors).
    pub accessibility: Accessibility,
    /// Whether the event is `abstract`: its `add`/`remove` accessors are unimplemented slots a
    /// concrete derived class must supply.
    pub is_abstract: bool,
    /// Whether the event is declared `virtual` -- its accessors are overridable slots.
    ///
    /// **THE THREE BELOW ARE WHAT AN OVERRIDE RULE NEEDS, AND A MEMBER MISSING THEM CANNOT BE ASKED.**
    /// [`PropertySymbol`] records all three, which is why `override` properties get
    /// CS0506/CS0239/CS0115. A model that cannot say whether a member is overridable gives the
    /// rule nothing to test: `is_abstract` alone answers CS0534 (does a concrete class still owe
    /// this member) and nothing else.
    pub is_virtual: bool,
    /// Whether the event is declared `override` -- it replaces a base slot rather than
    /// introducing a new one.
    pub is_override: bool,
    /// Whether the event is declared `sealed` -- an `override` that CLOSES its slot, so no
    /// further derived class may override it.
    pub is_sealed: bool,
}

/// The passing mode declared for a parameter. A CLI by-reference type can represent
/// several passing modes, so interface matching also uses the parameter metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParameterMode {
    /// Passed by value.
    #[default]
    Value,
    /// `ref`: passed by reference, assigned by the caller before the call.
    Ref,
    /// An input parameter gives the callee a read-only reference (ECMA-334 7th ed 9.2.8).
    In,
    /// `out`: passed by reference, assigned by the callee before it returns.
    Out,
}

/// What a parameter DECLARES beyond its type: the name a diagnostic quotes, whether it is
/// `ref` or `out`, and the default argument that makes it optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterInfo {
    /// Other declarations in the same type can limit expansion (ECMA-334 2nd ed
    /// 17.5.1.4, Parameter arrays).
    pub(crate) expansion: Option<Box<ParameterArrayExpansion>>,
    /// The first parameter of an extension method supplies its receiver
    /// (C# 3.0 spec, 10.6.9, Extension methods).
    pub is_receiver: bool,
    /// The declared name. Empty when the source of this method could not supply one.
    pub name: Box<str>,
    /// `ref` / `out` / by value.
    pub mode: ParameterMode,
    /// The DEFAULT ARGUMENT (15.6.2.13) that makes this parameter optional, already folded to its
    /// constant value; `None` for a required parameter.
    ///
    /// **A VALUE, NOT AN EXPRESSION, because the call site is where it is consumed and the call
    /// site may be in another assembly.** An imported method's default arrives decoded from its
    /// `Constant` row, and a source method's is folded by [`crate::declaration::resolve_constants`]
    /// -- so both reach a caller the same way and neither carries a syntax tree it could not have.
    ///
    pub default: Option<Literal>,
    /// The type of the constant that a referenced assembly's row holds (ECMA-335 1st ed II.21.9,
    /// Constant). A parameter of type `object` does not tell it. `None` for a parameter that is
    /// declared in source, whose default has been converted to the parameter's type.
    pub default_type: Option<SpecialType>,
    pub(crate) caller: Option<crate::bound::caller_info::CallerKind>,
}

/// The constant that stands for an omitted argument, with the type that [`ParameterInfo::default_type`]
/// gives an imported one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultLiteral {
    pub(crate) value: Literal,
    pub(crate) ty: Option<SpecialType>,
}

impl ParameterInfo {
    /// A required parameter: a name and a passing mode, with no default.
    ///
    /// The shape every synthesized parameter wants -- an accessor's `value`, a delegate's
    /// `object`/`IntPtr` -- and the one the vast majority of declared parameters want too.
    #[must_use]
    pub fn required(name: Box<str>, mode: ParameterMode) -> ParameterInfo {
        ParameterInfo {
            expansion: None,
            is_receiver: false,
            name,
            mode,
            default: None,
            default_type: None,
            caller: None,
        }
    }
}

/// A method of a type (17.5), reduced to what overload resolution needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodSymbol {
    /// Whether this method implements a property, indexer or event accessor. Accessors remain
    /// available to their language constructs but do not introduce names for member lookup.
    pub is_accessor: bool,
    /// Whether this method represents an operator declaration, including a conversion operator.
    pub is_operator: bool,
    /// The method's name.
    pub name: Box<str>,
    /// The return type (`void` is `SpecialType::Void`).
    pub return_type: TypeSymbol,
    /// The REQUIRED custom modifiers on the return type of an IMPORTED method, as the types they
    /// name. Empty for a method declared in this compilation, and for an imported one with none.
    ///
    /// **A `modreq` IS PART OF THE SIGNATURE A `MemberRef` HAS TO MATCH (II.23.2.7), SO DROPPING IT
    /// ON IMPORT EMITS A CALL THAT RESOLVES TO NOTHING.** `ReadOnlySpan<T>.get_Item` returns
    /// `ref readonly T`, which is `!0& modreq(InAttribute)`; a `MemberRef` naming a bare `!0&` is a
    /// different signature and the target method is simply not found. `Span<T>`'s indexer returns a
    /// plain `ref T`, which is the whole reason one worked while the other did not.
    ///
    /// [`Self::is_init`] is the same question asked about ONE modifier, and it is kept beside this
    /// rather than derived from it because it answers a LANGUAGE question -- whether the accessor
    /// is `init` -- where this answers a metadata one.
    pub return_required_modifiers: Vec<TypeSymbol>,
    /// The parameter types, in order. This is what overload resolution and signature identity are
    /// computed from, and it is deliberately unchanged: widening it to a struct would rewrite ~230
    /// call sites for facts almost none of them want.
    pub parameters: Vec<TypeSymbol>,
    /// The declaration facts for those parameters -- names and `ref`/`out` modes.
    ///
    /// INVARIANT: EMPTY, or exactly as long as `parameters`. Empty means "not known", which is the
    /// honest state for a synthesized method or one whose source could not supply names -- and it
    /// is why this is a separate vector rather than fields on the type list. A consumer must treat
    /// empty as absence of information, never as "no parameters": see [`MethodSymbol::parameter_name`].
    pub parameter_info: Vec<ParameterInfo>,
    /// Whether the method is `static`.
    pub is_static: bool,
    /// Whether the last parameter is a `params` array (a variable-length trailing
    /// argument list at the call site).
    pub is_params: bool,
    /// Whether the parameter list ends with csc's `__arglist` marker (the typedref knob):
    /// the member takes CLI varargs beyond `parameters`, and a call must supply a trailing
    /// `__arglist(...)` argument at the sentinel position.
    pub is_vararg: bool,
    /// Whether the method is declared `virtual` -- an overridable vtable slot. An
    /// interface's members are implicitly virtual+abstract.
    pub is_virtual: bool,
    /// Whether the method is `abstract` (has no body and must be overridden by a concrete
    /// derived class). An interface's members are implicitly abstract.
    pub is_abstract: bool,
    /// Whether the method is declared `override` -- it replaces a base `virtual`/`abstract`/
    /// `override` slot rather than introducing a new one.
    pub is_override: bool,
    /// Whether the method is declared `sealed` -- an `override` that CLOSES its slot, so no
    /// further derived class may override it. False for a referenced or synthetic method
    /// (an under-report: a missed sealed slot is a gap, never a false positive).
    pub is_sealed: bool,
    /// The method's accessibility.
    pub accessibility: Accessibility,
    /// The `[Conditional("SYMBOL")]` symbols (24.4.2): a call to this method is omitted unless
    /// one of these is defined at the call site. Empty for an unconditional method.
    pub conditional: Vec<Box<str>>,
    /// Whether this constructor carries `[System.Diagnostics.CodeAnalysis.SetsRequiredMembers]`:
    /// it promises to set every `required` member of its type, so an object creation through it
    /// needs no object initializer and draws no `CS9035`.
    ///
    /// **MEASURED: this is the ONLY thing that grants the exemption.** Assigning the member in
    /// an ordinary constructor body does not -- `class C { public required int P; public C() { P = 1; } }`
    /// still draws CS9035 at `new C()`. The rule is metadata rather than definite assignment,
    /// which is exactly what lets it hold across an assembly boundary where no body is available
    /// to inspect. Meaningless on a non-constructor and always `false` there.
    pub sets_required_members: bool,
    /// The method's own type parameters in declaration order.
    pub type_parameters: Vec<TypeParameterSymbol>,
    /// The original parameters when the declaring type or the method
    /// has supplied type arguments that can hide an overload's identity.
    ///
    /// The original signature preserves generic specificity and distinguishes definitions that
    /// close to identical parameter types. Applicability can therefore be checked before ranking
    /// candidates, without losing the identity needed to emit the selected method.
    pub uninstantiated_parameters: Option<OpenMethodParameters>,
    /// The interface an explicit implementation qualifies itself with --
    /// `IEnumerable<T>` for `IEnumerator<T> IEnumerable<T>.GetEnumerator()`. `None` for every
    /// ordinary member, which is nearly all of them.
    ///
    /// **IT TRAVELS AS A SYMBOL BECAUSE A CONSTRUCTED TYPE CANNOT TRAVEL AS TEXT.** The member is
    /// also registered under a mangled `<interface>.<member>` NAME -- what keeps ordinary
    /// simple-name lookup from finding it, and what metadata records. That name cannot answer
    /// WHICH interface: splitting it at its last `.` recovers `IEnumerable.M` and cannot recover
    /// `IBox<int>.M`, and the arguments are the whole of what tells
    /// `class C : IBox<int>, IBox<string>` apart. Recovering them from the string would mean
    /// re-parsing generated text, nested arguments and all.
    ///
    /// Collection initially stores [`crate::bind_type`]'s syntactic reading.
    /// [`crate::program::qualify_declared_signatures`] qualifies it in its declaring scope
    /// before interface mapping. Constructed members substitute its type arguments without
    /// resolving the resulting qualifier again in a derived type's scope.
    pub explicit_interface: Option<TypeSymbol>,
    /// The constraints on each of this method's OWN type parameters (25.7), in the same order.
    ///
    /// **May be SHORTER than `type_parameters`, unlike the type-level pair**, and
    /// [`MethodSymbol::constraints_on`] is what makes that safe. A method reaches this model from
    /// two directions -- collected from source, where the clauses are known, and rebuilt in a
    /// dozen synthetic sites that have no syntax to read -- so requiring the lengths to match would
    /// make every synthetic site state a fact it does not have. An absent entry means "nothing
    /// known", which is the same under-report `is_sealed` takes, and it errs toward accepting.
    pub type_parameter_constraints: Vec<TypeParameterConstraints>,
}

/// The declaring method's slots and parameter types before method type argument substitution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenMethodParameters {
    /// The method's declared type parameters in order.
    pub type_parameters: Vec<TypeParameterSymbol>,
    /// The parameter types after substituting any arguments of the declaring type.
    pub parameters: Vec<TypeSymbol>,
    /// The types in the declaration, if closing the declaring type changed them.
    pub declaring_parameters: Option<Vec<TypeSymbol>>,
}

/// A declaration identifies where to find overloads. An invocation can record the
/// result on its own copy once it knows the receiver and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParameterArrayExpansion {
    DeclaredIn(TypeSymbol),
    Unavailable,
}

pub(crate) fn same_parameter_list(
    left: &[TypeSymbol],
    left_slots: &[TypeParameterSymbol],
    right: &[TypeSymbol],
    right_slots: &[TypeParameterSymbol],
) -> bool {
    left_slots.len() == right_slots.len()
        && left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| a.same_signature_type(b, left_slots, right_slots))
}

pub(crate) fn overload_name(name: &str, accessor: bool) -> (bool, &str) {
    if accessor && let Some(property) = name.strip_prefix("get_").or_else(|| name.strip_prefix("set_")) {
        (true, property)
    } else {
        (false, name)
    }
}

impl MethodSymbol {
    /// Whether the parameter lists agree after identifying each method's own type parameters
    /// by ordinal position (ECMA-334 4th ed 10.6).
    pub fn same_signature_parameters(&self, other: &Self) -> bool {
        same_parameter_list(&self.parameters, &self.type_parameters, &other.parameters, &other.type_parameters)
    }

    pub(crate) fn same_signature_type(&self, left: &TypeSymbol, other: &Self, right: &TypeSymbol) -> bool {
        left.same_signature_type(right, &self.type_parameters, &other.type_parameters)
    }

    /// Finds the first method type parameter whose constraints differ between an interface
    /// declaration and its implicit implementation (ECMA-334 4th ed 25.6.2).
    pub(crate) fn differing_constraint(&self, other: &Self) -> Option<usize> {
        let empty = TypeParameterConstraints::default();
        (0..self.type_parameters.len()).find(|&i| {
            let a = self.constraints_on(i).unwrap_or(&empty);
            let b = other.constraints_on(i).unwrap_or(&empty);
            let includes = |ty: &TypeSymbol, bounds: &[TypeSymbol], left: &Self, right: &Self| {
                ty.clone().fold_builtin() == TypeSymbol::Special(SpecialType::Object)
                    || bounds.iter().any(|bound| left.same_signature_type(ty, right, bound))
            };
            a.reference_type != b.reference_type
                || a.value_type != b.value_type
                || a.unmanaged != b.unmanaged
                || a.default_constructor != b.default_constructor
                || !a.types.iter().all(|ty| includes(ty, &b.types, self, other))
                || !b.types.iter().all(|ty| includes(ty, &a.types, other, self))
        })
    }

    /// The constraints on this method's type parameter at `index`, or `None` when there is no such
    /// parameter or nothing was recorded for it. See the field for why absence is legal here and
    /// is not on [`TypeInfo`].
    #[must_use]
    pub fn constraints_on(&self, index: usize) -> Option<&TypeParameterConstraints> {
        if index >= self.type_parameters.len() {
            return None;
        }
        self.type_parameter_constraints.get(index)
    }

    /// Whether this method was declared generic, open or already closed over type arguments.
    #[must_use]
    pub fn is_generic(&self) -> bool {
        !self.type_parameters.is_empty()
            || self.uninstantiated_parameters.as_ref().is_some_and(|open| !open.type_parameters.is_empty())
    }

    /// Compare specificity using the declared parameter types before substitution
    /// (ECMA-334 4th ed 14.4.2.2, Better function member).
    pub(crate) fn declaration_parameters(&self) -> &[TypeSymbol] {
        match &self.uninstantiated_parameters {
            Some(open) => open.declaring_parameters.as_deref().unwrap_or(&open.parameters),
            None => &self.parameters,
        }
    }

    /// The declared name of parameter `index`, or `None` when this method carries no parameter
    /// facts.
    ///
    /// EVERY CALLER MUST HANDLE `None`, and that is the point of returning an option rather than
    /// an empty string: a diagnostic whose message quotes a parameter name cannot be emitted at
    /// all for a method whose names we never learned. Emitting it with a blank or invented name
    /// would be worse than not emitting it -- the message would look authoritative and name the
    /// wrong thing.
    #[must_use]
    pub fn parameter_name(&self, index: usize) -> Option<&str> {
        self.parameter_info
            .get(index)
            .map(|info| &*info.name)
            .filter(|name| !name.is_empty())
    }

    /// How parameter `index` is passed, or `None` when this method carries no parameter facts.
    /// `None` is NOT `Value`: an unknown mode must not be reported as by-value, or CS1620 would
    /// fire on a method we simply could not read.
    ///
    /// A referenced method marks `out` with a flag, and `ref` with the by-reference type alone
    /// (ECMA-335 3rd ed II.23.1.13, Flags for params).
    #[must_use]
    pub fn parameter_mode(&self, index: usize) -> Option<ParameterMode> {
        let mode = self.parameter_info.get(index)?.mode;
        let by_reference = matches!(self.parameters.get(index), Some(TypeSymbol::ByRef(_)));
        Some(if by_reference && mode == ParameterMode::Value { ParameterMode::Ref } else { mode })
    }

    /// Resolves each formal parameter's passing mode from its type and parameter metadata.
    pub fn signature_parameter_modes(&self) -> impl Iterator<Item = ParameterMode> + '_ {
        self.parameters.iter().enumerate().map(|(index, ty)| {
            match (ty, self.parameter_mode(index)) {
                (TypeSymbol::ByRef(_), Some(mode @ (ParameterMode::In | ParameterMode::Out))) => mode,
                (TypeSymbol::ByRef(_), _) => ParameterMode::Ref,
                _ => ParameterMode::Value,
            }
        })
    }

    /// The positions of the input parameters distinguish an inherited method
    /// from one that takes ref or out at the same position (ECMA-334 7th ed
    /// 7.6, Signatures and overloading).
    pub(crate) fn input_parameter_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.signature_parameter_modes().enumerate().filter_map(|(i, mode)| (mode == ParameterMode::In).then_some(i))
    }

    /// A flag for each formal parameter indicating whether it is an `out` parameter.
    pub(crate) fn output_parameter_flags(&self) -> impl Iterator<Item = bool> + '_ {
        self.signature_parameter_modes().map(|mode| mode == ParameterMode::Out)
    }

    /// The zero-based positions of the method's output parameters, in declaration order.
    pub fn output_parameter_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.output_parameter_flags().enumerate().filter_map(|(i, output)| output.then_some(i))
    }

    /// The default argument of parameter `index`, when it has one.
    #[must_use]
    pub fn parameter_default(&self, index: usize) -> Option<&Literal> {
        self.parameter_info.get(index)?.default.as_ref()
    }

    /// The constant that a call passes when it leaves out parameter `index`.
    pub(crate) fn omitted_default(&self, index: usize) -> Option<DefaultLiteral> {
        let info = self.parameter_info.get(index)?;
        Some(DefaultLiteral { value: info.default.clone()?, ty: info.default_type })
    }

    /// How many arguments a call MUST supply: the parameters up to the first optional one.
    ///
    #[must_use]
    pub fn required_parameter_count(&self) -> usize {
        self.parameter_info
            .iter()
            .position(|info| info.default.is_some())
            .unwrap_or(self.parameters.len())
    }

    /// This method with every parameter required: its defaults dropped, everything else kept.
    ///
    /// What a call compiled at a language version without optional parameters (below C# 4) sees
    /// of a referenced method that declares them, since the editions behind those versions apply a
    /// function member only when every parameter takes an argument.
    #[must_use]
    pub fn without_defaults(&self) -> MethodSymbol {
        let mut method = self.clone();
        for info in &mut method.parameter_info {
            info.default = None;
            info.default_type = None;
        }
        method
    }

    /// [`MethodSymbol::accepts_argument_count`] for a call compiled at `version`: below C# 4 every
    /// parameter needs an argument, for the reason [`MethodSymbol::without_defaults`] gives.
    #[must_use]
    pub fn accepts_argument_count_at(&self, argc: usize, version: LanguageVersion) -> bool {
        if version.supports(Feature::DefaultParameterValues) {
            self.accepts_argument_count(argc)
        } else {
            self.without_defaults().accepts_argument_count(argc)
        }
    }

    /// Whether a call supplying `argc` POSITIONAL arguments has the right count for this method.
    ///
    /// **THE ARITY RULE, STATED ONCE** -- every site that asks whether a call has the right number
    /// of arguments asks it here, so a new admissible shape is added in one place.
    ///
    /// The two forms 12.6.4.2 considers, each answered by its own function below: the NORMAL form
    /// ([`MethodSymbol::accepts_normal_count`]) and, for a `params` method, the EXPANDED form
    /// ([`MethodSymbol::accepts_expanded_count`]).
    ///
    /// This answers COUNT alone. Whether the argument types convert is a separate question with a
    /// separate diagnostic (`CS1503`), and answering it here would put a wrong code on a real
    /// error.
    #[must_use]
    pub fn accepts_argument_count(&self, argc: usize) -> bool {
        self.accepts_normal_count(argc) || self.accepts_expanded_count(argc)
    }

    /// Whether `argc` positional arguments fit this method in its NORMAL form: one per parameter,
    /// or fewer with every parameter left over optional.
    ///
    /// **A `params` ARRAY IS NOT OPTIONAL.** It is a parameter like any other in this form and
    /// cannot have a default (CS1751), so a `params` method's normal form takes an argument for
    /// every parameter, the array last. A call that gives the array nothing is in EXPANDED form.
    #[must_use]
    pub fn accepts_normal_count(&self, argc: usize) -> bool {
        let declared = self.parameters.len();
        argc == declared
            || (!self.is_params && argc < declared && argc >= self.required_parameter_count())
    }

    /// Whether `argc` positional arguments fit this `params` method in its EXPANDED form: each
    /// fixed parameter takes an argument or is optional, and the array takes the rest -- any
    /// number, zero included.
    ///
    #[must_use]
    pub fn accepts_expanded_count(&self, argc: usize) -> bool {
        let Some(fixed) = self.parameters.len().checked_sub(1) else {
            return false;
        };
        self.is_params && argc >= self.required_parameter_count().min(fixed)
    }

    /// The parameters a call supplying `supplied` positional arguments leaves to their defaults,
    /// in order: every parameter past the last argument that has one, with that default.
    ///
    /// **THE DEFAULTS ARE FILLED FROM HERE AT EVERY POSITION A CALL CAN STAND** -- a method call, a
    /// `new`, a constructor chain and an indexer -- because the rule is one rule. A `params` array
    /// is never among them: it has no default, and a call that gives it no argument passes an
    /// empty array, which `bind_params_arguments` builds.
    pub(crate) fn omitted_defaults(&self, supplied: usize) -> Vec<(TypeSymbol, DefaultLiteral)> {
        (supplied..self.parameters.len())
            .filter_map(|index| Some((self.parameters[index].clone(), self.omitted_default(index)?)))
            .collect()
    }

    /// This generic method DEFINITION closed over `arguments`: the same method with every mention
    /// of one of its own type parameters replaced, so `Id<int>` returns `int` and takes `int` where
    /// `Id<T>` returns `T` and takes `T`.
    ///
    /// `None` when the argument count does not match the declared parameter count -- the same
    /// refusal-never-partial-substitution rule [`TypeInfo::instantiate`] follows, and for the same
    /// reason: a signature left half-substituted reads as ordinary and means something else.
    ///
    ///
    #[must_use]
    pub fn instantiate(&self, arguments: &[TypeSymbol]) -> Option<MethodSymbol> {
        if arguments.len() != self.type_parameters.len() {
            return None;
        }
        let close = |ty: &TypeSymbol| substitute(ty, &self.type_parameters, arguments);
        let mut closed = self.clone();
        let type_parameters = core::mem::take(&mut closed.type_parameters);
        closed.uninstantiated_parameters.get_or_insert_with(|| OpenMethodParameters {
            type_parameters,
            parameters: self.parameters.clone(),
            declaring_parameters: None,
        });
        closed.return_type = close(&self.return_type);
        for parameter in &mut closed.parameters {
            *parameter = close(parameter);
        }
        Some(closed)
    }
}

/// The conversion direction permitted for a generic interface or delegate parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variance {
    /// The argument must be identical.
    Invariant,
    /// The source argument identity- or reference-converts to the target argument.
    Covariant,
    /// The target argument identity- or reference-converts to the source argument.
    Contravariant,
}

/// Both restrictions come from the same application of `AttributeUsage`
/// (ECMA-334 2nd ed 24.1.1, Attribute usage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttributeUsage {
    pub targets: u32,
    pub allow_multiple: bool,
}

/// Declarations on a class that govern applications of that class as an attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttributeClassMetadata {
    /// The nearest declaration in the base class chain supplies both restrictions.
    pub usage: Option<AttributeUsage>,
    /// Conditional compilation symbols declared on this class (ECMA-334 4th ed
    /// 24.4.2.2, Conditional attribute classes).
    pub conditions: Vec<Box<str>>,
}

/// The error flag determines the severity independently of the message
/// (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObsoleteUse {
    pub message: Option<Box<str>>,
    pub error: bool,
    pub site: ObsoleteSite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObsoleteSite {
    Member,
    Indexer { accessor: Option<Box<ObsoleteUse>> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObsoleteMember {
    Field,
    Property,
    Getter,
    Setter,
    Event,
    Adder,
    Remover,
}

/// Method and constructor indices refer to the declaring type's separate
/// lists. Instantiation substitutes types without changing either order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObsoleteTarget {
    Type,
    Method(usize),
    Constructor(usize),
    Named(ObsoleteMember, Box<str>),
}

/// Track whether the member can change its receiver (C# 8.0 proposal,
/// Readonly Instance Members, Design) independently of whether it returns
/// a read-only reference (ECMA-334 7th ed 15.6.1, General).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReadOnlyMember {
    pub receiver: bool,
    pub result: bool,
}

/// Each accessor has its own receiver permission. An automatic getter
/// can be read-only even when the setter writes to the struct
/// (C# 8.0 proposal, Readonly Instance Members, Design).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReadOnlyProperty {
    pub getter: ReadOnlyMember,
    pub setter: bool,
}

/// A body can have its own receiver permission (C# 8.0 proposal, Readonly
/// Instance Members, Design). The result flag records whether a property
/// or indexer getter returns a read-only reference (ECMA-334 7th ed 15.7.1,
/// General, and 15.9.1, General).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BodyPermissions {
    pub receiver: Option<bool>,
    pub result: bool,
}

/// Member positions survive type substitution, even when the parameter
/// types of two overloads become identical in the constructed type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReadOnlyMembers {
    pub is_struct: bool,
    methods: BTreeMap<usize, ReadOnlyMember>,
    properties: BTreeMap<usize, ReadOnlyProperty>,
    pub events: BTreeSet<Box<str>>,
    /// Both binding passes visit the same bodies. The source unit and
    /// offset distinguish overloads and accessors across partial declarations.
    pub bodies: BTreeMap<(usize, u32), BodyPermissions>,
}

/// A named type with its members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeInfo {
    /// The namespace, empty for the global namespace.
    pub namespace: Box<str>,
    /// The unqualified type name.
    pub name: Box<str>,
    /// The kind of type.
    pub kind: TypeKind,
    /// The direct base class, resolved from `bases` by [`Model::link_bases`].
    pub base: Option<TypeSymbol>,
    /// Every type listed after `:` (the base class and/or interfaces), as written.
    pub bases: Vec<TypeSymbol>,
    pub(crate) attribute_class: AttributeClassMetadata,
    pub(crate) obsolete: Vec<(ObsoleteTarget, ObsoleteUse)>,
    pub(crate) readonly: ReadOnlyMembers,
    /// The type's fields.
    pub fields: Vec<FieldSymbol>,
    /// The type's properties.
    pub properties: Vec<PropertySymbol>,
    /// The type's methods.
    pub methods: Vec<MethodSymbol>,
    /// Signatures omitted from ordinary metadata lookup that share a parameter array's name.
    pub(crate) hidden_parameter_overloads: Vec<MethodSymbol>,
    /// Indices in `methods` of public static conversion operator declarations.
    conversion_methods: Vec<usize>,
    /// Names of members this build read the type's metadata for but could NOT decode, so they are
    /// absent from `methods` above.
    ///
    /// **THE POINT IS TO STOP A REFUSAL ARRIVING AS AN ABSENCE.** A signature the decoder declines
    /// -- today, any generic one -- yields `None`, and a consumer that skipped it would report the
    /// member as not existing. That is a false statement about someone else's assembly: the member
    /// is there and this build cannot read it. Recording the name lets the failing lookup say which
    /// of the two it is.
    ///
    /// **IT DELIBERATELY DOES NOT MAKE THE TYPE UNUSABLE.** Refusing an assembly outright is not
    /// available: a large share of a real framework assembly's methods carry signatures this
    /// decoder declines, so a load-time refusal would reject the reference set every compilation
    /// uses. The refusal has to fire on USE of a specific member and stay silent otherwise.
    pub undecodable_members: Vec<Box<str>>,
    /// The type's field-like events (17.7), in addition to their backing delegate field in
    /// `fields`. Drives `+=`/`-=` routing through the accessors and `CS0070`.
    pub events: Vec<EventSymbol>,
    /// The type's instance constructors (each modeled as a method whose
    /// parameters drive `new T(...)` overload resolution).
    pub constructors: Vec<MethodSymbol>,
    /// For a nested type, the full name of the type it is nested in (e.g. `"Outer"`);
    /// `None` for a top-level type. Drives the `NestedClass` row and the empty namespace
    /// on emission.
    pub enclosing: Option<Box<str>>,
    /// Whether this type comes from a referenced assembly (not the unit being compiled).
    pub is_external: bool,
    /// For an external type, whether the import filter DROPPED a constructor it declares -- so an
    /// empty [`Self::constructors`] means "declares constructors, none of them visible here"
    /// rather than "nothing recorded".
    ///
    pub hidden_constructors: bool,
    /// For an external type, whether its assembly named THIS compilation a friend with
    /// `[assembly: InternalsVisibleTo]`, so its `internal` members are reachable from here.
    ///
    pub internals_visible: bool,
    /// For an external type, the simple name of the assembly that defines it (so its `TypeRef`
    /// is scoped to the right `AssemblyRef`, not just mscorlib). `None` for a this-module type.
    pub assembly: Option<Box<str>>,
    /// The type's declared accessibility (10.2.3), for the accessibility-consistency checks
    /// (CS0050-CS0053). Defaults to `public`; a source type sets it from its modifiers, so a
    /// reference or synthetic type is treated as public (a safe under-report of a non-public one).
    pub accessibility: Accessibility,
    /// Whether the type is `sealed` (10.1.1.2), for the CS0509 derive-from-sealed check. Defaults to
    /// `false`; a source type sets it from its modifiers, so a reference or synthetic type is treated
    /// as non-sealed (a safe under-report -- deriving from an unflagged sealed type is a gap, never a
    /// false positive).
    pub is_sealed: bool,
    /// Whether the type is `abstract` -- it cannot be instantiated. Defaults to `false` for a
    /// referenced or synthetic type, the same safe under-report as `is_sealed`.
    pub is_abstract: bool,
    /// The type parameters in signature order, including those captured from enclosing types.
    pub type_parameters: Vec<TypeParameterSymbol>,
    /// Variance of the definition's type parameters, in declaration order. A missing
    /// entry is invariant; source declarations without variance use an empty vector.
    pub type_parameter_variance: Vec<Variance>,
    /// Whether any declaration of this type carried the `partial` modifier (ECMA-334 4th ed
    /// 17.1.4), so a second declaration of the same name MERGES into this one instead of replacing
    /// it.
    ///
    /// **IT IS A PROPERTY OF THE TYPE, NOT OF ONE DECLARATION, WHICH IS WHY IT IS OR-ED.** A part
    /// that omits `partial` is CS0260 -- an error the declaration pass reports -- and merging it
    /// anyway is the recovery that keeps the rest of the compilation working from ONE type rather
    /// than from a half of one.
    pub is_partial: bool,
    /// Whether the LAST entry in `constructors` is the IMPLICIT parameterless one (17.10.4) rather
    /// than a declared constructor.
    ///
    /// **THE IMPLICIT CONSTRUCTOR IS THE TYPE'S, NOT A DECLARATION'S, AND PARTIAL TYPES ARE WHERE
    /// THAT STOPS BEING A DISTINCTION WITHOUT A DIFFERENCE.** Collection adds one per declaration,
    /// so merging two parts' lists gave a class TWO parameterless constructors and `new W()`
    /// answered CS0121 -- ambiguous between a constructor and itself. Recording which entry is
    /// implicit is what lets [`TypeInfo::merge_part`] re-apply the rule to the MERGED list.
    pub synthesized_constructor: bool,
    /// The constraints on each declared type parameter (25.7), in the same order and ALWAYS the
    /// same length as `type_parameters` -- a parameter with no `where` clause gets an empty entry
    /// rather than a missing one.
    ///
    /// **Length equality is an invariant, not a coincidence, and [`TypeInfo::constraints_on`] is
    /// how it is read** so that a desynchronized pair cannot silently index the wrong parameter.
    /// Two parallel vectors are a shape that drifts when a new case lands in one of them; keeping
    /// the read behind an accessor is what makes a drift a `None` rather than a wrong answer.
    ///
    /// Unlike `type_parameters` this IS load-bearing: it decides whether `Box<int>` is legal, and
    /// it is what the `GenericParam` flag word and the `GenericParamConstraint` rows are built from.
    pub type_parameter_constraints: Vec<TypeParameterConstraints>,
    /// Whether the type is BY-REF-LIKE -- a `ref struct` (C# 7.2).
    ///
    /// Such a type may live only on the stack, so it may not be a field of a class or of an
    /// ordinary struct, an array element, a type argument, or boxed. **It is true of an IMPORTED
    /// type as well as a declared one**, and the imported case is the one that matters first:
    /// `System.Span<T>` is a `ref struct`, so every restriction applies to it whether or not this
    /// compilation declares a `ref struct` of its own.
    ///
    /// In metadata the mark is `IsByRefLikeAttribute` (II.23.2) -- there is no `TypeAttributes`
    /// bit for it -- so it is decoded from that attribute or not at all.
    pub is_by_ref_like: bool,
    /// For an enum declared in source, the integral type its `: T` names (21.1), once
    /// [`crate::declaration::resolve_constants`] has resolved that name in its declaration's scope;
    /// `None` until then and for every other type. An enum read from metadata states the same fact
    /// as the type of its `value__` field instead.
    pub enum_underlying: Option<SpecialType>,
    /// For a value type read from metadata, the types of the instance fields the import left out
    /// of [`Self::fields`] -- the private and compiler-controlled ones. This compilation can name
    /// none of them, but each is part of the value, so a question about the value's SHAPE asks
    /// them too: a struct is unmanaged only when every instance field is, private ones included,
    /// which is why a reference assembly keeps its structs' private fields at all.
    pub hidden_instance_field_types: Vec<TypeSymbol>,
    /// Whether any source declaration of this class specifies `static`.
    pub(crate) declared_static: bool,
    /// Whether a signature of this type names `System.IntPtr` or `System.UIntPtr`, in either of the two
    /// notations that [`Model::configure_native_integers`] exchanges. Set when the type enters a model.
    pub(crate) names_native_integers: bool,
    /// Slots for source members whose return type includes the readonly modifier.
    readonly_returns: Vec<ReadonlyReturn>,
    /// A class is static if any part declares it static (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    pub is_static_class: bool,
    /// A private protected nested type limits a constraint to the same
    /// assembly and family (ECMA-334 7th ed 7.5.3, Accessibility domains).
    pub(crate) is_private_protected: bool,
    /// The type argument of AsyncMethodBuilderAttribute, resolved at the declaration
    /// (ECMA-334 7th ed 15.15.1, General). A null argument is an error type.
    pub(crate) task_builder: Option<Box<TypeSymbol>>,
    pub(crate) record: Option<crate::records::RecordInfo>,
    pub(crate) ref_safety: crate::reference::ref_safety::MemberContracts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadonlyReturn {
    Method(usize),
    Property(usize),
}

/// The resolved constraints on ONE type parameter (ECMA-334 4th ed 25.7).
///
/// **The three flag constraints and the named ones are separate fields because metadata separates
/// them**: `class`/`struct`/`new()` are bits in the `GenericParam` flag word (II.23.1.7) while a
/// named class, interface or type parameter is a `GenericParamConstraint` ROW (II.22.21). Modeling
/// all four as a list of "constraints" would put the encoding decision at every read site.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeParameterConstraints {
    /// `where T : class` -- the argument must be a reference type. Metadata `0x0004`.
    pub reference_type: bool,
    /// `where T : struct` -- the argument must be a non-nullable value type. Metadata `0x0008`.
    ///
    /// **This IMPLIES the default-constructor bit in metadata but NOT in this model.** II.10.1.7
    /// requires an emitter that sets `0x0008` to set `0x0010` with it, because every value type has
    /// a parameterless constructor; the source, however, may not write both (CS0451). Keeping the
    /// source fact here and applying the implication at emission is what lets the check and the
    /// encoding disagree honestly rather than one of them being wrong.
    pub value_type: bool,
    /// `where T : unmanaged` (C# 7.3) -- the argument must be a non-nullable value type holding no
    /// reference at any depth of its fields (ECMA-334 7th ed, 15.2.5).
    ///
    /// **IT IS THE VALUE TYPE CONSTRAINT AS WELL, AND [`Self::value_type`] IS SET WITH IT.** Every
    /// rule that asks for `struct` asks the same of `unmanaged` -- `T?` is `Nullable<T>`, `new T()`
    /// is a value's default, the parameter satisfies another parameter's `struct`, and the flag
    /// word is `0x0008|0x0010` -- so that flag answers them all, and this one only what is
    /// `unmanaged`'s own: the use check, and the constraint row and attribute that record it.
    pub unmanaged: bool,
    /// `where T : new()` -- the argument must have a public parameterless constructor. Metadata
    /// `0x0010`.
    pub default_constructor: bool,
    /// The named class, interface and type-parameter constraints, in source order. Each becomes one
    /// `GenericParamConstraint` row.
    pub types: Vec<TypeSymbol>,
    /// Whether the parameter is KNOWN to be a non-nullable reference type (C# 8.0): it carries a
    /// `class` or class-type constraint written without `?` where nullable annotations are enabled.
    /// The one rule that asks is CS8627, `T?` at C# 8.0, so only the binder's own scope entry
    /// ([`crate::Binder::enter_type_parameters`], which knows the file's context) fills it; `false`
    /// elsewhere, which no position that reads it ever sees.
    pub known_non_nullable_reference: bool,
}

impl TypeParameterConstraints {
    /// These constraints as one USE of their declaration must meet them: each of `parameters`
    /// replaced by the argument at its position. A constraint may name the declaration's own
    /// parameters -- `where T : C<T>`, `where U : T` -- so `C<string>` asks whether `string`
    /// converts to `C<string>`. A parameter with no argument at its position is left as written.
    #[must_use]
    pub fn substituted(
        &self,
        parameters: &[TypeParameterSymbol],
        arguments: &[TypeSymbol],
    ) -> TypeParameterConstraints {
        TypeParameterConstraints {
            types: self
                .types
                .iter()
                .map(|ty| substitute(ty, parameters, arguments))
                .collect(),
            ..self.clone()
        }
    }

    /// Reads a bare `unmanaged` these constraints took as the `unmanaged` constraint as the class
    /// type `named` instead, as it is where a type of that name is found from the clause
    /// (ECMA-334 7th ed, 15.2.5). `struct_written` says whether the clause also wrote `struct`,
    /// which `unmanaged` had set [`Self::value_type`] for already.
    ///
    /// The type goes first, where a class type stands in a clause, and where the bare name had to
    /// be written for the constraint to be valid.
    pub fn read_unmanaged_as_type(&mut self, named: TypeSymbol, struct_written: bool) {
        if !self.unmanaged {
            return;
        }
        self.unmanaged = false;
        self.value_type = struct_written;
        self.types.insert(0, named);
    }

    /// Whether nothing was written -- the state of every parameter with no `where` clause, and of
    /// every type parameter in a C# 1.0 compilation.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.reference_type
            && !self.value_type
            && !self.default_constructor
            && self.types.is_empty()
    }

    /// Whether the argument is required to have an accessible parameterless constructor -- written
    /// `new()`, or implied by `struct`. This is the test `new T()` (CS0304) asks.
    #[must_use]
    pub fn requires_default_constructor(&self) -> bool {
        self.default_constructor || self.value_type
    }
}

/// A type's METADATA name: the declared name with its generic arity mangled in, per ECMA-335
/// II.10.7.2 (`Box<T>` is `` Box`1 ``). An arity of 0 is the name unchanged, so every ordinary type
/// is untouched.
///
/// **THIS IS AN IDENTITY RULE, NOT A DISPLAY ONE.** Arity is PART of a generic type's name --
/// `Box`, `Box<T>` and `Box<T,U>` are three unrelated types that may all be declared in one
/// namespace, and only the mangled spelling tells them apart. A model keyed by the bare name
/// collapses them, so a wrong arity resolves to whichever one was collected last.
///
/// It is the ONE spelling: a definition read from a reference assembly already arrives mangled, and
/// this function is what makes a definition read from SOURCE arrive the same way, so the two sources
/// meet in one key space. It is NOT the instantiation spelling -- naming `Box<int>` is
/// `lamella_aot::generics::TypeArg::spell`'s job and must never be re-implemented here.
#[must_use]
pub fn metadata_type_name(name: &str, arity: usize) -> String {
    if arity == 0 {
        String::from(name)
    } else {
        alloc::format!("{name}`{arity}")
    }
}

/// The generic arity mangled into a metadata type name: 1 for `` List`1 ``, 0 for `List`.
///
/// Only a NUMERIC tail is an arity -- `` Box`Extra `` is an ordinary type whose name happens to
/// contain a backtick, and reading it as one would silently renumber it. Same rule
/// [`crate::resolve::TypeTable::candidates`] applies searching the other way.
#[must_use]
pub fn mangled_arity(name: &str) -> usize {
    match name.rsplit_once('`') {
        Some((_, tail)) => tail.parse().unwrap_or(0),
        None => 0,
    }
}

/// [`metadata_type_name`] undone: `` Box`1 `` -> `Box`, and any other name unchanged.
///
/// **THE TWO SPELLINGS ARE NOT INTERCHANGEABLE AND THE COMPILER CANNOT TELL THEM APART.**
/// [`TypeSymbol::Instantiation`]'s `definition` holds the last part UNMANGLED -- every consumer
/// (`open_field`, `open_method`, [`definition_symbol`]) mangles the arity back in from the argument
/// count -- while a [`TypeInfo`]'s `name` holds it MANGLED, because that is the model's key. Both
/// are `Box<str>`, so handing one where the other is wanted type-checks and asks the model for
/// `` Box`1`1 ``, a name nothing declares: the lookup misses, the caller falls through to a path
/// that erases the instantiation, and no diagnostic is produced.
///
/// Only a NUMERIC tail is an arity, for [`mangled_arity`]'s reason. Applies to ONE part: a nested
/// definition's ENCLOSING parts stay mangled, which is what lets [`definition_metadata_name`]
/// recover how many parameters the last part introduces on its own.
#[must_use]
pub fn unmangled_type_name(name: &str) -> Box<str> {
    match name.rsplit_once('`') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => {
            Box::from(head)
        }
        _ => Box::from(name),
    }
}

/// A generic DEFINITION's metadata name: its last part with the arity **it itself declares**
/// mangled in, given the whole instantiation's argument count.
///
/// **A NESTED TYPE'S ARITY IS NOT ITS INSTANTIATION'S ARGUMENT COUNT, AND THAT IS THE ONE CASE
/// [`metadata_type_name`] CANNOT BE ASKED DIRECTLY.** `List<T>.Enumerator` is spelled
/// `` List`1/Enumerator `` in metadata -- **`Enumerator`, with no suffix**, because a nested type's
/// mangled name carries only the parameters it introduces (II.10.7.2) while the enclosing type's
/// are supplied by the `GenericInst` wrapped around it. So `List<int>.Enumerator` is one type
/// ARGUMENT over a definition of arity ZERO, and mangling that argument count into the last part
/// asks for `` Enumerator`1 `` -- a name no assembly declares. Measured: it then resolved by simple
/// name to `` System.Diagnostics.Activity.Enumerator`1 `` out of a diagnostics package, and the
/// image threw `TypeLoadException` on load.
///
/// The arity the enclosing types already account for is read back off the definition's own
/// preceding parts, which carry it: a nested type is keyed with its enclosing type's FULL NAME
/// standing in for the namespace ([`crate::reference`] and `declaration.rs` both do this), so
/// `` ["System","Collections","Generic","List`1","Enumerator"] `` says 1 of the 1 argument belongs
/// to `` List`1 ``. A namespace segment never carries a backtick, so summing over every preceding
/// part is the same answer as summing over the enclosing types alone.
///
/// **THE RULE HAD TEN IMPLEMENTATIONS AND THE NESTED CASE WOULD HAVE LANDED IN ONE.** Every
/// consumer of an instantiation re-mangles its definition from the argument count -- the model's
/// four lookups, the emitter's token key, the arity refusal, the constraint check. They call this
/// instead, because a rule with several homes gains a new case in a subset of them and the subset
/// is usually empty.
#[must_use]
pub fn definition_metadata_name(definition: &[Box<str>], arguments: usize) -> String {
    let Some((name, enclosing)) = definition.split_last() else {
        return String::new();
    };
    let inherited: usize = enclosing.iter().map(|part| mangled_arity(part)).sum();
    metadata_type_name(name, arguments.saturating_sub(inherited))
}

/// An instantiation's generic DEFINITION as the plain named symbol every token table and model
/// holds it under -- the definition's parts with [`definition_metadata_name`] applied to the last.
///
/// This is the spelling both a source-collected and a reference-read definition arrive with, so it
/// is the one key space the two meet in.
#[must_use]
pub fn definition_symbol(definition: &[Box<str>], arguments: usize) -> TypeSymbol {
    let mut parts: Vec<Box<str>> = definition.to_vec();
    if let Some(last) = parts.last_mut() {
        *last = definition_metadata_name(definition, arguments).into();
    }
    TypeSymbol::Named(parts.into())
}

/// Whether `a` and `b` name the same type DEFINITION.
///
/// **AN EXACT COMPARISON ANSWERS "DIFFERENT" FOR EVERY MEMBER OF EVERY GENERIC TYPE.** Inside its
/// own body a generic type is an instantiation over its own parameters -- its fields are declared
/// on `G<T>` -- while the constructor being bound or emitted belongs to the plain `G`. And a
/// primitive's own type in the corlib is spelled two ways, `System.Int32` and `int`. Both are
/// folded before comparing, which is what "a constructor of the type that declares the field"
/// (ECMA-334 17.4.2) has to mean for either to work.
#[must_use]
pub fn same_type_definition(a: &TypeSymbol, b: &TypeSymbol) -> bool {
    fn key(ty: &TypeSymbol) -> TypeSymbol {
        let definition = match ty {
            TypeSymbol::Instantiation {
                definition,
                arguments,
            } => definition_symbol(definition, arguments.len()),
            _ => ty.clone(),
        };
        match &definition {
            TypeSymbol::Named(parts) if parts.len() == 2 => {
                crate::reference::special_for_named(&parts[0], &parts[1])
                    .map_or(definition.clone(), TypeSymbol::Special)
            }
            _ => definition,
        }
    }
    key(a) == key(b)
}

/// Replaces each bound parameter with the corresponding argument throughout a type.
pub(crate) fn substitute(ty: &TypeSymbol, parameters: &[TypeParameterSymbol], arguments: &[TypeSymbol]) -> TypeSymbol {
    let close = |ty: &TypeSymbol| substitute(ty, parameters, arguments);
    match ty {
        TypeSymbol::Parameter(parameter) => parameters.iter()
            .position(|declared| declared == parameter.as_ref())
            .and_then(|slot| arguments.get(slot))
            .unwrap_or(ty)
            .clone(),
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => TypeSymbol::Instantiation {
            definition: definition.clone(),
            arguments: arguments.map(close),
        },
        TypeSymbol::Array { element, rank } => close(element).into_array(*rank),
        TypeSymbol::Pointer(element) => {
            TypeSymbol::Pointer(Box::new(close(element)))
        }
        TypeSymbol::ByRef(element) => TypeSymbol::ByRef(Box::new(close(element))),
        TypeSymbol::Named(_) | TypeSymbol::Special(_) | TypeSymbol::Error => ty.clone(),
    }
}

fn map_imported_method(method: &mut MethodSymbol, map: &mut impl FnMut(&mut TypeSymbol)) {
    map(&mut method.return_type);
    for ty in method.parameters.iter_mut()
        .chain(&mut method.return_required_modifiers)
        .chain(&mut method.explicit_interface)
        .chain(method.type_parameter_constraints.iter_mut().flat_map(|c| &mut c.types))
    {
        map(ty);
    }
    if let Some(open) = &mut method.uninstantiated_parameters {
        for ty in &mut open.parameters {
            map(ty);
        }
    }
    for parameter in &mut method.parameter_info {
        if let Some(ParameterArrayExpansion::DeclaredIn(ty)) = parameter.expansion.as_deref_mut() {
            map(ty);
        }
    }
}

/// Visits the types in a reference declaration. Changes of assembly scope and
/// native integer notation must reach the same signatures, including constraints.
pub(crate) fn map_imported_types(info: &mut TypeInfo, mut map: impl FnMut(&mut TypeSymbol)) {
    for ty in info.bases.iter_mut()
        .chain(&mut info.base)
        .chain(&mut info.hidden_instance_field_types)
        .chain(info.type_parameter_constraints.iter_mut().flat_map(|c| &mut c.types))
    {
        map(ty);
    }
    for field in &mut info.fields {
        map(&mut field.ty);
    }
    for property in &mut info.properties {
        map(&mut property.ty);
        if let Some(interface) = &mut property.explicit_interface {
            map(interface);
        }
    }
    for event in &mut info.events {
        map(&mut event.ty);
        if let Some(interface) = &mut event.explicit_interface {
            map(interface);
        }
    }
    for method in info.methods.iter_mut()
        .chain(&mut info.constructors)
        .chain(&mut info.hidden_parameter_overloads)
    {
        map_imported_method(method, &mut map);
    }
}

impl TypeInfo {
    fn link_parameter_arrays(&mut self, arguments: &[TypeSymbol]) {
        for method in self.methods.iter_mut().chain(&mut self.constructors)
            .chain(&mut self.hidden_parameter_overloads).filter(|m| m.is_params)
        {
            let setter = method.is_accessor && method.name.starts_with("set_");
            let Some(index) = method.parameters.len().checked_sub(if setter { 2 } else { 1 }) else {
                continue;
            };
            if method.parameter_info.is_empty() {
                method.parameter_info.resize_with(method.parameters.len(), || {
                    ParameterInfo::required("".into(), ParameterMode::Value)
                });
            }
            let owner = if arguments.is_empty() {
                symbol_from_key(&self.namespace, &self.name)
            } else {
                let TypeSymbol::Named(definition) =
                    symbol_from_key(&self.namespace, &unmangled_type_name(&self.name))
                else { unreachable!() };
                TypeSymbol::Instantiation {
                    definition,
                    arguments: arguments.into(),
                }
            };
            method.parameter_info[index].expansion = Some(Box::new(ParameterArrayExpansion::DeclaredIn(owner)));
        }
    }

    /// A type with no members yet, ready for fields and methods to be added.
    #[must_use]
    pub fn new(namespace: &str, name: &str, kind: TypeKind) -> TypeInfo {
        TypeInfo {
            namespace: namespace.into(),
            name: name.into(),
            kind,
            base: None,
            bases: Vec::new(),
            attribute_class: AttributeClassMetadata::default(),
            obsolete: Vec::new(),
            readonly: ReadOnlyMembers::default(),
            fields: Vec::new(),
            properties: Vec::new(),
            methods: Vec::new(),
            hidden_parameter_overloads: Vec::new(),
            conversion_methods: Vec::new(),
            undecodable_members: Vec::new(),
            events: Vec::new(),
            constructors: Vec::new(),
            enclosing: None,
            is_external: false,
            hidden_constructors: false,
            internals_visible: false,
            assembly: None,
            accessibility: Accessibility::Public,
            is_sealed: false,
            is_abstract: false,
            type_parameters: Vec::new(),
            type_parameter_variance: Vec::new(),
            type_parameter_constraints: Vec::new(),
            is_partial: false,
            synthesized_constructor: false,
            is_by_ref_like: false,
            enum_underlying: None,
            hidden_instance_field_types: Vec::new(),
            declared_static: false,
            names_native_integers: false,
            readonly_returns: Vec::new(),
            is_static_class: false,
            is_private_protected: false,
            task_builder: None,
            record: None,
            ref_safety: Default::default(),
        }
    }

    /// Pair each declaration with its slot in this part of the type. Overloads keep
    /// distinct slots even when substitution gives them identical parameter types
    /// (ECMA-334 4th ed 25.1.7, Overloading in generic classes).
    pub(crate) fn record_readonly_returns(
        &mut self,
        declaration: &lamella_syntax::ast::TypeDecl,
        members: &DeclaredMembers,
    ) {
        use lamella_syntax::ast::{Member, TypeRefKind};
        let mut methods = members.methods.clone().filter(|&i| {
            let method = &self.methods[i];
            !method.is_accessor && !method.is_operator
        });
        let mut getters = members.methods.clone().filter(|&i| {
            let method = &self.methods[i];
            method.is_accessor && !method.return_type.is_void()
        });
        let mut properties = members.properties.clone();
        for member in &declaration.members {
            let (ty, slot) = match member {
                _ if crate::program::partial_methods::is_implementation(member) => continue,
                Member::Method { return_type, .. } => {
                    (return_type, methods.next().map(ReadonlyReturn::Method))
                }
                Member::Indexer { ty, getter: Some(_), .. } => {
                    (ty, getters.next().map(ReadonlyReturn::Method))
                }
                Member::Property { ty, .. } => (ty, properties.next().map(ReadonlyReturn::Property)),
                _ => continue,
            };
            if matches!(ty.kind, TypeRefKind::ByRef { is_readonly: true, .. })
                && let Some(slot) = slot
                && !self.readonly_returns.contains(&slot)
            {
                self.readonly_returns.push(slot);
            }
        }
    }

    pub(crate) fn method_returns_readonly_ref(
        &self, name: &str, arity: usize, parameters: &[TypeSymbol],
    ) -> bool {
        let Some(index) = self.declared_method_index(name, arity, parameters) else {
            return false;
        };
        if self.is_external || self.kind == TypeKind::Delegate {
            return self.methods[index].return_required_modifiers
                .contains(&symbol_from_key("System.Runtime.InteropServices", "InAttribute"));
        }
        self.readonly_returns.contains(&ReadonlyReturn::Method(index))
    }

    pub(crate) fn property_returns_readonly_ref(&self, name: &str) -> bool {
        if self.is_external {
            return self.method_returns_readonly_ref(&alloc::format!("get_{name}"), 0, &[]);
        }
        self.properties.iter().position(|p| &*p.name == name && p.explicit_interface.is_none())
            .is_some_and(|i| self.readonly_returns.contains(&ReadonlyReturn::Property(i)))
    }

    /// Joins another part's constructors, then re-applies 17.10.4 to the MERGED list: a class has
    /// the implicit parameterless constructor only when NO part declares one, and a struct has it
    /// alongside whatever the parts declare.
    /// A static class never gets one (ECMA-334 4th ed 17.1.1.3, Static classes).
    ///
    /// Each part's own implicit entry is dropped first, because it was added on the strength of
    /// that part's members alone -- the question the rule asks is about the type.
    fn merge_constructors(
        &mut self,
        part_constructors: Vec<MethodSymbol>,
        part_synthesized: bool,
        part_kind: TypeKind,
    ) {
        let mut declared = core::mem::take(&mut self.constructors);
        if self.synthesized_constructor {
            declared.pop();
        }
        let mut incoming = part_constructors;
        if part_synthesized {
            incoming.pop();
        }
        declared.extend(incoming);
        self.synthesized_constructor = false;
        let _ = part_kind;
        let wants = match self.kind {
            TypeKind::Struct => !declared.iter().any(|one| one.parameters.is_empty()),
            TypeKind::Class => declared.is_empty() && !self.is_static_class,
            _ => false,
        };
        if wants {
            declared.push(implicit_constructor());
            self.synthesized_constructor = true;
        }
        self.constructors = declared;
    }

    /// Folds another PART of this partial type into it (17.1.4): the members join, the interface
    /// list unions, and a fact stated by any part holds for the type.
    ///
    /// **EVERY CONFLICT THIS COULD HIDE IS REPORTED BY THE DECLARATION PASS, NOT HERE.** Parts of
    /// different kinds (CS0261), with conflicting accessibility (CS0262), with different base
    /// classes (CS0263), with differently named type parameters (CS0264) or inconsistent
    /// constraints (CS0265) are all errors, and this keeps the FIRST part's answer for each so the
    /// rest of the compilation has one type to work from rather than a contradiction. A model that
    /// tried to arbitrate would answer differently from the diagnostic.
    pub fn merge_part(&mut self, part: TypeInfo) {
        self.merge_record_info(part.record);
        self.is_partial |= part.is_partial;
        self.merge_readonly_members(part.readonly);
        merge_part_bases(&mut self.bases, part.bases);
        if self.base.is_none() {
            self.base = part.base;
        }
        self.fields.extend(part.fields);
        self.properties.extend(part.properties);
        let method_offset = self.methods.len();
        self.conversion_methods.extend(part.conversion_methods.iter().map(|i| method_offset + i));
        self.methods.extend(part.methods);
        self.undecodable_members.extend(part.undecodable_members);
        self.events.extend(part.events);
        self.is_static_class |= part.is_static_class;
        self.is_private_protected |= part.is_private_protected;
        self.merge_constructors(part.constructors, part.synthesized_constructor, part.kind);
        self.is_sealed |= part.is_sealed;
        self.is_abstract |= part.is_abstract;
        self.accessibility = part.accessibility;
        if self.type_parameters.is_empty() {
            self.type_parameters = part.type_parameters;
            self.type_parameter_constraints = part.type_parameter_constraints;
            return;
        }
        for (index, constraints) in part.type_parameter_constraints.into_iter().enumerate() {
            let Some(existing) = self.type_parameter_constraints.get_mut(index) else {
                continue;
            };
            if *existing == TypeParameterConstraints::default() {
                *existing = constraints;
            }
        }
    }

    /// The constraints on the type parameter at `index`, or `None` if there is no such parameter.
    ///
    /// **Reading through this rather than indexing `type_parameter_constraints` is what keeps a
    /// length drift honest.** The two vectors are built together and are meant to stay the same
    /// length; a build that added a parameter without its entry would, on a raw index, either panic
    /// or silently read the NEXT parameter's constraints and enforce the wrong rule. Here it
    /// answers `None`, which every caller already has to handle for a non-generic type.
    #[must_use]
    pub fn constraints_on(&self, index: usize) -> Option<&TypeParameterConstraints> {
        if index >= self.type_parameters.len() {
            return None;
        }
        self.type_parameter_constraints.get(index)
    }

    /// This generic DEFINITION closed over `arguments`: the same members, with every mention of a
    /// type parameter replaced by the corresponding argument, so `Box<int>.Get()` returns `int`
    /// where `Box<T>.Get()` returns `T`.
    ///
    /// `None` when the argument count does not match the declared parameter count. **That is a
    /// refusal, never a partial substitution**, and it is the same rule
    /// `lamella_aot::generics::TypeArg::substitute` follows for a parameter number it cannot
    /// close: a member left half-substituted is a signature that reads as ordinary and means
    /// something else. `resolve_type` reports CS0305 before it gets here, so this is the structural
    /// guard behind that diagnostic rather than a second one.
    ///
    /// **THE TYPE'S OWN `name` IS THE DEFINITION'S, DELIBERATELY.** Naming an instantiation is
    /// the canonical spelling's job, `lamella_aot::generics::TypeArg::spell` is the only
    /// implementation of it, and it is a frozen wire value -- a second spelling that agreed
    /// today and diverged on the first nested argument would give a baker-lowered and a
    /// device-instantiated `List<int>` different names, which is the cast hole the generics
    /// identity rule exists to close. This carries the members and leaves the name alone.
    #[must_use]
    pub fn instantiate(&self, arguments: &[TypeSymbol]) -> Option<TypeInfo> {
        if arguments.len() != self.type_parameters.len() {
            return None;
        }
        let close = |ty: &TypeSymbol| substitute(ty, &self.type_parameters, arguments);
        let mut closed = self.clone();
        closed.type_parameters.clear();
        for field in &mut closed.fields {
            field.ty = close(&field.ty);
        }
        for ty in &mut closed.hidden_instance_field_types {
            *ty = close(ty);
        }
        for property in &mut closed.properties {
            property.ty = close(&property.ty);
            property.explicit_interface = property.explicit_interface.as_ref()
                .map(|interface| close(interface));
        }
        for event in &mut closed.events {
            event.ty = close(&event.ty);
            event.explicit_interface = event.explicit_interface.as_ref().map(close);
        }
        for method in closed
            .methods
            .iter_mut()
            .chain(closed.constructors.iter_mut())
            .chain(&mut closed.hidden_parameter_overloads)
        {
            method.return_type = close(&method.return_type);
            method.explicit_interface = method.explicit_interface.as_ref()
                .map(|interface| close(interface));
            let parameters: Vec<_> = method.parameters.iter().map(close).collect();
            if parameters != method.parameters {
                let original = core::mem::replace(&mut method.parameters, parameters);
                method.uninstantiated_parameters = Some(OpenMethodParameters {
                    type_parameters: method.type_parameters.clone(),
                    parameters: method.parameters.clone(),
                    declaring_parameters: Some(original),
                });
            }
            for constraints in &mut method.type_parameter_constraints {
                for ty in &mut constraints.types {
                    *ty = close(ty);
                }
            }
        }
        closed.link_parameter_arrays(arguments);
        for base in &mut closed.bases {
            *base = close(base);
        }
        closed.base = closed.base.as_ref().map(|base| close(base));
        Some(closed)
    }

    pub(crate) fn push_conversion(&mut self, method: MethodSymbol) {
        self.conversion_methods.push(self.methods.len());
        self.methods.push(method);
    }

    /// The field with the given name declared directly on this type (no
    /// inheritance walk yet).
    #[must_use]
    pub fn find_field(&self, name: &str) -> Option<&FieldSymbol> {
        self.fields.iter().find(|field| &*field.name == name)
    }

    /// The field-like event with the given name declared directly on this type.
    #[must_use]
    pub fn find_event(&self, name: &str) -> Option<&EventSymbol> {
        self.events.iter().find(|event| &*event.name == name)
    }

    /// The ordinary property with the given name declared directly on this type.
    /// Explicit interface implementations are reached through their interface, not this name.
    #[must_use]
    pub fn find_property(&self, name: &str) -> Option<&PropertySymbol> {
        self.properties
            .iter()
            .find(|property| &*property.name == name && property.explicit_interface.is_none())
    }

    /// The methods with the given name -- the method group overload resolution
    /// chooses from (no inheritance walk yet).
    pub fn methods_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a MethodSymbol> {
        self.methods
            .iter()
            .filter(move |method| &*method.name == name)
    }

    /// The method or constructor this type DECLARES as `name`, with `type_parameter_count` type
    /// parameters of its own and the parameter list `parameters` -- each parameter's type as
    /// signature qualification left it. A constructor is `.ctor`, the name the declaration pass
    /// gives it.
    ///
    /// The member with that name, type-parameter count and parameter COUNT, when there is one; the
    /// types are compared only to tell OVERLOADS of one count apart. A delegate's `Invoke` and
    /// most members are found by the count alone, so a caller that qualified a parameter type in
    /// a slightly different scope still finds them.
    ///
    /// **`None` WHEN TWO MATCH, NOT THE FIRST.** Two members cannot share a whole signature in a
    /// valid program (CS0111), except the conversion operators, which C# overloads on their RETURN
    /// type; for those this declines rather than answer for the wrong one.
    ///
    /// What a member DECLARES is asked of it in two places -- the pass that folds its default
    /// arguments writes them here, and the emitter reads them back for the `Param` rows -- and both
    /// ask through this, so the two cannot disagree about which member they mean.
    #[must_use]
    pub fn declared_method(
        &self,
        name: &str,
        type_parameter_count: usize,
        parameters: &[TypeSymbol],
    ) -> Option<&MethodSymbol> {
        let index = self.declared_method_index(name, type_parameter_count, parameters)?;
        let members = if name == ".ctor" { &self.constructors } else { &self.methods };
        members.get(index)
    }

    /// [`Self::declared_method`], for the pass that writes what it declares.
    pub fn declared_method_mut(
        &mut self,
        name: &str,
        type_parameter_count: usize,
        parameters: &[TypeSymbol],
    ) -> Option<&mut MethodSymbol> {
        let index = self.declared_method_index(name, type_parameter_count, parameters)?;
        let members = if name == ".ctor" { &mut self.constructors } else { &mut self.methods };
        members.get_mut(index)
    }

    fn merge_readonly_members(&mut self, part: ReadOnlyMembers) {
        self.readonly.is_struct |= part.is_struct;
        self.readonly.bodies.extend(part.bodies);
        self.readonly.events.extend(part.events);
        let methods = self.methods.len();
        let properties = self.properties.len();
        self.readonly.methods.extend(part.methods.into_iter().map(|(i, m)| (methods + i, m)));
        self.readonly.properties.extend(part.properties.into_iter().map(|(i, m)| (properties + i, m)));
    }

    pub(crate) fn record_readonly_method(&mut self, member: ReadOnlyMember) {
        self.record_readonly_method_at(self.methods.len(), member);
    }

    pub(crate) fn record_readonly_method_at(&mut self, index: usize, member: ReadOnlyMember) {
        if member.receiver || member.result {
            self.readonly.methods.insert(index, member);
        }
    }

    pub(crate) fn record_readonly_property(&mut self, index: usize, getter: ReadOnlyMember, setter: bool) {
        // An imported property arrives one accessor at a time, in either order.
        if getter.receiver || getter.result {
            self.readonly.properties.entry(index).or_default().getter = getter;
        }
        if setter {
            self.readonly.properties.entry(index).or_default().setter = true;
        }
    }

    /// The `readonly` modifier applies to the whole struct after its parts
    /// are combined (ECMA-334 7th ed 15.2.7, Partial declarations, and
    /// 16.2.2, Struct modifiers).
    #[must_use]
    pub fn is_readonly_struct(&self) -> bool {
        self.readonly.is_struct
    }

    /// Looks up the receiver permission of one overload, independently
    /// of whether its return value is a read-only reference.
    #[must_use]
    pub fn declares_readonly_method(&self, name: &str, arity: usize, parameters: &[TypeSymbol]) -> bool {
        self.readonly_method(name, arity, parameters).receiver
    }

    pub(crate) fn readonly_method(
        &self, name: &str, arity: usize, parameters: &[TypeSymbol],
    ) -> ReadOnlyMember {
        if self.readonly.methods.is_empty() {
            return ReadOnlyMember::default();
        }
        if let Some(index) = self.declared_method_index(name, arity, parameters) {
            return self.readonly.methods.get(&index).copied().unwrap_or_default();
        }
        // Overloads whose parameters coincide once the declaring type is closed, such as
        // `this[T]` and `this[int]` on `Cell<int>`, answer together when they agree.
        let mut matching = self.methods.iter().enumerate()
            .filter(|(_, method)| {
                &*method.name == name && method.type_parameters.len() == arity && method.parameters == parameters
            })
            .map(|(index, _)| self.readonly.methods.get(&index).copied().unwrap_or_default());
        match matching.next() {
            Some(first) if matching.all(|member| member == first) => first,
            _ => ReadOnlyMember::default(),
        }
    }

    pub(crate) fn readonly_property(&self, name: &str) -> ReadOnlyProperty {
        self.readonly.properties.iter().find_map(|(&i, member)| {
            let property = &self.properties[i];
            (property.explicit_interface.is_none() && &*property.name == name).then_some(*member)
        }).unwrap_or_default()
    }

    pub(crate) fn declared_method_index(
        &self,
        name: &str,
        type_parameter_count: usize,
        parameters: &[TypeSymbol],
    ) -> Option<usize> {
        let members = if name == ".ctor" { &self.constructors } else { &self.methods };
        let unique = |candidates: Vec<usize>| match candidates.as_slice() {
            [index] => Some(*index),
            _ => None,
        };
        let same_shape: Vec<usize> = members
            .iter()
            .enumerate()
            .filter(|(_, method)| {
                &*method.name == name
                    && method.type_parameters.len() == type_parameter_count
                    && method.parameters.len() == parameters.len()
            })
            .map(|(index, _)| index)
            .collect();
        if same_shape.len() == 1 {
            return unique(same_shape);
        }
        unique(
            same_shape
                .into_iter()
                .filter(|index| members[*index].parameters == parameters)
                .collect(),
        )
    }
}

/// A source constant's namespace, declaring type, and member name.
pub(crate) type ConstantKey = (String, String, String);

/// An open declaration [`Model::matching_open_members`] found, with its declaring type's
/// parameters and whether it is a conversion operator.
pub(crate) struct OpenMethod<'a> {
    pub type_parameters: Vec<TypeParameterSymbol>,
    pub method: &'a MethodSymbol,
    pub is_conversion: bool,
}

pub(crate) fn merge_part_bases(bases: &mut Vec<TypeSymbol>, part: Vec<TypeSymbol>) {
    for base in part.into_iter().rev() {
        if !bases.contains(&base) {
            bases.insert(0, base);
        }
    }
}

/// The members contributed by one declaration to a merged type, in metadata declaration order.
#[derive(Debug, Clone)]
pub(crate) struct DeclaredMembers {
    pub fields: core::ops::Range<usize>,
    pub properties: core::ops::Range<usize>,
    pub events: core::ops::Range<usize>,
    pub methods: core::ops::Range<usize>,
    pub constructors: core::ops::Range<usize>,
}

impl DeclaredMembers {
    pub(crate) fn of(part: &TypeInfo, previous: Option<&TypeInfo>) -> Self {
        let range = |count: fn(&TypeInfo) -> usize| {
            let start = previous.map_or(0, count);
            start..start + count(part)
        };
        Self {
            fields: range(|info| info.fields.len()),
            properties: range(|info| info.properties.len()),
            events: range(|info| info.events.len()),
            methods: range(|info| info.methods.len()),
            constructors: range(|info| info.constructors.len() - usize::from(info.synthesized_constructor)),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SourcePart {
    pub members: DeclaredMembers,
    pub bases: Vec<TypeSymbol>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NestedTypeKind {
    kind: lamella_syntax::ast::TypeKind,
    is_record: bool,
}

impl NestedTypeKind {
    pub(crate) fn of(ty: &lamella_syntax::ast::TypeDecl) -> Self {
        Self { kind: ty.kind, is_record: ty.record.is_some() }
    }
}

/// The element type and checked size of a fixed-size buffer
/// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedBufferInfo {
    /// The type of each element, also used for the first field of the storage type.
    pub element: SpecialType,
    /// The number of elements in the buffer.
    pub length: u32,
    /// The number of bytes reserved for all the elements.
    pub byte_size: u32,
}

/// Every type in scope, keyed by namespace and name. The binder's reference world
/// for member lookup.
#[derive(Debug, Default, Clone)]
pub struct Model {
    /// A copy of the model shares its types with the original. `Arc::make_mut` gives a model a type of its
    /// own before it changes one, so a pass over all types first asks which of them it changes.
    ///
    /// `Arc` needs a target with an atomic compare-and-swap. Every target that this crate is built for has
    /// one, the hosts and WebAssembly. A target without it needs `Rc` here, and a compile on one thread.
    types: BTreeMap<(String, String), Arc<TypeInfo>>,
    entry_request: Option<Box<str>>,
    pub(crate) reference_roots: BTreeMap<Box<str>, crate::reference::ReferenceRoot>,
    /// Source constants without a value, keyed by namespace, declaring type, and
    /// member name. Constant resolution rebuilds this set for the current units.
    pub(crate) unresolved_constants: BTreeSet<ConstantKey>,
    /// Source constants whose initializers are invalid or depend on an invalid
    /// initializer. Unresolved cycles alone do not establish an initializer failure.
    pub(crate) failed_constants: BTreeSet<ConstantKey>,
    /// Resolved member dependencies of constants that have no value. The graph
    /// spans the compilation, including qualified references and source files.
    pub(crate) constant_dependencies: BTreeMap<ConstantKey, Vec<ConstantKey>>,
    /// Source declarations indexed by type, file and position. Each part binds its own names.
    pub(crate) source_parts: BTreeMap<(String, String), BTreeMap<(usize, u32), SourcePart>>,
    /// The constructor checks nested fields by the qualified name of each
    /// declaring struct, including events from every part of that struct.
    pub(crate) struct_events_without_fields: BTreeMap<String, BTreeSet<Box<str>>>,
    /// Instance fields initialized at their declarations, collected across
    /// all parts of each struct before binding its constructors.
    pub(crate) struct_field_initializers: BTreeMap<String, BTreeSet<Box<str>>>,
    /// The kinds declared partial under each full type name, a nested type's
    /// included. A single merged symbol cannot distinguish conflicting declarations.
    pub(crate) partial_kinds: BTreeMap<String, Vec<NestedTypeKind>>,
    /// The referenced System.Array and its bases. Each owner is filled in when its assembly loads.
    pub(crate) array_base_types: Vec<(TypeSymbol, Option<Box<str>>)>,
    /// Number of source units collected into this model.
    pub(crate) source_units: usize,
    /// Source methods whose constraints come from an overridden or explicitly implemented method.
    pub(crate) inherited_methods: BTreeMap<TypeParameterOwner, (String, String, usize)>,
    /// Number of referenced modules loaded into this model.
    pub(crate) references: usize,
    /// The dialect used by conversion queries, including those outside a binder.
    pub(crate) language_version: LanguageVersion,
    /// The compilation's `global using` directives, every unit's; see [`Model::global_usings`].
    global_usings: Vec<lamella_syntax::ast::UsingKind>,
    /// Each global using sees the extern directives in its own file.
    pub(crate) global_externs: BTreeMap<usize, Vec<lamella_syntax::ast::UsingKind>>,
    /// Every namespace the compilation's source declares, by its full name, whether or not a type
    /// is declared in it: `namespace Empty { }` makes `Empty` a namespace, as a type in it would.
    declared_namespaces: BTreeSet<String>,
    /// The two native integer declarations as seen by operator and member lookup.
    native_members: Option<Box<[Option<TypeInfo>; 2]>>,
    /// Definitions discovered while binding bodies, in the order needed for emission.
    generated: GeneratedTypes,
    /// Each buffer has its own nested storage type. Its definition identifies the
    /// same buffer for every construction of the enclosing type.
    pub(crate) fixed_buffers: BTreeMap<Box<[Box<str>]>, FixedBufferInfo>,
    /// Buffer attributes use the full name of the core library when its simple name matches.
    pub(crate) buffer_element_assembly: Option<(Box<str>, Box<str>)>,
    /// The types that the references name and none of them defines, by full name, each with the full
    /// name of the assembly that does. Empty where every assembly that they need is referenced.
    pub(crate) unreferenced_types: BTreeMap<Box<str>, Box<str>>,
    /// The `init` setters of the references that name another `IsExternalInit` than the setters of this
    /// program do, by assembly, type and setter, each with the assembly of the one that it names.
    pub(crate) init_markers: BTreeMap<(Box<str>, Box<str>, Box<str>), Box<str>>,
    /// The assembly whose `IsExternalInit` every other `init` setter of the references names.
    pub(crate) usual_init_marker: Option<Box<str>>,
    /// The simple names of the assemblies that a reference names as its friends, by the reference's own.
    pub(crate) friends: BTreeMap<Box<str>, Vec<Box<str>>>,
    /// The source context for caller information, in compilation order.
    pub(crate) caller_units: Vec<crate::bound::caller_info::CallerUnit>,
    pub(crate) partial_methods: crate::program::partial_methods::PartialMethods,
    /// Accessible definitions from different assemblies, keyed by namespace and metadata name.
    pub(crate) import_conflicts: BTreeMap<(String, String), crate::DiagnosticKind>,
    /// CS0281 names the reference that grants access. Each imported type
    /// carries only the simple assembly name used to look up that display name.
    pub(crate) friend_display_names: BTreeMap<Box<str>, Box<str>>,
}

/// The definitions shared by validation and each pass that writes the assembly.
pub type GeneratedTypes = Vec<GeneratedDefinition>;

/// A type whose declaration comes from an expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeneratedDefinition {
    /// The open class shared by anonymous objects with the same ordered names.
    Anonymous(AnonymousShape),
    /// The open signature of a function that requires its own delegate.
    Delegate(NaturalDelegate),
    /// The shared method that copies a delegate into a different runtime type.
    DelegateCopy,
}

/// The definition uses a slot for each property. Each creation supplies the types
/// for those slots (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousShape {
    /// The unqualified name without its arity.
    pub name: Box<str>,
    /// The property names in constructor order.
    pub properties: Box<[Box<str>]>,
}

fn anonymous_property(name: &str, ty: TypeSymbol) -> PropertySymbol {
    PropertySymbol {
        name: name.into(),
        ty,
        is_static: false,
        accessibility: Accessibility::Public,
        explicit_interface: None,
        is_virtual: false,
        is_abstract: false,
        is_override: false,
        is_sealed: false,
        has_getter: true,
        has_setter: false,
        is_init: false,
        getter_accessibility: None,
        setter_accessibility: None,
        is_required: false,
    }
}

fn anonymous_method(name: &str, result: SpecialType) -> MethodSymbol {
    let mut method = MethodSymbol {
        name: name.into(),
        return_type: TypeSymbol::Special(result),
        is_virtual: true,
        is_override: true,
        ..implicit_constructor()
    };
    if name == "Equals" {
        method.parameters.push(TypeSymbol::Special(SpecialType::Object));
        method.parameter_info.push(ParameterInfo::required("value".into(), ParameterMode::Value));
    }
    method
}

fn anonymous_type_info(shape: &AnonymousShape) -> TypeInfo {
    let name = metadata_type_name(&shape.name, shape.properties.len());
    let mut info = TypeInfo::new("", &name, TypeKind::Class);
    info.is_sealed = true;
    info.accessibility = Accessibility::Internal;
    info.base = Some(TypeSymbol::Special(SpecialType::Object));
    let mut constructor = implicit_constructor();
    let owner = TypeParameterOwner::SourceType(name.into());
    for (index, property) in shape.properties.iter().enumerate() {
        let parameter = TypeParameterSymbol {
            owner: owner.clone(),
            position: index as u32,
            name: alloc::format!("<{property}>j__TPar").into(),
        };
        info.properties.push(anonymous_property(property, parameter.as_type()));
        constructor.parameters.push(parameter.as_type());
        constructor.parameter_info.push(ParameterInfo::required(property.clone(), ParameterMode::Value));
        info.type_parameters.push(parameter);
        info.type_parameter_constraints.push(TypeParameterConstraints::default());
    }
    info.constructors.push(constructor);
    info.methods.push(anonymous_method("Equals", SpecialType::Boolean));
    info.methods.push(anonymous_method("GetHashCode", SpecialType::Int32));
    info.methods.push(anonymous_method("ToString", SpecialType::String));
    info
}

impl Model {
    /// The definitions to reserve before emitting any method that can use them.
    #[must_use]
    pub fn generated_types(&self) -> &[GeneratedDefinition] {
        &self.generated
    }

    /// Restore the declarations on a fresh model in their original order.
    pub fn install_generated_types(&mut self, definitions: &[GeneratedDefinition]) {
        for definition in definitions {
            match definition {
                GeneratedDefinition::Anonymous(shape) => self.insert(anonymous_type_info(shape)),
                GeneratedDefinition::Delegate(shape) => self.insert(shape.type_info()),
                // This class has no source-visible members.
                GeneratedDefinition::DelegateCopy => {}
            }
        }
        self.generated = definitions.to_vec();
    }

    pub(crate) fn require_delegate_copy(&mut self) {
        if !self.generated.contains(&GeneratedDefinition::DelegateCopy) {
            self.generated.push(GeneratedDefinition::DelegateCopy);
        }
    }

    pub(crate) fn intern_anonymous_type(
        &mut self,
        properties: Vec<Box<str>>,
        arguments: Vec<TypeSymbol>,
    ) -> TypeSymbol {
        let existing = self.generated.iter().find_map(|definition| match definition {
            GeneratedDefinition::Anonymous(shape) if shape.properties.as_ref() == properties => {
                Some(shape.name.clone())
            }
            _ => None,
        });
        let name = existing.unwrap_or_else(|| {
            let shape = AnonymousShape {
                name: alloc::format!("<>f__AnonymousType{}", self.generated.len()).into(),
                properties: properties.into_boxed_slice(),
            };
            let name = shape.name.clone();
            self.insert(anonymous_type_info(&shape));
            self.generated.push(GeneratedDefinition::Anonymous(shape));
            name
        });
        let definition = Box::new([name]);
        if arguments.is_empty() {
            TypeSymbol::Named(definition)
        } else {
            TypeSymbol::Instantiation { definition, arguments: arguments.into_boxed_slice().into() }
        }
    }
}

/// The IMPLICIT parameterless constructor (17.10.4): public, no parameters.
///
/// The same shape `declaration::constructor(&[], Public)` builds, written here because
/// [`TypeInfo::merge_part`] re-applies the rule after joining two parts and the declaration
/// collector is upstream of it.
fn implicit_constructor() -> MethodSymbol {
    MethodSymbol {
        is_accessor: false,
        is_operator: false,
        return_required_modifiers: Vec::new(),
        explicit_interface: None,
        name: ".ctor".into(),
        return_type: TypeSymbol::Special(SpecialType::Void),
        parameters: Vec::new(),
        parameter_info: Vec::new(),
        is_static: false,
        is_params: false,
        is_vararg: false,
        is_virtual: false,
        is_abstract: false,
        is_override: false,
        is_sealed: false,
        accessibility: Accessibility::Public,
        conditional: Vec::new(),
        sets_required_members: false,
        uninstantiated_parameters: None,
        type_parameters: Vec::new(),
        type_parameter_constraints: Vec::new(),
    }
}

impl Model {
    /// An empty model.
    #[must_use]
    pub fn new() -> Model {
        Model::default()
    }

    pub(crate) fn has_extern_alias(&self, alias: &str) -> bool {
        self.reference_roots.contains_key(alias)
    }

    /// The first component identifies a set of assemblies until lookup
    /// selects a type. Only the type's defining assembly determines its
    /// identity, even if several aliases make it visible.
    pub(crate) fn extern_namespace(namespace: &str) -> Option<(&str, &str)> {
        let (alias, suffix) = namespace.strip_prefix("<extern:")?.split_once('>')?;
        Some((alias, suffix.strip_prefix('.').unwrap_or(suffix)))
    }

    fn private_namespace<'a>(prefix: &'a str, path: &str) -> Cow<'a, str> {
        if path.is_empty() {
            Cow::Borrowed(prefix)
        } else {
            Cow::Owned(alloc::format!("{prefix}.{path}"))
        }
    }

    pub(crate) fn rooted_types<'a, 'b>(
        &'a self, namespace: &'b str, name: &'b str,
    ) -> impl Iterator<Item = &'a TypeInfo> + 'b where 'a: 'b {
        let (alias, path) = Self::extern_namespace(namespace).unwrap_or_default();
        self.reference_roots.get(alias).into_iter().flat_map(|root| &root.assemblies)
            .filter_map(move |(assembly, prefix)| {
                if let Some(prefix) = prefix
                    && let Some(info) = self.get(&Self::private_namespace(prefix, path), name)
                {
                    return Some(info);
                }
                // An assembly can have both an ordinary reference and an alias.
                // Other assemblies in its ordinary namespace do not share the alias.
                let info = self.get(path, name)?;
                (info.assembly.as_deref() == Some(assembly)).then_some(info)
            })
    }

    pub(crate) fn namespace_type(&self, namespace: &str, name: &str) -> Option<&TypeInfo> {
        if namespace.starts_with("<extern:") {
            self.rooted_types(namespace, name).next()
        } else {
            self.get(namespace, name)
        }
    }

    /// Only the assembly that supplies IntPtr can enable its numeric behavior
    /// (C# 11.0 proposal, Numeric IntPtr, Summary). Through C# 7.3 the integral
    /// types exclude both pointer structures (ECMA-334 2nd ed 11.1.4, Integral types).
    pub(crate) fn native_integer_mode(&self) -> bool {
        if self.language_version < LanguageVersion::CSharp8 {
            return false;
        }
        let Some(pointer) = self.get("System", "IntPtr") else { return false };
        let Some(features) = self.get("System.Runtime.CompilerServices", "RuntimeFeature") else {
            return false;
        };
        pointer.assembly == features.assembly
            && features.fields.iter().any(|field| &*field.name == "NumericIntPtr")
    }

    // An imported signature has no source spelling. Give it the same types
    // as a declaration in this compilation before comparing any signatures
    // (C# 11.0 proposal, Numeric IntPtr, 8.3.5 Simple types).
    pub(crate) fn configure_native_integers(&mut self) {
        let enabled = self.native_integer_mode();
        if enabled == self.native_members.is_some() {
            return;
        }
        for info in self.types.values_mut().filter(|info| info.is_external && info.names_native_integers) {
            crate::native_integer::project_native_members(Arc::make_mut(info), enabled);
        }
        self.native_members = enabled.then(|| {
            Box::new(["IntPtr", "UIntPtr"].map(|name| {
                let mut info = self.get("System", name)?.clone();
                info.methods.retain(|method| !method.is_operator);
                info.hidden_parameter_overloads.retain(|method| !method.is_operator);
                info.conversion_methods.clear();
                Some(info)
            }))
        });
    }

    fn native_member_view(&self, special: SpecialType) -> Option<&TypeInfo> {
        let index = usize::from(special == SpecialType::NUInt);
        self.native_members.as_ref()?[index].as_ref()
    }

    /// Returns the buffer layout for a field's storage type, including a storage
    /// type constructed with the enclosing type's arguments.
    #[must_use]
    pub fn fixed_buffer(&self, storage: &TypeSymbol) -> Option<FixedBufferInfo> {
        let definition = match storage {
            TypeSymbol::Named(parts) => parts,
            TypeSymbol::Instantiation { definition, .. } => definition,
            _ => return None,
        };
        self.fixed_buffers.get(definition).copied()
    }

    /// Returns the field's storage type and layout together. The signature needs
    /// the enclosing type arguments even though the layout is independent of them.
    #[must_use]
    pub fn buffer_info_for_field(
        &self,
        declaring: &TypeSymbol,
        name: &str,
    ) -> Option<(TypeSymbol, FixedBufferInfo)> {
        if self.fixed_buffers.is_empty() {
            return None;
        }
        let owner = self.get_by_symbol(declaring)?;
        let storage = &owner.find_field(name)?.ty;
        let layout = self.fixed_buffer(storage)?;
        Some((storage.clone(), layout))
    }

    /// Returns the element name for a buffer attribute. A referenced type includes
    /// its assembly name so a reader can resolve it (ECMA-335 1st ed II.22.3,
    /// Custom Attributes).
    #[must_use]
    pub fn buffer_element_name(&self, element: SpecialType) -> String {
        let (namespace, name) = element.full_name();
        let mut result = alloc::format!("{namespace}.{name}");
        if let Some(owner) = self.get(namespace, name).and_then(|ty| ty.assembly.as_deref()) {
            result.push_str(", ");
            match &self.buffer_element_assembly {
                Some((simple, full)) if &**simple == owner => result.push_str(full),
                _ => result.push_str(owner),
            }
        }
        result
    }

    /// Records the array's inherited interfaces as their references arrive, before source lookup
    /// can hide the array class or an interface in its inheritance graph.
    pub(crate) fn record_array_bases(&mut self, core_library: Option<&str>) {
        if let Some(core) = core_library {
            self.array_base_types.clear();
            if self.get("System", "Array").is_some_and(|array| array.assembly.as_deref() == Some(core)) {
                let array = TypeSymbol::Named(["System".into(), "Array".into()].into());
                self.array_base_types.push((array, None));
            }
        }
        let mut index = 0;
        while index < self.array_base_types.len() {
            let (ty, owner) = &self.array_base_types[index];
            if owner.is_none()
                && let Some(info) = self.get_by_symbol(ty)
                && let Some(owner) = info.assembly.clone()
            {
                let bases = info.bases.clone();
                self.array_base_types[index].1 = Some(owner);
                for base in bases {
                    if !self.array_base_types.iter().any(|(seen, _)| *seen == base) {
                        self.array_base_types.push((base, None));
                    }
                }
            }
            index += 1;
        }
    }

    /// The identity of a source constant that has no resolved value.
    /// Const declarations and enum members declare constants (ECMA-334 2nd ed
    /// 17.3 and 21.3; 4th ed 17.3 and 21.3). For recovery, this model retains that
    /// identity when an initializer is invalid.
    pub(crate) fn unresolved_constant(&self, declaring: &TypeSymbol, name: &str) -> Option<ConstantKey> {
        if self.unresolved_constants.is_empty() {
            return None;
        }
        let info = self.get_by_symbol(declaring)?;
        let key = (
            String::from(&*info.namespace),
            String::from(&*info.name),
            String::from(name),
        );
        self.unresolved_constants.contains(&key).then_some(key)
    }

    /// Records `directives`, one unit's `global using` directives (C# 10), as the compilation's.
    pub fn add_global_usings(&mut self, directives: &[lamella_syntax::ast::UsingDirective]) {
        self.global_usings
            .extend(directives.iter().map(|directive| directive.kind.clone()));
    }

    pub(crate) fn add_scoped_global_usings(&mut self, unit: &lamella_syntax::ast::CompilationUnit) {
        use lamella_syntax::ast::{UsingAliasTarget, UsingKind};
        if unit.global_usings.is_empty() {
            return;
        }
        let start = self.global_usings.len();
        self.add_global_usings(&unit.global_usings);
        for using in &unit.usings {
            if matches!(&using.kind, UsingKind::Alias { target: UsingAliasTarget::Extern(_), .. }) {
                for i in start..self.global_usings.len() {
                    self.global_externs.entry(i).or_default().push(using.kind.clone());
                }
            }
        }
    }

    /// The compilation's `global using` directives (C# 10), in the order their units were
    /// collected.
    ///
    /// **THEY TRAVEL WITH THE MODEL BECAUSE EVERY BINDER OF A COMPILATION IS BUILT FROM ONE** --
    /// the bind's, the emitter's, each declaration walk's -- and
    /// [`Binder::with_model`](crate::Binder::with_model) imports them beneath everything else. So
    /// a walk that applies one file's directives has no case to add for them, and a binder built
    /// from this model cannot be without them.
    #[must_use]
    pub fn global_usings(&self) -> &[lamella_syntax::ast::UsingKind] {
        &self.global_usings
    }

    /// Adds a type. When two imports share a name, prefer the visible definition.
    pub fn insert(&mut self, mut info: TypeInfo) {
        info.link_parameter_arrays(&[]);
        info.names_native_integers = crate::native_integer::names_native_integers(&mut info);
        let key = (String::from(&*info.namespace), String::from(&*info.name));
        self.source_parts.remove(&key);
        self.insert_visible_type(key, info);
    }

    /// Adds a type, MERGING it into an earlier declaration of the same name when either carries
    /// `partial` (17.1.4) -- the parts of one type, possibly in different files.
    ///
    /// **THE REPLACE ARM IS THE OLD BEHAVIOR AND HAS TO STAY**: an ordinary duplicate type is
    /// CS0101 and every model built before partial types existed replaced on collision. Merging
    /// one would change what an erroneous program's members resolve to, which is a diagnostic
    /// difference in programs this compiler already refuses.
    ///
    /// An EXTERNAL type is never merged into: a reference assembly's type and a source type of the
    /// same name are two types, and this compilation declares only one of them.
    pub fn insert_or_merge(&mut self, info: TypeInfo) {
        self.insert_type_part(info, None);
    }

    pub(crate) fn insert_type_part(&mut self, mut info: TypeInfo, origin: Option<(usize, u32)>) {
        info.link_parameter_arrays(&[]);
        info.names_native_integers = crate::native_integer::names_native_integers(&mut info);
        let key = (String::from(&*info.namespace), String::from(&*info.name));
        let previous = self.types.get_mut(&key).filter(|existing| {
            !existing.is_external && !info.is_external && (existing.is_partial || info.is_partial)
        }).map(Arc::make_mut);
        if let Some(origin) = origin {
            let part = SourcePart {
                members: DeclaredMembers::of(&info, previous.as_deref()),
                bases: info.bases.clone(),
            };
            let parts = self.source_parts.entry(key.clone()).or_default();
            if previous.is_none() {
                parts.clear();
            }
            parts.insert(origin, part);
        } else if previous.is_none() {
            self.source_parts.remove(&key);
        }
        if let Some(previous) = previous {
            previous.merge_part(info);
        } else {
            self.types.insert(key, Arc::new(info));
        }
    }

    /// The type with the given namespace and name, if present.
    #[must_use]
    pub fn get(&self, namespace: &str, name: &str) -> Option<&TypeInfo> {
        self.types
            .get(&(String::from(namespace), String::from(name)))
            .map(Arc::as_ref)
    }

    /// Namespace and type name form the map key. A static import
    /// restricts the range to the named class (ECMA-334 6th ed 13.5.4,
    /// Using static directives).
    pub(crate) fn extension_containers<'a>(
        &'a self,
        namespace: &'a str,
        class: Option<&'a str>,
    ) -> impl Iterator<Item = &'a TypeInfo> {
        // An assembly under an alias can also be an ordinary reference.
        // Only its conflicting names need private keys in that case.
        let external = Self::extern_namespace(namespace);
        let root = external.and_then(|(alias, _)| self.reference_roots.get(alias));
        let path = external.map_or(namespace, |(_, path)| path);
        let private = root.into_iter()
            .flat_map(|root| root.assemblies.values().flatten())
            .map(move |prefix| Self::private_namespace(prefix, path));
        core::iter::once(Cow::Borrowed(path)).chain(private)
            .flat_map(move |scope| {
                self.types
                    .range((String::from(scope.as_ref()), String::from(class.unwrap_or_default()))..)
                    .take_while(move |((ns, name), _)| {
                        ns == scope.as_ref() && class.is_none_or(|target| name == target)
                    })
            })
            .map(|(_, info)| &**info)
            .filter(move |info| {
                info.kind == TypeKind::Class && info.enclosing.is_none() && info.type_parameters.is_empty()
                    && (external.is_none() || root.is_some_and(|root| {
                        info.assembly.as_ref().is_some_and(|a| root.assemblies.contains_key(a))
                    }))
            })
    }

    /// The type with the given namespace and name, mutably, if present. Used by the constant
    /// resolution pass to fill a field's folded value once the whole model is collected.
    pub fn get_mut(&mut self, namespace: &str, name: &str) -> Option<&mut TypeInfo> {
        self.types
            .get_mut(&(String::from(namespace), String::from(name)))
            .map(Arc::make_mut)
    }

    /// Every type in the model, mutably. Used by the constant resolution pass for the step that
    /// applies to all of them rather than to one it can name.
    pub fn types_mut(&mut self) -> impl Iterator<Item = &mut TypeInfo> {
        self.types.values_mut().map(Arc::make_mut)
    }

    /// Stores the driver's choice before the diagnostic and emission passes copy the model.
    pub fn set_entry_request(&mut self, name: Option<&str>) {
        self.entry_request = name.map(Box::from);
    }

    /// The qualified type name supplied with `/main`, if any.
    #[must_use]
    pub fn entry_request(&self) -> Option<&str> {
        self.entry_request.as_deref()
    }

    /// Checks the full name, including every enclosing type. Without a selection
    /// the binder and the emitter consider methods in all source types.
    #[must_use]
    pub fn entry_type_matches(&self, owner: &TypeSymbol) -> bool {
        self.entry_request().is_none_or(|name| match owner {
            TypeSymbol::Named(parts) => name.split('.').eq(parts.iter().map(Box::as_ref)),
            TypeSymbol::Special(ty) => {
                let (namespace, simple) = ty.full_name();
                name.rsplit_once('.') == Some((namespace, simple))
            }
            _ => false,
        })
    }

    /// Finds the resolved Main declarations from a single source part in their
    /// original order, so diagnostics can point to the corresponding identifiers.
    /// The definition of a partial method is the one of its two declarations that
    /// stands here, with what the implementation says beside it.
    pub(crate) fn entry_point_candidates(
        &self,
        namespace: &str,
        name: &str,
        unit: usize,
        start: u32,
    ) -> impl Iterator<Item = (&MethodSymbol, Option<crate::program::partial_methods::PartialBody>)> {
        let key = (String::from(namespace), String::from(name));
        let part = self.source_parts.get(&key).and_then(|parts| parts.get(&(unit, start)));
        let range = part.map_or(0..0, |part| part.members.methods.clone());
        self.types.get(&key).into_iter().flat_map(move |info| {
            let methods = info.methods.get(range.clone()).unwrap_or_default();
            (range.start..).zip(methods).filter(|(_, method)| &*method.name == "Main")
                .map(|(index, method)| (method, self.partial_methods.body(info, index)))
        })
    }

    /// The type a [`TypeSymbol`] refers to, if present. A predefined type resolves
    /// to its `System.<Name>` reference type; array and error types have none.
    ///
    /// A constructed type owns the signatures obtained by substituting its arguments.
    /// Other lookups borrow the stored declaration.
    #[must_use]
    pub fn get_by_symbol(&self, ty: &TypeSymbol) -> Option<Cow<'_, TypeInfo>> {
        match ty {
            TypeSymbol::Parameter(_) => None,
            TypeSymbol::Named(parts) => {
                let (namespace, name) = split_named(parts);
                self.get(&namespace, name).map(Cow::Borrowed)
            }
            TypeSymbol::Special(SpecialType::Null) => None,
            TypeSymbol::Special(special @ (SpecialType::NInt | SpecialType::NUInt)) => {
                self.native_member_view(*special).map(Cow::Borrowed)
            }
            TypeSymbol::Special(special) => {
                let (namespace, name) = special.full_name();
                self.get(namespace, name).map(Cow::Borrowed)
            }
            TypeSymbol::Instantiation {
                definition,
                arguments,
            } => {
                let (namespace, _) = split_named(definition);
                let definition = self.get(
                    &namespace,
                    &definition_metadata_name(definition, arguments.len()),
                )?;
                Some(Cow::Owned(definition.instantiate(arguments)?))
            }
            TypeSymbol::Array { .. }
            | TypeSymbol::Pointer(_)
            | TypeSymbol::ByRef(_)
            | TypeSymbol::Error => None,
        }
    }

    /// The bases that the declaration of `ty` lists, with the type arguments of `ty` in place of
    /// its type parameters: the `bases` that [`Model::get_by_symbol`] answers, without its members.
    pub(crate) fn listed_bases(&self, ty: &TypeSymbol) -> Vec<TypeSymbol> {
        let TypeSymbol::Instantiation { definition, arguments } = ty else {
            return self.get_by_symbol(ty).map_or_else(Vec::new, |info| info.bases.clone());
        };
        let (namespace, _) = split_named(definition);
        match self.get(&namespace, &definition_metadata_name(definition, arguments.len())) {
            Some(info) if info.type_parameters.len() == arguments.len() => info
                .bases
                .iter()
                .map(|base| substitute(base, &info.type_parameters, arguments))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// An enum's underlying integral type. Source declarations default to `int`
    /// when no base is written (ECMA-334 2nd ed 21.1; 4th ed 21.1).
    /// An imported enum's single instance field has its underlying type
    /// (ECMA-335 1st ed II.13.3; 4th ed II.14.3). This model reads `value__`
    /// when no underlying type is recorded and falls back to `int` if it is absent.
    /// Returns `None` for a type that is not an enum.
    pub(crate) fn enum_underlying(&self, ty: &TypeSymbol) -> Option<SpecialType> {
        let info = self.get_by_symbol(ty)?;
        if info.kind != TypeKind::Enum {
            return None;
        }
        Some(info.enum_underlying.unwrap_or_else(|| {
            match info.find_field("value__").map(|field| &field.ty) {
                Some(TypeSymbol::Special(special)) => *special,
                _ => SpecialType::Int32,
            }
        }))
    }

    /// `ty`'s base-class chain, `ty` itself first -- see [`BaseClassChain`].
    pub(crate) fn base_class_chain(&self, ty: &TypeSymbol) -> BaseClassChain<'_> {
        BaseClassChain {
            model: self,
            next: Some(ty.clone()),
            walked: Vec::new(),
            repeated: None,
        }
    }

    /// The open declaration an instantiation names, and the type-parameter names its ARGUMENTS
    /// bind to -- in order, so the two zip.
    ///
    /// **FOR A TYPE NESTED IN A GENERIC THOSE ARE NOT THE SAME LIST.** `Span<byte>.Enumerator`
    /// declares no type parameters of its own, yet the instantiation carries one argument: its
    /// members are written against `Span<T>`'s `T`, inherited from the ENCLOSING type. Comparing
    /// the nested type's own count against the argument count therefore refuses a perfectly
    /// ordinary type -- and refusing here is silent, because every caller reads `None` as "not
    /// reached through an instantiation" and falls back to the definition's open signature.
    ///
    pub(crate) fn open_declaration<'model>(
        &'model self,
        declaring: &TypeSymbol,
    ) -> Option<(&'model TypeInfo, Vec<TypeParameterSymbol>)> {
        let TypeSymbol::Instantiation {
            definition,
            arguments,
        } = declaring
        else {
            return None;
        };
        let (namespace, _) = split_named(definition);
        let open = self.get(
            &namespace,
            &definition_metadata_name(definition, arguments.len()),
        )?;
        let mut names = open.type_parameters.clone();
        let mut parts: &[Box<str>] = definition;
        while names.len() < arguments.len() {
            let (_, enclosing_parts) = parts.split_last()?;
            if enclosing_parts.is_empty() {
                return None;
            }
            let (enclosing_namespace, enclosing_name) = split_named(enclosing_parts);
            let enclosing = self.get(&enclosing_namespace, enclosing_name)?;
            let mut outer = enclosing.type_parameters.clone();
            outer.extend(names);
            names = outer;
            parts = enclosing_parts;
        }
        if names.len() != arguments.len() {
            return None;
        }
        Some((open, names))
    }

    /// Finds a nongeneric member's open declaration on a constructed type and returns it
    /// with the declaring type's parameters. For a generic method, use [`Self::open_member_with_arity`].
    ///
    /// **THE OPEN SIGNATURE CANNOT BE RECOVERED FROM THE CLOSED ONE**, which is the same reason
    /// `MethodInstantiation` exists one axis over: after substitution `Box<int>.Get()` reads
    /// `int Get()`, indistinguishable from an ordinary `int Get()` on a non-generic type.
    /// ECMA-335 4th ed II.23.2.1 wants the DEFINITION's signature on the `MemberRef`, so emission
    /// has to be handed what substitution consumed.
    ///
    /// **THE MEMBER IS IDENTIFIED BY SUBSTITUTING, NOT BY POSITION.** `TypeInfo::instantiate`
    /// clones member-for-member, so an index would work today and would break silently the first
    /// time anything filters or reorders that list -- and a wrong-but-plausible open signature is
    /// exactly the failure this whole area cannot see. Substituting each candidate and comparing
    /// against the parameters overload resolution actually chose asks the question in the same
    /// terms the answer was produced in.
    ///
    /// `None` for a non-instantiated type, for a definition not in the model, and for a member
    /// that does not match -- emission then refuses rather than writing a `!n` it guessed.
    #[must_use]
    pub fn open_member(
        &self,
        declaring: &TypeSymbol,
        name: &str,
        parameters: &[TypeSymbol],
    ) -> Option<(Vec<TypeParameterSymbol>, MethodSymbol)> {
        self.open_member_with_arity(declaring, name, 0, parameters)
    }

    /// Finds the open declaration for the selected method arity and substituted parameter types.
    #[must_use]
    pub fn open_member_with_arity(
        &self,
        declaring: &TypeSymbol,
        name: &str,
        method_arity: usize,
        parameters: &[TypeSymbol],
    ) -> Option<(Vec<TypeParameterSymbol>, MethodSymbol)> {
        let TypeSymbol::Instantiation { arguments, .. } = declaring else {
            return None;
        };
        let (open, type_parameters) = self.open_declaration(declaring)?;
        let candidates = if name == ".ctor" {
            &open.constructors
        } else {
            &open.methods
        };
        let member = candidates.iter().find(|candidate| {
            &*candidate.name == name
                && candidate.type_parameters.len() == method_arity
                && candidate.parameters.len() == parameters.len()
                && candidate
                    .parameters
                    .iter()
                    .zip(parameters)
                    .all(|(open_ty, closed)| substitute(open_ty, &type_parameters, arguments) == *closed)
        })?;
        Some((type_parameters, member.clone()))
    }

    /// The non-generic members of a constructed type's open declaration whose substituted
    /// parameter types are `parameters`, and whose substituted return type is `result` when one is
    /// given. Each comes with its declaring type's parameters and whether it is a conversion
    /// operator. Matched by substituting, as [`Self::open_member`] matches.
    pub(crate) fn matching_open_members<'a>(
        &'a self,
        declaring: &'a TypeSymbol,
        name: &'a str,
        parameters: &'a [TypeSymbol],
        result: Option<&'a TypeSymbol>,
    ) -> Option<impl Iterator<Item = OpenMethod<'a>> + 'a> {
        let TypeSymbol::Instantiation { arguments, .. } = declaring else {
            return None;
        };
        let (open, type_parameters) = self.open_declaration(declaring)?;
        let candidates = if name == ".ctor" {
            &open.constructors
        } else {
            &open.methods
        };
        Some(candidates.iter().enumerate().filter_map(move |(index, candidate)| {
            let close = |ty: &TypeSymbol| substitute(ty, &type_parameters, arguments);
            let matches = &*candidate.name == name
                && candidate.type_parameters.is_empty()
                && candidate.parameters.len() == parameters.len()
                && candidate.parameters.iter().zip(parameters).all(|(open_ty, closed)| close(open_ty) == *closed)
                && result.is_none_or(|ty| close(&candidate.return_type) == *ty);
            matches.then(|| OpenMethod {
                type_parameters: type_parameters.clone(),
                method: candidate,
                is_conversion: name != ".ctor" && open.conversion_methods.contains(&index),
            })
        }))
    }

    /// [`Model::open_member`] for a PROPERTY ACCESSOR, which is not in `methods` to be found.
    ///
    /// **A SOURCE-DECLARED PROPERTY CONTRIBUTES A `PropertySymbol` AND NO ACCESSOR METHODS**, so
    /// `open_member` searching `methods` for `get_Item` finds nothing and answers `None` -- which
    /// the caller reads as "not reached through an instantiation" and which silently drops back to
    /// naming the definition's open accessor. The accessor signature is DERIVED here instead: a
    /// getter takes nothing and returns the property's open type, a setter takes that type and
    /// returns void.
    ///
    /// `want_setter` picks which. Returns the definition's type-parameter names beside the open
    /// signature, exactly as [`Model::open_member`] does, so both feed one `TypeInstantiation`.
    #[must_use]
    pub fn open_property_accessor(
        &self,
        declaring: &TypeSymbol,
        property: &str,
        want_setter: bool,
    ) -> Option<(Vec<TypeParameterSymbol>, Vec<TypeSymbol>, TypeSymbol)> {
        let (open, type_parameters) = self.open_declaration(declaring)?;
        let declared = open.find_property(property)?;
        let open_ty = declared.ty.clone();
        Some(if want_setter {
            (
                type_parameters,
                alloc::vec![open_ty],
                TypeSymbol::Special(SpecialType::Void),
            )
        } else {
            (type_parameters, Vec::new(), open_ty)
        })
    }

    /// [`Model::open_member`] for an EVENT ACCESSOR, which a source-declared event does not put in
    /// `methods` either: `add_E` and `remove_E` take the event's type BEFORE substitution and
    /// return void. Returns the definition's type-parameter names beside that type, for an event
    /// reached through an instantiated generic type (`IB<int>`).
    #[must_use]
    pub fn open_event_accessor(
        &self,
        declaring: &TypeSymbol,
        event: &str,
    ) -> Option<(Vec<TypeParameterSymbol>, TypeSymbol)> {
        let (open, type_parameters) = self.open_declaration(declaring)?;
        let declared = open.find_event(event)?;
        Some((type_parameters, declared.ty.clone()))
    }

    /// [`Model::open_member`] for a FIELD: the definition's type-parameter names and the field's
    /// type BEFORE substitution, for a field reached through an instantiated generic type.
    ///
    /// A field has no overloads, so it is found by NAME alone -- there is nothing to disambiguate
    /// and no substitute-and-compare step. `None` for a non-instantiated type, and for a
    /// definition or field not in the model.
    #[must_use]
    pub fn open_field(
        &self,
        declaring: &TypeSymbol,
        name: &str,
    ) -> Option<(Vec<TypeParameterSymbol>, TypeSymbol)> {
        let (open, type_parameters) = self.open_declaration(declaring)?;
        let field = open.find_field(name)?;
        Some((type_parameters, field.ty.clone()))
    }

    /// Resolves each type's base *class* -- the first of its declared bases that is
    /// a class -- so member lookup can walk the inheritance chain. Run once after
    /// every type is inserted.
    pub fn link_bases(&mut self) {
        let links: Vec<((String, String), TypeSymbol)> = self
            .types
            .iter()
            .filter_map(|(key, info)| {
                let base = info.bases.iter().find_map(|base| self.resolve_class_base(base))?;
                // A type from a reference has its base already and stays shared with the model's other copies.
                (info.base.as_ref() != Some(&base)).then(|| (key.clone(), base))
            })
            .collect();
        for (key, base) in links {
            if let Some(info) = self.types.get_mut(&key).map(Arc::make_mut) {
                info.base = Some(base);
            }
        }
    }

    /// Promotes every non-public, non-nested, this-assembly type to `internal` -- the default
    /// accessibility of a top-level type (10.2.3). Collection derives accessibility from modifiers,
    /// which defaults to `private` (right for a nested member, wrong for a top-level type), so this
    /// corrects the default once every type's `enclosing` is known. Reference (external) types keep
    /// their metadata accessibility, and an explicitly `public` type is left alone.
    pub fn default_toplevel_types_to_internal(&mut self) {
        for info in self.types.values_mut() {
            if !info.is_external
                && info.enclosing.is_none()
                && info.accessibility != Accessibility::Public
            {
                Arc::make_mut(info).accessibility = Accessibility::Internal;
            }
        }
    }

    /// Resolves a written base to the symbol of a model type of `kind`: by exact match,
    /// else (for an unqualified base such as a `using`-imported `Exception` or
    /// `IEnumerator`) by a unique simple-name match across namespaces. `None` if no such
    /// type exists, or the simple name is ambiguous -- base names are not yet resolved
    /// through `using` directives, so this stands in for that for a BCL base.
    fn resolve_base_of_kind(&self, base: &TypeSymbol, kind: TypeKind) -> Option<TypeSymbol> {
        self.resolve_base_matching(base, |info| info.kind == kind)
    }

    /// Resolves a written base to a type in the model that satisfies `wanted`.
    ///
    /// **THE PREDICATE IS A PARAMETER BECAUSE THE QUESTION IS NOT ALWAYS ABOUT KIND.** The
    /// kind-filtered forms below answer "which class / struct / interface is this", but CS0509 asks
    /// about SEALEDNESS, and asking it through a kind filter is how `class D : SomeEnum { }` came to
    /// have no candidate at all: an enum base is neither a class nor a struct, so the lookup
    /// returned nothing and the rule never ran on a type that is sealed in every sense the language
    /// has. A delegate base was invisible the same way.
    fn resolve_base_matching(
        &self,
        base: &TypeSymbol,
        wanted: impl Fn(&TypeInfo) -> bool,
    ) -> Option<TypeSymbol> {
        if let Some(info) = self.get_by_symbol(base) {
            return wanted(&info).then(|| base.clone());
        }
        let TypeSymbol::Named(parts) = base else {
            return None;
        };
        if parts.len() != 1 {
            return None;
        }
        let simple = &*parts[0];
        let mut found: Option<TypeSymbol> = None;
        for ((namespace, name), info) in &self.types {
            if &**name == simple && !crate::reference::is_scoped_namespace(namespace) && wanted(info) {
                if found.is_some() {
                    return None;
                }
                found = Some(symbol_from_key(namespace, name));
            }
        }
        found
    }

    /// Resolves a written base to a class in the model -- the inheritance-chain base.
    pub fn resolve_class_base(&self, base: &TypeSymbol) -> Option<TypeSymbol> {
        self.resolve_base_of_kind(base, TypeKind::Class)
    }

    /// Whether `from`, a type of a library, reaches the `internal` members of `owner`, a type of a library.
    pub(crate) fn library_reaches_internals(&self, from: &TypeInfo, owner: &TypeInfo) -> bool {
        let (Some(from), Some(owner)) = (from.assembly.as_deref(), owner.assembly.as_deref()) else {
            return false;
        };
        from.eq_ignore_ascii_case(owner)
            || self.friends.get(owner).is_some_and(|friends| friends.iter().any(|friend| friend.eq_ignore_ascii_case(from)))
    }

    /// The assembly whose `IsExternalInit` the signature of `setter` names, a setter of `owner`, where it is
    /// another than the one that this program's own setters name. A setter that overrides one of a library
    /// has the modifiers of that one, because the CLI compares them with the rest of the signature (ECMA-335
    /// 1st ed II.7.1.1, modreq and modopt).
    #[must_use]
    pub fn init_marker_library(&self, owner: &TypeSymbol, setter: &str) -> Option<&str> {
        // A program that declares the type itself names its own, and each setter of a library another.
        let (namespace, name) = crate::reference::INIT_MARKER;
        let usual = self.usual_init_marker.as_deref()
            .filter(|_| self.get(namespace, name).is_some_and(|marker| !marker.is_external));
        if self.init_markers.is_empty() && usual.is_none() {
            return None;
        }
        let property = setter.strip_prefix("set_")?;
        for (_, info) in self.base_class_chain(owner).resolved() {
            let overrides = info.properties.iter()
                .find(|p| &*p.name == property && p.explicit_interface.is_none())
                .map(|p| p.is_override)
                .or_else(|| {
                    info.methods_named(setter).find(|m| m.explicit_interface.is_none()).map(|m| m.is_override)
                });
            let Some(overrides) = overrides else { continue };
            if info.is_external {
                let namespace = crate::reference::unscoped_namespace(&info.namespace).unwrap_or(&info.namespace);
                let name = crate::declaration::qualified_type_name(namespace, &info.name);
                let key: (Box<str>, Box<str>, Box<str>) = (info.assembly.clone()?, name.into(), setter.into());
                return self.init_markers.get(&key).map(|library| &**library).or(usual);
            }
            if !overrides {
                return None;
            }
        }
        None
    }

    /// Makes the `IsExternalInit` of `assembly` the one that this program's own setters name, unless the
    /// program declares the type itself.
    pub(crate) fn take_init_marker_from(&mut self, namespace: &str, name: &str, assembly: &str) {
        self.usual_init_marker = Some(assembly.into());
        if let Some(info) = self.types.get_mut(&(String::from(namespace), String::from(name))).map(Arc::make_mut) {
            info.assembly = Some(assembly.into());
            info.accessibility = Accessibility::Public;
        }
    }

    /// Whether `class` is a class of a library that lists `interface`, itself or through an interface that
    /// extends it. Such a class implements every member of the interface, with a public member or with an
    /// explicit implementation, which its metadata keeps private. A class that derives from it and lists the
    /// interface again takes over what it does not implement itself (ECMA-334 4th ed 20.4.4, Interface
    /// re-implementation).
    #[must_use]
    pub fn library_class_implements(&self, class: &TypeSymbol, interface: &TypeSymbol) -> bool {
        let Some(info) = self.get_by_symbol(class) else { return false };
        if !info.is_external || info.kind != TypeKind::Class {
            return false;
        }
        let listed = |bases: &[TypeSymbol]| -> Vec<TypeSymbol> {
            bases.iter().filter_map(|base| self.resolve_interface_base(base)).collect()
        };
        let mut pending = listed(&info.bases);
        let mut seen: Vec<TypeSymbol> = Vec::new();
        while let Some(next) = pending.pop() {
            if next == *interface {
                return true;
            }
            if seen.contains(&next) {
                continue;
            }
            if let Some(extended) = self.get_by_symbol(&next) {
                pending.extend(listed(&extended.bases));
            }
            seen.push(next);
        }
        false
    }

    /// Resolves a written base to an interface in the model -- the `InterfaceImpl` source
    /// for a class that implements an interface, named qualified or (via `using`) not.
    pub fn resolve_interface_base(&self, base: &TypeSymbol) -> Option<TypeSymbol> {
        self.resolve_base_of_kind(base, TypeKind::Interface)
    }

    /// Whether `namespace` is a declared namespace -- some type lives in it or in a
    /// namespace nested under it, or the source declares it or one nested under it.
    #[must_use]
    pub fn is_namespace(&self, namespace: &str) -> bool {
        if let Some((alias, path)) = Self::extern_namespace(namespace) {
            return path.is_empty() || self.reference_roots.get(alias).is_some_and(|root| {
                self.types.values().any(|info| {
                    if info.enclosing.is_some() {
                        return false;
                    }
                    if !info.assembly.as_ref().is_some_and(|a| root.assemblies.contains_key(a)) {
                        return false;
                    }
                    let declared = crate::reference::unscoped_namespace(&info.namespace)
                        .unwrap_or(&info.namespace);
                    declared == path || declared.strip_prefix(path).is_some_and(|s| s.starts_with('.'))
                })
            });
        }
        let within = |declared: &str| {
            declared == namespace
                || declared
                    .strip_prefix(namespace)
                    .is_some_and(|rest| rest.starts_with('.'))
        };
        self.types.keys().any(|(type_namespace, _)| within(type_namespace))
            || self.declared_namespaces.iter().any(|declared| within(declared))
    }

    /// Whether `namespace` is a declared namespace although a type has that name too. The nested
    /// types of a type are filed under its name, and for them [`Model::is_namespace`] says yes.
    pub(crate) fn is_namespace_beside_a_type(&self, namespace: &str) -> bool {
        let within = |declared: &str| {
            declared.strip_prefix(namespace).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        self.declared_namespaces.iter().any(|declared| within(declared))
            || self.types.iter().any(|((declared, _), info)| info.enclosing.is_none() && within(declared))
    }

    // One assembly can supply a namespace through several aliases
    // (ECMA-334 4th ed 16.3, Extern alias directives). For the repeated
    // import warning, compare that namespace by assembly and path. When
    // several assemblies contribute, the root also matters.
    pub(crate) fn namespace_import_key(&self, namespace: &str) -> (Option<Box<str>>, String) {
        let by_root = || (None, String::from(namespace));
        if self.reference_roots.is_empty() {
            return by_root();
        }
        let (root, path) = match Self::extern_namespace(namespace) {
            Some((alias, path)) => (self.reference_roots.get(alias), path),
            None if self.source_declares_namespace(namespace.into()) => return by_root(),
            None => (None, namespace),
        };
        let mut owner = None;
        for info in self.types.values().filter(|info| info.enclosing.is_none()) {
            let Some(assembly) = info.assembly.as_deref() else { continue };
            let scoped = crate::reference::unscoped_namespace(&info.namespace);
            if let Some(root) = root {
                if !root.assemblies.contains_key(assembly) {
                    continue;
                }
            } else if scoped.is_some() {
                continue;
            }
            let declared = scoped.unwrap_or(&info.namespace);
            if declared == path || declared.strip_prefix(path).is_some_and(|s| s.starts_with('.')) {
                if owner.is_some_and(|prior| prior != assembly) {
                    return by_root();
                }
                owner = Some(assembly);
            }
        }
        match owner {
            Some(assembly) => (Some(assembly.into()), path.into()),
            None => by_root(),
        }
    }

    /// Whether the source declares this namespace, including as a parent in a dotted declaration.
    pub(crate) fn source_declares_namespace(&self, mut name: String) -> bool {
        if self.declared_namespaces.contains(&name) {
            return true;
        }
        name.push('.');
        let bounds = (core::ops::Bound::Included(name.as_str()), core::ops::Bound::Unbounded);
        self.declared_namespaces
            .range::<str, _>(bounds)
            .next()
            .is_some_and(|declared| declared.starts_with(&name))
    }

    /// Records that the source declares the namespace `namespace`, named in full.
    pub fn declare_namespace(&mut self, namespace: &str) {
        if !self.declared_namespaces.contains(namespace) {
            self.declared_namespaces.insert(String::from(namespace));
        }
    }

    /// The existence-only [`TypeTable`] for plain type-name resolution.
    #[must_use]
    pub fn type_table(&self) -> TypeTable {
        let mut table = TypeTable::new();
        for ((namespace, name), info) in &self.types {
            let names = info.type_parameters.iter().map(|parameter| parameter.name.clone()).collect();
            table.insert_generic(namespace, name, names);
        }
        table
    }

    /// Finds the constraints of a source parameter after its scope closes.
    /// A method and its declaring type can each have a parameter named T.
    /// Match the declaration and position (ECMA-334 4th ed 25.1.1, Type parameters).
    #[must_use]
    pub fn source_parameter_constraints(
        &self, parameter: &TypeParameterSymbol,
    ) -> Option<&TypeParameterConstraints> {
        let index = parameter.position as usize;
        self.source_parts.keys().find_map(|key| {
            let ty = self.types.get(key)?;
            if parameter.owner.is_method() {
                ty.methods.iter().find(|m| m.type_parameters.get(index) == Some(parameter))?
                    .constraints_on(index)
            } else if ty.type_parameters.get(index) == Some(parameter) {
                ty.constraints_on(index)
            } else {
                None
            }
        })
    }

    /// Every declared type's simple name (with duplicates across namespaces), for
    /// type-name completion. The caller filters/dedups.
    pub fn type_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.types.keys().map(|(_, name)| name.as_ref())
    }

    /// Every declared type's `(namespace, simple name)`, for namespace-aware completion
    /// (`System.` -> the types and child namespaces under `System`). The caller filters
    /// and dedups.
    pub fn type_keys(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.types
            .keys()
            .map(|(namespace, name)| (namespace.as_ref(), name.as_ref()))
    }

    /// Returns the simple names declared directly inside this source type.
    /// All parts contribute nested types. A collision with a non-type member
    /// depends only on the name (ECMA-334 4th ed 17.2, Class members).
    pub(crate) fn source_nested_type_names(&self, enclosing: &str) -> BTreeSet<Box<str>> {
        self.types
            .range((String::from(enclosing), String::new())..)
            .take_while(|((scope, _), _)| scope == enclosing)
            .filter(|(_, ty)| !ty.is_external && ty.enclosing.as_deref() == Some(enclosing))
            .map(|((_, name), _)| unmangled_type_name(name))
            .collect()
    }

    /// The type `(namespace, name)`, mutably -- for the signature-qualification pass, which
    /// computes a declaration's qualified signature types under its own scope and writes them
    /// back. `None` if the model holds no such type.
    pub(crate) fn info_mut(&mut self, namespace: &str, name: &str) -> Option<&mut TypeInfo> {
        self.types
            .get_mut(&(String::from(namespace), String::from(name)))
            .map(Arc::make_mut)
    }

    /// Marks the type `(namespace, name)` as nested in `enclosing` (its full name).
    pub fn set_enclosing(&mut self, namespace: &str, name: &str, enclosing: &str) {
        if let Some(info) = self
            .types
            .get_mut(&(String::from(namespace), String::from(name)))
        {
            Arc::make_mut(info).enclosing = Some(enclosing.into());
        }
    }

    /// Gives every NESTED type the type parameters of the types it is nested in, ahead of its own.
    ///
    /// **A NESTED TYPE HAS THE TYPE PARAMETERS OF EVERY TYPE IT IS NESTED IN (ECMA-335 II.9.2).**
    /// `Cursor` inside `Box<T>` is a generic type of arity 1 whose parameter is `T`, and a
    /// `Pair<U>` inside it has two, `T` then `U` -- enclosing first, its own after, which is the
    /// order the GenericParam rows are numbered in and therefore the order every `!n` in a
    /// signature counts from.
    ///
    /// A type READ from metadata already arrives this way, its GenericParam rows carrying the
    /// redeclared parameters, so without this the two halves of the model disagree about one
    /// language rule: an imported `List<T>.Enumerator` had a parameter and a declared
    /// `Box<T>.Cursor` had none.
    ///
    /// **A POST-PASS, NOT A STEP OF COLLECTION, BECAUSE COLLECTION ORDER CANNOT SUPPLY IT.** A
    /// nested type is inserted -- and its own nested types with it -- before its enclosing type is
    /// marked as enclosing anything, so a type two deep read its parent's parameters while the
    /// parent still had none. Measured: `Box<T>.Ring.Hub` came out at arity 0 while the emitter
    /// gave it 1, and the two disagreeing halves produced an image that failed to verify.
    ///
    /// **IDEMPOTENT, AND DELIBERATELY SO**: it is called once per collected compilation and a
    /// model may be collected into more than once. Each type's OWN parameters are the last
    /// `mangled_arity(name)` of its current list (II.10.7.2 -- the name carries the arity the type
    /// introduces itself), so the answer is rebuilt from the nesting structure rather than
    /// accumulated, and a second call reproduces the first one's result.
    ///
    /// EXTERNAL types are left alone: one read from metadata already arrives with its GenericParam
    /// rows carrying the redeclared parameters, and its enclosing type may not be in the model at
    /// all -- rebuilding its list from a chain that cannot be walked would TRUNCATE it.
    pub fn link_nested_type_parameters(&mut self) {
        fn own(info: &TypeInfo) -> Vec<TypeParameterSymbol> {
            let arity = mangled_arity(&info.name);
            let start = info.type_parameters.len().saturating_sub(arity);
            info.type_parameters[start..].to_vec()
        }
        fn own_constraints(info: &TypeInfo) -> Vec<TypeParameterConstraints> {
            let arity = mangled_arity(&info.name);
            let start = info.type_parameter_constraints.len().saturating_sub(arity);
            let mut own = info.type_parameter_constraints[start..].to_vec();
            own.resize(arity, TypeParameterConstraints::default());
            own
        }
        let mut rebuilt: Vec<(
            (String, String),
            Vec<TypeParameterSymbol>,
            Vec<TypeParameterConstraints>,
        )> = Vec::new();
        for (key, info) in &self.types {
            if info.is_external || info.enclosing.is_none() {
                continue;
            }
            let mut chain: Vec<TypeParameterSymbol> = Vec::new();
            let mut enclosing = info.enclosing.clone();
            let mut seen: Vec<Box<str>> = Vec::new();
            while let Some(full) = enclosing {
                if seen.contains(&full) {
                    break;
                }
                seen.push(full.clone());
                let (namespace, name) = match full.rsplit_once('.') {
                    Some((namespace, name)) => (namespace, name),
                    None => ("", &*full),
                };
                let Some(outer) = self
                    .types
                    .get(&(String::from(namespace), String::from(name)))
                else {
                    break;
                };
                let mut outward = own(outer);
                outward.extend(chain);
                chain = outward;
                enclosing = outer.enclosing.clone();
            }
            let inherited = chain.len();
            let mut parameters = chain;
            parameters.extend(own(info));
            let current = &info.type_parameter_constraints;
            let mut constraints: Vec<TypeParameterConstraints> =
                if current.len() == inherited + mangled_arity(&info.name) {
                    current[..inherited].to_vec()
                } else {
                    alloc::vec![TypeParameterConstraints::default(); inherited]
                };
            constraints.extend(own_constraints(info));
            if parameters != info.type_parameters || constraints != info.type_parameter_constraints {
                rebuilt.push((key.clone(), parameters, constraints));
            }
        }
        for (key, parameters, constraints) in rebuilt {
            if let Some(info) = self.types.get_mut(&key).map(Arc::make_mut) {
                info.type_parameters = parameters;
                info.type_parameter_constraints = constraints;
            }
        }
    }


    /// The symbol of the model type with the given simple name, when exactly one matches
    /// (a stand-in for `using`-directive resolution -- used by completion to resolve a
    /// bare type name like `Console`). `None` if absent or ambiguous.
    #[must_use]
    pub fn type_with_simple_name(&self, name: &str) -> Option<TypeSymbol> {
        let mut found: Option<TypeSymbol> = None;
        for (namespace, type_name) in self.types.keys() {
            if &**type_name == name && !crate::reference::is_scoped_namespace(namespace) {
                if found.is_some() {
                    return None;
                }
                found = Some(symbol_from_key(namespace, type_name));
            }
        }
        found
    }

    /// The unambiguous simple-name -> full-symbol canon over every known type (references plus
    /// source). A BELT for consumers with no scope in reach (the emitter's token table keeps
    /// one): symbols formed through the scoped qualification pass arrive fully qualified and
    /// pass through it unchanged, and a name declared in two namespaces maps to `None` -- this
    /// map cannot be the DECIDER, because world-uniqueness answers the wrong type the moment
    /// scope and the world disagree. See [`SignatureCanon`].
    #[must_use]
    pub fn signature_canon(&self) -> SignatureCanon {
        let mut map: BTreeMap<String, Option<TypeSymbol>> = BTreeMap::new();
        for (namespace, type_name) in self.types.keys() {
            if crate::reference::is_scoped_namespace(namespace) {
                continue;
            }
            match map.get_mut(type_name.as_str()) {
                Some(slot) => *slot = None,
                None => {
                    map.insert(type_name.clone(), Some(symbol_from_key(namespace, type_name)));
                }
            }
        }
        SignatureCanon { map }
    }
}

/// A type's base-class chain, most derived first: the type itself, its direct base class, that
/// class's base, and on to the root -- `class C : B { }` walks `C`, `B`, `System.Object`. Made by
/// [`Model::base_class_chain`].
///
/// **EVERY WALK UP A CLASS CHAIN GOES THROUGH THIS ONE, BECAUSE A CHAIN CAN BE CIRCULAR.**
/// `class A : B { }` beside `class B : A { }` is CS0146, but that diagnostic belongs to one pass,
/// and every other pass looks members up against the same model whether or not it has fired. The
/// walk ends at the first class it has already walked, so every caller terminates on every program;
/// [`BaseClassChain::returned_to_start`] is how the CS0146 check asks whether the cycle runs through
/// the class it began at.
///
///
/// Each [`BaseClassLink`] names its class as the chain reaches it -- a constructed base stays
/// constructed, its arguments substituted from the class below it (14.2.4.2) -- beside the class's
/// model entry. A class the model does not hold is the chain's last link, with no entry: nothing
/// records what it derives from.
#[derive(Debug, Clone)]
pub(crate) struct BaseClassChain<'model> {
    /// The model the chain is read from.
    model: &'model Model,
    /// The class the next step reaches; `None` once the chain has ended.
    next: Option<TypeSymbol>,
    /// The model rows walked so far, as `(namespace, name)`. A constructed class answers with its
    /// definition's row, whose name [`TypeInfo::instantiate`] leaves on the closed type.
    walked: Vec<(Box<str>, Box<str>)>,
    /// Where in `walked` the row the chain came back to sits, once it has come back to one.
    repeated: Option<usize>,
}

/// One class on a [`BaseClassChain`].
#[derive(Debug, Clone)]
pub(crate) struct BaseClassLink<'model> {
    /// The class as the chain reaches it.
    pub(crate) ty: TypeSymbol,
    /// The class's model entry, or `None` for a class the model does not hold, which ends the
    /// chain.
    pub(crate) info: Option<Cow<'model, TypeInfo>>,
}

impl<'model> BaseClassChain<'model> {
    /// Whether the chain ended at a class it had already walked -- a circular base -- rather than
    /// at the root or at a class the model does not hold. Meaningful once the walk has ended.
    pub(crate) fn is_circular(&self) -> bool {
        self.repeated.is_some()
    }

    /// Whether the chain came back to the class it started from, so that the class depends on
    /// itself through its own base: the condition CS0146 reports. A class whose chain only runs
    /// INTO a cycle further up is not part of that cycle, and csc does not report it. Meaningful
    /// once the walk has ended.
    pub(crate) fn returned_to_start(&self) -> bool {
        self.repeated == Some(0)
    }

    /// The classes the model holds, each beside its entry, up to the first class it does not hold.
    pub(crate) fn resolved(self) -> impl Iterator<Item = (TypeSymbol, Cow<'model, TypeInfo>)> {
        self.map_while(|link| Some((link.ty, link.info?)))
    }
}

impl<'model> Iterator for BaseClassChain<'model> {
    type Item = BaseClassLink<'model>;

    fn next(&mut self) -> Option<BaseClassLink<'model>> {
        let ty = self.next.take()?;
        let Some(info) = self.model.get_by_symbol(&ty) else {
            return Some(BaseClassLink { ty, info: None });
        };
        let row = self
            .walked
            .iter()
            .position(|(namespace, name)| *namespace == info.namespace && *name == info.name);
        if let Some(position) = row {
            self.repeated = Some(position);
            return None;
        }
        self.walked.push((info.namespace.clone(), info.name.clone()));
        self.next = info.base.clone();
        Some(BaseClassLink {
            ty,
            info: Some(info),
        })
    }
}

/// The unambiguous simple-name -> full-symbol map of [`Model::signature_canon`], so a single-part
/// named type can be canonicalized to its qualified form repeatedly without rebuilding the map.
/// An ambiguous name (declared in two namespaces) maps to `None` and is left for the use-site
/// resolver. The emit side ([`crate`] consumers) keeps one to canonicalize the syntax-derived
/// signature names it keys tokens and serializes signatures by, so they match the binder's
/// qualified symbols.
#[derive(Debug, Clone, Default)]
pub struct SignatureCanon {
    map: BTreeMap<String, Option<TypeSymbol>>,
}

impl SignatureCanon {
    /// Rewrites a single-part named type to its unambiguous qualified symbol, folds a
    /// `System` built-in to its special form -- so `System.String` written out and the
    /// `string` keyword are ONE type (4.1.4), whether the built-in comes from a reference
    /// or a corlib-style compilation's own source -- and recurses into arrays, pointers,
    /// and byrefs. Every other type (ambiguous, unknown) is returned unchanged.
    #[must_use]
    pub fn canonicalize(&self, ty: &TypeSymbol) -> TypeSymbol {
        match ty {
            TypeSymbol::Named(parts) => {
                let qualified = if parts.len() == 1 {
                    match self.map.get(parts[0].as_ref()) {
                        Some(Some(full)) => full.clone(),
                        _ => ty.clone(),
                    }
                } else {
                    ty.clone()
                };
                if let TypeSymbol::Named(qualified_parts) = &qualified {
                    if let [namespace, name] = &qualified_parts[..] {
                        if let Some(special) =
                            crate::reference::special_for_named(namespace, name)
                        {
                            return TypeSymbol::Special(special);
                        }
                    }
                }
                qualified
            }
            TypeSymbol::Array { element, rank } => TypeSymbol::Array {
                element: alloc::boxed::Box::new(self.canonicalize(element)),
                rank: *rank,
            },
            TypeSymbol::Pointer(inner) => {
                TypeSymbol::Pointer(alloc::boxed::Box::new(self.canonicalize(inner)))
            }
            TypeSymbol::ByRef(inner) => {
                TypeSymbol::ByRef(alloc::boxed::Box::new(self.canonicalize(inner)))
            }
            TypeSymbol::Instantiation {
                definition,
                arguments,
            } => {
                TypeSymbol::Instantiation {
                    definition: canonical_definition(definition, arguments.len(), |mangled| {
                        self.map.get(mangled).cloned().flatten()
                    }),
                    arguments: arguments.map(|argument| self.canonicalize(argument)),
                }
            }
            other => other.clone(),
        }
    }
}

/// An instantiation's DEFINITION rewritten to the qualified form `lookup` gives for its
/// ARITY-MANGLED name (II.10.7.2), with the source spelling put back in the last part --
/// `["Box"]` at arity 1 becomes `["App", "Box"]` when the model holds `App.Box`1`.
///
/// **THIS RULE HAS THREE CALLERS AND BELONGS IN NONE OF THEM.** A simple name is qualified in
/// three places -- the use-site resolver, [`SignatureCanon::canonicalize`], and
/// `Binder::canonicalize` -- each with its own lookup. A copy per site handles `Named`, arrays and
/// pointers and falls through on an instantiation, giving one spelling three
/// answers: `Box<int>` resolved in a local declaration, was silently left unqualified in a
/// parameter, and had no members either way. The lookups genuinely differ (a prebuilt map, a model
/// query); the RULE does not, so it lives here once.
///
/// The mangling is applied for the LOOKUP and undone for the RESULT, deliberately: every consumer
/// of a definition re-mangles from the argument count (`Model::get_by_symbol`, the emitter's token
/// keys), so returning the mangled form would mangle it twice and resolve to nothing.
///
/// **A NESTED DEFINITION IS QUALIFIED BY ITS ROOT INSTEAD**, because a nested type is keyed under
/// its enclosing type's FULL NAME rather than under a namespace, so no scope holds `Enumerator`
/// and the only part `lookup` can answer for is the `` List`1 `` in front of it. The arity there is
/// already mangled in -- it came from the written argument list -- so nothing is re-derived.
pub(crate) fn canonical_definition(
    definition: &[Box<str>],
    arity: usize,
    lookup: impl Fn(&str) -> Option<TypeSymbol>,
) -> Box<[Box<str>]> {
    let Some((last, leading)) = definition.split_last() else {
        return definition.into();
    };
    if let [root, between @ ..] = leading {
        let Some(TypeSymbol::Named(qualified)) = lookup(root) else {
            return definition.into();
        };
        let mut parts: Vec<Box<str>> = qualified.to_vec();
        parts.extend(between.iter().cloned());
        parts.push(last.clone());
        return parts.into();
    }
    let Some(TypeSymbol::Named(qualified)) = lookup(&definition_metadata_name(definition, arity))
    else {
        return definition.into();
    };
    let mut parts: Vec<Box<str>> = qualified.to_vec();
    if let Some(qualified_last) = parts.last_mut() {
        *qualified_last = last.clone();
    }
    parts.into()
}

pub(crate) fn is_entry_point_method(method: &MethodSymbol) -> bool {
    &*method.name == "Main"
        && method.is_static
        && !method.is_vararg
        && method.type_parameters.is_empty()
        && (method.parameters.is_empty() || method.parameter_mode(0) == Some(ParameterMode::Value))
        && entry_point_signature(&method.return_type, &method.parameters)
}

/// Checks the four synchronous signatures in ECMA-334 2nd ed 10.1, Application startup.
/// Both passes supply resolved types, including the passing mode of a by-reference parameter.
#[must_use]
pub fn entry_point_signature(result: &TypeSymbol, parameters: &[TypeSymbol]) -> bool {
    (result.is_void() || matches!(result, TypeSymbol::Special(SpecialType::Int32)))
        && entry_point_parameters(parameters)
}

pub(crate) fn entry_point_parameters(parameters: &[TypeSymbol]) -> bool {
    match parameters {
        [] => true,
        [TypeSymbol::Array { element, rank: 1 }] => {
            matches!(**element, TypeSymbol::Special(SpecialType::String))
        }
        _ => false,
    }
}

/// Splits a type's dotted name parts into its namespace and simple name.
fn split_named(parts: &[Box<str>]) -> (String, &str) {
    match parts.split_last() {
        Some((name, namespace_parts)) => {
            let mut namespace = String::new();
            for part in namespace_parts {
                if !namespace.is_empty() {
                    namespace.push('.');
                }
                namespace.push_str(part);
            }
            (namespace, name)
        }
        None => (String::new(), ""),
    }
}

/// Builds a named-type symbol from a model key (a dotted `namespace` and a simple `name`).
fn symbol_from_key(namespace: &str, name: &str) -> TypeSymbol {
    let mut parts: Vec<Box<str>> = Vec::new();
    if !namespace.is_empty() {
        for part in namespace.split('.') {
            parts.push(part.into());
        }
    }
    parts.push(name.into());
    TypeSymbol::Named(parts.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::special::SpecialType;

    /// A copy of the model of a reference holds the same types without copying them. At the versions where
    /// `Model::native_integer_mode` is off, a compilation changes none of them. Where it is on, a compilation changes
    /// the types with a native integer in a signature, and only those become its own.
    #[test]
    fn a_copy_shares_every_type_that_it_does_not_change() {
        // The class library is a test file of another crate. A source tree without that file checks nothing here.
        let Ok(framework) = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"), "/../lamella-wasm/tests/fixtures/System.Runtime.dll"
        )) else {
            return;
        };
        let assembly = lamella_metadata::Assembly::read(&framework).expect("metadata image");
        let original = crate::load_references(&[assembly], "app");
        for version in [LanguageVersion::CSharp1, LanguageVersion::CSharp7_3, LanguageVersion::CSharp11] {
            let native = version >= LanguageVersion::CSharp8;
            let mut copy = original.clone();
            copy.link_bases();
            copy.default_toplevel_types_to_internal();
            copy.language_version = version;
            copy.configure_native_integers();
            assert_eq!(copy.types.len(), original.types.len());
            let mut own = 0;
            for (key, before) in &original.types {
                let after = &copy.types[key];
                let mut expected = TypeInfo::clone(before);
                crate::native_integer::project_native_members(&mut expected, native);
                assert_eq!(**after, expected, "{version:?}: {key:?}");
                assert_eq!(Arc::ptr_eq(before, after), **before == expected, "{version:?}: {key:?} is shared where it is unchanged");
                own += usize::from(!Arc::ptr_eq(before, after));
            }
            assert_eq!(own > 0, native, "{version:?}: {own} of {} types are the copy's own", copy.types.len());
        }
    }

    /// A copy that changes a type changes its own. The original keeps its type as it was, and so does every other copy,
    /// whichever way the type is changed: by a second part of a partial type, through `info_mut`, or by the native
    /// integers of a later version, which an earlier one takes back.
    #[test]
    fn a_change_to_a_copy_stays_in_the_copy() {
        let named = |name: &str| TypeSymbol::Named([Box::from(name)].into());
        let mut original = Model::new();
        let mut part = TypeInfo::new("", "Part", TypeKind::Class);
        part.is_partial = true;
        original.insert_type_part(part.clone(), None);
        original.insert(TypeInfo::new("", "Other", TypeKind::Class));
        let before = original.clone();

        let mut copy = original.clone();
        let mut second = part.clone();
        second.bases = alloc::vec![named("Other")];
        copy.insert_type_part(second, None);
        copy.info_mut("", "Other").expect("the type").is_sealed = true;
        copy.set_enclosing("", "Other", "Part");
        assert_eq!(copy.get("", "Part").expect("the type").bases, [named("Other")]);
        assert!(copy.get("", "Other").expect("the type").is_sealed);

        for untouched in [&original, &before] {
            assert!(untouched.get("", "Part").expect("the type").bases.is_empty());
            let other = untouched.get("", "Other").expect("the type");
            assert!(!other.is_sealed && other.enclosing.is_none());
        }
        for (key, info) in &original.types {
            assert!(Arc::ptr_eq(info, &before.types[key]) && !Arc::ptr_eq(info, &copy.types[key]), "{key:?}");
        }
    }

    /// A NESTED definition is qualified BY ITS ROOT, because the root is the only part a scope can
    /// hold: `Enumerator` is keyed under `` List`1 ``'s full name and under no namespace at all.
    ///
    /// **THE ROWS THAT DISCRIMINATE ARE THE LAST TWO.** A definition whose leading part names
    /// nothing in scope must be returned UNTOUCHED -- an already-qualified name, or one led by a
    /// namespace -- because qualifying it a second time is the failure this arm can produce.
    #[test]
    fn a_nested_definition_is_qualified_by_its_root() {
        let parts = |dotted: &str| -> Vec<Box<str>> { dotted.split('.').map(Box::from).collect() };
        let scope = |name: &str| -> Option<TypeSymbol> {
            match name {
                "List`1" => Some(TypeSymbol::Named(
                    parts("System.Collections.Generic.List`1").into(),
                )),
                "Box`1" => Some(TypeSymbol::Named(parts("App.Box`1").into())),
                _ => None,
            }
        };
        let canon = |dotted: &str, arity: usize| -> Vec<String> {
            canonical_definition(&parts(dotted), arity, scope)
                .iter()
                .map(|part| part.to_string())
                .collect()
        };
        assert_eq!(
            canon("List`1.Enumerator", 1),
            ["System", "Collections", "Generic", "List`1", "Enumerator"]
        );
        assert_eq!(canon("Box`1.Ring.Hub", 1), ["App", "Box`1", "Ring", "Hub"]);
        assert_eq!(canon("Box", 1), ["App", "Box"]);
        assert_eq!(
            canon("System.Collections.Generic.List`1.Enumerator", 1),
            ["System", "Collections", "Generic", "List`1", "Enumerator"]
        );
        assert_eq!(canon("Unknown`1.Inner", 1), ["Unknown`1", "Inner"]);
    }

    #[test]
    fn a_definition_is_mangled_with_the_arity_it_declares_not_its_instantiation_s() {
        let parts = |dotted: &str| -> Vec<Box<str>> { dotted.split('.').map(Box::from).collect() };
        let table = [
            ("System.Collections.Generic.List", 1, "List`1"),
            ("System.Collections.Generic.Dictionary", 2, "Dictionary`2"),
            ("System.Collections.Generic.List`1.Enumerator", 1, "Enumerator"),
            ("N.Outer`1.Inner", 2, "Inner`1"),
            ("N.A`1.B`2.C", 4, "C`1"),
            ("N.Plain.Inner", 1, "Inner`1"),
            ("N.Outer`2.Inner", 1, "Inner"),
        ];
        for (dotted, arguments, expected) in table {
            assert_eq!(
                definition_metadata_name(&parts(dotted), arguments),
                expected,
                "{dotted} instantiated with {arguments} argument(s)"
            );
        }
        assert_eq!(mangled_arity("Box`Extra"), 0);
        assert_eq!(mangled_arity("Box"), 0);
        assert_eq!(mangled_arity("Box`3"), 3);
        assert_eq!(
            definition_metadata_name(&parts("N.Box`Extra.Inner"), 1),
            "Inner`1"
        );
    }

    fn widget() -> TypeInfo {
        let mut info = TypeInfo::new("Shapes", "Widget", TypeKind::Class);
        info.fields.push(FieldSymbol {
            name: "count".into(),
            ty: TypeSymbol::Special(SpecialType::Int32),
            is_static: false,
            is_readonly: false,
            is_volatile: false,
            accessibility: Accessibility::Public,
            constant: None,
            is_required: false,
        });
        info.methods.push(MethodSymbol {
            is_accessor: false,
            is_operator: false,
            return_required_modifiers: Vec::new(),
            explicit_interface: None,
            name: "Area".into(),
            return_type: TypeSymbol::Special(SpecialType::Double),
            parameters: Vec::new(),
            parameter_info: Vec::new(),
            is_static: false,
            is_params: false,
            is_vararg: false,
            is_virtual: false,
            is_abstract: false,
            is_override: false,
            is_sealed: false,
            accessibility: Accessibility::Public,
            conditional: Vec::new(),
            sets_required_members: false,
            uninstantiated_parameters: None,
            type_parameters: Vec::new(),
            type_parameter_constraints: Vec::new(),
        });
        info.methods.push(MethodSymbol {
            is_accessor: false,
            is_operator: false,
            return_required_modifiers: Vec::new(),
            explicit_interface: None,
            name: "Scale".into(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            parameters: alloc::vec![TypeSymbol::Special(SpecialType::Int32)],
            parameter_info: Vec::new(),
            is_static: false,
            is_params: false,
            is_vararg: false,
            is_virtual: false,
            is_abstract: false,
            is_override: false,
            is_sealed: false,
            accessibility: Accessibility::Public,
            conditional: Vec::new(),
            sets_required_members: false,
            uninstantiated_parameters: None,
            type_parameters: Vec::new(),
            type_parameter_constraints: Vec::new(),
        });
        info.methods.push(MethodSymbol {
            is_accessor: false,
            is_operator: false,
            return_required_modifiers: Vec::new(),
            explicit_interface: None,
            name: "Scale".into(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            parameters: alloc::vec![TypeSymbol::Special(SpecialType::Double)],
            parameter_info: Vec::new(),
            is_static: false,
            is_params: false,
            is_vararg: false,
            is_virtual: false,
            is_abstract: false,
            is_override: false,
            is_sealed: false,
            accessibility: Accessibility::Public,
            conditional: Vec::new(),
            sets_required_members: false,
            uninstantiated_parameters: None,
            type_parameters: Vec::new(),
            type_parameter_constraints: Vec::new(),
        });
        info
    }

    #[test]
    fn finds_fields_and_method_groups() {
        let widget = widget();
        assert_eq!(
            widget.find_field("count").map(|f| &f.ty),
            Some(&TypeSymbol::Special(SpecialType::Int32))
        );
        assert!(widget.find_field("missing").is_none());
        assert_eq!(widget.methods_named("Scale").count(), 2);
        assert_eq!(widget.methods_named("Area").count(), 1);
        assert_eq!(widget.methods_named("Nope").count(), 0);
    }

    #[test]
    fn model_lookup_and_derived_table() {
        let mut model = Model::new();
        model.insert(widget());
        model.insert(TypeInfo::new("", "Program", TypeKind::Class));
        assert_eq!(
            model.get("Shapes", "Widget").map(|t| t.kind),
            Some(TypeKind::Class)
        );
        assert!(model.get("Shapes", "Gadget").is_none());
        let table = model.type_table();
        assert!(table.contains("Shapes", "Widget"));
        assert!(table.contains("", "Program"));
        assert!(!table.contains("", "Widget"));
    }
}
