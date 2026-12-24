//! The scanner: turning C# source text into a token stream.

use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::span::Span;
use crate::token::{
    IntegerSuffix, InterpolatedHole, InterpolatedPart, InterpolatedString, Keyword, Punctuator,
    RealSuffix, Token, TokenKind, TypedRefKeyword,
};
use crate::version::{Feature, FeatureGate, LanguageVersion};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The result of scanning a source file: the full token stream (ending in one
/// [`TokenKind::EndOfFile`]) and any diagnostics gathered along the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokenized {
    /// Every token in source order, trivia included, ending in `EndOfFile`.
    pub tokens: Vec<Token>,
    /// Lexical diagnostics, in source order.
    pub diagnostics: Vec<Diagnostic>,
    /// The preprocessor symbols defined by `#define` and not later `#undef`'d (9.5.3) -- the
    /// set a `[Conditional("X")]` call is checked against to decide inclusion (24.4.2).
    pub defined_symbols: BTreeSet<Box<str>>,
    /// Every `#:` file-based-app directive in this file, in source order. Empty unless
    /// [`LexOptions::file_based`] is on, since the directives are an error otherwise.
    pub file_directives: Vec<FileDirective>,
    /// Every `#pragma warning disable|restore` in this file, in source order.
    ///
    /// **THE LEXER CANNOT APPLY THESE ITSELF, WHICH IS WHY THEY TRAVEL.** The warnings a pragma
    /// suppresses are the BINDER's (`CS0169`, `CS0649`, ...), reported long after scanning, and
    /// they are suppressed by POSITION rather than by file -- a `restore` half way down puts the
    /// warning back for everything below it. So the directives ride out to the compilation, which
    /// is the one place that has both the regions and the diagnostics.
    pub pragma_warnings: Vec<PragmaWarning>,
    /// Every `#nullable` directive in an included region of this file, in source order. They
    /// travel to the compilation for the reason pragmas do: the warning they govern, CS8632 for
    /// an annotation outside an annotations context, is the binder's and is decided by position.
    pub nullable_directives: Vec<NullableDirective>,
}

/// A change to the location reported for lines following an active `#line` directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineDirective {
    /// Byte offset of the directive's number sign.
    pub position: u32,
    /// The significant decimal digits of the next line's number, or `None` for physical lines.
    pub line: Option<Span>,
    /// The effective file name inside its quotes, or `None` for the original source file.
    pub file: Option<Span>,
}

/// One `#:` file-based-app directive: its name and everything after it on the line.
///
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDirective {
    /// The offset of the `#`.
    pub position: u32,
    /// The name between `#:` and the first following white space -- `package`, `property`, and so
    /// on. Case is preserved: the tooling that reads these matches case-sensitively.
    pub name: Box<str>,
    /// Everything after the name on the line, trimmed at both ends and otherwise VERBATIM.
    ///
    /// Not tokenized, and it cannot be: a documented `#:property` value is
    /// `$([MSBuild]::ValueOrDefault('$(LOG_LEVEL)', 'Information'))`, which carries parens,
    /// quotes, `::` and a comma.
    pub argument: Box<str>,
}

/// One `#pragma warning disable|restore`, and the position it takes effect from (9.5.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PragmaWarning {
    /// The offset the directive starts at; it governs everything from here to the next one.
    pub position: u32,
    /// `true` for `disable`, `false` for `restore`.
    pub disable: bool,
    /// The warning numbers named, or EMPTY for the bare form that means every warning -- which is
    /// what `#pragma warning disable` with no list does, measured against csc.
    pub codes: Vec<u16>,
}

/// One `#nullable` directive (C# 8.0), and the position it takes effect from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NullableDirective {
    /// The offset of the `#`; the directive governs everything from here to the next one.
    pub position: u32,
    /// What it does to the contexts it names.
    pub setting: NullableSetting,
    /// Which contexts it names.
    pub target: NullableTarget,
}

/// A `#nullable` directive's setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullableSetting {
    /// `enable`.
    Enable,
    /// `disable`.
    Disable,
    /// `restore`: back to the compilation's own setting, [`LexOptions::nullable`].
    Restore,
}

/// The contexts a `#nullable` directive sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullableTarget {
    /// Neither word was written: both contexts.
    Both,
    /// `annotations`: whether `T?` over a reference type is an annotation or a CS8632 warning.
    Annotations,
    /// `warnings`: whether nullable warnings are reported.
    Warnings,
}

/// A compilation's own nullable context -- csc's `/nullable` -- which each file starts in and
/// which `#nullable restore` returns to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NullableOption {
    /// Neither annotations nor warnings: csc's default.
    #[default]
    Disable,
    /// Annotations and warnings.
    Enable,
    /// Annotations only.
    Annotations,
    /// Warnings only.
    Warnings,
}

impl NullableOption {
    /// Whether this setting enables annotations.
    #[must_use]
    pub fn annotations(self) -> bool {
        matches!(self, NullableOption::Enable | NullableOption::Annotations)
    }
}

/// One file's nullable context (C# 8.0): the compilation's own setting and the file's `#nullable`
/// directives, which between them say whether annotations are enabled at each position.
///
/// It rides the [`CompilationUnit`](crate::ast::CompilationUnit), as the `#define` set does,
/// because what it governs is decided by the binder: whether a `?` over a reference type is an
/// annotation, a CS8632 warning, or (before C# 8.0) a CS8370 error depends on where the `?` is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NullableContext {
    /// The compilation's setting, csc's `/nullable`: the file starts in it, and `#nullable
    /// restore` returns to it.
    pub option: NullableOption,
    /// The file's `#nullable` directives in its included regions, in source order.
    pub directives: Vec<NullableDirective>,
}

impl NullableContext {
    /// Whether nullable annotations are enabled at `position`: the compilation's option, changed
    /// by each directive that starts at or before `position`, in order.
    #[must_use]
    pub fn annotations_enabled_at(&self, position: u32) -> bool {
        let mut annotations = self.option.annotations();
        for directive in self.directives.iter().take_while(|directive| directive.position <= position) {
            if matches!(directive.target, NullableTarget::Both | NullableTarget::Annotations) {
                annotations = match directive.setting {
                    NullableSetting::Enable => true,
                    NullableSetting::Disable => false,
                    NullableSetting::Restore => self.option.annotations(),
                };
            }
        }
        annotations
    }
}

/// Scans `source` into a complete [`Tokenized`] stream.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Normalization {
    /// Raw code points -- the Roslyn/csc behaviour. The default.
    #[default]
    None,
    /// Unicode Normalization Form C, per ECMA-334 9.4.2.
    Nfc,
}

/// What the compilation produces -- csc's `/target:`.
///
/// **THIS IS NOT A DIALECT KNOB AND IT RIDES [`LexOptions`] FOR THE REASON `unsafe_code` DOES**:
/// the front end threads one options value, so a driver switch becomes a field rather than a
/// parameter on every `*_with` entry point.
///
///
/// The distinction only holds where the driver was TOLD: `Inferred` cannot demand an entry point,
/// so `CS5001` is reported for an explicit executable target and never for an inferred one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputKind {
    /// No `/target:` was given: the output kind follows from the sources.
    #[default]
    Inferred,
    /// `/target:exe`, and `/target:winexe`.
    ///
    Executable,
    /// `/target:library`.
    Library,
}

/// The lexer-level dialect knobs, gathered so they thread through the front end as one
/// value (and so a new knob is a field, not another parameter on every `*_with`).
///
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LexOptions {
    /// Preprocessor symbols defined before scanning (9.5.3) -- csc's `/define:A;B`. `#if` sees
    /// them (so a capability profile gates source with `#if NETMFv4_4` etc.), and an in-source
    /// `#undef` can still remove one. Empty by default; the driver fills it from `/define`. (This
    /// field makes `LexOptions` non-`Copy`, so it threads by move/clone rather than copy.)
    pub defines: BTreeSet<Box<str>>,
    /// How identifiers are folded for comparison (9.4.2).
    pub normalization: Normalization,
    /// Whether the undocumented csc operators `__makeref`/`__refvalue`/`__reftype` are
    /// recognized as [`TypedRefKeyword`]s. Off in strict ISO-1 (they are not ECMA-334);
    /// on for csc parity, where they lower to `mkrefany`/`refanyval`/`refanytype`.
    pub typedref: bool,
    /// The language version being compiled. Defaults to [`LanguageVersion::CSharp1`] (the only
    /// implemented one). A post-1.0 operator (`=>`/`??`/`?.`/`?[`/`::`) under a version that
    /// predates it is rejected with a `Feature requires C# N` diagnostic instead of munching as
    /// the 1.0 tokens it would otherwise split into (so the error names the feature, not `=` `>`).
    pub version: LanguageVersion,
    /// Whether this compilation is a FILE-BASED PROGRAM -- csc's `-features:FileBasedProgram`.
    ///
    ///
    /// It follows the INPUT KIND rather than the file count: a single `.cs` run or built
    /// directly is a file-based program, and a project is not one however few files it lists.
    pub file_based: bool,
    /// Whether unsafe code is permitted -- csc's `/unsafe`. **Off by default, as csc's is**: an
    /// `unsafe` modifier or block written without it is `CS0227`. The knob does not change what is
    /// PARSED -- unsafe C# is fully implemented -- only whether the compilation is allowed to
    /// contain it, which is a command-line policy rather
    /// than a language rule. A host that parses no command line -- a test harness, an in-process
    /// compile -- sets it explicitly for what it is compiling.
    pub unsafe_code: bool,
    /// What the compilation produces -- csc's `/target:`. See [`OutputKind`], including why the
    /// default is not csc's.
    pub target: OutputKind,
    /// Whether unmanaged native interop is enabled: `[DllImport]` P/Invoke (an `ImplMap`). Off by
    /// default -- pure-managed code (and the NETMFv4_4 profile) does not need it, so a constrained
    /// target stays free of an unmanaged boundary it cannot honor; on for AOT mixed (managed +
    /// native) scenarios. When off, `[DllImport]` is rejected rather than emitted as inert
    /// metadata.
    ///
    pub native_interop: bool,
    /// Whether the Portable PDB is EMBEDDED in the image (the `EmbeddedPortablePdb` debug directory
    /// entry, DEFLATE-compressed) rather than written beside it as a standalone `.pdb`. Purely an
    /// emit-time option -- it touches neither lexing nor binding -- threaded here for want of a
    /// separate emit-options bag, alongside `native_interop`. Off by default (standalone `.pdb`).
    pub embed_pdb: bool,
    /// The compilation's nullable context -- csc's `/nullable`. Each file starts in it, and
    /// `#nullable restore` returns to it. Disabled by default, as csc's is.
    pub nullable: NullableOption,
}

impl LexOptions {
    /// Options that fold identifiers per `normalization`, with every other knob default.
    #[must_use]
    pub fn with_normalization(normalization: Normalization) -> LexOptions {
        LexOptions {
            normalization,
            ..LexOptions::default()
        }
    }
}

/// The token stream is a gap-free cover of the source: concatenating the text of
/// every non-`EndOfFile` token reproduces the input, after the single trailing
/// Control-Z removal of 9.3.1. Identifiers are NOT normalized (matching csc); use
/// [`tokenize_with`] for the ECMA-334 9.4.2 NFC behaviour.
#[must_use]
pub fn tokenize(source: &str) -> Tokenized {
    tokenize_with(source, LexOptions::default())
}

/// Like [`tokenize`], but scans under `options` -- folding identifiers per its
/// [`Normalization`] (9.4.2) and recognizing the csc typed-reference operators when
/// [`LexOptions::typedref`] is set.
#[must_use]
pub fn tokenize_with(source: &str, options: LexOptions) -> Tokenized {
    let mut lexer = Lexer::with_options(source, options);
    let mut tokens = Vec::new();
    loop {
        let token = lexer.next_token();
        let reached_end = token.kind == TokenKind::EndOfFile;
        tokens.push(token);
        if reached_end {
            break;
        }
    }
    let defined_symbols = core::mem::take(&mut lexer.defined_symbols);
    let pragma_warnings = core::mem::take(&mut lexer.pragma_warnings);
    let nullable_directives = core::mem::take(&mut lexer.nullable_directives);
    let file_directives = core::mem::take(&mut lexer.file_directives);
    Tokenized {
        tokens,
        defined_symbols,
        pragma_warnings,
        nullable_directives,
        file_directives,
        diagnostics: lexer.into_diagnostics(),
    }
}

/// Collects diagnostic line mappings using the compilation's preprocessor symbols and dialect.
#[must_use]
pub fn line_directives(source: &str, options: &LexOptions) -> Vec<LineDirective> {
    if !source.contains('#') || !source.contains("line") {
        return Vec::new();
    }
    let mut lexer = Lexer::with_options(source, options.clone());
    lexer.line_directives = Some(Vec::new());
    while lexer.next_token().kind != TokenKind::EndOfFile {}
    lexer.line_directives.unwrap_or_default()
}

/// A pull-based scanner over a single source file.
///
/// Call [`Lexer::next_token`] repeatedly; it yields tokens until the end of the
/// source, after which it returns `EndOfFile` indefinitely. Diagnostics are
/// collected as scanning proceeds.
#[derive(Debug)]
pub struct Lexer<'a> {
    source: &'a str,
    position: usize,
    diagnostics: Vec<Diagnostic>,
    /// Whether only white space has been seen since the last line terminator, so
    /// the next `#` would begin its line. Pre-processing directives are valid
    /// only at the first non-white-space character of a line (9.5).
    line_start: bool,
    /// Whether a real token (9.4), as opposed to trivia or a directive, has been
    /// emitted yet. `#define` and `#undef` are valid only before it (9.5.3).
    seen_token: bool,
    /// The conditional compilation symbols currently defined (9.5.1), as built up
    /// by `#define` and torn down by `#undef` while scanning.
    defined_symbols: BTreeSet<Box<str>>,
    /// Every `#pragma warning disable|restore` seen in an INCLUDED region, in source order --
    /// one inside a skipped `#if` never happened, exactly as a `#define` there never happened.
    pragma_warnings: Vec<PragmaWarning>,
    line_directives: Option<Vec<LineDirective>>,
    /// Every `#nullable` seen in an INCLUDED region, in source order.
    nullable_directives: Vec<NullableDirective>,
    /// Every `#:` directive seen in an INCLUDED region, in source order.
    file_directives: Vec<FileDirective>,
    /// The stack of open `#if`/`#region` constructs, innermost last (9.5.4). Its
    /// top decides whether source is currently being included or skipped.
    conditionals: Vec<Conditional>,
    /// The dialect knobs: identifier folding (9.4.2) and whether the csc typed-reference
    /// operators are recognized. Defaults to the csc-matching, strict-ISO settings.
    options: LexOptions,
}

/// One open conditional construct: an `#if`/`#elif`/`#else`/`#endif` group or a
/// `#region`/`#endregion` pair (9.5.4, 9.5.6). A `#region` behaves lexically as
/// `#if true`, so both are tracked the same way.
#[derive(Debug)]
struct Conditional {
    /// True for a `#region`, false for an `#if` group. Decides whether `#endif`
    /// or `#endregion` closes it and which diagnostic an unterminated one gets.
    is_region: bool,
    /// Whether the enclosing context was including source. When false the whole
    /// construct is skipped, whatever its own conditions say.
    parent_active: bool,
    /// Whether a branch of this group has already been selected for inclusion, so
    /// no later `#elif`/`#else` branch may be.
    branch_taken: bool,
    /// Whether the branch now in effect is being included.
    including: bool,
    /// Whether an `#else` has been seen, after which `#elif`/`#else` is invalid.
    seen_else: bool,
}

enum ConditionalWord {
    Symbol(String),
    Boolean(bool),
}

/// A pre-processing directive name (9.5), the word right after the `#`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectiveKind {
    Define,
    Undef,
    If,
    Elif,
    Else,
    Endif,
    Line,
    Error,
    Warning,
    Region,
    EndRegion,
    Pragma,
    Nullable,
}

impl DirectiveKind {
    /// The directive named by `text`, if `text` is a directive name.
    fn from_text(text: &str) -> Option<DirectiveKind> {
        Some(match text {
            "define" => DirectiveKind::Define,
            "undef" => DirectiveKind::Undef,
            "if" => DirectiveKind::If,
            "elif" => DirectiveKind::Elif,
            "else" => DirectiveKind::Else,
            "endif" => DirectiveKind::Endif,
            "line" => DirectiveKind::Line,
            "error" => DirectiveKind::Error,
            "warning" => DirectiveKind::Warning,
            "region" => DirectiveKind::Region,
            "endregion" => DirectiveKind::EndRegion,
            "pragma" => DirectiveKind::Pragma,
            "nullable" => DirectiveKind::Nullable,
            _ => return None,
        })
    }
}

/// Records which diagnostics a single pre-processing expression has already
/// reported (9.5.2), so a malformed expression yields each at most once rather
/// than one per nesting level as the recursive descent unwinds.
struct PpExprErrors {
    /// Whether `CS1517` (invalid expression) has been reported for this line.
    invalid_reported: bool,
    /// Whether `CS1026` (missing `)`) has been reported for this line.
    close_paren_reported: bool,
}

