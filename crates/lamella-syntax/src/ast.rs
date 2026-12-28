//! The syntax tree the parser builds from the token stream.

use crate::span::Span;
use crate::token::{IntegerSuffix, RealSuffix};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

pub mod query;
pub mod lambda_header;

/// An expression: a [`ExprKind`] together with the source [`Span`] it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    /// What kind of expression this is, with its children.
    pub kind: ExprKind,
    /// The byte range the expression covers in the source.
    pub span: Span,
}

impl Expr {
    /// Creates an expression node of `kind` covering `span`.
    #[must_use]
    pub fn new(kind: ExprKind, span: Span) -> Expr {
        Expr { kind, span }
    }

    /// Creates a simple-name expression that was NOT written verbatim -- the shape every
    /// desugaring wants, since a name a compiler synthesized has no `@` to record.
    #[must_use]
    pub fn name(name: impl Into<Box<str>>, span: Span) -> Expr {
        Expr::new(
            ExprKind::Name {
                name: name.into(),
                verbatim: false,
            },
            span,
        )
    }

    /// This expression's simple-name text WHEN IT MAY BE READ AS A CONTEXTUAL KEYWORD -- `None`
    /// for anything that is not a bare name, and `None` for a verbatim one, which 9.4.2 forces
    /// back to an ordinary identifier.
    ///
    #[must_use]
    pub fn contextual_keyword(&self) -> Option<&str> {
        match &self.kind {
            ExprKind::Name {
                name,
                verbatim: false,
            } => Some(name),
            _ => None,
        }
    }
}

/// One piece of an [`ExprKind::InterpolatedString`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpolationPart {
    /// Literal text, escapes and `{{`/`}}` already decoded. Adjacent literals never occur, so a
    /// piece is always maximal -- which matters because the `String.Concat` overload the binder
    /// picks is chosen by COUNTING the pieces.
    Literal(Box<[u16]>),
    /// A `{ expression [, alignment] [: format] }` hole.
    Hole {
        /// The interpolated expression.
        expression: Box<Expr>,
        /// The alignment after a `,`, as an expression -- csc binds it as a constant one, so
        /// `$"{n,99999999999}"` draws `CS0266`/`CS0150` rather than a lexical complaint.
        alignment: Option<Box<Expr>>,
        /// The format specifier after a `:`, taken literally. Never `Some("")`.
        format: Option<Box<str>>,
    },
}

/// Which position a `ref` operand was written in, for the sake of the diagnostic a BAD operand
/// draws there.
///
///
/// | position | code |
/// |---|---|
/// | `ref int r = ref P;` and `M(ref P)` | `CS0206` |
/// | `r = ref P;` (ref REASSIGNMENT) | `CS1510` |
/// | `return ref P;` | `CS8156` |
///
/// and a `readonly` field in the same three: `CS0192`, `CS0191`, `CS8160`.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefPosition {
    /// A `ref` or `out` argument, or the initializer of a writable reference local.
    Argument,
    /// The initializer of a read-only reference local.
    ReadOnlyInitializer,
    /// A reference initializer on a by-value local declaration.
    ByValueInitializer,
    /// The right-hand side of a ref REASSIGNMENT, `r = ref e` (C# 7.3).
    Reassignment,
    /// `return ref e;`.
    Return,
    /// An explicit `in` argument. Its `out` flag is false, as for `ref`
    /// (ECMA-334 7th ed 12.6.2.1, General).
    InputArgument,
}

/// The kind of an [`Expr`], with any child expressions (ECMA-334 1st ed, 14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    /// A literal value (14.5.1): the lexer decoded it; this carries the result.
    Literal(Literal),
    /// A simple name (14.5.2): a bare identifier, its `@` prefix already removed.
    Name {
        /// The identifier, without the `@` of a verbatim spelling -- `@nameof` is `nameof` here,
        /// because that is the identifier it denotes (9.4.2) and what it must bind to.
        name: Box<str>,
        /// Whether the spelling forces an ordinary name. This records the verbatim prefix
        /// and also protects a formatted spelling of `nameof` from being read as the operator
        /// (ECMA-334 6th ed 11.7.20, Nameof expressions). See [`Expr::contextual_keyword`].
        verbatim: bool,
    },
    /// A predefined type in expression position (14.5.4): the left side of a
    /// static member access such as `int.Parse`. Binding rejects it anywhere a
    /// value, rather than a type name, is required.
    PredefinedType(PredefinedType),
    /// A CONSTRUCTED GENERIC TYPE in expression position: the left side of a static member
    /// access such as `Box<int>.Count`.
    ///
    /// It is its own node rather than an `Invocation` with no arguments because the `<` here is
    /// ambiguous with a comparison and only the FOLLOWING token resolves it. The parser commits to
    /// this reading when a `.` follows the closing `>`, which is one of the followers the
    /// disambiguation rule names; `a < b > .c` is not a legal comparison, so nothing is taken away
    /// from the operator parser by claiming it.
    ConstructedType {
        /// The type's name -- a simple name, or a member-access chain for a qualified one.
        name: Box<Expr>,
        /// The type arguments between the angle brackets. Never empty: `Box<>` is not a
        /// type-argument list and the parser does not commit to one.
        type_arguments: Vec<TypeRef>,
    },
    /// The `this` access (14.5.7).
    This,
    /// A `base` access (14.5.8): valid only as `base.member` or `base[args]`.
    Base,
    /// A parenthesized expression (14.5.3): the parentheses group, they are not
    /// part of the value, so the inner expression is kept directly.
    Parenthesized(Box<Expr>),
    /// A member access `receiver.name` (14.5.4).
    MemberAccess {
        /// The expression whose member is named.
        receiver: Box<Expr>,
        /// The accessed member's name.
        name: Identifier,
    },
    /// A NULL-CONDITIONAL ACCESS `receiver?.name`, `receiver?[index]` and everything chained
    /// after it (C# 6.0): the receiver is evaluated once, and the whole of `access` is skipped
    /// when it is null.
    ///
    /// **`access` IS THE WHOLE REMAINING CHAIN, NOT THE ONE MEMBER, AND THAT IS THE SEMANTICS
    /// RATHER THAN A CONVENIENCE.** `a?.B.C.D` evaluates NONE of `B`, `C` or `D` when `a` is null
    /// -- measured: a receiver-null `nul?.Inner.Val` touches neither property, where a per-member
    /// reading would evaluate `.Inner` on null and throw. So the parser hands the rest of the
    /// postfix chain to this node rather than wrapping this node in it.
    ///
    /// `access` is rooted at a [`ExprKind::ConditionalReceiver`] standing for the tested value.
    ConditionalAccess {
        /// The expression tested for null, evaluated exactly once.
        receiver: Box<Expr>,
        /// The chain applied when it is not null, rooted at [`ExprKind::ConditionalReceiver`].
        access: Box<Expr>,
    },
    /// The placeholder at the root of a [`ExprKind::ConditionalAccess`]'s `access`: the receiver's
    /// value, already tested and already unwrapped. It never appears anywhere else, and binding
    /// one outside a conditional access is a compiler defect rather than a source error.
    ConditionalReceiver,
    /// An invocation `receiver(arguments)` (14.5.5).
    Invocation {
        /// The expression being invoked.
        receiver: Box<Expr>,
        /// The explicit type arguments at this call site -- the `int` of `Identity<int>(x)` --
        /// empty for an ordinary call and for one whose arguments are inferred.
        ///
        /// These belong to the CALL SITE, not to the method: `Identity<int>(a)` and
        /// `Identity<string>(b)` are two sites over one declaration, and each emits its own
        /// `MethodSpec`. A site that loses them still binds -- to the OPEN method, with `!!0`
        /// unsubstituted -- so dropping this field is silent rather than a compile error.
        type_arguments: Vec<TypeRef>,
        /// The arguments, in SOURCE order -- which is not necessarily parameter order once
        /// any of them is named (C# 4.0). The binder does the mapping; the tree keeps what was
        /// written.
        arguments: Vec<Argument>,
    },
    /// A TUPLE expression -- `(1, "x")`, `(a: 1, b: 2)` (C# 7.0).
    ///
    /// **AT LEAST TWO ELEMENTS, WHICH IS WHAT KEEPS THIS APART FROM A PARENTHESIZED EXPRESSION.**
    /// `(e)` is `e` in brackets and has no tuple in it; the comma is the whole difference, and the
    /// parser decides on exactly that.
    Tuple {
        /// The elements, in source order; at least two.
        elements: Vec<TupleElementExpr>,
    },
    /// A DECONSTRUCTION -- `(a, b) = t`, `(int a, int b) = t`, `var (a, b) = t` (C# 7.0).
    ///
    ///
    /// **`var (...)` IS NOT A DISTRIBUTED TYPE, IT IS A DESIGNATION**, and that is why the
    /// parser normalizes it away: under it, `(b, a)` with an `a` already in scope is `CS0128`
    /// rather than an assignment to that `a` (measured). Every leaf under a `var` is a
    /// declaration, so recording one at each leaf loses nothing and gives the binder one rule.
    ///
    Deconstruction {
        /// The `var` of a `var (a, b)` designation, when the form was written that way. `None`
        /// for `(a, b) = t` and `(int a, int b) = t`, which carry their types at the leaves.
        var_span: Option<Span>,
        /// The targets, in source order; at least two.
        targets: Vec<DeconstructionTarget>,
        /// The value being deconstructed.
        value: Box<Expr>,
    },
    /// An element access `receiver[arguments]` (14.5.6).
    ElementAccess {
        /// The expression being indexed.
        receiver: Box<Expr>,
        /// The index arguments, in source order. An indexer takes named arguments exactly as
        /// a method does (measured: `c[b: 1, a: 43]`).
        arguments: Vec<Argument>,
    },
    /// A prefix unary operation, including pre-increment and pre-decrement (14.6).
    Unary {
        /// The operator applied.
        operator: UnaryOperator,
        /// The operand it applies to.
        operand: Box<Expr>,
    },
    /// An `await` expression `await unary-expression` (ECMA-334 5th ed, 12.8.8).
    ///
    Await(Box<Expr>),
    /// A `ref`/`out` argument (17.5.1): the address of a variable, passed to a byref
    /// parameter. `out` additionally means the callee assigns the variable.
    ///
    /// **AND THE `ref` OF `return ref e;` (C# 7.0), WHICH IS THE SAME NODE BECAUSE IT DENOTES THE
    /// SAME THING**: the address of a variable rather than its value. The two positions consume it
    /// identically -- the binder produces one `BoundExprKind::Ref` for both, and the emitter takes
    /// an address for both through one function -- so a second variant would be two spellings of
    /// one meaning, and the second one is where a case gets forgotten. What differs is the
    /// DIAGNOSTIC each position reports, and the position decides it rather than the node:
    /// a `ref` return in a by-value method is `CS8149`, which no argument can be.
    ///
    /// `out` is always `false` in the return position -- `return out e;` is not a form.
    RefArgument {
        /// `true` for `out`, `false` for `ref`.
        out: bool,
        /// Which of the four positions this `ref` was written in. The node is the same in all
        /// four; the DIAGNOSTIC for a bad operand is not, and only the parser knows which site it
        /// is. See [`RefPosition`].
        position: RefPosition,
        /// The variable whose address is passed.
        operand: Box<Expr>,
    },
    /// A postfix `++` or `--` (14.5.9).
    PostfixUnary {
        /// Whether the operator increments or decrements.
        operator: PostfixOperator,
        /// The operand it applies to.
        operand: Box<Expr>,
    },
    /// A binary operation (14.7 through 14.12).
    Binary {
        /// The operator applied.
        operator: BinaryOperator,
        /// The left operand.
        left: Box<Expr>,
        /// The right operand.
        right: Box<Expr>,
    },
    /// A null-coalescing `left ?? right` (C# 2.0; ECMA-334 4th ed 14.13): `left` when it is not
    /// null, otherwise `right`.
    ///
    /// **ITS OWN VARIANT RATHER THAN A [`BinaryOperator`], BECAUSE IT IS NOT AN OPERATOR ON
    /// VALUES.** It short-circuits, it is not overloadable (14.13 says so outright), it is the one
    /// RIGHT-associative binary spelling in the language, and its result type comes from a
    /// conversion between the two operand types rather than from a promotion. A variant on the
    /// operator enum would have carried none of that and would have inherited the overload lookup
    /// every other member of that enum gets.
    NullCoalescing {
        /// The left operand -- the value used when it is not null.
        left: Box<Expr>,
        /// The right operand -- evaluated only when the left one is null.
        right: Box<Expr>,
    },
    /// A THROW EXPRESSION, `throw e` in expression position (C# 7.0).
    ///
    Throw(Box<Expr>),
    /// A LAMBDA EXPRESSION (C# 3.0): `x => x + 1`, `(a, b) => a * b`, `() => 0`,
    /// `(int x) => x`, `x => { return x; }`.
    ///
    /// **IT HAS NO TYPE OF ITS OWN AND THAT IS THE WHOLE DIFFICULTY.** A lambda is converted to a
    /// DELEGATE type supplied by its context (14.5.11), and until that context is known neither its
    /// parameter types nor its return type exist -- so the parser records the shape and nothing
    /// else, and the binder types it against the target. An IMPLICITLY typed parameter list
    /// (`x => ...`) carries a `TypeRef` only when the source wrote one.
    Lambda {
        /// The parameters as written. A parameter whose type the source omitted has `ty: None`,
        /// and the binder fills it from the target delegate's signature.
        ///
        /// **ALL OR NONE (14.5.11).** C# does not permit a parameter list that mixes explicit
        /// and implicit types, and the check belongs to the binder rather than here: the parser's
        /// answer is what was written.
        parameters: Vec<LambdaParameter>,
        /// The body: an expression (`x => x + 1`) or a block (`x => { return x + 1; }`).
        body: Box<LambdaBody>,
        /// Whether the list was written parenthesized. `x => ...` and `(x) => ...` are the same
        /// lambda; the flag exists because a diagnostic about the list points at different spans.
        parenthesized: bool,
        /// Whether `async` was written before the parameters (C# 5.0), so the body may `await` and the
        /// delegate returns `void`, `Task` or `Task<T>` (ECMA-334 7th ed 12.19.1, General, and
        /// 10.7.1, General).
        is_async: bool,
        /// The `=>`. An error about the lambda as a whole, such as a delegate it does not fit, is
        /// reported here.
        arrow: Span,
        /// The parameters at these positions have slots but introduce no names
        /// (C# 9.0 proposal, Lambda discard parameters).
        discard_parameters: Box<[usize]>,
        /// The part of the header that precedes the parameter list.
        header: lambda_header::LambdaHeader,
    },
    /// An anonymous method (ECMA-334 4th ed 14.5.15, Anonymous methods).
    AnonymousMethod {
        /// The written signature. An omitted signature differs from an empty parameter list
        /// (ECMA-334 4th ed 14.5.15.1, Anonymous method signatures).
        parameters: Option<Vec<Parameter>>,
        /// The method's block.
        body: Box<Stmt>,
    },
    /// A conditional `condition ? when_true : when_false` (14.13).
    Conditional {
        /// The condition tested.
        condition: Box<Expr>,
        /// The value when the condition is true.
        when_true: Box<Expr>,
        /// The value when the condition is false.
        when_false: Box<Expr>,
    },
    /// An assignment, simple or compound (14.14).
    Assignment {
        /// Which assignment operator was used.
        operator: AssignmentOperator,
        /// The assignment target.
        target: Box<Expr>,
        /// The value assigned.
        value: Box<Expr>,
    },
    /// An INTERPOLATED STRING (C# 6.0): `$"a{b}c"` and its verbatim form, as literal pieces and
    /// holes. The scanner already decoded the escapes and split the holes out; what survives to
    /// here is the SHAPE, because the shape is what decides the lowering and the binder is the
    /// first thing that knows the holes' types.
    InterpolatedString(Vec<InterpolationPart>),
    /// A `typeof` expression (14.5.11): `typeof ( type )`.
    TypeOf(TypeRef),
    /// A `sizeof` expression (unsafe, III.4.25): `sizeof ( type )`. Its value is the type's
    /// byte size; for a struct it is the `sizeof` opcode over the shared layout.
    SizeOf(TypeRef),
    /// A `default` expression (C# 2.0): `default ( type )` -- the type's default value. `null` for
    /// a reference type, zero for a numeric, and the all-zero value for a struct.
    ///
    /// **It is the only way to write the zero of a TYPE PARAMETER**, whose default is not
    /// spellable otherwise: `T` may be closed over a reference type (where the answer is `null`)
    /// or a value type (where it is not), so no literal covers both and the choice has to be made
    /// where `T` is known.
    ///
    /// `None` is the `default` LITERAL (C# 7.1), which names no type and takes the one its context
    /// converts it to: `x = default;`, `return default;`. An `Option` rather than a second
    /// `ExprKind`, for the reason [`ExprKind::ObjectCreation`]'s `target` is one: every reader of
    /// this variant is a compile error until it says what the literal means there, where a new
    /// variant would fall silently into each pass's `_ =>` arm.
    DefaultValue(Option<TypeRef>),
    /// A `stackalloc` expression (unsafe): `stackalloc T [ count ]`. Allocates
    /// `count * sizeof(T)` bytes on the call stack and yields a `T*` to the start.
    StackAlloc {
        /// The element type; `None` for `stackalloc[] { ... }` (C# 7.3), which infers it from the
        /// initializer.
        element: Option<TypeRef>,
        /// The element count; `None` when the brackets are empty and the initializer counts.
        count: Option<Box<Expr>>,
        /// The `{ ... }` initializer (C# 7.3), when one is written.
        initializer: Option<Vec<Expr>>,
    },
    /// A pointer indirection (unsafe): the prefix `* operand`, reading or writing the value
    /// the pointer addresses (its element type). An lvalue when assigned.
    Dereference(Box<Expr>),
    /// The address-of operator (unsafe, 18.5.4): the prefix `& operand`, yielding a `T*` to a
    /// fixed variable (a local, value parameter, field, or array element). The inverse of
    /// [`Dereference`].
    AddressOf(Box<Expr>),
    /// A `checked ( expression )` (14.5.12), forcing overflow checking on.
    Checked(Box<Expr>),
    /// An `unchecked ( expression )` (14.5.12), forcing overflow checking off.
    Unchecked(Box<Expr>),
    /// A `__makeref ( variable )`: csc's typed-reference constructor (parsed only under
    /// [`crate::lexer::LexOptions::typedref`]). The operand is a variable; the result is a
    /// `System.TypedReference` pairing its address with its static type. Lowers to `mkrefany`.
    MakeRef(Box<Expr>),
    /// A `__reftype ( reference )`: the runtime `System.Type` of a typed reference. Lowers to
    /// `refanytype` followed by `Type.GetTypeFromHandle`.
    RefType(Box<Expr>),
    /// A `__refvalue ( reference , type )`: the referent of a typed reference, viewed as `type`
    /// and usable as an lvalue. Lowers to `refanyval <type>` (then a load, or a store when it is
    /// an assignment target).
    RefValue {
        /// The typed-reference operand.
        reference: Box<Expr>,
        /// The asserted referent type.
        target: TypeRef,
    },
    /// A bare `__arglist` inside a vararg member's body (parsed only under
    /// [`crate::lexer::LexOptions::typedref`]): the handle to the current method's variable
    /// arguments, of type `System.RuntimeArgumentHandle`. Lowers to the `arglist` opcode.
    /// Outside a vararg member it is CS0190.
    ArgListHandle,
    /// An `__arglist ( argument, ... )` at a call site: the variable arguments passed past a
    /// vararg member's fixed parameters. Legal only as the final argument of a call or object
    /// creation whose target is a vararg member (CS0226 elsewhere); the argument types ride in
    /// the call-site signature after the sentinel.
    ArgListCall(Vec<Argument>),
    /// An `is` or `as` test (14.9.9, 14.9.10): the operand against a PATTERN, or -- for `as` --
    /// against a type.
    ///
    /// **AN `as` CARRIES ONLY [`Pattern::Type`], AND THE BINDER SAYS SO RATHER THAN TRUSTING THE
    /// PARSER.** `x as 3` is not a form and the parser never builds one; an invariant kept by
    /// construction alone is one refactor from being false, and the pass that would then read a
    /// constant as a conversion target is the emitter.
    TypeTest {
        /// Whether this is `is` or `as`.
        operation: TypeTestOperation,
        /// The expression being tested or converted.
        operand: Box<Expr>,
        /// What it is tested against.
        target: Pattern,
    },
    /// A VARIABLE DECLARED INSIDE AN EXPRESSION (C# 7.0): the `int a` of `M(out int a)` and the
    /// `var a` of `M(out var a)`.
    ///
    ///
    /// **`var` IS NOT RESOLVED HERE AND CANNOT BE.** An implicitly typed out variable takes its
    /// type from the parameter of the overload that is SELECTED, so the type is known only after
    /// overload resolution -- which is why the type rides as written and the binder fills it in.
    DeclarationExpression {
        /// The declared type as written, or the contextual `var` for an inferred one.
        ty: TypeRef,
        /// The variable's name.
        name: Box<str>,
        /// Where the variable's name is written, which is where a diagnostic about the
        /// declaration points.
        name_span: Span,
    },
    /// A SWITCH EXPRESSION, `governing switch { pattern => value, ... }` (C# 8.0).
    ///
    ///
    /// **THE GOVERNING EXPRESSION IS EVALUATED ONCE**, which the emitter guarantees with a spill:
    /// `M() switch { 1 => .., _ => .. }` calls `M` once however many arms test it.
    SwitchExpression {
        /// The value being matched.
        governing: Box<Expr>,
        /// The `switch` keyword's own span.
        ///
        keyword: Span,
        /// The arms, in source order. Order is semantic: the first arm whose pattern matches and
        /// whose guard holds is the one that runs.
        arms: Vec<SwitchArm>,
    },
    /// A cast `( type ) operand` (14.6.6).
    Cast {
        /// The type cast to.
        target: TypeRef,
        /// The expression being cast.
        operand: Box<Expr>,
    },
    /// An object (or delegate) creation `new type ( arguments )` (14.5.10.1).
    ObjectCreation {
        /// The type being created (a non-array type), or `None` for a TARGET-TYPED `new()`
        /// (C# 9.0), which takes the type the context is converting it to.
        ///
        /// **AN `Option` RATHER THAN A SECOND `ExprKind`, AND THAT CHOICE IS THE SAFETY.** A new
        /// variant is invisible to a `_ => {}` arm, and every pass over this tree has one; a field
        /// that changed TYPE is a compile error at each of the 35 places that read it. The two
        /// forms are one construct with one emission -- once the target is known there is nothing
        /// left that distinguishes them -- so a variant would also have to be collapsed again
        /// immediately.
        ///
        /// **`None` NEVER REACHES THE EMITTER.** The binder resolves it against the target type or
        /// refuses it by name (`CS8754`), so `lamella-assemble` sees a resolved creation either
        /// way and its arms may assume a type.
        target: Option<TypeRef>,
        /// The constructor arguments, in source order.
        arguments: Vec<Argument>,
        /// The object or collection initializer `{ ... }` that follows (C# 3.0), if written.
        ///
        initializer: Option<Initializer>,
    },
    /// An array creation `new element[lengths] extra-ranks` (14.5.10.2), or
    /// `new[commas] { ... }` (C# 3). Empty `lengths` are inferred from the initializer.
    ArrayCreation {
        /// The written non-array element type; `None` for an implicitly typed array.
        element: Option<TypeRef>,
        /// The size expressions of the first dimension; empty if unsized.
        lengths: Vec<Expr>,
        /// The rank of the first dimension.
        rank: u32,
        /// Trailing jagged rank-specifiers, outermost first.
        extra_ranks: Vec<u32>,
        /// The `{ ... }` initializer, if present.
        initializer: Option<Box<Expr>>,
    },
    /// An array initializer `{ e, ... }` (14.5.10.2). Grammatically valid only as a
    /// variable initializer or array-creation initializer; the binder enforces
    /// that. Elements may themselves be array initializers (nested).
    ArrayInitializer(Vec<Expr>),
    /// A placeholder for an expression that could not be parsed. It is emitted
    /// with a diagnostic so the parser can keep building a tree for the rest.
    Error,
    /// An index counted from the end (C# 8.0 proposal, Ranges, System.Index).
    IndexFromEnd {
        /// The caret alone.
        operator: Span,
        /// The expression that supplies the distance from the end.
        operand: Box<Expr>,
    },
    /// A range with two independently optional endpoints
    /// (C# 8.0 proposal, Ranges, System.Range).
    Range {
        /// The pair of dots.
        operator: Span,
        /// The inclusive start, when written.
        start: Option<Box<Expr>>,
        /// The exclusive end, when written.
        end: Option<Box<Expr>>,
    },
    /// The members of an anonymous object in source order
    /// (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions).
    AnonymousObject(Vec<AnonymousMember>),
    /// Keep the receiver until the binder can distinguish its type
    /// (C# 9.0 proposal, Records, `with` expression).
    With {
        /// The expression to copy.
        receiver: Box<Expr>,
        /// The location of the contextual keyword.
        keyword: Span,
        /// The replacements in source order.
        initializers: Vec<WithInitializer>,
    },
    /// A query retains its source locations alongside the generated calls
    /// (C# 3.0 spec 7.15.2, Query expression translation).
    Query(Box<query::QueryExpansion>),
}

