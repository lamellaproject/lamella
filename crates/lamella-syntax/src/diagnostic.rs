//! Diagnostics produced by the front end.

use crate::span::Span;
use alloc::boxed::Box;
use core::fmt;

/// How serious a diagnostic is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A problem that does not, by itself, prevent compilation.
    Warning,
    /// A problem that prevents successful compilation.
    Error,
}

/// A particular diagnostic, with any detail needed to render its message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticKind {
    /// `CS1547`: `void` written where a type is required -- here, the referent of a `ref` return
    /// (`ref void M()`).
    ///
    VoidByReference,
    /// A delimited comment was not closed with `*/` before the end of the file.
    UnterminatedDelimitedComment,
    /// A character was found that cannot begin any token.
    UnexpectedCharacter {
        /// The offending character.
        character: char,
    },
    /// A Unicode escape denotes a character outside the identifier grammar.
    UnexpectedIdentifierEscape {
        /// The escape as written, including the leading backslash.
        spelling: Box<str>,
    },
    /// An integer literal is larger than `ulong` can represent.
    IntegerLiteralTooLarge,
    /// `CS0594`: a real literal whose value is too large for its type, such as `1e400`, `1e40f` or
    /// `1e29m`.
    ///
    /// The value is the literal rounded as its type rounds, so a literal just below the point where
    /// a `float` or `double` would round to an infinity is that type's largest value, and a
    /// non-zero literal that rounds to zero is not an error either. A real literal never produces
    /// an infinity.
    RealLiteralOutOfRange {
        /// The literal's type as C# spells it: `float`, `double` or `decimal`.
        type_name: &'static str,
    },
    /// A numeric literal is malformed, for example `0x` with no hex digits or an
    /// exponent with no digits. (Code to be confirmed against csc.)
    MalformedNumericLiteral,
    /// A backslash escape was not one of the recognised forms, or a `\x`, `\u`,
    /// or `\U` escape had too few hex digits or named a value above U+10FFFF.
    UnrecognizedEscapeSequence,
    /// A character or string literal ran to a line terminator or end of file
    /// before its closing quote.
    NewlineInConstant,
    /// A character literal had no character between its quotes.
    EmptyCharacterLiteral,
    /// A character literal held more than one character (more than one UTF-16
    /// code unit, counting an escape that expands to a surrogate pair as two).
    TooManyCharactersInCharacterLiteral,
    /// A verbatim string literal (`@"..."`) ran to end of file before its
    /// closing quote.
    UnterminatedStringLiteral,
    /// A `#` that is not the first non-white-space character on its line: a
    /// pre-processing directive must begin its own line (9.5).
    DirectiveNotFirstOnLine,
    /// A `#` was followed by something other than a known directive name (9.5).
    PreprocessorDirectiveExpected,
    /// A `#:` file-based-app directive in a compilation that is not a file-based program.
    ///
    /// `#:` is not plain C#: it is lexed anywhere but ACCEPTED only in file-based mode, which
    /// `dotnet` spells `-features:FileBasedProgram`. A project compilation reports this even for
    /// a well-placed directive, because nothing in a project would ever act on one.
    FileDirectiveOutsideFileBasedProgram,
    /// A `#:` directive after the first TOKEN of the file.
    ///
    /// The rule is the first TOKEN, not the first line: a comment, blank lines, a `#define` and
    /// leading indentation may all precede a directive, and `using System;` may not.
    FileDirectiveAfterFirstToken,
    /// A `#!` shebang in a compilation that is not a file-based program.
    ///
    ShebangOutsideFileBasedProgram,
    /// Two null-suppression operators in a row, `s!!`.
    ///
    DuplicateNullSuppression,
    /// A directive line carried tokens past its content where only white space,
    /// a single-line comment, or the end of the line was allowed (9.5).
    EndOfLineExpected,
    /// An identifier was required but not found: a `#define`/`#undef` symbol name
    /// (9.5.3), the member after a `.`, or any other identifier the grammar
    /// demands. (`true`/`false` are not valid symbol names.)
    IdentifierExpected,
    /// A `#define` or `#undef` appeared after the first real token of the file,
    /// which 9.5.3 forbids.
    SymbolAfterFirstToken,
    /// An `#elif`, `#else`, `#endif`, or `#endregion` had no open construct to
    /// match, or appeared where it was not allowed (9.5.4, 9.5.6).
    UnexpectedDirective,
    /// An `#if` (or `#region` whose body holds an `#if`) reached the end of the
    /// file, or a directive that may not appear, without its `#endif` (9.5.4).
    EndIfDirectiveExpected,
    /// A `#region` reached the end of the file, or an `#endif` where an
    /// `#endregion` was due, without its `#endregion` (9.5.6).
    EndRegionDirectiveExpected,
    /// A pre-processing expression in an `#if` or `#elif` was malformed (9.5.2).
    InvalidPreprocessorExpression,
    /// A tuple written with fewer than two elements -- `(int)`, `(a: 1)` (C# 7.0).
    ///
    /// `(e)` and `(T)` are a parenthesized expression and a parenthesized type, and stay so; this
    /// is the case where a NAME or the tuple grammar has already been committed to and the arity
    /// then falls short. C# gives no syntax for a one-tuple at all -- `ValueTuple<T>` exists but
    /// has no surface form -- so the shortfall is a syntax error rather than a missing type.
    TupleTooFewElements,
    /// An explicit name in a tuple type violates its naming rules
    /// (ECMA-334 7th ed 8.3.11, Tuple types).
    InvalidTupleElementName(crate::tuple::TupleNameError),
    /// `CS8187`: an element of a deconstruction's left side has a name, `(x: a, b) = t`. No tuple element of the
    /// left operand has one (ECMA-334 7th ed 12.21.2, Simple assignment).
    TupleElementNameInDeconstruction,
    /// An element access supplied NO index -- `a[]` (12.8.11.2).
    ///
    ValueExpectedInElementAccess,
    /// A named argument was followed by an unnamed one, below C# 7.2 (12.6.2.1).
    ///
    NonTrailingNamedArgument,
    /// A parenthesised pre-processing expression was missing its `)` (9.5.2).
    CloseParenExpected,
    /// A `#line` directive had no valid line number, file name, or `default`
    /// indicator (9.5.7).
    InvalidLineDirective,
    /// The compiler does not recognize the name in a C# 2 line directive
    /// (ECMA-334 4th ed 9.5.7, Line directives).
    UnrecognizedLineIndicator,
    /// A `#line` line number parsed as an integer but lay past the range a
    /// `#line` directive accepts (9.5.7).
    LineNumberOutOfRange,
    /// A `#error` directive, carrying its message text (9.5.5).
    ErrorDirective {
        /// The text following `#error` on the directive line.
        message: Box<str>,
    },
    /// `CS1633`: a `#pragma` this compiler does not recognize. A WARNING, as in csc: the
    /// directive is ignored and compilation continues, because a pragma is advice to the compiler
    /// and an unknown one is advice it cannot take.
    UnrecognizedPragma,
    /// `CS8637`: a `#nullable` directive whose setting is not `enable`, `disable` or `restore`
    /// (C# 8.0) -- including one with no setting at all. The words are case-sensitive.
    NullableSettingExpected,
    /// `CS8668`: a `#nullable` setting followed by something other than `warnings`,
    /// `annotations`, a single-line comment or the end of the line.
    NullableTargetExpected,
    /// A `#warning` directive, carrying its message text (9.5.5).
    WarningDirective {
        /// The text following `#warning` on the directive line.
        message: Box<str>,
    },
    /// An interpolation hole, or its alignment after the `,`, held no expression at all --
    /// `$"{}"`, `$"{n,}"` (csc `CS1733`).
    ///
    ExpectedExpression,
    /// An interpolated string's hole was opened with `{` and the string ended before its `}`
    /// (csc `CS8076`).
    InterpolationCloseDelimiterExpected,
    /// CS1007: a property or indexer declaring the same accessor twice.
    ///
    /// **`set` AND `init` ARE THE SAME ACCESSOR**, so `int P { init { } set { } }` draws this and
    /// not a "cannot mix" complaint of its own -- measured. That is also what says the two spellings
    /// name ONE slot rather than two, which is why the tree keeps `init` as a flag on the setter.
    DuplicateAccessor,
    /// CS8856: an `init` accessor on a STATIC property or indexer.
    ///
    /// An `init` accessor exists to be callable during construction of an INSTANCE -- in an object
    /// initializer, or on `this`/`base` in a constructor -- and a static property has no instance
    /// to be constructed, so the spelling has no meaning there rather than merely being unusual.
    InitAccessorOnStaticMember,
    /// A lone `}` in an interpolated string's literal text: outside a hole it has to be doubled
    /// (csc `CS8086`).
    ///
    /// Asymmetric with `{`, and that asymmetry is the language's: a lone `{` OPENS a hole, so it
    /// is reported as the unclosed-hole `CS8076` above, while a lone `}` can open nothing and gets
    /// this. One character class, two diagnostics.
    UnescapedCloseBraceInInterpolation,
    /// An interpolation's `:` was followed immediately by the closing `}` -- `$"{n:}"` (csc
    /// `CS8089`). An absent specifier is written by leaving the `:` out.
    EmptyFormatSpecifier,
    /// A conditional expression written directly in an interpolation hole, where its `:` is read
    /// as the start of the format specifier -- `$"{c ? a : b}"` (csc `CS8361`).
    ///
    ConditionalInInterpolation,
    /// An interpolated verbatim string spelled `@$"..."` rather than `$@"..."`, under a dialect
    /// before C# 8.0 (csc `CS8401`).
    ///
    AtDollarRequiresLaterVersion,
    /// A primary expression was expected, but the token there cannot begin one
    /// (ECMA-334 1st ed, 14.5).
    ExpressionExpected,
    /// A specific token the grammar required was not present.
    TokenExpected {
        /// The expected token's spelling, for example `]` or `:`.
        expected: &'static str,
    },
    /// A type was expected, for example inside `typeof( )` or after `as`
    /// (ECMA-334 1st ed, clause 11).
    TypeExpected,
    /// `CS8504`: an `is` had no PATTERN after it.
    ///
    /// **THE `is` AND `as` SIDES OF THE SAME GAP HAVE DIFFERENT CODES, AND BOTH ARE MEASURED.**
    /// `x as;` is `CS1031 Type expected` because `as` takes a type; `x is;` is this, because `is`
    /// takes a pattern and a pattern is more than a type. Reporting `CS1031` for both -- which is
    /// what this parser did while `is` could only carry a type -- sends the reader looking for a
    /// missing type name where a constant would also have done.
    PatternMissing,
    /// A statement was not terminated by the required `;` (clause 15).
    SemicolonExpected,
    /// A DECLARATION stood where an EMBEDDED statement was required -- the single statement of an
    /// `if`, `while`, `for`, `foreach`, `using`, `lock` or `else`, which opens no scope for a
    /// declaration to live in (clause 15.2).
    ///
    /// **REPORTED HERE ONLY FOR A USING DECLARATION**, which is the form that can otherwise
    /// SWALLOW the enclosing block: its body is "the rest of the block", and in an embedded
    /// position there is no block whose rest is its own. A local declaration in the same position
    /// is a pre-existing gap this parser still accepts.
    EmbeddedStatementCannotBeDeclaration,
    /// An anonymous method contains a yield statement (ECMA-334 4th ed 15.14, The yield statement).
    YieldInAnonymousMethod,
    /// A block or similar construct was not closed by the required `}`.
    CloseBraceExpected,
    /// CS0178: an implicit array rank contains a size expression.
    InvalidRankSpecifier,
    /// A token appeared in a class/struct/interface member declaration where a member name
    /// (or `operator`/`this`) was required, so it can begin no member (clause 17).
    InvalidTokenInMemberDeclaration {
        /// The offending token's source spelling, for example `}` or `;`.
        token: Box<str>,
    },
    /// A `partial` modifier stood somewhere other than immediately before the declaration's
    /// keyword (ECMA-334 4th ed 17.1.4). `partial public class C` is this; `public partial class C`
    /// is not.
    PartialModifierPosition,
    /// The same declaration modifier appeared twice (clause 10.2.2 / 17.2).
    DuplicateModifier {
        /// The repeated modifier's keyword, for example `public`.
        modifier: Box<str>,
    },
    /// A block was required (for example a `try`, `catch`, or `finally` body) but
    /// no `{` was found.
    OpenBraceExpected,
    /// A `try` block was followed by neither a `catch` nor a `finally` (15.10).
    ExpectedCatchOrFinally,
    /// A namespace member was expected to begin a type declaration but the
    /// `class`/`struct`/`interface`/`enum`/`delegate` keyword was missing (16.4).
    TypeDeclarationExpected,
    /// `CS1671`: a namespace declaration carried an attribute section or a modifier (16.2).
    ///
    /// **ONE PER OFFENDING ITEM, AT ITS OWN START** -- measured: `[Obsolete] public namespace N { }`
    /// draws TWO, at the `[` and at the `public`, not one for the declaration.
    ///
    ///
    NamespaceCannotHaveModifiersOrAttributes,
    /// `CS1730`: an `[assembly:]` or `[module:]` section appeared after a member (24.2).
    ///
    /// Measured: legal after `using` directives and `extern alias` declarations, illegal after a
    /// type OR a namespace -- which is exactly the condition the file-scoped-namespace work already
    /// tracks as `members_precede`. Reported at the TARGET keyword, not at the `[`.
    GlobalAttributeMustPrecedeMembers,
    /// An unrecognized global attribute target requires a warning in C# 2
    /// (ECMA-334 4th ed 24.2, Attribute specification).
    UnrecognizedGlobalAttributeTarget {
        /// The target name used in the attribute section.
        target: Box<str>,
    },
    /// `CS1529`: a `using` directive appeared after a statement, a type or a namespace in the same
    /// compilation unit (16.3).
    ///
    /// Reported at the `using` of each directive out of place, and the directive is then read and
    /// set aside, so the declarations after it still parse.
    UsingMustPrecedeMembers,
    /// `CS8915`: a `global using` directive (C# 10) followed an ordinary one in the same compilation
    /// unit. Reported at the `global` of each one out of order.
    GlobalUsingMustPrecedeUsings,
    /// `CS8914`: a `global using` directive (C# 10) was written inside a namespace declaration,
    /// block or file-scoped. Reported at its `global`.
    GlobalUsingInNamespace,
    /// `operator` was not followed by an overloadable operator (17.9).
    OverloadableOperatorExpected,
    /// A `foreach` header was missing the `in` keyword (15.8.4).
    InExpected,
    /// A post-1.0 operator (`=>`, `??`, `?.`, `?[`, `::`) was used while targeting a language
    /// version that predates it. Carries the feature's description and the version that introduced
    /// it, both already rendered to text (the lexer builds them from [`crate::version::Feature`]),
    /// so this stays decoupled from the version model.
    FeatureRequiresLaterVersion {
        /// The feature's noun phrase, e.g. "the null-coalescing operator '??'".
        feature: &'static str,
        /// The version that introduced it, as csc renders a REQUIRED version -- "2", "7.0".
        required: &'static str,
        /// The version being COMPILED, which selects the code and the message''s "in C# N".
        current: crate::version::LanguageVersion,
    },
    /// The selected dialect PERMITS this construct and this build cannot produce it: `LAM0001`,
    /// the other half of the two-bit rule in [`crate::version::Feature::gate_against`].
    ///
    /// **The message must NOT send the reader after a language version.** That is the whole reason
    /// this is not a `CS8022`: they already passed the version that permits the construct, so
    /// *"please use language version N or greater"* is advice they have already taken.
    ///
    FeatureNotInThisBuild {
        /// The construct's noun phrase, from [`crate::version::Feature::refusal_description`].
        feature: &'static str,
        /// The dialect that permits it. Naming it is the load-bearing half: without it the
        /// reader's first guess is the language version, which is the one thing that is not wrong.
        permitted_by: crate::version::LanguageVersion,
        /// What to write instead, appended as its own sentence, from
        /// [`crate::version::Feature::instead`].
        instead: Option<&'static str>,
    },
    /// A second file-scoped namespace declaration (`namespace N;`) appeared inside the first one's
    /// body (csc CS8954).
    ///
    OnlyOneFileScopedNamespace,
    /// A top-level statement written after a type or namespace declaration (csc CS8803).
    ///
    TopLevelStatementsMustPrecedeMembers,
    /// A file-scoped namespace declaration and a brace-delimited one were nested inside one another
    /// (csc CS8955), in either order.
    ///
    BothFileScopedAndNormalNamespaces,
    /// A file-scoped namespace declaration was preceded by a type or namespace declaration (csc
    /// CS8956).
    ///
    FileScopedNamespaceMustPrecedeMembers,
    /// An `__arglist` parameter marker appeared before other parameters; it must
    /// close the list (csc CS0257). Tokenized only under the typedref knob.
    ArglistMustBeLast,
    /// An `__arglist` parameter marker appeared in a declaration that cannot be
    /// vararg -- a delegate, an operator, or an indexer (csc CS1669).
    ArglistNotValidInThisContext,
    /// `CS4033`: the `await` operator outside an async method (ECMA-334 5th ed, 12.8.8.1).
    ///
    AwaitOutsideAsync,
    /// An await expression occurs in a non-async anonymous method (ECMA-334 5th ed 12.8.8.1, General).
    AwaitInNonAsyncAnonymousMethod,
    /// An await expression occurs in a lambda that is not async, in a method that is not async either
    /// (ECMA-334 5th ed 12.8.8.1, General).
    AwaitInNonAsyncLambda,
    /// `CS4003`: `await` used as a declared identifier inside an async method (12.8.8.1, which
    /// reserves the word there and offers `@await` as the escape).
    AwaitAsIdentifier,
    /// `CS1994`: the `async` modifier on a method with no body (`abstract async Task M();`).
    /// MEASURED: the one diagnostic csc reports for that program, text with a trailing period.
    AsyncRequiresBody,
    /// `CS4004`: `await` inside an `unsafe { }` block (measured). Parser-raised, because the
    /// parser lowers the block to a plain one and is the last stage that can see it.
    AwaitInUnsafe,
    /// CS0631 reports a `ref` or `out` modifier on an indexer parameter
    /// (ECMA-334 2nd ed 17.8, Indexers).
    InvalidIndexerParameterModifier,
    /// CS1551 reports an indexer with no parameters (ECMA-334 2nd ed 17.8, Indexers).
    EmptyIndexerParameterList,
    /// A subpattern name must be an identifier or a dotted sequence of
    /// identifiers (C# 10.0 proposal, Extended property patterns, Detailed design).
    InvalidPropertyPatternName,
    /// CS1073 points to the first unexpected token after a plain `_` or a positional
    /// pattern's designation, as in .NET's compilers (C# 8.0 proposal, Recursive
    /// Pattern Matching, Discard Pattern, and Positional Pattern).
    UnexpectedToken {
        /// The spelling of the unexpected token.
        token: Box<str>,
    },
    /// CS1627 reports a missing expression after `yield return`
    /// (ECMA-334 4th ed 15.14, The yield statement).
    MissingYieldExpression,
    /// The result type to print in CS1624 for the implicit entry point.
    TopLevelIterator(&'static str),
    /// Two lambda parameters declare the same name (C# 3.0 spec, 3.3, Declarations).
    DuplicateParameterName {
        /// This is the repeated name after the lexer decodes the identifier.
        name: Box<str>,
    },
    /// CS0027 marks `this` outside a method parameter list (C# 3.0 spec,
    /// 10.6.1, Method parameters).
    ThisParameterUnavailable,
    /// CS1100 names the member when `this` appears after the first parameter
    /// (C# 3.0 spec, 10.6.1, Method parameters).
    ReceiverNotFirst {
        /// The member name includes its explicit interface qualifier, if present.
        name: Box<str>,
    },
    /// A local function belongs to a block (ECMA-334 7th ed 13.6.4, Local
    /// function declarations). CS1106 marks its name because an extension
    /// method must belong to a static class (C# 3.0 spec, 10.6.9, Extension methods).
    LocalExtensionMethod,
    /// CS1107 marks a repeated parameter modifier (C# 3.0 spec, 10.6.1,
    /// Method parameters).
    RepeatedParameterModifier {
        /// The spelling of the repeated keyword.
        keyword: &'static str,
    },
    /// CS8328 marks the second of two incompatible modifiers (C# 3.0 spec,
    /// 10.6.1, Method parameters). A receiver can combine `this` with `ref`
    /// or `in` in the cases allowed by ECMA-334 7th ed 15.6.2.1, General.
    ConflictingParameterModifiers {
        /// The earlier modifier.
        first: &'static str,
        /// The modifier that conflicts with it.
        second: &'static str,
    },
    /// CS1104 marks a parameter array used as a receiver. Only a fixed
    /// parameter can carry `this` (C# 3.0 spec, 10.6.1, Method parameters).
    ParameterArrayReceiver,
    /// CS0439 marks an extern alias after a using directive, global attribute or member
    /// (ECMA-334 4th ed 16.1, Compilation units, and 16.2, Namespace declarations).
    ExternAliasMustComeFirst,
    /// The parser found an `extern` modifier on a declaration that cannot take it.
    InvalidExternModifier,
    /// The parser found a member that cannot appear directly in a namespace.
    InvalidNamespaceMember,
    /// An explicit target that the selected language version forbids on a type parameter.
    InvalidTypeParameterTarget {
        /// The target name in the section.
        target: Box<str>,
        /// Whether the target names another supported declaration location.
        recognized: bool,
    },
    /// An attribute section on a type parameter names a different declaration location.
    MisplacedTypeParameterTarget {
        /// The target name in the section.
        target: Box<str>,
    },
    /// An attribute section on a type parameter names an unknown location.
    UnrecognizedTypeParameterTarget {
        /// The target name in the section.
        target: Box<str>,
    },
    /// An anonymous method parameter carries an attribute section
    /// (ECMA-334 4th ed 14.5.15, Anonymous methods).
    AnonymousParameterAttribute,
    /// An anonymous method declares a parameter array
    /// (ECMA-334 4th ed 14.5.15.1, Anonymous method signatures).
    AnonymousParameterArray,
    /// An anonymous method parameter has a default value
    /// (ECMA-334 4th ed 14.5.15, Anonymous methods).
    AnonymousParameterDefault,
    /// CS0145 identifies a constant declaration without a value (ECMA-334 2nd ed 17.3, Constants).
    ConstFieldRequiresValue,
    /// CS1597 points to a semicolon after a method or accessor block
    /// (ECMA-334 2nd ed 17.5.8, Method body, and 17.6.2, Accessors).
    SemicolonAfterBlock,
    /// CS1022 points to a stray token after the last declaration
    /// (ECMA-334 2nd ed 16.1, Compilation units).
    TypeOrNamespaceExpected,
    /// A query body needs a final projection or grouping
    /// (C# 3.0 spec 7.15, Query expressions).
    QueryBodyIncomplete,
    /// The join clause lacks the word that introduces the first key.
    QueryOnExpected,
    /// The join clause lacks the word that separates its keys.
    QueryEqualsExpected,
    /// The group clause lacks the word that introduces the key.
    QueryByExpected,
    /// The range variable has an explicit type spelled `var`.
    QueryRangeVarType,
    /// A variance annotation appears outside an interface or delegate parameter list
    /// (C# 4.0 spec 13.1.3, Variant type parameter lists).
    InvalidVarianceModifier,
    /// CS8754 identifies a creation without a target type when a version
    /// error stops binding (C# 9 proposal, Target-typed new expressions).
    NoTargetTypeForNew,
    /// CS0106 identifies a modifier that the record declaration does not allow
    /// (C# 9 proposal, Records, and C# 10 proposal, Record structs).
    InvalidRecordModifier {
        /// The modifier as it appears in the source.
        modifier: &'static str,
    },
    /// CS8860 warns about the name introduced as a contextual keyword
    /// by the C# 9 proposal, Records.
    RecordAsTypeName,
}