impl<'a> Lexer<'a> {
    /// Creates a scanner over `source`.
    ///
    /// A single trailing Control-Z (U+001A) is removed up front, as 9.3.1 requires, and a
    /// single leading byte-order mark (U+FEFF) is skipped -- neither is program
    /// text. Control-Z trimming leaves a prefix; the BOM is skipped by starting the scan past
    /// it rather than trimming, so either way all byte offsets still line up with the caller's.
    #[must_use]
    pub fn new(source: &'a str) -> Lexer<'a> {
        let source = source.strip_suffix('\u{001A}').unwrap_or(source);
        let position = if source.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        Lexer {
            source,
            position,
            diagnostics: Vec::new(),
            line_start: true,
            seen_token: false,
            defined_symbols: BTreeSet::new(),
            pragma_warnings: Vec::new(),
            line_directives: None,
            nullable_directives: Vec::new(),
            file_directives: Vec::new(),
            conditionals: Vec::new(),
            options: LexOptions::default(),
        }
    }

    fn with_options(source: &'a str, options: LexOptions) -> Lexer<'a> {
        let mut lexer = Lexer::new(source);
        lexer.defined_symbols = options.defines.clone();
        lexer.options = options;
        lexer
    }

    /// The diagnostics collected so far.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Consumes the scanner and returns the collected diagnostics.
    #[must_use]
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    /// Scans and returns the next token. At the end of the source this returns
    /// an `EndOfFile` token, and continues to do so on further calls.
    pub fn next_token(&mut self) -> Token {
        let start = self.position;
        let line_start = self.line_start;
        let Some(c) = self.peek() else {
            if let Some(top) = self.conditionals.last() {
                let kind = if top.is_region {
                    DiagnosticKind::EndRegionDirectiveExpected
                } else {
                    DiagnosticKind::EndIfDirectiveExpected
                };
                self.report(kind, start);
                self.conditionals.clear();
            }
            return Token::new(TokenKind::EndOfFile, Span::empty_at(start as u32));
        };

        let mut has_format_characters = false;
        let kind = if is_new_line(c) {
            self.scan_new_line()
        } else if is_whitespace(c) {
            self.scan_whitespace()
        } else if c == '#' && line_start {
            self.scan_directive(start)
        } else if c == '#' {
            self.bump();
            self.report(DiagnosticKind::DirectiveNotFirstOnLine, start);
            TokenKind::Unknown
        } else if !self.including() {
            self.scan_skipped_text()
        } else if c == '/' && matches!(self.peek_second(), Some('/' | '*')) {
            self.scan_comment(start)
        } else if is_identifier_start(c)
            || (c == '\\' && matches!(self.peek_second(), Some('u' | 'U')))
        {
            self.scan_identifier_or_keyword(start, false, &mut has_format_characters)
        } else if c == '$' && matches!(self.peek_second(), Some('"' | '@')) {
            self.scan_interpolated_string(start)
        } else if c == '@' {
            self.scan_verbatim(start, &mut has_format_characters)
        } else if c.is_ascii_digit()
            || (c == '.' && self.peek_second().is_some_and(|next| next.is_ascii_digit()))
        {
            self.scan_numeric_literal(start)
        } else if c == '\'' {
            self.scan_character_literal(start)
        } else if c == '"' {
            self.scan_string_literal(start)
        } else if let Some(kind) = self.try_gate_post_1_0_operator(start) {
            kind
        } else if let Some(punctuator) = self.try_scan_operator() {
            TokenKind::Punctuator(punctuator)
        } else {
            self.bump();
            self.report(DiagnosticKind::UnexpectedCharacter { character: c }, start);
            TokenKind::Unknown
        };

        if matches!(kind, TokenKind::NewLine) {
            self.line_start = true;
        } else if !matches!(kind, TokenKind::Whitespace) {
            self.line_start = false;
        }
        if !kind.is_trivia() && !matches!(kind, TokenKind::EndOfFile) {
            self.seen_token = true;
        }

        let verbatim = c == '@' && matches!(kind, TokenKind::Identifier(_));
        let decimal_integer = matches!(kind, TokenKind::IntegerLiteral { .. })
            && !matches!(self.source.as_bytes().get(start + 1), Some(b'x' | b'X' | b'b' | b'B'));
        let mut token =
            Token::with_verbatim(kind, Span::new(start as u32, self.position as u32), verbatim);
        token.has_format_characters = has_format_characters;
        token.decimal_integer = decimal_integer;
        token
    }

    /// Whether source at the current position is being included rather than
    /// skipped: true unless an open conditional's selected branch excludes it.
    fn including(&self) -> bool {
        self.conditionals.last().is_none_or(|c| c.including)
    }

    /// Consumes the rest of a line that conditional compilation is skipping
    /// (9.5.4), up to but not including the line terminator. Such text need not
    /// be lexically well formed, so it is taken as one opaque [`TokenKind::SkippedText`].
    fn scan_skipped_text(&mut self) -> TokenKind {
        self.consume_to_line_end();
        TokenKind::SkippedText
    }

    /// Scans a pre-processing directive and tracks conditional nesting through skipped
    /// sections. ECMA-334 2nd ed 9.5.4, Conditional compilation directives, requires a
    /// skipped directive to be lexically correct. Each directive handler receives the
    /// enclosing section's state when it needs to check the syntax or apply an effect.
    fn scan_directive(&mut self, start: usize) -> TokenKind {
        let active = self.including();
        self.bump();
        match self.peek() {
            Some(':') => return self.scan_file_directive(start, active),
            Some('!') => return self.scan_shebang(start),
            _ => {}
        }
        self.skip_inline_whitespace();
        let name_start = self.position;
        match DirectiveKind::from_text(self.read_directive_name()) {
            Some(DirectiveKind::Define) => self.scan_define_or_undef(start, active, true),
            Some(DirectiveKind::Undef) => self.scan_define_or_undef(start, active, false),
            Some(DirectiveKind::If) => self.scan_if(start, active),
            Some(DirectiveKind::Elif) => self.scan_elif(start),
            Some(DirectiveKind::Else) => self.scan_else(start),
            Some(DirectiveKind::Endif) => self.scan_endif(start),
            Some(DirectiveKind::Region) => self.scan_region(active),
            Some(DirectiveKind::EndRegion) => self.scan_endregion(start),
            Some(DirectiveKind::Error) => self.scan_error_or_warning(active, true),
            Some(DirectiveKind::Warning) => self.scan_error_or_warning(active, false),
            Some(DirectiveKind::Line) => self.scan_line(start, active),
            Some(DirectiveKind::Pragma) => self.scan_pragma(start, active),
            Some(DirectiveKind::Nullable) => self.scan_nullable(start, name_start, active),
            None => {
                self.report(DiagnosticKind::PreprocessorDirectiveExpected, start);
                self.consume_to_line_end();
            }
        }
        TokenKind::PreprocessingDirective
    }

    /// Scans a `#:` file-based-app directive: `#:` then a NAME then the rest of the line.
    ///
    ///
    /// BOTH DIAGNOSTICS CAN FIRE ON ONE DIRECTIVE: a misplaced directive in a non-file-based
    /// compilation reports the mode error and then the placement error, in that order.
    fn scan_file_directive(&mut self, start: usize, active: bool) -> TokenKind {
        let colon = self.position;
        self.bump();
        if !self.options.file_based {
            self.report(DiagnosticKind::FileDirectiveOutsideFileBasedProgram, colon);
        }
        if active && self.seen_token {
            self.report(DiagnosticKind::FileDirectiveAfterFirstToken, colon);
        }
        self.skip_inline_whitespace();
        let name = self.read_directive_name();
        self.skip_inline_whitespace();
        let argument_start = self.position;
        self.consume_to_line_end();
        let argument = self.source[argument_start..self.position].trim_end();
        if active && self.options.file_based {
            self.file_directives.push(FileDirective {
                position: start as u32,
                name: name.into(),
                argument: argument.into(),
            });
        }
        TokenKind::PreprocessingDirective
    }

    /// Scans a `#!` shebang line, which Unix execution of a single-file program uses.
    ///
    /// **VALID ONLY AT OFFSET ZERO**, which is stricter than `#:` gets: `CS1040` covers a
    /// shebang on any later line AND one INDENTED on the first, where a `#:` directive may be
    /// indented freely. Not "the first line" and not "the first non-white-space character" --
    /// the first byte of the file.
    fn scan_shebang(&mut self, start: usize) -> TokenKind {
        if start != 0 {
            self.report(DiagnosticKind::DirectiveNotFirstOnLine, start);
        } else if !self.options.file_based {
            self.report(DiagnosticKind::ShebangOutsideFileBasedProgram, start);
        }
        self.consume_to_line_end();
        TokenKind::PreprocessingDirective
    }

    /// Defines or removes the named symbol when the directive is in an active section
    /// of the file (ECMA-334 2nd ed 9.5.3, Declaration directives).
    fn scan_define_or_undef(&mut self, start: usize, active: bool, is_define: bool) {
        self.skip_inline_whitespace();
        let Some(ConditionalWord::Symbol(symbol)) = self.read_conditional_word() else {
            self.report(DiagnosticKind::IdentifierExpected, start);
            self.consume_to_line_end();
            return;
        };
        if active && self.seen_token {
            self.report(DiagnosticKind::SymbolAfterFirstToken, start);
        }
        if active {
            if is_define {
                self.defined_symbols.insert(symbol.into());
            } else {
                self.defined_symbols.remove(symbol.as_str());
            }
        }
        self.expect_directive_line_end(start);
    }

    /// Processes an `#if` (9.5.4): evaluates its pre-processing expression and
    /// opens a conditional whose first branch is included when the expression is
    /// true and the enclosing section is itself being compiled.
    fn scan_if(&mut self, start: usize, active: bool) {
        let condition = self.scan_pp_expression(start);
        self.expect_directive_line_end(start);
        let including = active && condition;
        self.conditionals.push(Conditional {
            is_region: false,
            parent_active: active,
            branch_taken: including,
            including,
            seen_else: false,
        });
    }

    /// Processes an `#elif` (9.5.4): selects its branch when no earlier branch of
    /// the group was taken and its expression is true. The expression is always
    /// parsed, so a malformed one is reported even in a skipped group.
    fn scan_elif(&mut self, start: usize) {
        let condition = self.scan_pp_expression(start);
        self.expect_directive_line_end(start);
        let Some(top) = self.conditionals.last_mut() else {
            self.report(DiagnosticKind::UnexpectedDirective, start);
            return;
        };
        if top.is_region {
            self.report(DiagnosticKind::EndRegionDirectiveExpected, start);
            return;
        }
        if top.seen_else {
            self.report(DiagnosticKind::EndIfDirectiveExpected, start);
            return;
        }
        let take = top.parent_active && !top.branch_taken && condition;
        top.including = take;
        top.branch_taken |= take;
    }

    /// Processes an `#else` (9.5.4): selects its branch when the group is active
    /// and no earlier branch was taken.
    fn scan_else(&mut self, start: usize) {
        self.expect_directive_line_end(start);
        let Some(top) = self.conditionals.last_mut() else {
            self.report(DiagnosticKind::UnexpectedDirective, start);
            return;
        };
        if top.is_region {
            self.report(DiagnosticKind::EndRegionDirectiveExpected, start);
            return;
        }
        if top.seen_else {
            self.report(DiagnosticKind::EndIfDirectiveExpected, start);
            return;
        }
        top.seen_else = true;
        let take = top.parent_active && !top.branch_taken;
        top.including = take;
        top.branch_taken |= take;
    }

    /// Processes an `#endif` (9.5.4): closes the innermost `#if` group. With a
    /// `#region` open instead, its `#endregion` was due (`CS1038`); the region is
    /// left open for its real `#endregion` or the end-of-file error, NOT closed
    /// here -- a wrong closer does not match, matching csc.
    fn scan_endif(&mut self, start: usize) {
        self.expect_directive_line_end(start);
        match self.conditionals.last() {
            Some(top) if top.is_region => {
                self.report(DiagnosticKind::EndRegionDirectiveExpected, start);
            }
            Some(_) => {
                self.conditionals.pop();
            }
            None => self.report(DiagnosticKind::UnexpectedDirective, start),
        }
    }

    /// Processes a `#region` (9.5.6), which behaves lexically as `#if true`: its
    /// body is included exactly when the enclosing section is. The label after
    /// the directive name is arbitrary text and carries no meaning.
    fn scan_region(&mut self, active: bool) {
        self.consume_to_line_end();
        self.conditionals.push(Conditional {
            is_region: true,
            parent_active: active,
            branch_taken: true,
            including: active,
            seen_else: false,
        });
    }

    /// Processes an `#endregion` (9.5.6): closes the innermost `#region`. With an
    /// `#if` open instead, its `#endif` was due (`CS1027`); the `#if` is left open
    /// for its real `#endif` or the end-of-file error, NOT closed here -- a wrong
    /// closer does not match, matching csc.
    fn scan_endregion(&mut self, start: usize) {
        self.consume_to_line_end();
        match self.conditionals.last() {
            Some(top) if !top.is_region => {
                self.report(DiagnosticKind::EndIfDirectiveExpected, start);
            }
            Some(_) => {
                self.conditionals.pop();
            }
            None => self.report(DiagnosticKind::UnexpectedDirective, start),
        }
    }

    /// Reports the message of an active `#error` or `#warning` at the start of its text.
    fn scan_error_or_warning(&mut self, active: bool, is_error: bool) {
        self.skip_inline_whitespace();
        let message_start = self.position;
        self.consume_to_line_end();
        if !active {
            return;
        }
        let message: Box<str> = self.source[message_start..self.position].trim().into();
        let kind = if is_error {
            DiagnosticKind::ErrorDirective { message }
        } else {
            DiagnosticKind::WarningDirective { message }
        };
        self.report(kind, message_start);
    }

    /// Processes a `#pragma` (9.5.8), which in C# 2.0 means `warning disable|restore [codes]` and
    /// `checksum`.
    ///
    ///
    /// The suppression list is COLLECTED here and applied nowhere near here: the warnings it
    /// silences are the binder's, and they are silenced by POSITION, so the directives ride out on
    /// [`Tokenized::pragma_warnings`] to the compilation that has both.
    ///
    /// A pragma inside a SKIPPED `#if` region is not recorded, for the same reason a `#define`
    /// there is not: it is not part of this compilation.
    ///
    fn scan_pragma(&mut self, start: usize, active: bool) {
        if Feature::PragmaDirective.gate_against(self.options.version).is_some() {
            self.gate_feature(Feature::PragmaDirective, start);
            self.consume_to_line_end();
            return;
        }
        self.skip_inline_whitespace();
        let kind = self.read_pp_symbol();
        match kind.as_str() {
            "warning" => {
                self.skip_inline_whitespace();
                let action = self.read_pp_symbol();
                let disable = match action.as_str() {
                    "disable" => true,
                    "restore" => false,
                    _ => {
                        self.consume_to_line_end();
                        return;
                    }
                };
                let codes = self.read_pragma_warning_codes();
                if active {
                    self.pragma_warnings.push(PragmaWarning {
                        position: start as u32,
                        disable,
                        codes,
                    });
                }
            }
            "checksum" => self.consume_to_line_end(),
            _ => {
                self.report(DiagnosticKind::UnrecognizedPragma, start);
                self.consume_to_line_end();
            }
        }
    }

    /// Processes a `#nullable` directive (C# 8.0): `enable`, `disable` or `restore`, then optionally
    /// `warnings` or `annotations` to set one of the two contexts rather than both.
    ///
    fn scan_nullable(&mut self, start: usize, name_start: usize, active: bool) {
        if !active {
            self.consume_to_line_end();
            return;
        }
        self.gate_feature(Feature::NullableReferenceTypes, name_start);
        self.skip_inline_whitespace();
        let setting_start = self.position;
        let setting = match self.read_pp_symbol().as_str() {
            "enable" => NullableSetting::Enable,
            "disable" => NullableSetting::Disable,
            "restore" => NullableSetting::Restore,
            _ => {
                self.report(DiagnosticKind::NullableSettingExpected, setting_start);
                self.consume_to_line_end();
                return;
            }
        };
        self.skip_inline_whitespace();
        let target_start = self.position;
        let at_line_end = self.peek().is_none_or(is_new_line)
            || (self.peek() == Some('/') && self.peek_second() == Some('/'));
        let target = if at_line_end {
            NullableTarget::Both
        } else {
            match self.read_pp_symbol().as_str() {
                "warnings" => NullableTarget::Warnings,
                "annotations" => NullableTarget::Annotations,
                _ => {
                    self.report(DiagnosticKind::NullableTargetExpected, target_start);
                    self.consume_to_line_end();
                    return;
                }
            }
        };
        self.skip_inline_whitespace();
        let rest = self.position;
        self.expect_directive_line_end(rest);
        self.nullable_directives.push(NullableDirective {
            position: start as u32,
            setting,
            target,
        });
    }

    /// The warning numbers on a `#pragma warning` line: decimal, or csc's `CS0649` spelling, comma
    /// separated. An EMPTY list is the bare `#pragma warning disable`, which means every warning.
    fn read_pragma_warning_codes(&mut self) -> Vec<u16> {
        let mut codes = Vec::new();
        loop {
            self.skip_inline_whitespace();
            match self.peek() {
                None => break,
                Some(c) if c == '\r' || c == '\n' => break,
                Some(',') => {
                    self.position += 1;
                }
                Some('/') if self.peek_second() == Some('/') => break,
                Some(c) if c.is_ascii_digit() || c.is_ascii_alphabetic() => {
                    let text_start = self.position;
                    while self
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric())
                    {
                        self.position += 1;
                    }
                    let text = &self.source[text_start..self.position];
                    let digits = text.trim_start_matches(|c: char| c.is_ascii_alphabetic());
                    if let Ok(code) = digits.parse::<u16>() {
                        codes.push(code);
                    }
                }
                Some(c) => self.position += c.len_utf8(),
            }
        }
        self.consume_to_line_end();
        codes
    }

    fn scan_line(&mut self, start: usize, active: bool) {
        // From C# 8, a `#line` directive in a skipped section is neither checked nor applied.
        // Through C# 7.3 it must still be lexically correct (ECMA-334 2nd ed 9.5.4,
        // Conditional compilation directives).
        if !active && self.options.version >= LanguageVersion::CSharp8 {
            self.consume_to_line_end();
            return;
        }
        self.skip_inline_whitespace();
        let indicator = self.position;
        if self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.consume_decimal_digits();
            let line = self.validate_line_number(&self.source[indicator..self.position], indicator);
            self.skip_inline_whitespace();
            let file = if self.peek() == Some('"') {
                let quote = self.position;
                if !self.consume_line_file_name() {
                    self.report(DiagnosticKind::NewlineInConstant, quote);
                    return;
                }
                Some(Span::new((quote + 1) as u32, (self.position - 1) as u32))
            } else {
                None
            };
            if active && let (Some(number), Some(mappings)) = (line, &mut self.line_directives) {
                let file = file.or_else(|| mappings.last().and_then(|previous| previous.file));
                mappings.push(LineDirective { position: start as u32, line: Some(number), file });
            }
        } else {
            // C# 1 requires the literal default (ECMA-334 2nd ed 9.5.7, Line directives).
            // C# 2 compares the decoded identifier with default (ECMA-334 4th ed 9.5.7,
            // Line directives, and 9.4.2, Identifiers). C# 3 restores the literal spelling
            // (C# 3.0 spec, 2.5.7, Line directives).
            let iso2 = self.options.version == LanguageVersion::CSharp2;
            let mut name = String::new();
            let valid = self.scan_pp_identifier(&mut name);
            let spelling = if iso2 {
                name.as_str()
            } else {
                &self.source[indicator..self.position]
            };
            if valid && spelling == "default" {
                if active && let Some(mappings) = &mut self.line_directives {
                    mappings.push(LineDirective { position: start as u32, line: None, file: None });
                }
            } else if valid && iso2 {
                if active {
                    self.report(DiagnosticKind::UnrecognizedLineIndicator, indicator);
                }
            } else {
                self.report(DiagnosticKind::InvalidLineDirective, indicator);
                self.consume_to_line_end();
                return;
            }
        }
        self.skip_inline_whitespace();
        self.expect_directive_line_end(self.position);
    }

    /// Keeps the digits of a line indicator so a diagnostic can print the full number
    /// (ECMA-334 2nd ed 9.5.7, Line directives).
    fn validate_line_number(&mut self, digits: &str, start: usize) -> Option<Span> {
        const MAX_LINE: i32 = 16_707_565;
        let number = digits.trim_start_matches('0');
        if number.is_empty() {
            // Zero is a decimal digit (ECMA-334 2nd ed 9.4.4.2, Integer literals).
            // Keep one digit for the diagnostic when the number ends the
            // directive or white space separates it from the file name
            // (ECMA-334 2nd ed 9.5.7, Line directives, and 9.5.3,
            // Declaration directives).
            // From C# 8, report CS1576 for `#line 0`, as .NET's compilers do.
            if self.options.version < LanguageVersion::CSharp8
                && (self.peek().is_none_or(|c| is_whitespace(c) || is_new_line(c))
                    || self.remaining().starts_with("//"))
            {
                let end = (start + digits.len()) as u32;
                return Some(Span::new(end - 1, end));
            }
            self.report(DiagnosticKind::InvalidLineDirective, start);
            return None;
        }
        // The maximum is implementation-defined from C# 7 (ECMA-334 7th ed 6.5.8,
        // Line directives). Earlier editions accept a decimal digit sequence of any length.
        if self.options.version >= LanguageVersion::CSharp7
            || !number.bytes().all(|digit| digit.is_ascii_digit())
        {
            match number.parse::<i32>() {
                Ok(value) if value <= MAX_LINE => {}
                Ok(_) => {
                    self.report(DiagnosticKind::LineNumberOutOfRange, start);
                    return None;
                }
                Err(_) => {
                    self.report(DiagnosticKind::IntegerLiteralTooLarge, start);
                    self.report(DiagnosticKind::InvalidLineDirective, start);
                    return None;
                }
            }
        }
        let end = start + digits.len();
        Some(Span::new((end - number.len()) as u32, end as u32))
    }

    /// Consumes a `#line` file name (9.5.7): a `"`-delimited run with no escapes.
    /// Returns whether the closing quote was reached; a file name that runs to
    /// the line terminator or end of file is unterminated, and the scanner stops
    /// at the terminator without consuming it.
    fn consume_line_file_name(&mut self) -> bool {
        self.bump();
        while let Some(c) = self.peek() {
            if is_new_line(c) {
                return false;
            }
            self.bump();
            if c == '"' {
                return true;
            }
        }
        false
    }