/// Whether an identifier can denote a discard. In C# 7 through 7.3 the
/// comparison uses the decoded name without formatting characters (ECMA-334
/// 7th ed 6.4.3, Identifiers, and 9.2.9.1, Discards). At other levels only
/// the literal underscore qualifies, including for the version diagnostic.
/// Its token spans one byte. A prefix, escape or formatting character adds
/// at least one byte to that span.
#[must_use]
pub fn is_discard_identifier(name: &str, span: Span, version: crate::version::LanguageVersion) -> bool {
    use crate::version::LanguageVersion::{CSharp7, CSharp8};
    name == "_" && (span.len() == 1 || (CSharp7..CSharp8).contains(&version))
}

/// A PATTERN (ECMA-334 12.x): what the right side of an `is` names, and what a switch arm matches.
///
///
/// **THE SAME TOKENS MEAN DIFFERENT PATTERNS AFTER `is` THAN IN A SWITCH ARM, AND THAT IS THE
/// LANGUAGE'S RULE RATHER THAN A PARSER CONVENIENCE.** `x is T` has been a type test since C# 1.0,
/// so a bare or dotted NAME after `is` stays [`Pattern::Type`]; in a switch arm there is no such
/// legacy and the same name is a [`Pattern::Constant`] -- which is what an enum-member arm
/// (`E.B => ...`) is, and 387 of the 949 corpus arms are exactly that. One parse function decides
/// both from a position parameter, so the two readings cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    /// `x is T`, and every `x as T`.
    Type(TypeRef),
    /// A CONSTANT pattern: `null`, `3`, `'c'`, `"a"`, `true`, and -- in a switch arm -- a named
    /// constant such as `E.B`.
    ///
    /// The expression rides as written because a pattern's constant is a CONSTANT EXPRESSION,
    /// which the parser cannot fold: `E.B` is a member access until a model resolves it.
    Constant(Box<Expr>),
    /// `_` -- a DISCARD pattern, which matches anything and binds nothing.
    ///
    Discard(Span),
    /// `x is T t` -- a DECLARATION PATTERN (C# 7.0): the type test, and a variable holding the
    /// converted value on the branch where it succeeded.
    ///
    ///
    /// `as` never carries one: `x as T t` is not a form, and the parser offers the designator
    /// only after `is`.
    Declaration {
        /// The type tested against, and the declared variable's type.
        ty: TypeRef,
        /// The variable's name.
        name: Box<str>,
        /// The name's own span, for the redeclaration diagnostics.
        span: Span,
    },
    /// A pattern with an operator or component patterns.
    Composite(Box<CompositePattern>),
}

/// The whole pattern span includes any designation after its last delimiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositePattern {
    /// The extent of the test in the source.
    pub span: Span,
    /// The individual operators and their operands.
    pub form: PatternForm,
}

/// A delimited group keeps its own extent so that a diagnostic can refer
/// to an empty group or its opening token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternClause<T> {
    /// Both delimiters and everything between them.
    pub span: Span,
    /// The components in source order.
    pub elements: Vec<T>,
}

/// The name before a colon in a positional or property pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternMember {
    /// The names along a path such as `A.B`, each with its own span.
    pub path: Vec<Identifier>,
    /// The colon between the path and the test.
    pub colon: Span,
}

/// One subpattern of a positional or property clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternElement {
    /// The optional name and colon before the subpattern.
    pub member: Option<PatternMember>,
    /// The test for this component.
    pub pattern: Pattern,
}