/// The namespace a diagnostic code belongs to.
///
///
///
/// **The user-visible payoff is that the prefix says which kind of problem it is.** A `CS` code is a
/// statement about the language; a `LAM` code is a statement about this build's coverage, and the
/// second kind changes as the compiler grows where the first does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeNamespace {
    /// csc's namespace, for conditions csc also has.
    Cs,
    /// Lamella's, for conditions csc has no concept of.
    Lam,
}

impl CodeNamespace {
    /// The literal prefix that precedes the digits: `CS` or `LAM`.
    ///
    /// Chosen against the widths a Problems pane already carries -- `CS0649` and `CA1822` at six
    /// characters, `IDE0051` and `MSB3021` at seven -- so `LAM0001` costs nothing in a pane already
    /// sized for the built-in analyzers, and one character in raw terminal output where the path
    /// dominates the line anyway. Four digits rather than three because the extra character buys
    /// ranges (compiler coverage, backend, linker, runtime) and three would not.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            CodeNamespace::Cs => "CS",
            CodeNamespace::Lam => "LAM",
        }
    }
}



impl DiagnosticKind {
    /// Which namespace this kind's code belongs to.
    ///
    ///
    #[must_use]
    pub fn namespace(&self) -> CodeNamespace {
        match self {
            DiagnosticKind::FeatureNotInThisBuild { .. } => CodeNamespace::Lam,
            _ => CodeNamespace::Cs,
        }
    }