    /// Reads the identifier-or-keyword starting at the current position, used for
    /// a directive name or a conditional symbol, returning its text (empty when
    /// no identifier is there). The text borrows the source, not the scanner.
    fn read_directive_name(&mut self) -> &'a str {
        let name_start = self.position;
        if self.peek().is_some_and(is_identifier_start) {
            self.bump();
            self.consume_identifier_part();
        }
        &self.source[name_start..self.position]
    }

    /// Reads a conditional symbol, or the keyword `true` or `false`, in a directive. The keywords
    /// are recognized by their source spelling, because a Unicode escape is not processed to form
    /// a keyword, so an escaped spelling of `true` is a symbol, compared by its decoded name
    /// (ECMA-334 2nd ed 9.4.1, Unicode escape sequences, and 9.5.1, Conditional compilation
    /// symbols; 4th ed 9.4.1 and 9.5.1; 7th ed 6.4.2 and 6.5.2). From C# 8 such a symbol is still
    /// read as the Boolean it spells (`symbol_value`). C# 2 also accepts a verbatim identifier as
    /// a symbol (4th ed 9.5.1 and 9.4.2, Identifiers).
    fn read_conditional_word(&mut self) -> Option<ConditionalWord> {
        let start = self.position;
        if self.options.version == LanguageVersion::CSharp2 && self.peek() == Some('@') {
            self.bump();
        }
        let name = self.read_pp_symbol();
        if name.is_empty() {
            return None;
        }
        Some(match &self.source[start..self.position] {
            "true" => ConditionalWord::Boolean(true),
            "false" => ConditionalWord::Boolean(false),
            _ => ConditionalWord::Symbol(name),
        })
    }

    /// Reads a conditional symbol with the identifier grammar (ECMA-334 2nd ed 9.5.1,
    /// Conditional compilation symbols). Definitions and expressions compare the decoded
    /// name after removing formatting characters (ECMA-334 2nd ed 9.4.2, Identifiers).
    fn read_pp_symbol(&mut self) -> String {
        let mut symbol = String::new();
        self.scan_pp_identifier(&mut symbol);
        symbol
    }

    /// Appends the decoded identifier to the word. Returns false if the name is missing
    /// or contains an invalid Unicode escape so the caller can diagnose the whole word.
    fn scan_pp_identifier(&mut self, symbol: &mut String) -> bool {
        let start = self.position;
        match self.peek() {
            Some(c) if is_identifier_start(c) => {
                symbol.push(c);
                self.bump();
            }
            Some('\\') => match self.unicode_escape_char() {
                Some(c) if self.is_escaped_identifier_start(c, start) => symbol.push(c),
                _ => return false,
            },
            _ => return false,
        }
        loop {
            match self.peek() {
                Some(c) if is_identifier_part(c) => {
                    if !is_format_char(c) {
                        symbol.push(c);
                    }
                    self.bump();
                }
                Some('\\') if matches!(self.peek_second(), Some('u' | 'U')) => {
                    match self.unicode_escape_char() {
                        Some(c) if is_identifier_part(c) => {
                            if !is_format_char(c) {
                                symbol.push(c);
                            }
                        }
                        _ => return false,
                    }
                }
                _ => break,
            }
        }
        true
    }

    /// Skips white space within a line (9.3.3), stopping at a line terminator.
    fn skip_inline_whitespace(&mut self) {
        while self.peek().is_some_and(is_whitespace) {
            self.bump();
        }
    }

    /// Consumes everything up to, but not including, the next line terminator (or
    /// the end of the file).
    fn consume_to_line_end(&mut self) {
        while self.peek().is_some_and(|c| !is_new_line(c)) {
            self.bump();
        }
    }

    /// Requires the rest of a directive line to be empty but for white space and
    /// at most one trailing single-line comment, as pp-new-line demands (9.5.3).
    /// A delimited comment is not permitted on a directive line and so counts as
    /// unexpected content. Anything unexpected is reported once as `CS1025` and
    /// then consumed. Stops at, without consuming, the line terminator.
    fn expect_directive_line_end(&mut self, start: usize) {
        self.skip_inline_whitespace();
        if self.peek() == Some('/') && self.peek_second() == Some('/') {
            self.consume_to_line_end();
            return;
        }
        if self.peek().is_some_and(|c| !is_new_line(c)) {
            self.report(DiagnosticKind::EndOfLineExpected, start);
            self.consume_to_line_end();
        }
    }

    /// Evaluates the pre-processing expression of an `#if` or `#elif` against the
    /// defined symbols (9.5.2), leaving the scanner just past it. A malformed
    /// expression is reported and treated as false.
    fn scan_pp_expression(&mut self, start: usize) -> bool {
        let mut errors = PpExprErrors {
            invalid_reported: false,
            close_paren_reported: false,
        };
        self.pp_or(start, &mut errors)
    }

    fn pp_or(&mut self, start: usize, errors: &mut PpExprErrors) -> bool {
        let mut value = self.pp_and(start, errors);
        loop {
            self.skip_inline_whitespace();
            if self.try_consume_str("||") {
                value |= self.pp_and(start, errors);
            } else {
                return value;
            }
        }
    }

    fn pp_and(&mut self, start: usize, errors: &mut PpExprErrors) -> bool {
        let mut value = self.pp_equality(start, errors);
        loop {
            self.skip_inline_whitespace();
            if self.try_consume_str("&&") {
                value &= self.pp_equality(start, errors);
            } else {
                return value;
            }
        }
    }

    fn pp_equality(&mut self, start: usize, errors: &mut PpExprErrors) -> bool {
        let mut value = self.pp_unary(start, errors);
        loop {
            self.skip_inline_whitespace();
            if self.try_consume_str("==") {
                value = value == self.pp_unary(start, errors);
            } else if self.try_consume_str("!=") {
                value = value != self.pp_unary(start, errors);
            } else {
                return value;
            }
        }
    }

    fn pp_unary(&mut self, start: usize, errors: &mut PpExprErrors) -> bool {
        self.skip_inline_whitespace();
        if self.peek() == Some('!') && self.peek_second() != Some('=') {
            self.bump();
            return !self.pp_unary(start, errors);
        }
        self.pp_primary(start, errors)
    }

    fn pp_primary(&mut self, start: usize, errors: &mut PpExprErrors) -> bool {
        self.skip_inline_whitespace();
        match self.peek() {
            Some('(') => {
                self.bump();
                let value = self.pp_or(start, errors);
                self.skip_inline_whitespace();
                if self.peek() == Some(')') {
                    self.bump();
                } else if !errors.close_paren_reported {
                    self.report(DiagnosticKind::CloseParenExpected, start);
                    errors.close_paren_reported = true;
                }
                value
            }
            _ => match self.read_conditional_word() {
                Some(ConditionalWord::Boolean(value)) => value,
                Some(ConditionalWord::Symbol(name)) => self.symbol_value(&name),
                None => {
                    if !errors.invalid_reported {
                        self.report(DiagnosticKind::InvalidPreprocessorExpression, start);
                        errors.invalid_reported = true;
                    }
                    false
                }
            },
        }
    }

    /// The value of a conditional symbol in a pre-processing expression: true when it is
    /// defined (ECMA-334 2nd ed 9.5.1, Conditional compilation symbols; 7th ed 6.5.2). From
    /// C# 8, which no ECMA edition covers, a symbol whose name spells `true` or `false` in any
    /// letter case is that Boolean whether or not it is defined, as Microsoft's compiler reads it.
    fn symbol_value(&self, name: &str) -> bool {
        if self.options.version >= LanguageVersion::CSharp8 {
            if name.eq_ignore_ascii_case("true") {
                return true;
            }
            if name.eq_ignore_ascii_case("false") {
                return false;
            }
        }
        self.defined_symbols.contains(name)
    }

    /// Consumes `text` at the current position if it appears there exactly,
    /// reporting whether it did. Used for the multi-character pre-processing
    /// operators, which are all ASCII.
    fn try_consume_str(&mut self, text: &str) -> bool {
        if self.remaining().starts_with(text) {
            self.position += text.len();
            true
        } else {
            false
        }
    }

    fn scan_new_line(&mut self) -> TokenKind {
        let c = self.bump().expect("a current character is present");
        if c == '\r' && self.peek() == Some('\n') {
            self.bump();
        }
        TokenKind::NewLine
    }

    fn scan_whitespace(&mut self) -> TokenKind {
        while let Some(c) = self.peek() {
            if is_whitespace(c) {
                self.bump();
            } else {
                break;
            }
        }
        TokenKind::Whitespace
    }

    fn scan_comment(&mut self, start: usize) -> TokenKind {
        self.bump();
        match self.bump() {
            Some('/') => {
                while let Some(c) = self.peek() {
                    if is_new_line(c) {
                        break;
                    }
                    self.bump();
                }
                TokenKind::SingleLineComment
            }
            Some('*') => {
                loop {
                    match self.bump() {
                        None => {
                            self.report(DiagnosticKind::UnterminatedDelimitedComment, start);
                            break;
                        }
                        Some('*') if self.peek() == Some('/') => {
                            self.bump();
                            break;
                        }
                        Some(_) => {}
                    }
                }
                TokenKind::DelimitedComment
            }
            _ => unreachable!("scan_comment runs only when '//' or '/*' is present"),
        }
    }

    /// Identifier comparison drops formatting characters after decoding escapes
    /// (ECMA-334 2nd ed 9.4.2, Identifiers). The scanner checks for keywords
    /// first so that removing a character cannot turn a name into a keyword.
    fn identifier_name(&self, text: &str, has_format_characters: &mut bool) -> Box<str> {
        if text.is_ascii() {
            return text.into();
        }
        let mut name = text.to_string();
        name.retain(|c| !is_format_char(c));
        *has_format_characters = name.len() != text.len();
        match self.options.normalization {
            Normalization::None => name.into_boxed_str(),
            Normalization::Nfc => nfc_identifier(&name),
        }
    }

    /// ECMA-334 2nd ed 9.4.2, Identifiers, admits an escaped letter at the start of a name.
    /// ECMA-334 5th ed 7.4.3, Identifiers, also admits an escape for underscore. ECMA-334
    /// 6th ed 6.4.3, Identifiers, gives that escape its four-digit spelling.
    fn is_escaped_identifier_start(&self, decoded: char, start: usize) -> bool {
        if decoded != '_' {
            return is_letter_character(decoded);
        }
        let version = self.options.version;
        version == LanguageVersion::CSharp5 || version >= LanguageVersion::CSharp8
            || (version >= LanguageVersion::CSharp6 && self.source.as_bytes()[start + 1] == b'u')
    }

    fn scan_identifier_or_keyword(
        &mut self,
        start: usize,
        verbatim: bool,
        has_format_characters: &mut bool,
    ) -> TokenKind {
        let mut decoded: Option<String> = None;
        if self.peek() == Some('\\') {
            match self.unicode_escape_char() {
                Some(c) if self.is_escaped_identifier_start(c, start) => decoded = Some(c.to_string()),
                Some(_) => {
                    self.report(DiagnosticKind::UnexpectedCharacter { character: '\\' }, start);
                    return TokenKind::Unknown;
                }
                None => {
                    self.bump();
                    self.report(DiagnosticKind::UnexpectedCharacter { character: '\\' }, start);
                    return TokenKind::Unknown;
                }
            }
        } else {
            self.bump();
        }
        // U+200B is a space separator in Unicode 4.0 (ECMA-334 4th ed 2,
        // Conformance, and 9.4.2, Identifiers) and in Unicode 3.0
        // (C# 3.0 spec, 2.4.2, Identifiers, and C# 4.0 spec, 2.4.2, Identifiers).
        // It cannot continue an identifier at those levels. ECMA-334 5th ed
        // 2, Conformance, allows the current Unicode tables again.
        let zero_width_space_is_separator = matches!(
            self.options.version,
            LanguageVersion::CSharp2 | LanguageVersion::CSharp3 | LanguageVersion::CSharp4
        );
        let accepts_part = |c| {
            !(zero_width_space_is_separator && c == '\u{200b}') && is_identifier_part(c)
        };
        loop {
            match self.peek() {
                Some(c) if accepts_part(c) => {
                    if let Some(text) = &mut decoded {
                        text.push(c);
                    }
                    self.bump();
                }
                Some('\\') if matches!(self.peek_second(), Some('u' | 'U')) => {
                    let prefix_end = self.position;
                    let Some(c) = self.unicode_escape_char() else { break };
                    let name =
                        decoded.get_or_insert_with(|| self.source[start..prefix_end].to_string());
                    if !accepts_part(c) {
                        let spelling = self.source[prefix_end..self.position].into();
                        self.report(
                            DiagnosticKind::UnexpectedIdentifierEscape { spelling },
                            prefix_end,
                        );
                        break;
                    }
                    name.push(c);
                }
                _ => break,
            }
        }
        let text: &str = match &decoded {
            Some(decoded) => decoded,
            None => &self.source[start..self.position],
        };
        if !verbatim {
            if let Some(keyword) = Keyword::from_text(text) {
                return TokenKind::Keyword(keyword);
            }
            if let Some(operator) = self.typedref_keyword(text) {
                return TokenKind::TypedRefKeyword(operator);
            }
        }
        TokenKind::Identifier(self.identifier_name(text, has_format_characters))
    }

    /// The typed-reference operator `text` names, but only in csc-parity mode
    /// ([`LexOptions::typedref`]); `None` in strict ISO-1, where these scan as identifiers.
    fn typedref_keyword(&self, text: &str) -> Option<TypedRefKeyword> {
        self.options
            .typedref
            .then(|| TypedRefKeyword::from_text(text))
            .flatten()
    }

    fn scan_verbatim(&mut self, start: usize, has_format_characters: &mut bool) -> TokenKind {
        match self.peek_second() {
            Some('"') => self.scan_verbatim_string(start),
            Some('$') if self.remaining().starts_with("@$\"") => {
                if self.options.version < LanguageVersion::CSharp8 {
                    self.report(DiagnosticKind::AtDollarRequiresLaterVersion, start);
                }
                self.scan_interpolated_string(start)
            }
            Some(c) if c == '\\' || is_identifier_start(c) => {
                self.bump();
                self.scan_identifier_or_keyword(self.position, true, has_format_characters)
            }
            _ => {
                self.bump();
                self.report(
                    DiagnosticKind::UnexpectedCharacter { character: '@' },
                    start,
                );
                TokenKind::Unknown
            }
        }
    }

    fn consume_identifier_part(&mut self) {
        while let Some(c) = self.peek() {
            if is_identifier_part(c) {
                self.bump();
            } else {
                break;
            }
        }
    }

    /// Decodes a Unicode-escape character within an identifier (9.4.2): a `\uXXXX`
    /// (4 hex digits) or `\UXXXXXXXX` (8 hex digits) sequence at the cursor (on the
    /// backslash) to a `char`, advancing past it. Returns `None` -- leaving the cursor
    /// unmoved, on the backslash -- when the digits are missing or name no Unicode
    /// scalar value, so the caller can treat the `\` as not part of the identifier.
    fn unicode_escape_char(&mut self) -> Option<char> {
        let width = match self.peek_second() {
            Some('u') => 4,
            Some('U') => 8,
            _ => return None,
        };
        let checkpoint = self.position;
        self.bump();
        self.bump();
        let mut value: u32 = 0;
        for _ in 0..width {
            match self.peek().and_then(|c| c.to_digit(16)) {
                Some(digit) => {
                    value = value * 16 + digit;
                    self.bump();
                }
                None => {
                    self.position = checkpoint;
                    return None;
                }
            }
        }
        match char::from_u32(value) {
            Some(c) => Some(c),
            None => {
                self.position = checkpoint;
                None
            }
        }
    }

    /// Scans a character literal (9.4.4.4): one `character` between single
    /// quotes. The value is a single UTF-16 code unit; an empty literal is
    /// `CS1011` and one holding more than one unit is `CS1012`. A literal cut
    /// short by a line terminator or end of file is `CS1010` and ends there.
    fn scan_character_literal(&mut self, start: usize) -> TokenKind {
        self.bump();
        let mut units = Vec::new();
        let terminated = self.scan_quoted_body('\'', &mut units, start);
        if terminated {
            match units.len() {
                0 => self.report(DiagnosticKind::EmptyCharacterLiteral, start),
                1 => {}
                _ => self.report(DiagnosticKind::TooManyCharactersInCharacterLiteral, start),
            }
        }
        TokenKind::CharacterLiteral(units.first().copied().unwrap_or(0))
    }

    /// Scans a regular string literal (9.4.4.5): zero or more `character`s
    /// between double quotes, with escapes decoded to UTF-16 code units. A
    /// literal cut short by a line terminator or end of file is `CS1010`.
    fn scan_string_literal(&mut self, start: usize) -> TokenKind {
        self.bump();
        let mut units = Vec::new();
        self.scan_quoted_body('"', &mut units, start);
        TokenKind::StringLiteral(units.into())
    }

    /// Scans the body of a regular (non-verbatim) character or string literal up
    /// to and including the closing `quote`, decoding escapes into `units`.
    /// Returns whether the closing quote was reached. A line terminator or end
    /// of file first is `CS1010` (a newline does not belong to the constant, so
    /// it is left for the next token) and the body ends without a closing quote.
    fn scan_quoted_body(&mut self, quote: char, units: &mut Vec<u16>, start: usize) -> bool {
        loop {
            match self.peek() {
                None => {
                    self.report(DiagnosticKind::NewlineInConstant, start);
                    return false;
                }
                Some(c) if is_new_line(c) => {
                    self.report(DiagnosticKind::NewlineInConstant, start);
                    return false;
                }
                Some(c) if c == quote => {
                    self.bump();
                    return true;
                }
                Some('\\') => self.scan_escape_sequence(units),
                Some(c) => {
                    self.bump();
                    push_utf16(units, c);
                }
            }
        }
    }

    /// Scans a verbatim string literal (9.4.4.5): `@"`, then characters taken
    /// verbatim (newlines included, no backslash escapes), where a doubled quote
    /// `""` stands for one quote, up to the closing quote. End of file first is
    /// `CS1039`.
    fn scan_verbatim_string(&mut self, start: usize) -> TokenKind {
        self.bump();
        self.bump();
        let mut units = Vec::new();
        loop {
            match self.bump() {
                None => {
                    self.report(DiagnosticKind::UnterminatedStringLiteral, start);
                    break;
                }
                Some('"') if self.peek() == Some('"') => {
                    self.bump();
                    units.push(u16::from(b'"'));
                }
                Some('"') => break,
                Some(c) => push_utf16(&mut units, c),
            }
        }
        TokenKind::StringLiteral(units.into())
    }


    /// Scans an interpolated string literal (C# 6.0): `$"..."`, `$@"..."`, or `@$"..."`, with the
    /// cursor on the `$` (the `@` of the reversed spelling having already been consumed).
    ///
    /// The literal pieces are decoded here -- `{{`/`}}` to single braces, and, when not verbatim,
    /// the backslash escapes -- and each hole is scanned by [`Self::scan_interpolation_hole`],
    /// which runs THIS SAME SCANNER over the hole's expression so its tokens carry real file
    /// offsets. See [`crate::token::InterpolatedString`] for why that matters.
    ///
    /// **A NEWLINE IN A NON-VERBATIM ONE IS `CS1039`, NOT THE `CS1010` A PLAIN STRING GETS.**
    /// Measured: `$"a<newline>b"` reports *Unterminated string literal* where `"a<newline>b"`
    /// reports *Newline in constant*. Two lexical forms one character apart, two codes.
    fn scan_interpolated_string(&mut self, start: usize) -> TokenKind {
        let mut verbatim = false;
        while matches!(self.peek(), Some('$' | '@')) {
            verbatim |= self.peek() == Some('@');
            self.bump();
        }
        self.bump();
        self.gate_feature(Feature::InterpolatedStrings, start);

        let mut parts: Vec<InterpolatedPart> = Vec::new();
        let mut literal: Vec<u16> = Vec::new();
        loop {
            match self.peek() {
                None => {
                    self.report(DiagnosticKind::UnterminatedStringLiteral, start);
                    break;
                }
                Some(c) if !verbatim && is_new_line(c) => {
                    self.report(DiagnosticKind::UnterminatedStringLiteral, start);
                    break;
                }
                Some('"') if verbatim && self.peek_second() == Some('"') => {
                    self.bump();
                    self.bump();
                    literal.push(u16::from(b'"'));
                }
                Some('"') => {
                    self.bump();
                    break;
                }
                Some('{') if self.peek_second() == Some('{') => {
                    self.bump();
                    self.bump();
                    literal.push(u16::from(b'{'));
                }
                Some('{') => {
                    if !literal.is_empty() {
                        parts.push(InterpolatedPart::Literal(
                            core::mem::take(&mut literal).into(),
                        ));
                    }
                    let scanned = self.scan_interpolation_hole(verbatim);
                    let unterminated = scanned.unterminated;
                    parts.push(InterpolatedPart::Hole(scanned.hole));
                    if unterminated {
                        break;
                    }
                }
                Some('}') if self.peek_second() == Some('}') => {
                    self.bump();
                    self.bump();
                    literal.push(u16::from(b'}'));
                }
                Some('}') => {
                    let brace = self.position;
                    self.bump();
                    self.report(DiagnosticKind::UnescapedCloseBraceInInterpolation, brace);
                }
                Some('\\') if !verbatim => self.scan_escape_sequence(&mut literal),
                Some(c) => {
                    self.bump();
                    push_utf16(&mut literal, c);
                }
            }
        }
        if !literal.is_empty() || parts.is_empty() {
            parts.push(InterpolatedPart::Literal(literal.into()));
        }
        TokenKind::InterpolatedString(Box::new(InterpolatedString { parts, verbatim }))
    }

    /// Scans one `{ expression [, alignment] [: format] }` hole, with the cursor on the `{`.
    ///
    /// The expression and the alignment are collected as TOKENS by re-entering
    /// [`Self::next_token`], so a string literal, a comment or a nested interpolation inside a
    /// hole is scanned by the code that already knows how -- and its braces, commas and colons
    /// cannot be mistaken for this hole's delimiters, because they never reach this loop as bare
    /// punctuators.
    ///
    fn scan_interpolation_hole(&mut self, verbatim: bool) -> ScannedHole {
        let hole_start = self.position;
        let mark = self.diagnostics.len();
        self.bump();
        let mut tokens: Vec<Token> = Vec::new();
        let mut alignment: Vec<Token> = Vec::new();
        let mut format: Option<Box<str>> = None;
        let mut depth: u32 = 0;
        let mut open_conditionals: u32 = 0;
        let mut in_alignment = false;
        let mut unterminated = false;
        loop {
            let token = self.next_token();
            let mut ended = false;
            match &token.kind {
                TokenKind::EndOfFile => {
                    self.diagnostics.insert(
                        mark.min(self.diagnostics.len()),
                        Diagnostic::new(
                            DiagnosticKind::InterpolationCloseDelimiterExpected,
                            Span::new(hole_start as u32, self.position as u32),
                        ),
                    );
                    unterminated = true;
                    ended = true;
                }
                TokenKind::Punctuator(
                    Punctuator::OpenParen | Punctuator::OpenBracket | Punctuator::OpenBrace,
                ) => depth += 1,
                TokenKind::Punctuator(Punctuator::CloseParen | Punctuator::CloseBracket) => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Punctuator(Punctuator::CloseBrace) => {
                    if depth == 0 {
                        ended = true;
                    } else {
                        depth -= 1;
                    }
                }
                TokenKind::Punctuator(Punctuator::Comma) if depth == 0 && !in_alignment => {
                    in_alignment = true;
                    continue;
                }
                TokenKind::Punctuator(Punctuator::Question) if depth == 0 => open_conditionals += 1,
                TokenKind::Punctuator(Punctuator::Colon) if depth == 0 => {
                    if open_conditionals > 0 {
                        self.report(
                            DiagnosticKind::ConditionalInInterpolation,
                            token.span.start as usize,
                        );
                    }
                    let scanned = self.scan_interpolation_format(hole_start, verbatim);
                    format = scanned.text;
                    unterminated = scanned.unterminated;
                    ended = true;
                }
                _ => {}
            }
            if ended {
                break;
            }
            if in_alignment {
                alignment.push(token);
            } else {
                tokens.push(token);
            }
        }
        if !tokens.iter().any(|token| !token.is_trivia()) {
            self.report(DiagnosticKind::ExpectedExpression, hole_start);
        }
        if in_alignment && !alignment.iter().any(|token| !token.is_trivia()) {
            self.report(DiagnosticKind::ExpectedExpression, hole_start);
        }
        ScannedHole {
            hole: InterpolatedHole {
                tokens,
                alignment,
                format,
                span: Span::new(hole_start as u32, self.position as u32),
            },
            unterminated,
        }
    }

    /// Reads the format text after the colon and consumes the brace that closes the interpolation.
    /// In a verbatim format, two consecutive quotes represent one quote in the text passed to the
    /// formatter (ECMA-334 6th ed 11.7.3, Interpolated string expressions).
    fn scan_interpolation_format(&mut self, hole_start: usize, verbatim: bool) -> ScannedFormat {
        let mut text = String::new();
        let mut unterminated = false;
        loop {
            match self.peek() {
                None => {
                    self.report(
                        DiagnosticKind::InterpolationCloseDelimiterExpected,
                        hole_start,
                    );
                    unterminated = true;
                    break;
                }
                Some(c) if !verbatim && is_new_line(c) => {
                    self.report(
                        DiagnosticKind::InterpolationCloseDelimiterExpected,
                        hole_start,
                    );
                    unterminated = true;
                    break;
                }
                Some('"') if verbatim && self.peek_second() == Some('"') => {
                    self.bump();
                    self.bump();
                    text.push('"');
                }
                Some('"') => {
                    self.report(
                        DiagnosticKind::InterpolationCloseDelimiterExpected,
                        hole_start,
                    );
                    unterminated = true;
                    break;
                }
                Some('}') => {
                    self.bump();
                    break;
                }
                Some('{') => {
                    let brace = self.position;
                    self.bump();
                    self.report(DiagnosticKind::UnexpectedCharacter { character: '{' }, brace);
                }
                Some(c) => {
                    self.bump();
                    text.push(c);
                }
            }
        }
        if text.is_empty() && !unterminated {
            self.report(DiagnosticKind::EmptyFormatSpecifier, hole_start);
        }
        ScannedFormat {
            text: if text.is_empty() { None } else { Some(text.into()) },
            unterminated,
        }
    }

    /// Decodes one backslash escape (9.4.4.4, 9.4.1) into `units`, with the
    /// scanner positioned at the backslash. An unrecognised escape, a `\x` with
    /// no hex digits, a `\u`/`\U` with too few, or a `\U` above U+10FFFF is
    /// `CS1009`; recovery still consumes the offending characters so scanning of
    /// the rest of the literal continues.
    fn scan_escape_sequence(&mut self, units: &mut Vec<u16>) {
        let escape_start = self.position;
        self.bump();
        let unit = match self.peek() {
            Some('\'') => 0x0027,
            Some('"') => 0x0022,
            Some('\\') => 0x005C,
            Some('0') => 0x0000,
            Some('a') => 0x0007,
            Some('b') => 0x0008,
            Some('f') => 0x000C,
            Some('n') => 0x000A,
            Some('r') => 0x000D,
            Some('t') => 0x0009,
            Some('v') => 0x000B,
            Some('x') => return self.scan_hexadecimal_escape(units, escape_start),
            Some('u') => return self.scan_unicode_escape(units, escape_start, 4),
            Some('U') => return self.scan_unicode_escape(units, escape_start, 8),
            Some(c) => {
                self.report(DiagnosticKind::UnrecognizedEscapeSequence, escape_start);
                self.bump();
                push_utf16(units, c);
                return;
            }
            None => {
                self.report(DiagnosticKind::UnrecognizedEscapeSequence, escape_start);
                return;
            }
        };
        self.bump();
        units.push(unit);
    }

    /// Decodes a hexadecimal escape `\x hex-digit{1,4}` (9.4.4.4) into `units`,
    /// with the scanner positioned at the `x`. The four-digit cap means the
    /// value always fits one UTF-16 code unit. No digits at all is `CS1009`.
    fn scan_hexadecimal_escape(&mut self, units: &mut Vec<u16>, escape_start: usize) {
        self.bump();
        let mut value: u16 = 0;
        let mut digits = 0;
        while digits < 4 {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(16)) else {
                break;
            };
            value = value * 16 + digit as u16;
            self.bump();
            digits += 1;
        }
        if digits == 0 {
            self.report(DiagnosticKind::UnrecognizedEscapeSequence, escape_start);
            units.push(REPLACEMENT_UNIT);
            return;
        }
        units.push(value);
    }

    /// Decodes a Unicode escape (9.4.1) into `units`, with the scanner
    /// positioned at the `u` or `U`. `width` is 4 for `\u` and 8 for `\U`;
    /// exactly that many hex digits are required. A four-digit `\u` yields the
    /// 16-bit value directly, so a lone surrogate is representable; an
    /// eight-digit `\U` is a scalar value encoded as UTF-16, one or two units.
    /// Too few digits, or a `\U` value that is not a Unicode scalar, is `CS1009`.
    fn scan_unicode_escape(&mut self, units: &mut Vec<u16>, escape_start: usize, width: u32) {
        self.bump();
        let mut value: u32 = 0;
        for _ in 0..width {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(16)) else {
                self.report(DiagnosticKind::UnrecognizedEscapeSequence, escape_start);
                units.push(REPLACEMENT_UNIT);
                return;
            };
            value = value * 16 + digit;
            self.bump();
        }
        if width == 4 {
            units.push(value as u16);
        } else if let Some(scalar) = char::from_u32(value) {
            push_utf16(units, scalar);
        } else {
            self.report(DiagnosticKind::UnrecognizedEscapeSequence, escape_start);
            units.push(REPLACEMENT_UNIT);
        }
    }

    fn scan_numeric_literal(&mut self, start: usize) -> TokenKind {
        if self.peek() == Some('.') {
            self.bump();
            let mut run = self.consume_digit_run(10);
            let (_, exponent_run) = self.consume_exponent();
            run |= exponent_run;
            self.gate_digit_run(run, start);
            let value_end = self.position;
            let suffix = self.try_consume_real_suffix().unwrap_or(RealSuffix::None);
            return self.numeric_real_token(&self.source[start..value_end], suffix, start);
        }

        let prefixed = match (self.peek(), self.peek_second()) {
            (Some('0'), Some('x' | 'X')) => Some((16, None)),
            (Some('0'), Some('b' | 'B')) => Some((2, Some(Feature::BinaryLiterals))),
            _ => None,
        };
        if let Some((radix, gated)) = prefixed {
            self.bump();
            self.bump();
            if let Some(feature) = gated {
                self.gate_feature(feature, start);
            }
            let digits_start = self.position;
            let run = self.consume_digit_run(radix);
            if !run.digit {
                self.report(DiagnosticKind::MalformedNumericLiteral, start);
            }
            self.gate_digit_run(run, start);
            let digits = &self.source[digits_start..self.position];
            let suffix = self.consume_integer_suffix();
            let value = self.parse_integer_value(digits, radix, start);
            return TokenKind::IntegerLiteral { value, suffix };
        }

        let digits_start = self.position;
        let mut run = self.consume_digit_run(10);
        let integer_digits_end = self.position;

        let mut is_real = false;
        if self.peek() == Some('.') && self.peek_second().is_some_and(|c| c.is_ascii_digit()) {
            is_real = true;
            self.bump();
            run |= self.consume_digit_run(10);
        }
        let (has_exponent, exponent_run) = self.consume_exponent();
        if has_exponent {
            is_real = true;
            run |= exponent_run;
        }
        self.gate_digit_run(run, start);

        if is_real {
            let value_end = self.position;
            let suffix = self.try_consume_real_suffix().unwrap_or(RealSuffix::None);
            self.numeric_real_token(&self.source[start..value_end], suffix, start)
        } else if let Some(suffix) = self.try_consume_real_suffix() {
            self.numeric_real_token(&self.source[start..integer_digits_end], suffix, start)
        } else {
            let digits = &self.source[digits_start..integer_digits_end];
            let suffix = self.consume_integer_suffix();
            let value = self.parse_integer_value(digits, 10, start);
            TokenKind::IntegerLiteral { value, suffix }
        }
    }

    /// Converts a `float` or `double` literal's text (without its suffix or separators) to the
    /// value's bits, as `f64` bits for either type: a `float` widens to `f64` exactly. A value too
    /// large for the literal's type is `RealLiteralOutOfRange`, and text the parser rejects is
    /// `MalformedNumericLiteral`.
    fn parse_real_value(&mut self, text: &str, suffix: RealSuffix, start: usize) -> u64 {
        let (parsed, type_name) = if suffix == RealSuffix::Float {
            (text.parse::<f32>().map(f64::from), "float")
        } else {
            (text.parse::<f64>(), "double")
        };
        match parsed {
            Ok(value) if value.is_infinite() => {
                self.report(DiagnosticKind::RealLiteralOutOfRange { type_name }, start);
                0
            }
            Ok(value) => value.to_bits(),
            Err(_) => {
                self.report(DiagnosticKind::MalformedNumericLiteral, start);
                0
            }
        }
    }

    /// Builds the token for a real-literal text (without its suffix). A `decimal` (`m`) literal
    /// keeps its exact 96-bit mantissa and scale, except that ISO-1 gives zero literals scale zero;
    /// a `float` or `double` is kept as `f64` bits.
    fn numeric_real_token(&mut self, text: &str, suffix: RealSuffix, start: usize) -> TokenKind {
        let stripped;
        let text = if text.contains('_') {
            stripped = text.replace('_', "");
            stripped.as_str()
        } else {
            text
        };
        if suffix == RealSuffix::Decimal {
            if let Some((lo, mid, hi, scale)) = parse_decimal_literal(text) {
                let scale = if self.options.version.decimal_zero_literal_is_normalized()
                    && lo == 0
                    && mid == 0
                    && hi == 0
                {
                    0
                } else {
                    scale
                };
                return TokenKind::DecimalLiteral { lo, mid, hi, scale };
            }
            self.report(
                DiagnosticKind::RealLiteralOutOfRange {
                    type_name: "decimal",
                },
                start,
            );
            return TokenKind::DecimalLiteral {
                lo: 0,
                mid: 0,
                hi: 0,
                scale: 0,
            };
        }
        let bits = self.parse_real_value(text, suffix, start);
        TokenKind::RealLiteral { bits, suffix }
    }

    fn consume_decimal_digits(&mut self) -> DigitRun {
        self.consume_digit_run(10)
    }


    /// Consumes a run of `radix` digits, taking `_` separators along with them, and reports the
    /// shape back so the caller can gate it. Consuming first and judging after is deliberate: a
    /// separator in the wrong place is still part of the literal, so scanning past it keeps one
    /// mistake from cascading into the next token.
    fn consume_digit_run(&mut self, radix: u32) -> DigitRun {
        let mut run = DigitRun {
            leading_separator: self.peek() == Some('_'),
            ..DigitRun::default()
        };
        loop {
            match self.peek() {
                Some('_') => {
                    run.separator = true;
                    run.trailing_separator = true;
                }
                Some(c) if c.is_digit(radix) => {
                    run.digit = true;
                    run.trailing_separator = false;
                }
                _ => break,
            }
            self.bump();
        }
        run
    }

    /// Reports whatever a digit run's separators require, MEASURED against csc rather than assumed
    /// -- the obvious guesses are wrong in three places.
    ///
    fn gate_digit_run(&mut self, run: DigitRun, start: usize) {
        if run.trailing_separator {
            self.report(DiagnosticKind::MalformedNumericLiteral, start);
            return;
        }
        if run.separator && Feature::DigitSeparators.gate_against(self.options.version).is_some() {
            self.gate_feature(Feature::DigitSeparators, start);
        } else if run.leading_separator
            && Feature::LeadingDigitSeparator
                .gate_against(self.options.version)
                .is_some()
        {
            self.gate_feature(Feature::LeadingDigitSeparator, start);
        }
    }

    /// Refuses `feature` at `start` unless this compilation can admit it, and says WHICH of the
    /// two bits refused it.
    ///
    /// **THE ONLY PLACE IN THE LEXER THAT RAISES A FEATURE GATE**, and the decision is
    /// [`Feature::gate_against`]'s -- the same one the parser's `gate_feature` and the binder's
    /// use, so a construct cannot be refused one way lexically and another way semantically.
    ///
    fn gate_feature(&mut self, feature: Feature, start: usize) {
        let kind = match feature.gate_against(self.options.version) {
            None => return,
            Some(FeatureGate::RequiresLaterVersion { feature, required }) => {
                DiagnosticKind::FeatureRequiresLaterVersion {
                    feature,
                    required,
                    current: self.options.version,
                }
            }
            Some(FeatureGate::NotInThisBuild { feature, instead }) => {
                DiagnosticKind::FeatureNotInThisBuild {
                    feature,
                    permitted_by: self.options.version,
                    instead,
                }
            }
        };
        self.report(kind, start);
    }

    /// Consumes an `e`/`E` exponent if one is present, returning whether it was and the shape of
    /// its digit run -- separators are legal there too (`1e1_0`), measured.
    fn consume_exponent(&mut self) -> (bool, DigitRun) {
        if !matches!(self.peek(), Some('e' | 'E')) {
            return (false, DigitRun::default());
        }
        let exponent_start = self.position;
        self.bump();
        if matches!(self.peek(), Some('+' | '-')) {
            self.bump();
        }
        let digits_start = self.position;
        let run = self.consume_digit_run(10);
        if self.position == digits_start {
            self.report(DiagnosticKind::MalformedNumericLiteral, exponent_start);
        }
        (true, run)
    }

    fn try_consume_real_suffix(&mut self) -> Option<RealSuffix> {
        let suffix = match self.peek() {
            Some('f' | 'F') => RealSuffix::Float,
            Some('d' | 'D') => RealSuffix::Double,
            Some('m' | 'M') => RealSuffix::Decimal,
            _ => return None,
        };
        self.bump();
        Some(suffix)
    }

    fn consume_integer_suffix(&mut self) -> IntegerSuffix {
        let mut unsigned = false;
        let mut long = false;
        loop {
            match self.peek() {
                Some('u' | 'U') if !unsigned => unsigned = true,
                Some('l' | 'L') if !long => long = true,
                _ => break,
            }
            self.bump();
        }
        match (unsigned, long) {
            (false, false) => IntegerSuffix::None,
            (true, false) => IntegerSuffix::Unsigned,
            (false, true) => IntegerSuffix::Long,
            (true, true) => IntegerSuffix::UnsignedLong,
        }
    }

    fn parse_integer_value(&mut self, digits: &str, radix: u32, start: usize) -> u64 {
        let mut value: u64 = 0;
        for c in digits.chars().filter(|&c| c != '_') {
            let digit = c
                .to_digit(radix)
                .expect("the scanner validated these digits");
            let next = value
                .checked_mul(u64::from(radix))
                .and_then(|scaled| scaled.checked_add(u64::from(digit)));
            match next {
                Some(updated) => value = updated,
                None => {
                    self.report(DiagnosticKind::IntegerLiteralTooLarge, start);
                    return 0;
                }
            }
        }
        value
    }

    /// Recognizes a post-1.0 operator at the current position that the target version does not
    /// support (`??`, from C# 2.0), reports a `CS8022`
    /// feature diagnostic, consumes it as one token, and returns `Unknown`. Without this, maximal
    /// munch over the 1.0 operator set would split it (`=` then `>`, two `?`, ...) and the error
    /// would name those, not the feature. `?.` is NOT gated when a digit follows -- it is then a
    /// conditional `?` and a `.5`-style real literal (`a ?.5 : b`), valid in any version (9.4.4.3).
    /// The opaque `Unknown` would otherwise trip a parser cascade at the same offset; that secondary
    /// cascade is dropped downstream (`without_gated_operator_cascades`) so only this CS8022 stands.
    ///
    fn try_gate_post_1_0_operator(&mut self, start: usize) -> Option<TokenKind> {
        const GATED: &[(&str, Feature)] = &[
            ("??", Feature::NullCoalescing),
        ];
        let rest = self.remaining();
        // Leave the entire assignment token for the parser's version check.
        if rest.starts_with("??=") {
            return None;
        }
        for &(spelling, feature) in GATED {
            if !rest.starts_with(spelling)
                || feature.gate_against(self.options.version).is_none()
            {
                continue;
            }
            self.position += spelling.len();
            self.gate_feature(feature, start);
            return Some(TokenKind::Unknown);
        }
        None
    }

    /// Tries to scan an operator or punctuator at the current position by maximal
    /// munch, taking the longest spelling that matches (9.4.5). Returns `None`
    /// without advancing if none matches.
    fn try_scan_operator(&mut self) -> Option<Punctuator> {
        let rest = self.remaining();
        for length in (1..=3).rev() {
            if rest.len() >= length && rest.is_char_boundary(length) {
                if let Some(punctuator) = Punctuator::from_text(&rest[..length]) {
                    self.position += length;
                    return Some(punctuator);
                }
            }
        }
        None
    }

    fn report(&mut self, kind: DiagnosticKind, start: usize) {
        let span = Span::new(start as u32, self.position as u32);
        self.diagnostics.push(Diagnostic::new(kind, span));
    }

    fn peek(&self) -> Option<char> {
        self.remaining().chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut chars = self.remaining().chars();
        chars.next();
        chars.next()
    }

    fn remaining(&self) -> &'a str {
        &self.source[self.position..]
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.position += c.len_utf8();
        Some(c)
    }
}