/// A designation keeps names separate from discards, including inside
/// a parenthesized designation (C# 8.0 proposal, Recursive Pattern Matching,
/// Var Pattern).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternDesignation {
    /// A variable and the location of its declaration.
    Name(Identifier),
    /// The location of a discard.
    Discard(Span),
    /// The designations for the individual components.
    Tuple(PatternClause<PatternDesignation>),
}

/// The binary operators that combine patterns (C# 9.0 proposal,
/// Pattern-matching changes for C# 9.0, Pattern Combinators).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternConnective {
    /// Both tests must succeed.
    And,
    /// Either test can succeed.
    Or,
}

/// The recursive syntax shared by type tests, case labels and switch arms
/// (C# 8.0 proposal, Recursive Pattern Matching, Patterns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternForm {
    /// A comparison with the value of a constant expression.
    Relational {
        /// The comparison operator.
        operator: BinaryOperator,
        /// The location of the operator.
        at: Span,
        /// The expression on the right.
        value: Box<Expr>,
    },
    /// Parentheses around one pattern.
    Parenthesized(Pattern),
    /// The `not` operator and the test it negates.
    Not(Span, Pattern),
    /// A pair of patterns joined by `and` or `or`.
    Logical {
        /// The first test.
        left: Pattern,
        /// The operation joining the two tests.
        connective: PatternConnective,
        /// The location of the operator.
        at: Span,
        /// The second test.
        right: Pattern,
    },
    /// The `var` token and its designation.
    Var(Span, PatternDesignation),
    /// The two clauses are independent. An empty clause still has delimiters.
    Recursive {
        /// The type before the first clause, if present.
        ty: Option<TypeRef>,
        /// The patterns between parentheses.
        positional: Option<PatternClause<PatternElement>>,
        /// The patterns between braces.
        properties: Option<PatternClause<PatternElement>>,
        /// The name or discard after the last clause.
        designation: Option<PatternDesignation>,
    },
    /// A bracketed list and its optional designation (C# 11.0 proposal,
    /// List patterns, Detailed design).
    List(PatternClause<Pattern>, Option<PatternDesignation>),
    /// The two dots and the optional pattern that tests the slice.
    Slice(Span, Option<Pattern>),
    /// A declaration pattern whose designation discards the value
    /// (ECMA-334 7th ed 11.2.2, Declaration pattern).
    TypedDiscard(TypeRef),
}

/// One arm of a [`ExprKind::SwitchExpression`]: `pattern when guard => value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchArm {
    /// The pattern the governing value is matched against.
    pub pattern: Pattern,
    /// The `when` guard, if written. A guarded arm is not a catch-all however wide its pattern is
    /// -- which is why exhaustiveness has to look at both.
    pub guard: Option<Expr>,
    /// The value the arm yields.
    pub value: Expr,
}

/// Whether a [`ExprKind::TypeTest`] is an `is` or an `as` (14.9.9, 14.9.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeTestOperation {
    /// `is`: tests whether the operand is of the type, yielding a `bool`.
    Is,
    /// `as`: converts to the type or yields `null`, never throwing.
    As,
}

/// A reference to a type (ECMA-334 1st ed, clause 11): a predefined type, a
/// (possibly qualified) type name, or an array of one of those. Pointer types
/// (unsafe code) are deferred with the rest of unsafe support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeRef {
    /// What the type is, with any element type.
    pub kind: TypeRefKind,
    /// The byte range the type covers in the source.
    pub span: Span,
    /// Whether the first part must be read as an ordinary name. The parser records
    /// a verbatim prefix here. It also records formatting characters when removing
    /// them would turn a type name into a contextual keyword (ECMA-334 5th ed
    /// 7.4.4, Keywords). The binder can then look up a type named `var` without
    /// inferring a type if the lookup fails.
    pub verbatim_name: bool,
}

impl TypeRef {
    /// Creates a type reference of `kind` covering `span`, whose name was not written verbatim.
    #[must_use]
    pub fn new(kind: TypeRefKind, span: Span) -> TypeRef {
        TypeRef {
            kind,
            span,
            verbatim_name: false,
        }
    }

    /// Records the first name part's spelling for [`TypeRef::verbatim_name`].
    #[must_use]
    pub fn with_verbatim_name(mut self, verbatim: bool) -> TypeRef {
        self.verbatim_name = verbatim;
        self
    }
}

/// The name part that stands for a NAMESPACE ALIAS QUALIFIER (C# 2.0): `alias::` before the first
/// real part of `alias::N.T`. `global::System.String` is the parts `global::`, `System`,
/// `String`; `IO::File` is `IO::`, `File`.
///
/// **IT IS A PART OF THE NAME, SO IT TRAVELS WITH THE NAME.** A qualified name reaches a type
/// argument, an attribute, a `using` directive and a member access, and in each the qualifier has
/// to arrive where the name is resolved. No identifier can contain `::`, so the part cannot be
/// mistaken for one the source wrote; [`alias_qualifier`] reads it back.
#[must_use]
pub fn alias_qualifier_part(alias: &str) -> Box<str> {
    let mut part = String::from(alias);
    part.push_str("::");
    part.into()
}

/// Through C# 7.3 the qualifier selects the global namespace if the left
/// identifier spells `global` after removing the `@` prefix and formatting
/// characters. From C# 8 we mark either spelling as `@global::` so the
/// binder looks up the declared alias named `global`.
///
/// Each language version uses the following identifier and alias rules.
/// - ECMA-334 4th ed 9.4.2, Identifiers, and 16.7, Qualified alias member.
/// - C# 3.0 spec, 2.4.2, Identifiers, and 9.7, Namespace alias qualifiers.
/// - C# 4.0 spec, 2.4.2, Identifiers, and 9.7, Namespace alias qualifiers.
/// - ECMA-334 5th ed 7.4.3, Identifiers, and 14.8, Qualified alias member.
/// - ECMA-334 6th ed 6.4.3, Identifiers, and 13.8, Qualified alias member.
/// - ECMA-334 7th ed 6.4.3, Identifiers, and 14.8, Qualified alias member.
pub(crate) fn parsed_alias_qualifier_part(
    alias: &str,
    verbatim_or_formatted: bool,
    version: crate::version::LanguageVersion,
) -> Box<str> {
    if verbatim_or_formatted && alias == "global" && version >= crate::version::LanguageVersion::CSharp8 {
        alias_qualifier_part("@global")
    } else {
        alias_qualifier_part(alias)
    }
}

/// The alias a name part qualifies by, when the part is an [`alias_qualifier_part`]: `global` for
/// `global::`.
#[must_use]
pub fn alias_qualifier(part: &str) -> Option<&str> {
    part.strip_suffix("::")
}

/// The kind of a [`TypeRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeRefKind {
    /// A TUPLE type -- `(int, string)`, `(int x, string y)` (C# 7.0).
    ///
    /// **A TUPLE TYPE IS SYNTAX FOR AN INSTANTIATION AND NOT A TYPE OF ITS OWN.** `(int, string)`
    /// IS `System.ValueTuple<int, string>`; the two are the same type, convert to one another
    /// without conversion, and share every member. That is why this variant exists only in the
    /// SYNTAX tree and has no counterpart in the binder's `TypeSymbol` -- the binder rewrites it
    /// to the instantiation, and everything downstream (conversions, overload resolution,
    /// metadata, emission) needs to know nothing about tuples at all.
    ///
    /// **AT LEAST TWO ELEMENTS.** `(int)` is a parenthesized type, not a one-tuple, and C# gives
    /// no syntax for `ValueTuple<int>` -- so a one-element list here would be a shape the grammar
    /// cannot produce.
    Tuple(Vec<TupleElement>),
    /// A predefined type keyword, such as `int` or `string` (11.1.4).
    Predefined(PredefinedType),
    /// A type name, its parts in order: `A.B.C` is `["A", "B", "C"]` (11.1).
    Name(Vec<Box<str>>),
    /// A constructed generic type -- `A.B.C<T, U>`, and equally `A<T>.B` and `A<T>.B<U>`, where a
    /// type-argument list sits on an INTERIOR part (C# 2.0; ECMA-334 4th ed 10.8, 25.5).
    ///
    /// **EVERY PART CARRIES ITS OWN LIST, BECAUSE THAT IS WHAT THE GRAMMAR SAYS.** A
    /// `namespace-or-type-name` is `identifier type-argument-list_opt` repeated over the dots, so
    /// `List<int>.Enumerator` is as ordinary a name as `List<int>`. ONE list for a whole dotted
    /// name cannot tell `List<int>.Enumerator` from `List.Enumerator<int>`, and those are two
    /// different types -- so a single list is not a simplification of this, it is a conflation.
    ///
    /// **AT LEAST ONE PART HAS ARGUMENTS.** A name carrying no list anywhere is a
    /// [`TypeRefKind::Name`], and keeping the two apart is what lets `Box` and `Box<T>` be
    /// different types rather than one type with a sometimes-empty list -- the arity is part of the
    /// identity (25.5.1), which is also why the metadata spells it with a backtick.
    Generic {
        /// The name's parts in order, each with the type-argument list written on it.
        parts: Vec<TypeNamePart>,
    },
    /// An unbound generic type names a definition in a `typeof` operand. Each part
    /// can declare a dimension, as in `Outer<>.Inner<,>`. A name with no dimension
    /// follows the ordinary type grammar (ECMA-334 4th ed 14.5.11, The typeof operator).
    Unbound {
        /// Each pair gives the name and its number of omitted type arguments.
        /// A part without angle brackets has zero omitted arguments.
        parts: Vec<(Box<str>, usize)>,
    },
    /// A NULLABLE VALUE TYPE `T?` (C# 2.0; ECMA-334 4th ed 11.4): the underlying type carrying
    /// the `?` modifier.
    ///
    /// **`T?` AND `System.Nullable<T>` DENOTE THE SAME TYPE (11.4), AND `bind_type` MAPS THIS TO
    /// THAT INSTANTIATION** -- so no later phase needs a nullable case at all. The token table, the
    /// `TypeSpec`, member lookup for `HasValue`/`Value` and emission are the ones a constructed
    /// generic struct already has.
    ///
    Nullable(Box<TypeRef>),
    /// An array type (12.1): an element type and the rank (dimension count) of
    /// this array. `int[][]` nests an `Array` whose element is another `Array`.
    Array {
        /// The element type.
        element: Box<TypeRef>,
        /// The number of dimensions, so `T[]` is 1 and `T[,]` is 2.
        rank: u32,
    },
    /// An unsafe pointer type (III.1.1.5): `T*`. `int**` nests a `Pointer` whose element is
    /// another `Pointer`. The pointed-to type is the element.
    Pointer(Box<TypeRef>),
    /// A BY-REFERENCE return type: the `ref` of `ref T M()`, `ref T this[int i]` and
    /// `ref T P { get; }` (C# 7.0), and `ref readonly T` (C# 7.2). The referent is the element.
    ///
    /// **[`Parser::parse_type`](crate::parser::Parser) NEVER PRODUCES ONE**, so a local, a type
    /// argument, an array element and a parameter's type cannot reach this variant however the
    /// source is spelled -- there is no arm to reach. It is built by `parse_member_type` alone.
    ///
    /// `Property` is what lets `bind_type` answer for all three in one arm, the way a `ref`
    /// PARAMETER is `TypeSymbol::ByRef` by the time anything downstream sees it.
    ///
    /// `is_readonly` is the `ref readonly T` form, whose metadata is `T&` plus a `modreq` on
    /// `System.Runtime.InteropServices.InAttribute` -- a different signature from a plain `ref T`,
    /// which is why the two are one variant with a flag rather than two spellings of one type.
    ByRef {
        /// The type being returned by reference.
        referent: Box<TypeRef>,
        /// Whether it was written `ref readonly`.
        is_readonly: bool,
    },
    /// A placeholder for a type that could not be parsed, emitted with a
    /// diagnostic for recovery.
    Error,
}

/// One part of a constructed type name: an identifier and the type-argument list written ON that
/// identifier (ECMA-334 4th ed 10.8, `namespace-or-type-name`).
///
/// **AN EMPTY `arguments` IS A STATEMENT, NOT AN ABSENCE.** It says this part introduces no type
/// parameters of its own -- which is exactly what ECMA-335 II.10.7.2 mangles into a metadata name,
/// so `List<int>.Enumerator` reads `` List`1 `` then `Enumerator` and the two representations line
/// up without a conversion. `System.Collections.Generic.List<int>` is four such parts, three of
/// them empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeNamePart {
    /// The identifier this part names.
    pub name: Box<str>,
    /// The type arguments written on this part, in order; empty when it carries no list.
    pub arguments: Vec<TypeRef>,
}

/// A predefined type (ECMA-334 1st ed, 11.1.4): the type keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredefinedType {
    /// `bool`.
    Bool,
    /// `byte`.
    Byte,
    /// `sbyte`.
    Sbyte,
    /// `short`.
    Short,
    /// `ushort`.
    Ushort,
    /// `int`.
    Int,
    /// `uint`.
    Uint,
    /// `long`.
    Long,
    /// `ulong`.
    Ulong,
    /// `char`.
    Char,
    /// `float`.
    Float,
    /// `double`.
    Double,
    /// `decimal`.
    Decimal,
    /// `string`.
    String,
    /// `object`.
    Object,
    /// `void`, valid only in a few positions but parsed uniformly here.
    Void,
}

impl PredefinedType {
    /// The C# keyword this type is written with, `int` for [`PredefinedType::Int`].
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            PredefinedType::Bool => "bool",
            PredefinedType::Byte => "byte",
            PredefinedType::Sbyte => "sbyte",
            PredefinedType::Short => "short",
            PredefinedType::Ushort => "ushort",
            PredefinedType::Int => "int",
            PredefinedType::Uint => "uint",
            PredefinedType::Long => "long",
            PredefinedType::Ulong => "ulong",
            PredefinedType::Char => "char",
            PredefinedType::Float => "float",
            PredefinedType::Double => "double",
            PredefinedType::Decimal => "decimal",
            PredefinedType::String => "string",
            PredefinedType::Object => "object",
            PredefinedType::Void => "void",
        }
    }
}

/// A statement: a [`StmtKind`] and the source [`Span`] it covers (clause 15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    /// What kind of statement this is, with its children.
    pub kind: StmtKind,
    /// The byte range the statement covers in the source.
    pub span: Span,
}

impl Stmt {
    /// Creates a statement of `kind` covering `span`.
    #[must_use]
    pub fn new(kind: StmtKind, span: Span) -> Stmt {
        Stmt { kind, span }
    }