    /// The C# compiler code for this diagnostic, that is, the number `N` in
    /// `CSN`. Codes match the reference compiler where an equivalent exists.
    #[must_use]
    pub fn code(&self) -> u16 {
        match self {
            DiagnosticKind::VoidByReference => 1547,
            DiagnosticKind::UnterminatedDelimitedComment => 1035,
            DiagnosticKind::UnexpectedCharacter { .. }
            | DiagnosticKind::UnexpectedIdentifierEscape { .. } => 1056,
            DiagnosticKind::IntegerLiteralTooLarge => 1021,
            DiagnosticKind::RealLiteralOutOfRange { .. } => 594,
            DiagnosticKind::MalformedNumericLiteral => 1013,
            DiagnosticKind::UnrecognizedEscapeSequence => 1009,
            DiagnosticKind::NewlineInConstant => 1010,
            DiagnosticKind::EmptyCharacterLiteral => 1011,
            DiagnosticKind::TooManyCharactersInCharacterLiteral => 1012,
            DiagnosticKind::UnterminatedStringLiteral => 1039,
            DiagnosticKind::IdentifierExpected => 1001,
            DiagnosticKind::PreprocessorDirectiveExpected => 1024,
            DiagnosticKind::FileDirectiveAfterFirstToken => 9297,
            DiagnosticKind::FileDirectiveOutsideFileBasedProgram => 9298,
            DiagnosticKind::ShebangOutsideFileBasedProgram => 9314,
            DiagnosticKind::DuplicateNullSuppression => 8715,
            DiagnosticKind::EndOfLineExpected => 1025,
            DiagnosticKind::TupleTooFewElements => 8124,
            DiagnosticKind::InvalidTupleElementName(error) => error.code(),
            DiagnosticKind::TupleElementNameInDeconstruction => 8187,
            DiagnosticKind::ValueExpectedInElementAccess => 443,
            DiagnosticKind::NonTrailingNamedArgument => 1738,
            DiagnosticKind::CloseParenExpected => 1026,
            DiagnosticKind::EndIfDirectiveExpected => 1027,
            DiagnosticKind::UnexpectedDirective => 1028,
            DiagnosticKind::ErrorDirective { .. } => 1029,
            DiagnosticKind::UnrecognizedPragma => 1633,
            DiagnosticKind::NullableSettingExpected => 8637,
            DiagnosticKind::NullableTargetExpected => 8668,
            DiagnosticKind::WarningDirective { .. } => 1030,
            DiagnosticKind::SymbolAfterFirstToken => 1032,
            DiagnosticKind::EndRegionDirectiveExpected => 1038,
            DiagnosticKind::DirectiveNotFirstOnLine => 1040,
            DiagnosticKind::InvalidPreprocessorExpression => 1517,
            DiagnosticKind::InvalidLineDirective => 1576,
            DiagnosticKind::UnrecognizedLineIndicator => 1576,
            DiagnosticKind::LineNumberOutOfRange => 1687,
            DiagnosticKind::ExpectedExpression => 1733,
            DiagnosticKind::InterpolationCloseDelimiterExpected => 8076,
            DiagnosticKind::DuplicateAccessor => 1007,
            DiagnosticKind::InitAccessorOnStaticMember => 8856,
            DiagnosticKind::UnescapedCloseBraceInInterpolation => 8086,
            DiagnosticKind::EmptyFormatSpecifier => 8089,
            DiagnosticKind::ConditionalInInterpolation => 8361,
            DiagnosticKind::AtDollarRequiresLaterVersion => 8401,
            DiagnosticKind::ExpressionExpected => 1525,
            DiagnosticKind::TokenExpected { .. } => 1003,
            DiagnosticKind::TypeExpected => 1031,
            DiagnosticKind::PatternMissing => 8504,
            DiagnosticKind::SemicolonExpected => 1002,
            DiagnosticKind::EmbeddedStatementCannotBeDeclaration => 1023,
            DiagnosticKind::YieldInAnonymousMethod => 1621,
            DiagnosticKind::CloseBraceExpected => 1513,
            DiagnosticKind::InvalidRankSpecifier => 178,
            DiagnosticKind::InvalidTokenInMemberDeclaration { .. } => 1519,
            DiagnosticKind::DuplicateModifier { .. } => 1004,
            DiagnosticKind::PartialModifierPosition => 267,
            DiagnosticKind::OpenBraceExpected => 1514,
            DiagnosticKind::ExpectedCatchOrFinally => 1524,
            DiagnosticKind::TypeDeclarationExpected => 1518,
            DiagnosticKind::NamespaceCannotHaveModifiersOrAttributes => 1671,
            DiagnosticKind::GlobalAttributeMustPrecedeMembers => 1730,
            DiagnosticKind::UnrecognizedGlobalAttributeTarget { .. } => 658,
            DiagnosticKind::UsingMustPrecedeMembers => 1529,
            DiagnosticKind::GlobalUsingMustPrecedeUsings => 8915,
            DiagnosticKind::GlobalUsingInNamespace => 8914,
            DiagnosticKind::OverloadableOperatorExpected => 1037,
            DiagnosticKind::InExpected => 1515,
            DiagnosticKind::FeatureRequiresLaterVersion { current, .. } => current.feature_gate_code(),
            DiagnosticKind::FeatureNotInThisBuild { .. } => 1,
            DiagnosticKind::OnlyOneFileScopedNamespace => 8954,
            DiagnosticKind::TopLevelStatementsMustPrecedeMembers => 8803,
            DiagnosticKind::BothFileScopedAndNormalNamespaces => 8955,
            DiagnosticKind::FileScopedNamespaceMustPrecedeMembers => 8956,
            DiagnosticKind::ArglistMustBeLast => 257,
            DiagnosticKind::ArglistNotValidInThisContext => 1669,
            DiagnosticKind::AwaitOutsideAsync => 4033,
            DiagnosticKind::AwaitInNonAsyncAnonymousMethod => 4034,
            DiagnosticKind::AwaitInNonAsyncLambda => 4034,
            DiagnosticKind::AwaitAsIdentifier => 4003,
            DiagnosticKind::AsyncRequiresBody => 1994,
            DiagnosticKind::AwaitInUnsafe => 4004,
            DiagnosticKind::InvalidIndexerParameterModifier => 631,
            DiagnosticKind::EmptyIndexerParameterList => 1551,
            DiagnosticKind::InvalidPropertyPatternName => 8918,
            DiagnosticKind::UnexpectedToken { .. } => 1073,
            DiagnosticKind::MissingYieldExpression => 1627,
            DiagnosticKind::TopLevelIterator(_) => 1624,
            DiagnosticKind::DuplicateParameterName { .. } => 100,
            DiagnosticKind::ThisParameterUnavailable => 27,
            DiagnosticKind::ReceiverNotFirst { .. } => 1100,
            DiagnosticKind::LocalExtensionMethod => 1106,
            DiagnosticKind::RepeatedParameterModifier { .. } => 1107,
            DiagnosticKind::ConflictingParameterModifiers { .. } => 8328,
            DiagnosticKind::ParameterArrayReceiver => 1104,
            DiagnosticKind::ExternAliasMustComeFirst => 439,
            DiagnosticKind::InvalidExternModifier => 106,
            DiagnosticKind::InvalidNamespaceMember => 116,
            DiagnosticKind::InvalidTypeParameterTarget { recognized, .. } => {
                if *recognized { 657 } else { 658 }
            }
            DiagnosticKind::MisplacedTypeParameterTarget { .. } => 657,
            DiagnosticKind::UnrecognizedTypeParameterTarget { .. } => 658,
            DiagnosticKind::AnonymousParameterAttribute => 7014,
            DiagnosticKind::AnonymousParameterArray => 1670,
            DiagnosticKind::AnonymousParameterDefault => 1065,
            DiagnosticKind::ConstFieldRequiresValue => 145,
            DiagnosticKind::SemicolonAfterBlock => 1597,
            DiagnosticKind::TypeOrNamespaceExpected => 1022,
            DiagnosticKind::QueryBodyIncomplete => 742,
            DiagnosticKind::QueryOnExpected => 743,
            DiagnosticKind::QueryEqualsExpected => 744,
            DiagnosticKind::QueryByExpected => 745,
            DiagnosticKind::QueryRangeVarType => 1949,
            DiagnosticKind::InvalidVarianceModifier => 1960,
            DiagnosticKind::NoTargetTypeForNew => 8754,
            DiagnosticKind::InvalidRecordModifier { .. } => 106,
            DiagnosticKind::RecordAsTypeName => 8860,
        }
    }