/// What [`Lexer::scan_interpolation_hole`] found: the hole, and whether the string was cut short
/// inside it. The flag is separate from the hole because the ENCLOSING scanner is the one that has
/// to stop -- without it a `$"a{b` would keep looking for a closing quote that the hole already
/// ran past, and report the same file twice.
struct ScannedHole {
    hole: InterpolatedHole,
    unterminated: bool,
}

/// What [`Lexer::scan_interpolation_format`] found, for the same reason.
struct ScannedFormat {
    text: Option<Box<str>>,
    unterminated: bool,
}

/// A line terminator (9.3.1). A CR/LF pair is combined into one by the scanner.
/// Parses a `decimal`-literal's numeric text (digits with an optional `.` and `e`/`E` exponent, no
/// suffix or sign) to `(lo, mid, hi, scale)` -- the 96-bit integer mantissa split into three `u32`
/// and the power-of-ten scale, so the value is `mantissa x 10^-scale`. A literal too precise for
/// that form (more than 28 fractional places, or more significant digits than 96 bits hold) is
/// rounded to the NEAREST representable decimal, ties to even -- csc's behavior, probed rather
/// than assumed: `2.5e-28m` is `2e-28`, `4.5e-28m` is `4e-28`, `5e-29m` is a zero of scale
/// 28, and `7922816251426433759354395033.59m` re-scales to `...034`. `None` only when even the
/// rounded value is out of range (the integer part exceeds 96 bits). (The sign of `-2.5m` is a
/// separate unary minus, folded later, not part of the literal.)
fn parse_decimal_literal(text: &str) -> Option<(u32, u32, u32, u8)> {
    let (mantissa_text, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exp)) => {
            let (negative, digits) = match exp.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, exp.strip_prefix('+').unwrap_or(exp)),
            };
            let magnitude = digits
                .bytes()
                .filter(u8::is_ascii_digit)
                .fold(0i64, |value, digit| {
                    (value * 10 + i64::from(digit - b'0')).min(1 << 40)
                });
            (mantissa, if negative { -magnitude } else { magnitude })
        }
        None => (text, 0),
    };
    let mut mantissa: u128 = 0;
    let mut scale: i64 = -exponent;
    let mut after_point = false;
    let mut sticky = false;
    for ch in mantissa_text.chars() {
        if ch == '.' {
            after_point = true;
            continue;
        }
        let digit = ch.to_digit(10)?;
        if mantissa <= (u128::MAX - u128::from(digit)) / 10 {
            mantissa = mantissa * 10 + u128::from(digit);
            if after_point {
                scale += 1;
            }
        } else {
            sticky |= digit != 0;
            if !after_point {
                scale -= 1;
            }
        }
    }
    if mantissa == 0 {
        return Some((0, 0, 0, scale.clamp(0, 28) as u8));
    }
    while scale < 0 {
        mantissa = mantissa.checked_mul(10)?;
        scale += 1;
    }
    if scale > 67 {
        return Some((0, 0, 0, 28));
    }
    const MAX96: u128 = 0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF;
    let mut round_digit: u128 = 0;
    while scale > 28 || mantissa > MAX96 {
        if scale == 0 {
            return None;
        }
        sticky |= round_digit != 0;
        round_digit = mantissa % 10;
        mantissa /= 10;
        scale -= 1;
    }
    if round_digit > 5 || (round_digit == 5 && (sticky || mantissa % 2 == 1)) {
        mantissa += 1;
        if mantissa > MAX96 {
            if scale == 0 {
                return None;
            }
            let carry_digit = mantissa % 10;
            mantissa /= 10;
            scale -= 1;
            if carry_digit > 5 {
                mantissa += 1;
            }
        }
    }
    Some((
        mantissa as u32,
        (mantissa >> 32) as u32,
        (mantissa >> 64) as u32,
        scale as u8,
    ))
}