    /// Finds the first yield statement in this function, even in unreachable code.
    /// The presence of a yield statement identifies an iterator block
    /// (ECMA-334 4th ed 26.1, Iterator blocks). A local function or an anonymous
    /// function in an expression has its own body.
    #[must_use]
    pub fn first_yield(&self) -> Option<Span> {
        self.find_statement(&|stmt| matches!(stmt.kind, StmtKind::YieldReturn(_) | StmtKind::YieldBreak))
    }

    /// Searches the statements of this body without entering nested functions.
    pub(crate) fn find_statement(&self, predicate: &impl Fn(&Stmt) -> bool) -> Option<Span> {
        if predicate(self) {
            return Some(self.span);
        }
        let find = |stmt: &Stmt| stmt.find_statement(predicate);
        match &self.kind {
            StmtKind::Block(statements) => statements.iter().find_map(find),
            StmtKind::If { then_branch, else_branch, .. } => find(then_branch)
                .or_else(|| else_branch.as_deref().and_then(find)),
            StmtKind::While { body, .. }
            | StmtKind::DoWhile { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::ForEach { body, .. }
            | StmtKind::ForEachDeconstruction { body, .. }
            | StmtKind::Lock { body, .. }
            | StmtKind::Using { body, .. }
            | StmtKind::Fixed { body, .. }
            | StmtKind::Checked(body)
            | StmtKind::Unchecked(body)
            | StmtKind::Labeled { statement: body, .. } => find(body),
            StmtKind::Switch { sections, .. } => sections.iter()
                .flat_map(|section| &section.statements)
                .find_map(find),
            StmtKind::Try { body, catches, finally_block } => find(body)
                .or_else(|| catches.iter().find_map(|catch| find(&catch.body)))
                .or_else(|| finally_block.as_deref().and_then(find)),
            StmtKind::LocalFunction(_)
            | StmtKind::YieldReturn(_)
            | StmtKind::YieldBreak
            | StmtKind::Empty
            | StmtKind::Expression(_)
            | StmtKind::LocalDeclaration { .. }
            | StmtKind::Return(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Throw(_)
            | StmtKind::Goto(_)
            | StmtKind::Error => None,
        }
    }
}

/// The kind of a [`Stmt`] (ECMA-334 1st ed, clause 15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// A block `{ ... }` (15.2).
    Block(Vec<Stmt>),
    /// The empty statement `;` (15.3).
    Empty,
    /// An expression statement `expression ;` (15.6). Binding checks that the
    /// expression is one allowed as a statement (a call, assignment, increment,
    /// decrement, or object creation).
    Expression(Expr),
    /// A local variable declaration `type declarators ;` (15.5.1), or a local
    /// constant declaration `const type declarators ;` when `is_const` (15.5.1
    /// declares a local constant whose value is a constant expression, 14.15).
    LocalDeclaration {
        /// The declared type, shared by every declarator.
        ty: TypeRef,
        /// The declared variables, in order.
        declarators: Vec<VariableDeclarator>,
        /// Whether a leading `const` modifier made this a local constant declaration:
        /// each declarator's initializer is a constant expression folded at compile
        /// time, and the name has no storage.
        is_const: bool,
    },
    /// A `return` statement, with its optional value (15.9.4).
    Return(Option<Expr>),
    /// `yield return expression;` supplies the next element
    /// (ECMA-334 4th ed 15.14, The yield statement).
    YieldReturn(Expr),
    /// `yield break;` ends the iteration (ECMA-334 4th ed 15.14, The yield statement).
    YieldBreak,
    /// An `if` statement with an optional `else` branch (15.7.1).
    If {
        /// The condition tested.
        condition: Expr,
        /// The statement run when the condition is true.
        then_branch: Box<Stmt>,
        /// The statement run otherwise, if an `else` is present.
        else_branch: Option<Box<Stmt>>,
    },
    /// A `while` statement (15.8.1).
    While {
        /// The loop condition.
        condition: Expr,
        /// The loop body.
        body: Box<Stmt>,
    },
    /// A `do body while ( condition ) ;` statement (15.8.2).
    DoWhile {
        /// The loop body, run before the first test.
        body: Box<Stmt>,
        /// The condition tested after each iteration.
        condition: Expr,
    },
    /// A `for` statement (15.8.3).
    For {
        /// The initializer clause, if any.
        initializer: Option<ForInitializer>,
        /// The loop condition, if any.
        condition: Option<Expr>,
        /// The iterator expressions run after each iteration.
        iterators: Vec<Expr>,
        /// The loop body.
        body: Box<Stmt>,
    },
    /// A `foreach ( type name in collection ) body` statement (15.8.4).
    ForEach {
        /// The iteration variable's type.
        ty: TypeRef,
        /// The iteration variable's name.
        name: Box<str>,
        /// Where the iteration variable's name is written, which is where a diagnostic about the
        /// declaration points.
        name_span: Span,
        /// The collection iterated over.
        collection: Expr,
        /// The loop body.
        body: Box<Stmt>,
    },
    /// A `foreach ( targets in collection ) body` whose iteration variables are DECONSTRUCTED
    /// from each element -- `foreach (var (a, b) in pairs)`, `foreach ((int a, int b) in pairs)`
    /// (C# 7.0).
    ///
    /// **A SEPARATE STATEMENT AND NOT A `ForEach` WITH A FUNNY NAME, BECAUSE IT DECLARES MORE
    /// THAN ONE VARIABLE.** [`StmtKind::ForEach`] carries a single name and a single type, which
    /// is what every pass over it reads; widening those to lists would make every consumer answer
    /// a question that only this form asks. The binder lowers this one INTO that one, with a
    /// synthesized iteration variable and the targets deconstructed from it at the top of the
    /// body -- so nothing below the binder sees this variant at all.
    ForEachDeconstruction {
        /// The `var` of a `var (a, b)` designation, when the form was written that way.
        var_span: Option<Span>,
        /// The targets, in source order; at least two.
        targets: Vec<DeconstructionTarget>,
        /// The byte range of what the loop declares, `var (a, b)` or `(int a, int b)`, brackets included.
        targets_span: Span,
        /// The collection iterated over.
        collection: Expr,
        /// The loop body.
        body: Box<Stmt>,
    },
    /// A `break ;` statement (15.9.1).
    Break,
    /// A `continue ;` statement (15.9.2).
    Continue,
    /// A `throw expression_opt ;` statement (15.9.5).
    Throw(Option<Expr>),
    /// A `try` statement with catch clauses and/or a finally block (15.10).
    Try {
        /// The protected block.
        body: Box<Stmt>,
        /// The catch clauses, in order.
        catches: Vec<CatchClause>,
        /// The finally block, if present.
        finally_block: Option<Box<Stmt>>,
    },
    /// A `lock ( expression ) statement` (15.12).
    Lock {
        /// The object locked on.
        expression: Expr,
        /// The guarded statement.
        body: Box<Stmt>,
    },
    /// A `using ( resource ) statement` (15.13), or a USING DECLARATION (C# 8), `using T r = e;`,
    /// whose body is every statement after it in the same block or statement list.
    Using {
        /// The resource acquired for the duration of the body.
        resource: UsingResource,
        /// The guarded statement.
        body: Box<Stmt>,
        /// Whether this was written as a using declaration. Its variables are then the enclosing
        /// list's, and so are the variables its body declares at that level.
        declaration: bool,
    },
    /// A `fixed ( T* id = expr ) statement` (unsafe, 15.7): pins `expr` (an array/string)
    /// for the body and binds `id` to a pointer to its first element.
    Fixed {
        /// The pointer-variable type (`T*`).
        ty: TypeRef,
        /// The pointer variable bound for the body.
        name: Box<str>,
        /// The pinned source (an array or string).
        init: Expr,
        /// The guarded statement.
        body: Box<Stmt>,
    },
    /// A `checked` block statement (15.11), forcing overflow checking on.
    Checked(Box<Stmt>),
    /// An `unchecked` block statement (15.11), forcing overflow checking off.
    Unchecked(Box<Stmt>),
    /// A `switch` statement (15.7.2).
    Switch {
        /// The value switched on.
        expression: Expr,
        /// The switch sections, in order.
        sections: Vec<SwitchSection>,
    },
    /// A labeled statement `label : statement` (15.4).
    Labeled {
        /// The label name.
        label: Box<str>,
        /// The labeled statement.
        statement: Box<Stmt>,
    },
    /// A `goto` statement (15.9.3).
    Goto(GotoTarget),
    /// A LOCAL FUNCTION declaration (C# 7.0, ECMA-334 7th ed 13.6.4): `int Sq(int v) => v * v;`
    /// written among a block's statements.
    ///
    /// **A DECLARATION THAT RUNS NOTHING WHERE IT STANDS.** The function is in scope throughout
    /// its block, before the declaration as well as after it, so the binder declares every local
    /// function of a block when it enters the block and binds this statement's body where it is
    /// written; the statement itself emits no code.
    LocalFunction(Box<LocalFunction>),
    /// A placeholder for a statement that could not be parsed, emitted with a
    /// diagnostic for recovery.
    Error,
}

/// A local function's declaration (ECMA-334 7th ed 13.6.4), read as a method declaration in the
/// context of a block: the same parts, minus the accessibility, plus the block it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFunction {
    /// The modifiers as written: `static`, `async`, `unsafe`, `extern`, in any order.
    pub modifiers: Vec<Modifier>,
    /// The return type.
    pub return_type: TypeRef,
    /// The function's name.
    pub name: Box<str>,
    /// The name's own span, where csc anchors a diagnostic about the function itself (`CS8321`,
    /// `CS0128`, `CS8112`).
    pub name_span: Span,
    /// The function's own type parameters (`T Id<T>(T x) => x;`). Empty for an ordinary one.
    pub type_parameters: Vec<TypeParameter>,
    /// The `where` clauses after the parameter list.
    pub constraints: Vec<TypeParameterConstraintClause>,
    /// The formal parameters.
    pub parameters: Vec<Parameter>,
    /// The body: a block, or an expression body desugared into the block it means. `None` for a
    /// bare `;`, which only an `extern` local function may write (`CS8112`).
    pub body: Option<Stmt>,
}

/// One section of a `switch` statement (15.7.2): its labels and statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchSection {
    /// The `case`/`default` labels introducing the section.
    pub labels: Vec<SwitchLabel>,
    /// The statements run when a label matches.
    pub statements: Vec<Stmt>,
}

/// A `switch` label (15.7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchLabel {
    /// `case constant-expression :`.
    Case(Expr),
    /// `case pattern when guard :` (C# 7.0) -- a TYPE or DECLARATION pattern (`case Bme280 _:`,
    /// `case int n:`, `case var x:`), or a constant with a `when` guard (`case 1 when ready:`).
    ///
    /// **A SEPARATE VARIANT FROM `Case`, SO A SWITCH OF CONSTANTS IS UNTOUCHED.** A label written
    /// as a constant with no guard stays [`SwitchLabel::Case`]; only a switch that holds one of
    /// these becomes a sequence of tests.
    Pattern {
        /// The pattern the governing value is tested against.
        pattern: Pattern,
        /// The source range to underline when an earlier label covers this pattern.
        pattern_span: Span,
        /// The condition following `when`, if the label has one.
        guard: Option<Expr>,
        /// The label from its `case` to its `:`.
        span: Span,
    },
    /// `default :`.
    Default,
}

/// The target of a `goto` statement (15.9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GotoTarget {
    /// `goto label ;`.
    Label(Identifier),
    /// `goto case constant-expression ;`.
    Case(Expr),
    /// `goto default ;`.
    Default,
}

/// An attribute section `[ target? attribute-list ]` (clause 24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeSection {
    /// The target specifier before `:` (for example `assembly`), if any.
    pub target: Option<Box<str>>,
    /// The attributes in the section.
    pub attributes: Vec<Attribute>,
    /// The byte range the section covers.
    pub span: Span,
}

/// One attribute within an [`AttributeSection`] (24.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    /// The attribute (type) name.
    pub name: QualifiedName,
    /// The positional and named arguments, in order.
    pub arguments: Vec<AttributeArgument>,
    /// The byte range the attribute covers.
    pub span: Span,
}

/// An argument to an [`Attribute`] can supply a constructor parameter or set a
/// member (ECMA-334 2nd ed 24.2, Attribute specification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeArgument {
    /// A constructor argument without a parameter name.
    Positional(Expr),
    /// A constructor argument written as `name: expression`
    /// (C# 4.0 spec, 17.2, Attribute specification).
    ConstructorNamed {
        /// The constructor parameter and the location of its name.
        name: ArgumentName,
        /// The argument value.
        value: Expr,
    },
    /// A named argument `name = expression`.
    Named {
        /// The field or property name.
        name: ArgumentName,
        /// The argument value.
        value: Expr,
    },
}

impl AttributeArgument {
    /// Finds the first unnamed constructor argument after a parameter name.
    /// The binder needs its location for the order diagnostic.
    #[must_use]
    pub fn first_unnamed_after_name(arguments: &[Self]) -> Option<Span> {
        let mut named = false;
        for argument in arguments {
            match argument {
                Self::ConstructorNamed { .. } => named = true,
                Self::Positional(value) if named && !matches!(value.kind, ExprKind::Error) => {
                    return Some(value.span);
                }
                _ => {}
            }
        }
        None
    }

    /// Returns the expression passed to the constructor, if any.
    #[must_use]
    pub fn constructor_argument(&self) -> Option<&Expr> {
        match self {
            Self::Positional(value) | Self::ConstructorNamed { value, .. } => Some(value),
            Self::Named { .. } => None,
        }
    }
}