    /// Whether this diagnostic stops compilation.
    #[must_use]
    pub fn severity(&self) -> Severity {
        match self {
            DiagnosticKind::UnrecognizedPragma | DiagnosticKind::WarningDirective { .. } => {
                Severity::Warning
            }
            DiagnosticKind::LineNumberOutOfRange => Severity::Warning,
            DiagnosticKind::UnrecognizedGlobalAttributeTarget { .. } => Severity::Warning,
            DiagnosticKind::UnrecognizedLineIndicator => Severity::Warning,
            DiagnosticKind::MisplacedTypeParameterTarget { .. } => Severity::Warning,
            DiagnosticKind::UnrecognizedTypeParameterTarget { .. } => Severity::Warning,
            DiagnosticKind::RecordAsTypeName => Severity::Warning,
            _ => Severity::Error,
        }
    }

    /// Whether the reference compiler reports this error when it binds the program rather than
    /// when it parses it.
    ///
    /// The parser raises the four `await` errors because it knows whether the
    /// function around an `await` is async, and whether an `unsafe` block encloses it. The
    /// reference compiler raises them when it binds the `await`, and it does not bind a program
    /// that has a syntax error. So beside a syntax error none of them is reported.
    #[must_use]
    pub fn is_reported_when_binding(&self) -> bool {
        matches!(
            self,
            DiagnosticKind::AwaitOutsideAsync
                | DiagnosticKind::AwaitInNonAsyncAnonymousMethod
                | DiagnosticKind::AwaitInNonAsyncLambda
                | DiagnosticKind::AwaitInUnsafe
        ) || self.is_target_typed_new_error()
    }
}