/// An identifier's name in Unicode Normalization Form C (9.4.2). ASCII is already NFC, so only a
/// non-ASCII spelling is normalized -- the common path stays allocation-light, and a build that
/// never lexes a non-ASCII identifier drops the normalization tables.
fn nfc_identifier(text: &str) -> Box<str> {
    if text.is_ascii() {
        text.into()
    } else {
        lamella_unicode::normalize(text, lamella_unicode::NormalizationForm::Nfc).into()
    }
}

/// A line terminator (9.3.2): carriage return (U+000D), line feed (U+000A), next line (U+0085),
/// line separator (U+2028), or paragraph separator (U+2029). These end a single-line comment and
/// advance the line count; they are NOT white space (9.3.3). Public because the debug-info line
/// map counts the same set, so the PDB's line numbers agree with the lexer (and with csc) on a
/// source that uses a CR, NEL, or Unicode line/paragraph separator.
pub fn is_new_line(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

/// White space (9.3.3): a Unicode space separator (class Zs -- the space U+0020, NBSP, the
/// U+2000..U+200A set, etc.), or one of the spec's three explicit characters (horizontal tab,
/// vertical tab, form feed). Line terminators (9.3.2, e.g. CR/LF/U+2028/U+2029) are NOT white
/// space -- they are recognized separately by [`is_new_line`].
fn is_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\u{000B}' | '\u{000C}')
        || lamella_unicode::general_category(c as u32)
            == lamella_unicode::GeneralCategory::SpaceSeparator
}

/// A letter-character (9.4.2): a Unicode letter (classes Lu, Ll, Lt, Lm, Lo) or letter-number
/// (class Nl, e.g. the Roman numerals).
fn is_letter_character(c: char) -> bool {
    let category = lamella_unicode::general_category(c as u32);
    category.is_letter() || category == lamella_unicode::GeneralCategory::LetterNumber
}

/// Checks the characters of an identifier supplied outside the source file.
/// The caller supplies the name itself, without a verbatim prefix or escapes
/// (ECMA-334 2nd ed 9.4.2, Identifiers).
#[must_use]
pub fn is_identifier_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_identifier_start) && chars.all(is_identifier_part)
}

/// A literal identifier-start character (ECMA-334 2nd ed 9.4.2, Identifiers).
fn is_identifier_start(c: char) -> bool {
    c == '_' || is_letter_character(c)
}

/// An identifier-part character (9.4.2): a letter-character, a decimal digit (class Nd), a
/// connecting character (class Pc -- includes `_`), a combining mark (Mn/Mc), or a formatting
/// character (class Cf).
fn is_identifier_part(c: char) -> bool {
    use lamella_unicode::GeneralCategory::{
        ConnectorPunctuation, DecimalDigitNumber, Format, NonSpacingMark, SpacingCombiningMark,
    };
    is_letter_character(c)
        || matches!(
            lamella_unicode::general_category(c as u32),
            DecimalDigitNumber | ConnectorPunctuation | NonSpacingMark | SpacingCombiningMark | Format
        )
}

/// Recognizes the Unicode formatting characters ignored when comparing identifiers
/// (ECMA-334 2nd ed 9.4.2, Identifiers).
pub(crate) fn is_format_char(c: char) -> bool {
    matches!(
        lamella_unicode::general_category(c as u32),
        lamella_unicode::GeneralCategory::Format
    )
}

/// The shape of a scanned digit run, so the caller can gate its separators once per literal rather
/// than at each digit.
///
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DigitRun {
    /// At least one actual digit was consumed.
    digit: bool,
    /// At least one `_` appeared anywhere in the run.
    separator: bool,
    /// The run began with `_` -- after a base prefix that is C# 7.2''s `leading digit separator`.
    leading_separator: bool,
    /// The run ENDED on `_`, which is `CS1013 Invalid number` at every version.
    trailing_separator: bool,
}

impl core::ops::BitOrAssign for DigitRun {
    fn bitor_assign(&mut self, other: DigitRun) {
        self.digit |= other.digit;
        self.separator |= other.separator;
        self.leading_separator |= other.leading_separator;
        self.trailing_separator |= other.trailing_separator;
    }
}

/// The Unicode replacement character (U+FFFD), stood in for one ill-formed
/// escape so the rest of the literal still scans and a character literal with a
/// single bad escape counts as one character rather than as empty.
const REPLACEMENT_UNIT: u16 = 0xFFFD;