/// A whole source file (ECMA-334 1st ed, 16.1): using directives then the
/// top-level namespace and type declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilationUnit {
    /// The unit's `global using` directives (C# 10): the three kinds [`Self::usings`] holds, in
    /// scope in EVERY unit of the compilation rather than in this one alone.
    ///
    /// **A list of their own, because no walk over one file's directives may read them as that
    /// file's.** A walk that applies a unit's `usings` would otherwise import another file's
    /// directive as if this file had written it, or leave it out of every file but its own. The
    /// binder imports these once for the whole compilation, beneath every file's own directives,
    /// and reports on each in the file that wrote it.
    pub global_usings: Vec<UsingDirective>,
    /// The file's extern alias and using directives in source order.
    pub usings: Vec<UsingDirective>,
    /// The top-level namespace and type declarations.
    pub members: Vec<NamespaceMember>,
    /// The assembly-/module-level global attributes (24.2) -- `[assembly: ...]` / `[module: ...]`
    /// sections (typically in an AssemblyInfo.cs). They attach to the assembly/module manifest, not
    /// to any declaration.
    pub global_attributes: Vec<AttributeSection>,
    /// The byte range the unit covers.
    pub span: Span,
    /// The `#define`d preprocessor symbols (9.5.3) -- the set a `[Conditional]` call is checked
    /// against to decide inclusion (24.4.2). Empty when none are defined.
    pub defined_symbols: BTreeSet<Box<str>>,
    /// The file's nullable context (C# 8.0): the compilation's `/nullable` and the file's
    /// `#nullable` directives, which decide at each `?` over a reference type whether it is an
    /// annotation or a diagnostic.
    pub nullable: crate::lexer::NullableContext,
    /// The byte ranges of the file's `unsafe { ... }` blocks (18.1). The parser lowers each to a
    /// plain block, so this is what is left of the fact that the block is an unsafe context.
    pub unsafe_blocks: Vec<Span>,
    /// These ranges identify names whose spelling changes length during
    /// decoding and names immediately after `::` or `.`. Diagnostics can underline
    /// the identifier even when comments separate it from its qualifier.
    pub identifier_spans: Vec<Span>,
    /// The operator tokens beside a delegate keyword or a closing brace.
    /// An ambiguous operator is reported at the token between its operands.
    pub callback_operators: Vec<Span>,
    /// The text and locations for omitted caller arguments in this file.
    pub caller_source: Option<crate::caller_source::CallerSource>,
}

/// A dotted name such as `System.Collections` (10.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedName {
    /// The dot-separated parts, in order.
    pub parts: Vec<Box<str>>,
    /// Whether the RIGHT-MOST part was written as a verbatim identifier, `@Example`. Only an
    /// attribute name reads it: there it names the class exactly as written, never the class with
    /// `Attribute` appended (21.3).
    pub last_verbatim: bool,
    /// The byte range the name covers.
    pub span: Span,
    /// Each part's own byte range, in the order of [`Self::parts`]: what a diagnostic about ONE
    /// part points at, as `using System.Nope;` names `Nope` and not `System`. An alias qualifier's
    /// part covers the alias identifier.
    pub part_spans: Vec<Span>,
}

/// One element of a TUPLE TYPE: `int` or `int x` (C# 7.0).
///
/// The name is optional and, unlike a parameter name, is part of no signature: `(int a, int b)`
/// and `(int c, int d)` are THE SAME TYPE, and a conversion between them is the identity. Names
/// exist for the reader and for member access, and they survive into metadata as
/// `TupleElementNamesAttribute` on the DECLARATION rather than on the type -- which is the same
/// statement from the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TupleElement {
    /// The element's name, if it was written.
    pub name: Option<ArgumentName>,
    /// The element's type.
    pub ty: TypeRef,
}

/// One element of a TUPLE EXPRESSION: `1` or `a: 1` (C# 7.0).
///
/// Deliberately NOT an [`Argument`], though the two look alike in source. A tuple element admits no
/// `ref`, no `out` and no argument-list rule; sharing the type would make every one of those a
/// question this grammar has to answer, and the answer would have to be "no" at each of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TupleElementExpr {
    /// The element's name, if it was written.
    pub name: Option<ArgumentName>,
    /// The element's value.
    pub value: Expr,
}

/// One target of a DECONSTRUCTION: `int a`, `a`, `_`, or a nested `(b, c)` (C# 7.0).
///
/// **A TREE, NOT A LIST, BECAUSE THE TARGETS NEST AND THE VALUES THEY MATCH NEST WITH THEM.**
/// `var (a, (b, c)) = (1, (2, 3))` deconstructs the second element again, to any depth, and a
/// flat list could not say which element the inner pair belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeconstructionTarget {
    /// A variable declared by the deconstruction: `int a`, `var a`, or a bare `a` under a
    /// `var (...)` designation.
    Declaration {
        /// The written type, or `None` for a leaf under `var (...)` and for `var a`, both of
        /// which take their type from the element they match.
        ty: Option<TypeRef>,
        /// The variable's name.
        name: Box<str>,
        /// The identifier to underline when its type cannot be inferred.
        name_span: Span,
        /// The byte range the whole target covers, type included.
        span: Span,
    },
    /// An assignable expression -- `a`, `c.F`, `arr[0]`.
    ///
    Expression(Expr),
    /// A discard that is written as a declaration: `_` in `var (_, y)`, `var _` in `(var _, var y)`, or
    /// `int _`, which also says the type its element converts to. It declares no variable (ECMA-334 7th ed
    /// 9.2.9.1, Discards; 12.17, Declaration expressions).
    Discard {
        /// The written type, or `None` where the discard takes the type of its element.
        ty: Option<TypeRef>,
        /// The byte range the whole target covers, type included.
        span: Span,
    },
    /// A nested target list, `(b, c)`, matching one element of the value.
    Nested {
        /// The nested targets; at least two, by the same rule as the outer list.
        targets: Vec<DeconstructionTarget>,
        /// The byte range the bracketed list covers.
        span: Span,
    },
}

/// One argument in an argument list (12.6.2): a value, and the parameter NAME it was written
/// with, if any.
///
/// **A STRUCT AROUND THE VALUE RATHER THAN A WRAPPING `ExprKind`, AND THAT CHOICE IS THE SAFETY.**
/// A new expression variant is invisible to a `_ => {}` arm and every pass over this tree has one,
/// so a pass that never learned about names would go on compiling and bind the argument by
/// POSITION -- which is the one outcome this feature exists to prevent. Changing what an argument
/// list contains is instead a compile error at every place that reads one.
///
/// A `ref`/`out` argument is an [`ExprKind::RefArgument`] in `value`, and the name is written
/// outside it (`b: ref x`), so the two are independent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argument {
    /// The `name:` written before the value (C# 4.0), or `None` for a positional argument.
    pub name: Option<ArgumentName>,
    /// The argument value.
    pub value: Expr,
}

impl Argument {
    /// A positional argument -- what every argument was before C# 4.0, and still nearly all of
    /// them. Named so the far more common construction stays the shorter one to write.
    pub fn positional(value: Expr) -> Argument {
        Argument { name: None, value }
    }
}

/// An identifier's decoded text and the extent of its original spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identifier {
    /// The text used for name lookup.
    pub text: Box<str>,
    /// The byte range of the identifier alone.
    pub span: Span,
}

impl core::ops::Deref for Identifier {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

/// The identifier of a named argument.
pub type ArgumentName = Identifier;

/// An object or collection initializer following a `new` (C# 3.0).
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Initializer {
    /// `{ F = 1, P = 2 }` -- assignments into the new object's own members.
    Object(crate::parser::object_members::ObjectMembers),
    /// `{ 1, 2 }` -- elements handed to the type's `Add` method.
    ///
    Collection(Vec<CollectionElement>),
}

/// One element of a collection initializer: the arguments one `Add` call receives.
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionElement {
    /// Even when an element has its own braces, report errors about the
    /// collection at the initializer's opening brace, as .NET's compilers do.
    pub initializer_brace: Span,
    /// The arguments, in source order.
    ///
    /// Plain expressions and not [`Argument`]s: a braced element has no named form at any version
    /// (measured -- `{ b: 1, a: 43 }` is CS1003 at the colon, the same refusal an array size list
    /// gives), so there is nowhere here for a name to come from.
    pub arguments: Vec<Expr>,
    /// The element's extent -- the braces when it has them, the expression when it does not.
    pub span: Span,
}

/// One declarator in an anonymous object initializer
/// (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousMember {
    /// The identifier before the equals sign, if present.
    pub name: Option<Identifier>,
    /// The value, which also supplies the name in a projection.
    pub value: Expr,
}

/// An entry in a `with` expression. A missing name lets the binder
/// diagnose a bare expression at its own location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithInitializer {
    /// The identifier to the left of the equals sign, if present.
    pub name: Option<Identifier>,
    /// The assigned value or the bare expression.
    pub value: Expr,
}

/// One assignment inside an object initializer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInitializer {
    /// The member name, empty for an index or a missing name.
    pub name: Box<str>,
    /// What is assigned to it.
    pub value: MemberInitializerValue,
    /// The byte range of the entire assignment.
    pub span: Span,
    /// The index if the target starts with a bracket.
    pub index: Option<IndexInitializer>,
}

/// A bracketed initializer target (ECMA-334 6th ed 11.7.15.3, Object initializers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInitializer {
    /// The arguments in the order written, including their names.
    pub arguments: Vec<Argument>,
    /// The byte range from the opening bracket through the closing bracket.
    pub span: Span,
}

/// The right-hand side of a member initializer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberInitializerValue {
    /// `F = expr` -- an ordinary assignment.
    Expression(Expr),
    /// `F = { ... }` -- a NESTED initializer.
    ///
    /// **This does NOT construct anything.** `new C { F = { G = 1 } }` assigns into the object
    /// `F` ALREADY refers to, so a null `F` is a run-time failure rather than a fresh `D`. Reading
    /// it as an implicit `new` is the natural mistake and it is the opposite of what it does.
    Nested(Initializer),
}

/// An extern alias or using directive (ECMA-334 4th ed 16.3, Extern alias
/// directives, and 16.4, Using directives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsingDirective {
    /// What the directive imports.
    pub kind: UsingKind,
    /// The byte range it covers.
    pub span: Span,
}

/// The kind of a [`UsingDirective`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsingKind {
    /// `using A.B.C ;` -- bring a namespace's members into scope.
    Namespace(QualifiedName),
    /// `using static A.B ;` (C# 6.0) -- bring one TYPE's directly declared static members and
    /// nested types into scope, nameable without qualification (ECMA-334 6th ed, 13.5.4).
    ///
    Static(QualifiedName),
    /// A using alias or an extern alias.
    Alias {
        /// The alias identifier.
        name: Box<str>,
        /// The source of the alias's target.
        target: UsingAliasTarget,
        /// The alias identifier's byte range.
        name_span: Span,
    },
}

/// How the compiler finds the namespace or type an alias names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsingAliasTarget {
    /// A dotted namespace or type name, with the span of each identifier.
    Name(QualifiedName),
    /// A type name with one or more type argument lists.
    Constructed(TypeRef),
    /// A reference supplies the namespace. The span marks the `extern` keyword
    /// for the language version diagnostic (ECMA-334 4th ed 16.3, Extern alias directives).
    Extern(Span),
}

/// A member of a compilation unit or namespace (16.4). Also used for a type
/// nested in another type (17.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceMember {
    /// A nested namespace.
    Namespace(NamespaceDecl),
    /// A class, struct, or interface declaration.
    Type(TypeDecl),
    /// An enum declaration.
    Enum(EnumDecl),
    /// A delegate declaration.
    Delegate(DelegateDecl),
}

/// An `enum` declaration (21.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    /// The attribute sections applied to the enum.
    pub attributes: Vec<AttributeSection>,
    /// The declared modifiers, in source order.
    pub modifiers: Vec<Modifier>,
    /// The enum's name.
    pub name: Box<str>,
    /// The byte range of the enum name.
    pub name_span: Span,
    /// The underlying integral type, if given after `:`.
    pub base: Option<TypeRef>,
    /// The enum members, in order.
    pub members: Vec<EnumMember>,
    /// The byte range the declaration covers.
    pub span: Span,
}

/// One member of an [`EnumDecl`] (21.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumMember {
    /// The attribute sections applied to the member (24.2). An enum member is an attribute
    /// TARGET like any other declaration, so `[Obsolete] Value` parses.
    pub attributes: Vec<AttributeSection>,
    /// The member's name.
    pub name: Box<str>,
    /// The constant value expression, if given with `=`.
    pub value: Option<Expr>,
    /// The byte range the member covers.
    pub span: Span,
}

/// A `delegate` declaration (22.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateDecl {
    /// The attribute sections applied to the delegate.
    pub attributes: Vec<AttributeSection>,
    /// The declared modifiers, in source order.
    pub modifiers: Vec<Modifier>,
    /// The delegate's return type.
    pub return_type: TypeRef,
    /// The delegate's name.
    pub name: Box<str>,
    /// The byte range of the delegate name.
    pub name_span: Span,
    /// The type parameters declared after the name (C# 2.0): `delegate void D<T>(T x)` holds one.
    /// Empty for an ordinary delegate, which is what every C# 1.0 declaration is.
    ///
    /// **THE ARITY IS PART OF THE TYPE'S IDENTITY, NOT DECORATION ON IT.** `D` and `` D`1 `` are
    /// two types that may be declared in one namespace, so this count reaches the model key and the
    /// metadata name the same way [`TypeDecl::type_parameters`] does -- a delegate is a class in
    /// metadata (sealed, extending `MulticastDelegate`) and is generic by the same mechanism.
    pub type_parameters: Vec<TypeParameter>,
    /// The `where` clauses written after the PARAMETER list (22.1). Empty for an ordinary delegate,
    /// and empty for a generic one that constrains nothing.
    ///
    /// They follow the parameter list rather than preceding it, unlike a type's, because a
    /// delegate has no base list for them to follow -- the grammar is the METHOD's.
    pub constraints: Vec<TypeParameterConstraintClause>,
    /// The delegate's formal parameters.
    pub parameters: Vec<Parameter>,
    /// The byte range the declaration covers.
    pub span: Span,
}

/// A `namespace` declaration (16.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceDecl {
    /// The (possibly dotted) namespace name.
    pub name: QualifiedName,
    /// The namespace body's extern alias and using directives in source order.
    pub usings: Vec<UsingDirective>,
    /// The namespace body's member declarations.
    pub members: Vec<NamespaceMember>,
    /// Whether the declaration was written file-scoped -- `namespace N;` (C# 10) rather than
    /// `namespace N { ... }`.
    ///
    /// **The two forms declare the same namespace and differ in nothing a consumer of this tree
    /// can act on**, which is why the members are the same field: a file-scoped declaration's body
    /// is everything up to the end of its container, already collected here. The flag records what
    /// the source said, for a tree dump and for anything that has to reproduce the source shape;
    /// the binder and the emitter ignore it.
    pub file_scoped: bool,
    /// The byte range the declaration covers.
    pub span: Span,
}

