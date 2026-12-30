//! Semantic diagnostics (ECMA-334 1st ed; `CSxxxx` codes).

use alloc::boxed::Box;
use core::fmt;
use lamella_syntax::diagnostic::Severity;
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

/// Which validation phase reported a diagnostic. A compilation is checked in the
/// order the language is defined: DECLARATIONS first -- signatures, base clauses, interface
/// implementation, const values, enum members, attributes -- and then METHOD BODIES, which are
/// checked AGAINST those declarations.
///
/// The order is not an implementation detail, because it decides what gets reported: a body is
/// only worth analyzing if the declarations it is checked against are sound, so when the
/// declaration pass reports an error the body pass is withheld entirely. See
/// [`crate::withhold_body_diagnostics_after_declaration_error`].
/// Emission-capability diagnostics marked as deferred are reported only after language validation
/// succeeds; they describe a permitted construct that this build cannot emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticPhase {
    /// Reported while checking declarations. Never withheld.
    #[default]
    Declaration,
    /// Reported while checking a method body, a field initializer, or a constructor initializer.
    Body,
    /// A deferred emission-capability refusal, retained only when language validation succeeds.
    Emission,
}

/// A semantic diagnostic: its kind, the source range it concerns, and which pass reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// What went wrong, with the detail needed to render the message.
    pub kind: DiagnosticKind,
    /// The source range the diagnostic concerns.
    pub span: Span,
    /// Which pass reported this. Set by the binder as it leaves a body; everything else is a
    /// declaration, which is why the default is the conservative one -- a diagnostic nobody
    /// classified is never withheld.
    pub phase: DiagnosticPhase,
}

impl Diagnostic {
    /// Creates a diagnostic of `kind` over `span`, in the DECLARATION phase. The binder re-tags
    /// the range it reported while inside a body, so every construction site can stay unaware of
    /// the distinction.
    #[must_use]
    pub fn new(kind: DiagnosticKind, span: Span) -> Diagnostic {
        Diagnostic {
            kind,
            span,
            phase: DiagnosticPhase::Declaration,
        }
    }

    /// The numeric part of the code. Pair it with [`Diagnostic::namespace`] to render it.
    #[must_use]
    pub fn code(&self) -> u16 {
        self.kind.code()
    }

    /// Which diagnostic namespace the code belongs to -- `CS` for anything csc also has a concept
    /// of, `LAM` for the conditions it does not.
    #[must_use]
    pub fn namespace(&self) -> CodeNamespace {
        self.kind.namespace()
    }

    /// The severity, from the diagnostic's kind.
    #[must_use]
    pub fn severity(&self) -> Severity {
        self.kind.severity()
    }
}

#[cfg(test)]
mod namespace_tests {
    use super::{CodeNamespace, DiagnosticKind};
    use alloc::format;
    use lamella_syntax::version::LanguageVersion;

    #[test]
    fn the_lamella_namespace_is_for_conditions_csc_has_no_code_for() {
        let kind = DiagnosticKind::FeatureNotInThisBuild {
            feature: "generics".into(),
            permitted_by: LanguageVersion::CSharp7,
            instead: None,
        };
        assert_eq!(kind.namespace(), CodeNamespace::Lam);
        assert_eq!(kind.code(), 1);
        assert_eq!(CodeNamespace::Lam.prefix(), "LAM");

        let rendered = format!("{kind}");
        assert_eq!(
            rendered,
            "Feature 'generics' is permitted by C# 7.0 but is not provided by this build of Lamella."
        );
        assert!(
            !rendered.contains("Please use language version"),
            "this diagnostic exists BECAUSE that sentence would be wrong here"
        );
        assert!(!rendered.contains("yet"), "a knob is a configuration, not a gap");
    }

    #[test]
    fn a_lamella_code_is_six_or_seven_characters_like_the_rest_of_the_ecosystem() {
        let rendered = format!("{}{:04}", CodeNamespace::Lam.prefix(), 1u16);
        assert_eq!(rendered, "LAM0001");
        assert_eq!(rendered.len(), 7);
        assert_eq!(format!("{}{:04}", CodeNamespace::Cs.prefix(), 649u16).len(), 6);
    }
}

impl DiagnosticKind {
    /// Which namespace this kind's code belongs to.
    ///
    #[must_use]
    pub fn namespace(&self) -> CodeNamespace {
        match self {
            DiagnosticKind::FeatureNotInThisBuild { .. }
            | DiagnosticKind::MemberSignatureNotSupported { .. }
            | DiagnosticKind::SwitchExpressionExceptionMissing => CodeNamespace::Lam,
            _ => CodeNamespace::Cs,
        }
    }
}

/// The namespace a diagnostic code belongs to.
///
pub use lamella_syntax::diagnostic::CodeNamespace;

/// A semantic-diagnostic kind, with any detail its message needs.
/// Which position in a member's signature a type occupies, for the accessibility-consistency
/// diagnostics (10.5.4): CS0050-CS0053 (method/field/property), CS0058/CS0059 (delegate),
/// CS0060/CS0061 (base class/interface), and CS7025 (event).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignaturePosition {
    /// A method's return type (CS0050).
    ReturnType,
    /// A method's parameter type (CS0051).
    ParameterType,
    /// A field's type (CS0052).
    FieldType,
    /// A property's type (CS0053).
    PropertyType,
    /// An indexer's element type (CS0054).
    IndexerType,
    /// An indexer's parameter type (CS0055).
    IndexerParameterType,
    /// An operator's return type (CS0056). Also a conversion operator's target type.
    OperatorReturnType,
    /// An operator's parameter type (CS0057).
    OperatorParameterType,
    /// A delegate's return type (CS0058). Here the "member" is the delegate itself.
    DelegateReturnType,
    /// A delegate's parameter type (CS0059). Here the "member" is the delegate itself.
    DelegateParameterType,
    /// An event's (delegate) type (CS7025).
    EventType,
    /// A class's base class (CS0060). Here the "member" is the derived class itself.
    BaseClass,
    /// An interface's base interface (CS0061). Here the "member" is the derived interface itself.
    BaseInterface,
}

impl SignaturePosition {
    /// The `CSxxxx` code for this position.
    fn code(self) -> u16 {
        match self {
            SignaturePosition::ReturnType => 50,
            SignaturePosition::ParameterType => 51,
            SignaturePosition::FieldType => 52,
            SignaturePosition::PropertyType => 53,
            SignaturePosition::IndexerType => 54,
            SignaturePosition::IndexerParameterType => 55,
            SignaturePosition::OperatorReturnType => 56,
            SignaturePosition::OperatorParameterType => 57,
            SignaturePosition::DelegateReturnType => 58,
            SignaturePosition::DelegateParameterType => 59,
            SignaturePosition::BaseClass => 60,
            SignaturePosition::BaseInterface => 61,
            SignaturePosition::EventType => 7025,
        }
    }

    /// The phrase naming the position in the message (`return type`, ..., `base class`).
    fn phrase(self) -> &'static str {
        match self {
            SignaturePosition::ReturnType | SignaturePosition::DelegateReturnType => "return type",
            SignaturePosition::ParameterType | SignaturePosition::DelegateParameterType => {
                "parameter type"
            }
            SignaturePosition::FieldType => "field type",
            SignaturePosition::PropertyType => "property type",
            SignaturePosition::IndexerType => "indexer return type",
            SignaturePosition::IndexerParameterType | SignaturePosition::OperatorParameterType => {
                "parameter type"
            }
            SignaturePosition::OperatorReturnType => "return type",
            SignaturePosition::EventType => "event type",
            SignaturePosition::BaseClass => "base class",
            SignaturePosition::BaseInterface => "base interface",
        }
    }

    /// The kind of member the position belongs to (`method`, `field`, `property`, `class`).
    fn member_kind(self) -> &'static str {
        match self {
            SignaturePosition::ReturnType | SignaturePosition::ParameterType => "method",
            SignaturePosition::FieldType => "field",
            SignaturePosition::PropertyType => "property",
            SignaturePosition::IndexerType => "indexer",
            SignaturePosition::IndexerParameterType => "indexer or property",
            SignaturePosition::OperatorReturnType | SignaturePosition::OperatorParameterType => {
                "operator"
            }
            SignaturePosition::DelegateReturnType | SignaturePosition::DelegateParameterType => {
                "delegate"
            }
            SignaturePosition::EventType => "event",
            SignaturePosition::BaseClass => "class",
            SignaturePosition::BaseInterface => "interface",
        }
    }
}

/// What a type argument that fails a named constraint IS, which decides the code it is reported
/// under (25.7.1): the argument's kind, not the constraint's, says which conversion is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintConversion {
    /// `CS0311`: a reference type, or a type parameter known to be one -- no implicit reference
    /// conversion reaches the constraint.
    Reference,
    /// `CS0312`: a nullable value type against a class constraint.
    NullableToClass,
    /// `CS0313`: a nullable value type against an interface constraint.
    NullableToInterface,
    /// `CS0314`: a type parameter not known to be a reference type -- neither a boxing nor a type
    /// parameter conversion reaches the constraint.
    TypeParameter,
    /// `CS0315`: a value type -- no boxing conversion reaches the constraint.
    Boxing,
}

impl ConstraintConversion {
    /// The diagnostic code this kind of argument is reported under.
    #[must_use]
    pub fn code(self) -> u16 {
        match self {
            ConstraintConversion::Reference => 311,
            ConstraintConversion::NullableToClass => 312,
            ConstraintConversion::NullableToInterface => 313,
            ConstraintConversion::TypeParameter => 314,
            ConstraintConversion::Boxing => 315,
        }
    }
}

/// Which noun CS0305/CS0308 name, because csc's message templates are parameterized by it:
/// *"Using the generic **{0}** '{1}' requires {2} type arguments"*. Both codes serve types and
/// methods, and the two messages differ ONLY in this word -- so it is carried rather than baked in.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericMember {
    /// A generic type: csc says "type" and quotes `Box<T>`.
    Type,
    /// A generic method: csc says "method" and quotes the full signature `C.Id<T>(T)`.
    Method,
}

impl GenericMember {
    /// The word csc puts in the message.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            GenericMember::Type => "type",
            GenericMember::Method => "method",
        }
    }
}

/// Which noun CS0307 names: *"The **{0}** '{1}' cannot be used with type arguments"*. csc says
/// "variable" for a local and for a parameter alike, and names a member or a namespace by its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonGenericName {
    /// A local or a parameter.
    Variable,
    /// A namespace.
    Namespace,
    /// A field, an enum member or a constant included.
    Field,
    /// A property.
    Property,
}

impl NonGenericName {
    /// The word csc puts in the message.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            NonGenericName::Variable => "variable",
            NonGenericName::Namespace => "namespace",
            NonGenericName::Field => "field",
            NonGenericName::Property => "property",
        }
    }
}

/// What a write does with a target that turns out to be a value rather than a variable. The rule
/// that decides it is one; csc names the refusal by what the write was doing, so the codes come in
/// a row for each of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteUse {
    /// `=`, a compound assignment, `++` or `--`, or the source of a ref reassignment (`r = ref e`).
    Assign,
    /// A `ref` or `out` argument, or a `ref` local's initializer.
    Reference,
    /// `return ref e`.
    Return,
}

/// What a binder diagnostic IS, one variant per rule the binder enforces.
///
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticKind {
    /// An explicit name in a tuple expression violates the tuple type's naming rules
    /// (ECMA-334 7th ed 8.3.11, Tuple types, and 12.8.6, Tuple expressions).
    InvalidTupleElementName(lamella_syntax::tuple::TupleNameError),
    /// `CS8306`: at C# 7.0, an element read by the name its tuple literal would infer from C# 7.1.
    InferredTupleElementName {
        /// The name the element would infer.
        name: Box<str>,
    },
    /// CS0108 identifies an unmarked declaration that hides an inherited member
    /// (ECMA-334 2nd ed 10.7.1.2, Hiding through inheritance).
    HidesInheritedMember {
        /// The derived member.
        member: Box<str>,
        /// The hidden base member.
        inherited: Box<str>,
    },
    /// CS0109 identifies a declaration marked `new` without a member to hide
    /// (ECMA-334 2nd ed 17.2.2, The new modifier).
    UnnecessaryNew(Box<str>),
    /// CS0114 identifies a declaration that hides a virtual member
    /// (ECMA-334 2nd ed 17.2.2, The new modifier).
    HidesVirtualMember {
        /// The derived member.
        member: Box<str>,
        /// The hidden virtual member.
        inherited: Box<str>,
    },
    /// CS0249 identifies an ordinary method that explicitly overrides System.Object.Finalize
    /// (ECMA-334 2nd ed 17.12, Destructors).
    ExplicitFinalizerOverride,
    /// CS0250 identifies a call of System.Object.Finalize, or an override of it, through `base`
    /// (ECMA-334 2nd ed 17.12, Destructors).
    BaseFinalizerCall,
    /// CS0245 identifies any other direct call of System.Object.Finalize or an override of it
    /// (ECMA-334 2nd ed 17.12, Destructors).
    FinalizerCall,
    /// CS0736 identifies a static member offered for an instance interface member
    /// (ECMA-334 2nd ed 20.4.2, Interface mapping).
    InterfaceImplementationStatic {
        /// The type that declares the interface in its base list.
        type_name: Box<str>,
        /// The qualified interface member.
        interface_member: Box<str>,
        /// The qualified static member.
        member: Box<str>,
    },
    /// CS0545 and CS0546 identify an accessor absent from the overridden property
    /// (ECMA-334 2nd ed 17.6.3, Virtual, sealed, override, and abstract accessors).
    NoAccessorToOverride {
        /// The qualified overriding property.
        property: Box<str>,
        /// The qualified overridden property.
        base: Box<str>,
        /// Whether the override declares a setter.
        setter: bool,
    },
    /// CS0655 identifies a named argument whose member has a forbidden attribute parameter type
    /// (ECMA-334 2nd ed 24.1.3, Attribute parameter types).
    InvalidNamedAttributeParameterType {
        /// The field or property named by the argument.
        name: Box<str>,
    },
    /// CS1605 identifies a writable reference to a read-only current instance.
    ReadOnlyThisByReference,
    /// CS8354 identifies a reference to the current instance in a ref return or read-only initializer.
    CannotReturnThisByReference,
    /// CS0213 identifies an address initializer whose variable is already fixed.
    AlreadyFixedAddress,
    /// CS8385 identifies a `fixed` initializer that is neither an address, an array, a string nor a value whose
    /// type has the pinnable pattern.
    NotFixable,
    /// CS1686 identifies a captured variable whose address is taken.
    AddressOfCapturedLocal(Box<str>),
    /// CS1016 identifies a positional attribute argument after a named member assignment.
    NamedAttributeArgumentExpected,
    /// CS0526 identifies an instance constructor declared in an interface.
    InterfaceInstanceConstructor,
    /// CS0243 identifies a Conditional attribute on an override.
    ConditionalOverride(Box<str>),
    /// CS0577 identifies a Conditional attribute on an explicit implementation.
    ConditionalOnExplicitImplementation(Box<str>),
    /// CS0582 identifies a Conditional attribute on an interface method.
    ConditionalInterfaceMember,
    /// CS0629 identifies a conditional method selected by interface mapping.
    ConditionalInterfaceImplementation {
        /// The implementing method.
        method: Box<str>,
        /// The interface method it implements.
        contract: Box<str>,
        /// The type that declares the interface in its base list.
        owner: Box<str>,
    },
    /// CS0685 identifies a conditional method with an output parameter.
    ConditionalOutParameter(Box<str>),
    /// CS0514 identifies an explicit initializer on a static constructor.
    StaticConstructorInitializer(Box<str>),
    /// CS0522 identifies a base constructor call in a struct.
    StructBaseConstructorCall(Box<str>),
    /// CS0113 identifies an override also marked new or virtual.
    OverrideIsNewOrVirtual(Box<str>),
    /// CS0180 identifies a member marked both extern and abstract.
    AbstractExternMember(Box<str>),
    /// CS0502 identifies a member marked both abstract and sealed.
    AbstractSealedMember(Box<str>),
    /// CS0503 identifies an abstract member also marked virtual.
    AbstractVirtualMember {
        /// The kind of member named in the diagnostic.
        kind: &'static str,
        /// The member's signature.
        member: Box<str>,
    },
    /// CS0552 identifies a conversion involving an interface.
    ConversionWithInterface(Box<str>),
    /// CS0553 identifies a conversion involving a base of the declaring type.
    ConversionWithBaseType(Box<str>),
    /// CS0554 identifies a conversion involving a type derived from the declaring type.
    ConversionWithDerivedType(Box<str>),
    /// CS0555 identifies a conversion whose underlying source and target types coincide.
    ConversionToSameType,
    /// CS1534 identifies a binary operator with the wrong parameter count.
    BinaryOperatorArity(&'static str),
    /// CS1535 identifies a unary operator with the wrong parameter count.
    UnaryOperatorArity(&'static str),
    /// CS0563 identifies a binary operator whose operands are both foreign to its declaring type.
    BinaryOperatorParameterType,
    /// CS0562 identifies a unary operator with a foreign operand type.
    UnaryOperatorParameterType,
    /// CS0559 identifies an increment or decrement operator with a foreign operand type.
    StepOperatorParameterType,
    /// CS0448 identifies an incompatible increment or decrement result.
    StepOperatorReturnType {
        /// Whether the declaration permits a result derived from the parameter type.
        derived_allowed: bool,
    },
    /// CS0215 identifies a true or false operator with a non-Boolean result.
    TruthOperatorReturnType,
    /// `CS0246`: a type or namespace name could not be found.
    TypeNotFound {
        /// The unresolved name as written.
        name: Box<str>,
    },
    /// `CS0103`: the name does not exist in the current context.
    NameNotFound {
        /// The unresolved name.
        name: Box<str>,
    },
    /// `CS0818`: an implicitly typed local has no initializer to infer its type from -- `var x;`
    /// (C# 3.0 spec, 8.5.1: *"The local-variable-declarator must include a
    /// local-variable-initializer"*).
    ImplicitlyTypedLocalNotInitialized,
    /// `CS0819`: an implicitly typed local declaration declares more than one variable --
    /// `var x = 1, y = 2;` (C# 3.0 spec, 8.5.1: *"The local-variable-declaration cannot include
    /// multiple local-variable-declarators"*).
    ///
    /// **The restriction is not redundant with inference**, which is the reading that makes it look
    /// arbitrary: `var x = 1, y = "s";` has a perfectly good type for each declarator. 8.5.1 makes
    /// one declaration one type, so the second spelling would have to mean two.
    ImplicitlyTypedLocalMultipleDeclarators,
    /// `CS0820`: an implicitly typed local is initialized with a bare array initializer --
    /// `var y = {1, 2, 3};` (C# 3.0 spec, 8.5.1: *"The local-variable-initializer must be an
    /// expression"*).
    ///
    /// An `array-initializer` is a separate production from `expression` and has no type of its
    /// own; it takes one from the declared type, which is precisely what is missing here.
    /// `var y = new[] {1, 2, 3};` is the spelling that works, and it works because
    /// `array-creation-expression` IS an expression.
    ImplicitlyTypedLocalArrayInitializer,
    /// `CS0815`: an implicitly typed local's initializer has no compile-time type to infer from
    /// (C# 3.0 spec, 8.5.1: *"The initializer expression must have a compile-time type"*).
    ImplicitlyTypedLocalBadValue {
        /// What the initializer is, as csc names it in the message: `<null>` for the null literal,
        /// `void` for a call to a void method. **Angle brackets and all** -- csc writes
        /// `Cannot assign <null> to an implicitly-typed variable`, measured.
        value: Box<str>,
    },
    /// `CS0822`: a local CONSTANT declared `var` -- `const var x = 1;`.
    ///
    ImplicitlyTypedLocalConstant,
    /// `CS0825`: `var` written where the grammar has no `local-variable-type` -- a field, a
    /// parameter, a return type, or an array element type such as `var[]`.
    ///
    /// **This is what stands in place of a `CS0246` the programmer could not act on.** `var` in
    /// those positions is an ordinary unresolved type name, so the unrepaired message asks whether
    /// a using directive or an assembly reference is missing -- pointing at the imports for a word
    /// that is a contextual keyword and could never have been imported.
    VarOutsideLocalDeclaration,
    /// `CS0305`: a generic TYPE or METHOD was used with the wrong number of type arguments. It IS
    /// in scope -- at a different arity -- so this is what stands in place of a CS0246 the
    /// programmer could not act on.
    GenericArityMismatch {
        /// The candidate as csc quotes it: the name with its declared parameters, `Box<T>` for a
        /// type and the full signature `C.Id<T>(T)` for a method.
        candidate: Box<str>,
        /// How many type arguments that candidate requires.
        required: usize,
        /// Which noun csc puts in the message. See [`GenericMember`].
        member: GenericMember,
    },
    /// `CS0411`: a generic method was called without a type argument list and type inference
    /// (25.6.4) could not work one out.
    ///
    /// **NOT "the method does not exist" and not "no overload takes N arguments".** The method is
    /// there, at the right arity, and only its type arguments are unknown -- so the message says so
    /// and tells the author the one thing that fixes it, which is to name them. Reported only when
    /// the ordinary machinery has nothing more specific to say; see
    /// [`Binder::resolve_call_or_uninferable`](crate::bound) for the boundary and the four
    /// measurements that pin it.
    TypeArgumentsCannotBeInferred {
        /// The candidate as csc quotes it -- the full signature, `C.Choose<T>(T, T)`.
        candidate: Box<str>,
    },
    /// `CS0452`: a type argument violates its parameter's `class` constraint (25.7.1).
    ///
    TypeArgumentMustBeReferenceType {
        /// The offending type argument, as csc quotes it.
        argument: Box<str>,
        /// The type parameter's declared name -- the `T` in `Box<T>`.
        parameter: Box<str>,
        /// The generic type or method, as csc quotes it: `Box<T>`.
        declaration: Box<str>,
    },
    /// `CS0453`: a type argument violates its parameter's `struct` constraint (25.7.1).
    TypeArgumentMustBeValueType {
        /// The offending type argument, as csc quotes it.
        argument: Box<str>,
        /// The type parameter's declared name.
        parameter: Box<str>,
        /// The generic type or method, as csc quotes it.
        declaration: Box<str>,
    },
    /// `CS8377`: a type argument violates its parameter's `unmanaged` constraint (ECMA-334 7th ed,
    /// 15.2.5): it is not a non-nullable value type free of references at every depth.
    TypeArgumentMustBeUnmanaged {
        /// The offending type argument.
        argument: Box<str>,
        /// The type parameter's declared name.
        parameter: Box<str>,
        /// The generic type or method, with its type parameters: `Box<T>`.
        declaration: Box<str>,
    },
    /// `CS0310`: a type argument violates its parameter's `new()` constraint (25.7.1).
    ///
    TypeArgumentNeedsDefaultConstructor {
        /// The offending type argument, as csc quotes it.
        argument: Box<str>,
        /// The type parameter's declared name.
        parameter: Box<str>,
        /// The generic type or method, as csc quotes it.
        declaration: Box<str>,
    },
    /// `CS0311`, `CS0312`, `CS0313`, `CS0314` or `CS0315`: a type argument does not convert to a
    /// named constraint (25.7.1). Which code depends on what the argument is: see
    /// [`ConstraintConversion`].
    TypeArgumentNoConversionToConstraint {
        /// The offending type argument, as csc quotes it.
        argument: Box<str>,
        /// The type parameter's declared name.
        parameter: Box<str>,
        /// The generic type or method, as csc quotes it.
        declaration: Box<str>,
        /// The constraint type the argument does not convert to.
        constraint: Box<str>,
        /// The kind of argument, which chooses the code and the message's last sentence.
        conversion: ConstraintConversion,
    },
    /// `CS0699`: a `where` clause names an identifier that the declaration does not declare as a
    /// type parameter -- `class Box<T> where Q : class`.
    UnknownConstrainedTypeParameter {
        /// The generic type or method, as csc quotes it: `Box<T>`.
        declaration: Box<str>,
        /// The name the clause tried to constrain.
        parameter: Box<str>,
    },
    /// `CS0409`: two `where` clauses name the same type parameter.
    DuplicateConstraintClause {
        /// The type parameter named twice.
        parameter: Box<str>,
    },
    /// A where clause names the same type twice (CS0405, ECMA-334 4th ed 25.7, Constraints).
    DuplicateConstraintType {
        /// The repeated type.
        constraint: Box<str>,
        /// The parameter being constrained.
        parameter: Box<str>,
    },
    /// A class type follows another named constraint (CS0406, ECMA-334 4th ed 25.7, Constraints).
    ClassTypeConstraintMustBeFirst {
        /// The class named after another type.
        constraint: Box<str>,
    },
    /// A type parameter depends on itself (CS0454, ECMA-334 4th ed 25.7, Constraints).
    CircularConstraintDependency {
        /// The type parameter reached a second time.
        parameter: Box<str>,
        /// The type parameter whose constraint closes the cycle.
        dependent: Box<str>,
    },
    /// A parameter inherits incompatible class constraints (CS0455, ECMA-334 4th ed 25.7, Constraints).
    ConflictingParameterConstraints {
        /// The parameter whose constraints conflict.
        parameter: Box<str>,
        /// The class contributed by the current constraint.
        inherited: Box<str>,
        /// The class already required by the parameter.
        previous: Box<str>,
    },
    /// `CS0449`: `class`/`struct` combined with each other, duplicated, or written after another
    /// constraint. One code covers all three cases in csc, measured.
    ClassOrStructConstraintMustBeFirst,
    /// `CS0401`: the `new()` constraint is not last in its clause.
    NewConstraintMustBeLast,
    /// `CS0451`: `new()` written together with `struct`, which already implies it.
    NewConstraintWithStructConstraint,
    /// `CS8375`: `new()` written together with `unmanaged`, which already implies it.
    NewConstraintWithUnmanagedConstraint,
    /// `CS0450` and `CS8380`: a class type constraint written after `class`, `struct` or
    /// `unmanaged` -- each is a primary constraint, and a clause has one (ECMA-334 7th ed, 15.2.5).
    ClassTypeConstraintWithPrimary {
        /// The class type.
        constraint: Box<str>,
        /// Whether the primary constraint is `unmanaged` (`CS8380`) rather than `class` or
        /// `struct` (`CS0450`).
        unmanaged: bool,
    },
    /// `CS0702`: `object`, `System.Array` or `System.ValueType` as a constraint type
    /// (ECMA-334 7th ed, 15.2.5).
    SpecialClassConstraint {
        /// The class, by its keyword or simple name.
        constraint: Box<str>,
    },
    /// `CS0456` and `CS8379`: a type parameter with the `struct` or `unmanaged` constraint named
    /// as another type parameter's constraint, which would force the two to be one type
    /// (ECMA-334 7th ed, 15.2.5).
    ValueTypeParameterAsConstraint {
        /// The type parameter named as the constraint.
        parameter: Box<str>,
        /// The type parameter it would constrain.
        dependent: Box<str>,
        /// Whether `parameter`'s constraint is `unmanaged` (`CS8379`) rather than `struct`
        /// (`CS0456`).
        unmanaged: bool,
    },
    /// `CS0701`: a named constraint is not a valid one -- a sealed class, a struct, or a
    /// predefined value type. Only an interface, a non-sealed class or a type parameter may stand
    /// there.
    InvalidConstraintType {
        /// The offending constraint type, as csc quotes it.
        constraint: Box<str>,
    },
    /// `CS0304`: `new T()` where `T` is a type parameter with no `new()` constraint.
    ///
    /// **This is what stands in place of an lcsc REFUSAL, not in place of silence.**
    CannotCreateVariableTypeInstance {
        /// The type parameter named.
        parameter: Box<str>,
    },
    /// CS0417 reports a nonempty argument list in the construction of a type parameter
    /// (ECMA-334 4th ed 14.5.10.1, Object creation expressions).
    TypeParameterConstructorArguments {
        /// The type parameter being constructed.
        parameter: Box<str>,
    },
    /// `CS0308`: a NON-generic type or method was used with type arguments (`Plain<int>`). A
    /// separate code from CS0305 in csc, measured rather than assumed, because there is no arity
    /// to suggest.
    NonGenericTypeWithTypeArguments {
        /// The type or method named, as csc quotes it.
        name: Box<str>,
        /// Which noun csc puts in the message. See [`GenericMember`].
        member: GenericMember,
    },
    /// `CS0031`: a constant value is outside the range of the type it is being converted to
    /// (the constant-expression conversion, 13.1.7), e.g. `byte b = 256;`.
    ConstantOutOfRange {
        /// The constant value, as rendered.
        value: Box<str>,
        /// The target type.
        to: Box<str>,
    },
    /// `CS0133`: the value of an `enum` member must be a compile-time constant (21.4), so a
    /// non-constant initializer -- a method call, object creation, an instance member -- is rejected.
    NonConstantEnumMember {
        /// The qualified member name, e.g. `E.A`.
        member: Box<str>,
    },
    /// `CS0543`: an implicit enum value exceeds the range of the underlying type
    /// (ECMA-334 2nd ed 21.3, 4th ed 21.3, C# 3.0 spec, 14.3, C# 4.0 spec, 14.3,
    /// ECMA-334 5th ed 19.4, 6th ed 18.4, and 7th ed 19.4).
    ImplicitEnumValueOverflow {
        /// The qualified name of the overflowing member.
        member: Box<str>,
    },
    /// `CS0220`: constant integral arithmetic overflows in a checked context
    /// (ECMA-334 2nd ed 14.15; 4th ed 14.16), as in `int.MaxValue + 1`.
    /// Constant integral operations are checked unless explicitly unchecked.
    ConstantOverflowInCheckedContext,
    /// `CS0463`: decimal arithmetic throws on overflow in any context (ECMA-334
    /// 2nd ed 11.1.6; 4th ed 11.1.7). Constant evaluation turns that exception into a
    /// compile-time error (2nd ed 14.15; 4th ed 14.16).
    DecimalConstantOverflow,
    /// `CS0221`: a numeric or enumeration constant cast overflows an integral target
    /// in a checked context (ECMA-334 2nd ed 13.2.1-13.2.2, 14.15;
    /// 4th ed 13.2.1-13.2.2, 14.16), as in `checked((byte)300)`.
    /// An explicit unchecked context permits integral wrapping or, for an out-of-range
    /// floating-point source, an unspecified value (2nd ed 13.2.1; 4th ed 13.2.1).
    CheckedConstantConversionOverflow {
        /// The constant value, as rendered.
        value: Box<str>,
        /// The target type.
        to: Box<str>,
    },
    /// `CS0677`: a `volatile` field must be of a permitted type (17.4.3) -- a reference type, one of
    /// byte/sbyte/short/ushort/int/uint/char/float/bool, or an enum with one of those bases. Any
    /// other type (long, ulong, double, decimal, a struct, an enum with a 64-bit base) is rejected.
    VolatileFieldType {
        /// The qualified field name, e.g. `C.field`.
        field: Box<str>,
        /// The field's disallowed type, as rendered.
        ty: Box<str>,
    },
    /// C# 1 rejects a volatile field passed as a reference or output argument
    /// (ECMA-334 2nd ed 14.4.1, Argument lists).
    VolatileReferenceArgumentNotPermitted(Box<str>),
    /// C# 2 warns that the callee may access the field without volatile semantics
    /// (ECMA-334 4th ed 14.4.1, Argument lists).
    VolatileReferenceArgument(Box<str>),
    /// `CS1599`: a method or delegate may not RETURN a restricted type.
    ///
    /// `System.TypedReference`, `System.ArgIterator` and `System.RuntimeArgumentHandle` are the
    /// CLI's restricted types: a value of one carries a managed pointer into the frame that made
    /// it, so it must never outlive that frame. This rule and its three siblings
    /// ([`DiagnosticKind::RestrictedTypeField`], [`DiagnosticKind::RestrictedTypeArrayElement`],
    /// [`DiagnosticKind::RestrictedTypeByReference`]) are what enforce that structurally --
    /// returning one lets it escape upward. A local and a BY-VALUE parameter stay legal, which is
    /// where such a value is meant to live.
    RestrictedTypeReturn {
        /// The restricted type's simple name, as the message quotes it (`TypedReference`).
        ty: Box<str>,
    },
    /// `CS0610`: a field or property may not be OF a restricted type -- that would put a
    /// frame-bound pointer on the heap. See [`DiagnosticKind::RestrictedTypeReturn`].
    RestrictedTypeField {
        /// The restricted type's simple name, as the message quotes it.
        ty: Box<str>,
    },
    /// `CS0611`: an array element may not be OF a restricted type, for the same reason a field may
    /// not be. See [`DiagnosticKind::RestrictedTypeReturn`].
    RestrictedTypeArrayElement {
        /// The restricted type's simple name, as the message quotes it.
        ty: Box<str>,
    },
    /// `CS1601`: a `ref` or `out` parameter may not be OF a restricted type -- an out-slot is a way
    /// out of the frame. A BY-VALUE parameter of the same type is legal. See
    /// [`DiagnosticKind::RestrictedTypeReturn`].
    RestrictedTypeByReference {
        /// The restricted type's simple name, as the message quotes it.
        ty: Box<str>,
    },
    /// `CS0558`: a user-defined operator must be declared `static` and `public` (17.9.1); one
    /// missing either modifier is rejected.
    OperatorMustBeStaticAndPublic {
        /// The operator's signature, as csc names it (`C.operator +(C, C)`).
        signature: Box<str>,
    },
    /// `CS0550`: an explicit interface implementation declares an accessor the interface member
    /// does not. The implementation fills the interface's slots and nothing else, so a `set` on a
    /// getter-only member has no `set_P` to override -- and emitting one anyway writes a
    /// `MethodImpl` against a member no interface declares, which loads as `TypeLoadException`.
    ExplicitImplementationAddsAccessor {
        /// The offending accessor, as csc names it (`C.I.P.set`).
        accessor: Box<str>,
        /// The interface member it claims to implement (`I.P`, `I.this[int]`).
        interface_member: Box<str>,
    },
    /// `CS8754`: a target-typed `new()` in a position that supplies no type to take.
    ///
    NoTargetTypeForNew,
    /// `CS8754`: a tuple expression that has no type, because an element has none, in a position that supplies no type
    /// (ECMA-334 7th ed 12.8.6, Tuple expressions).
    NoTargetTypeForTuple {
        /// The elements' types, as `(int, <null>)`.
        tuple: Box<str>,
    },
    /// `CS8307`: the operand of `as` is a tuple expression that has no type, because an element has none (ECMA-334 7th ed 12.8.6,
    /// Tuple expressions, and 12.12.13, The as operator).
    AsOperandIsTypelessTuple,
    /// `CS0551`: an explicit interface implementation OMITS an accessor the interface member
    /// declares. The mirror of [`DiagnosticKind::ExplicitImplementationAddsAccessor`] and the same
    /// consequence: an explicit implementation fills the interface's slots and nothing else, so an
    /// omitted accessor leaves a slot with no `MethodImpl` and the loader refuses the type.
    ExplicitImplementationMissingAccessor {
        /// The implementation, as csc names it (`C.I.P`).
        implementation: Box<str>,
        /// The accessor it does not supply (`I.P.set`, `I.this[int].get`).
        accessor: Box<str>,
    },
    /// `CS0415`: `[IndexerName]` on an EXPLICIT interface implementation. The attribute renames an
    /// indexer's accessors, and an explicit implementation's accessors are named for the interface
    /// member they implement -- so there is nothing for it to rename, and honoring it would emit a
    /// `MethodImpl` naming a member no interface declares.
    IndexerNameOnExplicitImplementation,
    /// `CS0418`: a class declared both `abstract` and `sealed` is contradictory -- an abstract type
    /// must be extended, a sealed one cannot be.
    AbstractTypeSealedOrStatic {
        /// The offending type's name.
        type_name: Box<str>,
    },
    /// CS0441: a static class explicitly declares the sealed modifier
    /// (ECMA-334 4th ed 17.1.1.3, Static classes).
    StaticClassSealed {
        /// The declared class name.
        type_name: Box<str>,
    },
    /// A static class names an interface in its base list (CS0714,
    /// ECMA-334 4th ed 17.1.1.3, Static classes).
    StaticClassImplementsInterface {
        /// The class that names the interface.
        type_name: Box<str>,
    },
    /// A static class explicitly specifies a base class (ECMA-334 4th ed 17.1.1.3, Static classes).
    StaticClassWithBaseClass {
        /// The name of the static class.
        type_name: Box<str>,
        /// An explicit object base is represented by `None` so its diagnostic explains implicit inheritance.
        base: Option<Box<str>>,
    },
    /// A class names a type parameter as its direct base (ECMA-334 4th ed 17.1.2.1, Base classes).
    TypeParameterAsBaseClass {
        /// The name of the type parameter in the base list.
        name: Box<str>,
    },
    /// An instance member is declared in a static class (CS0708,
    /// ECMA-334 4th ed 17.1.1.3, Static classes).
    InstanceMemberInStaticClass {
        /// The member declared without a static modifier.
        member: Box<str>,
    },
    /// A static class declares an instance constructor (CS0710,
    /// ECMA-334 4th ed 17.1.1.3, Static classes).
    InstanceConstructorInStaticClass,
    /// A static class declares a protected member (CS1057,
    /// ECMA-334 4th ed 17.1.1.3, Static classes).
    ProtectedMemberInStaticClass {
        /// The member or accessor with protected accessibility.
        member: Box<str>,
    },
    /// `CS0112`: a `static` member cannot also be `virtual`, `abstract`, or `override` -- static
    /// members are not part of the virtual dispatch a derived type overrides.
    StaticMemberCannotBeVirtual {
        /// The offending inheritance modifier (`virtual` / `abstract` / `override`).
        modifier: Box<str>,
    },
    /// `CS1008`: an enum's underlying type must be one of the eight integer types (21.1); a base
    /// that resolves to anything else (bool, char, a floating type, a struct) is rejected.
    EnumUnderlyingTypeExpected,
    /// `CS1721`: a class may name at most one base class (10.1.4); two class bases in the base list
    /// are rejected.
    MultipleClassBases {
        /// The deriving type's name.
        type_name: Box<str>,
        /// The first base class named.
        first: Box<str>,
        /// The second base class named.
        second: Box<str>,
    },
    /// `CS0066`: an event's type must be a delegate type (17.7); a non-delegate type is rejected.
    EventTypeMustBeDelegate {
        /// The event's qualified name (`C.E`).
        event: Box<str>,
    },
    /// `CS1020`: a two-parameter operator declaration must name a binary-overloadable operator
    /// (17.9.2), so a unary-only operator (`!`, `~`, `++`, `--`, `true`, `false`) given two
    /// parameters is rejected.
    OverloadableBinaryOperatorExpected,
    /// `CS0564`: a shift-count parameter violates the selected edition's restriction
    /// (second edition 14.8; fourth edition 17.9.2; seventh edition 15.10.3).
    ShiftCountMustBeInt {
        /// Whether the selected edition also permits `int?`.
        nullable_allowed: bool,
    },
    /// `CS0564`: a shift's first operand must name its containing type (second edition
    /// 14.8) or, from the fourth edition 17.9.2, that type's nullable form.
    ShiftFirstOperandMustBeContainingType {
        /// Whether the selected edition also permits the nullable containing type.
        nullable_allowed: bool,
    },
    /// `CS0578`: the `[Conditional]` attribute (24.4.2) requires a `void`-returning method; a method
    /// with a non-`void` return type is rejected.
    ConditionalMethodMustReturnVoid {
        /// The method's display signature (`C.M()`).
        method: Box<str>,
    },
    /// `CS0509`: a class cannot derive from a `sealed` type (10.1.1.2).
    DeriveFromSealed {
        /// The deriving type's name (`C`).
        derived: Box<str>,
        /// The sealed base type's name (`B`).
        base: Box<str>,
    },
    /// `CS1527`: a type defined directly in a namespace (10.5) may be `public` or `internal`, but
    /// not `private`, `protected`, or `protected internal`.
    NamespaceElementBadAccessibility,
    /// `CS0029`: no implicit conversion exists between two types.
    NoImplicitConversion {
        /// The source type.
        from: Box<str>,
        /// The target type.
        to: Box<str>,
    },
    /// `CS0457`: a user-defined conversion has no unique most specific operator.
    AmbiguousUserConversion {
        /// The source type.
        from: Box<str>,
        /// The target type.
        to: Box<str>,
    },
    /// `CS0037`: the `null` literal is assigned to a non-nullable value type.
    CannotConvertNullToValueType {
        /// The non-nullable value type.
        to: Box<str>,
    },
    /// `CS0119`: a type name is used where a value is required.
    TypeUsedAsValue {
        /// The type's name.
        type_name: Box<str>,
    },
    /// `CS0119`: a method group stands before the dot of a member access, where a namespace, a
    /// type or a value is required.
    MethodUsedAsValue {
        /// The first method of the group, with its parameter types.
        method: Box<str>,
    },
    /// `CS0019`: an operator cannot be applied to operands of the given types.
    OperatorNotApplicable {
        /// The operator symbol, e.g. `+`.
        operator: Box<str>,
        /// The left operand's type.
        left: Box<str>,
        /// The right operand's type.
        right: Box<str>,
    },
    /// `CS0023`: a unary operator cannot be applied to an operand of this type.
    UnaryOperatorNotApplicable {
        /// The operator symbol, e.g. `-`.
        operator: Box<str>,
        /// The operand's type.
        operand: Box<str>,
    },
    /// `CS0173`: a conditional expression's two branches have no common type, and nothing
    /// converts the conditional to one.
    ConditionalTypeMismatch {
        /// The `true` branch's type.
        left: Box<str>,
        /// The `false` branch's type.
        right: Box<str>,
    },
    /// `CS0172`: a conditional expression's two branches each convert to the other's type, so
    /// neither is its type, and nothing converts the conditional to one.
    ConditionalTypeAmbiguous {
        /// The `true` branch's type.
        left: Box<str>,
        /// The `false` branch's type.
        right: Box<str>,
    },
    /// `CS8957`: a conditional expression whose branches have no common type takes the type it is
    /// converted to only from C# 9.0, and this program is compiled at an earlier version.
    ConditionalNeedsTargetTyping {
        /// The version being compiled.
        current: LanguageVersion,
        /// The `true` branch's type.
        left: Box<str>,
        /// The `false` branch's type.
        right: Box<str>,
    },
    /// `CS0131`: the target of an assignment is not a variable, property, or indexer.
    NotAssignable,
    /// `CS1656`: assignment to a method group, which is not a variable.
    CannotAssignToMethodGroup {
        /// The method group's name.
        name: Box<str>,
    },
    /// A write to a local the language owns rather than the body -- a `foreach` iteration variable
    /// (rebound from the collection each pass, 15.8.4) or a `using` resource (disposed on the way
    /// out, 15.13) -- or to a member of one. The message names which kind of local it is. Four
    /// codes, measured:
    ///
    /// | the write | the local | a member of it |
    /// |---|---|---|
    /// | assigned or stepped | `CS1656` | `CS1654` |
    /// | by reference, returned by reference included | `CS1657` | `CS1655` |
    ReadonlyLocalWrite {
        /// The local's name.
        name: Box<str>,
        /// What holds it, as the message quotes it (`foreach iteration variable`).
        kind: &'static str,
        /// Whether the write reaches a MEMBER of the local rather than the local itself.
        member: bool,
        /// What the write does with it.
        write: WriteUse,
    },
    /// `CS1612`: a member of a value that a property, an indexer or a method returned is written --
    /// `c.P.X = 5` with `P` of a struct type. The value is a copy, so the write would land in it.
    ReturnValueNotVariable {
        /// The member that returned it, as csc renders it: `Holder.P`, `Holder.Get()`,
        /// `Holder.this[int]`.
        member: Box<str>,
    },
    /// `CS0445`: a member of an unboxed value is written -- `((S)o).X = 5`. The unboxing yields a
    /// copy of the boxed value, not the box's contents.
    UnboxingResultNotVariable,
    /// `CS0117`: the type does not contain a definition for the named member.
    MemberNotFound {
        /// The type the member was looked for on.
        type_name: Box<str>,
        /// The member name that was not found.
        member: Box<str>,
    },
    /// `LAM0002`: the member EXISTS on a referenced type and this build could not decode its
    /// signature, so it could not be bound.
    ///
    ///
    /// Today this means a generic signature (ECMA-335 4th ed II.23.2.1 -- the extra leading
    /// `GenParamCount` the decoder refuses rather than misreading).
    MemberSignatureNotSupported {
        /// The type the member was looked for on.
        type_name: Box<str>,
        /// The member name, as the assembly spells it.
        member: Box<str>,
    },
    /// `CS1739`: a named argument names a parameter the chosen overload does not have.
    ///
    NoParameterNamed {
        /// The method, as csc spells it in this message: the bare name.
        method: Box<str>,
        /// The name that matched no parameter.
        name: Box<str>,
    },
    /// `CS1744`: a named argument names a parameter a POSITIONAL argument already filled.
    ///
    /// Separate from [`Self::NoParameterNamed`] because the name is perfectly good -- the fault is
    /// that the call supplies that parameter twice, and saying "no parameter named 'a'" about a
    /// parameter plainly called `a` would send the reader looking for a spelling mistake.
    NamedArgumentUsedPositionally {
        /// The name that collided.
        name: Box<str>,
    },
    /// `CS8323`: a named argument out of its parameter's position, followed by an unnamed one.
    ///
    /// From C# 7.2 a named argument MAY be followed by positional ones -- but only when it sits in
    /// its own parameter's position, because the arguments after it are counted from where it is.
    /// `M(a: 1, 2)` is fine and `M(b: 1, 2)` is this: the `2` would have to be argument two and
    /// argument one at once.
    NamedArgumentOutOfPosition {
        /// The name that is out of position.
        name: Box<str>,
    },
    /// `CS1738`: a named argument followed by an unnamed one, below C# 7.2.
    ///
    NonTrailingNamedArgument,
    /// `CS1501`: no overload of the method takes the given number of arguments.
    NoOverloadForArgumentCount {
        /// The method name.
        method: Box<str>,
        /// The number of arguments supplied.
        count: u32,
    },
    /// `CS0518`: a predefined type's backing `System` type is not defined or imported --
    /// the compilation has a corlib, but that corlib does not declare this type (e.g. a
    /// no-float corlib and `double`).
    PredefinedTypeMissing {
        /// The backing type's full name, e.g. `System.Double`.
        full_name: Box<str>,
    },
    /// `CS0190`: a bare `__arglist` outside a vararg member's body.
    ArglistOutsideVarargMethod,
    /// `CS0226`: an `__arglist(...)` expression somewhere other than the final argument
    /// of a call or object creation.
    ArglistOutsideCall,
    /// `CS7036`: a call to a vararg member supplied no `__arglist(...)` at the sentinel
    /// position (csc reports the sentinel as a missing required parameter).
    NoArgumentForArglist {
        /// The member's display signature, e.g. `P.M(int, __arglist)`.
        method: Box<str>,
    },
    /// `CS7036`: a call supplied too FEW arguments and exactly ONE candidate exists, so csc
    /// names the first parameter left without an argument instead of reporting a bare count
    /// mismatch. With two or more candidates it falls back to the count (`CS1501` for a method,
    /// `CS1729` for a constructor) -- measured, both ways.
    MissingArgumentForParameter {
        /// The first parameter with no corresponding argument.
        parameter: Box<str>,
        /// The candidate's display signature, e.g. `B.B(int)` or `C.M(int, out int)`.
        method: Box<str>,
    },
    /// `CS1620`: an argument reached a by-reference parameter under the WRONG modifier --
    /// `out` where the parameter is `ref`, or the reverse. Both spellings give the argument
    /// the same `ByRef` type, so overload resolution cannot tell them apart and the call
    /// resolves; only the parameter's recorded mode distinguishes them. csc names the mode
    /// the PARAMETER wants, not the one the argument wrote.
    ///
    ArgumentModeRequired {
        /// The 1-based argument position.
        index: u32,
        /// The keyword the parameter requires -- `ref` or `out`.
        keyword: Box<str>,
    },
    /// `CS0663`: two members differ ONLY in whether a by-reference parameter is `ref` or `out`.
    /// Both spellings give the parameter the same by-reference type, so they do not overload --
    /// and csc gives that its own code rather than the generic duplicate-member one, because the
    /// repair is different: one of the two modifiers has to change, not one of the signatures.
    ///
    /// It is also the rule that makes `CS1620` single-valued: a resolved call's by-reference
    /// parameter has exactly one mode, so "which keyword did the parameter want" has one answer.
    OverloadDiffersOnlyByRefOut {
        /// The declaring type.
        type_name: Box<str>,
        /// `method` or `constructor` -- csc changes the noun.
        member_kind: &'static str,
        /// The modifier on the LATER declaration. csc names this one first.
        current: Box<str>,
        /// The modifier on the earlier one.
        previous: Box<str>,
    },
    /// `CS1615`: an argument carried a `ref`/`out` modifier its parameter does not take. The
    /// mirror of [`Self::ArgumentModeRequired`], and it names the keyword the ARGUMENT wrote
    /// rather than one the parameter wants -- the parameter wants none.
    ArgumentModeForbidden {
        /// The 1-based argument position.
        index: u32,
        /// The keyword the argument carried -- `ref` or `out`.
        keyword: Box<str>,
    },
    /// `CS1503`: an argument has no implicit conversion to its parameter type.
    ArgumentConversion {
        /// The 1-based argument position.
        index: u32,
        /// The argument's type.
        from: Box<str>,
        /// The parameter's type.
        to: Box<str>,
    },
    /// `CS0121`: a call is ambiguous between two or more overloads.
    AmbiguousCall {
        /// The method name.
        method: Box<str>,
    },
    /// `CS7007`: a `using static` directive names a NAMESPACE. Its operand is a `type_name`
    /// (13.5.4), and the whole content of the mistake is that one word: the same text without
    /// `static` is a correct namespace import, which is why csc's message suggests it.
    UsingStaticNamesANamespace {
        /// The name as written.
        name: Box<str>,
    },
    /// `CS0229`: a simple name is offered at the same precedence by a `using static` import and by
    /// something else in scope -- another import, or a `using`-imported type (13.5.3). Distinct
    /// from `CS0104`, which is two TYPES: csc words this one as a bare *"Ambiguity between X and
    /// Y"*, and reports it only where the name is USED.
    AmbiguousMember {
        /// One candidate's qualified name, as csc quotes it.
        first: Box<str>,
        /// The other candidate's qualified name.
        second: Box<str>,
    },
    /// `CS0122`: the member is inaccessible due to its protection level.
    Inaccessible {
        /// The qualified member name.
        member: Box<str>,
    },
    /// `CS0181`: an attribute constructor parameter whose type cannot appear in metadata as an
    /// attribute argument (24.1.3). An attribute's arguments are baked into the assembly, so the
    /// legal set is what the metadata blob can encode.
    InvalidAttributeParameterType {
        /// The parameter's declared name, as csc quotes it.
        parameter: Box<str>,
        /// The parameter's type.
        type_name: Box<str>,
    },
    /// `CS0617`: a named attribute argument naming a member that exists and is reachable but can
    /// never be assigned in an attribute -- a non-public, static, readonly or const field; a
    /// property that is not public, is static, or lacks an accessor; a method; a nested type.
    NotAValidNamedAttributeArgument {
        /// The member name as written, unqualified -- csc names it bare here.
        name: Box<str>,
    },
    /// `CS1540`: a `protected` instance member reached from a derived class through a qualifier
    /// whose type is not that class or one derived from it (10.5.3). Deriving from a class grants
    /// access to its protected members *through instances of the deriving class* -- not through an
    /// arbitrary instance of the base, which need not be one of ours.
    ProtectedQualifier {
        /// The qualified member name.
        member: Box<str>,
        /// The static type of the qualifier the access was written through.
        qualifier: Box<str>,
        /// The type the access is written in, as csc names it.
        accessing: Box<str>,
    },
    /// `CS0070`: a field-like event used from outside its declaring type anywhere other
    /// than the left of `+=`/`-=`.
    EventOutsideAddRemove {
        /// The qualified event name.
        event: Box<str>,
        /// The type that declares the event, where its other uses are allowed.
        declaring: Box<str>,
    },
    /// `CS0139`: a `break`/`continue` with no enclosing loop (or switch, for `break`).
    NoEnclosingLoop,
    /// `CS0017`: the program declares more than one entry point (two or more valid `static Main`).
    MultipleEntryPoints,
    /// `CS5001`: an EXECUTABLE target declares no usable entry point.
    ///
    NoEntryPoint,
    /// `CS7022` (a warning): a method that would be an entry point is ignored, because the
    /// program's TOP-LEVEL STATEMENTS are its entry point (C# 9). One per such method, at its name.
    TopLevelStatementsIgnoreMain {
        /// The ignored method as csc names it: its enclosing types, dotted, then `Main` and its
        /// parameter types -- `C.Main()`, `O.I.Main(string[])`.
        method: Box<str>,
    },
    /// `CS8801`: code outside the top-level statements names a local variable or local function
    /// they declare. Their outermost names are found before the global namespace's own, so such a
    /// name is an error rather than whatever it would otherwise mean (C# 9).
    TopLevelLocalUsedOutside {
        /// The local's name.
        name: Box<str>,
    },
    /// `CS8802`: several compilation units have top-level statements; only one may (C# 9).
    /// Reported in each of them, at its first statement.
    TopLevelStatementsInSeveralUnits,
    /// `CS8805`: a library is compiled from a program with top-level statements, which are an
    /// entry point and need an executable (C# 9). Reported at the first statement.
    TopLevelStatementsNeedExecutable,
    /// `CS0428`: a method group is used where a non-delegate type is expected (it was not
    /// invoked and does not convert to the target).
    MethodGroupToNonDelegate {
        /// The method group's name.
        method: Box<str>,
        /// The non-delegate target type.
        target: Box<str>,
    },
    /// `CS0150`: a constant value was expected. Kept for the positions csc still reports it in;
    /// a `case` label is [`Self::ConstantOfTypeExpected`], which names the governing type.
    ConstantExpected,
    /// `CS9135`: a `case` label that is not a constant of the switch's governing type. csc quotes
    /// that type, which is what separates this from the bare [`Self::ConstantExpected`] -- measured
    /// at every rung from C# 5 to `latest`, all of which answer CS9135 here.
    ConstantOfTypeExpected {
        /// The governing type, as the message quotes it.
        ty: Box<str>,
    },
    /// `CS1525`: a term that cannot begin an expression at all, with the term quoted as csc
    /// quotes it -- `Invalid expression term 'int'`.
    ///
    /// Distinct from [`Self::ExpressionHasNoName`], and the pair is measured: `nameof(int)` is
    /// this and `nameof(Int32)` is `"Int32"`. A predefined-type KEYWORD never reaches the question
    /// `CS8081` answers, because it is not an expression to begin with.
    ///
    /// The parser has a `CS1525` of its own that renders without the term; this one exists because
    /// the binder is where the offending term is still in hand.
    InvalidExpressionTerm {
        /// The term, as written -- `int`, `void`.
        term: Box<str>,
    },
    /// `CS8081`: a `nameof` operand that has no name -- a literal, a call, an element access, an
    /// operator expression, `typeof(T)`, a bare `this`, or a PARENTHESIZED name.
    ///
    /// The parenthesized form belongs in that list: `nameof(a)` is `"a"` and `nameof((a))` is
    /// this diagnostic. Parentheses make an expression, and an expression is what does not have a
    /// name.
    ExpressionHasNoName,
    /// `CS0152`: a `switch` has two labels with the same value (or two `default`s).
    DuplicateCaseLabel {
        /// The duplicated label, rendered as `case 5` or `default`.
        label: Box<str>,
    },
    /// `CS0163`: control can fall off the end of a non-empty `switch` section into
    /// the next (C# forbids implicit fall-through).
    SwitchFallThrough {
        /// The offending section's LAST label, rendered as `case 5:` or `default:`.
        label: Box<str>,
    },
    /// `CS8070`: control can fall out of the switch entirely, because the offending
    /// section is the LAST one and so has no following section to fall into. The
    /// first-edition rule is the same one behind [`Self::SwitchFallThrough`] (a switch
    /// section's end point must not be reachable); only the reported code differs.
    SwitchFallOutFinal {
        /// The final section's LAST label, rendered as `case 5:` or `default:`.
        label: Box<str>,
    },
    /// `CS0128`: a local variable of this name is already declared in this scope.
    DuplicateLocal {
        /// The redeclared name.
        name: Box<str>,
    },
    /// `CS0136`: a local would shadow one already in an enclosing scope, which C#
    /// forbids.
    LocalShadowsEnclosing {
        /// The shadowing name.
        name: Box<str>,
    },
    /// `CS0412` reports a parameter or a local named after a type parameter of its method
    /// (ECMA-334 4th ed 10.3, Declarations).
    LocalConflictsWithMethodTypeParameter {
        /// The name shared by the two declarations.
        name: Box<str>,
    },
    /// `CS8978`: `receiver?.M` naming a METHOD GROUP. A method group is not a value, so there is
    /// no nullable form of one to produce; csc's own wording is what this renders.
    MethodGroupNotNullable,
    /// CS8978 reports a conditional access whose result is a type parameter that could be
    /// either a reference type or a value type (ECMA-334 6th ed 11.7.7, Null Conditional
    /// Member Access, and 11.7.11, Null Conditional Element Access).
    ConditionalAccessTypeCannotBeNullable {
        /// The name of the type parameter returned by the access.
        parameter: Box<str>,
    },
    /// `CS0201`: an expression that is not assignment, call, increment, decrement, await,
    /// or object creation was used as a statement.
    IllegalStatementExpression,
    /// `CS0260`: a declaration of a type is missing the `partial` modifier while another
    /// declaration of the same type carries one (17.1.4).
    MissingPartialModifier {
        /// The type's name as csc quotes it -- `W`, or `W<T>` for a generic one.
        name: Box<str>,
    },
    /// `CS0261`: the parts of a partial type do not all declare the same KIND.
    PartialDeclarationsDifferentKinds {
        /// The type's name as csc quotes it.
        name: Box<str>,
    },
    /// `CS0262`: two parts of a partial type state different accessibilities.
    PartialDeclarationsConflictingAccessibility {
        /// The type's name as csc quotes it.
        name: Box<str>,
    },
    /// `CS0263`: two parts of a partial type name different base classes.
    PartialDeclarationsDifferentBases {
        /// The type's name as csc quotes it.
        name: Box<str>,
    },
    /// `CS0264`: the parts of a generic partial type declare differently named type parameters,
    /// or the same names in a different order.
    PartialDeclarationsTypeParameterNames {
        /// The type's name as csc quotes it, with its parameters -- `W<T>`.
        name: Box<str>,
    },
    /// `CS0265`: two parts of a generic partial type constrain one type parameter differently.
    /// A part that writes NO `where` clause for a parameter is not in conflict with one that
    /// does (measured against csc); only two DIFFERENT clauses are.
    PartialDeclarationsInconsistentConstraints {
        /// The type's name as csc quotes it, with its parameters -- `W<T>`.
        name: Box<str>,
        /// The type parameter whose constraints differ.
        parameter: Box<str>,
    },
    /// `CS0101`: the namespace already contains a definition for this type name (a
    /// duplicate type declaration -- C# 1.0 has no partial types).
    DuplicateTypeInNamespace {
        /// The namespace the type is declared in, or `<global namespace>` for the global one.
        namespace: Box<str>,
        /// The duplicated type name.
        name: Box<str>,
    },
    /// CS0277 identifies a non-public accessor that an interface implementation
    /// requires (ECMA-334 4th ed 17.6.2, Accessors).
    ImplementingAccessorNotPublic {
        /// The type that lists the interface.
        type_name: Box<str>,
        /// The accessor required by the interface.
        interface_member: Box<str>,
        /// The accessor declared by the implementing type or its base.
        member: Box<str>,
    },
    /// `CS0737`: a class member matches an interface member's signature but is not public, so it
    /// cannot implement it (13.4.4). An implicit implementation is public or it is nothing.
    InterfaceImplementationNotPublic {
        /// The class that fails to implement the interface.
        type_name: Box<str>,
        /// The interface member left unimplemented (`I.M()`).
        interface_member: Box<str>,
        /// The class member that would have implemented it (`C.M()`).
        member: Box<str>,
    },
    /// `CS0738`: a class member matches an interface member's signature and is public, but returns
    /// a different type, so it implements nothing.
    InterfaceImplementationReturnType {
        /// The class that fails to implement the interface.
        type_name: Box<str>,
        /// The interface member left unimplemented (`I.M()`).
        interface_member: Box<str>,
        /// The class member that would have implemented it (`C.M()`).
        member: Box<str>,
        /// The return type the interface requires.
        return_type: Box<str>,
    },
    /// `CS0425` reports unequal constraints on corresponding method type parameters.
    InterfaceImplementationConstraints {
        /// The type declaring the implementation.
        type_name: Box<str>,
        /// The interface method it implements.
        interface_member: Box<str>,
        /// The interface method's parameter with a different constraint set.
        parameter: Box<str>,
    },
    /// `CS0539` reports an explicit implementation with no matching interface declaration.
    ExplicitMethodNotInInterface {
        /// The qualified member written in the implementation.
        member: Box<str>,
    },
    /// `CS0460` reports a constraint clause where the method inherits its constraints.
    InheritedMethodConstraints,
    /// `CS8665` and `CS8666` report a class or struct constraint inconsistent with the inherited parameter.
    InheritedConstraintMismatch {
        /// The method parameter whose inherited constraint is being checked.
        parameter: Box<str>,
        /// True when the declaration requires a non-nullable value type.
        value_type: bool,
    },
    /// `CS0516`: a constructor's own `: this(...)` initializer selects that constructor
    /// (ECMA-334 2nd ed 17.10.1, Constructor initializers).
    ConstructorCallsItself {
        /// The constructor, as the message names it (`C.C(int)`).
        constructor: Box<str>,
    },
    /// `CS0768`: a constructor reaches itself through the `: this(...)` initializers of others
    /// (ECMA-334 5th ed 15.11.2, Constructor initializers).
    ConstructorInitializerCycle {
        /// The constructor, as the message names it (`C.C(int)`).
        constructor: Box<str>,
    },
    /// `CS1674`: a `using` resource whose type does not implement `System.IDisposable` (15.13),
    /// so there is nothing for the generated `finally` to dispose.
    UsingRequiresDisposable {
        /// The resource type, as the message names it.
        ty: Box<str>,
    },
    /// `CS0616`: a type used as an attribute that does not derive from `System.Attribute` (24.2),
    /// so it is not an attribute class at all.
    NotAnAttributeClass {
        /// The type named in the attribute, as the message quotes it.
        type_name: Box<str>,
    },
    /// `CS1614`: an attribute name that names an attribute class both as written and with
    /// `Attribute` appended (21.3), so which one is meant cannot be decided.
    AmbiguousAttribute {
        /// The name as written.
        name: Box<str>,
        /// The class the name names as written.
        written: Box<str>,
        /// The class the name names with `Attribute` appended.
        suffixed: Box<str>,
    },
    /// `CS0579`: the same attribute is applied twice to one target (24.2).
    DuplicateAttribute {
        /// The attribute's simple name, as the message quotes it.
        name: Box<str>,
    },
    /// `CS0182`: an attribute argument that is not a constant, a `typeof`, or an array creation.
    /// An attribute is baked into metadata, so nothing evaluated at run time can supply one.
    NonConstantAttributeArgument,
    /// CS0416 reports an open type in an attribute argument (ECMA-334 4th ed 24.2,
    /// Attribute specification).
    OpenTypeInAttributeArgument {
        /// The open type named by the argument.
        ty: Box<str>,
    },
    /// `CS9244`: a BY-REF-LIKE type used as a type argument.
    ///
    ///
    /// C# 13's `allows ref struct` lifts this for a parameter that opts in. No rung this
    /// compiler supports reaches it -- the ladder stops at C# 11 -- so the refusal is
    /// unconditional here rather than gated.
    ByRefLikeTypeArgument {
        /// The by-ref-like type argument, as csc renders it.
        argument: Box<str>,
        /// The type parameter it was passed for.
        parameter: Box<str>,
        /// The generic type or method that declares the parameter.
        declaration: Box<str>,
    },
    /// `CS8345`: a field, or an auto-implemented property, whose type is BY-REF-LIKE where it is
    /// not an instance member of a `ref struct` (C# 7.2).
    ///
    ByRefLikeFieldType {
        /// The by-ref-like type, as csc renders it in the message.
        ty: Box<str>,
    },
    /// `CS8115`: a throw expression where the language does not admit one (C# 7.0). It stands in
    /// the right operand of `??` and in either arm of `?:`, and nowhere else -- a PARENTHESIZED
    /// one, `s ?? (throw e)`, is refused too, measured.
    ///
    ThrowExpressionNotAllowed,
    /// `CS0227`: the source contains `unsafe` but the compilation was not given `/unsafe`. The
    /// language supports unsafe code in full; a compilation opts IN to containing it, exactly as
    /// csc requires.
    UnsafeCodeRequiresOption,
    /// `CS0214`: a `stackalloc`'s pointer reading outside an unsafe context -- a type or member
    /// declared `unsafe`, or an `unsafe` block. Only the `stackalloc` is checked; a pointer TYPE
    /// written in a safe context is not yet.
    PointerInSafeContext,
    /// The operand of `sizeof` requires an unsafe context
    /// (ECMA-334 2nd ed 25.5, Pointers in expressions).
    SizeofRequiresUnsafe {
        /// The type whose size the expression requests.
        type_name: Box<str>,
    },
    /// `CS0242`: a pointer to an unknown type cannot be used in arithmetic
    /// (ECMA-334 2nd ed 25.2, Pointer types).
    VoidPointerArithmetic,
    /// `CS0208`: a `stackalloc` of a managed type. The block is raw memory the collector never
    /// scans, so an element that holds a reference, at any depth, cannot live in it.
    ManagedTypeAddress {
        /// The element type, as csc names it.
        type_name: Box<str>,
    },
    /// `CS0255`: a `stackalloc` in a `catch` or `finally` block, where the CLI does not allow
    /// `localloc` (ECMA-335 III.3.47). A lambda's body is a function of its own, so one written
    /// in such a block is not inside it.
    StackAllocInHandler,
    /// `CS0247`: a `stackalloc` whose count is a negative constant.
    StackAllocNegativeSize,
    /// `CS0826`: an implicitly typed array or `stackalloc[] { ... }` whose elements share no
    /// best common type -- none at all when the initializer is empty.
    NoBestTypeForImplicitArray,
    /// `CS1586`: a `stackalloc` whose brackets are empty with no initializer to count.
    ArrayCreationNeedsSize,
    /// `CS8346`: a `stackalloc` converted to a type it does not convert to -- anything but a
    /// pointer, or a `Span<T>`/`ReadOnlySpan<T>` over its own element type.
    StackAllocConversion {
        /// The element type the `stackalloc` names.
        element: Box<str>,
        /// The type it was converted to.
        target: Box<str>,
    },
    /// `CS8353`: a `stackalloc` into a span reaching a place that outlives the method -- a
    /// `return`, or a store into anything but a local that already holds stack memory.
    StackAllocEscapes {
        /// The span type, as csc names it.
        type_name: Box<str>,
    },
    /// `CS8352`: a local that holds stack memory (a `stackalloc`'s span, or another such local's)
    /// reaching a place that outlives the method.
    StackBoundLocalEscapes {
        /// The local.
        name: Box<str>,
    },
    /// `CS0133`: a `const` field's initializer is not a constant expression. Its value is baked
    /// into every use site (17.4.2), so nothing evaluated at run time can supply it.
    NonConstantFieldInitializer {
        /// The field, qualified as the message names it (`C.Value`).
        field: Box<str>,
    },
    /// `CS0134`: a constant of a reference type other than string has a non-null initializer.
    /// Only null is permitted (ECMA-334 2nd ed 17.3; 4th ed 17.3; C# 3.0 spec, 10.4;
    /// C# 4.0 spec, 10.4; ECMA-334 5th ed 15.4; 6th ed 14.4; 7th ed 15.4).
    NonNullReferenceConstant {
        /// The constant's name.
        name: Box<str>,
        /// The declared reference type.
        ty: Box<str>,
    },
    /// `CS1019`: an operator declared in a unary form takes other than one parameter -- here, a
    /// conversion operator, which is always unary (17.9.4).
    OverloadableUnaryOperatorExpected,
    /// `CS1017`: a `catch` clause after the general one. A general `catch` catches every
    /// exception (15.10), so a clause behind it could never run.
    CatchAfterGeneralCatch,
    /// `CS0556`: a user-defined conversion that neither converts to nor from the type declaring
    /// it. A conversion operator exists to bridge ITS type and another (17.9.4).
    ConversionMustInvolveEnclosingType,
    /// `CS1579`: a `foreach` collection that is not enumerable -- it declares no public
    /// `GetEnumerator` and is not an array (15.8.4), so the loop has nothing to iterate.
    ForEachNotEnumerable {
        /// The collection's type, as the message names it (twice).
        ty: Box<str>,
    },
    /// `CS0202`: a selected GetEnumerator return type does not supply the enumerator pattern.
    ForEachInvalidEnumerator {
        /// The selected enumerator's type.
        enumerator: Box<str>,
        /// The collection type declaring GetEnumerator.
        collection: Box<str>,
    },
    /// `CS1536`: a parameter declared `void`. `void` is the absence of a value, so it names no
    /// storage a parameter could hold -- the same reason a `void` local is `CS1547`.
    VoidParameter,
    /// `CS0847`: a rectangular array initializer list has the wrong length -- it disagrees either
    /// with the written dimension or with the other lists at its level (19.6). The shape is
    /// rectangular, so every list at one level holds the same count.
    ArrayInitializerLength {
        /// The length the list was required to have.
        length: u64,
    },
    /// CS0846: an initializer for a higher-rank array omitted a nested list.
    NestedArrayInitializerExpected,
    /// CS0623: a brace initializer appeared where an element expression was required.
    UnexpectedArrayInitializer,
    /// `CS0153`: a `goto case` outside any `switch`. The target is a case of the enclosing
    /// switch (15.10), so outside one it names nothing.
    GotoCaseOutsideSwitch,
    /// `CS0156`: a bare `throw;` outside a `catch` clause. It re-throws the exception being
    /// handled (15.9.5), and outside a catch there is none in flight.
    RethrowOutsideCatch,
    /// `CS0157`: a `return`, `break` or `continue` that would transfer control out of a
    /// `finally` block. A finally runs precisely because control is already leaving (15.10).
    ControlLeavesFinally,
    /// `CS1537`: two `using` directives in one namespace give the same alias. An alias names one
    /// type (10.4.1), so the second declares nothing.
    DuplicateUsingAlias {
        /// The repeated alias.
        alias: Box<str>,
    },
    /// `CS0105`, a warning: one list of `using` directives -- a file's, `global` ones first, or a
    /// namespace body's -- imports the same namespace or the same type a second time. The second
    /// directive adds nothing, and the program means what it meant without it.
    RepeatedUsingDirective {
        /// The namespace, or the type as written after its namespace.
        name: Box<str>,
    },
    /// `CS0138`: a namespace `using` directive names a type. The directive imports a namespace's
    /// members, and a type's are imported by `using static`.
    UsingNamespaceNamesAType {
        /// The type as written after its namespace.
        name: Box<str>,
    },
    /// `CS0020`: a division or remainder by a constant zero. The operation has no value, and it is
    /// a compile-time fact rather than a run-time one.
    DivisionByConstantZero,
    /// `CS0185`: the operand of a `lock` is a value type. A monitor is taken on a reference
    /// (15.12); boxing a value would lock a fresh box each time and guard nothing.
    LockRequiresReferenceType {
        /// The operand's type, as the message names it.
        ty: Box<str>,
    },
    /// `CS0144`: `new` on an abstract class or an interface. Neither can be instantiated
    /// (14.5.10.1) -- there is no complete implementation to construct.
    CannotCreateAbstractInstance {
        /// The abstract type named, as the message spells it.
        type_name: Box<str>,
    },
    /// `CS1919`: `new` on a pointer type. The type of an object creation is a class type or a
    /// value type (ECMA-334 2nd ed 14.5.10.1, Object creation expressions), or from C# 2 a type
    /// parameter too (4th ed 14.5.10.1, Object creation expressions), and a pointer type is a
    /// separate category of types, none of them (2nd ed 25.2, Pointer types).
    PointerTypeInObjectCreation {
        /// The pointer type, as the message spells it.
        type_name: Box<str>,
    },
    /// `CS0515`: a static constructor declares an accessibility modifier. It is never called by
    /// user code -- the runtime runs it -- so it has no accessibility to declare (17.11).
    StaticConstructorAccessibility {
        /// The static constructor, as the message names it (`C.C()`).
        member: Box<str>,
    },
    /// `CS1520`: a member that is not a constructor and declares no return type. A method
    /// declaration whose name does not repeat the enclosing type's is missing its return type
    /// (17.5), which is how csc reads it.
    MethodMustHaveReturnType,
    /// `CS0527`: a type in a struct's or interface's base list is not an interface. Neither may
    /// name a base class (11.2, 13.1.3) -- a struct's is always `System.ValueType`.
    BaseTypeNotInterface {
        /// The offending base type, as the message names it.
        base: Box<str>,
    },
    /// `CS0574`: a destructor's name does not repeat its class's. A destructor is named for the
    /// type it finalizes (17.12), so any other name declares nothing.
    DestructorNameMismatch,
    /// `CS0575`: a destructor declared somewhere other than a class. Only a class is finalized
    /// (17.12); a struct has no finalizer slot.
    DestructorNotInClass,
    /// `CS0100`: a parameter list declares the same name twice. The parameters of a member share
    /// one declaration space (10.3), so the second is not a new parameter.
    DuplicateParameterName {
        /// The repeated parameter name.
        name: Box<str>,
    },
    /// `CS0102`: the type already contains a definition for this member name.
    DuplicateMember {
        /// The type that declares it twice.
        type_name: Box<str>,
        /// The duplicated member name.
        member: Box<str>,
    },
    /// CS8851 warns when a record declares strongly typed `Equals` without declaring
    /// `GetHashCode()` (C# 9.0 proposal, Records, Equality members).
    RecordEqualsWithoutGetHashCode {
        /// The record's simple name.
        name: Box<str>,
    },
    /// CS8859 reports a member named `Clone` in a record (C# 9.0 proposal, Records).
    RecordMemberNamedClone,
    /// CS8862 reports a missing `this` initializer in a positional record's secondary
    /// constructor (C# 9.0 proposal, Records, Primary Constructor).
    RecordConstructorMustChainToThis,
    /// `CS8869`: a record declares `GetHashCode()` or `ToString()` without overriding `object`'s.
    RecordMemberNotOverriding {
        /// The member, as `R.ToString()`.
        member: Box<str>,
    },
    /// `CS8872`: a record that is not sealed declares a member of a generated signature that a
    /// derived record could not override.
    RecordMemberNotOverridable {
        /// The member, as `R.Equals(R)`.
        member: Box<str>,
    },
    /// `CS8873`: a record declares a member of a generated signature that is not public.
    RecordMemberNotPublic {
        /// The member, as `R.Equals(R)`.
        member: Box<str>,
    },
    /// `CS8874`: a record declares a member of a generated signature with another return type.
    RecordMemberReturn {
        /// The member, as `R.Equals(R)`.
        member: Box<str>,
        /// The type it must return.
        expected: &'static str,
    },
    /// `CS8877`: a record declares a member of a generated signature as static.
    RecordMemberStatic {
        /// The member, as `R.Equals(R)`.
        member: Box<str>,
    },
    /// `CS0111`: the type already defines a method with the same name and parameter
    /// types (a duplicate, not a valid overload).
    DuplicateMethod {
        /// The type that declares it twice.
        type_name: Box<str>,
        /// The duplicated method name.
        member: Box<str>,
    },
    /// `CS0140`: two labels in the same method body share a name.
    DuplicateLabel {
        /// The duplicated label.
        label: Box<str>,
    },
    /// `CS0159`: a `goto` targets a label that does not exist in scope.
    UndefinedLabel {
        /// The label the `goto` named.
        label: Box<str>,
    },
    /// `CS0164` (warning): a declared label that no `goto` targets.
    UnreferencedLabel,
    /// `CS0500`: an `abstract` method declares a body.
    AbstractMethodWithBody {
        /// The method name.
        member: Box<str>,
    },
    /// `CS0273`: an accessor's own access modifier is not STRICTLY more restrictive than the
    /// property or indexer it belongs to (10.7.2).
    ///
    AccessorAccessibilityNotMoreRestrictive {
        /// The accessor's qualified name (`C.P.set`).
        accessor: Box<str>,
        /// The property or indexer's qualified name (`C.P`).
        property: Box<str>,
    },
    /// `CS0274`: both accessors of one property or indexer carry an access modifier.
    ///
    /// One of the two must keep the property's own accessibility, or the property would have no
    /// declared accessibility that any of its accessors uses.
    AccessorAccessibilityOnBothAccessors {
        /// The property or indexer's qualified name (`C.P`).
        property: Box<str>,
    },
    /// `CS0276`: an accessor carries an access modifier on a property or indexer that declares only
    /// one accessor -- there is nothing for it to be more restrictive *than* in a useful sense, and
    /// the property's own modifier already says it.
    AccessorAccessibilityNeedsBothAccessors {
        /// The property or indexer's qualified name (`C.P`).
        property: Box<str>,
    },
    /// `CS0442`: a `private` accessor on an ABSTRACT property (an interface's included, since its
    /// members are implicitly abstract) -- no derived type could ever implement it.
    AbstractPropertyHasPrivateAccessor {
        /// The accessor's qualified name (`I.P.set`).
        accessor: Box<str>,
    },
    /// `CS8051`: an automatically implemented property declares a `set` accessor and no `get`.
    ///
    AutoPropertyMustHaveGetAccessor,
    /// `CS0501`: a non-abstract, non-extern method in a class or struct declares no body.
    MethodMustHaveBody {
        /// The method's qualified signature (`C.M()`).
        method: Box<str>,
    },
    /// A language feature outside the dialect being compiled -- an automatically-implemented
    /// property (C# 3.0), a `static` class (C# 2.0), and so on. lcsc GATES every feature above the
    /// selected version, even ones whose emit path is already implemented -- see the
    /// `GATED FEATURE (ISO-N)` markers.
    ///
    /// **THE CODE IS NOT FIXED. It names the version being COMPILED**, not the one the feature
    /// needs: `CS8022` at C# 1, `CS8023` at C# 2, and so on up to `CS8059` at C# 6 -- see
    /// [`LanguageVersion::feature_gate_code`] for the measured table. The REQUIRED version appears
    /// only in the message. A single hard-coded code was right while ISO-1 was the only selectable
    /// dialect and becomes wrong the moment a second one exists, which is why `current` is carried
    /// here rather than assumed at the format site.
    FeatureRequiresLaterVersion {
        /// The feature name (e.g. "automatically implemented properties").
        feature: Box<str>,
        /// The minimum C# version, as rendered (e.g. "C# 3.0").
        required: Box<str>,
        /// The version being compiled, which selects both the code and the message's "in C# N".
        current: LanguageVersion,
    },
    /// `LAM0001`: the selected dialect PERMITS this construct and this build cannot produce it.
    ///
    /// **Deliberately covers two causes with one message, because they are one fact to the person
    /// reading it**: the feature is not implemented, or a capability knob turned it off. Either way
    /// this build cannot compile the construct, and which of the two it is changes nothing they can
    /// do about it in the source. That is also why the text must not say "yet" -- it would be wrong
    /// for the knob case, and a knob is a supported configuration rather than a gap.
    ///
    /// **It exists because [`Self::FeatureRequiresLaterVersion`] would be a LIE here.** Telling
    /// someone to "use language version 7 or greater" when they already passed exactly that sends
    /// them looking for a switch that cannot help. The message names the permitting dialect
    /// precisely so they stop suspecting the language version.
    FeatureNotInThisBuild {
        /// The construct being refused -- csc's noun where csc's noun is exactly the missing
        /// construct, and the construct itself where csc's covers something built
        /// ([`lamella_syntax::version::Feature::refusal_description`]).
        feature: Box<str>,
        /// The dialect that permits the construct -- the one the user already selected.
        permitted_by: LanguageVersion,
        /// What to write instead, appended as its own sentence, where this build has one.
        instead: Option<&'static str>,
    },
    /// `CS0626` (warning): an `extern` member carries no attributes, so nothing says where its
    /// implementation comes from.
    ///
    ExternMemberHasNoAttributes {
        /// The member, as csc renders it: `C.M()`, `C.P.get`, `C.operator +(C, C)`, `C.~C()`.
        member: Box<str>,
    },
    /// `CS0824` (warning): an `extern` CONSTRUCTOR, which gets its own code and a much shorter
    /// message than [`Self::ExternMemberHasNoAttributes`] -- csc says only that it is marked
    /// external, with no advice about `DllImport`.
    ExternConstructor {
        /// The constructor, as csc renders it: `C.C()`.
        member: Box<str>,
    },
    /// `CS0179`: an `extern` member declares a body. The modifier says the implementation comes
    /// from elsewhere, so a body here is two answers to one question.
    ExternMemberHasBody {
        /// The member, as csc renders it.
        member: Box<str>,
    },
    /// `CS8121`: a pattern's type can never be the operand's -- `int x; x is long v`.
    ///
    /// **THE TEST IS NOT "IS THERE A CONVERSION", IT IS "IS THERE A *RUN-TIME* ONE".** `int`
    /// converts to `long`, implicitly and at compile time, and the pattern is still refused: a
    /// pattern asks what an object IS, and no `int` is ever a `long` at run time. So the
    /// conversions that qualify are identity, reference, boxing and unboxing -- the ones a type
    /// test can actually perform -- and the numeric ones do not.
    PatternTypeUnreachable {
        /// The operand's type, as csc renders it.
        from: Box<str>,
        /// The pattern's type.
        to: Box<str>,
    },
    /// `CS8117`: a pattern was matched against something with no value -- `V() switch { .. }`
    /// where `V` returns `void`.
    ///
    /// Its own code rather than `CS0151` (the switch STATEMENT's governing-type error), because a
    /// switch EXPRESSION has no governing-type list: it matches patterns, and `object` governs one
    /// perfectly well. The only operand it refuses is one that produced nothing.
    PatternOperandHasNoValue {
        /// The operand's type, as csc renders it (`void`).
        found: Box<str>,
    },
    /// `CS8509`: a switch expression has no arm that matches every remaining value, so it can
    /// fall off the end and throw.
    ///
    /// **A WARNING, NOT AN ERROR** -- the program compiles and runs, and only an unmatched value
    /// reaches the throw.
    ///
    /// The binder recognizes an unguarded discard arm and a pair of unguarded
    /// constant patterns that cover both values of a Boolean subject.
    SwitchExpressionNotExhaustive,
    /// `CS8506`: a switch expression's arms have no type in common, and nothing converts the
    /// expression to one.
    ///
    /// **A CONTEXT THAT CONVERTS THE EXPRESSION SUPPLIES THE TYPE INSTEAD.** A switch expression
    /// is target-typed, so `object M(int x) => x switch { 1 => "s", _ => 2 };` is a legal program:
    /// each arm converts to `object` and no common type is needed. `var v = x switch { 1 => "s",
    /// _ => 2 };` has no target, and that is this diagnostic.
    SwitchExpressionNoBestType,
    /// The type a non-exhaustive switch expression must throw is not in scope.
    ///
    /// The language says a switch expression that matches no arm throws
    /// `System.Runtime.CompilerServices.SwitchExpressionException`. A reference set without it --
    /// this project's own corlib today -- cannot express that, and the honest answer is to name
    /// the missing type rather than to throw something else or to fall off the end.
    SwitchExpressionExceptionMissing,
    /// `CS8116`: a pattern names a NULLABLE type -- `o is int? n`.
    ///
    NullableTypeInPattern {
        /// The nullable type as written, rendered `T?` whichever spelling was used.
        nullable: Box<str>,
        /// Its underlying type -- what the message tells the reader to write instead.
        underlying: Box<str>,
    },
    /// `CS8632`, a WARNING: a `?` annotates a reference type where nullable annotations are
    /// disabled -- with no `/nullable`, after `#nullable disable`, or under `#nullable enable
    /// warnings`. The type is the annotated one either way; what is missing is the context the
    /// annotation belongs in. Reported at the `?`.
    NullableAnnotationOutsideContext,
    /// `CS8627`: at C# 8.0, `T?` over a type parameter not known to be a value type or a
    /// NON-NULLABLE reference type. C# 9.0 admits it as an annotation. Reported at the type's start.
    ///
    NullableUnconstrainedTypeParameter,
    /// `CS8639`: `typeof` of a nullable reference type, `typeof(string?)`. The annotation is not
    /// part of the type, so there is no `Type` object for it. Reported at `typeof`.
    TypeofNullableReferenceType,
    /// `CS8651`: `as` with a nullable reference type as its target, `o as string?`. Reported at
    /// the target type.
    AsNullableReferenceType {
        /// The target's underlying type, which the message tells the reader to write instead.
        underlying: Box<str>,
    },
    /// `CS8628`: an object creation of a nullable reference type, `new C?()`. Reported at `new`.
    NullableReferenceTypeInObjectCreation,
    /// `CS1521`: a base class or interface written with `?`, `class X : B?`. Reported at the base.
    InvalidBaseType,
    /// `CS8703`: an interface member, or an explicit implementation of one, declares a modifier that
    /// a later language version admits there. Every interface member is implicitly public and
    /// abstract through C# 7.3 (ECMA-334 2nd ed 20.2, Interface members), and C# 8 admits the
    /// modifiers of default interface methods. C# 11 admits `static` with `abstract`, `virtual` or
    /// `sealed` on an interface member, and `static` on an explicit implementation of such a member.
    /// So the modifier is not merely redundant: it is a later-version form, and csc gives it its own
    /// code because the repair is to delete it.
    InterfaceMemberModifier {
        /// The offending modifier, as the message names it: one word, or a two-word accessibility.
        modifier: Box<str>,
        /// The language version being compiled, which the message names.
        current: LanguageVersion,
        /// The first language version that admits the modifier there, which the message names.
        required: LanguageVersion,
    },
    /// `CS0513`: an `abstract` member is declared in a non-abstract type.
    AbstractMemberInNonAbstractType {
        /// The member's qualified signature (`C.M()`).
        member: Box<str>,
        /// The containing type's name.
        type_name: Box<str>,
    },
    /// `CS0621`: a `virtual` or `abstract` member is private (explicitly or by default).
    VirtualOrAbstractMemberIsPrivate {
        /// The member's qualified signature (`C.M()`).
        member: Box<str>,
    },
    /// `CS0106`: a modifier is not valid for the item it is applied to -- here, a
    /// non-private `virtual` or `abstract` member of a struct.
    ModifierNotValidForItem {
        /// The offending modifier keyword (`virtual` / `abstract`).
        modifier: Box<str>,
    },
    /// `CS0238`: a `sealed` member is not an `override`, so there is nothing to seal.
    SealedMemberIsNotOverride {
        /// The member's qualified signature (`C.M()` / `C.P`).
        member: Box<str>,
    },
    /// `CS8712`: an `abstract` event declared with `add`/`remove` accessor syntax. An abstract
    /// event declares a contract and has no bodies to write, so csc refuses the syntax outright
    /// rather than reporting `CS0500` twice, once per accessor.
    AbstractEventWithAccessors {
        /// The event's qualified name (`C.E`).
        member: Box<str>,
    },
    /// `CS0666`: a struct declares a `protected` (or `protected internal`) member.
    ProtectedMemberInStruct {
        /// The member's qualified name (`S.x` / `S.M()` / `S.P`).
        member: Box<str>,
    },
    /// `CS0542`: a member is named the same as its enclosing type (only a constructor may be).
    MemberNamedLikeType {
        /// The enclosing type's name (which the member illegally repeats).
        type_name: Box<str>,
    },
    /// `CS0132`: a static constructor declares parameters.
    StaticConstructorHasParameters {
        /// The constructor's qualified signature (`C.C(int)`).
        constructor: Box<str>,
    },
    /// `CS0670`: a field is declared with `void` type.
    VoidField,
    /// `CS1547`: a local variable is declared with `void` type -- `void` is not a
    /// local-variable-type (15.5.1), so the keyword "cannot be used in this context".
    VoidLocal,
    /// `CS0151`: a `switch` governing expression is not an integral type, char, string, or enum
    /// (15.7.2), and no user-defined implicit conversion reaches one.
    SwitchGoverningType,
    /// `CS8119`: a `switch` expression has no type: the null literal, a method group, a lambda
    /// expression or an anonymous method. The governing type is established by the switch
    /// expression's type (ECMA-334 2nd ed 15.7.2, The switch statement), so csc reports this at
    /// every version, before any question about the governing type.
    SwitchExpressionNotValue {
        /// What the expression is, as csc names it: `<null>`, `method group`, `lambda expression`
        /// or `anonymous method`.
        found: Box<str>,
    },
    /// `CS0236`: a field initializer references an instance member (a non-static field, method, or
    /// property) of the containing type through the implicit `this` (17.4.5) -- a field initializer
    /// runs with no instance, so there is no `this` to read it from. A static member, an external
    /// member, an instance member reached through an explicit object, and a literal are all fine.
    FieldInitializerReference {
        /// The referenced member, qualified by its declaring type (`C.first`, `C.M()`).
        member: Box<str>,
    },
    /// `CS1737`: a REQUIRED parameter follows an optional one (15.6.2.13).
    ///
    /// A `params` array is exempt: `M(int a = 1, params int[] rest)` is legal, because the
    /// trailing array is not a parameter a call has to supply.
    RequiredAfterOptionalParameter,
    /// `CS1741`: a `ref` or `out` parameter carries a default value. One message for both, which is
    /// csc's own wording -- measured on each separately.
    ByRefParameterWithDefault,
    /// `CS1751`: a `params` array carries a default value.
    ///
    /// The message says *"parameter collection"*, not *"parameter array"*.
    ParamsParameterWithDefault,
    /// `CS1736`: a default argument is not a compile-time constant.
    DefaultValueNotConstant {
        /// The parameter's declared name, which csc's message quotes.
        parameter: Box<str>,
    },
    /// `CS1750`: a default argument IS a constant but does not standard-convert to the parameter's
    /// type -- a different code from `CS1736`, and the distinction is the whole message.
    DefaultValueWrongType {
        /// The default's own type, as csc renders it -- `<null>` for the null literal.
        from: Box<str>,
        /// The parameter's declared type.
        to: Box<str>,
    },
    /// `CS8183`: `_ = null;` -- a discard takes the type of what is assigned to it, and `null` has
    /// none.
    DiscardWithoutType,
    /// `CS8209`: `_ = M();` where `M` returns nothing -- there is no value to discard.
    VoidAssignedToDiscard,
    /// `CS8120`: a switch label an earlier unguarded one already covers -- after `case Bme280 b:`,
    /// a `case Bme280 c:` can never run.
    SwitchCaseSubsumed,
    /// `CS8716`: a `default` literal stands where nothing gives it a type -- `var x = default;`,
    /// `default.ToString()`.
    DefaultLiteralNoTarget,
    /// `CS8315`: both operands of an operator are `default` literals, so neither types the other.
    DefaultLiteralAmbiguousOperator {
        /// The operator as written.
        operator: Box<str>,
    },
    /// CS8310 reports a default literal in an ordering comparison
    /// (ECMA-334 7th ed 12.12.1, General).
    DefaultLiteralOrderingOperand {
        /// The comparison operator as written in the source.
        operator: &'static str,
    },
    /// `CS8505`: a `default` literal written as a pattern -- `x is default`, `case default:`.
    DefaultLiteralPattern,
    /// `CS1763`: a parameter of a reference type has a default other than `null` -- a boxed
    /// value (`object o = 5`), or a string given to an `object`. A `string` parameter is the
    /// exception the message names.
    DefaultValueReferenceNotNull {
        /// The parameter's declared name.
        parameter: Box<str>,
        /// The parameter's declared type.
        ty: Box<str>,
    },
    /// `CS1770`: a NULLABLE parameter's default converts from a type with no constants
    /// (`S? s = default(S)`), so its `Constant` row has nothing to hold.
    DefaultValueNullableNotSimple {
        /// The default's own type, which the message names twice.
        from: Box<str>,
        /// The parameter's declared name.
        parameter: Box<str>,
    },
    /// `CS0231`: a `params` parameter is not the last parameter in the list.
    ParamsNotLast,
    /// `CS0225`: a `params` parameter is not a single-dimensional array.
    ParamsNotArray,
    /// `CS0050`-`CS0053`: a type in a public member's signature is less accessible than the member.
    InconsistentAccessibility {
        /// Where the offending type appears in the signature.
        position: SignaturePosition,
        /// The less-accessible type's qualified name.
        type_name: Box<str>,
        /// The member's qualified signature or name.
        member: Box<str>,
    },
    /// `CS0145`: a `const` field is declared without a value.
    ConstFieldRequiresValue,
    /// `CS0525`: an interface declares an instance (non-const) field.
    InterfaceCannotContainInstanceField,
    /// A write to a `readonly` field, or to a member of a struct-typed one, where the field is a
    /// value and not a variable: anywhere but a constructor of its declaring type -- the static
    /// constructor for a static field -- reached through `this` (ECMA-334 17.4.2). Twelve codes, one
    /// rule; csc picks the code by what the write does, whether the field is static, and whether the
    /// write reaches the field itself or a member of it. Measured, every cell:
    ///
    /// | the write | the field | static | a member of it | static |
    /// |---|---|---|---|---|
    /// | assigned, stepped, or a ref reassignment's source | `CS0191` | `CS0198` | `CS1648` | `CS1650` |
    /// | a `ref`/`out` operand or a `ref` local's initializer | `CS0192` | `CS0199` | `CS1649` | `CS1651` |
    /// | returned by reference | `CS8160` | `CS8161` | `CS8162` | `CS8163` |
    ReadonlyFieldWrite {
        /// The field, qualified by its declaring type (`C.s`); only the member codes quote it.
        field: Box<str>,
        /// Whether the field is static.
        is_static: bool,
        /// Whether the write reaches a MEMBER of the field rather than the field itself.
        member: bool,
        /// What the write does with it.
        write: WriteUse,
    },
    /// `CS8852`: an init-only property or indexer assigned outside the places C# 9 permits.
    InitOnlyAssignment {
        /// The property, rendered qualified by its declaring type (`Box.P`), as csc renders it.
        property: Box<str>,
    },
    /// `CS0200`: a property with no `set` accessor is assigned.
    PropertyCannotBeAssigned {
        /// The property, qualified as csc renders it (`C.P`).
        property: Box<str>,
    },
    /// A value read needs a getter (ECMA-334 2nd ed 17.6.2, Accessors).
    PropertyHasNoGetter {
        /// The qualified name of the selected property or indexer.
        property: Box<str>,
    },
    /// The use requires an accessor outside its accessibility domain
    /// (ECMA-334 4th ed 17.6.2, Accessors).
    PropertyAccessorInaccessible {
        /// The qualified name of the selected property or indexer.
        property: Box<str>,
        /// True when the diagnostic describes a read through the getter.
        getter: bool,
    },
    /// `CS8050`: an initializer on a property that is not automatically implemented -- one with a
    /// written accessor body, or an `abstract` or `extern` one, which has no backing field for the
    /// value to initialize.
    ///
    InitializerOnNonAutoProperty,
    /// `CS8053`: an instance property declared in an INTERFACE carries an initializer. An interface
    /// has no instance state and no constructor to run one in.
    InstancePropertyInitializerInInterface,
    /// `CS1061`: a member is not found on the type of an EXPRESSION (as opposed to `CS0117`, which
    /// is the same absence on a type named directly).
    ///
    ///
    /// **THE SPLIT IS MEASURED: THE RECEIVER DECIDES IT.** One program naming a missing member
    /// both ways reports one of each -- `T.Nope()` through the type is `CS0117`, and `t.Nope()` on
    /// an expression is this.
    MemberNotFoundOnExpression {
        /// The type the member was looked for on.
        type_name: Box<str>,
        /// The member name.
        member: Box<str>,
    },
    /// `CS8132`: a deconstruction's target count does not match the tuple's element count.
    ///
    ///
    /// Reported at the OPENING BRACKET of the target list, which is the same position for all
    /// three spellings: `var (a, b) = ...`, `(int a, int b) = ...` and `(a, b) = ...` (measured,
    /// one program apiece).
    DeconstructWrongCardinality {
        /// How many elements the tuple has.
        found: usize,
        /// How many variables the target list has.
        wanted: usize,
    },
    /// `CS8129`: the deconstructed value is not a tuple and its type has no usable `Deconstruct`.
    ///
    /// **"USABLE" IS THREE CONDITIONS AND THE MESSAGE NAMES TWO OF THEM**: an instance method,
    /// with exactly this many `out` parameters, returning `void`. A `static` one draws `CS0176`
    /// beside this, a non-`void` one draws this alone, and a missing one draws `CS1061` beside
    /// it -- measured, all three, and this build reaches each of those by binding the call it
    /// would have made rather than by predicting which one applies.
    MissingDeconstruct {
        /// The type that has no suitable `Deconstruct`.
        type_name: Box<str>,
        /// How many `out` parameters were wanted.
        count: usize,
    },
    /// `CS8130`: an implicitly typed deconstruction variable whose type could not be inferred.
    ///
    UninferredDeconstructionVariable {
        /// The variable that has no inferred type.
        name: Box<str>,
    },
    /// `CS8131`: the value of a deconstruction has no type, as `null`, a lambda or a method group has none, so
    /// there is nothing to take apart (ECMA-334 7th ed 12.7, Deconstruction).
    DeconstructedValueHasNoType,
    /// `CS8210`: an element of a tuple expression has no value, because it is a call of a `void` method (ECMA-334
    /// 7th ed 12.8.6, Tuple expressions).
    VoidTupleElement,
    /// `CS8123`, a warning: the tuple type that a tuple expression converts to has another name, or none, for an element that the
    /// expression names (ECMA-334 7th ed 10.2.13, Implicit tuple conversions).
    TupleElementNameIgnored {
        /// The name in the tuple expression.
        name: Box<str>,
        /// The tuple type.
        target: Box<str>,
    },
    /// `CS8135`: a tuple expression without a type of its own does not convert to the type its context gives it (ECMA-334 7th ed
    /// 12.8.6, Tuple expressions).
    TupleDoesNotConvert {
        /// How many elements the expression has.
        count: usize,
        /// The type of the context.
        target: Box<str>,
    },
    /// `CS8185`: a declaring deconstruction was written where a value is wanted.
    ///
    DeclarationNotPermitted,
    /// `CS1922`: a collection initializer targets a type that does not implement `IEnumerable`.
    ///
    NotACollectionInitializerTarget {
        /// The type being created.
        type_name: Box<str>,
    },
    /// `CS1914`: a STATIC field or property is named in an object initializer.
    ///
    StaticMemberInObjectInitializer {
        /// The member, qualified as csc renders it (`C.F`).
        member: Box<str>,
    },
    /// `CS1918`: a NESTED initializer on a property whose type is a value type.
    ///
    /// **A PROPERTY IS NOT STORAGE, AND THAT IS THE WHOLE RULE.** A nested initializer assigns
    /// into the member's existing value, which needs somewhere to assign INTO; a property answers
    /// through its getter, so a value type comes back as a copy and every member would be stored
    /// into a temporary that is discarded when the initializer ends. A value-typed FIELD carries
    /// the same syntax and is legal, because a field can be addressed.
    ValueTypePropertyInitializer {
        /// The property, qualified as csc renders it (`C.P`).
        member: Box<str>,
        /// The property's type, as csc renders it.
        type_name: Box<str>,
    },
    /// `CS9034`: a `required` member cannot be assigned -- a `readonly` field, or a property with
    /// no `set` accessor.
    ///
    /// The point of `required` is that every construction must assign the member, so a member
    /// nothing can assign is a contradiction rather than a missing assignment. Distinct from
    /// `CS0106`: `required` IS valid on a field or property, and it is this one that is not
    /// settable.
    RequiredMemberMustBeSettable {
        /// The member, qualified as csc renders it (`C.F`).
        member: Box<str>,
    },
    /// `CS9032`: a `required` member is less visible than the type that declares it.
    ///
    RequiredMemberLessVisible {
        /// The member, qualified as csc renders it (`C.F`).
        member: Box<str>,
        /// The declaring type, as csc names it at the end of the sentence.
        containing_type: Box<str>,
    },
    /// `CS9035`: an object creation leaves a `required` member unset.
    ///
    /// **MEASURED, and it is the rule people get wrong: assigning the member in the
    /// CONSTRUCTOR BODY does not satisfy it.** The only two ways are an object initializer and a
    /// constructor carrying `[SetsRequiredMembers]` -- so this is a metadata rule, not definite
    /// assignment. Reported once per unset member, at the type name of the `new`, and it names the
    /// member's DECLARING type (`B.P` for a `new D` inheriting it).
    RequiredMemberMustBeSet {
        /// The member, qualified as csc renders it (`C.P`).
        member: Box<str>,
    },
    /// `CS9036`: a `required` member is given a NESTED member or collection initializer rather
    /// than a value.
    ///
    ///
    RequiredMemberNeedsValue {
        /// The member, qualified as csc renders it (`C.F`).
        member: Box<str>,
    },
    /// `CS9030`: an `override` of a `required` member drops the `required`.
    ///
    /// `required` is part of the contract the base slot imposes on every construction, and an
    /// override cannot narrow it -- otherwise constructing the derived type would escape a
    /// requirement the base declared.
    OverrideMustBeRequired {
        /// The overriding member, qualified as csc renders it (`D.P`).
        member: Box<str>,
        /// The base member it overrides (`B.P`).
        base_member: Box<str>,
    },
    /// `CS0535`: a class does not implement an inherited interface member.
    InterfaceMemberNotImplemented {
        /// The class that is missing the implementation.
        type_name: Box<str>,
        /// The interface member it must implement (`I.M`).
        member: Box<str>,
    },
    /// `CS0115`: an `override` method matches no base-class method to override.
    NoMethodToOverride {
        /// The offending method's qualified signature (`C.M()`).
        method: Box<str>,
    },
    /// CS0462 identifies the two inherited declarations whose signatures coincide after
    /// substitution (ECMA-334 4th ed 25.1.9, Overriding and generic classes).
    AmbiguousOverrideAfterSubstitution {
        /// The first matching declaration in the generic definition.
        first: Box<str>,
        /// The second matching declaration in the generic definition.
        second: Box<str>,
        /// The type containing the override.
        owner: Box<str>,
    },
    /// `CS0506`: an `override` matches a base method that is not `virtual`, `abstract`, or
    /// `override`, so there is no slot to override.
    CannotOverrideNonVirtual {
        /// The overriding method's qualified signature (`D.M()`).
        method: Box<str>,
        /// The base member it cannot override (`B.M()`).
        base: Box<str>,
    },
    /// `CS0216`: a user-defined operator that must be declared in a PAIR was declared alone.
    /// `==`/`!=`, `<`/`>`, `<=`/`>=` and `true`/`false` each require their partner (17.9.2),
    /// so a type cannot support one direction of a comparison without the other.
    OperatorRequiresMatchingOperator {
        /// The declared operator's signature (`C.operator ==(C, C)`).
        operator: Box<str>,
        /// The partner it requires, as a source symbol (`!=`).
        partner: &'static str,
    },
    /// `CS0155`: a `catch` clause names, or a `throw` throws, a type that does not derive
    /// from `System.Exception`. Reported only when the type can be PROVEN not to (15.9.5,
    /// 15.10), so a type this compilation cannot resolve is left alone.
    CaughtTypeMustBeException,
    /// `CS0239`: an `override` whose base member is `sealed`. The base slot is overridable
    /// in principle -- it IS a virtual/override -- but `sealed` closed it (17.5.5), so no
    /// further derived class may take it.
    CannotOverrideSealed {
        /// The overriding method's qualified signature (`D.M()`).
        method: Box<str>,
        /// The sealed base member (`B.M()`).
        base: Box<str>,
    },
    /// `CS0507`: an `override` that declares a different accessibility from the member it
    /// overrides. An override takes the base member's accessibility exactly; it may neither
    /// widen nor narrow it.
    OverrideChangesAccess {
        /// The overriding method's qualified signature (`D.M()`).
        method: Box<str>,
        /// The base member's accessibility keyword, as the message quotes it (`public`).
        access: Box<str>,
        /// The base member overridden (`B.M()`).
        base: Box<str>,
    },
    /// `CS0508`: an `override`'s return type differs from the base member it overrides (C# 1.0
    /// has no covariant return types).
    OverrideReturnTypeMismatch {
        /// The overriding method's qualified signature (`D.M()`).
        method: Box<str>,
        /// The return type the override must have to match the base member.
        return_type: Box<str>,
        /// The base member overridden (`B.M()`).
        base: Box<str>,
    },
    /// `CS1715`: an `override` property or indexer whose TYPE differs from the member it
    /// overrides. The rule is the return-type rule of `CS0508` one member kind over, and csc
    /// gives it its own code and wording because a property has a type rather than a return
    /// type.
    OverridePropertyTypeMismatch {
        /// The overriding member's qualified name (`D.P`, `D.this[int]`).
        property: Box<str>,
        /// The type the override must have to match the base member.
        ty: Box<str>,
        /// The base member overridden (`B.P`).
        base: Box<str>,
    },
    /// `CS0534`: a non-abstract class does not implement an inherited abstract member.
    AbstractMemberNotImplemented {
        /// The non-abstract class missing the implementation.
        type_name: Box<str>,
        /// The inherited abstract member it must implement (`B.M()`).
        member: Box<str>,
    },
    /// `CS0146`: a circular base-class dependency (A : B, B : A).
    CircularBase {
        /// The type whose base chain is circular.
        type_name: Box<str>,
    },
    /// `CS0110`: a circular constant definition (`const A = B; const B = A;`).
    CircularConstant {
        /// The qualified const field name (`C.A`) whose evaluation is circular.
        member: Box<str>,
    },
    /// `CS0529`: a circular base-interface dependency (interface I : J, J : I).
    CircularInterface {
        /// The interface whose base-interface hierarchy is circular.
        type_name: Box<str>,
        /// The directly-inherited interface that leads back into the cycle.
        base: Box<str>,
    },
    /// `CS0523`: a struct field whose type cycles back through value-type fields to the struct
    /// itself (`struct S { S f; }`) -- an infinitely-sized layout.
    StructLayoutCycle {
        /// The qualified field name (`S.f`).
        member: Box<str>,
        /// The field's type, which cycles back to the enclosing struct.
        type_name: Box<str>,
    },
    /// `CS0266`: no implicit conversion exists, but an explicit one (a cast) does.
    ExplicitConversionExists {
        /// The source type.
        from: Box<str>,
        /// The target type.
        to: Box<str>,
    },
    /// `CS0168` (warning): a local is declared but never used.
    UnusedLocal {
        /// The local's name.
        name: Box<str>,
    },
    /// `CS0219` (warning): a local is assigned but its value is never used.
    UnusedLocalValue {
        /// The local's name.
        name: Box<str>,
    },
    /// `CS0414` (warning): a private field is assigned but its value is never used.
    UnusedField {
        /// The field's qualified name (`C.f`).
        field: Box<str>,
    },
    /// `CS0169` (warning): a private field is never used -- neither read nor written.
    FieldNeverUsed {
        /// The field's qualified name (`C.f`).
        field: Box<str>,
    },
    /// `CS0649` (warning): a private field is read but never assigned, so it keeps its type's
    /// default value.
    FieldNeverAssigned {
        /// The field's qualified name (`C.f`).
        field: Box<str>,
        /// The type's default value, as csc renders it (`0` / `false` / `null`, or empty for a
        /// `char`, an enum, or a struct).
        default: Box<str>,
    },
    /// `CS0162` (warning): a statement can never be reached.
    UnreachableCode,
    /// CS0252 warns when equality compares delegate references through explicit variance.
    DelegateReferenceComparison,
    /// `CS0120`: an instance member was named with no object -- through a type, or through
    /// an implicit `this` in a static method (where there is none).
    ObjectReferenceRequired {
        /// The qualified member name (`C.x`, or `C.Foo()` for a method).
        member: Box<str>,
    },
    /// `CS0704`: a member access names a type parameter on its left, as in `T.Read()`. Member lookup
    /// in a type parameter is not defined (ECMA-334 4th ed 14.5.4, Member access), so neither an
    /// instance member nor a static member of its constraints is found through it. C# 11 makes one
    /// exception, a static abstract or static virtual member of an interface constraint, which has
    /// its own feature gate.
    TypeParameterMemberLookup {
        /// The type parameter, as written.
        type_parameter: Box<str>,
    },
    /// `CS8926`: a static abstract or static virtual interface member is named through its interface,
    /// as in `INumberBase<long>.CreateChecked(5)`. Such a member has no implementation of its own to
    /// call; it is reached only through a type parameter, whose type argument supplies one.
    StaticVirtualMemberThroughInterface,
    /// `CS0026`: the `this` keyword used in a static method, static property, or static
    /// field initializer, where there is no instance.
    ThisInStaticContext,
    /// `CS0027`: the `this` keyword used where there is no instance to name it -- a FIELD (or
    /// auto-property, or enum member) initializer, which runs before the constructor's own body
    /// and outside any member.
    ///
    ThisNotAvailableInContext,
    /// `CS0176`: a static member was accessed through an instance.
    StaticMemberViaInstance {
        /// The qualified member name.
        member: Box<str>,
    },
    /// `CS0021`: a value of this type cannot be indexed with `[]`.
    CannotIndex {
        /// The type that was indexed.
        type_name: Box<str>,
    },
    /// CS0022. An array access requires one index per dimension
    /// (ECMA-334 2nd ed 14.5.6.1, Array access).
    WrongIndexCount {
        /// The rank of the indexed array.
        rank: u32,
    },
    /// CS1742. An array access cannot contain a named argument (C# 4.0 spec, 7.6.6.1, Array access).
    ArrayIndexNamedArgument,
    /// `CS1729`: the type has no constructor taking the given number of arguments.
    NoConstructor {
        /// The type being constructed.
        type_name: Box<str>,
        /// The number of arguments supplied.
        count: u32,
    },
    /// `CS0149`: an invocation's target is a value that cannot be called -- a local, a parameter, a
    /// literal, an array element, another call's result -- or a delegate-creation argument is not a
    /// method group or a compatible delegate value (or extra arguments follow it).
    MethodNameExpected,
    /// `CS1955`: an invocation's target names a member that is not a method -- a field, a property,
    /// an enum member -- or names a type.
    NonInvocableMember {
        /// The member as csc quotes it, with the type that declares it (`P.F`, `string.Length`),
        /// or the type alone.
        member: Box<str>,
    },
    /// `CS0307`: type arguments follow a name that is not a generic method -- a local, a
    /// parameter, a field, a property or a namespace.
    TypeArgumentsOnNonGenericName {
        /// Which noun csc puts in the message. See [`NonGenericName`].
        kind: NonGenericName,
        /// The name as csc quotes it: a local as written, a parameter after its type (`int p`), a
        /// member with the type that declares it (`P.F`).
        name: Box<str>,
    },
    /// `CS0118`: a namespace is named where a value is required -- here, as a call's target.
    NamespaceUsedLikeVariable {
        /// The namespace, dotted as written.
        namespace: Box<str>,
    },
    /// `CS0123`: the named method (or a delegate value's `Invoke`) matches no overload with the
    /// delegate's signature.
    NoOverloadMatchesDelegate {
        /// The method group's name, or `Type.Invoke` for a delegate-value operand.
        method: Box<str>,
        /// The delegate type being created.
        delegate: Box<str>,
    },
    /// CS1618 identifies a conditional method selected as a delegate target
    /// (ECMA-334 2nd ed 24.4.2, The Conditional attribute).
    ConditionalDelegate(Box<str>),
    /// `CS0407`: the selected method's return type is incompatible with the delegate.
    WrongDelegateReturnType {
        /// The selected method, including its return type and parameter types.
        method: Box<str>,
    },
    /// `CS0127`: a `return` in a `void` method has an expression.
    ReturnValueInVoidMethod {
        /// The enclosing method's name.
        method: Box<str>,
    },
    /// `CS8149`: `return ref e;` in a member that returns BY VALUE.
    ///
    ByRefReturnInValueMethod,
    /// `CS8150`: `return e;` in a member that returns BY REFERENCE -- the `ref` is missing.
    ByValueReturnInRefMethod,
    /// `CS8168`: `return ref x;` where `x` is an ordinary local, whose storage dies with the frame.
    CannotReturnLocalByReference {
        /// The local's name, which csc quotes.
        name: Box<str>,
    },
    /// `CS8166`: `return ref p;` where `p` is a by-value parameter, whose storage is the frame's.
    CannotReturnParameterByReference {
        /// The parameter's name, which csc quotes.
        name: Box<str>,
    },
    /// `CS8156`: `return ref <rvalue>;` -- an expression with no storage to take the address of.
    ExpressionCannotBeReturnedByReference,
    /// CS8151 identifies a reference return whose variable has a different type
    /// from the method's referent (ECMA-334 7th ed 13.10.5, The return statement).
    RefReturnTypeMismatch {
        /// The referent type declared by the member.
        ty: Box<str>,
    },
    /// `CS1510`: the operand of a `ref`/`out` names no storage -- a literal, a constant, an
    /// arithmetic result, or a call to a method that does not return by reference.
    ///
    /// **THIS IS THE `ref` OPERAND RULE AND IT HAS THREE POSITIONS, NOT ONE**: a `ref`/`out`
    /// ARGUMENT, `return ref e`, and a `ref` LOCAL's initializer. All three build one
    /// `BoundExprKind::Ref`, so the check lives where that node is built rather than at each
    /// position -- the shape a rule with several implementations needs to avoid gaining its next
    /// case in none of them.
    RefOperandNotAssignable,
    /// `CS0206`: a property or indexer that does not return by reference, used as a `ref`/`out`
    /// operand. A ref-returning one is legal and does not reach here -- it binds through
    /// `deref_ref_return` to a `Dereference`, which names storage.
    RefOperandNonRefProperty,
    /// `CS8373`: the left-hand side of a ref assignment is not a ref variable -- `r = ref x;` where
    /// `r` is an ordinary local or a by-value parameter.
    RefAssignTargetNotRef,
    /// `CS8173`: the ref-assigned expression has the wrong type. csc names the TARGET's type and
    /// says the expression must be of it, which is the reverse of an ordinary conversion message.
    RefAssignTypeMismatch {
        /// The ref variable's referent type, which csc quotes.
        ty: Box<str>,
    },
    /// `CS1059`: `++`/`--` applied to something that is not a variable, property or indexer.
    ///
    /// A SEPARATE CODE FROM the `CS0131` an ASSIGNMENT to the same operand draws -- measured on one
    /// `ref readonly` local: `r = 7` is CS0131 and `r++` is CS1059, and `r += 1` is CS0131 again,
    /// because a compound assignment is an assignment.
    StepOperandNotAssignable,
    /// `CS8174`: a `ref` local declared with no initializer -- `ref int r;`.
    ///
    /// A by-value local may be declared unassigned and assigned later; a by-reference one may not,
    /// because there is no later spelling that binds it. Ref REASSIGNMENT (`r = ref x`) is C# 7.3
    /// and would not help: it rebinds, it does not initialize.
    ByRefLocalMustHaveInitializer {
        /// The local's name.
        name: Box<str>,
    },
    /// `CS8172`: a `ref` local initialized with a VALUE -- `ref int r = a[0];`.
    ///
    /// The declaration's `ref` distributes to EVERY declarator, measured: in
    /// `ref int r = ref a[0], s = a[1];` this is reported at `s`, not at the declaration.
    CannotInitializeByRefWithValue,
    /// `CS8171`: a BY-VALUE local initialized with a reference -- `int r = ref a[0];`.
    ///
    /// The mirror of [`DiagnosticKind::CannotInitializeByRefWithValue`], and the pair reads the
    /// reverse of what the numbers suggest in the same way CS8149/CS8150 do: 8171 is the one about
    /// the by-VALUE declaration.
    CannotInitializeByValueWithRef,
    /// `CS8157`: `return ref r;` where `r` is a `ref` local bound to storage that does not outlive
    /// the frame.
    ///
    CannotReturnRefLocalInitializedToValue {
        /// The ref local's name, which csc quotes.
        name: Box<str>,
    },
    /// `CS9075`: `return ref x;` where `x` is an `out` parameter.
    ///
    CannotReturnScopedParameterByReference {
        /// The parameter's name, which csc quotes.
        name: Box<str>,
    },
    /// CS8170 identifies a reference return through a struct's own receiver
    /// (ECMA-334 7th ed 9.7.2.3, Parameter ref safe context).
    CannotReturnStructReceiverByReference,
    /// CS8167 identifies a returned field whose storage belongs to a value parameter
    /// (ECMA-334 7th ed 9.7.2.4, Field ref safe context).
    CannotReturnParameterFieldByReference {
        /// The parameter that contains the field.
        name: Box<str>,
    },
    /// CS8169 identifies a returned field whose storage belongs to an ordinary local
    /// (ECMA-334 7th ed 9.7.2.4, Field ref safe context).
    CannotReturnLocalFieldByReference {
        /// The local that contains the field.
        name: Box<str>,
    },
    /// CS8158 identifies a field reached through a ref local whose initializer has
    /// limited scope (ECMA-334 7th ed 9.7.2.2, Local variable ref safe context).
    CannotReturnRefLocalFieldByReference {
        /// The ref local through which the field was accessed.
        name: Box<str>,
    },
    /// CS9076 identifies a returned field whose parameter is scoped to the method.
    CannotReturnScopedParameterFieldByReference {
        /// The scoped parameter that contains the field.
        name: Box<str>,
    },
    /// `CS0126`: a `return` in a value-returning method has no expression.
    ReturnValueRequired {
        /// The required return type.
        ty: Box<str>,
    },
    /// `CS0161`: not every code path in a value-returning method returns a value.
    NotAllPathsReturn {
        /// The method's name.
        method: Box<str>,
    },
    /// `CS0030`: no explicit conversion exists for a cast.
    CannotCast {
        /// The operand's type.
        from: Box<str>,
        /// The cast's target type.
        to: Box<str>,
    },
    /// `CS0244`: neither operand of `is` or `as` may have a pointer type.
    TypeTestOnPointer,
    /// `CS0039`: no conversion exists for an `as` expression -- the operand does not become
    /// the target via a reference, boxing, unboxing, wrapping, or null-type conversion.
    AsConversionMissing {
        /// The operand's type.
        from: Box<str>,
        /// The `as` target type.
        to: Box<str>,
    },
    /// `CS0077`: an `as` target is not a reference type or an admitted nullable value
    /// type (fourth edition 14.9.11; seventh edition 12.12.13).
    AsTargetMustBeReference {
        /// The target type.
        target: Box<str>,
        /// Whether the selected edition also permits nullable value targets.
        nullable_allowed: bool,
    },
    /// `CS0413`: an `as` target parameter is not known to be a reference type (25.7).
    AsTypeParameterMustBeReference {
        /// The target type parameter.
        target: Box<str>,
    },
    /// `CS0165`: a local variable is read before it is definitely assigned.
    UseOfUnassignedLocal {
        /// The local variable's name.
        name: Box<str>,
    },
    /// `CS0170`: an instance variable of a struct-type variable -- a field of a struct local, at
    /// any depth -- is read before it is definitely assigned (ECMA-334 2nd ed 12.3, Definite
    /// assignment).
    UseOfPossiblyUnassignedField {
        /// The field's name.
        name: Box<str>,
    },
    /// `CS0177`: an `out` parameter is not definitely assigned before control leaves the method.
    OutParameterNotAssigned {
        /// The `out` parameter's name.
        parameter: Box<str>,
    },
    /// `CS0234`: a name does not exist in the given namespace.
    NamespaceMemberNotFound {
        /// The namespace that was searched.
        namespace: Box<str>,
        /// The name that was not found in it.
        name: Box<str>,
    },
    /// `CS0400`: a name qualified by `global::` is not in the global namespace.
    GlobalNamespaceMemberNotFound {
        /// The name that was not found.
        name: Box<str>,
    },
    /// `CS0432`: a namespace alias qualifier `alias::` names no alias in scope.
    AliasNotFound {
        /// The alias as written.
        alias: Box<str>,
    },
    /// `CS0431`: a namespace alias qualifier names an alias of a TYPE, and `::` qualifies only by a
    /// namespace: `L::Item` for `using L = System.Text.StringBuilder;` is `L.Item`.
    AliasQualifierNamesType {
        /// The alias as written.
        alias: Box<str>,
    },
    /// `CS0104`: a simple name is ambiguous between two imported namespaces.
    AmbiguousReference {
        /// The ambiguous simple name.
        name: Box<str>,
        /// One candidate's full name.
        first: Box<str>,
        /// Another candidate's full name.
        second: Box<str>,
    },
    /// `CS1983`: an async method's return type is not `void`, `Task` or `Task<T>` (15.15.1).
    /// The text is csc's CURRENT one, measured -- it names task-like types and the async stream
    /// interfaces this compiler does not have, because the message is a search key and csc's is
    /// what a search finds.
    AsyncReturnType,
    /// `CS1988`: an async method with a `ref` or `out` parameter (15.15.1). csc's text says
    /// "ref, in or out" -- `in` parameters are far above this rung, but the text is verbatim.
    AsyncByRefParameter,
    /// `CS1997`: a `return` with a value in an async method that returns `Task` -- the task
    /// carries no result, so the body returns nothing (15.15.2); csc quotes the method.
    AsyncReturnWithValue {
        /// The enclosing method's name, as `check_return` renders method names.
        method: Box<str>,
    },
    /// `CS4012`: a parameter of a ref struct type on an async method -- the method's parameters
    /// live in its state machine, which cannot hold one; csc quotes the type.
    AsyncByRefLikeParameter {
        /// The parameter's type, as diagnostics render types.
        ty: Box<str>,
    },
    /// `CS4016`: a `return` in an async method returning `Task<T>` whose value is the declared
    /// `Task<T>` itself and does not convert to `T` -- the task's result is what is returned
    /// (15.15.2); csc quotes `T`.
    AsyncReturnOfTask {
        /// The task's result type `T`.
        result: Box<str>,
    },
    /// `CS4008`: `await` on a `void`-returning call -- there is no value to await.
    CannotAwaitVoid,
    /// `CS4001`: `await` on an expression with no type at all -- the null literal (csc renders
    /// it `<null>`; anonymous functions would land here too, when they exist).
    CannotAwaitExpression {
        /// What was awaited, as csc quotes it (`<null>`).
        description: Box<str>,
    },
    /// `CS1986`: the operand's type HAS a `GetAwaiter` and none of them is suitable -- static,
    /// or taking parameters (12.8.8.2 wants an accessible parameterless non-generic instance
    /// method). Measured: csc reports this for a static `GetAwaiter`; a total absence is CS1061
    /// instead, reported through the member-missing kind.
    AwaitRequiresSuitableGetAwaiter {
        /// The operand's type.
        type_name: Box<str>,
    },
    /// `CS4027`: the awaiter type does not implement `INotifyCompletion` (12.8.8.2). Measured:
    /// `'A' does not implement 'INotifyCompletion'`.
    AwaiterMustImplementINotifyCompletion {
        /// The awaiter type (`GetAwaiter()`'s return type).
        awaiter: Box<str>,
    },
    /// `CS1985`: `await` in a catch clause, below C# 6 (measured at 5, and measured CLEAN at 6;
    /// the asymmetry with [`DiagnosticKind::AwaitInFinally`]'s wording is csc's own).
    AwaitInCatch,
    /// `CS1984`: `await` in the body of a finally clause, below C# 6.
    AwaitInFinally,
    /// `CS1996`: `await` in the body of a lock statement, at every version.
    AwaitInLock,
    /// `CS7094`: `await` in the FILTER expression of a catch clause.
    ///
    /// **UNCONDITIONAL, WHERE ITS CATCH-AND-FINALLY SIBLINGS ARE RUNG-DEPENDENT.** C# 6 lifted the
    /// ban on awaiting in a catch or finally BODY (CS1985/CS1984 below it, clean at and above), and
    /// it did not lift this one: a filter runs during the first pass of exception dispatch, before
    /// the stack unwinds, and there is no point in that pass at which a continuation could resume.
    /// Measured at 6, where the two siblings are silent.
    AwaitInCatchFilter,
    /// An await expression occurs in a non-async lambda (ECMA-334 5th ed 12.8.8.1, General).
    AwaitInNonAsyncLambda,
    /// `CS1660`: a lambda converted to something that is not a delegate type.
    LambdaNeedsDelegateTarget {
        /// The type it could not convert to, as csc renders it.
        type_name: Box<str>,
    },
    /// `CS8917`: a lambda in a position with NO target type -- `var f = x => x;` or a conversion to
    /// `object`.
    ///
    LambdaTypeNotInferred,
    /// `CS1593`: the target delegate takes a different number of arguments than the lambda declares.
    LambdaParameterCount {
        /// The delegate type, as csc renders it.
        type_name: Box<str>,
        /// How many parameters the LAMBDA wrote -- csc's sentence names that count and says the
        /// delegate does not take it.
        written: usize,
    },
    /// `CS0748`: a lambda parameter list that mixes written and inferred types.
    LambdaParameterTypesMixed,
    /// `CS1676` identifies a lambda parameter missing the delegate parameter's modifier
    /// (C# 3.0 spec, 6.5, Anonymous function conversions).
    LambdaParameterModifierRequired {
        /// The one-based position in the parameter list.
        position: usize,
        /// The required parameter modifier.
        keyword: &'static str,
    },
    /// `CS1677` identifies an explicitly typed lambda parameter written `ref` or `out` where the
    /// delegate's parameter is passed by value (C# 3.0 spec, 6.5, Anonymous function conversions).
    LambdaParameterModifierNotAllowed {
        /// The one-based position in the parameter list.
        position: usize,
        /// The modifier the parameter was written with.
        keyword: &'static str,
    },
    /// `CS1661`: a lambda whose written parameter types do not match the delegate's. Reported
    /// ALONGSIDE [`DiagnosticKind::LambdaParameterTypeMismatch`], which names the offending
    /// parameter -- csc emits both, measured.
    LambdaParameterTypesDoNotMatch {
        /// The delegate type, as csc renders it.
        type_name: Box<str>,
    },
    /// `CS1678`: one lambda parameter's written type is not the delegate's.
    LambdaParameterTypeMismatch {
        /// The parameter's ONE-BASED position, which is how csc counts them.
        position: usize,
        /// The type the source wrote.
        written: Box<str>,
        /// The type the delegate declares.
        expected: Box<str>,
    },
    /// `CS1673`: a lambda inside a STRUCT reads an instance member of `this`.
    ///
    LambdaCapturesStructThis,
    /// `CS1628`: a lambda captures a `ref`, `out` or `in` PARAMETER.
    ///
    /// **THE SAME RULE AS [`Self::LambdaCapturesStructThis`], SEEN FROM ANOTHER SIDE.** A capture
    /// becomes a field of a display class -- heap storage with an unbounded lifetime -- and a
    /// byref parameter is a managed pointer into the CALLER's frame. A delegate outliving the
    /// call would hold a pointer to storage that no longer exists.
    LambdaCapturesByRefParameter {
        /// The parameter's name, which csc puts in the message.
        name: Box<str>,
    },
    /// `CS8175`: a lambda captures a `ref` LOCAL, or a local whose type is ref-like.
    ///
    LambdaCapturesRefLocal {
        /// The local's name.
        name: Box<str>,
    },
    /// `CS9108`: a lambda captures a PARAMETER whose type is ref-like (`Span<T>` and friends).
    ///
    /// A DIFFERENT CODE FROM THE LOCAL CASE: a ref-like LOCAL is `CS8175` and a ref-like
    /// PARAMETER is `CS9108`.
    LambdaCapturesRefLikeParameter {
        /// The parameter's name.
        name: Box<str>,
    },
    /// `CS8030`: a lambda converted to a `void`-returning delegate returns a value.
    LambdaReturnsValueToVoidDelegate,
    /// `CS8031`: an async lambda converted to a delegate that returns `Task` returns a value.
    AsyncLambdaReturnsValueToTask,
    /// `CS1662`: a value the lambda returns does not convert to the delegate's return type. It stands
    /// beside the conversion's own error.
    LambdaReturnDoesNotConvert,
    /// `CS4010`: an async lambda converted to a delegate that returns neither `void` nor a task, or one
    /// whose value does not convert to the task's result. It names the delegate, or the task.
    AsyncLambdaNeedsTask {
        /// The type the lambda does not fit, as csc renders it.
        type_name: Box<str>,
    },
    /// `CS1643`: a block-bodied lambda whose delegate returns a value has a path that does not.
    LambdaNotAllPathsReturn {
        /// The delegate type, as csc renders it.
        type_name: Box<str>,
    },
    /// `CS7095` (warning): an exception filter whose condition is the constant `true`. The filter
    /// decides nothing, and the clause means what it would mean without one.
    ConstantTrueFilter,
    /// `CS8360` (warning): an exception filter whose condition is the constant `false`. The handler
    /// can never run, so csc points at the whole `try`/`catch` rather than at the filter -- its
    /// wording says *consider removing the try-catch block*, where CS7095's says *the filter*.
    ConstantFalseFilter,
    /// `CS4009`: a `void`- or `int`-returning entry point marked `async` -- measured, and
    /// distinct from the 'async main' GATE, which is what a `Task`-returning async `Main`
    /// draws instead (that one is a real C# 7.1 feature; this one is never legal).
    AsyncVoidEntryPoint,
    /// `CS8321` (warning): a local function nothing refers to -- not even itself, since a
    /// recursive call counts as a use, measured.
    LocalFunctionNeverUsed {
        /// The function's name.
        name: Box<str>,
    },
    /// `CS8421`: a `static` local function names a local or parameter of an enclosing function,
    /// which it would have to capture. Reported at each reference, as csc reports it.
    StaticLocalFunctionCapture {
        /// The variable's name.
        name: Box<str>,
    },
    /// `CS8422`: a `static` local function reaches `this` or `base`, explicitly or through an
    /// instance member's implicit receiver.
    StaticLocalFunctionThis,
    /// `CS8112`: a local function with a bare `;` where its body goes, which only a `static
    /// extern` one may write (C# 9).
    LocalFunctionMissingBody {
        /// The function as csc renders it: its name and its parameter types, `F(int)`.
        signature: Box<str>,
    },
    /// `CS4004`: an await expression in an unsafe context (ECMA-334 5th ed 12.8.8.1; 7th ed 12.9.8.1, General):
    /// in a type or member declared `unsafe`, or in a type nested in one. The parser reports the same code for an
    /// await in an `unsafe` block.
    AwaitInUnsafeContext,
    /// `CS8186`: a target of a deconstructing `foreach` that is neither a declaration nor a discard -- an existing
    /// variable, a field, a property or a local named `_`. Reported once per loop, at the first such target.
    ForEachIterationVariableNotDeclared,
    /// A constant array dimension has a negative length
    /// (ECMA-334 2nd ed 14.5.10.2, Array creation expressions).
    NegativeArrayLength,
    /// A parenthesized expression encloses a method group where the language version forbids it
    /// (ECMA-334 2nd ed 14.5.3, Parenthesized expressions).
    ParenthesizedMethodGroup,
    /// C# 1 forbids taking a volatile field's address with the address-of operator
    /// (ECMA-334 2nd ed 25.5.4, The address-of operator).
    VolatileFieldAddressNotPermitted(Box<str>),
    /// The address operand has no variable to refer to
    /// (ECMA-334 2nd ed 25.5.4, The address-of operator).
    AddressRequiresVariable,
    /// A type name was used where a variable is required
    /// (ECMA-334 2nd ed 14.1, Expression classifications).
    TypeUsedLikeVariable(Box<str>),
    /// The operand of `*` or `->` must have pointer type
    /// (ECMA-334 2nd ed 25.5.1, Pointer indirection, and 25.5.2, Pointer member access).
    IndirectionRequiresPointer,
    /// CS0160 identifies a catch whose exception type an earlier handler already covers
    /// (ECMA-334 2nd ed 15.10, The try statement).
    ExceptionAlreadyCaught {
        /// The name of the exception type in the earlier handler.
        earlier: Box<str>,
    },
    /// Records the governing type printed in CS0469 for a `goto case` statement.
    GotoCaseExplicitConversion {
        /// The type to which the case value is converted.
        governing: Box<str>,
    },
    /// CS0035 reports that a unary expression has applicable operators with no unique best
    /// (ECMA-334 2nd ed 14.2.3, Unary operator overload resolution).
    AmbiguousUnaryOperator {
        /// The operator symbol as written in source.
        operator: Box<str>,
        /// The type of the operand.
        operand: Box<str>,
    },
    /// CS0034 reports that no applicable binary operator is better than all the others
    /// (ECMA-334 2nd ed 14.2.4, Binary operator overload resolution).
    AmbiguousBinaryOperator {
        /// The operator symbol as written in source.
        operator: Box<str>,
        /// The type of the left operand.
        left: Box<str>,
        /// The type of the right operand.
        right: Box<str>,
    },
    /// CS0576 identifies a using alias whose name conflicts with a namespace member
    /// (ECMA-334 2nd ed 16.3.1, Using alias directives).
    AliasConflictsWithMember {
        /// The namespace containing both names.
        namespace: Box<str>,
        /// The identifier introduced by the directive.
        alias: Box<str>,
    },
    /// CS0217 identifies a bitwise operator whose signature prevents conditional use
    /// (ECMA-334 2nd ed 14.11.2, User-defined conditional logical operators).
    ConditionalLogicalSignature {
        /// The selected operator with its declaring type and parameter types.
        method: Box<str>,
    },
    /// CS0218 identifies a bitwise operator whose declaring type lacks the required
    /// truth operators (ECMA-334 2nd ed 14.11.2, User-defined conditional logical operators).
    ConditionalLogicalTruthPair {
        /// The selected operator with its declaring type and parameter types.
        method: Box<str>,
        /// The type that must supply the truth test.
        declaring: Box<str>,
    },
    /// CS1511 reports base access in a static member
    /// (ECMA-334 2nd ed 14.5.8, Base access).
    BaseInStaticContext,
    /// CS1512 reports base access outside an instance member's body, as in a
    /// constructor initializer (ECMA-334 2nd ed 14.5.8, Base access).
    BaseNotAvailableInContext,
    /// CS0212 reports the address of a moveable variable outside a fixed
    /// initializer (ECMA-334 2nd ed 25.5.4, The address-of operator).
    MoveableVariableAddress,
    /// CS0837 reports a method group where the left operand of `is` or `as`
    /// must supply a value (ECMA-334 2nd ed 14.1.1, Values of expressions).
    InvalidTypeTestOperand,
    /// CS0205 reports a base access that selects an abstract method or
    /// accessor (ECMA-334 2nd ed 14.5.8, Base access).
    AbstractBaseMember {
        /// The qualified name includes the parameters of a method or indexer.
        member: Box<str>,
    },
    /// CS0135 reports a simple name that changes meaning in a nested scope
    /// (ECMA-334 2nd ed 14.5.2.1, Invariant meaning in blocks).
    InconsistentSimpleName {
        /// The identifier used in the enclosing block.
        name: Box<str>,
    },
    /// CS0504 reports an explicit `static` modifier on a constant declaration
    /// (ECMA-334 2nd ed 17.3, Constants).
    ConstantCannotBeStatic {
        /// The name of the first constant in the declaration.
        name: Box<str>,
    },
    /// A field cannot be both `readonly` and `volatile`
    /// (ECMA-334 2nd ed 17.4, Fields).
    ReadonlyVolatileField(Box<str>),
    /// CS0283 identifies a type that a constant declaration cannot use
    /// (ECMA-334 2nd ed 17.3, Constants, and 15.5.2, Local constant declarations).
    InvalidConstantType(Box<str>),
    /// CS0592 identifies an attribute whose usage excludes the declaration
    /// (ECMA-334 2nd ed 24.1.1, Attribute usage).
    InvalidAttributeTarget {
        /// The attribute name as written.
        name: Box<str>,
        /// The kinds of declaration on which this attribute is valid.
        allowed: Box<str>,
    },
    /// CS0641 reports the use of `AttributeUsage` on a class outside the
    /// `System.Attribute` hierarchy (ECMA-334 2nd ed 24.4.1, The AttributeUsage attribute).
    AttributeUsageOnNonAttributeClass(Box<str>),
    /// CS0107 reports conflicting access modifiers on a member
    /// (ECMA-334 2nd ed 17.2.3, Access modifiers).
    ConflictingAccessModifiers,
    /// CS0065 reports an event whose accessor list omits add or remove
    /// (ECMA-334 2nd ed 17.7.2, Event accessors).
    EventMissingAccessor(Box<str>),
    /// CS0074 reports an initializer on an abstract event
    /// (ECMA-334 2nd ed 17.7.1, Field-like events).
    AbstractEventInitializer(Box<str>),
    /// CS8760 reports an initializer on an external event
    /// (ECMA-334 2nd ed 17.7.1, Field-like events).
    ExternEventInitializer(Box<str>),
    /// CS0068 reports an initializer on an instance event in an interface
    /// (ECMA-334 2nd ed 20.2.3, Interface events).
    InstanceInterfaceEventInitializer(Box<str>),
    /// CS9262 identifies an overload priority attribute on an ineligible member.
    PriorityNotAllowed,
    /// CS0158 identifies a label that repeats a name from an enclosing function
    /// (ECMA-334 4th ed 10.3, Declarations).
    EnclosingLabelConflict {
        /// The name of the inner label.
        label: Box<str>,
    },
    /// CS0644 identifies a prohibited direct base class (ECMA-334 2nd ed
    /// 17.1.2.1, Base classes, and 22.1, Delegate declarations).
    DeriveFromSpecialClass {
        /// The class being declared.
        derived: Box<str>,
        /// The name of the special class.
        base: Box<str>,
    },
    /// CS0557 names the type that declares the same conversion twice
    /// (ECMA-334 2nd ed 17.9.3, Conversion operators).
    DuplicateConversion(Box<str>),
    /// CS0316 reports a parameter named `value` on an indexer with a setter
    /// (ECMA-334 2nd ed 17.8, Indexers).
    IndexerValueParameter,
    /// CS0631 reports an operator with a `ref` or `out` parameter
    /// (ECMA-334 2nd ed 17.9, Operators).
    OperatorRefOrOut,
    /// CS1670 reports a parameter array in an operator declaration
    /// (ECMA-334 2nd ed 17.9, Operators, and 17.5.1, Method parameters).
    OperatorParameterArray,
    /// CS0082 reports a method with a signature reserved for an accessor
    /// (ECMA-334 2nd ed 17.2.7, Reserved member names).
    ReservedAccessor {
        /// The type containing both declarations.
        type_name: Box<str>,
        /// The reserved accessor method name.
        member: Box<str>,
    },
    /// CS0538 reports a qualifier that does not name an interface
    /// (ECMA-334 2nd ed 20.4.1, Explicit interface member implementations).
    ExplicitQualifierNotInterface(Box<str>),
    /// CS0540 reports an interface outside the declaring type's base list and
    /// its base interfaces (ECMA-334 2nd ed 20.4.1, Explicit interface member implementations).
    ExplicitInterfaceNotImplemented {
        /// The explicit implementation in the class or struct.
        member: Box<str>,
        /// The interface named by the qualifier.
        interface: Box<str>,
    },
    /// CS9334 reports a return type that differs from the interface method's
    /// (ECMA-334 2nd ed 20.4.1, Explicit interface member implementations).
    ExplicitMethodReturnType {
        /// The implementing method.
        member: Box<str>,
        /// The interface method with the matching parameter list.
        interface_member: Box<str>,
        /// The return type the interface requires.
        return_type: Box<str>,
    },
    /// CS0683 reports an ordinary method that names an interface accessor
    /// (ECMA-334 2nd ed 20.4.2, Interface mapping).
    ExplicitMethodForAccessor {
        /// The explicit method in the class or struct.
        member: Box<str>,
        /// The accessor whose signature the method matches.
        interface_member: Box<str>,
    },
    /// CS9333 reports a property, event or indexer whose type differs from
    /// the interface member's (ECMA-334 2nd ed 20.4.1, Explicit interface
    /// member implementations).
    ExplicitMemberType {
        /// The implementing member.
        member: Box<str>,
        /// The matching declaration in the interface.
        interface_member: Box<str>,
        /// The type of the interface member.
        required: Box<str>,
    },
    /// CS0466 reports a parameter array added by an explicit implementation
    /// (ECMA-334 4th ed 20.4.1, Explicit interface member implementations).
    ExplicitImplementationAddsParams {
        /// The method or indexer that adds `params`.
        member: Box<str>,
        /// The interface declaration with an ordinary final parameter.
        interface_member: Box<str>,
    },
    /// CS0612 warns about an obsolete declaration without a message
    /// (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).
    Obsolete(Box<str>),
    /// CS0618 includes the message supplied by the declaration
    /// (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).
    ObsoleteWarning {
        /// The type or member used at this site.
        member: Box<str>,
        /// The message from the attribute.
        message: Box<str>,
    },
    /// CS0619 reports a use for which the attribute requests an error
    /// (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).
    ObsoleteError {
        /// The type or member used at this site.
        member: Box<str>,
        /// The message from the attribute, if present.
        message: Option<Box<str>>,
    },
    /// CS0171 identifies a field left unassigned on a normal return from
    /// a struct constructor (ECMA-334 2nd ed 18.3.8, Constructors).
    ConstructorFieldNotAssigned {
        /// The field name qualified by its declaring type.
        field: Box<str>,
    },
    /// CS0188 reports a use of the whole instance before all its fields
    /// are assigned (ECMA-334 2nd ed 12.3, Definite assignment).
    UnassignedThis,
    /// CS9015 reports a read of an unassigned field of the instance under
    /// construction (ECMA-334 2nd ed 12.3, Definite assignment).
    UnassignedThisField {
        /// The name of the field read.
        name: Box<str>,
    },
    /// From C# 8, CS8423 marks an Obsolete attribute on an event accessor.
    /// In earlier versions the attribute applies to the add or remove method
    /// (ECMA-334 2nd ed 17.7, Events, and 24.2, Attribute specification).
    ObsoleteEventAccessor,
    /// CS0843 identifies an automatic property whose backing field remains
    /// unassigned on return (C# 3.0 spec, 11.3.8, Constructors, and 10.7.3,
    /// Automatically implemented properties).
    ConstructorPropertyNotAssigned {
        /// The property name qualified by its declaring type.
        property: Box<str>,
    },
    /// CS9014 identifies an automatic property read before its backing
    /// field is assigned (C# 3.0 spec, 5.3, Definite assignment, and
    /// 10.7.3, Automatically implemented properties).
    UnassignedThisProperty {
        /// The name of the property read.
        name: Box<str>,
    },
    /// CS8083 marks the whole alias-qualified name in an expression.
    AliasQualifiedNameNotExpression,
    /// CS0306 identifies a pointer used as a type argument
    /// (ECMA-334 4th ed 25.7, Constraints).
    PointerTypeArgument(Box<str>),
    /// CS0079 reports an attempt to use an event without a backing field
    /// as a value (ECMA-334 2nd ed 17.7.1, Field-like events).
    EventRequiresAddRemove(Box<str>),
    /// CS0426 identifies a missing nested type in a qualified name
    /// (ECMA-334 2nd ed 10.8, Namespace and type names).
    NestedTypeNotFound {
        /// The type searched for a nested declaration.
        enclosing: Box<str>,
        /// The requested nested type.
        name: Box<str>,
    },
    /// CS1661 identifies a signature mismatch (ECMA-334 4th ed 13.5,
    /// Anonymous method conversions).
    AnonymousMethodParameterTypesDoNotMatch(Box<str>),
    /// CS1643 reports a reachable endpoint when the delegate requires a
    /// value (ECMA-334 4th ed 13.5, Anonymous method conversions).
    AnonymousMethodNotAllPathsReturn(Box<str>),
    /// CS1662 reports an incompatible return value (ECMA-334 4th ed
    /// 13.5, Anonymous method conversions).
    AnonymousMethodReturnTypeMismatch,
    /// CS1632 reports a jump out of an anonymous method (ECMA-334 4th ed
    /// 14.5.15.2, Anonymous method blocks).
    ControlLeavesAnonymousMethod,
    /// CS0841 marks a reference before a local variable's declarator
    /// (ECMA-334 2nd ed 12.1.7, Local variables).
    LocalBeforeDeclaration(Box<str>),
    /// CS0844 identifies the field hidden by the local variable
    /// (ECMA-334 2nd ed 10.7, Scopes).
    LocalBeforeDeclarationHidesField {
        /// The name at the point of use.
        name: Box<str>,
        /// The field name qualified by its declaring type.
        field: Box<str>,
    },
    /// CS0643 identifies a repeated named argument in one attribute.
    DuplicateNamedAttributeArgument(Box<str>),
    /// CS1740 identifies a repeated argument name (C# 4.0 spec, 7.5.1.1,
    /// Corresponding parameters).
    DuplicateNamedArgument(Box<str>),
    /// CS8781 names the type for which no relational pattern is defined (C# 9.0
    /// proposal, Pattern-matching changes for C# 9.0, Relational Patterns).
    RelationalPatternType(Box<str>),
    /// CS8782 identifies a NaN used as a bound in a relational pattern (C# 9.0
    /// proposal, Pattern-matching changes for C# 9.0, Relational Patterns).
    RelationalPatternNaN,
    /// CS8518 names an input type for which the pattern has no matches
    /// (C# 8.0 proposal, Recursive Pattern Matching, Property Pattern, and
    /// C# 9.0 proposal, Pattern-matching changes for C# 9.0, Diagnostics,
    /// subsumption, and exhaustiveness).
    ImpossiblePattern(Box<str>),
    /// CS8794 names an input type for which every value matches (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Diagnostics, subsumption, and
    /// exhaustiveness).
    InevitablePattern(Box<str>),
    /// CS8793 reports that the constant input matches the pattern (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Relational Patterns).
    ConstantPatternMatch,
    /// CS8519 reports that the constant input fails the pattern (C# 8.0 proposal,
    /// Recursive Pattern Matching, Constant Pattern, and C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Relational Patterns).
    ConstantPatternMismatch,
    /// CS8510 identifies an arm with no remaining inputs (C# 8.0 proposal, Recursive
    /// Pattern Matching, Switch Expression).
    SwitchArmSubsumed,
    /// CS0664 suggests the literal suffix for the required type (ECMA-334 2nd ed
    /// 9.4.4.3, Real literals).
    DoubleLiteralSuffix {
        /// The type required at the literal's use.
        target: Box<str>,
        /// The letter that selects that type.
        suffix: char,
    },
    /// CS8974 flags a method group converted to `object` through its natural type
    /// (C# 10.0 proposal, Lambda improvements, Natural (function) type).
    MethodGroupToObject(Box<str>),
    /// CS8780 identifies a declaration under `or` or a prohibited use of a
    /// declaration under `not` (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    /// Variable definitions and definite assignment).
    InvalidPatternVariable,
    /// CS8520 identifies a constant input that matches a constant pattern (C# 8.0
    /// proposal, Recursive Pattern Matching, Constant Pattern).
    ConstantValueMatch,
    /// CS0723 identifies a static class used as the type of a pattern (ECMA-334 4th
    /// ed 17.1.1.3, Static classes).
    StaticPatternType(Box<str>),
    /// CS8503 identifies a subpattern that omits the member name (C# 8.0 proposal,
    /// Recursive Pattern Matching, Property Pattern).
    MissingPropertyName,
    /// CS0572 identifies a nested type used in place of a member of the value (C# 8.0
    /// proposal, Recursive Pattern Matching, Property Pattern).
    NestedTypeInPropertyPattern {
        /// The type that contains the nested type.
        owner: Box<str>,
        /// The name written before the colon.
        name: Box<str>,
    },
    /// CS8502 reports a positional pattern with the wrong number of tuple elements
    /// (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern).
    TuplePatternArity {
        /// The input type with its element names.
        ty: Box<str>,
        /// The number of tuple elements.
        expected: usize,
        /// The number of subpatterns.
        actual: usize,
    },
    /// CS8516 identifies a name that does not match its tuple position (C# 8.0
    /// proposal, Recursive Pattern Matching, Positional Pattern).
    TuplePatternName {
        /// The name before the colon.
        name: Box<str>,
        /// The one-based position of the subpattern.
        position: usize,
    },
    /// CS8517 identifies a name that differs from the output parameter's name (C# 8.0
    /// proposal, Recursive Pattern Matching, Positional Pattern).
    DeconstructPatternName {
        /// The name before the colon.
        name: Box<str>,
        /// The parameter at this position in the selected method.
        parameter: Box<str>,
    },
    /// CS1001 identifies a dotted property path where a positional pattern requires a
    /// single identifier (C# 8.0 proposal, Recursive Pattern Matching, Positional
    /// Pattern, and C# 10.0 proposal, Extended property patterns, Detailed design).
    PositionalIdentifierExpected,
    /// CS8522 identifies an element name in a match through `ITuple` (C# 8.0
    /// proposal, Recursive Pattern Matching, Positional Pattern).
    TupleInterfaceElementName,
    /// CS8508 identifies a `var` pattern where the name resolves to a type
    /// (C# 8.0 proposal, Recursive Pattern Matching, Var Pattern).
    VarPatternNamesType,
    /// CS8331 identifies a write through a member's readonly return (ECMA-334 7th ed
    /// 13.10.5, The return statement).
    ReadonlyReturnWrite {
        /// The kind of member that supplied the reference.
        kind: &'static str,
        /// The source name of the member.
        name: Box<str>,
    },
    /// CS0118 identifies a variable name in a type test (ECMA-334 2nd ed 10.8,
    /// Namespace and type names).
    VariableUsedLikeType(Box<str>),
    /// CS8512 warns that `case _:` tests a constant named `_` where a discard might
    /// be intended (C# 8.0 proposal, Recursive Pattern Matching, Discard Pattern).
    UnderscoreConstant,
    /// CS8513 warns that `is _` tests a type or alias named `_` where a discard might
    /// be intended (C# 8.0 proposal, Recursive Pattern Matching, Discard Pattern).
    UnderscoreType(Box<str>),
    /// CS8314 identifies a declaration pattern that needs the open type rule
    /// (ECMA-334 7th ed 11.2.2, Declaration pattern).
    OpenTypePattern {
        /// The static type of the input.
        from: Box<str>,
        /// The type named in the pattern.
        to: Box<str>,
        /// The language version selected for this compilation.
        current: LanguageVersion,
    },
    /// CS0426 identifies the missing nested type in a qualified type test (ECMA-334
    /// 2nd ed 10.8, Namespace and type names).
    MissingPatternType {
        /// The last identifier in the name.
        name: Box<str>,
        /// The type that precedes the last identifier.
        container: Box<str>,
    },
    /// CS8511 reports a constant that needs the open input type test introduced
    /// in C# 8 (ECMA-334 7th ed 11.2.3, Constant pattern, and C# 8.0 proposal, Recursive
    /// Pattern Matching, Constant Pattern).
    OpenConstantPattern {
        /// The type of the input.
        from: Box<str>,
        /// The type of the constant.
        to: Box<str>,
    },
    /// CS9013 rejects a null string as a span pattern. An empty string is a valid
    /// pattern (C# 11.0 proposal, Pattern match `Span<char>` on a constant string,
    /// Detailed design).
    NullStringPattern {
        /// The type of the span being matched.
        ty: Box<str>,
    },
    /// CS0656 names a missing member needed to match a span against a string (C# 11.0
    /// proposal, Pattern match `Span<char>` on a constant string, Well-known
    /// members).
    MissingCompilerMember {
        /// The qualified name of the missing member.
        member: Box<str>,
    },
    /// CS8509 gives an example of a value no arm matches (C# 8.0 proposal, Recursive
    /// Pattern Matching, Switch Expression).
    SwitchMissingCase(Box<str>),
    /// CS8524 gives an example of a value without an enum member (C# 8.0 proposal,
    /// Recursive Pattern Matching, Switch Expression).
    SwitchMissingEnumValue(Box<str>),
    /// CS8655 gives an example of a null input or component (C# 8.0 proposal,
    /// Recursive Pattern Matching, Switch Expression).
    SwitchMissingNull(Box<str>),
    /// CS8846 gives an example of a value that a guard can exclude (C# 8.0 proposal,
    /// Recursive Pattern Matching, Switch Expression).
    SwitchGuardedCase(Box<str>),
    /// CS8847 gives an example of a null input or component that a guard can exclude
    /// (C# 8.0 proposal, Recursive Pattern Matching, Switch Expression).
    SwitchGuardedNull(Box<str>),
    /// CS0656 names a missing library member. For `new T()` the compiler
    /// needs `System.Activator.CreateInstance<T>()` (C# 10.0 proposal,
    /// Parameterless struct constructors, Type parameter constraints:
    /// `new()` and `struct`).
    MissingCompilerRequiredMember(&'static str),
    /// CS1624 reports an iterator block with an invalid return type
    /// (ECMA-334 4th ed 26.1, Iterator blocks).
    InvalidIteratorReturnType {
        /// The function whose body contains the yield.
        member: Box<str>,
        /// The return type of the function.
        ty: Box<str>,
    },
    /// CS8403 reports a missing `async` modifier on an iterator that returns
    /// an asynchronous interface (C# 8.0 proposal, Async Streams,
    /// Async Iterators, Syntax).
    IteratorRequiresAsync {
        /// The function whose body contains the yield.
        member: Box<str>,
        /// The asynchronous interface the function returns.
        ty: Box<str>,
    },
    /// CS1623 identifies an iterator parameter passed by reference
    /// (ECMA-334 4th ed 26.1, Iterator blocks).
    IteratorByRefParameter,
    /// The `__arglist` extension declares a variable argument list
    /// (ECMA-335 1st ed II.14.4.5, vararg Methods). Report CS1636 for
    /// this extension on an iterator, as .NET's compilers do.
    IteratorVariableArguments,
    /// CS8154 names a member that returns by reference and contains a yield
    /// (ECMA-334 7th ed 13.15, The yield statement).
    IteratorByRefReturn(Box<str>),
    /// CS1621 rejects both forms of yield inside a lambda expression
    /// (C# 3.0 spec, 8.14, The yield statement).
    YieldInLambda,
    /// CS1622 rejects a return statement with or without a value in an
    /// iterator block (ECMA-334 4th ed 26.1, Iterator blocks).
    ReturnInIterator,
    /// CS1625 identifies a yield in a finally clause (ECMA-334 4th ed 15.14, The yield statement).
    YieldInFinally,
    /// CS1626 identifies a yield return in a try body with a catch clause
    /// (ECMA-334 4th ed 15.14, The yield statement).
    YieldInTryWithCatch,
    /// CS1631 identifies a yield return in a catch clause (ECMA-334 4th ed 15.14, The yield statement).
    YieldInCatch,
    /// CS1637 identifies an iterator's pointer parameter (C# 13.0 proposal,
    /// Allow ref and unsafe in iterators and async, Alternatives).
    IteratorPointerParameter,
    /// CS4007 identifies a ref struct value that would have to be saved in
    /// the iterator object (ECMA-334 7th ed 16.2.3, Ref modifier).
    IteratorStorage(Box<str>),
    /// CS4013 identifies a ref struct declaration in an iterator even
    /// when the value needs no storage across a yield (ECMA-334 7th ed
    /// 15.14.1, General, and 13.6.2.4, Ref local variable declarations).
    IteratorRefStruct(Box<str>),
    /// CS1912 identifies a second initializer for the same field or property
    /// (C# 3.0 spec, 7.5.10.2, Object initializers).
    DuplicateMemberInitializer(Box<str>),
    /// CS1917 identifies a nested initializer on a readonly field of a value
    /// type (C# 3.0 spec, 7.5.10.2, Object initializers).
    ReadonlyFieldInitializer {
        /// The field name qualified by its declaring type.
        member: Box<str>,
        /// The value type stored in the field.
        type_name: Box<str>,
    },
    /// CS1913 identifies a member that cannot be initialized because it is
    /// neither a field nor a property (C# 3.0 spec, 7.5.10.2, Object initializers).
    InvalidInitializerMember(Box<str>),
    /// CS0079 identifies an assignment to an event that exposes only its
    /// add and remove accessors (C# 3.0 spec, 10.8, Events).
    InvalidEventAssignment(Box<str>),
    /// CS1921 identifies a static Add selected for a call on the collection
    /// (C# 3.0 spec, 7.5.5.1, Method invocations).
    StaticCollectionAdd(Box<str>),
    /// CS1950 names the Add overload whose argument failed to convert
    /// (C# 3.0 spec, 7.5.10.3, Collection initializers).
    InvalidCollectionArguments(Box<str>),
    /// CS1954 identifies an Add parameter that requires a ref or out
    /// argument (C# 3.0 spec, 7.4.3.1, Applicable function member).
    ByRefCollectionAdd(Box<str>),
    /// CS0075 points to the parentheses around a type read as the left
    /// operand of subtraction (ECMA-334 2nd ed 14.6.6, Cast expressions).
    NegativeCastOperand,
    /// CS8778 warns when a cast can produce a value on a 64-bit target
    /// outside the range of native constants (C# 9.0 proposal,
    /// Native-sized integers, Constants).
    NativeConstantMayOverflow {
        /// The source value as written in the diagnostic.
        value: Box<str>,
        /// The native integer type of the result.
        to: Box<str>,
    },
    /// CS8973 warns when arithmetic on native constants exceeds the
    /// 32-bit range (C# 9.0 proposal, Native-sized integers, Constants).
    NativeOperationMayOverflow(Box<str>),
    /// CS0458 gives the type of a lifted result that is always null
    /// (ECMA-334 4th ed 14.2.7, Lifted operators).
    LiftedResultAlwaysNull(Box<str>),
    /// CS0464 identifies the null operand of a relational operator
    /// (ECMA-334 4th ed 14.2.7, Lifted operators).
    OrderingWithNull(Box<str>),
    /// CS0472 gives the result of comparing a non-nullable value with
    /// null (ECMA-334 4th ed 14.2.7, Lifted operators).
    ValueComparedWithNull {
        /// The result of the comparison.
        result: bool,
        /// The type of the value after promotion.
        value_type: Box<str>,
        /// The nullable type of the null operand.
        null_type: Box<str>,
    },
    /// CS0656 identifies the missing pointer constructor for a span over
    /// stack memory (ECMA-334 7th ed 12.8.21, Stack allocation).
    MissingSpanPointerConstructor,
    /// CS0183 names the type that the operand always matches
    /// (ECMA-334 2nd ed 14.9.9, The is operator).
    TypeTestAlwaysTrue(Box<str>),
    /// CS0184 names the type that the operand cannot match
    /// (ECMA-334 2nd ed 14.9.9, The is operator).
    TypeTestAlwaysFalse(Box<str>),
    /// CS0656 names a missing member needed to construct or use an index
    /// or range (C# 8.0 proposal, Ranges, Well-known types and members).
    MissingRangeMember(Box<str>),
    /// CS1660 identifies an anonymous method in place of a distance or
    /// endpoint (C# 8.0 proposal, Ranges, System.Index and System.Range).
    AnonymousMethodRangeOperand(Box<str>),
    /// CS8428 reports a named argument to an implicit indexer
    /// (C# 8.0 proposal, Ranges, Implicit Index support).
    NamedImplicitIndex,
    /// CS8429 reports a named argument to an implicit range indexer
    /// (C# 8.0 proposal, Ranges, Implicit Range support).
    NamedImplicitRange,
    /// CS0746 reports an anonymous member without an explicit or inferred name
    /// (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions).
    InvalidAnonymousMember,
    /// CS0828 reports a value that cannot supply the type of an anonymous
    /// property (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions).
    InvalidAnonymousMemberValue(Box<str>),
    /// CS0833 reports a second property with the same name in an anonymous
    /// class (C# 3.0 spec, 10.3, Class members).
    DuplicateAnonymousProperty,
    /// CS0836 reports an anonymous object in a constant field, enum member
    /// or attribute argument (C# 3.0 spec, 7.18, Constant expressions, and
    /// 17.2, Attribute specification).
    AnonymousInConstant,
    /// CS0712 rejects an attempt to instantiate a static class
    /// (ECMA-334 4th ed 17.1.1.3, Static classes).
    CannotCreateStaticClass(Box<str>),
    /// A type parameter cannot be the declared type of a constant
    /// (ECMA-334 4th ed 17.3, Constants).
    TypeParameterConstant {
        /// The field or local constant.
        name: Box<str>,
        /// The type parameter used as its declared type.
        ty: Box<str>,
    },
    /// CS0722 rejects a static class as a return type
    /// (ECMA-334 4th ed 17.1.1.3, Static classes).
    StaticReturnType(Box<str>),
    /// CS0841 identifies a reference before the output variable's declaration
    /// (ECMA-334 7th ed 7.7.1, General).
    OutputBeforeDeclaration(Box<str>),
    /// CS0844 also names the field hidden by the output variable
    /// (ECMA-334 7th ed 7.7.1, General).
    OutputHidesField {
        /// The local variable named by the reference.
        name: Box<str>,
        /// The qualified name of the hidden field.
        field: Box<str>,
    },
    /// CS8196 identifies a reference to an implicitly typed output variable
    /// in its own argument list (ECMA-334 7th ed 12.17, Declaration expressions).
    ImplicitOutputInArgumentList(Box<str>),
    /// CS8752 identifies an invalid target for an implicit object creation
    /// (C# 9.0 proposal, Target-typed new, Miscellaneous).
    InvalidNewTarget(Box<str>),
    /// CS1105 names an instance method whose first parameter has the
    /// `this` modifier (C# 3.0 spec, 10.6.1, Method parameters).
    ExtensionMethodMustBeStatic,
    /// CS1106 names the declaring type when it fails the requirement for
    /// a non-generic static class (C# 3.0 spec, 10.6.9, Extension methods).
    InvalidExtensionContainer,
    /// CS1109 names the nested class that declares an extension method
    /// (C# 3.0 spec, 10.6.9, Extension methods).
    NestedExtensionMethod(Box<str>),
    /// CS1103 marks a pointer receiver (C# 3.0 spec, 10.6.9, Extension
    /// methods) or a dynamic receiver (ECMA-334 5th ed 9.7, The dynamic type).
    InvalidExtensionReceiver(Box<str>),
    /// CS8337 names the method when its `ref` receiver has neither a value
    /// type nor a type parameter constrained to struct (ECMA-334 7th ed
    /// 15.6.10, Extension methods).
    InvalidRefReceiver(Box<str>),
    /// CS8338 names the method when its `in` receiver lacks the required
    /// value type (ECMA-334 7th ed 15.6.10, Extension methods).
    InvalidInputReceiver(Box<str>),
    /// CS1743 marks `this` because the receiver cannot have a default
    /// argument (ECMA-334 5th ed 15.6.2.1, General).
    ReceiverWithDefault,
    /// CS1110 marks the receiver when the emitter cannot obtain the
    /// constructor for the marker's Type column (ECMA-335 1st ed II.21.10,
    /// CustomAttribute : 0x0C).
    MissingExtensionAttribute,
    /// CS1112 flags explicit use of the marker for methods
    /// declared with `this` (C# 3.0 spec, 10.6.9, Extension methods).
    ExplicitExtensionAttribute,
    /// CS1929 identifies the receiver that prevents an extension call
    /// (C# 3.0 spec, 7.5.5.2, Extension method invocations).
    ExtensionReceiverMismatch {
        /// The type of the expression before the dot.
        actual: Box<str>,
        /// The name after the dot.
        name: Box<str>,
        /// The signature of the extension method.
        method: Box<str>,
        /// The type required by its first parameter.
        required: Box<str>,
    },
    /// The receiver supplies the delegate target (C# 3.0 spec, 6.6, Method
    /// group conversions). The binder reports CS1113 if the extension method's
    /// first parameter is not known to be a reference type.
    ExtensionDelegateOnValue {
        /// The static method selected for the conversion.
        method: Box<str>,
        /// The type of the receiver parameter.
        receiver: Box<str>,
    },
    /// The driver could not find the type named by `/main`.
    EntryTypeNotFound(Box<str>),
    /// The type named by `/main` cannot supply the entry point.
    InvalidEntryType(Box<str>),
    /// The selected type declares no suitable Main.
    NoMainInEntryType(Box<str>),
    /// The selected type has a static Main with an unsuitable signature.
    WrongMainSignature(Box<str>),
    /// The selected type declares a generic Main.
    GenericMain(Box<str>),
    /// The compiler has no reference for this extern alias (ECMA-334 4th ed
    /// 16.3, Extern alias directives).
    MissingExternAlias(Box<str>),
    /// An extern alias cannot redefine `global` (ECMA-334 4th ed 16.3,
    /// Extern alias directives).
    GlobalExternAlias,
    /// A type name must denote a type (ECMA-334 4th ed 10.8, Namespace
    /// and type names). The alias led to a namespace instead.
    NamespaceUsedLikeType(Box<str>),
    /// `CS0012`: a member that the program uses names a type of an assembly that is not referenced.
    TypeNotReferenced {
        /// The type's simple name, with `<>` for a generic one.
        name: Box<str>,
        /// The full name of the assembly that defines it.
        assembly: Box<str>,
    },
    /// Two referenced assemblies supply the same fully qualified name
    /// (ECMA-334 4th ed 10.8.2, Fully qualified names).
    TypeInTwoAssemblies {
        /// The type's simple name and any type parameters.
        name: Box<str>,
        /// The first assembly that defines the type.
        first: Box<str>,
        /// The other assembly that defines the type.
        second: Box<str>,
    },
    /// A fixed initializer uses a captured variable (ECMA-334 4th ed
    /// 27.6, The fixed statement).
    CapturedFixedInitializer(Box<str>),
    /// An anonymous method needs a signature to supply an output parameter
    /// (ECMA-334 4th ed 13.5, Anonymous method conversions).
    AnonymousMethodNeedsSignature(Box<str>),
    /// An anonymous method reads an output parameter before assigning it
    /// (ECMA-334 4th ed 12.3.3.27, Anonymous method expressions).
    UseOfUnassignedOutput {
        /// The diagnostic names the output parameter that the method reads.
        name: Box<str>,
    },
    /// An anonymous method cannot be converted to an expression tree
    /// (C# 3.0 spec, 7.14, Anonymous function expressions).
    AnonymousMethodExpressionTree,
    /// The type argument of an expression tree must be a delegate
    /// (C# 3.0 spec, 4.6, Expression tree types).
    ExpressionTreeNeedsDelegate(Box<str>),
    /// More than one operator applies, with no single best candidate
    /// (ECMA-334 4th ed 14.2.4, Binary operator overload resolution).
    AmbiguousOperatorMembers {
        /// The first applicable operator's signature.
        first: Box<str>,
        /// The competing operator's signature.
        second: Box<str>,
    },
    /// An anonymous method supplies no collection type for a foreach
    /// statement (ECMA-334 4th ed 15.8.4, The foreach statement).
    ForEachAnonymousMethod,
    /// A type argument cannot be a static class (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    StaticTypeArgument(Box<str>),
    /// An array element cannot have a static class type (ECMA-334
    /// 4th ed 17.1.1.3, Static classes).
    StaticArrayElement(Box<str>),
    /// A parameter cannot have a static class type (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    StaticParameterType(Box<str>),
    /// A conversion cannot target a static class (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    StaticConversionTarget(Box<str>),
    /// A static class cannot declare a destructor (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    DestructorInStaticClass,
    /// A static class cannot declare an indexer (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    IndexerInStaticClass(Box<str>),
    /// A static class cannot declare an operator (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    OperatorInStaticClass(Box<str>),
    /// A static class cannot be a base class (ECMA-334 4th ed
    /// 17.1.1.3, Static classes).
    DeriveFromStatic {
        /// The name of the derived class.
        derived: Box<str>,
        /// The static class in its base list.
        base: Box<str>,
    },
    /// The class base precedes any interfaces (ECMA-334 2nd ed
    /// 17.1.2, Class base specification).
    ClassBaseAfterInterface(Box<str>),
    /// A static class cannot constrain a type parameter (ECMA-334
    /// 4th ed 17.1.1.3, Static classes).
    StaticClassConstraint(Box<str>),
    /// The parameter repeats the name of its declaring type (ECMA-334
    /// 4th ed 25.1.1, Type parameters).
    TypeParameterNamedLikeType(Box<str>),
    /// The same list declares this parameter twice (ECMA-334 4th ed
    /// 25.1.1, Type parameters, and 17.5, Methods).
    DuplicateTypeParameter(Box<str>),
    /// The declaration hides an enclosing type parameter (ECMA-334
    /// 4th ed 25.1.11, Nested types in generic classes, and 25.6, Generic methods).
    TypeParameterHidesOuter {
        /// The name shared by the two parameters.
        name: Box<str>,
        /// The nearest enclosing type that declares that name.
        outer: Box<str>,
    },
    /// Two distinct interfaces can become identical after substitution
    /// (ECMA-334 4th ed 25.3.1, Uniqueness of implemented interfaces).
    InterfacesMayUnify {
        /// The generic type that declares both interfaces.
        owner: Box<str>,
        /// The first interface in the pair.
        left: Box<str>,
        /// The second interface in the pair.
        right: Box<str>,
    },
    /// A base list names the same interface twice (ECMA-334 4th ed
    /// 17.1.2.2, Interface implementations).
    DuplicateBaseInterface(Box<str>),
    /// More than one declaration implements the same interface member
    /// (ECMA-334 4th ed 17.1.2.2, Interface implementations).
    DuplicateExplicitImplementation(Box<str>),
    /// A class or interface constraint is less accessible than its
    /// declaration (ECMA-334 4th ed 25.7, Constraints).
    InaccessibleConstraint {
        /// The class or interface named in the clause.
        constraint: Box<str>,
        /// The generic type or method that declares the constraint.
        declaration: Box<str>,
    },
    /// Two distinct unsigned references share this assembly name (CS1704).
    UnsignedAssemblyConflict(Box<str>),
    /// A type name resolves to an alias for a namespace (ECMA-334 2nd ed
    /// 10.8, Namespace and type names).
    AliasUsedLikeType(Box<str>),
    /// An attribute class uses a type parameter as part of a type argument
    /// (CS8968, C# 11 proposal Generic attributes).
    TypeParameterInAttributeType(Box<str>),
    /// CS1642 identifies a buffer outside a struct (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    BufferOutsideStruct,
    /// CS1004 identifies a repeated buffer modifier (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    DuplicateBufferModifier(Box<str>),
    /// CS0681 identifies an abstract field (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    AbstractBufferField,
    /// CS1663 identifies a type outside the list of buffer element types
    /// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    InvalidBufferElement,
    /// CS7092 identifies more than one dimension in a buffer declarator
    /// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    BufferDimensions,
    /// CS1665 identifies a zero or negative element count
    /// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
    NonPositiveBufferLength,
    /// CS1664 reports that the declared element count (C# 3.0 spec, 18.7.1,
    /// Fixed size buffer declarations) requires more bytes than the compiler
    /// can represent in the layout.
    BufferTooLarge {
        /// The number of elements requested.
        length: u32,
        /// The keyword for the element type.
        element: &'static str,
    },
    /// CS1666 reports a buffer whose storage is not fixed when a pointer is required
    /// (C# 3.0 spec, 18.7.2, Fixed size buffers in expressions).
    UnfixedBuffer,
    /// CS1708 reports a fixed-size buffer accessed through a value
    /// (C# 3.0 spec, 18.7.2, Fixed size buffers in expressions).
    BufferOnValue,
    /// CS0196 reports the wrong number of indices on a pointer
    /// (ECMA-334 2nd ed 25.5.3, Pointer element access).
    PointerIndexCount,
    /// CS0280 names the method selected for a fixed initializer when its
    /// signature does not fit (ECMA-334 7th ed 23.7, The fixed statement).
    InvalidPinnableSignature {
        /// The type of the initializer.
        receiver: Box<str>,
        /// The selected method, including its parameter list.
        method: Box<str>,
    },
    /// CS8500 identifies a managed element type where the pinning pattern
    /// requires an unmanaged type (ECMA-334 7th ed 23.7, The fixed statement).
    ManagedPinnableElement(Box<str>),
    /// CS8857 reports a receiver that is untyped or returns void
    /// (C# 9.0 proposal, Records, `with` expression).
    WithReceiverNeedsType,
    /// CS8858 names a type that cannot supply a copy
    /// (C# 9.0 proposal, Records, `with` expression).
    InvalidWithReceiver(Box<str>),
    /// CS0747 reports an initializer that lacks a member name or an equals
    /// sign (C# 9.0 proposal, Records, `with` expression).
    InvalidInitializerDeclarator,
    /// CS0572 identifies a nested type named through an instance
    /// (ECMA-334 2nd ed 14.5.4, Member access).
    NestedTypeThroughInstance {
        /// This is the member name in the initializer.
        name: Box<str>,
        /// This spelling includes the containing type for the suggested correction.
        qualified: Box<str>,
    },
    /// CS1107 points to a second `in` modifier on the same parameter
    /// (ECMA-334 7th ed 15.6.2.1, General).
    DuplicateInputModifier,
    /// CS1611 points to `in` after `params` (ECMA-334 7th ed 15.6.2.1,
    /// General, and 15.6.2.6, Parameter arrays).
    ParamsWithInputModifier,
    /// CS8328 identifies two conflicting parameter modifiers
    /// (ECMA-334 7th ed 15.6.2.1, General).
    ConflictingInputModifiers {
        /// The first modifier in source order.
        first: &'static str,
        /// The modifier at the diagnostic location.
        second: &'static str,
    },
    /// CS9190 points to `readonly` after `in` in a parameter declaration
    /// (ECMA-334 7th ed 15.6.2.1, General).
    ReadonlyWithoutRef,
    /// A write through a read-only reference (ECMA-334 7th ed 15.6.2.3,
    /// Input parameters).
    ReadonlyVariableWrite {
        /// The variable that supplies the read-only reference.
        name: Box<str>,
        /// Whether the target is a member of the variable.
        member: bool,
        /// The operation that requires write access.
        write: WriteUse,
    },
    /// CS8374 rejects a reference to shorter-lived storage (ECMA-334
    /// 7th ed 9.7.2.9, Limitations on reference variables).
    NarrowerRefAssignment {
        /// The expression that supplies the reference.
        source: Box<str>,
        /// The variable that would hold the reference.
        target: Box<str>,
    },
    /// CS9194 reports a `ref` argument for an input parameter (ECMA-334
    /// 7th ed 12.6.4.2, Applicable function member).
    RefArgumentForInput {
        /// The argument's one-based position in the source.
        index: u32,
        /// The language version selected for the call.
        current: LanguageVersion,
    },
    /// CS8347 and CS8348 identify a result that can expose a reference to
    /// an argument outside its scope (ECMA-334 7th ed 9.7.2.6, Function invocation).
    RefCallEscape {
        /// The signature of the method, local function or indexer.
        method: Box<str>,
        /// The parameter whose argument limits the result's lifetime.
        parameter: Box<str>,
        /// Whether the reference designates a field of the result.
        member: bool,
    },
    /// A method or getter returns a read-only reference where a write is
    /// required (ECMA-334 7th ed 15.6.1, General, and 15.7.3, Accessors).
    ReadonlyResultWrite {
        /// The kind and name of the member that supplied the reference.
        subject: Box<str>,
        /// Whether the write targets a member of the referent.
        member: bool,
        /// The operation that needs write permission.
        write: WriteUse,
    },
    /// A readonly struct declares a mutable instance field
    /// (ECMA-334 7th ed 16.2.2, Struct modifiers).
    ReadonlyStructField,
    /// A readonly struct declares an instance property with a forbidden setter
    /// (ECMA-334 7th ed 16.2.2, Struct modifiers).
    ReadonlyStructSetter {
        /// Whether the compiler supplies the setter's body.
        automatic: bool,
    },
    /// A readonly struct declares a field-like event
    /// (ECMA-334 7th ed 16.2.2, Struct modifiers).
    ReadonlyStructEvent,
    /// The current instance is an input parameter (ECMA-334 7th ed
    /// 12.8.13, This access, and 15.6.2.3, Input parameters).
    ReadonlyThisAssignment,
    /// A write through the current instance requires a writable receiver
    /// (ECMA-334 7th ed 12.8.13, This access, and C# 8.0 proposal,
    /// Readonly Instance Members, Design).
    ReadonlyMemberWrite {
        /// The member expression that names the storage.
        subject: Box<str>,
        /// Whether the operation takes a writable reference.
        reference: bool,
    },
    /// Calling a mutable member requires a copy of the current instance
    /// (C# 8.0 proposal, Readonly Instance Members, Summary).
    ReadonlyReceiverCopy(Box<str>),
    /// A method group used in `nameof` has an explicit type argument list
    /// (ECMA-334 6th ed 11.7.20, Nameof expressions).
    MethodTypeArgumentsInNameof,
    /// A collection element calls an obsolete Add method (C# 3.0 spec
    /// 7.5.10.3, Collection initializers, and 17.4.3, The Obsolete attribute).
    ObsoleteCollectionAdd {
        /// The signature of the selected method.
        member: Box<str>,
        /// The text supplied by the method's author, if any.
        message: Option<Box<str>>,
        /// Whether this use stops compilation.
        error: bool,
    },
    /// An invocable value cannot supply the Add method for a collection
    /// element (C# 3.0 spec 7.5.10.3, Collection initializers).
    CollectionAddNotMethod(&'static str),
    /// The parameter cannot receive the requested caller information.
    InvalidCallerParameter(crate::bound::caller_info::InvalidCallerParameter),
    /// The caller attribute has no effect on this parameter.
    IneffectiveCallerAttribute(crate::bound::caller_info::IneffectiveCallerAttribute),
    /// CS0119. The receiver of a member access denotes an imported method group.
    ImportedMethodAsReceiver(Box<str>),
    /// The source of a query operation is a null literal.
    NullQuerySource,
    /// Two range declarations introduce the same name in a query body.
    DuplicateRangeVariable(Box<str>),
    /// A declaration in the enclosing scope already uses this range name.
    RangeVariableConflict(Box<str>),
    /// A let clause has no value to store.
    VoidRangeVariable,
    /// Lookup cannot find a query method for a sequence.
    MissingSequenceOperation(Box<str>, &'static str),
    /// The source does not supply the required query method.
    MissingQueryOperation(Box<str>, &'static str),
    /// Lookup of a name declared by the join fails in the outer key.
    InnerNameInOuterKey(Box<str>),
    /// Lookup of an outer name fails in the inner key.
    OuterNameInInnerKey(Box<str>),
    /// A reference argument names a range variable.
    RangeVariableByReference(Box<str>),
    /// Key selectors do not determine the method's type arguments.
    QueryKeyInference(&'static str, &'static str),
    /// A selector does not determine the method's type arguments.
    QuerySelectorInference(&'static str, &'static str),
    /// A subsequent source does not determine the collection type.
    QueryCollectionInference(Box<str>, Box<str>),
    /// An assignment targets a range variable.
    ReadOnlyRangeVariable(Box<str>),
    /// A method type parameter already has this range name.
    RangeVariableTypeParameter(Box<str>),
    /// An await expression occurs in a generated query selector.
    AwaitInQuerySelector,
    /// The partial method or its matching declaration is invalid.
    PartialMethod(crate::program::partial_methods::PartialMethodError),
    /// The caller cannot omit an argument on the strength of this default.
    IgnoredParameterDefault(Box<str>),
    /// Two declarations disagree about the variance of an interface parameter
    /// (ECMA-334 5th ed 18.2.3.1, General).
    PartialVarianceMismatch(Box<str>),
    /// A signature uses a type parameter in an unsafe position
    /// (C# 4.0 spec 13.1.3.1, Variance safety).
    InvalidVariance(Box<str>),
    /// The signature requires the static member exception
    /// (C# 9 proposal, Variance Safety for static interface members).
    StaticMemberVariance(Box<str>),
    /// The collection has no applicable instance method for this element
    /// (C# 3.0 spec 7.5.10.3, Collection initializers).
    CollectionRequiresInstanceAdd(Box<str>),
    /// An object initializer targets an array element where an indexer
    /// is required (ECMA-334 6th ed 11.7.15.3, Object initializers).
    ArrayInitializerRequiresIndexer(Box<str>),
    /// A default on the implementing declaration does not apply to calls
    /// (C# 4.0 spec 7.5.1.1, Corresponding parameters).
    PartialImplementationDefault(Box<str>),
    /// A synchronous Main takes precedence over a task-returning Main
    /// (ECMA-334 7th ed 7.1, Application startup).
    IgnoredTaskMain {
        /// The method that returns a task.
        ignored: Box<str>,
        /// The synchronous entry point.
        selected: Box<str>,
    },
    /// A generic task needs a builder with one type parameter
    /// (ECMA-334 7th ed 15.15.2, Task-type builder pattern).
    InvalidGenericBuilder(Box<str>),
    /// The builder's Task property must return the declared task type
    /// (ECMA-334 7th ed 15.15.2, Task-type builder pattern).
    WrongBuilderTask {
        /// The constructed builder type.
        builder: Box<str>,
        /// The async function's declared return type.
        task: Box<str>,
        /// The property's actual type.
        actual: Box<str>,
    },
    /// A non-generic task has no result (ECMA-334 7th ed 15.6.11, Method body).
    UnexpectedTaskResult {
        /// The async function.
        method: Box<str>,
        /// Its declared task type.
        task: Box<str>,
    },
    /// A return expression must convert to the task's result type
    /// (ECMA-334 7th ed 15.6.11, Method body).
    ReturnedTaskInsteadOfResult {
        /// The declared task type.
        task: Box<str>,
        /// The type of the result.
        result: Box<str>,
    },
    /// A lambda that produces a non-generic task cannot return a value
    /// (ECMA-334 7th ed 10.7.1, General).
    UnexpectedLambdaTaskResult(Box<str>),
    /// The operands must have the same number of elements
    /// (ECMA-334 7th ed 12.12.11, Tuple equality operators).
    TupleComparisonArity {
        /// The number of elements on the left.
        left: usize,
        /// The number of elements on the right.
        right: usize,
    },
    /// The operator pairs elements by position even when their names differ
    /// (ECMA-334 7th ed 12.12.11, Tuple equality operators).
    IgnoredTupleComparisonName(Box<str>),
    /// The same variable is the source and destination of an assignment.
    SelfAssignment,
    /// The explicit result differs from the delegate's return type
    /// (C# 10 proposal, Lambda improvements).
    LambdaReturnTypeMismatch(Box<str>),
    /// The lambda uses the contextual keyword var for its return type
    /// (C# 10 proposal, Lambda improvements).
    LambdaVarReturnType,
    /// Only one part can supply the parameter list (C# 9 proposal, Records).
    DuplicateRecordParameterList,
    /// A static initializer cannot read a primary parameter (C# 9 proposal,
    /// Records, Primary Constructor).
    RecordParameterUnavailable(Box<str>),
    /// A member with the parameter's name cannot supply its value
    /// (C# 9 proposal, Records, Properties, and C# 10 proposal, Record
    /// structs, Allow user-defined positional members to be fields).
    RecordPositionMismatch {
        /// The type that declares the member.
        owner: Box<str>,
        /// The name shared by the parameter and member.
        name: Box<str>,
        /// The type of the value at this position.
        expected: Box<str>,
    },
    /// The primary constructor never reads this parameter (C# 9 proposal,
    /// Records, Primary Constructor).
    UnreadRecordParameter {
        /// The parameter declared in the record header.
        name: Box<str>,
        /// The file that owns the header, which can precede other parts.
        unit: usize,
    },
    /// Only a synthesized position adds the property and field targets
    /// to a record parameter (C# 9 proposal, Records, Properties).
    IgnoredRecordAttributeTarget {
        /// The target word in the ignored section.
        target: Box<str>,
        /// Whether the target is valid on another declaration.
        recognized: bool,
        /// Whether the compiler generates the positional property.
        generated: bool,
    },
    /// A derived record must be able to override GetHashCode
    /// (C# 9 proposal, Records, Equality members).
    RecordMemberSealed {
        /// The signature of the sealed override.
        member: Box<str>,
    },
    /// The declared access differs from the access of the generated member
    /// (C# 9 proposal, Records, Equality members and Printing members).
    RecordMemberAccess {
        /// The signature of the written member.
        member: Box<str>,
        /// Whether the member must be private.
        private: bool,
    },
    /// A record's equality contract needs a getter (C# 9 proposal, Records, Equality members).
    RecordContractNeedsGetter {
        /// The qualified property name.
        property: Box<str>,
    },
    /// A protected declaration of the equality contract or printer in a sealed record.
    ProtectedMemberInSealedRecord {
        /// The signature of the written member.
        member: Box<str>,
    },
    /// A derived record needs access to the copy constructor
    /// (C# 9 proposal, Records, Copy and Clone members).
    RecordCopyAccess {
        /// The signature of the written copy constructor.
        constructor: Box<str>,
    },
    /// The initializer selects the wrong constructor for a record copy
    /// (C# 9 proposal, Records, Copy and Clone members).
    RecordCopyInitializer,
    /// An instance field of a record has a pointer type
    /// (C# 9 proposal, Records, Members of a record type).
    RecordPointerField {
        /// The type of the field, including any pointer suffixes.
        ty: Box<str>,
    },
    /// A record derives from an ordinary class other than object
    /// (C# 9 proposal, Records, Inheritance).
    RecordWithOrdinaryBase,
    /// An ordinary class derives from a record (C# 9 proposal, Records, Inheritance).
    OrdinaryClassWithRecordBase,
    /// Only the class base can take arguments (C# 9 proposal, Records).
    UnexpectedBaseArguments,
    /// The record declaration passes arguments without declaring a primary constructor
    /// (C# 9 proposal, Records).
    BaseArgumentsWithoutParameters,
    /// An init accessor cannot override a set accessor (C# 9 proposal, Records, Properties).
    RecordInitMismatch {
        /// The qualified name of the generated property.
        member: Box<str>,
        /// The qualified name of the inherited property.
        base_member: Box<str>,
    },
    /// A derived record must override its base's contract and printer
    /// (C# 9 proposal, Records, Equality members and Printing members).
    RecordExpectedOverride {
        /// The signature written in the derived record.
        member: Box<str>,
        /// The direct base record.
        base: Box<str>,
        /// Whether the declaration supplies the equality contract.
        property: bool,
    },
    /// Report an imported sealed ToString at the derived record's name.
    RecordInheritsSealedToString,
    /// The primary constructor takes the record itself as its only parameter
    /// (C# 9 proposal, Records, Primary Constructor and Copy and Clone members).
    RecordPrimaryCopyConflict,
    /// The diagnostic identifies the assembly that grants internal access.
    /// The member still requires access through the declaring type or a
    /// derived type (ECMA-334 7th ed 7.5.3, Accessibility domains).
    FriendAccessDenied(Box<str>),
    /// CS9079 reports an attempt to store a return-only reference in a
    /// variable with caller context (C# 11 proposal, Low Level Struct Improvements).
    ReturnOnlyRefAssignment {
        /// The expression that supplies the reference.
        source: Box<str>,
        /// The variable that would hold the reference.
        target: Box<str>,
    },
    /// CS9077 and CS9078 identify a parameter whose address can escape
    /// through a result but cannot be stored through another reference
    /// (C# 11 proposal, Low Level Struct Improvements).
    ReturnOnlyParameter {
        /// The parameter that supplies the address.
        name: Box<str>,
        /// Whether the expression takes the address of a member.
        member: bool,
    },
    /// CS8349 identifies a temporary whose address could escape its
    /// enclosing context (ECMA-334 7th ed 9.7.2.7, Values).
    TemporaryEscapes,
    /// CS9096 reports a ref assignment whose right operand has a wider
    /// value context than the alias (C# 11 proposal, Low Level Struct
    /// Improvements).
    WiderRefValue {
        /// The variable on the right of the assignment.
        source: Box<str>,
        /// The alias on the left of the assignment.
        target: Box<str>,
    },
    /// CS8350 reports a call that could write a short-lived value into
    /// a longer-lived argument (ECMA-334 7th ed 16.4.12.1, General).
    ArgumentEscapes {
        /// The method, constructor or accessor that could make the copy.
        method: Box<str>,
        /// The parameter that supplies the short-lived value.
        parameter: Box<str>,
    },
    /// Only one alternative has a ref keyword (ECMA-334 7th ed 12.18, Conditional operator).
    MixedConditionalReference,
    /// The second variable must match the first variable's type
    /// (ECMA-334 7th ed 12.18, Conditional operator).
    ConditionalReferenceType(Box<str>),
    /// The two variables have different limits on the values they can hold.
    ConditionalReferenceScope,
    /// The selected address would have to survive a later suspension.
    SuspendedConditionalReference,
    /// The method and the delegate differ in how they return their result
    /// (ECMA-334 7th ed 20.4, Delegate compatibility).
    DelegateRefMismatch {
        /// The selected method with its substituted parameter types.
        method: Box<str>,
        /// The target delegate type.
        delegate: Box<str>,
    },
    /// An auto-property cannot return a variable by reference
    /// (ECMA-334 7th ed 15.7.4, Automatically implemented properties).
    AutoPropertyReturnsByRef,
    /// Only a getter can supply the referenced variable
    /// (ECMA-334 7th ed 15.7.3, Accessors, and 15.9, Indexers).
    RefPropertyRequiresGetter,
    /// A ref-valued property or indexer permits only a getter
    /// (ECMA-334 7th ed 15.7.1, General, and 15.9, Indexers).
    RefPropertyHasSetter,
    /// The interface and its proposed implementation disagree on the
    /// kind of result (ECMA-334 7th ed 18.6.5, Interface mapping).
    InterfaceReferenceMismatch {
        /// The class or struct that lists the interface.
        type_name: Box<str>,
        /// The interface member that requires an implementation.
        interface_member: Box<str>,
        /// The candidate with a different return kind.
        member: Box<str>,
    },
    /// A method marked with UnmanagedCallersOnly cannot pass or return
    /// a managed reference (C# 9 proposal, Function Pointers).
    UnmanagedCallersOnlyReference,
    /// The state machine cannot recover the variable returned by this call.
    ReferenceAcrossAwait(Box<str>),
}

impl DiagnosticKind {
    /// The `CSxxxx` numeric code (confirmed against csc).
    #[must_use]
    pub fn code(&self) -> u16 {
        match self {
            DiagnosticKind::HidesInheritedMember { .. } => 108,
            DiagnosticKind::InvalidTupleElementName(error) => error.code(),
            DiagnosticKind::InferredTupleElementName { .. } => 8306,
            DiagnosticKind::UnnecessaryNew(_) => 109,
            DiagnosticKind::HidesVirtualMember { .. } => 114,
            DiagnosticKind::ExplicitFinalizerOverride => 249,
            DiagnosticKind::BaseFinalizerCall => 250,
            DiagnosticKind::FinalizerCall => 245,
            DiagnosticKind::InterfaceImplementationStatic { .. } => 736,
            DiagnosticKind::NoAccessorToOverride { setter: false, .. } => 545,
            DiagnosticKind::NoAccessorToOverride { setter: true, .. } => 546,
            DiagnosticKind::InvalidNamedAttributeParameterType { .. } => 655,
            DiagnosticKind::ReadOnlyThisByReference => 1605,
            DiagnosticKind::CannotReturnThisByReference => 8354,
            DiagnosticKind::AlreadyFixedAddress => 213,
            DiagnosticKind::NotFixable => 8385,
            DiagnosticKind::AddressOfCapturedLocal(_) => 1686,
            DiagnosticKind::NamedAttributeArgumentExpected => 1016,
            DiagnosticKind::InterfaceInstanceConstructor => 526,
            DiagnosticKind::ConditionalOverride(_) => 243,
            DiagnosticKind::ConditionalOnExplicitImplementation(_) => 577,
            DiagnosticKind::ConditionalInterfaceMember => 582,
            DiagnosticKind::ConditionalInterfaceImplementation { .. } => 629,
            DiagnosticKind::ConditionalOutParameter(_) => 685,
            DiagnosticKind::StaticConstructorInitializer(_) => 514,
            DiagnosticKind::StructBaseConstructorCall(_) => 522,
            DiagnosticKind::OverrideIsNewOrVirtual(_) => 113,
            DiagnosticKind::AbstractExternMember(_) => 180,
            DiagnosticKind::AbstractSealedMember(_) => 502,
            DiagnosticKind::AbstractVirtualMember { .. } => 503,
            DiagnosticKind::ConversionWithInterface(_) => 552,
            DiagnosticKind::ConversionWithBaseType(_) => 553,
            DiagnosticKind::ConversionWithDerivedType(_) => 554,
            DiagnosticKind::ConversionToSameType => 555,
            DiagnosticKind::BinaryOperatorArity(_) => 1534,
            DiagnosticKind::UnaryOperatorArity(_) => 1535,
            DiagnosticKind::BinaryOperatorParameterType => 563,
            DiagnosticKind::UnaryOperatorParameterType => 562,
            DiagnosticKind::StepOperatorParameterType => 559,
            DiagnosticKind::StepOperatorReturnType { .. } => 448,
            DiagnosticKind::TruthOperatorReturnType => 215,
            DiagnosticKind::FeatureNotInThisBuild { .. } => 1,
            DiagnosticKind::TypeNotFound { .. } => 246,
            DiagnosticKind::NameNotFound { .. } => 103,
            DiagnosticKind::ImplicitlyTypedLocalBadValue { .. } => 815,
            DiagnosticKind::ImplicitlyTypedLocalNotInitialized => 818,
            DiagnosticKind::ImplicitlyTypedLocalMultipleDeclarators => 819,
            DiagnosticKind::ImplicitlyTypedLocalArrayInitializer => 820,
            DiagnosticKind::ImplicitlyTypedLocalConstant => 822,
            DiagnosticKind::VarOutsideLocalDeclaration => 825,
            DiagnosticKind::GenericArityMismatch { .. } => 305,
            DiagnosticKind::TypeArgumentsCannotBeInferred { .. } => 411,
            DiagnosticKind::TypeArgumentMustBeReferenceType { .. } => 452,
            DiagnosticKind::TypeArgumentMustBeValueType { .. } => 453,
            DiagnosticKind::TypeArgumentMustBeUnmanaged { .. } => 8377,
            DiagnosticKind::TypeArgumentNeedsDefaultConstructor { .. } => 310,
            DiagnosticKind::TypeArgumentNoConversionToConstraint { conversion, .. } => {
                conversion.code()
            }
            DiagnosticKind::UnknownConstrainedTypeParameter { .. } => 699,
            DiagnosticKind::DuplicateConstraintClause { .. } => 409,
            DiagnosticKind::DuplicateConstraintType { .. } => 405,
            DiagnosticKind::ClassTypeConstraintMustBeFirst { .. } => 406,
            DiagnosticKind::CircularConstraintDependency { .. } => 454,
            DiagnosticKind::ConflictingParameterConstraints { .. } => 455,
            DiagnosticKind::ClassOrStructConstraintMustBeFirst => 449,
            DiagnosticKind::NewConstraintMustBeLast => 401,
            DiagnosticKind::NewConstraintWithStructConstraint => 451,
            DiagnosticKind::NewConstraintWithUnmanagedConstraint => 8375,
            DiagnosticKind::ClassTypeConstraintWithPrimary { unmanaged, .. } => {
                if *unmanaged {
                    8380
                } else {
                    450
                }
            }
            DiagnosticKind::SpecialClassConstraint { .. } => 702,
            DiagnosticKind::ValueTypeParameterAsConstraint { unmanaged, .. } => {
                if *unmanaged {
                    8379
                } else {
                    456
                }
            }
            DiagnosticKind::InvalidConstraintType { .. } => 701,
            DiagnosticKind::CannotCreateVariableTypeInstance { .. } => 304,
            DiagnosticKind::TypeParameterConstructorArguments { .. } => 417,
            DiagnosticKind::NonGenericTypeWithTypeArguments { .. } => 308,
            DiagnosticKind::ConstantOutOfRange { .. } => 31,
            DiagnosticKind::NonConstantEnumMember { .. } => 133,
            DiagnosticKind::ImplicitEnumValueOverflow { .. } => 543,
            DiagnosticKind::ConstantOverflowInCheckedContext => 220,
            DiagnosticKind::DecimalConstantOverflow => 463,
            DiagnosticKind::CheckedConstantConversionOverflow { .. } => 221,
            DiagnosticKind::VolatileFieldType { .. } => 677,
            DiagnosticKind::VolatileReferenceArgumentNotPermitted(_) => 420,
            DiagnosticKind::VolatileReferenceArgument(_) => 420,
            DiagnosticKind::RestrictedTypeReturn { .. } => 1599,
            DiagnosticKind::RestrictedTypeField { .. } => 610,
            DiagnosticKind::RestrictedTypeArrayElement { .. } => 611,
            DiagnosticKind::RestrictedTypeByReference { .. } => 1601,
            DiagnosticKind::OperatorMustBeStaticAndPublic { .. } => 558,
            DiagnosticKind::ExplicitImplementationAddsAccessor { .. } => 550,
            DiagnosticKind::ExplicitImplementationMissingAccessor { .. } => 551,
            DiagnosticKind::NoTargetTypeForNew | DiagnosticKind::NoTargetTypeForTuple { .. } => 8754,
            DiagnosticKind::IndexerNameOnExplicitImplementation => 415,
            DiagnosticKind::AbstractTypeSealedOrStatic { .. } => 418,
            DiagnosticKind::StaticClassSealed { .. } => 441,
            DiagnosticKind::StaticClassImplementsInterface { .. } => 714,
            DiagnosticKind::StaticClassWithBaseClass { .. } => 713,
            DiagnosticKind::TypeParameterAsBaseClass { .. } => 689,
            DiagnosticKind::InstanceMemberInStaticClass { .. } => 708,
            DiagnosticKind::InstanceConstructorInStaticClass => 710,
            DiagnosticKind::ProtectedMemberInStaticClass { .. } => 1057,
            DiagnosticKind::StaticMemberCannotBeVirtual { .. } => 112,
            DiagnosticKind::EnumUnderlyingTypeExpected => 1008,
            DiagnosticKind::MultipleClassBases { .. } => 1721,
            DiagnosticKind::EventTypeMustBeDelegate { .. } => 66,
            DiagnosticKind::OverloadableBinaryOperatorExpected => 1020,
            DiagnosticKind::ShiftCountMustBeInt { .. } => 564,
            DiagnosticKind::ShiftFirstOperandMustBeContainingType { .. } => 564,
            DiagnosticKind::ConditionalMethodMustReturnVoid { .. } => 578,
            DiagnosticKind::DeriveFromSealed { .. } => 509,
            DiagnosticKind::NamespaceElementBadAccessibility => 1527,
            DiagnosticKind::NoImplicitConversion { .. } => 29,
            DiagnosticKind::AmbiguousUserConversion { .. } => 457,
            DiagnosticKind::CannotConvertNullToValueType { .. } => 37,
            DiagnosticKind::TypeUsedAsValue { .. } => 119,
            DiagnosticKind::MethodUsedAsValue { .. } => 119,
            DiagnosticKind::OperatorNotApplicable { .. } => 19,
            DiagnosticKind::UnaryOperatorNotApplicable { .. } => 23,
            DiagnosticKind::ConditionalTypeMismatch { .. } => 173,
            DiagnosticKind::ConditionalTypeAmbiguous { .. } => 172,
            DiagnosticKind::ConditionalNeedsTargetTyping { .. } => 8957,
            DiagnosticKind::NotAssignable => 131,
            DiagnosticKind::CannotAssignToMethodGroup { .. } => 1656,
            DiagnosticKind::ReadonlyLocalWrite { member, write, .. } => {
                match (*member, matches!(write, WriteUse::Assign)) {
                    (false, true) => 1656,
                    (false, false) => 1657,
                    (true, true) => 1654,
                    (true, false) => 1655,
                }
            }
            DiagnosticKind::ReturnValueNotVariable { .. } => 1612,
            DiagnosticKind::UnboxingResultNotVariable => 445,
            DiagnosticKind::MemberNotFound { .. } => 117,
            DiagnosticKind::MemberSignatureNotSupported { .. } => 2,
            DiagnosticKind::SwitchExpressionExceptionMissing => 3,
            DiagnosticKind::NoOverloadForArgumentCount { .. } => 1501,
            DiagnosticKind::NoParameterNamed { .. } => 1739,
            DiagnosticKind::NamedArgumentUsedPositionally { .. } => 1744,
            DiagnosticKind::NamedArgumentOutOfPosition { .. } => 8323,
            DiagnosticKind::NonTrailingNamedArgument => 1738,
            DiagnosticKind::PredefinedTypeMissing { .. } => 518,
            DiagnosticKind::ArglistOutsideVarargMethod => 190,
            DiagnosticKind::ArglistOutsideCall => 226,
            DiagnosticKind::NoArgumentForArglist { .. } => 7036,
            DiagnosticKind::MissingArgumentForParameter { .. } => 7036,
            DiagnosticKind::ArgumentModeRequired { .. } => 1620,
            DiagnosticKind::ArgumentModeForbidden { .. } => 1615,
            DiagnosticKind::OverloadDiffersOnlyByRefOut { .. } => 663,
            DiagnosticKind::ArgumentConversion { .. } => 1503,
            DiagnosticKind::AmbiguousCall { .. } => 121,
            DiagnosticKind::AmbiguousMember { .. } => 229,
            DiagnosticKind::UsingStaticNamesANamespace { .. } => 7007,
            DiagnosticKind::Inaccessible { .. } => 122,
            DiagnosticKind::InvalidAttributeParameterType { .. } => 181,
            DiagnosticKind::NotAValidNamedAttributeArgument { .. } => 617,
            DiagnosticKind::ProtectedQualifier { .. } => 1540,
            DiagnosticKind::EventOutsideAddRemove { .. } => 70,
            DiagnosticKind::NoEnclosingLoop => 139,
            DiagnosticKind::MultipleEntryPoints => 17,
            DiagnosticKind::NoEntryPoint => 5001,
            DiagnosticKind::TopLevelStatementsIgnoreMain { .. } => 7022,
            DiagnosticKind::TopLevelLocalUsedOutside { .. } => 8801,
            DiagnosticKind::TopLevelStatementsInSeveralUnits => 8802,
            DiagnosticKind::TopLevelStatementsNeedExecutable => 8805,
            DiagnosticKind::MethodGroupToNonDelegate { .. } => 428,
            DiagnosticKind::ConstantExpected => 150,
            DiagnosticKind::ConstantOfTypeExpected { .. } => 9135,
            DiagnosticKind::InvalidExpressionTerm { .. } => 1525,
            DiagnosticKind::ExpressionHasNoName => 8081,
            DiagnosticKind::DuplicateCaseLabel { .. } => 152,
            DiagnosticKind::SwitchFallThrough { .. } => 163,
            DiagnosticKind::SwitchFallOutFinal { .. } => 8070,
            DiagnosticKind::DuplicateLocal { .. } => 128,
            DiagnosticKind::LocalShadowsEnclosing { .. } => 136,
            DiagnosticKind::LocalConflictsWithMethodTypeParameter { .. } => 412,
            DiagnosticKind::MethodGroupNotNullable => 8978,
            DiagnosticKind::ConditionalAccessTypeCannotBeNullable { .. } => 8978,
            DiagnosticKind::IllegalStatementExpression => 201,
            DiagnosticKind::MissingPartialModifier { .. } => 260,
            DiagnosticKind::PartialDeclarationsDifferentKinds { .. } => 261,
            DiagnosticKind::PartialDeclarationsConflictingAccessibility { .. } => 262,
            DiagnosticKind::PartialDeclarationsDifferentBases { .. } => 263,
            DiagnosticKind::PartialDeclarationsTypeParameterNames { .. } => 264,
            DiagnosticKind::PartialDeclarationsInconsistentConstraints { .. } => 265,
            DiagnosticKind::DuplicateTypeInNamespace { .. } => 101,
            DiagnosticKind::DuplicateMember { .. } => 102,
            DiagnosticKind::DuplicateParameterName { .. } => 100,
            DiagnosticKind::ImplementingAccessorNotPublic { .. } => 277,
            DiagnosticKind::InterfaceImplementationNotPublic { .. } => 737,
            DiagnosticKind::InterfaceImplementationReturnType { .. } => 738,
            DiagnosticKind::InterfaceImplementationConstraints { .. } => 425,
            DiagnosticKind::ExplicitMethodNotInInterface { .. } => 539,
            DiagnosticKind::InheritedMethodConstraints => 460,
            DiagnosticKind::InheritedConstraintMismatch { value_type: true, .. } => 8666,
            DiagnosticKind::InheritedConstraintMismatch { value_type: false, .. } => 8665,
            DiagnosticKind::ConstructorCallsItself { .. } => 516,
            DiagnosticKind::ConstructorInitializerCycle { .. } => 768,
            DiagnosticKind::UsingRequiresDisposable { .. } => 1674,
            DiagnosticKind::NotAnAttributeClass { .. } => 616,
            DiagnosticKind::AmbiguousAttribute { .. } => 1614,
            DiagnosticKind::DuplicateAttribute { .. } => 579,
            DiagnosticKind::NonConstantAttributeArgument => 182,
            DiagnosticKind::OpenTypeInAttributeArgument { .. } => 416,
            DiagnosticKind::ThrowExpressionNotAllowed => 8115,
            DiagnosticKind::ByRefLikeFieldType { .. } => 8345,
            DiagnosticKind::ByRefLikeTypeArgument { .. } => 9244,
            DiagnosticKind::UnsafeCodeRequiresOption => 227,
            DiagnosticKind::PointerInSafeContext => 214,
            DiagnosticKind::SizeofRequiresUnsafe { .. } => 233,
            DiagnosticKind::VoidPointerArithmetic => 242,
            DiagnosticKind::ManagedTypeAddress { .. } => 208,
            DiagnosticKind::StackAllocInHandler => 255,
            DiagnosticKind::StackAllocNegativeSize => 247,
            DiagnosticKind::NoBestTypeForImplicitArray => 826,
            DiagnosticKind::ArrayCreationNeedsSize => 1586,
            DiagnosticKind::StackAllocConversion { .. } => 8346,
            DiagnosticKind::StackAllocEscapes { .. } => 8353,
            DiagnosticKind::StackBoundLocalEscapes { .. } => 8352,
            DiagnosticKind::NonConstantFieldInitializer { .. } => 133,
            DiagnosticKind::NonNullReferenceConstant { .. } => 134,
            DiagnosticKind::OverloadableUnaryOperatorExpected => 1019,
            DiagnosticKind::CatchAfterGeneralCatch => 1017,
            DiagnosticKind::ConversionMustInvolveEnclosingType => 556,
            DiagnosticKind::ForEachNotEnumerable { .. } => 1579,
            DiagnosticKind::ForEachInvalidEnumerator { .. } => 202,
            DiagnosticKind::VoidParameter => 1536,
            DiagnosticKind::ArrayInitializerLength { .. } => 847,
            DiagnosticKind::NestedArrayInitializerExpected => 846,
            DiagnosticKind::UnexpectedArrayInitializer => 623,
            DiagnosticKind::GotoCaseOutsideSwitch => 153,
            DiagnosticKind::RethrowOutsideCatch => 156,
            DiagnosticKind::ControlLeavesFinally => 157,
            DiagnosticKind::DuplicateUsingAlias { .. } => 1537,
            DiagnosticKind::RepeatedUsingDirective { .. } => 105,
            DiagnosticKind::UsingNamespaceNamesAType { .. } => 138,
            DiagnosticKind::DivisionByConstantZero => 20,
            DiagnosticKind::LockRequiresReferenceType { .. } => 185,
            DiagnosticKind::CannotCreateAbstractInstance { .. } => 144,
            DiagnosticKind::PointerTypeInObjectCreation { .. } => 1919,
            DiagnosticKind::StaticConstructorAccessibility { .. } => 515,
            DiagnosticKind::MethodMustHaveReturnType => 1520,
            DiagnosticKind::BaseTypeNotInterface { .. } => 527,
            DiagnosticKind::DestructorNameMismatch => 574,
            DiagnosticKind::DestructorNotInClass => 575,
            DiagnosticKind::RecordEqualsWithoutGetHashCode { .. } => 8851,
            DiagnosticKind::RecordMemberNamedClone => 8859,
            DiagnosticKind::RecordConstructorMustChainToThis => 8862,
            DiagnosticKind::RecordMemberNotOverriding { .. } => 8869,
            DiagnosticKind::RecordMemberNotOverridable { .. } => 8872,
            DiagnosticKind::RecordMemberNotPublic { .. } => 8873,
            DiagnosticKind::RecordMemberReturn { .. } => 8874,
            DiagnosticKind::RecordMemberStatic { .. } => 8877,
            DiagnosticKind::DuplicateMethod { .. } => 111,
            DiagnosticKind::DuplicateLabel { .. } => 140,
            DiagnosticKind::UndefinedLabel { .. } => 159,
            DiagnosticKind::UnreferencedLabel => 164,
            DiagnosticKind::AbstractMethodWithBody { .. } => 500,
            DiagnosticKind::MethodMustHaveBody { .. } => 501,
            DiagnosticKind::AutoPropertyMustHaveGetAccessor => 8051,
            DiagnosticKind::InitializerOnNonAutoProperty => 8050,
            DiagnosticKind::InstancePropertyInitializerInInterface => 8053,
            DiagnosticKind::AccessorAccessibilityNotMoreRestrictive { .. } => 273,
            DiagnosticKind::AccessorAccessibilityOnBothAccessors { .. } => 274,
            DiagnosticKind::AccessorAccessibilityNeedsBothAccessors { .. } => 276,
            DiagnosticKind::AbstractPropertyHasPrivateAccessor { .. } => 442,
            DiagnosticKind::FeatureRequiresLaterVersion { current, .. } => current.feature_gate_code(),
            DiagnosticKind::NullableTypeInPattern { .. } => 8116,
            DiagnosticKind::NullableAnnotationOutsideContext => 8632,
            DiagnosticKind::NullableUnconstrainedTypeParameter => 8627,
            DiagnosticKind::TypeofNullableReferenceType => 8639,
            DiagnosticKind::AsNullableReferenceType { .. } => 8651,
            DiagnosticKind::NullableReferenceTypeInObjectCreation => 8628,
            DiagnosticKind::InvalidBaseType => 1521,
            DiagnosticKind::InterfaceMemberModifier { .. } => 8703,
            DiagnosticKind::AbstractMemberInNonAbstractType { .. } => 513,
            DiagnosticKind::VirtualOrAbstractMemberIsPrivate { .. } => 621,
            DiagnosticKind::ModifierNotValidForItem { .. } => 106,
            DiagnosticKind::SealedMemberIsNotOverride { .. } => 238,
            DiagnosticKind::AbstractEventWithAccessors { .. } => 8712,
            DiagnosticKind::ProtectedMemberInStruct { .. } => 666,
            DiagnosticKind::MemberNamedLikeType { .. } => 542,
            DiagnosticKind::StaticConstructorHasParameters { .. } => 132,
            DiagnosticKind::VoidField => 670,
            DiagnosticKind::VoidLocal => 1547,
            DiagnosticKind::SwitchGoverningType => 151,
            DiagnosticKind::SwitchExpressionNotValue { .. } => 8119,
            DiagnosticKind::ExternMemberHasNoAttributes { .. } => 626,
            DiagnosticKind::ExternConstructor { .. } => 824,
            DiagnosticKind::ExternMemberHasBody { .. } => 179,
            DiagnosticKind::PatternTypeUnreachable { .. } => 8121,
            DiagnosticKind::PatternOperandHasNoValue { .. } => 8117,
            DiagnosticKind::SwitchExpressionNotExhaustive => 8509,
            DiagnosticKind::SwitchExpressionNoBestType => 8506,
            DiagnosticKind::FieldInitializerReference { .. } => 236,
            DiagnosticKind::RequiredAfterOptionalParameter => 1737,
            DiagnosticKind::ByRefParameterWithDefault => 1741,
            DiagnosticKind::ParamsParameterWithDefault => 1751,
            DiagnosticKind::DefaultValueNotConstant { .. } => 1736,
            DiagnosticKind::DefaultValueWrongType { .. } => 1750,
            DiagnosticKind::DefaultValueReferenceNotNull { .. } => 1763,
            DiagnosticKind::DefaultLiteralNoTarget => 8716,
            DiagnosticKind::SwitchCaseSubsumed => 8120,
            DiagnosticKind::DiscardWithoutType => 8183,
            DiagnosticKind::VoidAssignedToDiscard => 8209,
            DiagnosticKind::DefaultLiteralAmbiguousOperator { .. } => 8315,
            DiagnosticKind::DefaultLiteralOrderingOperand { .. } => 8310,
            DiagnosticKind::DefaultLiteralPattern => 8505,
            DiagnosticKind::DefaultValueNullableNotSimple { .. } => 1770,
            DiagnosticKind::ParamsNotLast => 231,
            DiagnosticKind::ParamsNotArray => 225,
            DiagnosticKind::InconsistentAccessibility { position, .. } => position.code(),
            DiagnosticKind::ConstFieldRequiresValue => 145,
            DiagnosticKind::InterfaceCannotContainInstanceField => 525,
            DiagnosticKind::ReadonlyFieldWrite {
                is_static,
                member,
                write,
                ..
            } => match (write, *member, *is_static) {
                (WriteUse::Assign, false, false) => 191,
                (WriteUse::Assign, false, true) => 198,
                (WriteUse::Assign, true, false) => 1648,
                (WriteUse::Assign, true, true) => 1650,
                (WriteUse::Reference, false, false) => 192,
                (WriteUse::Reference, false, true) => 199,
                (WriteUse::Reference, true, false) => 1649,
                (WriteUse::Reference, true, true) => 1651,
                (WriteUse::Return, false, false) => 8160,
                (WriteUse::Return, false, true) => 8161,
                (WriteUse::Return, true, false) => 8162,
                (WriteUse::Return, true, true) => 8163,
            },
            DiagnosticKind::InitOnlyAssignment { .. } => 8852,
            DiagnosticKind::PropertyCannotBeAssigned { .. } => 200,
            DiagnosticKind::PropertyHasNoGetter { .. } => 154,
            DiagnosticKind::PropertyAccessorInaccessible { getter, .. } => if *getter { 271 } else { 272 },
            DiagnosticKind::MemberNotFoundOnExpression { .. } => 1061,
            DiagnosticKind::DeconstructWrongCardinality { .. } => 8132,
            DiagnosticKind::MissingDeconstruct { .. } => 8129,
            DiagnosticKind::UninferredDeconstructionVariable { .. } => 8130,
            DiagnosticKind::DeconstructedValueHasNoType => 8131,
            DiagnosticKind::VoidTupleElement => 8210,
            DiagnosticKind::TupleElementNameIgnored { .. } => 8123,
            DiagnosticKind::TupleDoesNotConvert { .. } => 8135,
            DiagnosticKind::AsOperandIsTypelessTuple => 8307,
            DiagnosticKind::DeclarationNotPermitted => 8185,
            DiagnosticKind::NotACollectionInitializerTarget { .. } => 1922,
            DiagnosticKind::StaticMemberInObjectInitializer { .. } => 1914,
            DiagnosticKind::ValueTypePropertyInitializer { .. } => 1918,
            DiagnosticKind::RequiredMemberMustBeSettable { .. } => 9034,
            DiagnosticKind::RequiredMemberLessVisible { .. } => 9032,
            DiagnosticKind::RequiredMemberMustBeSet { .. } => 9035,
            DiagnosticKind::RequiredMemberNeedsValue { .. } => 9036,
            DiagnosticKind::OverrideMustBeRequired { .. } => 9030,
            DiagnosticKind::InterfaceMemberNotImplemented { .. } => 535,
            DiagnosticKind::NoMethodToOverride { .. } => 115,
            DiagnosticKind::AmbiguousOverrideAfterSubstitution { .. } => 462,
            DiagnosticKind::CannotOverrideNonVirtual { .. } => 506,
            DiagnosticKind::CaughtTypeMustBeException => 155,
            DiagnosticKind::OperatorRequiresMatchingOperator { .. } => 216,
            DiagnosticKind::CannotOverrideSealed { .. } => 239,
            DiagnosticKind::OverrideChangesAccess { .. } => 507,
            DiagnosticKind::OverrideReturnTypeMismatch { .. } => 508,
            DiagnosticKind::OverridePropertyTypeMismatch { .. } => 1715,
            DiagnosticKind::AbstractMemberNotImplemented { .. } => 534,
            DiagnosticKind::CircularBase { .. } => 146,
            DiagnosticKind::CircularConstant { .. } => 110,
            DiagnosticKind::StructLayoutCycle { .. } => 523,
            DiagnosticKind::CircularInterface { .. } => 529,
            DiagnosticKind::ExplicitConversionExists { .. } => 266,
            DiagnosticKind::UnusedLocal { .. } => 168,
            DiagnosticKind::UnusedLocalValue { .. } => 219,
            DiagnosticKind::UnusedField { .. } => 414,
            DiagnosticKind::FieldNeverUsed { .. } => 169,
            DiagnosticKind::FieldNeverAssigned { .. } => 649,
            DiagnosticKind::UnreachableCode => 162,
            DiagnosticKind::DelegateReferenceComparison => 252,
            DiagnosticKind::ObjectReferenceRequired { .. } => 120,
            DiagnosticKind::TypeParameterMemberLookup { .. } => 704,
            DiagnosticKind::StaticVirtualMemberThroughInterface => 8926,
            DiagnosticKind::ThisInStaticContext => 26,
            DiagnosticKind::ThisNotAvailableInContext => 27,
            DiagnosticKind::StaticMemberViaInstance { .. } => 176,
            DiagnosticKind::CannotIndex { .. } => 21,
            DiagnosticKind::WrongIndexCount { .. } => 22,
            DiagnosticKind::ArrayIndexNamedArgument => 1742,
            DiagnosticKind::NoConstructor { .. } => 1729,
            DiagnosticKind::MethodNameExpected => 149,
            DiagnosticKind::NonInvocableMember { .. } => 1955,
            DiagnosticKind::TypeArgumentsOnNonGenericName { .. } => 307,
            DiagnosticKind::NamespaceUsedLikeVariable { .. } => 118,
            DiagnosticKind::NoOverloadMatchesDelegate { .. } => 123,
            DiagnosticKind::ConditionalDelegate(_) => 1618,
            DiagnosticKind::WrongDelegateReturnType { .. } => 407,
            DiagnosticKind::ReturnValueInVoidMethod { .. } => 127,
            DiagnosticKind::ReturnValueRequired { .. } => 126,
            DiagnosticKind::ByRefReturnInValueMethod => 8149,
            DiagnosticKind::ByValueReturnInRefMethod => 8150,
            DiagnosticKind::CannotReturnLocalByReference { .. } => 8168,
            DiagnosticKind::CannotReturnParameterByReference { .. } => 8166,
            DiagnosticKind::ExpressionCannotBeReturnedByReference => 8156,
            DiagnosticKind::RefReturnTypeMismatch { .. } => 8151,
            DiagnosticKind::RefOperandNotAssignable => 1510,
            DiagnosticKind::RefOperandNonRefProperty => 206,
            DiagnosticKind::RefAssignTargetNotRef => 8373,
            DiagnosticKind::RefAssignTypeMismatch { .. } => 8173,
            DiagnosticKind::StepOperandNotAssignable => 1059,
            DiagnosticKind::ByRefLocalMustHaveInitializer { .. } => 8174,
            DiagnosticKind::CannotInitializeByRefWithValue => 8172,
            DiagnosticKind::CannotInitializeByValueWithRef => 8171,
            DiagnosticKind::CannotReturnRefLocalInitializedToValue { .. } => 8157,
            DiagnosticKind::CannotReturnScopedParameterByReference { .. } => 9075,
            DiagnosticKind::CannotReturnStructReceiverByReference => 8170,
            DiagnosticKind::CannotReturnParameterFieldByReference { .. } => 8167,
            DiagnosticKind::CannotReturnLocalFieldByReference { .. } => 8169,
            DiagnosticKind::CannotReturnRefLocalFieldByReference { .. } => 8158,
            DiagnosticKind::CannotReturnScopedParameterFieldByReference { .. } => 9076,
            DiagnosticKind::NotAllPathsReturn { .. } => 161,
            DiagnosticKind::CannotCast { .. } => 30,
            DiagnosticKind::TypeTestOnPointer => 244,
            DiagnosticKind::AsConversionMissing { .. } => 39,
            DiagnosticKind::AsTargetMustBeReference { .. } => 77,
            DiagnosticKind::AsTypeParameterMustBeReference { .. } => 413,
            DiagnosticKind::UseOfUnassignedLocal { .. } => 165,
            DiagnosticKind::UseOfPossiblyUnassignedField { .. } => 170,
            DiagnosticKind::OutParameterNotAssigned { .. } => 177,
            DiagnosticKind::NamespaceMemberNotFound { .. } => 234,
            DiagnosticKind::GlobalNamespaceMemberNotFound { .. } => 400,
            DiagnosticKind::AliasNotFound { .. } => 432,
            DiagnosticKind::AliasQualifierNamesType { .. } => 431,
            DiagnosticKind::AmbiguousReference { .. } => 104,
            DiagnosticKind::AsyncReturnType => 1983,
            DiagnosticKind::AsyncByRefParameter => 1988,
            DiagnosticKind::AsyncReturnWithValue { .. } => 1997,
            DiagnosticKind::AsyncReturnOfTask { .. } => 4016,
            DiagnosticKind::AsyncByRefLikeParameter { .. } => 4012,
            DiagnosticKind::CannotAwaitVoid => 4008,
            DiagnosticKind::CannotAwaitExpression { .. } => 4001,
            DiagnosticKind::AwaitRequiresSuitableGetAwaiter { .. } => 1986,
            DiagnosticKind::AwaiterMustImplementINotifyCompletion { .. } => 4027,
            DiagnosticKind::AwaitInCatch => 1985,
            DiagnosticKind::AwaitInFinally => 1984,
            DiagnosticKind::AwaitInLock => 1996,
            DiagnosticKind::AwaitInCatchFilter => 7094,
            DiagnosticKind::AwaitInNonAsyncLambda => 4034,
            DiagnosticKind::LambdaNeedsDelegateTarget { .. } => 1660,
            DiagnosticKind::LambdaTypeNotInferred => 8917,
            DiagnosticKind::LambdaParameterCount { .. } => 1593,
            DiagnosticKind::LambdaParameterTypesMixed => 748,
            DiagnosticKind::LambdaParameterModifierRequired { .. } => 1676,
            DiagnosticKind::LambdaParameterModifierNotAllowed { .. } => 1677,
            DiagnosticKind::LambdaParameterTypesDoNotMatch { .. } => 1661,
            DiagnosticKind::LambdaParameterTypeMismatch { .. } => 1678,
            DiagnosticKind::LambdaCapturesStructThis => 1673,
            DiagnosticKind::LambdaCapturesByRefParameter { .. } => 1628,
            DiagnosticKind::LambdaCapturesRefLocal { .. } => 8175,
            DiagnosticKind::LambdaCapturesRefLikeParameter { .. } => 9108,
            DiagnosticKind::LambdaReturnsValueToVoidDelegate => 8030,
            DiagnosticKind::AsyncLambdaReturnsValueToTask => 8031,
            DiagnosticKind::LambdaReturnDoesNotConvert => 1662,
            DiagnosticKind::AsyncLambdaNeedsTask { .. } => 4010,
            DiagnosticKind::LambdaNotAllPathsReturn { .. } => 1643,
            DiagnosticKind::ConstantTrueFilter => 7095,
            DiagnosticKind::ConstantFalseFilter => 8360,
            DiagnosticKind::AsyncVoidEntryPoint => 4009,
            DiagnosticKind::LocalFunctionNeverUsed { .. } => 8321,
            DiagnosticKind::StaticLocalFunctionCapture { .. } => 8421,
            DiagnosticKind::StaticLocalFunctionThis => 8422,
            DiagnosticKind::LocalFunctionMissingBody { .. } => 8112,
            DiagnosticKind::AwaitInUnsafeContext => 4004,
            DiagnosticKind::ForEachIterationVariableNotDeclared => 8186,
            DiagnosticKind::NegativeArrayLength => 248,
            DiagnosticKind::ParenthesizedMethodGroup => 119,
            DiagnosticKind::VolatileFieldAddressNotPermitted(_) => 420,
            DiagnosticKind::AddressRequiresVariable => 211,
            DiagnosticKind::TypeUsedLikeVariable(_) => 118,
            DiagnosticKind::IndirectionRequiresPointer => 193,
            DiagnosticKind::ExceptionAlreadyCaught { .. } => 160,
            DiagnosticKind::GotoCaseExplicitConversion { .. } => 469,
            DiagnosticKind::AmbiguousUnaryOperator { .. } => 35,
            DiagnosticKind::AmbiguousBinaryOperator { .. } => 34,
            DiagnosticKind::AliasConflictsWithMember { .. } => 576,
            DiagnosticKind::ConditionalLogicalSignature { .. } => 217,
            DiagnosticKind::ConditionalLogicalTruthPair { .. } => 218,
            DiagnosticKind::BaseInStaticContext => 1511,
            DiagnosticKind::BaseNotAvailableInContext => 1512,
            DiagnosticKind::MoveableVariableAddress => 212,
            DiagnosticKind::InvalidTypeTestOperand => 837,
            DiagnosticKind::AbstractBaseMember { .. } => 205,
            DiagnosticKind::InconsistentSimpleName { .. } => 135,
            DiagnosticKind::ConstantCannotBeStatic { .. } => 504,
            DiagnosticKind::ReadonlyVolatileField(_) => 678,
            DiagnosticKind::InvalidConstantType(_) => 283,
            DiagnosticKind::InvalidAttributeTarget { .. } => 592,
            DiagnosticKind::AttributeUsageOnNonAttributeClass(_) => 641,
            DiagnosticKind::ConflictingAccessModifiers => 107,
            DiagnosticKind::EventMissingAccessor(_) => 65,
            DiagnosticKind::AbstractEventInitializer(_) => 74,
            DiagnosticKind::ExternEventInitializer(_) => 8760,
            DiagnosticKind::InstanceInterfaceEventInitializer(_) => 68,
            DiagnosticKind::PriorityNotAllowed => 9262,
            DiagnosticKind::EnclosingLabelConflict { .. } => 158,
            DiagnosticKind::DeriveFromSpecialClass { .. } => 644,
            DiagnosticKind::DuplicateConversion(_) => 557,
            DiagnosticKind::IndexerValueParameter => 316,
            DiagnosticKind::OperatorRefOrOut => 631,
            DiagnosticKind::OperatorParameterArray => 1670,
            DiagnosticKind::ReservedAccessor { .. } => 82,
            DiagnosticKind::ExplicitQualifierNotInterface(_) => 538,
            DiagnosticKind::ExplicitInterfaceNotImplemented { .. } => 540,
            DiagnosticKind::ExplicitMethodReturnType { .. } => 9334,
            DiagnosticKind::ExplicitMethodForAccessor { .. } => 683,
            DiagnosticKind::ExplicitMemberType { .. } => 9333,
            DiagnosticKind::ExplicitImplementationAddsParams { .. } => 466,
            DiagnosticKind::Obsolete(_) => 612,
            DiagnosticKind::ObsoleteWarning { .. } => 618,
            DiagnosticKind::ObsoleteError { .. } => 619,
            DiagnosticKind::ConstructorFieldNotAssigned { .. } => 171,
            DiagnosticKind::UnassignedThis => 188,
            DiagnosticKind::UnassignedThisField { .. } => 9015,
            DiagnosticKind::ObsoleteEventAccessor => 8423,
            DiagnosticKind::ConstructorPropertyNotAssigned { .. } => 843,
            DiagnosticKind::UnassignedThisProperty { .. } => 9014,
            DiagnosticKind::AliasQualifiedNameNotExpression => 8083,
            DiagnosticKind::PointerTypeArgument(_) => 306,
            DiagnosticKind::EventRequiresAddRemove(_) => 79,
            DiagnosticKind::NestedTypeNotFound { .. } => 426,
            DiagnosticKind::AnonymousMethodParameterTypesDoNotMatch(_) => 1661,
            DiagnosticKind::AnonymousMethodNotAllPathsReturn(_) => 1643,
            DiagnosticKind::AnonymousMethodReturnTypeMismatch => 1662,
            DiagnosticKind::ControlLeavesAnonymousMethod => 1632,
            DiagnosticKind::LocalBeforeDeclaration(_) => 841,
            DiagnosticKind::LocalBeforeDeclarationHidesField { .. } => 844,
            DiagnosticKind::DuplicateNamedAttributeArgument(_) => 643,
            DiagnosticKind::DuplicateNamedArgument(_) => 1740,
            DiagnosticKind::RelationalPatternType(_) => 8781,
            DiagnosticKind::RelationalPatternNaN => 8782,
            DiagnosticKind::ImpossiblePattern(_) => 8518,
            DiagnosticKind::InevitablePattern(_) => 8794,
            DiagnosticKind::ConstantPatternMatch => 8793,
            DiagnosticKind::ConstantPatternMismatch => 8519,
            DiagnosticKind::SwitchArmSubsumed => 8510,
            DiagnosticKind::DoubleLiteralSuffix { .. } => 664,
            DiagnosticKind::MethodGroupToObject(_) => 8974,
            DiagnosticKind::InvalidPatternVariable => 8780,
            DiagnosticKind::ConstantValueMatch => 8520,
            DiagnosticKind::StaticPatternType(_) => 723,
            DiagnosticKind::MissingPropertyName => 8503,
            DiagnosticKind::NestedTypeInPropertyPattern { .. } => 572,
            DiagnosticKind::TuplePatternArity { .. } => 8502,
            DiagnosticKind::TuplePatternName { .. } => 8516,
            DiagnosticKind::DeconstructPatternName { .. } => 8517,
            DiagnosticKind::PositionalIdentifierExpected => 1001,
            DiagnosticKind::TupleInterfaceElementName => 8522,
            DiagnosticKind::VarPatternNamesType => 8508,
            DiagnosticKind::ReadonlyReturnWrite { .. } => 8331,
            DiagnosticKind::VariableUsedLikeType(_) => 118,
            DiagnosticKind::UnderscoreConstant => 8512,
            DiagnosticKind::UnderscoreType(_) => 8513,
            DiagnosticKind::OpenTypePattern { .. } => 8314,
            DiagnosticKind::MissingPatternType { .. } => 426,
            DiagnosticKind::OpenConstantPattern { .. } => 8511,
            DiagnosticKind::NullStringPattern { .. } => 9013,
            DiagnosticKind::MissingCompilerMember { .. } => 656,
            DiagnosticKind::SwitchMissingCase(_) => 8509,
            DiagnosticKind::SwitchMissingEnumValue(_) => 8524,
            DiagnosticKind::SwitchMissingNull(_) => 8655,
            DiagnosticKind::SwitchGuardedCase(_) => 8846,
            DiagnosticKind::SwitchGuardedNull(_) => 8847,
            DiagnosticKind::MissingCompilerRequiredMember(_) => 656,
            DiagnosticKind::InvalidIteratorReturnType { .. } => 1624,
            DiagnosticKind::IteratorRequiresAsync { .. } => 8403,
            DiagnosticKind::IteratorByRefParameter => 1623,
            DiagnosticKind::IteratorVariableArguments => 1636,
            DiagnosticKind::IteratorByRefReturn(_) => 8154,
            DiagnosticKind::YieldInLambda => 1621,
            DiagnosticKind::ReturnInIterator => 1622,
            DiagnosticKind::YieldInFinally => 1625,
            DiagnosticKind::YieldInTryWithCatch => 1626,
            DiagnosticKind::YieldInCatch => 1631,
            DiagnosticKind::IteratorPointerParameter => 1637,
            DiagnosticKind::IteratorStorage(_) => 4007,
            DiagnosticKind::IteratorRefStruct(_) => 4013,
            DiagnosticKind::DuplicateMemberInitializer(_) => 1912,
            DiagnosticKind::ReadonlyFieldInitializer { .. } => 1917,
            DiagnosticKind::InvalidInitializerMember(_) => 1913,
            DiagnosticKind::InvalidEventAssignment(_) => 79,
            DiagnosticKind::StaticCollectionAdd(_) => 1921,
            DiagnosticKind::InvalidCollectionArguments(_) => 1950,
            DiagnosticKind::ByRefCollectionAdd(_) => 1954,
            DiagnosticKind::NegativeCastOperand => 75,
            DiagnosticKind::NativeConstantMayOverflow { .. } => 8778,
            DiagnosticKind::NativeOperationMayOverflow(_) => 8973,
            DiagnosticKind::LiftedResultAlwaysNull(_) => 458,
            DiagnosticKind::OrderingWithNull(_) => 464,
            DiagnosticKind::ValueComparedWithNull { .. } => 472,
            DiagnosticKind::MissingSpanPointerConstructor => 656,
            DiagnosticKind::TypeTestAlwaysTrue(_) => 183,
            DiagnosticKind::TypeTestAlwaysFalse(_) => 184,
            DiagnosticKind::MissingRangeMember(_) => 656,
            DiagnosticKind::AnonymousMethodRangeOperand(_) => 1660,
            DiagnosticKind::NamedImplicitIndex => 8428,
            DiagnosticKind::NamedImplicitRange => 8429,
            DiagnosticKind::InvalidAnonymousMember => 746,
            DiagnosticKind::InvalidAnonymousMemberValue(_) => 828,
            DiagnosticKind::DuplicateAnonymousProperty => 833,
            DiagnosticKind::AnonymousInConstant => 836,
            DiagnosticKind::CannotCreateStaticClass(_) => 712,
            DiagnosticKind::TypeParameterConstant { .. } => 1959,
            DiagnosticKind::StaticReturnType(_) => 722,
            DiagnosticKind::OutputBeforeDeclaration(_) => 841,
            DiagnosticKind::OutputHidesField { .. } => 844,
            DiagnosticKind::ImplicitOutputInArgumentList(_) => 8196,
            DiagnosticKind::InvalidNewTarget(_) => 8752,
            DiagnosticKind::ExtensionMethodMustBeStatic => 1105,
            DiagnosticKind::InvalidExtensionContainer => 1106,
            DiagnosticKind::NestedExtensionMethod(_) => 1109,
            DiagnosticKind::InvalidExtensionReceiver(_) => 1103,
            DiagnosticKind::InvalidRefReceiver(_) => 8337,
            DiagnosticKind::InvalidInputReceiver(_) => 8338,
            DiagnosticKind::ReceiverWithDefault => 1743,
            DiagnosticKind::MissingExtensionAttribute => 1110,
            DiagnosticKind::ExplicitExtensionAttribute => 1112,
            DiagnosticKind::ExtensionReceiverMismatch { .. } => 1929,
            DiagnosticKind::ExtensionDelegateOnValue { .. } => 1113,
            DiagnosticKind::EntryTypeNotFound(_) => 1555,
            DiagnosticKind::InvalidEntryType(_) => 1556,
            DiagnosticKind::NoMainInEntryType(_) => 1558,
            DiagnosticKind::WrongMainSignature(_) => 28,
            DiagnosticKind::GenericMain(_) => 402,
            DiagnosticKind::MissingExternAlias(_) => 430,
            DiagnosticKind::GlobalExternAlias => 1681,
            DiagnosticKind::NamespaceUsedLikeType(_) => 118,
            DiagnosticKind::TypeNotReferenced { .. } => 12,
            DiagnosticKind::TypeInTwoAssemblies { .. } => 433,
            DiagnosticKind::CapturedFixedInitializer(_) => 1686,
            DiagnosticKind::AnonymousMethodNeedsSignature(_) => 1688,
            DiagnosticKind::UseOfUnassignedOutput { .. } => 269,
            DiagnosticKind::AnonymousMethodExpressionTree => 1946,
            DiagnosticKind::ExpressionTreeNeedsDelegate(_) => 835,
            DiagnosticKind::AmbiguousOperatorMembers { .. } => 9342,
            DiagnosticKind::ForEachAnonymousMethod => 446,
            DiagnosticKind::StaticTypeArgument(_) => 718,
            DiagnosticKind::StaticArrayElement(_) => 719,
            DiagnosticKind::StaticParameterType(_) => 721,
            DiagnosticKind::StaticConversionTarget(_) => 716,
            DiagnosticKind::DestructorInStaticClass => 711,
            DiagnosticKind::IndexerInStaticClass(_) => 720,
            DiagnosticKind::OperatorInStaticClass(_) => 715,
            DiagnosticKind::DeriveFromStatic { .. } => 709,
            DiagnosticKind::ClassBaseAfterInterface(_) => 1722,
            DiagnosticKind::StaticClassConstraint(_) => 717,
            DiagnosticKind::TypeParameterNamedLikeType(_) => 694,
            DiagnosticKind::DuplicateTypeParameter(_) => 692,
            DiagnosticKind::TypeParameterHidesOuter { .. } => 693,
            DiagnosticKind::InterfacesMayUnify { .. } => 695,
            DiagnosticKind::DuplicateBaseInterface(_) => 528,
            DiagnosticKind::DuplicateExplicitImplementation(_) => 8646,
            DiagnosticKind::InaccessibleConstraint { .. } => 703,
            DiagnosticKind::UnsignedAssemblyConflict(_) => 1704,
            DiagnosticKind::AliasUsedLikeType(_) => 118,
            DiagnosticKind::TypeParameterInAttributeType(_) => 8968,
            DiagnosticKind::BufferOutsideStruct => 1642,
            DiagnosticKind::DuplicateBufferModifier(_) => 1004,
            DiagnosticKind::AbstractBufferField => 681,
            DiagnosticKind::InvalidBufferElement => 1663,
            DiagnosticKind::BufferDimensions => 7092,
            DiagnosticKind::NonPositiveBufferLength => 1665,
            DiagnosticKind::BufferTooLarge { .. } => 1664,
            DiagnosticKind::UnfixedBuffer => 1666,
            DiagnosticKind::BufferOnValue => 1708,
            DiagnosticKind::PointerIndexCount => 196,
            DiagnosticKind::InvalidPinnableSignature { .. } => 280,
            DiagnosticKind::ManagedPinnableElement(_) => 8500,
            DiagnosticKind::WithReceiverNeedsType => 8857,
            DiagnosticKind::InvalidWithReceiver(_) => 8858,
            DiagnosticKind::InvalidInitializerDeclarator => 747,
            DiagnosticKind::NestedTypeThroughInstance { .. } => 572,
            DiagnosticKind::DuplicateInputModifier => 1107,
            DiagnosticKind::ParamsWithInputModifier => 1611,
            DiagnosticKind::ConflictingInputModifiers { .. } => 8328,
            DiagnosticKind::ReadonlyWithoutRef => 9190,
            DiagnosticKind::ReadonlyVariableWrite { member, write, .. } => match (write, member) {
                (WriteUse::Reference, false) => 8329,
                (WriteUse::Reference, true) => 8330,
                (WriteUse::Assign, false) => 8331,
                (WriteUse::Assign, true) => 8332,
                (WriteUse::Return, false) => 8333,
                (WriteUse::Return, true) => 8334,
            },
            DiagnosticKind::NarrowerRefAssignment { .. } => 8374,
            DiagnosticKind::RefArgumentForInput { .. } => 9194,
            DiagnosticKind::RefCallEscape { member, .. } => if *member { 8348 } else { 8347 },
            DiagnosticKind::ReadonlyResultWrite { member, write, .. } => match (write, member) {
                (WriteUse::Reference, false) => 8329,
                (WriteUse::Reference, true) => 8330,
                (WriteUse::Assign, false) => 8331,
                (WriteUse::Assign, true) => 8332,
                (WriteUse::Return, false) => 8333,
                (WriteUse::Return, true) => 8334,
            },
            DiagnosticKind::ReadonlyStructField => 8340,
            DiagnosticKind::ReadonlyStructSetter { .. } => 8341,
            DiagnosticKind::ReadonlyStructEvent => 8342,
            DiagnosticKind::ReadonlyThisAssignment => 1604,
            DiagnosticKind::ReadonlyMemberWrite { reference, .. } => if *reference { 1605 } else { 1604 },
            DiagnosticKind::ReadonlyReceiverCopy(_) => 8656,
            DiagnosticKind::MethodTypeArgumentsInNameof => 8084,
            DiagnosticKind::ObsoleteCollectionAdd { error, message, .. } => match (error, message) {
                (true, _) => 1063,
                (false, Some(_)) => 1062,
                (false, None) => 1064,
            },
            DiagnosticKind::CollectionAddNotMethod(_) => 118,
            DiagnosticKind::InvalidCallerParameter(error) => error.code(),
            DiagnosticKind::IneffectiveCallerAttribute(warning) => warning.code(),
            DiagnosticKind::ImportedMethodAsReceiver(_) => 119,
            DiagnosticKind::NullQuerySource => 186,
            DiagnosticKind::DuplicateRangeVariable(_) => 1930,
            DiagnosticKind::RangeVariableConflict(_) => 1931,
            DiagnosticKind::VoidRangeVariable => 1932,
            DiagnosticKind::MissingSequenceOperation(..) => 1935,
            DiagnosticKind::MissingQueryOperation(..) => 1936,
            DiagnosticKind::InnerNameInOuterKey(_) => 1937,
            DiagnosticKind::OuterNameInInnerKey(_) => 1938,
            DiagnosticKind::RangeVariableByReference(_) => 1939,
            DiagnosticKind::QueryKeyInference(..) => 1941,
            DiagnosticKind::QuerySelectorInference(..) => 1942,
            DiagnosticKind::QueryCollectionInference(..) => 1943,
            DiagnosticKind::ReadOnlyRangeVariable(_) => 1947,
            DiagnosticKind::RangeVariableTypeParameter(_) => 1948,
            DiagnosticKind::AwaitInQuerySelector => 1995,
            DiagnosticKind::PartialMethod(error) => error.code(),
            DiagnosticKind::IgnoredParameterDefault(_) => 1066,
            DiagnosticKind::PartialVarianceMismatch(_) => 1067,
            DiagnosticKind::InvalidVariance(_) => 1961,
            DiagnosticKind::StaticMemberVariance(_) => 8904,
            DiagnosticKind::CollectionRequiresInstanceAdd(_) => 1061,
            DiagnosticKind::ArrayInitializerRequiresIndexer(_) => 21,
            DiagnosticKind::PartialImplementationDefault(_) => 1066,
            DiagnosticKind::IgnoredTaskMain { .. } => 8892,
            DiagnosticKind::InvalidGenericBuilder(_) => 8940,
            DiagnosticKind::WrongBuilderTask { .. } => 8204,
            DiagnosticKind::UnexpectedTaskResult { .. } => 1997,
            DiagnosticKind::ReturnedTaskInsteadOfResult { .. } => 4016,
            DiagnosticKind::UnexpectedLambdaTaskResult(_) => 8031,
            DiagnosticKind::TupleComparisonArity { .. } => 8384,
            DiagnosticKind::IgnoredTupleComparisonName(_) => 8383,
            DiagnosticKind::SelfAssignment => 1717,
            DiagnosticKind::LambdaReturnTypeMismatch(_) => 8934,
            DiagnosticKind::LambdaVarReturnType => 8975,
            DiagnosticKind::DuplicateRecordParameterList => 8863,
            DiagnosticKind::RecordParameterUnavailable(_) => 9105,
            DiagnosticKind::RecordPositionMismatch { .. } => 8866,
            DiagnosticKind::UnreadRecordParameter { .. } => 8907,
            DiagnosticKind::IgnoredRecordAttributeTarget { recognized, .. } => if *recognized { 657 } else { 658 },
            DiagnosticKind::RecordMemberSealed { .. } => 8870,
            DiagnosticKind::RecordMemberAccess { private, .. } => if *private { 8879 } else { 8875 },
            DiagnosticKind::RecordContractNeedsGetter { .. } => 8906,
            DiagnosticKind::ProtectedMemberInSealedRecord { .. } => 628,
            DiagnosticKind::RecordCopyAccess { .. } => 8878,
            DiagnosticKind::RecordCopyInitializer => 8868,
            DiagnosticKind::RecordPointerField { .. } => 8908,
            DiagnosticKind::RecordWithOrdinaryBase => 8864,
            DiagnosticKind::OrdinaryClassWithRecordBase => 8865,
            DiagnosticKind::UnexpectedBaseArguments => 8861,
            DiagnosticKind::BaseArgumentsWithoutParameters => 9343,
            DiagnosticKind::RecordInitMismatch { .. } => 8853,
            DiagnosticKind::RecordExpectedOverride { property, .. } => if *property { 8876 } else { 8871 },
            DiagnosticKind::RecordInheritsSealedToString => 8912,
            DiagnosticKind::RecordPrimaryCopyConflict => 8910,
            DiagnosticKind::FriendAccessDenied(_) => 281,
            DiagnosticKind::ReturnOnlyRefAssignment { .. } => 9079,
            DiagnosticKind::ReturnOnlyParameter { member, .. } => if *member { 9078 } else { 9077 },
            DiagnosticKind::TemporaryEscapes => 8349,
            DiagnosticKind::WiderRefValue { .. } => 9096,
            DiagnosticKind::ArgumentEscapes { .. } => 8350,
            DiagnosticKind::MixedConditionalReference => 8326,
            DiagnosticKind::ConditionalReferenceType(_) => 8327,
            DiagnosticKind::ConditionalReferenceScope => 8351,
            DiagnosticKind::SuspendedConditionalReference => 8325,
            DiagnosticKind::DelegateRefMismatch { .. } => 8189,
            DiagnosticKind::AutoPropertyReturnsByRef => 8145,
            DiagnosticKind::RefPropertyRequiresGetter => 8146,
            DiagnosticKind::RefPropertyHasSetter => 8147,
            DiagnosticKind::InterfaceReferenceMismatch { .. } => 8152,
            DiagnosticKind::UnmanagedCallersOnlyReference => 8977,
            DiagnosticKind::ReferenceAcrossAwait(_) => 8178,
        }
    }

    /// Whether this diagnostic stops compilation. Most semantic diagnostics are
    /// errors; the unused-local diagnostics are warnings (CS0162 unreachable will
    /// join them once the reachability pass is break-aware).
    #[must_use]
    pub fn severity(&self) -> Severity {
        match self {
            DiagnosticKind::UnusedLocal { .. }
            | DiagnosticKind::UnusedLocalValue { .. }
            | DiagnosticKind::LocalFunctionNeverUsed { .. }
            | DiagnosticKind::UnusedField { .. }
            | DiagnosticKind::FieldNeverUsed { .. }
            | DiagnosticKind::FieldNeverAssigned { .. }
            | DiagnosticKind::UnreachableCode
            | DiagnosticKind::DelegateReferenceComparison
            | DiagnosticKind::ConstantTrueFilter
            | DiagnosticKind::ConstantFalseFilter
            | DiagnosticKind::UnreferencedLabel
            | DiagnosticKind::SwitchExpressionNotExhaustive
            | DiagnosticKind::ExternMemberHasNoAttributes { .. }
            | DiagnosticKind::ExternConstructor { .. }
            | DiagnosticKind::NullableAnnotationOutsideContext
            | DiagnosticKind::TopLevelStatementsIgnoreMain { .. }
            | DiagnosticKind::RepeatedUsingDirective { .. } => Severity::Warning,
            DiagnosticKind::HidesInheritedMember { .. } => Severity::Warning,
            DiagnosticKind::TupleElementNameIgnored { .. } => Severity::Warning,
            DiagnosticKind::UnnecessaryNew(_) => Severity::Warning,
            DiagnosticKind::HidesVirtualMember { .. } => Severity::Warning,
            DiagnosticKind::RecordEqualsWithoutGetHashCode { .. } => Severity::Warning,
            DiagnosticKind::VolatileReferenceArgument(_) => Severity::Warning,
            DiagnosticKind::GotoCaseExplicitConversion { .. } => Severity::Warning,
            DiagnosticKind::Obsolete(_) => Severity::Warning,
            DiagnosticKind::ObsoleteWarning { .. } => Severity::Warning,
            DiagnosticKind::InevitablePattern(_) => Severity::Warning,
            DiagnosticKind::ConstantPatternMatch => Severity::Warning,
            DiagnosticKind::ConstantPatternMismatch => Severity::Warning,
            DiagnosticKind::MethodGroupToObject(_) => Severity::Warning,
            DiagnosticKind::ConstantValueMatch => Severity::Warning,
            DiagnosticKind::UnderscoreConstant => Severity::Warning,
            DiagnosticKind::UnderscoreType(_) => Severity::Warning,
            DiagnosticKind::SwitchMissingCase(_) => Severity::Warning,
            DiagnosticKind::SwitchMissingEnumValue(_) => Severity::Warning,
            DiagnosticKind::SwitchMissingNull(_) => Severity::Warning,
            DiagnosticKind::SwitchGuardedCase(_) => Severity::Warning,
            DiagnosticKind::SwitchGuardedNull(_) => Severity::Warning,
            DiagnosticKind::NativeConstantMayOverflow { .. } => Severity::Warning,
            DiagnosticKind::NativeOperationMayOverflow(_) => Severity::Warning,
            DiagnosticKind::LiftedResultAlwaysNull(_) => Severity::Warning,
            DiagnosticKind::OrderingWithNull(_) => Severity::Warning,
            DiagnosticKind::ValueComparedWithNull { .. } => Severity::Warning,
            DiagnosticKind::TypeTestAlwaysTrue(_) => Severity::Warning,
            DiagnosticKind::TypeTestAlwaysFalse(_) => Severity::Warning,
            DiagnosticKind::WrongMainSignature(_) => Severity::Warning,
            DiagnosticKind::GenericMain(_) => Severity::Warning,
            DiagnosticKind::TypeParameterHidesOuter { .. } => Severity::Warning,
            DiagnosticKind::InvalidPinnableSignature { .. } => Severity::Warning,
            DiagnosticKind::ManagedPinnableElement(_) => Severity::Warning,
            DiagnosticKind::ReadonlyReceiverCopy(_) => Severity::Warning,
            DiagnosticKind::ObsoleteCollectionAdd { error: false, .. } => Severity::Warning,
            DiagnosticKind::IneffectiveCallerAttribute(_) => Severity::Warning,
            DiagnosticKind::IgnoredParameterDefault(_) => Severity::Warning,
            DiagnosticKind::PartialImplementationDefault(_) => Severity::Warning,
            DiagnosticKind::IgnoredTaskMain { .. } => Severity::Warning,
            DiagnosticKind::IgnoredTupleComparisonName(_) => Severity::Warning,
            DiagnosticKind::SelfAssignment => Severity::Warning,
            DiagnosticKind::UnreadRecordParameter { .. } => Severity::Warning,
            DiagnosticKind::IgnoredRecordAttributeTarget { .. } => Severity::Warning,
            DiagnosticKind::ProtectedMemberInSealedRecord { .. } => Severity::Warning,
            _ => Severity::Error,
        }
    }
}

impl fmt::Display for DiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiagnosticKind::HidesInheritedMember { member, inherited } => write!(
                f, "'{member}' hides inherited member '{inherited}'. Use the new keyword if hiding was intended."
            ),
            DiagnosticKind::InvalidTupleElementName(error) => error.fmt(f),
            DiagnosticKind::InferredTupleElementName { name } => write!(
                f,
                "Tuple element name '{name}' is inferred. Please use language version 7.1 or greater to access an element by its inferred name."
            ),
            DiagnosticKind::UnnecessaryNew(member) => write!(
                f, "The member '{member}' does not hide an accessible member. The new keyword is not required."
            ),
            DiagnosticKind::HidesVirtualMember { member, inherited } => write!(
                f, "'{member}' hides inherited member '{inherited}'. To make the current member override that implementation, add the override keyword. Otherwise add the new keyword."
            ),
            DiagnosticKind::ExplicitFinalizerOverride => {
                f.write_str("Do not override object.Finalize. Instead, provide a destructor.")
            }
            DiagnosticKind::BaseFinalizerCall => f.write_str(
                "Do not directly call your base type Finalize method. It is called automatically from your destructor.",
            ),
            DiagnosticKind::FinalizerCall => f.write_str(
                "Destructors and object.Finalize cannot be called directly. Consider calling IDisposable.Dispose if available.",
            ),
            DiagnosticKind::InterfaceImplementationStatic { type_name, interface_member, member } => write!(
                f,
                "'{type_name}' does not implement instance interface member '{interface_member}'. \
                 '{member}' cannot implement the interface member because it is static."
            ),
            DiagnosticKind::NoAccessorToOverride { property, base, setter } => {
                let accessor = if *setter { "set" } else { "get" };
                write!(f, "'{property}.{accessor}': cannot override because '{base}' does not have an overridable {accessor} accessor")
            }
            DiagnosticKind::InvalidNamedAttributeParameterType { name } => write!(
                f, "'{name}' is not a valid named attribute argument because it is not a valid attribute parameter type"
            ),
            DiagnosticKind::ReadOnlyThisByReference => {
                f.write_str("Cannot use 'this' as a ref or out value because it is read-only")
            }
            DiagnosticKind::CannotReturnThisByReference => {
                f.write_str("Cannot return 'this' by reference.")
            }
            DiagnosticKind::AlreadyFixedAddress => f.write_str(
                "You cannot use the fixed statement to take the address of an already fixed expression",
            ),
            DiagnosticKind::NotFixable => f.write_str("The given expression cannot be used in a fixed statement"),
            DiagnosticKind::AddressOfCapturedLocal(name) => write!(
                f,
                "Local '{name}' or its members cannot have their address taken and be used inside an anonymous method or lambda expression"
            ),
            DiagnosticKind::NamedAttributeArgumentExpected => f.write_str("Named attribute argument expected"),
            DiagnosticKind::InterfaceInstanceConstructor => {
                f.write_str("Interfaces cannot contain instance constructors")
            }
            DiagnosticKind::ConditionalOverride(method) => write!(
                f, "The Conditional attribute is not valid on '{method}' because it is an override method"
            ),
            DiagnosticKind::ConditionalOnExplicitImplementation(method) => write!(
                f, "The Conditional attribute is not valid on '{method}' because it is a constructor, destructor, operator, lambda expression, or explicit interface implementation"
            ),
            DiagnosticKind::ConditionalInterfaceMember => {
                f.write_str("The Conditional attribute is not valid on interface members")
            }
            DiagnosticKind::ConditionalInterfaceImplementation { method, contract, owner } => write!(
                f, "Conditional member '{method}' cannot implement interface member '{contract}' in type '{owner}'"
            ),
            DiagnosticKind::ConditionalOutParameter(method) => write!(
                f, "Conditional member '{method}' cannot have an out parameter"
            ),
            DiagnosticKind::StaticConstructorInitializer(name) => write!(
                f, "'{name}': static constructor cannot have an explicit 'this' or 'base' constructor call"
            ),
            DiagnosticKind::StructBaseConstructorCall(name) => write!(
                f, "'{name}': structs cannot call base class constructors"
            ),
            DiagnosticKind::OverrideIsNewOrVirtual(member) => write!(
                f, "A member '{member}' marked as override cannot be marked as new or virtual"
            ),
            DiagnosticKind::AbstractExternMember(member) => write!(
                f, "'{member}' cannot be both extern and abstract"
            ),
            DiagnosticKind::AbstractSealedMember(member) => write!(
                f, "'{member}' cannot be both abstract and sealed"
            ),
            DiagnosticKind::AbstractVirtualMember { kind, member } => write!(
                f, "The abstract {kind} '{member}' cannot be marked virtual"
            ),
            DiagnosticKind::ConversionWithInterface(signature) => write!(
                f, "'{signature}': user-defined conversions to or from an interface are not allowed"
            ),
            DiagnosticKind::ConversionWithBaseType(signature) => write!(
                f, "'{signature}': user-defined conversions to or from a base type are not allowed"
            ),
            DiagnosticKind::ConversionWithDerivedType(signature) => write!(
                f, "'{signature}': user-defined conversions to or from a derived type are not allowed"
            ),
            DiagnosticKind::ConversionToSameType => {
                f.write_str("User-defined operator cannot convert a type to itself")
            }
            DiagnosticKind::BinaryOperatorArity(op) => {
                write!(f, "Overloaded binary operator '{op}' takes two parameters")
            }
            DiagnosticKind::UnaryOperatorArity(op) => {
                write!(f, "Overloaded unary operator '{op}' takes one parameter")
            }
            DiagnosticKind::BinaryOperatorParameterType => {
                f.write_str("One of the parameters of a binary operator must be the containing type")
            }
            DiagnosticKind::UnaryOperatorParameterType => {
                f.write_str("The parameter of a unary operator must be the containing type")
            }
            DiagnosticKind::StepOperatorParameterType => {
                f.write_str("The parameter type for ++ or -- operator must be the containing type")
            }
            DiagnosticKind::StepOperatorReturnType { derived_allowed } => {
                f.write_str("The return type for ++ or -- operator must match the parameter type")?;
                if *derived_allowed {
                    f.write_str(" or be derived from the parameter type")?;
                }
                Ok(())
            }
            DiagnosticKind::TruthOperatorReturnType => {
                f.write_str("The return type of operator True or False must be bool")
            }
            DiagnosticKind::TypeNotFound { name } => write!(
                f,
                "The type or namespace name '{name}' could not be found \
                 (are you missing a using directive or an assembly reference?)"
            ),
            DiagnosticKind::NameNotFound { name } => {
                write!(f, "The name '{name}' does not exist in the current context")
            }
            DiagnosticKind::ImplicitlyTypedLocalBadValue { value } => {
                write!(f, "Cannot assign {value} to an implicitly-typed variable")
            }
            DiagnosticKind::ImplicitlyTypedLocalNotInitialized => {
                write!(f, "Implicitly-typed variables must be initialized")
            }
            DiagnosticKind::ImplicitlyTypedLocalMultipleDeclarators => {
                write!(
                    f,
                    "Implicitly-typed variables cannot have multiple declarators"
                )
            }
            DiagnosticKind::ImplicitlyTypedLocalArrayInitializer => {
                write!(
                    f,
                    "Cannot initialize an implicitly-typed variable with an array initializer"
                )
            }
            DiagnosticKind::ImplicitlyTypedLocalConstant => {
                write!(f, "Implicitly-typed variables cannot be constant")
            }
            DiagnosticKind::VarOutsideLocalDeclaration => write!(
                f,
                "The contextual keyword 'var' may only appear within a local variable \
                 declaration or in script code"
            ),
            DiagnosticKind::GenericArityMismatch {
                candidate,
                required,
                member,
            } => write!(
                f,
                "Using the generic {} '{candidate}' requires {required} type arguments",
                member.as_str()
            ),
            DiagnosticKind::TypeArgumentsCannotBeInferred { candidate } => write!(
                f,
                "The type arguments for method '{candidate}' cannot be inferred from the usage. \
                 Try specifying the type arguments explicitly."
            ),
            DiagnosticKind::TypeArgumentMustBeReferenceType {
                argument,
                parameter,
                declaration,
            } => write!(
                f,
                "The type '{argument}' must be a reference type in order to use it as \
                 parameter '{parameter}' in the generic type or method '{declaration}'"
            ),
            DiagnosticKind::TypeArgumentMustBeValueType {
                argument,
                parameter,
                declaration,
            } => write!(
                f,
                "The type '{argument}' must be a non-nullable value type in order to use it as \
                 parameter '{parameter}' in the generic type or method '{declaration}'"
            ),
            DiagnosticKind::TypeArgumentMustBeUnmanaged {
                argument,
                parameter,
                declaration,
            } => write!(
                f,
                "The type '{argument}' must be a non-nullable value type, along with all fields at \
                 any level of nesting, in order to use it as parameter '{parameter}' in the generic \
                 type or method '{declaration}'"
            ),
            DiagnosticKind::TypeArgumentNeedsDefaultConstructor {
                argument,
                parameter,
                declaration,
            } => write!(
                f,
                "'{argument}' must be a non-abstract type with a public parameterless constructor \
                 in order to use it as parameter '{parameter}' in the generic type or method \
                 '{declaration}'"
            ),
            DiagnosticKind::TypeArgumentNoConversionToConstraint {
                argument,
                parameter,
                declaration,
                constraint,
                conversion,
            } => {
                write!(
                    f,
                    "The type '{argument}' cannot be used as type parameter '{parameter}' in the \
                     generic type or method '{declaration}'. "
                )?;
                match conversion {
                    ConstraintConversion::Reference => write!(
                        f,
                        "There is no implicit reference conversion from '{argument}' to \
                         '{constraint}'."
                    ),
                    ConstraintConversion::NullableToClass => write!(
                        f,
                        "The nullable type '{argument}' does not satisfy the constraint of \
                         '{constraint}'."
                    ),
                    ConstraintConversion::NullableToInterface => write!(
                        f,
                        "The nullable type '{argument}' does not satisfy the constraint of \
                         '{constraint}'. Nullable types can not satisfy any interface constraints."
                    ),
                    ConstraintConversion::TypeParameter => write!(
                        f,
                        "There is no boxing conversion or type parameter conversion from \
                         '{argument}' to '{constraint}'."
                    ),
                    ConstraintConversion::Boxing => write!(
                        f,
                        "There is no boxing conversion from '{argument}' to '{constraint}'."
                    ),
                }
            }
            DiagnosticKind::UnknownConstrainedTypeParameter {
                declaration,
                parameter,
            } => write!(f, "'{declaration}' does not define type parameter '{parameter}'"),
            DiagnosticKind::DuplicateConstraintClause { parameter } => write!(
                f,
                "A constraint clause has already been specified for type parameter \
                 '{parameter}'. All of the constraints for a type parameter must be specified in \
                 a single where clause."
            ),
            DiagnosticKind::DuplicateConstraintType { constraint, parameter } => {
                write!(f, "Duplicate constraint '{constraint}' for type parameter '{parameter}'")
            }
            DiagnosticKind::ClassTypeConstraintMustBeFirst { constraint } => write!(
                f, "The class type constraint '{constraint}' must come before any other constraints"
            ),
            DiagnosticKind::CircularConstraintDependency { parameter, dependent } => write!(
                f, "Circular constraint dependency involving '{parameter}' and '{dependent}'"
            ),
            DiagnosticKind::ConflictingParameterConstraints { parameter, inherited, previous } => write!(
                f, "Type parameter '{parameter}' inherits conflicting constraints '{inherited}' and '{previous}'"
            ),
            DiagnosticKind::ClassOrStructConstraintMustBeFirst => f.write_str(
                "The 'class', 'struct', 'unmanaged', 'notnull', and 'default' constraints cannot \
                 be combined or duplicated, and must be specified first in the constraints list.",
            ),
            DiagnosticKind::NewConstraintMustBeLast => {
                f.write_str("The new() constraint must be the last restrictive constraint specified")
            }
            DiagnosticKind::NewConstraintWithStructConstraint => {
                f.write_str("The 'new()' constraint cannot be used with the 'struct' constraint")
            }
            DiagnosticKind::NewConstraintWithUnmanagedConstraint => {
                f.write_str("The 'new()' constraint cannot be used with the 'unmanaged' constraint")
            }
            DiagnosticKind::ClassTypeConstraintWithPrimary {
                constraint,
                unmanaged,
            } => {
                if *unmanaged {
                    write!(
                        f,
                        "'{constraint}': cannot specify both a constraint class and the \
                         'unmanaged' constraint"
                    )
                } else {
                    write!(
                        f,
                        "'{constraint}': cannot specify both a constraint class and the 'class' \
                         or 'struct' constraint"
                    )
                }
            }
            DiagnosticKind::SpecialClassConstraint { constraint } => {
                write!(f, "Constraint cannot be special class '{constraint}'")
            }
            DiagnosticKind::ValueTypeParameterAsConstraint {
                parameter,
                dependent,
                unmanaged,
            } => write!(
                f,
                "Type parameter '{parameter}' has the '{}' constraint so '{parameter}' cannot be \
                 used as a constraint for '{dependent}'",
                if *unmanaged { "unmanaged" } else { "struct" }
            ),
            DiagnosticKind::InvalidConstraintType { constraint } => write!(
                f,
                "'{constraint}' is not a valid constraint. A type used as a constraint must be an \
                 interface, a non-sealed class or a type parameter."
            ),
            DiagnosticKind::CannotCreateVariableTypeInstance { parameter } => write!(
                f,
                "Cannot create an instance of the variable type '{parameter}' because it does not \
                 have the new() constraint"
            ),
            DiagnosticKind::TypeParameterConstructorArguments { parameter } => write!(
                f,
                "'{parameter}': cannot provide arguments when creating an instance of a variable type"
            ),
            DiagnosticKind::NonGenericTypeWithTypeArguments { name, member } => write!(
                f,
                "The non-generic {} '{name}' cannot be used with type arguments",
                member.as_str()
            ),
            DiagnosticKind::ConstantOverflowInCheckedContext => {
                write!(f, "The operation overflows at compile time in checked mode")
            }
            DiagnosticKind::DecimalConstantOverflow => {
                write!(f, "Evaluation of the decimal constant expression failed")
            }
            DiagnosticKind::CheckedConstantConversionOverflow { value, to } => write!(
                f,
                "Constant value '{value}' cannot be converted to a '{to}' (use 'unchecked' syntax to override)"
            ),
            DiagnosticKind::ConstantOutOfRange { value, to } => {
                write!(f, "Constant value '{value}' cannot be converted to a '{to}'")
            }
            DiagnosticKind::ImplicitEnumValueOverflow { member } => {
                write!(f, "'{member}': the enumerator value is too large to fit in its type")
            }
            DiagnosticKind::NonConstantEnumMember { member } => {
                write!(f, "The expression being assigned to '{member}' must be constant")
            }
            DiagnosticKind::VolatileFieldType { field, ty } => {
                write!(f, "'{field}': a volatile field cannot be of the type '{ty}'")
            }
            DiagnosticKind::VolatileReferenceArgumentNotPermitted(field) => {
                write!(f, "The volatile field '{field}' cannot be passed as a reference or output argument")
            }
            DiagnosticKind::VolatileReferenceArgument(field) => {
                write!(f, "'{field}': a reference to a volatile field will not be treated as volatile")
            }
            DiagnosticKind::RestrictedTypeReturn { ty } => write!(
                f,
                "The return type of a method, delegate, or function pointer cannot be '{ty}'"
            ),
            DiagnosticKind::RestrictedTypeField { ty } => {
                write!(f, "Field or property cannot be of type '{ty}'")
            }
            DiagnosticKind::RestrictedTypeArrayElement { ty } => {
                write!(f, "Array elements cannot be of type '{ty}'")
            }
            DiagnosticKind::RestrictedTypeByReference { ty } => {
                write!(f, "Cannot make reference to variable of type '{ty}'")
            }
            DiagnosticKind::OperatorMustBeStaticAndPublic { signature } => write!(
                f,
                "User-defined operator '{signature}' must be declared static and public"
            ),
            DiagnosticKind::ExplicitImplementationAddsAccessor {
                accessor,
                interface_member,
            } => write!(
                f,
                "'{accessor}' adds an accessor not found in interface member '{interface_member}'"
            ),
            DiagnosticKind::NoTargetTypeForNew => {
                write!(f, "There is no target type for 'new()'")
            }
            DiagnosticKind::NoTargetTypeForTuple { tuple } => {
                write!(f, "There is no target type for '{tuple}'")
            }
            DiagnosticKind::ExplicitImplementationMissingAccessor {
                implementation,
                accessor,
            } => write!(
                f,
                "Explicit interface implementation '{implementation}' is missing accessor \
                 '{accessor}'"
            ),
            DiagnosticKind::IndexerNameOnExplicitImplementation => write!(
                f,
                "The 'IndexerName' attribute is valid only on an indexer that is not an explicit \
                 interface member declaration"
            ),
            DiagnosticKind::AbstractTypeSealedOrStatic { type_name } => write!(
                f,
                "'{type_name}': an abstract type cannot be sealed or static"
            ),
            DiagnosticKind::StaticClassSealed { type_name } => {
                write!(f, "'{type_name}': a type cannot be both static and sealed")
            }
            DiagnosticKind::StaticClassImplementsInterface { type_name } => {
                write!(f, "'{type_name}': static classes cannot implement interfaces")
            }
            DiagnosticKind::StaticClassWithBaseClass { type_name, base } => match base {
                Some(base) => write!(f, "Static class '{type_name}' cannot derive from type '{base}'. Static classes must derive from object."),
                None => write!(f, "Static class '{type_name}' inherits from object implicitly and cannot specify it as a base class."),
            },
            DiagnosticKind::TypeParameterAsBaseClass { name } => {
                write!(f, "Cannot derive from '{name}' because it is a type parameter")
            }
            DiagnosticKind::InstanceMemberInStaticClass { member } => {
                write!(f, "'{member}': cannot declare instance members in a static class")
            }
            DiagnosticKind::InstanceConstructorInStaticClass => {
                f.write_str("Static classes cannot have instance constructors")
            }
            DiagnosticKind::ProtectedMemberInStaticClass { member } => {
                write!(f, "'{member}': static classes cannot contain protected members")
            }
            DiagnosticKind::StaticMemberCannotBeVirtual { modifier } => {
                write!(f, "A static member cannot be marked as '{modifier}'")
            }
            DiagnosticKind::EnumUnderlyingTypeExpected => {
                write!(f, "Type byte, sbyte, short, ushort, int, uint, long, or ulong expected")
            }
            DiagnosticKind::MultipleClassBases {
                type_name,
                first,
                second,
            } => write!(
                f,
                "Class '{type_name}' cannot have multiple base classes: '{first}' and '{second}'"
            ),
            DiagnosticKind::EventTypeMustBeDelegate { event } => {
                write!(f, "'{event}': event must be of a delegate type")
            }
            DiagnosticKind::OverloadableBinaryOperatorExpected => {
                write!(f, "Overloadable binary operator expected")
            }
            DiagnosticKind::ShiftCountMustBeInt { nullable_allowed } => {
                write!(
                    f,
                    "The second operand of an overloaded shift operator must have type {}",
                    if *nullable_allowed { "int or int?" } else { "int" }
                )
            }
            DiagnosticKind::ShiftFirstOperandMustBeContainingType { nullable_allowed } => write!(
                f,
                "The first operand of an overloaded shift operator must have the containing type{}",
                if *nullable_allowed { " or its nullable form" } else { "" }
            ),
            DiagnosticKind::ConditionalMethodMustReturnVoid { method } => {
                write!(
                    f,
                    "The Conditional attribute is not valid on '{method}' because its return type is not void"
                )
            }
            DiagnosticKind::DeriveFromSealed { derived, base } => {
                write!(f, "'{derived}': cannot derive from sealed type '{base}'")
            }
            DiagnosticKind::NamespaceElementBadAccessibility => write!(
                f,
                "Elements defined in a namespace cannot be explicitly declared as private, protected, protected internal, or private protected"
            ),
            DiagnosticKind::AmbiguousUserConversion { from, to } => write!(
                f,
                "Ambiguous user-defined conversions when converting from '{from}' to '{to}'"
            ),
            DiagnosticKind::NoImplicitConversion { from, to } => {
                write!(f, "Cannot implicitly convert type '{from}' to '{to}'")
            }
            DiagnosticKind::CannotConvertNullToValueType { to } => write!(
                f,
                "Cannot convert null to '{to}' because it is a non-nullable value type"
            ),
            DiagnosticKind::MethodUsedAsValue { method } => {
                write!(f, "'{method}' is a method, which is not valid in the given context")
            }
            DiagnosticKind::TypeUsedAsValue { type_name } => write!(
                f,
                "'{type_name}' is a type, which is not valid in the given context"
            ),
            DiagnosticKind::OperatorNotApplicable {
                operator,
                left,
                right,
            } => write!(
                f,
                "Operator '{operator}' cannot be applied to operands of type '{left}' and '{right}'"
            ),
            DiagnosticKind::UnaryOperatorNotApplicable { operator, operand } => write!(
                f,
                "Operator '{operator}' cannot be applied to operand of type '{operand}'"
            ),
            DiagnosticKind::ConditionalTypeMismatch { left, right } => write!(
                f,
                "Type of conditional expression cannot be determined because there is no \
                 implicit conversion between '{left}' and '{right}'"
            ),
            DiagnosticKind::ConditionalTypeAmbiguous { left, right } => write!(
                f,
                "Type of conditional expression cannot be determined because '{left}' and \
                 '{right}' implicitly convert to one another"
            ),
            DiagnosticKind::ConditionalNeedsTargetTyping {
                current,
                left,
                right,
            } => write!(
                f,
                "Conditional expression is not valid in language version {} because a common \
                 type was not found between '{left}' and '{right}'. To use a target-typed \
                 conversion, upgrade to language version 9.0 or greater.",
                current.message_name()
            ),
            DiagnosticKind::NotAssignable => write!(
                f,
                "The left-hand side of an assignment must be a variable, property or indexer"
            ),
            DiagnosticKind::CannotAssignToMethodGroup { name } => write!(
                f,
                "Cannot assign to '{name}' because it is a 'method group'"
            ),
            DiagnosticKind::ReadonlyLocalWrite {
                name,
                kind,
                member,
                write,
            } => match (*member, matches!(write, WriteUse::Assign)) {
                (false, true) => write!(f, "Cannot assign to '{name}' because it is a '{kind}'"),
                (false, false) => write!(
                    f,
                    "Cannot use '{name}' as a ref or out value because it is a '{kind}'"
                ),
                (true, true) => write!(
                    f,
                    "Cannot modify members of '{name}' because it is a '{kind}'"
                ),
                (true, false) => write!(
                    f,
                    "Cannot use fields of '{name}' as a ref or out value because it is a '{kind}'"
                ),
            },
            DiagnosticKind::ReturnValueNotVariable { member } => write!(
                f,
                "Cannot modify the return value of '{member}' because it is not a variable"
            ),
            DiagnosticKind::UnboxingResultNotVariable => {
                write!(f, "Cannot modify the result of an unboxing conversion")
            }
            DiagnosticKind::MemberNotFound { type_name, member } => write!(
                f,
                "'{type_name}' does not contain a definition for '{member}'"
            ),
            DiagnosticKind::MemberSignatureNotSupported { type_name, member } => write!(
                f,
                "'{type_name}' defines '{member}', but its signature uses generics, \
                 which this build of the compiler cannot read"
            ),
            DiagnosticKind::NoOverloadForArgumentCount { method, count } => write!(
                f,
                "No overload for method '{method}' takes {count} arguments"
            ),
            DiagnosticKind::NoParameterNamed { method, name } => write!(
                f,
                "The best overload for '{method}' does not have a parameter named '{name}'"
            ),
            DiagnosticKind::NamedArgumentUsedPositionally { name } => write!(
                f,
                "Named argument '{name}' specifies a parameter for which a positional argument has already been given"
            ),
            DiagnosticKind::NamedArgumentOutOfPosition { name } => write!(
                f,
                "Named argument '{name}' is used out-of-position but is followed by an unnamed argument"
            ),
            DiagnosticKind::NonTrailingNamedArgument => write!(
                f,
                "Named argument specifications must appear after all fixed arguments have been specified. Please use language version 7.2 or greater to allow non-trailing named arguments."
            ),
            DiagnosticKind::PredefinedTypeMissing { full_name } => write!(
                f,
                "Predefined type '{full_name}' is not defined or imported"
            ),
            DiagnosticKind::ArglistOutsideVarargMethod => write!(
                f,
                "The __arglist construct is valid only within a variable argument method"
            ),
            DiagnosticKind::ArglistOutsideCall => write!(
                f,
                "An __arglist expression may only appear inside of a call or new expression"
            ),
            DiagnosticKind::NoArgumentForArglist { method } => write!(
                f,
                "There is no argument given that corresponds to the required parameter '__arglist' of '{method}'"
            ),
            DiagnosticKind::MissingArgumentForParameter { parameter, method } => write!(
                f,
                "There is no argument given that corresponds to the required parameter '{parameter}' of '{method}'"
            ),
            DiagnosticKind::ArgumentModeRequired { index, keyword } => write!(
                f,
                "Argument {index} must be passed with the '{keyword}' keyword"
            ),
            DiagnosticKind::ArgumentModeForbidden { index, keyword } => write!(
                f,
                "Argument {index} may not be passed with the '{keyword}' keyword"
            ),
            DiagnosticKind::OverloadDiffersOnlyByRefOut {
                type_name,
                member_kind,
                current,
                previous,
            } => write!(
                f,
                "'{type_name}' cannot define an overloaded {member_kind} that differs only on \
                 parameter modifiers '{current}' and '{previous}'"
            ),
            DiagnosticKind::ArgumentConversion { index, from, to } => write!(
                f,
                "Argument {index}: cannot convert from '{from}' to '{to}'"
            ),
            DiagnosticKind::UsingStaticNamesANamespace { name } => write!(
                f,
                "A 'using static' directive can only be applied to types; '{name}' is a namespace not a type. Consider a 'using namespace' directive instead"
            ),
            DiagnosticKind::AmbiguousMember { first, second } => {
                write!(f, "Ambiguity between '{first}' and '{second}'")
            }
            DiagnosticKind::AmbiguousCall { method } => {
                write!(f, "The call is ambiguous between overloads of '{method}'")
            }
            DiagnosticKind::Inaccessible { member } => {
                write!(f, "'{member}' is inaccessible due to its protection level")
            }
            DiagnosticKind::InvalidAttributeParameterType {
                parameter,
                type_name,
            } => write!(
                f,
                "Attribute constructor parameter '{parameter}' has type '{type_name}', \
                 which is not a valid attribute parameter type"
            ),
            DiagnosticKind::NotAValidNamedAttributeArgument { name } => write!(
                f,
                "'{name}' is not a valid named attribute argument. Named attribute arguments \
                 must be fields which are not readonly, static, or const, or read-write \
                 properties which are public and not static."
            ),
            DiagnosticKind::ProtectedQualifier {
                member,
                qualifier,
                accessing,
            } => write!(
                f,
                "Cannot access protected member '{member}' via a qualifier of type '{qualifier}'; \
                 the qualifier must be of type '{accessing}' (or derived from it)"
            ),
            DiagnosticKind::EventOutsideAddRemove { event, declaring } => write!(
                f,
                "The event '{event}' can only appear on the left hand side of += or -= \
                 (except when used from within the type '{declaring}')"
            ),
            DiagnosticKind::NoEnclosingLoop => {
                write!(f, "No enclosing loop out of which to break or continue")
            }
            DiagnosticKind::MultipleEntryPoints => write!(
                f,
                "Program has more than one entry point defined. Compile with /main to specify \
                 the type that contains the entry point"
            ),
            DiagnosticKind::NoEntryPoint => write!(
                f,
                "Program does not contain a static 'Main' method suitable for an entry point"
            ),
            DiagnosticKind::TopLevelStatementsIgnoreMain { method } => write!(
                f,
                "The entry point of the program is global code; ignoring '{method}' entry point."
            ),
            DiagnosticKind::TopLevelLocalUsedOutside { name } => write!(
                f,
                "Cannot use local variable or local function '{name}' declared in a top-level \
                 statement in this context."
            ),
            DiagnosticKind::TopLevelStatementsInSeveralUnits => {
                write!(f, "Only one compilation unit can have top-level statements.")
            }
            DiagnosticKind::TopLevelStatementsNeedExecutable => {
                write!(f, "Program using top-level statements must be an executable.")
            }
            DiagnosticKind::MethodGroupToNonDelegate { method, target } => write!(
                f,
                "Cannot convert method group '{method}' to non-delegate type '{target}'"
            ),
            DiagnosticKind::ConstantExpected => write!(f, "A constant value is expected"),
            DiagnosticKind::ConstantOfTypeExpected { ty } => {
                write!(f, "A constant value of type '{ty}' is expected")
            }
            DiagnosticKind::InvalidExpressionTerm { term } => {
                write!(f, "Invalid expression term '{term}'")
            }
            DiagnosticKind::ExpressionHasNoName => write!(f, "Expression does not have a name."),
            DiagnosticKind::DuplicateCaseLabel { label } => write!(
                f,
                "The label '{label}:' already occurs in this switch statement"
            ),
            DiagnosticKind::SwitchFallThrough { label } => write!(
                f,
                "Control cannot fall through from one case label ('{label}') to another"
            ),
            DiagnosticKind::SwitchFallOutFinal { label } => write!(
                f,
                "Control cannot fall out of switch from final case label ('{label}')"
            ),
            DiagnosticKind::DuplicateLocal { name } => write!(
                f,
                "A local variable named '{name}' is already defined in this scope"
            ),
            DiagnosticKind::LocalShadowsEnclosing { name } => write!(
                f,
                "A local variable named '{name}' cannot be declared in this scope \
                 because it would give a different meaning to '{name}', which is \
                 already used in a 'parent or current' scope to denote something else"
            ),
            DiagnosticKind::LocalConflictsWithMethodTypeParameter { name } => write!(
                f,
                "'{name}': a parameter, local variable, or local function cannot have the same name as a method type parameter"
            ),
            DiagnosticKind::MethodGroupNotNullable => {
                write!(f, "'method group' cannot be made nullable")
            }
            DiagnosticKind::ConditionalAccessTypeCannotBeNullable { parameter } => {
                write!(f, "'{parameter}' cannot be made nullable")
            }
            DiagnosticKind::IllegalStatementExpression => write!(
                f,
                "Only assignment, call, increment, decrement, await, and new object \
                 expressions can be used as a statement"
            ),
            DiagnosticKind::MissingPartialModifier { name } => write!(
                f,
                "Missing partial modifier on declaration of type '{name}'; another partial \
                 declaration of this type exists"
            ),
            DiagnosticKind::PartialDeclarationsDifferentKinds { name } => write!(
                f,
                "Partial declarations of '{name}' must be all classes, all record classes, all \
                 structs, all unions, all record structs, or all interfaces"
            ),
            DiagnosticKind::PartialDeclarationsConflictingAccessibility { name } => write!(
                f,
                "Partial declarations of '{name}' have conflicting accessibility modifiers"
            ),
            DiagnosticKind::PartialDeclarationsDifferentBases { name } => write!(
                f,
                "Partial declarations of '{name}' must not specify different base classes"
            ),
            DiagnosticKind::PartialDeclarationsTypeParameterNames { name } => write!(
                f,
                "Partial declarations of '{name}' must have the same type parameter names in the \
                 same order"
            ),
            DiagnosticKind::PartialDeclarationsInconsistentConstraints { name, parameter } => write!(
                f,
                "Partial declarations of '{name}' have inconsistent constraints for type \
                 parameter '{parameter}'"
            ),
            DiagnosticKind::DuplicateTypeInNamespace { namespace, name } => write!(
                f,
                "The namespace '{namespace}' already contains a definition for '{name}'"
            ),
            DiagnosticKind::DuplicateMember { type_name, member } => write!(
                f,
                "The type '{type_name}' already contains a definition for '{member}'"
            ),
            DiagnosticKind::DuplicateParameterName { name } => {
                write!(f, "The parameter name '{name}' is a duplicate")
            }
            DiagnosticKind::ImplementingAccessorNotPublic { type_name, interface_member, member } => write!(
                f, "'{type_name}' does not implement interface member '{interface_member}'. '{member}' is not public."
            ),
            DiagnosticKind::InterfaceImplementationNotPublic {
                type_name,
                interface_member,
                member,
            } => write!(
                f,
                "'{type_name}' does not implement interface member '{interface_member}'. \
                 '{member}' cannot implement an interface member because it is not public."
            ),
            DiagnosticKind::InterfaceImplementationReturnType {
                type_name,
                interface_member,
                member,
                return_type,
            } => write!(
                f,
                "'{type_name}' does not implement interface member '{interface_member}'. \
                 '{member}' cannot implement '{interface_member}' because it does not have the \
                 matching return type of '{return_type}'."
            ),
            DiagnosticKind::InterfaceImplementationConstraints { type_name, interface_member, parameter } => write!(
                f,
                "The constraints for type parameter '{parameter}' of '{interface_member}' must match those on its implementation in '{type_name}'"
            ),
            DiagnosticKind::ExplicitMethodNotInInterface { member } => write!(
                f, "'{member}' in explicit interface declaration is not found among members of the interface that can be implemented"
            ),
            DiagnosticKind::InheritedMethodConstraints => f.write_str(
                "Constraints for override and explicit interface implementation methods are inherited from the base method and cannot be specified directly here"
            ),
            DiagnosticKind::InheritedConstraintMismatch { parameter, value_type } => {
                let (constraint, required) = if *value_type {
                    ("struct", "a non-nullable value type")
                } else {
                    ("class", "a reference type")
                };
                write!(f, "The '{constraint}' constraint on '{parameter}' requires the corresponding type parameter of the overridden or explicitly implemented method to be {required}")
            }
            DiagnosticKind::ConstructorCallsItself { constructor } => {
                write!(f, "Constructor '{constructor}' cannot call itself")
            }
            DiagnosticKind::ConstructorInitializerCycle { constructor } => write!(
                f,
                "Constructor '{constructor}' cannot call itself through another constructor"
            ),
            DiagnosticKind::UsingRequiresDisposable { ty } => write!(
                f,
                "'{ty}': type used in a using statement must implement 'System.IDisposable'."
            ),
            DiagnosticKind::NotAnAttributeClass { type_name } => {
                write!(f, "'{type_name}' is not an attribute class")
            }
            DiagnosticKind::AmbiguousAttribute {
                name,
                written,
                suffixed,
            } => write!(
                f,
                "'{name}' is ambiguous between '{written}' and '{suffixed}'. Either use '@{name}' or explicitly include the 'Attribute' suffix."
            ),
            DiagnosticKind::DuplicateAttribute { name } => {
                write!(f, "Duplicate '{name}' attribute")
            }
            DiagnosticKind::ThrowExpressionNotAllowed => {
                write!(f, "A throw expression is not allowed in this context.")
            }
            DiagnosticKind::ByRefLikeTypeArgument {
                argument,
                parameter,
                declaration,
            } => write!(
                f,
                "The type '{argument}' may not be a ref struct or a type parameter allowing ref \
                 structs in order to use it as parameter '{parameter}' in the generic type or \
                 method '{declaration}'"
            ),
            DiagnosticKind::ByRefLikeFieldType { ty } => write!(
                f,
                "Field or auto-implemented property cannot be of type '{ty}' unless it is an \
                 instance member of a ref struct."
            ),
            DiagnosticKind::NonConstantAttributeArgument => write!(
                f,
                "An attribute argument must be a constant expression, typeof expression or \
                 array creation expression of an attribute parameter type"
            ),
            DiagnosticKind::OpenTypeInAttributeArgument { ty } => {
                write!(f, "'{ty}': an attribute argument cannot use type parameters")
            }
            DiagnosticKind::UnsafeCodeRequiresOption => {
                write!(f, "Unsafe code may only appear if compiling with /unsafe")
            }
            DiagnosticKind::PointerInSafeContext => write!(
                f,
                "Pointers and fixed size buffers may only be used in an unsafe context"
            ),
            DiagnosticKind::VoidPointerArithmetic => {
                f.write_str("The operation in question is undefined on void pointers")
            }
            DiagnosticKind::SizeofRequiresUnsafe { type_name } => write!(
                f, "'{type_name}' does not have a predefined size, therefore sizeof can only be used in an unsafe context"
            ),
            DiagnosticKind::ManagedTypeAddress { type_name } => write!(
                f,
                "Cannot take the address of, get the size of, or declare a pointer to a managed \
                 type ('{type_name}')"
            ),
            DiagnosticKind::StackAllocInHandler => {
                write!(f, "stackalloc may not be used in a catch or finally block")
            }
            DiagnosticKind::StackAllocNegativeSize => {
                write!(f, "Cannot use a negative size with stackalloc")
            }
            DiagnosticKind::NoBestTypeForImplicitArray => {
                write!(f, "No best type found for implicitly-typed array")
            }
            DiagnosticKind::ArrayCreationNeedsSize => {
                write!(f, "Array creation must have array size or array initializer")
            }
            DiagnosticKind::StackAllocEscapes { type_name } => write!(
                f,
                "A result of a stackalloc expression of type '{type_name}' cannot be used in this \
                 context because it may be exposed outside of the containing method"
            ),
            DiagnosticKind::StackBoundLocalEscapes { name } => write!(
                f,
                "Cannot use variable '{name}' in this context because it may expose referenced \
                 variables outside of their declaration scope"
            ),
            DiagnosticKind::StackAllocConversion { element, target } => write!(
                f,
                "Conversion of a stackalloc expression of type '{element}' to type '{target}' is \
                 not possible."
            ),
            DiagnosticKind::NonConstantFieldInitializer { field } => {
                write!(f, "The expression being assigned to '{field}' must be constant")
            }
            DiagnosticKind::NonNullReferenceConstant { name, ty } => write!(
                f,
                "'{name}' is of type '{ty}'. A constant of a reference type other than string can only be initialized with null."
            ),
            DiagnosticKind::OverloadableUnaryOperatorExpected => {
                write!(f, "Overloadable unary operator expected")
            }
            DiagnosticKind::CatchAfterGeneralCatch => write!(
                f,
                "Catch clauses cannot follow the general catch clause of a try statement"
            ),
            DiagnosticKind::ConversionMustInvolveEnclosingType => write!(
                f,
                "User-defined conversion must convert to or from the enclosing type"
            ),
            DiagnosticKind::ForEachNotEnumerable { ty } => write!(
                f,
                "foreach statement cannot operate on variables of type '{ty}' because '{ty}' \
                 does not contain a public instance or extension definition for 'GetEnumerator'"
            ),
            DiagnosticKind::ForEachInvalidEnumerator { enumerator, collection } => write!(
                f,
                "foreach requires that the return type '{enumerator}' of '{collection}.GetEnumerator()' \
                 have a suitable public MoveNext method and public Current property"
            ),
            DiagnosticKind::VoidParameter => write!(f, "Invalid parameter type 'void'"),
            DiagnosticKind::ArrayInitializerLength { length } => {
                write!(f, "An array initializer of length '{length}' is expected")
            }
            DiagnosticKind::NestedArrayInitializerExpected => {
                f.write_str("A nested array initializer is expected")
            }
            DiagnosticKind::UnexpectedArrayInitializer => {
                f.write_str("Array initializers can only be used in a variable or field initializer. Try using a new expression instead.")
            }
            DiagnosticKind::GotoCaseOutsideSwitch => {
                write!(f, "A goto case is only valid inside a switch statement")
            }
            DiagnosticKind::RethrowOutsideCatch => write!(
                f,
                "A throw statement with no arguments is not allowed outside of a catch clause"
            ),
            DiagnosticKind::ControlLeavesFinally => {
                write!(f, "Control cannot leave the body of a finally clause")
            }
            DiagnosticKind::DuplicateUsingAlias { alias } => write!(
                f,
                "The using alias '{alias}' appeared previously in this namespace"
            ),
            DiagnosticKind::RepeatedUsingDirective { name } => write!(
                f,
                "The using directive for '{name}' appeared previously in this namespace"
            ),
            DiagnosticKind::UsingNamespaceNamesAType { name } => write!(
                f,
                "A 'using namespace' directive can only be applied to namespaces; '{name}' is a type \
                 not a namespace. Consider a 'using static' directive instead"
            ),
            DiagnosticKind::DivisionByConstantZero => write!(f, "Division by constant zero"),
            DiagnosticKind::LockRequiresReferenceType { ty } => write!(
                f,
                "'{ty}' is not a reference type as required by the lock statement"
            ),
            DiagnosticKind::CannotCreateAbstractInstance { type_name } => write!(
                f,
                "Cannot create an instance of the abstract type or interface '{type_name}'"
            ),
            DiagnosticKind::PointerTypeInObjectCreation { type_name } => write!(
                f,
                "Unsafe type '{type_name}' cannot be used in object creation"
            ),
            DiagnosticKind::StaticConstructorAccessibility { member } => write!(
                f,
                "'{member}': access modifiers are not allowed on static constructors"
            ),
            DiagnosticKind::MethodMustHaveReturnType => {
                write!(f, "Method must have a return type")
            }
            DiagnosticKind::BaseTypeNotInterface { base } => {
                write!(f, "Type '{base}' in interface list is not an interface")
            }
            DiagnosticKind::DestructorNameMismatch => {
                write!(f, "Name of destructor must match name of type")
            }
            DiagnosticKind::DestructorNotInClass => {
                write!(f, "Only class types can contain destructors")
            }
            DiagnosticKind::RecordEqualsWithoutGetHashCode { name } => {
                write!(f, "'{name}' defines 'Equals' but not 'GetHashCode'")
            }
            DiagnosticKind::RecordMemberNamedClone => f.write_str("Members named 'Clone' are disallowed in records."),
            DiagnosticKind::RecordConstructorMustChainToThis => {
                f.write_str("A constructor declared in a type with parameter list must have 'this' constructor initializer.")
            }
            DiagnosticKind::RecordMemberNotOverriding { member } => {
                write!(f, "'{member}' does not override expected method from 'object'.")
            }
            DiagnosticKind::RecordMemberNotOverridable { member } => {
                write!(f, "'{member}' must allow overriding because the containing record is not sealed.")
            }
            DiagnosticKind::RecordMemberNotPublic { member } => {
                write!(f, "Record member '{member}' must be public.")
            }
            DiagnosticKind::RecordMemberReturn { member, expected } => {
                write!(f, "Record member '{member}' must return '{expected}'.")
            }
            DiagnosticKind::RecordMemberStatic { member } => {
                write!(f, "Record member '{member}' may not be static.")
            }
            DiagnosticKind::DuplicateMethod { type_name, member } => write!(
                f,
                "Type '{type_name}' already defines a member called '{member}' \
                 with the same parameter types"
            ),
            DiagnosticKind::DuplicateLabel { label } => {
                write!(f, "The label '{label}' is a duplicate")
            }
            DiagnosticKind::UndefinedLabel { label } => {
                write!(f, "No such label '{label}' within the scope of the goto statement")
            }
            DiagnosticKind::UnreferencedLabel => {
                write!(f, "This label has not been referenced")
            }
            DiagnosticKind::AbstractMethodWithBody { member } => write!(
                f,
                "'{member}' cannot declare a body because it is marked abstract"
            ),
            DiagnosticKind::AbstractEventWithAccessors { member } => write!(
                f,
                "'{member}': abstract event cannot use event accessor syntax"
            ),
            DiagnosticKind::AutoPropertyMustHaveGetAccessor => {
                write!(f, "Auto-implemented properties must have get accessors.")
            }
            DiagnosticKind::InitializerOnNonAutoProperty => {
                write!(f, "Only auto-implemented properties can have initializers.")
            }
            DiagnosticKind::InstancePropertyInitializerInInterface => {
                write!(f, "Instance properties in interfaces cannot have initializers.")
            }
            DiagnosticKind::AccessorAccessibilityNotMoreRestrictive { accessor, property } => write!(
                f,
                "The accessibility modifier of the '{accessor}' accessor must be more restrictive \
                 than the property or indexer '{property}'"
            ),
            DiagnosticKind::AccessorAccessibilityOnBothAccessors { property } => write!(
                f,
                "Cannot specify accessibility modifiers for both accessors of the property or \
                 indexer '{property}'"
            ),
            DiagnosticKind::AccessorAccessibilityNeedsBothAccessors { property } => write!(
                f,
                "'{property}': accessibility modifiers on accessors may only be used if the \
                 property or indexer has both a get and a set accessor"
            ),
            DiagnosticKind::AbstractPropertyHasPrivateAccessor { accessor } => write!(
                f,
                "'{accessor}': abstract properties cannot have private accessors"
            ),
            DiagnosticKind::MethodMustHaveBody { method } => write!(
                f,
                "'{method}' must declare a body because it is not marked abstract, extern, or partial"
            ),
            DiagnosticKind::NullableTypeInPattern {
                nullable,
                underlying,
            } => write!(
                f,
 "It is not legal to use nullable type '{nullable}' in a pattern; use the underlying type '{underlying}' instead."
            ),
            DiagnosticKind::NullableAnnotationOutsideContext => write!(
                f,
                "The annotation for nullable reference types should only be used in code within a \
                 '#nullable' annotations context."
            ),
            DiagnosticKind::NullableUnconstrainedTypeParameter => write!(
                f,
                "A nullable type parameter must be known to be a value type or non-nullable \
                 reference type unless language version '9.0' or greater is used. Consider \
                 changing the language version or adding a 'class', 'struct', or type constraint."
            ),
            DiagnosticKind::TypeofNullableReferenceType => {
                write!(f, "The typeof operator cannot be used on a nullable reference type")
            }
            DiagnosticKind::AsNullableReferenceType { underlying } => write!(
                f,
                "It is not legal to use nullable reference type '{underlying}?' in an as \
                 expression; use the underlying type '{underlying}' instead."
            ),
            DiagnosticKind::NullableReferenceTypeInObjectCreation => {
                write!(f, "Cannot use a nullable reference type in object creation.")
            }
            DiagnosticKind::InvalidBaseType => write!(f, "Invalid base type"),
            DiagnosticKind::InterfaceMemberModifier { modifier, current, required } => write!(
                f,
                "The modifier '{modifier}' is not valid for this item in C# {}. Please use language version '{}' or greater.",
                current.message_name(),
                required.required_name()
            ),
            DiagnosticKind::FeatureRequiresLaterVersion {
                feature,
                required,
                current,
            } => write!(
                f,
                "Feature '{feature}' is not available in C# {}. Please use language version {required} or greater.",
                current.message_name()
            ),
            DiagnosticKind::FeatureNotInThisBuild {
                feature,
                permitted_by,
                instead,
            } => {
                write!(
                    f,
                    "Feature '{feature}' is permitted by C# {} but is not provided by this build of Lamella.",
                    permitted_by.message_name()
                )?;
                match instead {
                    Some(sentence) => write!(f, " {sentence}"),
                    None => Ok(()),
                }
            }
            DiagnosticKind::AbstractMemberInNonAbstractType { member, type_name } => write!(
                f,
                "'{member}' is abstract but it is contained in non-abstract type '{type_name}'"
            ),
            DiagnosticKind::VirtualOrAbstractMemberIsPrivate { member } => write!(
                f,
                "'{member}': virtual or abstract members cannot be private"
            ),
            DiagnosticKind::ModifierNotValidForItem { modifier } => {
                write!(f, "The modifier '{modifier}' is not valid for this item")
            }
            DiagnosticKind::SealedMemberIsNotOverride { member } => write!(
                f,
                "'{member}' cannot be sealed because it is not an override"
            ),
            DiagnosticKind::ProtectedMemberInStruct { member } => {
                write!(f, "'{member}': new protected member declared in struct")
            }
            DiagnosticKind::MemberNamedLikeType { type_name } => write!(
                f,
                "'{type_name}': member names cannot be the same as their enclosing type"
            ),
            DiagnosticKind::StaticConstructorHasParameters { constructor } => write!(
                f,
                "'{constructor}': a static constructor must be parameterless"
            ),
            DiagnosticKind::VoidField => write!(f, "Field cannot have void type"),
            DiagnosticKind::VoidLocal => {
                write!(f, "Keyword 'void' cannot be used in this context")
            }
            DiagnosticKind::ExternMemberHasNoAttributes { member } => write!(
                f,
                "Method, operator, or accessor '{member}' is marked external and has no \
                 attributes on it. Consider adding a DllImport attribute to specify the external \
                 implementation."
            ),
            DiagnosticKind::ExternConstructor { member } => {
                write!(f, "Constructor '{member}' is marked external")
            }
            DiagnosticKind::ExternMemberHasBody { member } => {
                write!(f, "'{member}' cannot be extern and declare a body")
            }
            DiagnosticKind::PatternTypeUnreachable { from, to } => write!(
                f,
                "An expression of type '{from}' cannot be handled by a pattern of type '{to}'."
            ),
            DiagnosticKind::PatternOperandHasNoValue { found } => write!(
                f,
                "Invalid operand for pattern match; value required, but found '{found}'."
            ),
            DiagnosticKind::SwitchExpressionNotExhaustive => f.write_str(
                "The switch expression does not handle all possible values of its input type \
                 (it is not exhaustive)."
            ),
            DiagnosticKind::SwitchExpressionNoBestType => {
                f.write_str("No best type was found for the switch expression.")
            }
            DiagnosticKind::SwitchExpressionExceptionMissing => f.write_str(
                "A switch expression that matches no arm throws \
                 'System.Runtime.CompilerServices.SwitchExpressionException', which is not \
                 defined or imported"
            ),
            DiagnosticKind::SwitchGoverningType => write!(
                f,
                "A switch governing type must be sbyte, byte, short, ushort, int, uint, long, ulong, char, string, or an enum type"
            ),
            DiagnosticKind::SwitchExpressionNotValue { found } => {
                write!(f, "The switch expression must be a value; found '{found}'.")
            }
            DiagnosticKind::FieldInitializerReference { member } => write!(
                f,
                "A field initializer cannot reference the non-static field, method, or property '{member}'"
            ),
            DiagnosticKind::RequiredAfterOptionalParameter => {
                f.write_str("Optional parameters must appear after all required parameters")
            }
            DiagnosticKind::ByRefParameterWithDefault => {
                f.write_str("A ref or out parameter cannot have a default value")
            }
            DiagnosticKind::ParamsParameterWithDefault => {
                f.write_str("Cannot specify a default value for a parameter collection")
            }
            DiagnosticKind::DefaultValueNotConstant { parameter } => write!(
                f,
                "Default parameter value for '{parameter}' must be a compile-time constant"
            ),
            DiagnosticKind::DefaultValueWrongType { from, to } => write!(
                f,
                "A value of type '{from}' cannot be used as a default parameter because there are no standard conversions to type '{to}'"
            ),
            DiagnosticKind::DefaultLiteralNoTarget => {
                f.write_str("There is no target type for the default literal.")
            }
            DiagnosticKind::SwitchCaseSubsumed => f.write_str(
                "The switch case is unreachable. It has already been handled by a previous case or it is impossible to match."
            ),
            DiagnosticKind::DiscardWithoutType => {
                f.write_str("Cannot infer the type of implicitly-typed discard.")
            }
            DiagnosticKind::VoidAssignedToDiscard => {
                f.write_str("A value of type 'void' may not be assigned.")
            }
            DiagnosticKind::DefaultLiteralAmbiguousOperator { operator } => write!(
                f,
                "Operator '{operator}' is ambiguous on operands 'default' and 'default'"
            ),
            DiagnosticKind::DefaultLiteralOrderingOperand { operator } => {
                write!(f, "Operator '{operator}' cannot be applied to operand 'default'")
            }
            DiagnosticKind::DefaultLiteralPattern => f.write_str(
                "A default literal 'default' is not valid as a pattern. Use another literal (e.g. '0' or 'null') as appropriate. To match everything, use a discard pattern '_'."
            ),
            DiagnosticKind::DefaultValueReferenceNotNull { parameter, ty } => write!(
                f,
                "'{parameter}' is of type '{ty}'. A default parameter value of a reference type other than string can only be initialized with null"
            ),
            DiagnosticKind::DefaultValueNullableNotSimple { from, parameter } => write!(
                f,
                "A value of type '{from}' cannot be used as default parameter for nullable parameter '{parameter}' because '{from}' is not a simple type"
            ),
            DiagnosticKind::ParamsNotLast => write!(
                f,
                "A params parameter must be the last parameter in a parameter list"
            ),
            DiagnosticKind::ParamsNotArray => {
                write!(f, "The params parameter must have a valid collection type")
            }
            DiagnosticKind::InconsistentAccessibility {
                position,
                type_name,
                member,
            } => write!(
                f,
                "Inconsistent accessibility: {} '{type_name}' is less accessible than {} '{member}'",
                position.phrase(),
                position.member_kind()
            ),
            DiagnosticKind::ConstFieldRequiresValue => {
                write!(f, "A const field requires a value to be provided")
            }
            DiagnosticKind::InterfaceCannotContainInstanceField => {
                write!(f, "Interfaces cannot contain instance fields")
            }
            DiagnosticKind::ReadonlyFieldWrite {
                field,
                is_static,
                member,
                write,
            } => match (write, *member, *is_static) {
                (WriteUse::Assign, false, false) => write!(
                    f,
                    "A readonly field cannot be assigned to (except in a constructor or init-only setter of the type in which the field is defined or a variable initializer)"
                ),
                (WriteUse::Assign, false, true) => write!(
                    f,
                    "A static readonly field cannot be assigned to (except in a static constructor or a variable initializer)"
                ),
                (WriteUse::Assign, true, false) => write!(
                    f,
                    "Members of readonly field '{field}' cannot be modified (except in a constructor or a variable initializer)"
                ),
                (WriteUse::Assign, true, true) => write!(
                    f,
                    "Fields of static readonly field '{field}' cannot be assigned to (except in a static constructor or a variable initializer)"
                ),
                (WriteUse::Reference, false, false) => write!(
                    f,
                    "A readonly field cannot be used as a ref or out value (except in a constructor)"
                ),
                (WriteUse::Reference, false, true) => write!(
                    f,
                    "A static readonly field cannot be used as a ref or out value (except in a static constructor)"
                ),
                (WriteUse::Reference, true, false) => write!(
                    f,
                    "Members of readonly field '{field}' cannot be used as a ref or out value (except in a constructor)"
                ),
                (WriteUse::Reference, true, true) => write!(
                    f,
                    "Fields of static readonly field '{field}' cannot be used as a ref or out value (except in a static constructor)"
                ),
                (WriteUse::Return, false, false) => {
                    write!(f, "A readonly field cannot be returned by writable reference")
                }
                (WriteUse::Return, false, true) => write!(
                    f,
                    "A static readonly field cannot be returned by writable reference"
                ),
                (WriteUse::Return, true, false) => write!(
                    f,
                    "Members of readonly field '{field}' cannot be returned by writable reference"
                ),
                (WriteUse::Return, true, true) => write!(
                    f,
                    "Fields of static readonly field '{field}' cannot be returned by writable reference"
                ),
            },
            DiagnosticKind::InitOnlyAssignment { property } => write!(
                f,
 "Init-only property or indexer '{property}' can only be assigned in an object initializer, or on 'this' or 'base' in an instance constructor or an 'init' accessor."
            ),
            DiagnosticKind::PropertyCannotBeAssigned { property } => write!(
                f,
                "Property or indexer '{property}' cannot be assigned to -- it is read only"
            ),
            DiagnosticKind::PropertyHasNoGetter { property } => write!(
                f, "The property or indexer '{property}' cannot be used in this context because it lacks the get accessor"
            ),
            DiagnosticKind::PropertyAccessorInaccessible { property, getter } => write!(
                f, "The property or indexer '{property}' cannot be used in this context because the {} accessor is inaccessible",
                if *getter { "get" } else { "set" }
            ),
            DiagnosticKind::MemberNotFoundOnExpression { type_name, member } => write!(
                f,
                "'{type_name}' does not contain a definition for '{member}' and no accessible \
                 extension method '{member}' accepting a first argument of type '{type_name}' \
                 could be found (are you missing a using directive or an assembly reference?)"
            ),
            DiagnosticKind::DeconstructWrongCardinality { found, wanted } => write!(
                f,
                "Cannot deconstruct a tuple of '{found}' elements into '{wanted}' variables."
            ),
            DiagnosticKind::MissingDeconstruct { type_name, count } => write!(
                f,
                "No suitable 'Deconstruct' instance or extension method was found for type \
                 '{type_name}', with {count} out parameters and a void return type."
            ),
            DiagnosticKind::UninferredDeconstructionVariable { name } => write!(
                f,
                "Cannot infer the type of implicitly-typed deconstruction variable '{name}'."
            ),
            DiagnosticKind::DeconstructedValueHasNoType => write!(
                f,
                "Deconstruct assignment requires an expression with a type on the right-hand-side."
            ),
            DiagnosticKind::VoidTupleElement => {
                write!(f, "A tuple may not contain a value of type 'void'.")
            }
            DiagnosticKind::TupleElementNameIgnored { name, target } => write!(
                f,
                "The tuple element name '{name}' is ignored because a different name or no name is specified by the target type '{target}'."
            ),
            DiagnosticKind::AsOperandIsTypelessTuple => {
                write!(f, "The first operand of an 'as' operator may not be a tuple literal without a natural type.")
            }
            DiagnosticKind::TupleDoesNotConvert { count, target } => {
                write!(f, "Tuple with {count} elements cannot be converted to type '{target}'.")
            }
            DiagnosticKind::DeclarationNotPermitted => {
                write!(f, "A declaration is not allowed in this context.")
            }
            DiagnosticKind::NotACollectionInitializerTarget { type_name } => write!(
                f,
                "Cannot initialize type '{type_name}' with a collection initializer because it \
                 does not implement 'System.Collections.IEnumerable'"
            ),
            DiagnosticKind::StaticMemberInObjectInitializer { member } => write!(
                f,
                "Static field or property '{member}' cannot be assigned in an object initializer"
            ),
            DiagnosticKind::ValueTypePropertyInitializer { member, type_name } => write!(
                f,
                "Members of property '{member}' of type '{type_name}' cannot be assigned with an \
                 object initializer because it is of a value type"
            ),
            DiagnosticKind::RequiredMemberMustBeSettable { member } => {
                write!(f, "Required member '{member}' must be settable.")
            }
            DiagnosticKind::RequiredMemberLessVisible {
                member,
                containing_type,
            } => write!(
                f,
                "Required member '{member}' cannot be less visible or have a setter less visible \
                 than the containing type '{containing_type}'."
            ),
            DiagnosticKind::RequiredMemberMustBeSet { member } => write!(
                f,
                "Required member '{member}' must be set in the object initializer or attribute \
                 constructor."
            ),
            DiagnosticKind::RequiredMemberNeedsValue { member } => write!(
                f,
                "Required member '{member}' must be assigned a value, it cannot use a nested \
                 member or collection initializer."
            ),
            DiagnosticKind::OverrideMustBeRequired {
                member,
                base_member,
            } => write!(
                f,
                "'{member}' must be required because it overrides required member '{base_member}'"
            ),
            DiagnosticKind::InterfaceMemberNotImplemented { type_name, member } => write!(
                f,
                "'{type_name}' does not implement interface member '{member}'"
            ),
            DiagnosticKind::NoMethodToOverride { method } => {
                write!(f, "'{method}': no suitable method found to override")
            }
            DiagnosticKind::AmbiguousOverrideAfterSubstitution { first, second, owner } => write!(
                f,
                "The inherited members '{first}' and '{second}' have the same signature in type '{owner}', so they cannot be overridden"
            ),
            DiagnosticKind::CannotOverrideNonVirtual { method, base } => write!(
                f,
                "'{method}': cannot override inherited member '{base}' because it is not marked \
                 virtual, abstract, or override"
            ),
            DiagnosticKind::OperatorRequiresMatchingOperator { operator, partner } => write!(
                f,
                "The operator '{operator}' requires a matching operator '{partner}' to also \
                 be defined"
            ),
            DiagnosticKind::CaughtTypeMustBeException => {
                write!(f, "The type caught or thrown must be derived from System.Exception")
            }
            DiagnosticKind::CannotOverrideSealed { method, base } => write!(
                f,
                "'{method}': cannot override inherited member '{base}' because it is sealed"
            ),
            DiagnosticKind::OverrideChangesAccess {
                method,
                access,
                base,
            } => write!(
                f,
                "'{method}': cannot change access modifiers when overriding '{access}' \
                 inherited member '{base}'"
            ),
            DiagnosticKind::OverrideReturnTypeMismatch {
                method,
                return_type,
                base,
            } => write!(
                f,
                "'{method}': return type must be '{return_type}' to match overridden member \
                 '{base}'"
            ),
            DiagnosticKind::OverridePropertyTypeMismatch { property, ty, base } => write!(
                f,
                "'{property}': type must be '{ty}' to match overridden member '{base}'"
            ),
            DiagnosticKind::AbstractMemberNotImplemented { type_name, member } => write!(
                f,
                "'{type_name}' does not implement inherited abstract member '{member}'"
            ),
            DiagnosticKind::CircularBase { type_name } => write!(
                f,
                "Circular base class dependency involving '{type_name}'"
            ),
            DiagnosticKind::CircularConstant { member } => write!(
                f,
                "The evaluation of the constant value for '{member}' involves a circular definition"
            ),
            DiagnosticKind::CircularInterface { type_name, base } => write!(
                f,
                "Inherited interface '{base}' causes a cycle in the interface hierarchy of '{type_name}'"
            ),
            DiagnosticKind::StructLayoutCycle { member, type_name } => write!(
                f,
                "Struct member '{member}' of type '{type_name}' causes a cycle in the struct layout"
            ),
            DiagnosticKind::ExplicitConversionExists { from, to } => write!(
                f,
                "Cannot implicitly convert type '{from}' to '{to}'. \
                 An explicit conversion exists (are you missing a cast?)"
            ),
            DiagnosticKind::UnusedLocal { name } => {
                write!(f, "The variable '{name}' is declared but never used")
            }
            DiagnosticKind::UnusedLocalValue { name } => {
                write!(
                    f,
                    "The variable '{name}' is assigned but its value is never used"
                )
            }
            DiagnosticKind::UnusedField { field } => {
                write!(
                    f,
                    "The field '{field}' is assigned but its value is never used"
                )
            }
            DiagnosticKind::FieldNeverUsed { field } => {
                write!(f, "The field '{field}' is never used")
            }
            DiagnosticKind::FieldNeverAssigned { field, default } => write!(
                f,
                "Field '{field}' is never assigned to, and will always have its default value {default}"
            ),
            DiagnosticKind::UnreachableCode => write!(f, "Unreachable code detected"),
            DiagnosticKind::DelegateReferenceComparison => f.write_str(
                "Possible unintended reference comparison; to get a value comparison, cast the left hand side to type 'MulticastDelegate'",
            ),
            DiagnosticKind::ObjectReferenceRequired { member } => write!(
                f,
                "An object reference is required for the non-static field, method, or property '{member}'"
            ),
            DiagnosticKind::TypeParameterMemberLookup { type_parameter } => write!(
                f,
                "Cannot do non-virtual member lookup in '{type_parameter}' because it is a type parameter"
            ),
            DiagnosticKind::StaticVirtualMemberThroughInterface => write!(
                f,
                "A static virtual or abstract interface member can be accessed only on a type parameter."
            ),
            DiagnosticKind::ThisNotAvailableInContext => {
                write!(f, "Keyword 'this' is not available in the current context")
            }
            DiagnosticKind::ThisInStaticContext => write!(
                f,
                "Keyword 'this' is not valid in a static property, static method, or static field initializer"
            ),
            DiagnosticKind::StaticMemberViaInstance { member } => write!(
                f,
                "Member '{member}' cannot be accessed with an instance reference; \
                 qualify it with a type name instead"
            ),
            DiagnosticKind::CannotIndex { type_name } => write!(
                f,
                "Cannot apply indexing with [] to an expression of type '{type_name}'"
            ),
            DiagnosticKind::WrongIndexCount { rank } => {
                write!(f, "Wrong number of indices inside []; expected {rank}")
            }
            DiagnosticKind::ArrayIndexNamedArgument => {
                write!(f, "An array access may not have a named argument specifier")
            }
            DiagnosticKind::NoConstructor { type_name, count } => write!(
                f,
                "'{type_name}' does not contain a constructor that takes {count} arguments"
            ),
            DiagnosticKind::MethodNameExpected => write!(f, "Method name expected"),
            DiagnosticKind::NonInvocableMember { member } => {
                write!(f, "Non-invocable member '{member}' cannot be used like a method.")
            }
            DiagnosticKind::TypeArgumentsOnNonGenericName { kind, name } => write!(
                f,
                "The {} '{name}' cannot be used with type arguments",
                kind.as_str()
            ),
            DiagnosticKind::NamespaceUsedLikeVariable { namespace } => {
                write!(f, "'{namespace}' is a namespace but is used like a variable")
            }
            DiagnosticKind::NoOverloadMatchesDelegate { method, delegate } => {
                write!(f, "No overload for '{method}' matches delegate '{delegate}'")
            }
            DiagnosticKind::ConditionalDelegate(method) => write!(
                f, "Cannot create delegate with '{method}' because it or a method it overrides has a Conditional attribute"
            ),
            DiagnosticKind::WrongDelegateReturnType { method } => {
                write!(f, "'{method}' has the wrong return type")
            }
            DiagnosticKind::ReturnValueInVoidMethod { method } => write!(
                f,
                "Since '{method}' returns void, a return keyword must not be followed by an \
                 object expression"
            ),
            DiagnosticKind::ReturnValueRequired { ty } => {
                write!(f, "An object of a type convertible to '{ty}' is required")
            }
            DiagnosticKind::ByRefReturnInValueMethod => write!(
                f,
                "By-reference returns may only be used in methods that return by reference"
            ),
            DiagnosticKind::ByValueReturnInRefMethod => write!(
                f,
                "By-value returns may only be used in methods that return by value"
            ),
            DiagnosticKind::CannotReturnLocalByReference { name } => write!(
                f,
                "Cannot return local '{name}' by reference because it is not a ref local"
            ),
            DiagnosticKind::CannotReturnParameterByReference { name } => write!(
                f,
                "Cannot return a parameter by reference '{name}' because it is not a ref parameter"
            ),
            DiagnosticKind::ExpressionCannotBeReturnedByReference => write!(
                f,
                "An expression cannot be used in this context because it may not be passed or returned by reference"
            ),
            DiagnosticKind::RefReturnTypeMismatch { ty } => write!(
                f,
                "The return expression must be of type '{ty}' because this method returns by reference"
            ),
            DiagnosticKind::RefOperandNotAssignable => {
                write!(f, "A ref or out value must be an assignable variable")
            }
            DiagnosticKind::RefOperandNonRefProperty => write!(
                f,
                "A non ref-returning property or indexer may not be used as an out or ref value"
            ),
            DiagnosticKind::RefAssignTargetNotRef => write!(
                f,
                "The left-hand side of a ref assignment must be a ref variable."
            ),
            DiagnosticKind::RefAssignTypeMismatch { ty } => write!(
                f,
                "The expression must be of type '{ty}' because it is being assigned by reference"
            ),
            DiagnosticKind::StepOperandNotAssignable => write!(
                f,
                "The operand of an increment or decrement operator must be a variable, property or indexer"
            ),
            DiagnosticKind::ByRefLocalMustHaveInitializer { .. } => write!(
                f,
                "A declaration of a by-reference variable must have an initializer"
            ),
            DiagnosticKind::CannotInitializeByRefWithValue => {
                write!(f, "Cannot initialize a by-reference variable with a value")
            }
            DiagnosticKind::CannotInitializeByValueWithRef => {
                write!(f, "Cannot initialize a by-value variable with a reference")
            }
            DiagnosticKind::CannotReturnRefLocalInitializedToValue { name } => write!(
                f,
                "Cannot return '{name}' by reference because it was initialized to a value that cannot be returned by reference"
            ),
            DiagnosticKind::CannotReturnScopedParameterByReference { name } => write!(
                f,
                "Cannot return a parameter by reference '{name}' because it is scoped to the current method"
            ),
            DiagnosticKind::CannotReturnStructReceiverByReference => write!(
                f,
                "Struct members cannot return 'this' or other instance members by reference"
            ),
            DiagnosticKind::CannotReturnParameterFieldByReference { name } => write!(
                f,
                "Cannot return by reference a member of parameter '{name}' because it is not a ref or out parameter"
            ),
            DiagnosticKind::CannotReturnLocalFieldByReference { name } => write!(
                f,
                "Cannot return a member of local '{name}' by reference because it is not a ref local"
            ),
            DiagnosticKind::CannotReturnRefLocalFieldByReference { name } => write!(
                f,
                "Cannot return by reference a member of '{name}' because it was initialized to a value that cannot be returned by reference"
            ),
            DiagnosticKind::CannotReturnScopedParameterFieldByReference { name } => write!(
                f,
                "Cannot return by reference a member of parameter '{name}' because it is scoped to the current method"
            ),
            DiagnosticKind::NotAllPathsReturn { method } => {
                write!(f, "'{method}': not all code paths return a value")
            }
            DiagnosticKind::CannotCast { from, to } => {
                write!(f, "Cannot convert type '{from}' to '{to}'")
            }
            DiagnosticKind::TypeTestOnPointer => {
                write!(f, "The is or as operator is not valid on pointer types")
            }
            DiagnosticKind::AsConversionMissing { from, to } => write!(
                f,
                "Cannot convert type '{from}' to '{to}' via a reference conversion, boxing \
                 conversion, unboxing conversion, wrapping conversion, or null type conversion"
            ),
            DiagnosticKind::AsTargetMustBeReference { target, nullable_allowed } => write!(
                f,
                "The as operator must be used with {} ('{target}' is not an eligible target type)",
                if *nullable_allowed { "a reference type or nullable value type" } else { "a reference type" }
            ),
            DiagnosticKind::AsTypeParameterMustBeReference { target } => write!(
                f,
                "The type parameter '{target}' cannot be used with the as operator because it is not known to be a reference type"
            ),
            DiagnosticKind::UseOfUnassignedLocal { name } => {
                write!(f, "Use of unassigned local variable '{name}'")
            }
            DiagnosticKind::UseOfPossiblyUnassignedField { name } => {
                write!(f, "Use of possibly unassigned field '{name}'")
            }
            DiagnosticKind::OutParameterNotAssigned { parameter } => write!(
                f,
                "The out parameter '{parameter}' must be assigned to before control leaves the current method"
            ),
            DiagnosticKind::NamespaceMemberNotFound { namespace, name } => write!(
                f,
                "The type or namespace name '{name}' does not exist in the namespace '{namespace}'"
            ),
            DiagnosticKind::GlobalNamespaceMemberNotFound { name } => write!(
                f,
                "The type or namespace name '{name}' could not be found in the global namespace \
                 (are you missing an assembly reference?)"
            ),
            DiagnosticKind::AliasNotFound { alias } => write!(f, "Alias '{alias}' not found"),
            DiagnosticKind::AliasQualifierNamesType { alias } => write!(
                f,
                "Cannot use alias '{alias}' with '::' since the alias references a type. Use '.' \
                 instead."
            ),
            DiagnosticKind::AmbiguousReference {
                name,
                first,
                second,
            } => write!(
                f,
                "'{name}' is an ambiguous reference between '{first}' and '{second}'"
            ),
            DiagnosticKind::AsyncReturnType => f.write_str(
                "The return type of an async method must be void, Task, Task<T>, a task-like \
                 type, IAsyncEnumerable<T>, or IAsyncEnumerator<T>",
            ),
            DiagnosticKind::AsyncByRefParameter => {
                f.write_str("Async methods cannot have ref, in or out parameters")
            }
            DiagnosticKind::AsyncReturnWithValue { method } => write!(
                f,
                "Since '{method}' is an async method that returns 'Task', a return keyword must \
                 not be followed by an object expression"
            ),
            DiagnosticKind::AsyncByRefLikeParameter { ty } => write!(
                f,
                "Parameters of type '{ty}' cannot be declared in async methods or async lambda \
                 expressions."
            ),
            DiagnosticKind::AsyncReturnOfTask { result } => write!(
                f,
                "Since this is an async method, the return expression must be of type '{result}' \
                 rather than 'Task<{result}>'"
            ),
            DiagnosticKind::CannotAwaitVoid => f.write_str("Cannot await 'void'"),
            DiagnosticKind::CannotAwaitExpression { description } => {
                write!(f, "Cannot await '{description}'")
            }
            DiagnosticKind::AwaitRequiresSuitableGetAwaiter { type_name } => write!(
                f,
                "'await' requires that the type {type_name} have a suitable 'GetAwaiter' method"
            ),
            DiagnosticKind::AwaiterMustImplementINotifyCompletion { awaiter } => {
                write!(f, "'{awaiter}' does not implement 'INotifyCompletion'")
            }
            DiagnosticKind::AwaitInCatch => f.write_str("Cannot await in a catch clause"),
            DiagnosticKind::AwaitInCatchFilter => {
                f.write_str("Cannot await in the filter expression of a catch clause")
            }
            DiagnosticKind::LambdaNeedsDelegateTarget { type_name } => write!(
                f,
                "Cannot convert lambda expression to type '{type_name}' because it is not a \
                 delegate type"
            ),
            DiagnosticKind::LambdaTypeNotInferred => {
                f.write_str("The delegate type could not be inferred.")
            }
            DiagnosticKind::LambdaParameterCount { type_name, written } => {
                write!(f, "Delegate '{type_name}' does not take {written} arguments")
            }
            DiagnosticKind::LambdaParameterTypesMixed => f.write_str(
                "Inconsistent lambda parameter usage; parameter types must be all explicit or all \
                 implicit",
            ),
            DiagnosticKind::LambdaParameterModifierRequired { position, keyword } => {
                write!(f, "Parameter {position} must be declared with the '{keyword}' keyword")
            }
            DiagnosticKind::LambdaParameterModifierNotAllowed { position, keyword } => {
                write!(f, "Parameter {position} should not be declared with the '{keyword}' keyword")
            }
            DiagnosticKind::LambdaParameterTypesDoNotMatch { type_name } => write!(
                f,
                "Cannot convert lambda expression to type '{type_name}' because the parameter \
                 types do not match the delegate parameter types"
            ),
            DiagnosticKind::LambdaParameterTypeMismatch {
                position,
                written,
                expected,
            } => write!(
                f,
                "Parameter {position} is declared as type '{written}' but should be '{expected}'"
            ),
            DiagnosticKind::LambdaCapturesStructThis => f.write_str(
                "Anonymous methods, lambda expressions, query expressions, and local functions \
                 inside structs cannot access instance members of 'this'. Consider copying 'this' \
                 to a local variable outside the anonymous method, lambda expression, query \
                 expression, or local function and using the local instead.",
            ),
            DiagnosticKind::LambdaCapturesByRefParameter { name } => write!(
                f,
                "Cannot use ref, out, or in parameter '{name}' inside an anonymous method, \
                 lambda expression, query expression, or local function"
            ),
            DiagnosticKind::LambdaCapturesRefLocal { name } => write!(
                f,
                "Cannot use ref local '{name}' inside an anonymous method, lambda expression, \
                 or query expression"
            ),
            DiagnosticKind::LambdaCapturesRefLikeParameter { name } => write!(
                f,
                "Cannot use parameter '{name}' that has ref-like type inside an anonymous \
                 method, lambda expression, query expression, or local function"
            ),
            DiagnosticKind::LambdaReturnsValueToVoidDelegate => f.write_str(
                "Anonymous function converted to a void returning delegate cannot return a value",
            ),
            DiagnosticKind::AsyncLambdaReturnsValueToTask => f.write_str(
                "Async lambda expression converted to a 'Task' returning delegate cannot return a value",
            ),
            DiagnosticKind::LambdaReturnDoesNotConvert => f.write_str(
                "Cannot convert lambda expression to intended delegate type because some of the return \
                 types in the block are not implicitly convertible to the delegate return type",
            ),
            DiagnosticKind::AsyncLambdaNeedsTask { type_name } => write!(
                f,
                "Cannot convert async lambda expression to delegate type '{type_name}'. An async lambda \
                 expression may return void, Task or Task<T>, none of which are convertible to \
                 '{type_name}'."
            ),
            DiagnosticKind::LambdaNotAllPathsReturn { type_name } => write!(
                f,
                "Not all code paths return a value in lambda expression of type '{type_name}'"
            ),
            DiagnosticKind::ConstantTrueFilter => f.write_str(
                "Filter expression is a constant 'true', consider removing the filter",
            ),
            DiagnosticKind::ConstantFalseFilter => f.write_str(
                "Filter expression is a constant 'false', consider removing the try-catch block",
            ),
            DiagnosticKind::AwaitInFinally => {
                f.write_str("Cannot await in the body of a finally clause")
            }
            DiagnosticKind::AwaitInLock => {
                f.write_str("Cannot await in the body of a lock statement")
            }
            DiagnosticKind::AwaitInNonAsyncLambda => f.write_str(
                "The 'await' operator can only be used within an async lambda expression. Consider \
                 marking this lambda expression with the 'async' modifier.",
            ),
            DiagnosticKind::AsyncVoidEntryPoint => {
                f.write_str("A void or int returning entry point cannot be async")
            }
            DiagnosticKind::LocalFunctionNeverUsed { name } => {
                write!(f, "The local function '{name}' is declared but never used")
            }
            DiagnosticKind::StaticLocalFunctionCapture { name } => {
                write!(f, "A static local function cannot contain a reference to '{name}'.")
            }
            DiagnosticKind::StaticLocalFunctionThis => {
                f.write_str("A static local function cannot contain a reference to 'this' or 'base'.")
            }
            DiagnosticKind::LocalFunctionMissingBody { signature } => write!(
                f,
                "Local function '{signature}' must declare a body because it is not marked 'static \
                 extern'."
            ),
            DiagnosticKind::AwaitInUnsafeContext => f.write_str("Cannot await in an unsafe context"),
            DiagnosticKind::ForEachIterationVariableNotDeclared => {
                f.write_str("A foreach loop must declare its iteration variables.")
            }
            DiagnosticKind::NegativeArrayLength => f.write_str("Cannot create an array with a negative size"),
            DiagnosticKind::ParenthesizedMethodGroup => {
                f.write_str("A method group cannot be enclosed in parentheses in this language version")
            }
            DiagnosticKind::VolatileFieldAddressNotPermitted(field) => {
                write!(f, "Cannot take the address of the volatile field '{field}'")
            }
            DiagnosticKind::AddressRequiresVariable => write!(f, "Cannot take the address of the given expression"),
            DiagnosticKind::TypeUsedLikeVariable(ty) => write!(f, "'{ty}' is a type but is used like a variable"),
            DiagnosticKind::IndirectionRequiresPointer => f.write_str("The * or -> operator must be applied to a pointer"),
            DiagnosticKind::ExceptionAlreadyCaught { earlier } => write!(
                f,
                "A previous catch clause already catches all exceptions of this or of a super type ('{earlier}')"
            ),
            DiagnosticKind::GotoCaseExplicitConversion { governing } => write!(
                f, "The 'goto case' value is not implicitly convertible to type '{governing}'"
            ),
            DiagnosticKind::AmbiguousUnaryOperator { operator, operand } => write!(
                f, "Operator '{operator}' is ambiguous on an operand of type '{operand}'"
            ),
            DiagnosticKind::AmbiguousBinaryOperator { operator, left, right } => write!(
                f, "Operator '{operator}' is ambiguous on operands of type '{left}' and '{right}'"
            ),
            DiagnosticKind::AliasConflictsWithMember { namespace, alias } => write!(
                f, "Namespace '{namespace}' contains a definition conflicting with alias '{alias}'"
            ),
            DiagnosticKind::ConditionalLogicalSignature { method } => write!(
                f, "In order to be applicable as a short circuit operator a user-defined logical operator ('{method}') must have the same return type and parameter types"
            ),
            DiagnosticKind::ConditionalLogicalTruthPair { method, declaring } => write!(
                f, "In order for '{method}' to be applicable as a short circuit operator, its declaring type '{declaring}' must define operator true and operator false"
            ),
            DiagnosticKind::BaseInStaticContext => {
                f.write_str("Keyword 'base' is not available in a static method")
            }
            DiagnosticKind::BaseNotAvailableInContext => {
                f.write_str("Keyword 'base' is not available in the current context")
            }
            DiagnosticKind::MoveableVariableAddress => f.write_str(
                "You can only take the address of an unfixed expression inside of a fixed statement initializer"
            ),
            DiagnosticKind::InvalidTypeTestOperand => f.write_str(
                "The first operand of an 'is' or 'as' operator may not be a lambda expression, anonymous method, or method group."
            ),
            DiagnosticKind::AbstractBaseMember { member } => {
                write!(f, "Cannot call an abstract base member: '{member}'")
            }
            DiagnosticKind::InconsistentSimpleName { name } => write!(
                f, "The name '{name}' conflicts with a declaration in a nested scope"
            ),
            DiagnosticKind::ConstantCannotBeStatic { name } => {
                write!(f, "The constant '{name}' cannot be marked static")
            }
            DiagnosticKind::ReadonlyVolatileField(field) => {
                write!(f, "'{field}': a field cannot be both volatile and readonly")
            }
            DiagnosticKind::InvalidConstantType(ty) => {
                write!(f, "The type '{ty}' cannot be declared const")
            }
            DiagnosticKind::InvalidAttributeTarget { name, allowed } => write!(
                f,
                "Attribute '{name}' is not valid on this declaration type. It is only valid on '{allowed}' declarations."
            ),
            DiagnosticKind::AttributeUsageOnNonAttributeClass(name) => write!(
                f,
                "Attribute '{name}' is only valid on classes derived from System.Attribute"
            ),
            DiagnosticKind::ConflictingAccessModifiers => f.write_str("More than one protection modifier"),
            DiagnosticKind::EventMissingAccessor(member) => write!(
                f,
                "'{member}': event property must have both add and remove accessors"
            ),
            DiagnosticKind::AbstractEventInitializer(member) => {
                write!(f, "'{member}': abstract event cannot have initializer")
            }
            DiagnosticKind::ExternEventInitializer(member) => {
                write!(f, "'{member}': extern event cannot have initializer")
            }
            DiagnosticKind::InstanceInterfaceEventInitializer(member) => {
                write!(f, "'{member}': instance event in interface cannot have initializer")
            }
            DiagnosticKind::PriorityNotAllowed => f.write_str(
                "Cannot use 'OverloadResolutionPriorityAttribute' on this member."
            ),
            DiagnosticKind::EnclosingLabelConflict { label } => write!(
                f, "The label '{label}' shadows another label by the same name in a contained scope"
            ),
            DiagnosticKind::DeriveFromSpecialClass { derived, base } => {
                write!(f, "'{derived}' cannot derive from special class '{base}'")
            }
            DiagnosticKind::DuplicateConversion(name) => {
                write!(f, "Duplicate user-defined conversion in type '{name}'")
            }
            DiagnosticKind::IndexerValueParameter => f.write_str(
                "The parameter name 'value' conflicts with an automatically-generated parameter name",
            ),
            DiagnosticKind::OperatorRefOrOut => {
                f.write_str("ref and out are not valid in this context")
            }
            DiagnosticKind::OperatorParameterArray => {
                f.write_str("params is not valid in this context")
            }
            DiagnosticKind::ReservedAccessor { type_name, member } => write!(
                f,
                "Type '{type_name}' already reserves a member called '{member}' \
                 with the same parameter types"
            ),
            DiagnosticKind::ExplicitQualifierNotInterface(name) => write!(
                f, "'{name}' in explicit interface declaration is not an interface"
            ),
            DiagnosticKind::ExplicitInterfaceNotImplemented { member, interface } => write!(
                f, "'{member}': containing type does not implement interface '{interface}'"
            ),
            DiagnosticKind::ExplicitMethodReturnType { member, interface_member, return_type } => write!(
                f, "'{member}': return type must be '{return_type}' to match implemented member '{interface_member}'"
            ),
            DiagnosticKind::ExplicitMethodForAccessor { member, interface_member } => write!(
                f, "'{member}' explicit method implementation cannot implement '{interface_member}' because it is an accessor"
            ),
            DiagnosticKind::ExplicitMemberType { member, interface_member, required } => write!(
                f, "'{member}': type must be '{required}' to match implemented member '{interface_member}'"
            ),
            DiagnosticKind::ExplicitImplementationAddsParams { member, interface_member } => write!(
                f, "'{member}' should not have a params parameter since '{interface_member}' does not"
            ),
            DiagnosticKind::Obsolete(member) => write!(f, "'{member}' is obsolete"),
            DiagnosticKind::ObsoleteWarning { member, message } => {
                write!(f, "'{member}' is obsolete: '{message}'")
            }
            DiagnosticKind::ObsoleteError { member, message } => match message {
                Some(message) => write!(f, "'{member}' is obsolete: '{message}'"),
                None => write!(f, "'{member}' is obsolete"),
            },
            DiagnosticKind::ConstructorFieldNotAssigned { field } => write!(
                f, "Field '{field}' must be fully assigned before control is returned to the caller"
            ),
            DiagnosticKind::UnassignedThis => f.write_str(
                "The 'this' object cannot be used before all of its fields have been assigned"
            ),
            DiagnosticKind::UnassignedThisField { name } => write!(
                f, "Use of possibly unassigned field '{name}'"
            ),
            DiagnosticKind::ObsoleteEventAccessor => f.write_str(
                "Attribute 'System.ObsoleteAttribute' is not valid on event accessors. It is only valid on 'class, struct, enum, constructor, method, property, indexer, field, event, interface, delegate' declarations."
            ),
            DiagnosticKind::ConstructorPropertyNotAssigned { property } => write!(
                f, "Auto-implemented property '{property}' must be fully assigned before control is returned to the caller"
            ),
            DiagnosticKind::UnassignedThisProperty { name } => write!(
                f, "Use of possibly unassigned auto-implemented property '{name}'"
            ),
            DiagnosticKind::AliasQualifiedNameNotExpression => {
                f.write_str("An alias-qualified name is not an expression.")
            }
            DiagnosticKind::PointerTypeArgument(ty) => {
                write!(f, "The type '{ty}' may not be used as a type argument")
            }
            DiagnosticKind::EventRequiresAddRemove(event) => write!(
                f, "The event '{event}' can only appear on the left hand side of += or -="
            ),
            DiagnosticKind::NestedTypeNotFound { enclosing, name } => write!(
                f, "The type name '{name}' does not exist in the type '{enclosing}'"
            ),
            DiagnosticKind::AnonymousMethodParameterTypesDoNotMatch(target) => write!(
                f, "Cannot convert anonymous method to type '{target}' because the parameter \
                    types do not match the delegate parameter types"
            ),
            DiagnosticKind::AnonymousMethodNotAllPathsReturn(target) => write!(
                f, "Not all code paths return a value in anonymous method of type '{target}'"
            ),
            DiagnosticKind::AnonymousMethodReturnTypeMismatch => f.write_str(
                "Cannot convert anonymous method to intended delegate type because some of the \
                 return types in the block are not implicitly convertible to the delegate return type"
            ),
            DiagnosticKind::ControlLeavesAnonymousMethod => f.write_str(
                "Control cannot leave the body of an anonymous method or lambda expression"
            ),
            DiagnosticKind::LocalBeforeDeclaration(name) => write!(
                f, "Cannot use local variable '{name}' before it is declared"
            ),
            DiagnosticKind::LocalBeforeDeclarationHidesField { name, field } => write!(
                f, "Cannot use local variable '{name}' before it is declared. \
                    The declaration of the local variable hides the field '{field}'."
            ),
            DiagnosticKind::DuplicateNamedAttributeArgument(name) => write!(
                f, "'{name}' duplicate named attribute argument"
            ),
            DiagnosticKind::DuplicateNamedArgument(name) => write!(
                f, "Named argument '{name}' cannot be specified multiple times"
            ),
            DiagnosticKind::RelationalPatternType(ty) => write!(
                f, "Relational patterns may not be used for a value of type '{ty}'."
            ),
            DiagnosticKind::RelationalPatternNaN => f.write_str(
                "Relational patterns may not be used for a floating-point NaN."
            ),
            DiagnosticKind::ImpossiblePattern(ty) => write!(
                f, "An expression of type '{ty}' can never match the provided pattern."
            ),
            DiagnosticKind::InevitablePattern(ty) => write!(
                f, "An expression of type '{ty}' always matches the provided pattern."
            ),
            DiagnosticKind::ConstantPatternMatch => f.write_str(
                "The given expression always matches the provided pattern."
            ),
            DiagnosticKind::ConstantPatternMismatch => f.write_str(
                "The given expression never matches the provided pattern."
            ),
            DiagnosticKind::SwitchArmSubsumed => f.write_str(
                "The pattern is unreachable. It has already been handled by a previous arm of the switch expression or it is impossible to match."
            ),
            DiagnosticKind::DoubleLiteralSuffix { target, suffix } => write!(
                f, "Literal of type double cannot be implicitly converted to type '{target}'; use an '{suffix}' suffix to create a literal of this type"
            ),
            DiagnosticKind::MethodGroupToObject(name) => write!(
                f, "Converting method group '{name}' to non-delegate type 'object'. Did you intend to invoke the method?"
            ),
            DiagnosticKind::InvalidPatternVariable => f.write_str(
                "A variable may not be declared within a 'not' or 'or' pattern."
            ),
            DiagnosticKind::ConstantValueMatch => f.write_str(
                "The given expression always matches the provided constant."
            ),
            DiagnosticKind::StaticPatternType(name) => write!(
                f, "Cannot declare a variable of static type '{name}'"
            ),
            DiagnosticKind::MissingPropertyName => f.write_str(
                "A property subpattern requires a reference to the property or field to be matched"
            ),
            DiagnosticKind::NestedTypeInPropertyPattern { owner, name } => write!(
                f, "'{name}': cannot reference a type through an expression; try '{owner}.{name}' instead"
            ),
            DiagnosticKind::TuplePatternArity { ty, expected, actual } => write!(
                f, "Matching the tuple type '{ty}' requires '{expected}' subpatterns, but '{actual}' subpatterns are present."
            ),
            DiagnosticKind::TuplePatternName { name, position } => write!(
                f, "The name '{name}' does not identify tuple element 'Item{position}'."
            ),
            DiagnosticKind::DeconstructPatternName { name, parameter } => write!(
                f, "The name '{name}' does not match the corresponding 'Deconstruct' parameter '{parameter}'."
            ),
            DiagnosticKind::PositionalIdentifierExpected => f.write_str("Identifier expected"),
            DiagnosticKind::TupleInterfaceElementName => f.write_str(
                "Element names are not permitted when pattern-matching via 'System.Runtime.CompilerServices.ITuple'."
            ),
            DiagnosticKind::VarPatternNamesType => f.write_str(
                "The syntax 'var' for a pattern is not permitted to refer to a type, but 'var' is in scope here."
            ),
            DiagnosticKind::ReadonlyReturnWrite { kind, name } => write!(
                f,
                "Cannot assign to {kind} '{name}' or use it as the right hand side of a ref assignment because it is a readonly variable"
            ),
            DiagnosticKind::VariableUsedLikeType(name) => write!(
                f, "'{name}' is a variable but is used like a type"
            ),
            DiagnosticKind::UnderscoreConstant => f.write_str(
                "The name '_' refers to the constant, not the discard pattern. Use 'var _' to discard the value, or '@_' to refer to a constant by that name."
            ),
            DiagnosticKind::UnderscoreType(name) => write!(
                f, "The name '_' refers to the type '{name}', not the discard pattern. Use '@_' for the type, or 'var _' to discard."
            ),
            DiagnosticKind::OpenTypePattern { from, to, current } => write!(
                f, "An expression of type '{from}' cannot be handled by a pattern of type '{to}' in C# {}. Please use language version 7.1 or greater.",
                current.message_name()
            ),
            DiagnosticKind::MissingPatternType { name, container } => write!(
                f, "The type name '{name}' does not exist in the type '{container}'"
            ),
            DiagnosticKind::OpenConstantPattern { from, to } => write!(
                f, "An expression of type '{from}' cannot be handled by a pattern of type '{to}'. Please use language version '8.0' or greater to match an open type with a constant pattern."
            ),
            DiagnosticKind::NullStringPattern { ty } => write!(
                f, "A string 'null' constant is not supported as a pattern for '{ty}'. Use an empty string instead."
            ),
            DiagnosticKind::MissingCompilerMember { member } => {
                write!(f, "Missing compiler required member '{member}'")
            }
            DiagnosticKind::SwitchMissingCase(pattern) => write!(
                f, "The switch expression does not handle all possible values of its input type (it is not exhaustive). For example, the pattern '{pattern}' is not covered."
            ),
            DiagnosticKind::SwitchMissingEnumValue(pattern) => write!(
                f, "The switch expression does not handle some values of its input type (it is not exhaustive) involving an unnamed enum value. For example, the pattern '{pattern}' is not covered."
            ),
            DiagnosticKind::SwitchMissingNull(pattern) => write!(
                f, "The switch expression does not handle some null inputs (it is not exhaustive). For example, the pattern '{pattern}' is not covered."
            ),
            DiagnosticKind::SwitchGuardedCase(pattern) => write!(
                f, "The switch expression does not handle all possible values of its input type (it is not exhaustive). For example, the pattern '{pattern}' is not covered. However, a pattern with a 'when' clause might successfully match this value."
            ),
            DiagnosticKind::SwitchGuardedNull(pattern) => write!(
                f, "The switch expression does not handle some null inputs (it is not exhaustive). For example, the pattern '{pattern}' is not covered. However, a pattern with a 'when' clause might successfully match this value."
            ),
            DiagnosticKind::MissingCompilerRequiredMember(member) => {
                write!(f, "Missing compiler required member '{member}'")
            }
            DiagnosticKind::InvalidIteratorReturnType { member, ty } => write!(
                f, "The body of '{member}' cannot be an iterator block because '{ty}' is not an iterator interface type"
            ),
            DiagnosticKind::IteratorRequiresAsync { member, ty } => write!(
                f, "Method '{member}' with an iterator block must be 'async' to return '{ty}'"
            ),
            DiagnosticKind::IteratorByRefParameter => f.write_str("Iterators cannot have ref, in or out parameters"),
            DiagnosticKind::IteratorVariableArguments => f.write_str("__arglist is not allowed in the parameter list of iterators"),
            DiagnosticKind::IteratorByRefReturn(member) => write!(
                f, "The body of '{member}' cannot be an iterator block because '{member}' returns by reference"
            ),
            DiagnosticKind::YieldInLambda => {
                f.write_str("The yield statement cannot be used inside an anonymous method or lambda expression")
            }
            DiagnosticKind::ReturnInIterator => f.write_str(
                "Cannot return a value from an iterator. Use the yield return statement to return a value, \
                 or yield break to end the iteration.",
            ),
            DiagnosticKind::YieldInFinally => f.write_str("Cannot yield in the body of a finally clause"),
            DiagnosticKind::YieldInTryWithCatch => {
                f.write_str("Cannot yield a value in the body of a try block with a catch clause")
            }
            DiagnosticKind::YieldInCatch => f.write_str("Cannot yield a value in the body of a catch clause"),
            DiagnosticKind::IteratorPointerParameter => f.write_str("Iterators cannot have pointer type parameters"),
            DiagnosticKind::IteratorStorage(ty) => write!(
                f, "Instance of type '{ty}' cannot be preserved across 'await' or 'yield' boundary."
            ),
            DiagnosticKind::IteratorRefStruct(ty) => write!(
                f, "Instance of type '{ty}' cannot be used inside a nested function, query expression, iterator block or async method"
            ),
            DiagnosticKind::DuplicateMemberInitializer(name) => {
                write!(f, "Duplicate initialization of member '{name}'")
            }
            DiagnosticKind::ReadonlyFieldInitializer { member, type_name } => write!(
                f, "Members of readonly field '{member}' of type '{type_name}' cannot be assigned with an \
                    object initializer because it is of a value type"
            ),
            DiagnosticKind::InvalidInitializerMember(name) => write!(
                f, "Member '{name}' cannot be initialized. It is not a field or property."
            ),
            DiagnosticKind::InvalidEventAssignment(name) => write!(
                f, "The event '{name}' can only appear on the left hand side of += or -="
            ),
            DiagnosticKind::StaticCollectionAdd(method) => write!(
                f, "The best overloaded method match for '{method}' has wrong signature for the initializer element. \
                    The initializable Add must be an accessible instance method."
            ),
            DiagnosticKind::InvalidCollectionArguments(method) => write!(
                f, "The best overloaded Add method '{method}' for the collection initializer has some invalid arguments"
            ),
            DiagnosticKind::ByRefCollectionAdd(method) => write!(
                f, "The best overloaded method match '{method}' for the collection initializer element cannot be used. \
                    Collection initializer 'Add' methods cannot have ref or out parameters."
            ),
            DiagnosticKind::NegativeCastOperand => f.write_str(
                "To cast a negative value, you must enclose the value in parentheses."
            ),
            DiagnosticKind::NativeConstantMayOverflow { value, to } => write!(
                f, "Constant value '{value}' may overflow '{to}' at runtime (use 'unchecked' syntax to override)"
            ),
            DiagnosticKind::NativeOperationMayOverflow(ty) => write!(
                f, "The operation may overflow '{ty}' at runtime (use 'unchecked' syntax to override)"
            ),
            DiagnosticKind::LiftedResultAlwaysNull(ty) => write!(
                f, "The result of the expression is always 'null' of type '{ty}'"
            ),
            DiagnosticKind::OrderingWithNull(ty) => write!(
                f, "Comparing with null of type '{ty}' always produces 'false'"
            ),
            DiagnosticKind::ValueComparedWithNull { result, value_type, null_type } => write!(
                f, "The result of the expression is always '{result}' since a value of type '{value_type}' is never equal to 'null' of type '{null_type}'"
            ),
            DiagnosticKind::MissingSpanPointerConstructor => {
                f.write_str("Missing compiler required member 'System.Span`1..ctor'")
            }
            DiagnosticKind::TypeTestAlwaysTrue(ty) => write!(
                f, "The given expression is always of the provided ('{ty}') type"
            ),
            DiagnosticKind::TypeTestAlwaysFalse(ty) => write!(
                f, "The given expression is never of the provided ('{ty}') type"
            ),
            DiagnosticKind::MissingRangeMember(member) => write!(
                f, "Missing compiler required member '{member}'"
            ),
            DiagnosticKind::AnonymousMethodRangeOperand(target) => write!(
                f, "Cannot convert anonymous method to type '{target}' because it is not a delegate type"
            ),
            DiagnosticKind::NamedImplicitIndex => {
                f.write_str("Invocation of implicit Index Indexer cannot name the argument.")
            }
            DiagnosticKind::NamedImplicitRange => {
                f.write_str("Invocation of implicit Range Indexer cannot name the argument.")
            }
            DiagnosticKind::InvalidAnonymousMember => f.write_str(
                "Invalid anonymous type member declarator. Anonymous type members must be declared \
                 with a member assignment, simple name or member access.",
            ),
            DiagnosticKind::InvalidAnonymousMemberValue(value) => {
                write!(f, "Cannot assign '{value}' to anonymous type property")
            }
            DiagnosticKind::DuplicateAnonymousProperty => f.write_str(
                "An anonymous type cannot have multiple properties with the same name",
            ),
            DiagnosticKind::AnonymousInConstant => {
                f.write_str("Cannot use anonymous type in a constant expression")
            }
            DiagnosticKind::CannotCreateStaticClass(name) => {
                write!(f, "Cannot create an instance of the static class '{name}'")
            }
            DiagnosticKind::TypeParameterConstant { name, ty } => write!(
                f,
                "'{name}' is of type '{ty}'. The type specified in a constant declaration must be sbyte, byte, short, ushort, int, uint, long, ulong, char, float, double, decimal, bool, string, an enum-type, or a reference-type."
            ),
            DiagnosticKind::StaticReturnType(name) => {
                write!(f, "'{name}': static types cannot be used as return types")
            }
            DiagnosticKind::OutputBeforeDeclaration(name) => {
                write!(f, "Cannot use local variable '{name}' before it is declared")
            }
            DiagnosticKind::OutputHidesField { name, field } => write!(
                f, "Cannot use local variable '{name}' before it is declared. \
                    The declaration of the local variable hides the field '{field}'."
            ),
            DiagnosticKind::ImplicitOutputInArgumentList(name) => write!(
                f, "Reference to an implicitly-typed variable '{name}' is not permitted in this location."
            ),
            DiagnosticKind::InvalidNewTarget(ty) => {
                write!(f, "The type '{ty}' may not be used as the target type of new()")
            }
            DiagnosticKind::ExtensionMethodMustBeStatic => f.write_str("Extension method must be static"),
            DiagnosticKind::InvalidExtensionContainer => {
                f.write_str("Extension method must be defined in a non-generic static class")
            }
            DiagnosticKind::NestedExtensionMethod(name) => write!(
                f,
                "Extension methods must be defined in a top level static class; {name} is a nested class"
            ),
            DiagnosticKind::InvalidExtensionReceiver(ty) => write!(
                f,
                "The receiver parameter of an extension cannot be of type '{ty}'"
            ),
            DiagnosticKind::InvalidRefReceiver(name) => write!(
                f,
                "The first parameter of a 'ref' extension method '{name}' must be a value type \
                 or a generic type constrained to struct."
            ),
            DiagnosticKind::InvalidInputReceiver(name) => write!(
                f,
                "The first 'in' or 'ref readonly' parameter of the extension method '{name}' \
                 must be a concrete (non-generic) value type."
            ),
            DiagnosticKind::ReceiverWithDefault => {
                f.write_str("Cannot specify a default value for the 'this' parameter")
            }
            DiagnosticKind::MissingExtensionAttribute => f.write_str(
                "Cannot define a new extension because the compiler required type \
                 'System.Runtime.CompilerServices.ExtensionAttribute' cannot be found. \
                 Are you missing a reference to System.Core.dll?",
            ),
            DiagnosticKind::ExplicitExtensionAttribute => f.write_str(
                "Do not use 'System.Runtime.CompilerServices.ExtensionAttribute'. \
                 Use the 'this' keyword instead.",
            ),
            DiagnosticKind::ExtensionReceiverMismatch { actual, name, method, required } => write!(
                f,
                "'{actual}' does not contain a definition for '{name}' and the best extension method overload '{method}' requires a receiver of type '{required}'"
            ),
            DiagnosticKind::ExtensionDelegateOnValue { method, receiver } => write!(
                f,
                "Extension method '{method}' defined on value type '{receiver}' cannot be used to create delegates"
            ),
            DiagnosticKind::EntryTypeNotFound(name) => {
                write!(f, "Could not find '{name}' specified for Main method")
            }
            DiagnosticKind::InvalidEntryType(name) => write!(
                f,
                "'{name}' specified for Main method must be a non-generic class, record, struct, or interface"
            ),
            DiagnosticKind::NoMainInEntryType(name) => {
                write!(f, "'{name}' does not have a suitable static 'Main' method")
            }
            DiagnosticKind::WrongMainSignature(method) => {
                write!(f, "'{method}' has the wrong signature to be an entry point")
            }
            DiagnosticKind::GenericMain(method) => {
                write!(f, "'{method}': an entry point cannot be generic or in a generic type")
            }
            DiagnosticKind::MissingExternAlias(name) => write!(
                f, "The extern alias '{name}' was not specified in a /reference option"
            ),
            DiagnosticKind::GlobalExternAlias => f.write_str("You cannot redefine the global extern alias"),
            DiagnosticKind::NamespaceUsedLikeType(name) => write!(f, "'{name}' is a namespace but is used like a type"),
            DiagnosticKind::TypeNotReferenced { name, assembly } => write!(
                f, "The type '{name}' is defined in an assembly that is not referenced. You must add a reference to assembly '{assembly}'."
            ),
            DiagnosticKind::TypeInTwoAssemblies { name, first, second } => {
                write!(f, "The type '{name}' exists in both '{first}' and '{second}'")
            }
            DiagnosticKind::CapturedFixedInitializer(name) => {
                write!(f, "Cannot use captured variable '{name}' in a fixed statement initializer")
            }
            DiagnosticKind::AnonymousMethodNeedsSignature(target) => write!(
                f, "Cannot convert anonymous method block without a parameter list to delegate type '{target}' because it has one or more out parameters"
            ),
            DiagnosticKind::UseOfUnassignedOutput { name } => {
                write!(f, "Use of unassigned out parameter '{name}'")
            }
            DiagnosticKind::AnonymousMethodExpressionTree => f.write_str(
                "An anonymous method expression cannot be converted to an expression tree",
            ),
            DiagnosticKind::ExpressionTreeNeedsDelegate(argument) => write!(
                f, "Cannot convert lambda to an expression tree whose type argument '{argument}' is not a delegate type"
            ),
            DiagnosticKind::AmbiguousOperatorMembers { first, second } => write!(
                f, "Operator resolution is ambiguous between the following members: '{first}' and '{second}'"
            ),
            DiagnosticKind::ForEachAnonymousMethod => f.write_str(
                "Foreach cannot operate on a 'anonymous method'. Did you intend to invoke the 'anonymous method'?"
            ),
            DiagnosticKind::StaticTypeArgument(name) => write!(
                f, "'{name}': static types cannot be used as type arguments"
            ),
            DiagnosticKind::StaticArrayElement(name) => write!(
                f, "'{name}': array elements cannot be of static type"
            ),
            DiagnosticKind::StaticParameterType(name) => write!(
                f, "'{name}': static types cannot be used as parameters"
            ),
            DiagnosticKind::StaticConversionTarget(name) => write!(
                f, "Cannot convert to static type '{name}'"
            ),
            DiagnosticKind::DestructorInStaticClass => f.write_str("Static classes cannot contain destructors"),
            DiagnosticKind::IndexerInStaticClass(name) => write!(
                f, "'{name}': cannot declare indexers in a static class"
            ),
            DiagnosticKind::OperatorInStaticClass(name) => write!(
                f, "'{name}': static classes cannot contain user-defined operators"
            ),
            DiagnosticKind::DeriveFromStatic { derived, base } => write!(
                f, "'{derived}': cannot derive from static class '{base}'"
            ),
            DiagnosticKind::ClassBaseAfterInterface(base) => write!(
                f, "Base class '{base}' must come before any interfaces"
            ),
            DiagnosticKind::StaticClassConstraint(name) => write!(
                f, "'{name}': static classes cannot be used as constraints"
            ),
            DiagnosticKind::TypeParameterNamedLikeType(name) => write!(
                f, "Type parameter '{name}' has the same name as the containing type, or method"
            ),
            DiagnosticKind::DuplicateTypeParameter(name) => write!(f, "Duplicate type parameter '{name}'"),
            DiagnosticKind::TypeParameterHidesOuter { name, outer } => write!(
                f, "Type parameter '{name}' has the same name as the type parameter from outer type '{outer}'"
            ),
            DiagnosticKind::InterfacesMayUnify { owner, left, right } => write!(
                f, "'{owner}' cannot implement both '{left}' and '{right}' because they may unify for some type parameter substitutions"
            ),
            DiagnosticKind::DuplicateBaseInterface(name) => write!(
                f, "'{name}' is already listed in interface list"
            ),
            DiagnosticKind::DuplicateExplicitImplementation(member) => write!(
                f, "'{member}' is explicitly implemented more than once."
            ),
            DiagnosticKind::InaccessibleConstraint { constraint, declaration } => write!(
                f, "Inconsistent accessibility: constraint type '{constraint}' is less accessible than '{declaration}'"
            ),
            DiagnosticKind::UnsignedAssemblyConflict(name) => write!(
                f, "An assembly with the same simple name '{name}' has already been imported. Remove one of the references or sign the assemblies."
            ),
            DiagnosticKind::AliasUsedLikeType(name) => write!(f, "'{name}' is a using alias but is used like a type"),
            DiagnosticKind::TypeParameterInAttributeType(name) => {
                write!(f, "'{name}': an attribute type argument cannot use type parameters")
            }
            DiagnosticKind::BufferOutsideStruct => {
                f.write_str("Fixed size buffer fields may only be members of structs")
            }
            DiagnosticKind::DuplicateBufferModifier(modifier) => {
                write!(f, "Duplicate '{modifier}' modifier")
            }
            DiagnosticKind::AbstractBufferField => f.write_str(
                "The modifier 'abstract' is not valid on fields. Try using a property instead."
            ),
            DiagnosticKind::InvalidBufferElement => f.write_str(
                "Fixed size buffer type must be one of the following: bool, byte, short, int, long, char, sbyte, ushort, uint, ulong, float or double"
            ),
            DiagnosticKind::BufferDimensions => f.write_str("A fixed buffer may only have one dimension."),
            DiagnosticKind::NonPositiveBufferLength => {
                f.write_str("Fixed size buffers must have a length greater than zero")
            }
            DiagnosticKind::BufferTooLarge { length, element } => {
                write!(f, "Fixed size buffer of length {length} and type '{element}' is too big")
            }
            DiagnosticKind::UnfixedBuffer => f.write_str(
                "You cannot use fixed size buffers contained in unfixed expressions. Try using the fixed statement."
            ),
            DiagnosticKind::BufferOnValue => f.write_str(
                "Fixed size buffers can only be accessed through locals or fields"
            ),
            DiagnosticKind::PointerIndexCount => f.write_str(
                "A pointer must be indexed by only one value"
            ),
            DiagnosticKind::InvalidPinnableSignature { receiver, method } => write!(
                f, "'{receiver}' does not implement the 'fixed' pattern. '{method}' has the wrong signature."
            ),
            DiagnosticKind::ManagedPinnableElement(element) => write!(
                f, "This takes the address of, gets the size of, or declares a pointer to a managed type ('{element}')"
            ),
            DiagnosticKind::WithReceiverNeedsType => f.write_str(
                "The receiver of a `with` expression must have a non-void type."
            ),
            DiagnosticKind::InvalidWithReceiver(ty) => write!(
                f, "The receiver type '{ty}' is not a valid record type and is not a struct type."
            ),
            DiagnosticKind::InvalidInitializerDeclarator => f.write_str("Invalid initializer member declarator"),
            DiagnosticKind::NestedTypeThroughInstance { name, qualified } => write!(
                f, "'{name}': cannot reference a type through an expression; try '{qualified}' instead"
            ),
            DiagnosticKind::DuplicateInputModifier => f.write_str("A parameter can only have one 'in' modifier"),
            DiagnosticKind::ParamsWithInputModifier => f.write_str("The params parameter cannot be declared as in"),
            DiagnosticKind::ConflictingInputModifiers { first, second } => write!(
                f, " The parameter modifier '{second}' cannot be used with '{first}'"
            ),
            DiagnosticKind::ReadonlyWithoutRef => f.write_str("'readonly' modifier must be specified after 'ref'."),
            DiagnosticKind::ReadonlyVariableWrite { name, member, write } => match (write, member) {
                (WriteUse::Reference, false) => write!(
                    f, "Cannot use variable '{name}' as a ref or out value because it is a readonly variable"
                ),
                (WriteUse::Reference, true) => write!(
                    f, "Members of variable '{name}' cannot be used as a ref or out value because it is a readonly variable"
                ),
                (WriteUse::Assign, _) => {
                    let part = if *member { "a member of " } else { "" };
                    write!(f, "Cannot assign to {part}variable '{name}' or use it as the right hand side of a ref assignment because it is a readonly variable")
                }
                (WriteUse::Return, false) => write!(
                    f, "Cannot return variable '{name}' by writable reference because it is a readonly variable"
                ),
                (WriteUse::Return, true) => write!(
                    f, "Members of variable '{name}' cannot be returned by writable reference because it is a readonly variable"
                ),
            },
            DiagnosticKind::NarrowerRefAssignment { source, target } => write!(
                f, "Cannot ref-assign '{source}' to '{target}' because '{source}' has a narrower escape scope than '{target}'."
            ),
            DiagnosticKind::RefArgumentForInput { index, current } => write!(
                f, "Argument {index} may not be passed with the 'ref' keyword in language version {}. \
                    To pass 'ref' arguments to 'in' parameters, upgrade to language version 12.0 or greater.",
                current.message_name()
            ),
            DiagnosticKind::RefCallEscape { method, parameter, member } => write!(
                f, "Cannot use a {}result of '{method}' in this context because it may expose variables \
                    referenced by parameter '{parameter}' outside of their declaration scope",
                if *member { "member of " } else { "" }
            ),
            DiagnosticKind::ReadonlyResultWrite { subject, member, write } => match (write, member) {
                (WriteUse::Reference, false) => write!(
                    f, "Cannot use {subject} as a ref or out value because it is a readonly variable"
                ),
                (WriteUse::Reference, true) => write!(
                    f, "Members of {subject} cannot be used as a ref or out value because it is a readonly variable"
                ),
                (WriteUse::Assign, _) => {
                    let part = if *member { "a member of " } else { "" };
                    write!(f, "Cannot assign to {part}{subject} or use it as the right hand side of a ref assignment because it is a readonly variable")
                }
                (WriteUse::Return, false) => write!(
                    f, "Cannot return {subject} by writable reference because it is a readonly variable"
                ),
                (WriteUse::Return, true) => write!(
                    f, "Members of {subject} cannot be returned by writable reference because it is a readonly variable"
                ),
            },
            DiagnosticKind::ReadonlyStructField => {
                f.write_str("Instance fields of readonly structs must be readonly.")
            }
            DiagnosticKind::ReadonlyStructSetter { automatic } => f.write_str(if *automatic {
                "Auto-implemented instance properties in readonly structs must be readonly."
            } else {
                "Instance properties in readonly structs cannot have a set accessor."
            }),
            DiagnosticKind::ReadonlyStructEvent => {
                f.write_str("Field-like events are not allowed in readonly structs.")
            }
            DiagnosticKind::ReadonlyThisAssignment => {
                f.write_str("Cannot assign to 'this' because it is read-only")
            }
            DiagnosticKind::ReadonlyMemberWrite { subject, reference } => {
                if *reference {
                    write!(f, "Cannot use '{subject}' as a ref or out value because it is read-only")
                } else {
                    write!(f, "Cannot assign to '{subject}' because it is read-only")
                }
            }
            DiagnosticKind::ReadonlyReceiverCopy(member) => write!(
                f, "Call to non-readonly member '{member}' from a 'readonly' member results in an implicit copy of 'this'."
            ),
            DiagnosticKind::MethodTypeArgumentsInNameof => {
                f.write_str("Type parameters are not allowed on a method group as an argument to 'nameof'.")
            }
            DiagnosticKind::ObsoleteCollectionAdd { member, message, .. } => {
                write!(f, "The best overloaded Add method '{member}' for the collection initializer element is obsolete.")?;
                if let Some(text) = message {
                    write!(f, " {text}")?;
                }
                Ok(())
            }
            DiagnosticKind::CollectionAddNotMethod(kind) => write!(f, "'Add' is {kind} but is used like a method"),
            DiagnosticKind::InvalidCallerParameter(error) => error.fmt(f),
            DiagnosticKind::IneffectiveCallerAttribute(warning) => warning.fmt(f),
            DiagnosticKind::ImportedMethodAsReceiver(method) => write!(f, "'{method}' is a method, which is not valid in the given context"),
            DiagnosticKind::NullQuerySource => f.write_str("Use of null is not valid in this context"),
            DiagnosticKind::DuplicateRangeVariable(name) => write!(f, "The range variable '{name}' has already been declared"),
            DiagnosticKind::RangeVariableConflict(name) => write!(f, "The range variable '{name}' conflicts with a previous declaration of '{name}'"),
            DiagnosticKind::VoidRangeVariable => f.write_str("Cannot assign void to a range variable"),
            DiagnosticKind::MissingSequenceOperation(ty, method) => write!(f, "Could not find an implementation of the query pattern for source type '{ty}'.  '{method}' not found.  Are you missing required assembly references or a using directive for 'System.Linq'?"),
            DiagnosticKind::MissingQueryOperation(ty, method) => write!(f, "Could not find an implementation of the query pattern for source type '{ty}'.  '{method}' not found."),
            DiagnosticKind::InnerNameInOuterKey(name) => write!(f, "The name '{name}' is not in scope on the left side of 'equals'.  Consider swapping the expressions on either side of 'equals'."),
            DiagnosticKind::OuterNameInInnerKey(name) => write!(f, "The name '{name}' is not in scope on the right side of 'equals'.  Consider swapping the expressions on either side of 'equals'."),
            DiagnosticKind::RangeVariableByReference(name) => write!(f, "Cannot pass the range variable '{name}' as an out or ref parameter"),
            DiagnosticKind::QueryKeyInference(clause, method) => write!(f, "The type of one of the expressions in the {clause} clause is incorrect.  Type inference failed in the call to '{method}'."),
            DiagnosticKind::QuerySelectorInference(clause, method) => write!(f, "The type of the expression in the {clause} clause is incorrect.  Type inference failed in the call to '{method}'."),
            DiagnosticKind::QueryCollectionInference(ty, source) => write!(f, "An expression of type '{ty}' is not allowed in a subsequent from clause in a query expression with source type '{source}'.  Type inference failed in the call to 'SelectMany'."),
            DiagnosticKind::ReadOnlyRangeVariable(name) => write!(f, "Range variable '{name}' cannot be assigned to -- it is read only"),
            DiagnosticKind::RangeVariableTypeParameter(name) => write!(f, "The range variable '{name}' cannot have the same name as a method type parameter"),
            DiagnosticKind::AwaitInQuerySelector => f.write_str("The 'await' operator may only be used in a query expression within the first collection expression of the initial 'from' clause or within the collection expression of a 'join' clause"),
            DiagnosticKind::PartialMethod(error) => error.fmt(f),
            DiagnosticKind::IgnoredParameterDefault(name) => write!(f, "The default value specified for parameter '{name}' will have no effect because it applies to a member that is used in contexts that do not allow optional arguments"),
            DiagnosticKind::PartialVarianceMismatch(name) => write!(f, "Partial declarations of '{name}' must have the same type parameter names and variance modifiers in the same order"),
            DiagnosticKind::InvalidVariance(reason) => write!(f, "Invalid variance: {reason}"),
            DiagnosticKind::StaticMemberVariance(reason) => write!(f, "Invalid variance: {reason}"),
            DiagnosticKind::CollectionRequiresInstanceAdd(ty) => write!(
                f, "'{ty}' has no applicable instance method 'Add'. A collection initializer can use an extension method in C# 6 or later."
            ),
            DiagnosticKind::ArrayInitializerRequiresIndexer(ty) => write!(
                f, "An object initializer requires an indexer in this language version. To set an element of '{ty}' here, use C# 8 or later."
            ),
            DiagnosticKind::PartialImplementationDefault(name) => write!(
                f, "The default value for parameter '{name}' has no effect here. Put the default on the defining declaration of the partial method."
            ),
            DiagnosticKind::IgnoredTaskMain { ignored, selected } => write!(
                f, "Method '{ignored}' will not be used as an entry point because a synchronous entry point '{selected}' was found."
            ),
            DiagnosticKind::InvalidGenericBuilder(builder) => write!(
                f, "A generic task-like return type was expected, but the type '{builder}' found in 'AsyncMethodBuilder' attribute was not suitable. It must be an unbound generic type of arity one, and its containing type (if any) must be non-generic."
            ),
            DiagnosticKind::WrongBuilderTask { builder, task, actual } => write!(
                f, "For type '{builder}' to be used as an AsyncMethodBuilder for type '{task}', its Task property should return type '{task}' instead of type '{actual}'."
            ),
            DiagnosticKind::UnexpectedTaskResult { method, task } => write!(
                f, "Since '{method}' is an async method that returns '{task}', a return keyword must not be followed by an object expression"
            ),
            DiagnosticKind::ReturnedTaskInsteadOfResult { task, result } => write!(
                f, "Since this is an async method, the return expression must be of type '{result}' rather than '{task}'"
            ),
            DiagnosticKind::UnexpectedLambdaTaskResult(task) => write!(
                f, "Async lambda expression converted to a '{task}' returning delegate cannot return a value"
            ),
            DiagnosticKind::TupleComparisonArity { left, right } => write!(
                f, "Tuple types used as operands of an == or != operator must have matching cardinalities. But this operator has tuple types of cardinality {left} on the left and {right} on the right."
            ),
            DiagnosticKind::IgnoredTupleComparisonName(name) => write!(
                f, "The tuple element name '{name}' is ignored because a different name or no name is specified on the other side of the tuple == or != operator."
            ),
            DiagnosticKind::SelfAssignment => f.write_str(
                "Assignment made to same variable; did you mean to assign something else?"
            ),
            DiagnosticKind::LambdaReturnTypeMismatch(target) => write!(
                f, "Cannot convert lambda expression to type '{target}' because the return type does not match the delegate return type"
            ),
            DiagnosticKind::LambdaVarReturnType => f.write_str(
                "The contextual keyword 'var' cannot be used as an explicit lambda return type"
            ),
            DiagnosticKind::DuplicateRecordParameterList => f.write_str("Only a single partial type declaration may have a parameter list"),
            DiagnosticKind::RecordParameterUnavailable(parameter) => write!(f, "Cannot use primary constructor parameter '{parameter}' in this context."),
            DiagnosticKind::RecordPositionMismatch { owner, name, expected } => write!(
                f, "Record member '{owner}.{name}' must be a readable instance property or field of type '{expected}' to match positional parameter '{name}'."
            ),
            DiagnosticKind::UnreadRecordParameter { name, .. } => write!(
                f, "Parameter '{name}' is unread. Did you forget to use it to initialize the property with that name?"
            ),
            DiagnosticKind::IgnoredRecordAttributeTarget { target, recognized, generated } => write!(
                f, "'{target}' is {}. Valid attribute locations for this declaration are '{}'. All attributes in this block will be ignored.",
                if *recognized { "not a valid attribute location for this declaration" } else { "not a recognized attribute location" },
                if *generated { "field, property, param" } else { "param" }
            ),
            DiagnosticKind::RecordMemberSealed { member } => write!(
                f, "'{member}' cannot be sealed because containing record is not sealed."
            ),
            DiagnosticKind::RecordMemberAccess { member, private } => write!(
                f, "Record member '{member}' must be {}.", if *private { "private" } else { "protected" }
            ),
            DiagnosticKind::RecordContractNeedsGetter { property } => write!(
                f, "Record equality contract property '{property}' must have a get accessor."
            ),
            DiagnosticKind::ProtectedMemberInSealedRecord { member } => write!(
                f, "'{member}': new protected member declared in sealed type"
            ),
            DiagnosticKind::RecordCopyAccess { constructor } => write!(
                f, "A copy constructor '{constructor}' must be public or protected because the record is not sealed."
            ),
            DiagnosticKind::RecordCopyInitializer => f.write_str(
                "A copy constructor in a record must call a copy constructor of the base, or a parameterless object constructor if the record inherits from object."
            ),
            DiagnosticKind::RecordPointerField { ty } => write!(
                f, "The type '{ty}' may not be used for a field of a record."
            ),
            DiagnosticKind::RecordWithOrdinaryBase => f.write_str("Records may only inherit from object or another record"),
            DiagnosticKind::OrdinaryClassWithRecordBase => f.write_str("Only records may inherit from records."),
            DiagnosticKind::UnexpectedBaseArguments => f.write_str("Unexpected argument list."),
            DiagnosticKind::BaseArgumentsWithoutParameters => f.write_str("Cannot pass arguments to the base type without a parameter list on the type declaration."),
            DiagnosticKind::RecordInitMismatch { member, base_member } => write!(f, "'{member}' must match by init-only of overridden member '{base_member}'"),
            DiagnosticKind::RecordExpectedOverride { member, base, property } => write!(
                f, "'{member}' does not override expected {} from '{base}'.", if *property { "property" } else { "method" }
            ),
            DiagnosticKind::RecordInheritsSealedToString => f.write_str(
                "Inheriting from a record with a sealed 'Object.ToString' is not supported in C# 9.0. Please use language version '10.0' or greater."
            ),
            DiagnosticKind::RecordPrimaryCopyConflict => f.write_str(
                "The primary constructor conflicts with the synthesized copy constructor."
            ),
            DiagnosticKind::FriendAccessDenied(assembly) => write!(
                f, "Friend access was granted by '{assembly}', but the public key of the output assembly ('') does not match that specified by the InternalsVisibleTo attribute in the granting assembly."
            ),
            DiagnosticKind::ReturnOnlyRefAssignment { source, target } => write!(
                f, "Cannot ref-assign '{source}' to '{target}' because '{source}' can only escape the current method through a return statement."
            ),
            DiagnosticKind::ReturnOnlyParameter { name, member } => {
                let subject = if *member { "by reference a member of parameter" } else { "a parameter by reference" };
                write!(f, "Cannot return {subject} '{name}' through a ref parameter; it can only be returned in a return statement")
            }
            DiagnosticKind::TemporaryEscapes => f.write_str(
                "Expression cannot be used in this context because it may indirectly expose variables outside of their declaration scope"
            ),
            DiagnosticKind::WiderRefValue { source, target } => write!(
                f, "Cannot ref-assign '{source}' to '{target}' because '{source}' has a wider value escape scope than '{target}' allowing assignment through '{target}' of values with narrower escape scopes than '{source}'."
            ),
            DiagnosticKind::ArgumentEscapes { method, parameter } => write!(
                f, "This combination of arguments to '{method}' is disallowed because it may expose variables referenced by parameter '{parameter}' outside of their declaration scope"
            ),
            DiagnosticKind::MixedConditionalReference => f.write_str(
                "Both conditional operator values must be ref values or neither may be a ref value"
            ),
            DiagnosticKind::ConditionalReferenceType(ty) => write!(
                f, "The expression must be of type '{ty}' to match the alternative ref value"
            ),
            DiagnosticKind::ConditionalReferenceScope => f.write_str(
                "Branches of a ref conditional operator cannot refer to variables with incompatible declaration scopes"
            ),
            DiagnosticKind::SuspendedConditionalReference => f.write_str(
                "'await' cannot be used in an expression containing a ref conditional operator"
            ),
            DiagnosticKind::DelegateRefMismatch { method, delegate } => write!(
                f, "Ref mismatch between '{method}' and delegate '{delegate}'"
            ),
            DiagnosticKind::AutoPropertyReturnsByRef => f.write_str(
                "Auto-implemented properties cannot return by reference"
            ),
            DiagnosticKind::RefPropertyRequiresGetter => f.write_str(
                "Properties which return by reference must have a get accessor"
            ),
            DiagnosticKind::RefPropertyHasSetter => f.write_str(
                "Properties which return by reference cannot have set accessors"
            ),
            DiagnosticKind::InterfaceReferenceMismatch { type_name, interface_member, member } => write!(
                f, "'{type_name}' does not implement interface member '{interface_member}'. '{member}' cannot implement '{interface_member}' because it does not have matching return by reference."
            ),
            DiagnosticKind::UnmanagedCallersOnlyReference => f.write_str(
                "Cannot use 'ref', 'in', or 'out' in the signature of a method attributed with 'UnmanagedCallersOnly'."
            ),
            DiagnosticKind::ReferenceAcrossAwait(member) => write!(
                f, "A reference returned by a call to '{member}' cannot be preserved across 'await' or 'yield' boundary."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn codes_match_the_reference_compiler() {
        assert_eq!(
            DiagnosticKind::TypeNotFound { name: "Foo".into() }.code(),
            246
        );
        assert_eq!(
            DiagnosticKind::NameNotFound { name: "x".into() }.code(),
            103
        );
        assert_eq!(
            DiagnosticKind::NoImplicitConversion {
                from: "string".into(),
                to: "int".into()
            }
            .code(),
            29
        );
        assert_eq!(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: "virtual".into()
            }
            .code(),
            106
        );
        assert_eq!(
            DiagnosticKind::SealedMemberIsNotOverride {
                member: "C.M()".into()
            }
            .code(),
            238
        );
        assert_eq!(
            DiagnosticKind::ProtectedMemberInStruct {
                member: "S.x".into()
            }
            .code(),
            666
        );
        assert_eq!(DiagnosticKind::ConstantOverflowInCheckedContext.code(), 220);
        assert_eq!(
            DiagnosticKind::TypeNotFound { name: "Foo".into() }.namespace(),
            CodeNamespace::Cs
        );
        assert_eq!(
            DiagnosticKind::ConstantOverflowInCheckedContext.namespace(),
            CodeNamespace::Cs
        );
        assert_eq!(
            DiagnosticKind::MemberNamedLikeType {
                type_name: "C".into()
            }
            .code(),
            542
        );
        assert_eq!(
            DiagnosticKind::StaticConstructorHasParameters {
                constructor: "C.C(int)".into()
            }
            .code(),
            132
        );
        assert_eq!(DiagnosticKind::VoidField.code(), 670);
        assert_eq!(DiagnosticKind::VoidLocal.code(), 1547);
        assert_eq!(DiagnosticKind::SwitchGoverningType.code(), 151);
        assert_eq!(
            DiagnosticKind::FieldInitializerReference {
                member: "C.first".into()
            }
            .code(),
            236
        );
        assert_eq!(DiagnosticKind::ParamsNotLast.code(), 231);
        assert_eq!(DiagnosticKind::ParamsNotArray.code(), 225);
        assert_eq!(
            DiagnosticKind::InconsistentAccessibility {
                position: SignaturePosition::FieldType,
                type_name: "C.Priv".into(),
                member: "C.f".into()
            }
            .code(),
            52
        );
        assert_eq!(
            DiagnosticKind::InconsistentAccessibility {
                position: SignaturePosition::BaseClass,
                type_name: "Base".into(),
                member: "C".into()
            }
            .code(),
            60
        );
        assert_eq!(
            DiagnosticKind::InconsistentAccessibility {
                position: SignaturePosition::ReturnType,
                type_name: "C.Priv".into(),
                member: "C.Get()".into()
            }
            .to_string(),
            "Inconsistent accessibility: return type 'C.Priv' is less accessible than method 'C.Get()'"
        );
        assert_eq!(
            DiagnosticKind::FieldNeverAssigned {
                field: "C.x".into(),
                default: "0".into()
            }
            .code(),
            649
        );
        assert_eq!(
            DiagnosticKind::FieldNeverAssigned {
                field: "C.x".into(),
                default: "null".into()
            }
            .to_string(),
            "Field 'C.x' is never assigned to, and will always have its default value null"
        );
    }

    #[test]
    fn messages_render_their_detail() {
        assert_eq!(
            DiagnosticKind::TypeNotFound {
                name: "Widget".into()
            }
            .to_string(),
            "The type or namespace name 'Widget' could not be found \
             (are you missing a using directive or an assembly reference?)"
        );
        assert_eq!(
            DiagnosticKind::NoImplicitConversion {
                from: "string".into(),
                to: "int".into()
            }
            .to_string(),
            "Cannot implicitly convert type 'string' to 'int'"
        );
        assert_eq!(
            DiagnosticKind::ModifierNotValidForItem {
                modifier: "virtual".into()
            }
            .to_string(),
            "The modifier 'virtual' is not valid for this item"
        );
        assert_eq!(
            DiagnosticKind::ProtectedMemberInStruct {
                member: "S.x".into()
            }
            .to_string(),
            "'S.x': new protected member declared in struct"
        );
        assert_eq!(
            DiagnosticKind::ConstantOverflowInCheckedContext.to_string(),
            "The operation overflows at compile time in checked mode"
        );
    }
}