/// Appends the UTF-16 encoding of `scalar` to `units`: one code unit for a
/// character in the Basic Multilingual Plane, a surrogate pair for one above it.
fn push_utf16(units: &mut Vec<u16>, scalar: char) {
    let mut buffer = [0u16; 2];
    units.extend_from_slice(scalar.encode_utf16(&mut buffer));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scans `source` at `version` and returns its one interpolated-string token, or `None`.
    fn interpolated(source: &str, version: LanguageVersion) -> Option<InterpolatedString> {
        let mut options = LexOptions::default();
        options.version = version;
        tokenize_with(source, options)
            .tokens
            .into_iter()
            .find_map(|token| match token.kind {
                TokenKind::InterpolatedString(string) => Some(*string),
                _ => None,
            })
    }

    /// The literal pieces and the hole SOURCE of an interpolated string, rendered flat so a test
    /// reads as the shape it is asserting: `a`, `{b}`, `c`.
    fn interpolation_shape(source: &str) -> String {
        let string = interpolated(source, LanguageVersion::CSharp6).expect("an interpolated string");
        let mut out = String::new();
        for part in &string.parts {
            match part {
                InterpolatedPart::Literal(units) => {
                    out.push('[');
                    out.push_str(&String::from_utf16_lossy(units));
                    out.push(']');
                }
                InterpolatedPart::Hole(hole) => {
                    out.push('{');
                    for token in &hole.tokens {
                        if !token.is_trivia() {
                            out.push_str(&source[token.span.start as usize..token.span.end as usize]);
                        }
                    }
                    if !hole.alignment.is_empty() {
                        out.push(',');
                        for token in &hole.alignment {
                            if !token.is_trivia() {
                                out.push_str(
                                    &source[token.span.start as usize..token.span.end as usize],
                                );
                            }
                        }
                    }
                    if let Some(format) = &hole.format {
                        out.push(':');
                        out.push_str(format);
                    }
                    out.push('}');
                }
            }
        }
        out
    }

    #[test]
    fn an_interpolated_string_splits_into_literals_and_holes() {
        assert_eq!(interpolation_shape("$\"plain\""), "[plain]");
        assert_eq!(interpolation_shape("$\"a{b}c\""), "[a]{b}[c]");
        assert_eq!(interpolation_shape("$\"{b}\""), "{b}");
        assert_eq!(interpolation_shape("$\"\""), "[]");
        assert_eq!(interpolation_shape("$\"{n,10}\""), "{n,10}");
        assert_eq!(interpolation_shape("$\"{n:X}\""), "{n:X}");
        assert_eq!(interpolation_shape("$\"{n,-8:X4}\""), "{n,-8:X4}");
    }

    #[test]
    fn a_doubled_brace_is_one_brace_and_does_not_open_a_hole() {
        assert_eq!(interpolation_shape("$\"a{{b}}c\""), "[a{b}c]");
        assert_eq!(interpolation_shape("$\"{{{n}}}\""), "[{]{n}[}]");
    }

    #[test]
    fn a_hole_is_scanned_by_the_whole_scanner_so_its_nesting_is_free() {
        assert_eq!(interpolation_shape("$\"{\"}\"}\""), "{\"}\"}");
        assert_eq!(interpolation_shape("$\"{f(a,b)}\""), "{f(a,b)}");
        assert_eq!(interpolation_shape("$\"{(c?1:2)}\""), "{(c?1:2)}");
        assert_eq!(interpolation_shape("$\"{a[0]}\""), "{a[0]}");
        assert_eq!(interpolation_shape("$\"a{$\"i{s}\"}b\""), "[a]{$\"i{s}\"}[b]");
    }

    #[test]
    fn a_newline_inside_a_hole_is_fine_and_one_in_the_text_is_not() {
        assert_eq!(interpolation_shape("$\"{n\n}\""), "{n}");
        let mut options = LexOptions::default();
        options.version = LanguageVersion::CSharp6;
        let codes: Vec<u16> = tokenize_with("$\"a\nb\"", options)
            .diagnostics
            .iter()
            .map(|d| d.kind.code())
            .collect();
        assert_eq!(codes.first(), Some(&1039), "expected CS1039 first, got {codes:?}");
    }

    #[test]
    fn a_verbatim_interpolated_string_takes_backslashes_literally() {
        assert_eq!(interpolation_shape("$@\"a\\b{s}\""), "[a\\b]{s}");
        assert_eq!(interpolation_shape("$@\"a\"\"b\""), "[a\"b]");
        assert_eq!(interpolation_shape("$\"a\\tb\""), "[a\tb]");
    }

    #[test]
    fn each_malformed_interpolation_draws_cscs_own_code() {
        let codes = |source: &str| -> Vec<u16> {
            let mut options = LexOptions::default();
            options.version = LanguageVersion::CSharp6;
            tokenize_with(source, options)
                .diagnostics
                .iter()
                .map(|d| d.kind.code())
                .collect()
        };
        assert!(codes("$\"a{b\"").contains(&8076), "unclosed hole is CS8076");
        assert!(codes("$\"a}b\"").contains(&8086), "a lone `}}` is CS8086");
        assert!(codes("$\"{}\"").contains(&1733), "an empty hole is CS1733");
        assert!(codes("$\"{n,}\"").contains(&1733), "an empty alignment is CS1733");
        assert!(codes("$\"{n:}\"").contains(&8089), "an empty specifier is CS8089");
        assert!(codes("$\"{c ? a : b}\"").contains(&8361), "a bare conditional is CS8361");
        assert!(codes("$\"{n:0;{0}}\"").contains(&1056), "a `{{` in a specifier is CS1056");
        assert!(!codes("$\"{(c ? a : b)}\"").contains(&8361));
    }

    #[test]
    fn the_two_orderings_of_the_prefix_are_two_rungs() {
        let codes = |source: &str, version: LanguageVersion| -> Vec<u16> {
            let mut options = LexOptions::default();
            options.version = version;
            tokenize_with(source, options)
                .diagnostics
                .iter()
                .map(|d| d.kind.code())
                .collect()
        };
        assert!(codes("@$\"a{b}\"", LanguageVersion::CSharp6).contains(&8401));
        assert!(codes("@$\"a{b}\"", LanguageVersion::CSharp7).contains(&8401));
        assert!(!codes("@$\"a{b}\"", LanguageVersion::CSharp8).contains(&8401));
        assert!(!codes("$@\"a{b}\"", LanguageVersion::CSharp6).contains(&8401));
        assert_eq!(
            interpolated("@$\"a\\b{s}\"", LanguageVersion::CSharp8),
            interpolated("$@\"a\\b{s}\"", LanguageVersion::CSharp8)
        );
    }

    #[test]
    fn a_dollar_that_begins_no_interpolation_is_cs1056() {
        let codes = |source: &str| -> Vec<u16> {
            let mut options = LexOptions::default();
            options.version = LanguageVersion::CSharp6;
            tokenize_with(source, options)
                .diagnostics
                .iter()
                .map(|d| d.kind.code())
                .collect()
        };
        assert_eq!(codes("$"), alloc::vec![1056]);
        assert_eq!(codes("$'a'"), alloc::vec![1056]);
    }

    #[test]
    fn the_interpolation_gate_is_the_c_sharp_6_one_and_names_the_feature() {
        let mut options = LexOptions::default();
        options.version = LanguageVersion::CSharp5;
        let diagnostics = tokenize_with("$\"a{b}\"", options).diagnostics;
        let gate = diagnostics
            .iter()
            .find(|d| d.kind.code() == 8026)
            .expect("the C# 5 gate code");
        assert_eq!(
            alloc::format!("{}", gate.kind),
            "Feature 'interpolated strings' is not available in C# 5. \
             Please use language version 6 or greater."
        );
    }
    use crate::diagnostic::Severity;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    fn kinds(source: &str) -> Vec<TokenKind> {
        tokenize(source)
            .tokens
            .into_iter()
            .map(|token| token.kind)
            .collect()
    }

    /// Tokenizes under `version` and returns the diagnostic codes, so a dialect-sensitive literal
    /// can be checked at more than one rung.
    fn codes_at(source: &str, version: crate::version::LanguageVersion) -> Vec<u16> {
        let options = LexOptions {
            version,
            ..LexOptions::default()
        };
        tokenize_with(source, options)
            .diagnostics
            .iter()
            .map(|d| d.kind.code())
            .collect()
    }

    #[test]
    fn binary_literals_and_digit_separators_follow_cscs_rules_exactly() {
        use crate::version::LanguageVersion::{CSharp1, CSharp7, CSharp7_2};


        assert_eq!(codes_at("0b1010_0101", CSharp1), [8022, 8022]);
        assert_eq!(codes_at("0b1010", CSharp1), [8022]);
        assert_eq!(codes_at("0b1010_0101", CSharp7), []);
        assert_eq!(codes_at("1_000_000", CSharp7), []);
        assert_eq!(codes_at("0xFF_FF", CSharp7), []);
        assert_eq!(int_value("0b1010_0101"), 0xA5);
        assert_eq!(int_value("1_000_000"), 1_000_000);

        assert_eq!(codes_at("1__0", CSharp7), []);
        assert_eq!(int_value("1__0"), 10);

        assert_eq!(codes_at("0x_FF", CSharp7), [8107]);
        assert_eq!(codes_at("0b_1010", CSharp7), [8107]);
        assert_eq!(codes_at("0x_FF", CSharp7_2), []);
        assert_eq!(codes_at("0b_1010", CSharp7_2), []);

        assert_eq!(codes_at("1_", CSharp1), [1013]);
        assert_eq!(codes_at("1_", CSharp7_2), [1013]);

        assert_eq!(codes_at("1_0.0_1", CSharp7), []);
        assert_eq!(codes_at("1e1_0", CSharp7), []);

        assert_eq!(codes_at("0b2", CSharp7), [1013]);
        assert_eq!(codes_at("0b2", CSharp1), [8022, 1013]);
    }

    /// The value of a source text that scans to a single integer literal.
    fn int_value(source: &str) -> u64 {
        match tokenize_with(
            source,
            LexOptions {
                version: crate::version::LanguageVersion::CSharp7_2,
                ..LexOptions::default()
            },
        )
        .tokens
        .into_iter()
        .find_map(|token| match token.kind {
            TokenKind::IntegerLiteral { value, .. } => Some(value),
            _ => None,
        }) {
            Some(value) => value,
            None => panic!("{source} did not scan to an integer literal"),
        }
    }

    #[test]
    fn a_leading_byte_order_mark_is_skipped() {
        assert_eq!(kinds("\u{FEFF}class C { }"), kinds("class C { }"));
        assert!(tokenize("\u{FEFF}class C { }").diagnostics.is_empty());
    }

    fn ident(text: &str) -> TokenKind {
        TokenKind::Identifier(text.into())
    }

    fn int(value: u64, suffix: IntegerSuffix) -> TokenKind {
        TokenKind::IntegerLiteral { value, suffix }
    }

    fn real(value: f64, suffix: RealSuffix) -> TokenKind {
        TokenKind::RealLiteral {
            bits: value.to_bits(),
            suffix,
        }
    }

    #[test]
    fn decimal_integer_literals() {
        assert_eq!(
            kinds("0"),
            vec![int(0, IntegerSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("42"),
            vec![int(42, IntegerSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("007"),
            vec![int(7, IntegerSuffix::None), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn hexadecimal_integer_literals() {
        assert_eq!(
            kinds("0xFF"),
            vec![int(255, IntegerSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("0X10"),
            vec![int(16, IntegerSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("0xcafe"),
            vec![int(0xcafe, IntegerSuffix::None), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn integer_suffixes_in_any_order() {
        assert_eq!(
            kinds("1u"),
            vec![int(1, IntegerSuffix::Unsigned), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1L"),
            vec![int(1, IntegerSuffix::Long), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1ul"),
            vec![int(1, IntegerSuffix::UnsignedLong), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1LU"),
            vec![int(1, IntegerSuffix::UnsignedLong), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn ulong_max_is_fine_but_one_more_overflows() {
        let max = tokenize("18446744073709551615");
        assert_eq!(max.tokens[0].kind, int(u64::MAX, IntegerSuffix::None));
        assert!(max.diagnostics.is_empty());

        let over = tokenize("18446744073709551616");
        assert_eq!(over.diagnostics.len(), 1);
        assert_eq!(over.diagnostics[0].code(), 1021);
    }

    #[test]
    fn real_literals_in_their_several_forms() {
        assert_eq!(
            kinds("1.5"),
            vec![real(1.5, RealSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds(".5"),
            vec![real(0.5, RealSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1e10"),
            vec![real(1e10, RealSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1.5E-3"),
            vec![real(1.5e-3, RealSuffix::None), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("1f"),
            vec![real(1.0, RealSuffix::Float), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("2.0d"),
            vec![real(2.0, RealSuffix::Double), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("3m"),
            vec![
                TokenKind::DecimalLiteral {
                    lo: 3,
                    mid: 0,
                    hi: 0,
                    scale: 0
                },
                TokenKind::EndOfFile
            ]
        );
    }

    #[test]
    fn a_dot_after_digits_is_member_access_not_a_fraction() {
        let significant: Vec<TokenKind> = tokenize("1.Foo")
            .tokens
            .into_iter()
            .map(|token| token.kind)
            .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
            .collect();
        assert_eq!(
            significant,
            vec![
                int(1, IntegerSuffix::None),
                TokenKind::Punctuator(Punctuator::Dot),
                ident("Foo")
            ]
        );
    }

    #[test]
    fn empty_source_is_just_end_of_file() {
        assert_eq!(kinds(""), vec![TokenKind::EndOfFile]);
    }

    #[test]
    fn keywords_and_identifiers_are_distinguished() {
        assert_eq!(
            kinds("class"),
            vec![TokenKind::Keyword(Keyword::Class), TokenKind::EndOfFile]
        );
        assert_eq!(kinds("Hello"), vec![ident("Hello"), TokenKind::EndOfFile]);
        assert_eq!(kinds("_x1"), vec![ident("_x1"), TokenKind::EndOfFile]);
    }

    /// `#nullable` is collected like a pragma: what it governs (CS8632) is the binder's, decided by
    /// position. Every row is a spelling csc accepts.
    #[test]
    fn nullable_directives_are_collected_with_their_setting_and_target() {
        let eight = LexOptions {
            version: LanguageVersion::CSharp8,
            ..LexOptions::default()
        };
        let source = "#nullable enable\nclass C { }\n#nullable disable annotations\n\
                      #  nullable restore warnings // back\n#nullable enable // on\n";
        let scanned = tokenize_with(source, eight);
        assert!(scanned.diagnostics.is_empty(), "{:?}", scanned.diagnostics);
        let read: Vec<(u32, NullableSetting, NullableTarget)> = scanned
            .nullable_directives
            .iter()
            .map(|directive| (directive.position, directive.setting, directive.target))
            .collect();
        assert_eq!(
            read,
            [
                (0, NullableSetting::Enable, NullableTarget::Both),
                (29, NullableSetting::Disable, NullableTarget::Annotations),
                (59, NullableSetting::Restore, NullableTarget::Warnings),
                (96, NullableSetting::Enable, NullableTarget::Both),
            ]
        );
    }

    /// Each malformed spelling, with the code and the column csc gives it: CS8637 where the setting
    /// should be (the words are case-sensitive, and a bare `#nullable` has none), CS8668 where a
    /// target should be, and CS1025 for anything after a valid target.
    #[test]
    fn a_malformed_nullable_directive_is_reported_where_csc_reports_it() {
        let at = |source: &str| -> Vec<(u16, u32)> {
            let options = LexOptions {
                version: LanguageVersion::CSharp8,
                ..LexOptions::default()
            };
            tokenize_with(source, options)
                .diagnostics
                .iter()
                .map(|d| (d.kind.code(), d.span.start))
                .collect()
        };
        assert_eq!(at("#nullable\n"), [(8637, 9)]);
        assert_eq!(at("#nullable maybe\n"), [(8637, 10)]);
        assert_eq!(at("#nullable ENABLE\n"), [(8637, 10)]);
        assert_eq!(at("#nullable enable junk\n"), [(8668, 17)]);
        assert_eq!(at("#nullable enable /* x */\n"), [(8668, 17)]);
        assert_eq!(at("#nullable enable warnings junk\n"), [(1025, 26)]);
        let options = LexOptions {
            version: LanguageVersion::CSharp8,
            ..LexOptions::default()
        };
        assert!(tokenize_with("#nullable maybe\n", options).nullable_directives.is_empty());
    }

    /// Before C# 8.0 the directive is gated at its NAME -- column 4 when spaces follow the `#` --
    /// and still checked, so csc's two errors both appear.
    #[test]
    fn a_nullable_directive_before_csharp_8_is_gated_at_its_name() {
        let at = |source: &str| -> Vec<(u16, u32)> {
            let options = LexOptions {
                version: LanguageVersion::CSharp7_3,
                ..LexOptions::default()
            };
            tokenize_with(source, options)
                .diagnostics
                .iter()
                .map(|d| (d.kind.code(), d.span.start))
                .collect()
        };
        assert_eq!(at("#nullable enable\n"), [(8370, 1)]);
        assert_eq!(at("#  nullable enable\n"), [(8370, 3)]);
        assert_eq!(at("#nullable maybe\n"), [(8370, 1), (8637, 10)]);
    }

    /// In a skipped `#if` region a `#nullable` is not read at all -- not gated, not checked, not
    /// recorded -- as csc treats it.
    #[test]
    fn a_nullable_directive_in_a_skipped_region_is_not_read() {
        let options = LexOptions {
            version: LanguageVersion::CSharp7_3,
            ..LexOptions::default()
        };
        let scanned = tokenize_with("#if false\n#nullable maybe\n#nullable enable\n#endif\n", options);
        assert!(scanned.diagnostics.is_empty(), "{:?}", scanned.diagnostics);
        assert!(scanned.nullable_directives.is_empty());
    }

    /// Annotations follow the compilation's setting, then each directive at or before the position:
    /// `restore` returns to the setting, and a `warnings` directive leaves annotations alone.
    #[test]
    fn annotations_follow_the_option_and_the_directives_before_a_position() {
        let directive = |position, setting, target| NullableDirective {
            position,
            setting,
            target,
        };
        let directives = [
            directive(10, NullableSetting::Enable, NullableTarget::Both),
            directive(20, NullableSetting::Disable, NullableTarget::Warnings),
            directive(30, NullableSetting::Disable, NullableTarget::Annotations),
            directive(40, NullableSetting::Restore, NullableTarget::Both),
        ];
        let enabled = |option, position| {
            NullableContext {
                option,
                directives: directives.to_vec(),
            }
            .annotations_enabled_at(position)
        };
        assert!(!enabled(NullableOption::Disable, 5));
        assert!(enabled(NullableOption::Disable, 10));
        assert!(enabled(NullableOption::Disable, 25));
        assert!(!enabled(NullableOption::Disable, 35));
        assert!(!enabled(NullableOption::Disable, 45));
        assert!(enabled(NullableOption::Enable, 5));
        assert!(enabled(NullableOption::Annotations, 45));
        assert!(!enabled(NullableOption::Warnings, 45));
    }

    /// A comment after the codes ends the list: what it says is prose, whatever characters it holds.
    /// A multi-byte character on the line is stepped over whole, and a number in a comment disables
    /// nothing, as csc reads the same lines.
    #[test]
    fn a_pragma_warning_comment_is_not_read_as_codes() {
        let source = "#pragma warning disable 169 // field isn\u{2019}t used, see 414
class C { }
#pragma warning disable 649 \u{e9}
";
        let scanned = tokenize_with(source, LexOptions::default());
        assert_eq!(scanned.pragma_warnings.len(), 2);
        assert_eq!(scanned.pragma_warnings[0].codes, vec![169]);
        assert_eq!(scanned.pragma_warnings[1].codes, vec![649]);
    }

    /// `#pragma warning` is COLLECTED rather than applied here: the warnings it silences are the
    /// binder's, so the lexer's whole job is to record what was said and where. Each row is a
    /// spelling csc accepts, and the empty code list is the bare form that means every warning.
    #[test]
    fn pragma_warning_directives_are_collected_with_their_codes() {
        let two = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let source = "#pragma warning disable 169, CS0649
class C { }
#pragma warning restore
";
        let scanned = tokenize_with(source, two.clone());
        assert!(scanned.diagnostics.is_empty(), "{:?}", scanned.diagnostics);
        assert_eq!(scanned.pragma_warnings.len(), 2);
        assert!(scanned.pragma_warnings[0].disable);
        assert_eq!(scanned.pragma_warnings[0].codes, vec![169, 649]);
        assert_eq!(scanned.pragma_warnings[0].position, 0);
        assert!(!scanned.pragma_warnings[1].disable);
        assert!(scanned.pragma_warnings[1].codes.is_empty());
        let skipped = tokenize_with(
            "#if UNDEFINED
#pragma warning disable 169
#endif
class C { }
",
            two.clone(),
        );
        assert!(skipped.pragma_warnings.is_empty());
        let unknown = tokenize_with("#pragma nonsense
class C { }
", two);
        assert_eq!(
            unknown.diagnostics.iter().map(Diagnostic::code).collect::<Vec<_>>(),
            [1633]
        );
        let one = tokenize_with("#pragma warning disable 169
class C { }
", LexOptions { version: LanguageVersion::CSharp1, ..LexOptions::default() });
        assert_eq!(
            one.diagnostics.iter().map(Diagnostic::code).collect::<Vec<_>>(),
            [8022]
        );
        assert!(one.pragma_warnings.is_empty());
    }

    #[test]
    fn verbatim_identifier_drops_the_at_and_is_never_a_keyword() {
        assert_eq!(kinds("@class"), vec![ident("class"), TokenKind::EndOfFile]);
        assert_eq!(kinds("@foo"), vec![ident("foo"), TokenKind::EndOfFile]);
    }

    #[test]
    fn a_verbatim_identifier_is_flagged_and_a_plain_one_is_not() {
        let tokens = tokenize("@foo bar @class").tokens;
        let identifiers: Vec<(Box<str>, bool)> = tokens
            .into_iter()
            .filter_map(|token| match token.kind {
                TokenKind::Identifier(text) => Some((text, token.verbatim)),
                _ => None,
            })
            .collect();
        assert_eq!(
            identifiers,
            vec![
                (Box::from("foo"), true),
                (Box::from("bar"), false),
                (Box::from("class"), true),
            ]
        );
        let escape = tokenize("@\\u0069f").tokens;
        assert!(matches!(&escape[0].kind, TokenKind::Identifier(text) if &**text == "if"));
        assert!(escape[0].verbatim);
        let other = tokenize("class @\"text\"").tokens;
        assert!(other.iter().all(|token| {
            matches!(token.kind, TokenKind::Identifier(_)) || !token.verbatim
        }));
    }

    #[test]
    fn post_1_0_operators_report_cs8022_under_csharp1() {
        let iso1 = LexOptions { version: LanguageVersion::CSharp1, ..LexOptions::default() };
        for src in ["a ?? b"] {
            let diagnostics = tokenize_with(src, iso1.clone()).diagnostics;
            assert!(
                diagnostics.iter().any(|d| d.code() == 8022),
                "{src:?} should report CS8022, got {diagnostics:?}"
            );
        }
        let qualified = tokenize_with("global::System", iso1.clone());
        assert!(qualified.diagnostics.is_empty(), "{:?}", qualified.diagnostics);
        assert!(qualified
            .tokens
            .iter()
            .any(|token| token.kind == TokenKind::Punctuator(Punctuator::ColonColon)));
        assert!(
            tokenize("c?.5:.3").diagnostics.is_empty(),
            "c?.5:.3 is a valid 1.0 conditional: {:?}",
            tokenize("c?.5:.3").diagnostics
        );
    }

    #[test]
    fn a_verbatim_identifier_name_may_use_unicode_escapes() {
        assert_eq!(kinds("@\\u0041bc"), vec![ident("Abc"), TokenKind::EndOfFile]);
        assert_eq!(kinds("@\\u0069f"), vec![ident("if"), TokenKind::EndOfFile]);
        assert_eq!(kinds("@\\u0020"), vec![TokenKind::Unknown, TokenKind::EndOfFile]);
    }

    #[test]
    fn unicode_escapes_in_identifiers_denote_the_named_characters() {
        assert_eq!(kinds("\\u0061bc"), vec![ident("abc"), TokenKind::EndOfFile]);
        assert_eq!(kinds("x\\u0079z"), vec![ident("xyz"), TokenKind::EndOfFile]);
        assert_eq!(kinds("\\U00000071"), vec![ident("q"), TokenKind::EndOfFile]);
        assert_eq!(
            kinds("\\u0069f"),
            vec![TokenKind::Keyword(Keyword::If), TokenKind::EndOfFile]
        );
        assert_eq!(kinds("plain1"), vec![ident("plain1"), TokenKind::EndOfFile]);
        assert!(kinds("\\x41").contains(&TokenKind::Unknown));
    }

    #[test]
    fn an_escaped_identifier_part_must_belong_to_an_identifier_category() {
        for version in LanguageVersion::ALL_SELECTABLE {
            let options = LexOptions { version, ..LexOptions::default() };
            for prefix in ["mark", "@mark", r"m\u0061rk"] {
                for escape in [r"\u0024", r"\U00000020", r"\u000A", r"\u002C"] {
                    let source = format!("{prefix}{escape}");
                    let result = tokenize_with(&source, options.clone());
                    let [error] = result.diagnostics.as_slice() else {
                        panic!("{version:?}: {source}: {:?}", result.diagnostics);
                    };
                    assert_eq!(error.code(), 1056);
                    assert_eq!(error.span.slice(&source), escape);
                    assert_eq!(error.kind.to_string(), format!("Unexpected character '{escape}'"));
                    assert_eq!(result.tokens[0].kind, ident("mark"));
                }
            }
            let valid = tokenize_with(r"a\u0301\u203F\u0660\U00000042", options);
            assert!(valid.diagnostics.is_empty());
            assert_eq!(valid.tokens[0].kind, ident("a\u{301}\u{203f}\u{660}B"));
        }
    }

    #[test]
    fn unicode_identifiers_and_whitespace_by_general_category() {
        let significant = |src: &str| -> Vec<TokenKind> {
            tokenize(src)
                .tokens
                .into_iter()
                .map(|token| token.kind)
                .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
                .collect()
        };
        assert_eq!(significant("Διπλάσιο"), vec![ident("Διπλάσιο")]);
        assert_eq!(significant("café"), vec![ident("café")]);
        assert_eq!(significant("Ⅻ"), vec![ident("Ⅻ")]);
        assert_eq!(significant("a\u{0301}b"), vec![ident("a\u{0301}b")]);
        assert_eq!(significant("\u{20000}z"), vec![ident("\u{20000}z")]);
        assert_eq!(significant("x9"), vec![ident("x9")]);
        assert_eq!(significant("a\u{00A0}b"), vec![ident("a"), ident("b")]);
        let around_symbol = significant("a\u{00A4}b");
        assert_eq!(around_symbol.first(), Some(&ident("a")));
        assert_eq!(around_symbol.last(), Some(&ident("b")));
    }

    #[test]
    fn decimal_literals_keep_their_exact_mantissa_and_scale() {
        assert_eq!(parse_decimal_literal("1.5"), Some((15, 0, 0, 1)));
        assert_eq!(parse_decimal_literal("0.10"), Some((10, 0, 0, 2)));
        assert_eq!(parse_decimal_literal("100"), Some((100, 0, 0, 0)));
        assert_eq!(parse_decimal_literal("0.05"), Some((5, 0, 0, 2)));
        assert_eq!(parse_decimal_literal("4294967296"), Some((0, 1, 0, 0)));
        assert_eq!(parse_decimal_literal("1.5e2"), Some((150, 0, 0, 0)));
        assert_eq!(parse_decimal_literal("1.5e-1"), Some((15, 0, 0, 2)));
        assert_eq!(parse_decimal_literal("79228162514264337593543950336"), None);
    }

    /// The 96-bit split of a wide expected mantissa, so a test can state it as one number.
    fn parts(mantissa: u128, scale: u8) -> Option<(u32, u32, u32, u8)> {
        Some((
            mantissa as u32,
            (mantissa >> 32) as u32,
            (mantissa >> 64) as u32,
            scale,
        ))
    }

    #[test]
    fn too_precise_decimal_literals_round_half_to_even_at_the_final_position() {
        assert_eq!(parse_decimal_literal("3.0500000000000000000001e-27"), parts(31, 28));
        assert_eq!(parse_decimal_literal("3.05000000000000000000001e-27"), parts(31, 28));
        assert_eq!(parse_decimal_literal("5.00000000000000000001e-29"), parts(1, 28));
        assert_eq!(
            parse_decimal_literal(".10000000000000000000000000005000000000000000000001"),
            parts(1_000_000_000_000_000_000_000_000_001, 28)
        );
        assert_eq!(parse_decimal_literal("0.00000000000000000000000000025"), parts(2, 28));
        assert_eq!(parse_decimal_literal("0.00000000000000000000000000045"), parts(4, 28));
        assert_eq!(parse_decimal_literal("2.5e-28"), parts(2, 28));
        assert_eq!(parse_decimal_literal("0.00000000000000000000000000005"), parts(0, 28));
        assert_eq!(parse_decimal_literal("1e-999"), parts(0, 28));
        assert_eq!(
            parse_decimal_literal("79228162514264337593543950335.4"),
            parts(0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF, 0)
        );
        assert_eq!(
            parse_decimal_literal("7922816251426433759354395033.59"),
            parts(7_922_816_251_426_433_759_354_395_034, 0)
        );
        assert_eq!(parse_decimal_literal("79228162514264337593543950335.6"), None);
        assert_eq!(parse_decimal_literal("1e29"), None);
    }

    #[test]
    fn a_decimal_literal_is_decided_by_its_value_however_long_its_digits_or_exponent() {
        assert_eq!(parse_decimal_literal("0e2147483648"), parts(0, 0));
        assert_eq!(parse_decimal_literal("1e-2147483649"), parts(0, 28));
        assert_eq!(parse_decimal_literal("1e-2147483648"), parts(0, 28));
        assert_eq!(parse_decimal_literal("0.0e-2147483648"), parts(0, 28));
        assert_eq!(parse_decimal_literal("0e2147483647"), parts(0, 0));
        let ones = "1".repeat(50) + "e-49";
        assert_eq!(
            parse_decimal_literal(&ones),
            parts(11_111_111_111_111_111_111_111_111_111, 28)
        );
        let ones = "1".repeat(45) + "e-30";
        assert_eq!(
            parse_decimal_literal(&ones),
            parts(11_111_111_111_111_111_111_111_111_111, 14)
        );
        assert_eq!(parse_decimal_literal("1e2147483648"), None);
        assert_eq!(parse_decimal_literal("1e99999999999999999999"), None);
    }

    #[test]
    fn a_real_literal_too_large_for_its_type_is_cs0594_naming_the_type() {
        for (source, type_name) in [
            ("1e400", "double"),
            ("1e400D", "double"),
            ("1.7976931348623159e308", "double"),
            ("1e99999999999999999999", "double"),
            ("1e40f", "float"),
            ("3.4028236e38F", "float"),
            ("340282356779733661637539395458142568448f", "float"),
            ("1e29m", "decimal"),
            ("79228162514264337593543950335.5M", "decimal"),
            ("1e2147483648m", "decimal"),
        ] {
            let lexed = tokenize(source);
            assert_eq!(lexed.diagnostics.len(), 1, "{source}");
            let diagnostic = &lexed.diagnostics[0];
            assert_eq!(
                diagnostic.kind,
                DiagnosticKind::RealLiteralOutOfRange { type_name },
                "{source}"
            );
            assert_eq!(diagnostic.code(), 594, "{source}");
            assert_eq!(
                diagnostic.span,
                Span::new(0, source.len() as u32),
                "{source}"
            );
        }
    }

    #[test]
    fn a_real_literal_rounded_to_its_largest_value_or_to_zero_is_not_an_error() {
        for source in [
            "1.7976931348623158e308",
            "340282356779733661637539395458142568447f",
            "3.4028235e38f",
            "1e-400",
            "1e-46f",
            "0e2147483648",
            "1e-2147483649f",
            "79228162514264337593543950335.4m",
            "1e-2147483648m",
        ] {
            assert!(tokenize(source).diagnostics.is_empty(), "{source}");
        }
    }

    #[test]
    fn a_float_literal_is_rounded_once_from_its_digits() {
        let float = |value: f32| {
            vec![
                real(f64::from(value), RealSuffix::Float),
                TokenKind::EndOfFile,
            ]
        };
        assert_eq!(
            kinds("340282356779733661637539395458142568447f"),
            float(f32::MAX)
        );
        assert_eq!(
            kinds("1.000000059604644775390625000000001f"),
            float(1.0 + f32::EPSILON)
        );
        assert_eq!(
            kinds("1.000000178813934326171874999999999f"),
            float(1.0 + f32::EPSILON)
        );
        assert_eq!(kinds("16777217.000000000000001f"), float(16_777_218.0));
    }

    #[test]
    fn nfc_knob_folds_decomposed_identifiers_only_when_enabled() {
        let significant = |tokenized: Tokenized| -> Vec<TokenKind> {
            tokenized
                .tokens
                .into_iter()
                .map(|token| token.kind)
                .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
                .collect()
        };
        assert_ne!(
            significant(tokenize("cafe\u{0301}")),
            significant(tokenize("caf\u{00e9}"))
        );
        assert_eq!(
            significant(tokenize_with(
                "cafe\u{0301}",
                LexOptions::with_normalization(Normalization::Nfc)
            )),
            vec![ident("caf\u{00e9}")]
        );
        assert_eq!(
            significant(tokenize_with(
                "cafe\u{0301}",
                LexOptions::with_normalization(Normalization::Nfc)
            )),
            significant(tokenize_with(
                "caf\u{00e9}",
                LexOptions::with_normalization(Normalization::Nfc)
            ))
        );
        assert_eq!(
            significant(tokenize_with(
                "plain",
                LexOptions::with_normalization(Normalization::Nfc)
            )),
            vec![ident("plain")]
        );
    }

    #[test]
    fn typedref_operators_are_keywords_only_when_the_knob_is_on() {
        let significant = |tokenized: Tokenized| -> Vec<TokenKind> {
            tokenized
                .tokens
                .into_iter()
                .map(|token| token.kind)
                .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
                .collect()
        };
        let typedref = LexOptions {
            typedref: true,
            ..LexOptions::default()
        };
        assert_eq!(significant(tokenize("__makeref")), vec![ident("__makeref")]);
        assert_eq!(
            significant(tokenize_with("__makeref", typedref.clone())),
            vec![TokenKind::TypedRefKeyword(TypedRefKeyword::MakeRef)]
        );
        assert_eq!(
            significant(tokenize_with("__refvalue", typedref.clone())),
            vec![TokenKind::TypedRefKeyword(TypedRefKeyword::RefValue)]
        );
        assert_eq!(
            significant(tokenize_with("__reftype", typedref.clone())),
            vec![TokenKind::TypedRefKeyword(TypedRefKeyword::RefType)]
        );
        assert_eq!(significant(tokenize("__arglist")), vec![ident("__arglist")]);
        assert_eq!(
            significant(tokenize_with("__arglist", typedref.clone())),
            vec![TokenKind::TypedRefKeyword(TypedRefKeyword::ArgList)]
        );
        assert_eq!(
            significant(tokenize_with("__make", typedref.clone())),
            vec![ident("__make")]
        );
        assert_eq!(
            significant(tokenize_with("@__makeref", typedref.clone())),
            vec![ident("__makeref")]
        );
    }

    #[test]
    fn line_terminators_collapse_crlf() {
        assert_eq!(kinds("\n"), vec![TokenKind::NewLine, TokenKind::EndOfFile]);
        assert_eq!(kinds("\r"), vec![TokenKind::NewLine, TokenKind::EndOfFile]);
        assert_eq!(
            kinds("\r\n"),
            vec![TokenKind::NewLine, TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("\u{2028}"),
            vec![TokenKind::NewLine, TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("\u{0085}"),
            vec![TokenKind::NewLine, TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("\u{2029}"),
            vec![TokenKind::NewLine, TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("\r\n\n"),
            vec![TokenKind::NewLine, TokenKind::NewLine, TokenKind::EndOfFile]
        );
    }

    #[test]
    fn whitespace_runs_are_one_token() {
        assert_eq!(
            kinds("  \t"),
            vec![TokenKind::Whitespace, TokenKind::EndOfFile]
        );
    }

    #[test]
    fn single_line_comment_stops_before_the_newline() {
        assert_eq!(
            kinds("// hi\nx"),
            vec![
                TokenKind::SingleLineComment,
                TokenKind::NewLine,
                ident("x"),
                TokenKind::EndOfFile
            ]
        );
    }

    #[test]
    fn delimited_comment_spans_multiple_lines() {
        assert_eq!(
            kinds("/* a\n b */x"),
            vec![
                TokenKind::DelimitedComment,
                ident("x"),
                TokenKind::EndOfFile
            ]
        );
    }

    #[test]
    fn unterminated_delimited_comment_reports_cs1035() {
        let result = tokenize("/* nope");
        assert_eq!(result.tokens[0].kind, TokenKind::DelimitedComment);
        assert_eq!(result.tokens[1].kind, TokenKind::EndOfFile);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1035);
    }

    #[test]
    fn operators_take_the_longest_match() {
        assert_eq!(
            kinds(">>="),
            vec![
                TokenKind::Punctuator(Punctuator::GreaterThanGreaterThanEquals),
                TokenKind::EndOfFile
            ]
        );
        assert_eq!(
            kinds(">>"),
            vec![
                TokenKind::Punctuator(Punctuator::GreaterThanGreaterThan),
                TokenKind::EndOfFile
            ]
        );
        assert_eq!(
            kinds(">"),
            vec![
                TokenKind::Punctuator(Punctuator::GreaterThan),
                TokenKind::EndOfFile
            ]
        );
        assert_eq!(
            kinds("->"),
            vec![
                TokenKind::Punctuator(Punctuator::Arrow),
                TokenKind::EndOfFile
            ]
        );
    }

    #[test]
    fn slash_is_division_when_not_a_comment() {
        assert_eq!(
            kinds("/"),
            vec![
                TokenKind::Punctuator(Punctuator::Slash),
                TokenKind::EndOfFile
            ]
        );
        assert_eq!(
            kinds("/="),
            vec![
                TokenKind::Punctuator(Punctuator::SlashEquals),
                TokenKind::EndOfFile
            ]
        );
    }

    #[test]
    fn a_small_declaration_tokenizes() {
        let significant: Vec<TokenKind> = tokenize("class Foo { }")
            .tokens
            .into_iter()
            .map(|token| token.kind)
            .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
            .collect();
        assert_eq!(
            significant,
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("Foo"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
    }

    #[test]
    fn token_spans_cover_the_source_without_gaps() {
        let source = "public class A{ }\n// note\nstatic";
        let tokens = tokenize(source).tokens;
        let mut rebuilt = String::new();
        for token in &tokens {
            if token.kind == TokenKind::EndOfFile {
                continue;
            }
            rebuilt.push_str(token.span.slice(source));
        }
        assert_eq!(rebuilt, source);
    }

    #[test]
    fn a_bare_hash_is_a_missing_directive_name() {
        let result = tokenize("#");
        assert_eq!(result.tokens[0].kind, TokenKind::PreprocessingDirective);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1024);
    }

    fn character(value: u16) -> TokenKind {
        TokenKind::CharacterLiteral(value)
    }

    fn string(value: &str) -> TokenKind {
        TokenKind::StringLiteral(value.encode_utf16().collect())
    }

    #[test]
    fn plain_character_literals() {
        assert_eq!(
            kinds("'a'"),
            vec![character(u16::from(b'a')), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("' '"),
            vec![character(u16::from(b' ')), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn character_simple_escapes() {
        assert_eq!(
            kinds("'\\n'"),
            vec![character(0x000A), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\0'"),
            vec![character(0x0000), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\\\'"),
            vec![character(0x005C), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\''"),
            vec![character(0x0027), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn character_hex_and_unicode_escapes() {
        assert_eq!(
            kinds("'\\x41'"),
            vec![character(0x0041), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\x0041'"),
            vec![character(0x0041), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\u00e9'"),
            vec![character(0x00E9), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("'\\uD800'"),
            vec![character(0xD800), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn empty_character_literal_reports_cs1011() {
        let result = tokenize("''");
        assert_eq!(result.tokens[0].kind, character(0));
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1011);
    }

    #[test]
    fn overfull_character_literal_reports_cs1012() {
        let result = tokenize("'ab'");
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1012);

        let astral = tokenize("'\\U00010000'");
        assert_eq!(astral.diagnostics.len(), 1);
        assert_eq!(astral.diagnostics[0].code(), 1012);
    }

    #[test]
    fn unrecognized_escape_reports_cs1009() {
        for source in ["'\\q'", "\"\\q\"", "\"\\x\"", "\"\\u12\"", "'\\U00110000'"] {
            let result = tokenize(source);
            assert_eq!(result.diagnostics.len(), 1, "source {source:?}");
            assert_eq!(result.diagnostics[0].code(), 1009, "source {source:?}");
        }
    }

    #[test]
    fn newline_or_eof_in_a_constant_reports_cs1010() {
        let with_newline = tokenize("'a\n");
        assert_eq!(with_newline.diagnostics.len(), 1);
        assert_eq!(with_newline.diagnostics[0].code(), 1010);
        assert_eq!(with_newline.tokens[1].kind, TokenKind::NewLine);

        for source in ["'a", "\"a", "\""] {
            let result = tokenize(source);
            assert_eq!(result.diagnostics[0].code(), 1010, "source {source:?}");
        }
    }

    #[test]
    fn plain_and_escaped_string_literals() {
        assert_eq!(
            kinds("\"hello\""),
            vec![string("hello"), TokenKind::EndOfFile]
        );
        assert_eq!(kinds("\"\""), vec![string(""), TokenKind::EndOfFile]);
        assert_eq!(
            kinds("\"a\\tb\""),
            vec![string("a\tb"), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("\"\\U00010000\""),
            vec![string("\u{10000}"), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn verbatim_strings_take_their_contents_literally() {
        assert_eq!(
            kinds("@\"a\\tb\""),
            vec![string("a\\tb"), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("@\"a\"\"b\""),
            vec![string("a\"b"), TokenKind::EndOfFile]
        );
        assert_eq!(
            kinds("@\"a\nb\""),
            vec![string("a\nb"), TokenKind::EndOfFile]
        );
    }

    #[test]
    fn unterminated_verbatim_string_reports_cs1039() {
        let result = tokenize("@\"abc");
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1039);
    }

    #[test]
    fn truly_unexpected_characters_report_cs1056() {
        let result = tokenize("$");
        assert_eq!(result.tokens[0].kind, TokenKind::Unknown);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code(), 1056);
    }

    #[test]
    fn trailing_control_z_is_dropped() {
        assert_eq!(
            kinds("class\u{1A}"),
            vec![TokenKind::Keyword(Keyword::Class), TokenKind::EndOfFile]
        );
    }

    /// The significant tokens of `source`: everything that is neither trivia
    /// (including directives and skipped text) nor the end-of-file marker.
    fn significant(source: &str) -> Vec<TokenKind> {
        tokenize(source)
            .tokens
            .into_iter()
            .map(|token| token.kind)
            .filter(|kind| !kind.is_trivia() && *kind != TokenKind::EndOfFile)
            .collect()
    }

    /// The diagnostic codes raised for `source`, sorted, so a test can compare
    /// the set of codes without depending on the order they were emitted in.
    fn sorted_codes(source: &str) -> Vec<u16> {
        let mut codes: Vec<u16> = tokenize(source)
            .diagnostics
            .iter()
            .map(Diagnostic::code)
            .collect();
        codes.sort_unstable();
        codes
    }

    #[test]
    fn a_defined_symbol_includes_its_if_branch() {
        assert_eq!(
            significant("#define A\n#if A\nclass C {}\n#endif"),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
        assert!(
            tokenize("#define A\n#if A\nclass C {}\n#endif")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn verbatim_conditional_symbols_follow_the_language_version() {
        // C# 2 admits an identifier as a conditional symbol, including one written with
        // an @ prefix (ECMA-334 4th ed 9.5.1, Conditional compilation symbols, and
        // 9.4.2, Identifiers).
        let cases = [
            ("#define @CINDER\n#if CINDER\n#define Chosen\n#endif", 1001),
            ("#define CINDER\n#undef @CINDER\n#if !CINDER\n#define Chosen\n#endif", 1001),
            ("#define CINDER\n#if @CINDER\n#define Chosen\n#endif", 1517),
            ("#define CINDER\n#if false\n#elif @CINDER\n#define Chosen\n#endif", 1517),
        ];
        for version in LanguageVersion::ALL_SELECTABLE {
            for (source, error) in cases {
                let scanned = tokenize_with(source, LexOptions { version, ..LexOptions::default() });
                if version == LanguageVersion::CSharp2 {
                    assert!(scanned.diagnostics.is_empty(), "{source}: {:?}", scanned.diagnostics);
                    assert!(scanned.defined_symbols.contains("Chosen"), "{source}");
                } else {
                    assert!(scanned.diagnostics.iter().any(|d| d.code() == error),
                        "{version:?}: {source}: {:?}", scanned.diagnostics);
                }
            }
        }
    }

    #[test]
    fn verbatim_conditional_symbols_keep_boolean_names_distinct_from_literals() {
        // Identifier equality removes the prefix, decodes escapes and removes formatting
        // characters. A Unicode escape cannot form a keyword (ECMA-334 4th ed 9.4.2,
        // Identifiers, and 9.4.1, Unicode escape sequences).
        let source = r"#define @\u0043IN\u200cDER
#define @class
#define @false
#if CINDER && @CINDER && class && @cl\u0061ss && @false && !@true && !tr\u0075e && true && !false
#define Before
#endif
#undef CINDER
#undef f\u0061lse
#define @true
#if !@CINDER && !@false && tr\u0075e && true && !false
#define After
#endif
#undef @true
#if @true || tr\u0075e
#error The symbol is still defined.
#endif";
        let scanned = tokenize_with(source, LexOptions {
            version: LanguageVersion::CSharp2, ..LexOptions::default()
        });
        assert!(scanned.diagnostics.is_empty(), "{:?}", scanned.diagnostics);
        let symbols: Vec<_> = scanned.defined_symbols.iter().map(|name| name.as_ref()).collect();
        assert_eq!(symbols, ["After", "Before", "class"]);
        for (source, code) in [
            ("#define true", 1001), ("#undef false", 1001), ("#define @", 1001),
            ("#define @9", 1001), ("#undef @@A", 1001), ("#if @\n#endif", 1517),
            ("#@define A", 1024), ("#pragma @warning disable 169", 1633),
        ] {
            assert!(codes_at(source, LanguageVersion::CSharp2).contains(&code), "{source}");
        }
    }

    #[test]
    fn an_escaped_boolean_spelling_is_a_conditional_symbol_through_csharp_7_3() {
        // A Unicode escape is not processed to form a keyword, so through C# 7.3 an escaped
        // spelling of `true` or `false` in a directive is a conditional symbol, compared by its
        // decoded name and undefined until a `#define` names it (ECMA-334 2nd ed 9.4.1, Unicode
        // escape sequences, and 9.5.1 to 9.5.3, Conditional compilation symbols, Pre-processing
        // expressions and Declaration directives; 4th ed 9.4.1 and 9.5.1 to 9.5.3; the C# 3.0
        // and 4.0 specifications' 2.4.1 and 2.5.1 to 2.5.3; 5th ed 7.4.2 and 7.5.2 to 7.5.4; 7th
        // ed 6.4.2 and 6.5.2 to 6.5.4). The plain spellings are the Boolean keywords at every
        // version. From C# 8, which no ECMA edition covers, the escaped spelling evaluates as the
        // Boolean it spells, as Microsoft's compiler reads it, and its definitions are accepted.
        let branches = "#if true\n#define LiteralTrue\n#endif\n\
            #if tr\\u0075e\n#define EscapedTrue\n#else\n#define UndefinedTrue\n#endif\n\
            #if false\n#elif tr\\u0075e\n#define ElifEscapedTrue\n#endif\n\
            #if !false\n#define LiteralNotFalse\n#endif";
        let definitions = "#define tr\\u0075e\n#define f\\u0061lse\n#undef f\\u0061lse\n\
            #if tr\\u0075e && !f\\u0061lse && true && !false\n#define Chosen\n#endif";
        for version in LanguageVersion::ALL_SELECTABLE {
            let symbol = version <= LanguageVersion::CSharp7_3;
            let scanned = tokenize_with(branches, LexOptions { version, ..LexOptions::default() });
            assert!(scanned.diagnostics.is_empty(), "{version:?}: {:?}", scanned.diagnostics);
            let defined = |name: &str| scanned.defined_symbols.contains(name);
            assert!(defined("LiteralTrue") && defined("LiteralNotFalse"), "{version:?}");
            assert_eq!(defined("UndefinedTrue"), symbol, "{version:?}");
            assert_eq!(defined("EscapedTrue"), !symbol, "{version:?}");
            assert_eq!(defined("ElifEscapedTrue"), !symbol, "{version:?}");
            let options = LexOptions { version, ..LexOptions::default() };
            let scanned = tokenize_with(definitions, options);
            assert!(scanned.diagnostics.is_empty(), "{version:?}: {:?}", scanned.diagnostics);
            let names: Vec<&str> = scanned.defined_symbols.iter().map(|name| &**name).collect();
            assert_eq!(names, ["Chosen", "true"], "{version:?}");
        }
    }

    #[test]
    fn from_csharp_8_a_symbol_spelled_true_or_false_in_any_case_is_that_boolean() {
        // Keywords keep their case, so through C# 7.3 `TRUE` and `True` are ordinary conditional
        // symbols (ECMA-334 2nd ed 9.4.3, Keywords, and 9.5.1, Conditional compilation symbols;
        // 7th ed 6.4.4 and 6.5.2). From C# 8, which no ECMA edition covers, a symbol whose name
        // spells `true` or `false` in any letter case evaluates as that Boolean whether or not it
        // is defined, as Microsoft's compiler reads it. Defining such a name is still accepted.
        let source = "#define FALSE\n\
            #if TRUE\n#define UpperTrue\n#endif\n\
            #if True\n#define TitleTrue\n#endif\n\
            #if FALSE\n#define DefinedFalse\n#endif\n\
            #if FALSE == false\n#define FalseEqualsFalse\n#endif\n\
            #if false\n#elif tRuE && !fAlSe\n#define Mixed\n#endif";
        for version in LanguageVersion::ALL_SELECTABLE {
            let scanned = tokenize_with(source, LexOptions { version, ..LexOptions::default() });
            assert!(scanned.diagnostics.is_empty(), "{version:?}: {:?}", scanned.diagnostics);
            let names: Vec<&str> = scanned.defined_symbols.iter().map(|name| &**name).collect();
            if version <= LanguageVersion::CSharp7_3 {
                assert_eq!(names, ["DefinedFalse", "FALSE"], "{version:?}");
            } else {
                let booleans = ["FALSE", "FalseEqualsFalse", "Mixed", "TitleTrue", "UpperTrue"];
                assert_eq!(names, booleans, "{version:?}");
            }
        }
    }

    #[test]
    fn a_format_char_in_a_conditional_symbol_is_ignored() {
        let used = "#define A\n#if A == A\\uFFFB\nclass C {}\n#endif";
        assert_eq!(
            significant(used),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
        assert!(tokenize(used).diagnostics.is_empty());
        let defined = "#define B\\uFFFB\n#if B\nclass D {}\n#endif";
        assert_eq!(
            significant(defined),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("D"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
        assert!(tokenize(defined).diagnostics.is_empty());
    }

    #[test]
    fn an_undefined_symbol_skips_its_if_branch() {
        let result = tokenize("#if A\nclass C {}\n#endif");
        assert!(significant("#if A\nclass C {}\n#endif").is_empty());
        assert!(result.diagnostics.is_empty());
        assert!(
            result
                .tokens
                .iter()
                .any(|t| t.kind == TokenKind::SkippedText)
        );
    }

    #[test]
    fn else_is_taken_when_the_if_is_false() {
        assert_eq!(
            significant("#if A\ntaken_away\n#else\nclass C {}\n#endif"),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
    }

    #[test]
    fn the_first_true_elif_branch_wins() {
        let source =
            "#define B\n#if A\nfirst\n#elif B\nsecond\n#elif C\nthird\n#else\nlast\n#endif";
        assert_eq!(significant(source), vec![ident("second")]);
    }

    #[test]
    fn undef_makes_a_symbol_undefined_again() {
        let result = tokenize("#define A\n#undef A\n#if A\nx\n#endif");
        assert!(significant("#define A\n#undef A\n#if A\nx\n#endif").is_empty());
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn pre_processing_expression_operators_evaluate() {
        assert_eq!(significant("#if !A\nyes\n#endif"), vec![ident("yes")]);
        assert_eq!(
            significant("#define A\n#if A && !B\nyes\n#endif"),
            vec![ident("yes")]
        );
        assert_eq!(
            significant("#if (A == B) || C\nyes\n#endif"),
            vec![ident("yes")]
        );
        assert_eq!(
            significant("#if true != false\nyes\n#endif"),
            vec![ident("yes")]
        );
        assert_eq!(significant("#if A || B\nno\n#endif"), Vec::new());
    }

    #[test]
    fn nested_conditionals_in_a_skipped_branch_stay_skipped() {
        let source = "#if A\n#if true\nx\n#endif\n#endif\nclass C {}";
        assert_eq!(
            significant(source),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
        assert!(tokenize(source).diagnostics.is_empty());
    }

    #[test]
    fn a_skipped_section_need_not_be_well_formed() {
        let source = "#if A\n\"unterminated\n/* unclosed\n#endif\nclass C {}";
        let result = tokenize(source);
        assert!(result.diagnostics.is_empty());
        assert_eq!(
            significant(source),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
    }

    #[test]
    fn a_region_includes_its_body_like_if_true() {
        assert_eq!(
            significant("#region a label\nclass C {}\n#endregion done"),
            vec![
                TokenKind::Keyword(Keyword::Class),
                ident("C"),
                TokenKind::Punctuator(Punctuator::OpenBrace),
                TokenKind::Punctuator(Punctuator::CloseBrace),
            ]
        );
        assert!(
            tokenize("#region a label\nclass C {}\n#endregion done")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn a_directive_may_carry_leading_and_inner_white_space() {
        assert_eq!(
            significant("   #   define   A\n#if A\nyes\n#endif"),
            vec![ident("yes")]
        );
    }

    #[test]
    fn a_directive_line_may_end_with_a_single_line_comment() {
        let result = tokenize("#define A // fine\n#if A\nyes\n#endif");
        assert!(result.diagnostics.is_empty());
        assert_eq!(
            significant("#define A // fine\n#if A\nyes\n#endif"),
            vec![ident("yes")]
        );
    }

    #[test]
    fn a_delimited_comment_is_not_allowed_on_a_directive_line() {
        assert_eq!(sorted_codes("#define A /* no */\nclass C {}"), vec![1025]);
    }

    #[test]
    fn error_and_warning_carry_their_message_and_severity() {
        let error = tokenize("#error something bad");
        assert_eq!(error.diagnostics.len(), 1);
        assert_eq!(error.diagnostics[0].code(), 1029);
        assert_eq!(error.diagnostics[0].severity(), Severity::Error);
        assert_eq!(
            error.diagnostics[0].kind,
            DiagnosticKind::ErrorDirective {
                message: "something bad".into()
            }
        );

        let warning = tokenize("#warning be careful");
        assert_eq!(warning.diagnostics[0].code(), 1030);
        assert_eq!(warning.diagnostics[0].severity(), Severity::Warning);
    }

    #[test]
    fn diagnostics_in_a_skipped_branch_do_not_fire() {
        assert!(
            tokenize("#if A\n#error boom\n#warning meh\n#endif")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn a_directive_must_still_be_well_formed_when_skipped() {
        assert_eq!(sorted_codes("#if A\n#nonsense\n#endif"), vec![1024]);
        assert_eq!(sorted_codes("#if A\n#endif x\nclass C {}"), vec![1025]);
    }

    #[test]
    fn define_or_undef_after_the_first_token_is_an_error() {
        assert_eq!(sorted_codes("class C {}\n#define A"), vec![1032]);
        assert_eq!(sorted_codes("class C {}\n#undef A"), vec![1032]);
        assert!(
            tokenize("class C {}\n#if A\n#define B\n#endif")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn directive_diagnostics_match_the_reference_compiler() {
        assert_eq!(sorted_codes("#bad\nclass C {}"), vec![1024]);
        assert_eq!(sorted_codes("#define\nclass C {}"), vec![1001]);
        assert_eq!(sorted_codes("#define true\nclass C {}"), vec![1001]);
        assert_eq!(sorted_codes("#endif\nclass C {}"), vec![1028]);
        assert_eq!(sorted_codes("#else\nclass C {}"), vec![1028]);
        assert_eq!(sorted_codes("#elif A\nclass C {}"), vec![1028]);
        assert_eq!(sorted_codes("#endregion\nclass C {}"), vec![1028]);
        assert_eq!(sorted_codes("#if A\nclass C {}"), vec![1027]);
        assert_eq!(sorted_codes("#region r\nclass C {}"), vec![1038]);
        assert_eq!(sorted_codes("#if A\n#else\n#else\n#endif\nx"), vec![1027]);
        assert_eq!(sorted_codes("#if A\n#else\n#elif B\n#endif\nx"), vec![1027]);
        assert_eq!(sorted_codes("#line abc\nclass C {}"), vec![1576]);
    }

    #[test]
    fn well_formed_line_directives_are_accepted() {
        for source in [
            "#line default\nclass C {}",
            "#line 200\nclass C {}",
            "#line 200 \"foo.cs\"\nclass C {}",
        ] {
            assert!(tokenize(source).diagnostics.is_empty(), "source {source:?}");
        }
    }

    #[test]
    fn a_malformed_pre_processing_expression_matches_the_reference_compiler() {
        assert_eq!(sorted_codes("#if\n#endif\nx"), vec![1517]);
        assert_eq!(sorted_codes("#if A ==\n#endif\nx"), vec![1517]);
        assert_eq!(sorted_codes("#if 1\n#endif\nx"), vec![1025, 1517]);
        assert_eq!(sorted_codes("#if (A\n#endif\nx"), vec![1026]);
        assert_eq!(sorted_codes("#if (((\n#endif\nx"), vec![1026, 1517]);
    }

    #[test]
    fn a_hash_not_first_on_a_line_is_cs1040() {
        let result = tokenize("class C { int x = #; }");
        assert!(result.diagnostics.iter().any(|d| d.code() == 1040));
    }

    #[test]
    fn a_directive_inside_a_multi_line_token_is_not_processed() {
        let source = "#define D\nclass C {\nstring s = @\"a\n#if D\nb\n#endif\nc\";\n}\n#endif";
        assert_eq!(sorted_codes(source), vec![1028]);
    }

    #[test]
    fn directives_and_skipped_text_still_cover_the_source() {
        let source = "#define A\n#if A\nclass C {}\n#else\nbad ## text\n#endif\n#region r\nint x;\n#endregion\n";
        let tokens = tokenize(source).tokens;
        let mut rebuilt = String::new();
        for token in &tokens {
            if token.kind == TokenKind::EndOfFile {
                continue;
            }
            rebuilt.push_str(token.span.slice(source));
        }
        assert_eq!(rebuilt, source);
    }

    #[test]
    fn mismatched_and_unterminated_directives_match_csc() {

        assert_eq!(sorted_codes("#region\n#endif\n#endregion\nx"), vec![1038]);
        assert_eq!(sorted_codes("#region\n#endif\nx"), vec![1038, 1038]);
        assert_eq!(sorted_codes("#region\n#elif A\n#endregion\nx"), vec![1038]);
        assert_eq!(sorted_codes("#region\n#else\n#endregion\nx"), vec![1038]);
        assert_eq!(sorted_codes("#if X\n#endregion\n#endif\nx"), vec![1027]);
        assert_eq!(sorted_codes("#if X\n#endregion\nx"), vec![1027, 1027]);
        assert_eq!(
            sorted_codes("#region\n#if X\n#endregion\n#endif\nx"),
            vec![1027, 1038]
        );
        assert!(
            tokenize("#region\n#if X\n#endif\n#endregion\nx")
                .diagnostics
                .is_empty()
        );
        assert_eq!(sorted_codes("#if A\n#if B\nx"), vec![1027]);
        assert_eq!(sorted_codes("#region\n#region\nx"), vec![1038]);
        assert_eq!(sorted_codes("#if A\n#region\nx"), vec![1038]);
        assert_eq!(sorted_codes("#region\n#if A\nx"), vec![1027]);
        assert_eq!(sorted_codes("#endif\n#endif\nx"), vec![1028, 1028]);
    }

    #[test]
    fn line_directive_numbers_are_range_checked() {
        assert_eq!(sorted_codes("#line 0\nx"), vec![1576]);
        assert!(tokenize("#line 16707565\nx").diagnostics.is_empty());
        assert_eq!(sorted_codes("#line 16707566\nx"), vec![1687]);
        assert_eq!(sorted_codes("#line 2147483648\nx"), vec![1021, 1576]);
    }

    #[test]
    fn an_unterminated_line_directive_file_name_is_cs1010() {
        assert_eq!(sorted_codes("#line 5 \"oops\nx"), vec![1010]);
        assert!(tokenize("#line 5 \"ok.cs\"\nx").diagnostics.is_empty());
    }

    #[test]
    fn a_define_in_a_skipped_branch_has_no_effect() {
        let source = "#if false\n#define A\n#endif\n#if A\nyes\n#endif";
        assert!(significant(source).is_empty());
        assert!(tokenize(source).diagnostics.is_empty());
    }

    #[test]
    fn undef_of_an_undefined_symbol_and_redefinition_are_fine() {
        assert!(tokenize("#undef Never\nclass C {}").diagnostics.is_empty());
        assert!(
            tokenize("#define A\n#define A\nclass C {}")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn only_white_space_may_precede_a_directive_on_its_line() {
        assert!(
            tokenize("/* c */ #define A\nclass C {}")
                .diagnostics
                .iter()
                .any(|d| d.code() == 1040)
        );
        assert!(
            tokenize("// c\n#define A\n#if A\nyes\n#endif")
                .diagnostics
                .is_empty()
        );
    }

    /// Scans `source` as a file-based program (or not), and returns the diagnostic codes.
    ///
    fn directive_codes(source: &str, file_based: bool) -> Vec<u16> {
        let options = LexOptions {
            file_based,
            ..LexOptions::default()
        };
        tokenize_with(source, options)
            .diagnostics
            .iter()
            .map(Diagnostic::code)
            .collect()
    }

    fn directives(source: &str) -> Vec<(String, String)> {
        let options = LexOptions {
            file_based: true,
            ..LexOptions::default()
        };
        tokenize_with(source, options)
            .file_directives
            .into_iter()
            .map(|d| (d.name.to_string(), d.argument.to_string()))
            .collect()
    }

    #[test]
    fn a_file_directive_needs_the_file_based_mode() {
        assert_eq!(
            directive_codes("#:property Lang=x
class C { }", false),
            vec![9298]
        );
        assert!(directive_codes("#:property Lang=x
class C { }", true).is_empty());
    }

    #[test]
    fn a_file_directive_must_precede_the_first_token_not_the_first_line() {
        assert!(directive_codes("// a header
#:property Lang=x
class C { }", true).is_empty());
        assert!(directive_codes("

#:property Lang=x
class C { }", true).is_empty());
        assert!(directive_codes("#define FOO
#:property Lang=x
class C { }", true).is_empty());
        assert!(directive_codes("    #:property Lang=x
class C { }", true).is_empty());
        assert_eq!(
            directive_codes("using System;
#:property Lang=x
class C { }", true),
            vec![9297]
        );
        assert_eq!(
            directive_codes("class C { }
#:property Lang=x", true),
            vec![9297]
        );
    }

    #[test]
    fn both_directive_errors_can_fire_on_one_line() {
        assert_eq!(
            directive_codes("using System;
#:property Lang=x", false),
            vec![9298, 9297]
        );
    }

    #[test]
    fn the_colon_must_be_adjacent_to_the_hash() {
        assert_eq!(directive_codes("# :property Lang=x
class C { }", true), vec![1024]);
        assert!(directive_codes("#: property Lang=x
class C { }", true).is_empty());
    }

    #[test]
    fn the_compiler_validates_neither_the_name_nor_the_argument() {
        assert!(directive_codes("#:nosuchthing Foo
class C { }", true).is_empty());
        assert!(directive_codes("#:property NoEqualsSign
class C { }", true).is_empty());
        assert!(directive_codes("#:
class C { }", true).is_empty());
    }

    #[test]
    fn a_directive_carries_its_name_and_the_rest_of_the_line_verbatim() {
        assert_eq!(
            directives("#:package Serilog@3.1.1
class C { }"),
            vec![("package".to_string(), "Serilog@3.1.1".to_string())]
        );
        assert_eq!(
            directives(
                "#:property LogLevel=$([MSBuild]::ValueOrDefault('$(LOG_LEVEL)', 'Information'))
class C { }"
            ),
            vec![(
                "property".to_string(),
                "LogLevel=$([MSBuild]::ValueOrDefault('$(LOG_LEVEL)', 'Information'))".to_string()
            )]
        );
        assert_eq!(
            directives("#:PROPERTY Lang=x
class C { }"),
            vec![("PROPERTY".to_string(), "Lang=x".to_string())]
        );
        assert_eq!(
            directives("#:property Lang=
class C { }"),
            vec![("property".to_string(), "Lang=".to_string())]
        );
    }

    /// A directive line ends at ANY line terminator (9.3.2), not only at a line feed.
    ///
    /// `line_terminators_collapse_crlf` already pins the terminator SET for the token scanner.
    /// This is the DIRECTIVE path, which reads its argument with `consume_to_line_end` and a
    /// trim -- a different reader of the same rule.
    ///
    /// The CRLF row is regression cover. The LONE CR row is the one that can fail: with CRLF the
    /// stop and the trim each hide a break in the other, measured -- removing the trim changes no
    /// answer at all. Only a terminator with real content after it tells them apart.
    #[test]
    fn a_directive_line_ends_at_any_line_terminator_not_only_a_newline() {
        assert_eq!(
            directives("#:package Serilog@3.1.1\r\nclass C { }"),
            vec![("package".to_string(), "Serilog@3.1.1".to_string())]
        );
        assert_eq!(
            directives("#:package A@1\rclass C { }"),
            vec![("package".to_string(), "A@1".to_string())]
        );
        assert_eq!(
            directives("#:package B@1\u{2028}class C { }"),
            vec![("package".to_string(), "B@1".to_string())]
        );
        assert!(directive_codes("// header\r\n#:property Lang=x\r\nclass C { }", true).is_empty());
        assert_eq!(
            directives("#!/usr/bin/env dotnet\r\n#:package P@1\r\nclass C { }"),
            vec![("package".to_string(), "P@1".to_string())]
        );
    }

    #[test]
    fn a_directive_in_a_skipped_region_never_happened() {
        assert!(directives("#if FALSE
#:package Nope
#endif
class C { }").is_empty());
    }

    #[test]
    fn a_shebang_is_valid_only_at_the_very_first_byte() {
        assert!(directive_codes("#!/usr/bin/env -S dotnet --
class C { }", true).is_empty());
        assert_eq!(
            directive_codes("#!/usr/bin/env -S dotnet --
class C { }", false),
            vec![9314]
        );
        assert_eq!(
            directive_codes("  #!/usr/bin/env dotnet
class C { }", true),
            vec![1040]
        );
        assert_eq!(
            directive_codes("// hi
#!/usr/bin/env dotnet
class C { }", true),
            vec![1040]
        );
        assert_eq!(
            directive_codes("class C { }
#!/usr/bin/env dotnet", true),
            vec![1040]
        );
    }

    #[test]
    fn a_shebang_may_be_followed_by_directives() {
        let found = directives("#!/usr/bin/env -S dotnet --
#:package Spectre.Console@*
class C { }");
        assert_eq!(
            found,
            vec![("package".to_string(), "Spectre.Console@*".to_string())]
        );
    }
}