/// A class, struct, or interface declaration (17, 18, 20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeDecl {
    /// The attribute sections applied to the type.
    pub attributes: Vec<AttributeSection>,
    /// The declared modifiers, in source order.
    pub modifiers: Vec<Modifier>,
    /// Whether this is a class, struct, or interface.
    pub kind: TypeKind,
    /// The type's name.
    pub name: Box<str>,
    /// Where the name is written: where csc reports what is wrong with the declaration as a
    /// whole, such as a circular base class (CS0146).
    pub name_span: Span,
    /// The type parameters declared after the name (C# 2.0): `class Box<T>` holds one. Empty for
    /// an ordinary type, which is what every C# 1.0 declaration is.
    pub type_parameters: Vec<TypeParameter>,
    /// The base class and/or interfaces listed after `:`.
    pub bases: Vec<TypeRef>,
    /// The `where` clauses written after the base list (25.7). Empty for an ordinary type, and
    /// empty for a generic type that constrains nothing.
    pub constraints: Vec<TypeParameterConstraintClause>,
    /// The type's members.
    pub members: Vec<Member>,
    /// The RECORD half of the declaration (C# 9), or `None` for an ordinary class, struct or
    /// interface.
    ///
    /// **A RECORD IS A CLASS AND IS MODELLED AS ONE**, with [`TypeDecl::kind`] still
    /// [`TypeKind::Class`]. A fourth `TypeKind` variant would make every existing
    /// `TypeKind::Class` arm wrong by omission -- a record IS-A class at nearly all of them, so
    /// the default behaviour has to be the class behaviour and only the sites that synthesize
    /// members may ask. `record struct` (C# 10) is the same field on a `TypeKind::Struct`.
    pub record: Option<RecordParts>,
    /// Whether this is the part of `Program` that a compilation unit's TOP-LEVEL STATEMENTS
    /// declare (C# 9), rather than a declaration written in the source.
    ///
    /// The statements are the body of the part's one method, [`TOP_LEVEL_ENTRY_POINT`], so every
    /// stage reads them as an ordinary partial class; this flag is for the few rules that are about
    /// the declaration itself -- `Program` is marked `[CompilerGenerated]` only when no source
    /// declaration of it exists, and the program's entry point is this part's method.
    pub from_top_level_statements: bool,
    /// The byte range the declaration covers.
    pub span: Span,
}

/// The name of the class a compilation unit's top-level statements are a method of (C# 9). The
/// program may declare `partial class Program` itself, and its members are then that class's too.
pub const TOP_LEVEL_PROGRAM: &str = "Program";

/// The name of the method a compilation unit's top-level statements become, and the program's
/// entry point (C# 9). No source can name it: `<`, `>` and `$` are not identifier characters.
pub const TOP_LEVEL_ENTRY_POINT: &str = "<Main>$";

/// The name of the synchronous method that is the entry point when the top-level statements
/// `await`: it calls [`TOP_LEVEL_ENTRY_POINT`] and waits for the task it returns, as for any
/// asynchronous `Main` (ECMA-334 7.1).
pub const TOP_LEVEL_ASYNC_ENTRY_POINT: &str = "<Main>";

/// How a diagnostic names [`TOP_LEVEL_ENTRY_POINT`]: by what it is, since no source spells it.
pub const TOP_LEVEL_ENTRY_POINT_DISPLAY: &str = "<top-level-statements-entry-point>";

/// What a `record` declaration carries beyond an ordinary class (C# 9).
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordParts {
    /// An empty list declares a primary constructor. A missing list does not
    /// (C# 9 proposal, Records, Primary Constructor).
    pub parameters: Option<Vec<Parameter>>,
    /// The argument list on a base record -- the `(X)` of `record D(int X, int Y) : B(X)` (14.5.11
    /// applies to the arguments; the base type itself is the first entry in [`TypeDecl::bases`]).
    /// `None` when the base list carries no argument list.
    pub base_arguments: Option<Vec<Argument>>,
    /// Whether the `class` or `struct` keyword was written after `record` -- `record class R` and
    /// `record struct R`, which are a SEPARATE csc feature at C# 10 called `'record structs'`,
    /// PLURAL, for the class form too. Measured one compilation per rung.
    pub keyword_form: bool,
    /// The byte range the `record` keyword itself covers, which is where the feature gate points.
    pub keyword_span: Span,
    /// The opening parenthesis identifies a second list even when that list is empty.
    pub parameter_list_start: Option<Span>,
    /// The binder fills this in after it groups the declarations of the type.
    pub layout: Option<Box<crate::parser::records::RecordLayout>>,
    /// The binder reports problems in the parameter list at their original tokens.
    pub parameter_spans: Box<crate::parser::records::RecordParameterSpans>,
    /// The parentheses and arguments following the first base, including an empty list.
    pub base_argument_span: Option<Span>,
}

/// One declared type parameter and its attributes (ECMA-334 4th ed 25.1.1, Type parameters).
/// The declaration keeps each [`TypeParameterConstraintClause`] separately so the binder can
/// diagnose a clause that names an undeclared parameter (ECMA-334 4th ed 25.7, Constraints).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParameter {
    /// The parameter's name.
    pub name: Box<str>,
    /// The byte range the name covers.
    pub span: Span,
    /// The attribute sections to bind for this parameter.
    pub attributes: Vec<AttributeSection>,
    /// The variance keyword and its location, if the declaration supplies one.
    pub variance: Option<VarianceAnnotation>,
}

/// An interface or delegate can declare the direction of a type parameter
/// (C# 4.0 spec 13.1.3, Variant type parameter lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarianceAnnotation {
    /// The `in` keyword marks a contravariant parameter.
    In(Span),
    /// The `out` keyword marks a covariant parameter.
    Out(Span),
}

/// One `where` clause (C# 2.0; ECMA-334 4th ed 25.7): `where T : class, IComparable, new()`.
///
/// **A clause names its parameter rather than being positional**, which is why this is a list on
/// the declaration and not a field on [`TypeParameter`]: the grammar permits clauses in any order,
/// permits a parameter to have none, and permits a clause to name an identifier that is not a type
/// parameter at all (CS0699). Binding it positionally would make that last case unrepresentable and
/// so unreportable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParameterConstraintClause {
    /// The type parameter the clause constrains -- the `T` in `where T : class`.
    pub parameter: Box<str>,
    /// The byte range the parameter name covers, which is where CS0699 points.
    pub parameter_span: Span,
    /// The constraints, in the order written. The order is not free in the language (a `class` or
    /// `struct` constraint must come first and `new()` last), so preserving it is what lets the
    /// binder report CS0401/CS0449 rather than silently accepting a reordering.
    pub constraints: Vec<TypeParameterConstraint>,
    /// The byte range the whole clause covers, from `where` through the last constraint.
    pub span: Span,
}

/// One constraint inside a [`TypeParameterConstraintClause`] (25.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeParameterConstraint {
    /// `class` -- the reference-type constraint. Metadata flag `0x0004`.
    ///
    /// `class?` (C# 8.0) is the same constraint with a nullable annotation: it admits a nullable
    /// reference type argument, which changes nothing in metadata this compiler writes and one
    /// thing in the language -- at C# 8.0, `T?` over such a `T` is CS8627.
    ReferenceType {
        /// The byte range of `class`, or of `class?` when the `?` is written.
        span: Span,
        /// The `?` of `class?`, where its annotation diagnostics point; `None` for plain `class`.
        question: Option<Span>,
    },
    /// `struct` -- the non-nullable value-type constraint. Metadata flag `0x0008`, and it implies
    /// `0x0010`: every value type has a parameterless constructor, so `struct` subsumes `new()`,
    /// which is why writing both is CS0451 rather than a redundancy.
    ValueType(Span),
    /// `new()` -- the constructor constraint. Metadata flag `0x0010`.
    DefaultConstructor(Span),
    /// A named class, interface, or type parameter constraint. Unlike the three above this is a
    /// real type reference and becomes a `GenericParamConstraint` row rather than a flag bit.
    Type(TypeRef),
}

impl TypeParameterConstraint {
    /// The byte range the constraint covers.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            TypeParameterConstraint::ReferenceType { span, .. }
            | TypeParameterConstraint::ValueType(span)
            | TypeParameterConstraint::DefaultConstructor(span) => *span,
            TypeParameterConstraint::Type(reference) => reference.span,
        }
    }
}

/// Which kind of type a [`TypeDecl`] declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKind {
    /// `class`.
    Class,
    /// `struct`.
    Struct,
    /// `interface`.
    Interface,
}

/// A declaration modifier (the parser accepts any; binding checks validity).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    /// `new`.
    New,
    /// `public`.
    Public,
    /// `protected`.
    Protected,
    /// `internal`.
    Internal,
    /// `private`.
    Private,
    /// `abstract`.
    Abstract,
    /// `sealed`.
    Sealed,
    /// `static`.
    Static,
    /// `readonly`.
    Readonly,
    /// `volatile`.
    Volatile,
    /// `virtual`.
    Virtual,
    /// `override`.
    Override,
    /// `extern`.
    Extern,
    /// `const`.
    Const,
    /// `unsafe`.
    Unsafe,
    /// `partial` (C# 2.0, ECMA-334 4th ed 17.1.4) -- this declaration is one PART of a type whose
    /// other parts are declared elsewhere, possibly in another file.
    ///
    Partial,
    /// `required` (C# 11) -- an initializer the caller MUST supply.
    ///
    /// One of the two CONTEXTUAL modifiers in this list (see [`Modifier::Async`]), so unlike its
    /// neighbours it is not produced by mapping a [`crate::token::Keyword`]: `required` is an
    /// ordinary identifier everywhere else, and a field, local, parameter or type may still be
    /// named it. See `Parser::required_is_a_modifier_here` for the two-token lookahead that tells
    /// the two apart.
    Required,
    /// `async` (C# 5, ECMA-334 5th ed 15.15) -- the method is an async function and `await` is
    /// reserved in its body.
    ///
    Async,
    /// `ref` on a STRUCT declaration (C# 7.2): `ref struct S { }`, and `readonly ref struct`
    /// with `readonly` first -- `ref readonly struct` is CS1031 under csc, measured.
    ///
    /// **A `ref struct` IS A STRUCT AND IS MODELLED AS ONE**, for the reason
    /// [`TypeDecl::record`] gives: a fourth [`TypeKind`] would make every existing
    /// [`TypeKind::Struct`] arm wrong by omission, when a ref struct IS-A struct at nearly all
    /// of them and only the sites that enforce the by-ref-like restrictions may ask.
    ///
    Ref,
}

/// The sizes in a fixed-size buffer declaration, in the same order as the field names
/// (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferDeclaration {
    /// The span of the `fixed` keyword.
    pub keyword: Span,
    /// Each declarator has a separate pair of brackets.
    pub sizes: Vec<BufferSize>,
    /// The binder reports these alongside errors in the other declarations.
    pub modifier_errors: Vec<BufferModifierError>,
}

/// A modifier that cannot apply to a buffer (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferModifierError {
    /// The repeated keyword and the span of its second occurrence.
    Duplicate(Box<str>, Span),
    /// A misplaced keyword, diagnosed at the first buffer name.
    Invalid(Box<str>),
}

/// The bracketed size of one buffer. Keeping every dimension lets the binder diagnose
/// an extra dimension without losing the next declarator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferSize {
    /// The expressions between the brackets.
    pub dimensions: Vec<Expr>,
    /// The byte range including both brackets.
    pub span: Span,
}