impl fmt::Display for DiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiagnosticKind::VoidByReference => {
                f.write_str("Keyword 'void' cannot be used in this context")
            }
            DiagnosticKind::UnterminatedDelimitedComment => f.write_str("End-of-comment expected"),
            DiagnosticKind::UnexpectedCharacter { character } => {
                write!(f, "Unexpected character '{character}'")
            }
            DiagnosticKind::UnexpectedIdentifierEscape { spelling } => {
                write!(f, "Unexpected character '{spelling}'")
            }
            DiagnosticKind::IntegerLiteralTooLarge => f.write_str("Integer constant is too large"),
            DiagnosticKind::RealLiteralOutOfRange { type_name } => write!(
                f,
                "Floating-point constant is outside the range of type '{type_name}'"
            ),
            DiagnosticKind::MalformedNumericLiteral => f.write_str("Invalid number"),
            DiagnosticKind::UnrecognizedEscapeSequence => f.write_str("Unrecognized escape sequence"),
            DiagnosticKind::NewlineInConstant => f.write_str("Newline in constant"),
            DiagnosticKind::EmptyCharacterLiteral => f.write_str("Empty character literal"),
            DiagnosticKind::TooManyCharactersInCharacterLiteral => {
                f.write_str("Too many characters in character literal")
            }
            DiagnosticKind::UnterminatedStringLiteral => {
                f.write_str("Unterminated string literal")
            }
            DiagnosticKind::IdentifierExpected => f.write_str("Identifier expected"),
            DiagnosticKind::PreprocessorDirectiveExpected => {
                f.write_str("Preprocessor directive expected")
            }
            DiagnosticKind::FileDirectiveAfterFirstToken => {
                f.write_str("'#:' directives cannot be after first token in file")
            }
            DiagnosticKind::FileDirectiveOutsideFileBasedProgram => f.write_str(
                "'#:' directives can be only used in file-based programs \
                 ('-features:FileBasedProgram')",
            ),
            DiagnosticKind::ShebangOutsideFileBasedProgram => {
                f.write_str("'#!' directives can be only used in scripts or file-based programs")
            }
            DiagnosticKind::DuplicateNullSuppression => {
                f.write_str("Duplicate null suppression operator ('!')")
            }
            DiagnosticKind::EndOfLineExpected => {
                f.write_str("Single-line comment or end-of-line expected")
            }
            DiagnosticKind::TupleTooFewElements => {
                f.write_str("Tuple must contain at least two elements.")
            }
            DiagnosticKind::InvalidTupleElementName(error) => error.fmt(f),
            DiagnosticKind::TupleElementNameInDeconstruction => {
                f.write_str("Tuple element names are not permitted on the left of a deconstruction.")
            }
            DiagnosticKind::ValueExpectedInElementAccess => {
                f.write_str("Syntax error; value expected")
            }
            DiagnosticKind::NonTrailingNamedArgument => f.write_str(
                "Named argument specifications must appear after all fixed arguments have been \
                 specified. Please use language version 7.2 or greater to allow non-trailing \
                 named arguments.",
            ),
            DiagnosticKind::CloseParenExpected => f.write_str(") expected"),
            DiagnosticKind::EndIfDirectiveExpected => f.write_str("#endif directive expected"),
            DiagnosticKind::UnexpectedDirective => f.write_str("Unexpected preprocessor directive"),
            DiagnosticKind::ErrorDirective { message } => write!(f, "#error: '{message}'"),
            DiagnosticKind::UnrecognizedPragma => f.write_str("Unrecognized #pragma directive"),
            DiagnosticKind::NullableSettingExpected => {
                f.write_str("Expected 'enable', 'disable', or 'restore'")
            }
            DiagnosticKind::NullableTargetExpected => {
                f.write_str("Expected 'warnings', 'annotations', or end of directive")
            }
            DiagnosticKind::WarningDirective { message } => write!(f, "#warning: '{message}'"),
            DiagnosticKind::SymbolAfterFirstToken => {
                f.write_str("Cannot define/undefine preprocessor symbols after first token in file")
            }
            DiagnosticKind::EndRegionDirectiveExpected => {
                f.write_str("#endregion directive expected")
            }
            DiagnosticKind::DirectiveNotFirstOnLine => f.write_str(
                "Preprocessor directives must appear as the first non-whitespace character on a line",
            ),
            DiagnosticKind::InvalidPreprocessorExpression => {
                f.write_str("Invalid preprocessor expression")
            }
            DiagnosticKind::InvalidLineDirective => {
                f.write_str("The line number specified for #line directive is missing or invalid")
            }
            DiagnosticKind::UnrecognizedLineIndicator => f.write_str("Unrecognized name in #line directive"),
            DiagnosticKind::LineNumberOutOfRange => {
                f.write_str("The line number specified for #line directive is out of range")
            }
            DiagnosticKind::ExpectedExpression => f.write_str("Expected expression"),
            DiagnosticKind::DuplicateAccessor => f.write_str("Property accessor already defined"),
            DiagnosticKind::InitAccessorOnStaticMember => {
                f.write_str("The 'init' accessor is not valid on static members")
            }
            DiagnosticKind::InterpolationCloseDelimiterExpected => f.write_str(
                "Missing close delimiter '}' for interpolated expression started with '{'.",
            ),
            DiagnosticKind::UnescapedCloseBraceInInterpolation => f.write_str(
                "A '}' character must be escaped (by doubling) in an interpolated string.",
            ),
            DiagnosticKind::EmptyFormatSpecifier => f.write_str("Empty format specifier."),
            DiagnosticKind::ConditionalInInterpolation => f.write_str(
                concat!(
                    "A conditional expression cannot be used directly in a string ",
                    "interpolation because the ':' ends the interpolation. ",
                    "Parenthesize the conditional expression.",
                ),
            ),
            DiagnosticKind::AtDollarRequiresLaterVersion => f.write_str(
                concat!(
                    "To use '@$' instead of '$@' for an interpolated verbatim string, ",
                    "please use language version '8.0' or greater.",
                ),
            ),
            DiagnosticKind::ExpressionExpected => f.write_str("Invalid expression term"),
            DiagnosticKind::TokenExpected { expected } => {
                write!(f, "Syntax error, '{expected}' expected")
            }
            DiagnosticKind::TypeExpected => f.write_str("Type expected"),
            DiagnosticKind::PatternMissing => f.write_str("Pattern missing"),
            DiagnosticKind::SemicolonExpected => f.write_str("; expected"),
            DiagnosticKind::EmbeddedStatementCannotBeDeclaration => {
                f.write_str("Embedded statement cannot be a declaration or labeled statement")
            }
            DiagnosticKind::YieldInAnonymousMethod => {
                f.write_str("The yield statement cannot be used inside an anonymous method or lambda expression")
            }
            DiagnosticKind::CloseBraceExpected => f.write_str("} expected"),
            DiagnosticKind::InvalidRankSpecifier => {
                f.write_str("Invalid rank specifier: expected ',' or ']'")
            }
            DiagnosticKind::InvalidTokenInMemberDeclaration { token } => {
                write!(f, "Invalid token '{token}' in a member declaration")
            }
            DiagnosticKind::DuplicateModifier { modifier } => {
                write!(f, "Duplicate '{modifier}' modifier")
            }
            DiagnosticKind::PartialModifierPosition => f.write_str(
                "The 'partial' modifier can only appear immediately before 'class', 'record', \
                 'struct', 'interface', 'event', an instance constructor name, or a method or \
                 property return type",
            ),
            DiagnosticKind::OpenBraceExpected => f.write_str("{ expected"),
            DiagnosticKind::ExpectedCatchOrFinally => {
                f.write_str("Expected catch or finally")
            }
            DiagnosticKind::TypeDeclarationExpected => {
                f.write_str("Expected class, delegate, enum, interface, or struct")
            }
            DiagnosticKind::NamespaceCannotHaveModifiersOrAttributes => {
                f.write_str("A namespace declaration cannot have modifiers or attributes")
            }
            DiagnosticKind::GlobalAttributeMustPrecedeMembers => f.write_str(
                "Assembly and module attributes must precede all other elements defined in a \
                 file except using clauses and extern alias declarations",
            ),
            DiagnosticKind::UnrecognizedGlobalAttributeTarget { target } => write!(
                f, "'{target}' is not a recognized global attribute location. \
                    All attributes in this section will be ignored."
            ),
            DiagnosticKind::UsingMustPrecedeMembers => f.write_str(
                "A using clause must precede all other elements defined in the namespace except \
                 extern alias declarations",
            ),
            DiagnosticKind::GlobalUsingMustPrecedeUsings => f.write_str(
                "A global using directive must precede all non-global using directives.",
            ),
            DiagnosticKind::GlobalUsingInNamespace => f.write_str(
                "A global using directive cannot be used in a namespace declaration.",
            ),
            DiagnosticKind::OverloadableOperatorExpected => {
                f.write_str("Overloadable operator expected")
            }
            DiagnosticKind::InExpected => f.write_str("'in' expected"),
            DiagnosticKind::FeatureRequiresLaterVersion {
                feature,
                required,
                current,
            } => {
                write!(
                    f,
                    "Feature '{feature}' is not available in C# {}. Please use language version {required} or greater.",
                    current.message_name()
                )
            }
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
            DiagnosticKind::OnlyOneFileScopedNamespace => {
                f.write_str("Source file can only contain one file-scoped namespace declaration.")
            }
            DiagnosticKind::TopLevelStatementsMustPrecedeMembers => f.write_str(
                "Top-level statements must precede namespace and type declarations.",
            ),
            DiagnosticKind::BothFileScopedAndNormalNamespaces => f.write_str(
                "Source file can not contain both file-scoped and normal namespace declarations.",
            ),
            DiagnosticKind::FileScopedNamespaceMustPrecedeMembers => {
                f.write_str("File-scoped namespace must precede all other members in a file.")
            }
            DiagnosticKind::ArglistMustBeLast => {
                write!(
                    f,
                    "An __arglist parameter must be the last parameter in a parameter list"
                )
            }
            DiagnosticKind::ArglistNotValidInThisContext => {
                write!(f, "__arglist is not valid in this context")
            }
            DiagnosticKind::AwaitOutsideAsync => f.write_str(
                "The 'await' operator can only be used within an async method. Consider marking \
                 this method with the 'async' modifier and changing its return type to 'Task'.",
            ),
            DiagnosticKind::AwaitInNonAsyncAnonymousMethod => f.write_str(
                "The 'await' operator can only be used within an async anonymous method. Consider \
                 marking this anonymous method with the 'async' modifier.",
            ),
            DiagnosticKind::AwaitInNonAsyncLambda => f.write_str(
                "The 'await' operator can only be used within an async lambda expression. Consider \
                 marking this lambda expression with the 'async' modifier.",
            ),
            DiagnosticKind::AwaitAsIdentifier => f.write_str(
                "'await' cannot be used as an identifier within an async method or lambda expression",
            ),
            DiagnosticKind::AsyncRequiresBody => {
                f.write_str("The 'async' modifier can only be used in methods that have a body.")
            }
            DiagnosticKind::AwaitInUnsafe => f.write_str("Cannot await in an unsafe context"),
            DiagnosticKind::InvalidIndexerParameterModifier => {
                f.write_str("ref and out are not valid in this context")
            }
            DiagnosticKind::EmptyIndexerParameterList => {
                f.write_str("Indexers must have at least one parameter")
            }
            DiagnosticKind::InvalidPropertyPatternName => {
                f.write_str("Identifier or a simple member access expected.")
            }
            DiagnosticKind::UnexpectedToken { token } => write!(f, "Unexpected token '{token}'"),
            DiagnosticKind::MissingYieldExpression => {
                f.write_str("Expression expected after yield return")
            }
            DiagnosticKind::TopLevelIterator(ty) => write!(
                f, "The body of '{}' cannot be an iterator block because '{ty}' is not an iterator interface type",
                crate::ast::TOP_LEVEL_ENTRY_POINT_DISPLAY
            ),
            DiagnosticKind::DuplicateParameterName { name } => {
                write!(f, "The parameter name '{name}' is a duplicate")
            }
            DiagnosticKind::ThisParameterUnavailable => {
                f.write_str("Keyword 'this' is not available in the current context")
            }
            DiagnosticKind::ReceiverNotFirst { name } => write!(
                f,
                "Method '{name}' has a parameter modifier 'this' which is not on the first parameter"
            ),
            DiagnosticKind::LocalExtensionMethod => {
                f.write_str("Extension method must be defined in a non-generic static class")
            }
            DiagnosticKind::RepeatedParameterModifier { keyword } => {
                write!(f, "A parameter can only have one '{keyword}' modifier")
            }
            DiagnosticKind::ConflictingParameterModifiers { first, second } => {
                write!(f, " The parameter modifier '{second}' cannot be used with '{first}'")
            }
            DiagnosticKind::ParameterArrayReceiver => {
                f.write_str("A parameter array cannot be used with 'this' modifier on an extension method")
            }
            DiagnosticKind::ExternAliasMustComeFirst => f.write_str(
                "An extern alias declaration must precede all other elements defined in the namespace",
            ),
            DiagnosticKind::InvalidExternModifier => f.write_str("The modifier 'extern' is not valid for this item"),
            DiagnosticKind::InvalidNamespaceMember => f.write_str(
                "A namespace cannot directly contain members such as fields, methods or statements",
            ),
            DiagnosticKind::InvalidTypeParameterTarget { target, .. } => write!(
                f, "'{target}' is not a valid attribute location on a type parameter in this language version.",
            ),
            DiagnosticKind::MisplacedTypeParameterTarget { target } => write!(
                f, "'{target}' is not a valid attribute location for this declaration. Valid attribute \
                    locations for this declaration are 'typevar'. All attributes in this block will be ignored.",
            ),
            DiagnosticKind::UnrecognizedTypeParameterTarget { target } => write!(
                f, "'{target}' is not a recognized attribute location. Valid attribute locations for \
                    this declaration are 'typevar'. All attributes in this block will be ignored.",
            ),
            DiagnosticKind::AnonymousParameterAttribute => f.write_str("Attributes are not valid in this context."),
            DiagnosticKind::AnonymousParameterArray => f.write_str("params is not valid in this context"),
            DiagnosticKind::AnonymousParameterDefault => f.write_str("Default values are not valid in this context."),
            DiagnosticKind::ConstFieldRequiresValue => {
                f.write_str("A const field requires a value to be provided")
            }
            DiagnosticKind::SemicolonAfterBlock => {
                f.write_str("Semicolon after method or accessor block is not valid")
            }
            DiagnosticKind::TypeOrNamespaceExpected => {
                f.write_str("Type or namespace definition, or end-of-file expected")
            }
            DiagnosticKind::QueryBodyIncomplete => f.write_str("A query body must end with a select clause or a group clause"),
            DiagnosticKind::QueryOnExpected => f.write_str("Expected contextual keyword 'on'"),
            DiagnosticKind::QueryEqualsExpected => f.write_str("Expected contextual keyword 'equals'"),
            DiagnosticKind::QueryByExpected => f.write_str("Expected contextual keyword 'by'"),
            DiagnosticKind::QueryRangeVarType => f.write_str("The contextual keyword 'var' cannot be used in a range variable declaration"),
            DiagnosticKind::InvalidVarianceModifier => f.write_str("Invalid variance modifier. Only interface and delegate type parameters can be specified as variant."),
            DiagnosticKind::NoTargetTypeForNew => f.write_str("There is no target type for 'new()'"),
            DiagnosticKind::InvalidRecordModifier { modifier } => {
                write!(f, "The modifier '{modifier}' is not valid for this item")
            }
            DiagnosticKind::RecordAsTypeName => f.write_str("Types and aliases should not be named 'record'."),
        }
    }
}