/// A member of a type (17.2). Fields, methods, and constructors land first;
/// properties, indexers, events, operators, constants, and nested types follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Member {
    /// A field declaration `modifiers type declarators ;` (17.4).
    Field {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The `const` keyword, when present, locates a diagnostic about the constant type.
        const_span: Option<Span>,
        /// The field type.
        ty: TypeRef,
        /// The declared fields.
        declarators: Vec<VariableDeclarator>,
        /// The sizes written after the names in a fixed-size buffer declaration.
        buffer: Option<BufferDeclaration>,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A method declaration (17.5). The body is `None` for an abstract, extern,
    /// or interface method (a `;` in place of a block).
    Method {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The return type.
        return_type: TypeRef,
        /// The method name.
        name: Box<str>,
        /// The NAME's own span, which is where csc anchors a diagnostic about the method itself.
        ///
        name_span: Span,
        /// The type parameters declared after the name (C# 2.0): the `T` in `T M<T>(T x)`. Empty
        /// for an ordinary method. These are the method's OWN parameters, distinct from any the
        /// enclosing type declares -- the distinction the metadata encoding spells `!!0` against
        /// `!0`.
        type_parameters: Vec<TypeParameter>,
        /// The `where` clauses written after the parameter list (25.7). Empty for an ordinary
        /// method.
        constraints: Vec<TypeParameterConstraintClause>,
        /// The formal parameters.
        parameters: Vec<Parameter>,
        /// Whether the parameter list ends with csc's `__arglist` marker (parsed only under
        /// the typedref knob): the method takes variable arguments via the CLI vararg calling
        /// convention, beyond `parameters`.
        is_vararg: bool,
        /// The method body, or `None` for a bare `;`.
        body: Option<Stmt>,
        /// For an explicit interface member implementation (20.4.1), the interface
        /// the method implements -- the part before the final dot of a qualified
        /// name like `I.M`. `None` for an ordinary method. Such a method is callable
        /// only through the interface, never by its simple name.
        explicit_interface: Option<TypeRef>,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// An instance or static constructor (17.10, 17.11): a name matching the
    /// type, no return type, an optional `: base(...)`/`: this(...)` initializer,
    /// then a body.
    Constructor {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The constructor name (the type name).
        name: Box<str>,
        /// The constructor name token.
        name_span: Span,
        /// The formal parameters.
        parameters: Vec<Parameter>,
        /// Whether the parameter list ends with csc's `__arglist` marker (typedref knob):
        /// the constructor takes variable arguments via the CLI vararg calling convention.
        is_vararg: bool,
        /// The `: base(...)` or `: this(...)` initializer, if present.
        initializer: Option<ConstructorInitializer>,
        /// The constructor body, or `None` for an extern declaration's `;`.
        body: Option<Stmt>,
        /// The signature header -- the declaration start through the parameter list's
        /// close paren -- for the debug sequence point on an implicit `: base()` call
        /// (csc stops there before the body, so `step into` a constructor halts on it).
        header_span: Span,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A property declaration (17.6): `modifiers type name { accessors }`.
    Property {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The property type.
        ty: TypeRef,
        /// The property name.
        name: Box<str>,
        /// The byte range of the NAME alone -- the identifier, and for an explicit implementation
        /// the part after the last dot rather than the whole qualified name.
        ///
        name_span: Span,
        /// The `get` accessor, if present.
        getter: Option<Accessor>,
        /// The `set` accessor, if present.
        setter: Option<Accessor>,
        /// The explicitly implemented interface for `int I.P { ... }` (20.4.1), naming
        /// its accessors `I.get_P`/`I.set_P`. `None` for an ordinary property.
        explicit_interface: Option<TypeRef>,
        /// The AUTO-PROPERTY INITIALIZER's expression, `int P { get; set; } = 5;` (C# 6.0), else
        /// `None`.
        ///
        /// It initializes the BACKING FIELD and not the property, which is what lets a getter-only
        /// auto-property carry one -- there is no setter to call -- and what keeps a virtual setter
        /// from running before the derived constructor has. So it is stored beside the accessors
        /// rather than inside one, and lowers exactly where a field initializer does.
        initializer: Option<Expr>,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A field-like event declaration (17.7): `modifiers event type declarators ;`.
    EventField {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The event (delegate) type.
        ty: TypeRef,
        /// The declared events.
        declarators: Vec<VariableDeclarator>,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// An event declaration with accessors (17.7): `modifiers event type name
    /// { add ... remove ... }`.
    Event {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The event (delegate) type.
        ty: TypeRef,
        /// The event name.
        name: Box<str>,
        /// The byte range of the event name after any interface qualifier.
        name_span: Span,
        /// The `add` accessor, if present.
        adder: Option<Accessor>,
        /// The `remove` accessor, if present.
        remover: Option<Accessor>,
        /// The explicitly implemented interface for `event H I.E { ... }` (20.4.1), naming
        /// its accessors `I.add_E`/`I.remove_E`. `None` for an ordinary custom-accessor event.
        explicit_interface: Option<TypeRef>,
        /// The member's attributes (24.2).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// An indexer declaration (17.8): `modifiers type this [ params ] { accessors }`.
    Indexer {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The element type.
        ty: TypeRef,
        /// The index formal parameters (at least one).
        parameters: Vec<Parameter>,
        /// The byte range of the `this` KEYWORD, which is an indexer's name (17.8) and where csc
        /// points a member-level diagnostic -- see [`Member::Property::name_span`], whose job this
        /// is for the member kind beside it.
        name_span: Span,
        /// The `get` accessor, if present.
        getter: Option<Accessor>,
        /// The `set` accessor, if present.
        setter: Option<Accessor>,
        /// The explicitly implemented interface for `int I.this[int i] { ... }` (20.4.1),
        /// naming its accessors `I.get_Item`/`I.set_Item`. `None` for an ordinary indexer.
        ///
        /// The FOURTH member kind to carry one, and the last: `Method`, `Property` and `Event`
        /// each had it while the indexer -- which C# qualifies exactly as they are qualified --
        /// did not, so `int I.this[int i]` was a parse error rather than a member.
        explicit_interface: Option<TypeRef>,
        /// The member's attribute sections (e.g. `[IndexerName("Chars")]`, which renames the
        /// accessors to `get_Chars`/`set_Chars`).
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// An overloaded unary or binary operator (17.9.1, 17.9.2): `modifiers
    /// return-type operator <op> ( params ) body`.
    Operator {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// The operator's return type.
        return_type: TypeRef,
        /// The operator being defined.
        operator: OverloadableOperator,
        /// The operator token following the `operator` keyword.
        operator_span: Span,
        /// The operand parameters (one for unary, two for binary).
        parameters: Vec<Parameter>,
        /// The operator body, or `None` for an extern declaration's `;`.
        body: Option<Stmt>,
        /// The member's attributes (24.2), carried to the `op_*` method row.
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A user-defined conversion operator (17.9.3): `modifiers implicit|explicit
    /// operator target ( param ) body`.
    ConversionOperator {
        /// The member's modifiers.
        modifiers: Vec<Modifier>,
        /// Whether the conversion is implicit or explicit.
        direction: ConversionDirection,
        /// The type converted to.
        target: TypeRef,
        /// The single source parameter.
        parameters: Vec<Parameter>,
        /// The operator body, or `None` for an extern declaration's `;`.
        body: Option<Stmt>,
        /// The member's attributes (24.2), carried to the `op_Implicit`/`op_Explicit` row.
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A destructor (17.12): `~ name ( ) body`.
    Destructor {
        /// The member's modifiers (only `extern` is valid; the parser accepts any).
        modifiers: Vec<Modifier>,
        /// The destructor name (the type name).
        name: Box<str>,
        /// The identifier after the tilde, used to locate a duplicate declaration.
        name_span: Span,
        /// The destructor body, or `None` for an extern declaration's `;`.
        body: Option<Stmt>,
        /// The member's attributes (24.2), carried to the synthesized `Finalize` row.
        attributes: Vec<AttributeSection>,
        /// The byte range the member covers.
        span: Span,
    },
    /// A type nested in another type (17.2): a class, struct, interface, enum, or
    /// delegate. Boxed because [`NamespaceMember`] holds members in turn.
    NestedType(Box<NamespaceMember>),
    /// A placeholder for a member that could not be parsed, for recovery.
    Error,
}

impl Member {
    /// Attaches the parsed attribute sections to a member that carries them (24.2). A member
    /// kind that does not yet model attributes ignores them.
    pub fn set_attributes(&mut self, attributes: Vec<AttributeSection>) {
        match self {
            Member::Field { attributes: slot, .. }
            | Member::Method { attributes: slot, .. }
            | Member::Constructor { attributes: slot, .. }
            | Member::Property { attributes: slot, .. }
            | Member::Indexer { attributes: slot, .. }
            | Member::EventField { attributes: slot, .. }
            | Member::Event { attributes: slot, .. }
            | Member::Operator { attributes: slot, .. }
            | Member::ConversionOperator { attributes: slot, .. }
            | Member::Destructor { attributes: slot, .. } => *slot = attributes,
            _ => {}
        }
    }
}

/// Whether a property declaration is an AUTOMATICALLY IMPLEMENTED PROPERTY -- one the compiler
/// backs with a synthesized field and synthesized accessors, rather than one the program wrote a
/// body for.
///
/// **THREE ANSWERS DEPEND ON THIS AND THEY MUST BE THE SAME ANSWER**: the binder registers the
/// backing field in its model, the emitter's token pre-pass reserves the `FieldDef` row, and
/// emission writes it. A `TypeDef`'s field range runs to where the next type's begins (II.22.37),
/// so two of them disagreeing does not lose a field -- it shifts every field token after it. That
/// is why this lives in the syntax crate, which both of the others already depend on, rather than
/// being asked twice.
///
///
/// `is_interface` is the DECLARING type's kind, which the member alone cannot say. An interface
/// property, like an `abstract` or `extern` one, is bodyless because it declares only a contract.
#[must_use]
pub fn is_auto_property(
    modifiers: &[Modifier],
    getter: Option<&Accessor>,
    setter: Option<&Accessor>,
    is_interface: bool,
) -> bool {
    if is_interface
        || modifiers
            .iter()
            .any(|modifier| matches!(modifier, Modifier::Abstract | Modifier::Extern))
    {
        return false;
    }
    let Some(getter) = getter else {
        return false;
    };
    getter.body.is_none() && setter.is_none_or(|setter| setter.body.is_none())
}

/// The metadata name of an auto-property's backing field: csc's `<Name>k__BackingField`, and
/// `<IHas.N>k__BackingField` for an explicit interface implementation -- measured.
///
///
/// The interface qualifier is not decoration either: a type may explicitly implement `N` from two
/// different interfaces AND declare its own `N`, which is three distinct auto-properties whose
/// backing fields would otherwise share one name.
#[must_use]
pub fn auto_property_backing_field_name(
    explicit_interface: Option<&TypeRef>,
    property: &str,
) -> String {
    match explicit_interface {
        Some(interface) => alloc::format!(
            "<{}>k__BackingField",
            explicit_interface_member_name(interface, property)
        ),
        None => alloc::format!("<{property}>k__BackingField"),
    }
}

/// The name an explicit interface member implementation carries in metadata and in
/// the symbol model: the interface's source spelling, a dot, then the member -- e.g.
/// `I.M` or `System.IComparable.CompareTo`. csc names the `MethodDef` this way, and
/// registering it under this mangled name keeps ordinary simple-name lookup of the
/// member from finding it (so it is reachable only through the interface). `member`
/// is the bare member name; `interface_ref` is the qualifying interface type.
///
/// A CONSTRUCTED interface carries its type arguments, `IBox<int>.M`, and carrying them is
/// what keeps the two members of `class C : IBox<int>, IBox<string>` apart -- both are legal
/// on one class, and the ARITY they share cannot separate them.
///
/// The interface is spelled as it was WRITTEN, so two source spellings of one type key
/// differently. Only a declaration and the check that credits it are compared, and both reach
/// this function from the same syntax, so they agree by construction.
#[must_use]
pub fn explicit_interface_member_name(interface_ref: &TypeRef, member: &str) -> String {
    let mut name = String::new();
    if matches!(interface_ref.kind, TypeRefKind::Name(_) | TypeRefKind::Generic { .. }) {
        write_type_ref(&mut name, interface_ref);
        if !name.is_empty() {
            name.push('.');
        }
    }
    name.push_str(member);
    name
}

/// Appends `<a,b>` to `text` for a part's type arguments, or nothing when it carries none.
///
/// Shared by [`explicit_interface_member_name`] and [`write_type_ref`], so a part's arguments are
/// spelled one way wherever they appear.
fn write_type_arguments(text: &mut String, arguments: &[TypeRef]) {
    if arguments.is_empty() {
        return;
    }
    text.push('<');
    for (index, argument) in arguments.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        write_type_ref(text, argument);
    }
    text.push('>');
}

/// Appends a type reference's source spelling to `text`, for the mangled names in
/// [`explicit_interface_member_name`].
fn write_type_ref(text: &mut String, ty: &TypeRef) {
    match &ty.kind {
        TypeRefKind::Tuple(elements) => {
            text.push_str("System.ValueTuple<");
            for (index, element) in elements.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write_type_ref(text, &element.ty);
            }
            text.push('>');
        }
        TypeRefKind::Predefined(predefined) => text.push_str(predefined.keyword()),
        TypeRefKind::Name(parts) => {
            for (index, part) in parts.iter().enumerate() {
                if index > 0 && alias_qualifier(&parts[index - 1]).is_none() {
                    text.push('.');
                }
                text.push_str(part);
            }
        }
        TypeRefKind::Generic { parts } => {
            for (index, part) in parts.iter().enumerate() {
                if index > 0 && alias_qualifier(&parts[index - 1].name).is_none() {
                    text.push('.');
                }
                text.push_str(&part.name);
                write_type_arguments(text, &part.arguments);
            }
        }
        TypeRefKind::Nullable(underlying) => {
            write_type_ref(text, underlying);
            text.push('?');
        }
        TypeRefKind::Array { element, rank } => {
            write_type_ref(text, element);
            text.push('[');
            for _ in 1..*rank {
                text.push(',');
            }
            text.push(']');
        }
        TypeRefKind::Pointer(element) => {
            write_type_ref(text, element);
            text.push('*');
        }
        TypeRefKind::ByRef {
            referent,
            is_readonly,
        } => {
            text.push_str(if *is_readonly { "ref readonly " } else { "ref " });
            write_type_ref(text, referent);
        }
        TypeRefKind::Unbound { parts } => write_unbound_type_name(text, parts),
        TypeRefKind::Error => text.push('?'),
    }
}

/// Writes each dimension after its own name and preserves the namespace alias separator.
pub(crate) fn write_unbound_type_name(text: &mut String, parts: &[(Box<str>, usize)]) {
    let mut separator = "";
    for (name, arity) in parts {
        text.push_str(separator);
        text.push_str(name);
        if *arity > 0 {
            text.push('<');
            for _ in 1..*arity {
                text.push(',');
            }
            text.push('>');
        }
        separator = if alias_qualifier(name).is_some() {
            ""
        } else {
            "."
        };
    }
}

/// Whether a conversion operator is implicit or explicit (17.9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionDirection {
    /// `implicit`.
    Implicit,
    /// `explicit`.
    Explicit,
}

impl ConversionDirection {
    /// The metadata method name of a user-defined conversion (II.10.3.3): `op_Implicit`
    /// or `op_Explicit`.
    #[must_use]
    pub fn method_name(self) -> &'static str {
        match self {
            ConversionDirection::Implicit => "op_Implicit",
            ConversionDirection::Explicit => "op_Explicit",
        }
    }
}

/// An operator that may be overloaded by an [`Member::Operator`] (17.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverloadableOperator {
    /// `+`.
    Plus,
    /// `-`.
    Minus,
    /// `!`.
    LogicalNot,
    /// `~`.
    BitwiseNot,
    /// `++`.
    Increment,
    /// `--`.
    Decrement,
    /// `true`.
    True,
    /// `false`.
    False,
    /// `*`.
    Multiply,
    /// `/`.
    Divide,
    /// `%`.
    Remainder,
    /// `&`.
    BitwiseAnd,
    /// `|`.
    BitwiseOr,
    /// `^`.
    ExclusiveOr,
    /// `<<`.
    LeftShift,
    /// `>>`.
    RightShift,
    /// `==`.
    Equality,
    /// `!=`.
    Inequality,
    /// `>`.
    GreaterThan,
    /// `<`.
    LessThan,
    /// `>=`.
    GreaterThanOrEqual,
    /// `<=`.
    LessThanOrEqual,
}

impl OverloadableOperator {
    /// The metadata method name of a user-defined operator (II.10.3.1/2): `op_Addition`,
    /// etc. `+`/`-` are the unary forms with one parameter, the binary forms with two.
    #[must_use]
    pub fn method_name(self, param_count: usize) -> &'static str {
        use OverloadableOperator as O;
        match self {
            O::Plus if param_count == 1 => "op_UnaryPlus",
            O::Plus => "op_Addition",
            O::Minus if param_count == 1 => "op_UnaryNegation",
            O::Minus => "op_Subtraction",
            O::LogicalNot => "op_LogicalNot",
            O::BitwiseNot => "op_OnesComplement",
            O::Increment => "op_Increment",
            O::Decrement => "op_Decrement",
            O::True => "op_True",
            O::False => "op_False",
            O::Multiply => "op_Multiply",
            O::Divide => "op_Division",
            O::Remainder => "op_Modulus",
            O::BitwiseAnd => "op_BitwiseAnd",
            O::BitwiseOr => "op_BitwiseOr",
            O::ExclusiveOr => "op_ExclusiveOr",
            O::LeftShift => "op_LeftShift",
            O::RightShift => "op_RightShift",
            O::Equality => "op_Equality",
            O::Inequality => "op_Inequality",
            O::GreaterThan => "op_GreaterThan",
            O::LessThan => "op_LessThan",
            O::GreaterThanOrEqual => "op_GreaterThanOrEqual",
            O::LessThanOrEqual => "op_LessThanOrEqual",
        }
    }
}

/// A constructor initializer (17.10.1): `: base(args)` or `: this(args)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstructorInitializer {
    /// Whether the initializer calls a base or a sibling constructor.
    pub kind: ConstructorInitializerKind,
    /// The arguments, in source order. `base(b: 1, a: 43)` is legal (measured), so a
    /// constructor initializer carries names like any other call.
    pub arguments: Vec<Argument>,
    /// The `base`/`this` keyword's span, for a debug build's sequence point on the chain
    /// call (a breakpoint on `: base(...)` / `: this(...)`).
    pub span: Span,
    /// Diagnostics on the call cover the initializer from the colon through
    /// the closing parenthesis. An implicit call uses the declaration's span.
    pub call_span: Span,
}

/// Which constructor a [`ConstructorInitializer`] chains to (17.10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstructorInitializerKind {
    /// `: base(...)`.
    Base,
    /// `: this(...)`.
    This,
}