/// A diagnostic: what went wrong ([`DiagnosticKind`]) and where ([`Span`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// The specific problem.
    pub kind: DiagnosticKind,
    /// The source location the diagnostic refers to.
    pub span: Span,
}

impl Diagnostic {
    /// Creates a diagnostic of `kind` at `span`.
    #[must_use]
    pub fn new(kind: DiagnosticKind, span: Span) -> Diagnostic {
        Diagnostic { kind, span }
    }

    /// The C# compiler code (`CSxxxx`) for this diagnostic.
    #[must_use]
    pub fn code(&self) -> u16 {
        self.kind.code()
    }

    /// This diagnostic's severity.
    #[must_use]
    pub fn severity(&self) -> Severity {
        self.kind.severity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn codes_match_the_reference_compiler() {
        assert_eq!(DiagnosticKind::UnterminatedDelimitedComment.code(), 1035);
        assert_eq!(
            DiagnosticKind::UnexpectedCharacter { character: '#' }.code(),
            1056
        );
        assert_eq!(
            DiagnosticKind::RealLiteralOutOfRange { type_name: "float" }.code(),
            594
        );
    }

    #[test]
    fn lexical_diagnostics_are_errors() {
        assert_eq!(
            DiagnosticKind::UnterminatedDelimitedComment.severity(),
            Severity::Error
        );
        assert_eq!(
            DiagnosticKind::RealLiteralOutOfRange { type_name: "float" }.severity(),
            Severity::Error
        );
    }

    #[test]
    fn messages_render_their_detail() {
        let unexpected = DiagnosticKind::UnexpectedCharacter { character: '#' };
        assert_eq!(format!("{unexpected}"), "Unexpected character '#'");
        let out_of_range = DiagnosticKind::RealLiteralOutOfRange {
            type_name: "decimal",
        };
        assert_eq!(
            format!("{out_of_range}"),
            "Floating-point constant is outside the range of type 'decimal'"
        );
        assert_eq!(
            format!("{}", DiagnosticKind::UnterminatedDelimitedComment),
            "End-of-comment expected"
        );
    }
}