/// A property accessor (17.6.2): a `get` or `set`, with a block body or, for an
/// abstract or interface property, a bare `;` (so the body is `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accessor {
    /// The attributes on the accessor itself (17.6.2 accessor-declarations).
    pub attributes: Vec<AttributeSection>,
    /// The accessor's OWN access modifiers -- `private set`, `protected internal get` (C# 2.0).
    /// Empty when the accessor takes the property's accessibility, which is the common case and
    /// the only one C# 1.0 has. Two entries for the compound `protected internal`.
    ///
    /// Always empty for an EVENT accessor: `add`/`remove` may not carry modifiers (CS1609), and
    /// the event accessor block does not parse any.
    pub modifiers: Vec<Modifier>,
    /// The accessor body, or `None` for a bare `;`.
    pub body: Option<Stmt>,
    /// Whether a property or indexer SETTER was spelled `init` rather than `set` (C# 9).
    ///
    /// **AN `init` ACCESSOR OCCUPIES THE SET SLOT, AND THAT IS MEASURED**: `int P { init { } set
    /// { } }` is `CS1007 Property accessor already defined`, so the two are one accessor spelled
    /// two ways and not two accessors. It is a field here rather than a separate slot on the
    /// property for exactly that reason.
    ///
    /// Always `false` for a GETTER and for an EVENT accessor, the same way [`Accessor::modifiers`]
    /// is always empty for an event's -- the grammar parses no such spelling there.
    ///
    /// What the flag COSTS downstream is a `modreq(System.Runtime.CompilerServices.IsExternalInit)`
    /// on the emitted `set_` accessor's return type, which is the whole of how the distinction
    /// survives into metadata: an init-only setter has an ordinary setter's signature otherwise,
    /// and a reader that drops the modifier cannot tell them apart.
    pub is_init: bool,
    /// The accessor keyword, the arrow of an expression body, or the record keyword for a synthesized accessor.
    pub keyword_span: Span,
    /// The byte range the accessor covers.
    pub span: Span,
}

/// The parser keeps the two token positions so diagnostics can point to the
/// second modifier in either order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverSyntax {
    /// The location of `this`.
    pub this_span: Span,
    /// The location of the other modifier, if present.
    pub modifier_span: Option<Span>,
    /// The parser can still diagnose placement after a modifier conflict.
    pub has_conflict: bool,
}

/// A formal parameter (17.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    /// The parameter's attributes (24.2), for example `[In]`, `[Out]` or `[MarshalAs(...)]`.
    ///
    /// A parameter is the one declaration position whose attributes are not merely metadata a
    /// reflector reads back: `[In]`/`[Out]` set the Param row's own flag bits, so they change the
    /// signature a consumer sees rather than only the custom-attribute blob beside it.
    pub attributes: Vec<AttributeSection>,
    /// The written receiver, including one in an invalid position.
    pub receiver: Option<ReceiverSyntax>,
    /// The passing mode, if any: a receiver's too, `this in` as [`ParameterModifier::In`].
    pub modifier: Option<ParameterModifier>,
    /// The parameter type.
    pub ty: TypeRef,
    /// The parameter name.
    pub name: Box<str>,
    /// Where the parameter's name is written, which is where a diagnostic about the name points.
    pub name_span: Span,
    /// The DEFAULT ARGUMENT `= expr` that makes this parameter optional (C# 4.0, 15.6.2.13).
    ///
    /// Carried unevaluated, because whether the expression is a constant of the parameter's type
    /// is a question only the binder can answer -- it needs the resolved type and the enum members
    /// in scope. The parser's job ends at "there was an `= expr` here, and it spans this".
    ///
    /// **Present even at a dialect that forbids it.** The gate is reported and the tree is built
    /// anyway, so the binder still sees a parameter list of the shape the author wrote and a
    /// program does not cascade into a second, unrelated diagnostic on the `=`.
    pub default_value: Option<Expr>,
    /// The byte range the parameter covers.
    pub span: Span,
}

/// One parameter of a lambda expression (14.5.11).
///
/// **SEPARATE FROM [`Parameter`] BECAUSE THE TYPE IS OPTIONAL AND THAT IS THE POINT.** A method
/// parameter always has a written type; a lambda's may be inferred from the target delegate, and
/// modelling that as a `TypeRef` with a placeholder would make "inferred" indistinguishable from a
/// type named by an identifier the binder happens not to resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LambdaParameter {
    /// An explicit type can have a `ref` or `out` modifier (C# 3.0 spec, 7.14, Anonymous function
    /// expressions) or an `in` modifier (ECMA-334 7th ed 12.19.1, General). The binder checks
    /// the written modifier against the corresponding parameter of the target delegate.
    pub modifier: Option<ParameterModifier>,
    /// The written type, or `None` when the source left it to be inferred.
    pub ty: Option<TypeRef>,
    /// The parameter name.
    pub name: Box<str>,
    /// The byte range the parameter covers.
    pub span: Span,
}

/// A lambda's body (14.5.11): a single expression, or a block.
///
/// The two are not interchangeable at the binder. An expression body's value IS the return value,
/// so it must convert to the delegate's return type; a block body returns through `return`
/// statements, and a block lambda converted to a `void`-returning delegate must have none that
/// carry a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LambdaBody {
    /// `x => expr`.
    Expression(Expr),
    /// `x => { statements }`.
    Block(Stmt),
}

/// A parameter-passing modifier (17.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParameterModifier {
    /// `ref`: pass by reference.
    Ref,
    /// `out`: pass by reference, assigned by the callee.
    Out,
    /// `params`: a variable-length trailing array.
    Params,
    /// An input parameter passes a read-only reference
    /// (ECMA-334 7th ed 15.6.2.3, Input parameters).
    In,
    /// Keep conflicting keywords so the binder can report each one alongside
    /// errors in the other signatures.
    ConflictingInput {
        /// The first modifier in the list.
        first: crate::token::Keyword,
        /// Each subsequent modifier and its location, in source order.
        conflicts: Box<[(crate::token::Keyword, Span)]>,
    },
}

/// One `catch` clause of a `try` statement (15.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchClause {
    /// The caught exception type, or `None` for a general `catch`.
    pub exception_type: Option<TypeRef>,
    /// The bound exception variable's name, if any.
    pub name: Option<Box<str>>,
    /// The identifier's source span, or an empty span for an unnamed handler.
    pub name_span: Span,
    /// The EXCEPTION FILTER's condition -- `catch (E e) when (cond)`, C# 6.0 -- else `None`.
    ///
    /// It is a condition on whether this handler runs AT ALL, which is what separates it from an
    /// `if` at the top of the body: a filter that answers false leaves the exception travelling and
    /// the stack UNWOUND PAST NOTHING, so an outer handler still sees the original throw point.
    /// The exception variable is in scope here, which is the whole reason the clause is worth
    /// writing.
    pub filter: Option<Expr>,
    /// The handler block.
    pub body: Box<Stmt>,
    /// The `catch (...)` clause header's span, for a debug build's sequence point on it.
    pub span: Span,
}

/// The resource of a `using` statement (15.13): a local declaration or an
/// expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsingResource {
    /// `type declarators`.
    Declaration {
        /// The declared type.
        ty: TypeRef,
        /// The declared variables.
        declarators: Vec<VariableDeclarator>,
    },
    /// An expression evaluating to the resource.
    Expression(Expr),
}

/// The initializer of a `for` statement (15.8.3): either a local variable
/// declaration or a list of statement expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForInitializer {
    /// `type declarators`.
    Declaration {
        /// The declared type.
        ty: TypeRef,
        /// The declared variables.
        declarators: Vec<VariableDeclarator>,
    },
    /// A comma-separated list of statement expressions.
    Expressions(Vec<Expr>),
}

/// One declared variable in a [`StmtKind::LocalDeclaration`] (15.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableDeclarator {
    /// The variable's name.
    pub name: Box<str>,
    /// Where the name is written: where csc reports what is wrong with the variable itself.
    pub name_span: Span,
    /// The initializer expression, if the declarator has one.
    pub initializer: Option<Expr>,
    /// The byte range the declarator covers.
    pub span: Span,
}

/// A literal value as decoded by the lexer (9.4.4): the parser lifts the token's
/// decoded payload into the tree unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    /// An integer literal: its value and the suffix constraining its type.
    Integer {
        /// The numeric value.
        value: u64,
        /// The `U`/`L` suffix, if any.
        suffix: IntegerSuffix,
        /// Whether this value is a decimal integer literal in the source. Folded constants and
        /// synthesized values are false, even when they have the same numeric value.
        decimal: bool,
    },
    /// A real literal: its value as `f64` bits (see [`f64::from_bits`]; stored as
    /// bits so the AST stays `Eq`) and the type suffix.
    Real {
        /// The value's `f64` bit pattern.
        bits: u64,
        /// The `F`/`D`/`M` suffix, if any.
        suffix: RealSuffix,
    },
    /// A character literal: one UTF-16 code unit.
    Character(u16),
    /// A string literal: its decoded UTF-16 code units.
    String(Box<[u16]>),
    /// A boolean literal, `true` or `false`.
    Boolean(bool),
    /// The null literal.
    Null,
    /// A `decimal` (`m`-suffixed) literal, stored EXACTLY as its 96-bit integer mantissa
    /// (`lo`/`mid`/`hi`, value = mantissa x 10^-`scale`), since `f64` cannot represent every
    /// decimal (e.g. `0.1m`) and the scale (`0.10m` vs `0.1m`) must be preserved. `negative` is
    /// set only by folding a unary minus on a literal (`-2.5m`); a bare literal is non-negative.
    Decimal {
        /// Bits 0..32 of the 96-bit mantissa.
        lo: u32,
        /// Bits 32..64 of the mantissa.
        mid: u32,
        /// Bits 64..96 of the mantissa.
        hi: u32,
        /// The power-of-ten scale (0..=28).
        scale: u8,
        /// Whether the value is negated (from folding `-<literal>`).
        negative: bool,
    },
}

/// A prefix unary operator (14.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOperator {
    /// Unary `+`.
    Plus,
    /// Unary `-`.
    Minus,
    /// Logical negation `!`.
    Not,
    /// Bitwise complement `~`.
    Complement,
    /// Pre-increment `++`.
    PreIncrement,
    /// Pre-decrement `--`.
    PreDecrement,
}

impl UnaryOperator {
    /// The user-defined operator method this unary operator resolves to (II.10.3.2),
    /// or `None` for `++`/`--` (which need lvalue handling) and other non-overloadables.
    #[must_use]
    pub fn overload_method_name(self) -> Option<&'static str> {
        Some(match self {
            UnaryOperator::Plus => "op_UnaryPlus",
            UnaryOperator::Minus => "op_UnaryNegation",
            UnaryOperator::Not => "op_LogicalNot",
            UnaryOperator::Complement => "op_OnesComplement",
            UnaryOperator::PreIncrement | UnaryOperator::PreDecrement => return None,
        })
    }
}

/// A postfix unary operator (14.5.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostfixOperator {
    /// Postfix `++`.
    Increment,
    /// Postfix `--`.
    Decrement,
}

/// A binary operator (14.7 through 14.12). All are left-associative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOperator {
    /// `*`.
    Multiply,
    /// `/`.
    Divide,
    /// `%`.
    Modulo,
    /// `+`.
    Add,
    /// `-`.
    Subtract,
    /// `<<`.
    LeftShift,
    /// `>>`.
    RightShift,
    /// `<`.
    LessThan,
    /// `>`.
    GreaterThan,
    /// `<=`.
    LessThanOrEqual,
    /// `>=`.
    GreaterThanOrEqual,
    /// `==`.
    Equal,
    /// `!=`.
    NotEqual,
    /// `&`.
    BitwiseAnd,
    /// `^`.
    BitwiseXor,
    /// `|`.
    BitwiseOr,
    /// `&&`.
    LogicalAnd,
    /// `||`.
    LogicalOr,
}

impl BinaryOperator {
    /// The user-defined operator method this binary operator resolves to (II.10.3.1),
    /// or `None` for `&&`/`||`, which are not directly overloadable.
    #[must_use]
    pub fn overload_method_name(self) -> Option<&'static str> {
        use BinaryOperator as B;
        Some(match self {
            B::Multiply => "op_Multiply",
            B::Divide => "op_Division",
            B::Modulo => "op_Modulus",
            B::Add => "op_Addition",
            B::Subtract => "op_Subtraction",
            B::LeftShift => "op_LeftShift",
            B::RightShift => "op_RightShift",
            B::LessThan => "op_LessThan",
            B::GreaterThan => "op_GreaterThan",
            B::LessThanOrEqual => "op_LessThanOrEqual",
            B::GreaterThanOrEqual => "op_GreaterThanOrEqual",
            B::Equal => "op_Equality",
            B::NotEqual => "op_Inequality",
            B::BitwiseAnd => "op_BitwiseAnd",
            B::BitwiseXor => "op_ExclusiveOr",
            B::BitwiseOr => "op_BitwiseOr",
            B::LogicalAnd | B::LogicalOr => return None,
        })
    }
}

/// An assignment operator, simple or compound (14.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentOperator {
    /// `=`.
    Assign,
    /// `+=`.
    Add,
    /// `-=`.
    Subtract,
    /// `*=`.
    Multiply,
    /// `/=`.
    Divide,
    /// `%=`.
    Modulo,
    /// `&=`.
    And,
    /// `|=`.
    Or,
    /// `^=`.
    Xor,
    /// `<<=`.
    LeftShift,
    /// `>>=`.
    RightShift,
    /// `??=`.
    Coalesce,
}
