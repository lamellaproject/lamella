//! Compiling a bound program to a managed PE: the bridge over the whole back end.

use crate::debug::LineMap;
use crate::expr::is_value_type;
use crate::interop;
use crate::lambdalower::generic;
use crate::method::{ConstructorPrologue, EmittedBody, emit_body, max_stack};
use crate::tokens::{InitMarker, Tokens};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_syntax::version::LanguageVersion;
use lamella_binder::{
    AttributeValue, Binder, BoundExpr, BoundExprKind, BoundStmt, BoundStmtKind, CodeNamespace, ConversionKind,
    Diagnostic as BinderDiagnostic, FieldReference, Model, SpecialType, TypeParameterSymbol, TypeSymbol,
    bind_type, collect_into, load_references,
    parameter_symbol, resolve_constants,
};
use lamella_binder::symbols::ParameterMode;
use lamella_cil::{Instruction, MethodBodyImage, Opcode, Operand, encode_with_offsets, write_method_body};
use lamella_metadata::signature::element;
use lamella_metadata::{Assembly, encode_exception_base_chain, exception_tag_for_name};
use lamella_pe::{
    DebugDocument, ImageBuilder, LocalVariable, MethodDebug, PARAM_HAS_DEFAULT, PARAM_IN,
    PARAM_OPTIONAL, PARAM_OUT, ParamRow, SequencePoint,
    TypeSig,
    field_signature, generic_method_signature, local_signature, method_signature,
    method_spec_signature, property_signature, type_signature, vararg_call_site_signature,
    vararg_method_signature,
};
use lamella_syntax::ast::{
    AssignmentOperator, AttributeArgument, AttributeSection, CompilationUnit, ConstructorInitializer,
    ConstructorInitializerKind, DelegateDecl, EnumDecl, Expr, ExprKind, Identifier, Literal, Member, Modifier,
    NamespaceMember, Parameter, ParameterModifier, QualifiedName, Stmt, StmtKind, TypeDecl, TypeKind,
    TypeParameter,
    TypeRef, UsingDirective, VariableDeclarator, auto_property_backing_field_name,
    explicit_interface_member_name, is_auto_property, TOP_LEVEL_ASYNC_ENTRY_POINT,
    TOP_LEVEL_ENTRY_POINT,
};
use lamella_syntax::diagnostic::{Diagnostic as SyntaxDiagnostic, Severity};
use lamella_syntax::lexer::{LexOptions, OutputKind};
use lamella_syntax::parser::parse_compilation_unit_with;
use lamella_syntax::span::Span;
use lamella_token::Token;

pub(crate) mod iterator;
mod anonymous;
mod index_initializer;
pub(crate) mod partial_methods;
mod variance;
mod natural_delegates;
mod async_entry;
mod task_machine;
mod records;
mod reference_delegates;
mod locals_init;
mod delegate_copy;

const TYPE_REF: u8 = 0x01;
const TYPE_DEF: u8 = 0x02;
const FIELD: u8 = 0x04;
const METHOD_DEF: u8 = 0x06;
const PARAM: u8 = 0x08;
const PUBLIC_CLASS: u32 = 0x0000_0001;
const PUBLIC_STRUCT: u32 = 0x0000_0001 | 0x0000_0008 | 0x0000_0100;
const TYPE_ABSTRACT: u32 = 0x0000_0080;
const TYPE_SEALED: u32 = 0x0000_0100;
const TYPE_SERIALIZABLE: u32 = 0x0000_2000;
/// `beforefieldinit` (II.23.1.15): the type initializer may run at any point AT OR BEFORE the first
/// static field access, rather than precisely at it.
///
const TYPE_BEFORE_FIELD_INIT: u32 = 0x0010_0000;

/// The Nested* visibility bits (II.23.1.15) for a nested type, from its declared accessibility.
/// A nested type is PRIVATE by default (10.5.1); the explicit `private` lands here too.
/// The `TypeAttributes` visibility bits (II.23.1.15) a type declaration asks for, in the top-level
/// range or the `Nested*` range as the type's POSITION requires -- the two ranges are disjoint and
/// a `TypeDef` with an enclosing type must use the nested one or the image is refused.
///
/// **EVERY TYPE KIND ASKS HERE, AND THAT IS WHY THERE IS ONE STATEMENT RATHER THAN FOUR.** A kind
/// whose emitter writes a literal `Public` bit instead -- an interface, a delegate, an enum -- makes
/// `internal interface`, `internal delegate` and `internal enum` ship PUBLIC: the declared boundary
/// of the assembly, visible to every consumer, with nothing anywhere saying so.
fn type_visibility(modifiers: &[Modifier], is_nested: bool) -> u32 {
    if is_nested {
        nested_visibility(modifiers)
    } else if modifiers.contains(&Modifier::Public) {
        0x0000_0001
    } else {
        0x0000_0000
    }
}

fn nested_visibility(modifiers: &[Modifier]) -> u32 {
    if modifiers.contains(&Modifier::Public) {
        0x0000_0002
    } else if modifiers.contains(&Modifier::Protected) && modifiers.contains(&Modifier::Internal) {
        0x0000_0007
    } else if modifiers.contains(&Modifier::Protected) && modifiers.contains(&Modifier::Private) {
        // NestedFamANDAssem (ECMA-335 1st ed II.22.1.14, Flags for Types [TypeAttributes]).
        0x0000_0006
    } else if modifiers.contains(&Modifier::Protected) {
        0x0000_0004
    } else if modifiers.contains(&Modifier::Internal) {
        0x0000_0005
    } else {
        0x0000_0003
    }
}
const METHOD_PUBLIC: u16 = 0x0006;
const METHOD_PRIVATE: u16 = 0x0001;
const METHOD_ASSEMBLY: u16 = 0x0003;
const METHOD_STATIC: u16 = 0x0010;
const METHOD_VIRTUAL: u16 = 0x0040;
const METHOD_HIDEBYSIG: u16 = 0x0080;
const METHOD_NEWSLOT: u16 = 0x0100;
const METHOD_PINVOKE_IMPL: u16 = 0x2000;
const METHOD_FINAL: u16 = 0x0020;
const METHOD_ABSTRACT: u16 = 0x0400;
const METHOD_CHECK_ACCESS_ON_OVERRIDE: u16 = 0x0200;
const INTERFACE_FLAGS: u32 =
    0x0000_0001 | 0x0000_0020 | 0x0000_0080 | TYPE_BEFORE_FIELD_INIT;
const IFACE_METHOD_FLAGS: u16 =
    METHOD_PUBLIC | METHOD_VIRTUAL | METHOD_ABSTRACT | METHOD_NEWSLOT | METHOD_HIDEBYSIG;
const DELEGATE_TYPE_FLAGS: u32 = 0x0000_0001 | 0x0000_0100;
const DELEGATE_CTOR_FLAGS: u16 = METHOD_PUBLIC | METHOD_HIDEBYSIG | 0x0800 | 0x1000;
const DELEGATE_INVOKE_FLAGS: u16 =
    METHOD_PUBLIC | METHOD_HIDEBYSIG | METHOD_VIRTUAL | METHOD_NEWSLOT;
const FIELD_PUBLIC: u16 = 0x0006;
const FIELD_PRIVATE: u16 = 0x0001;
const FIELD_STATIC: u16 = 0x0010;
const FIELD_INITONLY: u16 = 0x0020;
const FIELD_LITERAL: u16 = 0x0040;
const FIELD_NOT_SERIALIZED: u16 = 0x0080;
const FIELD_HAS_DEFAULT: u16 = 0x8000;
const CTOR_SHARED_FLAGS: u16 = METHOD_HIDEBYSIG | 0x0800 | 0x1000;

/// A constructor's `MethodDef` flags, from the modifiers it was DECLARED with.
///
/// **AN IMPLICIT CONSTRUCTOR IS NOT ALWAYS PUBLIC, AND REASONING ABOUT THIS GETS IT WRONG.** 10.10.4
/// gives the default constructor the accessibility `public` EXCEPT on an `abstract` class, where it
/// is `protected` -- there is nothing to instantiate from outside, only to chain to. Callers pass
/// the synthesized modifier list that says so rather than relying on this to guess, so the rule
/// lives at the one site that knows whether the type is abstract.
fn ctor_flags(modifiers: &[Modifier]) -> u16 {
    member_visibility(modifiers) | CTOR_SHARED_FLAGS
}
const CCTOR_FLAGS: u16 = 0x0001 | METHOD_STATIC | METHOD_HIDEBYSIG | 0x0800 | 0x1000;
const SPECIAL_NAME: u16 = 0x0800;
const SETTER_VALUE_PARAMETER: &str = "value";
const DELEGATE_CTOR_TARGET: &str = "object";
const DELEGATE_CTOR_METHOD: &str = "method";
const IL_MANAGED: u16 = 0x0000;
const FINALIZE_FLAGS: u16 = 0x0004 | METHOD_VIRTUAL | METHOD_HIDEBYSIG;
const ENUM_TYPE_FLAGS: u32 = 0x0000_0001 | 0x0000_0100;
const ENUM_VALUE_FIELD_FLAGS: u16 = FIELD_PUBLIC | 0x0200 | 0x0400;
const ENUM_MEMBER_FIELD_FLAGS: u16 = FIELD_PUBLIC | FIELD_STATIC | FIELD_LITERAL | FIELD_HAS_DEFAULT;

/// A diagnostic from any stage of compilation -- parsing or binding -- reduced to
/// what a driver reports: the code with its namespace, the rendered message, and the span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// The numeric part of the code. Render it with [`Diagnostic::namespace`]'s prefix, never with
    /// a hard-coded `CS` -- not every diagnostic lcsc emits is one csc has a concept of.
    pub code: u16,
    /// Which namespace the code belongs to: `CS` where csc shares the condition, `LAM` where it
    /// does not.
    pub namespace: CodeNamespace,
    /// Whether it stops compilation (an error) or not (a warning).
    pub severity: Severity,
    /// The rendered message.
    pub message: String,
    /// The source location.
    pub span: Span,
}

// Private namespace keys distinguish assemblies during binding. Show the
// names from the program, including the ones inside type arguments.
fn binder_message(kind: &lamella_binder::DiagnosticKind) -> String {
    use lamella_binder::DiagnosticKind::{ObsoleteError, ObsoleteWarning};

    let text = kind.to_string();
    if !text.contains("<ref:") && !text.contains("<extern:") && !text.contains("::.") {
        return text;
    }
    // An Obsolete message is verbatim text supplied by the program.
    let mut rest = match kind {
        ObsoleteWarning { message, .. } | ObsoleteError { message: Some(message), .. } => {
            let Some(prefix) = text.strip_suffix('\'').and_then(|s| s.strip_suffix(&**message)) else {
                return text;
            };
            prefix
        }
        _ => &text,
    };
    let suffix = &text[rest.len()..];
    let mut result = String::with_capacity(text.len());
    while let Some((before, after)) = rest.split_once('<') {
        result.push_str(before);
        if let Some((index, tail)) = after.strip_prefix("ref:").and_then(|s| s.split_once(">."))
            && !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
        {
            rest = tail;
        } else if let Some((alias, tail)) = after.strip_prefix("extern:").and_then(|s| s.split_once('>')) {
            if let Some(name) = tail.strip_prefix('.') {
                rest = name;
            } else {
                result.push_str(alias);
                rest = tail;
            }
        } else {
            result.push('<');
            rest = after;
        }
    }
    result.push_str(rest);
    if result.contains("::.") {
        result = result.replace("::.", "::");
    }
    result.push_str(suffix);
    result
}

impl Diagnostic {
    pub(crate) fn from_syntax(diagnostic: &SyntaxDiagnostic) -> Diagnostic {
        Diagnostic {
            code: diagnostic.code(),
            namespace: diagnostic.kind.namespace(),
            severity: diagnostic.severity(),
            message: format!("{}", diagnostic.kind),
            span: diagnostic.span,
        }
    }

    pub(crate) fn from_binder(diagnostic: &BinderDiagnostic) -> Diagnostic {
        Diagnostic {
            code: diagnostic.code(),
            namespace: diagnostic.namespace(),
            severity: diagnostic.severity(),
            message: binder_message(&diagnostic.kind),
            span: diagnostic.span,
        }
    }

    /// Whether this diagnostic is an error (and so blocks emission).
    #[must_use]
    pub fn is_error(&self) -> bool {
        matches!(self.severity, Severity::Error)
    }

    /// `error` or `warning` -- the severity word csc, MSBuild and an editor's problem matcher
    /// expect, and the one the rendered forms below take.
    #[must_use]
    pub fn severity_word(&self) -> &'static str {
        if self.is_error() { "error" } else { "warning" }
    }

    /// Renders this diagnostic as `path(line,column): severity CODE: message`.
    ///
    ///
    /// The shape is MSBuild's, and it is not free to vary: `path(line,column): severity CODE:
    /// message` is what puts the code in a Problems pane's code column rather than inside the
    /// message text, and what an editor's problem matcher, MSBuild and a log scraper each parse.
    ///
    /// `source` must be the text this diagnostic's span indexes, or the line and column will
    /// describe a different file. A submission with no file of its own passes an empty `path` and
    /// renders `(line,column): severity CODE: message`, the form C# interactive uses.
    #[must_use]
    pub fn render(&self, path: &str, source: &str) -> String {
        let (line, column) = LineMap::new(source).position(source, self.span.start);
        format!(
            "{path}({line},{column}): {} {}{:04}: {}",
            self.severity_word(),
            self.namespace.prefix(),
            self.code,
            self.message
        )
    }

    /// Renders this diagnostic without a location, as `severity CODE: message`, for a caller that
    /// does not hold the source text its span indexes.
    ///
    /// [`Diagnostic::render`] is the better answer wherever that text is to hand: a diagnostic
    /// that names no line leaves the reader to find it.
    #[must_use]
    pub fn render_without_source(&self) -> String {
        format!(
            "{} {}{:04}: {}",
            self.severity_word(),
            self.namespace.prefix(),
            self.code,
            self.message
        )
    }
}

/// The outcome of compiling a unit: its diagnostics and, when they are clean and
/// emission succeeds, the assembled image.
pub struct Compilation {
    /// The diagnostics from parsing and binding, in that order.
    pub diagnostics: Vec<Diagnostic>,
    /// The assembled PE image, or `None` when binding failed or a construct is not
    /// lowered yet.
    pub image: Option<Vec<u8>>,
    /// The standalone Portable PDB, when debug info was requested and emitted.
    pub pdb: Option<Vec<u8>>,
    /// Why emission produced no image, when binding was clean but a construct is
    /// not lowered yet.
    pub emit_error: Option<crate::EmitError>,
}

/// Binds and assembles `unit` into a managed library named `assembly_name`.
#[must_use]
pub fn compile_unit(unit: &CompilationUnit, module_name: &str, assembly_name: &str) -> Compilation {
    compile_unit_with_references(unit, module_name, assembly_name, &[])
}

/// Binds and assembles `unit` against `references` (the BCL), so it can call into
/// and name types from those assemblies.
#[must_use]
pub fn compile_unit_with_references(
    unit: &CompilationUnit,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
) -> Compilation {
    compile(
        unit,
        module_name,
        assembly_name,
        references,
        None,
        false,
        false,
        false,
        LanguageVersion::DEFAULT,
    )
}

/// Like [`compile_unit_with_references`], but also emits a standalone Portable PDB
/// attributing the code to `source_path` (with `source` as the document text for
/// line/column mapping). The PDB lands in [`Compilation::pdb`].
#[must_use]
pub fn compile_unit_with_debug(
    unit: &CompilationUnit,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    source: &str,
    source_path: &str,
) -> Compilation {
    compile(
        unit,
        module_name,
        assembly_name,
        references,
        Some((source, source_path)),
        false,
        false,
        false,
        LanguageVersion::DEFAULT,
    )
}

/// Parses, binds, and assembles `source` end to end -- the driver entry. Parse
/// diagnostics and binder diagnostics both reach [`Compilation::diagnostics`]. A
/// syntax error blocks binding (so a broken tree cannot spray cascading binder
/// diagnostics) and emission. `source_path` names the source for the PDB, emitted
/// when `emit_debug` is set.
#[must_use]
pub fn compile_source(
    source: &str,
    source_path: &str,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
) -> Compilation {
    compile_source_with(
        source,
        source_path,
        module_name,
        assembly_name,
        references,
        emit_debug,
        LexOptions::default(),
    )
}

/// Runs `work` on a thread whose stack is deep enough for the front end to follow deeply nested
/// source, and returns its result; a panic in `work` resumes on the calling thread.
///
/// Parsing, binding and emission each recurse once per nesting level of the source -- parentheses,
/// a long `a + b + c` chain, nested blocks -- so a program nested a few hundred levels deep
/// overflows the 1 MiB stack a Windows main thread starts with. Every compile entry point runs its
/// work here, so a host that calls one from an ordinary thread cannot overflow.
#[cfg(any(unix, windows))]
pub(crate) fn on_compile_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    const COMPILE_STACK_BYTES: usize = 64 * 1024 * 1024;
    let shared = crate::shared::take();
    let work = move || {
        crate::shared::give(shared);
        work()
    };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name(alloc::string::String::from("lamella-compile"))
            .stack_size(COMPILE_STACK_BYTES)
            .spawn_scoped(scope, work)
            .expect("spawn the compile thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Runs `work` where it is: a target without threads compiles on the stack it has.
#[cfg(not(any(unix, windows)))]
pub(crate) fn on_compile_stack<T>(work: impl FnOnce() -> T) -> T {
    work()
}

/// The types of `references` for the program `assembly_name`: what [`crate::shared`] was given for this
/// compile, or else what the binder reads now.
#[cfg(any(unix, windows))]
fn imported_references(references: &[Assembly], assembly_name: &str) -> Model {
    crate::shared::given().unwrap_or_else(|| load_references(references, assembly_name))
}

/// The types of `references` for the program `assembly_name`.
#[cfg(not(any(unix, windows)))]
fn imported_references(references: &[Assembly], assembly_name: &str) -> Model {
    load_references(references, assembly_name)
}

/// Like [`compile_source`], but scans `source` under `options` (9.4.2): how identifiers are
/// folded (`Normalization`) and whether the csc typed-reference operators (`__makeref`/
/// `__refvalue`/`__reftype`) are recognized. The defaults match csc and strict ISO-1.
pub fn compile_source_with(
    source: &str,
    source_path: &str,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
) -> Compilation {
    on_compile_stack(move || {
        compile_source_on_this_stack(
            source,
            source_path,
            module_name,
            assembly_name,
            references,
            emit_debug,
            options,
        )
    })
}

fn compile_source_on_this_stack(
    source: &str,
    source_path: &str,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
) -> Compilation {
    let native_interop = options.native_interop;
    let language_version = options.version;
    let target = options.target;
    let unsafe_option_missing = !options.unsafe_code;
    let embed_pdb = options.embed_pdb;
    let recovery = (language_version == LanguageVersion::CSharp1).then(|| options.clone());
    let parsed = parse_compilation_unit_with(source, options).with_caller_path(source_path);
    let parse_diagnostics: Vec<Diagnostic> = parsed
        .diagnostics
        .iter()
        .map(Diagnostic::from_syntax)
        .collect();
    if parse_diagnostics.iter().any(Diagnostic::is_error) {
        let mut diagnostics = parse_diagnostics;
        let sources = [(source, source_path)];
        if language_version < LanguageVersion::CSharp10
            && let Some(mut reports) = declaration_gate_diagnostics(
                alloc::vec![parsed],
                references,
                SourceSelection::default(),
                lamella_binder::BindOptions {
                    unsafe_option_missing, language_version, compiling_assembly: assembly_name, target,
                },
                recovery.as_ref().map(|options| (options, &sources[..])),
            )
        {
            diagnostics = reports.remove(0);
        }
        return Compilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: None,
        };
    }
    let debug = emit_debug.then_some((source, source_path));
    let pragmas = parsed.pragma_warnings.clone();
    let mut compiled = compile_with_target(
        &parsed.unit,
        module_name,
        assembly_name,
        references,
        debug,
        native_interop,
        unsafe_option_missing,
        embed_pdb,
        language_version,
        target,
    );
    if !parse_diagnostics.is_empty() {
        let mut diagnostics = parse_diagnostics;
        diagnostics.append(&mut compiled.diagnostics);
        compiled.diagnostics = diagnostics;
    }
    compiled.diagnostics = without_suppressed_warnings(compiled.diagnostics, &pragmas);
    compiled
}

/// Drops the warnings a file's `#pragma warning disable` regions suppress (9.5.8).
///
/// **A PRAGMA SUPPRESSES BY POSITION, NOT BY FILE**, so each diagnostic is tested against the LAST
/// directive before it: `disable 649` then `restore 649` half way down puts CS0649 back for
/// everything below. A bare `#pragma warning disable` names no codes and means every warning,
/// which is why an empty list is a wildcard rather than a no-op.
///
fn without_suppressed_warnings(
    diagnostics: Vec<Diagnostic>,
    pragmas: &[lamella_syntax::lexer::PragmaWarning],
) -> Vec<Diagnostic> {
    if pragmas.is_empty() {
        return diagnostics;
    }
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            if diagnostic.is_error() {
                return true;
            }
            let at = diagnostic.span.start;
            let code = diagnostic.code;
            let mut suppressed = false;
            for pragma in pragmas {
                if pragma.position > at {
                    break;
                }
                if pragma.codes.is_empty() || pragma.codes.contains(&code) {
                    suppressed = pragma.disable;
                }
            }
            !suppressed
        })
        .collect()
}

/// [`compile_with_target`] for a caller that named no `/target:` -- an in-process entry point, or
/// a test whose subject is not the output kind. The sources decide, which is what
/// [`OutputKind::Inferred`] means and what this compiler did everywhere before the flag was
/// honored.
#[allow(clippy::too_many_arguments)]
fn compile(
    unit: &CompilationUnit,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    debug: Option<(&str, &str)>,
    native_interop: bool,
    unsafe_option_missing: bool,
    embed_pdb: bool,
    language_version: LanguageVersion,
) -> Compilation {
    compile_with_target(
        unit,
        module_name,
        assembly_name,
        references,
        debug,
        native_interop,
        unsafe_option_missing,
        embed_pdb,
        language_version,
        OutputKind::Inferred,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_with_target(
    unit: &CompilationUnit,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    debug: Option<(&str, &str)>,
    native_interop: bool,
    unsafe_option_missing: bool,
    embed_pdb: bool,
    language_version: LanguageVersion,
    target: OutputKind,
) -> Compilation {
    let imported = imported_references(references, assembly_name);
    // The members of the records come first. The search for an entry point reads the declarations.
    let unit = &*lamella_binder::records::prepare_unit(unit, &imported, language_version);
    let unit: &CompilationUnit = &async_entry::prepare_unit(unit, &imported, language_version, target);
    let (reports, generated) = lamella_binder::program::bind_unit_and_generated_types(
        unit,
        imported.clone(),
        lamella_binder::BindOptions {
            unsafe_option_missing,
            language_version,
            compiling_assembly: assembly_name,
            target,
        },
    );
    let diagnostics: Vec<Diagnostic> = reports.iter().map(Diagnostic::from_binder).collect();
    let had_error = diagnostics.iter().any(Diagnostic::is_error);
    let units = core::slice::from_ref(unit);
    let Some(program) = ValidatedProgram::from_clean_bind(
        units,
        references,
        &imported,
        language_version,
        generated,
        had_error,
    ) else {
        return Compilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: None,
        };
    };
    let debug_sources = debug.map(|pair| [pair]);
    let debug = debug_sources.as_ref().map(|slice| &slice[..]);
    match build_image(
        &program,
        module_name,
        assembly_name,
        debug,
        native_interop,
        embed_pdb,
        target,
    ) {
        Ok((image, pdb)) => Compilation {
            diagnostics,
            image: Some(image),
            pdb,
            emit_error: None,
        },
        Err(error) => Compilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: Some(error),
        },
    }
}

/// A multi-file compilation's outcome: one diagnostic list PER SOURCE (parallel to the
/// input order, so a driver attributes each to its own file), and the assembled image
/// when every file is error-free.
#[derive(Debug)]
pub struct MultiCompilation {
    /// Each source's diagnostics, in input order.
    pub diagnostics: Vec<Vec<Diagnostic>>,
    /// The emitted assembly image, when no source had an error and lowering succeeded.
    pub image: Option<Vec<u8>>,
    /// The standalone Portable PDB (multi-document, one row per source), when debug
    /// info was requested and emitted.
    pub pdb: Option<Vec<u8>>,
    /// Why lowering failed, when parsing and binding were clean but emission was not.
    pub emit_error: Option<crate::EmitError>,
}

/// Parses, binds, and assembles several sources into ONE assembly (a multi-file
/// compilation, 16.1): every file's types enter one model -- so each file names the
/// others' types -- then bodies bind and lower in file order. A syntax or binder error
/// in any file blocks emission. `sources` pairs each file's decoded text with its path
/// (used both for diagnostics and, when `emit_debug` is set, as the PDB's per-file
/// `Document` -- a method attributes its sequence points to its own source file).
#[must_use]
pub fn compile_sources_with(
    sources: &[(&str, &str)],
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
) -> MultiCompilation {
    compile_selected_sources(
        sources, module_name, assembly_name, references, emit_debug, options,
        SourceSelection::default(),
    )
}

/// Choices the driver makes for the whole compilation.
#[derive(Clone, Copy, Debug, Default)]
pub struct SourceSelection<'a> {
    /// The qualified name of the type chosen by `/main` for an executable.
    pub entry_type: Option<&'a str>,
    /// Each entry names the root of the corresponding reference. An omitted
    /// entry or a missing name selects the global namespace.
    pub reference_aliases: &'a [Option<&'a str>],
}

/// Compiles the same inputs as [`compile_sources_with`] with an explicit selection.
#[must_use]
pub fn compile_selected_sources(
    sources: &[(&str, &str)],
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
    selection: SourceSelection<'_>,
) -> MultiCompilation {
    on_compile_stack(move || {
        let conflicts = lamella_binder::reference::aliased_reference_conflicts(
            references, selection.reference_aliases, options.version,
        );
        if !conflicts.is_empty() {
            let diagnostics = reference_conflict_diagnostics(sources, &options, &conflicts);
            return MultiCompilation { diagnostics, image: None, pdb: None, emit_error: None };
        }
        let recovery = (options.version < LanguageVersion::CSharp10).then(|| options.clone());
        let mut result = compile_sources_on_this_stack(
            sources,
            module_name,
            assembly_name,
            references,
            emit_debug,
            options,
            selection,
        );
        // A version error in one file can hide errors in a declaration
        // in another file. Recover the trees only on a version error.
        if let Some(options) = recovery
            && result.diagnostics.iter().flatten().any(|d| d.code == options.version.feature_gate_code())
            && let Some(reports) = declaration_gate_diagnostics(
                sources.iter().map(|(text, _)| parse_compilation_unit_with(text, options.clone())).collect(),
                references,
                selection,
                lamella_binder::BindOptions {
                    unsafe_option_missing: !options.unsafe_code,
                    language_version: options.version,
                    compiling_assembly: assembly_name,
                    target: options.target,
                },
                Some((&options, sources)),
            )
        {
            result.diagnostics = reports;
        }
        result
    })
}

// A directive can occur in a compilation unit or in a namespace body
// (ECMA-334 4th ed 16.3, Extern alias directives).
fn extern_alias_keywords(unit: &CompilationUnit) -> Vec<Span> {
    fn collect(usings: &[UsingDirective], members: &[NamespaceMember], spans: &mut Vec<Span>) {
        use lamella_syntax::ast::{UsingAliasTarget, UsingKind};
        for using in usings {
            if let UsingKind::Alias { target: UsingAliasTarget::Extern(keyword), .. } = &using.kind {
                spans.push(*keyword);
            }
        }
        for member in members {
            if let NamespaceMember::Namespace(ns) = member {
                collect(&ns.usings, &ns.members, spans);
            }
        }
    }
    let mut spans = Vec::new();
    collect(&unit.usings, &unit.members, &mut spans);
    spans
}

// The binder normally checks the version at each extern keyword. A
// reference conflict prevents binding, so keep those errors here alongside
// the syntax diagnostics. An unsupported feature matters only if the
// selected language version allows the program.
fn reference_conflict_diagnostics(
    sources: &[(&str, &str)],
    options: &LexOptions,
    conflicts: &[BinderDiagnostic],
) -> Vec<Vec<Diagnostic>> {
    use lamella_syntax::version::{Feature, FeatureGate};
    let mut reports = Vec::with_capacity(sources.len());
    for (text, _) in sources {
        let parsed = parse_compilation_unit_with(text, options.clone());
        let mut diagnostics: Vec<_> = parsed.diagnostics.iter().map(Diagnostic::from_syntax).collect();
        if let Some(FeatureGate::RequiresLaterVersion { feature, required }) =
            Feature::ExternAlias.gate_against(options.version)
        {
            for keyword in extern_alias_keywords(&parsed.unit) {
                let kind = lamella_binder::DiagnosticKind::FeatureRequiresLaterVersion {
                    feature: feature.into(),
                    required: required.into(),
                    current: options.version,
                };
                diagnostics.push(Diagnostic::from_binder(&BinderDiagnostic::new(kind, keyword)));
            }
        }
        reports.push(diagnostics);
    }
    let source_error = reports.iter().flatten().any(Diagnostic::is_error);
    if let Some(first) = reports.first_mut() {
        first.splice(0..0, conflicts.iter()
            .filter(|d| !source_error || d.namespace() == CodeNamespace::Cs)
            .map(Diagnostic::from_binder));
    }
    reports
}

// A type parameter list belongs to the declaration. A type argument
// list belongs to a use, where an error can prevent binding altogether
// (ECMA-334 4th ed 25.1, Generic class declarations, and 25.6, Generic
// methods). The first parameter can follow comments or attributes.
fn parameter_list_at(member: &NamespaceMember, at: u32) -> bool {
    let after_name = |name: Span, parameters: &[TypeParameter]| {
        name.end <= at && parameters.first().is_some_and(|first| at < first.span.start)
    };
    match member {
        NamespaceMember::Namespace(ns) => ns.members.iter().any(|m| parameter_list_at(m, at)),
        NamespaceMember::Type(ty) => after_name(ty.name_span, &ty.type_parameters)
            || ty.members.iter().any(|m| match m {
                Member::Method { name_span, type_parameters, .. } => after_name(*name_span, type_parameters),
                Member::NestedType(nested) => parameter_list_at(nested, at),
                _ => false,
            }),
        NamespaceMember::Delegate(d) => after_name(d.name_span, &d.type_parameters),
        NamespaceMember::Enum(_) => false,
    }
}

/// After a version error, check complete declarations for conflicts in
/// extern aliases, static classes, base lists and type parameters (ECMA-334 4th
/// ed 16.3, Extern alias directives, 16.7, Qualified alias member, 17.1.1.3,
/// Static classes, 17.1.2.2, Interface implementations, and 25.6,
/// Generic methods). A syntax error still stops binding and takes
/// precedence.
fn declaration_gate_diagnostics(
    mut parsed: Vec<lamella_syntax::parser::ParsedCompilationUnit>,
    references: &[Assembly],
    selection: SourceSelection<'_>,
    options: lamella_binder::BindOptions<'_>,
    recovery: Option<(&LexOptions, &[(&str, &str)])>,
) -> Option<Vec<Vec<Diagnostic>>> {
    use lamella_syntax::diagnostic::DiagnosticKind;
    use lamella_syntax::version::Feature;
    fn directive_gate(d: &SyntaxDiagnostic) -> bool {
        matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
            if [Feature::UsingStatic, Feature::GlobalUsingDirective, Feature::FileScopedNamespaces]
                .iter().any(|gate| gate.description() == feature))
    }
    fn generic_gate(d: &SyntaxDiagnostic) -> bool {
        matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
            if feature == Feature::Generics.description())
    }
    fn partial_gate(d: &SyntaxDiagnostic) -> bool {
        matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
            if feature == Feature::PartialTypes.description())
    }
    let static_class = parsed.iter().flat_map(|p| &p.diagnostics).any(|d| {
        matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
            if feature == Feature::StaticClasses.description())
    });
    let generic_only = !static_class && parsed.iter().all(|p| extern_alias_keywords(&p.unit).is_empty());
    let partial_only = generic_only && !parsed.iter().any(|p| p.diagnostics.iter().any(generic_gate));
    if partial_only && !parsed.iter().any(|p| p.diagnostics.iter().any(partial_gate)) {
        return None;
    }
    // The C# 1 parser skips type parameter lists. Recover their names
    // only for binding these failed declarations, so a parameter used in
    // a signature does not look like an unknown type. Keep the original
    // diagnostics and bind under the selected language version.
    if options.language_version == LanguageVersion::CSharp1
        && let Some((lex, sources)) = recovery
    {
        for (p, (text, _)) in parsed.iter_mut().zip(sources) {
            if p.diagnostics.iter().any(generic_gate) {
                let mut lex = lex.clone();
                lex.version = LanguageVersion::CSharp2;
                p.unit = parse_compilation_unit_with(text, lex).unit;
            }
        }
    }
    let parameter_gate = |unit: &CompilationUnit, d: &SyntaxDiagnostic| {
        generic_gate(d) && unit.members.iter().any(|m| parameter_list_at(m, d.span.start))
    };
    let recoverable_gate = |unit: &CompilationUnit, d: &SyntaxDiagnostic| {
        directive_gate(d) || matches!(
            d.kind, DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
                if feature == Feature::StaticClasses.description() || feature == Feature::PartialTypes.description()
        ) || parameter_gate(unit, d)
    };
    if !parsed.iter().any(|p| p.diagnostics.iter().any(|d| {
        if partial_only { partial_gate(d) }
        else if generic_only { parameter_gate(&p.unit, d) }
        else { recoverable_gate(&p.unit, d) }
    })) {
        return None;
    }
    let syntax_error = parsed.iter().any(|p| p.diagnostics.iter().any(|d| {
        d.severity() == Severity::Error && !recoverable_gate(&p.unit, d)
            && !(static_class && matches!(&d.kind, DiagnosticKind::DuplicateModifier { modifier }
                if modifier.as_ref() == "static"))
    }));
    // An incomplete expression can have a syntax error without a gate
    // on its type arguments. Keep the original declaration errors then.
    if generic_only && syntax_error && !parsed.iter().any(|p| p.diagnostics.iter().any(|d| {
        generic_gate(d) && !parameter_gate(&p.unit, d)
    })) {
        return None;
    }
    let mut reports: Vec<Vec<_>> = parsed.iter().map(|p| {
        p.diagnostics.iter().filter(|d| !syntax_error || !recoverable_gate(&p.unit, d))
            .map(Diagnostic::from_syntax).collect()
    }).collect();
    if !syntax_error {
        let (units, pragmas): (Vec<_>, Vec<_>) =
            parsed.into_iter().map(|p| (p.unit, p.pragma_warnings)).unzip();
        let model = selected_reference_model(references, options.compiling_assembly, selection, &units);
        let bound = lamella_binder::program::bind_compilation_units_with_reference_model(
            &units, model, options,
        );
        for ((report, diagnostics), warnings) in reports.iter_mut().zip(bound).zip(pragmas) {
            // The version error belongs to a declaration, so withhold body
            // and emission diagnostics even when binding finds no errors.
            // The parser locates each declaration at the exact token.
            report.extend(diagnostics.iter().filter(|d| {
                let declaration_conflict = matches!(d.kind,
                    lamella_binder::DiagnosticKind::DuplicateBaseInterface(_)
                        | lamella_binder::DiagnosticKind::ClassBaseAfterInterface(_)
                        | lamella_binder::DiagnosticKind::MultipleClassBases { .. }
                        | lamella_binder::DiagnosticKind::DuplicateExplicitImplementation(_)
                ) || matches!(&d.kind,
                    lamella_binder::DiagnosticKind::DuplicateMethod { member, .. }
                        | lamella_binder::DiagnosticKind::DuplicateMember { member, .. }
                        if member.contains('.') || &**member == "this"
                );
                if partial_only && !declaration_conflict {
                    return false;
                }
                if generic_only && !declaration_conflict && !matches!(
                    d.kind,
                    lamella_binder::DiagnosticKind::LocalConflictsWithMethodTypeParameter { .. }
                        | lamella_binder::DiagnosticKind::TypeParameterNamedLikeType(_)
                        | lamella_binder::DiagnosticKind::DuplicateTypeParameter(_)
                        | lamella_binder::DiagnosticKind::TypeParameterHidesOuter { .. }
                        | lamella_binder::DiagnosticKind::TypeParameterAsBaseClass { .. }
                        | lamella_binder::DiagnosticKind::InaccessibleConstraint { .. }
                        | lamella_binder::DiagnosticKind::UnknownConstrainedTypeParameter { .. }
                        | lamella_binder::DiagnosticKind::DuplicateConstraintClause { .. }
                        | lamella_binder::DiagnosticKind::DuplicateConstraintType { .. }
                        | lamella_binder::DiagnosticKind::InvalidConstraintType { .. }
                        | lamella_binder::DiagnosticKind::DeriveFromSealed { .. }
                        | lamella_binder::DiagnosticKind::DuplicateMember { .. }
                ) && !matches!(&d.kind, lamella_binder::DiagnosticKind::AmbiguousMember { first, second }
                    if first == second
                ) && !matches!(&d.kind, lamella_binder::DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
                    if feature.as_ref() == Feature::PrivateProtected.description()
                        || feature.as_ref() == "generic attributes"
                ) {
                    return false;
                }
                d.phase == lamella_binder::diagnostic::DiagnosticPhase::Declaration
                    && !matches!(
                        &d.kind, lamella_binder::DiagnosticKind::FeatureRequiresLaterVersion { feature, .. }
                            if feature.as_ref() == Feature::Generics.description()
                                || feature.as_ref() == Feature::StaticClasses.description()
                    )
            }).map(Diagnostic::from_binder));
            *report = without_suppressed_warnings(core::mem::take(report), &warnings);
        }
    }
    Some(reports)
}

fn selected_reference_model(
    references: &[Assembly],
    assembly_name: &str,
    selection: SourceSelection<'_>,
    units: &[CompilationUnit],
) -> Model {
    let mut model = if selection.reference_aliases.iter().any(Option::is_some) {
        lamella_binder::reference::load_scoped_references(
            references, assembly_name, selection.reference_aliases, units,
        )
    } else {
        imported_references(references, assembly_name)
    };
    model.set_entry_request(selection.entry_type);
    model
}

fn compile_sources_on_this_stack(
    sources: &[(&str, &str)],
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
    selection: SourceSelection<'_>,
) -> MultiCompilation {
    let mut diagnostics: Vec<Vec<Diagnostic>> = Vec::with_capacity(sources.len());
    let mut units: Vec<CompilationUnit> = Vec::with_capacity(sources.len());
    let mut syntax_error = false;
    let native_interop = options.native_interop;
    let language_version = options.version;
    let target = options.target;
    let embed_pdb = options.embed_pdb;
    let unsafe_option_missing = !options.unsafe_code;
    let mut pragmas: Vec<Vec<lamella_syntax::lexer::PragmaWarning>> =
        Vec::with_capacity(sources.len());
    for (source, _path) in sources {
        let parsed = parse_compilation_unit_with(source, options.clone()).with_caller_path(_path);
        let parse_diagnostics: Vec<Diagnostic> = parsed
            .diagnostics
            .iter()
            .map(Diagnostic::from_syntax)
            .collect();
        syntax_error |= parse_diagnostics.iter().any(Diagnostic::is_error);
        diagnostics.push(parse_diagnostics);
        pragmas.push(parsed.pragma_warnings);
        units.push(parsed.unit);
    }
    if syntax_error {
        return MultiCompilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: None,
        };
    }
    let mut any_error = false;
    let imported = selected_reference_model(references, assembly_name, selection, &units);
    // The members of the records come first. The search for an entry point reads the declarations.
    let prepared = match lamella_binder::records::prepare_records(&units, &imported, language_version) {
        Cow::Owned(prepared) => Some(prepared),
        Cow::Borrowed(_) => None,
    };
    if let Some(prepared) = prepared {
        units = prepared;
    }
    async_entry::prepare_units(&mut units, &imported, language_version, target);
    let (reports, generated) = lamella_binder::program::bind_units_and_generated_types(
        &units,
        imported.clone(),
        lamella_binder::BindOptions {
            unsafe_option_missing,
            language_version,
            compiling_assembly: assembly_name,
            target,
        },
    );
    for (per_unit, unit_diagnostics) in diagnostics.iter_mut().zip(reports) {
        let bound: Vec<Diagnostic> =
            unit_diagnostics.iter().map(Diagnostic::from_binder).collect();
        any_error |= bound.iter().any(Diagnostic::is_error);
        per_unit.extend(bound);
    }
    for (per_unit, file_pragmas) in diagnostics.iter_mut().zip(&pragmas) {
        let suppressed = without_suppressed_warnings(core::mem::take(per_unit), file_pragmas);
        *per_unit = suppressed;
    }
    let debug = emit_debug.then_some(sources);
    let Some(program) = ValidatedProgram::from_clean_bind(
        &units,
        references,
        &imported,
        language_version,
        generated,
        any_error,
    ) else {
        return MultiCompilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: None,
        };
    };
    match build_image(
        &program,
        module_name,
        assembly_name,
        debug,
        native_interop,
        embed_pdb,
        target,
    ) {
        Ok((image, pdb)) => MultiCompilation {
            diagnostics,
            image: Some(image),
            pdb,
            emit_error: None,
        },
        Err(error) => MultiCompilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: Some(error),
        },
    }
}

/// The binder model for `units` over their references (`imported`, which
/// [`lamella_binder::load_references`] read): the reference types first,
/// then every unit's own, with signature names qualified TO WHAT THEY MEAN IN THEIR OWN SCOPE
/// and the base chain linked across the whole. The qualification step matches the diagnostic
/// path ([`bind_compilation_unit_with_references`], via the binder crate's
/// `qualify_declared_signatures`); without it a method parameter written as a single-part
/// reference type (`void F(Type t)`, resolved through a `using`) stays unqualified and never
/// matches a qualified argument, so the emit-time call resolution silently fails ("a call that
/// did not resolve") -- and a simple name shared by two namespaces resolves to the WRONG one or
/// to none.
fn reference_model(
    units: &[CompilationUnit],
    imported: &Model,
    language_version: LanguageVersion,
) -> Model {
    let mut model = imported.clone();
    for unit in units {
        collect_into(&mut model, unit);
    }
    let mut binder = Binder::with_model(model);
    binder.set_language_version(language_version);
    lamella_binder::program::qualify_compilation_signatures(&mut binder, units);
    let mut model = binder.into_model();
    resolve_constants(&mut model, units);
    model
}

/// A program whose declarations and bodies have bound without errors. [`build_image`]
/// accepts only this token, minted only by [`ValidatedProgram::from_clean_bind`] after
/// an error-free bind, so programs carrying errors or recovery nodes cannot reach emission.
/// The token carries the units, references and language version; emission resolves its
/// source against the same references and language rules as the diagnostic bind.
struct ValidatedProgram<'a, 'r> {
    units: &'a [CompilationUnit],
    references: &'a [Assembly<'r>],
    /// `references` as the bind read them ([`lamella_binder::load_references`], under the
    /// assembly name being built): what emission resolves against.
    imported: &'a Model,
    language_version: LanguageVersion,
    generated: lamella_binder::symbols::GeneratedTypes,
}

impl<'a, 'r> ValidatedProgram<'a, 'r> {
    /// Mints the barrier token iff the bind reported no error. `had_error` is the caller's verdict
    /// over its own diagnostics (a flat list for one file, per-file for several), so the shape stays
    /// in the caller while this stays the SOLE constructor. Holding a `ValidatedProgram` is therefore
    /// proof the program bound cleanly -- and [`build_image`] cannot be reached without one.
    fn from_clean_bind(
        units: &'a [CompilationUnit],
        references: &'a [Assembly<'r>],
        imported: &'a Model,
        language_version: LanguageVersion,
        generated: lamella_binder::symbols::GeneratedTypes,
        had_error: bool,
    ) -> Option<Self> {
        (!had_error).then_some(ValidatedProgram {
            units,
            references,
            imported,
            language_version,
            generated,
        })
    }
}

fn build_image(
    program: &ValidatedProgram,
    module_name: &str,
    assembly_name: &str,
    debug: Option<&[(&str, &str)]>,
    native_interop: bool,
    embed_pdb: bool,
    target: OutputKind,
) -> Result<(Vec<u8>, Option<Vec<u8>>), crate::EmitError> {
    let units = program.units;
    let contexts: Vec<DebugContext> = debug
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, (source, _))| DebugContext {
            source,
            lines: LineMap::new(source),
            document: index as u32 + 1,
        })
        .collect();
    let partials = index_partial_types(units, &contexts);
    let emit = |rows: crate::tokens::InstanceRows, structs: BTreeMap<String, Token>| {
        let mut source = emit_source_types(
            program,
            module_name,
            assembly_name,
            debug,
            native_interop,
            &contexts,
            &partials,
            rows,
            structs.clone(),
        )?;
        if let Err(mismatch) = check_method_rows(&source.image, &source.tokens) {
            let measured = source.tokens.take_instance_rows_written();
            if measured.is_empty() {
                return Err(mismatch);
            }
            source = emit_source_types(
                program,
                module_name,
                assembly_name,
                debug,
                native_interop,
                &contexts,
                &partials,
                measured,
                structs,
            )?;
            check_method_rows(&source.image, &source.tokens)?;
        }
        let pending_lambdas = core::mem::take(&mut source.tokens.pending_lambdas);
        if !pending_lambdas.is_empty() || !source.tokens.pending_instance_bodies.is_empty() {
            emit_closure_types(
                &mut source.image,
                &mut source.binder,
                &mut source.tokens,
                pending_lambdas,
            )?;
        }
        Ok::<_, crate::EmitError>(source)
    };
    let mut source = emit(crate::tokens::InstanceRows::new(), BTreeMap::new())?;
    if source.tokens.guessed_struct_type() {
        let rows = source.tokens.take_instance_rows_written();
        let structs = source.tokens.take_struct_types_written();
        source = emit(rows, structs)?;
        if source.tokens.guessed_struct_type() {
            return Err(crate::EmitError::Unsupported(
                "a display struct's token was still unknown on the emission that knew it",
            ));
        }
    }
    let SourceTypes {
        mut image,
        mut binder,
        mut tokens,
        entry_point,
    } = source;
    let entry_point = if binder.model().entry_request().is_some() {
        Some(entry_point.ok_or(crate::EmitError::Unsupported("missing selected entry point"))?)
    } else {
        tokens.top_level_entry_point.or(entry_point)
    };
    let pending_async = core::mem::take(&mut tokens.pending_async);
    for pending in pending_async {
        emit_async_machine(&mut image, &mut binder, &mut tokens, pending)?;
    }
    iterator::emit_pending_iterators(&mut image, &binder, &mut tokens)?;
    emit_by_ref_like_attributes(&mut image, binder.model(), &mut tokens);
    emit_is_readonly_attribute(&mut image, binder.model(), &mut tokens);
    emit_is_unmanaged_attributes(&mut image, binder.model(), &mut tokens);
    emit_extension_markers(&mut image, &mut tokens)?;
    // Each global attribute uses the imports of the file that declares it
    // (ECMA-334 2nd ed 16.1, Compilation units). Its class can be defined in a later file.
    for (index, unit) in units.iter().enumerate().filter(|(_, unit)| !unit.global_attributes.is_empty()) {
        binder.set_source_unit(index);
        binder.set_defined_symbols(unit.defined_symbols.clone());
        let scope = binder.import_scope();
        for using in &unit.usings {
            binder.import_using(&using.kind);
        }
        emit_global_attributes(&mut image, &mut binder, &mut tokens, &unit.global_attributes);
        binder.restore_import_scope(scope);
    }
    emit_exception_base_chains(&mut image, binder.model(), &tokens);
    finish_image(image, entry_point, debug, module_name, embed_pdb, target)
}

/// What one emission of the source types leaves for the rest of [`build_image`]: the image so far,
/// and the binder, numbering and entry point it was written with.
struct SourceTypes {
    image: ImageBuilder,
    binder: Binder,
    tokens: Tokens,
    entry_point: Option<Token>,
}

/// Numbers the program's members, then writes every source type -- from a model, a numbering and
/// an image of its own, so a second call starts from nothing the first one left.
///
/// `synthesized` is the `this`-capturing lambda rows a previous call measured, which this
/// numbering reserves; see [`build_image`].
#[allow(clippy::too_many_arguments)]
fn emit_source_types(
    program: &ValidatedProgram,
    module_name: &str,
    assembly_name: &str,
    debug: Option<&[(&str, &str)]>,
    native_interop: bool,
    contexts: &[DebugContext],
    partials: &PartialIndex<'_>,
    synthesized: crate::tokens::InstanceRows,
    struct_types: BTreeMap<String, Token>,
) -> Result<SourceTypes, crate::EmitError> {
    let units = program.units;
    let references = program.references;
    let mut model = reference_model(units, program.imported, program.language_version);
    model.install_generated_types(&program.generated);
    let mut binder = Binder::with_model(model);
    binder.set_language_version(program.language_version);
    let mut tokens = assign_tokens(units, &mut binder, partials, synthesized);
    tokens.constant_model = binder.model().clone();
    tokens.language_version = program.language_version;
    tokens.expect_struct_types(struct_types);
    tokens.set_native_interop(native_interop);
    mark_external_value_types(binder.model(), &mut tokens);
    if tokens.language_version.inherited_object_call_boxes_receiver() {
        mark_value_type_overrides(binder.model(), &mut tokens);
    }
    let mut image = ImageBuilder::new(module_name, assembly_name);
    if let Some(sources) = debug {
        let mut content: Vec<u8> = assembly_name.as_bytes().to_vec();
        for &(source, _) in sources {
            content.push(0);
            content.extend_from_slice(source.as_bytes());
        }
        image.set_content_id(&content);
    }
    register_external_type_scopes(binder.model(), &mut image);
    register_assembly_identities(references, &mut image);
    // A program names the runtime of the core library that it is compiled against. Without such a reference it
    // is a core library itself and names the usual one.
    if let Some(core) = references.iter().find(|reference| reference.is_core_library()) {
        image.set_target_runtime(core.image().version(), core.image().table_schema().unwrap_or(2));
    }
    let object =
        declared_system_type(&tokens, "Object").unwrap_or_else(|| image.object_type());
    let mut entry_point = None;
    binder.set_file_context_base();
    for (index, unit) in units.iter().enumerate() {
        binder.set_source_unit(index);
        binder.set_defined_symbols(unit.defined_symbols.clone());
        emit_namespace(
            &mut image,
            &mut binder,
            object,
            &mut tokens,
            &mut entry_point,
            &unit.usings,
            &unit.members,
            "",
            contexts.get(index),
            partials,
        )?;
    }
    anonymous::emit_generated_types(&program.generated, &mut image, &mut tokens, object)?;
    Ok(SourceTypes {
        image,
        binder,
        tokens,
        entry_point,
    })
}

/// Writes the finished image -- and its PDB, standalone or embedded, when one was asked for.
fn finish_image(
    image: ImageBuilder,
    entry_point: Option<Token>,
    debug: Option<&[(&str, &str)]>,
    module_name: &str,
    embed_pdb: bool,
    target: OutputKind,
) -> Result<(Vec<u8>, Option<Vec<u8>>), crate::EmitError> {
    let (is_dll, entry_point) = match target {
        OutputKind::Executable => (false, entry_point),
        OutputKind::Library => (true, None),
        OutputKind::Inferred => (entry_point.is_none(), entry_point),
    };
    let entry = entry_point.unwrap_or(Token::new(0, 0));
    let documents: Option<Vec<DebugDocument>> = debug.map(|sources| {
        sources
            .iter()
            .map(|(source, path)| DebugDocument { path, source })
            .collect()
    });
    let (image, pdb) = match documents.as_deref() {
        Some(docs) if embed_pdb => (
            image.finish_with_embedded_debug(entry, is_dll, docs, &pdb_file_name(module_name)),
            None,
        ),
        Some(docs) => {
            let pdb = image.build_pdb(docs, entry);
            (image.finish_with_debug(entry, is_dll, &pdb_file_name(module_name)), Some(pdb))
        }
        None => (image.finish(entry, is_dll), None),
    };
    Ok((image, pdb))
}

/// Emits an `<ExceptionBaseChain>` custom attribute on each referenced EXTERNAL exception
/// type, carrying its base-chain tag vector, so the AOT -- which loads only the program, not
/// the BCL -- can read a BCL throwable's `[tag(E), tag(base), ..., tag(System.Exception)]`
/// for the middle-base subtype test. An in-program exception is a `TypeDef` whose chain the
/// AOT walks itself, so it gets no attribute. The marker `<ExceptionBaseChain>::.ctor` is
/// minted once, lazily, only when there is at least one exception type to annotate.
fn emit_exception_base_chains(image: &mut ImageBuilder, model: &Model, tokens: &Tokens) {
    let mut chains: Vec<(Token, Vec<u32>)> = Vec::new();
    for (namespace, name) in model.type_keys() {
        let symbol = named_symbol(namespace, name);
        let Some(token) = tokens.type_token(&symbol) else {
            continue;
        };
        if token.table() != TYPE_REF {
            continue;
        }
        if let Some(chain) = exception_base_chain_tags(model, &symbol) {
            chains.push((token, chain));
        }
    }
    if chains.is_empty() {
        return;
    }
    let marker = image.type_ref("", "<ExceptionBaseChain>");
    let ctor = image.member_ref(marker, ".ctor", &method_signature(true, &[], &TypeSig::Void));
    for (token, chain) in chains {
        image.add_custom_attribute(token, ctor, &encode_exception_base_chain(&chain));
    }
}

/// The binder adds a private key to distinguish types from different
/// references. Only lookup uses that key.
fn metadata_type_namespace(namespace: &str) -> &str {
    lamella_binder::reference::unscoped_namespace(namespace).unwrap_or(namespace)
}

/// The base-chain tag vector for an exception type -- `[tag(E), tag(base(E)), ...,
/// tag(System.Exception)]`, leaf first -- or `None` if `symbol` does not derive from
/// `System.Exception` per the model. Tags are by name, matching `Assembly::exception_tag`.
fn exception_base_chain_tags(model: &Model, symbol: &TypeSymbol) -> Option<Vec<u32>> {
    let mut chain = Vec::new();
    let mut current = symbol.clone();
    loop {
        // A nested TypeRef has its enclosing type as its scope (ECMA-335
        // II.22.38). Use the same '+' separator as the metadata reader.
        let (full_name, _) = attribute_type_name_parts(model, &current)?;
        chain.push(exception_tag_for_name("", &full_name));
        if full_name == "System.Exception" {
            return Some(chain);
        }
        if chain.len() > 64 {
            return None;
        }
        current = model.get_by_symbol(&current).and_then(|info| info.base.clone())?;
    }
}

/// Emits the selected attribute constructor and its fixed and named arguments on the
/// target declaration. An explicit target can affirm the default target (ECMA-334 2nd ed
/// 24.2, ECMA-334 4th ed 24.2, C# 3.0 spec, 17.2, C# 4.0 spec, 17.2, ECMA-334 5th ed
/// 22.3, ECMA-334 6th ed 21.3 and ECMA-334 7th ed 22.3).
///
/// Returns the sequence-zero parameter a method's `[return:]` sections are on, if any: the row the
/// method already has for its return value, or one created for them. A return value has one such
/// row (ECMA-335 6th ed II.22.33), so the `IsReadOnlyAttribute` of a `ref readonly` return and
/// these attributes share it.
fn emit_attributes<'a>(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    parent: Token,
    sections: impl IntoIterator<Item = &'a AttributeSection>,
) -> Option<Token> {
    use lamella_metadata::tables::table;

    let mut return_param: Option<Token> = None;
    for section in sections {
        let attribute_parent = match (section.target.as_deref(), parent.table()) {
            (None, _)
            | (Some("type"), TYPE_DEF)
            | (Some("field"), FIELD)
            | (Some("method"), METHOD_DEF)
            | (Some("param"), PARAM)
            | (Some("property"), table::PROPERTY)
            | (Some("event"), table::EVENT) => parent,
            (Some("field"), table::PROPERTY) => { records::emit_position_field_attributes(image, binder, tokens, enclosing, section); continue; }
            (Some("return"), METHOD_DEF) => {
                if return_param.is_none() {
                    let existing = image
                        .method_parameters(parent)
                        .into_iter()
                        .find(|&param| image.param_sequence(param) == Some(0));
                    return_param = Some(existing.unwrap_or_else(|| image.add_return_param()));
                }
                return_param.expect("return param just set")
            }
            _ => continue,
        };
        for attribute in &section.attributes {
            if attribute_parent.table() == PARAM
                && matches!(
                    attribute.name.parts.last().map(|part| &**part),
                    Some("MarshalAs" | "MarshalAsAttribute")
                )
            {
                if let Some(spec) = interop::marshal_spec_of(binder, enclosing, attribute) {
                    image.add_field_marshal(attribute_parent, &spec.encode());
                }
                continue;
            }
            emit_one_attribute(image, binder, tokens, Some(enclosing), attribute_parent, attribute);
        }
    }
    return_param
}

/// On an event without written accessors, an unqualified attribute belongs to the
/// event and a method-targeted attribute belongs to both accessors
/// (ECMA-334 2nd ed 24.2, Attribute specification).
fn emit_field_like_event_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    event: Token,
    accessors: [Token; 2],
    sections: &[AttributeSection],
) {
    emit_attributes(image, binder, tokens, enclosing, event, sections);
    for section in sections.iter().filter(|section| section.target.as_deref() == Some("method")) {
        for attribute in &section.attributes {
            if let Some(bound) = binder.bind_attribute(Some(enclosing), attribute) {
                for accessor in accessors {
                    emit_bound_attribute(image, binder, tokens, accessor, &bound);
                }
            }
        }
    }
}

/// Writes attributes on a set, add, or remove accessor. A section targeted at `param`
/// belongs to the implicit value parameter (ECMA-334 2nd ed 24.2, Attribute specification).
fn emit_value_accessor_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method: Token,
    sections: &[AttributeSection],
) {
    emit_attributes(image, binder, tokens, enclosing, method, sections);
    let mut attributes = sections.iter()
        .filter(|section| section.target.as_deref() == Some("param"))
        .flat_map(|section| &section.attributes)
        .peekable();
    if attributes.peek().is_none() {
        return;
    }
    // The value follows any index parameters. A return row can follow it in the image.
    let Some(value) = image.method_parameters(method).into_iter().rev()
        .find(|&param| image.param_sequence(param).is_some_and(|sequence| sequence > 0))
    else {
        return;
    };
    for attribute in attributes {
        let Some(bound) = binder.bind_attribute(Some(enclosing), attribute) else { continue };
        // These interop attributes use parameter flags and a marshalling descriptor
        // (ECMA-335 1st ed II.20.2.1, Pseudo Custom Attributes).
        match bound.class.to_string().as_str() {
            "System.Runtime.InteropServices.InAttribute" => {
                image.set_param_flags(value, image.param_flags(value) | PARAM_IN);
            }
            "System.Runtime.InteropServices.OutAttribute" => {
                image.set_param_flags(value, image.param_flags(value) | PARAM_OUT);
            }
            "System.Runtime.InteropServices.MarshalAsAttribute" => {
                if let Some(spec) = interop::marshal_spec_of(binder, enclosing, attribute) {
                    image.add_field_marshal(value, &spec.encode());
                }
            }
            _ => emit_bound_attribute(image, binder, tokens, value, &bound),
        }
    }
}

/// Stores an indexer declaration's attributes on the indexed property (ECMA-334 2nd ed
/// 17.8, Indexers, and 24.3.1, Compilation of an attribute).
fn emit_indexer_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    property: Token,
    sections: &[AttributeSection],
) {
    for section in sections {
        if !matches!(section.target.as_deref(), None | Some("property")) {
            continue;
        }
        for attribute in &section.attributes {
            let Some(bound) = binder.bind_attribute(Some(enclosing), attribute) else { continue };
            if tokens.language_version >= LanguageVersion::CSharp8
                && type_name(&bound.class) == "System.Runtime.CompilerServices.IndexerNameAttribute"
            {
                continue;
            }
            emit_bound_attribute(image, binder, tokens, property, &bound);
        }
    }
}

/// Writes global attributes to the assembly or module named by their target
/// (ECMA-334 2nd ed 24.2, Attribute specification).
fn emit_global_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    sections: &[AttributeSection],
) {
    for section in sections {
        let parent = match section.target.as_deref() {
            Some("module") => image.module_token(),
            _ => image.assembly_token(),
        };
        for attribute in &section.attributes {
            let bound = binder.bind_attribute(None, attribute);
            if parent == image.assembly_token()
                && write_assembly_field(image, attribute, bound.as_ref()).is_some()
            {
                continue;
            }
            if let Some(bound) = bound {
                emit_bound_attribute(image, binder, tokens, parent, &bound);
            }
        }
    }
}

/// Writes the manifest field identified by the resolved attribute class. A build without
/// reference assemblies can supply the field by its usual attribute name and a literal.
fn write_assembly_field(
    image: &mut ImageBuilder,
    attribute: &lamella_syntax::ast::Attribute,
    bound: Option<&lamella_binder::BoundAttribute>,
) -> Option<()> {
    let class_name;
    let (name, literal) = if let Some(bound) = bound {
        class_name = type_name(&bound.class);
        let name = class_name.strip_prefix("System.Reflection.")?.strip_suffix("Attribute")?;
        let [AttributeValue::Constant(literal)] = &bound.fixed[..] else { return None };
        (name, literal)
    } else {
        let last = attribute.name.parts.last()?.as_ref();
        let literal = attribute.arguments.iter().find_map(|argument| match argument.constructor_argument()? {
            Expr { kind: ExprKind::Literal(value), .. } => Some(value),
            _ => None,
        })?;
        (last.strip_suffix("Attribute").unwrap_or(last), literal)
    };
    let integer = || u32::try_from(lamella_binder::literal_int_value(literal)?).ok();
    match (name, literal) {
        ("AssemblyVersion", Literal::String(text)) => {
            image.set_assembly_version(parse_assembly_version(&String::from_utf16_lossy(text))?);
        }
        ("AssemblyCulture", Literal::String(text)) => image.set_assembly_culture(&String::from_utf16_lossy(text)),
        ("AssemblyFlags", _) => image.set_assembly_flags(integer()?),
        ("AssemblyAlgorithmId", _) => image.set_assembly_hash_algorithm(integer()?),
        _ => return None,
    }
    Some(())
}

/// Parses an assembly version string: 1..=4 dot-separated `u16` parts, missing trailing parts
/// padding with 0 (`"1.0"` -> `(1, 0, 0, 0)`). Returns `None` on more than four parts, an empty
/// string, a non-`u16` part, or the csc wildcard form (`"1.0.*"`) -- this compiler emits
/// byte-deterministic assemblies, and the wildcard's auto-generated build/revision are not.
fn parse_assembly_version(text: &str) -> Option<(u16, u16, u16, u16)> {
    let mut parts = [0u16; 4];
    let mut seen = 0usize;
    for (index, piece) in text.split('.').enumerate() {
        if index >= 4 {
            return None;
        }
        parts[index] = piece.trim().parse::<u16>().ok()?;
        seen = index + 1;
    }
    (seen > 0).then_some((parts[0], parts[1], parts[2], parts[3]))
}

fn emit_one_attribute(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: Option<&TypeSymbol>,
    parent: Token,
    attribute: &lamella_syntax::ast::Attribute,
) {
    let bind = |binder: &mut Binder| binder.bind_attribute(enclosing, attribute);
    let bound = match enclosing {
        Some(ty) if parent.table() == TYPE_DEF => binder.with_type_header_access(ty, bind),
        _ => bind(binder),
    };
    if let Some(bound) = bound {
        emit_bound_attribute(image, binder, tokens, parent, &bound);
    }
}

fn emit_bound_attribute(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    parent: Token,
    bound: &lamella_binder::BoundAttribute,
) {
    if binder.conditional_attribute_omitted(&bound.class) {
        return;
    }
    // Each of these two is a flag of the type or the field, and no attribute row (ECMA-335 1st ed
    // II.22.1.14, Flags for types, and II.22.1.5, Flags for fields).
    match (parent.table(), type_name(&bound.class).as_str()) {
        (TYPE_DEF, "System.SerializableAttribute") => {
            image.add_type_flags(parent, TYPE_SERIALIZABLE);
            return;
        }
        (FIELD, "System.NonSerializedAttribute") => {
            image.set_field_flags(parent, image.field_flags(parent) | FIELD_NOT_SERIALIZED);
            return;
        }
        _ => {}
    }
    let mut blob = alloc::vec![0x01u8, 0x00];
    for (value, parameter) in bound.fixed.iter().zip(&bound.constructor.parameters) {
        if encode_attribute_value(binder, tokens, value, parameter, &mut blob).is_none() {
            return;
        }
    }
    let Ok(named_count) = u16::try_from(bound.named.len()) else {
        return;
    };
    blob.extend_from_slice(&named_count.to_le_bytes());
    for named in &bound.named {
        blob.push(if named.is_field { 0x53 } else { 0x54 });
        if encode_field_or_prop_type(binder, &named.ty, &mut blob).is_none() {
            return;
        }
        encode_ser_string(&named.name, &mut blob);
        if encode_attribute_value(binder, tokens, &named.value, &named.ty, &mut blob).is_none() {
            return;
        }
    }
    let parameters = bound.constructor.parameters.clone();
    // A constructor on a constructed attribute class needs a MemberRef
    // even in this module. Its parent carries the type arguments and its
    // signature keeps the definition's parameters (ECMA-335 3rd ed II.9.8,
    // Signatures and binding).
    if tokens.method(&bound.class, ".ctor", &parameters).is_none() {
        let constructor_ref = lamella_binder::MethodReference {
            declaring_type: bound.class.clone(),
            name: ".ctor".into(),
            parameters: parameters.clone(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: binder.declaring_instantiation_of(&bound.class, ".ctor", &parameters),
        };
        mint_member_ref(&constructor_ref, image, tokens);
    }
    let Some(constructor) = tokens.method(&bound.class, ".ctor", &parameters) else {
        return;
    };
    image.add_custom_attribute(parent, constructor, &blob);
    if parent.table() == lamella_metadata::tables::table::GENERIC_PARAM {
        tokens.parameter_attributes.entry(parent).or_default().push((constructor, blob));
    }
}

/// Writes one attribute argument's value into a blob (II.23.3), held at `ty`, the type of the
/// parameter or named member it is given to: a constant at that type's width (an enum at its
/// underlying type's), a `typeof` as the type's name, an `SZARRAY` as its element count and then
/// each element (`0xFFFFFFFF` for a null array), and a value given to an `object` as its own type
/// and then the value at that type. `None` for a value the blob has no encoding for.
fn encode_attribute_value(
    binder: &Binder,
    tokens: &Tokens,
    value: &AttributeValue,
    ty: &TypeSymbol,
    blob: &mut Vec<u8>,
) -> Option<()> {
    let ty = binder.declared_type(ty);
    match value {
        AttributeValue::Array(None) => blob.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()),
        AttributeValue::Array(Some(elements)) => {
            let TypeSymbol::Array { element, rank: 1 } = &ty else {
                return None;
            };
            let count = u32::try_from(elements.len()).ok()?;
            blob.extend_from_slice(&count.to_le_bytes());
            for item in elements {
                encode_attribute_value(binder, tokens, item, element, blob)?;
            }
        }
        AttributeValue::Type(target) => {
            let name = attribute_reflection_type_name(binder.model(), &binder.declared_type(target))?;
            encode_ser_string(&name, blob);
        }
        AttributeValue::Boxed(own, inner) => {
            encode_field_or_prop_type(binder, own, blob)?;
            encode_attribute_value(binder, tokens, inner, own, blob)?;
        }
        AttributeValue::Constant(literal) => encode_attribute_constant(binder, tokens, literal, &ty, blob)?,
    }
    Some(())
}

/// Write the assembly after the full name of a type of another assembly. A reader looks
/// for a name without one in the current assembly and in the core library alone, and .NET
/// keeps some types elsewhere that the reference assembly of `System.Object` declares
/// (ECMA-335 1st ed II.22.3, Custom Attributes).
fn attribute_reflection_type_name(
    model: &Model,
    ty: &TypeSymbol,
) -> Option<String> {
    let (mut name, assembly) = attribute_type_name_parts(model, ty)?;
    if let Some(assembly) = assembly {
        name.push_str(", ");
        name.push_str(assembly);
    }
    Some(name)
}

/// Keeps the assembly separate until the type name includes its arguments and element
/// type suffixes. Each generic argument can come from its own assembly.
fn attribute_type_name_parts<'a>(model: &'a Model, ty: &TypeSymbol) -> Option<(String, Option<&'a str>)> {
    match ty {
        TypeSymbol::Special(SpecialType::Null) | TypeSymbol::Parameter(_) | TypeSymbol::Error => None,
        TypeSymbol::Special(_) => Some((type_name(ty), None)),
        TypeSymbol::Named(parts) => {
            let (namespace, name) = split_type_name(ty)?;
            let info = model.get(&namespace, &name);
            let full = if info.is_some_and(|info| info.enclosing.is_some()) {
                let (_, parents) = parts.split_last()?;
                let parent = TypeSymbol::Named(parents.into());
                let (outer, _) = attribute_type_name_parts(model, &parent)?;
                alloc::format!("{outer}+{name}")
            } else {
                joined_name(metadata_type_namespace(&namespace), &name)
            };
            Some((full, info.and_then(|info| info.assembly.as_deref())))
        }
        TypeSymbol::Instantiation { definition, arguments } => {
            let definition = definition_symbol(definition, arguments.len());
            let (mut name, assembly) = attribute_type_name_parts(model, &definition)?;
            name.push('[');
            for (index, argument) in arguments.iter().enumerate() {
                if index != 0 {
                    name.push(',');
                }
                name.push('[');
                name.push_str(&attribute_reflection_type_name(model, argument)?);
                name.push(']');
            }
            name.push(']');
            Some((name, assembly))
        }
        TypeSymbol::Array { element, rank } => {
            let (mut name, assembly) = attribute_type_name_parts(model, element)?;
            name.push('[');
            for _ in 1..*rank {
                name.push(',');
            }
            name.push(']');
            Some((name, assembly))
        }
        TypeSymbol::Pointer(element) | TypeSymbol::ByRef(element) => {
            let (mut name, assembly) = attribute_type_name_parts(model, element)?;
            name.push(if matches!(ty, TypeSymbol::Pointer(_)) { '*' } else { '&' });
            Some((name, assembly))
        }
    }
}

/// Writes a constant held at `ty` (II.23.3): an enum as its underlying integer, a `bool` as one
/// byte, a `char` as two, a real at its own width, and a string as a `SerString`. A null string or
/// `Type` is the single byte `0xFF`, and a null `object` is a null string, `0E FF`, as csc writes it.
fn encode_attribute_constant(
    binder: &Binder,
    tokens: &Tokens,
    literal: &Literal,
    ty: &TypeSymbol,
    blob: &mut Vec<u8>,
) -> Option<()> {
    if binder
        .model()
        .get_by_symbol(ty)
        .is_some_and(|info| info.kind == lamella_binder::TypeKind::Enum)
    {
        let Literal::Integer { value, .. } = literal else {
            return None;
        };
        let underlying = tokens
            .enum_underlying(ty)
            .unwrap_or_else(|| enum_underlying(binder.model(), ty));
        return encode_integer(underlying, *value, blob);
    }
    if is_system_type(ty, "Type") {
        return matches!(literal, Literal::Null).then(|| blob.push(0xFF));
    }
    let TypeSymbol::Special(special) = ty else {
        return None;
    };
    match (special, literal) {
        (SpecialType::Object, Literal::Null) => blob.extend_from_slice(&[0x0E, 0xFF]),
        (SpecialType::String, Literal::Null) => blob.push(0xFF),
        (SpecialType::String, Literal::String(units)) => encode_ser_string_units(units, blob),
        (SpecialType::Boolean, Literal::Boolean(value)) => blob.push(u8::from(*value)),
        (SpecialType::Char, Literal::Character(value)) => blob.extend_from_slice(&value.to_le_bytes()),
        (SpecialType::Char, Literal::Integer { value, .. }) => {
            blob.extend_from_slice(&(*value as u16).to_le_bytes());
        }
        (SpecialType::Single, Literal::Real { bits, .. }) => {
            blob.extend_from_slice(&lamella_binder::single_constant(*bits).to_bits().to_le_bytes());
        }
        (SpecialType::Double, Literal::Real { bits, .. }) => blob.extend_from_slice(&bits.to_le_bytes()),
        (_, Literal::Integer { value, .. }) => return encode_integer(*special, *value, blob),
        _ => return None,
    }
    Some(())
}

/// Write the type of a named or boxed value (ECMA-335 1st ed II.22.3,
/// Custom Attributes). For an enum the reader needs its name after
/// the type tag (ECMA-335 3rd ed II.23.3, Custom attributes).
fn encode_field_or_prop_type(binder: &Binder, ty: &TypeSymbol, blob: &mut Vec<u8>) -> Option<()> {
    let ty = binder.declared_type(ty);
    if let TypeSymbol::Array { element, rank: 1 } = &ty {
        blob.push(0x1D);
        return encode_field_or_prop_type(binder, element, blob);
    }
    if ty == TypeSymbol::Special(SpecialType::Object) {
        blob.push(0x51);
        return Some(());
    }
    if let TypeSymbol::Special(special) = &ty {
        blob.push(primitive_element_code(*special)?);
        return Some(());
    }
    if is_system_type(&ty, "Type") {
        blob.push(0x50);
        return Some(());
    }
    if binder
        .model()
        .get_by_symbol(&ty)
        .is_some_and(|info| info.kind == lamella_binder::TypeKind::Enum)
    {
        blob.push(0x55);
        encode_ser_string(&attribute_reflection_type_name(binder.model(), &ty)?, blob);
        return Some(());
    }
    None
}

/// The blob element-type code (II.23.1.16) of a primitive type, or `None` for one with none.
fn primitive_element_code(special: SpecialType) -> Option<u8> {
    Some(match special {
        SpecialType::Boolean => 0x02,
        SpecialType::Char => 0x03,
        SpecialType::SByte => 0x04,
        SpecialType::Byte => 0x05,
        SpecialType::Int16 => 0x06,
        SpecialType::UInt16 => 0x07,
        SpecialType::Int32 => 0x08,
        SpecialType::UInt32 => 0x09,
        SpecialType::Int64 => 0x0A,
        SpecialType::UInt64 => 0x0B,
        SpecialType::Single => 0x0C,
        SpecialType::Double => 0x0D,
        SpecialType::String => 0x0E,
        _ => return None,
    })
}

/// Whether `member` is a method that can start the program: a static `Main` with one of the signatures of an
/// entry point, so that an overload like `Main(int)` is passed over in favor of `Main()` or `Main(string[])`.
/// The code of an `extern` one lies elsewhere. A generic method, a method in a generic type and an abstract one
/// are passed over. `type_parameters` are those of the declaring type and of the types around it.
fn is_entry_point(
    binder: &Binder,
    enclosing: &TypeSymbol,
    type_parameters: &[Box<str>],
    member: &Member,
) -> bool {
    let Member::Method { modifiers, return_type, name, type_parameters: own, parameters, is_vararg, .. } = member else {
        return false;
    };
    &**name == "Main"
        && modifiers.contains(&Modifier::Static)
        && !modifiers.contains(&Modifier::Abstract)
        && type_parameters.is_empty()
        && own.is_empty()
        && is_entry_point_signature(binder, enclosing, parameters, return_type, *is_vararg)
}

/// Resolve aliases in the declaring file before choosing the token for Main
/// (ECMA-334 2nd ed 10.1, Application startup).
fn is_entry_point_signature(
    binder: &Binder,
    enclosing: &TypeSymbol,
    parameters: &[Parameter],
    return_type: &TypeRef,
    is_vararg: bool,
) -> bool {
    if !binder.model().entry_type_matches(enclosing) || parameters.len() > 1 || is_vararg {
        return false;
    }
    let parameter = parameters.first().map(|p| binder.canonicalize(&parameter_symbol(p)));
    lamella_binder::symbols::entry_point_signature(
        &binder.canonicalize(&bind_type(return_type)), parameter.as_slice(),
    )
}

/// A type's `namespace.name` (or bare `name` in the global namespace).
fn type_name(ty: &TypeSymbol) -> String {
    if let TypeSymbol::Special(special) = ty {
        let (namespace, name) = special.full_name();
        return joined_name(namespace, name);
    }
    match split_type_name(ty) {
        Some((namespace, name)) => joined_name(&namespace, &name),
        None => String::new(),
    }
}

/// Joins `namespace.name`, or just `name` when the namespace is empty.
fn joined_name(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        return String::from(name);
    }
    let mut full = String::from(namespace);
    full.push('.');
    full.push_str(name);
    full
}

/// Whether `ty` is the named BCL type `System.<name>`.
fn is_system_type(ty: &TypeSymbol, name: &str) -> bool {
    matches!(split_type_name(ty), Some((namespace, type_name)) if namespace == "System" && type_name == name)
}

/// Whether `ty` is System.Enum or System.ValueType -- the two abstract classes that extend
/// System.ValueType in metadata but are themselves REFERENCE types (a value of that static type is
/// a boxed object). They must be encoded as Class, never as a value type, in signatures.
fn is_reference_base_class(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Named(parts)
        if matches!(&**parts, [ns, name] if &**ns == "System" && (&**name == "Enum" || &**name == "ValueType")))
}

/// An enum's underlying integral type (from its `value__` field), defaulting to `int`.
fn enum_underlying(model: &Model, enum_ty: &TypeSymbol) -> SpecialType {
    let Some(info) = model.get_by_symbol(enum_ty) else {
        return SpecialType::Int32;
    };
    if let Some(special) = info.enum_underlying {
        return special;
    }
    match info.find_field("value__").map(|field| &field.ty) {
        Some(TypeSymbol::Special(special)) => *special,
        _ => SpecialType::Int32,
    }
}

/// Encodes an integer constant of width `special` little-endian; `None` for a non-integral.
fn encode_integer(special: SpecialType, value: u64, blob: &mut Vec<u8>) -> Option<()> {
    match special {
        SpecialType::SByte | SpecialType::Byte => blob.push(value as u8),
        SpecialType::Int16 | SpecialType::UInt16 => {
            blob.extend_from_slice(&(value as u16).to_le_bytes());
        }
        SpecialType::Int32 | SpecialType::UInt32 => {
            blob.extend_from_slice(&(value as u32).to_le_bytes());
        }
        SpecialType::Int64 | SpecialType::UInt64 => blob.extend_from_slice(&value.to_le_bytes()),
        _ => return None,
    }
    Some(())
}

/// A `SerString` (II.23.3): a compressed unsigned byte-length, then the UTF-8 bytes.
fn encode_ser_string(text: &str, blob: &mut Vec<u8>) {
    encode_compressed_u32(text.len() as u32, blob);
    blob.extend_from_slice(text.as_bytes());
}

/// Encodes UTF-16 code units as a SerString (II.23.3), combining a well-formed surrogate pair but
/// preserving a LONE surrogate as its own 3-byte form (WTF-8). A lossy `from_utf16` would collapse a
/// lone surrogate to one U+FFFD; csc keeps it, so the value round-trips through reflection the same.
fn encode_ser_string_units(units: &[u16], blob: &mut Vec<u8>) {
    let mut utf8: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let unit = u32::from(units[i]);
        let code = if (0xD800..=0xDBFF).contains(&unit)
            && i + 1 < units.len()
            && (0xDC00..=0xDFFF).contains(&u32::from(units[i + 1]))
        {
            i += 1;
            0x1_0000 + ((unit - 0xD800) << 10) + (u32::from(units[i]) - 0xDC00)
        } else {
            unit
        };
        i += 1;
        push_utf8(code, &mut utf8);
    }
    encode_compressed_u32(utf8.len() as u32, blob);
    blob.extend_from_slice(&utf8);
}

/// Appends a Unicode scalar (or a lone surrogate, encoded as WTF-8) as UTF-8 bytes.
fn push_utf8(code: u32, out: &mut Vec<u8>) {
    if code < 0x80 {
        out.push(code as u8);
    } else if code < 0x800 {
        out.push(0xC0 | (code >> 6) as u8);
        out.push(0x80 | (code & 0x3F) as u8);
    } else if code < 0x1_0000 {
        out.push(0xE0 | (code >> 12) as u8);
        out.push(0x80 | ((code >> 6) & 0x3F) as u8);
        out.push(0x80 | (code & 0x3F) as u8);
    } else {
        out.push(0xF0 | (code >> 18) as u8);
        out.push(0x80 | ((code >> 12) & 0x3F) as u8);
        out.push(0x80 | ((code >> 6) & 0x3F) as u8);
        out.push(0x80 | (code & 0x3F) as u8);
    }
}

/// Compresses an unsigned integer into the metadata blob form (II.23.2).
fn encode_compressed_u32(value: u32, blob: &mut Vec<u8>) {
    if value < 0x80 {
        blob.push(value as u8);
    } else if value < 0x4000 {
        blob.push((0x80 | (value >> 8)) as u8);
        blob.push(value as u8);
    } else {
        blob.push((0xC0 | (value >> 24)) as u8);
        blob.push((value >> 16) as u8);
        blob.push((value >> 8) as u8);
        blob.push(value as u8);
    }
}

/// The PDB file name beside an assembly: the module name with a `.pdb` extension.
fn pdb_file_name(module_name: &str) -> String {
    let stem = module_name
        .rsplit_once('.')
        .map_or(module_name, |(stem, _)| stem);
    let mut name = String::from(stem);
    name.push_str(".pdb");
    name
}

/// Emits the incremental-REPL BOOTSTRAP module: a library assembly defining
/// `<repl>.__Repl` as an empty `public class` extending `System.Object`, with a public
/// parameterless instance `.ctor` (`ldarg.0; call object::.ctor(); ret`). The runtime
/// loads this once at session open and creates the single persistent `__Repl` instance;
/// every later submission delta references this type by name and grows it. Defining
/// `__Repl` here single-sources its identity in the compiler. (See `session.rs`.)
pub(crate) fn build_bootstrap_delta(
    module_name: &str,
    assembly_name: &str,
) -> Result<Vec<u8>, crate::EmitError> {
    let tokens = Tokens::new();
    let mut image = ImageBuilder::new(module_name, assembly_name);
    let object = image.object_type();
    image.add_type("<repl>", "__Repl", object, PUBLIC_CLASS);

    let prologue = ConstructorPrologue {
        ctor: image.object_ctor(),
        span: None,
        arguments: Vec::new(),
        spilled: Vec::new(),
        leading_body: 0,
        zero_initialize: None,
    };
    let empty = BoundStmt {
        kind: BoundStmtKind::Block(Vec::new()),
        span: Span::empty_at(0),
    };
    let emitted = emit_body(
        &[],
        &[],
        &empty,
        &tokens,
        1,
        &TypeSymbol::Special(SpecialType::Void),
        Some(&prologue),
        None,
        ".ctor",
        None,
    )?;
    let body_image = MethodBodyImage {
        max_stack: max_stack(&emitted.code).max(1),
        init_locals: false,
        local_var_sig: None,
        code: emitted.code.into_boxed_slice(),
        handlers: emitted.handlers.into_boxed_slice(),
    };
    let body_bytes = write_method_body(&body_image)
        .map_err(|_| crate::EmitError::Unsupported("bootstrap .ctor body could not be written"))?;
    let ctor_sig = method_signature(true, &[], &TypeSig::Void);
    image.add_method(
        ".ctor",
        &ctor_sig,
        &body_bytes,
        ctor_flags(&[Modifier::Public]),
        IL_MANAGED,
        &[],
    );
    Ok(image.finish(Token::new(0, 0), true))
}

/// Emits one incremental-REPL SUBMISSION delta: a library module that references the
/// persistent `<repl>.__Repl` (a `TypeRef`, never a `TypeDef`) and carries one static
/// method `Submit$index(__Repl s)` whose body is `bound`. Session variables are fields of
/// `s` reached by `ldarg.0` + `ldfld`/`stfld` of `<repl>.__Repl::name` `FieldRef`s; a
/// field the runtime cannot resolve against the loaded `__Repl` is a NEW session variable
/// it adds (inference). The method lives on a fresh holder type `<repl>.Submission$index`,
/// unique per submission so holders do not collide when deltas merge into the one
/// persistent module. `return_type` is `void` for a statement submission (and `object`,
/// boxed, for an expression submission -- a following increment).
pub(crate) fn build_submission_delta(
    bound: &BoundStmt,
    repl_type: &TypeSymbol,
    index: u64,
    return_type: &TypeSymbol,
    type_members: &[NamespaceMember],
    model: &Model,
    generated_owners: &[Box<str>],
    language_version: LanguageVersion,
    module_name: &str,
    assembly_name: &str,
) -> Result<Vec<u8>, crate::EmitError> {
    let emit_types = |synthesized: crate::tokens::InstanceRows| {
        let mut tokens = Tokens::new();
        tokens.constant_model = model.clone();
        tokens.language_version = language_version;
        mark_value_types(model, &mut tokens, |_| true);
        if language_version.inherited_object_call_boxes_receiver() {
            mark_value_type_overrides(model, &mut tokens);
        }
        let mut image = ImageBuilder::new(module_name, assembly_name);
        register_external_type_scopes(model, &mut image);
        let generated = anonymous::submission_definitions(model, generated_owners, &mut image);
        if type_members.is_empty() && generated.is_empty() {
            return Ok((image, tokens, None));
        }
        tokens.expect_instance_rows(synthesized);
        let object = image.object_type();
        let mut next_type = 1u32;
        let mut next_field = 0u32;
        let mut next_method = 0u32;
        let mut binder = Binder::with_model(model.clone());
        binder.set_language_version(language_version);
        let partials = PartialIndex::new();
        collect_tokens(
            &mut tokens,
            &mut binder,
            &mut next_type,
            &mut next_field,
            &mut next_method,
            &[],
            type_members,
            "",
            &partials,
        );
        anonymous::reserve_generated_types(
            model, generated, &mut tokens, &mut next_type, &mut next_field, &mut next_method,
        );
        let mut entry_point = None;
        emit_namespace(
            &mut image,
            &mut binder,
            object,
            &mut tokens,
            &mut entry_point,
            &[],
            type_members,
            "",
            None,
            &partials,
        )?;
        anonymous::emit_generated_types(generated, &mut image, &mut tokens, object)?;
        Ok::<_, crate::EmitError>((image, tokens, Some(binder)))
    };
    let (mut image, mut tokens, mut binder) = emit_types(crate::tokens::InstanceRows::new())?;
    if let Err(mismatch) = check_method_rows(&image, &tokens) {
        let measured = tokens.take_instance_rows_written();
        if measured.is_empty() {
            return Err(mismatch);
        }
        (image, tokens, binder) = emit_types(measured)?;
        check_method_rows(&image, &tokens)?;
    }
    if let Some(binder) = binder.as_mut() {
        let pending_lambdas = core::mem::take(&mut tokens.pending_lambdas);
        if !pending_lambdas.is_empty() || !tokens.pending_instance_bodies.is_empty() {
            emit_closure_types(&mut image, binder, &mut tokens, pending_lambdas)?;
        }
        if tokens.guessed_struct_type() {
            return Err(crate::EmitError::Unsupported(
                "a local function capturing locals in a method of a type declared in a REPL submission",
            ));
        }
        let pending_async = core::mem::take(&mut tokens.pending_async);
        for pending in pending_async {
            emit_async_machine(&mut image, binder, &mut tokens, pending)?;
        }
        iterator::emit_pending_iterators(&mut image, binder, &mut tokens)?;
    }
    let object = image.object_type();

    mint_named_type_token(repl_type, &mut image, &mut tokens);
    mint_references(bound, &mut image, &mut tokens);

    let holder_name = format!("Submission${index}");
    image.add_type("<repl>", &holder_name, object, PUBLIC_CLASS);

    let parameter_names = [ParamRow::from("s")];
    let emitted = emit_body(
        &param_row_names(&parameter_names),
        &[],
        bound,
        &tokens,
        0,
        return_type,
        None,
        None,
        "Submit",
        None,
    )?;
    let local_var_sig = if emitted.local_types.is_empty() {
        None
    } else {
        let locals: Vec<TypeSig> = emitted
            .local_types
            .iter()
            .map(|ty| type_sig(&tokens, ty))
            .collect::<Result<_, _>>()?;
        Some(image.add_standalone_sig(&local_signature(&locals)))
    };
    let max_stack = if emitted.handlers.is_empty() {
        max_stack(&emitted.code)
    } else {
        max_stack(&emitted.code).max(1)
    };
    let body_image = MethodBodyImage {
        max_stack,
        init_locals: locals_init::needs_initialization(local_var_sig, &emitted.code),
        local_var_sig,
        code: emitted.code.into_boxed_slice(),
        handlers: emitted.handlers.into_boxed_slice(),
    };
    let body_bytes = write_method_body(&body_image)
        .map_err(|_| crate::EmitError::Unsupported("submission body could not be written"))?;
    let signature = method_signature(
        false,
        &[type_sig(&tokens, repl_type)?],
        &type_sig(&tokens, return_type)?,
    );
    let method_name = format!("Submit${index}");
    image.add_method(
        &method_name,
        &signature,
        &body_bytes,
        METHOD_PUBLIC | METHOD_STATIC,
        IL_MANAGED,
        &parameter_names,
    );
    Ok(image.finish(Token::new(0, 0), true))
}

/// Source context for resolving a statement's span to line/column while emitting.
/// One per source file in a compilation; `document` is that file's 1-based `Document`
/// row, which every method emitted from this unit attributes its points to.
struct DebugContext<'a> {
    source: &'a str,
    lines: LineMap,
    document: u32,
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn emit_namespace(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    object: Token,
    tokens: &mut Tokens,
    entry_point: &mut Option<Token>,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
    debug: Option<&DebugContext>,
    partials: &PartialIndex<'_>,
) -> Result<(), crate::EmitError> {
    let scope = binder.import_scope();
    for using in usings {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    binder.enter_lookup_namespace(namespace);
    for member in members {
        match member {
            NamespaceMember::Type(declaration) => {
                if is_later_partial_part(partials, namespace, declaration) {
                    continue;
                }
                let later = continuation_parts(partials, namespace, declaration).unwrap_or(&[]);
                emit_type(
                    image,
                    binder,
                    object,
                    tokens,
                    entry_point,
                    namespace,
                    declaration,
                    debug,
                    None,
                    later,
                    partials,
                )?;
                let enclosing_full = lamella_binder::declared_full_name(namespace, declaration);
                emit_nested_types(
                    image,
                    binder,
                    object,
                    tokens,
                    entry_point,
                    &enclosing_full,
                    declaration,
                    debug,
                    partials,
                )?;
                for part in later {
                    let part_scope = enter_part(binder, part);
                    let emitted = emit_nested_types(
                        image,
                        binder,
                        object,
                        tokens,
                        entry_point,
                        &enclosing_full,
                        part.declaration,
                        part.debug,
                        partials,
                    );
                    leave_part(binder, part_scope);
                    emitted?;
                }
            }
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                emit_namespace(
                    image,
                    binder,
                    object,
                    tokens,
                    entry_point,
                    &declaration.usings,
                    &declaration.members,
                    &inner,
                    debug,
                    partials,
                )?;
            }
            NamespaceMember::Delegate(declaration) => {
                let declaring = declared_delegate_symbol(namespace, declaration);
                let entered = binder.enter_type_signature(&declaring);
                let emitted = emit_delegate(image, binder, tokens, namespace, declaration).and_then(|()| {
                    emit_declared_type_parameter_attributes(
                        image, binder, tokens, &declaring, &declaration.type_parameters, true,
                    )
                });
                binder.exit_type_parameters(entered);
                emitted?;
            }
            NamespaceMember::Enum(declaration) => {
                emit_enum(image, binder, tokens, namespace, declaration)?;
                emit_declared_type_parameter_attributes(
                    image, binder, tokens, &named_symbol(namespace, &declaration.name), &[], true,
                )?;
            }
        }
    }
    binder.restore_import_scope(scope);
    Ok(())
}

/// Emits the types NESTED in one declaration, depth-first under the enclosing type's full name.
///
/// Split out of [`emit_namespace`] so a PARTIAL type can run it once per part: a nested type
/// declared in the second part of `partial class Outer` is Outer's nested type just as much as one
/// declared in the first, and the walk that reached it before skipped every later part whole.
#[allow(clippy::too_many_arguments)]
fn emit_nested_types(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    object: Token,
    tokens: &mut Tokens,
    entry_point: &mut Option<Token>,
    enclosing_full: &str,
    declaration: &TypeDecl,
    debug: Option<&DebugContext>,
    partials: &PartialIndex<'_>,
) -> Result<(), crate::EmitError> {
    for member in &declaration.members {
        if let Member::NestedType(nested) = member {
            if matches!(
                nested.as_ref(),
                NamespaceMember::Type(_) | NamespaceMember::Enum(_) | NamespaceMember::Delegate(_)
            ) {
                emit_namespace(
                    image,
                    binder,
                    object,
                    tokens,
                    entry_point,
                    &[],
                    core::slice::from_ref(nested.as_ref()),
                    enclosing_full,
                    debug,
                    partials,
                )?;
            }
        } else if let Member::Field { buffer: Some(_), declarators, .. } = member {
            let owner = type_symbol_from_dotted(enclosing_full);
            for declarator in declarators {
                emit_buffer_storage(image, binder, tokens, &owner, &declarator.name)?;
            }
        }
    }
    Ok(())
}

/// Reservation and emission use the same nested definition even when the
/// field signature instantiates it with the enclosing type's parameters.
fn buffer_definition(
    model: &Model,
    owner: &TypeSymbol,
    name: &str,
) -> Option<(TypeSymbol, lamella_binder::symbols::FixedBufferInfo)> {
    let (storage, layout) = model.buffer_info_for_field(owner, name)?;
    let definition = match storage {
        TypeSymbol::Instantiation { definition, arguments } => {
            definition_symbol(&definition, arguments.len())
        }
        _ => storage,
    };
    Some((definition, layout))
}

/// The first element sets the alignment. The declared size includes all the
/// elements in sequence (C# 3.0 spec, 18.7.1, Fixed size buffer declarations).
fn emit_buffer_storage(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    owner: &TypeSymbol,
    name: &str,
) -> Result<(), crate::EmitError> {
    let model = binder.model();
    let Some((definition, layout)) = buffer_definition(model, owner, name) else {
        return Err(crate::EmitError::Unsupported("missing fixed-size buffer layout"));
    };
    let Some(enclosing) = tokens.type_token(owner) else {
        return Err(crate::EmitError::Unsupported("missing fixed-size buffer owner"));
    };
    let Some(info) = model.get_by_symbol(&definition) else {
        return Err(crate::EmitError::Unsupported("missing fixed-size buffer definition"));
    };
    let base = system_base(image, tokens, "ValueType");
    let flags = (PUBLIC_STRUCT & !0x0000_0007)
        | type_visibility(&[Modifier::Public], true)
        | TYPE_BEFORE_FIELD_INIT;
    let ty = image.add_type("", &info.name, base, flags);
    image.add_nested_class(ty, enclosing);
    image.add_class_layout(ty, 0, layout.byte_size);
    emit_generic_parameters(
        image,
        tokens,
        ty,
        &type_parameter_names(binder, &definition),
        &info.type_parameter_constraints,
    );
    for marker in ["CompilerGeneratedAttribute", "UnsafeValueTypeAttribute"] {
        if let Some(ctor) = buffer_attribute_ctor(image, model, tokens, marker, &[]) {
            image.add_custom_attribute(ty, ctor, &[1, 0, 0, 0]);
        }
    }
    let signature = field_signature(&type_sig(tokens, &TypeSymbol::Special(layout.element))?);
    let first = image.add_field("FixedElementField", &signature, FIELD_PUBLIC);
    if tokens.type_token(&definition) != Some(ty)
        || tokens.field(&definition, "FixedElementField") != Some(first)
    {
        return Err(crate::EmitError::Unsupported("fixed-size buffer rows out of order"));
    }
    Ok(())
}

/// Replaces the binder's file context with one partial part's for the length of its emission: the
/// `using` directives and aliases in force where the part is written, and its file's `#define` set.
/// Returns what it displaced, for [`leave_part`].
///
fn enter_part(binder: &mut Binder, part: &PartialPart<'_>) -> PartScope {
    let imports = binder.take_file_imports();
    let defined = binder.replace_defined_symbols(part.defined_symbols.clone());
    import_part_context(binder, part);
    let unit = binder.set_source_unit(part.unit);
    PartScope { imports, defined, unit }
}

/// What [`enter_part`] displaced, to be handed to [`leave_part`].
struct PartScope {
    imports: lamella_binder::bound::FileImports,
    defined: alloc::collections::BTreeSet<Box<str>>,
    unit: usize,
}

/// Puts back the file context [`enter_part`] displaced. The walk that reached the part is still
/// inside ANOTHER file's unit, and every type after it there is entitled to that file's scope.
fn leave_part(binder: &mut Binder, scope: PartScope) {
    binder.put_file_imports(scope.imports);
    binder.set_defined_symbols(scope.defined);
    binder.set_source_unit(scope.unit);
}

/// Imports a partial part's `using` directives and enclosing namespaces, in the order the unit walk
/// that reaches the part imports them.
fn import_part_context(binder: &mut Binder, part: &PartialPart<'_>) {
    for step in &part.imports {
        for using in step.usings {
            binder.import_using_in_namespace(&using.kind, &step.namespace);
        }
        binder.enter_lookup_namespace(&step.namespace);
    }
}

/// One partial part's file imports as a value, for statements written in that part and bound inside
/// a body that another part's emission is assembling.
fn part_file_imports(
    binder: &mut Binder,
    part: &PartialPart<'_>,
) -> lamella_binder::bound::FileImports {
    let outer = binder.take_file_imports();
    import_part_context(binder, part);
    let imports = binder.take_file_imports();
    binder.put_file_imports(outer);
    imports
}

/// A `System.<name>` token: this module's own `TypeDef` when it declares the type (a corlib
/// self-build does), else a `TypeRef`. The same two-step every other external reference takes, so a
/// corlib build names `System.ValueType` by definition rather than referencing itself.
fn system_type_token(image: &mut ImageBuilder, tokens: &Tokens, name: &str) -> Token {
    let symbol = named_symbol("System", name);
    tokens
        .type_token(&symbol)
        .unwrap_or_else(|| image.type_ref("System", name))
}

/// Emits one declaration's `GenericParam` rows (II.22.20) WITH their constraint flag word, plus a
/// `GenericParamConstraint` row (II.22.21) for each named constraint.
///
/// **ONE IMPLEMENTATION FOR EVERY DECLARATION SITE** -- a class, an interface, a delegate and a
/// generic method. The constraints are the ones the binder resolved and checks against -- the
/// model's row for a type, the method's scope for a method -- so the metadata and the diagnostics
/// cannot disagree about what the source wrote.
///
/// **THE FLAG BITS AND THE ROWS ARE DIFFERENT ENCODINGS AND BOTH ARE NEEDED.** `class`/`struct`/
/// `new()` are bits `0x001C` of the flag word; a named class, interface or type parameter is a ROW.
/// A parameter with only `where T : class` therefore produces no row at all.
///
/// **`struct` IMPLIES THE DEFAULT-CONSTRUCTOR BIT HERE, THOUGH NOT IN THE SOURCE.** II.10.1.7
/// requires an emitter that sets `0x0008` to set `0x0010` with it -- every value type has a
/// parameterless constructor. C# forbids WRITING both (CS0451), so the model keeps the source fact
/// and the implication is applied at this boundary rather than in the checker.
fn emit_generic_parameters(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    owner: Token,
    names: &[Box<str>],
    constraints: &[lamella_binder::symbols::TypeParameterConstraints],
) {
    if names.is_empty() {
        return;
    }
    for (number, parameter) in names.iter().enumerate() {
        let written = constraints.get(number);
        let mut flags = variance::variance_bits(tokens, owner, number);
        if let Some(written) = written {
            if written.reference_type {
                flags |= 0x0004;
            }
            if written.value_type {
                flags |= 0x0008 | 0x0010;
            }
            if written.default_constructor {
                flags |= 0x0010;
            }
        }
        let param_token = image.add_generic_param(owner, number as u16, flags, parameter);
        tokens.generic_parameters.entry(owner).or_default().push(param_token);
        let Some(written) = written else {
            continue;
        };
        if written.unmanaged {
            if let Some(row) = unmanaged_constraint_token(image, tokens) {
                image.add_generic_param_constraint(param_token, row);
            }
            tokens.pending_is_unmanaged.push(param_token);
        } else if written.value_type {
            let value_type = system_type_token(image, tokens, "ValueType");
            image.add_generic_param_constraint(param_token, value_type);
        }
        for constraint in &written.types {
            if let Some(token) = constraint_type_token(image, tokens, constraint) {
                image.add_generic_param_constraint(param_token, token);
            }
        }
    }
}

/// Each partial declaration supplies its own sections. Only the first part copies
/// the enclosing parameters, whose attributes are already complete at this point.
fn emit_declared_type_parameter_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    declaring: &TypeSymbol,
    parameters: &[TypeParameter],
    first: bool,
) -> Result<(), crate::EmitError> {
    if (!first || tokens.parameter_attributes.is_empty())
        && parameters.iter().all(|p| p.attributes.is_empty())
    {
        return Ok(());
    }
    let owner = tokens.type_token(declaring)
        .ok_or(crate::EmitError::Unsupported("a type parameter with no declaring type token"))?;
    if first && !tokens.parameter_attributes.is_empty() {
        copy_enclosing_parameter_attributes(image, binder, tokens, declaring, owner);
    }
    binder.with_type_header_access(declaring, |binder| {
        emit_type_parameter_attributes(image, binder, tokens, declaring, owner, parameters)
    })?;
    Ok(())
}

/// The enclosing parameters occupy the first positions on the nested type
/// (ECMA-335 3rd ed I.10.7.1, Nested type parameter re-declaration). Reuse the
/// constructor and arguments from the original file. Its conditional symbols
/// determine which attributes are included (ECMA-334 4th ed 24.4.2.2,
/// Conditional attribute classes).
fn copy_enclosing_parameter_attributes(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    declaring: &TypeSymbol,
    owner: Token,
) {
    let Some(info) = binder.model().get_by_symbol(declaring) else { return };
    let Some(name) = &info.enclosing else { return };
    let Some(outer) = tokens.type_token(&type_symbol_from_dotted(name)) else { return };
    let Some(source) = tokens.generic_parameters.get(&outer) else { return };
    let Some(target) = tokens.generic_parameters.get(&owner) else { return };
    for (from, &to) in source.iter().zip(target) {
        if let Some(attributes) = tokens.parameter_attributes.get(from).cloned() {
            for (constructor, blob) in &attributes {
                image.add_custom_attribute(to, *constructor, blob);
            }
            tokens.parameter_attributes.insert(to, attributes);
        }
    }
}

/// An attribute on a type parameter belongs to that parameter's GenericParam
/// row (ECMA-334 4th ed 24.3.1, Compilation of an attribute, and ECMA-335
/// 3rd ed II.22.20, GenericParam). The written parameters follow any that
/// the enclosing type contributes.
fn emit_type_parameter_attributes(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    owner: Token,
    parameters: &[TypeParameter],
) -> Result<Token, crate::EmitError> {
    if parameters.iter().all(|p| p.attributes.is_empty()) {
        return Ok(owner);
    }
    let start = tokens.generic_parameters.get(&owner)
        .and_then(|rows| rows.len().checked_sub(parameters.len()))
        .ok_or(crate::EmitError::Unsupported("a type parameter with no metadata row"))?;
    for (index, parameter) in parameters.iter().enumerate() {
        let parent = tokens.generic_parameters[&owner][start + index];
        for section in &parameter.attributes {
            for attribute in &section.attributes {
                emit_one_attribute(image, binder, tokens, Some(enclosing), parent, attribute);
            }
        }
    }
    Ok(owner)
}

/// The token of the `GenericParamConstraint` row an `unmanaged` constraint is written with:
/// `System.ValueType` under a required modifier naming
/// `System.Runtime.InteropServices.UnmanagedType`, a `TypeSpec` minted once and shared. With the
/// value type flags it is what records the constraint; the attribute
/// [`emit_is_unmanaged_attributes`] adds says so to a reader that looks for that instead.
///
/// `None` only when the reference set has no `UnmanagedType`, which the binder refused where the
/// constraint is written (CS0518), so no image that reaches here lacks it.
fn unmanaged_constraint_token(image: &mut ImageBuilder, tokens: &mut Tokens) -> Option<Token> {
    if let Some(minted) = tokens.unmanaged_constraint_spec {
        return Some(minted);
    }
    let marker = named_symbol("System.Runtime.InteropServices", "UnmanagedType");
    mint_named_type_token(&marker, image, tokens);
    let modifier = tokens.type_token(&marker)?;
    let value_type = system_type_token(image, tokens, "ValueType");
    let spec = image.type_spec(&type_signature(&TypeSig::Modified {
        modifier,
        inner: Box::new(TypeSig::Class(value_type)),
    }));
    tokens.unmanaged_constraint_spec = Some(spec);
    Some(spec)
}

/// The constraints the model holds for the declaration `declared`, one per parameter of its row:
/// resolved in the declaration's header, and merged across a partial type's parts, so a part that
/// states no clause still writes the constraints another part states.
fn declared_constraints(
    binder: &Binder,
    declared: &TypeSymbol,
) -> Vec<lamella_binder::symbols::TypeParameterConstraints> {
    binder
        .model()
        .get_by_symbol(declared)
        .map(|info| info.type_parameter_constraints.clone())
        .unwrap_or_default()
}

/// The constraint type in the owner's generic scope (ECMA-335 4th ed II.22.21 and 6th ed II.22.21).
/// A type parameter, constructed type, or array requires a `TypeSpec`. A named type uses
/// this module's `TypeDef` or a `TypeRef` for its full name, and so does a predefined type.
///
fn constraint_type_token(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    constraint: &TypeSymbol,
) -> Option<Token> {
    if let TypeSymbol::Parameter(parameter) = constraint {
        let is_method = parameter.owner.is_method();
        let index = parameter.position;
        let minted = if is_method {
            tokens.mvar_spec(index)
        } else {
            tokens.var_spec(index)
        };
        if minted.is_some() {
            return minted;
        }
        let signature = if is_method {
            TypeSig::MVar(index)
        } else {
            TypeSig::Var(index)
        };
        let spec = image.type_spec(&type_signature(&signature));
        if is_method {
            tokens.insert_mvar_spec(index, spec);
        } else {
            tokens.insert_var_spec(index, spec);
        }
        return Some(spec);
    }
    if requires_type_spec(constraint) {
        return mint_composite_type_spec(constraint, image, tokens);
    }
    if matches!(constraint, TypeSymbol::Special(SpecialType::Object)) {
        return None;
    }
    if matches!(constraint, TypeSymbol::Array { .. } | TypeSymbol::Special(_)) {
        mint_type_token(image, tokens, constraint);
    } else {
        mint_named_type_token(constraint, image, tokens);
    }
    tokens.type_token(constraint)
}

/// Emits an interface as a `TypeDef` with no base, no constructor, and abstract
/// methods (II.22.37 semantics). Implementing classes get an `InterfaceImpl` row.
///
/// `continuation` carries the row a PARTIAL interface's first part already wrote, for the same
/// reason [`emit_type_inner`] takes one: the parts are one type, and a second `TypeDef` of the same
/// name is an image the CLR refuses to load.
fn emit_interface(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    namespace: &str,
    declaration: &TypeDecl,
    continuation: Option<Token>,
) -> Result<Token, crate::EmitError> {
    let enclosing = declared_type_symbol(namespace, declaration);
    let enclosing_type = binder
        .model()
        .get_by_symbol(&enclosing)
        .and_then(|info| info.enclosing.clone());
    let own_parameters = type_parameter_names(binder, &enclosing);
    let type_token = match continuation {
        Some(token) => token,
        None => {
            let nil = Token::new(TYPE_DEF, 0);
            let metadata_namespace = if enclosing_type.is_some() { "" } else { namespace };
            let flags = (INTERFACE_FLAGS & !0x0000_0007)
                | type_visibility(&declaration.modifiers, enclosing_type.is_some());
            let token =
                image.add_type(metadata_namespace, &declared_type_name(declaration), nil, flags);
            if let Some(enclosing_full) = &enclosing_type {
                if let Some(enclosing_token) =
                    tokens.type_token(&type_symbol_from_dotted(enclosing_full))
                {
                    image.add_nested_class(token, enclosing_token);
                }
            }
            variance::emit_variant_parameters(binder, &enclosing,
                image,
                tokens,
                token,
                &own_parameters,
                &declared_constraints(binder, &enclosing),
            );
            token
        }
    };
    if continuation.is_none() {
        emit_interface_impls(image, binder, tokens, &enclosing, type_token);
    }
    emit_attributes(image, binder, tokens, &enclosing, type_token, &declaration.attributes);
    for member in &declaration.members {
        if partial_methods::is_definition(member) { continue; }
        if let Member::Method {
            attributes,
            return_type,
            name,
            type_parameters,
            constraints,
            parameters,
            ..
        } = member
        {
            emit_bodyless_method(
                image, binder, tokens, &enclosing, IFACE_METHOD_FLAGS, name, return_type,
                type_parameters, constraints, parameters, attributes,
            )?;
        }
    }
    let mut first_property = None;
    for member in &declaration.members {
        if let Member::Property {
            ty, name, getter, setter, ..
        } = member
        {
            let property_ty = binder.canonicalize(&bind_type(ty));
            let element = type_sig(tokens, &property_ty)?;
            let property_sig = bodyless_return_sig(ty, element.clone(), image, tokens);
            let property = image.add_property(name, &property_signature(true, &[], &property_sig), 0);
            if is_readonly_ref(ty) {
                attach_is_readonly(tokens, property);
            }
            if getter.is_some() {
                let token = emit_bodyless_getter(
                    image, tokens, &accessor_name("get_", name), IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    ty, &property_sig, &[], &[],
                );
                image.add_method_semantics(SEMANTICS_GETTER, token, property);
            }
            if let Some(setter) = setter {
                let result = setter_return_type(image, tokens, setter.is_init.then_some(&InitMarker::Program));
                let signature = method_signature(true, &[element.clone()], &result);
                let token = image.add_abstract_method(
                    &accessor_name("set_", name),
                    &signature,
                    IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    &[SETTER_VALUE_PARAMETER.into()],
                );
                emit_value_accessor_attributes(image, binder, tokens, &enclosing, token, &setter.attributes);
                image.add_method_semantics(SEMANTICS_SETTER, token, property);
            }
            first_property.get_or_insert(property);
        }
        if let Member::Indexer {
            ty,
            parameters,
            getter,
            setter,
            attributes,
            ..
        } = member
        {
            let name = indexer_name(attributes);
            let element = type_sig(tokens, &binder.canonicalize(&bind_type(ty)))?;
            let property_sig = bodyless_return_sig(ty, element.clone(), image, tokens);
            let indices = declared_parameter_sigs(image, binder, tokens, parameters, IFACE_METHOD_FLAGS)?;
            let has_inputs = parameters.iter().any(|p| p.modifier == Some(ParameterModifier::In));
            let property =
                image.add_property(&name, &property_signature(true, &indices, &property_sig), 0);
            if is_readonly_ref(ty) {
                attach_is_readonly(tokens, property);
            }
            emit_indexer_attributes(image, binder, tokens, &enclosing, property, attributes);
            if getter.is_some() {
                let token = emit_bodyless_getter(
                    image, tokens, &accessor_name("get_", &name), IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    ty, &property_sig, &indices, &parameter_names(parameters),
                );
                if has_inputs {
                    emit_declared_parameter_metadata(
                        image, binder, tokens, &enclosing, token,
                        DeclaredMember::plain(&lamella_binder::declared_indexer_accessor_name("get_", None)),
                        parameters,
                    );
                }
                image.add_method_semantics(SEMANTICS_GETTER, token, property);
            }
            if let Some(setter) = setter {
                let mut signature_params = indices.clone();
                signature_params.push(element.clone());
                let result = setter_return_type(image, tokens, setter.is_init.then_some(&InitMarker::Program));
                let signature = method_signature(true, &signature_params, &result);
                let mut names = parameter_names(parameters);
                names.push(SETTER_VALUE_PARAMETER.into());
                let token = image.add_abstract_method(
                    &accessor_name("set_", &name),
                    &signature,
                    IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    &names,
                );
                if has_inputs {
                    let element_ty = binder.canonicalize(&bind_type(ty));
                    emit_declared_parameter_metadata(
                        image, binder, tokens, &enclosing, token,
                        DeclaredMember {
                            name: &lamella_binder::declared_indexer_accessor_name("set_", None),
                            type_parameter_count: 0,
                            trailing: Some(&element_ty),
                        },
                        parameters,
                    );
                }
                emit_value_accessor_attributes(image, binder, tokens, &enclosing, token, &setter.attributes);
                image.add_method_semantics(SEMANTICS_SETTER, token, property);
            }
            first_property.get_or_insert(property);
        }
    }
    if let Some(first) = first_property {
        image.add_property_map(type_token, first);
    }
    emit_default_member_attribute(image, tokens, type_token, &declaration.members);
    let mut first_event = None;
    for member in &declaration.members {
        if let Member::EventField {
            ty, declarators, attributes, ..
        } = member
        {
            let event_ty = binder.canonicalize(&bind_type(ty));
            let event_type_token = event_type_token(&event_ty, image, tokens).ok_or(
                crate::EmitError::Unsupported(
                    "an interface event whose delegate type has no metadata token",
                ),
            )?;
            let signature = method_signature(true, &[type_sig(tokens, &event_ty)?], &TypeSig::Void);
            for declarator in declarators {
                let event = image.add_event(&declarator.name, event_type_token);
                let add = image.add_abstract_method(
                    &accessor_name("add_", &declarator.name),
                    &signature,
                    IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    &[SETTER_VALUE_PARAMETER.into()],
                );
                image.add_method_semantics(SEMANTICS_ADDON, add, event);
                let remove = image.add_abstract_method(
                    &accessor_name("remove_", &declarator.name),
                    &signature,
                    IFACE_METHOD_FLAGS | SPECIAL_NAME,
                    &[SETTER_VALUE_PARAMETER.into()],
                );
                image.add_method_semantics(SEMANTICS_REMOVEON, remove, event);
                emit_field_like_event_attributes(
                    image, binder, tokens, &enclosing, event, [add, remove], attributes,
                );
                first_event.get_or_insert(event);
            }
        }
    }
    if let Some(first) = first_event {
        image.add_event_map(type_token, first);
    }
    Ok(type_token)
}

/// Emits a delegate as a sealed class extending `System.MulticastDelegate`, with its
/// runtime-implemented `.ctor(object, native int)` and `Invoke(params) -> ret`. The
/// runtime supplies both bodies; `new D(method)` is `ldftn`/`ldvirtftn` + `newobj .ctor`, and
/// `d(args)` is `callvirt Invoke`. A `ref`/`out` delegate parameter carries its byref (`&`)
/// through to the `Invoke` signature, so it agrees with the byref target and the call site.
///
/// **A GENERIC DELEGATE IS THIS AND A `GenericParam` RUN, NOT A SECOND KIND OF TYPE.** Its
/// parameters are the DECLARING type's, so `Invoke`'s signature encodes them as `!n` (`VAR`) and
/// never as `!!n` -- which is why the scope entered below is a TYPE scope and why the model gives
/// `Invoke` no type parameters of its own. `.ctor` names only `object` and `native int`, so it is
/// the one signature here that a type parameter cannot reach.
fn emit_delegate(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    namespace: &str,
    declaration: &DelegateDecl,
) -> Result<(), crate::EmitError> {
    let delegate_ty = declared_delegate_symbol(namespace, declaration);
    mint_signature_type(
        binder,
        &binder.canonicalize(&bind_type(&declaration.return_type)),
        image,
        tokens,
    )?;
    for parameter in &declaration.parameters {
        mint_signature_type(
            binder,
            &binder.canonicalize(&bind_type(&parameter.ty)),
            image,
            tokens,
        )?;
    }
    let base = system_base(image, tokens, "MulticastDelegate");
    let enclosing_type = binder
        .model()
        .get_by_symbol(&delegate_ty)
        .and_then(|info| info.enclosing.clone());
    let metadata_namespace = if enclosing_type.is_some() { "" } else { namespace };
    let flags = (DELEGATE_TYPE_FLAGS & !0x0000_0007)
        | type_visibility(&declaration.modifiers, enclosing_type.is_some());
    let delegate_token = image.add_type(
        metadata_namespace,
        &declared_delegate_name(declaration),
        base,
        flags,
    );
    emit_attributes(image, binder, tokens, &delegate_ty, delegate_token, &declaration.attributes);
    let delegate_parameters = type_parameter_names(binder, &delegate_ty);
    variance::emit_variant_parameters(binder, &delegate_ty,
        image,
        tokens,
        delegate_token,
        &delegate_parameters,
        &declared_constraints(binder, &delegate_ty),
    );
    if let Some(enclosing_full) = &enclosing_type {
        if let Some(enclosing_token) = tokens.type_token(&type_symbol_from_dotted(enclosing_full)) {
            image.add_nested_class(delegate_token, enclosing_token);
        }
    }
    let ctor_signature =
        method_signature(true, &[TypeSig::Object, TypeSig::NativeInt], &TypeSig::Void);
    image.add_runtime_method(
        ".ctor",
        &ctor_signature,
        DELEGATE_CTOR_FLAGS,
        &[DELEGATE_CTOR_TARGET.into(), DELEGATE_CTOR_METHOD.into()],
    );
    let return_sig = type_sig(
        tokens,
        &binder.canonicalize(&bind_type(&declaration.return_type)),
    )?;
    let return_sig = bodyless_return_sig(&declaration.return_type, return_sig, image, tokens);
    let parameter_sigs: Vec<TypeSig> = declaration
        .parameters
        .iter()
        .map(|parameter| {
            let base = type_sig(
                tokens,
                &binder.canonicalize(&bind_type(&parameter.ty)),
            )?;
            if parameter.modifier == Some(ParameterModifier::In) {
                return Ok(input_signature(image, tokens, base, ParamPassing::In, DELEGATE_INVOKE_FLAGS));
            }
            Ok(
                if matches!(
                    parameter.modifier,
                    Some(ParameterModifier::Ref | ParameterModifier::Out)
                ) {
                    TypeSig::ByRef(Box::new(base))
                } else {
                    base
                },
            )
        })
        .collect::<Result<_, _>>()?;
    let invoke_signature = method_signature(true, &parameter_sigs, &return_sig);
    let invoke = image.add_runtime_method(
        "Invoke",
        &invoke_signature,
        DELEGATE_INVOKE_FLAGS,
        &parameter_names(&declaration.parameters),
    );
    let return_attributes = declaration
        .attributes
        .iter()
        .filter(|section| section.target.as_deref() == Some("return"));
    reference_delegates::emit_invoke_return(image, binder, tokens, &delegate_ty, invoke, return_attributes);
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        &delegate_ty,
        invoke,
        DeclaredMember::plain("Invoke"),
        &declaration.parameters,
    );
    Ok(())
}

/// A nested enum redeclares the enclosing parameters in order. Each literal
/// names the enum instantiated with those same slots (ECMA-335 3rd ed
/// I.10.7.1, Nested type parameter re-declaration, and II.9.4, Instantiating
/// generic types).
fn emit_enum_parameters(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    ty: &TypeSymbol,
    token: Token,
) -> TypeSig {
    let names = type_parameter_names(binder, ty);
    let definition = TypeSig::ValueType(token);
    if names.is_empty() {
        return definition;
    }
    emit_generic_parameters(image, tokens, token, &names, &declared_constraints(binder, ty));
    TypeSig::GenericInst {
        definition: Box::new(definition),
        arguments: (0..names.len() as u32).map(TypeSig::Var).collect(),
    }
}

/// Emits an enum as a `TypeDef` extending `System.Enum`: a `value__` instance field
/// of the underlying integral type, then one `static literal` field per member
/// carrying its `Constant` value (II.14.3). Member reads fold to integer constants,
/// so these fields exist for reflection -- `typeof`, `Enum.Parse`/`ToString`, and
/// boxing (the box names the enum type). The `TypeDef` token and the Field rows were
/// reserved by the token pre-pass, so later types stay aligned.
fn emit_enum(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    namespace: &str,
    declaration: &EnumDecl,
) -> Result<(), crate::EmitError> {
    let enum_ty = named_symbol(namespace, &declaration.name);
    let enum_token = tokens
        .type_token(&enum_ty)
        .ok_or(crate::EmitError::Unsupported("an enum with no reserved token"))?;
    // Use the type resolved in the enum's declaration scope for both value__
    // and the member constants. The base can name a type through a using
    // directive (ECMA-334 6th ed 18.2, Enum declarations).
    let underlying = TypeSymbol::Special(enum_underlying(binder.model(), &enum_ty));
    let (constant_element, constant_width) = enum_constant_encoding(&underlying)?;

    let base = system_base(image, tokens, "Enum");
    let enclosing = binder
        .model()
        .get_by_symbol(&enum_ty)
        .and_then(|info| info.enclosing.clone());
    let metadata_namespace = if enclosing.is_some() { "" } else { namespace };
    let flags = (ENUM_TYPE_FLAGS & !0x0000_0007)
        | type_visibility(&declaration.modifiers, enclosing.is_some());
    let enum_type_token = image.add_type(metadata_namespace, &declaration.name, base, flags);
    if let Some(enclosing_full) = &enclosing {
        if let Some(enclosing_token) = tokens.type_token(&type_symbol_from_dotted(enclosing_full)) {
            image.add_nested_class(enum_type_token, enclosing_token);
        }
    }
    emit_attributes(image, binder, tokens, &enum_ty, enum_type_token, &declaration.attributes);
    let value_field_sig = field_signature(&type_sig(tokens, &underlying)?);
    image.add_field("value__", &value_field_sig, ENUM_VALUE_FIELD_FLAGS);
    let member_type = emit_enum_parameters(image, binder, tokens, &enum_ty, enum_token);
    let member_field_sig = field_signature(&member_type);
    let values: Vec<i64> = binder
        .model()
        .get_by_symbol(&enum_ty)
        .map(|info| {
            info.fields
                .iter()
                .map(|field| {
                    field
                        .constant
                        .as_ref()
                        .and_then(lamella_binder::literal_int_value)
                        .ok_or(crate::EmitError::Unsupported(
                            "an enum member whose value the compiler did not fold",
                        ))
                })
                .collect::<Result<_, crate::EmitError>>()
        })
        .transpose()?
        .unwrap_or_default();
    for (member, value) in declaration.members.iter().zip(values) {
        let field = image.add_field(&member.name, &member_field_sig, ENUM_MEMBER_FIELD_FLAGS);
        image.add_constant(field, constant_element, &value.to_le_bytes()[..constant_width]);
        emit_attributes(image, binder, tokens, &enum_ty, field, &member.attributes);
    }
    Ok(())
}

/// The `Constant`-table element-type byte and little-endian byte width for an enum's
/// underlying integral type (II.23.1.16). The default is `int`; `long`/`ulong` are
/// the wide forms the runtime tracks for values past `int32`.
fn enum_constant_encoding(underlying: &TypeSymbol) -> Result<(u8, usize), crate::EmitError> {
    let TypeSymbol::Special(special) = underlying else {
        return Err(crate::EmitError::Unsupported(
            "an enum underlying type that is not a primitive",
        ));
    };
    Ok(match special {
        SpecialType::SByte => (element::I1, 1),
        SpecialType::Byte => (element::U1, 1),
        SpecialType::Int16 => (element::I2, 2),
        SpecialType::UInt16 => (element::U2, 2),
        SpecialType::Char => (element::CHAR, 2),
        SpecialType::Int32 => (element::I4, 4),
        SpecialType::UInt32 => (element::U4, 4),
        SpecialType::Int64 => (element::I8, 8),
        SpecialType::UInt64 => (element::U8, 8),
        _ => {
            return Err(crate::EmitError::Unsupported(
                "an enum underlying type that is not integral",
            ));
        }
    })
}

/// Adds `interface` and, transitively, every interface it inherits -- its own base
/// interfaces, and theirs, recursively (13.4.4) -- to `closure`, skipping any already
/// present. A type's declared interface set is the transitive closure of the interfaces
/// named after its `:`, so an implementing class emits an `InterfaceImpl` row (II.22.23)
/// for each: a member reached through an inherited base interface dispatches only when the
/// class itself declares that base interface, not merely the derived one that named it.
/// Depth-first, an interface before the base interfaces it names; order is immaterial as
/// the table is unsorted (II.24.2.6) and read by scan.
fn collect_interface_closure(model: &Model, interface: TypeSymbol, closure: &mut Vec<TypeSymbol>) {
    if closure.contains(&interface) {
        return;
    }
    let bases: Vec<TypeSymbol> = model
        .get_by_symbol(&interface)
        .map(|info| {
            info.bases
                .iter()
                .filter_map(|base| model.resolve_interface_base(base))
                .collect()
        })
        .unwrap_or_default();
    closure.push(interface);
    for base in bases {
        collect_interface_closure(model, base, closure);
    }
}

/// Writes a type header's `InterfaceImpl` rows (II.22.23): the transitive closure of the
/// interfaces named after its `:`, each resolved through the model, so an unqualified
/// `using`-imported interface (`IEnumerator`) is recognized as well as a fully-qualified one.
///
/// One list serves both headers: a class states the interfaces it implements, and an interface
/// the interfaces it derives from, in the same rows by the same rule. The declaring type's type
/// parameters are in scope while the list is minted -- the enclosing chain's first, then the
/// type's own -- so `IEnumerable<T>` in the header of `Bag<T>` is `IEnumerable<!0>`, and each
/// constructed interface is declared through its `TypeSpec`. A partial type calls this from its
/// first part only, because the model already holds every part's bases unioned.
fn emit_interface_impls(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    declaring: &TypeSymbol,
    type_token: Token,
) {
    let interfaces = declared_interface_closure(binder, declaring);
    let mut interface_tokens: Vec<Token> = Vec::new();
    for interface in &interfaces {
        mint_named_type_token(interface, image, tokens);
        if let Some(token) = tokens.instruction_type_token(interface) {
            interface_tokens.push(token);
        }
    }
    for interface in interface_tokens {
        image.add_interface_impl(type_token, interface);
    }
}

fn declared_interface_closure(binder: &Binder, declaring: &TypeSymbol) -> Vec<TypeSymbol> {
    let direct: Vec<TypeSymbol> = binder
        .model()
        .get_by_symbol(declaring)
        .map(|info| {
            info.bases
                .iter()
                .filter_map(|base| binder.model().resolve_interface_base(base))
                .collect()
        })
        .unwrap_or_default();
    let mut interfaces: Vec<TypeSymbol> = Vec::new();
    for interface in direct {
        collect_interface_closure(binder.model(), interface, &mut interfaces);
    }
    interfaces
}

/// The compilation's OWN `TypeDef` for `System.<name>`, when it declares one -- a
/// corlib-style build (no platform references) closes the `extends` chain in-module
/// (II.22.37) instead of referencing the platform assembly.
fn declared_system_type(tokens: &Tokens, name: &str) -> Option<Token> {
    let symbol = named_symbol("System", name);
    tokens
        .type_token(&symbol)
        .filter(|token| token.table() == TYPE_DEF)
}

/// The base token for a `System.<name>` root (`ValueType`, `Enum`, `MulticastDelegate`):
/// the compilation's own `TypeDef` when declared here, else a `TypeRef` into the
/// referenced platform assembly.
fn system_base(image: &mut ImageBuilder, tokens: &Tokens, name: &str) -> Token {
    declared_system_type(tokens, name).unwrap_or_else(|| image.type_ref("System", name))
}

/// The `.ctor` a constructor chains to when the class declares no base: the declared
/// `System.Object`'s own constructor in a corlib-style build, else the platform
/// `Object::.ctor` member reference.
fn object_base_ctor(image: &mut ImageBuilder, tokens: &Tokens) -> Token {
    tokens
        .method(&named_symbol("System", "Object"), ".ctor", &[])
        .unwrap_or_else(|| image.object_ctor())
}

/// The parameterless `.ctor` of a class's declared base, for the implicit base call of a
/// synthesized default constructor (and of an explicit constructor with no `: base(...)` chain).
/// A base declared in THIS assembly has its constructor registered by the token pre-pass; a base
/// in a REFERENCED assembly does not, so mint a `MemberRef` to it -- mirroring how the `extends`
/// clause resolves the base type, which is [`base_type_token`] and its three shapes.
/// Falling back to `Object::.ctor` here (the previous behaviour) silently skips the base's own
/// construction -- its field initializers and constructor body never run.
fn base_class_ctor(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    base_class: &TypeSymbol,
) -> Token {
    if matches!(base_class, TypeSymbol::Instantiation { .. }) {
        if let Some(parent) = base_type_token(base_class, image, tokens) {
            return image.member_ref(parent, ".ctor", &method_signature(true, &[], &TypeSig::Void));
        }
    } else if let Some(token) = tokens.method(base_class, ".ctor", &[]) {
        return token;
    } else if let Some((namespace, name)) = split_type_name(base_class) {
        let parent = scoped_type_ref(image, tokens, &namespace, &name);
        return image.member_ref(parent, ".ctor", &method_signature(true, &[], &TypeSig::Void));
    }
    object_base_ctor(image, tokens)
}

/// The token naming a BASE TYPE in a type header -- the `extends` slot (II.22.37, a `TypeDefOrRef`)
/// and the parent of the base constructor a derived type chains to.
///
/// **THREE SHAPES, AND A NAME-BASED LOOKUP ANSWERS FOR ONLY TWO.** This module's `TypeDef` for a
/// sibling base, a `TypeRef` for one in a referenced assembly, and -- the shape that had no arm at
/// either position -- a `TypeSpec` for a CONSTRUCTED generic base, `class D : B<int>`. Without it
/// `split_type_name` returned `None` for the instantiation, the `extends` slot took its
/// The token used in the Extends column for a class's bound base type.
fn base_type_token(
    ty: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    if matches!(ty, TypeSymbol::Instantiation { .. }) {
        return mint_composite_type_spec(ty, image, tokens);
    }
    tokens
        .type_token(ty)
        .or_else(|| split_type_name(ty).map(|(namespace, name)| scoped_type_ref(image, tokens, &namespace, &name)))
}

/// Resolves the implicit base call through the binder, which selects the base constructor for
/// the language version and supplies its arguments and declaring instantiation.
/// An unmodeled base uses the caller's parameterless fallback; a failed resolution is an error.
fn implicit_base_chain(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    span: Span,
) -> Result<Option<(Token, Vec<BoundExpr>, Vec<BoundExpr>)>, crate::EmitError> {
    let Some(base) = binder.model().get_by_symbol(enclosing).and_then(|info| info.base.clone()) else {
        return Ok(None);
    };
    let Some(info) = binder.model().get_by_symbol(&base) else {
        return Ok(None);
    };
    if info.constructors.is_empty() && !info.hidden_constructors {
        return Ok(None);
    }
    let initializer = ConstructorInitializer {
        kind: ConstructorInitializerKind::Base,
        arguments: Vec::new(),
        span,
        call_span: span,
    };
    let (method, arguments, spilled) = binder
        .bind_constructor_chain(enclosing, &[], &initializer)
        .ok_or(crate::EmitError::Unsupported(
            "an implicit base constructor call that did not resolve",
        ))?;
    let ctor = constructor_chain_token(image, tokens, &method)
        .ok_or(crate::EmitError::Unsupported(
            "a resolved implicit base constructor has no method token",
        ))?;
    Ok(Some((ctor, arguments, spilled)))
}

/// Finds or creates a constructor reference in the derived type's parameter scope. The scope
/// determines the positions in a generic base's TypeSpec and is restored before another body binds.
fn constructor_chain_token(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    method: &lamella_binder::MethodReference,
) -> Option<Token> {
    // A this(...) initializer names the enclosing declaration. The call needs
    // the instance type, including any outer type arguments (ECMA-334 4th ed
    // 25.1.2, The instance type). A generic base already has its arguments.
    let own;
    let method = if matches!(method.declaring_type, TypeSymbol::Named(_))
        && let instance @ TypeSymbol::Instantiation { .. } =
            self_type_symbol(tokens, &method.declaring_type)
    {
        let (type_parameters, ctor) =
            tokens.constant_model.open_member(&instance, ".ctor", &method.parameters)?;
        own = lamella_binder::MethodReference {
            declaring_type: instance,
            declaring_instantiation: Some(Box::new(lamella_binder::TypeInstantiation {
                type_parameters,
                parameters: ctor.parameters,
                return_type: ctor.return_type,
                return_required_modifiers: ctor.return_required_modifiers,
            })),
            ..method.clone()
        };
        &own
    } else {
        method
    };
    let key = if method.is_vararg {
        crate::expr::vararg_lookup_params(&method.parameters, &[])
    } else {
        crate::expr::reference_lookup_params(method)
    };
    tokens.method(&method.declaring_type, ".ctor", &key).or_else(|| {
        mint_reference(method, image, tokens);
        tokens.method(&method.declaring_type, ".ctor", &key)
    })
}

/// Emits one type, with its own type parameters IN SCOPE for the whole emission.
///
/// **THE EMITTER RE-BINDS EVERY METHOD BODY, AND IT WAS DOING SO IN A DIFFERENT SCOPE FROM THE
/// DIAGNOSTIC PASS.** `lamella_binder::program::bind_type_bodies` wraps body binding in
/// `enter_type_parameters`, so `T` resolves there and no diagnostic is produced; this stage binds
/// the same bodies again through `Binder::bind_method` and had never entered that scope, so `T`
/// resolved to the ERROR type here and only here.
///
/// **THE TWO HALVES FAILED IN DIFFERENT PHASES, WHICH IS WHY IT LOOKED LIKE AN EMIT BUG.** A local
/// `T x;` inside `class Box<T>` bound clean and then failed with *"the error type has no
/// signature"* -- and an emit-time diagnostic reaches no one, so nothing said `T` had gone
/// unresolved. Measured: a program with BOTH `Nope y;` and `T x;` reports CS0246 for `Nope` alone,
/// which is what proves `T` resolves in the binder and not here.
///
/// **THE WRAPPER EXISTS SO THE SCOPE ALWAYS CLOSES.** The body has `?` early returns, and
/// `unshadow` with nothing displaced REMOVES the name -- so a leaked scope would delete a real type
/// called `T` for the rest of the compilation. Same shape, and same reason, as the binder's own
/// `bind_type_bodies` / `bind_type_bodies_inner` split.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn emit_type(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    object: Token,
    tokens: &mut Tokens,
    entry_point: &mut Option<Token>,
    namespace: &str,
    declaration: &TypeDecl,
    debug: Option<&DebugContext>,
    continuation: Option<Token>,
    later: &[PartialPart<'_>],
    partials: &PartialIndex<'_>,
) -> Result<(), crate::EmitError> {
    let declaring = declared_type_symbol(namespace, declaration);
    let entered = binder.enter_type_signature(&declaring);
    let outer = binder.replace_current_type(Some(declaring.clone()));
    let emitted = emit_type_inner(
        image,
        binder,
        object,
        tokens,
        entry_point,
        namespace,
        declaration,
        debug,
        continuation,
        later,
        partials,
    ).and_then(|()| {
        // The first part owns the complete list of parts. Emit their type
        // parameter attributes here in declaration order, with each part's
        // own imports (ECMA-334 4th ed 24.2, Attribute specification).
        if continuation.is_some() {
            return Ok(());
        }
        emit_declared_type_parameter_attributes(
            image, binder, tokens, &declaring, &declaration.type_parameters, true,
        )?;
        for part in later {
            let parameters = &part.declaration.type_parameters;
            if parameters.iter().all(|p| p.attributes.is_empty()) {
                continue;
            }
            let scope = enter_part(binder, part);
            let result = emit_declared_type_parameter_attributes(
                image, binder, tokens, &declaring, parameters, false,
            );
            leave_part(binder, scope);
            result?;
        }
        Ok(())
    });
    binder.replace_current_type(outer);
    binder.exit_type_parameters(entered);
    emitted
}

/// Emits one type: its `TypeDef` row and every row its members own.
///
/// **`continuation` IS WHAT MAKES SEVERAL DECLARATIONS ONE TYPE.** For the FIRST part of a partial
/// type it is `None` and this writes the `TypeDef`, its generic parameters, its `NestedClass` row
/// and its attributes; for a LATER part it carries the token that row already has, and only the
/// part's MEMBERS are emitted -- into the ranges the first part opened. `later` is the remaining
/// parts, which this emits immediately after its own members, each under its own file's context,
/// because a row written between them would end the type's range (II.22.37).
#[allow(clippy::too_many_arguments)]
/// Records each member's ORDINAL within `declaration` -- its position in a running count over the
/// type's members in SOURCE order, which csc names a synthesized closure member after
/// (`<M>b__N_M`, `<>9__N_M`).
///
///
/// ```text
///     field, per declarator            1     `static int a, b;` advances the count by two
///     const field                      1
///     method / operator / destructor   1
///     constructor                      1
///     nested type                      1
///     property, accessors written      1 + one per accessor
///     property, auto                   1 + one per accessor + one for the backing field
///     indexer                          1 + one per accessor
///     event, either spelling           3     -- and NOT four: a field-like event's backing
///                                               field does not count, though a property's does
/// ```
///
/// The ordinal decides a NAME and nothing else -- no token, no signature, no behavior. A member
/// kind whose contribution is ever wrong here misnames a closure member and changes nothing a
/// program can observe; `emit_closure_types` refuses a COLLISION, which is the only way an
/// ordinal could do harm.
fn record_member_ordinals(
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
    later: &[PartialPart<'_>],
) {
    let mut ordinal = record_part_ordinals(binder, tokens, enclosing, declaration, 0);
    for part in later {
        let scope = enter_part(binder, part);
        ordinal = record_part_ordinals(binder, tokens, enclosing, part.declaration, ordinal);
        leave_part(binder, scope);
    }
    let declares_constructor = |is_static: bool| {
        declaration
            .members
            .iter()
            .chain(later.iter().flat_map(|part| part.declaration.members.iter()))
            .any(|member| {
                matches!(member, Member::Constructor { modifiers, .. }
                    if modifiers.contains(&Modifier::Static) == is_static)
            })
    };
    if !declares_constructor(false) {
        ordinal += 1;
    }
    if !declares_constructor(true) {
        tokens.insert_member_ordinal(enclosing, ".cctor", &[], ordinal);
    }
}

fn record_part_ordinals(
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
    mut ordinal: usize,
) -> usize {
    let is_interface = matches!(declaration.kind, TypeKind::Interface);
    for member in &declaration.members {
        match member {
            Member::Field { declarators, .. } => ordinal += declarators.len(),
            _ if partial_methods::is_definition(member) => {}
            Member::Method {
                name,
                parameters,
                type_parameters,
                constraints,
                explicit_interface,
                ..
            } => {
                let entered = binder.enter_type_parameters(type_parameters, constraints);
                let params = ordinal_params(binder, parameters);
                binder.exit_type_parameters(entered);
                let name = match explicit_interface {
                    Some(interface) => explicit_interface_member_name(interface, name),
                    None => alloc::string::String::from(&**name),
                };
                tokens.insert_member_ordinal(enclosing, &name, &params, ordinal);
                ordinal += 1;
            }
            Member::Constructor {
                modifiers,
                parameters,
                ..
            } => {
                let params = ordinal_params(binder, parameters);
                let name = if modifiers.contains(&Modifier::Static) {
                    ".cctor"
                } else {
                    ".ctor"
                };
                tokens.insert_member_ordinal(enclosing, name, &params, ordinal);
                ordinal += 1;
            }
            Member::Property {
                modifiers,
                name,
                getter,
                setter,
                explicit_interface,
                ..
            } => {
                if is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), is_interface) {
                    ordinal += 1;
                }
                ordinal += 1;
                for (prefix, present) in [("get_", getter.is_some()), ("set_", setter.is_some())] {
                    if present {
                        let key = explicit_accessor_name(
                            explicit_interface.as_ref(),
                            &accessor_name(prefix, name),
                        );
                        tokens.insert_member_ordinal(enclosing, &key, &[], ordinal);
                        ordinal += 1;
                    }
                }
            }
            Member::Indexer {
                parameters,
                getter,
                setter,
                explicit_interface,
                attributes,
                ..
            } => {
                let property_name = indexer_name(attributes);
                let params = ordinal_params(binder, parameters);
                ordinal += 1;
                if getter.is_some() {
                    let key = explicit_accessor_name(
                        explicit_interface.as_ref(),
                        &accessor_name("get_", &property_name),
                    );
                    tokens.insert_member_ordinal(enclosing, &key, &params, ordinal);
                    ordinal += 1;
                }
                if setter.is_some() {
                    ordinal += 1;
                }
            }
            Member::EventField { declarators, .. } => {
                for declarator in declarators {
                    ordinal += 1;
                    for prefix in ["add_", "remove_"] {
                        tokens.insert_member_ordinal(
                            enclosing,
                            &format!("{prefix}{}", declarator.name),
                            &[],
                            ordinal,
                        );
                        ordinal += 1;
                    }
                }
            }
            Member::Event { name, .. } => {
                ordinal += 1;
                for prefix in ["add_", "remove_"] {
                    tokens.insert_member_ordinal(
                        enclosing,
                        &format!("{prefix}{name}"),
                        &[],
                        ordinal,
                    );
                    ordinal += 1;
                }
            }
            Member::Operator { .. }
            | Member::ConversionOperator { .. }
            | Member::Destructor { .. }
            | Member::NestedType(_) => ordinal += 1,
            Member::Error => {}
        }
    }
    ordinal
}

// The body keeps the passing mode separate. A method key includes it.
// Both need the same receiver type that the binder used for the call.
fn parameter_value_type(binder: &Binder, parameter: &Parameter) -> TypeSymbol {
    binder.canonicalize_parameter_type(&bind_type(&parameter.ty), parameter.receiver.is_some())
}

fn declared_parameter_symbol(binder: &Binder, parameter: &Parameter) -> TypeSymbol {
    binder.canonicalize_parameter_type(&parameter_symbol(parameter), parameter.receiver.is_some())
}

/// A member's parameter symbols, bound the way emission binds them, for an ordinal key.
fn ordinal_params(binder: &mut Binder, parameters: &[Parameter]) -> Vec<TypeSymbol> {
    parameters.iter().map(|parameter| parameter_value_type(binder, parameter)).collect()
}

fn emit_type_inner(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    object: Token,
    tokens: &mut Tokens,
    entry_point: &mut Option<Token>,
    namespace: &str,
    declaration: &TypeDecl,
    debug: Option<&DebugContext>,
    continuation: Option<Token>,
    later: &[PartialPart<'_>],
    partials: &PartialIndex<'_>,
) -> Result<(), crate::EmitError> {
    let is_struct = declaration.kind == TypeKind::Struct;
    let enclosing = declared_type_symbol(namespace, declaration);
    let own_parameters = type_parameter_names(binder, &enclosing);
    for index in 0..own_parameters.len() as u32 {
        if tokens.var_spec(index).is_none() {
            let spec = image.type_spec(&type_signature(&TypeSig::Var(index)));
            tokens.insert_var_spec(index, spec);
        }
    }
    if continuation.is_none() {
        record_member_ordinals(binder, tokens, &enclosing, declaration, later);
    }
    if matches!(declaration.kind, TypeKind::Interface) {
        mint_member_signature_types(
            binder,
            &declaration.members,
            image,
            tokens,
        )?;
        let interface_token =
            emit_interface(image, binder, tokens, namespace, declaration, continuation)?;
        for part in later {
            let part_scope = enter_part(binder, part);
            let emitted = emit_type(
                image,
                binder,
                object,
                tokens,
                entry_point,
                namespace,
                part.declaration,
                part.debug,
                Some(interface_token),
                &[],
                partials,
            );
            leave_part(binder, part_scope);
            emitted?;
        }
        return Ok(());
    }
    let (base_class, nested_in): (Option<TypeSymbol>, Option<Box<str>>) = {
        let info = binder.model().get_by_symbol(&enclosing);
        let (base, enclosing_of) = match &info {
            Some(info) => (info.base.clone(), info.enclosing.clone()),
            None => (None, None),
        };
        (if is_struct { None } else { base }, enclosing_of)
    };
    let is_system_object = namespace == "System" && &*declaration.name == "Object";
    let type_token = match continuation {
        Some(token) => {
            emit_attributes(image, binder, tokens, &enclosing, token, &declaration.attributes);
            token
        }
        None => {
        let (base, flags) = if is_struct {
            (system_base(image, tokens, "ValueType"), PUBLIC_STRUCT)
        } else if is_system_object {
            (Token::new(TYPE_DEF, 0), PUBLIC_CLASS)
        } else {
            let base_token = base_class
                .as_ref()
                .and_then(|symbol| base_type_token(symbol, image, tokens))
                .unwrap_or(object);
            (base_token, PUBLIC_CLASS)
        };
        let merged = merged_modifiers(declaration, later);
        let modifiers = merged.as_slice();
        let metadata_namespace = if nested_in.is_some() { "" } else { namespace };
        let mut flags = (flags & !0x0000_0007) | type_visibility(modifiers, nested_in.is_some());
        if modifiers.contains(&Modifier::Abstract) {
            flags |= TYPE_ABSTRACT;
        }
        if modifiers.contains(&Modifier::Sealed) {
            flags |= TYPE_SEALED;
        }
        if modifiers.contains(&Modifier::Static) {
            flags |= TYPE_ABSTRACT | TYPE_SEALED;
        }
        let declares_static_constructor = core::iter::once(declaration)
            .chain(later.iter().map(|part| part.declaration))
            .flat_map(|part| part.members.iter())
            .any(|member| {
                matches!(
                    member,
                    Member::Constructor { modifiers, .. } if modifiers.contains(&Modifier::Static)
                )
            });
        if !declares_static_constructor {
            flags |= TYPE_BEFORE_FIELD_INIT;
        }
        let struct_layout = binder.with_type_header_access(&enclosing, |binder| {
            interop::struct_layout(binder, &enclosing, &declaration.attributes)
        });
        if let Some(layout) = &struct_layout {
            flags = (flags & !(interop::LAYOUT_MASK | interop::STRING_FORMAT_MASK)) | layout.type_flags;
        }
        let type_token = image.add_type(metadata_namespace, &declared_type_name(declaration), base, flags);
        if let Some((pack, size)) = struct_layout.and_then(|layout| layout.class_layout) {
            image.add_class_layout(type_token, pack, size);
        }
        emit_generic_parameters(
            image,
            tokens,
            type_token,
            &own_parameters,
            &declared_constraints(binder, &enclosing),
        );
        if let Some(enclosing_full) = &nested_in {
            if let Some(enclosing_token) = tokens.type_token(&type_symbol_from_dotted(enclosing_full)) {
                image.add_nested_class(type_token, enclosing_token);
            }
        }
        let user_attributes =
            interop::without_pseudo_custom(&declaration.attributes, interop::is_pseudo_custom_type_attribute);
        emit_attributes(image, binder, tokens, &enclosing, type_token, &user_attributes);
        if declaration.from_top_level_statements && later.is_empty() {
            emit_compiler_generated_marker(image, tokens, type_token);
        }
        type_token
        }
    };
    mint_member_signature_types(
        binder,
        &declaration.members,
        image,
        tokens,
    )?;
    if continuation.is_none() {
        emit_interface_impls(image, binder, tokens, &enclosing, type_token);
    }
    for member in &declaration.members {
        if let Member::Field {
            modifiers,
            ty,
            declarators,
            attributes,
            ..
        } = member
        {
            emit_field(image, binder, tokens, &enclosing, modifiers, ty, declarators)?;
            let field_offset = interop::field_offset(binder, &enclosing, attributes);
            let marshal = interop::marshal_spec(binder, &enclosing, attributes);
            let user_attributes =
                interop::without_pseudo_custom(attributes, interop::is_pseudo_custom_field_attribute);
            for declarator in declarators {
                if let Some(field_token) = tokens.field(&enclosing, &declarator.name) {
                    if let Some(offset) = field_offset {
                        image.add_field_layout(field_token, offset);
                    }
                    if let Some(spec) = &marshal {
                        image.add_field_marshal(field_token, &spec.encode());
                    }
                    emit_attributes(image, binder, tokens, &enclosing, field_token, &user_attributes);
                    if modifiers.contains(&Modifier::Required) {
                        emit_required_member_marker(image, tokens, field_token);
                    }
                }
            }
        }
        if let Member::Property {
            modifiers,
            ty,
            name,
            getter,
            setter,
            explicit_interface,
            ..
        } = member
        {
            if is_auto_property(
                modifiers,
                getter.as_ref(),
                setter.as_ref(),
                declaration.kind == TypeKind::Interface,
            ) {
                let field_ty = binder.canonicalize(&bind_type(ty));
                let signature = field_signature(&type_sig(tokens, &field_ty)?);
                let flags = FIELD_PRIVATE
                    | if modifiers.contains(&Modifier::Static) {
                        FIELD_STATIC
                    } else {
                        0
                    }
                    | if setter.is_none()
                        || setter.as_ref().is_some_and(|accessor| accessor.is_init)
                    {
                        FIELD_INITONLY
                    } else {
                        0
                    };
                let field = image.add_field(
                    &auto_property_backing_field_name(explicit_interface.as_ref(), name),
                    &signature,
                    flags,
                );
                emit_compiler_generated_marker(image, tokens, field);
                emit_debugger_browsable_never(image, tokens, field);
            }
        }
        if let Member::EventField {
            modifiers,
            ty,
            declarators,
            attributes,
            ..
        } = member
        {
            if event_has_backing_field(modifiers, declaration.kind == TypeKind::Interface) {
                let signature =
                    field_signature(&type_sig(tokens, &binder.canonicalize(&bind_type(ty)))?);
                let flags = FIELD_PRIVATE
                    | if modifiers.contains(&Modifier::Static) {
                        FIELD_STATIC
                    } else {
                        0
                    };
                for declarator in declarators {
                    let field = image.add_field(&declarator.name, &signature, flags);
                    emit_attributes(
                        image, binder, tokens, &enclosing, field,
                        attributes.iter().filter(|section| section.target.as_deref() == Some("field")),
                    );
                }
            }
        }
    }
    let type_parts = every_part(partials, namespace, declaration);
    if !is_struct
        && continuation.is_none()
        && !any_part_declares_instance_constructor(declaration, later)
        && !any_part_is_static(declaration, later)
    {
        let base_ctor = if is_system_object {
            None
        } else if let Some(symbol) = base_class.as_ref() {
            Some(base_class_ctor(image, tokens, symbol))
        } else {
            Some(object_base_ctor(image, tokens))
        };
        let body = Stmt::new(StmtKind::Block(Vec::new()), declaration.span);
        let implicit_accessibility = if merged_modifiers(declaration, later)
            .contains(&Modifier::Abstract)
        {
            [Modifier::Protected]
        } else {
            [Modifier::Public]
        };
        let token = emit_constructor(
            image,
            binder,
            &enclosing,
            tokens,
            declaration,
            &implicit_accessibility,
            &[],
            false,
            None,
            &body,
            base_ctor,
            None,
            debug,
            type_parts,
        )?;
        if binder.has_required_members_in_chain(&enclosing) {
            emit_required_members_constructor_guard(image, tokens, token);
        }
    }
    if emits_static_constructor(declaration, type_parts) {
        if let Some(Member::Constructor { body: None, attributes, .. }) = static_constructor(declaration) {
            let token = emit_bodyless_special_member(
                image, binder, tokens, &enclosing, ".cctor",
                &TypeSymbol::Special(SpecialType::Void), &[], false, CCTOR_FLAGS,
            )?;
            emit_attributes(image, binder, tokens, &enclosing, token, attributes);
        } else {
            let (mut statements, mut contexts) = initializers_of_every_part(
                binder,
                declaration,
                type_parts,
                debug,
                |binder, part| static_field_initializer_statements(binder, &enclosing, part),
            );
            match type_parts {
                Some(parts) => {
                    for part in parts {
                        if let Some(static_body) = static_constructor_body(part.declaration) {
                            let group = alloc::vec![static_body.clone()];
                            append_part_statements(binder, &mut statements, &mut contexts, declaration, debug, part, group);
                        }
                    }
                }
                None => {
                    if let Some(static_body) = static_constructor_body(declaration) {
                        statements.push(static_body.clone());
                    }
                }
            }
            let body = Stmt::new(StmtKind::Block(statements), declaration.span);
            if !contexts.is_empty() {
                binder.set_next_method_statement_contexts(contexts);
            }
            emit_method_body(
                image,
                binder,
                tokens,
                &enclosing,
                &[],
                &[],
                ".cctor",
                &TypeSymbol::Special(SpecialType::Void),
                &[],
                &[],
                &body,
                true,
                false,
                false,
                CCTOR_FLAGS,
                None,
                debug,
            )?;
        }
    }
    for member in &declaration.members {
        match member {
            m if async_entry::is_wrapper(declaration, m) => *entry_point = Some(async_entry::emit(image, binder, &enclosing, tokens, m, debug)?),
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                constraints,
                parameters,
                is_vararg,
                body: Some(body),
                explicit_interface,
                attributes,
                ..
            } => {
                let definition = partial_methods::prepare(binder, tokens, partials, namespace, declaration, member, attributes)?;
                let async_entry_point = declaration.from_top_level_statements
                    && &**name == TOP_LEVEL_ASYNC_ENTRY_POINT;
                let token = emit_one_method(
                    image,
                    binder,
                    &enclosing,
                    tokens,
                    modifiers,
                    name,
                    return_type,
                    type_parameters,
                    constraints,
                    parameters,
                    *is_vararg,
                    body,
                    explicit_interface.as_ref(),
                    if async_entry_point { SPECIAL_NAME } else { 0 },
                    debug,
                )?;
                partial_methods::finish(image, binder, tokens, &enclosing, token, attributes, definition)?;
                records::emit_record_method_markers(image, binder, tokens, &enclosing, declaration, member, token)?;
                if async_entry_point {
                    emit_debugger_step_through(image, tokens, token);
                }
                if declaration.from_top_level_statements
                    && (async_entry_point
                        || (&**name == TOP_LEVEL_ENTRY_POINT
                            && !modifiers.contains(&Modifier::Async)))
                {
                    tokens.top_level_entry_point = Some(token);
                }
                if entry_point.is_none() && is_entry_point(binder, &enclosing, &own_parameters, member)
                {
                    *entry_point = Some(token);
                }
            }
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                parameters,
                body: None,
                attributes,
                ..
            } if find_dll_import(name, attributes).is_some() => {
                let token = emit_pinvoke_method(
                    image, binder, tokens, &enclosing, modifiers, name, return_type, parameters,
                    attributes,
                )?;
                if entry_point.is_none() && is_entry_point(binder, &enclosing, &own_parameters, member) {
                    *entry_point = Some(token);
                }
            }
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                constraints,
                parameters,
                body: None,
                attributes,
                ..
            } if modifiers.contains(&Modifier::Extern) || modifiers.contains(&Modifier::Abstract) => {
                let visibility = member_visibility(modifiers);
                let mut flags = visibility | slot_flags(modifiers, visibility) | METHOD_HIDEBYSIG;
                if modifiers.contains(&Modifier::Static) {
                    flags |= METHOD_STATIC;
                }
                let token = emit_bodyless_method(
                    image, binder, tokens, &enclosing, flags, name, return_type,
                    type_parameters, constraints, parameters, &[],
                )?;
                emit_attributes(image, binder, tokens, &enclosing, token, attributes);
                records::emit_record_method_markers(image, binder, tokens, &enclosing, declaration, member, token)?;
                if entry_point.is_none() && is_entry_point(binder, &enclosing, &own_parameters, member) {
                    *entry_point = Some(token);
                }
            }
            Member::Operator {
                modifiers,
                return_type,
                operator,
                parameters,
                body,
                attributes,
                ..
            } => {
                let token = if let Some(body) = body {
                    emit_one_method(
                        image,
                        binder,
                        &enclosing,
                        tokens,
                        modifiers,
                        operator.method_name(parameters.len()),
                        return_type,
                        &[],
                        &[],
                        parameters,
                        false,
                        body,
                        None,
                        SPECIAL_NAME,
                        debug,
                    )?
                } else {
                    emit_bodyless_special_member(
                        image, binder, tokens, &enclosing, operator.method_name(parameters.len()),
                        &bind_type(return_type), parameters, false,
                        member_visibility(modifiers) | METHOD_STATIC | METHOD_HIDEBYSIG | SPECIAL_NAME,
                    )?
                };
                emit_attributes(image, binder, tokens, &enclosing, token, attributes);
                records::emit_record_markers(image, tokens, &enclosing, declaration, member, token);
            }
            Member::ConversionOperator {
                modifiers,
                direction,
                target,
                parameters,
                body,
                attributes,
                ..
            } => {
                let token = if let Some(body) = body {
                    emit_one_method(
                        image,
                        binder,
                        &enclosing,
                        tokens,
                        modifiers,
                        direction.method_name(),
                        target,
                        &[],
                        &[],
                        parameters,
                        false,
                        body,
                        None,
                        SPECIAL_NAME,
                        debug,
                    )?
                } else {
                    emit_bodyless_special_member(
                        image, binder, tokens, &enclosing, direction.method_name(),
                        &bind_type(target), parameters, false,
                        member_visibility(modifiers) | METHOD_STATIC | METHOD_HIDEBYSIG | SPECIAL_NAME,
                    )?
                };
                emit_attributes(image, binder, tokens, &enclosing, token, attributes);
            }
            Member::Constructor {
                modifiers,
                parameters,
                is_vararg,
                initializer,
                body,
                header_span,
                attributes,
                ..
            } if !is_static_constructor(modifiers) => {
                let Some(body) = body else {
                    let token = emit_bodyless_special_member(
                        image, binder, tokens, &enclosing, ".ctor",
                        &TypeSymbol::Special(SpecialType::Void), parameters, *is_vararg,
                        member_visibility(modifiers) | METHOD_HIDEBYSIG | SPECIAL_NAME | 0x1000,
                    )?;
                    emit_attributes(image, binder, tokens, &enclosing, token, attributes);
                    continue;
                };
                let base_ctor = if is_struct || is_system_object || initializer.is_some() {
                    None
                } else if let Some(symbol) = base_class.as_ref() {
                    Some(base_class_ctor(image, tokens, symbol))
                } else {
                    Some(object_base_ctor(image, tokens))
                };
                let token = emit_constructor(
                    image,
                    binder,
                    &enclosing,
                    tokens,
                    declaration,
                    modifiers,
                    parameters,
                    *is_vararg,
                    initializer.as_ref(),
                    body,
                    base_ctor,
                    Some(*header_span),
                    debug,
                    type_parts,
                )?;
                emit_attributes(image, binder, tokens, &enclosing, token, attributes);
                records::emit_record_markers(image, tokens, &enclosing, declaration, member, token);
                if !sets_required_members(attributes)
                    && binder.has_required_members_in_chain(&enclosing)
                {
                    emit_required_members_constructor_guard(image, tokens, token);
                }
            }
            Member::Destructor {
                body, attributes, ..
            } => {
                let token = emit_destructor(
                    image,
                    binder,
                    &enclosing,
                    tokens,
                    base_class.as_ref(),
                    body.as_ref(),
                    debug,
                )?;
                emit_attributes(image, binder, tokens, &enclosing, token, attributes);
            }
            _ => {}
        }
    }
    let mut first_property = None;
    for member in &declaration.members {
        if let Member::Property {
            modifiers,
            ty,
            name,
            getter,
            setter,
            explicit_interface,
            attributes,
            ..
        } = member
        {
            let property = emit_property(
                image,
                binder,
                tokens,
                &enclosing,
                modifiers,
                ty,
                name,
                getter.as_ref(),
                setter.as_ref(),
                explicit_interface.as_ref(),
                debug,
            )?;
            emit_attributes(image, binder, tokens, &enclosing, property, attributes);
            records::emit_record_markers(image, tokens, &enclosing, declaration, member, property);
            if modifiers.contains(&Modifier::Required) {
                emit_required_member_marker(image, tokens, property);
            }
            first_property.get_or_insert(property);
        }
        if let Member::Indexer {
            modifiers,
            ty,
            parameters,
            getter,
            setter,
            explicit_interface,
            attributes,
            ..
        } = member
        {
            let property = emit_indexer(
                image,
                binder,
                tokens,
                &enclosing,
                &indexer_name(attributes),
                modifiers,
                ty,
                parameters,
                getter.as_ref(),
                setter.as_ref(),
                explicit_interface.as_ref(),
                debug,
            )?;
            emit_indexer_attributes(image, binder, tokens, &enclosing, property, attributes);
            first_property.get_or_insert(property);
        }
    }
    if let Some(first) = first_property {
        image.add_property_map(type_token, first);
    }
    emit_default_member_attribute(image, tokens, type_token, &declaration.members);
    if declares_required_member(declaration) {
        emit_required_member_marker(image, tokens, type_token);
    }
    if matches!(declaration.kind, TypeKind::Struct) {
        if declaration.modifiers.contains(&Modifier::Ref) {
            let obsolete = !declares_attribute(&declaration.attributes, "Obsolete");
            tokens.pending_by_ref_like.push((type_token, obsolete));
        }
        if declaration.modifiers.contains(&Modifier::Readonly) {
            attach_is_readonly(tokens, type_token);
        }
    }
    let mut first_event = None;
    for member in &declaration.members {
        if let Member::EventField {
            modifiers,
            ty,
            declarators,
            attributes,
            ..
        } = member
        {
            let event_ty = binder.canonicalize(&bind_type(ty));
            for declarator in declarators {
                let event = emit_event(
                    image,
                    binder,
                    tokens,
                    &enclosing,
                    &declarator.name,
                    &event_ty,
                    modifiers,
                    attributes,
                    debug,
                )?;
                first_event.get_or_insert(event);
            }
        }
        if let Member::Event {
            modifiers,
            ty,
            name,
            adder,
            remover,
            explicit_interface,
            attributes,
            ..
        } = member
        {
            let event_ty = binder.canonicalize(&bind_type(ty));
            let event = emit_custom_event(
                image,
                binder,
                tokens,
                &enclosing,
                name,
                &event_ty,
                adder.as_ref(),
                remover.as_ref(),
                explicit_interface.as_ref(),
                modifiers,
                debug,
            )?;
            emit_attributes(image, binder, tokens, &enclosing, event, attributes);
            first_event.get_or_insert(event);
        }
    }
    if let Some(first) = first_event {
        image.add_event_map(type_token, first);
    }
    for part in later {
        let part_scope = enter_part(binder, part);
        let emitted = emit_type(
            image,
            binder,
            object,
            tokens,
            entry_point,
            namespace,
            part.declaration,
            part.debug,
            Some(type_token),
            &[],
            partials,
        );
        leave_part(binder, part_scope);
        emitted?;
    }
    if continuation.is_none() {
        emit_instance_lambda_rows(image, binder, tokens, &enclosing)?;
        emit_inherited_interface_forwarders(image, binder, tokens, &enclosing)?;
    }
    Ok(())
}

/// Adds a `MethodDef` row for each closure method that lives on `enclosing` itself -- a
/// `this`-capturing lambda, and a local function lowered to a method of the enclosing type -- and
/// hands the site to the global drain to have its bytes landed.
///
/// **THE ROW NOW, THE BODY LATER, AND BOTH HALVES ARE FORCED.** The row has to be here because a
/// type's method rows are contiguous and this type's run ends with this call. The body cannot be
/// here because it may name a `<>c` member, and no closure type exists until every source type has
/// been emitted -- which is the same reason the enclosing method's own body is deferred.
///
fn emit_instance_lambda_rows(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
) -> Result<(), crate::EmitError> {
    let mut mine = Vec::new();
    let mut rest = Vec::new();
    for (ty, site) in core::mem::take(&mut tokens.pending_instance_rows) {
        if &ty == enclosing {
            mine.push(site);
        } else {
            rest.push((ty, site));
        }
    }
    tokens.pending_instance_rows = rest;
    if mine.is_empty() {
        return Ok(());
    }
    for site in mine {
        mint_closure_signature_types(image, binder, tokens, &site)?;
        let signature = closure_method_signature(tokens, &site)?;
        let token = image.add_method_deferred_body(
            &site.method_name,
            &signature,
            closure_method_flags(&site),
            IL_MANAGED,
            &closure_parameter_rows(&site),
        );
        let parameters = site.signature_parameters();
        tokens.insert_method(enclosing, &site.method_name, &parameters, token);
        tokens.record_instance_row(enclosing, &site.method_name, &parameters);
        emit_compiler_generated_marker(image, tokens, token);
        emit_local_function_parameter_metadata(image, binder, tokens, token, &site);
        tokens
            .pending_instance_bodies
            .push((enclosing.clone(), token, site));
    }
    Ok(())
}

/// The `MethodDef` flags of a synthesized closure method, csc's, measured: a `this`-capturing body
/// `private hidebysig` instance; a static local function `assembly hidebysig static`; a method of
/// `<>c` or of a display class `assembly hidebysig` instance.
fn closure_method_flags(site: &crate::lambdalower::LoweredLambda) -> u16 {
    use crate::lambdalower::LambdaHome;
    match site.home {
        LambdaHome::StaticMethod => METHOD_ASSEMBLY | METHOD_HIDEBYSIG | METHOD_STATIC,
        LambdaHome::EnclosingType => METHOD_PRIVATE | METHOD_HIDEBYSIG,
        LambdaHome::ClosureType | LambdaHome::DisplayClass => METHOD_ASSEMBLY | METHOD_HIDEBYSIG,
    }
}

/// A synthesized closure method's parameters as the body emitter takes them -- the declared ones,
/// then each struct environment a local function takes by reference -- beside how each is passed.
fn closure_method_parameters(
    site: &crate::lambdalower::LoweredLambda,
) -> (Vec<(Box<str>, TypeSymbol)>, Vec<ParamPassing>) {
    let mut params = site.parameters.clone();
    let mut passing: Vec<ParamPassing> = (0..site.parameters.len())
        .map(|index| {
            match site.parameter_modes.get(index) {
                Some(ParameterMode::Ref) => ParamPassing::Ref,
                Some(ParameterMode::Out) => ParamPassing::Out,
                Some(ParameterMode::In) => ParamPassing::In,
                _ => ParamPassing::ByValue,
            }
        })
        .collect();
    if let Some(local) = &site.local {
        for (name, ty) in &local.environments {
            params.push((name.clone(), ty.clone()));
            passing.push(ParamPassing::Ref);
        }
    }
    (params, passing)
}

/// A synthesized closure method's `Param` rows: one per declared parameter, `out` flagged, and none
/// for an environment -- csc writes none, measured (ilspy shows the slot as `''`).
fn closure_parameter_rows(site: &crate::lambdalower::LoweredLambda) -> Vec<ParamRow> {
    let (_, passing) = closure_method_parameters(site);
    let mut rows = bound_parameter_names(&site.parameters, &passing);
    for row in &mut rows {
        let name = lamella_binder::bound::lambda_parameter_name(&row.name);
        if name != &*row.name {
            row.name = name.into();
        }
    }
    rows
}

/// Mints the references a synthesized closure method's signature names -- an instantiation of an
/// imported generic such as `Func<int, int>`, as a parameter or as the return type -- before the
/// signature is written, as a declared method's are.
fn mint_closure_signature_types(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    site: &crate::lambdalower::LoweredLambda,
) -> Result<(), crate::EmitError> {
    for (_, ty) in &site.parameters {
        mint_signature_type(binder, ty, image, tokens)?;
    }
    reference_delegates::mint_reference_result(image, tokens, site);
    mint_signature_type(binder, &site.return_type, image, tokens)
}

/// A synthesized closure method's signature: `T&` for each `ref` or `out` parameter and each
/// struct environment, as [`crate::lambdalower::LoweredLambda::signature_parameters`] lists them.
fn closure_method_signature(
    tokens: &mut Tokens,
    site: &crate::lambdalower::LoweredLambda,
) -> Result<Vec<u8>, crate::EmitError> {
    let declared = site.parameters.len();
    let mut parameter_sigs: Vec<TypeSig> = Vec::new();
    for ty in site.signature_parameters().iter().take(declared) {
        parameter_sigs.push(type_sig(tokens, ty)?);
    }
    if let Some(local) = &site.local {
        for (_, ty) in &local.environments {
            let token = tokens.struct_type_token(ty);
            parameter_sigs.push(TypeSig::ByRef(Box::new(TypeSig::ValueType(token))));
        }
    }
    let return_sig = reference_delegates::closure_result_signature(tokens, site)?;
    Ok(method_signature(!site.is_static(), &parameter_sigs, &return_sig))
}

/// What a local function's declared parameters carry beyond their types, as a method's do (csc,
/// measured): `Optional` and a `Constant` row for a default, and `[ParamArray]` on a `params`
/// array. Nothing for a lambda.
fn emit_local_function_parameter_metadata(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    method: Token,
    site: &crate::lambdalower::LoweredLambda,
) {
    reference_delegates::mark_closure_result(image, tokens, method, site);
    let Some(local) = &site.local else {
        return;
    };
    let rows = image.method_parameters(method);
    for (index, default) in local.defaults.iter().enumerate() {
        let (Some(literal), Some(&param), Some((_, ty))) =
            (default, rows.get(index), site.parameters.get(index))
        else {
            continue;
        };
        let mut flags = image.param_flags(param) | PARAM_OPTIONAL;
        if let Some((element, value)) = constant_row(binder.model(), ty, literal) {
            flags |= PARAM_HAS_DEFAULT;
            image.add_constant(param, element, &value);
        } else if is_decimal_or_nullable(ty) {
            emit_decimal_parameter_attribute(image, tokens, literal, param);
        }
        image.set_param_flags(param, flags);
    }
    if local.is_params {
        if let Some(&param) = rows.get(site.parameters.len().saturating_sub(1)) {
            if let Some(constructor) =
                synthesized_attribute_ctor(image, tokens, "System", "ParamArrayAttribute", &[])
            {
                image.add_custom_attribute(param, constructor, &[0x01, 0x00, 0x00, 0x00]);
            }
        }
    }
}

/// Emits an event declared without an accessor list. Only the generated accessors
/// combine or remove handlers on a private field. Abstract and external events
/// supply no accessor bodies here (ECMA-334 2nd ed 17.7, Events).
///
/// Two MethodSemantics rows link the add and remove methods to the Event row
/// (ECMA-335 1st ed II.21.13, Event : 0x14, and II.21.26, MethodSemantics : 0x18).
/// Both accessors take the event's accessibility (ECMA-335 1st ed I.7.11.4,
/// Event Definitions, CLS Rule 30). For instance methods, [`member_slot_flags`]
/// uses the event's modifiers or supplies the slot flags for an implicit
/// interface implementation.
#[allow(clippy::too_many_arguments)]
fn emit_event(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    event_ty: &TypeSymbol,
    modifiers: &[Modifier],
    attributes: &[AttributeSection],
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let is_static = modifiers.contains(&Modifier::Static);
    let void = TypeSymbol::Special(SpecialType::Void);
    let flags = member_visibility(modifiers)
        | SPECIAL_NAME
        | METHOD_HIDEBYSIG
        | if is_static {
            METHOD_STATIC
        } else {
            member_slot_flags(
                binder,
                enclosing,
                modifiers,
                member_visibility(modifiers),
                &accessor_name("add_", name),
                &[],
                &[event_ty.clone()],
            )
        };
    let params = [(Box::<str>::from("value"), event_ty.clone())];
    let (add, remove) = if !lamella_binder::declaration::event_has_generated_accessors(modifiers) {
        let signature = method_signature(
            !is_static,
            &[type_sig(tokens, event_ty)?],
            &TypeSig::Void,
        );
        let value = [ParamRow::from(SETTER_VALUE_PARAMETER)];
        let add = image.add_abstract_method(&accessor_name("add_", name), &signature, flags, &value);
        let remove =
            image.add_abstract_method(&accessor_name("remove_", name), &signature, flags, &value);
        (add, remove)
    } else {
        // Edition 2, 17.7.1, requires the class instance/type monitor; editions 4 and 7
        // permit the same choice. A struct's `this` is a ref variable (18.3.6), so its
        // instance updates share the type monitor instead of locking a fresh box.
        let held = if is_static || tokens.is_struct(enclosing) {
            BoundExpr {
                kind: BoundExprKind::TypeOf(self_type_symbol(tokens, enclosing)),
                ty: crate::expr::system_type_symbol(),
            }
        } else {
            BoundExpr {
                kind: BoundExprKind::This,
                ty: self_type_symbol(tokens, enclosing),
            }
        };
        let mut emit_accessor = |prefix: &str, operator: AssignmentOperator| {
            let method_name = accessor_name(prefix, name);
            let bound = binder.bind_resolved_method(
                Some(enclosing.clone()),
                &method_name,
                void.clone(),
                &params,
                &[],
                is_static,
                false,
                &event_accessor_body(name, operator),
            );
            let span = bound.span;
            let bound = BoundStmt {
                kind: lamella_binder::statement::lower_monitor(held.clone(), bound, span),
                span,
            };
            emit_bound_body(
                image,
                tokens,
                enclosing,
                &[],
                &[],
                &method_name,
                &void,
                &params,
                &[],
                &bound,
                is_static,
                false,
                flags,
                None,
                debug,
            )
        };
        let add = emit_accessor("add_", AssignmentOperator::Add)?;
        let remove = emit_accessor("remove_", AssignmentOperator::Subtract)?;
        (add, remove)
    };
    let event_type_token = event_type_token(event_ty, image, tokens).ok_or(
        crate::EmitError::Unsupported("an event whose delegate type has no metadata token"),
    )?;
    let event = image.add_event(name, event_type_token);
    image.add_method_semantics(SEMANTICS_ADDON, add, event);
    image.add_method_semantics(SEMANTICS_REMOVEON, remove, event);
    emit_field_like_event_attributes(image, binder, tokens, enclosing, event, [add, remove], attributes);
    Ok(event)
}

/// Emits a custom-accessor event (`event H E { add {...} remove {...} }`, 17.7.1): its
/// user-written add/remove bodies plus an Event row. An explicit-interface event names its
/// accessors `I.add_E`/`I.remove_E`, private hidebysig newslot virtual final with a
/// MethodImpl (like an explicit method); an ordinary one's accessors take the event's
/// accessibility and their slot from [`member_slot_flags`], as a field-like event's do.
///
/// A `static` event's accessors are static too (17.7.1) -- `is_static` carries the declared
/// modifier to both the accessor flags (II.23.1.10 Static) and the body's frame, where it
/// decides whether argument slot 0 is `this` or the implicit `value`. An explicit-interface
/// event cannot be static (13.4.1), so that branch keeps its instance slot flags.
#[allow(clippy::too_many_arguments)]
fn emit_custom_event(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    event_ty: &TypeSymbol,
    adder: Option<&lamella_syntax::ast::Accessor>,
    remover: Option<&lamella_syntax::ast::Accessor>,
    explicit_interface: Option<&lamella_syntax::ast::TypeRef>,
    modifiers: &[Modifier],
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let is_static = modifiers.contains(&Modifier::Static);
    let void = TypeSymbol::Special(SpecialType::Void);
    let is_static = is_static && explicit_interface.is_none();
    let flags = if explicit_interface.is_some() {
        METHOD_PRIVATE
            | METHOD_VIRTUAL
            | METHOD_FINAL
            | METHOD_NEWSLOT
            | METHOD_HIDEBYSIG
            | SPECIAL_NAME
    } else {
        member_visibility(modifiers)
            | SPECIAL_NAME
            | METHOD_HIDEBYSIG
            | if is_static {
                METHOD_STATIC
            } else {
                member_slot_flags(
                    binder,
                    enclosing,
                    modifiers,
                    member_visibility(modifiers),
                    &accessor_name("add_", name),
                    &[],
                    &[event_ty.clone()],
                )
            }
    };
    let params = [(Box::<str>::from("value"), event_ty.clone())];
    let accessor_token = |prefix: &str,
                          declaration: Option<&lamella_syntax::ast::Accessor>,
                          image: &mut ImageBuilder,
                          binder: &mut Binder,
                          tokens: &mut Tokens|
     -> Result<Option<Token>, crate::EmitError> {
        let Some(declaration) = declaration else { return Ok(None) };
        let Some(body) = declaration.body.as_ref() else { return Ok(None) };
        let accessor = accessor_name(prefix, name);
        let method_name = explicit_accessor_name(explicit_interface, &accessor);
        let token = emit_method_body(
            image, binder, tokens, enclosing, &[], &[], &method_name, &void, &params, &[], body, is_static,
            false, false, flags, None, debug,
        )?;
        mark_readonly_member(binder, tokens, enclosing, token,
            !is_static && lamella_binder::declaration::is_readonly_accessor(modifiers, declaration, false));
        emit_value_accessor_attributes(image, binder, tokens, enclosing, token, &declaration.attributes);
        if let Some(interface) = explicit_interface {
            emit_explicit_interface_impl(
                image,
                binder,
                tokens,
                enclosing,
                interface,
                &accessor,
                &[event_ty.clone()],
                &void,
                token,
            )?;
        }
        Ok(Some(token))
    };
    let add = accessor_token("add_", adder, image, binder, tokens)?;
    let remove = accessor_token("remove_", remover, image, binder, tokens)?;
    let event_type_token = event_type_token(event_ty, image, tokens).ok_or(
        crate::EmitError::Unsupported("an event whose delegate type has no metadata token"),
    )?;
    let event_name = match explicit_interface {
        Some(interface) => explicit_interface_member_name(interface, name),
        None => String::from(name),
    };
    let event = image.add_event(&event_name, event_type_token);
    if let Some(add) = add {
        image.add_method_semantics(SEMANTICS_ADDON, add, event);
    }
    if let Some(remove) = remove {
        image.add_method_semantics(SEMANTICS_REMOVEON, remove, event);
    }
    Ok(event)
}

/// The token an `Event` row names its delegate type by. The row's type column is a `TypeDefOrRef`
/// coded index, which may name a `TypeDef`, a `TypeRef` or a `TypeSpec` (ECMA-335 II.22.13): an
/// ordinary delegate type is named by its own row, and a constructed generic one such as
/// `EventHandler<Args>` by the `TypeSpec` of that instantiation, which is what csc writes.
///
/// **EVERY EVENT FORM ASKS HERE** -- a field-like event, one with its own accessors, and an
/// interface's -- so the three cannot answer the question differently.
fn event_type_token(
    event_ty: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    match event_ty {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => mint_type_spec(event_ty, definition, arguments, image, tokens),
        _ => tokens.type_token(event_ty),
    }
}

/// The synthesized body of an event accessor: `{ E op= value; }` -- a compound assignment
/// of the implicit `value` parameter onto the backing field, which the binder lowers to
/// `Delegate.Combine`/`Remove` exactly as a source `E += h` inside the type would.
fn event_accessor_body(field: &str, operator: AssignmentOperator) -> Stmt {
    let span = Span::new(0, 0);
    let reference = |text: &str| Expr::name(text, span);
    let assignment = Expr::new(
        ExprKind::Assignment {
            operator,
            target: Box::new(reference(field)),
            value: Box::new(reference("value")),
        },
        span,
    );
    Stmt::new(
        StmtKind::Block(alloc::vec![Stmt::new(
            StmtKind::Expression(assignment),
            span
        )]),
        span,
    )
}

/// The pre-pass reserves a variable argument method under its fixed
/// parameters followed by the argument list marker. Check the reserved
/// row so a neighboring overload keeps its own calling convention
/// (ECMA-335 1st ed II.22.2.1, MethodDefSig).
fn bodyless_input_vararg(
    image: &ImageBuilder,
    binder: &Binder,
    tokens: &Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    parameters: &[Parameter],
) -> bool {
    if !parameters.iter().any(|p| p.modifier == Some(ParameterModifier::In)) {
        return false;
    }
    let mut key: Vec<_> = parameters.iter()
        .map(|p| binder.canonicalize(&parameter_symbol(p)))
        .collect();
    key.push(crate::expr::arglist_marker_symbol());
    tokens.method(enclosing, name, &key) == Some(Token::new(METHOD_DEF, image.method_count() + 1))
}

/// Emits a bodyless method with its signature, the generic parameters it declares and the
/// attribute sections it is given.
#[allow(clippy::too_many_arguments)]
fn emit_bodyless_method(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    flags: u16,
    name: &str,
    return_type: &TypeRef,
    type_parameters: &[TypeParameter],
    constraints: &[lamella_syntax::ast::TypeParameterConstraintClause],
    parameters: &[Parameter],
    attributes: &[AttributeSection],
) -> Result<Token, crate::EmitError> {
    let entered = binder.enter_type_parameters(type_parameters, constraints);
    let parameter_sigs = declared_parameter_sigs(image, binder, tokens, parameters, flags)?;
    let return_sig = type_sig(tokens, &binder.canonicalize(&bind_type(return_type)))?;
    let return_sig = bodyless_return_sig(return_type, return_sig, image, tokens);
    let has_this = flags & METHOD_STATIC == 0;
    let signature = if type_parameters.is_empty()
        && bodyless_input_vararg(image, binder, tokens, enclosing, name, parameters)
    {
        vararg_method_signature(has_this, &parameter_sigs, &return_sig)
    } else if type_parameters.is_empty() {
        method_signature(has_this, &parameter_sigs, &return_sig)
    } else {
        generic_method_signature(has_this, type_parameters.len() as u32, &parameter_sigs, &return_sig)
    };
    let method = image.add_abstract_method(name, &signature, flags, &parameter_names(parameters));
    if has_this && tokens.is_struct(enclosing) {
        let signature: Vec<_> = parameters.iter()
            .map(|p| binder.canonicalize(&parameter_symbol(p)))
            .collect();
        let readonly = binder.model().get_by_symbol(enclosing).is_some_and(|info| {
            info.declares_readonly_method(name, type_parameters.len(), &signature)
        });
        mark_readonly_member(binder, tokens, enclosing, method, readonly);
    }
    let (names, constraints) = method_parameter_metadata(binder, type_parameters);
    emit_generic_parameters(image, tokens, method, &names, &constraints);
    emit_type_parameter_attributes(image, binder, tokens, enclosing, method, type_parameters)?;
    let return_param = emit_attributes(image, binder, tokens, enclosing, method, attributes);
    if is_readonly_ref(return_type) {
        attach_is_readonly(tokens, return_param.unwrap_or_else(|| image.add_return_param()));
    }
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        enclosing,
        method,
        DeclaredMember { name, type_parameter_count: type_parameters.len(), trailing: None },
        parameters,
    );
    binder.exit_type_parameters(entered);
    Ok(method)
}

/// Emits an external constructor, operator or finalizer without manufacturing IL.
/// The caller supplies the method-kind flags and the signature retains its instance
/// or static calling convention and declared parameter metadata.
#[allow(clippy::too_many_arguments)]
fn emit_bodyless_special_member(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    return_type: &TypeSymbol,
    parameters: &[Parameter],
    is_vararg: bool,
    flags: u16,
) -> Result<Token, crate::EmitError> {
    let parameter_sigs: Vec<TypeSig> = parameters.iter().map(|parameter| {
        type_sig(tokens, &binder.canonicalize(&parameter_symbol(parameter)))
    }).collect::<Result<_, _>>()?;
    let return_sig = type_sig(tokens, &binder.canonicalize(return_type))?;
    let has_this = flags & METHOD_STATIC == 0;
    let signature = if is_vararg {
        vararg_method_signature(has_this, &parameter_sigs, &return_sig)
    } else {
        method_signature(has_this, &parameter_sigs, &return_sig)
    };
    let method = image.add_abstract_method(name, &signature, flags, &parameter_names(parameters));
    emit_declared_parameter_metadata(
        image, binder, tokens, enclosing, method, DeclaredMember::plain(name), parameters,
    );
    Ok(method)
}

/// Emits one method, with its OWN type parameters in scope for the whole emission.
///
/// **THE SAME DEFECT AS [`emit_type`]'s, ONE NUMBERING SPACE OVER, AND THAT FUNCTION'S DOC COMMENT
/// DESCRIBES IT.** The emitter re-binds every body through `Binder::bind_method`; `emit_type` opens
/// the DECLARING TYPE's parameter scope around that, so a `T x;` inside `class Box<T>` resolves.
/// A method's own `T` had no such scope, so `Box<T> x;` inside `static int M<T>()` resolved to the
/// ERROR type HERE and nowhere else -- the diagnostic pass binds the same body inside
/// `enter_type_parameters` and reports nothing, and an emit-time diagnostic reaches no one, so the
/// only evidence was *"the error type has no signature"* three steps downstream.
///
/// **MEASURED AS A POSITION TABLE, WHICH IS WHAT SHOWED IT WAS ONE CELL OF FOUR.** A `Box<T>`
/// PARAMETER of a generic method compiled, a `Box<T>` LOCAL inside a generic TYPE compiled, a
/// `Box<int>` local inside a generic method compiled -- only the method's own parameter in a LOCAL
/// failed. Any single example would have declared the area broken or fine.
///
/// A WRAPPER, so the scope is closed on every exit rather than the last: the body below returns
/// through several `?`s, and a leaked scope would resolve the NEXT method's `T` against this one's.
#[allow(clippy::too_many_arguments)]
/// `extra_flags` carries what the DECLARATION KIND means and the modifiers cannot express:
/// `SPECIAL_NAME` for an operator, nothing for an ordinary method.
///
/// **IT IS A REQUIRED PARAMETER RATHER THAN A DEFAULT, SO A NEW MEMBER KIND HAS TO DECIDE.**
/// `SpecialName` is what MAKES a method an operator (II.10.3), and an emitter that omits the flag
/// while also not requiring it agrees with itself -- the two halves cancel, and only a consumer
/// outside the compilation sees that `==` is an ordinary method rather than an operator.
///
fn emit_one_method(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    tokens: &mut Tokens,
    modifiers: &[Modifier],
    name: &str,
    return_type: &TypeRef,
    type_parameters: &[TypeParameter],
    constraints: &[lamella_syntax::ast::TypeParameterConstraintClause],
    parameters: &[Parameter],
    is_vararg: bool,
    body: &Stmt,
    explicit_interface: Option<&TypeRef>,
    extra_flags: u16,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let explicit_interface = explicit_interface.map(|written| {
        (explicit_interface_member_name(written, name), binder.canonicalize(&bind_type(written)))
    });
    let entered = binder.enter_type_parameters(type_parameters, constraints);
    let emitted = emit_one_method_in_scope(
        image,
        binder,
        enclosing,
        tokens,
        modifiers,
        name,
        return_type,
        type_parameters,
        parameters,
        is_vararg,
        body,
        explicit_interface.as_ref(),
        extra_flags,
        debug,
    ).and_then(|method| {
        emit_type_parameter_attributes(image, binder, tokens, enclosing, method, type_parameters)
    });
    binder.exit_type_parameters(entered);
    let method = emitted?;
    mark_readonly_member(binder, tokens, enclosing, method,
        modifiers.contains(&Modifier::Readonly) && !modifiers.contains(&Modifier::Static));
    Ok(method)
}

/// [`emit_one_method`] with the method's own type parameters already in scope. Never called
/// directly -- the wrapper is what guarantees they are withdrawn again.
#[allow(clippy::too_many_arguments)]
fn emit_one_method_in_scope(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    tokens: &mut Tokens,
    modifiers: &[Modifier],
    name: &str,
    return_type: &TypeRef,
    type_parameters: &[TypeParameter],
    parameters: &[Parameter],
    is_vararg: bool,
    body: &Stmt,
    explicit_interface: Option<&(String, TypeSymbol)>,
    extra_flags: u16,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let (_, method_constraints) = method_parameter_metadata(binder, type_parameters);
    let method_slots = binder.method_type_parameters(type_parameters);
    let is_async = modifiers.contains(&Modifier::Async);
    let return_symbol = binder.canonicalize(&bind_type(return_type));
    let params: Vec<(Box<str>, TypeSymbol)> = parameters
        .iter()
        .map(|parameter| {
            (
                parameter.name.clone(),
                parameter_value_type(binder, parameter),
            )
        })
        .collect();
    let byref_flags = byref_flags(parameters);
    // The signature an interface member is matched on, by an explicit implementation's
    // `MethodImpl` and an implicit one's slot alike: each parameter's type as the declaration
    // model records it, with a `ref` or `out` parameter as `T&`. `params` carries the BARE type
    // and states by-reference-ness in `byref_flags` beside it, so matching on it would never find
    // `Get(int, out string)` among an interface's members.
    let signature_params: Vec<TypeSymbol> = parameters
        .iter()
        .map(|parameter| declared_parameter_symbol(binder, parameter))
        .collect();
    if let Some((method_name, interface)) = explicit_interface {
        let flags =
            METHOD_PRIVATE | METHOD_VIRTUAL | METHOD_FINAL | METHOD_NEWSLOT | METHOD_HIDEBYSIG;
        tokens.next_return_is_readonly_ref = is_readonly_ref(return_type);
        let body_token = emit_method_body(
            image,
            binder,
            tokens,
            enclosing,
            &method_slots,
            &method_constraints,
            method_name,
            &return_symbol,
            &params,
            &byref_flags,
            body,
            false,
            is_async,
            is_vararg,
            flags,
            None,
            debug,
        )?;
        emit_interface_override(
            image,
            binder,
            tokens,
            enclosing,
            interface,
            name,
            &method_slots,
            &signature_params,
            &byref_flags,
            &return_symbol,
            None,
            body_token,
        )?;
        emit_declared_parameter_metadata(
            image,
            binder,
            tokens,
            enclosing,
            body_token,
            DeclaredMember {
                name: method_name,
                type_parameter_count: type_parameters.len(),
                trailing: None,
            },
            parameters,
        );
        return Ok(body_token);
    }
    let is_static = modifiers.contains(&Modifier::Static);
    let mut flags = member_visibility(modifiers) | extra_flags;
    if is_static {
        flags |= METHOD_STATIC;
    }
    flags |= member_slot_flags(
        binder,
        enclosing,
        modifiers,
        member_visibility(modifiers),
        name,
        &method_slots,
        &signature_params,
    );
    tokens.next_return_is_readonly_ref = is_readonly_ref(return_type);
    let method = emit_method_body(
        image,
        binder,
        tokens,
        enclosing,
        &method_slots,
        &method_constraints,
        name,
        &return_symbol,
        &params,
        &byref_flags,
        body,
        is_static,
        is_async,
        is_vararg,
        flags,
        None,
        debug,
    )?;
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        enclosing,
        method,
        DeclaredMember {
            name,
            type_parameter_count: type_parameters.len(),
            trailing: None,
        },
        parameters,
    );
    Ok(method)
}

fn method_parameter_metadata(
    binder: &Binder,
    parameters: &[TypeParameter],
) -> (Vec<Box<str>>, Vec<lamella_binder::symbols::TypeParameterConstraints>) {
    parameters.iter().map(|p| {
        (p.name.clone(), binder.constraints_in_scope(&p.name).cloned().unwrap_or_default())
    }).unzip()
}

/// Emits the `MethodImpl` row that wires an explicit interface implementation: it
/// links `body` (the class's own private `MethodDef`) to the interface method it
/// overrides. The interface method is a this-module `MethodDef` when the interface is
/// declared here, otherwise a minted `MemberRef` to the BCL interface method.
///
/// **THE QUALIFIER IS RESOLVED BEFORE IT BECOMES A `TypeRef`, WHICH IS THE WHOLE OF ITS
/// CORRECTNESS.** A written name is not a type: `IEnumerator IEnumerable.GetEnumerator()` names
/// `System.Collections.IEnumerable` through a `using`, and taking the spelling as written mints a
/// `TypeRef` with an EMPTY namespace scoped to mscorlib. That image is well-formed, links, and
/// throws `TypeLoadException: Could not load type 'IEnumerable'` on the first use of the type --
/// while the same program written fully qualified runs. `mint_signature_type` states the same rule
/// for signatures and resolves through the binder; this is that rule's other home.
#[allow(clippy::too_many_arguments)]
fn emit_explicit_interface_impl(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    interface: &TypeRef,
    member: &str,
    parameter_types: &[TypeSymbol],
    return_symbol: &TypeSymbol,
    body: Token,
) -> Result<(), crate::EmitError> {
    let interface_symbol = binder.canonicalize(&bind_type(interface));
    emit_interface_override(
        image, binder, tokens, enclosing, &interface_symbol, member, &[], parameter_types, &[], return_symbol, None, body,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_interface_override(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    interface_symbol: &TypeSymbol,
    member: &str,
    method_slots: &[TypeParameterSymbol],
    parameter_types: &[TypeSymbol],
    passing: &[ParamPassing],
    return_symbol: &TypeSymbol,
    declaration_index: Option<usize>,
    body: Token,
) -> Result<(), crate::EmitError> {
    let class = tokens
        .type_token(enclosing)
        .ok_or(crate::EmitError::Unsupported(
            "an explicit interface impl on a type with no metadata token",
        ))?;
    let slot_index = || match declaration_index {
        Some(index) => Ok(index),
        None => interface_slot_index(
            binder, interface_symbol, member, method_slots, parameter_types, passing, return_symbol,
        ),
    };
    if let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = interface_symbol
    {
        let declaration = constructed_slot_ref(
            image,
            binder,
            tokens,
            interface_symbol,
            definition,
            arguments,
            slot_index()?,
        )?;
        image.add_method_impl(class, body, declaration);
        return Ok(());
    }
    let key_name = lamella_binder::symbols::metadata_type_name(member, method_slots.len());
    let declaration = match tokens.method(interface_symbol, &key_name, parameter_types) {
        Some(token) => token,
        None => {
            let (namespace, name) =
                split_type_name(interface_symbol).ok_or(crate::EmitError::Unsupported(
                    "an explicit interface impl of an unresolvable interface",
                ))?;
            let mut parameter_sigs: Vec<TypeSig> = parameter_types
                .iter()
                .map(|ty| type_sig(tokens, ty))
                .collect::<Result<_, _>>()?;
            let mut result = type_sig(tokens, return_symbol)?;
            if parameter_types.iter().any(|p| matches!(p, TypeSymbol::ByRef(_)))
                || matches!(return_symbol, TypeSymbol::ByRef(_))
            {
                let index = slot_index()?;
                if let Some(info) = binder.model().get_by_symbol(interface_symbol) {
                    if let Some(method) = info.methods.get(index) {
                        let modes: Vec<_> = method.signature_parameter_modes().collect();
                        apply_input_modifiers(image, tokens, &mut parameter_sigs, &modes);
                    }
                }
                if member_returns_readonly_ref(binder, tokens, interface_symbol, index, member) {
                    result = readonly_ref_sig(image, tokens, result);
                }
            }
            if method_slots.is_empty()
                && return_symbol.is_void()
                && is_init_setter(tokens, interface_symbol, member, parameter_types)
            {
                let marker = init_marker_of(binder.model(), interface_symbol, member);
                result = init_setter_return_type(image, tokens, result, &marker);
            }
            let signature = interface_method_signature(method_slots.len(), &parameter_sigs, &result);
            let type_ref = scoped_type_ref(image, tokens, &namespace, &name);
            let member_token = image.member_ref(type_ref, member, &signature);
            tokens.insert_method(interface_symbol, &key_name, parameter_types, member_token);
            member_token
        }
    };
    image.add_method_impl(class, body, declaration);
    Ok(())
}

fn interface_slot_index(
    binder: &Binder,
    declaring: &TypeSymbol,
    member: &str,
    method_slots: &[TypeParameterSymbol],
    parameter_types: &[TypeSymbol],
    passing: &[ParamPassing],
    return_symbol: &TypeSymbol,
) -> Result<usize, crate::EmitError> {
    let substituted = binder.model().get_by_symbol(declaring).ok_or(
        crate::EmitError::Unsupported("an explicit interface impl of an unresolvable interface"),
    )?;
    let mut candidates = interface_slots(&substituted).into_iter().enumerate().filter(|(_, slot)| {
        &*slot.name == member && slot.matches_signature(method_slots, parameter_types, return_symbol)
            && slot.parameter_modes.iter().zip(passing).all(|(mode, body)| {
                (*mode == ParameterMode::In) == (*body == ParamPassing::In)
            })
    });
    let (index, first) = candidates.next().ok_or(crate::EmitError::Unsupported(
        "an explicit interface impl of a member the interface does not declare",
    ))?;
    if !first.is_static
        && candidates.any(|(_, slot)| !slot.is_static && slot.output_parameters != first.output_parameters)
    {
        return Err(crate::EmitError::Unsupported(if method_slots.is_empty() {
            "an explicit interface implementation whose declarations differ only by ref and out after substitution"
        } else {
            "an explicit generic interface implementation whose declarations differ only by ref and out after substitution"
        }));
    }
    Ok(index)
}

/// An interface declaration or a forwarded base method on a constructed type needs a
/// `MemberRef` with the declaring type's open signature and the constructed parent `TypeSpec`.
/// The slot index identifies the selected declaration even when two signatures coincide
/// after substitution.
fn constructed_slot_ref(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    declaring: &TypeSymbol,
    definition: &[Box<str>],
    arguments: &[TypeSymbol],
    index: usize,
) -> Result<Token, crate::EmitError> {
    let parent = mint_type_spec(declaring, definition, arguments, image, tokens).ok_or(
        crate::EmitError::Unsupported("a constructed interface with no TypeSpec"),
    )?;
    let definition_symbol = definition_symbol(definition, arguments.len());
    let info = binder.model().get_by_symbol(&definition_symbol).ok_or(
        crate::EmitError::Unsupported("an explicit interface impl of an unresolvable interface"),
    )?;
    let declared = interface_slots(&info).into_iter().nth(index).ok_or(
        crate::EmitError::Unsupported("an explicit interface impl of a member the interface does not declare"),
    )?;
    for ty in declared
        .parameters
        .iter()
        .chain(core::iter::once(&declared.return_type))
    {
        mint_open_signature_type(ty, image, tokens);
    }
    let mut parameter_sigs: Vec<TypeSig> = declared
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect::<Result<_, _>>()?;
    if info.kind == lamella_binder::TypeKind::Interface || declared.virtual_member {
        apply_input_modifiers(image, tokens, &mut parameter_sigs, &declared.parameter_modes);
    }
    let mut return_sig = type_sig(tokens, &declared.return_type)?;
    if member_returns_readonly_ref(binder, tokens, &definition_symbol, index, &declared.name) {
        return_sig = readonly_ref_sig(image, tokens, return_sig);
    }
    if declared.method_parameters.is_empty()
        && declared.return_type.is_void()
        && is_init_setter(tokens, &definition_symbol, &declared.name, &declared.parameters)
    {
        let marker = init_marker_of(binder.model(), declaring, &declared.name);
        return_sig = init_setter_return_type(image, tokens, return_sig, &marker);
    }
    let signature = interface_method_signature(declared.method_parameters.len(), &parameter_sigs, &return_sig);
    Ok(image.member_ref(parent, &declared.name, &signature))
}

/// Whether the method at `index` of `owner`'s slots returns `ref readonly`. An imported method says
/// so with the `modreq(InAttribute)` on its return, and a method declared here through the row the
/// token pre-pass recorded for it. A constructed owner is asked through its definition, which is
/// where the declaration is.
fn member_returns_readonly_ref(
    binder: &Binder, tokens: &Tokens, owner: &TypeSymbol, index: usize, slot_name: &str,
) -> bool {
    let definition = match owner {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        _ => owner.clone(),
    };
    let Some(info) = binder.model().get_by_symbol(&definition) else {
        return false;
    };
    let Some(method) = info.methods.get(index) else {
        // Source properties contribute slots after the methods. The slot
        // name identifies the getter without rebuilding the list of slots.
        return !info.is_external && slot_name.starts_with("get_")
            && tokens.method(&definition, slot_name, &[])
                .is_some_and(|token| tokens.readonly_ref_returns.contains(&token));
    };
    if method.return_required_modifiers.contains(&named_symbol("System.Runtime.InteropServices", "InAttribute")) {
        return true;
    }
    let key = lamella_binder::symbols::metadata_type_name(&method.name, method.type_parameters.len());
    tokens.method(&definition, &key, &method.parameters)
        .is_some_and(|token| tokens.readonly_ref_returns.contains(&token))
}

/// Whether [`member_returns_readonly_ref`] can know its answer for the members of `owner`: a
/// referenced type's signatures carry the return's `modreq(InAttribute)` (ECMA-335 6th ed
/// II.7.1.1), and a type this module
/// declares had each method's `ref readonly` return recorded when its row was reserved. A type an
/// earlier REPL submission declared is neither. The session collects its declaration again for the
/// binder, but this module writes no row for it, so its readonly returns read as writable.
fn readonly_returns_are_known(binder: &Binder, tokens: &Tokens, owner: &TypeSymbol) -> bool {
    let definition = match owner {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        _ => owner.clone(),
    };
    binder.model().get_by_symbol(&definition).is_some_and(|info| info.is_external)
        || tokens.type_token(&definition).is_some_and(|token| token.table() == TYPE_DEF)
}

fn interface_method_signature(arity: usize, parameters: &[TypeSig], result: &TypeSig) -> Vec<u8> {
    if arity == 0 {
        method_signature(true, parameters, result)
    } else {
        generic_method_signature(true, arity as u32, parameters, result)
    }
}

/// A member an explicit implementation can name on an interface, in the form a `MethodImpl`
/// declaration takes: a method, or the accessor of a property or an event, with its signature.
#[derive(Clone)]
struct InterfaceSlot {
    name: Box<str>,
    parameters: Vec<TypeSymbol>,
    output_parameters: Vec<usize>,
    /// Each parameter's passing mode, which tells an imported `in` from a `ref` where the
    /// signature types cannot (both are `T&`).
    parameter_modes: Vec<ParameterMode>,
    return_type: TypeSymbol,
    explicit_interface: Option<TypeSymbol>,
    is_static: bool,
    accessibility: lamella_binder::Accessibility,
    virtual_member: bool,
    is_override: bool,
    method_parameters: Vec<TypeParameterSymbol>,
    constraints: Vec<lamella_binder::symbols::TypeParameterConstraints>,
}

impl InterfaceSlot {
    fn matches_signature(
        &self, slots: &[TypeParameterSymbol], parameters: &[TypeSymbol], result: &TypeSymbol,
    ) -> bool {
        let same = |a: &TypeSymbol, b: &TypeSymbol| {
            a.same_signature_type(b, &self.method_parameters, slots)
        };
        self.method_parameters.len() == slots.len()
            && self.parameters.len() == parameters.len()
            && self.parameters.iter().zip(parameters).all(|(a, b)| same(a, b))
            && same(&self.return_type, result)
    }
}

/// Every member of `info` an explicit implementation can name, in one fixed order: its methods,
/// then each property's accessors, then each event's.
///
///
/// **THE ORDER IS THE CONTRACT.** A slot is chosen by its position in the SUBSTITUTED interface and
/// read back at that position in the DEFINITION. The two lists line up because
/// `TypeInfo::instantiate` substitutes every member where it stands, and because both lists are
/// built by this one function.
fn interface_slots(info: &lamella_binder::TypeInfo) -> Vec<InterfaceSlot> {
    let void = TypeSymbol::Special(SpecialType::Void);
    let mut slots: Vec<InterfaceSlot> = info
        .methods
        .iter()
        .map(|method| InterfaceSlot {
            name: method.name.clone(),
            parameters: method.parameters.clone(),
            output_parameters: method.output_parameter_indices().collect(),
            parameter_modes: method.signature_parameter_modes().collect(),
            return_type: method.return_type.clone(),
            explicit_interface: method.explicit_interface.clone(),
            is_static: method.is_static,
            accessibility: method.accessibility,
            virtual_member: method.is_virtual || method.is_abstract || method.is_override,
            is_override: method.is_override,
            method_parameters: method.type_parameters.clone(),
            constraints: method.type_parameter_constraints.clone(),
        })
        .collect();
    for property in &info.properties {
        if property.has_getter {
            slots.push(InterfaceSlot {
                name: format!("get_{}", property.name).into(),
                parameters: Vec::new(),
                output_parameters: Vec::new(),
                parameter_modes: Vec::new(),
                return_type: property.ty.clone(),
                explicit_interface: property.explicit_interface.clone(),
                is_static: property.is_static,
                accessibility: property.getter_accessibility.unwrap_or(property.accessibility),
                virtual_member: property.is_virtual || property.is_abstract || property.is_override,
                is_override: property.is_override,
                method_parameters: Vec::new(),
                constraints: Vec::new(),
            });
        }
        if property.has_setter {
            slots.push(InterfaceSlot {
                name: format!("set_{}", property.name).into(),
                parameters: alloc::vec![property.ty.clone()],
                output_parameters: Vec::new(),
                parameter_modes: alloc::vec![ParameterMode::Value],
                return_type: void.clone(),
                explicit_interface: property.explicit_interface.clone(),
                is_static: property.is_static,
                accessibility: property.setter_accessibility.unwrap_or(property.accessibility),
                virtual_member: property.is_virtual || property.is_abstract || property.is_override,
                is_override: property.is_override,
                method_parameters: Vec::new(),
                constraints: Vec::new(),
            });
        }
    }
    for event in &info.events {
        for prefix in ["add_", "remove_"] {
            slots.push(InterfaceSlot {
                name: format!("{prefix}{}", event.name).into(),
                parameters: alloc::vec![event.ty.clone()],
                output_parameters: Vec::new(),
                parameter_modes: alloc::vec![ParameterMode::Value],
                return_type: void.clone(),
                explicit_interface: event.explicit_interface.clone(),
                is_static: event.is_static,
                accessibility: event.accessibility,
                virtual_member: event.is_virtual || event.is_abstract || event.is_override,
                is_override: event.is_override,
                method_parameters: Vec::new(),
                constraints: Vec::new(),
            });
        }
    }
    slots
}

struct InterfaceForwarder {
    interface: TypeSymbol,
    owner: TypeSymbol,
    slot: InterfaceSlot,
    declaration_indices: Vec<usize>,
    target_index: usize,
    target_parameters: Vec<TypeSymbol>,
    /// The member it calls can be overridden, so a call has to find the last override.
    virtual_target: bool,
}

/// Where one declaration of an interface the class lists found its implementation, counted in
/// classes up from the class being emitted, and how the image reaches it.
struct SlotImplementation {
    interface: TypeSymbol,
    /// The declarations it serves: the one searched for, and each later declaration of `interface`
    /// whose signature and passing modes coincide with it once the interface is constructed. A
    /// forwarder serving them writes a `MethodImpl` row for each (ECMA-335 6th ed II.22.27).
    indices: Vec<usize>,
    declaration: InterfaceSlot,
    owner: TypeSymbol,
    target_index: usize,
    target_parameters: Vec<TypeSymbol>,
    depth: usize,
    /// Whether the twin mapping must keep this declaration's link to its body
    /// (ECMA-335 1st ed II.21.25, MethodImpl). Explicit implementations, bridges
    /// for input parameters and forwarders to referenced methods keep that link.
    by_method_impl: bool,
    virtual_in_image: bool,
    /// The method that implements it returns `ref readonly` (ECMA-334 7th ed 15.6.1), which a
    /// signature comparison of `TypeSymbol`s cannot see: `ref readonly T` and `ref T` are one
    /// `TypeSymbol::ByRef`, and only the return's `modreq(InAttribute)` tells them apart in the
    /// image (ECMA-335 6th ed II.7.1.1).
    readonly_target: bool,
    /// The declaration itself returns `ref readonly`. The return's `modreq(InAttribute)` makes its
    /// CLI signature another than a writable declaration's of the same types (ECMA-335 6th ed
    /// II.7.1.1: two signatures that differ only by a custom modifier do not match).
    readonly_declaration: bool,
    /// A generic member of an interface declared in this compilation.
    generic_in_source: bool,
    forwarder: Option<usize>,
}

fn inherited_interface_forwarders(
    binder: &Binder, tokens: &Tokens, enclosing: &TypeSymbol,
) -> Result<Vec<InterfaceForwarder>, crate::EmitError> {
    let version = tokens.language_version;
    let mut forwarders: Vec<InterfaceForwarder> = Vec::new();
    let mut seen: Vec<(TypeSymbol, InterfaceSlot, bool, usize)> = Vec::new();
    let mut implementations: Vec<SlotImplementation> = Vec::new();
    for interface in declared_interface_closure(binder, enclosing) {
        let Some(info) = binder.model().get_by_symbol(&interface) else { continue };
        for (index, slot) in interface_slots(&info).into_iter().enumerate() {
            if slot.is_static {
                continue;
            }
            let matches = |candidate: &InterfaceSlot| {
                candidate.parameter_modes == slot.parameter_modes
                    && candidate.matches_signature(&slot.method_parameters, &slot.parameters, &slot.return_type)
            };
            let readonly_declaration = member_returns_readonly_ref(binder, tokens, &interface, index, &slot.name);
            let marker = slot_init_marker(binder, tokens, &interface, index, &slot);
            if !slot.method_parameters.is_empty() && matches!(interface, TypeSymbol::Instantiation { .. }) {
                if let Some(position) = forwarders.iter().position(|f| {
                    f.interface == interface && f.slot.name == slot.name && matches(&f.slot)
                        && f.declaration_indices.first().is_some_and(|&first| {
                            member_returns_readonly_ref(binder, tokens, &f.interface, first, &f.slot.name)
                                == readonly_declaration
                        })
                }) {
                    forwarders[position].declaration_indices.push(index);
                    if let Some(record) = implementations.iter_mut().find(|record| record.forwarder == Some(position)) {
                        record.indices.push(index);
                    }
                    continue;
                }
            }
            let generic = !slot.method_parameters.is_empty();
            // A property repeats the imported getter without the return
            // modifiers. Use the method's signature for both entries.
            let repeats_accessor = |earlier: usize| index >= info.methods.len() && earlier < info.methods.len();
            if let Some(&(_, _, _, earlier_index)) = seen.iter().find(|(seen_interface, earlier, earlier_readonly, prior)| {
                *seen_interface == interface && earlier.name == slot.name
                    && earlier.parameter_modes == slot.parameter_modes
                    && (*earlier_readonly == readonly_declaration || repeats_accessor(*prior))
                    && earlier.matches_signature(&slot.method_parameters, &slot.parameters, &slot.return_type)
            }) {
                if repeats_accessor(earlier_index) {
                    continue;
                }
                if let Some(record) = implementations.iter_mut().find(|record| {
                    record.interface == interface && record.indices.contains(&earlier_index)
                }) {
                    record.indices.push(index);
                    if let Some(position) = record.forwarder {
                        forwarders[position].declaration_indices.push(index);
                    }
                }
                continue;
            }
            seen.push((interface.clone(), slot.clone(), readonly_declaration, index));
            let mut found = None;
            let mut owner = enclosing.clone();
            let mut depth = 0;
            let mut visited = Vec::new();
            loop {
                if visited.contains(&owner) {
                    break;
                }
                visited.push(owner.clone());
                let Some(class) = binder.model().get_by_symbol(&owner) else { break };
                let candidates = interface_slots(&class);
                // A class of a library that lists the interface has an implementation of the member, and a
                // class that derives from it has the same one without a word (ECMA-335 6th ed II.12.2,
                // Implementing virtual methods on interfaces). An explicit one cannot be seen from here.
                let implemented_there = owner != *enclosing
                    && binder.model().library_class_implements(&owner, &interface);
                if let Some(target_index) = candidates.iter().position(|candidate| {
                    candidate.explicit_interface.as_ref().is_some_and(|explicit| {
                        explicit == &interface
                    }) && matches(candidate) && (
                        candidate.name.rsplit('.').next() == Some(slot.name.as_ref())
                            || candidate.name == slot.name
                            || ["get_", "set_", "add_", "remove_"].iter().any(|prefix| {
                                slot.name.strip_prefix(prefix).is_some_and(|name| {
                                    candidate.name.strip_prefix(prefix)
                                        .is_some_and(|name_with_interface| name_with_interface.rsplit('.').next() == Some(name))
                                })
                            })
                    )
                }) {
                    found = Some(SlotImplementation {
                        interface: interface.clone(), indices: alloc::vec![index], declaration: slot.clone(),
                        target_parameters: candidates[target_index].parameters.clone(), owner: owner.clone(),
                        target_index, depth, by_method_impl: true, virtual_in_image: false,
                        readonly_target: readonly_declaration, readonly_declaration,
                        generic_in_source: generic && !declared_in_a_reference(binder, &interface), forwarder: None,
                    });
                    break;
                }
                if let Some((target_index, candidate)) = candidates.into_iter().enumerate().find(|(_, candidate)| {
                    candidate.explicit_interface.is_none() && !candidate.is_static
                        && candidate.accessibility == lamella_binder::Accessibility::Public
                        && candidate.name == slot.name && matches(candidate)
                }) {
                    // The question the method's own class was emitted with, so that a method of
                    // the class itself counts as virtual only where `member_slot_flags` made it so.
                    let virtual_in_image = inherited_target_is_virtual(binder, &owner, target_index, &candidate);
                    if implemented_there && !virtual_in_image {
                        break;
                    }
                    let readonly_target = member_returns_readonly_ref(binder, tokens, &owner, target_index, &candidate.name);
                    // A writable `ref` return cannot implement a `ref readonly` one, nor the reverse:
                    // their types differ (ECMA-334 7th ed 18.6.5), and so do their CLI signatures,
                    // since the return's `modreq(InAttribute)` is part of one (ECMA-335 6th ed
                    // II.7.1.1). A generic member left to .NET with such an implementation, the
                    // class's own method or a virtual one it inherits, finds no method of its
                    // signature and the class fails to load (II.12.2), so it is refused by name
                    // where both readonly returns are known. A sealed or
                    // other nonvirtual interface member has no implementation to map (ECMA-335 6th ed
                    // II.12.2 asks one for each abstract virtual method), so it is not compared.
                    if generic && slot.virtual_member && readonly_target != readonly_declaration
                        && (owner == *enclosing || virtual_in_image)
                        && readonly_returns_are_known(binder, tokens, &owner)
                        && readonly_returns_are_known(binder, tokens, &interface)
                    {
                        return Err(crate::EmitError::Unsupported(
                            "a generic interface method implemented by a method whose ref readonly return differs from its own",
                        ));
                    }
                    let mut forwarder = None;
                    let input = slot.parameter_modes.contains(&ParameterMode::In);
                    // Two `init` setters whose markers are two types have two signatures, and the
                    // runtime maps an interface's member only to a method of its own signature.
                    let other_marker = marker.as_ref()
                        .is_some_and(|marker| *marker != init_marker_of(binder.model(), &owner, &candidate.name));
                    let hidden_between = virtual_in_image && owner != *enclosing
                        && !runtime_finds_member(binder, &owner, &interface, |member| {
                            member.name == slot.name && matches(member)
                        });
                    if other_marker || hidden_between || (!virtual_in_image && (input || owner != *enclosing)) {
                        forwarder = Some(forwarders.len());
                        forwarders.push(InterfaceForwarder {
                            interface: interface.clone(),
                            owner: owner.clone(),
                            slot: slot.clone(),
                            declaration_indices: alloc::vec![index],
                            target_index,
                            target_parameters: candidate.parameters.clone(),
                            virtual_target: candidate.virtual_member,
                        });
                    }
                    found = Some(SlotImplementation {
                        interface: interface.clone(), indices: alloc::vec![index], declaration: slot.clone(),
                        by_method_impl: forwarder.is_some()
                            && (input || other_marker || hidden_between || declared_in_a_reference(binder, &owner)),
                        readonly_target,
                        readonly_declaration,
                        generic_in_source: generic && !declared_in_a_reference(binder, &interface),
                        owner, target_index, target_parameters: candidate.parameters,
                        depth, virtual_in_image, forwarder,
                    });
                    break;
                }
                if implemented_there {
                    break;
                }
                let Some(base) = class.base.as_ref() else { break };
                owner = base.clone();
                depth += 1;
            }
            implementations.extend(found);
        }
    }
    let left_out = map_twins_as_the_bar_maps_them(&implementations, &mut forwarders, version)?;
    Ok(forwarders.into_iter().enumerate()
        .filter(|(position, _)| !left_out.contains(position))
        .map(|(_, forwarder)| forwarder)
        .collect())
}

/// Maps the declarations that share one CLI signature as the language version's bar maps them,
/// and returns the forwarders to leave out. Declarations that differ only by `ref` and `out` once
/// constructed, on one interface or on several the class lists, are one CLI signature: a signature
/// writes either parameter as `BYREF`, and `out` is a flag of the parameter's row (ECMA-335 6th ed
/// II.23.2.10, II.23.1.13). A declaration without a `MethodImpl` row of its own is mapped by .NET
/// to the nearest public virtual method of its signature (ECMA-335 6th ed II.12.2).
///
/// Through C# 7.3 each declaration maps to the method whose formal parameter list is identical,
/// and `ref` and `out` do not match each other (ECMA-334 2nd ed 20.4.2 and 10.6 for C# 1, whose
/// twins come from two interfaces; 4th ed 20.4.2 and 10.6, 5th ed 18.6.5 and 8.6, 6th ed 17.6.5
/// and 7.6, 7th ed 18.6.5 and 7.6). A forwarder of its own gives that, so every forwarder stays;
/// the declarations of a generic member of an interface declared here that two methods leave to
/// .NET are refused, since .NET would run one method for both. From C# 8 the
/// mapping is csc's image's: a nonvirtual method of a referenced class is bridged by a `MethodImpl`
/// row, as a forwarder does, and every other implementation in the compilation is made virtual
/// and its declaration left to .NET, so all of them run the nearest implementation. Their
/// forwarders are left out when that implementation is virtual here too, and call it when it is
/// not. Two nearest implementations in one class that are both virtual leave the forwarders out, and
/// .NET chooses between them as in csc's image; two that are not are refused where a forwarder would
/// have to choose, since the image leaves that choice to .NET.
fn map_twins_as_the_bar_maps_them(
    implementations: &[SlotImplementation], forwarders: &mut Vec<InterfaceForwarder>, version: LanguageVersion,
) -> Result<Vec<usize>, crate::EmitError> {
    let mut left_out = Vec::new();
    let distinct = |members: &[&SlotImplementation]| {
        let mut targets: Vec<(&TypeSymbol, usize)> = Vec::new();
        for member in members {
            if !targets.contains(&(&member.owner, member.target_index)) {
                targets.push((&member.owner, member.target_index));
            }
        }
        targets.len()
    };
    let mut grouped = alloc::vec![false; implementations.len()];
    for (first, leader) in implementations.iter().enumerate() {
        if grouped[first] {
            continue;
        }
        let mut group = Vec::new();
        for (other, member) in implementations.iter().enumerate().skip(first) {
            if !grouped[other]
                && member.declaration.name == leader.declaration.name
                && (member.declaration.parameter_modes == leader.declaration.parameter_modes
                    || ref_out_twins(&leader.declaration.parameter_modes, &member.declaration.parameter_modes))
                && member.readonly_declaration == leader.readonly_declaration
                && leader.declaration.matches_signature(
                    &member.declaration.method_parameters, &member.declaration.parameters, &member.declaration.return_type,
                )
            {
                grouped[other] = true;
                group.push(member);
            }
        }
        if version < LanguageVersion::CSharp8 {
            let left_to_dotnet: Vec<&SlotImplementation> = group.iter().copied()
                .filter(|member| member.forwarder.is_none() && !member.by_method_impl)
                .collect();
            if distinct(&left_to_dotnet) > 1 && group.iter().any(|member| member.generic_in_source) {
                return Err(crate::EmitError::Unsupported(
                    "an inherited generic interface implementation whose declarations differ only by ref and out after substitution",
                ));
            }
            continue;
        }
        if group.iter().any(|member| member.readonly_target != member.readonly_declaration) {
            continue;
        }
        let unbridged: Vec<&SlotImplementation> = group.into_iter().filter(|member| !member.by_method_impl).collect();
        if distinct(&unbridged) < 2 {
            continue;
        }
        let depth = unbridged.iter().map(|member| member.depth).min().unwrap_or_default();
        let nearest: Vec<&SlotImplementation> = unbridged.iter().copied().filter(|member| member.depth == depth).collect();
        if distinct(&nearest) > 1 {
            if nearest.iter().all(|member| member.virtual_in_image) {
                left_out.extend(unbridged.iter().filter_map(|member| member.forwarder));
                continue;
            }
            if unbridged.iter().any(|member| member.forwarder.is_some()) {
                return Err(crate::EmitError::Unsupported(
                    "an inherited generic interface implementation whose declarations differ only by ref and out after substitution",
                ));
            }
            continue;
        }
        let target = nearest[0];
        if target.virtual_in_image {
            left_out.extend(unbridged.iter().filter_map(|member| member.forwarder));
            continue;
        }
        for member in &unbridged {
            if let Some(position) = member.forwarder {
                let forwarder = &mut forwarders[position];
                forwarder.owner = target.owner.clone();
                forwarder.target_index = target.target_index;
                forwarder.target_parameters = target.target_parameters.clone();
            } else {
                forwarders.push(InterfaceForwarder {
                    interface: member.interface.clone(),
                    owner: target.owner.clone(),
                    slot: member.declaration.clone(),
                    declaration_indices: member.indices.clone(),
                    target_index: target.target_index,
                    target_parameters: target.target_parameters.clone(),
                    virtual_target: false,
                });
            }
        }
    }
    Ok(left_out)
}

/// Whether the runtime itself finds the member of `owner`, a base class, for a class that lists
/// `interface` again. It searches a base class that lists the interface, and one above which no class
/// does, but not a class between, which can hide the older implementation (ECMA-335 6th ed II.12.2,
/// Implementing virtual methods on interfaces). C# takes the nearest member (ECMA-334 4th ed 20.4.4,
/// Interface re-implementation). An override answers wherever the member it overrides is found.
fn runtime_finds_member(
    binder: &Binder, owner: &TypeSymbol, interface: &TypeSymbol, same: impl Fn(&InterfaceSlot) -> bool,
) -> bool {
    let lists = |class: &TypeSymbol| declared_interface_closure(binder, class).contains(interface);
    let mut classes: Vec<TypeSymbol> = Vec::new();
    let mut next = Some(owner.clone());
    while let Some(class) = next {
        if classes.contains(&class) {
            break;
        }
        next = binder.model().get_by_symbol(&class).and_then(|info| info.base.clone());
        classes.push(class);
    }
    for (depth, class) in classes.iter().enumerate() {
        let Some(info) = binder.model().get_by_symbol(class) else { return true };
        let Some(member) = interface_slots(&info).into_iter()
            .find(|member| member.explicit_interface.is_none() && !member.is_static && same(member))
        else {
            continue;
        };
        if lists(class) || !classes[depth + 1..].iter().any(lists) {
            return true;
        }
        if !member.is_override {
            return false;
        }
    }
    false
}

/// The marker in the signature of `slot`, the accessor at `index` of an interface, where it is an
/// `init` setter. The definition has the accessor's row, so the question is asked of it.
fn slot_init_marker(
    binder: &Binder, tokens: &Tokens, interface: &TypeSymbol, index: usize, slot: &InterfaceSlot,
) -> Option<InitMarker> {
    if !slot.name.starts_with("set_") || !slot.return_type.is_void() || !slot.method_parameters.is_empty() {
        return None;
    }
    let definition = match interface {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        _ => interface.clone(),
    };
    let info = binder.model().get_by_symbol(&definition)?;
    let declared = interface_slots(&info).into_iter().nth(index)?;
    is_init_setter(tokens, &definition, &declared.name, &declared.parameters)
        .then(|| init_marker_of(binder.model(), &definition, &declared.name))
}

/// Whether `owner`'s definition was read from a reference rather than declared in this compilation.
fn declared_in_a_reference(binder: &Binder, owner: &TypeSymbol) -> bool {
    let definition = match owner {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        _ => owner.clone(),
    };
    binder.model().get_by_symbol(&definition).is_some_and(|info| info.is_external)
}

/// Whether two parameter lists of the same types differ only where one passes by `ref` and the other
/// by `out`: two signatures in C# (ECMA-334 2nd and 4th ed 10.6, 5th ed 8.6, 6th and 7th ed 7.6),
/// and one in the CLI, which writes both as `BYREF` (ECMA-335 6th ed II.23.2.10).
fn ref_out_twins(a: &[ParameterMode], b: &[ParameterMode]) -> bool {
    a.len() == b.len()
        && a != b
        && a.iter().zip(b).all(|(x, y)| {
            x == y || matches!((x, y), (ParameterMode::Ref, ParameterMode::Out) | (ParameterMode::Out, ParameterMode::Ref))
        })
}

/// Whether the inherited method a forwarder would call is virtual in the image, so that the runtime
/// maps the interface member to it by name and signature (ECMA-335 6th ed II.12.2) and no
/// forwarder is needed.
///
/// A referenced method's flags are its metadata's, which `virtual_member` already reads. A method
/// declared here was made virtual by `member_slot_flags` when its own class was emitted, and that
/// decision was taken on the class's DEFINITION, so the same question is asked of the definition
/// here.
fn inherited_target_is_virtual(
    binder: &Binder, owner: &TypeSymbol, target_index: usize, candidate: &InterfaceSlot,
) -> bool {
    if candidate.virtual_member {
        return true;
    }
    if candidate.parameter_modes.contains(&ParameterMode::In) {
        return false;
    }
    let definition = match owner {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        _ => owner.clone(),
    };
    let Some(info) = binder.model().get_by_symbol(&definition) else {
        return false;
    };
    if info.is_external {
        return false;
    }
    interface_slots(&info).into_iter().nth(target_index).is_some_and(|declared| {
        binder.method_implements_interface(&definition, &declared.name, &declared.method_parameters, &declared.parameters)
    })
}

/// A nonvirtual inherited member needs a virtual forwarding slot on a class that
/// names its interface. Calling the inherited member directly preserves hiding.
fn emit_inherited_interface_forwarders(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
) -> Result<(), crate::EmitError> {
    let forwarders = inherited_interface_forwarders(binder, tokens, enclosing)?;
    for InterfaceForwarder {
        interface, owner, slot, declaration_indices, target_index, target_parameters, virtual_target,
    } in forwarders {
        let input = slot.parameter_modes.contains(&ParameterMode::In);
        let readonly_declaration = declaration_indices.iter().any(|&index| {
            member_returns_readonly_ref(binder, tokens, &interface, index, &slot.name)
        });
        let readonly_target = member_returns_readonly_ref(binder, tokens, &owner, target_index, &slot.name);
        if !input && !slot.method_parameters.is_empty() && readonly_declaration != readonly_target {
            return Err(crate::EmitError::Unsupported("a generic interface forwarder to a ref readonly return"));
        }
        if readonly_declaration != readonly_target {
            return Err(crate::EmitError::Unsupported("an interface forwarder whose ref readonly return differs from its target's"));
        }
        for ty in slot.parameters.iter().chain(core::iter::once(&slot.return_type)) {
            mint_type_token(image, tokens, ty);
        }
        mint_named_type_token(&owner, image, tokens);
        let mut parameters: Vec<_> = slot.parameters.iter()
            .map(|ty| type_sig(tokens, ty)).collect::<Result<_, _>>()?;
        let arity = slot.method_parameters.len();
        // Both signatures carry the read-only return modifier. Only the bridge
        // carries the input modifiers, so form the reference to the nonvirtual
        // target first (ECMA-335 1st ed II.7.1.1, modreq and modopt).
        let mut return_sig = type_sig(tokens, &slot.return_type)?;
        if readonly_declaration {
            return_sig = readonly_ref_sig(image, tokens, return_sig);
        }
        // The member that is called and the interface's can name two types as the marker of `init`.
        let marker = declaration_indices.first()
            .and_then(|&index| slot_init_marker(binder, tokens, &interface, index, &slot));
        let mut bridge_return = return_sig.clone();
        if let Some(marker) = &marker {
            bridge_return = init_setter_return_type(image, tokens, bridge_return, marker);
            let called = init_marker_of(binder.model(), &owner, &slot.name);
            return_sig = init_setter_return_type(image, tokens, return_sig, &called);
        }
        let key = lamella_binder::symbols::metadata_type_name(&slot.name, arity);
        // An input bridge can call a member of its own generic type. The
        // MemberRef names that type with its enclosing type arguments and
        // the member's open signature (ECMA-335 3rd ed II.9.8, Signatures and binding).
        let owner = if (input || marker.is_some()) && owner == *enclosing {
            self_type_symbol(tokens, enclosing)
        } else {
            owner
        };
        let definition = if let TypeSymbol::Instantiation { definition, arguments } = &owner {
            constructed_slot_ref(
                image, binder, tokens, &owner, definition, arguments, target_index,
            )?
        } else if let Some(token) = tokens.method(&owner, &key, &target_parameters) {
            token
        } else {
            let parent = tokens.instruction_type_token(&owner)
                .ok_or(crate::EmitError::Unsupported("an inherited interface target has no type token"))?;
            let signature = interface_method_signature(arity, &parameters, &return_sig);
            let token = image.member_ref(parent, &slot.name, &signature);
            tokens.insert_method(&owner, &key, &target_parameters, token);
            token
        };
        let target = if arity == 0 {
            definition
        } else {
            let arguments: Vec<_> = slot.method_parameters.iter()
                .map(|parameter| TypeSig::MVar(parameter.position)).collect();
            image.method_spec(definition, &method_spec_signature(&arguments))
        };
        let mut code = alloc::vec![Instruction::new(Opcode::Ldarg0, Operand::None)];
        for index in 1..=slot.parameters.len() {
            code.push(Instruction::new(Opcode::Ldarg, Operand::Variable(u16::try_from(index)
                .map_err(|_| crate::EmitError::Unsupported("too many interface forwarding parameters"))?)));
        }
        let call = if virtual_target { Opcode::Callvirt } else { Opcode::Call };
        code.push(Instruction::new(call, Operand::Token(target)));
        code.push(Instruction::new(Opcode::Ret, Operand::None));
        let body = MethodBodyImage {
            max_stack: max_stack(&code).max(1), init_locals: false, local_var_sig: None,
            code: code.into_boxed_slice(), handlers: Box::new([]),
        };
        let bytes = write_method_body(&body)
            .map_err(|_| crate::EmitError::Unsupported("an interface forwarding body could not be written"))?;
        let name = format!("{interface}.{}", slot.name);
        let mut parameter_rows = Vec::new();
        if input {
            apply_input_modifiers(image, tokens, &mut parameters, &slot.parameter_modes);
            let info = binder.model().get_by_symbol(&interface)
                .ok_or(crate::EmitError::Unsupported("an input bridge with no declaring interface"))?;
            let method = declaration_indices.first().and_then(|&index| info.methods.get(index))
                .ok_or(crate::EmitError::Unsupported("an input bridge with no declaring method"))?;
            parameter_rows.extend(method.parameter_info.iter().map(|p| ParamRow::named(p.name.clone())));
            parameter_rows.resize_with(parameters.len(), || ParamRow::named("".into()));
        }
        for &index in &slot.output_parameters {
            if parameter_rows.len() <= index {
                parameter_rows.resize_with(index + 1, || ParamRow::named("".into()));
            }
            parameter_rows[index].flags = PARAM_OUT;
        }
        let signature = interface_method_signature(arity, &parameters, &bridge_return);
        // Two interfaces of one name have two forwarders of one name in the image. The key of the
        // interface's reference tells them apart in the table of methods.
        let image_name = lamella_binder::reference::without_private_keys(name.clone());
        let token = image.add_method(&image_name, &signature, &bytes,
            METHOD_PRIVATE | METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL | METHOD_HIDEBYSIG,
            IL_MANAGED, &parameter_rows);
        if input {
            for (param, mode) in image.method_parameters(token).into_iter().zip(&slot.parameter_modes) {
                if *mode == ParameterMode::In {
                    mark_input_parameter(image, tokens, param);
                }
            }
        }
        if readonly_declaration && (input || arity != 0) {
            mark_readonly_return(image, tokens, token);
        }
        let names: Vec<_> = slot.method_parameters.iter().map(|p| p.name.clone()).collect();
        emit_generic_parameters(image, tokens, token, &names, &slot.constraints);
        let key = lamella_binder::symbols::metadata_type_name(&name, arity);
        tokens.insert_method(enclosing, &key, &slot.parameters, token);
        tokens.record_instance_row(enclosing, &image_name, &slot.parameters);
        for index in declaration_indices {
            emit_interface_override(image, binder, tokens, enclosing, &interface, &slot.name,
                &slot.method_parameters, &slot.parameters, &[], &slot.return_type, Some(index), token)?;
        }
    }
    Ok(())
}

/// The declared name of each parameter, in order -- the `Param` rows (II.22.33) that make up a
/// method's `ParamList` run, so a debugger shows `count` rather than `arg1` and a parameter-targeted
/// attribute has a row to hang off.
fn parameter_names(parameters: &[Parameter]) -> Vec<ParamRow> {
    parameters
        .iter()
        .map(|parameter| ParamRow {
            name: parameter.name.clone(),
            flags: param_flags(parameter.modifier.as_ref()),
        })
        .collect()
}

/// The `ParameterAttributes` a parameter's modifier AND its attributes mean (II.23.1.13).
///
/// **`out` AND `ref` ARE THE SAME SIGNATURE AND DIFFERENT METADATA.** Both encode a byref in the
/// method signature, so the only thing that tells a consumer, a debugger or reflection which one
/// the author wrote is this bit -- and it was never emitted, so every `out` parameter in every
/// assembly this compiler has built has been published as a `ref`.
///
///
///
/// | declaration | flags |
/// |---|---|
/// | `int x` / `ref int x` | `0x0000` |
/// | `out int x` / `[Out] int x` / `[Out] out int x` | `0x0002` |
/// | `[In] int x` / `[In] ref int x` | `0x0001` |
/// | `[In][Out] ref int x` | `0x0003` |
///
///
/// This builder makes rows for the abstract, interface, delegate and P/Invoke paths only; an
/// ordinary method's rows come from [`bound_parameter_names`]. The attribute bits are applied in
/// [`emit_declared_parameter_metadata`], which runs at every site that emits a method from
/// DECLARED parameters and so reaches both, and that function's own doc explains the seam.
fn param_flags(modifier: Option<&ParameterModifier>) -> u16 {
    match modifier {
        Some(ParameterModifier::Out) => PARAM_OUT,
        _ => 0,
    }
}

/// Whether a parameter attribute is PSEUDO-CUSTOM -- consumed into metadata the runtime reads
/// structurally, rather than kept as a `CustomAttribute` row (II.21.2.1).
///
///
fn is_pseudo_custom_parameter_attribute(name: Option<&str>) -> bool {
    matches!(
        name,
        Some(
            "In" | "InAttribute"
                | "Out"
                | "OutAttribute"
                | "MarshalAs"
                | "MarshalAsAttribute"
        )
    )
}

/// The attribute sections that apply to the parameter itself: an untargeted section, and one that
/// names `param`, the parameter's own target (ECMA-334 2nd ed 24.2, 4th ed 24.2, 7th ed 22.3).
/// Each is returned untargeted, so every reader of a parameter's attributes takes both alike.
fn parameter_sections(parameter: &Parameter) -> Vec<AttributeSection> {
    parameter
        .attributes
        .iter()
        .filter(|section| matches!(section.target.as_deref(), None | Some("param")))
        .map(|section| AttributeSection {
            target: None,
            ..section.clone()
        })
        .collect()
}

/// The `ParameterAttributes` bits an `[In]` / `[Out]` on a declaration asks for (II.23.1.13).
///
/// Matched on the LAST name part, so `In`, `InAttribute` and a namespace-qualified
/// `System.Runtime.InteropServices.In` all answer alike -- the rule the surrounding attribute
/// readers use. `sections` are the parameter's own ([`parameter_sections`]).
fn param_attribute_flags(sections: &[AttributeSection]) -> u16 {
    let mut flags = 0u16;
    for section in sections {
        for attribute in &section.attributes {
            match attribute.name.parts.last().map(|part| &**part) {
                Some("In" | "InAttribute") => flags |= PARAM_IN,
                Some("Out" | "OutAttribute") => flags |= PARAM_OUT,
                _ => {}
            }
        }
    }
    flags
}

/// Just the names out of a `Param` row list, for [`emit_body`] -- which builds the frame and has
/// no use for the metadata flags the rows also carry.
fn param_row_names(rows: &[ParamRow]) -> Vec<Box<str>> {
    rows.iter().map(|row| row.name.clone()).collect()
}

/// [`bound_parameter_names`] for a list that CANNOT contain a `ref` or `out` parameter: a property
/// or event accessor's `value`, and an indexer's indices, which C# forbids from being byref at all
/// (CS0631). Naming the reason once beats an unexplained empty slice at four call sites.
fn by_value_parameter_names(parameters: &[(Box<str>, TypeSymbol)]) -> Vec<ParamRow> {
    bound_parameter_names(parameters, &[])
}

/// The names out of a BOUND parameter list -- the `(name, type)` pairs the accessor and body
/// paths build, as against [`parameter_names`]'s syntactic ones.
fn bound_parameter_names(
    parameters: &[(Box<str>, TypeSymbol)],
    passing: &[ParamPassing],
) -> Vec<ParamRow> {
    parameters
        .iter()
        .enumerate()
        .map(|(index, (name, _))| ParamRow {
            name: name.clone(),
            flags: match passing.get(index) {
                Some(ParamPassing::Out) => PARAM_OUT,
                _ => 0,
            },
        })
        .collect()
}

/// Whether `parameters` ends in a `params` array (17.5.1.4). Only the LAST parameter can be one,
/// which is why the marker below has a single row to find -- the last DECLARED parameter, which is
/// not necessarily the last row of the method's run.
fn ends_in_params_array(parameters: &[Parameter]) -> bool {
    parameters
        .last()
        .is_some_and(|parameter| parameter.modifier == Some(ParameterModifier::Params))
}

/// A reader needs both marks to distinguish an input parameter from
/// `[In] ref`, which also sets the direction flag (ECMA-334 7th ed
/// 15.6.2.3, Input parameters, and ECMA-335 1st ed II.22.1.12,
/// `Flags for Params [ParamAttributes]`).
fn mark_input_parameter(image: &mut ImageBuilder, tokens: &mut Tokens, param: Token) {
    image.set_param_flags(param, image.param_flags(param) | PARAM_IN);
    attach_is_readonly(tokens, param);
}

/// Mark each input row and return the types for encoding default values.
/// Lookup needs the byref signature, but the default supplies a value of
/// the referenced type (ECMA-334 7th ed 15.6.2.1, General).
fn mark_declared_inputs(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    rows: &[Token],
    parameters: &[Parameter],
    mut types: Vec<TypeSymbol>,
) -> Vec<TypeSymbol> {
    for ((&param, parameter), ty) in rows.iter().zip(parameters).zip(&mut types) {
        if parameter.modifier == Some(ParameterModifier::In) {
            mark_input_parameter(image, tokens, param);
            if parameter.default_value.is_some() && let TypeSymbol::ByRef(inner) = ty {
                *ty = (**inner).clone();
            }
        }
    }
    types
}

fn mark_lowered_inputs(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    method: Token,
    passing: &[ParamPassing],
) {
    if passing.contains(&ParamPassing::In) {
        for (param, mode) in image.method_parameters(method).into_iter().zip(passing) {
            if *mode == ParamPassing::In {
                mark_input_parameter(image, tokens, param);
            }
        }
    }
}

/// Emits the metadata a method's DECLARED parameters carry beyond their types: the
/// `[ParamArrayAttribute]` marker on a `params` array, and the `Optional`/`HasDefault` bits plus
/// `Constant` row of every optional parameter.
///
/// **ONE FUNCTION AT ONE SET OF SITES, because these are the same question asked twice.** The
/// obvious home for the default looked like `parameter_names`, which builds the `Param` rows -- but
/// it builds them for the ABSTRACT, interface, delegate and P/Invoke paths only; an ordinary
/// method's rows come from `bound_parameter_names` off the BOUND parameter list, which has no
/// syntax to read a default from. Putting the case in one of two builders is how a rule with
/// several implementations gains it in none of them, and the tell here was a 34-row control table
/// in which every form compiled and every flag read `0x0000`.
///
/// This function already ran at every site that emits a method from declared parameters, already
/// had the method token, and already reached back into the finished `Param` run. It is the seam.
///
/// ---
///
///
/// **THIS IS THE ONLY RECORD THAT SURVIVES THE ASSEMBLY BOUNDARY.** `params` is a call-site rule,
/// and a call site in another assembly has nothing but metadata to read: without this row the
/// method's signature says `int[]` and every expanded call against it -- `Add(1, 2, 3)` -- draws
/// CS1501 instead of binding. A single-file program never notices, because there the binder still
/// has the source. Reading the attribute back has always worked -- it is how a BCL `params` method
/// binds -- so the gap was one-sided: a library this compiler produced was one it could not then
/// call in expanded form.
///
/// Silently skipped if `System.ParamArrayAttribute` does not resolve -- a corlib being compiled
/// before that type exists, which is the same lenient posture the other synthesized markers take.
///
/// `member` names the model entry the parameters belong to, which is where their folded default
/// values are read from.
fn emit_declared_parameter_metadata(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method: Token,
    member: DeclaredMember<'_>,
    parameters: &[Parameter],
) {
    if partial_methods::implementation_attributes(image, binder, tokens, enclosing, method, parameters) { return; }
    let rows = image.method_parameters(method);
    // Only the first parameter identifies an extension method
    // (C# 3.0 spec, 10.6.9, Extension methods).
    if parameters.first().is_some_and(|p| p.receiver.is_some()) {
        tokens.pending_extensions.push((method, enclosing.clone()));
    }
    for (index, parameter) in parameters.iter().enumerate() {
        let attribute_flags = param_attribute_flags(&parameter_sections(parameter));
        if attribute_flags == 0 {
            continue;
        }
        let Some(&param) = rows.get(index) else {
            continue;
        };
        image.set_param_flags(param, image.param_flags(param) | attribute_flags);
    }
    for (index, parameter) in parameters.iter().enumerate() {
        let Some(&param) = rows.get(index) else {
            continue;
        };
        if let Some(spec) = interop::marshal_spec(binder, enclosing, &parameter_sections(parameter))
        {
            image.add_field_marshal(param, &spec.encode());
        }
    }
    for (index, parameter) in parameters.iter().enumerate() {
        let Some(&param) = rows.get(index) else {
            continue;
        };
        let sections: Vec<AttributeSection> = parameter_sections(parameter)
            .iter()
            .map(|section| AttributeSection {
                target: None,
                span: section.span,
                attributes: section
                    .attributes
                    .iter()
                    .filter(|attribute| {
                        !is_pseudo_custom_parameter_attribute(
                            attribute.name.parts.last().map(|part| &**part),
                        )
                    })
                    .cloned()
                    .collect(),
            })
            .filter(|section| !section.attributes.is_empty())
            .collect();
        if sections.is_empty() {
            continue;
        }
        emit_attributes(image, binder, tokens, enclosing, param, &sections);
    }
    let signature: Vec<TypeSymbol> = parameters
        .iter()
        .map(|parameter| declared_parameter_symbol(binder, parameter))
        .collect();
    let mut entry_signature = signature.clone();
    entry_signature.extend(member.trailing.cloned());
    let folded: Vec<Option<Literal>> = binder
        .model()
        .get_by_symbol(enclosing)
        .and_then(|info| {
            let declared =
                info.declared_method(member.name, member.type_parameter_count, &entry_signature)?;
            Some(declared.parameter_info.iter().map(|info| info.default.clone()).collect())
        })
        .unwrap_or_default();
    let signature = mark_declared_inputs(image, tokens, &rows, parameters, signature);
    for (index, parameter) in parameters.iter().enumerate() {
        let Some(expr) = &parameter.default_value else {
            continue;
        };
        let Some(&param) = rows.get(index) else {
            continue;
        };
        let mut flags = image.param_flags(param) | PARAM_OPTIONAL;
        let ty = &signature[index];
        let value = folded
            .get(index)
            .cloned()
            .flatten()
            .or_else(|| lamella_binder::fold_parameter_default(expr));
        if let Some(literal) = value {
            if let Some((element, value)) = constant_row(binder.model(), ty, &literal) {
                flags |= PARAM_HAS_DEFAULT;
                image.add_constant(param, element, &value);
            } else if is_decimal_or_nullable(ty) {
                emit_decimal_parameter_attribute(image, tokens, &literal, param);
            }
        }
        image.set_param_flags(param, flags);
    }
    if !ends_in_params_array(parameters) {
        return;
    }
    let Some(&param) = rows.get(parameters.len() - 1) else {
        return;
    };
    let Some(constructor) =
        synthesized_attribute_ctor(image, tokens, "System", "ParamArrayAttribute", &[])
    else {
        return;
    };
    image.add_custom_attribute(param, constructor, &[0x01, 0x00, 0x00, 0x00]);
}

/// The model entry a declared parameter list belongs to, as the declaration pass stored it: its
/// name ([`lamella_binder::declared_member_name`], `.ctor`, `Invoke`, or an indexer accessor's
/// [`lamella_binder::declared_indexer_accessor_name`]), its own type-parameter count, and the
/// synthesized parameter its signature ends in that the declaration does not list -- an indexer
/// setter's `value`.
#[derive(Clone, Copy)]
struct DeclaredMember<'a> {
    name: &'a str,
    type_parameter_count: usize,
    trailing: Option<&'a TypeSymbol>,
}

impl<'a> DeclaredMember<'a> {
    /// A member declaring no type parameters of its own, whose signature is its declared list.
    fn plain(name: &'a str) -> DeclaredMember<'a> {
        DeclaredMember {
            name,
            type_parameter_count: 0,
            trailing: None,
        }
    }
}

/// Each entry describes one bound parameter. The signature needs its passing mode,
/// and the body also needs to know which address belongs to an input receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamPassing {
    ByValue,
    Ref,
    Out,
    In,
}

impl ParamPassing {
    /// Whether the argument slot holds an address.
    fn is_byref(self) -> bool {
        !matches!(self, ParamPassing::ByValue)
    }
}

fn byref_flags(parameters: &[Parameter]) -> Vec<ParamPassing> {
    parameters
        .iter()
        .map(|parameter| match parameter.modifier {
            Some(ParameterModifier::Ref) => ParamPassing::Ref,
            Some(ParameterModifier::Out) => ParamPassing::Out,
            Some(ParameterModifier::In) => ParamPassing::In,
            _ => ParamPassing::ByValue,
        })
        .collect()
}

/// Put the input modifier outside the managed reference on a virtual slot.
/// A caller must name exactly the same signature, including its modifiers
/// (ECMA-335 1st ed II.7.1.1, modreq and modopt).
fn input_signature(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    ty: TypeSig,
    mode: ParamPassing,
    flags: u16,
) -> TypeSig {
    if !mode.is_byref() {
        return ty;
    }
    let reference = TypeSig::ByRef(Box::new(ty));
    if mode == ParamPassing::In && flags & METHOD_VIRTUAL != 0 {
        readonly_ref_sig(image, tokens, reference)
    } else {
        reference
    }
}

fn declared_parameter_sigs(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    parameters: &[Parameter],
    flags: u16,
) -> Result<Vec<TypeSig>, crate::EmitError> {
    parameters.iter().zip(byref_flags(parameters)).map(|(parameter, mode)| {
        let ty = type_sig(tokens, &parameter_value_type(binder, parameter))?;
        Ok(input_signature(image, tokens, ty, mode, flags))
    }).collect()
}

/// Restore the input names when binding a body or a constructor initializer
/// for emission. The parameter types here describe the referents, so only
/// the passing modes distinguish inputs from ordinary value parameters.
fn queue_emitted_inputs(
    binder: &mut Binder,
    params: &[(Box<str>, TypeSymbol)],
    passing: &[ParamPassing],
    returns_readonly_ref: bool,
) {
    let names = params.iter().zip(passing)
        .filter(|(_, mode)| **mode == ParamPassing::In)
        .map(|((name, ..), _)| name.clone())
        .collect();
    binder.set_next_inputs(names, returns_readonly_ref);
}

/// The data a `[DllImport]` attribute carries: the unmanaged library, the native entry-point name
/// (defaulting to the method's own name), and the `ImplMap` MappingFlags (II.23.1.8).
struct DllImport {
    library: String,
    entry_point: String,
    mapping_flags: u16,
}

/// Reads a `[DllImport("lib", EntryPoint = "...")]` among a method's attributes. CharSet /
/// CallingConvention / SetLastError are not read yet -- the default MappingFlags (Winapi calling
/// convention; the runtime marshals strings as the platform default) suffice for a first P/Invoke.
fn find_dll_import(method_name: &str, attributes: &[AttributeSection]) -> Option<DllImport> {
    for section in attributes {
        for attribute in &section.attributes {
            let last = attribute.name.parts.last()?;
            if &**last != "DllImport" && &**last != "DllImportAttribute" {
                continue;
            }
            let library = attribute.arguments.iter()
                .filter_map(AttributeArgument::constructor_argument)
                .find_map(string_literal_value)?;
            let entry_point = attribute
                .arguments
                .iter()
                .find_map(|argument| match argument {
                    AttributeArgument::Named { name, value } if &**name == "EntryPoint" => {
                        string_literal_value(value)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| String::from(method_name));
            return Some(DllImport {
                library,
                entry_point,
                mapping_flags: 0x0102,
            });
        }
    }
    None
}

/// The `MethodImplAttributes` (II.23.1.11) a `[MethodImpl(...)]` on a declaration asks for, or 0
/// when it carries none -- which is the default `IL | Managed`.
///
/// **`MethodImplOptions` AND `MethodImplAttributes` ARE THE SAME NUMBERS**, deliberately so: the
/// BCL enum a program writes is the metadata mask a compiler emits, value for value. So the
/// positional argument is read by NAME and mapped to its documented value rather than bound, which
/// is what the surrounding attribute readers do and what keeps this out of the binder.
///
/// `Synchronized` is the one with runtime behavior a program can observe -- the CLR takes a monitor
/// on `this` (or on the type, for a static method) around the body -- and it is what
/// `synchronized-runtime` measures by contending the lock from a second thread.
///
/// `PreserveSig` is not recognized here, and it is not a no-op being skipped: it changes how a
/// signature is marshalled, so emitting the bit without the marshalling it implies would be a worse
/// answer than refusing it.
fn method_impl_flags(attributes: &[AttributeSection]) -> u16 {
    let mut flags = 0u16;
    for section in attributes {
        if section.target.is_some() {
            continue;
        }
        for attribute in &section.attributes {
            let last = attribute.name.parts.last().map(|part| &**part);
            if last != Some("MethodImpl") && last != Some("MethodImplAttribute") {
                continue;
            }
            if let Some(expr) = attribute.arguments.first().and_then(AttributeArgument::constructor_argument) {
                flags |= method_impl_option_value(expr);
            }
        }
    }
    flags
}

/// One `MethodImplOptions` operand -- a member access (`MethodImplOptions.Synchronized`), an
/// integer, or an `|` of them, which is how the combined form is written.
fn method_impl_option_value(expr: &Expr) -> u16 {
    match &expr.kind {
        ExprKind::Parenthesized(inner) => method_impl_option_value(inner),
        ExprKind::Binary {
            operator: lamella_syntax::ast::BinaryOperator::BitwiseOr,
            left,
            right,
        } => method_impl_option_value(left) | method_impl_option_value(right),
        ExprKind::Literal(Literal::Integer { value, .. }) => *value as u16,
        ExprKind::MemberAccess { name, .. } => match &**name {
            "Unmanaged" => 0x0004,
            "NoInlining" => 0x0008,
            "ForwardRef" => 0x0010,
            "Synchronized" => 0x0020,
            "NoOptimization" => 0x0040,
            "AggressiveInlining" => 0x0100,
            "InternalCall" => 0x1000,
            _ => 0,
        },
        _ => 0,
    }
}

/// The text of a string-literal expression (a `[DllImport]` library / entry point), else `None`.
fn string_literal_value(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Literal(Literal::String(units)) => Some(String::from_utf16_lossy(units)),
        _ => None,
    }
}

/// With native interop enabled, emit the managed signature of a `[DllImport]` method
/// and map it to the native entry point (ECMA-335 1st ed II.20.2.1, Pseudo Custom
/// Attributes). An input parameter still takes a reference in that signature
/// (ECMA-334 7th ed 15.6.2.3, Input parameters).
fn emit_pinvoke_method(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    modifiers: &[Modifier],
    name: &str,
    return_type: &TypeRef,
    parameters: &[Parameter],
    attributes: &[AttributeSection],
) -> Result<Token, crate::EmitError> {
    let Some(dll_import) = find_dll_import(name, attributes) else {
        return Err(crate::EmitError::Unsupported(
            "an extern method without a [DllImport] is not lowered",
        ));
    };
    if !tokens.native_interop() {
        return Err(crate::EmitError::Unsupported(
            "[DllImport] (P/Invoke) needs native interop, which is off -- pass lcsc /native-interop",
        ));
    }
    let flags =
        member_visibility(modifiers) | METHOD_STATIC | METHOD_HIDEBYSIG | METHOD_PINVOKE_IMPL;
    let parameter_sigs = declared_parameter_sigs(image, binder, tokens, parameters, flags)?;
    let return_sig = type_sig(tokens, &binder.canonicalize(&bind_type(return_type)))?;
    let signature = if bodyless_input_vararg(image, binder, tokens, enclosing, name, parameters) {
        vararg_method_signature(false, &parameter_sigs, &return_sig)
    } else {
        method_signature(false, &parameter_sigs, &return_sig)
    };
    let method = image.add_pinvoke_method(name, &signature, flags, &parameter_names(parameters));
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        enclosing,
        method,
        DeclaredMember::plain(name),
        parameters,
    );
    let module_ref = image.add_module_ref(&dll_import.library);
    image.add_impl_map(method, dll_import.mapping_flags, &dll_import.entry_point, module_ref);
    Ok(method)
}

/// Emits an explicit constructor as an instance `.ctor`. A class constructor chains to
/// `base_ctor` first (`ldarg.0; call base..ctor`); a struct (`base_ctor` is `None`)
/// has no base constructor and just initializes its fields through `this`. `new T(args)`
/// lowers to `newobj` of the token this records.
#[allow(clippy::too_many_arguments)]
fn emit_constructor(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    tokens: &mut Tokens,
    declaration: &TypeDecl,
    modifiers: &[Modifier],
    parameters: &[Parameter],
    is_vararg: bool,
    initializer: Option<&ConstructorInitializer>,
    body: &lamella_syntax::ast::Stmt,
    base_ctor: Option<Token>,
    header_span: Option<Span>,
    debug: Option<&DebugContext>,
    parts: Option<&[PartialPart<'_>]>,
) -> Result<Token, crate::EmitError> {
    let params: Vec<(Box<str>, TypeSymbol)> = parameters
        .iter()
        .map(|parameter| {
            (
                parameter.name.clone(),
                binder.canonicalize(&bind_type(&parameter.ty)),
            )
        })
        .collect();
    let implicit_base = if initializer.is_none() && base_ctor.is_some() {
        implicit_base_chain(image, binder, tokens, enclosing, header_span.unwrap_or(declaration.span))?
    } else {
        None
    };
    let base_prologue = || match &implicit_base {
        Some((ctor, arguments, spilled)) => Some(ConstructorPrologue {
            ctor: *ctor,
            span: header_span,
            arguments: arguments.clone(),
            spilled: spilled.clone(),
            leading_body: 0,
            zero_initialize: None,
        }),
        None => base_ctor.map(|ctor| ConstructorPrologue {
            ctor,
            span: header_span,
            arguments: Vec::new(),
            spilled: Vec::new(),
            leading_body: 0,
            zero_initialize: None,
        }),
    };
    let zero_initialize = match initializer {
        Some(init)
            if init.kind == ConstructorInitializerKind::This
                && init.arguments.is_empty()
                && tokens.is_struct(enclosing) =>
        {
            self_type_token(image, tokens, enclosing)
        }
        _ => None,
    };
    if let Some(ty) = zero_initialize {
        let prologue = ConstructorPrologue {
            ctor: image.object_ctor(),
            span: initializer.map(|init| init.span),
            arguments: Vec::new(),
            spilled: Vec::new(),
            leading_body: 0,
            zero_initialize: Some(ty),
        };
        let ctor = emit_method_body(
            image,
            binder,
            tokens,
            enclosing,
            &[],
            &[],
            ".ctor",
            &TypeSymbol::Special(SpecialType::Void),
            &params,
            &byref_flags(parameters),
            body,
            false,
            false,
            is_vararg,
            ctor_flags(modifiers),
            Some(&prologue),
            debug,
        )?;
        emit_declared_parameter_metadata(
            image,
            binder,
            tokens,
            enclosing,
            ctor,
            DeclaredMember::plain(".ctor"),
            parameters,
        );
        return Ok(ctor);
    }
    let mut prologue = match initializer {
        Some(init) => {
            let written: Vec<_> = parameters.iter()
                .map(|p| (p.name.clone(), bind_type(&p.ty)))
                .collect();
            queue_emitted_inputs(binder, &params, &byref_flags(parameters), false);
            let (method, arguments, spilled) = binder
                .bind_chain_with_parameters(enclosing, &written, parameters, init)
                .ok_or(crate::EmitError::Unsupported(
                    "a constructor initializer chain that did not resolve",
                ))?;
            binder.select_initializer_locals(init);
            let ctor = constructor_chain_token(image, tokens, &method)
                .ok_or(crate::EmitError::Unsupported(
                    "a resolved constructor initializer has no method token",
                ))?;
            Some(ConstructorPrologue {
                ctor,
                span: Some(init.span),
                arguments,
                spilled,
                leading_body: 0,
                zero_initialize: None,
            })
        }
        None => base_prologue(),
    };
    let chains_to_this = matches!(
        initializer.map(|init| &init.kind),
        Some(ConstructorInitializerKind::This)
    );
    // A record class's copy constructor skips instance field and property initializers
    // (C# 9.0 proposal, Records, Copy and Clone members).
    let role = records::record_constructor_role(declaration, body);
    let record_copy = role == Some(lamella_syntax::parser::records::RecordRole::Copy);
    let (initializers, contexts) = if chains_to_this || record_copy {
        (Vec::new(), Vec::new())
    } else {
        initializers_of_every_part(binder, declaration, parts, debug, |_, part| {
            field_initializer_statements(part)
        })
    };
    let (initializers, contexts, tail) = records::record_initializer_statements(role, body, initializers, contexts);
    let body = tail.as_ref().unwrap_or(body);
    if let Some(prologue) = prologue.as_mut() {
        if !chains_to_this {
            prologue.leading_body = initializers.len();
        }
    }
    let initializer_count = initializers.len();
    let body = if initializers.is_empty() {
        body.clone()
    } else {
        let mut statements = initializers;
        statements.push(body.clone());
        Stmt::new(StmtKind::Block(statements), body.span)
    };
    if !contexts.is_empty() {
        binder.set_next_method_statement_contexts(contexts);
    }
    let positional_record = role == Some(lamella_syntax::parser::records::RecordRole::Primary);
    if !positional_record {
        binder.set_next_method_initializer_statements(initializer_count);
    }
    let ctor = emit_method_body(
        image,
        binder,
        tokens,
        enclosing,
        &[],
        &[],
        ".ctor",
        &TypeSymbol::Special(SpecialType::Void),
        &params,
        &byref_flags(parameters),
        &body,
        false,
        false,
        is_vararg,
        ctor_flags(modifiers),
        prologue.as_ref(),
        debug,
    )?;
    emit_declared_parameter_metadata(
        image,
        binder,
        tokens,
        enclosing,
        ctor,
        DeclaredMember::plain(".ctor"),
        parameters,
    );
    Ok(ctor)
}

/// Emits a destructor in the virtual slot introduced by `System.Object.Finalize`
/// (ECMA-334 2nd ed 17.12, Destructors). Its attributes attach to the returned method.
fn emit_destructor(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    enclosing: &TypeSymbol,
    tokens: &mut Tokens,
    base_class: Option<&TypeSymbol>,
    body: Option<&lamella_syntax::ast::Stmt>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let void = TypeSymbol::Special(SpecialType::Void);
    let object = TypeSymbol::Special(SpecialType::Object);
    let is_root = enclosing == &object;
    let flags = if is_root {
        FINALIZE_FLAGS | METHOD_NEWSLOT
    } else {
        FINALIZE_FLAGS
    };
    let finalize = if let Some(body) = body {
        let bound =
            binder.bind_method(Some(enclosing.clone()), "Finalize", void.clone(), &[], &[], false, false, body);
        let base = (!is_root).then(|| base_finalizer_reference(base_class, binder, tokens));
        let bound = wrap_finalizer(bound, base, tokens.language_version);
        emit_bound_body(
            image,
            tokens,
            enclosing,
            &[],
            &[],
            "Finalize",
            &void,
            &[],
            &[],
            &bound,
            false,
            false,
            flags,
            None,
            debug,
        )?
    } else {
        emit_bodyless_special_member(
            image, binder, tokens, enclosing, "Finalize", &void, &[], false, flags,
        )?
    };
    if is_root {
        return Ok(finalize);
    }
    let class = tokens
        .type_token(enclosing)
        .ok_or(crate::EmitError::Unsupported(
            "a destructor on a type with no metadata token",
        ))?;
    let declaration = match tokens.method(&object, "Finalize", &[]) {
        Some(token) => token,
        None => {
            let signature = method_signature(true, &[], &type_sig(tokens, &void)?);
            let type_ref = image.type_ref("System", "Object");
            let member_token = image.member_ref(type_ref, "Finalize", &signature);
            tokens.insert_method(&object, "Finalize", &[], member_token);
            member_token
        }
    };
    image.add_method_impl(class, finalize, declaration);
    Ok(finalize)
}

/// The base type's `Finalize` a destructor chains to (17.12): the NEAREST base up the chain that
/// declares one, otherwise `System.Object::Finalize`, the finalizer every reference type
/// ultimately inherits.
///
/// **THE WALK IS THE WHOLE POINT, BECAUSE THE DIRECT BASE IS NOT ENOUGH.** For
/// `Derived : Intermediate : Base` where only `Derived` and `Base` declare a destructor, `Derived`
/// chains to `Base`: testing the direct base alone and falling back to `System.Object` would run the
/// derived finalizer and never the base one.
///
/// A class with no destructor is not a break in the chain -- it simply contributes no body, and the
/// finalizer it inherits is still the one below it.
///
/// A base class from a referenced assembly has no token in this compilation, so the walk asks its
/// imported members whether it declares a destructor ([`declares_referenced_destructor`]).
fn base_finalizer_reference(
    base_class: Option<&TypeSymbol>,
    binder: &Binder,
    tokens: &Tokens,
) -> lamella_binder::MethodReference {
    let mut declaring_type = TypeSymbol::Special(SpecialType::Object);
    let mut visited: alloc::vec::Vec<TypeSymbol> = Vec::new();
    let mut current = base_class.cloned();
    while let Some(ty) = current {
        if visited.contains(&ty) {
            break;
        }
        visited.push(ty.clone());
        let info = binder.model().get_by_symbol(&ty);
        let definition = match &ty {
            TypeSymbol::Instantiation { definition, arguments } => {
                lamella_binder::definition_symbol(definition, arguments.len())
            }
            _ => ty.clone(),
        };
        if tokens.method(&definition, "Finalize", &[]).is_some()
            || info.as_deref().is_some_and(declares_referenced_destructor)
        {
            declaring_type = ty;
            break;
        }
        current = info.and_then(|info| info.base.clone());
    }
    let declaring_instantiation = binder
        .declaring_instantiation_of(&declaring_type, "Finalize", &[])
        .or_else(|| source_destructor_instantiation(binder, &declaring_type));
    lamella_binder::MethodReference {
        declaring_type,
        name: "Finalize".into(),
        parameters: Vec::new(),
        return_type: TypeSymbol::Special(SpecialType::Void),
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation,
    }
}

/// The open declaration of the destructor of a generic class declared in this program, for a base
/// call named through one of its constructions: no parameters and a `void` result, under the
/// definition's type parameters. `None` for a type that is not constructed or whose definition is
/// not in the model.
fn source_destructor_instantiation(
    binder: &Binder,
    declaring: &TypeSymbol,
) -> Option<Box<lamella_binder::TypeInstantiation>> {
    let TypeSymbol::Instantiation { definition, arguments } = declaring else {
        return None;
    };
    let open = binder
        .model()
        .get_by_symbol(&lamella_binder::definition_symbol(definition, arguments.len()))?;
    Some(Box::new(lamella_binder::TypeInstantiation {
        type_parameters: open.type_parameters.clone(),
        parameters: Vec::new(),
        return_type: TypeSymbol::Special(SpecialType::Void),
        return_required_modifiers: Vec::new(),
    }))
}

/// Whether a class from a referenced assembly declares the method a destructor compiles to: an
/// instance `Finalize` with no parameters, no type parameters and a `void` result, which overrides
/// the slot `System.Object.Finalize` introduces (ECMA-334 2nd ed 17.12, Destructors). Such a class
/// has no token in this compilation, so the chain walk asks its imported members instead.
/// `System.Object.Finalize` itself introduces the slot and overrides nothing, so the walk passes it
/// and ends at the default reference.
fn declares_referenced_destructor(info: &lamella_binder::TypeInfo) -> bool {
    info.is_external
        && info.methods.iter().any(|method| {
            &*method.name == "Finalize"
                && method.is_override
                && !method.is_static
                && method.parameters.is_empty()
                && method.type_parameters.is_empty()
                && method.return_type.is_void()
        })
}

/// Runs the base destructor, if any, after the body. Under ECMA-334 2nd ed
/// 23.3, How exceptions are handled, the whole chain must finish even when an
/// exception escapes a destructor. The outer catch covers both the body and the
/// base call. ECMA-334 4th ed 23.3, How exceptions are handled, leaves the
/// effect of an uncaught finalizer exception unspecified.
fn wrap_finalizer(
    body: BoundStmt,
    base: Option<lamella_binder::MethodReference>,
    version: LanguageVersion,
) -> BoundStmt {
    let span = body.span;
    let body = match base {
        Some(base) => BoundStmt {
            kind: BoundStmtKind::Try {
                body: Box::new(body),
                catches: Vec::new(),
                finally: Some(Box::new(base_finalizer_call(base, span))),
            },
            span,
        },
        None => body,
    };
    if version != LanguageVersion::CSharp1 {
        return body;
    }
    BoundStmt {
        kind: BoundStmtKind::Try {
            body: Box::new(body),
            catches: alloc::vec![lamella_binder::BoundCatch {
                exception_type: None,
                name: None,
                filter: None,
                body: Box::new(BoundStmt {
                    kind: BoundStmtKind::Empty,
                    span,
                }),
                span,
            }],
            finally: None,
        },
        span,
    }
}

fn base_finalizer_call(base: lamella_binder::MethodReference, span: Span) -> BoundStmt {
    let receiver = BoundExpr {
        kind: BoundExprKind::Base,
        ty: base.declaring_type.clone(),
    };
    let callee = BoundExpr {
        kind: BoundExprKind::MethodGroup {
            receiver_is_explicit: false,
            receiver: Box::new(receiver),
            name: "Finalize".into(),
        },
        ty: TypeSymbol::Error,
    };
    let call = BoundExpr {
        kind: BoundExprKind::Call {
            callee: Box::new(callee),
            arguments: Vec::new(),
            method: Some(base),
        },
        ty: TypeSymbol::Special(SpecialType::Void),
    };
    BoundStmt {
        kind: BoundStmtKind::Expression(call),
        span,
    }
}

/// Binds a method body, lowers it to CIL, and adds the `MethodDef`, returning its
/// token. Shared by ordinary methods, constructors' callers, and property
/// accessors -- the parameters and return are already bound symbols.
#[allow(clippy::too_many_arguments)]
/// Wraps `return_sig` in `modreq(System.Runtime.CompilerServices.IsExternalInit)` when the caller
/// marked the member being emitted as an `init` accessor, and CONSUMES the mark.
///
/// **THE ONE PLACE THE MARK IS READ**, so an `init` accessor cannot be emitted down one path with
/// the modifier and down another without it -- both signature paths in `emit_method_body` (the
/// async stub and the ordinary one) call this, and each takes the mark or leaves it clear.
///
/// A modifier this build cannot MINT is dropped rather than faked: the type comes from the corlib
/// in scope, and a compilation with no such type has nothing to name. That is the only silent
/// path, and it is the same one every synthesized attribute takes.
fn apply_init_only_modifier(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    return_sig: TypeSig,
) -> Result<TypeSig, crate::EmitError> {
    let Some(marker) = tokens.next_init_marker.take() else {
        return Ok(return_sig);
    };
    Ok(init_setter_return_type(image, tokens, return_sig, &marker))
}

/// The return type of a setter, with the marker of an `init` one.
fn setter_return_type(image: &mut ImageBuilder, tokens: &mut Tokens, marker: Option<&InitMarker>) -> TypeSig {
    match marker {
        Some(marker) => init_setter_return_type(image, tokens, TypeSig::Void, marker),
        None => TypeSig::Void,
    }
}

/// The marker in the signature of `setter`, a setter of `owner`. A library can declare the type itself,
/// and a setter that overrides one of a library has the modifiers of that one.
fn init_marker_of(model: &Model, owner: &TypeSymbol, setter: &str) -> InitMarker {
    model.init_marker_library(owner, setter).map_or(InitMarker::Program, |library| InitMarker::Library(library.into()))
}

/// The marker of an `init` setter that `enclosing` declares. An explicit implementation has the
/// signature of the interface's setter.
fn declared_init_marker(
    binder: &Binder, enclosing: &TypeSymbol, explicit_interface: Option<&TypeRef>, setter: &str,
) -> InitMarker {
    match explicit_interface {
        Some(interface) => init_marker_of(binder.model(), &binder.canonicalize(&bind_type(interface)), setter),
        None => init_marker_of(binder.model(), enclosing, setter),
    }
}

// Keep the required modifier on the interface setter, its implementation
// and calls across assemblies. Signatures that differ by a custom modifier
// do not match (ECMA-335 1st ed II.7.1.1, modreq and modopt).
fn init_setter_return_type(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    return_sig: TypeSig,
    marker: &InitMarker,
) -> TypeSig {
    let (namespace, name) = ("System.Runtime.CompilerServices", "IsExternalInit");
    let modifier = match marker {
        InitMarker::Program => {
            let marker = named_symbol(namespace, name);
            mint_named_type_token(&marker, image, tokens);
            tokens.type_token(&marker)
        }
        InitMarker::Library(library) => {
            // The writer keeps one assembly for each name. This one reference goes to another.
            let full = joined_name(namespace, name);
            let usual = tokens.constant_model.get(namespace, name).and_then(|info| info.assembly.clone());
            image.set_type_assembly(&full, library);
            let token = image.type_ref(namespace, name);
            image.set_type_assembly(&full, usual.as_deref().unwrap_or("mscorlib"));
            Some(token)
        }
    };
    let Some(modifier) = modifier else {
        return return_sig;
    };
    TypeSig::Modified {
        modifier,
        inner: Box::new(return_sig),
    }
}

/// Wraps a `ref readonly T` return in its `modreq`, when the member being emitted was written that
/// way. The sibling of [`apply_init_only_modifier`], and deliberately the same shape.
///
/// **`ref readonly T` IS `T&` PLUS A REQUIRED MODIFIER ON
/// `System.Runtime.InteropServices.InAttribute`** (II.23.2.7), applied OUTSIDE the byref so the blob
/// reads modifier-then-type -- the same order `mint_instantiated_member_ref` writes when it
/// REPRODUCES one from an imported signature, which is the encoding that made `ReadOnlySpan<T>`'s
/// indexer resolve where a bare `!0&` matched nothing. One encoding, proven against full .NET
/// metadata from the consuming side, now used from the declaring side too.
///
/// The modifier NAMES a type, so the type has to exist: a reference set that does not declare
/// `InAttribute` cannot express the feature at all, and the modifier is then left off rather
/// than a fabricated reference being minted.
/// Every required modifier a member's RETURN can carry, applied in one place.
///
///
///
/// **CALL IT WHILE THIS METHOD IS THE LAST ONE ADDED.** `add_return_param` appends to the `Param`
/// table, and a `MethodDef`'s parameter run is read as "from my `ParamList` to the next method's" --
/// so a row added after another method exists lands in that method's run instead.
/// The return `TypeSig` of a BODYLESS member -- abstract, or on an interface -- with the
/// `ref readonly` modifier applied when the declaration carries one.
///
fn bodyless_return_sig(
    return_type: &TypeRef,
    sig: TypeSig,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> TypeSig {
    if is_readonly_ref(return_type) {
        readonly_ref_sig(image, tokens, sig)
    } else {
        sig
    }
}

/// The method marker tells callers in another assembly when they can
/// use the original receiver (C# 8.0 proposal, Readonly Instance Members,
/// Design). Consult the merged type because another part of a partial
/// struct can provide the marker for the entire type.
fn mark_readonly_member(
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method: Token,
    readonly: bool,
) {
    if readonly && tokens.language_version >= LanguageVersion::CSharp8
        && binder.model().get_by_symbol(enclosing).is_some_and(|info| {
            info.kind == lamella_binder::TypeKind::Struct && !info.is_readonly_struct()
        })
    {
        attach_is_readonly(tokens, method);
    }
}

fn mark_readonly_return(image: &mut ImageBuilder, tokens: &mut Tokens, method: Token) {
    let _ = method;
    let return_param = image.add_return_param();
    attach_is_readonly(tokens, return_param);
}

/// Attaches `[System.Runtime.CompilerServices.IsReadOnlyAttribute]` to `parent`.
///
fn attach_is_readonly(tokens: &mut Tokens, parent: Token) {
    tokens.pending_is_readonly.push(parent);
}

/// The namespace and name of the `ref readonly` marker attribute, in one place because the
/// synthesis, the reference lookup and the `TypeRef` all have to spell the same type.
const IS_READONLY_ATTRIBUTE: (&str, &str) = ("System.Runtime.CompilerServices", "IsReadOnlyAttribute");

/// Writes `[IsReadOnlyAttribute]` onto every position [`attach_is_readonly`] recorded, and -- when
/// no reference supplies the attribute -- SYNTHESIZES the type into this assembly first.
///
///
///
///
fn emit_is_readonly_attribute(image: &mut ImageBuilder, model: &Model, tokens: &mut Tokens) {
    let pending = core::mem::take(&mut tokens.pending_is_readonly);
    if pending.is_empty() {
        return;
    }
    let Some(constructor) = marker_attribute_constructor(image, model, tokens, IS_READONLY_ATTRIBUTE)
    else {
        return;
    };
    // Each part of a partial struct can queue the same type token.
    let mut marked_types = alloc::collections::BTreeSet::new();
    for parent in pending {
        if parent.table() == TYPE_DEF && !marked_types.insert(parent) {
            continue;
        }
        image.add_custom_attribute_at(
            parent,
            constructor,
            &[0x01, 0x00, 0x00, 0x00],
            PLACE_IS_READ_ONLY,
        );
    }
}

/// Emit ExtensionAttribute on each extension method (C# 3.0 spec, 10.6.9,
/// Extension methods). Mark each declaring class and the assembly only once.
/// The Type column identifies the constructor (ECMA-335 1st ed II.21.10,
/// CustomAttribute : 0x0C). Use the parameterless one the binder checked.
fn emit_extension_markers(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Result<(), crate::EmitError> {
    if tokens.pending_extensions.is_empty() {
        return Ok(());
    }
    let constructor = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Runtime.CompilerServices",
        "ExtensionAttribute",
        &[],
    )
    .ok_or(crate::EmitError::Unsupported("missing ExtensionAttribute constructor token"))?;
    let mut parents = alloc::collections::BTreeSet::from([image.assembly_token()]);
    for (method, class) in core::mem::take(&mut tokens.pending_extensions) {
        let ty = tokens.type_token(&class).ok_or(crate::EmitError::Unsupported(
            "an extension method has no declaring type token",
        ))?;
        parents.extend([ty, method]);
    }
    for parent in parents {
        image.add_custom_attribute_at(parent, constructor, &[1, 0, 0, 0], 0);
    }
    Ok(())
}

/// Where csc writes each attribute it synthesizes, among the attributes of the type or member that
/// carries it ([`ImageBuilder::add_custom_attribute_at`]): the `ref struct` markers in this order,
/// then `IsReadOnlyAttribute`, `DefaultMemberAttribute` and `RequiredMemberAttribute`, and every
/// attribute the declaration carries after them all. A constructor's required-members guard takes
/// the `ref struct` guard's two places.
///
const PLACE_BY_REF_LIKE: u8 = 0;
/// See [`PLACE_BY_REF_LIKE`].
const PLACE_OBSOLETE_GUARD: u8 = 1;
/// See [`PLACE_BY_REF_LIKE`].
const PLACE_FEATURE_REQUIRED: u8 = 2;
/// See [`PLACE_BY_REF_LIKE`].
const PLACE_IS_READ_ONLY: u8 = 3;
/// See [`PLACE_BY_REF_LIKE`].
const PLACE_DEFAULT_MEMBER: u8 = 4;
/// See [`PLACE_BY_REF_LIKE`].
const PLACE_REQUIRED_MEMBER: u8 = 5;

/// The parameterless constructor of the marker attribute `(namespace, name)`: the declaration this
/// compilation or a reference supplies, or, when none that this assembly may use does, one
/// synthesized into this assembly (see [`emit_is_readonly_attribute`] for why, and for when it may
/// be called).
///
fn marker_attribute_constructor(
    image: &mut ImageBuilder,
    model: &Model,
    tokens: &mut Tokens,
    (namespace, name): (&str, &str),
) -> Option<Token> {
    let usable = model.get(namespace, name).is_some_and(|info| {
        info.assembly.is_none()
            || info.internals_visible
            || matches!(info.accessibility, lamella_binder::Accessibility::Public)
    });
    if !usable {
        return Some(synthesize_marker_attribute(image, tokens, (namespace, name)));
    }
    let marker = named_symbol(namespace, name);
    mint_named_type_token(&marker, image, tokens);
    let ty = tokens.type_token(&marker)?;
    Some(image.member_ref(ty, ".ctor", &method_signature(true, &[], &TypeSig::Void)))
}

/// The namespace and name of the `unmanaged` constraint's marker attribute.
const IS_UNMANAGED_ATTRIBUTE: (&str, &str) =
    ("System.Runtime.CompilerServices", "IsUnmanagedAttribute");

/// See [`PLACE_BY_REF_LIKE`]: on a generic parameter, the one attribute synthesized for it, ahead
/// of the parameter's own.
const PLACE_IS_UNMANAGED: u8 = 0;

/// Writes `[IsUnmanagedAttribute]` onto every generic parameter [`Tokens::pending_is_unmanaged`]
/// recorded, synthesizing the attribute into this assembly first when no reference supplies it, as
/// [`emit_is_readonly_attribute`] does for its own. A compiler reading this assembly knows the
/// `unmanaged` constraint by it together with the constraint row.
fn emit_is_unmanaged_attributes(image: &mut ImageBuilder, model: &Model, tokens: &mut Tokens) {
    let pending = core::mem::take(&mut tokens.pending_is_unmanaged);
    if pending.is_empty() {
        return;
    }
    let Some(constructor) =
        marker_attribute_constructor(image, model, tokens, IS_UNMANAGED_ATTRIBUTE)
    else {
        return;
    };
    for parameter in pending {
        image.add_custom_attribute_at(
            parameter,
            constructor,
            &[0x01, 0x00, 0x00, 0x00],
            PLACE_IS_UNMANAGED,
        );
    }
}

/// The namespace and name of the `ref struct` marker attribute (II.23.2 has no flag for it).
const IS_BY_REF_LIKE_ATTRIBUTE: (&str, &str) =
    ("System.Runtime.CompilerServices", "IsByRefLikeAttribute");

/// The message of the `[Obsolete(..., true)]` csc puts on a `ref struct`.
const REF_STRUCT_OBSOLETE_MESSAGE: &str =
    "Types with embedded references are not supported in this version of your compiler.";

/// Marks every `ref struct` [`Tokens::pending_by_ref_like`] recorded as csc marks it:
/// `[IsByRefLikeAttribute]` (synthesized into this assembly when no reference supplies it, as csc
/// does), then `[Obsolete(<message>, true)]` unless the declaration carries an `[Obsolete]` of its
/// own, then `[CompilerFeatureRequired("RefStructs")]` when a reference supplies that type.
///
/// The runtime knows a by-ref-like type by the first alone: without it .NET refuses to load a
/// `ref struct` that holds a `Span<T>` (`TypeLoadException`), and a compilation against this
/// assembly cannot tell the type from an ordinary struct. The other two stop a compiler that does
/// not know the feature from using the type at all.
fn emit_by_ref_like_attributes(image: &mut ImageBuilder, model: &Model, tokens: &mut Tokens) {
    let pending = core::mem::take(&mut tokens.pending_by_ref_like);
    if pending.is_empty() {
        return;
    }
    let Some(constructor) =
        marker_attribute_constructor(image, model, tokens, IS_BY_REF_LIKE_ATTRIBUTE)
    else {
        return;
    };
    for (ty, obsolete) in pending {
        image.add_custom_attribute_at(ty, constructor, &[0x01, 0x00, 0x00, 0x00], PLACE_BY_REF_LIKE);
        if obsolete {
            emit_obsolete_error(image, tokens, ty, REF_STRUCT_OBSOLETE_MESSAGE);
        }
        emit_compiler_feature_required(image, tokens, ty, "RefStructs");
    }
}

/// Adds the marker attribute `internal sealed class <name> : Attribute` in `namespace` (csc's
/// `IsReadOnlyAttribute` or `IsByRefLikeAttribute`) and its public parameterless constructor,
/// returning the constructor's `MethodDef` token.
///
/// **THE BASE AND ITS CONSTRUCTOR GO THROUGH THE ORDINARY LOOKUPS**, which is the whole reason this
/// works in a core library: there `System.Attribute` is a `TypeDef` in this very module and its
/// `.ctor` a `MethodDef`, while in an ordinary compilation both are references. `base_type_token`
/// and `base_class_ctor` already answer for both, so neither shape is spelled here.
///
/// **THE TYPE AND ITS CONSTRUCTOR ARE ADDED BACK TO BACK AND LAST**, because `add_type` fixes the
/// type's `first_method` from the current row count and a type owns every `MethodDef` up to the
/// next one's.
fn synthesize_marker_attribute(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    (namespace, name): (&str, &str),
) -> Token {
    let attribute = named_symbol("System", "Attribute");
    let extends = base_type_token(&attribute, image, tokens)
        .unwrap_or_else(|| image.type_ref("System", "Attribute"));
    image.add_type(namespace, name, extends, TYPE_SEALED | TYPE_BEFORE_FIELD_INIT);
    let base_ctor = base_class_ctor(image, tokens, &attribute);
    let code = alloc::vec![
        Instruction::new(Opcode::Ldarg, Operand::Variable(0)),
        Instruction::new(Opcode::Call, Operand::Token(base_ctor)),
        Instruction::simple(Opcode::Ret),
    ];
    let body = MethodBodyImage {
        max_stack: max_stack(&code).max(1),
        init_locals: false,
        local_var_sig: None,
        code: code.into_boxed_slice(),
        handlers: alloc::boxed::Box::new([]),
    };
    let Ok(body_bytes) = write_method_body(&body) else {
        return Token::new(0, 0);
    };
    image.add_method(
        ".ctor",
        &method_signature(true, &[], &TypeSig::Void),
        &body_bytes,
        ctor_flags(&[Modifier::Public]),
        IL_MANAGED,
        &[],
    )
}

fn apply_return_modifiers(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    return_sig: TypeSig,
) -> Result<TypeSig, crate::EmitError> {
    let return_sig = apply_init_only_modifier(image, tokens, return_sig)?;
    Ok(apply_readonly_ref_modifier(image, tokens, return_sig))
}

fn apply_readonly_ref_modifier(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    return_sig: TypeSig,
) -> TypeSig {
    if !core::mem::take(&mut tokens.next_return_is_readonly_ref) {
        return return_sig;
    }
    readonly_ref_sig(image, tokens, return_sig)
}

/// [`apply_readonly_ref_modifier`] without the pre-set: for the BODILESS positions -- an abstract
/// member, an interface member -- which build their signature outright rather than through
/// [`emit_method_body`], and so have the declaration in hand instead of a mark.
fn readonly_ref_sig(image: &mut ImageBuilder, tokens: &mut Tokens, return_sig: TypeSig) -> TypeSig {
    let marker = named_symbol("System.Runtime.InteropServices", "InAttribute");
    mint_named_type_token(&marker, image, tokens);
    match tokens.type_token(&marker) {
        Some(modifier) => TypeSig::Modified {
            modifier,
            inner: Box::new(return_sig),
        },
        None => return_sig,
    }
}

/// Whether a member's return type was written `ref readonly`, read from the SYNTAX because the
/// bound symbol cannot say: `ref readonly T` and `ref T` are one `TypeSymbol::ByRef`.
fn is_readonly_ref(return_type: &TypeRef) -> bool {
    matches!(
        return_type.kind,
        lamella_syntax::ast::TypeRefKind::ByRef {
            is_readonly: true,
            ..
        }
    )
}

/// A method's parameter TYPES alone -- the shape `Tokens` keys a member on.
fn param_symbols(params: &[(Box<str>, TypeSymbol)]) -> Vec<TypeSymbol> {
    params.iter().map(|(_, ty)| ty.clone()).collect()
}

fn emit_method_body(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method_slots: &[TypeParameterSymbol],
    method_constraints: &[lamella_binder::symbols::TypeParameterConstraints],
    name: &str,
    return_symbol: &TypeSymbol,
    params: &[(Box<str>, TypeSymbol)],
    byref_flags: &[ParamPassing],
    body: &lamella_syntax::ast::Stmt,
    is_static: bool,
    is_async: bool,
    is_vararg: bool,
    flags: u16,
    prologue: Option<&ConstructorPrologue>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    if is_vararg {
        binder.set_next_method_vararg();
    }
    queue_emitted_inputs(binder, params, byref_flags, tokens.next_return_is_readonly_ref);
    let bound = binder.bind_resolved_method(
        Some(enclosing.clone()),
        name,
        return_symbol.clone(),
        params,
        &[],
        is_static,
        is_async,
        body,
    );
    let ordinal = tokens.member_ordinal(enclosing, name, &param_symbols(params));
    let mut bound = bound;
    let mut lambda_sites = Vec::new();
    let mut owes_instance_rows = false;
    let mut displays = Vec::new();
    let mut chain = prologue
        .filter(|p| p.span.is_some() && (!p.arguments.is_empty() || !p.spilled.is_empty()))
        .cloned();
    if chain.is_some() {
        binder.join_constructor_scopes();
    }
    let method_type_parameters = partial_methods::type_parameter_names(tokens, method_slots);
    let info = binder.model().get_by_symbol(enclosing);
    let generic = !method_slots.is_empty()
        || info.as_ref().is_some_and(|ty| !ty.type_parameters.is_empty());
    if let Some(mut lowering) = crate::lambdalower::lower_lambdas(
        enclosing,
        name,
        ordinal,
        &bound,
        params,
        &*binder,
        tokens.language_version,
        // Keep a display even for a lone receiver when it needs method slots.
        !is_static && !generic,
        chain.as_mut(),
        &mut |init| mint_callback_accessors(init, binder, image, tokens, false),
    )? {
        if generic {
            generic::prepare(
                &mut lowering,
                chain.as_mut(),
                enclosing,
                ordinal,
                info.as_deref(),
                method_slots,
                method_constraints,
            );
        }
        bound = lowering.body;
        for site in lowering.sites {
            match site.home {
                crate::lambdalower::LambdaHome::ClosureType
                | crate::lambdalower::LambdaHome::DisplayClass => lambda_sites.push(site),
                crate::lambdalower::LambdaHome::EnclosingType
                | crate::lambdalower::LambdaHome::StaticMethod => {
                    owes_instance_rows = true;
                    tokens.pending_instance_rows.push((enclosing.clone(), site));
                }
            }
        }
        displays = lowering.displays;
    }
    if body.first_yield().is_some() {
        return iterator::queue_iterator(
            image, binder, tokens, enclosing, &method_type_parameters, method_constraints,
            name, return_symbol, params, is_static, bound, flags, lambda_sites, displays,
        );
    }
    let prologue = chain.as_ref().or(prologue);
    if is_async {
        let machine_index = tokens.next_async_index(enclosing);
        let machine_name = format!("<{name}>d__{machine_index}");
        let lowering = crate::awaitlower::lower_async_method(
            enclosing,
            &machine_name,
            is_static,
            return_symbol,
            &*binder,
            params,
            &bound,
        )?;
        let parameter_sigs: Vec<TypeSig> = params
            .iter()
            .enumerate()
            .map(|(index, (_, ty))| {
                let sig = type_sig(tokens, ty)?;
                Ok(if byref_flags.get(index).copied().unwrap_or(ParamPassing::ByValue).is_byref() {
                    TypeSig::ByRef(Box::new(sig))
                } else {
                    sig
                })
            })
            .collect::<Result<_, _>>()?;
        let return_sig = type_sig(tokens, return_symbol)?;
        let return_sig = apply_return_modifiers(image, tokens, return_sig)?;
        let signature = method_signature(!is_static, &parameter_sigs, &return_sig);
        let stub_token = image.add_method_deferred_body(
            name,
            &signature,
            flags,
            IL_MANAGED,
            &partial_methods::parameter_rows(tokens, by_value_parameter_names(params)),
        );
        tokens.pending_async.push(PendingAsync {
            stub_token,
            generic: None,
            lowering,
            enclosing: enclosing.clone(),
            params: params.to_vec(),
            byref_flags: byref_flags.to_vec(),
            return_symbol: return_symbol.clone(),
            is_static,
            flags,
        });
        if !lambda_sites.is_empty() || !displays.is_empty() {
            tokens.pending_lambdas.push(PendingLambda {
                stub_token: None,
                body: BoundStmt {
                    kind: lamella_binder::BoundStmtKind::Block(Vec::new()),
                    span: bound.span,
                },
                sites: lambda_sites,
                displays,
                prologue: prologue.cloned(),
                enclosing: enclosing.clone(),
                name: Box::from(name),
                params: params.to_vec(),
                byref_flags: byref_flags.to_vec(),
                return_symbol: return_symbol.clone(),
                is_static,
                flags,
            });
        }
        return Ok(stub_token);
    }
    if !lambda_sites.is_empty() || owes_instance_rows {
        let parameter_sigs: Vec<TypeSig> = params
            .iter()
            .enumerate()
            .map(|(index, (_, ty))| {
                let sig = type_sig(tokens, ty)?;
                let mode = byref_flags.get(index).copied().unwrap_or(ParamPassing::ByValue);
                Ok(input_signature(image, tokens, sig, mode, flags))
            })
            .collect::<Result<_, _>>()?;
        let return_sig = type_sig(tokens, return_symbol)?;
        let return_sig = apply_return_modifiers(image, tokens, return_sig)?;
        let signature = if method_slots.is_empty() {
            method_signature(!is_static, &parameter_sigs, &return_sig)
        } else {
            generic_method_signature(!is_static, method_slots.len() as u32, &parameter_sigs, &return_sig)
        };
        let stub_token = image.add_method_deferred_body(
            name,
            &signature,
            flags,
            IL_MANAGED,
            &bound_parameter_names(params, if generic { byref_flags } else { &[] }),
        );
        for slot in method_slots {
            constraint_type_token(image, tokens, &slot.as_type());
        }
        emit_generic_parameters(
            image,
            tokens,
            stub_token,
            &method_type_parameters,
            method_constraints,
        );
        tokens.pending_lambdas.push(PendingLambda {
            stub_token: Some(stub_token),
            body: bound,
            sites: lambda_sites,
            displays,
            prologue: prologue.cloned(),
            enclosing: enclosing.clone(),
            name: Box::from(name),
            params: params.to_vec(),
            byref_flags: byref_flags.to_vec(),
            return_symbol: return_symbol.clone(),
            is_static,
            flags,
        });
        return Ok(stub_token);
    }
    emit_bound_body(
        image,
        tokens,
        enclosing,
        &method_type_parameters,
        method_constraints,
        name,
        return_symbol,
        params,
        byref_flags,
        &bound,
        is_static,
        is_vararg,
        flags,
        prologue,
        debug,
    )
}

/// A signature can encode `Box<T>` inline as a generic instantiation
/// (ECMA-335 3rd ed II.23.2.12, Type). To read the value of `in Box<T>`
/// with `ldobj`, the emitter also needs a token for that instantiation
/// in the current generic scope (ECMA-335 3rd ed II.22.39, TypeSpec).
fn mint_input_referents(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    params: &[(Box<str>, TypeSymbol)],
    passing: &[ParamPassing],
) {
    for ((_, ty), mode) in params.iter().zip(passing) {
        if mode.is_byref()
            && matches!(ty, TypeSymbol::Instantiation { .. })
            && is_value_type(ty, tokens)
        {
            mint_type_token(image, tokens, ty);
        }
    }
}

/// Lowers an already-bound method body to CIL and adds the `MethodDef`, returning its
/// token. Split from [`emit_method_body`] so a destructor can wrap its bound body in the
/// `try`/`finally` that chains to the base finalizer (17.12) before lowering.
///
/// **THIS IS A WRAPPER SO THE BODY'S GENERIC SCOPE IS RESTORED ON EVERY EXIT, NOT ON THE LAST
/// ONE.** [`emit_bound_body_in_scope`] leaves through a dozen `?`s; a restore written at its
/// bottom would run on one path of twelve, and every path after a refused method would then lower
/// its own `T` against this method's parameter list. Same repair as the constraint check that was
/// written at the bottom of a resolver with six exits -- rename the body, make the public name the
/// wrapper, and "every exit" becomes true by construction rather than by inspection.
#[allow(clippy::too_many_arguments)]
fn emit_bound_body(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    method_type_parameters: &[Box<str>],
    method_constraints: &[lamella_binder::symbols::TypeParameterConstraints],
    name: &str,
    return_symbol: &TypeSymbol,
    params: &[(Box<str>, TypeSymbol)],
    byref_flags: &[ParamPassing],
    bound: &BoundStmt,
    is_static: bool,
    is_vararg: bool,
    flags: u16,
    prologue: Option<&ConstructorPrologue>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    for index in 0..method_type_parameters.len() as u32 {
        if tokens.mvar_spec(index).is_none() {
            let spec = image.type_spec(&type_signature(&TypeSig::MVar(index)));
            tokens.insert_mvar_spec(index, spec);
        }
    }
    mint_input_referents(image, tokens, params, byref_flags);
    emit_bound_body_in_scope(
        image,
        tokens,
        method_type_parameters,
        method_constraints,
        name,
        enclosing,
        return_symbol,
        params,
        byref_flags,
        bound,
        is_static,
        is_vararg,
        flags,
        prologue,
        debug,
        None,
    )
}

/// [`emit_bound_body`] into a `MethodDef` ROW THAT ALREADY EXISTS -- one added through
/// [`ImageBuilder::add_method_deferred_body`], whose row had to precede its bytes. Two callers,
/// both the async lowering's: the STUB (its row sits in the source type's method run, its body
/// names the machine's members, and the machine's rows land after every source type) and
/// `MoveNext` itself (its body takes `ldftn` of its OWN token for the resumption delegate).
#[allow(clippy::too_many_arguments)]
fn emit_bound_body_into(
    into: Token,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    return_symbol: &TypeSymbol,
    params: &[(Box<str>, TypeSymbol)],
    byref_flags: &[ParamPassing],
    bound: &BoundStmt,
    is_static: bool,
    flags: u16,
    prologue: Option<&ConstructorPrologue>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    mint_input_referents(image, tokens, params, byref_flags);
    emit_bound_body_in_scope(
        image,
        tokens,
        &[],
        &[],
        name,
        enclosing,
        return_symbol,
        params,
        byref_flags,
        bound,
        is_static,
        false,
        flags,
        prologue,
        debug,
        Some(into),
    )
}

/// [`emit_bound_body`] with the body's generic scope already open on `tokens`. Never called
/// directly -- the wrapper is what guarantees the scope is closed again.
#[allow(clippy::too_many_arguments)]
fn emit_bound_body_in_scope(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    method_type_parameters: &[Box<str>],
    method_constraints: &[lamella_binder::symbols::TypeParameterConstraints],
    name: &str,
    enclosing: &TypeSymbol,
    return_symbol: &TypeSymbol,
    params: &[(Box<str>, TypeSymbol)],
    byref_flags: &[ParamPassing],
    bound: &BoundStmt,
    is_static: bool,
    is_vararg: bool,
    flags: u16,
    prologue: Option<&ConstructorPrologue>,
    debug: Option<&DebugContext>,
    deferred: Option<Token>,
) -> Result<Token, crate::EmitError> {
    mint_references(bound, image, tokens);
    if let Some(prologue) = prologue {
        for argument in prologue.spilled.iter().chain(&prologue.arguments) {
            mint_in_expr(argument, image, tokens);
        }
    }

    let arg_base = u16::from(!is_static);
    let parameter_names = bound_parameter_names(params, byref_flags);
    let byref_params: Vec<(Box<str>, TypeSymbol)> = params
        .iter()
        .enumerate()
        .filter(|(index, _)| byref_flags.get(*index).copied().unwrap_or(ParamPassing::ByValue).is_byref())
        .map(|(_, (name, ty))| (name.clone(), ty.clone()))
        .collect();
    let debug_source = debug.map(|context| context.source.as_bytes());
    let EmittedBody {
        code,
        local_types,
        local_names,
        sequence_points,
        handlers,
        pinned_slots,
    } = crate::method::emit_body(
        &param_row_names(&parameter_names),
        &byref_params,
        bound,
        tokens,
        arg_base,
        return_symbol,
        prologue,
        debug_source,
        name,
        Some(enclosing),
    )
    .map_err(|error| error.in_method(name))?;
    let local_var_sig = if local_types.is_empty() {
        None
    } else {
        let locals: Vec<TypeSig> = local_types
            .iter()
            .enumerate()
            .map(|(slot, ty)| {
                let sig = type_sig(tokens, ty)?;
                Ok(if pinned_slots.contains(&(slot as u16)) {
                    TypeSig::Pinned(Box::new(sig))
                } else {
                    sig
                })
            })
            .collect::<Result<_, crate::EmitError>>()?;
        Some(image.add_standalone_sig(&local_signature(&locals)))
    };
    let local_signature_rid = local_var_sig.map_or(0, Token::row);

    let method_debug = debug
        .map(|context| {
            build_method_debug(
                &code,
                &sequence_points,
                &local_names,
                local_signature_rid,
                context,
            )
        })
        .transpose()?;

    let max_stack = if handlers.is_empty() {
        max_stack(&code)
    } else {
        max_stack(&code).max(1)
    };
    let body_image = MethodBodyImage {
        max_stack,
        init_locals: locals_init::needs_initialization(local_var_sig, &code),
        local_var_sig,
        code: code.into_boxed_slice(),
        handlers: handlers.into_boxed_slice(),
    };
    let body_bytes = write_method_body(&body_image)
        .map_err(|_| crate::EmitError::Unsupported("method body could not be written"))?;

    if let Some(token) = deferred {
        return land_deferred_body(image, token, &body_bytes, method_debug);
    }

    let parameter_sigs: Vec<TypeSig> = params
        .iter()
        .enumerate()
        .map(|(index, (_, ty))| {
            let sig = type_sig(tokens, ty)?;
            let mode = byref_flags.get(index).copied().unwrap_or(ParamPassing::ByValue);
            Ok(input_signature(image, tokens, sig, mode, flags))
        })
        .collect::<Result<_, _>>()?;
    let return_sig = type_sig(tokens, return_symbol)?;
    let readonly_return = tokens.next_return_is_readonly_ref;
    let return_sig = apply_return_modifiers(image, tokens, return_sig)?;
    let signature = if is_vararg {
        vararg_method_signature(!is_static, &parameter_sigs, &return_sig)
    } else if method_type_parameters.is_empty() {
        method_signature(!is_static, &parameter_sigs, &return_sig)
    } else {
        generic_method_signature(
            !is_static,
            method_type_parameters.len() as u32,
            &parameter_sigs,
            &return_sig,
        )
    };
    let impl_flags = core::mem::take(&mut tokens.next_impl_flags);
    let method = image.add_method(
        name,
        &signature,
        &body_bytes,
        flags,
        IL_MANAGED | impl_flags,
        &partial_methods::parameter_rows(tokens, parameter_names),
    );
    if is_static && !byref_params.is_empty() { crate::expr::receiver::record_helper(tokens, method, bound); }
    if readonly_return {
        mark_readonly_return(image, tokens, method);
    }
    emit_generic_parameters(
        image,
        tokens,
        method,
        method_type_parameters,
        method_constraints,
    );
    if let Some(debug) = method_debug {
        image.set_method_debug(method, debug);
    }
    Ok(method)
}

/// One lambda-bearing method awaiting its closure type: the members it contributes to `<>c`, and
/// everything needed to land its own body once that type's tokens exist.
///
/// **QUEUED FOR THE SAME REASON THE ASYNC MACHINE IS** -- a type's field and method rows are
/// contiguous (II.22), so a closure type discovered mid-way through its enclosing type cannot
/// emit in place. The difference is that `<>c` is shared: every non-capturing lambda in a TYPE
/// lands on one closure type, however many of its methods wrote one.
#[derive(Debug)]
pub(crate) struct PendingLambda {
    /// The enclosing method's own `MethodDef`, added with a deferred body in its type's method
    /// run. `None` for an ASYNC method, whose body is `MoveNext`'s and is landed by
    /// `emit_async_machine` -- this entry then contributes closure members and nothing else.
    pub(crate) stub_token: Option<Token>,
    /// The rewritten body, with each lambda site replaced by its cached-delegate creation.
    pub(crate) body: BoundStmt,
    /// The closure members this method contributes.
    pub(crate) sites: Vec<crate::lambdalower::LoweredLambda>,
    /// The class and struct displays in the order their scopes open.
    pub(crate) displays: Vec<crate::lambdalower::DisplayClass>,
    /// The constructor chain call, carried to the drain that emits the deferred body. A
    /// constructor holding a lambda has its body deferred, and the drain has no prologue of its
    /// own to give it.
    pub(crate) prologue: Option<crate::method::ConstructorPrologue>,
    /// The declaring type: whose `<>c` this is, and the scope the body emits in.
    pub(crate) enclosing: TypeSymbol,
    /// The method's frame facts, fixed when its row was added.
    pub(crate) name: Box<str>,
    pub(crate) params: Vec<(Box<str>, TypeSymbol)>,
    pub(crate) byref_flags: Vec<ParamPassing>,
    pub(crate) return_symbol: TypeSymbol,
    pub(crate) is_static: bool,
    pub(crate) flags: u16,
}

/// Emits every queued closure type, then lands the deferred bodies that name them.
///
/// **ONE `<>c` PER ENCLOSING TYPE, NOT PER METHOD**, which is why this drains the whole queue at
/// once rather than an entry at a time: two methods of one type contribute members to the same
/// closure type, and a type's rows have to be written in one run.
///
/// The order inside is forced. Every closure type is emitted BEFORE any deferred body, because a
/// body names its type's `<>c` members by token; and the closure types come before the async
/// machines (`build_image` calls this first) because an async method's `MoveNext` may hold a
/// lambda site too, and `emit_async_machine` emits that body.
fn emit_closure_types(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    pending: Vec<PendingLambda>,
) -> Result<(), crate::EmitError> {
    let mut order: Vec<TypeSymbol> = Vec::new();
    let mut grouped: Vec<Vec<crate::lambdalower::LoweredLambda>> = Vec::new();
    for entry in &pending {
        if !entry
            .sites
            .iter()
            .any(|site| site.home == crate::lambdalower::LambdaHome::ClosureType)
        {
            continue;
        }
        let index = match order.iter().position(|ty| ty == &entry.enclosing) {
            Some(index) => index,
            None => {
                order.push(entry.enclosing.clone());
                grouped.push(Vec::new());
                order.len() - 1
            }
        };
        grouped[index].extend(
            entry
                .sites
                .iter()
                .filter(|site| site.home == crate::lambdalower::LambdaHome::ClosureType)
                .cloned(),
        );
    }
    for sites in &mut grouped {
        sites.sort_by_key(|site| site.ordinal);
    }
    for (enclosing, sites) in order.iter().zip(grouped) {
        emit_closure_type(image, binder, tokens, enclosing, &sites)?;
    }
    for entry in &pending {
        let mut owed = Vec::new();
        for display in &entry.displays {
            if display.is_struct {
                emit_display_struct(image, binder, tokens, &entry.enclosing, display)?;
                continue;
            }
            let sites: Vec<crate::lambdalower::LoweredLambda> = entry
                .sites
                .iter()
                .filter(|site| site.display == Some(display.suffix))
                .cloned()
                .collect();
            owed.push((
                display,
                emit_display_class(image, binder, tokens, &entry.enclosing, display, &sites)?,
            ));
        }
        if entry.displays.iter().any(|d| d.generic.is_some()) {
            mint_generated_members(entry, binder, image, tokens);
        }
        for (display, bodies) in owed {
            land_display_class_bodies(image, binder, tokens, display, bodies)?;
        }
    }
    // Both the enclosing type and the singleton can own a method whose
    // body refers to a display declared later in the image.
    for (enclosing, token, site) in core::mem::take(&mut tokens.pending_instance_bodies) {
        land_closure_body(image, binder, tokens, &enclosing, token, &site, None)?;
    }
    for entry in pending {
        let Some(stub_token) = entry.stub_token else {
            continue;
        };
        mint_references(&entry.body, image, tokens);
        emit_bound_body_into(
            stub_token,
            image,
            tokens,
            &entry.enclosing,
            &entry.name,
            &entry.return_symbol,
            &entry.params,
            &entry.byref_flags,
            &entry.body,
            entry.is_static,
            entry.flags,
            entry.prologue.as_ref(),
            None,
        )?;
    }
    Ok(())
}

/// Record the slots available to a generated body before any of its
/// instructions or signatures need a token for a type parameter.
fn emit_closure_parameters(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    owner: Token,
    parameters: &generic::ClosureParameters,
) {
    let names: Vec<_> = parameters.slots.iter().map(|p| p.name.clone()).collect();
    emit_generic_parameters(image, tokens, owner, &names, &parameters.constraints);
    for slot in &parameters.slots {
        constraint_type_token(image, tokens, &slot.as_type());
    }
}

/// Each closed display class holds its own singleton and cached delegates.
/// Its initializer also uses the constructed type to access those members.
fn emit_generic_singleton(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    display: &TypeSymbol,
    parameters: &generic::ClosureParameters,
    sites: &[crate::lambdalower::LoweredLambda],
) -> Result<(), crate::EmitError> {
    let instance = generic::constructed(display, &parameters.slots);
    let TypeSymbol::Instantiation { definition, arguments } = &instance else { unreachable!() };
    let parent = mint_type_spec(&instance, definition, arguments, image, tokens)
        .ok_or(crate::EmitError::Unsupported("missing constructed closure type"))?;
    let name = crate::lambdalower::SINGLETON_FIELD;
    let signature = field_signature(&type_sig(tokens, &instance)?);
    let field = image.add_field(name, &signature, FIELD_PUBLIC | FIELD_STATIC | FIELD_INITONLY);
    tokens.insert_field(display, name, field);
    for site in sites {
        if let Some(cache) = &site.cache_name {
            mint_signature_type(binder, &site.delegate_type, image, tokens)?;
            let signature = field_signature(&type_sig(tokens, &site.delegate_type)?);
            let field = image.add_field(cache, &signature, FIELD_PUBLIC | FIELD_STATIC);
            tokens.insert_field(display, cache, field);
        }
    }
    let ctor = image.member_ref(parent, ".ctor", &method_signature(true, &[], &TypeSig::Void));
    let singleton = image.member_ref(parent, name, &signature);
    let body = MethodBodyImage {
        max_stack: 1,
        init_locals: false,
        local_var_sig: None,
        code: Box::new([
            Instruction::new(Opcode::Newobj, Operand::Token(ctor)),
            Instruction::new(Opcode::Stsfld, Operand::Token(singleton)),
            Instruction::simple(Opcode::Ret),
        ]),
        handlers: Box::new([]),
    };
    let bytes = write_method_body(&body)
        .map_err(|_| crate::EmitError::Unsupported("closure initializer could not be written"))?;
    image.add_method(
        ".cctor",
        &method_signature(false, &[], &TypeSig::Void),
        &bytes,
        CCTOR_FLAGS,
        IL_MANAGED,
        &[],
    );
    Ok(())
}

/// The cache may be read from the method, its constructor initializer
/// or another lambda. Its tokens depend on the slots of the reader.
fn mint_generated_members(
    entry: &PendingLambda,
    binder: &Binder,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let mut mint = |expr: &BoundExpr, in_lambda: bool| {
        if let BoundExprKind::CachedDelegate { cache, singleton, target, .. } = &expr.kind {
            mint_field_ref(cache, image, tokens);
            mint_field_ref(singleton, image, tokens);
            mint_member_ref(target, image, tokens);
        }
        // Property references inside the lambda now use display slots.
        // Recover their open signatures before lowering an async body.
        if in_lambda
            && let BoundExprKind::ObjectCreation { initializer: Some(init), .. }
                | BoundExprKind::Initialize { initializer: init, .. } = &expr.kind
        {
            mint_callback_accessors(init, binder, image, tokens, true);
        }
    };
    let mut factory = |expr: &BoundExpr| mint(expr, false);
    crate::awaitlower::visit_stmt_exprs(&entry.body, &mut factory);
    if let Some(chain) = &entry.prologue {
        for expr in chain.spilled.iter().chain(&chain.arguments) {
            crate::awaitlower::visit_expr(expr, &mut factory);
        }
    }
    for site in &entry.sites {
        crate::awaitlower::visit_stmt_exprs(&site.body, &mut |expr| mint(expr, true));
    }
}


/// Emits one `<>c__DisplayClass{N}_{S}`: the TypeDef, one public field per capture, a
/// parameterless `.ctor`, and one instance method per body that landed on it.
///
///
/// ```text
///     <>c__DisplayClass{N}_{S}   nested private, sealed, beforefieldinit, [CompilerGenerated]
///     {name}                     PUBLIC instance, one per capture, named as the source wrote it
///     <>4__this                  PUBLIC instance, only when a body on this class reads `this`
///     .ctor                      public hidebysig specialname rtspecialname
///     <M>b__{K}                  ASSEMBLY instance hidebysig, and NO attribute of its own
/// ```
///
///
fn emit_display_class(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    display: &crate::lambdalower::DisplayClass,
    sites: &[crate::lambdalower::LoweredLambda],
) -> Result<Vec<(Token, crate::lambdalower::LoweredLambda)>, crate::EmitError> {
    let base = system_base(image, tokens, "Object");
    let name: String = match &display.symbol {
        TypeSymbol::Named(path) => path.last().map_or_else(String::new, |last| (**last).into()),
        _ => String::new(),
    };
    let token = image.add_type("", &name, base, 0x0000_0003 | TYPE_SEALED | TYPE_BEFORE_FIELD_INIT);
    tokens.insert_type(&display.symbol, token);
    if let Some(parameters) = &display.generic {
        emit_closure_parameters(image, tokens, token, parameters);
        if parameters.singleton {
            emit_generic_singleton(image, binder, tokens, &display.symbol, parameters, sites)?;
        }
    }
    if let Some(enclosing_token) = tokens.type_token(enclosing) {
        image.add_nested_class(token, enclosing_token);
    }
    emit_compiler_generated_marker(image, tokens, token);
    emit_display_fields(image, binder, tokens, enclosing, display)?;
    let span = lamella_syntax::span::Span::empty_at(0);
    let ctor_prologue = ConstructorPrologue {
        ctor: object_base_ctor(image, tokens),
        span: None,
        arguments: Vec::new(),
        spilled: Vec::new(),
        leading_body: 0,
        zero_initialize: None,
    };
    let empty_body = BoundStmt {
        kind: lamella_binder::BoundStmtKind::Block(Vec::new()),
        span,
    };
    let ctor_token = emit_bound_body(
        image,
        tokens,
        &display.symbol,
        &[],
        &[],
        ".ctor",
        &TypeSymbol::Special(SpecialType::Void),
        &[],
        &[],
        &empty_body,
        false,
        false,
        ctor_flags(&[Modifier::Public]),
        Some(&ctor_prologue),
        None,
    )?;
    tokens.insert_method(&display.symbol, ".ctor", &[], ctor_token);
    let mut owed = Vec::with_capacity(sites.len());
    for site in sites {
        mint_closure_signature_types(image, binder, tokens, site)?;
        let signature = closure_method_signature(tokens, site)?;
        let token = image.add_method_deferred_body(
            &site.method_name,
            &signature,
            METHOD_ASSEMBLY | METHOD_HIDEBYSIG,
            IL_MANAGED,
            &closure_parameter_rows(site),
        );
        tokens.insert_method(&display.symbol, &site.method_name, &site.signature_parameters(), token);
        emit_local_function_parameter_metadata(image, binder, tokens, token, site);
        owed.push((token, site.clone()));
    }
    Ok(owed)
}

/// Lands the bodies of a display class's methods, once every environment of their method exists
/// -- a body may read a field of a struct numbered after the class.
fn land_display_class_bodies(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    display: &crate::lambdalower::DisplayClass,
    owed: Vec<(Token, crate::lambdalower::LoweredLambda)>,
) -> Result<(), crate::EmitError> {
    for (token, site) in owed {
        land_closure_body(
            image, binder, tokens, &display.symbol, token, &site, display.generic.as_ref(),
        )?;
    }
    Ok(())
}

/// Lands the body of a synthesized closure method on `token`, the row it was given on `home`: the
/// type that declares the enclosing method, its `<>c`, or a display class.
///
/// An async function's row takes the stub that starts its state machine instead. The machine is
/// queued with the async methods' machines, because it too is a nested type: it can only be written
/// once every type before it is complete.
fn land_closure_body(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    home: &TypeSymbol,
    token: Token,
    site: &crate::lambdalower::LoweredLambda,
    parameters: Option<&generic::ClosureParameters>,
) -> Result<(), crate::EmitError> {
    let (params, passing) = closure_method_parameters(site);
    mark_lowered_inputs(image, tokens, token, &passing);
    let flags = closure_method_flags(site);
    if site.is_async {
        let receiver = parameters.map(|p| generic::constructed(home, &p.slots));
        let mut lowering = crate::awaitlower::lower_async_method(
            receiver.as_ref().unwrap_or(home),
            &format!("<{}>d", site.method_name),
            site.is_static(),
            &site.return_type,
            binder,
            &site.parameters,
            &site.body,
        )?;
        let generic = parameters.map(|p| generic::prepare_machine(&mut lowering, home, p));
        tokens.pending_async.push(PendingAsync {
            generic,
            stub_token: token,
            lowering,
            enclosing: home.clone(),
            params,
            byref_flags: passing,
            return_symbol: site.return_type.clone(),
            is_static: site.is_static(),
            flags,
        });
        return Ok(());
    }
    if site.local.is_some() && crate::iterlower::contains_yield(&site.body) {
        return iterator::queue_local_iterator(binder, tokens, home, token, site, params, flags);
    }
    mint_references(&site.body, image, tokens);
    emit_bound_body_into(
        token,
        image,
        tokens,
        home,
        &site.method_name,
        &site.return_type,
        &params,
        &passing,
        &site.body,
        site.is_static(),
        flags,
        None,
        None,
    )?;
    Ok(())
}

/// An environment's fields, FIRST AND CONTIGUOUS, in first-capture order with `<>4__this` among
/// them where `this` was first read -- csc's order, measured on a class and a struct alike.
fn emit_display_fields(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    display: &crate::lambdalower::DisplayClass,
) -> Result<(), crate::EmitError> {
    for field in &display.fields {
        let (name, ty) = match field {
            crate::lambdalower::DisplayField::This => (crate::lambdalower::THIS_FIELD, enclosing),
            crate::lambdalower::DisplayField::Named(name, ty) => (&**name, ty),
        };
        mint_signature_type(binder, ty, image, tokens)?;
        let signature = field_signature(&type_sig(tokens, ty)?);
        let field_token = image.add_field(name, &signature, FIELD_PUBLIC);
        tokens.insert_field(&display.symbol, name, field_token);
    }
    Ok(())
}

/// Emits one display STRUCT, `<>c__DisplayClass{N}_{S}`: the environment of a scope whose
/// variables only local functions capture, passed to each of them by reference.
///
///
/// ```text
///     <>c__DisplayClass{N}_{S}   nested private, sealed, beforefieldinit, extends ValueType,
///                                [CompilerGenerated]
///     {name} / <>4__this         PUBLIC instance, in first-capture order
/// ```
///
/// **NO CONSTRUCTOR AT ALL** -- the holder is a zeroed local -- and no methods: the local
/// functions live on the enclosing type and take the struct as `S&`.
fn emit_display_struct(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    display: &crate::lambdalower::DisplayClass,
) -> Result<(), crate::EmitError> {
    let base = system_base(image, tokens, "ValueType");
    let name: String = match &display.symbol {
        TypeSymbol::Named(path) => path.last().map_or_else(String::new, |last| (**last).into()),
        _ => String::new(),
    };
    let token = image.add_type("", &name, base, 0x0000_0003 | TYPE_SEALED | TYPE_BEFORE_FIELD_INIT);
    tokens.insert_type(&display.symbol, token);
    if let Some(parameters) = &display.generic {
        emit_closure_parameters(image, tokens, token, parameters);
    }
    tokens.insert_struct(&display.symbol);
    tokens.record_struct_type(&display.symbol, token)?;
    if let Some(enclosing_token) = tokens.type_token(enclosing) {
        image.add_nested_class(token, enclosing_token);
    }
    emit_compiler_generated_marker(image, tokens, token);
    emit_display_fields(image, binder, tokens, enclosing, display)
}

/// Emits one `<>c`: the TypeDef, the singleton and cache fields, `.cctor`, `.ctor`, and one
/// instance method per lambda body.
///
///
/// ```text
///     <>c              nested private, sealed, serializable, beforefieldinit
///                      [CompilerGenerated], extends System.Object
///     <>9              public static initonly <>c        -- the singleton
///     <>9__N_M         public static D                   -- one cache slot per lambda
///     .cctor           private static hidebysig specialname rtspecialname
///     .ctor            public hidebysig specialname rtspecialname
///     <M>b__N_M        ASSEMBLY instance hidebysig       -- and NO [CompilerGenerated]
/// ```
///
fn emit_closure_type(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    sites: &[crate::lambdalower::LoweredLambda],
) -> Result<(), crate::EmitError> {
    for (index, site) in sites.iter().enumerate() {
        if site.cache_name.is_some()
            && sites[..index].iter().any(|earlier| earlier.cache_name == site.cache_name)
        {
            return Err(crate::EmitError::Unsupported(
                "two lambdas in one type were given the same closure cache field",
            ));
        }
    }
    let closure = crate::lambdalower::closure_symbol(enclosing);
    let base = system_base(image, tokens, "Object");
    let closure_token = image.add_type(
        "",
        crate::lambdalower::CLOSURE_TYPE,
        base,
        0x0000_0003 | TYPE_SEALED | TYPE_SERIALIZABLE | TYPE_BEFORE_FIELD_INIT,
    );
    tokens.insert_type(&closure, closure_token);
    if let Some(enclosing_token) = tokens.type_token(enclosing) {
        image.add_nested_class(closure_token, enclosing_token);
    }
    emit_compiler_generated_marker(image, tokens, closure_token);
    let singleton = crate::lambdalower::singleton_field(enclosing);
    let singleton_sig = field_signature(&type_sig(tokens, &closure)?);
    let singleton_token = image.add_field(
        crate::lambdalower::SINGLETON_FIELD,
        &singleton_sig,
        FIELD_PUBLIC | FIELD_STATIC | FIELD_INITONLY,
    );
    tokens.insert_field(&closure, &singleton.name, singleton_token);
    for site in sites {
        let Some(cache_name) = &site.cache_name else {
            mint_signature_type(binder, &site.delegate_type, image, tokens)?;
            continue;
        };
        mint_signature_type(binder, &site.delegate_type, image, tokens)?;
        let signature = field_signature(&type_sig(tokens, &site.delegate_type)?);
        let token = image.add_field(cache_name, &signature, FIELD_PUBLIC | FIELD_STATIC);
        tokens.insert_field(&closure, cache_name, token);
    }
    let span = lamella_syntax::span::Span::empty_at(0);
    let cctor_body = BoundStmt {
        kind: lamella_binder::BoundStmtKind::Block(alloc::vec![BoundStmt {
            kind: lamella_binder::BoundStmtKind::Expression(BoundExpr {
                ty: closure.clone(),
                kind: BoundExprKind::Assignment {
                    operator: lamella_syntax::ast::AssignmentOperator::Assign,
                    target: Box::new(BoundExpr {
                        ty: closure.clone(),
                        kind: BoundExprKind::FieldAccess {
                            receiver: Box::new(BoundExpr {
                                ty: closure.clone(),
                                kind: BoundExprKind::TypeReference(closure.clone()),
                            }),
                            field: Some(singleton.clone()),
                            name: Box::from(crate::lambdalower::SINGLETON_FIELD),
                        },
                    }),
                    value: Box::new(BoundExpr {
                        ty: closure.clone(),
                        kind: BoundExprKind::ObjectCreation {
                            constructor: Some(lamella_binder::MethodReference {
                                declaring_type: closure.clone(),
                                name: Box::from(".ctor"),
                                parameters: Vec::new(),
                                return_type: TypeSymbol::Special(SpecialType::Void),
                                is_static: false,
                                is_vararg: false,
                                instantiation: None,
                                declaring_instantiation: None,
                            }),
                            arguments: Vec::new(),
                            initializer: None,
                        },
                    }),
                    checked: false,
                },
            }),
            span,
        }]),
        span,
    };
    let cctor_signature = method_signature(false, &[], &TypeSig::Void);
    let cctor_token =
        image.add_method_deferred_body(".cctor", &cctor_signature, CCTOR_FLAGS, IL_MANAGED, &[]);
    tokens.insert_method(&closure, ".cctor", &[], cctor_token);
    let ctor_prologue = ConstructorPrologue {
        ctor: object_base_ctor(image, tokens),
        span: None,
        arguments: Vec::new(),
        spilled: Vec::new(),
        leading_body: 0,
        zero_initialize: None,
    };
    let empty_body = BoundStmt {
        kind: lamella_binder::BoundStmtKind::Block(Vec::new()),
        span,
    };
    let ctor_token = emit_bound_body(
        image,
        tokens,
        &closure,
        &[],
        &[],
        ".ctor",
        &TypeSymbol::Special(SpecialType::Void),
        &[],
        &[],
        &empty_body,
        false,
        false,
        ctor_flags(&[Modifier::Public]),
        Some(&ctor_prologue),
        None,
    )?;
    tokens.insert_method(&closure, ".ctor", &[], ctor_token);
    mint_references(&cctor_body, image, tokens);
    emit_bound_body_into(
        cctor_token,
        image,
        tokens,
        &closure,
        ".cctor",
        &TypeSymbol::Special(SpecialType::Void),
        &[],
        &[],
        &cctor_body,
        true,
        CCTOR_FLAGS,
        None,
        None,
    )?;
    let mut body_tokens = Vec::with_capacity(sites.len());
    for site in sites {
        mint_closure_signature_types(image, binder, tokens, site)?;
        let signature = closure_method_signature(tokens, site)?;
        let token = image.add_method_deferred_body(
            &site.method_name,
            &signature,
            METHOD_ASSEMBLY | METHOD_HIDEBYSIG,
            IL_MANAGED,
            &closure_parameter_rows(site),
        );
        reference_delegates::mark_closure_result(image, tokens, token, site);
        tokens.insert_method(&closure, &site.method_name, &site.signature_parameters(), token);
        body_tokens.push(token);
    }
    for (site, token) in sites.iter().zip(body_tokens) {
        if site.creates_display {
            tokens.pending_instance_bodies.push((closure.clone(), token, site.clone()));
        } else {
            land_closure_body(image, binder, tokens, &closure, token, site, None)?;
        }
    }
    Ok(())
}

/// One async method awaiting its machine: everything `emit_async_machine` needs once every
/// source type's rows are placed. Queued on [`Tokens`] by `emit_method_body`'s async arm.
#[derive(Debug)]
pub(crate) struct PendingAsync {
    /// The async method's own `MethodDef`, added with a deferred body in its type's method run.
    pub(crate) stub_token: Token,
    /// The rewrite: machine shape, `MoveNext` body, stub body.
    pub(crate) lowering: crate::awaitlower::AsyncLowering,
    generic: Option<generic::ClosureParameters>,
    /// The declaring type, for the `NestedClass` row and the stub's emission scope.
    pub(crate) enclosing: TypeSymbol,
    /// The stub's frame facts, fixed when its row was added.
    pub(crate) params: Vec<(Box<str>, TypeSymbol)>,
    pub(crate) byref_flags: Vec<ParamPassing>,
    pub(crate) return_symbol: TypeSymbol,
    pub(crate) is_static: bool,
    pub(crate) flags: u16,
}

/// Emits one queued async lowering: the machine (a private sealed nested class -- its TypeDef,
/// fields, default `.ctor` and `MoveNext`), then the STUB's deferred body, which can only encode
/// now that the machine's tokens exist. `MoveNext` itself is added deferred too: its body takes
/// `ldftn` of its OWN token for the resumption delegate.
fn emit_async_machine(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    pending: PendingAsync,
) -> Result<(), crate::EmitError> {
    let machine_token = task_machine::define(image, binder, tokens, &pending);
    let PendingAsync {
        stub_token,
        lowering,
        generic,
        enclosing,
        params,
        byref_flags,
        return_symbol,
        is_static,
        flags,
    } = pending;
    let machine = &lowering.machine_symbol;
    tokens.insert_type(machine, machine_token);
    if let Some(parameters) = &generic {
        emit_closure_parameters(image, tokens, machine_token, parameters);
    }
    if let Some(enclosing_token) = tokens.type_token(&enclosing) {
        image.add_nested_class(machine_token, enclosing_token);
    }
    for (field_name, field_ty) in &lowering.fields {
        mint_signature_type(binder, field_ty, image, tokens)?;
        let signature = field_signature(&type_sig(tokens, field_ty)?);
        let token = image.add_field(field_name, &signature, FIELD_PUBLIC);
        tokens.insert_field(machine, field_name, token);
    }
    let ctor_prologue = ConstructorPrologue {
        ctor: object_base_ctor(image, tokens),
        span: None,
        arguments: Vec::new(),
        spilled: Vec::new(),
        leading_body: 0,
        zero_initialize: None,
    };
    let empty_body = BoundStmt {
        kind: lamella_binder::BoundStmtKind::Block(Vec::new()),
        span: lamella_syntax::span::Span::empty_at(0),
    };
    let ctor_token = emit_bound_body(
        image,
        tokens,
        machine,
        &[],
        &[],
        ".ctor",
        &TypeSymbol::Special(SpecialType::Void),
        &[],
        &[],
        &empty_body,
        false,
        false,
        ctor_flags(&[Modifier::Public]),
        Some(&ctor_prologue),
        None,
    )?;
    tokens.insert_method(machine, ".ctor", &[], ctor_token);
    let move_next_token = task_machine::move_next(image, binder, tokens, &lowering, generic.as_ref(), &return_symbol)?;
    tokens.insert_method(machine, "MoveNext", &[], move_next_token);
    mint_references(&lowering.move_next_body, image, tokens);
    emit_bound_body_into(
        move_next_token,
        image,
        tokens,
        machine,
        "MoveNext",
        &TypeSymbol::Special(SpecialType::Void),
        &[],
        &[],
        &lowering.move_next_body,
        false,
        METHOD_PUBLIC | METHOD_HIDEBYSIG,
        None,
        None,
    )?;
    mint_references(&lowering.stub_body, image, tokens);
    emit_bound_body_into(
        stub_token,
        image,
        tokens,
        &enclosing,
        "<async stub>",
        &return_symbol,
        &params,
        &byref_flags,
        &lowering.stub_body,
        is_static,
        flags,
        None,
        None,
    )?;
    Ok(())
}

/// The tail [`emit_bound_body_in_scope`] takes when the row pre-exists: land the bytes, fill the
/// debug row, and hand the same token back.
fn land_deferred_body(
    image: &mut ImageBuilder,
    token: Token,
    body_bytes: &[u8],
    method_debug: Option<MethodDebug>,
) -> Result<Token, crate::EmitError> {
    image.set_method_body(token, body_bytes);
    if let Some(debug) = method_debug {
        image.set_method_debug(token, debug);
    }
    Ok(token)
}

/// Builds a method's [`MethodDebug`]: its sequence points (instruction byte offsets
/// via `encode_with_offsets`, spans to line/column via the line map), its named
/// locals (slot index plus name), and the body's IL length for the local scope.
fn build_method_debug(
    code: &[Instruction],
    points: &[crate::method::SequencePoint],
    local_names: &[Box<str>],
    local_signature: u32,
    context: &DebugContext,
) -> Result<MethodDebug, crate::EmitError> {
    let (code_bytes, offsets) = encode_with_offsets(code)
        .map_err(|_| crate::EmitError::Unsupported("method body could not be encoded"))?;
    let mut sequence_points: Vec<SequencePoint> = Vec::new();
    for (index, span) in points.iter() {
        let point = match span {
            None => SequencePoint::hidden(offsets[*index as usize]),
            Some(span) if span.start == span.end => continue,
            Some(span) => {
                let lines = context.lines.span_lines(context.source, *span);
                SequencePoint {
                    il_offset: offsets[*index as usize],
                    start_line: lines.start_line,
                    start_column: lines.start_column,
                    end_line: lines.end_line,
                    end_column: lines.end_column,
                    is_hidden: false,
                }
            }
        };
        if sequence_points
            .last()
            .is_some_and(|last| last.il_offset == point.il_offset)
        {
            *sequence_points.last_mut().unwrap() = point;
        } else {
            sequence_points.push(point);
        }
    }
    let locals = local_names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty() && !matches!(name.as_bytes()[0], b'<' | b'$'))
        .map(|(index, name)| LocalVariable {
            index: index as u16,
            name: name.clone(),
        })
        .collect();
    Ok(MethodDebug {
        sequence_points,
        local_signature,
        locals,
        scope_length: code_bytes.len() as u32,
        document: context.document,
    })
}

/// Emits a property's accessors as `get_Name`/`set_Name` methods (a getter
/// returning the property type, a setter taking `value`).
const SEMANTICS_SETTER: u16 = 0x0001;
const SEMANTICS_GETTER: u16 = 0x0002;
const SEMANTICS_ADDON: u16 = 0x0008;
const SEMANTICS_REMOVEON: u16 = 0x0010;

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn emit_property(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    modifiers: &[Modifier],
    ty: &lamella_syntax::ast::TypeRef,
    name: &str,
    getter: Option<&lamella_syntax::ast::Accessor>,
    setter: Option<&lamella_syntax::ast::Accessor>,
    explicit_interface: Option<&lamella_syntax::ast::TypeRef>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let property_ty = binder.canonicalize(&bind_type(ty));
    let is_static = explicit_interface.is_none() && modifiers.contains(&Modifier::Static);
    let is_abstract = modifiers.contains(&Modifier::Abstract);
    let is_bodyless = is_abstract || modifiers.contains(&Modifier::Extern);

    let property_name = match explicit_interface {
        Some(interface) => explicit_interface_member_name(interface, name),
        None => String::from(name),
    };
    let property_sig = type_sig(tokens, &property_ty)?;
    let property_sig = bodyless_return_sig(ty, property_sig, image, tokens);
    let signature = property_signature(!is_static, &[], &property_sig);
    let property = image.add_property(&property_name, &signature, 0);
    if is_readonly_ref(ty) {
        attach_is_readonly(tokens, property);
    }

    let void = TypeSymbol::Special(SpecialType::Void);
    let backing = if is_auto_property(modifiers, getter, setter, false) {
        auto_backing_field(
            image,
            tokens,
            enclosing,
            &auto_property_backing_field_name(explicit_interface, name),
            &property_ty,
        )
    } else {
        None
    };

    if let Some(getter) = getter {
        let accessor = accessor_name("get_", name);
        let flags = property_accessor_flags(
            binder,
            enclosing,
            modifiers,
            &getter.modifiers,
            is_static,
            explicit_interface.is_some(),
            &accessor,
            &[],
        );
        let method_name = explicit_accessor_name(explicit_interface, &accessor);
        let token = if let Some(body) = &getter.body {
            tokens.next_return_is_readonly_ref = is_readonly_ref(ty);
            let token = emit_method_body(
                image, binder, tokens, enclosing, &[], &[], &method_name, &property_ty, &[], &[], body,
                is_static, false, false, flags, None, debug,
            )?;
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image, binder, tokens, enclosing, interface, &accessor, &[], &property_ty,
                    token,
                )?;
            }
            Some(token)
        } else if is_bodyless {
            Some(emit_bodyless_getter(
                image, tokens, &method_name, bodyless_flags(flags),
                ty, &property_sig, &[], &[],
            ))
        } else if let Some(field) = backing {
            let signature =
                method_signature(!is_static, &[], &type_sig(tokens, &property_ty)?);
            let token = emit_auto_accessor(
                image,
                &method_name,
                &signature,
                flags,
                &[],
                field,
                is_static,
                false,
            )?;
            emit_compiler_generated_marker(image, tokens, token);
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image, binder, tokens, enclosing, interface, &accessor, &[], &property_ty,
                    token,
                )?;
            }
            Some(token)
        } else {
            None
        };
        if let Some(token) = token {
            mark_readonly_member(binder, tokens, enclosing, token,
                !is_static && lamella_binder::declaration::is_readonly_accessor(modifiers, getter, backing.is_some()));
            emit_attributes(image, binder, tokens, enclosing, token, &getter.attributes);
            image.add_method_semantics(SEMANTICS_GETTER, token, property);
        }
    }
    if let Some(setter) = setter {
        let accessor = accessor_name("set_", name);
        let flags = property_accessor_flags(
            binder,
            enclosing,
            modifiers,
            &setter.modifiers,
            is_static,
            explicit_interface.is_some(),
            &accessor,
            &[property_ty.clone()],
        );
        let method_name = explicit_accessor_name(explicit_interface, &accessor);
        let params = [(Box::from("value"), property_ty.clone())];
        let marker = setter.is_init.then(|| declared_init_marker(binder, enclosing, explicit_interface, &accessor));
        let setter_void = setter_return_type(image, tokens, marker.as_ref());
        let token = if let Some(body) = &setter.body {
            tokens.next_init_marker = marker;
            let token = emit_method_body(
                image, binder, tokens, enclosing, &[], &[], &method_name, &void, &params, &[], body,
                is_static, false, false, flags, None, debug,
            )?;
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image,
                    binder,
                    tokens,
                    enclosing,
                    interface,
                    &accessor,
                    &[property_ty.clone()],
                    &void,
                    token,
                )?;
            }
            Some(token)
        } else if is_bodyless {
            // As the getter: a static `extern` property's setter has no HASTHIS.
            let signature =
                method_signature(!is_static, &[type_sig(tokens, &property_ty)?], &setter_void);
            Some(image.add_abstract_method(&method_name, &signature, bodyless_flags(flags), &by_value_parameter_names(&params)))
        } else if let Some(field) = backing {
            let signature = method_signature(
                !is_static,
                &[type_sig(tokens, &property_ty)?],
                &setter_void,
            );
            let token = emit_auto_accessor(
                image,
                &method_name,
                &signature,
                flags,
                &by_value_parameter_names(&params),
                field,
                is_static,
                true,
            )?;
            emit_compiler_generated_marker(image, tokens, token);
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image,
                    binder,
                    tokens,
                    enclosing,
                    interface,
                    &accessor,
                    &[property_ty.clone()],
                    &void,
                    token,
                )?;
            }
            Some(token)
        } else {
            None
        };
        if let Some(token) = token {
            mark_readonly_member(binder, tokens, enclosing, token,
                !is_static && lamella_binder::declaration::is_readonly_accessor(modifiers, setter, false));
            emit_value_accessor_attributes(image, binder, tokens, enclosing, token, &setter.attributes);
            image.add_method_semantics(SEMANTICS_SETTER, token, property);
        }
    }
    Ok(property)
}

/// An event declared without an accessor list needs storage only in a class or
/// struct, and only when the event is neither abstract nor external
/// (ECMA-334 2nd ed 17.7.1, Field-like events).
///
/// Each type owns a contiguous run of Field rows (ECMA-335 1st ed II.21.34,
/// TypeDef : 0x02). A field token encodes the row number (ECMA-335 1st ed
/// III.1.9, Metadata Tokens). Reserving a row without writing it would shift
/// all subsequent field tokens.
fn event_has_backing_field(modifiers: &[Modifier], is_interface: bool) -> bool {
    !is_interface && lamella_binder::declaration::event_has_generated_accessors(modifiers)
}

/// The token a synthesized accessor must use to reach its own backing field, which is NOT always
/// the `FieldDef` the pre-pass reserved.
///
///
/// Returns the plain `FieldDef` for a non-generic type, and `None` when the pre-pass reserved no
/// field at all -- which is the caller's signal that this property is not an auto-property.
fn auto_backing_field(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    field_ty: &TypeSymbol,
) -> Option<Token> {
    let definition = tokens.field(enclosing, name)?;
    if self_type_symbol(tokens, enclosing) == *enclosing {
        return Some(definition);
    }
    let parent = self_type_token(image, tokens, enclosing)?;
    let signature = type_sig(tokens, field_ty);
    match signature {
        Ok(signature) => Some(image.member_ref(parent, name, &field_signature(&signature))),
        Err(_) => Some(definition),
    }
}

/// Synthesizes an AUTO-PROPERTY accessor -- the whole of what `{ get; set; }` means. The getter
/// reads the backing field and the setter writes it; there is nothing else in either body.
///
/// ```text
/// instance getter:  ldarg.0; ldfld  <backing>;         ret
/// instance setter:  ldarg.0; ldarg.1; stfld <backing>; ret
/// static   getter:  ldsfld <backing>;                  ret
/// static   setter:  ldarg.0; stsfld <backing>;         ret
/// ```
///
/// The setter's value argument is slot 1 on an instance accessor (slot 0 is `this`) and slot 0 on
/// a static one, which is the only difference between the two pairs beyond the field opcode.
#[allow(clippy::too_many_arguments)]
fn emit_auto_accessor(
    image: &mut ImageBuilder,
    method_name: &str,
    signature: &[u8],
    flags: u16,
    parameter_names: &[ParamRow],
    field: Token,
    is_static: bool,
    is_setter: bool,
) -> Result<Token, crate::EmitError> {
    let mut code = Vec::new();
    if !is_static {
        code.push(Instruction::new(Opcode::Ldarg, Operand::Variable(0)));
    }
    if is_setter {
        code.push(Instruction::new(
            Opcode::Ldarg,
            Operand::Variable(u16::from(!is_static)),
        ));
        code.push(Instruction::new(
            if is_static { Opcode::Stsfld } else { Opcode::Stfld },
            Operand::Token(field),
        ));
    } else {
        code.push(Instruction::new(
            if is_static { Opcode::Ldsfld } else { Opcode::Ldfld },
            Operand::Token(field),
        ));
    }
    code.push(Instruction::simple(Opcode::Ret));
    let body_image = MethodBodyImage {
        max_stack: max_stack(&code).max(1),
        init_locals: false,
        local_var_sig: None,
        code: code.into_boxed_slice(),
        handlers: Box::new([]),
    };
    let body_bytes = write_method_body(&body_image).map_err(|_| {
        crate::EmitError::Unsupported("an auto-property accessor body could not be written")
    })?;
    Ok(image.add_method(
        method_name,
        signature,
        &body_bytes,
        flags,
        IL_MANAGED,
        parameter_names,
    ))
}

/// The enclosing type constructed with all its declaring parameters, including outer ones.
fn self_type_symbol(tokens: &Tokens, enclosing: &TypeSymbol) -> TypeSymbol {
    let Some(info) = tokens.constant_model.get_by_symbol(enclosing) else {
        return enclosing.clone();
    };
    if info.type_parameters.is_empty() {
        return enclosing.clone();
    }
    let TypeSymbol::Named(parts) = enclosing else {
        return enclosing.clone();
    };
    let mut definition_parts = parts.clone();
    if let Some(last) = definition_parts.last_mut() {
        *last = lamella_binder::unmangled_type_name(last);
    }
    let arguments = info.type_parameters.iter().map(|parameter| parameter.as_type()).collect();
    TypeSymbol::Instantiation {
        definition: definition_parts,
        arguments,
    }
}

/// The token naming the type a body is INSIDE, where an instruction operand needs one: the
/// `TypeDef` for an ordinary type, and the `TypeSpec` for `C<!0, !1, ...>` when the type is
/// generic -- because inside `Bag<T>`, `this` has type `Bag<!0>` and not the open definition.
fn self_type_token(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
) -> Option<Token> {
    let instantiation = self_type_symbol(tokens, enclosing);
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &instantiation else {
        return tokens.type_token(enclosing);
    };
    mint_type_spec(&instantiation, definition, arguments, image, tokens)
        .or_else(|| tokens.type_token(enclosing))
}

/// A bodyless accessor's flags: `property_accessor_flags`' answer plus `hidebysig`.
///
fn bodyless_flags(flags: u16) -> u16 {
    flags | METHOD_HIDEBYSIG
}

/// Use the property's type and index parameters for the getter (ECMA-335
/// 1st ed II.22.2.5, PropertySig). Add the return parameter before emitting
/// another method so it stays in the getter's parameter list (ECMA-335
/// 1st ed II.21.24, Method).
#[allow(clippy::too_many_arguments)]
fn emit_bodyless_getter(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    name: &str,
    flags: u16,
    ty: &TypeRef,
    property_sig: &TypeSig,
    indices: &[TypeSig],
    parameters: &[ParamRow],
) -> Token {
    // A static `extern` property's accessor is a static method, so its signature has no HASTHIS
    // (ECMA-335 II.23.2.1); an abstract property is never static.
    let signature = method_signature(flags & METHOD_STATIC == 0, indices, property_sig);
    let token = image.add_abstract_method(name, &signature, flags, parameters);
    if is_readonly_ref(ty) {
        mark_readonly_return(image, tokens, token);
    }
    token
}

/// Computes the flags for a property or indexer accessor. An explicit interface
/// implementation takes its interface slot (ECMA-334 2nd ed 20.4.1, Explicit
/// interface member implementations). A private accessor on a virtual property
/// or indexer has no virtual slot (ECMA-334 4th ed 17.6.3, Virtual, sealed,
/// override, and abstract accessors, and 17.8, Indexers).
#[allow(clippy::too_many_arguments)]
fn property_accessor_flags(
    binder: &Binder,
    enclosing: &TypeSymbol,
    modifiers: &[Modifier],
    accessor_modifiers: &[Modifier],
    is_static: bool,
    explicit: bool,
    accessor: &str,
    params: &[TypeSymbol],
) -> u16 {
    if explicit {
        METHOD_PRIVATE
            | METHOD_VIRTUAL
            | METHOD_FINAL
            | METHOD_NEWSLOT
            | METHOD_HIDEBYSIG
            | SPECIAL_NAME
    } else {
        let visibility = if accessor_modifiers.is_empty() {
            modifiers
        } else {
            accessor_modifiers
        };
        let level = member_visibility(visibility);
        let mut flags = level | SPECIAL_NAME;
        if is_static {
            flags |= METHOD_STATIC;
        } else if level != METHOD_PRIVATE {
            flags |= member_slot_flags(binder, enclosing, modifiers, level, accessor, &[], params);
        }
        flags
    }
}

/// Emits an indexer (17.8) as the property `Item` whose signature carries the index
/// parameters, with `get_Item(indices)` / `set_Item(indices, value)` `specialname` accessors
/// and their `MethodSemantics`. The accessors take the vtable-slot flags of the indexer's
/// `virtual`/`override`/`abstract` modifiers (II.23.1.10), or the interface-implementation
/// slot when the enclosing type implements an interface, exactly as an ordinary property's
/// accessors do.
#[allow(clippy::too_many_arguments)]
fn emit_indexer(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    name: &str,
    modifiers: &[Modifier],
    ty: &lamella_syntax::ast::TypeRef,
    parameters: &[Parameter],
    getter: Option<&lamella_syntax::ast::Accessor>,
    setter: Option<&lamella_syntax::ast::Accessor>,
    explicit_interface: Option<&lamella_syntax::ast::TypeRef>,
    debug: Option<&DebugContext>,
) -> Result<Token, crate::EmitError> {
    let element_ty = binder.canonicalize(&bind_type(ty));
    let index_params: Vec<(Box<str>, TypeSymbol)> = parameters
        .iter()
        .map(|parameter| {
            (
                parameter.name.clone(),
                binder.canonicalize(&bind_type(&parameter.ty)),
            )
        })
        .collect();
    let is_bodyless =
        modifiers.contains(&Modifier::Abstract) || modifiers.contains(&Modifier::Extern);
    let index_param_types: Vec<TypeSymbol> = parameters.iter()
        .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
        .collect();
    let mut passing = byref_flags(parameters);
    let index_flags = if explicit_interface.is_some() {
        METHOD_VIRTUAL
    } else {
        slot_flags(modifiers, member_visibility(modifiers))
    };
    let index_sigs: Vec<TypeSig> = index_params
        .iter()
        .zip(&passing)
        .map(|((_, ty), &mode)| {
            let sig = type_sig(tokens, ty)?;
            Ok(input_signature(image, tokens, sig, mode, index_flags))
        })
        .collect::<Result<_, _>>()?;
    let element_sig = type_sig(tokens, &element_ty)?;
    let property_sig = bodyless_return_sig(ty, element_sig.clone(), image, tokens);
    let property_name = match explicit_interface {
        Some(interface) => explicit_interface_member_name(interface, name),
        None => String::from(name),
    };
    let property = image.add_property(
        &property_name,
        &property_signature(true, &index_sigs, &property_sig),
        0,
    );
    if is_readonly_ref(ty) {
        attach_is_readonly(tokens, property);
    }
    let void = TypeSymbol::Special(SpecialType::Void);
    if let Some(getter) = getter {
        let getter_member = accessor_name("get_", name);
        let getter_name = explicit_accessor_name(explicit_interface, &getter_member);
        let flags = property_accessor_flags(
            binder, enclosing, modifiers, &getter.modifiers, false,
            explicit_interface.is_some(), &getter_member,
            &index_param_types,
        );
        let token = if let Some(body) = &getter.body {
            tokens.next_return_is_readonly_ref = is_readonly_ref(ty);
            Some(emit_method_body(
                image, binder, tokens, enclosing, &[], &[], &getter_name, &element_ty, &index_params, &passing,
                body, false, false, false, flags, None, debug,
            )?)
        } else if is_bodyless {
            Some(emit_bodyless_getter(
                image, tokens, &getter_name, bodyless_flags(flags),
                ty, &property_sig, &index_sigs, &by_value_parameter_names(&index_params),
            ))
        } else {
            None
        };
        if let Some(token) = token {
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image, binder, tokens, enclosing, interface, &getter_member,
                    &index_param_types, &element_ty, token,
                )?;
            }
            mark_readonly_member(binder, tokens, enclosing, token,
                lamella_binder::declaration::is_readonly_accessor(modifiers, getter, false));
            emit_attributes(image, binder, tokens, enclosing, token, &getter.attributes);
            emit_declared_parameter_metadata(
                image,
                binder,
                tokens,
                enclosing,
                token,
                DeclaredMember::plain(&lamella_binder::declared_indexer_accessor_name(
                    "get_",
                    explicit_interface,
                )),
                parameters,
            );
            image.add_method_semantics(SEMANTICS_GETTER, token, property);
        }
    }
    if let Some(setter) = setter {
        let mut params = index_params.clone();
        params.push((Box::from("value"), element_ty.clone()));
        passing.push(ParamPassing::ByValue);
        let setter_member = accessor_name("set_", name);
        let setter_name = explicit_accessor_name(explicit_interface, &setter_member);
        let mut setter_param_types = index_param_types.clone();
        setter_param_types.push(element_ty.clone());
        let flags = property_accessor_flags(
            binder, enclosing, modifiers, &setter.modifiers, false,
            explicit_interface.is_some(), &setter_member,
            &setter_param_types,
        );
        let marker = setter.is_init.then(|| declared_init_marker(binder, enclosing, explicit_interface, &setter_member));
        let token = if let Some(body) = &setter.body {
            tokens.next_init_marker = marker;
            Some(emit_method_body(
                image, binder, tokens, enclosing, &[], &[], &setter_name, &void, &params, &passing,
                body, false, false, false, flags, None, debug,
            )?)
        } else if is_bodyless {
            let mut signature_params = index_sigs.clone();
            signature_params.push(element_sig.clone());
            let result = setter_return_type(image, tokens, marker.as_ref());
            let signature = method_signature(true, &signature_params, &result);
            Some(image.add_abstract_method(
                &setter_name,
                &signature,
                bodyless_flags(flags),
                &by_value_parameter_names(&params),
            ))
        } else {
            None
        };
        if let Some(token) = token {
            if let Some(interface) = explicit_interface {
                emit_explicit_interface_impl(
                    image, binder, tokens, enclosing, interface, &setter_member,
                    &setter_param_types, &void, token,
                )?;
            }
            mark_readonly_member(binder, tokens, enclosing, token,
                lamella_binder::declaration::is_readonly_accessor(modifiers, setter, false));
            emit_value_accessor_attributes(image, binder, tokens, enclosing, token, &setter.attributes);
            emit_declared_parameter_metadata(
                image,
                binder,
                tokens,
                enclosing,
                token,
                DeclaredMember {
                    name: &lamella_binder::declared_indexer_accessor_name(
                        "set_",
                        explicit_interface,
                    ),
                    type_parameter_count: 0,
                    trailing: Some(&element_ty),
                },
                parameters,
            );
            image.add_method_semantics(SEMANTICS_SETTER, token, property);
        }
    }
    Ok(property)
}

/// The name a `[System.Runtime.CompilerServices.IndexerName("X")]` gives an indexer's accessors
/// (`get_X`/`set_X`), its `DefaultMember`, and its Property row. Defaults to `"Item"` (17.8) when
/// the attribute is absent -- as on String's indexer (`get_Chars`) and StringBuilder's.
fn indexer_name(attributes: &[AttributeSection]) -> String {
    for section in attributes {
        for attribute in &section.attributes {
            let Some(last) = attribute.name.parts.last() else {
                continue;
            };
            if &**last != "IndexerName" && &**last != "IndexerNameAttribute" {
                continue;
            }
            if let Some(name) = attribute.arguments.iter()
                .filter_map(AttributeArgument::constructor_argument)
                .find_map(string_literal_value)
            {
                return name;
            }
        }
    }
    String::from("Item")
}

/// Records an indexer accessor's `MethodDef` under the name it is EMITTED as -- `get_Chars` for
/// an indexer carrying `[IndexerName("Chars")]` -- beside the `get_Item` the model synthesizes for
/// every indexer regardless. The token pre-pass calls this for both accessors; see the reasoning
/// there for why one member is reachable under two spellings at all.
///
/// A no-op when the two names agree (every indexer with no `[IndexerName]`), and a no-op when the
/// emitted name is already taken: a type declaring both a renamed indexer and an ordinary method
/// of the accessor's name is a member collision for the binder to report, and overwriting here
/// would answer it by silently retargeting the method's call sites.
fn alias_renamed_accessor(
    tokens: &mut Tokens,
    declaring: &TypeSymbol,
    prefix: &str,
    indexer: &str,
    parameters: &[TypeSymbol],
    token: Token,
) {
    if indexer == "Item" {
        return;
    }
    let emitted = accessor_name(prefix, indexer);
    if tokens.method(declaring, &emitted, parameters).is_some() {
        return;
    }
    tokens.insert_method(declaring, &emitted, parameters, token);
}

/// Emits `[System.Reflection.DefaultMemberAttribute("Item")]` on a type that declares an
/// indexer (17.8), naming the member its `Item` accessors index -- how a consumer discovers
/// the indexer. A no-op for a type with no indexer. The attribute constructor's `MemberRef`
/// is minted on demand, then a `CustomAttribute` row carries the single `"Item"` string
/// argument (II.23.3).
fn emit_default_member_attribute(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    type_token: Token,
    members: &[Member],
) {
    let Some(name) = members.iter().find_map(|member| match member {
        Member::Indexer {
            attributes,
            explicit_interface: None,
            ..
        } => Some(indexer_name(attributes)),
        _ => None,
    }) else {
        return;
    };
    let declaring = TypeSymbol::Named(
        [
            Box::from("System"),
            Box::from("Reflection"),
            Box::from("DefaultMemberAttribute"),
        ]
        .into(),
    );
    let parameters = alloc::vec![TypeSymbol::Special(SpecialType::String)];
    if tokens.method(&declaring, ".ctor", &parameters).is_none() {
        let constructor_ref = lamella_binder::MethodReference {
            declaring_type: declaring.clone(),
            name: ".ctor".into(),
            parameters: parameters.clone(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: None,
        };
        mint_member_ref(&constructor_ref, image, tokens);
    }
    let Some(constructor) = tokens.method(&declaring, ".ctor", &parameters) else {
        return;
    };
    let mut blob = alloc::vec![0x01u8, 0x00];
    encode_ser_string(&name, &mut blob);
    blob.extend_from_slice(&0u16.to_le_bytes());
    image.add_custom_attribute_at(type_token, constructor, &blob, PLACE_DEFAULT_MEMBER);
}

/// The message csc puts in a required-members constructor guard, byte for byte. Measured from a
/// csc-built assembly, not transcribed from documentation: a guard whose text drifts is still a
/// guard, but it stops being the SAME guard, and the point of matching csc is that a consumer
/// cannot tell this compiler's output from its.
const REQUIRED_MEMBERS_OBSOLETE_MESSAGE: &str =
    "Constructors of types with required members are not supported in this version of your compiler.";

/// Mints the `MemberRef` for an attribute constructor the PROGRAM never names -- the compiler
/// synthesizes these -- and returns its token. `None` when the type or constructor cannot be
/// resolved, which is the same lenient posture [`emit_attributes`] takes.
///
fn synthesized_attribute_ctor(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    namespace: &str,
    name: &str,
    parameters: &[TypeSymbol],
) -> Option<Token> {
    let declaring = named_symbol(namespace, name);
    if tokens.method(&declaring, ".ctor", parameters).is_none() {
        let constructor_ref = lamella_binder::MethodReference {
            declaring_type: declaring.clone(),
            name: ".ctor".into(),
            parameters: parameters.to_vec(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: None,
        };
        mint_member_ref(&constructor_ref, image, tokens);
    }
    tokens.method(&declaring, ".ctor", parameters)
}

/// `[System.Runtime.CompilerServices.RequiredMemberAttribute]` on a required field, a required
/// property, or the type that DECLARES one.
///
/// `required` has no metadata flag of its own (II.22.15/II.22.34 have no bit for it), so this
/// attribute IS the encoding -- which is why a consumer that does not decode custom attributes
/// reads every imported member as not-required.
/// `[System.Runtime.CompilerServices.CompilerGenerated]` on a member the COMPILER wrote -- an
/// auto-property's backing field and its two accessors.
///
fn emit_compiler_generated_marker(image: &mut ImageBuilder, tokens: &mut Tokens, target: Token) {
    let Some(constructor) = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Runtime.CompilerServices",
        "CompilerGeneratedAttribute",
        &[],
    ) else {
        return;
    };
    image.add_custom_attribute(target, constructor, &[0x01, 0x00, 0x00, 0x00]);
}

/// `[System.Diagnostics.DebuggerStepThrough]` on a method the compiler wrote around a program's
/// own code -- the synchronous entry point of top-level statements that await, as csc marks it --
/// so a debugger steps through it into the statements it runs.
fn emit_debugger_step_through(image: &mut ImageBuilder, tokens: &mut Tokens, target: Token) {
    let Some(constructor) = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Diagnostics",
        "DebuggerStepThroughAttribute",
        &[],
    ) else {
        return;
    };
    image.add_custom_attribute(target, constructor, &[0x01, 0x00, 0x00, 0x00]);
}

/// `[System.Diagnostics.DebuggerBrowsable(DebuggerBrowsableState.Never)]` on an auto-property's
/// backing field, as csc emits: a debugger then shows the PROPERTY and not the field behind it,
/// which is the whole reason the field has a name no program can type.
///
/// The argument is an enum, so its blob is the underlying `int32` -- `Never` is 0 (II.23.3).
fn emit_debugger_browsable_never(image: &mut ImageBuilder, tokens: &mut Tokens, target: Token) {
    let state = named_symbol("System.Diagnostics", "DebuggerBrowsableState");
    let Some(constructor) = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Diagnostics",
        "DebuggerBrowsableAttribute",
        core::slice::from_ref(&state),
    ) else {
        return;
    };
    image.add_custom_attribute(
        target,
        constructor,
        &[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    );
}

fn emit_required_member_marker(image: &mut ImageBuilder, tokens: &mut Tokens, target: Token) {
    let Some(constructor) = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Runtime.CompilerServices",
        "RequiredMemberAttribute",
        &[],
    ) else {
        return;
    };
    image.add_custom_attribute_at(
        target,
        constructor,
        &[0x01, 0x00, 0x00, 0x00],
        PLACE_REQUIRED_MEMBER,
    );
}

/// The pair csc puts on every constructor of a type with required members that is not itself
/// `[SetsRequiredMembers]`: `[Obsolete(<message>, error: true)]` and
/// `[CompilerFeatureRequired("RequiredMembers")]`.
///
/// **TWO ATTRIBUTES BECAUSE THEY GUARD AGAINST TWO DIFFERENT CONSUMERS, and emitting only one
/// leaves a real hole.** A compiler that knows the feature keys off `CompilerFeatureRequired` and
/// suppresses the obsolete diagnostic; a compiler too old to know EITHER attribute still refuses
/// the constructor, because `Obsolete` with `error: true` has been a hard error since .NET 1.0.
/// Drop the `Obsolete` half and a down-level consumer silently constructs an object with unset
/// required members -- which is the entire failure the feature exists to prevent.
fn emit_required_members_constructor_guard(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    constructor_token: Token,
) {
    emit_obsolete_error(image, tokens, constructor_token, REQUIRED_MEMBERS_OBSOLETE_MESSAGE);
    emit_compiler_feature_required(image, tokens, constructor_token, "RequiredMembers");
}

/// Attaches `[Obsolete(message, true)]` to `target` when a reference supplies `ObsoleteAttribute`:
/// the down-level guard csc writes on a type or member an older compiler must not use.
fn emit_obsolete_error(image: &mut ImageBuilder, tokens: &mut Tokens, target: Token, message: &str) {
    if let Some(obsolete) = synthesized_attribute_ctor(
        image,
        tokens,
        "System",
        "ObsoleteAttribute",
        &[
            TypeSymbol::Special(SpecialType::String),
            TypeSymbol::Special(SpecialType::Boolean),
        ],
    ) {
        let mut blob = alloc::vec![0x01u8, 0x00];
        encode_ser_string(message, &mut blob);
        blob.push(0x01);
        blob.extend_from_slice(&0u16.to_le_bytes());
        image.add_custom_attribute_at(target, obsolete, &blob, PLACE_OBSOLETE_GUARD);
    }
}

/// Attaches `[CompilerFeatureRequired(feature)]` to `target` when a reference supplies the type: a
/// compiler that knows `feature` uses `target`, one that does not refuses it.
fn emit_compiler_feature_required(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    target: Token,
    feature: &str,
) {
    if let Some(constructor) = synthesized_attribute_ctor(
        image,
        tokens,
        "System.Runtime.CompilerServices",
        "CompilerFeatureRequiredAttribute",
        &[TypeSymbol::Special(SpecialType::String)],
    ) {
        let mut blob = alloc::vec![0x01u8, 0x00];
        encode_ser_string(feature, &mut blob);
        blob.extend_from_slice(&0u16.to_le_bytes());
        image.add_custom_attribute_at(target, constructor, &blob, PLACE_FEATURE_REQUIRED);
    }
}

/// Whether an attribute list carries `[SetsRequiredMembers]` -- the one thing that exempts a
/// constructor from the guard pair and from `CS9035`.
///
/// Matched on the LAST name part, with and without the `Attribute` suffix, exactly as
/// [`indexer_name`] matches: a program may write the attribute qualified or not, and C# lets the
/// suffix be omitted (17.2).
fn sets_required_members(attributes: &[AttributeSection]) -> bool {
    declares_attribute(attributes, "SetsRequiredMembers")
}

/// Whether an attribute list carries the attribute `name` (written without its `Attribute` suffix),
/// matched on the LAST name part, with and without the suffix: a program may write the attribute
/// qualified or not, and C# lets the suffix be omitted (17.2).
fn declares_attribute(attributes: &[AttributeSection], name: &str) -> bool {
    attributes.iter().any(|section| {
        section.attributes.iter().any(|attribute| {
            attribute.name.parts.last().is_some_and(|last| {
                last.strip_suffix("Attribute").unwrap_or(last) == name
            })
        })
    })
}

/// Whether this declaration itself declares a `required` field or property -- the condition for the
/// TYPE-level marker, which is deliberately not the condition for the constructor guard. See
/// [`lamella_binder::Binder::has_required_members_in_chain`].
fn declares_required_member(declaration: &TypeDecl) -> bool {
    declaration.members.iter().any(|member| match member {
        Member::Field { modifiers, .. } | Member::Property { modifiers, .. } => {
            modifiers.contains(&Modifier::Required)
        }
        _ => false,
    })
}

/// The `MethodDef` name of a property accessor: `I.get_P` for an explicit-interface
/// implementation (matching the token pre-pass and the model), else the plain `get_P`.
fn explicit_accessor_name(
    explicit_interface: Option<&lamella_syntax::ast::TypeRef>,
    accessor: &str,
) -> String {
    match explicit_interface {
        Some(interface) => explicit_interface_member_name(interface, accessor),
        None => String::from(accessor),
    }
}

/// The `get_`/`set_` accessor method name for a property.
fn accessor_name(prefix: &str, property: &str) -> String {
    let mut name = String::from(prefix);
    name.push_str(property);
    name
}

/// The vtable-slot attributes (II.23.1.10) implied by a member's `virtual`/`override`/
/// `abstract`/`sealed` modifiers, on top of its accessibility: `virtual` and plain `abstract` open
/// a fresh slot (Virtual | NewSlot); `override` reuses the inherited slot (Virtual, no
/// NewSlot); `abstract` additionally marks the method bodyless (Abstract); `sealed override`
/// closes the slot to further overriding (Final, 17.5.6). A member with none of these keeps the
/// default non-virtual binding (0).
///
/// **THE ONE STATEMENT OF THIS RULE.** Every member kind that can carry these modifiers --
/// method, property, indexer and both forms of event -- calls this function rather than
/// restating it, so a slot attribute is decided in one place for all of them.
fn slot_flags(modifiers: &[Modifier], visibility: u16) -> u16 {
    let is_abstract = modifiers.contains(&Modifier::Abstract);
    let is_virtual = modifiers.contains(&Modifier::Virtual);
    let is_override = modifiers.contains(&Modifier::Override);
    if !(is_abstract || is_virtual || is_override) {
        return 0;
    }
    let mut flags = METHOD_VIRTUAL | METHOD_HIDEBYSIG;
    if is_virtual || (is_abstract && !is_override) {
        flags |= METHOD_NEWSLOT;
    }
    if is_abstract {
        flags |= METHOD_ABSTRACT;
    }
    if modifiers.contains(&Modifier::Sealed) {
        flags |= METHOD_FINAL;
    }
    if visibility & 0x0007 == 0x0003 {
        flags |= METHOD_CHECK_ACCESS_ON_OVERRIDE;
    }
    flags
}

fn declares_input_method(
    binder: &Binder, enclosing: &TypeSymbol, name: &str,
    method_parameters: &[TypeParameterSymbol], params: &[TypeSymbol],
) -> bool {
    params.iter().any(|ty| matches!(ty, TypeSymbol::ByRef(_)))
        && binder.model().get_by_symbol(enclosing).is_some_and(|info| {
            info.methods_named(name).any(|m| {
                m.type_parameters.len() == method_parameters.len() && m.parameters.len() == params.len()
                    && m.signature_parameter_modes().any(|mode| mode == ParameterMode::In)
                    && m.parameters.iter().zip(params).all(|(a, b)| {
                        a.same_signature_type(b, &m.type_parameters, method_parameters)
                    })
            })
        })
}

/// A member keeps the slot requested by its modifiers. When a public instance
/// member implements an interface (ECMA-334 2nd ed 20.4.2, Interface mapping)
/// and has no slot of its own, the emitter normally gives it a sealed virtual slot.
/// For an input parameter (ECMA-334 7th ed 15.6.2.3, Input parameters), the
/// interface signature carries a required modifier that the nonvirtual method
/// lacks. Since the modifier affects signature matching (ECMA-335 1st ed
/// II.7.1.1, modreq and modopt), a private bridge takes the slot and calls
/// the nonvirtual method.
///
/// `emitted_name` and `params` are the method's own name and parameter types (`add_E`, `get_P`,
/// `get_Item` with its indices), which is what an interface member is matched on. `visibility`
/// is the method's effective accessibility: an accessor with its own modifier has its own.
///
///
/// **EVERY MEMBER KIND ASKS HERE: method, property and indexer accessor, and both event forms.**
fn member_slot_flags(
    binder: &Binder,
    enclosing: &TypeSymbol,
    modifiers: &[Modifier],
    visibility: u16,
    emitted_name: &str,
    method_parameters: &[TypeParameterSymbol],
    params: &[TypeSymbol],
) -> u16 {
    let declared = slot_flags(modifiers, visibility);
    if declared != 0 {
        return declared;
    }
    let public_instance = !modifiers.contains(&Modifier::Static) && visibility & 0x0007 == 0x0006;
    if public_instance && binder.method_implements_interface(enclosing, emitted_name, method_parameters, params)
        && !declares_input_method(binder, enclosing, emitted_name, method_parameters, params)
    {
        METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL | METHOD_HIDEBYSIG
    } else {
        0
    }
}

/// The MemberAccess bits (II.23.1.5 / .10) for a member's declared modifiers: Public (6),
/// `protected` = Family (4), `internal` = Assembly (3), `protected internal` = FamORAssem (5),
/// else Private (1, the C# default for a class member). So reflection's NonPublic/Public
/// binding flags see the real accessibility (a `private` field is not reported as public).
fn member_visibility(modifiers: &[Modifier]) -> u16 {
    if let Some(bits) = crate::accessibility::family_visibility(modifiers) { return bits; }
    if modifiers.contains(&Modifier::Public) {
        0x0006
    } else if modifiers.contains(&Modifier::Protected) {
        if modifiers.contains(&Modifier::Internal) {
            0x0005
        } else {
            0x0004
        }
    } else if modifiers.contains(&Modifier::Internal) {
        0x0003
    } else {
        0x0001
    }
}

/// A custom attribute identifies its constructor (ECMA-335 1st ed II.21.10,
/// CustomAttribute). Check each buffer marker separately so the emitter can
/// omit a marker whose constructor is unavailable and still emit the others.
fn buffer_attribute_ctor(
    image: &mut ImageBuilder,
    model: &Model,
    tokens: &mut Tokens,
    name: &str,
    parameters: &[TypeSymbol],
) -> Option<Token> {
    use lamella_binder::Accessibility;
    let namespace = "System.Runtime.CompilerServices";
    let info = model.get(namespace, name)?;
    let internal = info.assembly.is_none() || info.internals_visible;
    let accessible = |access| {
        access == Accessibility::Public
            || internal && matches!(access, Accessibility::Internal | Accessibility::ProtectedInternal)
    };
    if !accessible(info.accessibility)
        || !info.constructors.iter().any(|ctor| {
            accessible(ctor.accessibility) && !ctor.is_vararg && ctor.parameters == parameters
        })
    {
        return None;
    }
    synthesized_attribute_ctor(image, tokens, namespace, name, parameters)
}

fn emit_buffer_attribute(
    image: &mut ImageBuilder,
    model: &Model,
    tokens: &mut Tokens,
    field: Token,
    layout: lamella_binder::symbols::FixedBufferInfo,
) {
    let parameters = [named_symbol("System", "Type"), TypeSymbol::Special(SpecialType::Int32)];
    let Some(ctor) =
        buffer_attribute_ctor(image, model, tokens, "FixedBufferAttribute", &parameters)
    else {
        return;
    };
    let mut blob = alloc::vec![1, 0];
    encode_ser_string(&model.buffer_element_name(layout.element), &mut blob);
    blob.extend_from_slice(&layout.length.to_le_bytes());
    blob.extend_from_slice(&0u16.to_le_bytes());
    image.add_custom_attribute(field, ctor, &blob);
}

/// Adds a `Field` row per declarator, with the field's signature and flags. Field
/// initializers (which would run in a constructor) are not emitted yet.
fn emit_field(
    image: &mut ImageBuilder,
    binder: &Binder,
    tokens: &mut Tokens,
    enclosing: &TypeSymbol,
    modifiers: &[Modifier],
    ty: &lamella_syntax::ast::TypeRef,
    declarators: &[VariableDeclarator],
) -> Result<(), crate::EmitError> {
    let field_ty = binder.canonicalize(&bind_type(ty));
    let signature = field_signature(&type_sig(tokens, &field_ty)?);
    let visibility = member_visibility(modifiers);
    let is_const = modifiers.contains(&Modifier::Const);
    let is_static = is_const || modifiers.contains(&Modifier::Static);
    for declarator in declarators {
        if let Some((storage, layout)) =
            binder.model().buffer_info_for_field(enclosing, &declarator.name)
        {
            let signature = field_signature(&type_sig(tokens, &storage)?);
            let field = image.add_field(&declarator.name, &signature, visibility);
            emit_buffer_attribute(image, binder.model(), tokens, field, layout);
            continue;
        }
        let constant = if is_const {
            const_field_row(binder.model(), enclosing, &declarator.name, &field_ty)
        } else {
            None
        };
        let mut flags = visibility;
        if is_static {
            flags |= FIELD_STATIC;
        }
        if modifiers.contains(&Modifier::Readonly) {
            flags |= FIELD_INITONLY;
        }
        let is_const_decimal =
            is_const && matches!(field_ty, TypeSymbol::Special(SpecialType::Decimal));
        if is_const && !is_const_decimal && constant.is_none() {
            return Err(crate::EmitError::Unsupported(
                "a `const` field whose value the compiler did not fold",
            ));
        }
        if constant.is_some() {
            flags |= FIELD_LITERAL | FIELD_HAS_DEFAULT;
        } else if is_const_decimal {
            flags |= FIELD_INITONLY;
        }
        let field = image.add_field(&declarator.name, &signature, flags);
        if let Some((element, value)) = constant {
            image.add_constant(field, element, &value);
        } else if is_const_decimal {
            emit_decimal_constant_attribute(image, tokens, binder, enclosing, &declarator.name, field);
        }
    }
    Ok(())
}

/// The `Constant` row (II.22.9) for a `const` field: its element-type byte and value bytes, taken
/// from the literal the binder folded for the field. `None` if the field has no folded value or is
/// a type with no `Constant` encoding -- e.g. `decimal`, which uses a `DecimalConstantAttribute`
/// (not yet emitted), so a `const decimal` falls back to a plain static field.
fn const_field_row(
    model: &Model,
    enclosing: &TypeSymbol,
    name: &str,
    field_ty: &TypeSymbol,
) -> Option<(u8, alloc::vec::Vec<u8>)> {
    let literal = model.get_by_symbol(enclosing)?.find_field(name)?.constant.clone()?;
    constant_row(model, field_ty, &literal)
}

/// Return the element type and little-endian value for a field or parameter,
/// or None if the value has no encoding (ECMA-335 1st ed II.21.9, Constant : 0x0B).
/// The signature keeps its native type. The constant uses the 32-bit range
/// for its sign (C# 9.0 proposal, Native-sized integers, Constants).
///
///
fn constant_row(
    model: &Model,
    field_ty: &TypeSymbol,
    literal: &Literal,
) -> Option<(u8, alloc::vec::Vec<u8>)> {
    let literal = literal.clone();
    if matches!(literal, Literal::Null) {
        return Some((0x12, alloc::vec![0u8; 4]));
    }
    let field_ty = lamella_binder::nullable_underlying(field_ty).unwrap_or(field_ty);
    if model
        .get_by_symbol(field_ty)
        .is_some_and(|info| info.kind == lamella_binder::TypeKind::Enum)
    {
        let underlying = TypeSymbol::Special(enum_underlying(model, field_ty));
        let (element, width) = enum_constant_encoding(&underlying).ok()?;
        let value = lamella_binder::literal_int_value(&literal)?;
        return Some((element, value.to_le_bytes()[..width].to_vec()));
    }
    let TypeSymbol::Special(special) = field_ty else {
        return None;
    };
    let special = match special {
        SpecialType::NInt => &SpecialType::Int32,
        SpecialType::NUInt => &SpecialType::UInt32,
        _ => special,
    };
    let element = primitive_element_code(*special)?;
    let mut value = alloc::vec::Vec::new();
    match (special, &literal) {
        (SpecialType::Boolean, Literal::Boolean(set)) => value.push(u8::from(*set)),
        (SpecialType::Char, Literal::Character(unit)) => value.extend_from_slice(&unit.to_le_bytes()),
        (SpecialType::String, Literal::String(units)) => {
            for unit in units.iter() {
                value.extend_from_slice(&unit.to_le_bytes());
            }
        }
        (SpecialType::Single, Literal::Real { bits, .. }) => {
            value.extend_from_slice(&lamella_binder::single_constant(*bits).to_le_bytes());
        }
        (SpecialType::Double, Literal::Real { bits, .. }) => {
            value.extend_from_slice(&f64::from_bits(*bits).to_le_bytes());
        }
        (_, Literal::Integer { value: int, .. }) => encode_integer(*special, *int, &mut value)?,
        _ => return None,
    }
    Some((element, value))
}

/// Walks a bound body, minting tokens for the things it references so emission can
/// look them up: string literals go into the `#US` heap.
fn mint_references(stmt: &BoundStmt, image: &mut ImageBuilder, tokens: &mut Tokens) {
    match &stmt.kind {
        BoundStmtKind::Block(statements) => {
            for statement in statements {
                mint_references(statement, image, tokens);
            }
        }
        BoundStmtKind::Local { ty, declarators } => {
            mint_named_type_token(ty, image, tokens);
            for declarator in declarators {
                if let Some(initializer) = &declarator.initializer {
                    mint_in_expr(initializer, image, tokens);
                }
            }
        }
        BoundStmtKind::Expression(expr) => mint_in_expr(expr, image, tokens),
        BoundStmtKind::Return(Some(value)) => mint_in_expr(value, image, tokens),
        BoundStmtKind::Yield(Some(value), _) => mint_in_expr(value, image, tokens),
        BoundStmtKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            mint_in_expr(condition, image, tokens);
            mint_references(then_branch, image, tokens);
            if let Some(else_branch) = else_branch {
                mint_references(else_branch, image, tokens);
            }
        }
        BoundStmtKind::While { condition, body } | BoundStmtKind::DoWhile { body, condition } => {
            mint_in_expr(condition, image, tokens);
            mint_references(body, image, tokens);
        }
        BoundStmtKind::For {
            initializer,
            condition,
            iterators,
            body,
        } => {
            for statement in initializer {
                mint_references(statement, image, tokens);
            }
            if let Some(condition) = condition {
                mint_in_expr(condition, image, tokens);
            }
            for iterator in iterators {
                mint_references(iterator, image, tokens);
            }
            mint_references(body, image, tokens);
        }
        BoundStmtKind::Checked(inner) | BoundStmtKind::Unchecked(inner) => {
            mint_references(inner, image, tokens);
        }
        BoundStmtKind::Throw(Some(expr)) => mint_in_expr(expr, image, tokens),
        BoundStmtKind::Try {
            body,
            catches,
            finally,
        } => {
            mint_references(body, image, tokens);
            for catch in catches {
                let ty = catch
                    .exception_type
                    .clone()
                    .unwrap_or(TypeSymbol::Special(SpecialType::Object));
                mint_type_token(image, tokens, &ty);
                if let Some(filter) = &catch.filter {
                    mint_in_expr(filter, image, tokens);
                }
                mint_references(&catch.body, image, tokens);
            }
            if let Some(finally) = finally {
                mint_references(finally, image, tokens);
            }
        }
        BoundStmtKind::Switch {
            expression,
            sections,
            ..
        } => {
            mint_in_expr(expression, image, tokens);
            for label in sections.iter().flat_map(|section| &section.labels) {
                if let lamella_binder::BoundSwitchLabel::Pattern { test, guard, .. } = label {
                    for part in test.iter().chain(guard) {
                        mint_in_expr(part, image, tokens);
                    }
                }
            }
            let mut has_string_case = false;
            for section in sections {
                for label in &section.labels {
                    if let lamella_binder::BoundSwitchLabel::CaseString(text) = label {
                        let token = image.user_string(text);
                        tokens.insert_string(text, token);
                        has_string_case = true;
                    }
                }
                for statement in &section.statements {
                    mint_references(statement, image, tokens);
                }
            }
            if has_string_case {
                mint_member_ref(&string_equality_reference(), image, tokens);
            }
        }
        BoundStmtKind::ForEach {
            element_type,
            collection,
            element_conversion,
            body,
            ..
        } => {
            mint_named_type_token(element_type, image, tokens);
            mint_in_expr(collection, image, tokens);
            if let Some(conversion) = element_conversion {
                mint_in_expr(conversion, image, tokens);
            }
            mint_references(body, image, tokens);
        }
        BoundStmtKind::Fixed {
            element,
            init,
            body,
            ..
        } => {
            mint_in_expr(init, image, tokens);
            mint_type_token(image, tokens, crate::method::fixed_array_element(&init.ty, element));
            if matches!(init.ty, TypeSymbol::Special(SpecialType::String)) {
                mint_member_ref(&offset_to_string_data_reference(), image, tokens);
            }
            mint_array_members(&init.ty, image, tokens);
            if matches!(&init.ty, TypeSymbol::Array { rank, .. } if *rank > 1) {
                mint_member_ref(&array_length_reference(), image, tokens);
            }
            mint_references(body, image, tokens);
        }
        BoundStmtKind::Labeled { body, .. } => mint_references(body, image, tokens),
        _ => {}
    }
}

/// Mints tokens an expression and its sub-expressions reference.
/// Mints the `MemberRef` for a delegate's runtime constructor, keyed `(delegate, ".ctor", &[])` --
/// the unique-ctor convention `emit_delegate_creation`, `emit_cached_delegate` and the
/// source-delegate pre-pass all use (`native int` is not a [`TypeSymbol`], so it cannot be a key).
///
///
/// The SIGNATURE does not change with the instantiation: a delegate's runtime constructor is
/// `(object, native int)` in every delegate ever declared, and neither parameter can mention a
/// type parameter. So there is no open-signature step here -- the definition's signature and the
/// substituted one are the same bytes.
fn mint_delegate_ctor(delegate_type: &TypeSymbol, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if tokens.method(delegate_type, ".ctor", &[]).is_some() {
        return;
    }
    let ctor_sig = method_signature(true, &[TypeSig::Object, TypeSig::NativeInt], &TypeSig::Void);
    let parent = match delegate_type {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => mint_type_spec(delegate_type, definition, arguments, image, tokens),
        _ => split_type_name(delegate_type).map(|(namespace, name)| {
            mint_named_type_token(delegate_type, image, tokens);
            scoped_type_ref(image, tokens, &namespace, &name)
        }),
    };
    if let Some(parent) = parent {
        let ctor = image.member_ref(parent, ".ctor", &ctor_sig);
        tokens.insert_method(delegate_type, ".ctor", &[], ctor);
    }
}

/// Mints a property's write accessor with its declaring instantiation.
fn mint_property_setter(target: &BoundExpr, image: &mut ImageBuilder, tokens: &mut Tokens) {
    let BoundExprKind::PropertyAccess {
        receiver,
        setter_declaring_type,
        setter_instantiation,
        name,
        ..
    } = &target.kind else {
        return;
    };
    let setter = lamella_binder::MethodReference {
        declaring_type: setter_declaring_type.clone(),
        name: accessor_name("set_", name).into(),
        parameters: alloc::vec![target.ty.clone()],
        return_type: TypeSymbol::Special(SpecialType::Void),
        is_static: matches!(receiver.kind, BoundExprKind::TypeReference(_)),
        is_vararg: false,
        instantiation: None,
        // Constructed declaring types use a TypeSpec parent and the definition's open
        // signature. The setter can be inherited from a different type than the getter.
        declaring_instantiation: setter_instantiation.clone(),
    };
    if tokens
        .method(&setter.declaring_type, &setter.name, &setter.parameters)
        .is_none()
    {
        mint_member_ref(&setter, image, tokens);
    }
}

/// Steps and arithmetic on `T**` need the size of `T*` (ECMA-334 2nd ed
/// 25.5.5, Pointer increment and decrement, and 25.5.6, Pointer arithmetic).
/// The pointer width depends on the target, so the emitted `sizeof` needs
/// a token for `T*` (ECMA-334 2nd ed 25.5.8, The sizeof operator).
fn mint_pointer_stride(ty: &TypeSymbol, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if let TypeSymbol::Pointer(element) = ty
        && matches!(element.as_ref(), TypeSymbol::Pointer(_))
    {
        mint_type_token(image, tokens, element);
    }
}

fn mint_pattern_test(
    test: &lamella_binder::bound::PatternTest,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    for slot in &test.slots {
        mint_type_token(image, tokens, &slot.ty);
    }
    for part in test.children() {
        mint_in_expr(part, image, tokens);
    }
}

fn mint_in_expr(expr: &BoundExpr, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if let BoundExprKind::Postfix { step: Some(step), .. } = &expr.kind {
        mint_member_ref(&step.operator, image, tokens);
        if let Some(conversion) = &step.result_conversion {
            mint_member_ref(conversion, image, tokens);
        }
    }
    match &expr.kind {
        BoundExprKind::PatternTest(test) => mint_pattern_test(test, image, tokens),
        BoundExprKind::SwitchExpression {
            governing,
            arms,
            fallback,
            ..
        } => {
            mint_in_expr(governing, image, tokens);
            for arm in arms {
                if let Some(test) = &arm.test {
                    mint_in_expr(test, image, tokens);
                }
                if let Some(guard) = &arm.guard {
                    mint_in_expr(guard, image, tokens);
                }
                mint_in_expr(&arm.value, image, tokens);
            }
            if let Some(fallback) = fallback {
                mint_in_expr(fallback, image, tokens);
            }
        }
        BoundExprKind::Literal(Literal::String(text)) => {
            let token = image.user_string(text);
            tokens.insert_string(text, token);
        }
        BoundExprKind::Literal(Literal::Decimal { .. }) => {
            mint_decimal_ctor(image, tokens);
        }
        BoundExprKind::Binary {
            left,
            right,
            operator,
            ..
        } => {
            use lamella_syntax::ast::BinaryOperator as Op;
            if let Some(call) = crate::expr::concat_call(expr, &tokens.constant_model) {
                match call {
                    crate::expr::ConcatCall::Literal(text) => {
                        let token = image.user_string(&text);
                        tokens.insert_string(&text, token);
                    }
                    crate::expr::ConcatCall::Fixed {
                        reference,
                        arguments,
                    } => {
                        for argument in &arguments {
                            mint_in_expr(argument, image, tokens);
                        }
                        mint_member_ref(&reference, image, tokens);
                    }
                    crate::expr::ConcatCall::Packed { reference, array } => {
                        mint_in_expr(&array, image, tokens);
                        mint_member_ref(&reference, image, tokens);
                    }
                }
                return;
            }
            mint_in_expr(left, image, tokens);
            mint_in_expr(right, image, tokens);
            if matches!(operator, Op::Add | Op::Subtract) {
                mint_pointer_stride(&left.ty, image, tokens);
            }
            if matches!(operator, Op::Add) {
                mint_pointer_stride(&right.ty, image, tokens);
            }
            if matches!(operator, Op::Equal | Op::NotEqual)
                && is_string(&left.ty)
                && is_string(&right.ty)
            {
                mint_member_ref(&string_equality_reference(), image, tokens);
            }
        }
        BoundExprKind::Unary { operand, .. }
        | BoundExprKind::Postfix { operand, .. }
        | BoundExprKind::Ref { operand, .. } => {
            mint_in_expr(operand, image, tokens);
            let increment = match &expr.kind {
                BoundExprKind::Unary {
                    operator: lamella_syntax::ast::UnaryOperator::PreIncrement, ..
                } | BoundExprKind::Postfix {
                    operator: lamella_syntax::ast::PostfixOperator::Increment, ..
                } => Some(true),
                BoundExprKind::Unary {
                    operator: lamella_syntax::ast::UnaryOperator::PreDecrement, ..
                } | BoundExprKind::Postfix {
                    operator: lamella_syntax::ast::PostfixOperator::Decrement, ..
                } => Some(false),
                _ => None,
            };
            if let Some(increment) = increment {
                mint_property_setter(operand, image, tokens);
                if !matches!(&expr.kind, BoundExprKind::Postfix { step: Some(_), .. }) {
                    mint_pointer_stride(&operand.ty, image, tokens);
                    mint_nullable_step(&operand.ty, increment, image, tokens);
                }
            }
            if matches!(operand.ty, TypeSymbol::Special(SpecialType::Decimal)) {
                mint_decimal_step("op_Increment", image, tokens);
                mint_decimal_step("op_Decrement", image, tokens);
            }
        }
        BoundExprKind::Conversion {
            operand,
            conversion,
        } => {
            mint_in_expr(operand, image, tokens);
            // The box token names the operand's value type
            // (ECMA-335 1st ed III.4.1; 4th ed III.4.1).
            if matches!(conversion, ConversionKind::Boxing) {
                mint_value_type_token(&operand.ty, image, tokens);
            }
        }
        BoundExprKind::Cast { operand, .. } => {
            mint_in_expr(operand, image, tokens);
            // Unboxing from a reference source needs the target value type's token for
            // `unbox` and `ldobj` (ECMA-335 1st ed III.4.30, III.4.12;
            // 4th ed III.4.32, III.4.13). A string cast names its target for castclass
            // (ECMA-335 1st ed III.4.3; 4th ed III.4.3). Boxing to object, a base class
            // or an interface names the operand's value type for box
            // (ECMA-335 1st ed III.4.1; 4th ed III.4.1).
            let reference_source = match &operand.ty {
                TypeSymbol::Special(SpecialType::Object | SpecialType::String)
                | TypeSymbol::Array { .. } => true,
                TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => !is_value_type(&operand.ty, tokens),
                _ => false,
            };
            if reference_source && is_value_type(&expr.ty, tokens)
                || matches!(expr.ty, TypeSymbol::Special(SpecialType::String))
            {
                mint_value_type_token(&expr.ty, image, tokens);
            }
            if matches!(
                expr.ty,
                TypeSymbol::Special(SpecialType::Object)
                    | TypeSymbol::Named(_)
                    | TypeSymbol::Instantiation { .. }
            ) && !is_value_type(&expr.ty, tokens)
                && is_value_type(&operand.ty, tokens)
            {
                mint_value_type_token(&operand.ty, image, tokens);
            }
            // A reference cast names its target: a class, interface or delegate (including a
            // constructed generic type), or an array TypeSpec such as `(int[])arr.Clone()`
            // (ECMA-335 1st ed III.4.3; 4th ed III.4.3).
            if matches!(expr.ty, TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. })
                && !is_value_type(&expr.ty, tokens)
                || matches!(expr.ty, TypeSymbol::Array { .. })
            {
                mint_type_token(image, tokens, &expr.ty);
            }
        }
        BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => {
            mint_in_expr(inner, image, tokens);
        }
        BoundExprKind::Call {
            callee,
            arguments,
            method,
        } => {
            mint_in_expr(callee, image, tokens);
            for argument in arguments {
                mint_in_expr(argument, image, tokens);
            }
            if let (BoundExprKind::MethodGroup { receiver, .. }, Some(method)) =
                (&callee.kind, method)
            {
                if is_value_type(&receiver.ty, tokens) && method.declaring_type != receiver.ty {
                    mint_value_type_token(&receiver.ty, image, tokens);
                }
            }
            if let Some(method) = method {
                if index_initializer::mint_init_indexer(method, image, tokens) { return; }
                if let Some(instantiation) = method.instantiation.as_deref() {
                    mint_generic_call_site(method, instantiation, image, tokens);
                } else {
                    if let (_, Some(extras)) = crate::expr::split_vararg_arguments(arguments) {
                        if !extras.is_empty() {
                            mint_vararg_site_ref(method, extras, image, tokens);
                        }
                    }
                    let def_key = if method.is_vararg {
                        crate::expr::vararg_lookup_params(&method.parameters, &[])
                    } else {
                        method.parameters.clone()
                    };
                    let receiver = match &callee.kind {
                        BoundExprKind::MethodGroup { receiver, .. } => Some(&**receiver),
                        _ => None,
                    };
                    let target = match crate::expr::own_override_target(method, receiver, tokens) {
                        Some(value_type) => lamella_binder::MethodReference {
                            declaring_type: value_type.clone(),
                            ..method.clone()
                        },
                        None => method.clone(),
                    };
                    if tokens
                        .method(&target.declaring_type, &target.name, &def_key)
                        .is_none()
                    {
                        mint_member_ref(&target, image, tokens);
                    }
                }
            }
        }
        BoundExprKind::StackAlloc {
            element,
            count,
            span_constructor,
            initializer,
        } => {
            mint_in_expr(count, image, tokens);
            for value in initializer {
                mint_in_expr(value, image, tokens);
            }
            let array_lowering = span_constructor
                .as_ref()
                .is_some_and(|ctor| !matches!(ctor.parameters.first(), Some(TypeSymbol::Pointer(_))));
            if array_lowering || (!initializer.is_empty() && !matches!(element, TypeSymbol::Special(_))) {
                mint_type_token(image, tokens, element);
            }
            if let Some(constructor) = span_constructor
                && tokens
                    .method(
                        &constructor.declaring_type,
                        &constructor.name,
                        &constructor.parameters,
                    )
                    .is_none()
            {
                mint_member_ref(constructor, image, tokens);
            }
        }
        BoundExprKind::BaseOf(instance) => mint_in_expr(instance, image, tokens),
        BoundExprKind::Initialize {
            target,
            initializer,
        } => {
            mint_in_expr(target, image, tokens);
            mint_in_initializer(initializer, image, tokens);
        }
        BoundExprKind::ObjectCreation {
            arguments,
            constructor,
            initializer,
        } => {
            for argument in arguments {
                mint_in_expr(argument, image, tokens);
            }
            if let Some(initializer) = initializer {
                mint_in_initializer(initializer, image, tokens);
            }
            if let Some(constructor) = constructor {
                if let (_, Some(extras)) = crate::expr::split_vararg_arguments(arguments) {
                    if !extras.is_empty() {
                        mint_vararg_site_ref(constructor, extras, image, tokens);
                    }
                }
                let def_key = if constructor.is_vararg {
                    crate::expr::vararg_lookup_params(&constructor.parameters, &[])
                } else {
                    constructor.parameters.clone()
                };
                let initobj_creation =
                    constructor.parameters.is_empty() && is_value_type(&constructor.declaring_type, tokens);
                if initobj_creation {
                    mint_value_type_token(&constructor.declaring_type, image, tokens);
                } else if let Some(instantiation) = constructor.instantiation.as_deref() {
                    // Keyed by its declaration, as a call is.
                    mint_generic_call_site(constructor, instantiation, image, tokens);
                } else if tokens
                    .method(&constructor.declaring_type, &constructor.name, &def_key)
                    .is_none()
                {
                    mint_member_ref(constructor, image, tokens);
                }
            }
        }
        BoundExprKind::DelegateCreation {
            delegate_type,
            target,
            receiver,
            ..
        } => {
            if let Some(receiver) = receiver {
                mint_in_expr(receiver, image, tokens);
            }
            // A target keyed by its declaration is named as a call of it is: two members of a
            // constructed type whose parameter types read alike keep two references.
            mint_reference(target, image, tokens);
            mint_delegate_ctor(delegate_type, image, tokens);
        }
        BoundExprKind::CachedDelegate { delegate_type, .. } => {
            mint_delegate_ctor(delegate_type, image, tokens);
        }
        BoundExprKind::FieldAccess {
            receiver, field, ..
        } => {
            mint_in_expr(receiver, image, tokens);
            if let Some(field) = field {
                if field.constant.is_none()
                    && tokens.field(&field.declaring_type, &field.name).is_none()
                {
                    mint_field_ref(field, image, tokens);
                }
                if let Some(Literal::String(text)) = &field.constant {
                    let token = image.user_string(text);
                    tokens.insert_string(text, token);
                }
                if matches!(&field.constant, Some(Literal::Decimal { .. })) {
                    mint_decimal_ctor(image, tokens);
                }
            }
        }
        BoundExprKind::MethodGroup { receiver, .. } => mint_in_expr(receiver, image, tokens),
        BoundExprKind::PropertyAccess {
            receiver,
            declaring_type,
            getter_instantiation,
            name,
            ..
        } => {
            mint_in_expr(receiver, image, tokens);
            let getter = lamella_binder::MethodReference {
                declaring_type: declaring_type.clone(),
                name: accessor_name("get_", name).into(),
                parameters: Vec::new(),
                return_type: expr.ty.clone(),
                is_static: matches!(receiver.kind, BoundExprKind::TypeReference(_)),
                is_vararg: false,
                instantiation: None,
                declaring_instantiation: getter_instantiation.clone(),
            };
            if tokens
                .method(&getter.declaring_type, &getter.name, &getter.parameters)
                .is_none()
            {
                mint_member_ref(&getter, image, tokens);
            }
        }
        BoundExprKind::ArrayCreation { lengths, elements } => {
            for length in lengths {
                mint_in_expr(length, image, tokens);
            }
            for element in elements {
                mint_in_expr(element, image, tokens);
            }
            if let TypeSymbol::Array { element, .. } = &expr.ty {
                mint_type_token(image, tokens, element);
            }
            mint_array_members(&expr.ty, image, tokens);
        }
        BoundExprKind::ElementAccess { receiver, indices } => {
            mint_in_expr(receiver, image, tokens);
            for index in indices {
                mint_in_expr(index, image, tokens);
            }
            mint_array_members(&receiver.ty, image, tokens);
            mint_type_token(image, tokens, &expr.ty);
            if matches!(receiver.ty, TypeSymbol::Special(SpecialType::String)) {
                let getter = lamella_binder::MethodReference {
                    declaring_type: TypeSymbol::Special(SpecialType::String),
                    name: "get_Chars".into(),
                    parameters: alloc::vec![TypeSymbol::Special(SpecialType::Int32)],
                    return_type: TypeSymbol::Special(SpecialType::Char),
                    is_static: false,
                    is_vararg: false,
                    instantiation: None,
                    declaring_instantiation: None,
                };
                if tokens
                    .method(&getter.declaring_type, &getter.name, &getter.parameters)
                    .is_none()
                {
                    mint_member_ref(&getter, image, tokens);
                }
            }
        }
        BoundExprKind::IndexerAccess {
            receiver,
            indices,
            setter,
        } => {
            mint_in_expr(receiver, image, tokens);
            for index in indices {
                mint_in_expr(index, image, tokens);
            }
            mint_reference(setter, image, tokens);
        }
        BoundExprKind::Assignment {
            target,
            value,
            operator,
            ..
        } => {
            mint_in_expr(target, image, tokens);
            let spliced = matches!(operator, lamella_syntax::ast::AssignmentOperator::Add)
                && matches!(
                    target.ty,
                    TypeSymbol::Special(SpecialType::String | SpecialType::Object)
                )
                && matches!(
                    crate::expr::compound_concat(&target.ty, Some(value), &tokens.constant_model),
                    crate::expr::CompoundConcat::Spliced { .. }
                );
            if !spliced {
                mint_in_expr(value, image, tokens);
            }
            mint_property_setter(target, image, tokens);
            if matches!(operator, lamella_syntax::ast::AssignmentOperator::Add)
                && matches!(
                    target.ty,
                    TypeSymbol::Special(SpecialType::String | SpecialType::Object)
                )
            {
                match crate::expr::compound_concat(&target.ty, Some(value), &tokens.constant_model) {
                    crate::expr::CompoundConcat::Spliced {
                        reference,
                        arguments,
                    } => {
                        for argument in &arguments {
                            mint_in_expr(argument, image, tokens);
                        }
                        mint_member_ref(&reference, image, tokens);
                    }
                    crate::expr::CompoundConcat::Pairwise(reference) => {
                        mint_member_ref(&reference, image, tokens);
                    }
                }
            }
        }
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => {
            mint_in_expr(condition, image, tokens);
            mint_in_expr(when_true, image, tokens);
            mint_in_expr(when_false, image, tokens);
        }
        BoundExprKind::NullCoalescing { left, right } => {
            mint_in_expr(left, image, tokens);
            mint_in_expr(right, image, tokens);
        }
        BoundExprKind::Sequence { spilled, value } => {
            for operand in spilled {
                mint_in_expr(operand, image, tokens);
            }
            mint_in_expr(value, image, tokens);
        }
        BoundExprKind::TypeTest { operand, target, .. } => {
            mint_in_expr(operand, image, tokens);
            if is_value_type(&operand.ty, tokens) {
                mint_value_type_token(&operand.ty, image, tokens);
            }
            mint_type_token(image, tokens, target);
        }
        BoundExprKind::Throw(operand) => mint_in_expr(operand, image, tokens),
        BoundExprKind::TypeOf(target) => {
            mint_type_token(image, tokens, target);
            mint_type_token(image, tokens, &crate::expr::system_type_symbol());
            let handle = crate::expr::runtime_type_handle_symbol();
            mint_type_token(image, tokens, &handle);
            tokens.insert_struct(&handle);
            mint_member_ref(&get_type_from_handle_reference(), image, tokens);
        }
        BoundExprKind::MakeRef(operand) => {
            mint_in_expr(operand, image, tokens);
            mint_type_token(image, tokens, &operand.ty);
        }
        BoundExprKind::RefType(reference) => {
            mint_in_expr(reference, image, tokens);
            mint_type_token(image, tokens, &crate::expr::system_type_symbol());
            let handle = crate::expr::runtime_type_handle_symbol();
            mint_type_token(image, tokens, &handle);
            tokens.insert_struct(&handle);
            mint_member_ref(&get_type_from_handle_reference(), image, tokens);
        }
        BoundExprKind::RefValue { reference, target } => {
            mint_in_expr(reference, image, tokens);
            mint_type_token(image, tokens, target);
        }
        BoundExprKind::ArgListLiteral(elements) => {
            for element in elements {
                mint_in_expr(element, image, tokens);
            }
        }
        // The operand names the pointer type so the executing target supplies its width
        // (ECMA-334 2nd ed 25.2, Pointer types).
        BoundExprKind::SizeOf(target @ TypeSymbol::Pointer(_)) => {
            mint_type_token(image, tokens, target);
        }
        BoundExprKind::SizeOf(target) => {
            mint_named_type_token(target, image, tokens);
        }
        BoundExprKind::DefaultValue(target) => {
            mint_type_token(image, tokens, target);
        }
        BoundExprKind::Dereference { operand } | BoundExprKind::AddressOf { operand } => {
            mint_in_expr(operand, image, tokens);
        }
        _ => {}
    }
}

/// Whether `ty` is `string`.
fn is_string(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Special(SpecialType::String))
}

/// `System.Type System.Type::GetTypeFromHandle(System.RuntimeTypeHandle)` -- the
/// method the `typeof` lowering calls to turn a `ldtoken` handle into a `Type`.
fn get_type_from_handle_reference() -> lamella_binder::MethodReference {
    lamella_binder::MethodReference {
        declaring_type: crate::expr::system_type_symbol(),
        name: "GetTypeFromHandle".into(),
        parameters: alloc::vec![crate::expr::runtime_type_handle_symbol()],
        return_type: crate::expr::system_type_symbol(),
        is_static: true,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// `RuntimeHelpers.get_OffsetToStringData()` -- the byte offset from a string reference to its first
/// UTF-16 character, which `fixed (char* p = str)` (18.6) adds to the pinned string's address.
pub(crate) fn offset_to_string_data_reference() -> lamella_binder::MethodReference {
    lamella_binder::MethodReference {
        declaring_type: named_symbol("System.Runtime.CompilerServices", "RuntimeHelpers"),
        name: "get_OffsetToStringData".into(),
        parameters: alloc::vec![],
        return_type: TypeSymbol::Special(SpecialType::Int32),
        is_static: true,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// `int System.Array::get_Length()` -- a rectangular array's element count, which `fixed (T* p =
/// array)` (18.6) tests before it takes the first element's address.
pub(crate) fn array_length_reference() -> lamella_binder::MethodReference {
    lamella_binder::MethodReference {
        declaring_type: named_symbol("System", "Array"),
        name: "get_Length".into(),
        parameters: alloc::vec![],
        return_type: TypeSymbol::Special(SpecialType::Int32),
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// `bool System.String::op_Equality(string, string)` -- string value equality, the
/// target of `string == string` (and, negated, `!=`).
fn string_equality_reference() -> lamella_binder::MethodReference {
    let string = TypeSymbol::Special(SpecialType::String);
    lamella_binder::MethodReference {
        declaring_type: string.clone(),
        name: "op_Equality".into(),
        parameters: alloc::vec![string.clone(), string.clone()],
        return_type: TypeSymbol::Special(SpecialType::Boolean),
        is_static: true,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// Mints a `MemberRef` for an external (BCL) method `method`: a `TypeRef` to its
/// declaring type, then a `MemberRef` with its encoded signature, recorded in the
/// token table. Skipped (left for emission to report) if a type cannot be encoded.
/// Mints the tokens an OBJECT or COLLECTION INITIALIZER needs (C# 3.0 7.6.10.2/3), which the
/// expression walk cannot reach: an initializer is not an expression, it hangs off one.
///
/// **A VALUE IN AN INITIALIZER IS AN ORDINARY EXPRESSION AND NEEDS EXACTLY WHAT ONE ANYWHERE ELSE
/// NEEDS.** Skip the walk and the refusals that follow are clean, specific and wrong: a string
/// literal reports that it was never interned, a `new` reports a constructor outside this module.
/// Each names a real precondition, and each rejects a program the rest of the feature builds.
///
/// The TARGETS need tokens too, and for the same reason a plain assignment's do: a field on an
/// external type is a `FieldRef` and a property is a `MemberRef` to its `set_`/`get_` accessor.
/// A member this module declares already has one from the pre-pass and is skipped.
///
/// The binder supplies the open signature of `Add` and any type arguments
/// inferred for the method itself. Use the same key as an ordinary call so
/// that two elements can call different instantiations of the same method.
fn mint_in_initializer(
    initializer: &lamella_binder::BoundInitializer,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    match initializer {
        lamella_binder::BoundInitializer::Collection(elements) => {
            for element in elements {
                for argument in &element.arguments {
                    mint_in_expr(argument, image, tokens);
                }
                if let Some(add) = &element.add {
                    if let Some(instantiation) = add.instantiation.as_deref() {
                        mint_generic_call_site(add, instantiation, image, tokens);
                    } else if tokens
                        .method(&add.declaring_type, &add.name, &add.parameters)
                        .is_none()
                    {
                        mint_member_ref(add, image, tokens);
                    }
                }
            }
        }
        lamella_binder::BoundInitializer::Object(members) => {
            for member in members {
                match &member.value {
                    lamella_binder::BoundMemberInitializerValue::Expression(value) => {
                        mint_in_expr(value, image, tokens);
                    }
                    lamella_binder::BoundMemberInitializerValue::Nested(nested) => {
                        mint_in_initializer(nested, image, tokens);
                    }
                }
                match &member.target {
                    lamella_binder::BoundInitializerTarget::Field(field) => {
                        if field.constant.is_none()
                            && tokens.field(&field.declaring_type, &field.name).is_none()
                        {
                            mint_field_ref(field, image, tokens);
                        }
                    }
                    lamella_binder::BoundInitializerTarget::Property { .. } => {
                        mint_initializer_accessor(member, None, image, tokens);
                    }
                    lamella_binder::BoundInitializerTarget::Unresolved => {}
                }
            }
        }
    }
}

/// Mints the reference that `method` names unless the token table has it, keyed as
/// [`crate::expr::reference_lookup_params`] looks it up: by the member's declaration or a generic
/// method's type arguments when the binder keyed the reference so, and by its parameter types
/// otherwise.
fn mint_reference(
    method: &lamella_binder::MethodReference,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    if let Some(instantiation) = method.instantiation.as_deref() {
        mint_generic_call_site(method, instantiation, image, tokens);
    } else if tokens
        .method(&method.declaring_type, &method.name, &method.parameters)
        .is_none()
    {
        mint_member_ref(method, image, tokens);
    }
}

/// Record the property references while the lambda and its receiver are
/// still together. Async lowering can move the getter to a separate statement.
fn mint_callback_accessors(
    initializer: &lamella_binder::BoundInitializer,
    binder: &Binder,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    in_lambda: bool,
) {
    if let lamella_binder::BoundInitializer::Object(members) = initializer {
        for member in members {
            if in_lambda || member.value.uses_lambda() {
                mint_initializer_accessor(member, Some(binder), image, tokens);
                if let lamella_binder::BoundMemberInitializerValue::Nested(child) = &member.value {
                    mint_callback_accessors(child, binder, image, tokens, in_lambda);
                }
            }
        }
    }
}

fn mint_initializer_accessor(
    member: &lamella_binder::BoundMemberInitializer,
    binder: Option<&Binder>,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let lamella_binder::BoundInitializerTarget::Property { setter_declaring_type: owner, ty, instantiation } =
        &member.target
    else {
        return;
    };
    let nested = matches!(member.value, lamella_binder::BoundMemberInitializerValue::Nested(_));
    let (prefix, parameters, return_type) = if nested {
        ("get_", Vec::new(), ty.clone())
    } else {
        ("set_", alloc::vec![ty.clone()], TypeSymbol::Special(SpecialType::Void))
    };
    let name = accessor_name(prefix, &member.name);
    if tokens.method(owner, &name, &parameters).is_some() {
        return;
    }
    let declaring_instantiation = instantiation.clone().or_else(|| {
        binder.and_then(|binder| {
            let (getter, setter) = binder.property_accessor_instantiations(owner, owner, &member.name, ty);
            if nested { getter } else { setter }
        })
    });
    let is_init = !nested && binder.is_some_and(|binder| binder.property_is_init(owner, &member.name));
    let accessor = lamella_binder::MethodReference {
        declaring_type: owner.clone(),
        name: name.into(),
        parameters,
        return_type,
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation,
    };
    mint_member_ref_with_init(&accessor, is_init, image, tokens);
}

fn apply_input_modifiers(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    parameters: &mut [TypeSig],
    modes: &[ParameterMode],
) {
    for (sig, mode) in parameters.iter_mut().zip(modes) {
        if *mode == ParameterMode::In {
            let byref = core::mem::replace(sig, TypeSig::Void);
            *sig = readonly_ref_sig(image, tokens, byref);
        }
    }
}

/// Match the open declaration because two overloads can have identical
/// parameter types after substitution (ECMA-335 3rd ed II.9.8, Signatures
/// and binding). Use that declaration's modifiers, on its input parameters
/// and on a `ref readonly` return, because they are part of the signature
/// (ECMA-335 1st ed II.7.1.1, modreq and modopt).
fn input_member_signature(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    method: &lamella_binder::MethodReference,
    parameters: &mut [TypeSig],
    result: TypeSig,
) -> TypeSig {
    let byref_result = matches!(result, TypeSig::ByRef(_));
    if !byref_result && !parameters.iter().any(|p| matches!(p, TypeSig::ByRef(_))) {
        return result;
    }
    let owner = match &method.declaring_type {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        ty => ty.clone(),
    };
    let Some(info) = tokens.constant_model.get_by_symbol(&owner) else { return result };
    let (types, ret) = if let Some(open) = &method.declaring_instantiation {
        (&open.parameters, &open.return_type)
    } else if let Some(open) = &method.instantiation {
        (&open.parameters, &open.return_type)
    } else {
        (&method.parameters, &method.return_type)
    };
    let arity = method.instantiation.as_ref().map_or(0, |m| m.type_parameters.len());
    // Source properties have no entry in methods_named. Their getters
    // still have a reserved method row on the open type.
    if byref_result && !info.is_external && arity == 0 && types.is_empty()
        && method.name.strip_prefix("get_").is_some_and(|name| info.find_property(name).is_some())
        && tokens.method(&owner, &method.name, &[])
            .is_some_and(|token| tokens.readonly_ref_returns.contains(&token))
    {
        return readonly_ref_sig(image, tokens, result);
    }
    let Some(declared) = info.methods_named(&method.name).find(|m| {
        m.type_parameters.len() == arity && m.is_static == method.is_static
            && m.is_vararg == method.is_vararg
            && &m.parameters == types && &m.return_type == ret && m.explicit_interface.is_none()
    }) else { return result };
    if !byref_result
        && !declared.signature_parameter_modes().any(|mode| mode == ParameterMode::In)
    {
        return result;
    }
    let slot = declared.is_virtual || declared.is_abstract || declared.is_override
        || info.kind == lamella_binder::TypeKind::Interface
        || (info.kind == lamella_binder::TypeKind::Delegate && method.name.as_ref() == "Invoke");
    let readonly_return = byref_result && {
        let vararg_key = method.is_vararg.then(|| crate::expr::vararg_lookup_params(types, &[]));
        let name = lamella_binder::symbols::metadata_type_name(&method.name, arity);
        declared.return_required_modifiers.contains(&named_symbol("System.Runtime.InteropServices", "InAttribute"))
            || tokens.method(&owner, &name, vararg_key.as_deref().unwrap_or(types))
                .is_some_and(|token| tokens.readonly_ref_returns.contains(&token))
    };
    if slot {
        let modes: Vec<_> = declared.signature_parameter_modes().collect();
        apply_input_modifiers(image, tokens, parameters, &modes);
    }
    if readonly_return { readonly_ref_sig(image, tokens, result) } else { result }
}

fn mint_member_ref(
    method: &lamella_binder::MethodReference,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    if reference_delegates::mint_closure_reference(method, image, tokens) { return; }
    mint_member_ref_with_init(method, false, image, tokens);
}

fn mint_member_ref_with_init(
    method: &lamella_binder::MethodReference,
    is_init: bool,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let init = is_init.then(|| named_symbol("System.Runtime.CompilerServices", "IsExternalInit"));
    if let Some(declaring) = method.declaring_instantiation.as_deref() {
        if let Some(marker) = init
            && !declaring.return_required_modifiers.contains(&marker)
        {
            let mut signature = declaring.clone();
            signature.return_required_modifiers.push(marker);
            mint_instantiated_member_ref(method, &signature, &method.parameters, image, tokens);
        } else {
            mint_instantiated_member_ref(method, declaring, &method.parameters, image, tokens);
        }
        return;
    }
    if tokens
        .type_token(&method.declaring_type)
        .is_some_and(|token| token.table() == TYPE_DEF)
    {
        return;
    }
    let Some((namespace, name)) = split_type_name(&method.declaring_type) else {
        return;
    };
    mint_named_type_token(&method.declaring_type, image, tokens);
    for parameter in &method.parameters {
        mint_named_type_token(parameter, image, tokens);
    }
    mint_named_type_token(&method.return_type, image, tokens);
    let parameter_sigs: Result<Vec<TypeSig>, _> = method
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let (Ok(mut parameter_sigs), Ok(return_sig)) =
        (parameter_sigs, type_sig(tokens, &method.return_type))
    else {
        return;
    };
    let return_sig = if init.is_some()
        || (!method.is_static
            && !method.is_vararg
            && method.return_type.is_void()
            && is_init_setter(tokens, &method.declaring_type, &method.name, &method.parameters))
    {
        let marker = init_marker_of(&tokens.constant_model, &method.declaring_type, &method.name);
        init_setter_return_type(image, tokens, return_sig, &marker)
    } else {
        return_sig
    };
    let return_sig = input_member_signature(image, tokens, method, &mut parameter_sigs, return_sig);
    let signature = if method.is_vararg {
        vararg_method_signature(!method.is_static, &parameter_sigs, &return_sig)
    } else {
        method_signature(!method.is_static, &parameter_sigs, &return_sig)
    };
    let key_params = if method.is_vararg {
        crate::expr::vararg_lookup_params(&method.parameters, &[])
    } else {
        method.parameters.clone()
    };
    let type_ref = scoped_type_ref(image, tokens, &namespace, &name);
    let member = image.member_ref(type_ref, &method.name, &signature);
    tokens.insert_method(
        &method.declaring_type,
        &crate::tokens::conversion_key_name(&method.name, &method.return_type),
        &key_params,
        member,
    );
}

fn is_init_setter(
    tokens: &Tokens,
    owner: &TypeSymbol,
    member: &str,
    parameters: &[TypeSymbol],
) -> bool {
    let (Some(name), Some((value, indices))) = (member.strip_prefix("set_"), parameters.split_last())
    else {
        return false;
    };
    let Some(info) = tokens.constant_model.get_by_symbol(owner) else {
        return false;
    };
    if indices.is_empty() {
        return info.find_property(name).is_some_and(|property| {
            property.is_init && !property.is_static && &property.ty == value
        });
    }
    if !info.is_external {
        return tokens
            .method(owner, member, parameters)
            .is_some_and(|token| tokens.init_indexer_setters.contains(&token));
    }
    info.methods.iter().any(|method| {
        method.is_accessor
            && !method.is_static
            && &*method.name == member
            && method.parameters == parameters
            && method.return_required_modifiers.contains(&named_symbol(
                "System.Runtime.CompilerServices",
                "IsExternalInit",
            ))
    })
}

/// A member reference names the constructed type and the member's open
/// signature (ECMA-335 3rd ed II.9.8, Signatures and binding). For
/// `new Box<int>(41)`, the parent `TypeSpec` carries `Box<int>` and the
/// constructor signature reads `instance void .ctor(!0)`.
///
/// **NEITHER HALF IS RECOVERABLE FROM THE BOUND CALL ALONE, AND BOTH FAIL SILENTLY.** The
/// substituted signature reads as an ordinary non-generic one, so a `MemberRef` built from it
/// decodes cleanly and describes a method that does not exist; a `TypeRef` parent naming
/// `` Box`1 `` decodes cleanly too and names the open definition. `TypeInstantiation` exists to
/// carry the missing half, exactly as `MethodInstantiation` does one axis over.
///
/// **THE PARENT'S ARGUMENTS ARE CLOSED TYPES AND ARE ENCODED IN AN EMPTY SCOPE, DELIBERATELY.**
/// `Box<int>`'s `<int>` is a type; a `Box<T>` written INSIDE a generic type would need the
/// enclosing type's parameters, which is a different list from the declaring type's and is not in
/// reach here. Encoding it in the declaring scope would silently number it against the wrong list,
/// so that case refuses instead.
///
/// The caller supplies the key that emission will use. A call site can
/// distinguish two open signatures that share a substituted parameter list.
fn mint_instantiated_member_ref(
    method: &lamella_binder::MethodReference,
    declaring: &lamella_binder::TypeInstantiation,
    key: &[TypeSymbol],
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &method.declaring_type
    else {
        return;
    };
    let Some(parent) = mint_type_spec(&method.declaring_type, definition, arguments, image, tokens)
    else {
        return;
    };
    for ty in declaring
        .parameters
        .iter()
        .chain(core::iter::once(&declaring.return_type))
    {
        mint_open_signature_type(ty, image, tokens);
    }
    let parameter_sigs: Result<Vec<TypeSig>, _> = declaring
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let (Ok(mut parameter_sigs), Ok(return_sig)) = (
        parameter_sigs,
        type_sig(tokens, &declaring.return_type),
    ) else {
        return;
    };
    let mut return_sig = return_sig;
    let init = named_symbol("System.Runtime.CompilerServices", "IsExternalInit");
    for modifier in &declaring.return_required_modifiers {
        if *modifier == init {
            let marker = init_marker_of(&tokens.constant_model, &method.declaring_type, &method.name);
            return_sig = init_setter_return_type(image, tokens, return_sig, &marker);
            continue;
        }
        mint_named_type_token(modifier, image, tokens);
        let Some(token) = tokens.type_token(modifier) else {
            return;
        };
        return_sig = TypeSig::Modified {
            modifier: token,
            inner: Box::new(return_sig),
        };
    }
    let return_sig = input_member_signature(image, tokens, method, &mut parameter_sigs, return_sig);
    let signature = method_signature(!method.is_static, &parameter_sigs, &return_sig);
    let member = image.member_ref(parent, &method.name, &signature);
    tokens.insert_method(
        &method.declaring_type,
        &crate::tokens::conversion_key_name(&method.name, &method.return_type),
        key,
        member,
    );
}

/// Mints the `MemberRef` a NON-empty vararg call site names (II.23.2.1): the parent is
/// the target's own `TypeDef` (a this-module member) or its `TypeRef` (external), and
/// the signature is the CALL-SITE form -- the fixed parameters, a sentinel, then each
/// variable argument's type. Keyed by fixed + `__arglist` marker + the extra types, so
/// same-shaped call sites share one row and emission finds it by identity. (An EMPTY
/// `__arglist()` call names the def token instead, exactly as csc lowers it.)
fn mint_vararg_site_ref(
    method: &lamella_binder::MethodReference,
    extras: &[lamella_binder::BoundExpr],
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let key_params = crate::expr::vararg_lookup_params(&method.parameters, extras);
    if tokens
        .method(&method.declaring_type, &method.name, &key_params)
        .is_some()
    {
        return;
    }
    let parent = match tokens.type_token(&method.declaring_type) {
        Some(token) => token,
        None => {
            let Some((namespace, name)) = split_type_name(&method.declaring_type) else {
                return;
            };
            mint_named_type_token(&method.declaring_type, image, tokens);
            scoped_type_ref(image, tokens, &namespace, &name)
        }
    };
    for parameter in &method.parameters {
        mint_named_type_token(parameter, image, tokens);
    }
    let extra_symbols: Vec<TypeSymbol> =
        extras.iter().map(crate::expr::vararg_extra_symbol).collect();
    for extra in &extra_symbols {
        mint_named_type_token(extra, image, tokens);
    }
    let fixed_sigs: Result<Vec<TypeSig>, _> = method
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let extra_sigs: Result<Vec<TypeSig>, _> =
        extra_symbols.iter().map(|ty| type_sig(tokens, ty)).collect();
    let (Ok(mut fixed_sigs), Ok(extra_sigs), Ok(return_sig)) = (
        fixed_sigs,
        extra_sigs,
        type_sig(tokens, &method.return_type),
    ) else {
        return;
    };
    let return_sig = input_member_signature(image, tokens, method, &mut fixed_sigs, return_sig);
    let signature =
        vararg_call_site_signature(!method.is_static, &fixed_sigs, &extra_sigs, &return_sig);
    let member = image.member_ref(parent, &method.name, &signature);
    tokens.insert_method(&method.declaring_type, &method.name, &key_params, member);
}

/// A call with type arguments only on the declaring type names the
/// `MemberRef` directly. Its key includes the open parameter types so
/// that calls to `Box<int>.Get(T)` and `Box<int>.Get(int)` stay distinct
/// (ECMA-335 3rd ed II.9.8, Signatures and binding).
///
/// A generic method needs a `MethodSpec` for each distinct combination
/// of definition and method arguments (ECMA-335 3rd ed II.22.29,
/// MethodSpec). Two calls to `Id<int>` share one row. A call to
/// `Id<string>` needs its own row over the same definition.
fn mint_generic_call_site(
    method: &lamella_binder::MethodReference,
    instantiation: &lamella_binder::MethodInstantiation,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let site_key = crate::expr::generic_site_lookup_params(
        crate::expr::generic_definition_parameters(method, instantiation),
        &instantiation.arguments,
    );
    if tokens
        .method(&method.declaring_type, &method.name, &site_key)
        .is_some()
    {
        return;
    }
    if instantiation.arguments.is_empty() {
        if let Some(declaring) = method.declaring_instantiation.as_deref() {
            mint_instantiated_member_ref(method, declaring, &site_key, image, tokens);
        }
        return;
    }
    let Some(definition) = mint_generic_definition_ref(method, instantiation, image, tokens) else {
        return;
    };
    // Named types in a method argument need tokens before the MethodSpec signature is written.
    for argument in &instantiation.arguments {
        mint_named_type_token(argument, image, tokens);
    }
    let arguments: Result<Vec<TypeSig>, _> = instantiation
        .arguments
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let Ok(arguments) = arguments else {
        return;
    };
    let spec = image.method_spec(definition, &method_spec_signature(&arguments));
    if tokens.read_only_helpers.contains(&definition) { tokens.read_only_helpers.insert(spec); }
    tokens.insert_method(&method.declaring_type, &method.name, &site_key, spec);
}

/// The token naming the generic DEFINITION a `MethodSpec` instantiates: a `MemberRef` carrying the
/// GENERIC calling convention, its `GenParamCount`, and `!!n` wherever the open signature mentions
/// one of the method's own type parameters. Recorded under the definition's OPEN parameter key, so
/// several sites over one method mint it once.
///
///
/// **Its precondition is that no `MethodDef` this module writes carries a GENERIC signature.** A
/// build that writes them -- with their `GenericParam` rows -- makes this guard wrong, and removing
/// it belongs to that change.
fn mint_generic_definition_ref(
    method: &lamella_binder::MethodReference,
    instantiation: &lamella_binder::MethodInstantiation,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    let key_name = lamella_binder::symbols::metadata_type_name(&method.name, instantiation.type_parameters.len());
    if let Some(token) = tokens.type_token(&method.declaring_type)
        && token.table() == TYPE_DEF
    {
        return tokens.method(
            &method.declaring_type,
            &key_name,
            &instantiation.parameters,
        );
    }
    if method.is_vararg {
        return None;
    }
    if let Some(token) = tokens.method(
        &method.declaring_type,
        &key_name,
        crate::expr::generic_definition_parameters(method, instantiation),
    ) {
        return Some(token);
    }
    if let Some(declaring) = method.declaring_instantiation.as_deref() {
        return mint_instantiated_generic_definition_ref(
            method,
            instantiation,
            declaring,
            image,
            tokens,
        );
    }
    let (namespace, name) = split_type_name(&method.declaring_type)?;
    mint_named_type_token(&method.declaring_type, image, tokens);
    for ty in instantiation
        .parameters
        .iter()
        .chain(core::iter::once(&instantiation.return_type))
    {
        mint_open_signature_type(ty, image, tokens);
    }
    let parameter_sigs: Result<Vec<TypeSig>, _> = instantiation
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let (Ok(mut parameter_sigs), Ok(return_sig)) = (
        parameter_sigs,
        type_sig(tokens, &instantiation.return_type),
    ) else {
        return None;
    };
    let return_sig = input_member_signature(image, tokens, method, &mut parameter_sigs, return_sig);
    let signature = generic_method_signature(
        !method.is_static,
        instantiation.type_parameters.len() as u32,
        &parameter_sigs,
        &return_sig,
    );
    let type_ref = scoped_type_ref(image, tokens, &namespace, &name);
    let member = image.member_ref(type_ref, &method.name, &signature);
    tokens.insert_method(
        &method.declaring_type,
        &key_name,
        &instantiation.parameters,
        member,
    );
    Some(member)
}

/// The `MemberRef` naming a generic METHOD declared on an INSTANTIATED generic type -- the
/// `Second<TM>` of a `Holder<int>` -- whose parent is the declaring instantiation's `TypeSpec` and
/// whose signature is the DEFINITION's, open over BOTH numbering spaces at once.
///
///
/// **THE OPEN SIGNATURE COMES FROM THE DECLARING INSTANTIATION, NOT FROM THE METHOD ONE.**
/// `MethodInstantiation::parameters` is open over the METHOD's parameters and already CLOSED over
/// the type's -- it is what the call site resolved against -- so writing it here would put `int`
/// where II.23.2.1 requires `!0`, on a `MemberRef` whose parent already carries that `int`. The
/// arguments would then be applied twice by any reader that substitutes.
fn mint_instantiated_generic_definition_ref(
    method: &lamella_binder::MethodReference,
    instantiation: &lamella_binder::MethodInstantiation,
    declaring: &lamella_binder::TypeInstantiation,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &method.declaring_type
    else {
        return None;
    };
    let parent = mint_type_spec(&method.declaring_type, definition, arguments, image, tokens)?;
    for ty in declaring
        .parameters
        .iter()
        .chain(core::iter::once(&declaring.return_type))
    {
        mint_open_signature_type(ty, image, tokens);
    }
    let parameter_sigs: Result<Vec<TypeSig>, _> = declaring
        .parameters
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect();
    let (Ok(mut parameter_sigs), Ok(return_sig)) = (
        parameter_sigs,
        type_sig(tokens, &declaring.return_type),
    ) else {
        return None;
    };
    let return_sig = input_member_signature(image, tokens, method, &mut parameter_sigs, return_sig);
    let signature = generic_method_signature(
        !method.is_static,
        instantiation.type_parameters.len() as u32,
        &parameter_sigs,
        &return_sig,
    );
    let member = image.member_ref(parent, &method.name, &signature);
    // Recorded under the declaring instantiation's parameters, the key the lookup in
    // `mint_generic_definition_ref` asks (`generic_definition_parameters`): closed over the type's
    // arguments, two definitions can share one key.
    tokens.insert_method(
        &method.declaring_type,
        &lamella_binder::symbols::metadata_type_name(&method.name, instantiation.type_parameters.len()),
        &declaring.parameters,
        member,
    );
    Some(member)
}

/// Mints a `MemberRef` (a FieldRef) for a field on a type outside this module -- the
/// persistent REPL `__Repl` (a session variable) or a BCL field -- so emission can name
/// it. Mirrors [`mint_member_ref`]: the declaring type and the field's own type are
/// tokenized first (the latter so its signature encodes), then a `MemberRef` carrying a
/// FIELD signature is recorded under the field's identity. The declaring type's `TypeRef`
/// is reused as the member's parent. A no-op if the declaring type or the field type
/// cannot be tokenized.
fn mint_field_ref(field: &FieldReference, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if let Some(declaring) = field.declaring_instantiation.as_deref() {
        mint_instantiated_field_ref(field, declaring, image, tokens);
        return;
    }
    mint_named_type_token(&field.declaring_type, image, tokens);
    mint_named_type_token(&field.ty, image, tokens);
    let Some(parent) = tokens.type_token(&field.declaring_type) else {
        return;
    };
    let Ok(field_sig) = type_sig(tokens, &field.ty) else {
        return;
    };
    let signature = field_signature(&field_sig);
    let member = image.member_ref(parent, &field.name, &signature);
    tokens.insert_field(&field.declaring_type, &field.name, member);
}

/// Whether `ty` must be named by a `TypeSpec` rather than by an ordinary type token: it IS, or it
/// structurally CONTAINS, a constructed generic type or a body type parameter.
///
/// **The question is about the leaf, not the wrapper.** `Box<T>[]`, `Box<int>[][]` and `T[]` all
/// need a spec; `int[]` does not, and keeping it out is what stops this from moving every
/// array-typed instruction operand in the corpus.
pub(crate) fn requires_type_spec(ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Instantiation { .. } => true,
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => requires_type_spec(element),
        TypeSymbol::Parameter(_) => true,
        _ => false,
    }
}

/// Mints the `TypeSpec` row for a COMPOSITE over a constructed type or a type parameter --
/// `Box<T>[]` -- together with the ordinary rows its blob refers to.
///
/// **The element's own tokens are minted FIRST and that is load-bearing.** The outer blob encodes
/// the element inline, and a `Box<T>[]` whose `` Box`1 `` has no `TypeRef` row encodes a token
/// nothing resolves -- metadata that writes cleanly and fails at load.
fn mint_composite_type_spec(
    ty: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    match ty {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => return mint_type_spec(ty, definition, arguments, image, tokens),
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => {
            if !matches!(&**element, TypeSymbol::Parameter(_)) {
                mint_composite_type_spec(element, image, tokens);
            }
        }
        _ => {}
    }
    let blob = instantiation_blob(tokens, ty)?;
    if let Some(existing) = tokens.type_spec_for(&blob) {
        return Some(existing);
    }
    let token = image.type_spec(&blob);
    tokens.insert_type_spec_for(&blob, token);
    Some(token)
}

/// The `TypeSpec` row (II.23.2.14) naming a constructed generic type, minted once and shared by
/// every member named through it -- the parent both `mint_instantiated_member_ref` and
/// `mint_instantiated_field_ref` attach to.
///
/// The definition's own token and each argument's must exist before the `GENERICINST` blob can name
/// them, which is why the minting happens here rather than at the call sites.
///
/// A type parameter carries the slot used in the signature. The metadata blobs for
/// a type argument `!0` and a method argument `!!0` identify distinct rows.
fn mint_type_spec(
    instantiation: &TypeSymbol,
    definition: &[Box<str>],
    arguments: &[TypeSymbol],
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Option<Token> {
    mint_named_type_token(&definition_symbol(definition, arguments.len()), image, tokens);
    for argument in arguments {
        mint_named_type_token(argument, image, tokens);
    }
    let blob = instantiation_blob(tokens, instantiation)?;
    if let Some(existing) = tokens.type_spec_for(&blob) {
        return Some(existing);
    }
    let token = image.type_spec(&blob);
    tokens.insert_type_spec_for(&blob, token);
    Some(token)
}

/// The `TypeSpec` signature bytes naming a constructed generic type in the scope of the body being
/// emitted -- the one encoder both [`mint_type_spec`] and [`instantiation_spec`] key through.
///
/// **THE MINT AND THE LOOK-UP MUST ENCODE IDENTICALLY OR THE MAP IS WRITE-ONLY**, and they are two
/// functions in two modules that run in two different walks. Sharing the encoder is what makes
/// "same type, same key" true by construction rather than by two sites agreeing; a lookup that
/// encoded in an empty scope would simply miss every open row and refuse, which reads as an
/// unimplemented feature rather than as a mismatch.
fn instantiation_blob(tokens: &Tokens, instantiation: &TypeSymbol) -> Option<Vec<u8>> {
    let signature = type_sig(tokens, instantiation).ok()?;
    Some(type_signature(&signature))
}

/// The `TypeSpec` row naming a constructed generic type where an INSTRUCTION operand needs a token
/// -- `newarr Box<!!0>`, `castclass Box<!0>`, `isinst`, `ldtoken`. The read half of
/// [`mint_type_spec`], which the minting walk has already run for the same body.
///
/// **AN INSTANTIATION HAS NO ORDINARY TOKEN AND MUST NOT BE GIVEN ONE.** [`Tokens::type_token`]
/// keys by a type's `Display`, and `Box<T>` written against a method's `T` and against its
/// declaring type's `T` are ONE display string and TWO rows (`Box<!!0>` and `Box<!0>`). Answering
/// an instruction from that map hands one of them the other's token -- metadata that decodes
/// cleanly and names a different type. So the answer comes from the blob-keyed map or not at all.
///
/// **AND A COMPOSITE OVER ONE IS THE SAME QUESTION.** Answering `Box<T>` here while `Box<T>[]`
/// reaches this map through nothing refuses `typeof(Box<T>[])` and `((Box<T>[])o).Length` while
/// the element type they are built from works. The shape
/// asked for is not "an instantiation" but "a type that cannot be named by an ordinary token",
/// which is what [`requires_type_spec`] decides.
///
/// A CLOSED array like `int[]` deliberately does NOT come here. It has an ordinary token today,
/// and routing it through the spec map would move the row for every array-typed operand in every
/// program -- a far wider change than the defect, and one whose blast radius is the whole corpus
/// rather than generic code.
///
/// Returns `None` for every other shape, so [`Tokens::instruction_type_token`] can chain it.
pub(crate) fn structural_type_spec(tokens: &Tokens, ty: &TypeSymbol) -> Option<Token> {
    if !requires_type_spec(ty) {
        return None;
    }
    tokens.type_spec_for(&instantiation_blob(tokens, ty)?)
}

/// Mints the `MemberRef` naming a FIELD of an INSTANTIATED generic type -- `Counter<int>.Total` --
/// with a `TypeSpec` parent carrying the arguments and the DEFINITION's field signature
/// (ECMA-335 4th ed II.23.2.1, and II.9.7 for why the parent decides storage).
///
/// **THIS ONE CORRUPTS DATA RATHER THAN METADATA, WHICH IS WHAT MAKES IT THE WORST OF THEM.**
/// A static field gets one copy PER INSTANTIATION. With the parent erased, `Counter<int>.Total` and
/// `Counter<string>.Total` name the definition's single `FieldDef` and share one cell: measured on
/// the interpreter tier as a program answering 503503 where 10507 is correct, with ZERO violations
/// reported -- because an erased use site is indistinguishable from non-generic code, so every
/// protection built for generics keys on a `TypeSpec` that is not there.
///
/// **A FIELD WHOSE TYPE NEVER MENTIONS `T` IS THE DANGEROUS CASE, NOT THE EASY ONE.**
/// `Counter<T> { static int Total; }` has a signature that is byte-identical open and closed, so
/// nothing in the SIGNATURE can tell you whether the instantiation was carried. Only the parent row
/// says, which is exactly why the defect ran silently.
fn mint_instantiated_field_ref(
    field: &FieldReference,
    declaring: &lamella_binder::FieldInstantiation,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &field.declaring_type
    else {
        return;
    };
    let Some(parent) = mint_type_spec(&field.declaring_type, definition, arguments, image, tokens)
    else {
        return;
    };
    mint_open_signature_type(&declaring.ty, image, tokens);
    let Ok(field_sig) = type_sig(tokens, &declaring.ty) else {
        return;
    };
    let signature = field_signature(&field_sig);
    let member = image.member_ref(parent, &field.name, &signature);
    tokens.insert_field(&field.declaring_type, &field.name, member);
}

/// Mints a `TypeRef` token for a type used where a token is needed (e.g. an array
/// element type), unless one already exists (a source `TypeDef`, or a previously
/// minted ref). Primitives resolve to their `System` type in the BCL.
/// Mints a multi-dimensional array type's metadata: a `TypeSpec` for `T[,]` and the
/// `.ctor`/`Get`/`Set` member references the runtime synthesizes on it (II.14.2),
/// recorded under the array type so emission can name them. A no-op for a rank-1 array
/// (which uses the `newarr`/`ldelem`/`stelem` opcodes) or one already minted.
fn mint_array_members(array_ty: &TypeSymbol, image: &mut ImageBuilder, tokens: &mut Tokens) {
    let TypeSymbol::Array { element, rank } = array_ty else {
        return;
    };
    let rank = *rank as usize;
    if rank < 2 {
        return;
    }
    let int_params = crate::expr::array_int_params(rank);
    if tokens.method(array_ty, "Get", &int_params).is_some() {
        return;
    }
    let Ok(element_sig) = type_sig(tokens, element) else {
        return;
    };
    let array_sig = TypeSig::Array {
        element: Box::new(element_sig.clone()),
        rank: rank as u32,
    };
    let type_spec = image.type_spec(&type_signature(&array_sig));
    let int_sigs: Vec<TypeSig> = (0..rank).map(|_| TypeSig::Int32).collect();
    let ctor_sig = method_signature(true, &int_sigs, &TypeSig::Void);
    let ctor = image.member_ref(type_spec, ".ctor", &ctor_sig);
    tokens.insert_method(array_ty, ".ctor", &int_params, ctor);
    let get_sig = method_signature(true, &int_sigs, &element_sig);
    let get = image.member_ref(type_spec, "Get", &get_sig);
    tokens.insert_method(array_ty, "Get", &int_params, get);
    let address_sig =
        method_signature(true, &int_sigs, &TypeSig::ByRef(Box::new(element_sig.clone())));
    let address = image.member_ref(type_spec, "Address", &address_sig);
    tokens.insert_method(array_ty, "Address", &int_params, address);
    let mut set_sigs = int_sigs;
    set_sigs.push(element_sig);
    let set_sig = method_signature(true, &set_sigs, &TypeSig::Void);
    let set = image.member_ref(type_spec, "Set", &set_sig);
    let mut set_params = int_params;
    set_params.push((**element).clone());
    tokens.insert_method(array_ty, "Set", &set_params, set);
}

fn mint_type_token(image: &mut ImageBuilder, tokens: &mut Tokens, ty: &TypeSymbol) {
    if matches!(ty, TypeSymbol::Parameter(_)) {
        return;
    }
    let canonical = tokens.canonical(ty);
    let ty = &canonical;
    if requires_type_spec(ty) {
        mint_composite_type_spec(ty, image, tokens);
        return;
    }
    if tokens.type_token(ty).is_some() {
        return;
    }
    if crate::expr::is_typed_reference(ty) {
        return;
    }
    let reference = match ty {
        TypeSymbol::Parameter(_) => None,
        TypeSymbol::Special(special) => {
            system_type_name(*special).map(|(namespace, name)| image.type_ref(namespace, name))
        }
        TypeSymbol::Named(_) => {
            split_type_name(ty).map(|(namespace, name)| scoped_type_ref(image, tokens, &namespace, &name))
        }
        TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element) => {
            // Instruction operands name an array or pointer through a TypeSpec. Its element's
            // tokens must exist before the signature is encoded, including nested pointers.
            mint_type_token(image, tokens, element);
            type_sig(tokens, ty)
                .ok()
                .map(|sig| image.type_spec(&type_signature(&sig)))
        }
        TypeSymbol::ByRef(element) => {
            mint_type_token(image, tokens, element);
            None
        }
        TypeSymbol::Instantiation { .. } => None,
        TypeSymbol::Error => None,
    };
    if let Some(token) = reference {
        tokens.insert_type(ty, token);
    }
}

/// The `System` namespace and name of a primitive type, for a `TypeRef`.
fn system_type_name(special: SpecialType) -> Option<(&'static str, &'static str)> {
    Some(match special {
        SpecialType::Boolean => ("System", "Boolean"),
        SpecialType::Byte => ("System", "Byte"),
        SpecialType::SByte => ("System", "SByte"),
        SpecialType::Int16 => ("System", "Int16"),
        SpecialType::UInt16 => ("System", "UInt16"),
        SpecialType::Int32 => ("System", "Int32"),
        SpecialType::UInt32 => ("System", "UInt32"),
        SpecialType::Int64 => ("System", "Int64"),
        SpecialType::UInt64 => ("System", "UInt64"),
        SpecialType::Char => ("System", "Char"),
        SpecialType::Single => ("System", "Single"),
        SpecialType::Double => ("System", "Double"),
        SpecialType::String => ("System", "String"),
        SpecialType::Object => ("System", "Object"),
        SpecialType::Decimal => ("System", "Decimal"),
        SpecialType::Void => ("System", "Void"),
        SpecialType::NInt | SpecialType::NUInt => special.full_name(),
        SpecialType::Null => return None,
    })
}

/// The binder keeps types with the same name in different assemblies under
/// distinct keys. The image needs the actual name and the resolution scope
/// of each enclosing type (ECMA-335 1st ed II.7.3, References to User-defined
/// Types (`<typeReference>`)).
fn scoped_type_ref(image: &mut ImageBuilder, tokens: &Tokens, namespace: &str, name: &str) -> Token {
    let Some(path) = lamella_binder::reference::unscoped_namespace(namespace) else {
        return image.type_ref(namespace, name);
    };
    let model = &tokens.constant_model;
    let mut restore = Vec::new();
    let mut scope = namespace;
    let mut part = name;
    while let Some(info) = model.get(scope, part) {
        let Some(real) = lamella_binder::reference::unscoped_namespace(scope) else { break };
        let qualified = if real.is_empty() {
            String::from(part)
        } else {
            alloc::format!("{real}.{part}")
        };
        let ordinary = model.get(real, part);
        let nested = info.enclosing.is_some();
        let enclosing = ordinary.and_then(|ty| ty.enclosing.as_deref());
        // An empty enclosing name matches no enclosing type in the writer.
        // This also handles a name that is nested in one assembly and names
        // a type in an ordinary namespace in the other.
        if nested || enclosing.is_some() {
            image.set_type_enclosing(&qualified, if nested { real } else { "" });
        }
        if !nested && let Some(assembly) = &info.assembly {
            image.set_type_assembly(&qualified, assembly);
        }
        restore.push((qualified, ordinary, nested));
        if !nested {
            break;
        }
        let Some((outer, simple)) = scope.rsplit_once('.') else { break };
        scope = outer;
        part = simple;
    }
    let token = image.type_ref(path, name);
    for (qualified, ordinary, nested) in restore {
        let enclosing = ordinary.and_then(|ty| ty.enclosing.as_deref());
        if nested || enclosing.is_some() {
            image.set_type_enclosing(&qualified, enclosing.unwrap_or(""));
        }
        if !nested {
            let assembly = ordinary.and_then(|ty| ty.assembly.as_deref()).unwrap_or("mscorlib");
            image.set_type_assembly(&qualified, assembly);
        }
    }
    token
}

/// Records where every external type LIVES, so the `TypeRef` the writer mints for it names the
/// right place: the assembly that defines it (System.Diagnostics for Trace, not mscorlib, which
/// resolves only what CoreLib defines or forwards), and -- for a nested type -- the type it is
/// nested in.
///
/// **BOTH FACTS ARE THE SAME WALK AND ARE RECORDED IN THE SAME PASS.** The enclosing name sits on
/// the same `TypeInfo` as the assembly name, and the writer needs it for exactly the same reason:
/// a `TypeRef` written without it resolves to something else or to nothing. Splitting them would
/// mean two walks of every model type that must agree on the key they record under.
fn register_external_type_scopes(model: &Model, image: &mut ImageBuilder) {
    let entries: Vec<(String, Box<str>, Option<Box<str>>)> = model
        .type_keys()
        .filter(|(namespace, _)| lamella_binder::reference::unscoped_namespace(namespace).is_none())
        .filter_map(|(namespace, name)| {
            let info = model.get_by_symbol(&named_symbol(namespace, name))?;
            let assembly = info.assembly.clone()?;
            let qualified = if namespace.is_empty() {
                String::from(name)
            } else {
                alloc::format!("{namespace}.{name}")
            };
            Some((qualified, assembly, info.enclosing.clone()))
        })
        .collect();
    for (qualified, assembly, enclosing) in entries {
        image.set_type_assembly(&qualified, &assembly);
        if let Some(enclosing) = enclosing {
            image.set_type_enclosing(&qualified, &enclosing);
        }
    }
}

/// Records each reference assembly's real identity (name -> version + full public key) in the
/// image, so an `AssemblyRef` emitted for it carries that identity rather than a
/// `Version=4.0.0.0, PublicKeyToken=null` default. Without this, csc consuming an lcsc-built
/// library alongside the same reference pack rejects it -- the `System.Runtime` reference names a
/// phantom assembly whose identity matches nothing it has (CS0012). The reference pack is the
/// single source of truth: we forward exactly what it declares.
fn register_assembly_identities(references: &[Assembly], image: &mut ImageBuilder) {
    for reference in references {
        if let Some(name) = reference.assembly_name() {
            image.set_assembly_identity(
                name,
                reference.assembly_version(),
                reference.assembly_public_key(),
            );
        }
    }
}

/// Marks every referenced struct/enum as a value type in `tokens`, so `type_sig` emits it as
/// `ValueType` rather than `Class` (a class reference to a value type is a load-time mismatch).
/// This-module structs/enums are already marked by the token pre-pass. The `System` built-ins
/// (which fold to their special forms) stay unmarked: they have dedicated primitive emission
/// (`ldind`/`stind`, `ldelem`/`stelem`), not the tokened value-type paths.
fn mark_external_value_types(model: &Model, tokens: &mut Tokens) {
    mark_value_types(model, tokens, |info| info.is_external);
}

/// Marks each struct and enum of `model` that `wanted` picks.
///
/// An ordinary program picks the referenced ones ([`mark_external_value_types`]): its own are marked by the token
/// pre-pass. A REPL submission ([`build_submission_delta`]) picks every one, because its model also holds the types of
/// the earlier submissions, which are source types there and another assembly's to it. Its own are then marked twice,
/// here and by its pre-pass, to the same effect.
fn mark_value_types(model: &Model, tokens: &mut Tokens, wanted: impl Fn(&lamella_binder::TypeInfo) -> bool) {
    let value_types: Vec<(TypeSymbol, lamella_binder::TypeKind)> = model
        .type_keys()
        .map(|(namespace, name)| named_symbol(namespace, name))
        .filter(|symbol| !matches!(symbol, TypeSymbol::Special(_)))
        .filter_map(|symbol| {
            let info = model.get_by_symbol(&symbol)?;
            wanted(&info).then_some((symbol, info.kind))
        })
        .collect();
    for (symbol, kind) in value_types {
        if is_reference_base_class(&symbol) {
            continue;
        }
        match kind {
            lamella_binder::TypeKind::Struct => tokens.insert_struct(&symbol),
            lamella_binder::TypeKind::Enum => {
                tokens.insert_enum(&symbol);
                tokens.insert_enum_underlying(&symbol, enum_underlying(model, &symbol));
            }
            _ => {}
        }
    }
}

/// Records every override a non-generic struct declares itself, this module's and referenced ones
/// alike, so that an inherited `object` member called on a value of that struct can be invoked
/// through the struct's own override (`crate::expr::own_override_target`). The type is spelled as
/// a call names a declaring type: the namespace's parts, then the name, with no predefined form.
fn mark_value_type_overrides(model: &Model, tokens: &mut Tokens) {
    for (namespace, name) in model.type_keys() {
        let Some(info) = model.get(namespace, name) else {
            continue;
        };
        if info.kind != lamella_binder::TypeKind::Struct || !info.type_parameters.is_empty() {
            continue;
        }
        let mut parts: Vec<Box<str>> = Vec::new();
        if !namespace.is_empty() {
            parts.extend(namespace.split('.').map(Box::from));
        }
        parts.push(name.into());
        let declaring = TypeSymbol::Named(parts.into_boxed_slice());
        for method in info.methods.iter().filter(|method| method.is_override && !method.is_static) {
            tokens.insert_value_override(&declaring, &method.name, &method.parameters);
        }
    }
}

fn mint_named_type_token(ty: &TypeSymbol, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if matches!(ty, TypeSymbol::Parameter(_)) {
        return;
    }
    if matches!(ty, TypeSymbol::Instantiation { .. }) {
        mint_type_token(image, tokens, ty);
        return;
    }
    if let TypeSymbol::Array { element, .. }
    | TypeSymbol::Pointer(element)
    | TypeSymbol::ByRef(element) = ty
    {
        mint_named_type_token(element, image, tokens);
        return;
    }
    // A native size expression needs the backing type's token even when
    // no other expression names the type.
    let needs_ref = matches!(
        ty,
        TypeSymbol::Named(_) | TypeSymbol::Special(SpecialType::Decimal | SpecialType::NInt | SpecialType::NUInt)
    );
    if !needs_ref || tokens.type_token(ty).is_some() {
        return;
    }
    if let Some((namespace, name)) = split_type_name(ty) {
        let token = scoped_type_ref(image, tokens, &namespace, &name);
        tokens.insert_type(ty, token);
    }
}

/// The names on the GenericParam rows, including inherited slots of a nested type.
fn type_parameter_names(binder: &Binder, ty: &TypeSymbol) -> Vec<Box<str>> {
    binder.model().get_by_symbol(ty).map_or_else(Vec::new, |info| {
        info.type_parameters.iter().map(|parameter| parameter.name.clone()).collect()
    })
}


fn mint_signature_type(
    binder: &Binder,
    syntactic: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Result<(), crate::EmitError> {
    if let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = syntactic
    {
        let named = definition_symbol(definition, arguments.len());
        if tokens.type_token(&named).is_none()
            && let Some((namespace, name)) = split_type_name(&binder.declared_type(&named))
        {
            let token = scoped_type_ref(image, tokens, &namespace, &name);
            tokens.insert_type(&named, token);
        }
        for argument in arguments {
            mint_signature_type(binder, argument, image, tokens)?;
        }
        return Ok(());
    }
    // A pointer offset or difference uses sizeof on its element
    // (ECMA-334 2nd ed 25.5.6, Pointer arithmetic). The native integer
    // signature alone does not supply the type token for that instruction.
    if let TypeSymbol::Pointer(element) = syntactic
        && matches!(**element, TypeSymbol::Special(SpecialType::NInt | SpecialType::NUInt))
    {
        mint_named_type_token(element, image, tokens);
        return Ok(());
    }
    if let TypeSymbol::Array { element, .. }
    | TypeSymbol::Pointer(element)
    | TypeSymbol::ByRef(element) = syntactic
    {
        mint_signature_type(binder, element, image, tokens)?;
        return Ok(());
    }
    let needs_ref = matches!(
        syntactic,
        TypeSymbol::Named(_) | TypeSymbol::Special(SpecialType::Decimal)
    );
    if !needs_ref || tokens.type_token(syntactic).is_some() {
        return Ok(());
    }
    let resolved = binder.declared_type(syntactic);
    if let Some(defined) = tokens.type_token(&resolved) {
        tokens.insert_type(syntactic, defined);
        return Ok(());
    }
    if let Some((namespace, name)) = split_type_name(&resolved) {
        let token = scoped_type_ref(image, tokens, &namespace, &name);
        tokens.insert_type(syntactic, token);
    }
    Ok(())
}

/// Mints the external types named in a type's member SIGNATURES (field, method
/// parameter/return, property, event, operator, indexer types), so `type_sig` finds them
/// even when a type appears only in a signature and not in any body (which `mint_references`
/// would otherwise be the only thing to catch).
fn mint_member_signature_types(
    binder: &mut Binder,
    members: &[Member],
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Result<(), crate::EmitError> {
    let mint = |binder: &Binder, written: &TypeRef, image: &mut ImageBuilder, tokens: &mut Tokens| {
        mint_signature_type(binder, &binder.canonicalize(&bind_type(written)), image, tokens)
    };
    for member in members {
        match member {
            Member::Field { ty, .. }
            | Member::Property { ty, .. }
            | Member::EventField { ty, .. }
            | Member::Event { ty, .. } => {
                mint(binder, ty, image, tokens)?;
            }
            Member::Indexer {
                ty, parameters, ..
            } => {
                mint(binder, ty, image, tokens)?;
                for parameter in parameters {
                    mint(binder, &parameter.ty, image, tokens)?;
                }
            }
            Member::Method {
                return_type,
                type_parameters,
                constraints,
                parameters,
                ..
            } => {
                let entered = binder.enter_type_parameters(type_parameters, constraints);
                mint(binder, return_type, image, tokens)?;
                for parameter in parameters {
                    mint_signature_type(binder, &parameter_value_type(binder, parameter), image, tokens)?;
                }
                binder.exit_type_parameters(entered);
            }
            Member::Operator {
                return_type,
                parameters,
                ..
            } => {
                mint(binder, return_type, image, tokens)?;
                for parameter in parameters {
                    mint(binder, &parameter.ty, image, tokens)?;
                }
            }
            Member::ConversionOperator {
                target, parameters, ..
            } => {
                mint(binder, target, image, tokens)?;
                for parameter in parameters {
                    mint(binder, &parameter.ty, image, tokens)?;
                }
            }
            Member::Constructor { parameters, .. } => {
                for parameter in parameters {
                    mint(binder, &parameter.ty, image, tokens)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Mints the metadata token a `box`/`unbox.any`/`initobj` names for the value type `ty`. A
/// module struct already has its `TypeDef` token (nothing to do); a primitive needs a
/// `System.*` `TypeRef`; a CONSTRUCTED GENERIC struct needs its blob-keyed `TypeSpec`.
///
/// **AN INSTANTIATION IS DELEGATED, AND THIS IS THE FOURTH MINTING ENTRY TO NEED THE CASE.**
/// [`mint_named_type_token`] says the same thing about its own arm, and the shape repeated exactly:
/// `Own<int>` boxed out of a LOCAL worked, because the local's declared type comes through that
/// function -- while the identical box out of a PARAMETER or a FIELD refused, because those have no
/// declaration in the body and the box's own minting reached only [`TypeSymbol::Special`]. One
/// construct, four minting entries, and the case landed in a subset of them again
/// (`a-rule-with-several-implementations-gains-a-new-case-in-none-of-them`).
///
/// Delegated rather than re-handled. Building the `GENERICINST` blob here would be a second
/// implementation of "the `TypeSpec` naming a constructed type", and the two would drift -- the
/// mistake [`mint_type_token`]'s own note records having made under a `Display` key, where
/// `Box<!!0>` and `Box<!0>` are one string and two rows.
fn mint_value_type_token(ty: &TypeSymbol, image: &mut ImageBuilder, tokens: &mut Tokens) {
    if matches!(ty, TypeSymbol::Instantiation { .. }) {
        mint_type_token(image, tokens, ty);
        return;
    }
    if tokens.type_token(ty).is_some() {
        return;
    }
    if let TypeSymbol::Special(special) = ty {
        if let Some((namespace, name)) = system_type_name(*special) {
            let token = image.type_ref(namespace, name);
            tokens.insert_type(ty, token);
        }
        return;
    }
    mint_named_type_token(ty, image, tokens);
}

/// Mints System.Decimal's `(int lo, int mid, int hi, bool isNegative, byte scale)` constructor --
/// how a decimal literal is built, since System.Decimal has no CIL constant form.
fn mint_decimal_ctor(image: &mut ImageBuilder, tokens: &mut Tokens) {
    let decimal_ty = TypeSymbol::Special(SpecialType::Decimal);
    let params = [
        TypeSymbol::Special(SpecialType::Int32),
        TypeSymbol::Special(SpecialType::Int32),
        TypeSymbol::Special(SpecialType::Int32),
        TypeSymbol::Special(SpecialType::Boolean),
        TypeSymbol::Special(SpecialType::Byte),
    ];
    if tokens.method(&decimal_ty, ".ctor", &params).is_some() {
        return;
    }
    mint_value_type_token(&decimal_ty, image, tokens);
    let Some(parent) = tokens.type_token(&decimal_ty) else {
        return;
    };
    let Ok(param_sigs) = params
        .iter()
        .map(|ty| type_sig(tokens, ty))
        .collect::<Result<Vec<_>, _>>()
    else {
        return;
    };
    let signature = method_signature(true, &param_sigs, &TypeSig::Void);
    let ctor = image.member_ref(parent, ".ctor", &signature);
    tokens.insert_method(&decimal_ty, ".ctor", &params, ctor);
}

/// Emits `[DecimalConstantAttribute(scale, sign, hi, mid, low)]` on a `const decimal` field, since a
/// decimal has no `Constant` metadata encoding -- the attribute is how reflection recovers the value.
fn emit_decimal_constant_attribute(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    binder: &Binder,
    enclosing: &TypeSymbol,
    name: &str,
    field: Token,
) {
    let Some(Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative,
    }) = binder
        .model()
        .get_by_symbol(enclosing)
        .and_then(|info| info.find_field(name).and_then(|f| f.constant.clone()))
    else {
        return;
    };
    emit_decimal_constant_blob(image, tokens, lo, mid, hi, scale, negative, field);
}

/// Whether the default of a parameter of type `ty` is a `decimal`: the parameter is one, or a `decimal?`.
fn is_decimal_or_nullable(ty: &TypeSymbol) -> bool {
    matches!(lamella_binder::nullable_underlying(ty).unwrap_or(ty), TypeSymbol::Special(SpecialType::Decimal))
}

/// `[DecimalConstant]` on a `Param`, for an optional parameter whose default is a `decimal`.
///
fn emit_decimal_parameter_attribute(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    literal: &Literal,
    param: Token,
) {
    let Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative,
    } = literal
    else {
        return;
    };
    emit_decimal_constant_blob(image, tokens, *lo, *mid, *hi, *scale, *negative, param);
}

/// The shared half: mint `DecimalConstantAttribute`'s five-argument `.ctor` and attach its value
/// blob to `parent` -- a `Field` for a `const decimal`, a `Param` for an optional one.
#[allow(clippy::too_many_arguments)]
fn emit_decimal_constant_blob(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    lo: u32,
    mid: u32,
    hi: u32,
    scale: u8,
    negative: bool,
    parent: Token,
) {
    let attr_ty = named_symbol("System.Runtime.CompilerServices", "DecimalConstantAttribute");
    let params = [
        TypeSymbol::Special(SpecialType::Byte),
        TypeSymbol::Special(SpecialType::Byte),
        TypeSymbol::Special(SpecialType::UInt32),
        TypeSymbol::Special(SpecialType::UInt32),
        TypeSymbol::Special(SpecialType::UInt32),
    ];
    let reference = lamella_binder::MethodReference {
        declaring_type: attr_ty.clone(),
        name: ".ctor".into(),
        parameters: params.to_vec(),
        return_type: TypeSymbol::Special(SpecialType::Void),
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    };
    mint_member_ref(&reference, image, tokens);
    let Some(ctor) = tokens.method(&attr_ty, ".ctor", &params) else {
        return;
    };
    let mut blob = alloc::vec![0x01u8, 0x00, scale, u8::from(negative)];
    blob.extend_from_slice(&hi.to_le_bytes());
    blob.extend_from_slice(&mid.to_le_bytes());
    blob.extend_from_slice(&lo.to_le_bytes());
    blob.extend_from_slice(&[0x00, 0x00]);
    image.add_custom_attribute(parent, ctor, &blob);
}

/// Mints `System.Decimal.op_Increment`/`op_Decrement` (`decimal -> decimal`): a `decimal++`/`--`
/// steps through the operator method (there is no native CIL decimal add), so user_step_method can
/// find its token and the increment emits the call instead of a native `add 1`.
fn mint_decimal_step(name: &str, image: &mut ImageBuilder, tokens: &mut Tokens) {
    let decimal_ty = TypeSymbol::Special(SpecialType::Decimal);
    let params = [decimal_ty.clone()];
    if tokens.method(&decimal_ty, name, &params).is_some() {
        return;
    }
    mint_value_type_token(&decimal_ty, image, tokens);
    let Some(parent) = tokens.type_token(&decimal_ty) else {
        return;
    };
    let Ok(sig) = type_sig(tokens, &decimal_ty) else {
        return;
    };
    let signature = method_signature(false, &[sig.clone()], &sig);
    let method = image.member_ref(parent, name, &signature);
    tokens.insert_method(&decimal_ty, name, &params, method);
}

/// A lifted step calls members of Nullable<T>, whose MemberRefs need a TypeSpec parent
/// and the open definition signatures (`!0`), even though emission uses closed types.
fn mint_nullable_step(
    ty: &TypeSymbol,
    increment: bool,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let Some(underlying) = lamella_binder::nullable_underlying(ty) else {
        return mint_step_operator(ty, increment, image, tokens);
    };
    let Some(nullable) = tokens.constant_model.get("System", "Nullable`1") else { return };
    let [slot] = nullable.type_parameters.as_slice() else { return };
    let parameter = slot.as_type();
    let nullable_parameters = nullable.type_parameters.clone();
    let boolean = TypeSymbol::Special(SpecialType::Boolean);
    let void = TypeSymbol::Special(SpecialType::Void);
    for (name, parameters, return_type, open_parameters, open_return) in [
        ("get_HasValue", Vec::new(), boolean.clone(), Vec::new(), boolean),
        ("GetValueOrDefault", Vec::new(), underlying.clone(), Vec::new(), parameter.clone()),
        (".ctor", alloc::vec![underlying.clone()], void.clone(), alloc::vec![parameter], void),
    ] {
        if tokens.method(ty, name, &parameters).is_some() {
            continue;
        }
        mint_member_ref(&lamella_binder::MethodReference {
            declaring_type: ty.clone(),
            name: name.into(),
            parameters,
            return_type,
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: Some(Box::new(lamella_binder::TypeInstantiation {
                type_parameters: nullable_parameters.clone(),
                parameters: open_parameters,
                return_type: open_return,
                return_required_modifiers: Vec::new(),
            })),
        }, image, tokens);
    }
    mint_step_operator(underlying, increment, image, tokens);
}

/// Mints the operator that a step of `underlying` calls, unless this module declares it on a type that is not generic.
fn mint_step_operator(
    underlying: &TypeSymbol,
    increment: bool,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    let name = if increment { "op_Increment" } else { "op_Decrement" };
    if *underlying == TypeSymbol::Special(SpecialType::Decimal) {
        mint_decimal_step(name, image, tokens);
    } else if matches!(underlying, TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. })
        && !tokens.is_enum(underlying)
        && tokens.method(underlying, name, core::slice::from_ref(underlying)).is_none()
    {
        // The binder admits only the exact S -> S value-type step here. Imported S needs
        // a MemberRef, and S<A> needs the open S<!0> -> S<!0> signature on a TypeSpec.
        let declaring_instantiation =
            tokens.constant_model.open_member(underlying, name, core::slice::from_ref(underlying))
                .map(|(type_parameters, method)| Box::new(lamella_binder::TypeInstantiation {
                    type_parameters,
                    parameters: method.parameters,
                    return_type: method.return_type,
                    return_required_modifiers: method.return_required_modifiers,
                }));
        mint_member_ref(&lamella_binder::MethodReference {
            declaring_type: underlying.clone(),
            name: name.into(),
            parameters: alloc::vec![underlying.clone()],
            return_type: underlying.clone(),
            is_static: true,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation,
        }, image, tokens);
    }
}

/// Splits a named type into `(namespace, name)`, e.g. `System.Console` -> `("System",
/// "Console")`. Returns `None` for a non-named type.
fn split_type_name(ty: &TypeSymbol) -> Option<(String, String)> {
    if let TypeSymbol::Special(special) = ty {
        let (namespace, name) = system_type_name(*special)?;
        return Some((String::from(namespace), String::from(name)));
    }
    let TypeSymbol::Named(parts) = ty else {
        return None;
    };
    let (name, namespace) = parts.split_last()?;
    let namespace = namespace
        .iter()
        .map(|part| &**part)
        .collect::<Vec<&str>>()
        .join(".");
    Some((namespace, String::from(&**name)))
}


/// Synthesizes `this.<field> = <init>;` for each instance field's initializer, each field-like
/// event's and each AUTO-PROPERTY's, in declaration order (17.11). They run before the base-constructor
/// call in every constructor that does not chain to `this(...)`, so a virtual method the base
/// constructor invokes observes them already assigned. Static and const members are excluded here
/// (a const folds; static initializers run in the static constructor). A field-like event keeps its
/// handlers in a field of its own name (ECMA-334 2nd ed 17.7.1, Field-like events), and that field
/// is what its initializer assigns.
///
///
fn field_initializer_statements(declaration: &TypeDecl) -> Vec<Stmt> {
    let mut statements = Vec::new();
    let mut push = |name: Box<str>, init: &Expr, span| {
        let target = Expr::new(
            ExprKind::MemberAccess {
                receiver: Box::new(Expr::new(ExprKind::This, span)),
                name: Identifier { text: name, span },
            },
            span,
        );
        let assignment = Expr::new(
            ExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(target),
                value: Box::new(init.clone()),
            },
            span,
        );
        statements.push(Stmt::new(StmtKind::Expression(assignment), span));
    };
    for member in &declaration.members {
        match member {
            Member::Field {
                modifiers,
                declarators,
                ..
            }
            | Member::EventField {
                modifiers,
                declarators,
                ..
            } => {
                if modifiers
                    .iter()
                    .any(|m| matches!(m, Modifier::Static | Modifier::Const))
                {
                    continue;
                }
                for declarator in declarators {
                    if let Some(init) = &declarator.initializer {
                        push(declarator.name.clone(), init, declarator.span);
                    }
                }
            }
            Member::Property {
                modifiers,
                name,
                explicit_interface,
                initializer: Some(init),
                span,
                ..
            } if !modifiers.iter().any(|m| matches!(m, Modifier::Static)) => push(
                auto_property_backing_field_name(explicit_interface.as_ref(), name).into(),
                init,
                *span,
            ),
            _ => {}
        }
    }
    statements
}

/// The initializers of every part of a type, in part order, for a body that `declaration`'s emission
/// is assembling, with the file context each run from another part binds under. `of_one_part`
/// collects one part's, instance or static. A type that is not partial has only its own.
fn initializers_of_every_part(
    binder: &mut Binder,
    declaration: &TypeDecl,
    parts: Option<&[PartialPart<'_>]>,
    debug: Option<&DebugContext>,
    of_one_part: impl Fn(&Binder, &TypeDecl) -> Vec<Stmt>,
) -> (Vec<Stmt>, Vec<lamella_binder::bound::StatementContext>) {
    let Some(parts) = parts else {
        return (of_one_part(binder, declaration), Vec::new());
    };
    let mut statements = Vec::new();
    let mut contexts = Vec::new();
    for part in parts {
        let group = of_one_part(binder, part.declaration);
        append_part_statements(binder, &mut statements, &mut contexts, declaration, debug, part, group);
    }
    (statements, contexts)
}

/// Appends `group`, statements written in `part`, to a body that `declaration`'s emission is
/// assembling. Statements from another part bind under that part's file context, and when that part
/// is in another source file they get hidden sequence points.
///
fn append_part_statements(
    binder: &mut Binder,
    statements: &mut Vec<Stmt>,
    contexts: &mut Vec<lamella_binder::bound::StatementContext>,
    declaration: &TypeDecl,
    debug: Option<&DebugContext>,
    part: &PartialPart<'_>,
    mut group: Vec<Stmt>,
) {
    if group.is_empty() {
        return;
    }
    if !core::ptr::eq(part.declaration, declaration) {
        if debug.map(|context| context.document) != part.debug.map(|context| context.document) {
            for statement in &mut group {
                statement.span = Span::HIDDEN;
            }
        }
        let start = statements.len();
        contexts.push(lamella_binder::bound::StatementContext {
            statements: start..start + group.len(),
            imports: part_file_imports(binder, part),
            defined: part.defined_symbols.clone(),
        });
    }
    statements.append(&mut group);
}

/// Whether `modifiers` mark a `static` constructor.
fn is_static_constructor(modifiers: &[Modifier]) -> bool {
    modifiers.iter().any(|m| matches!(m, Modifier::Static))
}

/// The declared static constructor, including a bodyless external declaration.
fn static_constructor(declaration: &TypeDecl) -> Option<&Member> {
    declaration.members.iter().find(|member| {
        matches!(member, Member::Constructor { modifiers, .. } if is_static_constructor(modifiers))
    })
}

/// The managed body of the type's static constructor, if it declares one.
fn static_constructor_body(declaration: &TypeDecl) -> Option<&Stmt> {
    match static_constructor(declaration) {
        Some(Member::Constructor { body, .. }) => body.as_ref(),
        _ => None,
    }
}

/// One initializer that runs in the `.cctor`.
struct StaticInitializer<'a> {
    /// The bound type of the storage being written -- the decimal-const and default-value tests
    /// ask about it, and neither can be answered from the expression alone.
    field_ty: TypeSymbol,
    /// What the synthesized assignment names: a declared field's or event's own name, or an
    /// auto-property's `<P>k__BackingField`.
    target: Box<str>,
    /// The initializer expression as written.
    init: &'a Expr,
    /// Where the store is reported and given its sequence point.
    span: Span,
}

/// The initializers that run in the `.cctor`, in declaration order: every `static` field's, every
/// `static` field-like event's, every `const decimal`'s (which has no `Constant` form, so it
/// initializes there as a static readonly), and every `static` AUTO-PROPERTY's, which stores to the
/// property's backing field.
/// Every other `const` is a compile-time literal inlined at use, and an instance initializer runs
/// in the instance constructor -- neither belongs here.
///
fn static_initializers(declaration: &TypeDecl) -> Vec<StaticInitializer<'_>> {
    let mut found = Vec::new();
    for member in &declaration.members {
        match member {
            Member::Field {
                modifiers,
                ty,
                declarators,
                ..
            }
            | Member::EventField {
                modifiers,
                ty,
                declarators,
                ..
            } => {
                let is_static = modifiers.iter().any(|m| matches!(m, Modifier::Static));
                let is_const = modifiers.iter().any(|m| matches!(m, Modifier::Const));
                let field_ty = bind_type(ty);
                if is_const {
                    if !matches!(field_ty, TypeSymbol::Special(SpecialType::Decimal)) {
                        continue;
                    }
                } else if !is_static {
                    continue;
                }
                for declarator in declarators {
                    if let Some(init) = &declarator.initializer {
                        found.push(StaticInitializer {
                            field_ty: field_ty.clone(),
                            target: declarator.name.clone(),
                            init,
                            span: declarator.span,
                        });
                    }
                }
            }
            Member::Property {
                modifiers,
                ty,
                name,
                explicit_interface,
                initializer: Some(init),
                span,
                ..
            } if modifiers.iter().any(|m| matches!(m, Modifier::Static)) => {
                found.push(StaticInitializer {
                    field_ty: bind_type(ty),
                    target: auto_property_backing_field_name(explicit_interface.as_ref(), name)
                        .into(),
                    init,
                    span: *span,
                });
            }
            _ => {}
        }
    }
    found
}

/// Synthesizes `<field> = <init>;` for each static initializer, in declaration order -- the
/// statements that run first in the static constructor.
fn static_field_initializer_statements(
    binder: &Binder,
    enclosing: &TypeSymbol,
    declaration: &TypeDecl,
) -> Vec<Stmt> {
    static_initializers(declaration)
        .into_iter()
        .map(|entry| {
            // The initializer assigns to the declared field (ECMA-334 2nd ed
            // 17.4.5.1, Static field initialization). Give the synthesized
            // target a verbatim name so the binder cannot discard a store to _.
            let target = Expr::new(
                ExprKind::Name {
                    name: entry.target.clone(),
                    verbatim: true,
                },
                entry.span,
            );
            // Use the same folded value as the decimal constant's attribute. The binder
            // rejects a constant as an assignment target, so the generated store cannot
            // supply the type of new() again (C# 9.0 proposal, Target-typed new, Specification).
            let value = if matches!(entry.field_ty, TypeSymbol::Special(SpecialType::Decimal))
                && let Some(owner) = binder.model().get_by_symbol(enclosing)
                && let Some(field) = owner.find_field(&entry.target)
                && let Some(value @ Literal::Decimal { .. }) = &field.constant
            {
                Expr::new(ExprKind::Literal(value.clone()), entry.init.span)
            } else {
                entry.init.clone()
            };
            let assignment = Expr::new(
                ExprKind::Assignment {
                    operator: AssignmentOperator::Assign,
                    target: Box::new(target),
                    value: Box::new(value),
                },
                entry.span,
            );
            Stmt::new(StmtKind::Expression(assignment), entry.span)
        })
        .collect()
}

/// Whether a static field initializer assigns exactly the field type's default value -- so csc
/// leaves it to the runtime's zero-init and, when EVERY initializer is default (and no static
/// constructor is declared), omits the `.cctor` outright. Deliberately conservative: only a
/// default-valued LITERAL whose kind matches the field type (no boxing, no numeric conversion)
/// counts; a folded constant expression or any conversion returns false, so lcsc still emits the
/// `.cctor` there rather than risk dropping a live initializer.
fn is_default_valued_static_init(field_ty: &TypeSymbol, init: &Expr) -> bool {
    let ExprKind::Literal(literal) = &init.kind else {
        return false;
    };
    match literal {
        Literal::Null => true,
        Literal::Boolean(false) => matches!(field_ty, TypeSymbol::Special(SpecialType::Boolean)),
        Literal::Character(0) => matches!(field_ty, TypeSymbol::Special(SpecialType::Char)),
        Literal::Integer { value: 0, .. } => {
            matches!(field_ty, TypeSymbol::Special(special) if is_integer_special(*special))
        }
        Literal::Real { bits: 0, .. } => matches!(
            field_ty,
            TypeSymbol::Special(SpecialType::Single | SpecialType::Double)
        ),
        Literal::Decimal {
            lo: 0,
            mid: 0,
            hi: 0,
            scale: 0,
            negative: false,
        } => matches!(field_ty, TypeSymbol::Special(SpecialType::Decimal)),
        _ => false,
    }
}

/// The integer special types, for which a `0` literal is the field default (so its initializer
/// is a no-op the runtime's zero-init already covers).
fn is_integer_special(special: SpecialType) -> bool {
    matches!(
        special,
        SpecialType::SByte
            | SpecialType::Byte
            | SpecialType::Int16
            | SpecialType::UInt16
            | SpecialType::Int32
            | SpecialType::UInt32
            | SpecialType::Int64
            | SpecialType::UInt64
    )
}

/// Whether the type needs a static constructor `.cctor`: it declares a static constructor, or it
/// has a static field initializer that assigns a NON-default value. When every static (and
/// `const decimal`) initializer is the field type's default and no static constructor is declared,
/// csc omits the `.cctor` -- the fields already hold that default -- and lcsc now matches (it was
/// emitting a redundant `.cctor`, which also cost the declaration a spurious sequence point).
fn needs_static_constructor(declaration: &TypeDecl) -> bool {
    static_constructor(declaration).is_some()
        || static_initializers(declaration)
            .iter()
            .any(|entry| !is_default_valued_static_init(&entry.field_ty, entry.init))
}

/// Every part of `declaration`'s type, the first included, when the type is partial.
fn every_part<'b, 'a>(
    partials: &'b PartialIndex<'a>,
    scope: &str,
    declaration: &TypeDecl,
) -> Option<&'b [PartialPart<'a>]> {
    partials
        .get(&(String::from(scope), partial_key_name(declaration)))
        .map(Vec::as_slice)
}

/// Whether `declaration` writes its type's one `.cctor`: some part needs it, and this is the part
/// that declares the static constructor or, when none does, the first part.
fn emits_static_constructor(declaration: &TypeDecl, parts: Option<&[PartialPart<'_>]>) -> bool {
    let Some(parts) = parts else {
        return needs_static_constructor(declaration);
    };
    if !parts.iter().any(|part| needs_static_constructor(part.declaration)) {
        return false;
    }
    parts
        .iter()
        .find(|part| static_constructor(part.declaration).is_some())
        .or(parts.first())
        .is_some_and(|owner| core::ptr::eq(owner.declaration, declaration))
}

/// Whether the type declares an INSTANCE constructor (a static constructor does not
/// suppress the implicit default instance one).
/// Whether ANY part of the type declares an instance constructor, so the implicit parameterless
/// one is not synthesized (17.10.4).
///
fn any_part_declares_instance_constructor(
    declaration: &TypeDecl,
    later: &[PartialPart<'_>],
) -> bool {
    declares_instance_constructor(declaration)
        || later
            .iter()
            .any(|part| declares_instance_constructor(part.declaration))
}

/// Every modifier written on ANY part of a partial type, as one list.
///
/// **A PARTIAL TYPE'S MODIFIERS ARE THE UNION OF ITS PARTS' (17.1.4), SO A QUESTION ABOUT ONE HAS
/// TO BE ASKED OF EVERY PART.** Asking the declaration in hand answers about one part and reads
/// exactly like an answer about the type, which is what makes it invisible at every bit at once:
/// `partial class Q { }` + `abstract partial class Q { }` yields a type that is not abstract, and
/// `partial class V { }` + `public partial class V { }` yields one that is not public -- so a type
/// the source declares public ships as `NotPublic` and every consumer outside the assembly sees
/// CS0122 or CS0246 for a type that is right there.
///
/// **THE RETURN IS A LIST, NOT A PREDICATE, BECAUSE THE CALLER ASKS SEVERAL QUESTIONS.** Visibility
/// alone is four modifiers wide (`nested_visibility` reads `public`/`protected`/`internal`/
/// `private` together), and a per-modifier predicate would have to be threaded through it; handing
/// over the merged list instead makes the union the DEFAULT at that site rather than something each
/// new bit has to remember to opt into.
///
/// `TypeInfo::merge` unions `is_sealed` and `is_abstract` on the binder's side and cites this same
/// clause -- the binder had the rule right the whole time, and only the emitter read one part.
fn merged_modifiers(declaration: &TypeDecl, later: &[PartialPart<'_>]) -> Vec<Modifier> {
    let mut merged = declaration.modifiers.clone();
    for part in later {
        for modifier in &part.declaration.modifiers {
            if !merged.contains(modifier) {
                merged.push(*modifier);
            }
        }
    }
    merged
}

/// Whether ANY part carries `static`, which suppresses the implicit constructor for the whole type.
fn any_part_is_static(declaration: &TypeDecl, later: &[PartialPart<'_>]) -> bool {
    declaration.modifiers.contains(&Modifier::Static)
        || later
            .iter()
            .any(|part| part.declaration.modifiers.contains(&Modifier::Static))
}

fn declares_instance_constructor(declaration: &TypeDecl) -> bool {
    declaration.members.iter().any(|member| {
        matches!(member, Member::Constructor { modifiers, .. } if !is_static_constructor(modifiers))
    })
}

/// Maps a bound type to its signature form. A named type resolves to the `Class`
/// of its `TypeDef` token; array types come later.
/// The generic DEFINITION `definition` instantiated with `arity` arguments, as the plain named
/// symbol the token table holds it under. One line, and it stays as a name here because that name
/// is what the three emission sites below read; the rule itself lives in the binder beside the
/// model lookups that have to agree with it.
fn definition_symbol(definition: &[Box<str>], arity: usize) -> TypeSymbol {
    lamella_binder::definition_symbol(definition, arity)
}

fn type_sig(tokens: &Tokens, ty: &TypeSymbol) -> Result<TypeSig, crate::EmitError> {
    let canonical = tokens.canonical(ty);
    let ty = &canonical;
    let special = match ty {
        TypeSymbol::Parameter(parameter) => {
            return Ok(if parameter.owner.is_method() {
                TypeSig::MVar(parameter.position)
            } else {
                TypeSig::Var(parameter.position)
            });
        }
        TypeSymbol::Special(SpecialType::Decimal) => {
            return tokens.type_token(ty).map(TypeSig::ValueType).ok_or(
                crate::EmitError::Unsupported("System.Decimal has no metadata token in a signature"),
            );
        }
        TypeSymbol::Special(special) => special,
        TypeSymbol::Named(_) if crate::expr::is_typed_reference(ty) => {
            return Ok(TypeSig::TypedByRef);
        }
        TypeSymbol::Named(_) if crate::expr::is_native_int(ty) => return Ok(TypeSig::NativeInt),
        TypeSymbol::Named(_) if crate::expr::is_native_uint(ty) => return Ok(TypeSig::NativeUInt),
        TypeSymbol::Named(_) if tokens.is_struct(ty) || tokens.is_enum(ty) => {
            return tokens.type_token(ty).map(TypeSig::ValueType).ok_or(
                crate::EmitError::Unsupported("a value type outside this module in a signature"),
            );
        }
        TypeSymbol::Named(_) => {
            return tokens
                .type_token(ty)
                .map(TypeSig::Class)
                .ok_or(crate::EmitError::Unsupported(
                    "a named type outside this module in a signature",
                ));
        }
        TypeSymbol::Array { element, rank } => {
            let element = Box::new(type_sig(tokens, element)?);
            return Ok(if *rank == 1 {
                TypeSig::SzArray(element)
            } else {
                TypeSig::Array { element, rank: *rank }
            });
        }
        TypeSymbol::Pointer(element) => {
            return Ok(TypeSig::Pointer(Box::new(type_sig(tokens, element)?)));
        }
        TypeSymbol::ByRef(element) => {
            return Ok(TypeSig::ByRef(Box::new(type_sig(tokens, element)?)));
        }
        // GENERICINST encodes the definition's token followed by the argument signatures.
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => {
            let named = definition_symbol(definition, arguments.len());
            let token = tokens.type_token(&named).ok_or(crate::EmitError::Unsupported(
                "a generic definition outside this module in a signature",
            ))?;
            let head = if tokens.is_struct(&named) || tokens.is_enum(&named) {
                TypeSig::ValueType(token)
            } else {
                TypeSig::Class(token)
            };
            let mut lowered = Vec::with_capacity(arguments.len());
            for argument in arguments {
                lowered.push(type_sig(tokens, argument)?);
            }
            return Ok(TypeSig::GenericInst {
                definition: Box::new(head),
                arguments: lowered,
            });
        }
        TypeSymbol::Error => {
            return Err(crate::EmitError::Unsupported(
                "the error type has no signature",
            ));
        }
    };
    Ok(match special {
        SpecialType::Void => TypeSig::Void,
        SpecialType::Boolean => TypeSig::Boolean,
        SpecialType::Char => TypeSig::Char,
        SpecialType::SByte => TypeSig::SByte,
        SpecialType::Byte => TypeSig::Byte,
        SpecialType::Int16 => TypeSig::Int16,
        SpecialType::UInt16 => TypeSig::UInt16,
        SpecialType::Int32 => TypeSig::Int32,
        SpecialType::UInt32 => TypeSig::UInt32,
        SpecialType::Int64 => TypeSig::Int64,
        SpecialType::UInt64 => TypeSig::UInt64,
        SpecialType::NInt => TypeSig::NativeInt,
        SpecialType::NUInt => TypeSig::NativeUInt,
        SpecialType::Single => TypeSig::Single,
        SpecialType::Double => TypeSig::Double,
        SpecialType::String => TypeSig::String,
        SpecialType::Object => TypeSig::Object,
        _ => {
            return Err(crate::EmitError::Unsupported(
                "this primitive type has no signature mapping yet",
            ));
        }
    })
}

/// Whether a signature contains a type or method variable.
fn mentions_type_parameter(ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Parameter(_) => true,
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => mentions_type_parameter(element),
        TypeSymbol::Instantiation { arguments, .. } => arguments
            .iter()
            .any(mentions_type_parameter),
        _ => false,
    }
}

/// Mints the type tokens that appear in an open signature, including the
/// definition and the concrete arguments of a constructed type.
fn mint_open_signature_type(
    ty: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) {
    if !mentions_type_parameter(ty) {
        mint_named_type_token(ty, image, tokens);
        return;
    }
    match ty {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => {
            mint_named_type_token(&definition_symbol(definition, arguments.len()), image, tokens);
            for argument in arguments {
                mint_open_signature_type(argument, image, tokens);
            }
        }
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => {
            mint_open_signature_type(element, image, tokens);
        }
        _ => {}
    }
}

/// Walks the units in emission order, assigning each method its `MethodDef` token
/// (`1..`) so a body can name a forward call (across files too). The order must match
/// the emission walk so the tokens line up with the rows `add_method` produces. `canon`
/// (from the binder model) is installed first so the single-part signature names this
/// records key the same as the binder's qualified ones -- set before any insert, so
/// look-ups (also canonicalized) agree.
/// One declaration of a partial type, with the per-file context its members were bound under.
///
/// Emission RE-RESOLVES the names in a member's signature and body, so a part declared in another
/// file has to be emitted under that file's `using` directives, `#define` set and debug document --
/// not under the file that happens to hold the first part.
struct PartialPart<'a> {
    unit: usize,
    declaration: &'a TypeDecl,
    /// The `using` directives in force where the part is written, in the order the unit walk
    /// imports them: the file's own, then each enclosing namespace block's.
    imports: Vec<ImportStep<'a>>,
    defined_symbols: &'a alloc::collections::BTreeSet<Box<str>>,
    debug: Option<&'a DebugContext<'a>>,
}

/// One level of a partial part's file context: the `using` directives of a compilation unit or of a
/// namespace block, and the namespace that block declares (empty for the compilation unit).
#[derive(Clone)]
struct ImportStep<'a> {
    usings: &'a [UsingDirective],
    namespace: String,
}

/// Every declaration of each PARTIAL type in the compilation, in source order, keyed by the
/// declaration scope and the type's metadata name.
///
/// **THE PARTS OF ONE TYPE ARE EMITTED BACK TO BACK, AND THAT IS WHAT MAKES ONE `TypeDef` OUT OF
/// THEM.** A `TypeDef` row records the FIRST of its fields and methods (II.22.37) and its ranges
/// end where the next type's begin, so a type's rows have to be contiguous in the flat tables.
/// Emitting the second part where the walk happens to reach it wrote a SECOND `TypeDef` of the same
/// name, and the CLR refuses to load that: *BadImageFormatException: Duplicate type with name 'W'*.
/// Measured by building it.
///
/// The key's first half is the declaration SCOPE -- a namespace, or the enclosing type's full name
/// for a nested part -- and the second is the arity-mangled name (II.10.7.2), so
/// `partial class W<T>` and `partial class W<T,U>` index apart, as the two types they are.
type PartialIndex<'a> = alloc::collections::BTreeMap<(String, String), Vec<PartialPart<'a>>>;

/// Builds the [`PartialIndex`] for a whole compilation. Non-partial declarations are absent by
/// design: a declaration colliding with a partial one is CS0260, and emission runs only after an
/// error-free bind.
fn index_partial_types<'a>(
    units: &'a [CompilationUnit],
    contexts: &'a [DebugContext<'a>],
) -> PartialIndex<'a> {
    let mut index = PartialIndex::new();
    for (position, unit) in units.iter().enumerate() {
        let file = [ImportStep { usings: &unit.usings, namespace: String::new() }];
        index_partial_members(&mut index, &unit.members, "", position, unit, contexts.get(position), &file);
    }
    index
}

fn index_partial_members<'a>(
    index: &mut PartialIndex<'a>,
    members: &'a [NamespaceMember],
    scope: &str,
    position: usize,
    unit: &'a CompilationUnit,
    debug: Option<&'a DebugContext<'a>>,
    imports: &[ImportStep<'a>],
) {
    for member in members {
        match member {
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(scope, &declaration.name);
                let mut inner_imports = imports.to_vec();
                inner_imports.push(ImportStep { usings: &declaration.usings, namespace: inner.clone() });
                index_partial_members(index, &declaration.members, &inner, position, unit, debug, &inner_imports);
            }
            NamespaceMember::Type(declaration) => {
                if declaration.modifiers.contains(&Modifier::Partial) {
                    index
                        .entry((String::from(scope), partial_key_name(declaration)))
                        .or_default()
                        .push(PartialPart {
                            unit: position,
                            declaration,
                            imports: imports.to_vec(),
                            defined_symbols: &unit.defined_symbols,
                            debug,
                        });
                }
                let enclosing = lamella_binder::declared_full_name(scope, declaration);
                for nested in &declaration.members {
                    if let Member::NestedType(nested) = nested {
                        index_partial_members(
                            index,
                            core::slice::from_ref(nested.as_ref()),
                            &enclosing,
                            position,
                            unit,
                            debug,
                            imports,
                        );
                    }
                }
            }
            NamespaceMember::Enum(_) | NamespaceMember::Delegate(_) => {}
        }
    }
}

/// A partial declaration's key name: its arity-mangled metadata name (II.10.7.2).
fn partial_key_name(declaration: &TypeDecl) -> String {
    lamella_binder::metadata_type_name(&declaration.name, declaration.type_parameters.len())
}

/// The parts of `declaration` AFTER the first, or an empty slice when it is not a partial type or
/// is not the first part.
///
/// **A LATER PART ANSWERS EMPTY AND IS SKIPPED BY ITS CALLER**, which is what keeps the type from
/// being emitted twice: the whole type is emitted where its FIRST part stands.
fn continuation_parts<'a, 'b>(
    index: &'b PartialIndex<'a>,
    scope: &str,
    declaration: &TypeDecl,
) -> Option<&'b [PartialPart<'a>]> {
    let parts = index.get(&(String::from(scope), partial_key_name(declaration)))?;
    let first = parts.first()?;
    if !core::ptr::eq(first.declaration, declaration) {
        return None;
    }
    Some(&parts[1..])
}

/// Whether `declaration` is a partial part that some EARLIER declaration already emitted.
fn is_later_partial_part(index: &PartialIndex<'_>, scope: &str, declaration: &TypeDecl) -> bool {
    index
        .get(&(String::from(scope), partial_key_name(declaration)))
        .and_then(|parts| parts.first())
        .is_some_and(|first| !core::ptr::eq(first.declaration, declaration))
}

/// Numbers every type, field and method the source types will write, in the order emission writes
/// them -- the `this`-capturing lambda rows `synthesized` lists included.
fn assign_tokens(
    units: &[CompilationUnit],
    binder: &mut Binder,
    partials: &PartialIndex<'_>,
    synthesized: crate::tokens::InstanceRows,
) -> Tokens {
    let mut tokens = Tokens::new();
    tokens.set_canon(binder.model().signature_canon());
    tokens.expect_instance_rows(synthesized);
    let mut next_type = 1u32;
    let mut next_field = 0u32;
    let mut next_method = 0u32;
    binder.set_file_context_base();
    for (index, unit) in units.iter().enumerate() {
        binder.set_source_unit(index);
        collect_tokens(
            &mut tokens,
            binder,
            &mut next_type,
            &mut next_field,
            &mut next_method,
            &unit.usings,
            &unit.members,
            "",
            partials,
        );
    }
    anonymous::reserve_generated_types(
        binder.model(), binder.model().generated_types(), &mut tokens,
        &mut next_type, &mut next_field, &mut next_method,
    );
    tokens
}

/// Reserves the next `MethodDef` row for a member of `owner` that emission will write as
/// `row_name`, and records what the row is for.
///
/// **EVERY METHOD RESERVATION GOES THROUGH HERE**, and that is what makes [`check_method_rows`]
/// complete: it holds each row of the image to the member reserved for it, so a counter bumped
/// anywhere else would be a row the check cannot describe.
fn reserve_method_row(
    tokens: &mut Tokens,
    next_method: &mut u32,
    owner: &TypeSymbol,
    row_name: &str,
) -> Token {
    *next_method += 1;
    tokens.plan_method_row(*next_method, owner, row_name);
    Token::new(METHOD_DEF, *next_method)
}

/// Proves that every `MethodDef` row the source types wrote is the row the pre-pass numbered for
/// it, by reading the image back: row `n` must exist and carry the name of the member reserved as
/// row `n`, and no row may follow the last one reserved.
///
/// **A CALL NAMES ITS TARGET BY THAT NUMBER**, fixed before any body was written, and nothing in
/// a token says which method it was meant to be -- so a row written out of place is not an
/// inconsistency anyone downstream can see. The runtime calls whatever sits there: a call to
/// `Helper()` ran `Main`, and of two same-signature neighbours the wrong one ran without a trap.
///
/// **IT READS THE ARTIFACT RATHER THAN TRUSTING THE SITES THAT WROTE IT.** Every row the builder
/// writes is checked, whichever path wrote it, so a member kind added later is held to its
/// reservation without remembering to be. Run after the source types and before the closure types,
/// async machines and attribute types, which are written past every reserved row and named only
/// through the tokens their own emission hands out.
///
/// It compares names, so a run of same-named overloads swapped within one type would pass. Both
/// walks visit a type's members in declaration order, so no such swap is known to arise.
fn check_method_rows(image: &ImageBuilder, tokens: &Tokens) -> Result<(), crate::EmitError> {
    let reserved = tokens.planned_method_rows();
    for row in 1..=reserved.max(image.method_count()) {
        let planned = tokens.planned_method_row(row);
        let written = image.method_name(Token::new(METHOD_DEF, row));
        if planned.map(|planned| &*planned.name) == written && written.is_some() {
            continue;
        }
        return Err(crate::EmitError::MethodRowMismatch {
            row,
            numbered: planned.map_or_else(String::new, |planned| {
                format!("{}.{}", planned.owner, planned.name)
            }),
            written: written.map_or_else(String::new, String::from),
        });
    }
    Ok(())
}

/// Reserves the tokens ONE type's rows will take, in the order [`emit_type_inner`] writes them.
///
/// **`continuation` AND `later` MIRROR EMISSION EXACTLY, AND THE MIRROR IS THE POINT.** A member's
/// `Field`/`MethodDef` token is reserved here and used when its row is written; if the two walks
/// visit members in different orders, a token names another member's row and nothing about the
/// image looks wrong until it runs. So the parts of a partial type are gathered here in the same
/// back-to-back order emission gathers them, and a LATER part reserves no `TypeDef` row of its own.
#[allow(clippy::too_many_arguments)]
fn collect_type_tokens(
    tokens: &mut Tokens,
    binder: &mut Binder,
    next_type: &mut u32,
    next_field: &mut u32,
    next_method: &mut u32,
    namespace: &str,
    declaration: &TypeDecl,
    continuation: bool,
    later: &[PartialPart<'_>],
    partials: &PartialIndex<'_>,
) {
    let declaring = declared_type_symbol(namespace, declaration);
    let declaration_type_parameters = binder.enter_type_signature(&declaring);
    binder.enter_type(declaring.clone());
    if !continuation {
        *next_type += 1;
        tokens.insert_type(&declaring, Token::new(TYPE_DEF, *next_type));
    }
    let is_struct = declaration.kind == TypeKind::Struct;
    let is_interface = declaration.kind == TypeKind::Interface;
    let is_cil_primitive =
        matches!(&declaring, TypeSymbol::Special(s) if *s != SpecialType::Decimal);
    if is_struct && !is_cil_primitive {
        tokens.insert_struct(&declaring);
    }
    if is_interface {
        tokens.insert_interface(&declaring);
    }
    for member in &declaration.members {
        if let Member::Field { declarators, .. } = member {
            for declarator in declarators {
                *next_field += 1;
                tokens.insert_field(
                    &declaring,
                    &declarator.name,
                    Token::new(FIELD, *next_field),
                );
            }
        }
        if let Member::Property {
            modifiers,
            name,
            getter,
            setter,
            explicit_interface,
            ..
        } = member
        {
            if is_auto_property(
                modifiers,
                getter.as_ref(),
                setter.as_ref(),
                is_interface,
            ) {
                *next_field += 1;
                tokens.insert_field(
                    &declaring,
                    &auto_property_backing_field_name(explicit_interface.as_ref(), name),
                    Token::new(FIELD, *next_field),
                );
            }
        }
        if let Member::EventField {
            modifiers,
            declarators,
            ..
        } = member
        {
            if event_has_backing_field(modifiers, is_interface) {
                for declarator in declarators {
                    *next_field += 1;
                    tokens.insert_field(
                        &declaring,
                        &declarator.name,
                        Token::new(FIELD, *next_field),
                    );
                }
            }
        }
    }
    if !is_struct
        && !is_interface
        && !continuation
        && !any_part_declares_instance_constructor(declaration, later)
        && !any_part_is_static(declaration, later)
    {
        let token = reserve_method_row(tokens, next_method, &declaring, ".ctor");
        tokens.insert_method(&declaring, ".ctor", &[], token);
    }
    if emits_static_constructor(declaration, every_part(partials, namespace, declaration)) {
        let token = reserve_method_row(tokens, next_method, &declaring, ".cctor");
        tokens.insert_method(&declaring, ".cctor", &[], token);
    }
    for member in &declaration.members {
        match member {
            _ if partial_methods::is_definition(member) => {}
            Member::Method {
                modifiers,
                return_type,
                name,
                type_parameters,
                constraints,
                parameters,
                is_vararg,
                body,
                explicit_interface,
                attributes,
                ..
            } if body.is_some()
                || is_interface
                || modifiers.contains(&Modifier::Abstract)
                || modifiers.contains(&Modifier::Extern)
                || find_dll_import(name, attributes).is_some() =>
            {
                let row_name = match explicit_interface {
                    Some(interface) => explicit_interface_member_name(interface, name),
                    None => String::from(&**name),
                };
                let token = reserve_method_row(tokens, next_method, &declaring, &row_name);
                if is_readonly_ref(return_type) {
                    tokens.readonly_ref_returns.insert(token);
                }
                let method_type_parameters =
                    binder.enter_type_parameters(type_parameters, constraints);
                let mut params: Vec<TypeSymbol> = parameters
                    .iter()
                    .map(|parameter| declared_parameter_symbol(binder, parameter))
                    .collect();
                binder.exit_type_parameters(method_type_parameters);
                if *is_vararg {
                    params.push(crate::expr::arglist_marker_symbol());
                }
                let key_name = lamella_binder::symbols::metadata_type_name(&row_name, type_parameters.len());
                tokens.insert_method(&declaring, &key_name, &params, token);
            }
            Member::Operator {
                operator,
                parameters,
                ..
            } => {
                let row_name = operator.method_name(parameters.len());
                let token = reserve_method_row(tokens, next_method, &declaring, row_name);
                let params: Vec<TypeSymbol> = parameters
                    .iter()
                    .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
                    .collect();
                tokens.insert_method(&declaring, row_name, &params, token);
            }
            Member::ConversionOperator {
                direction,
                target,
                parameters,
                ..
            } => {
                let token =
                    reserve_method_row(tokens, next_method, &declaring, direction.method_name());
                let params: Vec<TypeSymbol> = parameters
                    .iter()
                    .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
                    .collect();
                tokens.insert_method(&declaring, direction.method_name(), &params, token);
                tokens.insert_method(
                    &declaring,
                    &crate::tokens::conversion_key_name(
                        direction.method_name(),
                        &binder.canonicalize(&bind_type(target)),
                    ),
                    &params,
                    token,
                );
            }
            Member::Constructor {
                modifiers,
                parameters,
                is_vararg,
                ..
            } if !is_static_constructor(modifiers) => {
                let token = reserve_method_row(tokens, next_method, &declaring, ".ctor");
                let mut params: Vec<TypeSymbol> = parameters
                    .iter()
                    .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
                    .collect();
                if *is_vararg {
                    params.push(crate::expr::arglist_marker_symbol());
                }
                tokens.insert_method(&declaring, ".ctor", &params, token);
            }
            Member::Destructor { .. } => {
                let token = reserve_method_row(tokens, next_method, &declaring, "Finalize");
                tokens.insert_method(&declaring, "Finalize", &[], token);
            }
            _ => {}
        }
    }
    for member in &declaration.members {
        if let Member::Property {
            modifiers,
            ty,
            name,
            getter,
            setter,
            explicit_interface,
            ..
        } = member
        {
            let property_ty = binder.canonicalize(&bind_type(ty));
            let is_auto = is_auto_property(
                modifiers,
                getter.as_ref(),
                setter.as_ref(),
                is_interface,
            );
            let emitted = |accessor: &Option<lamella_syntax::ast::Accessor>| {
                accessor.as_ref().is_some_and(|a| {
                    a.body.is_some()
                        || is_interface
                        || is_auto
                        || modifiers.contains(&Modifier::Abstract)
                        || modifiers.contains(&Modifier::Extern)
                })
            };
            if emitted(getter) {
                let row_name =
                    explicit_accessor_name(explicit_interface.as_ref(), &accessor_name("get_", name));
                let token = reserve_method_row(tokens, next_method, &declaring, &row_name);
                if is_readonly_ref(ty) {
                    tokens.readonly_ref_returns.insert(token);
                }
                tokens.insert_method(&declaring, &row_name, &[], token);
            }
            if emitted(setter) {
                let row_name =
                    explicit_accessor_name(explicit_interface.as_ref(), &accessor_name("set_", name));
                let token = reserve_method_row(tokens, next_method, &declaring, &row_name);
                tokens.insert_method(&declaring, &row_name, &[property_ty], token);
            }
        }
        if let Member::Indexer {
            modifiers,
            ty,
            parameters,
            getter,
            setter,
            explicit_interface,
            attributes,
            ..
        } = member
        {
            let emitted = |accessor: &Option<lamella_syntax::ast::Accessor>| {
                accessor.as_ref().is_some_and(|a| {
                    a.body.is_some()
                        || is_interface
                        || modifiers.contains(&Modifier::Abstract)
                        || modifiers.contains(&Modifier::Extern)
                })
            };
            let indices: Vec<TypeSymbol> = parameters
                .iter()
                .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
                .collect();
            let accessor = indexer_name(attributes);
            let key = |prefix: &str| -> String {
                explicit_accessor_name(explicit_interface.as_ref(), &accessor_name(prefix, "Item"))
            };
            let row_name = |prefix: &str| -> String {
                explicit_accessor_name(explicit_interface.as_ref(), &accessor_name(prefix, &accessor))
            };
            if emitted(getter) {
                let token = reserve_method_row(tokens, next_method, &declaring, &row_name("get_"));
                if is_readonly_ref(ty) {
                    tokens.readonly_ref_returns.insert(token);
                }
                tokens.insert_method(&declaring, &key("get_"), &indices, token);
                if explicit_interface.is_none() {
                    alias_renamed_accessor(tokens, &declaring, "get_", &accessor, &indices, token);
                }
            }
            if emitted(setter) {
                let token = reserve_method_row(tokens, next_method, &declaring, &row_name("set_"));
                if setter.as_ref().is_some_and(|accessor| accessor.is_init) {
                    tokens.init_indexer_setters.insert(token);
                }
                let mut parameters = indices;
                parameters.push(binder.canonicalize(&bind_type(ty)));
                tokens.insert_method(&declaring, &key("set_"), &parameters, token);
                if explicit_interface.is_none() {
                    alias_renamed_accessor(tokens, &declaring, "set_", &accessor, &parameters, token);
                }
            }
        }
    }
    for member in &declaration.members {
        if let Member::EventField {
            ty, declarators, ..
        } = member
        {
            let event_ty = binder.canonicalize(&bind_type(ty));
            for declarator in declarators {
                for prefix in ["add_", "remove_"] {
                    let row_name = accessor_name(prefix, &declarator.name);
                    let token = reserve_method_row(tokens, next_method, &declaring, &row_name);
                    tokens.insert_method(&declaring, &row_name, &[event_ty.clone()], token);
                }
            }
        }
        if let Member::Event {
            ty,
            name,
            adder,
            remover,
            explicit_interface,
            ..
        } = member
        {
            let event_ty = binder.canonicalize(&bind_type(ty));
            for (prefix, present) in [("add_", adder.is_some()), ("remove_", remover.is_some())] {
                if present {
                    let row_name =
                        explicit_accessor_name(explicit_interface.as_ref(), &accessor_name(prefix, name));
                    let token = reserve_method_row(tokens, next_method, &declaring, &row_name);
                    tokens.insert_method(&declaring, &row_name, &[event_ty.clone()], token);
                }
            }
        }
    }
    binder.exit_type();
    binder.exit_type_parameters(declaration_type_parameters);
    for part in later {
        let part_scope = enter_part(binder, part);
        collect_type_tokens(
            tokens,
            binder,
            next_type,
            next_field,
            next_method,
            namespace,
            part.declaration,
            true,
            &[],
            partials,
        );
        leave_part(binder, part_scope);
    }
    if continuation {
        return;
    }
    let synthesized = tokens.expected_instance_rows(&declaring).to_vec();
    for row in synthesized {
        let token = reserve_method_row(tokens, next_method, &declaring, &row.name);
        tokens.insert_method(&declaring, &row.name, &row.parameters, token);
    }
    collect_nested_tokens(
        tokens,
        binder,
        next_type,
        next_field,
        next_method,
        namespace,
        declaration,
        partials,
    );
    for part in later {
        let part_scope = enter_part(binder, part);
        collect_nested_tokens(
            tokens,
            binder,
            next_type,
            next_field,
            next_method,
            namespace,
            part.declaration,
            partials,
        );
        leave_part(binder, part_scope);
    }
}

/// Reserve nested types in the order [`emit_nested_types`] writes them. The
/// fields of every part of the enclosing type precede the first nested type.
#[allow(clippy::too_many_arguments)]
fn collect_nested_tokens(
    tokens: &mut Tokens,
    binder: &mut Binder,
    next_type: &mut u32,
    next_field: &mut u32,
    next_method: &mut u32,
    namespace: &str,
    declaration: &TypeDecl,
    partials: &PartialIndex<'_>,
) {
    let enclosing_full = lamella_binder::declared_full_name(namespace, declaration);
    for member in &declaration.members {
        if let Member::NestedType(nested) = member {
            if matches!(
                nested.as_ref(),
                NamespaceMember::Type(_)
                    | NamespaceMember::Enum(_)
                    | NamespaceMember::Delegate(_)
            ) {
                collect_tokens(
                    tokens,
                    binder,
                    next_type,
                    next_field,
                    next_method,
                    &[],
                    core::slice::from_ref(nested.as_ref()),
                    &enclosing_full,
                    partials,
                );
            }
        } else if let Member::Field { buffer: Some(_), declarators, .. } = member {
            let owner = type_symbol_from_dotted(&enclosing_full);
            for declarator in declarators {
                if let Some((definition, _)) =
                    buffer_definition(binder.model(), &owner, &declarator.name)
                {
                    reserve_buffer_storage(tokens, next_type, next_field, &definition);
                }
            }
        }
    }
}

fn reserve_buffer_storage(
    tokens: &mut Tokens,
    next_type: &mut u32,
    next_field: &mut u32,
    definition: &TypeSymbol,
) {
    *next_type += 1;
    tokens.insert_type(definition, Token::new(TYPE_DEF, *next_type));
    tokens.insert_struct(definition);
    *next_field += 1;
    tokens.insert_field(definition, "FixedElementField", Token::new(FIELD, *next_field));
}

#[allow(clippy::too_many_arguments)]
fn collect_tokens(
    tokens: &mut Tokens,
    binder: &mut Binder,
    next_type: &mut u32,
    next_field: &mut u32,
    next_method: &mut u32,
    usings: &[UsingDirective],
    members: &[NamespaceMember],
    namespace: &str,
    partials: &PartialIndex<'_>,
) {
    let scope = binder.import_scope();
    for using in usings {
        binder.import_using_in_namespace(&using.kind, namespace);
    }
    binder.enter_lookup_namespace(namespace);
    for member in members {
        match member {
            NamespaceMember::Type(declaration) => {
                if is_later_partial_part(partials, namespace, declaration) {
                    continue;
                }
                let later = continuation_parts(partials, namespace, declaration).unwrap_or(&[]);
                collect_type_tokens(
                    tokens,
                    binder,
                    next_type,
                    next_field,
                    next_method,
                    namespace,
                    declaration,
                    false,
                    later,
                    partials,
                );
            }
            NamespaceMember::Namespace(declaration) => {
                let inner = join_namespace(namespace, &declaration.name);
                collect_tokens(
                    tokens,
                    binder,
                    next_type,
                    next_field,
                    next_method,
                    &declaration.usings,
                    &declaration.members,
                    &inner,
                    partials,
                );
            }
            NamespaceMember::Enum(declaration) => {
                let enum_ty = named_symbol(namespace, &declaration.name);
                *next_type += 1;
                tokens.insert_type(&enum_ty, Token::new(TYPE_DEF, *next_type));
                tokens.insert_enum(&enum_ty);
                tokens.insert_enum_underlying(&enum_ty, enum_underlying(binder.model(), &enum_ty));
                *next_field += 1 + declaration.members.len() as u32;
            }
            NamespaceMember::Delegate(declaration) => {
                let declaring = declared_delegate_symbol(namespace, declaration);
                *next_type += 1;
                tokens.insert_type(&declaring, Token::new(TYPE_DEF, *next_type));
                let entered = binder.enter_type_signature(&declaring);
                let constructor = reserve_method_row(tokens, next_method, &declaring, ".ctor");
                tokens.insert_method(&declaring, ".ctor", &[], constructor);
                let invoke = reserve_method_row(tokens, next_method, &declaring, "Invoke");
                let params: Vec<TypeSymbol> = declaration
                    .parameters
                    .iter()
                    .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
                    .collect();
                tokens.insert_method(&declaring, "Invoke", &params, invoke);
                reference_delegates::reserve_invoke_result(tokens, invoke, &declaration.return_type);
                binder.exit_type_parameters(entered);
            }
        }
    }
    binder.restore_import_scope(scope);
}

/// A named-type symbol from a dotted full name (e.g. `"Outer"` or `"N.Outer"`), matching
/// how the type was keyed in the token table.
fn type_symbol_from_dotted(full: &str) -> TypeSymbol {
    TypeSymbol::Named(full.split('.').map(Box::<str>::from).collect()).fold_builtin()
}

/// The METADATA name of a declared type: `` Box`1 `` for `class Box<T>` (ECMA-335 II.10.7.2),
/// and the name unchanged for every non-generic declaration.
///
/// **THE ASSEMBLER AND THE BINDER'S MODEL MUST AGREE ON THIS OR THEY NAME DIFFERENT TYPES.**
/// `declaration.rs` already mangles a source-declared generic type when it collects it, and a
/// definition read from a reference assembly arrives mangled -- so those two meet in one key
/// space and the assembler was the odd one out. Emitting the BARE name puts a `TypeDef` called
/// `Box` in the image while every lookup (`type_sig`'s `definition_of`, the model's
/// `get_by_symbol`) asks for `` Box`1 ``, and the miss is silent: the base class and the enclosing
/// type simply come back `None`.
fn declared_type_name(declaration: &TypeDecl) -> String {
    lamella_binder::metadata_type_name(&declaration.name, declaration.type_parameters.len())
}

/// [`declared_type_name`] as the symbol the token table and the model are keyed by.
fn declared_type_symbol(namespace: &str, declaration: &TypeDecl) -> TypeSymbol {
    named_symbol(namespace, &declared_type_name(declaration))
}

/// [`declared_type_name`] for a DELEGATE, which is a class in metadata and mangles identically.
///
/// Every word of [`declared_type_name`]'s warning applies here: a generic delegate emitted under
/// its bare name puts `Transform` in the image while the model, `declaration.rs` and every
/// signature lookup ask for `` Transform`1 ``, and that miss is silent.
///
fn declared_delegate_name(declaration: &DelegateDecl) -> String {
    lamella_binder::metadata_type_name(&declaration.name, declaration.type_parameters.len())
}

/// [`declared_delegate_name`] as the symbol the token table and the model are keyed by.
fn declared_delegate_symbol(namespace: &str, declaration: &DelegateDecl) -> TypeSymbol {
    named_symbol(namespace, &declared_delegate_name(declaration))
}

fn named_symbol(namespace: &str, name: &str) -> TypeSymbol {
    let mut parts: Vec<Box<str>> = Vec::new();
    if !namespace.is_empty() {
        for part in namespace.split('.') {
            parts.push(part.into());
        }
    }
    parts.push(name.into());
    TypeSymbol::Named(parts.into_boxed_slice()).fold_builtin()
}

fn join_namespace(outer: &str, name: &QualifiedName) -> String {
    let mut joined = String::from(outer);
    for part in &name.parts {
        if !joined.is_empty() {
            joined.push('.');
        }
        joined.push_str(part);
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_binder::load_assembly;
    use lamella_syntax::parser::parse_compilation_unit;

    #[test]
    fn signature_variables_use_the_declaring_type_or_method_slot() {
        use lamella_binder::TypeParameterOwner;
        use lamella_metadata::tables::table;

        let mut tokens = Tokens::new();
        let type_parameter = TypeParameterOwner::Metadata {
            reference: 0,
            declaration: Token::new(table::TYPE_DEF, 3),
        }.parameter(1, "T");
        let method_parameter = TypeParameterOwner::Metadata {
            reference: 0,
            declaration: Token::new(table::METHOD_DEF, 3),
        }.parameter(2, "T");
        assert_eq!(type_sig(&tokens, &type_parameter).unwrap(), TypeSig::Var(1));
        assert_eq!(type_sig(&tokens, &method_parameter).unwrap(), TypeSig::MVar(2));
        assert!(mentions_type_parameter(&method_parameter.clone().into_array(1)));

        let var = Token::new(table::TYPE_SPEC, 1);
        let mvar = Token::new(table::TYPE_SPEC, 2);
        tokens.insert_var_spec(1, var);
        tokens.insert_mvar_spec(2, mvar);
        assert_eq!(tokens.type_parameter_spec(&type_parameter), Some(var));
        assert_eq!(tokens.type_parameter_spec(&method_parameter), Some(mvar));
        assert_eq!(crate::expr::ldelem_instruction(&type_parameter, &tokens).unwrap(),
            Instruction::new(Opcode::Ldelem, Operand::Token(var)));
        assert_eq!(crate::expr::stelem_instruction(&method_parameter, &tokens).unwrap(),
            Instruction::new(Opcode::Stelem, Operand::Token(mvar)));
    }

    #[test]
    fn extern_declaration_bodies_emit_metadata_without_managed_code() {
        for (member, name, flags) in [
            ("public extern C();", ".ctor", 0x1886),
            ("static extern C();", ".cctor", 0x1891),
            ("extern ~C();", "Finalize", 0x00c4),
            ("public static extern int operator +(C value);", "op_UnaryPlus", 0x0896),
            ("public static extern implicit operator int(C value);", "op_Implicit", 0x0896),
        ] {
            let source = alloc::format!("class C {{ {member} public static void After() {{ }} }}");
            let unit = parse_compilation_unit(&source).unit;
            let output = compile_unit(&unit, "extern.dll", "extern");
            let image = output.image.expect("extern declarations emit an image");
            let assembly = Assembly::read(&image).expect("read emitted image");
            let ty = assembly.find_type("", "C").expect("declaring type");
            let method = ty.methods().find(|method| method.name() == Some(name))
                .expect("the extern member keeps its method row");
            assert_eq!(method.rva(), 0, "{name} has no managed body");
            assert_eq!(method.flags(), flags, "{name} method flags");
            assert_eq!(method.impl_flags(), 0, "{name} retains managed IL implementation flags");
            assert_eq!(method.signature().unwrap().has_this, flags & 0x10 == 0);
            assert_eq!(ty.method_impls().count(), usize::from(name == "Finalize"));
            let after = ty.methods().find(|method| method.name() == Some("After"))
                .expect("the following member keeps its row");
            assert_ne!(after.rva(), 0);
        }
    }

    /// A static `extern` property's accessors are static methods, and their signatures have no
    /// HASTHIS (ECMA-335 II.23.2.1, MethodDefSig); an instance property's keep it.
    #[test]
    fn extern_property_accessors_are_static_when_the_property_is() {
        for (member, getter, setter, is_static) in [
            ("public static extern int P { get; set; }", "get_P", "set_P", true),
            ("public extern int Q { get; set; }", "get_Q", "set_Q", false),
        ] {
            let source = alloc::format!("class C {{ {member} }}");
            let unit = parse_compilation_unit(&source).unit;
            let output = compile_unit(&unit, "extern.dll", "extern");
            let image = output.image.expect("extern properties emit an image");
            let assembly = Assembly::read(&image).expect("read emitted image");
            let ty = assembly.find_type("", "C").expect("declaring type");
            for name in [getter, setter] {
                let method = ty.methods().find(|method| method.name() == Some(name))
                    .expect("the extern accessor keeps its method row");
                assert_eq!(method.flags() & 0x10 != 0, is_static, "{name}: the Static flag");
                assert_eq!(method.signature().unwrap().has_this, !is_static, "{name}: HASTHIS");
            }
        }
    }

    #[test]
    fn extern_declaration_bodies_preserve_attributes_and_out_parameters() {
        let source = "namespace System { public class Attribute { } } \
            class MarkAttribute : System.Attribute { } \
            class C { [Mark] public extern C(out int value); [Mark] static extern C(); \
            [Mark] extern ~C(); [Mark] public static extern int operator +(C value); \
            [Mark] public static extern implicit operator int(C value); \
            public static int After() { return 1; } }";
        let parsed = parse_compilation_unit(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let image = compile_unit(&parsed.unit, "extern.dll", "extern").image.expect("image");
        let assembly = Assembly::read(&image).expect("read image");
        let ty = assembly.find_type("", "C").unwrap();
        assert_eq!(ty.methods().count(), 6);
        for method in ty.methods().filter(|method| method.name() != Some("After")) {
            assert_eq!(method.rva(), 0, "{:?}", method.name());
            assert_eq!(method.custom_attributes().count(), 1, "{:?}", method.name());
        }
        let ctor = ty.methods().find(|method| method.name() == Some(".ctor")).unwrap();
        assert_eq!(ctor.params().count(), 1);
        assert_eq!(ctor.params().next().unwrap().flags(), 2);
        assert!(matches!(ctor.signature().unwrap().parameters.as_slice(),
            [lamella_metadata::SigType::ByRef(_)]));
        assert_eq!(ty.flags() & u32::from(TYPE_BEFORE_FIELD_INIT), 0);
    }

    /// An attribute is named where no diagnostic is reported, so the binder's refusal of a type
    /// spelled like a type parameter in scope must leave that name's resolution as it was:
    /// `[global::Foo]` inside `Mid<Foo>` is the global attribute class, as csc emits it.
    #[test]
    fn an_attribute_named_through_global_inside_a_same_named_type_parameter_is_emitted() {
        let source = "namespace System { public class Attribute { } } \
            class Foo : System.Attribute { } \
            class Mid<Foo> { [global::Foo] public void M() { } }";
        let parsed = parse_compilation_unit(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let image = compile_unit(&parsed.unit, "attribute.dll", "attribute").image.expect("image");
        let assembly = Assembly::read(&image).expect("read image");
        let ty = assembly.find_type("", "Mid`1").unwrap();
        let method = ty.methods().find(|method| method.name() == Some("M")).unwrap();
        assert_eq!(method.custom_attributes().count(), 1);
    }

    #[test]
    fn extern_declaration_bodies_keep_a_partial_static_constructor_in_its_owner() {
        let sources = [
            "partial class C { public static int Value = 1; public static void Before() { } }",
            "partial class C { static extern C(); public static void After() { } }",
        ];
        let output = compile_sources_with(
            &[(sources[0], "a.cs"), (sources[1], "b.cs")], "extern.dll", "extern", &[], false,
            LexOptions { version: LanguageVersion::CSharp2, ..LexOptions::default() },
        );
        let image = output.image.expect("partial image");
        let assembly = Assembly::read(&image).expect("read partial image");
        let ty = assembly.find_type("", "C").unwrap();
        let constructors: Vec<_> = ty.methods().filter(|m| m.name() == Some(".cctor")).collect();
        assert_eq!(constructors.len(), 1);
        assert_eq!(constructors[0].rva(), 0);
        assert_eq!(constructors[0].flags(), u32::from(CCTOR_FLAGS));
        assert!(ty.methods().filter(|m| matches!(m.name(), Some("Before" | "After"))).all(|m| m.rva() != 0));
        assert_eq!(ty.flags() & u32::from(TYPE_BEFORE_FIELD_INIT), 0);
    }

    #[test]
    fn each_partial_declaration_resolves_its_own_bases_and_signatures() {
        let sources = [
            "using A = global::T; using Base = IFirst; public interface IFirst { } public delegate void T(); \
             partial class Holder<T> : Base { public A F1; public event A E1; public A P1 { get { return F1; } } \
             public A M1(A value) { return value; } public Holder(A value) { } }",
            "using A = Other; using Base = ISecond; public interface ISecond { } public delegate void Other(); \
             partial class Holder<T> : Base { public A F2; public event A E2; public A P2 { get { return F2; } } \
             public A M2(A value) { return value; } public Holder(A value) { } }",
        ];
        for order in [sources, [sources[1], sources[0]]] {
            let units: Vec<_> = order.iter().map(|source| parse_compilation_unit(source).unit).collect();
            let model = reference_model(&units, &Model::new(), LanguageVersion::CSharp2);
            let info = model.get("", "Holder`1").unwrap();
            for (suffix, name, interface) in [("1", "T", "IFirst"), ("2", "Other", "ISecond")] {
                let ty = named_symbol("", name);
                assert!(info.bases.contains(&named_symbol("", interface)));
                assert_eq!(info.find_field(&format!("F{suffix}")).unwrap().ty, ty);
                assert_eq!(info.find_property(&format!("P{suffix}")).unwrap().ty, ty);
                assert_eq!(info.find_event(&format!("E{suffix}")).unwrap().ty, ty);
                let method_name = format!("M{suffix}");
                let method = info.methods_named(&method_name).next().unwrap();
                assert_eq!(method.return_type, ty);
                assert_eq!(method.parameters.as_slice(), core::slice::from_ref(&ty));
                assert!(info.constructors.iter().any(|c| c.parameters.as_slice() == core::slice::from_ref(&ty)));
            }
        }
    }

    #[test]
    fn inherited_nested_type_signatures_link_bases_across_files_before_members() {
        let sources = [
            "class Hidden { } namespace N { class Reader { \
             static Child.Inner Read() { return null; } } } \
             class Open : Vault { class Nest { static Hidden Read() { return null; } } }",
            "class Base { } namespace N { class Child : Base { } }",
            "namespace N { class Base { public class Inner { } } } \
             class Vault { protected class Hidden { } }",
        ];
        for reverse in [false, true] {
            let mut units: Vec<CompilationUnit> = sources.iter()
                .map(|source| parse_compilation_unit(source).unit).collect();
            if reverse {
                units.reverse();
            }
            let model = reference_model(&units, &Model::new(), LanguageVersion::CSharp1);
            for (namespace, name, expected) in [
                ("N", "Reader", "N.Base.Inner"),
                ("Open", "Nest", "Vault.Hidden"),
            ] {
                let info = model.get(namespace, name).expect("reader type");
                let method = info.methods.iter().find(|m| &*m.name == "Read").expect("reader method");
                assert_eq!(method.return_type.to_string(), expected, "reverse={reverse}");
            }
        }
    }

    /// A diagnostic in Lamella's namespace renders with Lamella's prefix, and a diagnostic in
    /// csc's renders with csc's -- from the same one renderer, which is the only way the two
    /// cannot drift apart.
    ///
    ///
    /// The location rides along in the same assertion rather than in a test of its own: these
    /// two are the pair that go missing together, because a caller that hard-codes the prefix is
    /// a caller formatting the code and message alone.
    #[test]
    fn a_rendered_diagnostic_carries_its_own_namespace_prefix_and_its_location() {
        let source = "class C
{
    void M() { }
}
";
        let start = source.find("void").expect("the fixture contains `void`") as u32;

        let lamella = Diagnostic {
            code: 1,
            namespace: CodeNamespace::Lam,
            severity: Severity::Error,
            message: String::from("this build cannot emit that construct"),
            span: Span::new(start, start + 4),
        };
        assert_eq!(
            lamella.render("App.cs", source),
            "App.cs(3,5): error LAM0001: this build cannot emit that construct"
        );

        let csc = Diagnostic {
            code: 246,
            namespace: CodeNamespace::Cs,
            severity: Severity::Error,
            message: String::from("the type or namespace name could not be found"),
            span: Span::new(start, start + 4),
        };
        assert_eq!(
            csc.render("App.cs", source),
            "App.cs(3,5): error CS0246: the type or namespace name could not be found"
        );
    }

    /// A warning renders `warning`, and a submission with no file of its own renders the location
    /// alone -- the form C# interactive uses.
    ///
    /// Both are here because both are shapes a caller would otherwise invent for itself: the
    /// severity word is a ternary, and a REPL has no path to put in front of the parenthesis.
    #[test]
    fn a_warning_and_a_pathless_submission_each_render_the_form_their_reader_expects() {
        let source = "int x = 1;
";
        let warning = Diagnostic {
            code: 168,
            namespace: CodeNamespace::Cs,
            severity: Severity::Warning,
            message: String::from("the variable is declared but never used"),
            span: Span::new(4, 5),
        };
        assert_eq!(
            warning.render("", source),
            "(1,5): warning CS0168: the variable is declared but never used"
        );
        assert_eq!(warning.severity_word(), "warning");
    }

    /// The location-free form still carries the namespace, because a caller that cannot supply
    /// the source text is exactly the caller most likely to have spelled `CS` itself.
    #[test]
    fn a_diagnostic_rendered_without_source_still_reports_its_own_namespace() {
        let diagnostic = Diagnostic {
            code: 1,
            namespace: CodeNamespace::Lam,
            severity: Severity::Error,
            message: String::from("this build cannot emit that construct"),
            span: Span::new(0, 1),
        };
        assert_eq!(
            diagnostic.render_without_source(),
            "error LAM0001: this build cannot emit that construct"
        );
    }

    /// The WRITER's nested `TypeRef` and the READER's nesting walk are one rule seen from two
    /// sides, and this is the only place both are in scope -- so it is the only place they can be
    /// shown to agree.
    ///
    /// **THE TWO HALVES ARE NOT THE SAME CODE AND ONE OF THEM IS REACHED BY NOTHING ELSE WE RUN.**
    /// `token_type_symbol` walks a `TypeDef`'s `NestedClass` row and a `TypeRef`'s
    /// `ResolutionScope` chain, and the whole `foreach`-over-`List<T>` population reaches only the
    /// first: a reference assembly names its OWN nested types by `TypeDef`. The `TypeRef` arm is
    /// what a nested type in a THIRD assembly takes -- including one we emitted ourselves -- and
    /// with it disabled every generics-parity row stays green. Round-tripping an image through
    /// both is what asks it a question it can get wrong.
    ///
    /// A flat control rides along: a top-level reference must still decode by its own namespace,
    /// so a walk that fired on everything would be caught here rather than by its absence.
    #[test]
    fn a_nested_type_ref_this_writer_emits_decodes_back_under_its_enclosing_type() {
        use lamella_pe::{ImageBuilder, TypeSig, method_signature};

        let mut image = ImageBuilder::new("test.dll", "test");
        image.set_type_assembly("N.Outer`1", "Other");
        image.set_type_assembly("N.Outer`1.Inner", "Other");
        image.set_type_enclosing("N.Outer`1.Inner", "N.Outer`1");
        let inner = image.type_ref("N.Outer`1", "Inner");
        let flat = image.type_ref("N", "Plain");

        let object = image.object_type();
        image.add_type("App", "Holder", object, 0x0000_0001);
        let signature = method_signature(
            false,
            &[TypeSig::Class(inner), TypeSig::Class(flat)],
            &TypeSig::Void,
        );
        image.add_method("M", &signature, &[0x2A], 0x0006 | 0x0010, 0x0000, &[]);
        let pe = image.finish(Token::new(0, 0), true);

        let assembly = lamella_metadata::Assembly::read(&pe).expect("valid assembly");
        let mut model = Model::new();
        lamella_binder::load_assembly(&mut model, &assembly, "");
        let holder = model.get("App", "Holder").expect("the emitted type");
        let method = holder
            .methods
            .iter()
            .find(|m| &*m.name == "M")
            .expect("the emitted method");

        assert_eq!(
            method.parameters[0],
            TypeSymbol::Named(["N".into(), "Outer`1".into(), "Inner".into()].into()),
            "a nested TypeRef is named by its enclosing type, not by its own empty namespace"
        );
        assert_eq!(
            method.parameters[1],
            TypeSymbol::Named(["N".into(), "Plain".into()].into()),
            "and a top-level TypeRef still reads its own namespace"
        );
    }

    /// A constructed generic type lowers to `GENERICINST` over its DEFINITION's token.
    ///
    /// **THE DEFINITION IS FOUND BY ITS ARITY-MANGLED NAME, AND THAT IS THE JOIN THIS TEST
    /// EXISTS FOR.** The token table is keyed by a type's `Display`; a generic definition is
    /// recorded as `` Box`1 `` (II.10.7.2) because that is the one spelling both a source-collected
    /// and a reference-read definition arrive with. A lowering that looked up the BARE `Box` finds
    /// nothing here -- and the negative row below is what says so, because a build where the table
    /// happened to hold both spellings would pass the positive case either way.
    #[test]
    fn a_constructed_generic_lowers_to_genericinst_over_the_mangled_definition() {
        let mangled = TypeSymbol::Named(["App".into(), "Box`1".into()].into());
        let mut tokens = Tokens::new();
        tokens.insert_type(&mangled, Token::new(0x02, 4));

        let boxed_int = TypeSymbol::Instantiation {
            definition: ["App".into(), "Box".into()].into(),
            arguments: [TypeSymbol::Special(SpecialType::Int32)].into(),
        };
        let sig = type_sig(&tokens, &boxed_int).expect("an instantiation lowers");
        match sig {
            TypeSig::GenericInst {
                definition,
                arguments,
            } => {
                assert_eq!(*definition, TypeSig::Class(Token::new(0x02, 4)));
                assert_eq!(arguments, vec![TypeSig::Int32]);
            }
            other => panic!("expected GENERICINST, got {other:?}"),
        }

        let nested = TypeSymbol::Instantiation {
            definition: ["App".into(), "Box".into()].into(),
            arguments: [boxed_int.clone()].into(),
        };
        match type_sig(&tokens, &nested).expect("a nested instantiation lowers") {
            TypeSig::GenericInst { arguments, .. } => {
                assert!(
                    matches!(arguments.as_slice(), [TypeSig::GenericInst { .. }]),
                    "the argument must itself be an instantiation: {arguments:?}"
                );
            }
            other => panic!("expected GENERICINST, got {other:?}"),
        }

        let wrong_arity = TypeSymbol::Instantiation {
            definition: ["App".into(), "Box".into()].into(),
            arguments: [
                TypeSymbol::Special(SpecialType::Int32),
                TypeSymbol::Special(SpecialType::Int32),
            ]
            .into(),
        };
        assert!(type_sig(&tokens, &wrong_arity).is_err(), "a wrong arity must not resolve");
    }

    #[test]
    fn pointer_typeof_operands_have_distinct_typespecs() {
        use lamella_metadata::SigType;
        let mut image = ImageBuilder::new("pointer-types.dll", "pointer-types");
        let mut tokens = Tokens::new();
        let pointer = |ty| TypeSymbol::Pointer(Box::new(ty));
        let int = TypeSymbol::Special(SpecialType::Int32);
        let cases = [
            (pointer(int.clone()), SigType::Pointer(Box::new(SigType::I4))),
            (pointer(pointer(int)), SigType::Pointer(Box::new(SigType::Pointer(Box::new(SigType::I4))))),
            (pointer(TypeSymbol::Special(SpecialType::Void)), SigType::Pointer(Box::new(SigType::Void))),
        ];
        let mut operands = Vec::new();
        for (ty, expected) in cases {
            mint_type_token(&mut image, &mut tokens, &ty);
            let token = tokens.instruction_type_token(&ty).expect("typeof pointer operand is minted");
            assert_eq!(token.table(), lamella_metadata::tables::table::TYPE_SPEC);
            assert!(operands.iter().all(|(previous, _)| *previous != token));
            mint_type_token(&mut image, &mut tokens, &ty);
            assert_eq!(tokens.instruction_type_token(&ty), Some(token));
            operands.push((token, expected));
        }
        let bytes = image.finish(Token(0), true);
        let assembly = Assembly::read(&bytes).unwrap();
        for (token, expected) in operands {
            assert_eq!(assembly.type_spec_signature(token), Some(expected));
        }
    }

    /// An instantiation gets a `TypeSpec` minted from its `GENERICINST` signature -- the token
    /// `ldelema`/`ldobj` need for a generic STRUCT array.
    ///
    /// **THE SEPARATION IS THE CLAIM, NOT THE MINTING.** A `TypeSpec` is keyed by its signature
    /// BYTES, so `Box<int>` and `Box<string>` must come back as DIFFERENT tokens. That is exactly
    /// what a Display-keyed or definition-folded scheme would get wrong, and getting it wrong is
    /// the cast hole: one token for two types means an `isinst` that answers for the wrong one and
    /// a static field that exists twice. A test that only checked "a token appeared" would pass
    /// against every broken version of this.
    ///
    /// **IT ASKS THROUGH `instruction_type_token`, AND THAT IS THE POINT RATHER THAN A DETAIL.**
    /// `type_token` is the DISPLAY-keyed map and an instantiation is deliberately absent from it:
    /// `Box<T>` written against a method's `T` and against its declaring type's `T` render the same
    /// string and are two rows. The row below asserts that absence, so a change that "fixed" a
    /// lookup by putting instantiations back under their display string fails here.
    #[test]
    fn each_instantiation_mints_its_own_typespec() {
        let mut image = ImageBuilder::new("test.dll", "test");
        let mut tokens = Tokens::new();
        let definition = TypeSymbol::Named(["App".into(), "Box`1".into()].into());
        let definition_token = image.type_ref("App", "Box`1");
        tokens.insert_type(&definition, definition_token);

        let of = |argument: TypeSymbol| TypeSymbol::Instantiation {
            definition: ["App".into(), "Box".into()].into(),
            arguments: [argument].into(),
        };
        let int = of(TypeSymbol::Special(SpecialType::Int32));
        let string = of(TypeSymbol::Special(SpecialType::String));

        mint_type_token(&mut image, &mut tokens, &int);
        mint_type_token(&mut image, &mut tokens, &string);

        let int_token = tokens
            .instruction_type_token(&int)
            .expect("Box<int> is minted");
        let string_token = tokens
            .instruction_type_token(&string)
            .expect("Box<string> is minted");
        assert_eq!(int_token.table(), lamella_metadata::tables::table::TYPE_SPEC);
        assert_eq!(string_token.table(), lamella_metadata::tables::table::TYPE_SPEC);
        assert_ne!(
            int_token, string_token,
            "two instantiations of one definition must not share a token"
        );
        assert_ne!(int_token, definition_token);
        assert_ne!(string_token, definition_token);

        assert!(
            tokens.type_token(&int).is_none(),
            "an instantiation's token belongs to the blob-keyed map alone"
        );

        mint_type_token(&mut image, &mut tokens, &int);
        assert_eq!(tokens.instruction_type_token(&int), Some(int_token));
    }

    #[test]
    fn same_named_class_and_type_and_method_parameters_have_distinct_type_specs() {
        use lamella_binder::TypeParameterOwner;

        let mut image = ImageBuilder::new("test.dll", "test");
        let mut tokens = Tokens::new();
        let definition = TypeSymbol::Named(["App".into(), "Box`1".into()].into());
        tokens.insert_type(&definition, image.type_ref("App", "Box`1"));
        let global = TypeSymbol::Named(["T".into()].into());
        let global_token = image.type_ref("", "T");
        tokens.insert_type(&global, global_token);
        let type_slot = TypeParameterOwner::SourceType("Holder`1".into()).parameter(0, "T");
        let method_slot = TypeParameterOwner::SourceMethod { unit: 0, start: 15 }.parameter(0, "T");
        let instances = [global.clone(), type_slot, method_slot].map(|argument| TypeSymbol::Instantiation {
            definition: ["App".into(), "Box".into()].into(),
            arguments: [argument].into(),
        });
        for instance in &instances {
            mint_type_token(&mut image, &mut tokens, instance);
        }
        let [class, var, mvar] = instances.map(|instance| tokens.instruction_type_token(&instance).unwrap());
        assert_ne!(class, var);
        assert_ne!(class, mvar);
        assert_ne!(var, mvar);
        assert_eq!(tokens.instruction_type_token(&global), Some(global_token));
    }

    /// **VALUE-NESS FOLLOWS THE DEFINITION, TOKENS DO NOT -- AND THE SECOND HALF IS WHY THIS
    /// TEST HAS A NEGATIVE ROW.** `Pair<int>` is a value type exactly when `` Pair`1 `` is one, so
    /// the PREDICATE resolves through the definition; but `Box<int>` and `Box<string>` are
    /// different types, so the TOKEN must not. A change that made `type_token` follow the
    /// definition too would pass every positive assertion here and fold two types onto one token --
    /// the cast hole `generics-identity-and-sharing` s2 names.
    #[test]
    fn value_ness_follows_the_definition_but_a_token_does_not() {
        let definition = TypeSymbol::Named(["App".into(), "Pair`1".into()].into());
        let mut tokens = Tokens::new();
        tokens.insert_type(&definition, Token::new(0x02, 9));
        tokens.insert_struct(&definition);

        let of = |argument: TypeSymbol| TypeSymbol::Instantiation {
            definition: ["App".into(), "Pair".into()].into(),
            arguments: [argument].into(),
        };
        let int = of(TypeSymbol::Special(SpecialType::Int32));
        let string = of(TypeSymbol::Special(SpecialType::String));

        assert!(tokens.is_struct(&int), "Pair<int> is a value type because Pair`1 is");
        assert!(tokens.is_struct(&string), "and so is Pair<string>");

        assert!(
            tokens.type_token(&int).is_none(),
            "an instantiation must not inherit its definition's token"
        );
        assert!(tokens.type_token(&string).is_none());

        let plain = TypeSymbol::Named(["App".into(), "Widget".into()].into());
        assert!(!tokens.is_struct(&plain), "an unrecorded plain type is not a struct");
        tokens.insert_struct(&plain);
        assert!(tokens.is_struct(&plain));
    }

    /// **A GENERIC METHOD ON A GENERIC *TYPE* HAS BOTH NUMBERING SPACES LIVE IN ONE SIGNATURE**,
    /// and this is the smallest program that does. csc's own bytes for `Echo` are
    /// `30 01 01 13 00 1e 00`: the GENERIC convention, `GenParamCount` 1, one parameter, a `!0`
    /// (VAR 0) return beside an `!!0` (MVAR 0) parameter.
    ///
    /// **THE SIGNATURE BYTES ARE THE ASSERTION, BECAUSE EVERY WRONG ANSWER DECODES CLEANLY.** A
    /// `TypeRef` parent naming `` Holder`1 `` loses the `<int>`; `!!0` written where `!0` was meant
    /// names a different type; and under a `Holder<int>` whose argument is `int`, a run cannot tell
    /// the two apart at all when only one of them appears. `0x13` and `0x1E` are one byte apart.
    #[test]
    fn a_generic_method_on_a_generic_type_declared_here_names_both_numbering_spaces() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Holder<TOuter> {
                     public TOuter Echo<TMethod>(TMethod m) { return default(TOuter); }
                 }
                 public class Program {
                     public static int Main() { return new Holder<int>().Echo<string>(\"x\"); }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let echo = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Holder`1"))
            .expect("Holder`1 is in the image")
            .methods()
            .find(|m| m.name() == Some("Echo"))
            .expect("Holder`1 declares Echo");
        assert_eq!(
            echo.signature_blob(),
            &[0x30, 0x01, 0x01, 0x13, 0x00, 0x1e, 0x00],
            "GENERIC | HAS_THIS, GenParamCount 1, 1 parameter, VAR 0 return, MVAR 0 parameter"
        );

        let members = member_refs_of(&assembly);
        let echo_ref = members
            .iter()
            .find(|(_, name, _)| name == "Echo")
            .expect("the call site mints a MemberRef for Echo");
        assert_eq!(
            echo_ref.0, TYPE_SPEC,
            "the parent is the instantiation's TypeSpec, so `<int>` is not lost: {members:?}"
        );
        assert_eq!(
            echo_ref.2,
            [0x30, 0x01, 0x01, 0x13, 0x00, 0x1e, 0x00],
            "II.23.2.1 wants the DEFINITION's signature -- `!0`, never the substituted int32"
        );
    }

    /// **FOUR INSTRUCTIONS NAME A CONSTRUCTED GENERIC TYPE, AND THEY ASK ONE QUESTION.**
    /// `newarr`, `castclass`, `isinst` and `ldtoken` all ask `instruction_type_token` for
    /// an operand. Let an instantiation reach that question through no arm and each
    /// refused with a message about its own opcode and the single missing case read as four
    /// unrelated unimplemented features.
    ///
    /// **THE TABLE IS THE INSTRUMENT, NOT ANY ROW OF IT.** A fix written at one opcode passes that
    /// opcode's row and leaves the others exactly as they were, which is the shape
    /// `a-rule-with-several-implementations-gains-a-new-case-in-none-of-them` records. Each row
    /// asserts the BLOB, because a `castclass` naming the DEFINITION accepts every instantiation --
    /// which decodes cleanly and answers wrongly.
    ///
    #[test]
    fn every_instruction_naming_a_constructed_generic_gets_its_typespec() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { public T Value; }
                 public class Program {
                     public static int Array<T>() { Box<T>[] a = new Box<T>[3]; a[0] = null; return 0; }
                     public static T Cast<T>(object o) { return ((Box<T>)o).Value; }
                     public static bool Test<T>(object o) { return o is Box<T>; }
                     public static int Main() { return 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let program = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Program"))
            .expect("Program is in the image");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");
        let wanted = lamella_metadata::SigType::GenericInst {
            definition: alloc::boxed::Box::new(lamella_metadata::SigType::Class(boxed.token())),
            arguments: alloc::vec![lamella_metadata::SigType::MVar(0)],
        };

        for (method_name, opcode) in [
            ("Array", lamella_cil::Opcode::Newarr),
            ("Cast", lamella_cil::Opcode::Castclass),
            ("Test", lamella_cil::Opcode::Isinst),
        ] {
            let operand = program
                .methods()
                .find(|m| m.name() == Some(method_name))
                .unwrap_or_else(|| panic!("Program declares {method_name}"))
                .body()
                .unwrap_or_else(|| panic!("{method_name} has a body"))
                .code
                .iter()
                .find_map(|instruction| match (instruction.opcode, &instruction.operand) {
                    (found, lamella_cil::Operand::Token(token)) if found == opcode => Some(*token),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{method_name} lowers through {opcode:?}"));
            assert_eq!(
                operand.table(),
                TYPE_SPEC,
                "{opcode:?} names a TypeSpec; a TypeRef here is the phantom `T` again"
            );
            assert_eq!(
                assembly.type_spec_signature(operand),
                Some(wanted.clone()),
                "{opcode:?} in {method_name} must name `Box<!!0>`, not the definition and not `Box<!0>`"
            );
        }

        let refs: Vec<String> = assembly
            .type_refs()
            .filter_map(|r| r.name())
            .map(|n| String::from(n.name))
            .collect();
        assert!(
            !refs.iter().any(|name| name == "T"),
            "no TypeRef is minted for the type parameter: {refs:?}"
        );
    }

    /// Compiles `source` to an image AS IF the generics gate were already lifted.
    ///
    /// **THIS DOES NOT SUBVERT THE EMIT-TRUST BARRIER, IT STATES ITS PRECONDITION.** The barrier
    /// exists so a half-built feature cannot reach emit, and `Feature::Generics` is exactly such a
    /// feature -- so a generic declaration draws `LAM0001` and `compile_source` returns no image.
    /// The assertion below is the substitute: **the unit is bound FOR REAL and every diagnostic it
    /// draws must be that one gate.** A generic declaration that also drew CS0246, or a cascade, or
    /// anything else fails here rather than being emitted -- which is more than a clean bind proves,
    /// because a clean bind cannot happen at all yet.
    ///
    fn param_rows_of(image: &[u8], name: &str) -> Vec<(u32, u32, Option<(u8, Vec<u8>)>)> {
        let assembly = lamella_metadata::Assembly::read(image).expect("the image parses");
        let method = assembly
            .type_defs()
            .flat_map(|t| t.methods().collect::<Vec<_>>())
            .find(|m| m.name() == Some(name))
            .expect("the method is in the image");
        method
            .params()
            .filter(|p| p.sequence() != 0)
            .map(|p| {
                let constant = p.constant().map(|c| (constant_tag(&c), constant_blob(&c)));
                (p.sequence(), p.flags(), constant)
            })
            .collect()
    }

    /// A `ConstantValue`'s element-type byte and little-endian blob, for the assertions below.
    /// Only the shapes those tests use; anything else is a test bug rather than a compiler one.
    fn constant_tag(value: &lamella_metadata::ConstantValue) -> u8 {
        match value {
            lamella_metadata::ConstantValue::U1(_) => 0x05,
            lamella_metadata::ConstantValue::I4(_) => 0x08,
            lamella_metadata::ConstantValue::R8(_) => 0x0d,
            lamella_metadata::ConstantValue::String(_) => 0x0e,
            lamella_metadata::ConstantValue::Null => 0x12,
            other => panic!("unexpected constant shape in this test: {other:?}"),
        }
    }

    fn constant_blob(value: &lamella_metadata::ConstantValue) -> Vec<u8> {
        match value {
            lamella_metadata::ConstantValue::U1(n) => alloc::vec![*n],
            lamella_metadata::ConstantValue::I4(n) => n.to_le_bytes().to_vec(),
            lamella_metadata::ConstantValue::R8(n) => n.to_le_bytes().to_vec(),
            lamella_metadata::ConstantValue::String(units) => {
                units.iter().flat_map(|u| u.to_le_bytes()).collect()
            }
            lamella_metadata::ConstantValue::Null => alloc::vec![0u8; 4],
            other => panic!("unexpected constant shape in this test: {other:?}"),
        }
    }

    /// Compiles `source` at C# 4 -- the rung an optional parameter needs -- and returns the image.
    /// The C# 2 helper beside this one cannot serve: the parser gates `= expr` below 4.
    fn image_of_csharp4_source(source: &str) -> Vec<u8> {
        let options = LexOptions {
            version: LanguageVersion::CSharp4,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(source, options);
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "the source must PARSE cleanly under C# 4: {:?}",
            parsed.diagnostics
        );
        let units = alloc::vec![parsed.unit];
        let references: Vec<Assembly> = Vec::new();
        let diagnostics = lamella_binder::bind_compilation_unit_with_dialect(
            &units[0],
            &references,
            false,
            LanguageVersion::CSharp4,
        );
        assert!(
            diagnostics.is_empty(),
            "the source must BIND cleanly at C# 4: {:?}",
            diagnostics.iter().map(|d| alloc::format!("{}", d.kind)).collect::<Vec<_>>()
        );
        let imported = load_references(&references, "test");
        let program = ValidatedProgram::from_clean_bind(
            &units,
            &references,
            &imported,
            LanguageVersion::CSharp4,
            Vec::new(),
            false,
        )
        .expect("the barrier is minted from the assertion above");
        let (image, _) = build_image(&program, "test.dll", "test", None, false, false, OutputKind::Inferred)
            .expect("an optional parameter emits");
        image
    }

    /// AN OPTIONAL PARAMETER IS `Optional|HasDefault` PLUS A `Constant` ROW -- `0x1010`, which is
    /// what csc writes for every default that IS a constant (measured over 34 forms in
    /// the optional-parameter parity harness).
    ///
    /// **RED-PROOF: drop `PARAM_HAS_DEFAULT` from `emit_declared_parameter_metadata` and the flag
    /// assertion fails; drop the `add_constant` call and the row assertion fails.** Before this
    /// landed the whole declaration was refused by the feature gate, so both read nothing at all.
    #[test]
    fn an_optional_parameter_carries_its_flags_and_its_constant_row() {
        let image = image_of_csharp4_source(
            "public class P { public void M(int a, int b = 7, string s = \"hi\") { } }",
        );
        let rows = param_rows_of(&image, "M");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].1, 0x0000, "a required parameter carries no bits");
        assert_eq!(rows[0].2, None);
        assert_eq!(rows[1].1, 0x1010, "Optional | HasDefault");
        assert_eq!(rows[1].2, Some((0x08, alloc::vec![7, 0, 0, 0])));
        assert_eq!(rows[2].1, 0x1010);
        assert_eq!(
            rows[2].2,
            Some((0x0e, alloc::vec![b'h', 0, b'i', 0])),
            "a Constant-table string is raw UTF-16, not a length-prefixed SerString"
        );
    }

    /// csc SPELLS FOUR DIFFERENT DEFAULTS AS A NULL REFERENCE, and the fourth is the one no
    /// reading of the standard predicts: `default(S)` on a STRUCT.
    ///
    #[test]
    fn every_shape_csc_spells_as_a_null_reference_is_spelled_that_way_here() {
        let image = image_of_csharp4_source(
            "public struct S { public int N; } \
             public class P { public void M(string a = null, string b = default(string), \
             S d = default(S)) { } }",
        );
        let rows = param_rows_of(&image, "M");
        assert_eq!(rows.len(), 3);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.1, 0x1010, "parameter {index}");
            assert_eq!(
                row.2,
                Some((0x12, alloc::vec![0u8; 4])),
                "parameter {index} must be a NullReference constant -- including the struct"
            );
        }
    }

    /// AN ENUM DEFAULT IS ITS UNDERLYING INTEGER'S CONSTANT, not the enum's -- and the value is the
    /// one the binder folded for the member, read back from the model.
    ///
    /// **RED-PROOF: read the default from `fold_parameter_default` instead of the member's model
    /// entry and the constant goes to `None` while the flags keep `Optional` -- exactly the
    /// half-emitted shape that would let a caller omit an argument this compiler cannot supply.**
    #[test]
    fn an_enum_member_default_folds_to_its_underlying_integer() {
        let image = image_of_csharp4_source(
            "public enum E { A, B, C } public class P { public void M(E e = E.C) { } }",
        );
        let rows = param_rows_of(&image, "M");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 0x1010);
        assert_eq!(rows[0].2, Some((0x08, alloc::vec![2, 0, 0, 0])));
    }

    /// AN ENUM DECLARED IN A NAMESPACE WRITES THE SAME ROW, and a byte-based one its own width.
    #[test]
    fn an_enum_default_declared_in_a_namespace_writes_its_constant_row() {
        let image = image_of_csharp4_source(
            "namespace N { public enum E { A, B, C } public enum Small : byte { X = 7 } \
             public class P { public void M(E e = E.C, Small s = Small.X) { } } }",
        );
        let rows = param_rows_of(&image, "M");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, 0x1010);
        assert_eq!(rows[0].2, Some((0x08, alloc::vec![2, 0, 0, 0])));
        assert_eq!(rows[1].1, 0x1010);
        assert_eq!(rows[1].2, Some((0x05, alloc::vec![7])));
    }

    /// A DEFAULT IS CONVERTED TO ITS PARAMETER'S TYPE BEFORE IT IS WRITTEN, as csc writes it:
    /// `double d = 1` is the R8 `1.0`, not the integer `1` -- which no R8 row can hold, so the row
    /// went missing and a consumer passed `0.0`.
    #[test]
    fn an_integer_default_for_a_double_writes_an_r8_row() {
        let image =
            image_of_csharp4_source("public class P { public void M(double d = 1) { } }");
        let rows = param_rows_of(&image, "M");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 0x1010);
        assert_eq!(rows[0].2, Some((0x0d, 1.0f64.to_le_bytes().to_vec())));
    }

    fn image_of_gated_source(source: &str) -> Vec<u8> {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(source, options);
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "the source must PARSE cleanly under C# 2: {:?}",
            parsed.diagnostics
        );
        let units = alloc::vec![parsed.unit];
        let references: Vec<Assembly> = Vec::new();
        for diagnostic in lamella_binder::bind_compilation_unit_with_dialect(
            &units[0],
            &references,
            false,
            LanguageVersion::CSharp2,
        ) {
            assert_eq!(
                diagnostic.code(),
                1,
                "the ONLY diagnostic may be the generics gate: {}",
                diagnostic.kind
            );
        }
        let imported = load_references(&references, "test");
        let program = ValidatedProgram::from_clean_bind(
            &units,
            &references,
            &imported,
            LanguageVersion::CSharp2,
            Vec::new(),
            false,
        )
        .expect("the barrier is minted from the assertion above, not from a bare `false`");
        let (image, _) = build_image(&program, "test.dll", "test", None, false, false, OutputKind::Inferred)
            .expect("a generic declaration emits");
        image
    }

    /// A property reached through TWO different instantiations names TWO different accessors.
    ///
    /// **THE ASSERTION IS THAT THE TOKENS DIFFER, AND NOTHING WEAKER WOULD HAVE CAUGHT THIS.**
    /// Emitting `callvirt` at the SAME open `get_Item` MethodDef for both compiles, runs, and
    /// returns `!0` unsubstituted from one shared method. Every
    /// "does it compile" row was green against that, which is why the queue recorded the case as
    /// "refused rather than named wrongly": the refusal path existed but was unreachable, because
    /// with the declaring type erased the token lookup SUCCEEDED against the definition.
    ///
    /// A single instantiation cannot see it either -- one call to one method looks correct however
    /// the token was chosen. Two are the instrument.
    #[test]
    fn a_property_on_two_instantiations_names_two_accessors() {
        let image = image_of_gated_source(
            "public class B<T> { private T f; \
             public T Item { get { return f; } set { f = value; } } }\n\
             public class C { public static void M(B<int> bi, B<string> bs) { \
             int x = bi.Item; bi.Item = x; string s = bs.Item; bs.Item = s; } }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let calls: alloc::vec::Vec<lamella_token::Token> = assembly
            .type_defs()
            .filter(|t| t.name().is_some_and(|n| n.name == "C"))
            .flat_map(|t| t.methods().collect::<alloc::vec::Vec<_>>())
            .filter_map(|m| m.body())
            .flat_map(|body| {
                body.code
                    .iter()
                    .filter_map(|instruction| match instruction.operand {
                        lamella_cil::Operand::Token(token) => Some(token),
                        _ => None,
                    })
                    .collect::<alloc::vec::Vec<_>>()
            })
            .collect();
        let member_refs: alloc::collections::BTreeSet<u32> =
            calls.iter().filter(|t| t.table() == 0x0A).map(|t| t.row()).collect();
        assert!(
            member_refs.len() >= 4,
            "each instantiation's getter and setter needs its OWN MemberRef; got {member_refs:?} \
             from {calls:?}"
        );
        assert!(
            !calls.iter().any(|t| t.table() == 0x06),
            "no accessor may be called at the definition's own MethodDef -- that is the erased \
             form, identical for every instantiation: {calls:?}"
        );
    }

    /// Compiles `source` under C# 2 with no references and returns the image, like
    /// [`image_of_gated_source`] -- but named, so a reference's `[assembly: InternalsVisibleTo]`
    /// has something to match and a consumer can be compiled twice under two different names.
    fn named_image_of(assembly_name: &str, source: &str) -> Vec<u8> {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(source, options);
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "the source must PARSE cleanly under C# 2: {:?}",
            parsed.diagnostics
        );
        let compiled = crate::compile_unit_with_references(
            &parsed.unit,
            &alloc::format!("{assembly_name}.dll"),
            assembly_name,
            &[],
        );
        assert!(
            !compiled.diagnostics.iter().any(Diagnostic::is_error),
            "the library must COMPILE: {:?}",
            compiled.diagnostics
        );
        compiled.image.expect("a clean bind emits an image")
    }

    #[test]
    fn inherited_nonvirtual_member_gets_interface_forwarder() {
        let image = named_image_of("Forwarders", r#"
            public interface IRead { int Read(); }
            public class Root : IRead { public int Read() { return 439; } }
            public class Middle : Root { public new int Read() { return 443; } }
            public class Branch : Middle, IRead { }
            public class Hidden : Middle { }
            public class Own : Root, IRead { public new int Read() { return 447; } }
            public class Explicit : IRead {
                int IRead.Read() { return 449; }
                public int Read() { return 457; }
            }
            public class RelistedExplicit : Explicit, IRead { }
        "#);
        let assembly = Assembly::read(&image).expect("forwarding library");
        let find = |name: &str| assembly.type_defs()
            .find(|ty| ty.name().is_some_and(|ty| ty.name == name)).expect("declared type");
        let branch = find("Branch");
        let overrides: Vec<_> = branch.method_impls().collect();
        assert_eq!(overrides.len(), 1, "re-listing must map the inherited nonvirtual method");
        let (body, declaration) = overrides[0];
        let body = assembly.method(body.row()).expect("forwarder body");
        assert_eq!(body.flags() as u16 & (7 | METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL),
            METHOD_PRIVATE | METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL);
        assert_eq!(assembly.method_def_owner(declaration).unwrap().name().unwrap().name, "IRead");
        let code = body.body().expect("forwarder IL").code;
        assert_eq!(code.iter().map(|instruction| instruction.opcode).collect::<Vec<_>>(),
            alloc::vec![Opcode::Ldarg0, Opcode::Call, Opcode::Ret]);
        let lamella_cil::Operand::Token(target) = code[1].operand else { panic!("call target") };
        assert_eq!(assembly.method_def_owner(target).unwrap().name().unwrap().name, "Middle");
        for name in ["Hidden", "Own", "RelistedExplicit"] {
            assert_eq!(find(name).method_impls().count(), 0, "{name} needs no forwarder");
        }
    }

    #[test]
    fn inherited_interface_forwarders_preserve_signatures_and_partial_member_rows() {
        use lamella_metadata::signature::SigType;
        let image = named_image_of("ForwardingSignatures", r#"
            public interface IAccess {
                int Change(ref int value, out long copy);
                int Value { get; set; }
                int this[int index] { get; }
            }
            public class Parent {
                public int Change(ref int value, out long copy) { copy = value; return value; }
                public int Value { get { return 461; } set { } }
                public int this[int index] { get { return index; } }
            }
            public partial class Child : Parent, IAccess { }
            public partial class Child { public int Own() { return 463; } }
            public class After { public int Last() { return 467; } }
        "#);
        let assembly = Assembly::read(&image).expect("forwarding signatures");
        let child = assembly.find_type("", "Child").unwrap();
        let overrides: Vec<_> = child.method_impls().collect();
        assert_eq!(overrides.len(), 4, "method, property accessors, and indexer");
        for (body, declaration) in overrides {
            let body = assembly.method(body.row()).unwrap();
            let declaration = assembly.method(declaration.row()).unwrap();
            let signature = body.signature().unwrap();
            assert_eq!(signature, declaration.signature().unwrap());
            assert_ne!(body.flags() as u16 & METHOD_HIDEBYSIG, 0);
            if declaration.name() == Some("Change") {
                assert_eq!(signature.parameters, alloc::vec![
                    SigType::ByRef(Box::new(SigType::I4)),
                    SigType::ByRef(Box::new(SigType::I8)),
                ]);
            }
            let code = body.body().unwrap().code;
            assert_eq!(code.len(), signature.parameters.len() + 3);
            assert_eq!(code[0].opcode, Opcode::Ldarg0);
            for (index, instruction) in code[1..=signature.parameters.len()].iter().enumerate() {
                assert_eq!(instruction.opcode, Opcode::Ldarg);
                assert_eq!(instruction.operand, Operand::Variable((index + 1) as u16));
            }
            let call = &code[code.len() - 2];
            assert_eq!(call.opcode, Opcode::Call);
            let Operand::Token(target) = call.operand else { panic!("forwarding target") };
            assert_eq!(assembly.method_def_owner(target).unwrap().name().unwrap().name, "Parent");
            assert_eq!(assembly.method(target.row()).unwrap().signature().unwrap(), signature);
            assert_eq!(code.last().unwrap().opcode, Opcode::Ret);
        }
        assert!(child.methods().any(|method| method.name() == Some("Own")));
        assert!(assembly.find_type("", "After").unwrap().methods()
            .any(|method| method.name() == Some("Last")));
    }

    #[test]
    fn inherited_interface_forwarder_can_call_a_referenced_base() {
        let library = named_image_of("BaseLibrary", r#"
            namespace Library {
                public interface IRead { int Read(int value); }
                public class Parent { public int Read(int value) { return value; } }
            }
        "#);
        let parsed = parse_compilation_unit_with(
            "public class Child : Library.Parent, Library.IRead { }",
            LexOptions { version: LanguageVersion::CSharp2, ..LexOptions::default() },
        );
        assert!(parsed.diagnostics.iter().all(|diagnostic| diagnostic.severity() != Severity::Error));
        let references = [Assembly::read(&library).unwrap()];
        let compiled = crate::compile_unit_with_references(
            &parsed.unit, "Consumer.dll", "Consumer", &references,
        );
        assert!(!compiled.diagnostics.iter().any(Diagnostic::is_error), "{:?}", compiled.diagnostics);
        let image = compiled.image.expect("the consumer emits");
        let assembly = Assembly::read(&image).unwrap();
        let child = assembly.find_type("", "Child").unwrap();
        let overrides: Vec<_> = child.method_impls().collect();
        assert_eq!(overrides.len(), 1);
        let (body, declaration) = overrides[0];
        let declaration = assembly.member_ref(declaration.row()).unwrap();
        assert_eq!(assembly.type_ref(declaration.parent().row()).unwrap().name().unwrap().name, "IRead");
        let body = assembly.method(body.row()).unwrap();
        assert_eq!(body.signature().unwrap(), declaration.method_signature().unwrap());
        let code = body.body().unwrap().code;
        let Operand::Token(target) = code[2].operand else { panic!("external call") };
        assert_eq!(target.table(), 0x0a);
        let member = assembly.member_ref(target.row()).unwrap();
        assert_eq!(member.name(), Some("Read"));
        assert_eq!(assembly.type_ref(member.parent().row()).unwrap().name().unwrap().name, "Parent");
        assert_eq!(member.method_signature().unwrap(), body.signature().unwrap());
    }

    /// The diagnostic codes a consumer named `assembly_name` gets for `source` against `library`.
    fn consumer_codes(assembly_name: &str, library: &[u8], source: &str) -> Vec<u16> {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(source, options);
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "the consumer must PARSE cleanly: {:?}",
            parsed.diagnostics
        );
        let references = alloc::vec![Assembly::read(library).expect("the library parses")];
        let compiled = crate::compile_unit_with_references(
            &parsed.unit,
            &alloc::format!("{assembly_name}.dll"),
            assembly_name,
            &references,
        );
        compiled
            .diagnostics
            .iter()
            .filter(|d| d.is_error())
            .map(|d| d.code)
            .collect()
    }

    /// **A REFERENCED ASSEMBLY'S `internal` MEMBERS ARE NOT IMPORTED, SO NAMING ONE IS AN ABSENCE
    /// RATHER THAN A PROTECTION LEVEL.** csc reads a reference at `MetadataImportOptions.Public`
    /// -- public, `protected` and `protected internal` only -- so a cross-assembly `internal`
    /// constructor is `CS1729` (*no constructor takes 1 arguments*) and a cross-assembly `internal`
    /// method is `CS1061`, both measured. lcsc imported them and reported `CS0122` instead, which
    /// is the right family and the wrong sentence; and because nothing then STOPPED the call, an
    /// `internal` constructor reached across an assembly boundary compiled clean.
    ///
    #[test]
    fn a_reference_s_internal_members_are_not_imported() {
        let library = named_image_of(
            "Lib",
            "namespace Lib {
                 public class Result {
                     internal Result(int n) { }
                     internal int Peek() { return 0; }
                     public int Open() { return 1; }
                 }
             }\n",
        );
        assert_eq!(
            consumer_codes(
                "Consumer",
                &library,
                "namespace App { class P { static void M() { object o = new Lib.Result(1); } } }\n",
            ),
            alloc::vec![1729],
            "an internal constructor of another assembly does not exist here"
        );
        assert_eq!(
            consumer_codes(
                "Consumer",
                &library,
                "namespace App { class P { static void M() { Lib.Result r = null; r.Peek(); } } }\n",
            ),
            alloc::vec![1061],
            "and neither does an internal method"
        );
        assert!(
            consumer_codes(
                "Consumer",
                &library,
                "namespace App { class P { static void M() { Lib.Result r = null; r.Open(); } } }\n",
            )
            .is_empty(),
            "THE CONTROL: the public member on the SAME type still binds, so this is a filter and \
             not a blanket refusal"
        );
    }

    /// **A VIRTUAL METHOD IS IMPORTED WHATEVER ITS ACCESS, AND THIS ROW IS ABOUT THE CONTRACT A
    /// DERIVED TYPE INHERITS RATHER THAN ABOUT WHAT THIS ONE MAY CALL.** An `internal abstract`
    /// member is exactly what a derived class in ANOTHER assembly cannot supply, so a filter that
    /// drops it makes `class D : ImportedBase { }` compile where csc reports `CS0534` -- a contract
    /// that does not fail but silently vanishes. Not reachable from the `internal`-member test
    /// above, which asks what a CALL sees; found by a hand-written control after it was green.
    #[test]
    fn an_internal_abstract_member_of_a_reference_is_still_owed_by_a_derived_class() {
        let library = named_image_of(
            "Lib",
            "namespace Lib {
                 public abstract class Owed { public abstract int Pub(); internal abstract int Hidden(); }
             }\n",
        );
        assert_eq!(
            consumer_codes(
                "Consumer",
                &library,
                "namespace App { class D : Lib.Owed { public override int Pub() { return 1; } } }\n",
            ),
            alloc::vec![534],
            "an internal abstract member is owed -- and cannot be supplied from another assembly"
        );
        assert!(
            consumer_codes(
                "Consumer",
                &library,
                "namespace App { abstract class D : Lib.Owed { public override int Pub() { return 1; } } }\n",
            )
            .is_empty(),
            "THE CONTROL: an ABSTRACT derived class owes nothing, so this is the inherited-contract \
             rule and not a blanket refusal to derive"
        );
    }

    /// **AND AN `[assembly: InternalsVisibleTo]` NAMING THE COMPILATION PUTS THEM BACK.** The grant
    /// is keyed on the ASSEMBLY NAME, not on the file: the identical consumer source compiled under
    /// a different `/out` name is refused again, which is the control that separates "the friend
    /// declaration was read" from "the filter stopped running".
    ///
    /// The attribute is declared in the library's own source rather than taken from a corlib
    /// fixture, so the test states its whole world and cannot be moved by a corlib rebuild.
    #[test]
    fn a_friend_declaration_restores_a_reference_s_internal_members_by_name() {
        let library = named_image_of(
            "Lib",
            "[assembly: System.Runtime.CompilerServices.InternalsVisibleTo(\"Friend\")]
             namespace System { public class Attribute { } }
             namespace System.Runtime.CompilerServices {
                 public sealed class InternalsVisibleToAttribute : System.Attribute {
                     public InternalsVisibleToAttribute(string assemblyName) { }
                 }
             }
             namespace Lib { public class Result { internal Result(int n) { } } }\n",
        );
        let use_it =
            "namespace App { class P { static void M() { object o = new Lib.Result(1); } } }\n";
        assert!(
            consumer_codes("Friend", &library, use_it).is_empty(),
            "the assembly the declaration NAMES reaches the internal constructor"
        );
        assert_eq!(
            consumer_codes("Stranger", &library, use_it),
            alloc::vec![1729],
            "and any other assembly does not -- the grant is a name, not a switch"
        );
    }

    /// **A MEMBER BESIDE AN EXPLICIT IMPLEMENTATION IMPLEMENTS NOTHING, AND WAS GIVEN THE
    /// INTERFACE'S SLOT ANYWAY.** 13.4.4 looks for an explicit implementation FIRST and only then
    /// for a public member, so when `int ILeft.Value()` is present the plain `public int Value()`
    /// beside it implements no interface member at all -- csc gives it no `virtual`, `newslot` or
    /// `final`, and this compiler gave it all three.
    ///
    ///
    /// The two controls are most of the value. `Plain` implements the same interface IMPLICITLY and
    /// its members MUST keep the sealed-virtual slot; `Lonely` implements nothing and must have
    /// none.
    #[test]
    fn a_member_beside_an_explicit_implementation_takes_no_interface_slot() {
        let image = named_image_of(
            "Ax",
            "namespace Ax {
                 public delegate void Handler();
                 public interface ILeft { int Value(); int Prop { get; } event Handler E; }
                 public interface IRight { int Value(); }
                 public class Both : ILeft, IRight {
                     int ILeft.Value() { return 0; }
                     int IRight.Value() { return 0; }
                     int ILeft.Prop { get { return 0; } }
                     event Handler ILeft.E { add { } remove { } }
                     public int Value() { return 0; }
                     public int Prop { get { return 0; } }
                     public event Handler E;
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public class Plain : ILeft {
                     public int Value() { return 0; }
                     public int Prop { get { return 0; } }
                     public event Handler E;
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public class Lonely {
                     public int Value() { return 0; }
                     public int Prop { get { return 0; } }
                     public event Handler E;
                     public void Poke() { if (E != null) { E(); } }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let mut slots = alloc::collections::BTreeMap::new();
        for ty in assembly.type_defs() {
            let Some(name) = ty.name().map(|n| n.name) else { continue };
            for method in ty.methods() {
                let Some(member) = method.name() else { continue };
                let slot = method.flags() as u16
                    & (METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL | METHOD_ABSTRACT);
                slots.insert(alloc::format!("{name}::{member}"), slot);
            }
        }
        let sealed_virtual = METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL;

        for member in ["ILeft.Value", "IRight.Value", "ILeft.get_Prop", "ILeft.add_E", "ILeft.remove_E"] {
            assert_eq!(
                slots[&alloc::format!("Both::{member}")],
                sealed_virtual,
                "{member} is the explicit implementation and holds the slot"
            );
        }
        for member in ["Value", "get_Prop", "add_E", "remove_E"] {
            assert_eq!(
                slots[&alloc::format!("Both::{member}")],
                0,
                "Both::{member} sits beside an explicit implementation and implements nothing"
            );
        }

        for member in ["Value", "get_Prop", "add_E", "remove_E"] {
            assert_eq!(
                slots[&alloc::format!("Plain::{member}")],
                sealed_virtual,
                "Plain::{member} implements ILeft implicitly and MUST keep the slot"
            );
        }
        for member in ["Value", "get_Prop", "add_E", "remove_E", "Poke"] {
            assert_eq!(
                slots[&alloc::format!("Lonely::{member}")],
                0,
                "Lonely implements nothing"
            );
        }
        assert_eq!(slots["Both::Poke"], 0, "an ordinary method is never virtual");
    }

    /// **A TYPE'S VISIBILITY AND ITS NESTING FOLLOW ITS DECLARATION, AT EVERY TYPE KIND.** The rule
    /// is one statement, because a per-kind copy that writes a literal `Public` bit ships an
    /// `internal` interface, delegate or enum as PUBLIC surface -- the declared boundary of the
    /// assembly, visible to every consumer, with nothing anywhere saying so.
    ///
    ///
    #[test]
    fn a_type_s_visibility_and_nesting_follow_its_declaration_at_every_type_kind() {
        let image = named_image_of(
            "Lib",
            "namespace Lib {
                 public class Open { }
                 internal class Hidden { }
                 public interface IShown { void M(); }
                 internal interface IHidden { void M(); }
                 public delegate void ShownHandler();
                 internal delegate void HiddenHandler();
                 public enum ShownChoice { First }
                 internal enum HiddenChoice { First }
                 public class Outer {
                     public class Shown { }
                     private class Buried { }
                     internal interface INested { void M(); }
                     private delegate void NestedHandler();
                     protected internal enum NestedChoice { First }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let mut seen = alloc::collections::BTreeMap::new();
        for ty in assembly.type_defs() {
            let Some(name) = ty.name() else { continue };
            if name.name == "<Module>" {
                continue;
            }
            let nested = ty.enclosing_type().is_some();
            seen.insert(
                alloc::string::String::from(name.name),
                (
                    alloc::string::String::from(name.namespace),
                    ty.flags() & 0x0000_0007,
                    nested,
                ),
            );
        }
        let top = |ns: &str, visibility: u32| {
            (alloc::string::String::from(ns), visibility, false)
        };
        let nested = |visibility: u32| (alloc::string::String::new(), visibility, true);

        assert_eq!(seen["Open"], top("Lib", 0x01), "a public class");
        assert_eq!(seen["Hidden"], top("Lib", 0x00), "an internal class");
        assert_eq!(seen["IShown"], top("Lib", 0x01), "a public interface");
        assert_eq!(seen["IHidden"], top("Lib", 0x00), "an INTERNAL INTERFACE, which shipped public");
        assert_eq!(seen["ShownHandler"], top("Lib", 0x01), "a public delegate");
        assert_eq!(seen["HiddenHandler"], top("Lib", 0x00), "an INTERNAL DELEGATE, which shipped public");
        assert_eq!(seen["ShownChoice"], top("Lib", 0x01), "a public enum");
        assert_eq!(seen["HiddenChoice"], top("Lib", 0x00), "an INTERNAL ENUM, which shipped public");

        assert_eq!(seen["Shown"], nested(0x02), "NestedPublic");
        assert_eq!(seen["Buried"], nested(0x03), "NestedPrivate");
        assert_eq!(
            seen["INested"],
            nested(0x05),
            "a nested internal interface is NestedAssembly -- it was a top-level type named `Lib.Outer`"
        );
        assert_eq!(
            seen["NestedHandler"],
            nested(0x03),
            "a nested private delegate is NestedPrivate -- it was a top-level type too"
        );
        assert_eq!(
            seen["NestedChoice"],
            nested(0x07),
            "a nested protected-internal enum is NestedFamORAssem, not NestedPublic"
        );
    }

    /// **AN EVENT'S ACCESSORS CARRY THE VTABLE SLOT ITS MODIFIERS ASK FOR, AND AN `abstract` ONE
    /// IS BODYLESS.** The slot rule (II.23.1.10) has one statement per member kind in this
    /// compiler, and an event form naming none of them ships a `virtual` or `abstract` event as a
    /// plain non-virtual one -- so the contract DISAPPEARS from the metadata instead of failing: `class C : Abs { }` against such a library compiles here, compiles under csc,
    /// links under NativeAOT and runs, with nothing anywhere saying the event can never be raised.
    ///
    /// The three assertions are three different failure modes, and only the first is visible to a
    /// diagnostic: the flags are what a consumer binds against, the missing backing field is what
    /// `event_has_backing_field` decides in two places at once, and RVA 0 is a CLI validity rule
    /// the runtime enforces at type load (`TypeLoadException: Abstract method with non-zero RVA`)
    /// from an image ilverify passes and a bit-for-bit flag comparison calls clean.
    #[test]
    fn an_event_s_accessors_carry_the_vtable_slot_its_modifiers_ask_for() {
        let image = named_image_of(
            "Lib",
            "namespace Lib {
                 public delegate void H();
                 public abstract class Abs {
                     public abstract event H AbsE;
                     public virtual event H VirtE;
                     public event H PlainE;
                     public virtual event H CustomE { add { } remove { } }
                 }
                 public class Mid : Abs {
                     public override event H AbsE;
                     public sealed override event H VirtE;
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let mut flags = alloc::collections::BTreeMap::new();
        let mut rvas = alloc::collections::BTreeMap::new();
        let mut fields = alloc::vec::Vec::new();
        for ty in assembly.type_defs() {
            let Some(type_name) = ty.name().map(|n| n.name) else { continue };
            for method in ty.methods() {
                let Some(name) = method.name() else { continue };
                flags.insert(alloc::format!("{type_name}::{name}"), method.flags() as u16);
                rvas.insert(alloc::format!("{type_name}::{name}"), method.rva());
            }
            for field in ty.fields() {
                if let Some(name) = field.name() {
                    fields.push(alloc::format!("{type_name}::{name}"));
                }
            }
        }
        let slot = |key: &str| flags[key] & (METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_ABSTRACT | METHOD_FINAL);

        assert_eq!(
            slot("Abs::add_AbsE"),
            METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_ABSTRACT,
            "an abstract event's accessors are abstract virtual newslot"
        );
        assert_eq!(
            slot("Abs::add_VirtE"),
            METHOD_VIRTUAL | METHOD_NEWSLOT,
            "a virtual field-like event's accessors open a slot"
        );
        assert_eq!(
            slot("Abs::add_CustomE"),
            METHOD_VIRTUAL | METHOD_NEWSLOT,
            "and so do a virtual custom-accessor event's"
        );
        assert_eq!(slot("Abs::add_PlainE"), 0, "a plain event has no slot");
        assert_eq!(
            slot("Mid::add_AbsE"),
            METHOD_VIRTUAL,
            "an override reuses the inherited slot rather than opening one"
        );
        assert_eq!(
            slot("Mid::add_VirtE"),
            METHOD_VIRTUAL | METHOD_FINAL,
            "and `sealed override` closes it -- the case NO member kind handled"
        );

        assert_eq!(rvas["Abs::add_AbsE"], 0, "an abstract accessor has no body");
        assert_eq!(rvas["Abs::remove_AbsE"], 0, "both of them");
        assert!(
            rvas["Abs::add_VirtE"] != 0,
            "a virtual one still has the synthesized combine body"
        );
        assert!(
            !fields.contains(&alloc::string::String::from("Abs::AbsE")),
            "an abstract event declares a contract, not a backing field"
        );
        assert!(
            fields.contains(&alloc::string::String::from("Abs::VirtE")),
            "a virtual one still has its backing field"
        );
    }

    /// **A MEMBER THAT IMPLEMENTS AN INTERFACE MEMBER TAKES ITS SLOT FROM ITS OWN MODIFIERS FIRST,
    /// AND FROM THE INTERFACE ONLY WHEN IT HAS NONE -- AT EVERY MEMBER KIND.** A plain or `new`
    /// member becomes a sealed virtual (`virtual final newslot`) so the runtime can bind the
    /// interface's slot to it (20.4.4); a `virtual`, `abstract`, `override` or `sealed override`
    /// one keeps exactly the slot those modifiers ask for, and implementing the interface adds
    /// nothing to it.
    ///
    /// Each wrong answer here is a different failure. With no slot at all, the runtime refuses
    /// the type: `TypeLoadException: Method 'add_F' ... does not have an implementation`. An
    /// `override` given `newslot` does not override, so a call through the base class runs the
    /// base's member instead, silently. A `virtual` member given `final` refuses every derived
    /// override at type load, and an `abstract` event given the interface's bits in place of its
    /// own is a bodyless method without `Abstract`, which the runtime also refuses.
    ///
    /// An accessor the interface does not declare implements nothing, so it takes no slot and
    /// keeps its own accessibility: a `private set` beside an interface's get-only property is
    /// private.
    ///
    #[test]
    fn an_implementing_member_takes_its_slot_from_its_own_modifiers_before_the_interface() {
        let image = named_image_of(
            "Lib",
            "namespace Lib {
                 public delegate void H();
                 public interface IAll {
                     int M(); int P { get; } int Q { get; set; } int this[int i] { get; }
                     event H E; event H F;
                 }
                 public class Base {
                     public virtual int M() { return 0; }
                     public virtual int P { get { return 0; } }
                     public virtual int Q { get { return 0; } set { } }
                     public virtual int this[int i] { get { return 0; } }
                     public virtual event H E;
                     public virtual event H F { add { } remove { } }
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public class PlainBase {
                     public int M() { return 0; }
                     public int P { get { return 0; } }
                     public int Q { get { return 0; } set { } }
                     public int this[int i] { get { return 0; } }
                     public event H E;
                     public event H F { add { } remove { } }
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public class Plain : IAll {
                     public int M() { return 1; }
                     public int P { get { return 1; } }
                     public int Q { get { return 1; } set { } }
                     public int this[int i] { get { return 1; } }
                     public event H E;
                     public event H F { add { } remove { } }
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public class Virt : IAll {
                     public virtual int M() { return 1; }
                     public virtual int P { get { return 1; } }
                     public virtual int Q { get { return 1; } set { } }
                     public virtual int this[int i] { get { return 1; } }
                     public virtual event H E;
                     public virtual event H F { add { } remove { } }
                     public void Poke() { if (E != null) { E(); } }
                 }
                 public abstract class Abst : IAll {
                     public abstract int M();
                     public abstract int P { get; }
                     public abstract int Q { get; set; }
                     public abstract int this[int i] { get; }
                     public abstract event H E;
                     public abstract event H F;
                 }
                 public class Over : Base, IAll {
                     public override int M() { return 1; }
                     public override int P { get { return 1; } }
                     public override int Q { get { return 1; } set { } }
                     public override int this[int i] { get { return 1; } }
                     public override event H E;
                     public override event H F { add { } remove { } }
                     public void Fire() { if (E != null) { E(); } }
                 }
                 public class Closed : Base, IAll {
                     public sealed override int M() { return 1; }
                     public sealed override int P { get { return 1; } }
                     public sealed override int Q { get { return 1; } set { } }
                     public sealed override int this[int i] { get { return 1; } }
                     public sealed override event H E;
                     public sealed override event H F { add { } remove { } }
                     public void Fire() { if (E != null) { E(); } }
                 }
                 public class Hiding : PlainBase, IAll {
                     public new int M() { return 1; }
                     public new int P { get { return 1; } }
                     public new int Q { get { return 1; } set { } }
                     public new int this[int i] { get { return 1; } }
                     public new event H E;
                     public new event H F { add { } remove { } }
                     public void Fire() { if (E != null) { E(); } }
                 }
                 public interface IGet { int R { get; } }
                 public class Extra : IGet { public int R { get { return 0; } set { } } }
                 public class Narrow : IGet { public int R { get { return 0; } private set { } } }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let mut flags = alloc::collections::BTreeMap::new();
        for ty in assembly.type_defs() {
            let Some(type_name) = ty.name().map(|n| n.name) else { continue };
            for method in ty.methods() {
                let Some(name) = method.name() else { continue };
                flags.insert(alloc::format!("{type_name}::{name}"), method.flags() as u16);
            }
        }
        let slot_bits = METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL | METHOD_ABSTRACT;
        let accessors = [
            "M", "get_P", "get_Q", "set_Q", "get_Item", "add_E", "remove_E", "add_F", "remove_F",
        ];
        let expected = [
            ("Plain", METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL),
            ("Hiding", METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL),
            ("Virt", METHOD_VIRTUAL | METHOD_NEWSLOT),
            ("Abst", METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_ABSTRACT),
            ("Over", METHOD_VIRTUAL),
            ("Closed", METHOD_VIRTUAL | METHOD_FINAL),
        ];
        let mut wrong = alloc::vec::Vec::new();
        for (class, want) in expected {
            for accessor in accessors {
                let key = alloc::format!("{class}::{accessor}");
                let got = flags[&key];
                if got & slot_bits != want {
                    wrong.push(alloc::format!(
                        "{key}: slot {:#06x}, csc {want:#06x}",
                        got & slot_bits
                    ));
                }
                if got & 0x0007 != 0x0006 {
                    wrong.push(alloc::format!("{key}: access {:#x}, csc public", got & 0x0007));
                }
            }
        }
        for (key, access) in [("Extra::set_R", 0x0006), ("Narrow::set_R", 0x0001)] {
            let got = flags[key];
            if got & slot_bits != 0 || got & 0x0007 != access {
                wrong.push(alloc::format!(
                    "{key}: slot {:#06x} access {:#x}, csc slot 0 access {access:#x}",
                    got & slot_bits,
                    got & 0x0007
                ));
            }
        }
        for key in ["Extra::get_R", "Narrow::get_R"] {
            if flags[key] & slot_bits != METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL {
                wrong.push(alloc::format!("{key}: the getter implements IGet.R and keeps its slot"));
            }
        }
        assert!(wrong.is_empty(), "{} accessors differ from csc:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// **A `ref` OR `out` PARAMETER IS PART OF THE SIGNATURE AN INTERFACE MEMBER IS MATCHED ON.**
    /// `bool Get(int k, out string v)` implements `IGet.Get` exactly as `bool Has(int k)` implements
    /// `IGet.Has`, so both are sealed virtuals (`virtual final newslot`). Without the slot the runtime
    /// refuses the type: `TypeLoadException: Method 'Get' in type 'C' ... does not have an
    /// implementation`. It is the shape of `Dictionary<TKey, TValue>.TryGetValue`.
    ///
    ///
    #[test]
    fn an_implementation_with_a_ref_or_out_parameter_takes_the_interface_slot() {
        let image = named_image_of(
            "Lib",
            "namespace Lib {
                 public interface IGet { bool Get(int k, out string v); bool Has(int k); }
                 public class C : IGet {
                     public bool Get(int k, out string v) { v = null; return k == 1; }
                     public bool Has(int k) { return k == 1; }
                 }
                 public interface IG<T> { bool Get(T k, out T v); }
                 public class G<T> : IG<T> { public bool Get(T k, out T v) { v = k; return true; } }
                 public interface IMap<K, V> { bool TryGet(K k, out V v); }
                 public class M : IMap<string, int> { public bool TryGet(string k, out int v) { v = 0; return true; } }
                 public interface ISwap { void Swap(ref int a, ref int b); }
                 public class R : ISwap { public void Swap(ref int a, ref int b) { int t = a; a = b; b = t; } }
                 public interface IF { int F(ref int x); }
                 public class O : IF { public int F(int x) { return 1; } public int F(ref int x) { return 2; } }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let slot_bits = METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL | METHOD_ABSTRACT;
        let mut slots: alloc::collections::BTreeMap<String, Vec<u16>> = alloc::collections::BTreeMap::new();
        for ty in assembly.type_defs() {
            let Some(type_name) = ty.name().map(|n| n.name) else { continue };
            for method in ty.methods() {
                let Some(name) = method.name() else { continue };
                slots
                    .entry(alloc::format!("{type_name}::{name}"))
                    .or_default()
                    .push(method.flags() as u16 & slot_bits);
            }
        }
        let sealed_virtual = METHOD_VIRTUAL | METHOD_NEWSLOT | METHOD_FINAL;
        let mut wrong = alloc::vec::Vec::new();
        for (key, want) in [
            ("C::Get", alloc::vec![sealed_virtual]),
            ("C::Has", alloc::vec![sealed_virtual]),
            ("G`1::Get", alloc::vec![sealed_virtual]),
            ("M::TryGet", alloc::vec![sealed_virtual]),
            ("R::Swap", alloc::vec![sealed_virtual]),
            ("O::F", alloc::vec![0, sealed_virtual]),
        ] {
            let got = &slots[key];
            if *got != want {
                wrong.push(alloc::format!("{key}: slots {got:x?}, csc {want:x?}"));
            }
        }
        assert!(wrong.is_empty(), "{} methods differ from csc:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// **AN EVENT WHOSE DELEGATE TYPE IS A CONSTRUCTED GENERIC NAMES THAT TYPE BY ITS `TypeSpec`.**
    /// The `Event` row's type column is a `TypeDefOrRef` coded index, which may name a `TypeDef`, a
    /// `TypeRef` or a `TypeSpec` (ECMA-335 II.22.13), and csc writes the instantiation's `TypeSpec`
    /// there for `event EventHandler<Args> E` -- the shape of every event with custom arguments.
    /// Every event form asks the same question and must get the same answer: a field-like event, one
    /// with its own accessors, a static one, an interface's, and an explicit implementation of one.
    ///
    #[test]
    fn an_event_of_a_constructed_generic_delegate_is_typed_by_its_typespec() {
        let image = named_image_of(
            "Lib",
            "namespace Lib {
                 public delegate void Handler<T>(object sender, T e);
                 public class Args { }
                 public interface ISource { event Handler<Args> Declared; }
                 public interface IOther { event Handler<Args> Hidden; }
                 public class Source : ISource, IOther {
                     public event Handler<Args> Declared;
                     public event Handler<Args> Custom { add { } remove { } }
                     public static event Handler<int> Shared;
                     event Handler<Args> IOther.Hidden { add { } remove { } }
                     public void Poke() {
                         if (Declared != null) { Declared(this, null); }
                         if (Shared != null) { Shared(this, 1); }
                     }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the library parses");
        let token_of = |name: &str| {
            assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == name))
                .unwrap_or_else(|| panic!("{name} is in the image"))
                .token()
        };
        let handler = token_of("Handler`1");
        let of = |argument: lamella_metadata::SigType| lamella_metadata::SigType::GenericInst {
            definition: alloc::boxed::Box::new(lamella_metadata::SigType::Class(handler)),
            arguments: alloc::vec![argument],
        };
        let args = of(lamella_metadata::SigType::Class(token_of("Args")));
        let mut seen = alloc::collections::BTreeMap::new();
        for ty in assembly.type_defs() {
            let Some(type_name) = ty.name().map(|n| n.name) else { continue };
            for event in ty.events() {
                let Some(name) = event.name() else { continue };
                seen.insert(alloc::format!("{type_name}::{name}"), event.event_type());
            }
        }
        for (key, want) in [
            ("ISource::Declared", args.clone()),
            ("IOther::Hidden", args.clone()),
            ("Source::Declared", args.clone()),
            ("Source::Custom", args.clone()),
            ("Source::IOther.Hidden", args),
            ("Source::Shared", of(lamella_metadata::SigType::I4)),
        ] {
            let token = seen[key];
            assert_eq!(token.table(), TYPE_SPEC, "{key}'s delegate type is named by a TypeSpec, as csc names it");
            assert_eq!(assembly.type_spec_signature(token), Some(want), "{key} names Handler<...> itself");
        }
    }

    /// **A SOURCE-DECLARED GENERIC TYPE IS NAMED `` Box`1 `` IN METADATA AND CARRIES ITS
    /// `GenericParam` ROWS.** Both halves are load-bearing and they fail in different places: the
    /// arity-mangled NAME is the single key space the binder's model, a reference-assembly reader
    /// and `type_sig`'s definition lookup all meet in -- emit `Box` and every one of them misses,
    /// silently, returning `None` for the base class and the enclosing type. The ROWS are what give
    /// the parameters names at all, so a consumer decoding `!0` has nothing to call it.
    #[test]
    fn a_declared_generic_type_is_mangled_and_carries_its_parameter_rows() {
        let image = image_of_gated_source("namespace App { public class Box<T> { } }\n");
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");

        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name.starts_with("Box")))
            .expect("the declared type is in the image");
        assert_eq!(
            boxed.name().map(|n| n.name),
            Some("Box`1"),
            "the arity is part of the metadata name (II.10.7.2)"
        );

        let by_owner = assembly.type_parameter_names();
        assert_eq!(
            by_owner.get(&boxed.token().row()).map(|names| names.as_slice()),
            Some(["T"].as_slice()),
            "the type's parameter is named in metadata"
        );
    }

    /// The constraint FLAG WORD (II.23.1.7), read back per parameter, with an UNCONSTRAINED
    /// parameter beside every constrained one.
    ///
    #[test]
    fn a_type_parameters_constraint_flags_are_emitted_and_match_csc() {
        let image = image_of_gated_source(
            "public interface IFoo { }\n\
             public class RefC<T> where T : class { }\n\
             public class ValC<T> where T : struct { }\n\
             public class NewC<T> where T : new() { }\n\
             public class IfaceC<T> where T : IFoo { }\n\
             public class Plain<T> { }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let flags: alloc::collections::BTreeMap<&str, u32> = assembly
            .type_defs()
            .filter_map(|t| {
                let name = t.name()?.name;
                let row = t.token().row();
                let flags = assembly
                    .generic_params()
                    .find(|&(_, _, owner, _)| owner == row << 1)
                    .map(|(_, flags, _, _)| flags)?;
                Some((name, flags))
            })
            .collect();

        assert_eq!(flags.get("RefC`1"), Some(&0x0004), "class");
        assert_eq!(flags.get("ValC`1"), Some(&0x0018), "struct implies new()");
        assert_eq!(flags.get("NewC`1"), Some(&0x0010), "new()");
        assert_eq!(flags.get("IfaceC`1"), Some(&0x0000), "an interface constraint is not a flag");
        assert_eq!(flags.get("Plain`1"), Some(&0x0000), "the control: nothing written, nothing set");
    }

    /// A named constraint becomes a `GenericParamConstraint` ROW owned by the right parameter.
    ///
    /// **THE LOAD-BEARING ASSERTION IS THE OWNER, NOT THE COUNT.** `GenericParam` is
    /// required-sorted and the finalizer reorders it, while `GenericParamConstraint.Owner` is a ROW
    /// index into it -- so an emitter that sorts without remapping produces the RIGHT NUMBER of
    /// perfectly valid rows attached to the WRONG parameters. Nothing structural detects that.
    ///
    /// **THE FIXTURE PUTS A GENERIC METHOD INSIDE A GENERIC TYPE, AND THAT IS THE ENTIRE POINT
    /// OF THE ROW.** Two sibling generic types would be GREEN against an unremapped sort: their rows
    /// are already in owner order, so the sort is a no-op and there is nothing to repoint. Owner is
    /// a `TypeOrMethodDef` coded index (`TypeDef` = row << 1, `MethodDef` = row << 1 | 1), so a
    /// method's parameter sorts BEFORE its declaring type's even though it is emitted after -- which
    /// is the only cheap way to make emission order differ from key order. This row fails when the
    /// sort does not remap constraint owners.
    #[test]
    fn a_named_constraint_is_a_row_owned_by_the_parameter_that_declared_it() {
        let image = image_of_gated_source(
            "public interface IFoo { }\n\
             public class Bas { }\n\
             public class Outer<T> where T : Bas { public void M<U>() where U : IFoo { } }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let params: alloc::vec::Vec<(u32, u32, u32, Option<&str>)> =
            assembly.generic_params().collect();
        let rows = assembly
            .tables()
            .row_count(lamella_metadata::tables::table::GENERIC_PARAM_CONSTRAINT);
        assert_eq!(rows, 2, "one row per NAMED constraint, and none for the parameters' flags");

        let mut pairs: alloc::vec::Vec<(&str, alloc::string::String)> = alloc::vec::Vec::new();
        for index in 1..=rows {
            let row = assembly
                .tables()
                .row(lamella_metadata::tables::table::GENERIC_PARAM_CONSTRAINT, index)
                .expect("the row is present");
            let owner = params
                .get(row.raw(0).saturating_sub(1) as usize)
                .and_then(|&(_, _, _, name)| name)
                .expect("the owner names a real GenericParam row");
            let coded = row.raw(1);
            let (tag, target) = (coded & 3, coded >> 2);
            let name = if tag == 0 {
                assembly
                    .type_defs()
                    .find(|t| t.token().row() == target)
                    .and_then(|t| t.name().map(|n| n.name))
                    .unwrap_or("<unknown TypeDef>")
            } else {
                "<external>"
            };
            pairs.push((owner, alloc::string::String::from(name)));
        }
        pairs.sort();
        assert_eq!(
            pairs,
            [
                ("T", alloc::string::String::from("Bas")),
                ("U", alloc::string::String::from("IFoo")),
            ],
            "each constraint must be attached to the parameter that DECLARED it -- a swap here is \
             a valid assembly stating the wrong constraints"
        );
    }

    /// The constraints survive a ROUND TRIP: emitted here, read back through the same reader
    /// `reference.rs` uses when it loads a referenced assembly.
    ///
    #[test]
    fn emitted_constraints_read_back_through_the_reference_reader() {
        let image = image_of_gated_source(
            "public interface IFoo { }\n\
             public class Con<T, U> where T : class, IFoo where U : struct { }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let by_parameter = assembly.generic_param_constraints();

        let con = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name.starts_with("Con")))
            .expect("the type is in the image");
        let owner = con.token().row() << 1;

        let (t_flags, t_types) = by_parameter.get(&(owner, 0)).expect("T's entry");
        assert_eq!(*t_flags & 0x001C, 0x0004, "T is `class` and nothing else");
        assert_eq!(t_types.len(), 1, "T's named constraint is one row (IFoo)");

        let (u_flags, u_types) = by_parameter.get(&(owner, 1)).expect("U's entry");
        assert_eq!(
            *u_flags & 0x001C,
            0x0018,
            "U is `struct`, which carries the constructor bit with it (II.10.1.7)"
        );
        assert_eq!(u_types.len(), 1, "the struct flag is accompanied by its ValueType row");
    }

    /// **TWO PARAMETERS, AND THE ASSERTION READS THE `Number` COLUMN RATHER THAN THE ORDER THE
    /// NAMES COME BACK IN.** That distinction is the whole test: asserting the NAMES through
    /// `type_parameter_names` **stays green against a writer that numbers every parameter zero** --
    /// the names arrive in row order, so the column that actually maps `!0` to `TKey` and `!1` to
    /// `TValue` is never looked at. A consumer resolving `!1` against that image finds nothing.
    ///
    /// And a non-generic sibling is beside them, because a change that put a row on EVERY type
    /// passes every positive assertion here.
    #[test]
    fn parameter_rows_are_numbered_by_position_and_only_generic_types_get_them() {
        let image = image_of_gated_source(
            "namespace App { public class Pair<TKey, TValue> { } public class Plain { } }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");

        let owner_of = |name: &str| {
            let row = assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == name))
                .unwrap_or_else(|| panic!("{name} is in the image"))
                .token()
                .row();
            row << 1
        };
        let rows: Vec<(u32, u32, Option<&str>)> = assembly
            .generic_params()
            .map(|(number, _flags, owner, name)| (number, owner, name))
            .collect();
        assert_eq!(
            rows,
            [
                (0, owner_of("Pair`2"), Some("TKey")),
                (1, owner_of("Pair`2"), Some("TValue")),
            ],
            "numbered by declaration position, owned by the TypeDef, and nothing for `Plain`"
        );
    }

    /// **A MEMBER THAT NAMES ITS TYPE'S PARAMETER ENCODES `!0`, AND THE ALTERNATIVE IS NOT A
    /// WORSE SIGNATURE BUT NO SIGNATURE AT ALL.** `type_sig` has no case for a bare `T`: sent there,
    /// it falls through to the named-type lookup, finds nothing, and refuses -- so without the `!0`
    /// encoding, a generic type with any member mentioning `T` cannot be emitted even with the gate
    /// lifted.
    ///
    /// Asserted on the SIGNATURE BYTES because that is where the distinction lives. `0x13` is
    /// `ELEMENT_TYPE_VAR` and `0x1E` is `ELEMENT_TYPE_MVAR` (II.23.1.16) -- one byte apart, both
    /// decode cleanly, and they name different types.
    #[test]
    fn a_member_naming_its_types_parameter_encodes_var_not_mvar() {
        let image = image_of_gated_source(
            "namespace App { public class Box<T> { public T Value; public T Get() { return Value; } } }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");

        let field = boxed.fields().next().expect("Box declares a field");
        assert_eq!(field.name(), Some("Value"));
        assert_eq!(
            field.signature(),
            Some(lamella_metadata::SigType::Var(0)),
            "a field of the type's own parameter is `!0` -- not a class ref, and not `!!0`"
        );

        let get = boxed
            .methods()
            .find(|m| m.name() == Some("Get"))
            .expect("Box declares Get");
        assert_eq!(
            get.signature_blob(),
            &[0x20, 0x00, 0x13, 0x00],
            "an instance method returning the type's own parameter is HASTHIS + `!0`"
        );
    }

    /// **A DECLARED GENERIC METHOD CARRIES THE GENERIC CONVENTION, ITS `GenParamCount`, AND ROWS
    /// THE `MethodDef` OWNS -- AND THE THREE MUST AGREE.** II.23.2.1 is explicit that the SIGNATURE
    /// is what makes a method generic; `GenericParam` rows without the convention are metadata that
    /// contradicts itself, and csc answers CS0308 at a call site against such a method. The
    /// signature bytes are asserted directly because that is where the disagreement would live.
    ///
    /// `T Id<T>(T x)`, static: `0x10` GENERIC, `0x01` GenParamCount, `0x01` ParamCount,
    /// `1E 00` return `!!0`, `1E 00` parameter `!!0`.
    #[test]
    fn a_declared_generic_method_is_generic_in_its_signature_and_owns_its_rows() {
        let image = image_of_gated_source(
            "namespace App { public class Util { public static T Id<T>(T x) { return x; } } }
",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let util = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Util"))
            .expect("Util is in the image");
        let id = util
            .methods()
            .find(|m| m.name() == Some("Id"))
            .expect("Util declares Id");

        assert_eq!(
            id.signature_blob(),
            &[0x10, 0x01, 0x01, 0x1E, 0x00, 0x1E, 0x00],
            "a declared `T Id<T>(T)` is GENERIC over one parameter, spelled with `!!0`"
        );

        let rows: Vec<(u32, u32, Option<&str>)> = assembly
            .generic_params()
            .map(|(number, _flags, owner, name)| (number, owner, name))
            .collect();
        assert_eq!(
            rows,
            [((0), (id.token().row() << 1) | 1, Some("T"))],
            "one row, numbered 0, owned by the MethodDef"
        );

        assert!(
            assembly.type_parameter_names().is_empty(),
            "a non-generic type owns no parameter, even when its method declares one"
        );
    }

    /// The `TypeSpec` table's index (II.22.39), as a `MemberRef` parent token's table byte.
    pub(super) const TYPE_SPEC: u8 = lamella_metadata::tables::table::TYPE_SPEC;

    /// Every `MemberRef` in `image` as `(parent table, name, signature blob)`.
    fn member_refs_of(assembly: &Assembly<'_>) -> Vec<(u8, String, Vec<u8>)> {
        assembly
            .member_refs()
            .map(|member| {
                (
                    member.parent().table(),
                    String::from(member.name().unwrap_or_default()),
                    member.signature_blob().to_vec(),
                )
            })
            .collect()
    }

    /// **A MEMBER OF AN INSTANTIATED GENERIC TYPE IS NAMED BY A `MemberRef` WHOSE PARENT IS A
    /// `TypeSpec` CARRYING THE ARGUMENTS (II.23.2.1), AND EVERY WRONG ANSWER HERE DECODES
    /// CLEANLY.** On exactly this source, the wrong answers are: `Box<int>.Echo(41)` as a `MemberRef`
    /// parented on a `TypeRef` to this module's OWN `` Box`1 `` -- the `<int>` gone, the signature
    /// substituted -- and `b.Get()` as a `callvirt` straight at the open `MethodDef`. **Both
    /// compile, exit 0, and produce IL instruction-for-instruction identical to the non-generic
    /// control's.**
    ///
    /// **THE SIGNATURE IS ASSERTED AGAINST THE DEFINITION'S OWN `MethodDef` BLOB RATHER THAN
    /// AGAINST A LITERAL, AND THAT IS THE POINT OF THE ROW.** II.23.2.1 requires the `MemberRef` to
    /// carry the DEFINITION's signature -- `!0`, not the substituted `int32` -- so the definition
    /// already holds an independent copy of the right answer, written by the declaration path
    /// rather than by the minting path under test. **Two producers agreeing is an assertion; one
    /// value checked against a copy of itself is a restatement.**
    ///
    ///
    /// The three shapes are here together because they took three different routes to the same
    /// defect: the ctor was REFUSED outright, the instance call named the open `MethodDef`, and the
    /// static call minted a wrong `MemberRef`. One fix, three symptoms, so one test.
    #[test]
    fn a_member_of_an_instantiated_generic_type_is_named_through_a_type_spec() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> {
                     private T item;
                     public Box(T value) { item = value; }
                     public T Get() { return item; }
                     public static T Echo(T value) { return value; }
                 }
                 public class Program {
                     public static int Main() {
                         App.Box<int> b = new App.Box<int>(41);
                         return App.Box<int>.Echo(b.Get());
                     }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");
        let definition_sig = |name: &str| {
            boxed
                .methods()
                .find(|m| m.name() == Some(name))
                .unwrap_or_else(|| panic!("Box`1 declares {name}"))
                .signature_blob()
                .to_vec()
        };

        let members = member_refs_of(&assembly);
        for name in [".ctor", "Get", "Echo"] {
            let found = members
                .iter()
                .find(|(parent, member, _)| *parent == TYPE_SPEC && member == name)
                .unwrap_or_else(|| {
                    panic!("`{name}` on Box<int> is named through a TypeSpec, got {members:?}")
                });
            assert_eq!(
                found.2,
                definition_sig(name),
                "`{name}`'s MemberRef carries the DEFINITION's signature, byte for byte"
            );
        }

        let parent = assembly
            .member_refs()
            .find(|member| member.name() == Some(".ctor") && member.parent().table() == TYPE_SPEC)
            .expect("the constructor is TypeSpec-parented")
            .parent();
        let spec = assembly
            .type_spec_signature(parent)
            .expect("the parent TypeSpec's blob decodes");
        assert_eq!(
            spec,
            lamella_metadata::SigType::GenericInst {
                definition: alloc::boxed::Box::new(lamella_metadata::SigType::Class(
                    boxed.token()
                )),
                arguments: alloc::vec![lamella_metadata::SigType::I4],
            },
            "the parent is `Box`1<int32>` over this module's OWN TypeDef, not a TypeRef to it"
        );
    }

    /// **THE ROW WHERE ERASURE CORRUPTS DATA RATHER THAN METADATA.** ECMA-335 II.9.7 gives each
    /// instantiation of a generic type its own copy of each static field. With the use site erased,
    /// `Counter<int>.Total` and `Counter<string>.Total` both name the definition's single
    /// `FieldDef` and share ONE cell -- measured on the interpreter tier, a program sharing such a
    /// cell answers 503503 where 10507 is correct, **with zero violations reported**, because an erased
    /// use site is indistinguishable from non-generic code and so is never refused.
    ///
    /// **THE ASSERTION IS THAT THE TWO PARENTS DIFFER, WHICH IS THE PROPERTY STORAGE FOLLOWS.**
    /// Asserting each field merely HAS a `TypeSpec` parent would pass a writer that gave both the
    /// same one -- and that writer shares the cell exactly as an erasing one does, while looking
    /// correct in every other respect.
    ///
    /// `Total` is declared `int`, so its signature is byte-identical open and closed. Nothing
    /// about the SIGNATURE distinguishes the right answer from the wrong one here; only the parent
    /// row does. That is why a shared cell is silent, and why a signature-only assertion is not a
    /// substitute for this one.
    ///
    ///
    /// **THE NON-GENERIC SIBLING IS THE CONTROL.** `Plain` is a this-module type whose static field
    /// the token pre-pass already registered, so it must mint no `MemberRef` at all. A count alone
    /// cannot say so -- a writer that mints one for `Plain.Total` and names one parent fewer for
    /// `Counter`'s counts the same -- so every `Total` parent must be a `TypeSpec`, and the parents
    /// must be exactly `Counter<int>`, `Counter<string>` and `Counter<!0>`, the last being `Add`'s
    /// own body naming the type it is declared in.
    #[test]
    fn a_static_field_of_two_instantiations_names_two_distinct_parents() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Counter<T> {
                     public static int Total = 7;
                     public static void Add(int n) { Total = Total + n; }
                 }
                 public class Plain { public static int Total = 7; }
                 public class Program {
                     public static int Main() {
                         App.Counter<int>.Add(3);
                         App.Counter<string>.Add(500);
                         return App.Counter<int>.Total * 1000 + App.Counter<string>.Total + Plain.Total;
                     }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let totals: Vec<Token> = assembly
            .member_refs()
            .filter(|member| member.is_field() && member.name() == Some("Total"))
            .map(|member| member.parent())
            .collect();
        assert!(
            totals.iter().all(|parent| parent.table() == TYPE_SPEC),
            "a static field of an instantiated type is named through a TypeSpec, and the \
             non-generic sibling is not named by a MemberRef at all: {totals:?}"
        );
        let argument_of = |parent: Token| match assembly.type_spec_signature(parent) {
            Some(lamella_metadata::SigType::GenericInst { arguments, .. }) => arguments,
            other => panic!("the parent is a GenericInst, got {other:?}"),
        };
        let mut arguments: Vec<Vec<lamella_metadata::SigType>> =
            totals.iter().map(|parent| argument_of(*parent)).collect();
        arguments.sort_by_key(|argument| alloc::format!("{argument:?}"));
        assert_eq!(
            arguments,
            alloc::vec![
                alloc::vec![lamella_metadata::SigType::I4],
                alloc::vec![lamella_metadata::SigType::String],
                alloc::vec![lamella_metadata::SigType::Var(0)],
            ],
            "csc emits three: Counter<!0> for the in-body access, then Counter<int> and \
             Counter<string> for the two use sites"
        );
    }

    /// **`typeof(Box<>)` NAMES THE DEFINITION'S OWN ROW AND `typeof(Box<int>)` NAMES A `TypeSpec`,
    /// AND THE ASSERTION IS THAT THEY DIFFER.** ECMA-334 4th ed 14.5.11: an `unbound-type-name`
    /// *resolves to the unbound generic type associated with the resulting constructed type*, and
    /// 25.5 adds that its `System.Type` *is not the same as* an instantiation's -- so an emitter
    /// that answered one row for both would make the probe's `open == closed` TRUE, which is the
    /// program's own refusal condition.
    ///
    ///
    ///
    /// The locals are `object` rather than `System.Type` for the helper's reason and not for
    /// style: this compiles against NO references, so naming `System.Type` in source is a CS0246
    /// and the helper admits no diagnostic but the generics gate. `ldtoken` is emitted from the
    /// operand either way, which is the whole of what this reads.
    #[test]
    fn an_unbound_generic_typeof_names_the_definition_and_a_constructed_one_names_a_type_spec() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { }
                 public class Pair<T, U> { }
                 public class Program {
                     public static int Main() {
                         object open = typeof(App.Box<>);
                         object closed = typeof(App.Box<int>);
                         object two = typeof(App.Pair<,>);
                         return (open == closed || open == two) ? 1 : 42;
                     }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let main = assembly
            .find_type("App", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("Main"))
            .expect("the Main method");
        let body = main.body().expect("Main has a method body");
        let reflected: Vec<Token> = body
            .code
            .iter()
            .filter(|instruction| instruction.opcode == lamella_cil::Opcode::Ldtoken)
            .filter_map(|instruction| match instruction.operand {
                lamella_cil::Operand::Token(token) => Some(token),
                _ => None,
            })
            .collect();
        assert_eq!(reflected.len(), 3, "three typeof operands: {reflected:?}");
        assert_eq!(
            reflected
                .iter()
                .map(|token| token.table())
                .collect::<Vec<u8>>(),
            alloc::vec![TYPE_DEF, TYPE_SPEC, TYPE_DEF],
            "the unbound forms name their definition's row and the constructed one a TypeSpec: \
             {reflected:?}"
        );
        assert_ne!(
            reflected[0], reflected[2],
            "Box<> and Pair<,> are two definitions, not one: {reflected:?}"
        );
        let named = |token: Token| {
            assembly
                .type_defs()
                .find(|ty| ty.token() == token)
                .and_then(|ty| ty.name().map(|name| alloc::format!("{}", name.name)))
        };
        assert_eq!(named(reflected[0]).as_deref(), Some("Box`1"));
        assert_eq!(named(reflected[2]).as_deref(), Some("Pair`2"));
    }

    /// **`beforefieldinit`'s ABSENCE IS A DEMAND, NOT A DEFAULT.** A type without the flag requires
    /// PRECISE initializer timing (II.10.5.3.3); with it, the initializer may run at or before
    /// first static field access. Omitting it for nothing says every type in the image needs a
    /// first-access check.
    ///
    ///
    ///
    /// The `StaticFieldInit` row is the one that decides the implementation: it HAS a `.cctor`
    /// **`sealed` IS TWO FAULTS WITH ONE SYMPTOM, SO THE TEST IS A ROUND TRIP.** The emitter never
    /// wrote `TYPE_SEALED` for a `sealed class` and the importer never read one back, and either
    /// alone is invisible: fixing the emit leaves lcsc unable to see its own output, and fixing the
    /// import leaves it nothing to see. So this compiles source, asserts the BYTES carry the flag,
    /// then loads those same bytes as a reference assembly and asserts the MODEL carries it.
    ///
    /// **THE OTHER KINDS ARE HERE BECAUSE THE IMPORT SIDE REACHES ALL OF THEM AT ONCE.** A struct,
    /// an enum and a delegate are sealed in metadata by their own emit paths, and deriving from any
    /// of them across an assembly boundary compiled before the flag was read -- so a test that
    /// covered only `sealed class` would credit one row of four.
    #[test]
    fn sealed_survives_the_assembly_boundary_in_both_directions() {
        let image = image_of_gated_source(
            "namespace Lib {
                 public sealed class Shut { public int A; }
                 public class Open { public int B; }
                 public struct Val { public int C; }
                 public enum Kind { A }
                 public delegate void Ping();
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let emitted_sealed = |name: &str| -> bool {
            assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == name))
                .unwrap_or_else(|| panic!("{name} is in the image"))
                .flags()
                & TYPE_SEALED
                != 0
        };
        assert!(emitted_sealed("Shut"), "a `sealed class` emits II.23.1.15's sealed bit");
        assert!(!emitted_sealed("Open"), "and an unsealed one does not -- the control");
        let mut model = Model::new();
        lamella_binder::load_assembly(&mut model, &assembly, "");
        let modelled_sealed = |name: &str| -> bool {
            model
                .get("Lib", name)
                .unwrap_or_else(|| panic!("{name} loaded from the reference"))
                .is_sealed
        };
        assert!(modelled_sealed("Shut"), "the importer reads the flag back");
        assert!(!modelled_sealed("Open"), "and reads its absence -- the control");
        assert!(modelled_sealed("Val"), "a struct is sealed in metadata and now says so");
        assert!(modelled_sealed("Kind"), "so is an enum");
        assert!(modelled_sealed("Ping"), "so is a delegate");
    }

    /// **A PARTIAL TYPE'S FLAGS ARE THE UNION OF ITS PARTS' MODIFIERS (17.1.4), AND READING THE
    /// FIRST PART'S LIST ALONE IS AN ANSWER ABOUT ONE PART THAT LOOKS LIKE AN ANSWER ABOUT THE
    /// TYPE.** Every bit decided that way is wrong for the same reason.
    ///
    /// **VISIBILITY IS THE ONE THAT MATTERS MOST, AND IT IS NOT A FLAG NOBODY READS.**
    /// `partial class V { }` + `public partial class V { }` emitted `NotPublic`, so a type the
    /// source declares public was invisible outside its own assembly -- CS0122 or CS0246 at every
    /// consumer, for a type that is right there. The nested form emitted `NestedPrivate` for a
    /// `public` nested type, which is the same failure one level in. `abstract` dropped to an
    /// instantiable class, and `static` produced a type carrying neither flag while
    /// `any_part_is_static` had ALREADY suppressed its constructor from any part -- so two halves
    /// of one type disagreed inside one image.
    ///
    #[test]
    fn a_partial_types_flags_are_the_union_of_its_parts_modifiers() {
        let image = image_of_gated_source(
            "namespace App {
                 public abstract partial class FirstAbstract { public int A; }
                 public partial class FirstAbstract { public int B; }
                 public partial class LaterAbstract { public int C; }
                 public abstract partial class LaterAbstract { public int D; }
                 public static partial class FirstStatic { public static int E() { return 1; } }
                 public partial class FirstStatic { public static int F() { return 2; } }
                 public partial class LaterStatic { public static int G() { return 1; } }
                 public static partial class LaterStatic { public static int H() { return 2; } }
                 public partial class FirstPublic { public int I; }
                 partial class FirstPublic { public int J; }
                 partial class LaterPublic { public int K; }
                 public partial class LaterPublic { public int L; }
                 public class Host {
                     partial class LaterNested { public int M; }
                     public partial class LaterNested { public int N; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let flags_of = |name: &str| -> u32 {
            assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == name))
                .unwrap_or_else(|| panic!("{name} is in the image"))
                .flags()
        };
        let shape = |name: &str| -> (bool, bool) {
            let flags = flags_of(name);
            ((flags & TYPE_ABSTRACT) != 0, (flags & TYPE_SEALED) != 0)
        };
        let visibility = |name: &str| -> u32 { flags_of(name) & 0x0000_0007 };
        assert_eq!(shape("FirstAbstract"), (true, false), "abstract on the first part");
        assert_eq!(shape("FirstStatic"), (true, true), "static on the first part is abstract+sealed");
        assert_eq!(visibility("FirstPublic"), 0x01, "public on the first part");
        assert_eq!(
            shape("LaterAbstract"),
            (true, false),
            "an `abstract` written on a later part is the type's, not that part's"
        );
        assert_eq!(
            shape("LaterStatic"),
            (true, true),
            "a `static` written on a later part likewise -- and its constructor was already \
             suppressed from any part, so the flags were the half that disagreed"
        );
        assert_eq!(
            visibility("LaterPublic"),
            0x01,
            "a `public` written on a later part -- this one shipped NotPublic, so the type was \
             unreachable from any other assembly"
        );
        assert_eq!(
            visibility("LaterNested"),
            0x02,
            "and NestedPublic for the nested form, which shipped NestedPrivate"
        );
    }

    /// (synthesized for its initializers) and KEEPS the flag. Keying off the presence of a `.cctor`
    /// would clear it for nearly every type that has one -- the exact outcome this change exists to
    /// stop. Only an explicitly DECLARED `static C()` is the request for precise timing.
    #[test]
    fn before_field_init_matches_csc_for_every_type_kind() {
        let image = image_of_gated_source(
            "namespace App {
                 public class NoStatics { public int Y; }
                 public class StaticFieldInit { public static int X = 5; }
                 public class ExplicitCctor { public static int X; static ExplicitCctor() { X = 5; } }
                 public struct PlainStruct { public int X; }
                 public enum Color { A, B }
                 public interface IThing { void M(); }
                 public delegate void D();
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let flagged = |name: &str| -> bool {
            let type_def = assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == name))
                .unwrap_or_else(|| panic!("{name} is in the image"));
            (type_def.flags() & TYPE_BEFORE_FIELD_INIT) != 0
        };
        assert!(flagged("NoStatics"), "a class with no statics carries it");
        assert!(
            flagged("StaticFieldInit"),
            "static field initializers get a .cctor and KEEP the flag -- they are not a request \
             for precise timing"
        );
        assert!(
            !flagged("ExplicitCctor"),
            "an explicitly declared `static C()` IS the request, and is the only thing that is"
        );
        assert!(flagged("PlainStruct"), "a struct carries it");
        assert!(flagged("IThing"), "an interface carries it");
        assert!(!flagged("Color"), "an enum never carries it, measured from csc");
        assert!(!flagged("D"), "a delegate never carries it, measured from csc");
    }

    /// **`default(T)` IS THE ONLY SPELLING OF A TYPE PARAMETER'S ZERO, AND ITS VALUE CANNOT BE
    /// DECIDED WHERE IT IS WRITTEN.** `T` may close over a reference type, where the answer is
    /// `null`, or a struct, where it is an all-zero value -- and one `default(T)` is both, per
    /// instantiation. So it lowers to the single form correct for either: `initobj` over a token
    /// naming `!0`, resolved against the instantiation in hand.
    ///
    /// **ASSERTED ON THE `TypeSpec` BLOB, NOT ON THE OPCODE.** That an `initobj` is emitted says
    /// nothing about WHICH type it initializes, and every wrong answer here decodes cleanly -- a
    /// `TypeRef` to an invented type called `T` (which nothing mints, precisely so this lookup
    /// cannot find one), or `!1` where `!0` was meant.
    ///
    #[test]
    fn default_of_a_type_parameter_initobjs_over_a_var_type_spec() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { public T Zero() { return default(T); } }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");
        let zero = boxed
            .methods()
            .find(|m| m.name() == Some("Zero"))
            .expect("Box`1 declares Zero");
        let token = zero
            .body()
            .expect("Zero has a body")
            .code
            .iter()
            .find_map(|instruction| match (instruction.opcode, &instruction.operand) {
                (lamella_cil::Opcode::Initobj, lamella_cil::Operand::Token(token)) => Some(*token),
                _ => None,
            })
            .expect("default(T) lowers through initobj");
        assert_eq!(
            token.table(),
            TYPE_SPEC,
            "a bare `T` is named by a TypeSpec -- it deliberately has no TypeRef of its own"
        );
        assert_eq!(
            assembly.type_spec_signature(token),
            Some(lamella_metadata::SigType::Var(0)),
            "the blob is `!0`; `!1` or a class ref would decode just as cleanly and mean otherwise"
        );
        assert_eq!(
            zero.local_variables().first(),
            Some(&lamella_metadata::SigType::Var(0))
        );
    }

    /// The three non-generic shapes, because **`default` is not a generics feature** -- it is a
    /// C# 2.0 operator that applies to every type, generic or not. Each lowers differently, so an
    /// implementation covering one would still compile the others wrongly.
    #[test]
    fn default_of_an_ordinary_type_lowers_by_what_the_type_is() {
        let image = image_of_gated_source(
            "namespace App {
                 public struct Pt { public int X; }
                 public class C {
                     public int Zi() { return default(int); }
                     public string Zs() { return default(string); }
                     public Pt Zp() { return default(Pt); }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let holder = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "C"))
            .expect("C is in the image");
        let opcodes = |name: &str| -> Vec<lamella_cil::Opcode> {
            holder
                .methods()
                .find(|m| m.name() == Some(name))
                .unwrap_or_else(|| panic!("C declares {name}"))
                .body()
                .expect("the method has a body")
                .code
                .iter()
                .map(|instruction| instruction.opcode)
                .collect()
        };
        assert!(opcodes("Zi").contains(&lamella_cil::Opcode::LdcI4));
        assert!(
            opcodes("Zs").contains(&lamella_cil::Opcode::Ldnull),
            "a reference type's default is the null reference"
        );
        assert!(
            opcodes("Zp").contains(&lamella_cil::Opcode::Initobj),
            "a struct's default is its all-zero value through initobj"
        );
        assert!(
            !opcodes("Zp").contains(&lamella_cil::Opcode::Ldnull),
            "a struct's default is not a null reference"
        );
    }

    /// **THE EMITTER RE-BINDS EVERY BODY, AND IT DOES SO WITH THE TYPE'S PARAMETERS IN SCOPE.** A
    /// local `T x;` inside `class Box<T>` binds clean in the diagnostic pass, which wraps body
    /// binding in `enter_type_parameters`. This stage binds the same body a second time, and without
    /// that scope `T` would resolve in one phase and become the ERROR type in the other, failing at
    /// emit with *"the error type has no signature"*.
    ///
    /// **NOTHING WOULD REPORT IT, BY DESIGN.** An emit-time diagnostic reaches no one (the
    /// constructor chain says so in as many words), so a CS0246 raised here is discarded and the only
    /// evidence is a signature refusal three steps downstream. `new T[1]` is the same defect wearing
    /// a different message -- *"array creation of a non-array type"* -- because the whole creation
    /// takes the error type, which the array emitter rejects as a non-array: two symptoms with
    /// different names, one cause, and neither name points at it.
    ///
    /// **ASSERTED ON THE EMITTED LOCAL SIGNATURE, THE PHASE THAT BREAKS WITHOUT THAT SCOPE.** A binder
    /// test cannot see this: binding is correct either way. The slot must decode as `!0`
    /// (`ELEMENT_TYPE_VAR 0`), not as a class ref and not as the error type.
    #[test]
    fn a_local_of_the_types_own_parameter_emits_as_var_zero() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> {
                     public T Keep(T v) { T x = v; return x; }
                     public T[] Make() { T[] a = new T[1]; return a; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");
        let locals_of = |name: &str| {
            boxed
                .methods()
                .find(|m| m.name() == Some(name))
                .unwrap_or_else(|| panic!("Box`1 declares {name}"))
                .local_variables()
        };
        assert_eq!(
            locals_of("Keep").first(),
            Some(&lamella_metadata::SigType::Var(0)),
            "a local of the declaring type's own parameter is `!0`"
        );
        assert!(
            locals_of("Make")
                .iter()
                .any(|ty| matches!(ty, lamella_metadata::SigType::SzArray(element)
                    if **element == lamella_metadata::SigType::Var(0))),
            "an array of the type's own parameter is `!0[]`: {:?}",
            locals_of("Make")
        );
    }

    /// **`Box<T>` IS TWO ROWS AND ONE SYMBOL.** Encode a constructed type whose argument is a type
    /// parameter in an EMPTY scope and its `<T>` falls through to a named-type lookup, finding the
    /// phantom `TypeRef` the walk has just minted: `T Unwrap<T>(Box<T> b) { return b.Value; }`
    /// would compile CLEAN and throw `TypeLoadException: Could not load type 'T'` on entry, in
    /// either numbering space.
    ///
    /// **THE TABLE IS OVER POSITIONS AND SPACES, NOT AN EXAMPLE.** The same spelling `Box<T>` is
    /// `Box<!0>` in a member of `` Holder`1 `` and `Box<!!0>` in a generic method, and the binder
    /// substitutes by NAME so both display alike. One image must carry BOTH rows: a `type_specs`
    /// map keyed by the display string would answer the second with the first's token, which is
    /// metadata that decodes cleanly and names the other thing.
    ///
    /// **`Var(0)` ALONE IS THE THIRD ROW AND IT IS THE ONE WITH NO INSTANTIATION IN IT.**
    /// `TOuter[] a = new TOuter[3];` needs a token for `newarr`, and a bare parameter has none by
    /// design -- without the right token, `newarr` names a class called `TOuter` and the program
    /// throws. It is in this table because a fixture built only from constructed types cannot
    /// express it.
    #[test]
    fn a_constructed_type_over_a_parameter_encodes_its_position_in_both_spaces() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { public T Value; }
                 public class Holder<TOuter> {
                     public TOuter Same(Box<TOuter> b) { return b.Value; }
                     public int Count() { TOuter[] a = new TOuter[3]; return a == null ? 0 : 3; }
                 }
                 public class Program {
                     public static T Unwrap<T>(Box<T> b) { return b.Value; }
                     public static int Main() { return 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let boxed = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Box`1"))
            .expect("Box`1 is in the image");
        let specs: Vec<lamella_metadata::SigType> = (1..64)
            .filter_map(|row| assembly.type_spec_signature(Token::new(TYPE_SPEC, row)))
            .collect();
        let over = |argument: lamella_metadata::SigType| lamella_metadata::SigType::GenericInst {
            definition: alloc::boxed::Box::new(lamella_metadata::SigType::Class(boxed.token())),
            arguments: alloc::vec![argument],
        };
        for (what, wanted) in [
            ("Box<!0>, the declaring type's parameter", over(lamella_metadata::SigType::Var(0))),
            ("Box<!!0>, the method's own parameter", over(lamella_metadata::SigType::MVar(0))),
        ] {
            assert!(
                specs.contains(&wanted),
                "{what} is a TypeSpec row of its own; the table holds {specs:?}"
            );
        }

        let count = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Holder`1"))
            .expect("Holder`1 is in the image")
            .methods()
            .find(|m| m.name() == Some("Count"))
            .expect("Holder`1 declares Count");
        let element = count
            .body()
            .expect("Count has a body")
            .code
            .iter()
            .find_map(|instruction| match (instruction.opcode, &instruction.operand) {
                (lamella_cil::Opcode::Newarr, lamella_cil::Operand::Token(token)) => Some(*token),
                _ => None,
            })
            .expect("`new TOuter[3]` lowers through newarr");
        assert_eq!(
            element.table(),
            TYPE_SPEC,
            "`newarr` over a type parameter names a TypeSpec; a TypeRef here is the phantom `T`"
        );
        assert_eq!(
            assembly.type_spec_signature(element),
            Some(lamella_metadata::SigType::Var(0)),
            "the element blob is `!0` -- the position, not a class of that name"
        );
        let refs: Vec<String> = assembly
            .type_refs()
            .filter_map(|r| r.name())
            .map(|n| String::from(n.name))
            .collect();
        assert!(
            !refs.iter().any(|name| name == "T" || name == "TOuter"),
            "no TypeRef is minted for either type parameter: {refs:?}"
        );
    }

    /// **THE EMITTER RE-BINDS EVERY BODY, SO BOTH PARAMETER SCOPES HAVE TO BE OPEN AROUND IT.**
    /// `emit_type` opens the declaring type's; a method's OWN `T` needs its own, or a LOCAL whose
    /// type names it resolves to the ERROR type HERE AND NOWHERE ELSE -- the diagnostic pass binds
    /// the same body inside `enter_type_parameters` and reports nothing, and an emit-time
    /// diagnostic reaches no one.
    ///
    /// **ONLY ONE OF THE FOUR CELLS EXERCISES THE METHOD SCOPE**, which is why any single example
    /// would declare the area fine or the feature absent:
    ///
    ///     Box<T> local  in a generic METHOD    the method scope, and the only cell that needs it
    ///     Box<T> local  in a generic TYPE      the DECLARING scope
    ///     Box<int> local in a generic METHOD   closed, needs no scope
    ///     Box<T> parameter of a generic method a signature, not a body
    ///
    /// The last three are controls and none is optional: without them a fix that entered the wrong
    /// scope, or that entered one and leaked it into the next method, passes the first row alone.
    #[test]
    fn a_local_naming_the_methods_own_type_parameter_resolves_at_emit() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { public T Value; }
                 public class Holder<TOuter> {
                     public int InType() { Box<TOuter> x = null; return x == null ? 1 : 0; }
                 }
                 public class Program {
                     public static int InMethod<T>() { Box<T> x = null; return x == null ? 2 : 0; }
                     public static int Closed<T>() { Box<int> x = null; return x == null ? 3 : 0; }
                     public static int Parameter<T>(Box<T> b) { return b == null ? 4 : 0; }
                     public static int Main() { return 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let program = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Program"))
            .expect("Program is in the image");
        for name in ["InMethod", "Closed", "Parameter"] {
            assert!(
                program
                    .methods()
                    .find(|m| m.name() == Some(name))
                    .and_then(|m| m.body())
                    .is_some(),
                "`{name}` emitted a body"
            );
        }
    }

    /// **`T[]`'s ELEMENT ACCESS TAKES THE TOKEN-CARRYING `stelem`/`ldelem`, NOT `stelem.ref`.**
    /// `T[]` is `int[]` under one instantiation and `string[]` under another, so no width-specific
    /// opcode picked at compile time is right for both. `Count<int>` storing through `stelem.ref`
    /// writes an integer where a reference is expected and faults at the next READ rather than at
    /// the store, which is why this is asserted on the emitted opcode and not on a run.
    #[test]
    fn an_array_of_a_type_parameter_stores_through_the_token_form() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Program {
                     public static int Fill<T>(T seed) { T[] a = new T[4]; a[0] = seed; return 5; }
                     public static int Main() { return 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let fill = assembly
            .type_defs()
            .find(|t| t.name().is_some_and(|n| n.name == "Program"))
            .expect("Program is in the image")
            .methods()
            .find(|m| m.name() == Some("Fill"))
            .expect("Program declares Fill");
        let body = fill.body().expect("Fill has a body");
        assert!(
            !body
                .code
                .iter()
                .any(|instruction| instruction.opcode == lamella_cil::Opcode::StelemRef),
            "a `T` element is not stored with `stelem.ref`: {:?}",
            body.code
        );
        let store = body
            .code
            .iter()
            .find_map(|instruction| match (instruction.opcode, &instruction.operand) {
                (lamella_cil::Opcode::Stelem, lamella_cil::Operand::Token(token)) => Some(*token),
                _ => None,
            })
            .expect("`a[0] = seed` lowers through the token-carrying `stelem`");
        assert_eq!(
            assembly.type_spec_signature(store),
            Some(lamella_metadata::SigType::MVar(0)),
            "the element blob is `!!0` -- the METHOD's parameter, not the declaring type's `!0`"
        );
    }

    /// **THE SPELLING EVERY REAL PROGRAM USES FOR ITS OWN TYPES, AND IT DID NOT RESOLVE.** A
    /// `Box<int>` written inside the namespace that declares `` Box`1 `` was CS0246: an
    /// instantiation's definition was looked up by its dotted name EXACTLY, never through the
    /// in-scope search a plain name gets, and the model keys a generic type by its ARITY-MANGLED
    /// name -- so searching those scopes for `Box` would have found nothing either.
    ///
    /// **THE CONTROLS ARE BOTH HALVES AND NEITHER IS OPTIONAL.** The non-generic `Plain` proves the
    /// enclosing-namespace search works at all, so its absence for the generic is not a shared
    /// cause; the QUALIFIED `App.Box<int>` proves the type is in the model and the arity is right,
    /// so the failure is the unqualified lookup and nothing else. Without them a missing type and a
    /// missing lookup are the same CS0246.
    #[test]
    fn an_unqualified_generic_name_resolves_in_its_own_namespace() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> { private T item; public Box(T v) { item = v; } public T Get() { return item; } }
                 public class Plain { private int item; public Plain(int v) { item = v; } public int Get() { return item; } }
                 public class Program {
                     static int Unqualified(Box<int> b) { return b.Get(); }
                     static int Qualified(App.Box<int> b) { return b.Get(); }
                     static int Control(Plain p) { return p.Get(); }
                     public static int Main() { return 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        assert!(
            assembly
                .type_defs()
                .any(|t| t.name().is_some_and(|n| n.name == "Box`1")),
            "the generic type the three signatures name is in the image"
        );
    }

    /// The control, and it is what makes the row above mean something: a member of a NON-generic
    /// type in the very same image still takes a `TypeRef`/`TypeDef` parent and mints no
    /// `TypeSpec` at all. A change that parented EVERY `MemberRef` on a `TypeSpec` would pass
    /// every assertion above.
    #[test]
    fn a_member_of_a_non_generic_type_takes_no_type_spec_parent() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Plain {
                     private int item;
                     public Plain(int value) { item = value; }
                     public int Get() { return item; }
                 }
                 public class Program {
                     public static int Main() { return new Plain(41).Get(); }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let members = member_refs_of(&assembly);
        assert!(
            members.iter().all(|(parent, ..)| *parent != TYPE_SPEC),
            "no member of a non-generic type is parented on a TypeSpec: {members:?}"
        );
    }

    /// **THE HALF A "SIMPLIFICATION" WOULD TAKE AWAY.** The substituted signature is right there on
    /// the bound reference and it is the obvious thing to write; `instance void .ctor(int32)`
    /// decodes cleanly, describes a method `` Box`1 `` does not declare, and nothing downstream
    /// says so. This asserts the parameter is `ELEMENT_TYPE_VAR 0` (`0x13 0x00`) and NOT
    /// `ELEMENT_TYPE_I4` (`0x08`), on the bytes, because that is where the two differ.
    #[test]
    fn an_instantiated_members_signature_is_open_not_substituted() {
        let image = image_of_gated_source(
            "namespace App {
                 public class Box<T> {
                     private T item;
                     public Box(T value) { item = value; }
                     public T Get() { return item; }
                 }
                 public class Program {
                     public static int Main() { object o = new App.Box<int>(41); return o == null ? 1 : 0; }
                 }
             }\n",
        );
        let assembly = Assembly::read(&image).expect("the image parses");
        let ctor = member_refs_of(&assembly)
            .into_iter()
            .find(|(parent, name, _)| *parent == TYPE_SPEC && name == ".ctor")
            .expect("the constructor of Box<int> is minted");
        assert_eq!(
            ctor.2,
            &[0x20, 0x01, 0x01, 0x13, 0x00],
            "the parameter is `!0`; `0x08` there would be the substituted `int32`"
        );
    }

    /// A generic STRUCT instantiates to a VALUE type, not a reference type. The two are not
    /// interchangeable in a signature: emitting `Class` for a value type decodes cleanly and boxes
    /// where nothing should be boxed, which is the quiet half of the same family as the cast hole.
    #[test]
    fn an_instantiated_generic_struct_lowers_to_a_value_type() {
        let mangled = TypeSymbol::Named(["App".into(), "Pair`1".into()].into());
        let mut tokens = Tokens::new();
        tokens.insert_type(&mangled, Token::new(0x02, 9));
        tokens.insert_struct(&mangled);

        let sig = type_sig(
            &tokens,
            &TypeSymbol::Instantiation {
                definition: ["App".into(), "Pair".into()].into(),
                arguments: [TypeSymbol::Special(SpecialType::Int32)].into(),
            },
        )
        .expect("an instantiated struct lowers");
        match sig {
            TypeSig::GenericInst { definition, .. } => {
                assert_eq!(*definition, TypeSig::ValueType(Token::new(0x02, 9)));
            }
            other => panic!("expected GENERICINST, got {other:?}"),
        }
    }

    #[test]
    fn validated_program_is_minted_only_by_a_clean_bind() {
        let no_units: &[CompilationUnit] = &[];
        let no_refs: &[Assembly] = &[];
        let imported = Model::new();
        assert!(
            ValidatedProgram::from_clean_bind(
                no_units,
                no_refs,
                &imported,
                LanguageVersion::default(),
                Vec::new(),
                false,
            )
            .is_some()
        );
        assert!(
            ValidatedProgram::from_clean_bind(
                no_units,
                no_refs,
                &imported,
                LanguageVersion::default(),
                Vec::new(),
                true,
            )
            .is_none()
        );
    }

    #[test]
    fn an_object_initializer_emits_a_store_per_member_and_leaves_the_object() {
        let unit = parse_compilation_unit(
            "namespace App { \
               public class Inner { public int G; } \
               public class C { \
                 public int F; \
                 private int p; \
                 public int P { get { return p; } set { p = value; } } \
                 public Inner N; \
                 public static C Make() { return new C { F = 1, P = 2, N = { G = 3 } }; } \
               } }",
        )
        .unit;

        let result = compile(
            &unit,
            "app.dll",
            "app",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp3,
        );
        assert!(
            result.diagnostics.is_empty(),
            "an object initializer should compile clean at C# 3: {:?}",
            result.diagnostics
        );
        let with_initializer = body_of(&result.image.expect("an image"), "Make");

        let control_unit = parse_compilation_unit(
            "namespace App { \
               public class Inner { public int G; } \
               public class C { \
                 public int F; \
                 private int p; \
                 public int P { get { return p; } set { p = value; } } \
                 public Inner N; \
                 public static C Make() { return new C(); } \
               } }",
        )
        .unit;
        let control = compile(
            &control_unit,
            "app.dll",
            "app",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp3,
        );
        let without = body_of(&control.image.expect("an image"), "Make");

        assert!(
            with_initializer > without,
            "the initializer must emit a store per member: body was {with_initializer} bytes \
             with it and {without} without -- equal means the members were dropped"
        );
    }

    /// The IL byte length of the named method in `image`, for comparing two emissions of one
    /// program shape.
    fn body_of(image: &[u8], method: &str) -> usize {
        let assembly = Assembly::read(image).expect("the reader parses the image");
        assembly
            .type_defs()
            .flat_map(|ty| ty.methods().collect::<Vec<_>>())
            .find(|m| m.name() == Some(method))
            .and_then(|m| m.body())
            .map(|body| body.code.len())
            .unwrap_or_else(|| panic!("no body for {method}"))
    }

    #[test]
    fn event_attributes_stay_on_the_event_and_its_declared_accessors() {
        let source = r#"
            namespace System { public class Attribute { } }
            class MarkAttribute : System.Attribute { public MarkAttribute(int code) { } }
            delegate void Handler();
            interface ISource { event Handler Signal; }
            class Source : ISource {
                [Mark(17)] public event Handler Signal {
                    [Mark(23)] add { }
                    [Mark(29)] remove { }
                }
                [Mark(31)] event Handler ISource.Signal {
                    [Mark(37)] add { }
                    [Mark(41)] remove { }
                }
                [Mark(43)] public static event Handler Static {
                    [Mark(47)] add { }
                    [Mark(53)] remove { }
                }
                [Mark(59)] public event Handler East, West;
            }
        "#;
        let result = compile_unit(&parse_compilation_unit(source).unit, "events.dll", "events");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("valid metadata");
        let source = assembly.find_type("", "Source").expect("Source");
        for (name, code) in [
            ("add_Signal", 23i32), ("remove_Signal", 29),
            ("ISource.add_Signal", 37), ("ISource.remove_Signal", 41),
            ("add_Static", 47), ("remove_Static", 53),
        ] {
            let method = source.methods().find(|method| method.name() == Some(name)).expect(name);
            let blobs: Vec<Vec<u8>> = method.custom_attributes().map(|a| a.value.to_vec()).collect();
            let mut expected = alloc::vec![1, 0];
            expected.extend_from_slice(&code.to_le_bytes());
            expected.extend_from_slice(&[0, 0]);
            assert_eq!(blobs, alloc::vec![expected], "{name}");
        }
        for (index, code) in [17i32, 31, 43, 59, 59].into_iter().enumerate() {
            // The interface declares the first Event row.
            let token = Token::new(lamella_metadata::tables::table::EVENT, index as u32 + 2);
            let blobs: Vec<Vec<u8>> = assembly.custom_attributes(token).map(|a| a.value.to_vec()).collect();
            let mut expected = alloc::vec![1, 0];
            expected.extend_from_slice(&code.to_le_bytes());
            expected.extend_from_slice(&[0, 0]);
            assert_eq!(blobs, alloc::vec![expected], "event {index}");
        }
    }

    #[test]
    fn pointer_offsets_keep_scaling_width_without_overflow_checks() {
        use Opcode::{Add, AddOvf, AddOvfUn, ConvI, ConvI8, ConvOvfU8, ConvU, ConvU8,
                     Mul, MulOvf, MulOvfUn, Sub, SubOvfUn};

        for offset in ["int", "uint", "long", "ulong"] {
            for checked in [true, false] {
                let context = if checked { "checked" } else { "unchecked" };
                let source = format!(
                    "unsafe class PointerMath {{ \
                         public static long* Add(long* p, {offset} n) {{ return {context}(p + n); }} \
                         public static long* Reverse(long* p, {offset} n) {{ return {context}(n + p); }} \
                         public static long* Sub(long* p, {offset} n) {{ return {context}(p - n); }} \
                     }}"
                );
                let result = compile_unit(&parse_compilation_unit(&source).unit, "p.dll", "p");
                assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
                assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
                let image = result.image.expect("an image");
                let assembly = Assembly::read(&image).expect("valid assembly");
                let owner = assembly.find_type("", "PointerMath").expect("PointerMath");
                for name in ["Add", "Reverse", "Sub"] {
                    let method = owner.methods().find(|method| method.name() == Some(name)).expect("method");
                    let body = method.body().expect("method body");
                    let arithmetic: Vec<Opcode> = body.code.iter().map(|i| i.opcode).filter(|opcode| matches!(
                        opcode, Add | AddOvf | AddOvfUn | Sub | SubOvfUn | Mul | MulOvf | MulOvfUn
                            | ConvI | ConvI8 | ConvU | ConvU8 | ConvOvfU8
                    )).collect();
                    let mut expected = match offset {
                        "int" => alloc::vec![ConvI, Mul],
                        "uint" => alloc::vec![ConvU8, ConvI8, Mul, ConvI],
                        "long" => alloc::vec![ConvI8, Mul, ConvI],
                        "ulong" => alloc::vec![ConvI8, Mul, ConvU],
                        _ => unreachable!(),
                    };
                    expected.push(if name == "Sub" { Sub } else { Add });
                    assert_eq!(arithmetic, expected, "{offset} {context} {name}");
                    let arguments: Vec<u16> = body.code.iter().filter_map(|instruction| match instruction {
                        Instruction { opcode: Opcode::Ldarg, operand: Operand::Variable(slot) } => Some(*slot),
                        _ => None,
                    }).collect();
                    let expected_arguments = if name == "Reverse" { [1, 0] } else { [0, 1] };
                    assert_eq!(arguments, expected_arguments, "{offset} {context} {name}");
                }
            }
        }
    }

    #[test]
    fn pointer_offsets_leave_integer_subexpressions_checked() {
        let source = "unsafe class PointerMath { \
            public static int* Add(int* p, int n) { return checked((n + 1) + p); } \
            public static int* Narrow(int* p, long n) { return checked((int)n + p); } }";
        let result = compile_unit(&parse_compilation_unit(source).unit, "p.dll", "p");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("valid assembly");
        let owner = assembly.find_type("", "PointerMath").expect("PointerMath");
        for (name, first) in [("Add", Opcode::AddOvf), ("Narrow", Opcode::ConvOvfI4)] {
            let method = owner.methods().find(|method| method.name() == Some(name)).expect("method");
            let body = method.body().expect("method body");
            let operations: Vec<Opcode> = body.code.iter().map(|i| i.opcode).filter(|opcode| matches!(
                opcode, Opcode::Add | Opcode::AddOvf | Opcode::AddOvfUn
                    | Opcode::Mul | Opcode::MulOvf | Opcode::MulOvfUn | Opcode::ConvOvfI4
            )).collect();
            assert_eq!(operations, [first, Opcode::Mul, Opcode::Add], "{name}");
        }
    }

    #[test]
    fn using_alias_scope_controls_the_emitted_constant() {
        let harbor = "namespace Harbor { public class Beacon { public const int Code = 29; } \
                      public class Marker { public const int Code = 29; } \
                      public class Base { public class Pick { public const int Code = 31; } } }";
        for (source, expected) in [
            ("using Pick = Harbor.Beacon; namespace Home { \
                class Pick { public const int Code = 31; } \
                class Reader { public static int Read() { return Pick.Code; } } }", 31),
            ("namespace Home { using Pick = Harbor.Beacon; namespace Nested { \
                class Pick { public const int Code = 31; } \
                class Reader { public static int Read() { return Pick.Code; } } } }", 31),
            ("class Pick { public const int Code = 31; } \
                namespace Home { using Pick = Harbor.Beacon; \
                class Reader { public static int Read() { return Pick.Code; } } }", 29),
            ("namespace Home { class Pick { public const int Code = 31; } \
                namespace Nested { using Pick = Harbor.Beacon; \
                class Reader { public static int Read() { return Pick.Code; } } } }", 29),
            ("using Pick = Harbor; namespace Home { class Pick { \
                public class Marker { public const int Code = 31; } } \
                class Reader { public static int Read() { return Pick.Marker.Code; } } }", 31),
            ("using Pick = Harbor; namespace Home { namespace Pick { \
                public class Marker { public const int Code = 31; } } \
                class Reader { public static int Read() { return Pick.Marker.Code; } } }", 31),
            ("using Route = Harbor; namespace Home { class Route { \
                public class Beacon { public const int Code = 31; } } \
                class Reader { public static int Read() { return Route::Beacon.Code; } } }", 29),
            ("namespace Home { using Pick = Harbor.Beacon; \
                class Reader : Harbor.Base { public static int Read() { return Pick.Code; } } }", 31),
        ] {
            let source = format!("{source} {harbor}");
            let options = LexOptions { version: LanguageVersion::CSharp2, ..LexOptions::default() };
            let result = compile_sources_with(&[(&source, "alias.cs")], "alias.dll", "alias", &[], false, options);
            assert!(result.diagnostics.iter().all(Vec::is_empty), "{source}: {:?}", result.diagnostics);
            assert!(result.emit_error.is_none(), "{source}: {:?}", result.emit_error);
            let image = result.image.expect("an image");
            let assembly = Assembly::read(&image).expect("valid assembly");
            let method = assembly.type_defs().flat_map(|ty| ty.methods().collect::<Vec<_>>())
                .find(|method| method.name() == Some("Read")).expect("Read method");
            let body = method.body().expect("Read body");
            let instructions = &body.code;
            let constants: Vec<i32> = instructions.iter().filter_map(|instruction| match instruction.operand {
                Operand::Int32(value) if instruction.opcode == Opcode::LdcI4 => Some(value),
                _ => None,
            }).collect();
            assert_eq!(constants, [expected], "{source}: {instructions:?}");
        }
    }

    #[test]
    fn using_alias_scopes_survive_partial_file_contexts() {
        use lamella_metadata::SigType;

        let a = "using Pick = Harbor.Beacon; \
                 namespace Harbor { public class Beacon { public const int Code = 29; } } \
                 namespace Home { public class Pick { public const int Code = 31; } \
                     namespace Nested { public partial class Reader { \
                         public Pick AField; public int a = Pick.Code; \
                         public Pick AMethod(Pick value) { return value; } \
                         public static int A() { return Pick.Code; } } } }";
        let b = "namespace Home.Nested { using Pick = Harbor.Beacon; \
                     public partial class Reader { public Pick BField; public int b = Pick.Code; \
                         public Pick BMethod(Pick value) { return value; } \
                         public static int B() { return Pick.Code; } } }";
        for sources in [[(a, "a.cs"), (b, "b.cs")], [(b, "b.cs"), (a, "a.cs")]] {
            let options = LexOptions { version: LanguageVersion::CSharp2, ..LexOptions::default() };
            let result = compile_sources_with(&sources, "alias.dll", "alias", &[], false, options);
            assert!(result.diagnostics.iter().all(Vec::is_empty), "{:?}", result.diagnostics);
            assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
            let image = result.image.expect("an image");
            let assembly = Assembly::read(&image).expect("valid assembly");
            let reader = assembly.find_type("Home.Nested", "Reader").expect("Reader");
            for (field, method, namespace, name) in [
                ("AField", "AMethod", "Home", "Pick"),
                ("BField", "BMethod", "Harbor", "Beacon"),
            ] {
                let target = assembly.find_type(namespace, name).expect("target type");
                let expected = SigType::Class(target.token());
                let field = reader.fields().find(|item| item.name() == Some(field)).expect("field");
                assert_eq!(field.signature().expect("field signature"), expected);
                let method = reader.methods().find(|item| item.name() == Some(method)).expect("method");
                let signature = method.signature().expect("method signature");
                assert_eq!(signature.return_type, expected);
                assert_eq!(signature.parameters, [expected]);
            }
            for (method, expected) in [("A", alloc::vec![31]), ("B", alloc::vec![29]), (".ctor", alloc::vec![29, 31])] {
                let method = reader.methods().find(|item| item.name() == Some(method)).expect("method");
                let body = method.body().expect("body");
                let mut constants: Vec<i32> = body.code.iter().filter_map(|instruction| match instruction.operand {
                    Operand::Int32(value) if instruction.opcode == Opcode::LdcI4 => Some(value),
                    _ => None,
                }).collect();
                constants.sort_unstable();
                assert_eq!(constants, expected, "{:?}", method.name());
            }
        }
    }

    #[test]
    fn compiles_a_method_to_a_round_trippable_dll() {
        let unit = parse_compilation_unit(
            "namespace App { public class Program { \
                public static int Answer() { return 42; } \
                public static int Add(int a, int b) { return a + b; } \
                public static int Square(int n) { int r = n * n; return r; } \
             } }",
        )
        .unit;

        let result = compile_unit(&unit, "app.dll", "app");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");

        let pe = lamella_metadata::pe::PeImage::parse(&image).expect("valid PE");
        assert_eq!(pe.cli_header_rva(), lamella_pe::pe::TEXT_RVA);
        assert!(lamella_metadata::image::MetadataImage::read(&image).is_ok());
    }

    #[test]
    fn assembly_flags_algid_culture_are_consumed_into_the_assembly_row() {
        let unit = parse_compilation_unit(
            "[assembly: System.Reflection.AssemblyFlags(0x100u)] \
             [assembly: System.Reflection.AssemblyAlgorithmId(0x8004u)] \
             [assembly: System.Reflection.AssemblyCulture(\"en-US\")] \
             namespace System { public class Attribute { } } \
             namespace System.Reflection { \
                 public class AssemblyFlagsAttribute : System.Attribute { \
                     public AssemblyFlagsAttribute(uint flags) { } } \
                 public class AssemblyAlgorithmIdAttribute : System.Attribute { \
                     public AssemblyAlgorithmIdAttribute(uint id) { } } \
                 public class AssemblyCultureAttribute : System.Attribute { \
                     public AssemblyCultureAttribute(string culture) { } } } \
             class C { static int Main() { return 0; } }",
        )
        .unit;
        let result = compile_unit(&unit, "attrs.dll", "attrs");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        // Exercise the literal fallback separately because compilation checks
        // the class of every assembly attribute before it emits the image.
        let mut literals = ImageBuilder::new("attrs.dll", "attrs");
        for section in &unit.global_attributes {
            for attribute in &section.attributes {
                write_assembly_field(&mut literals, attribute, None).expect("a manifest field");
            }
        }
        for image in [result.image.expect("an image"), literals.finish(Token(0), true)] {
            let assembly = Assembly::read(&image).expect("the reader parses the image");
            assert_eq!(assembly.assembly_flags(), 0x100);
            assert_eq!(assembly.assembly_hash_algorithm(), 0x8004);
            assert_eq!(assembly.assembly_culture(), Some("en-US"));
        }
    }

    #[test]
    fn referenced_exception_carries_its_base_chain() {
        let refs = parse_compilation_unit(
            "namespace System { \
                public class Exception { } \
                public class SystemException : Exception { } \
                public class ArithmeticException : SystemException { } \
                public class DivideByZeroException : ArithmeticException { } }",
        )
        .unit;
        let ref_image = compile_unit(&refs, "refs.dll", "refs")
            .image
            .expect("ref image");
        let reference = Assembly::read(&ref_image).expect("ref assembly");

        let program = parse_compilation_unit(
            "public class P { public object M() { \
                return new System.DivideByZeroException(); } }",
        )
        .unit;
        let compiled =
            compile_unit_with_references(&program, "p.dll", "p", core::slice::from_ref(&reference));
        assert!(compiled.diagnostics.is_empty(), "{:?}", compiled.diagnostics);
        let image = compiled
            .image
            .unwrap_or_else(|| panic!("program image; emit_error = {:?}", compiled.emit_error));
        let assembly = Assembly::read(&image).expect("program assembly");

        let token = (1..)
            .map_while(|index| assembly.type_ref(index).map(|t| (index, t)))
            .find(|(_, t)| {
                t.name()
                    .is_some_and(|n| n.namespace == "System" && n.name == "DivideByZeroException")
            })
            .map(|(index, _)| Token::new(TYPE_REF, index))
            .expect("a DivideByZeroException TypeRef");
        assert_eq!(
            assembly.exception_base_chain(token),
            Some(alloc::vec![
                exception_tag_for_name("System", "DivideByZeroException"),
                exception_tag_for_name("System", "ArithmeticException"),
                exception_tag_for_name("System", "SystemException"),
                exception_tag_for_name("System", "Exception"),
            ])
        );
    }

    #[test]
    fn synthesized_ctor_chains_to_a_referenced_base_not_object() {
        let refs = parse_compilation_unit(
            "namespace Lib { public class Base { public int X; public Base() { X = 42; } } }",
        )
        .unit;
        let ref_image = compile_unit(&refs, "lib.dll", "lib").image.expect("ref image");
        let reference = Assembly::read(&ref_image).expect("ref assembly");

        let program = parse_compilation_unit("public class Derived : Lib.Base { }").unit;
        let compiled =
            compile_unit_with_references(&program, "p.dll", "p", core::slice::from_ref(&reference));
        assert!(compiled.diagnostics.is_empty(), "{:?}", compiled.diagnostics);
        let image = compiled
            .image
            .unwrap_or_else(|| panic!("program image; emit_error = {:?}", compiled.emit_error));
        let assembly = Assembly::read(&image).expect("program assembly");

        let chains_to_base = assembly.member_refs().any(|member| {
            member.name() == Some(".ctor") && {
                let parent = member.parent();
                parent.table() == TYPE_REF
                    && assembly
                        .type_ref(parent.row())
                        .and_then(|type_ref| type_ref.name())
                        .is_some_and(|name| name.namespace == "Lib" && name.name == "Base")
            }
        });
        assert!(
            chains_to_base,
            "the synthesized constructor must chain to Lib.Base::.ctor, not System.Object::.ctor"
        );
    }

    #[test]
    fn type_spec_signature_decodes_a_2d_array() {
        let unit = parse_compilation_unit(
            "class Program { static int Main() { int[,] m = new int[2, 3]; \
                m[0, 0] = 42; return m[0, 0]; } }",
        )
        .unit;
        let result = compile_unit(&unit, "arr2d.dll", "arr2d");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");

        let get = assembly
            .member_refs()
            .find(|member| member.name() == Some("Get"))
            .expect("a Get member reference");
        let spec = get.parent();
        let sig = assembly
            .type_spec_signature(spec)
            .expect("the TypeSpec signature decodes");
        match sig {
            lamella_metadata::signature::SigType::Array { element, rank } => {
                assert_eq!(rank, 2);
                assert!(
                    matches!(*element, lamella_metadata::signature::SigType::I4),
                    "element was {element:?}"
                );
            }
            other => panic!("expected SigType::Array, got {other:?}"),
        }
    }

    #[test]
    fn a_rectangular_array_local_slot_keeps_its_rank() {
        let unit = parse_compilation_unit(
            "class Program { static int Main() { int[,] m = new int[2, 3]; \
                m[0, 0] = 42; return m[0, 0]; } }",
        )
        .unit;
        let result = compile_unit(&unit, "arr2dlocal.dll", "arr2dlocal");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let main = assembly
            .find_type("", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("Main"))
            .expect("the Main method");
        let locals = main.local_variables();
        let slot = locals.first().expect("Main declares the m local");
        match slot {
            lamella_metadata::signature::SigType::Array { element, rank } => {
                assert_eq!(*rank, 2, "the `int[,]` local slot must be rank 2");
                assert!(
                    matches!(**element, lamella_metadata::signature::SigType::I4),
                    "element was {element:?}"
                );
            }
            other => panic!("expected the local slot to be SigType::Array {{ rank: 2 }}, got {other:?}"),
        }
    }

    /// The `fixed` statement's holder slot must be `pinned` in the emitted local-variable
    /// signature AND that constraint must survive the metadata READ -- the producer and the
    /// consumer, in one assertion, because a `pinned` byte the reader discards is worth exactly
    /// as much as one never written.
    ///
    /// Why the pin is the whole statement: `fixed` hands the program a `T*`, and an unmanaged
    /// pointer is NOT reported to the garbage collector (ECMA-335: `ELEMENT_TYPE_PTR` is not a
    /// GC-tracked type). So on a MOVING collector the only thing keeping that pointer valid is
    /// the array not moving, and the only thing that says so is this constraint.
    ///
    /// The pointer slot is asserted UNPINNED in the same breath: a fix that pins every slot in a
    /// method containing `fixed` would satisfy the first half and quietly defeat compaction.
    #[test]
    fn a_fixed_statements_holder_slot_is_pinned_and_the_pointer_slot_is_not() {
        use lamella_metadata::signature::SigType;
        let unit = parse_compilation_unit(
            "class Program { static unsafe int Main() { int[] arr = new int[4]; \
                 fixed (int* p = arr) { p[0] = 42; } return arr[0]; } }",
        )
        .unit;
        let result = compile_unit(&unit, "pinned.dll", "pinned");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let main = assembly
            .find_type("", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("Main"))
            .expect("the Main method");
        let slots = main.local_variable_slots();

        let pinned: Vec<_> = slots.iter().filter(|slot| slot.pinned).collect();
        assert!(
            !pinned.is_empty(),
            "the `fixed` holder slot must report `pinned`; slots were {slots:?}"
        );
        for slot in &pinned {
            assert!(
                matches!(slot.ty, SigType::SzArray(_) | SigType::ByRef(_)),
                "a pinned slot must hold something the collector can pin, got {:?}",
                slot.ty
            );
        }
        let pointer_slots: Vec<_> = slots
            .iter()
            .filter(|slot| matches!(slot.ty, SigType::Pointer(_)))
            .collect();
        assert!(
            !pointer_slots.is_empty(),
            "Main declares the `int* p` local; slots were {slots:?}"
        );
        for slot in pointer_slots {
            assert!(!slot.pinned, "the pointer slot must not be pinned: {slot:?}");
        }
    }

    /// TWO INSTANTIATIONS OF ONE NESTED TYPE ARE TWO TYPES, and neither converts to the other.
    ///
    /// **THIS IS THE HALF THAT MADE THE PARSE SAFE TO LAND, AND WITHOUT IT THE PARSE IS A
    /// MISCOMPILE.** Until `Box<int>.Cursor` could be written at all, a nested type was nameable
    /// only from INSIDE its enclosing type, where its arguments are never in question -- so no
    /// program could hold two instantiations of one nested type and assign between them. Accepting
    /// the name while the binder built the OPEN definition from it would have made both
    /// `` Box`1.Cursor ``, accepted the assignment, and stored a `Cursor<int>` into a
    /// `Cursor<string>` slot.
    ///
    ///
    /// **ASSERTED THROUGH A REFUSAL, BECAUSE A CLEAN COMPILE CANNOT SEE THIS.** A resolution that
    /// dropped the enclosing argument still compiles -- it just names a different type, and every
    /// use inside the declaration agrees with itself. The witness is a caller in another
    /// instantiation: if `Make()` returned anything but `Box<int>.Pair<string>`, the assignment
    /// below would either be accepted or refused with a different pair of names.
    ///
    #[test]
    fn a_nested_generic_named_bare_takes_its_enclosing_type_s_arguments() {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let source = "public class Box<T> { \
                 public class Pair<U> { public U b; } \
                 public Pair<string> Make() { return new Pair<string>(); } } \
             class Program { static int Main() { \
                 Box<INSTANTIATION>.Pair<string> q = new Box<int>().Make(); \
                 return q.b == null ? 0 : 1; } }";

        let unit = parse_compilation_unit_with(&source.replace("INSTANTIATION", "int"), options.clone())
            .unit;
        let result = compile(
            &unit,
            "bare.dll",
            "bare",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);

        let unit = parse_compilation_unit_with(&source.replace("INSTANTIATION", "long"), options).unit;
        let result = compile(
            &unit,
            "bare2.dll",
            "bare2",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        let errors: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_error())
            .collect();
        assert_eq!(errors.len(), 1, "{:?}", result.diagnostics);
        assert_eq!(errors[0].code, 29);
        assert_eq!(
            &*errors[0].message,
            "Cannot implicitly convert type 'Box<int>.Pair<string>' to 'Box<long>.Pair<string>'"
        );
    }

    #[test]
    fn two_instantiations_of_one_nested_type_do_not_convert() {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let unit = parse_compilation_unit_with(
            "public class Box<T> { public struct Cursor { public int n; } }              class Program { static int Main() {                  Box<int>.Cursor a = new Box<int>.Cursor();                  Box<string>.Cursor b = a;                  return b.n; } }",
            options.clone(),
        )
        .unit;
        let result = compile(
            &unit,
            "id.dll",
            "id",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        let errors: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_error())
            .collect();
        assert_eq!(errors.len(), 1, "{:?}", result.diagnostics);
        assert_eq!(errors[0].code, 29);
        assert_eq!(
            &*errors[0].message,
            "Cannot implicitly convert type 'Box<int>.Cursor' to 'Box<string>.Cursor'"
        );
        assert!(result.image.is_none(), "an errored compilation emits nothing");

        let same = parse_compilation_unit_with(
            "public class Box<T> { public struct Cursor { public int n; } }              class Program { static int Main() {                  Box<int>.Cursor a = new Box<int>.Cursor();                  Box<int>.Cursor b = a;                  return b.n; } }",
            options,
        )
        .unit;
        let result = compile(
            &same,
            "id2.dll",
            "id2",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn a_nested_type_carries_its_enclosing_type_s_parameters() {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let unit = parse_compilation_unit_with(
            "public class Box<T> { \
                 public struct Cursor { public T held; } \
                 public class Pair<U> { public T first; public U second; } \
                 public struct Ring { public struct Hub { public T deep; } } } \
             public class Plain { public struct Inner { public int n; } }",
            options,
        )
        .unit;
        let result = compile(
            &unit,
            "n.dll",
            "n",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let parameters_of = |name: &str| -> Vec<String> {
            let ty = assembly
                .find_type("", name)
                .unwrap_or_else(|| panic!("type {name} is missing"));
            let owner = ty.token().row() << 1;
            let mut found: Vec<(u32, String)> = assembly
                .generic_params()
                .filter(|(_, _, parameter_owner, _)| *parameter_owner == owner)
                .map(|(number, _, _, parameter_name)| {
                    (number, parameter_name.unwrap_or_default().to_string())
                })
                .collect();
            found.sort_by_key(|(number, _)| *number);
            found.into_iter().map(|(_, name)| name).collect()
        };
        assert_eq!(parameters_of("Box`1"), ["T"]);
        assert_eq!(parameters_of("Cursor"), ["T"]);
        assert_eq!(parameters_of("Pair`1"), ["T", "U"]);
        assert_eq!(parameters_of("Hub"), ["T"]);
        assert_eq!(parameters_of("Inner"), Vec::<String>::new());
    }

    #[test]
    fn a_property_accessor_takes_the_accessibility_the_language_gives_it() {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let unit = parse_compilation_unit_with(
            "class C { int f; \
                 private int Priv { get { return f; } set { f = value; } } \
                 internal int Int { get { return f; } set { f = value; } } \
                 protected int Prot { get { return f; } set { f = value; } } \
                 public int Pub { get { return f; } set { f = value; } } \
                 public int Narrowed { get { return f; } private set { f = value; } } \
                 protected internal int Both { get { return f; } internal set { f = value; } } }",
            options,
        )
        .unit;
        let result = compile(
            &unit,
            "a.dll",
            "a",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "C").expect("the C type");
        let access_of = |name: &str| -> u32 {
            ty.methods()
                .find(|method| method.name() == Some(name))
                .unwrap_or_else(|| panic!("method {name} is missing"))
                .flags()
                & 0x0007
        };
        const PRIVATE: u32 = 0x0001;
        const ASSEMBLY: u32 = 0x0003;
        const FAMILY: u32 = 0x0004;
        const FAM_OR_ASSEM: u32 = 0x0005;
        const PUBLIC: u32 = 0x0006;
        for (property, expected) in [
            ("Priv", PRIVATE),
            ("Int", ASSEMBLY),
            ("Prot", FAMILY),
            ("Pub", PUBLIC),
        ] {
            assert_eq!(access_of(&alloc::format!("get_{property}")), expected, "get_{property}");
            assert_eq!(access_of(&alloc::format!("set_{property}")), expected, "set_{property}");
        }
        assert_eq!(access_of("get_Narrowed"), PUBLIC);
        assert_eq!(access_of("set_Narrowed"), PRIVATE);
        assert_eq!(access_of("get_Both"), FAM_OR_ASSEM);
        assert_eq!(access_of("set_Both"), ASSEMBLY);
    }

    #[test]
    fn an_auto_property_gets_a_backing_field_and_two_synthesized_accessors() {
        use lamella_cil::Opcode;
        let unit = parse_compilation_unit(
            "class C { public int Value { get; set; } \
                 public static int Count { get; set; } \
                 int m; public int Manual { get { return m; } set { m = value; } } }",
        )
        .unit;
        let result = compile(
            &unit,
            "ap.dll",
            "ap",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp3,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "C").expect("the C type");

        const GENERATED: &str = "System.Runtime.CompilerServices.CompilerGeneratedAttribute";
        const BROWSABLE: &str = "System.Diagnostics.DebuggerBrowsableAttribute";

        let field_named = |name: &str| {
            ty.fields()
                .find(|field| field.name() == Some(name))
                .unwrap_or_else(|| panic!("field {name} is missing"))
        };
        let value_field = field_named("<Value>k__BackingField");
        assert_eq!(value_field.flags() & 0x0007, u32::from(FIELD_PRIVATE));
        assert!(
            !value_field.is_static(),
            "an instance property's backing field is an instance one"
        );
        assert_eq!(
            attribute_names_on(&assembly, value_field.token()),
            [BROWSABLE, GENERATED]
        );
        assert!(
            field_named("<Count>k__BackingField").is_static(),
            "a static property's backing field is static"
        );
        assert!(
            ty.fields()
                .all(|field| field.name() != Some("<Manual>k__BackingField")),
            "a property with written accessors gets NO backing field"
        );

        let opcodes = |name: &str| -> Vec<Opcode> {
            ty.methods()
                .find(|method| method.name() == Some(name))
                .unwrap_or_else(|| panic!("method {name} is missing"))
                .body()
                .unwrap_or_else(|| panic!("method {name} has no body"))
                .code
                .iter()
                .map(|instruction| instruction.opcode)
                .collect()
        };
        assert_eq!(
            opcodes("get_Value"),
            [Opcode::Ldarg, Opcode::Ldfld, Opcode::Ret]
        );
        assert_eq!(
            opcodes("set_Value"),
            [Opcode::Ldarg, Opcode::Ldarg, Opcode::Stfld, Opcode::Ret]
        );
        assert_eq!(opcodes("get_Count"), [Opcode::Ldsfld, Opcode::Ret]);
        assert_eq!(
            opcodes("set_Count"),
            [Opcode::Ldarg, Opcode::Stsfld, Opcode::Ret]
        );

        for accessor in ["get_Value", "set_Value", "get_Count", "set_Count"] {
            let method = ty
                .methods()
                .find(|method| method.name() == Some(accessor))
                .expect("the accessor");
            assert_eq!(
                attribute_names_on(&assembly, method.token()),
                [GENERATED],
                "{accessor} is compiler-written and says so"
            );
            assert_ne!(
                method.flags() & u32::from(SPECIAL_NAME),
                0,
                "{accessor} is an accessor, so it is specialname"
            );
        }
        assert_eq!(
            attribute_names_on(
                &assembly,
                ty.methods()
                    .find(|method| method.name() == Some("get_Manual"))
                    .expect("get_Manual")
                    .token()
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_exception_filter_becomes_a_filter_clause_that_carries_no_type() {
        use lamella_cil::{EhKind, Opcode};
        let unit = parse_compilation_unit(
            "namespace System { public class Exception { } } \
             class Program { static int n; public static void Main() { \
                 try { n = 1; } \
                 catch (System.Exception e) when (e != null) { n = n + 2; } \
                 catch (System.Exception) { n = 3; } } }",
        )
        .unit;
        let result = compile(
            &unit,
            "ef.dll",
            "ef",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp6,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let main = assembly
            .find_type("", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("Main"))
            .expect("the Main method");
        let body = main.body().expect("Main has a method body");
        assert_eq!(body.handlers.len(), 2, "one filtered clause and one typed one");

        let EhKind::Filter { filter_start } = body.handlers[0].kind else {
            panic!("the first clause is filtered, got {:?}", body.handlers[0].kind);
        };
        assert!(
            matches!(body.handlers[1].kind, EhKind::Catch(_)),
            "the control clause is an ordinary typed catch, got {:?}",
            body.handlers[1].kind
        );
        let handler_start = body.handlers[0].handler_range.start;
        assert!(
            filter_start < handler_start,
            "the filter runs before the handler it guards"
        );
        assert_eq!(
            body.code[handler_start as usize - 1].opcode,
            Opcode::Endfilter,
            "the instruction before the handler is the filter's verdict"
        );
        assert_eq!(body.code[filter_start as usize].opcode, Opcode::Isinst);
        assert_eq!(body.code[handler_start as usize].opcode, Opcode::Pop);
        assert_eq!(
            body.code[body.handlers[1].handler_range.start as usize].opcode,
            Opcode::Pop,
            "the control catch is unnamed, so it discards too -- see the named case in the gate"
        );
    }

    #[test]
    fn a_readonly_auto_property_gets_an_initonly_field_and_no_setter() {
        use lamella_cil::Opcode;
        let unit = parse_compilation_unit(
            "class C { public int Only { get; } \
                 public int Writable { get; set; } \
                 public static int Shared { get; } \
                 int m = 7; public int Manual { get { return m; } } }",
        )
        .unit;
        let result = compile(
            &unit,
            "ro.dll",
            "ro",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp6,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "C").expect("the C type");
        let field_named = |name: &str| {
            ty.fields()
                .find(|field| field.name() == Some(name))
                .unwrap_or_else(|| panic!("field {name} is missing"))
        };
        let initonly = |name: &str| field_named(name).flags() & u32::from(FIELD_INITONLY) != 0;
        assert!(initonly("<Only>k__BackingField"), "`{{ get; }}` is write-once");
        assert!(
            initonly("<Shared>k__BackingField"),
            "and so is the static spelling of it"
        );
        assert!(
            !initonly("<Writable>k__BackingField"),
            "`{{ get; set; }}` has a setter, so its field is not initonly"
        );
        assert!(
            ty.fields()
                .all(|field| field.name() != Some("<Manual>k__BackingField")),
            "a getter-only property with a WRITTEN body is not an auto-property"
        );
        let method = |name: &str| ty.methods().find(|method| method.name() == Some(name));
        assert!(
            method("set_Only").is_none(),
            "there is no setter to synthesize, and emitting one would make the property writable"
        );
        assert!(method("set_Writable").is_some(), "the control still has one");
        assert_eq!(
            method("get_Only")
                .expect("get_Only")
                .body()
                .expect("a body")
                .code
                .iter()
                .map(|instruction| instruction.opcode)
                .collect::<Vec<_>>(),
            [Opcode::Ldarg, Opcode::Ldfld, Opcode::Ret]
        );
    }

    #[test]
    fn an_auto_property_initializer_stores_to_the_backing_field_in_declaration_order() {
        use lamella_cil::Opcode;
        let unit = parse_compilation_unit(
            "class C { public int A { get; set; } = 1; public int F = 2; \
                 public int B { get; } = 3; public static int S { get; } = 4; }",
        )
        .unit;
        let result = compile(
            &unit,
            "api.dll",
            "api",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp6,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "C").expect("the C type");
        assert_eq!(
            ty.fields().filter_map(|field| field.name()).collect::<Vec<_>>(),
            [
                "<A>k__BackingField",
                "F",
                "<B>k__BackingField",
                "<S>k__BackingField",
            ]
        );
        let opcodes = |name: &str| -> Vec<Opcode> {
            ty.methods()
                .find(|method| method.name() == Some(name))
                .unwrap_or_else(|| panic!("method {name} is missing"))
                .body()
                .unwrap_or_else(|| panic!("method {name} has no body"))
                .code
                .iter()
                .map(|instruction| instruction.opcode)
                .collect()
        };
        assert_eq!(
            opcodes(".ctor"),
            [
                Opcode::Ldarg,
                Opcode::LdcI4,
                Opcode::Stfld,
                Opcode::Ldarg,
                Opcode::LdcI4,
                Opcode::Stfld,
                Opcode::Ldarg,
                Opcode::LdcI4,
                Opcode::Stfld,
                Opcode::Ldarg,
                Opcode::Call,
                Opcode::Ret,
            ]
        );
        assert_eq!(
            opcodes(".cctor"),
            [Opcode::LdcI4, Opcode::Stsfld, Opcode::Ret]
        );
    }

    #[test]
    fn a_generic_auto_property_reaches_its_field_through_a_type_spec() {
        use lamella_cil::Operand;
        let options = LexOptions {
            version: LanguageVersion::CSharp3,
            ..LexOptions::default()
        };
        let unit =
            parse_compilation_unit_with("class Bag<T> { public T Item { get; set; } }", options)
                .unit;
        let result = compile(
            &unit,
            "b.dll",
            "b",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp3,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "Bag`1").expect("the Bag type");
        for accessor in ["get_Item", "set_Item"] {
            let code = ty
                .methods()
                .find(|method| method.name() == Some(accessor))
                .expect("the accessor")
                .body()
                .expect("a body")
                .code;
            let field = code
                .iter()
                .find_map(|instruction| match instruction.operand {
                    Operand::Token(token) => Some(token),
                    _ => None,
                })
                .expect("a field operand");
            assert_eq!(
                field.table(),
                lamella_metadata::tables::table::MEMBER_REF,
                "{accessor}'s field operand is a MemberRef over the type's own instantiation"
            );
        }
    }

    #[test]
    fn a_struct_constructor_chaining_to_this_zero_initializes_rather_than_calling() {
        use lamella_cil::Opcode;
        let unit = parse_compilation_unit(
            "struct Cell { public int A; public int B;                  public Cell(int a) : this() { A = a; }                  public Cell(int a, int b) : this(a) { B = b; } }              class Holder { public int N; public Holder(int n) : this() { N = n; } public Holder() { } }",
        )
        .unit;
        let result = compile_unit(&unit, "s.dll", "s");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let opcodes = |type_name: &str, parameters: usize| -> Vec<Opcode> {
            assembly
                .find_type("", type_name)
                .expect("the type")
                .methods()
                .filter(|method| method.name() == Some(".ctor"))
                .find(|method| {
                    method
                        .signature()
                        .is_some_and(|signature| signature.parameters.len() == parameters)
                })
                .expect("the constructor")
                .body()
                .expect("a body")
                .code
                .iter()
                .map(|instruction| instruction.opcode)
                .collect()
        };
        assert_eq!(
            &opcodes("Cell", 1)[..2],
            [Opcode::Ldarg, Opcode::Initobj],
            "`: this()` on a struct zero-initializes"
        );
        assert_eq!(
            &opcodes("Cell", 2)[..3],
            [Opcode::Ldarg, Opcode::Ldarg, Opcode::Call],
            "`: this(args)` on a struct still calls the constructor it names"
        );
        assert_eq!(
            &opcodes("Holder", 1)[..2],
            [Opcode::Ldarg, Opcode::Call],
            "`: this()` on a CLASS calls the parameterless constructor"
        );
    }

    #[test]
    fn a_volatile_field_access_carries_the_volatile_prefix() {
        use lamella_cil::Opcode;
        let unit = parse_compilation_unit(
            "class C { volatile int v; int plain; \
                 public void SetV(int x) { v = x; } \
                 public int GetV() { return v; } \
                 public void SetPlain(int x) { plain = x; } \
                 public int GetPlain() { return plain; } \
                 static volatile int sv; \
                 public static void SetSV(int x) { sv = x; } \
                 public static int GetSV() { return sv; } }",
        )
        .unit;
        let result = compile_unit(&unit, "vol.dll", "vol");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let ty = assembly.find_type("", "C").expect("the C type");
        let code_of = |name: &str| {
            ty.methods()
                .find(|method| method.name() == Some(name))
                .unwrap_or_else(|| panic!("method {name} is missing"))
                .body()
                .unwrap_or_else(|| panic!("method {name} has no body"))
                .code
        };
        let prefixes = |code: &[Instruction], op: Opcode| {
            code.windows(2)
                .any(|w| w[0].opcode == Opcode::Volatile && w[1].opcode == op)
        };
        let carries_volatile =
            |code: &[Instruction]| code.iter().any(|i| i.opcode == Opcode::Volatile);

        assert!(
            prefixes(&code_of("GetV"), Opcode::Ldfld),
            "an instance volatile read must be `volatile. ldfld`"
        );
        assert!(
            prefixes(&code_of("SetV"), Opcode::Stfld),
            "an instance volatile write must be `volatile. stfld`"
        );
        assert!(
            prefixes(&code_of("GetSV"), Opcode::Ldsfld),
            "a static volatile read must be `volatile. ldsfld`"
        );
        assert!(
            prefixes(&code_of("SetSV"), Opcode::Stsfld),
            "a static volatile write must be `volatile. stsfld`"
        );
        assert!(
            !carries_volatile(&code_of("GetPlain")),
            "a non-volatile read must not carry `volatile.`"
        );
        assert!(
            !carries_volatile(&code_of("SetPlain")),
            "a non-volatile write must not carry `volatile.`"
        );
    }

    #[test]
    fn an_interface_records_its_base_interfaces_as_interface_impls() {
        let unit = parse_compilation_unit(
            "interface IBase { int Base(); } interface IDerived : IBase { int Derived(); }",
        )
        .unit;
        let result = compile_unit(&unit, "ifaces.dll", "ifaces");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let base = assembly.find_type("", "IBase").expect("the IBase type");
        let derived = assembly.find_type("", "IDerived").expect("the IDerived type");
        assert!(
            derived.interfaces().any(|token| token == base.token()),
            "IDerived must carry an InterfaceImpl row naming IBase"
        );
    }

    /// An explicit implementation's QUALIFIER is a written name and must be resolved before it
    /// becomes a `TypeRef` -- `int IThing.Get()` under `using N;` overrides `N.IThing::Get`.
    ///
    /// **THE INTERFACE MUST BE IMPORTED, WHICH IS THE WHOLE REASON THIS TEST COMPILES A REFERENCE
    /// FIRST.** Written against a this-module interface the same program is green either way: an
    /// in-module qualifier finds a tokenized `MethodDef` and never reaches the `MemberRef` arm
    /// where the defect lives. A test written that way passes with the fix reverted --
    /// proving nothing, the same way a resolver test using a GLOBAL-namespace definition never
    /// exercises the scope search.
    ///
    /// **AND THE ASSERTION IS THE `TypeRef`'s NAMESPACE, BECAUSE "IT EMITTED" CANNOT SEE THE
    /// FAILURE THAT MATTERS.** Taking the spelling as written mints a `TypeRef` with an EMPTY
    /// namespace: well-formed metadata that assembles, links and verifies, and then throws
    /// `TypeLoadException: Could not load type 'IEnumerable'` on the first use of the type, at run
    /// time, in a program that names no generics at all.
    /// A signature type that MENTIONS a type parameter still mints everything in it that is not
    /// one -- the skip belongs to the leaf, not to the composite that contains it.
    ///
    /// **THE TABLE IS THE INSTRUMENT, BECAUSE EITHER HALF ALONE LOOKS LIKE THE WHOLE RULE.**
    /// Skipping the composite passes every row where the parameter is the WHOLE type (`T`, `T[]`)
    /// and refuses every row where it is merely an argument; minting the composite passes those
    /// and puts a `TypeRef` to a type called `T` in the assembly, which is worse than a refusal
    /// because `type_sig`'s named-type fall-through then SUCCEEDS for a signature written in the
    /// wrong scope. So the rows are paired: what must be minted, and what must not.
    #[test]
    fn a_signature_mentioning_a_type_parameter_still_mints_the_types_that_are_not_one() {
        let at_csharp2 = |source: &str, module: &str, name: &str, refs: &[Assembly]| {
            let options = LexOptions {
                version: LanguageVersion::CSharp2,
                ..LexOptions::default()
            };
            let parsed = parse_compilation_unit_with(source, options);
            assert!(
                parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
                "{source}: {:?}",
                parsed.diagnostics
            );
            compile(&parsed.unit, module, name, refs, None, false, false, false, LanguageVersion::CSharp2)
        };
        let built = at_csharp2(
            "namespace N { public interface IThing<T> { T Get(); } public class Plain { } }",
            "n.dll",
            "N",
            &[],
        );
        let library = built.image.unwrap_or_else(|| {
            panic!(
                "the reference assembly: diagnostics {:?}, emit {:?}",
                built.diagnostics, built.emit_error
            )
        });
        let reference = Assembly::read(&library).expect("the reader parses the reference");

        let type_refs = |source: &str| {
            let result = at_csharp2(source, "c.dll", "C", &[reference.clone()]);
            assert!(result.diagnostics.is_empty(), "{source}: {:?}", result.diagnostics);
            let image = result.image.expect("an image for: {source}");
            let assembly = Assembly::read(&image).expect("the reader parses the image");
            let mut names: Vec<String> = assembly
                .type_refs()
                .filter_map(|row| row.name())
                .map(|name| String::from(name.name))
                .collect();
            names.sort();
            names.dedup();
            names
        };

        let open = type_refs("using N; class Bag<T> { public IThing<T> Get() { return null; } }");
        assert!(
            open.iter().any(|name| name == "IThing`1"),
            "an open instantiation must still reference its definition, got {open:?}"
        );
        assert!(
            !open.iter().any(|name| name == "T"),
            "a type parameter must never become a TypeRef, got {open:?}"
        );

        let closed = type_refs("using N; class Bag { public IThing<Plain> Get() { return null; } }");
        assert!(
            closed.iter().any(|name| name == "IThing`1"),
            "a closed instantiation references its definition, got {closed:?}"
        );
        let bare = type_refs("using N; class Bag<T> { public T Get() { return default(T); } }");
        assert!(
            !bare.iter().any(|name| name == "T"),
            "a bare type parameter mints nothing, got {bare:?}"
        );
        let array = type_refs("using N; class Bag<T> { public T[] Get() { return null; } }");
        assert!(
            !array.iter().any(|name| name == "T"),
            "an array OF a type parameter mints nothing either, got {array:?}"
        );
    }

    /// A class implementing a CONSTRUCTED interface declares it, and declares it at the type
    /// parameter it was written with.
    ///
    /// **BOTH HALVES SHIP A LOADABLE IMAGE THAT CANNOT DISPATCH, WHICH IS WHY THE ASSERTIONS ARE
    /// ON THE METADATA AND NOT ON A RUN.** `InterfaceImpl` took its token from `type_token`, which
    /// by design never holds an instantiation (those are keyed by signature blob), so
    /// `if let Some(token)` dropped every generic interface and the type declared only the
    /// non-generic ones it inherits. And the minting walk tests a type parameter against the BODY
    /// scope, which no method has entered while a type header is being emitted, so `T` became a
    /// `TypeRef` to a class nobody declares and the row encoded `IEnumerable`1<class T>`. Either
    /// one assembles, links and verifies; the first call through the interface then fails to
    /// resolve at run time, which no compile-only check can see.
    #[test]
    fn a_constructed_interface_is_declared_as_a_type_spec_at_its_own_parameter() {
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(
            "interface IBox<T> { T Get(); } \
             class Bag<T> : IBox<T> { public T Get() { return default(T); } }",
            options,
        );
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "{:?}",
            parsed.diagnostics
        );
        let result = compile(
            &parsed.unit, "c.dll", "C", &[], None, false, false, false, LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");

        assert!(
            !assembly
                .type_refs()
                .filter_map(|row| row.name())
                .any(|name| name.name == "T"),
            "a type parameter must never become a TypeRef"
        );

        let bag = assembly.find_type("", "Bag`1").expect("the Bag`1 type");
        let interfaces: Vec<Token> = bag.interfaces().collect();
        assert_eq!(interfaces.len(), 1, "Bag`1 declares exactly IBox<T>");
        assert_eq!(
            interfaces[0].table(),
            0x1b,
            "a constructed interface is declared through a TypeSpec, got {:?}",
            interfaces[0]
        );
        let signature = assembly
            .type_spec_signature(interfaces[0])
            .expect("the InterfaceImpl's TypeSpec decodes");
        let lamella_metadata::SigType::GenericInst { arguments, .. } = signature else {
            panic!("the InterfaceImpl names a constructed type, got {signature:?}");
        };
        assert!(
            matches!(arguments.as_slice(), [lamella_metadata::SigType::Var(0)]),
            "IBox<T> at the class's own parameter encodes !0, got {arguments:?}"
        );
    }

    /// A generic INTERFACE declares the constructed interfaces it derives from as a class declares
    /// the ones it implements: each as a `TypeSpec` naming the interface's own parameters by
    /// position, beside the non-generic interfaces they inherit.
    ///
    /// Each row is a POSITION a parameter can hold in the list -- a direct argument, the second of
    /// two, an argument nested in another instantiation, one inherited from an enclosing generic
    /// class, one reached through a base whose own parameter has another name -- beside the rows
    /// with no parameter at all. The class row is the control.
    #[test]
    fn a_generic_interface_declares_its_constructed_bases_at_its_own_parameters() {
        use lamella_metadata::SigType;

        fn spell(assembly: &Assembly, signature: &SigType) -> String {
            match signature {
                SigType::Var(index) => format!("!{index}"),
                SigType::I4 => String::from("int"),
                SigType::String => String::from("string"),
                SigType::Class(token) | SigType::ValueType(token) => named(assembly, *token),
                SigType::GenericInst {
                    definition,
                    arguments,
                } => {
                    let arguments: Vec<String> =
                        arguments.iter().map(|argument| spell(assembly, argument)).collect();
                    format!("{}<{}>", spell(assembly, definition), arguments.join(","))
                }
                other => format!("{other:?}"),
            }
        }
        fn named(assembly: &Assembly, token: Token) -> String {
            match assembly.type_spec_signature(token) {
                Some(signature) => spell(assembly, &signature),
                None => assembly
                    .type_token_name(token)
                    .map_or_else(|| format!("{token:?}"), |name| String::from(name.name)),
            }
        }

        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(
            "interface IEnumerable { } \
             interface IEnumerable<T> : IEnumerable { } \
             interface ICollection<T> : IEnumerable<T> { } \
             interface ITwo<A, B> { } \
             interface ISwap<A, B> : ITwo<B, A> { } \
             interface INest<T> : IEnumerable<IEnumerable<T>> { } \
             interface IChain<U> : ICollection<U> { } \
             interface IClosed<T> : IEnumerable<int> { } \
             interface IPlain : IEnumerable<string> { } \
             class Outer<T> { public interface IInner : IEnumerable<T> { } } \
             class Bag<U> : ICollection<U> { }",
            options,
        );
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "{:?}",
            parsed.diagnostics
        );
        let result = compile(
            &parsed.unit, "c.dll", "C", &[], None, false, false, false, LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");

        let parameter_refs: Vec<String> = assembly
            .type_refs()
            .filter_map(|row| row.name())
            .filter(|name| ["T", "U", "A", "B"].contains(&name.name))
            .map(|name| String::from(name.name))
            .collect();
        assert!(
            parameter_refs.is_empty(),
            "a type parameter must never become a TypeRef, got {parameter_refs:?}"
        );

        for (declaring, expected) in [
            ("ICollection`1", &["IEnumerable", "IEnumerable`1<!0>"][..]),
            ("ISwap`2", &["ITwo`2<!1,!0>"][..]),
            ("INest`1", &["IEnumerable", "IEnumerable`1<IEnumerable`1<!0>>"][..]),
            ("IChain`1", &["ICollection`1<!0>", "IEnumerable", "IEnumerable`1<!0>"][..]),
            ("IClosed`1", &["IEnumerable", "IEnumerable`1<int>"][..]),
            ("IPlain", &["IEnumerable", "IEnumerable`1<string>"][..]),
            ("IInner", &["IEnumerable", "IEnumerable`1<!0>"][..]),
            ("Bag`1", &["ICollection`1<!0>", "IEnumerable", "IEnumerable`1<!0>"][..]),
        ] {
            let ty = assembly
                .find_type("", declaring)
                .unwrap_or_else(|| panic!("the {declaring} type"));
            let mut declared: Vec<String> =
                ty.interfaces().map(|token| named(&assembly, token)).collect();
            declared.sort();
            assert_eq!(declared, expected, "the interfaces {declaring} declares");
        }
    }

    /// An explicit implementation of a CONSTRUCTED interface's PROPERTY names the interface's own
    /// accessor, in the interface's own `!0`, exactly as an explicit method does.
    ///
    /// **A PROPERTY DECLARED IN THIS COMPILATION HAS NO ACCESSOR METHODS IN THE MODEL**, only its
    /// `PropertySymbol`, while one imported from metadata also arrives as its `get_`/`set_`
    /// methods. The lookup that picks the implemented member searched methods alone, so
    /// `int IR<T>.N` was refused against an `IR<T>` declared beside it -- which is every interface
    /// the class library implements while the class library is itself being compiled.
    #[test]
    fn an_explicit_property_of_a_constructed_interface_names_the_interface_accessor() {
        use lamella_metadata::SigType;
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let parsed = parse_compilation_unit_with(
            "interface IR<T> { T V { get; set; } int N { get; } } \
             class C<T> : IR<T> { \
                 T v; \
                 T IR<T>.V { get { return v; } set { v = value; } } \
                 int IR<T>.N { get { return 7; } } } \
             class Two : IR<int>, IR<string> { \
                 int IR<int>.V { get { return 1; } set { } } \
                 int IR<int>.N { get { return 2; } } \
                 string IR<string>.V { get { return null; } set { } } \
                 int IR<string>.N { get { return 3; } } }",
            options,
        );
        assert!(
            parsed.diagnostics.iter().all(|d| d.severity() != Severity::Error),
            "{:?}",
            parsed.diagnostics
        );
        let result = compile(
            &parsed.unit, "c.dll", "C", &[], None, false, false, false, LanguageVersion::CSharp2,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result
            .image
            .unwrap_or_else(|| panic!("an image, not a refusal: {:?}", result.emit_error));
        let assembly = Assembly::read(&image).expect("the reader parses the image");

        let declarations = |type_name: &str| -> Vec<(String, Token, SigType, Vec<SigType>)> {
            let class = assembly.find_type("", type_name).expect("the class");
            class
                .method_impls()
                .map(|(_, declaration)| {
                    assert_eq!(
                        declaration.table(),
                        0x0a,
                        "{type_name}: a constructed interface's member is a MemberRef, got {declaration:?}"
                    );
                    let member = assembly.member_ref(declaration.row()).expect("the MemberRef");
                    assert_eq!(
                        member.parent().table(),
                        0x1b,
                        "{type_name}: the MemberRef is parented by the instantiation's TypeSpec"
                    );
                    let signature = member.method_signature().expect("a method signature");
                    (
                        String::from(member.name().expect("a name")),
                        member.parent(),
                        signature.return_type,
                        signature.parameters,
                    )
                })
                .collect()
        };
        let declared = |name: &str| -> (SigType, Vec<SigType>) {
            match name {
                "get_V" => (SigType::Var(0), Vec::new()),
                "set_V" => (SigType::Void, alloc::vec![SigType::Var(0)]),
                "get_N" => (SigType::I4, Vec::new()),
                other => panic!("an accessor IR<T> does not declare: {other}"),
            }
        };

        let open = declarations("C`1");
        let mut names: Vec<&str> = open.iter().map(|(name, ..)| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["get_N", "get_V", "set_V"], "C<T> implements all three accessors");
        for (name, parent, returns, parameters) in &open {
            assert_eq!((returns.clone(), parameters.clone()), declared(name), "C<T>'s {name}");
            assert_eq!(*parent, open[0].1, "C<T> implements ONE construction, IR<!0>");
        }

        let closed = declarations("Two");
        assert_eq!(closed.len(), 6, "Two implements three accessors twice: {closed:?}");
        let mut by_argument: Vec<(SigType, Vec<String>)> = Vec::new();
        for (name, parent, returns, parameters) in &closed {
            assert_eq!((returns.clone(), parameters.clone()), declared(name), "Two's {name}");
            let Some(SigType::GenericInst { arguments, .. }) = assembly.type_spec_signature(*parent)
            else {
                panic!("Two's {name} is parented by a constructed type");
            };
            let [argument] = arguments.as_slice() else {
                panic!("IR<T> takes one argument, got {arguments:?}");
            };
            match by_argument.iter_mut().find(|(seen, _)| seen == argument) {
                Some((_, names)) => names.push(name.clone()),
                None => by_argument.push((argument.clone(), alloc::vec![name.clone()])),
            }
        }
        assert_eq!(by_argument.len(), 2, "IR<int> and IR<string> are two parents: {by_argument:?}");
        for (argument, names) in &mut by_argument {
            names.sort_unstable();
            assert!(
                matches!(argument, SigType::I4 | SigType::String),
                "an argument Two does not implement: {argument:?}"
            );
            assert_eq!(names.as_slice(), ["get_N", "get_V", "set_V"], "IR<{argument:?}>");
        }
    }

    #[test]
    fn an_explicit_implementation_overrides_the_resolved_interface_not_the_written_name() {
        let library = parse_compilation_unit("namespace N { public interface IThing { int Get(); } }").unit;
        let library = compile_unit(&library, "n.dll", "N")
            .image
            .expect("the reference assembly");
        let reference = Assembly::read(&library).expect("the reader parses the reference");

        let qualifier_type_ref = |source: &str| {
            let unit = parse_compilation_unit(source).unit;
            let result = compile_unit_with_references(&unit, "c.dll", "C", &[reference.clone()]);
            assert!(result.diagnostics.is_empty(), "{source}: {:?}", result.diagnostics);
            let image = result.image.expect("an image");
            let assembly = Assembly::read(&image).expect("the reader parses the image");
            let class = assembly.find_type("", "C").expect("the C type");
            let impls: Vec<(Token, Token)> = class.method_impls().collect();
            assert_eq!(impls.len(), 1, "one MethodImpl for: {source}");
            let member = assembly
                .member_ref(impls[0].1.row())
                .expect("the declaration is a MemberRef into the reference");
            let parent = assembly
                .type_ref(member.parent().row())
                .expect("the MemberRef's parent TypeRef");
            let name = parent.name().expect("the TypeRef's name");
            (String::from(name.namespace), String::from(name.name))
        };

        let through_using = qualifier_type_ref(
            "using N; class C : N.IThing { int IThing.Get() { return 1; } }",
        );
        let qualified = qualifier_type_ref(
            "using N; class C : N.IThing { int N.IThing.Get() { return 1; } }",
        );
        assert_eq!(
            through_using,
            (String::from("N"), String::from("IThing")),
            "an unqualified qualifier must resolve to N.IThing, not to a TypeRef in no namespace"
        );
        assert_eq!(
            qualified,
            (String::from("N"), String::from("IThing")),
            "the fully-qualified control"
        );
    }

    #[test]
    fn each_catch_handler_stores_into_a_slot_of_its_own_exception_type() {
        let unit = parse_compilation_unit(
            "namespace System { \
                public class Exception { } \
                public class InvalidOperationException : Exception { } \
                public class DivideByZeroException : Exception { } \
            } \
            class Program { static int Main() { \
                try { throw new System.InvalidOperationException(); } \
                catch (System.DivideByZeroException e) { return 1; } \
                catch (System.InvalidOperationException e) { return 42; } } }",
        )
        .unit;
        let result = compile_unit(&unit, "ehmc.dll", "ehmc");
        assert_eq!(result.diagnostics.len(), 2, "{:?}", result.diagnostics);
        for warning in &result.diagnostics {
            assert_eq!((warning.namespace, warning.code), (CodeNamespace::Cs, 168));
            assert_eq!(warning.severity, Severity::Warning);
        }
        assert_ne!(result.diagnostics[0].span, result.diagnostics[1].span);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let main = assembly
            .find_type("", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("Main"))
            .expect("the Main method");
        let locals = main.local_variables();
        let clauses = main.exception_clauses();
        let body = main.body().expect("Main has a method body");
        assert_eq!(clauses.len(), 2, "two catch clauses: {clauses:?}");
        assert_eq!(body.handlers.len(), 2, "two handler regions");

        let mut slots = Vec::new();
        let mut tags = Vec::new();
        for (clause, handler) in clauses.iter().zip(body.handlers.iter()) {
            let lamella_metadata::ExceptionHandlerKind::Catch(catch_token) = clause.kind else {
                panic!("both clauses are typed catches, got {:?}", clause.kind);
            };
            let opener = &body.code[handler.handler_range.start as usize];
            assert_eq!(
                opener.opcode,
                lamella_cil::Opcode::Stloc,
                "a named handler opens by storing its exception, got {:?}",
                opener.opcode
            );
            let &lamella_cil::Operand::Variable(slot) = &opener.operand else {
                panic!("stloc carries a variable slot, got {:?}", opener.operand);
            };
            let slot_type = match &locals[slot as usize] {
                lamella_metadata::signature::SigType::Class(token) => *token,
                other => panic!("the exception slot is a class type, got {other:?}"),
            };
            let catch_tag = assembly.exception_tag(catch_token);
            assert_ne!(catch_tag, 0, "a known exception type has a nonzero tag");
            assert_eq!(
                assembly.exception_tag(slot_type),
                catch_tag,
                "a handler must store its exception into a slot of that same type",
            );
            slots.push(slot);
            tags.push(catch_tag);
        }
        assert_ne!(slots[0], slots[1], "the two `e` clauses occupy distinct slots");
        assert_ne!(tags[0], tags[1], "the two clauses catch different types");
    }

    #[test]
    fn only_the_literal_zero_converts_to_an_enum() {
        let emits = |body: &str| {
            let src = format!("enum E {{ A }} class P {{ static int M() {{ {body} }} }}");
            compile_source_with(
                &src, "z.cs", "z.dll", "z", &[], false,
                LexOptions { version: LanguageVersion::CSharp1, ..LexOptions::default() },
            ).image.is_some()
        };
        assert!(emits("E e = 0; return (int)e;"), "the literal 0 converts");
        assert!(!emits("E e = 0.0; return 0;"), "a floating zero does not convert");
        assert!(!emits("E e = 0.0m; return 0;"), "a decimal zero does not convert");
    }

    #[test]
    fn floating_enum_zero_conversion_uses_the_selected_version() {
        for version in LanguageVersion::ALL_SELECTABLE {
            for body in [
                "E e = 0.0; return 0;",
                "E e = 0.0f; return 0;",
                "E e = 0.0m; return 0;",
            ] {
                let src = format!("enum E {{ A }} class P {{ static int M() {{ {body} }} }}");
                let result = compile_source_with(
                    &src, "z.cs", "z.dll", "z", &[], false,
                    LexOptions { version, ..LexOptions::default() },
                );
                assert_eq!(result.image.is_some(), version >= LanguageVersion::CSharp8,
                    "{version:?}: {body}: {:?}", result.diagnostics);
                if version == LanguageVersion::DEFAULT {
                    let default = compile_unit(&parse_compilation_unit(&src).unit, "z.dll", "z");
                    assert_eq!(default.image.is_some(), result.image.is_some(),
                        "the default entry point must select {version:?}");
                }
            }
        }
    }

    #[test]
    fn same_named_locals_in_sibling_scopes_keep_distinct_slots() {
        let unit = parse_compilation_unit(
            "struct A { public int X; } struct B { public int X; } \
             class Program { static int M(bool c) { \
                 if (c) { A v; v.X = 11; return v.X; } \
                 else { B v; v.X = 22; return v.X; } } }",
        )
        .unit;
        let result = compile_unit(&unit, "sib.dll", "sib");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let method = assembly
            .find_type("", "Program")
            .expect("the Program type")
            .methods()
            .find(|method| method.name() == Some("M"))
            .expect("the M method");
        let locals = method.local_variables();
        let body = method.body().expect("M has a method body");
        let value_slots: Vec<usize> = locals
            .iter()
            .enumerate()
            .filter(|(_, ty)| matches!(ty, lamella_metadata::signature::SigType::ValueType(_)))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(value_slots.len(), 2, "two value-type locals (A v, B v): {locals:?}");
        for slot in value_slots {
            let referenced = body.code.iter().any(|instr| {
                matches!(instr.operand, lamella_cil::Operand::Variable(v) if v as usize == slot)
            });
            assert!(
                referenced,
                "value-type local slot {slot} is declared but never referenced -- the name \
                 collision collapsed both `v`s onto one slot"
            );
        }
    }

    #[test]
    fn compiles_a_static_call() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { return Twice(21); } \
                static int Twice(int n) { return n + n; } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "call.dll", "call");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        assert!(lamella_metadata::image::MetadataImage::read(&image).is_ok());
    }

    #[test]
    fn compiles_static_field_access() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int counter; \
                static int Main() { counter = 42; return counter; } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "field.dll", "field");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        assert!(lamella_metadata::image::MetadataImage::read(&image).is_ok());
    }

    #[test]
    fn compiles_object_creation_and_instance_fields() {
        let unit = parse_compilation_unit(
            "class Box { public int value; } \
             class Program { \
                static int Main() { Box b = new Box(); b.value = 42; return b.value; } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "box.dll", "box");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let image = result.image.expect("an image");
        assert!(lamella_metadata::image::MetadataImage::read(&image).is_ok());
    }

    #[test]
    fn compiles_instance_methods_and_void_calls() {
        let unit = parse_compilation_unit(
            "class Counter { \
                int n; \
                public void Add(int delta) { n = n + delta; } \
                public int Get() { return n; } \
             } \
             class Program { \
                static int Main() { Counter c = new Counter(); c.Add(40); c.Add(2); return c.Get(); } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "counter.dll", "counter");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some());
    }

    #[test]
    fn compiles_array_creation_and_element_access() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    int[] a = new int[3]; \
                    a[0] = 10; a[1] = 20; a[2] = 12; \
                    return a[0] + a[1] + a[2]; \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "arr.dll", "arr");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_properties() {
        let unit = parse_compilation_unit(
            "class Box { \
                int width; \
                public int Width { get { return width; } set { width = value; } } \
             } \
             class Program { \
                static int Main() { Box b = new Box(); b.Width = 42; return b.Width; } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "prop.dll", "prop");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_short_circuit_and_conditional() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    int a = 5; int b = 0; int r = 0; \
                    if (a > 0 && b == 0) { r = r + 10; } \
                    if (a > 100 || b == 0) { r = r + 30; } \
                    r = r + (a > b ? 2 : 99); \
                    return r; \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "logic.dll", "logic");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn debug_build_emits_a_portable_pdb() {
        let source = "class Program { static int Main() { int x = 6; return x * 7; } }";
        let unit = parse_compilation_unit(source).unit;
        let result = compile_unit_with_debug(&unit, "app.dll", "app", &[], source, "app.cs");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
        let pdb = result.pdb.expect("a pdb when debug is requested");
        assert_eq!(&pdb[0..4], b"BSJB");
        assert!(
            pdb.windows(b"app.cs".len())
                .any(|window| window == b"app.cs")
        );
    }

    #[test]
    fn portable_pdb_round_trips_through_the_metadata_reader() {
        let source = "class Program { static int Main() { int x = 6; return x * 7; } }";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "app.dll", "app", &[], source, "app.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");

        assert!(pdb.document_name(1).unwrap().contains("app.cs"));
        assert!((1..=3).any(|rid| !pdb.sequence_points(rid).is_empty()));
        assert!(
            (1..=3)
                .flat_map(|rid| pdb.local_variables(rid))
                .any(|local| local.index == 0 && local.name == "x")
        );
    }

    #[test]
    fn synthesized_locals_are_not_named_in_the_pdb() {
        let source = "class P { static int Run() { int u = 5; try { return u; } finally { } } }";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "p.dll", "p", &[], source, "p.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");
        let names: Vec<&str> = (1..=3)
            .flat_map(|rid| pdb.local_variables(rid))
            .map(|local| local.name)
            .collect();
        assert!(names.contains(&"u"), "the user local `u` is named: {names:?}");
        assert!(
            names
                .iter()
                .all(|n| !n.is_empty() && !n.starts_with('<') && !n.starts_with('$')),
            "no synthesized local (empty / `<`- / `$`-led) is named: {names:?}"
        );
    }

    #[test]
    fn a_const_decimal_initializes_in_the_cctor() {
        let source =
            "class C\n{\n    const decimal Pi = 3.14m;\n    static int Main() { return (int)Pi; }\n}\n";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "c.dll", "c", &[], source, "c.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");
        assert!(
            (1..=4).any(|rid| pdb.sequence_points(rid).iter().any(|p| p.start_line == 3)),
            "the const-decimal declaration (line 3) is covered by its .cctor init"
        );
    }

    /// **A `const` IS WRITTEN WITH THE VALUE ITS BOUND INITIALIZER HAS, AT ITS OWN TYPE.** Each of
    /// these was written wrong with no diagnostic: `Big`, `C` and `All` as fields with no `Constant`
    /// row at all -- plain statics every use read as zero -- and `A` and `D` with the value a
    /// signed 64-bit fold truncated. The values are csc's.
    #[test]
    fn a_const_is_written_with_the_value_of_its_bound_initializer() {
        use lamella_metadata::ConstantValue;
        let source = "public class P { public const int Big = int.MaxValue; \
                          public const char C = char.MaxValue; public const int A = 1 << 33; \
                          public const ulong D = ~0u; } \
                      public enum E : uint { None, All = uint.MaxValue, After = All - 1 } \
                      public enum Huge : ulong { Hex = 0xFFFFFFFFFFFFFFF0, \
                          Decimal = 18446744073709551600, Suffixed = 0xFFFFFFFFFFFFFFF0UL, \
                          All = ulong.MaxValue }";
        let unit = parse_compilation_unit(source).unit;
        let image = compile_unit(&unit, "t.dll", "t").image.expect("an image");
        let assembly = Assembly::read(&image).expect("the image reads back");
        let constant = |ty: &str, name: &str| {
            assembly
                .find_type("", ty)
                .and_then(|ty| ty.fields().find(|field| field.name() == Some(name)))
                .and_then(|field| field.constant())
                .unwrap_or_else(|| panic!("{ty}.{name} has a Constant row"))
        };
        assert_eq!(constant("P", "Big"), ConstantValue::I4(i32::MAX));
        assert_eq!(constant("P", "C"), ConstantValue::Char(u16::MAX));
        assert_eq!(constant("P", "A"), ConstantValue::I4(2));
        assert_eq!(constant("P", "D"), ConstantValue::U8(u64::from(u32::MAX)));
        assert_eq!(constant("E", "All"), ConstantValue::U4(u32::MAX));
        assert_eq!(constant("E", "After"), ConstantValue::U4(u32::MAX - 1));
        for member in ["Hex", "Decimal", "Suffixed"] {
            assert_eq!(constant("Huge", member), ConstantValue::U8(0xFFFF_FFFF_FFFF_FFF0));
        }
        assert_eq!(constant("Huge", "All"), ConstantValue::U8(u64::MAX));
    }

    #[test]
    fn all_default_static_initializers_omit_the_cctor() {
        let omit = "class C { static int a = 0; static bool b = false; static string s = null; static double d = 0.0; }";
        let keep = "class D { static int a = 0; static int b = 5; }";
        let boxed = "class E { static object o = 0; }";
        for (source, ty, expect_cctor) in [(omit, "C", false), (keep, "D", true), (boxed, "E", true)] {
            let unit = parse_compilation_unit(source).unit;
            let image = compile_unit(&unit, "t.dll", "t").image.expect("an image");
            let assembly = Assembly::read(&image).expect("the image reads back");
            let has_cctor = assembly
                .find_type("", ty)
                .expect("the type is present")
                .methods()
                .any(|method| method.name() == Some(".cctor"));
            assert_eq!(has_cctor, expect_cctor, "type {ty}: .cctor presence mismatch");
        }
    }

    #[test]
    fn an_unreachable_constant_switch_section_gets_hidden_points() {
        let source = "class P\n{\n    static int Main()\n    {\n        int v;\n        switch (3)\n        {\n            case 1: v = 42; break;\n            case 2: break;\n            case 3: goto case 1;\n        }\n        return v;\n    }\n}\n";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "s.dll", "s", &[], source, "s.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");
        let lines: Vec<u32> = (1..=pdb.method_count())
            .flat_map(|rid| {
                pdb.sequence_points(rid)
                    .into_iter()
                    .map(|point| point.start_line)
            })
            .collect();
        assert!(
            !lines.contains(&9),
            "case 2 (line 9) is unreachable -- it must carry no visible point, got {lines:?}"
        );
        assert!(lines.contains(&8), "case 1 (line 8, reached via goto) stays visible");
        assert!(lines.contains(&10), "case 3 (line 10, selected) stays visible");
    }

    #[test]
    fn a_constructor_points_its_implicit_base_call_before_the_body() {
        let source = "class C\n{\n    int f;\n    public C(int a)\n    {\n        f = a;\n    }\n}\n";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "c.dll", "c", &[], source, "c.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");
        let ctor = (1..=4)
            .map(|rid| pdb.sequence_points(rid))
            .find(|points| points.iter().any(|p| p.start_line == 4))
            .expect("a method covers the constructor signature (line 4)");
        let base = ctor.iter().find(|p| p.start_line == 4).expect("base-call point");
        let brace = ctor.iter().find(|p| p.start_line == 5).expect("body brace point");
        assert!(
            base.il_offset < brace.il_offset,
            "the base call precedes the body brace"
        );
    }

    #[test]
    fn a_constructor_carries_its_custom_attributes() {
        let source = "namespace System { public class Attribute { } }\nclass MarkAttribute : System.Attribute { }\nclass C\n{\n    [Mark] public C() { }\n    static void Main() { }\n}\n";
        let unit = parse_compilation_unit(source).unit;
        let image = compile_unit(&unit, "c.dll", "c").image.expect("an image");
        let assembly = Assembly::read(&image).expect("the image reads back");
        let ctor = assembly
            .find_type("", "C")
            .expect("type C is present")
            .methods()
            .find(|method| method.name() == Some(".ctor"))
            .expect("the constructor is present");
        assert_eq!(
            ctor.custom_attributes().count(),
            1,
            "the [Mark] attribute is emitted on the constructor row"
        );
    }

    /// The attribute names on one metadata row, so a test can state placement rather than a count.
    fn attribute_names_on(assembly: &Assembly, parent: lamella_token::Token) -> Vec<String> {
        let mut names: Vec<String> = assembly
            .custom_attributes(parent)
            .filter_map(|attribute| {
                assembly
                    .resolve_method(attribute.constructor)
                    .and_then(|ctor| ctor.declaring_type)
                    .map(|declaring| alloc::format!("{}.{}", declaring.namespace, declaring.name))
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn required_members_are_marked_and_their_constructors_guarded() {
        let options = LexOptions {
            version: LanguageVersion::CSharp11,
            ..LexOptions::default()
        };
        let source = "namespace System { public class Attribute { } } \
             namespace System.Diagnostics.CodeAnalysis { public class SetsRequiredMembersAttribute : Attribute { } } \
             namespace App { \
               public class Base { public required int F; public Base() { } \
                 [System.Diagnostics.CodeAnalysis.SetsRequiredMembers] public Base(int f) { F = f; } } \
               public class Derived : Base { public Derived() { } } \
               public class Plain { public int G; public Plain() { } } \
             }";
        let unit = parse_compilation_unit_with(source, options).unit;
        let result = compile(
            &unit,
            "app.dll",
            "app",
            &[],
            None,
            false,
            false,
            false,
            LanguageVersion::CSharp11,
        );
        assert!(
            result.diagnostics.is_empty(),
            "the program should compile clean at C# 11: {:?}",
            result.diagnostics
        );
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("reads back");

        const REQUIRED: &str = "System.Runtime.CompilerServices.RequiredMemberAttribute";
        const FEATURE: &str = "System.Runtime.CompilerServices.CompilerFeatureRequiredAttribute";
        const OBSOLETE: &str = "System.ObsoleteAttribute";
        const SETS: &str = "System.Diagnostics.CodeAnalysis.SetsRequiredMembersAttribute";

        let base = assembly.find_type("App", "Base").expect("App.Base");
        assert_eq!(attribute_names_on(&assembly, base.token()), [REQUIRED]);
        let field = base.fields().find(|f| f.name() == Some("F")).expect("F");
        assert_eq!(attribute_names_on(&assembly, field.token()), [REQUIRED]);

        let mut guarded = 0;
        let mut exempt = 0;
        for ctor in base.methods().filter(|m| m.name() == Some(".ctor")) {
            let names = attribute_names_on(&assembly, ctor.token());
            if names == [SETS] {
                exempt += 1;
            } else if names == [OBSOLETE, FEATURE] || names == [FEATURE, OBSOLETE] {
                guarded += 1;
            } else {
                panic!("unexpected attributes on a constructor: {names:?}");
            }
        }
        assert_eq!((guarded, exempt), (1, 1), "one guarded ctor and one exempt");

        let derived = assembly.find_type("App", "Derived").expect("App.Derived");
        assert_eq!(
            attribute_names_on(&assembly, derived.token()),
            Vec::<String>::new(),
            "a derived type declaring nothing required carries no type-level marker"
        );
        let derived_ctor = derived
            .methods()
            .find(|m| m.name() == Some(".ctor"))
            .expect("Derived..ctor");
        assert_eq!(
            attribute_names_on(&assembly, derived_ctor.token()),
            [OBSOLETE, FEATURE],
            "an inherited requirement still guards the derived constructor"
        );

        let plain = assembly.find_type("App", "Plain").expect("App.Plain");
        assert_eq!(attribute_names_on(&assembly, plain.token()), Vec::<String>::new());
        let plain_field = plain.fields().find(|f| f.name() == Some("G")).expect("G");
        assert_eq!(attribute_names_on(&assembly, plain_field.token()), Vec::<String>::new());
        let plain_ctor = plain
            .methods()
            .find(|m| m.name() == Some(".ctor"))
            .expect("Plain..ctor");
        assert_eq!(attribute_names_on(&assembly, plain_ctor.token()), Vec::<String>::new());
    }

    #[test]
    fn a_required_member_is_required_across_an_assembly_boundary() {
        let options = LexOptions {
            version: LanguageVersion::CSharp11,
            ..LexOptions::default()
        };
        let build_library = |source: &str| {
            let unit = parse_compilation_unit_with(source, options.clone()).unit;
            let result = compile(
                &unit,
                "lib.dll",
                "lib",
                &[],
                None,
                false,
                false,
                false,
                LanguageVersion::CSharp11,
            );
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            result.image.expect("library image")
        };
        let consumer_codes = |reference: &Assembly| {
            let program =
                parse_compilation_unit_with("public class P { public object M() { return new Lib.C(); } }", options.clone())
                    .unit;
            let compiled = compile(
                &program,
                "p.dll",
                "p",
                core::slice::from_ref(reference),
                None,
                false,
                false,
                false,
                LanguageVersion::CSharp11,
            );
            compiled
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<u16>>()
        };

        let required_image =
            build_library("namespace Lib { public class C { public required int F; public C() { } } }");
        let required = Assembly::read(&required_image).expect("library assembly");
        assert_eq!(
            consumer_codes(&required),
            [9035],
            "an IMPORTED required member must still be required at the creation site"
        );

        let plain_image =
            build_library("namespace Lib { public class C { public int F; public C() { } } }");
        let plain = Assembly::read(&plain_image).expect("library assembly");
        assert_eq!(consumer_codes(&plain), Vec::<u16>::new());

        let exempt_image = build_library(
            "namespace System { public class Attribute { } } \
             namespace System.Diagnostics.CodeAnalysis { public class SetsRequiredMembersAttribute : Attribute { } } \
             namespace Lib { public class C { public required int F; \
               [System.Diagnostics.CodeAnalysis.SetsRequiredMembers] public C() { F = 1; } } }",
        );
        let exempt = Assembly::read(&exempt_image).expect("library assembly");
        assert_eq!(
            consumer_codes(&exempt),
            Vec::<u16>::new(),
            "an imported [SetsRequiredMembers] constructor exempts the creation"
        );
    }

    #[test]
    fn a_driver_option_reaches_a_two_file_compilation_exactly_as_it_reaches_a_one_file_one() {
        struct Row {
            /// The feature, and the version that introduced it.
            feature: &'static str,
            /// A program using it, as two independent top-level declarations. No BCL member
            /// appears: this compilation has NO references, and a row needing corlib would fail in
            /// BOTH spreads and agree its way to green while saying nothing about the option.
            first: &'static str,
            second: &'static str,
            /// A dialect that permits it, and one that does not. Per row rather than fixed, so the
            /// table proves the SELECTED version arrives -- not merely that something above C# 1 does.
            admits: LanguageVersion,
            refuses: LanguageVersion,
        }
        let rows = [
            Row {
                feature: "generics",
                first: "class G { public static T Id<T>(T x) { return x; } }",
                second: "class P { static int Main() { return G.Id<int>(1); } }",
                admits: LanguageVersion::CSharp2,
                refuses: LanguageVersion::CSharp1,
            },
            Row {
                feature: "the default operator",
                first: "class D { public static int Zero() { return default(int); } }",
                second: "class P { static int Main() { return D.Zero(); } }",
                admits: LanguageVersion::CSharp2,
                refuses: LanguageVersion::CSharp1,
            },
            Row {
                feature: "static classes",
                first: "static class S { public static int One() { return 1; } }",
                second: "class P { static int Main() { return S.One(); } }",
                admits: LanguageVersion::CSharp2,
                refuses: LanguageVersion::CSharp1,
            },
            Row {
                feature: "binary literals",
                first: "class B { public static int Five() { return 0b101; } }",
                second: "class P { static int Main() { return B.Five(); } }",
                admits: LanguageVersion::CSharp7,
                refuses: LanguageVersion::CSharp2,
            },
        ];
        let codes = |diagnostics: &[Diagnostic]| -> Vec<u16> {
            let mut codes: Vec<u16> = diagnostics
                .iter()
                .filter(|d| d.is_error())
                .map(|d| d.code)
                .collect();
            codes.sort_unstable();
            codes
        };
        for Row {
            feature,
            first,
            second,
            admits,
            refuses,
        } in rows
        {
            for (version, admitted) in [
                (admits, true),
                (refuses, false),
            ] {
                let options = LexOptions {
                    version,
                    ..LexOptions::default()
                };
                let joined = alloc::format!("{first}\n{second}\n");
                let one = compile_source_with(
                    &joined,
                    "both.cs",
                    "p.dll",
                    "p",
                    &[],
                    false,
                    options.clone(),
                );
                let two = compile_sources_with(
                    &[(first, "a.cs"), (second, "b.cs")],
                    "p.dll",
                    "p",
                    &[],
                    false,
                    options,
                );
                let two_codes = codes(&two.diagnostics.concat());
                assert_eq!(
                    codes(&one.diagnostics),
                    two_codes,
                    "{feature} at {version:?}: one file and two files must agree"
                );
                assert_eq!(
                    two_codes.is_empty(),
                    admitted,
                    "{feature} at {version:?}: two files should be {}",
                    if admitted { "admitted" } else { "refused" }
                );
            }
        }
    }

    /// A STRUCT HAS NO PREDEFINED `==`, AND SAYING IT DID WAS A WRONG ANSWER RATHER THAN A LOOSE
    /// ONE (14.9).
    ///
    ///
    /// The accepting rows are the half that decides: an enum, a string, a class and a struct that
    /// DOES declare the operator all keep their comparison, and each is a rule this could take away
    /// without a single refusing row noticing.
    #[test]
    fn a_struct_has_no_predefined_equality() {
        let cases: [(&str, &[u16], &str); 8] = [
            (
                "struct Plain { public int v; } \
                 class P { static bool M(Plain a, Plain b) { return a == b; } }",
                &[19],
                "Operator '==' cannot be applied to operands of type 'Plain' and 'Plain'",
            ),
            (
                "struct Pair<T> { public int v; } \
                 class P { static bool M(Pair<string> a, Pair<string> b) { return a == b; } }",
                &[19],
                "Operator '==' cannot be applied to operands of type 'Pair<string>' and \
                 'Pair<string>'",
            ),
            (
                "struct Pair<T> { public int v; } \
                 class P { static bool M(Pair<string> a) { return a == null; } }",
                &[19],
                "Operator '==' cannot be applied to operands of type 'Pair<string>' and '<null>'",
            ),
            (
                "struct Pair<T> { public int v; } \
                 class P { static bool M(Pair<string> a, Pair<string> b) { return a != b; } }",
                &[19],
                "Operator '!=' cannot be applied to operands of type 'Pair<string>' and \
                 'Pair<string>'",
            ),
            ("enum E { A, B } class P { static bool M(E a, E b) { return a == b; } }", &[], ""),
            ("class P { static bool M(string a, string b) { return a == b; } }", &[], ""),
            ("class C { } class P { static bool M(C a, C b) { return a == b; } }", &[], ""),
            (
                "struct Money { public int v; \
                     public static bool operator ==(Money a, Money b) { return a.v == b.v; } \
                     public static bool operator !=(Money a, Money b) { return a.v != b.v; } \
                     public override bool Equals(object o) { return true; } \
                     public override int GetHashCode() { return v; } } \
                 class P { static bool M(Money a, Money b) { return a == b; } }",
                &[],
                "",
            ),
        ];
        for (source, expected, message) in cases {
            let result = compile_source_with(
                source,
                "e.cs",
                "e.dll",
                "e",
                &[],
                false,
                LexOptions {
                    version: LanguageVersion::CSharp2,
                    ..LexOptions::default()
                },
            );
            let errors: Vec<&Diagnostic> = result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            let codes: Vec<u16> = errors.iter().map(|diagnostic| diagnostic.code).collect();
            assert_eq!(codes, expected, "for {source}");
            if let Some(first) = errors.first() {
                assert_eq!(&*first.message, message, "for {source}");
            }
        }
    }

    /// THE SEVEN WAYS PARTS OF ONE TYPE CAN CONTRADICT EACH OTHER, each measured against csc on the
    /// same source at `/langversion:ISO-2` -- code and sentence.
    ///
    /// **THE ACCEPTING ROWS ARE HALF THE TABLE AND THEY ARE THE HALF THAT DECIDES.** A check that
    /// refuses too much passes every error row: a `where` clause on ONE part, a lone `partial`
    /// declaration with no second part, and a part that states no accessibility are all LEGAL, and
    /// each is a rule this could get backwards without a single error row noticing.
    #[test]
    fn the_parts_of_a_partial_type_must_agree() {
        let cases: [(&str, &[u16], &str); 11] = [
            (
                "public partial class W { } public class W { }",
                &[260],
                "Missing partial modifier on declaration of type 'W'; another partial declaration \
                 of this type exists",
            ),
            (
                "public partial class W { } public partial struct W { }",
                &[261],
                "Partial declarations of 'W' must be all classes, all record classes, all structs, \
                 all unions, all record structs, or all interfaces",
            ),
            (
                "public partial class W { } internal partial class W { }",
                &[262],
                "Partial declarations of 'W' have conflicting accessibility modifiers",
            ),
            (
                "public class A { } public class B { } \
                 public partial class W : A { } public partial class W : B { }",
                &[263],
                "Partial declarations of 'W' must not specify different base classes",
            ),
            (
                "public partial class W<T> { } public partial class W<U> { }",
                &[264],
                "Partial declarations of 'W<T>' must have the same type parameter names in the \
                 same order",
            ),
            (
                "public partial class W<T> where T : class { } \
                 public partial class W<T> where T : struct { }",
                &[265],
                "Partial declarations of 'W<T>' have inconsistent constraints for type parameter \
                 'T'",
            ),
            (
                "partial public class W { }",
                &[267],
                "The 'partial' modifier can only appear immediately before 'class', 'record', \
                 'struct', 'interface', 'event', an instance constructor name, or a method or \
                 property return type",
            ),
            (
                "public partial class W { int a; } public partial class W { int a; }",
                &[102],
                "The type 'W' already contains a definition for 'a'",
            ),
            (
                "public partial class W { public W() { } } public partial class W { public W() { } }",
                &[111],
                "Type 'W' already defines a member called 'W' with the same parameter types",
            ),
            (
                "public partial class W<T> where T : class { } public partial class W<T> { }",
                &[],
                "",
            ),
            (
                "public partial class W { } partial class W { }",
                &[],
                "",
            ),
        ];
        for (source, expected, message) in cases {
            let result = compile_source_with(
                source,
                "p.cs",
                "p.dll",
                "p",
                &[],
                false,
                LexOptions {
                    version: LanguageVersion::CSharp2,
                    ..LexOptions::default()
                },
            );
            let errors: Vec<&Diagnostic> = result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            let codes: Vec<u16> = errors.iter().map(|diagnostic| diagnostic.code).collect();
            assert_eq!(codes, expected, "for {source}");
            if let Some(first) = errors.first() {
                assert_eq!(&*first.message, message, "for {source}");
            }
        }
    }

    /// A PARTIAL TYPE SPLIT ACROSS FILES IS ONE `TypeDef` WITH BOTH FILES' MEMBERS, AND EACH PART
    /// BINDS UNDER ITS OWN FILE'S `using` DIRECTIVES.
    ///
    /// **THE `TypeDef` COUNT IS THE ASSERTION THAT MATTERS AND A CLEAN COMPILE DOES NOT MAKE IT.**
    /// Emitting each part where the walk reaches it produces an image that assembles: it is the CLR
    /// that refuses it, with `BadImageFormatException: Duplicate type with name 'Widget'`. A test
    /// that only checked for diagnostics passed under exactly that defect.
    ///
    /// Each file imports a namespace the other does not and uses it, so a merge that emitted both
    /// parts under one file's scope would fail to resolve one of them. No BCL type appears: this
    /// compilation has no references, and the point is the merge rather than the corlib.
    #[test]
    fn a_partial_type_split_across_files_is_one_typedef() {
        let a = "using N; \
                 namespace N { public class Ten { public static int Get() { return 10; } } } \
                 public partial class Widget { \
                     private int a; \
                     public void SetA(int v) { a = v + Ten.Get(); } \
                     public int A() { return a; } }";
        let b = "using M; \
                 namespace M { public class Two { public static int Get() { return 2; } } } \
                 public partial class Widget { \
                     private int b; \
                     public void SetB(int v) { b = v + Two.Get(); } \
                     public int Sum() { return a + b; } }";
        let sources = [(a, "a.cs"), (b, "b.cs")];
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let result = compile_sources_with(&sources, "w.dll", "w", &[], false, options);
        assert!(
            result.diagnostics.iter().all(|per_file| per_file.is_empty()),
            "{:?}",
            result.diagnostics
        );
        let image = result.image.expect("an image");
        let assembly = Assembly::read(&image).expect("the reader parses the image");
        let widgets = assembly
            .types()
            .filter(|ty| ty.name == "Widget")
            .count();
        assert_eq!(widgets, 1, "one TypeDef per type, not one per part");
        let widget = assembly.find_type("", "Widget").expect("the Widget type");
        let mut fields: Vec<&str> = widget.fields().filter_map(|field| field.name()).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["a", "b"], "both files' fields land in the one type");
        let mut methods: Vec<&str> = widget.methods().filter_map(|method| method.name()).collect();
        methods.sort_unstable();
        assert_eq!(methods, [".ctor", "A", "SetA", "SetB", "Sum"]);
    }

    /// A partial type's field initializers reach its constructors whichever file holds them, and a
    /// type with static initializers in two parts has one static constructor.
    #[test]
    fn a_partial_types_initializers_reach_its_constructors_in_either_file_order() {
        let a = "public partial class P { public int n = 40; public static int s = 1; }";
        let b = "public partial class P { public int m = 2; public static int t = 2; \
                 public int Value() { return n + m + s + t; } }";
        let compile = |sources: &[(&str, &str)]| {
            let options = LexOptions {
                version: LanguageVersion::CSharp2,
                ..LexOptions::default()
            };
            let result = compile_sources_with(sources, "p.dll", "p", &[], false, options);
            assert!(
                result.diagnostics.iter().all(|per_file| per_file.is_empty()),
                "{:?}",
                result.diagnostics
            );
            assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
            result.image.expect("an image")
        };
        let forward = compile(&[(a, "a.cs"), (b, "b.cs")]);
        let backward = compile(&[(b, "b.cs"), (a, "a.cs")]);
        let bare = compile(&[("public partial class P { public int Value() { return 0; } }", "c.cs")]);
        assert_eq!(body_of(&forward, ".ctor"), body_of(&backward, ".ctor"));
        assert!(body_of(&forward, ".ctor") > body_of(&bare, ".ctor"));
        for image in [&forward, &backward] {
            let assembly = Assembly::read(image).expect("the reader parses the image");
            let p = assembly.find_type("", "P").expect("the P type");
            let static_constructors =
                p.methods().filter(|method| method.name() == Some(".cctor")).count();
            assert_eq!(static_constructors, 1);
        }
    }

    /// A later part's members are emitted under that part's own file's `using` directives: a
    /// namespace another file imports does not make its names ambiguous, and an alias another file
    /// declares does not capture them.
    #[test]
    fn a_later_partial_part_is_emitted_under_its_own_files_usings() {
        let ambiguous = (
            "using N1; public partial class P { } \
             namespace N1 { public class T { public static int V = 1; } }",
            "using N2; public partial class P { public int M() { return T.V; } } \
             namespace N2 { public class T { public static int V = 42; } }",
        );
        let aliased = (
            "using T = N1.X; public partial class P { } \
             namespace N1 { public class X { public static int V = 1; } }",
            "using N2; public partial class P { public int M() { return T.V; } } \
             namespace N2 { public class T { public static int V = 42; } }",
        );
        for (a, b) in [ambiguous, aliased] {
            for sources in [[(a, "a.cs"), (b, "b.cs")], [(b, "b.cs"), (a, "a.cs")]] {
                let options = LexOptions {
                    version: LanguageVersion::CSharp2,
                    ..LexOptions::default()
                };
                let result = compile_sources_with(&sources, "p.dll", "p", &[], false, options);
                assert!(
                    result.diagnostics.iter().all(|per_file| per_file.is_empty()),
                    "{:?}",
                    result.diagnostics
                );
                assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
                assert!(result.image.is_some());
            }
        }
    }

    /// Initializers spliced into a constructor from another file keep a debug build emitting.
    #[test]
    fn a_partial_types_initializers_from_another_file_emit_with_debug_info() {
        let a = "public partial class P { int n = 40; }";
        let b = "public partial class P { public P() { } public int Value() { return n + 2; } }";
        for sources in [[(a, "a.cs"), (b, "b.cs")], [(b, "b.cs"), (a, "a.cs")]] {
            let options = LexOptions {
                version: LanguageVersion::CSharp2,
                ..LexOptions::default()
            };
            let result = compile_sources_with(&sources, "p.dll", "p", &[], true, options);
            assert!(result.emit_error.is_none(), "{:?}", result.emit_error);
            assert!(result.image.is_some() && result.pdb.is_some());
        }
    }

    /// A part that names something only ANOTHER part's file imported does not resolve, and the
    /// diagnostic lands on the file that wrote it.
    ///
    /// **THE CONTROL FOR THE TEST ABOVE.** Merging the parts into one file's scope would make this
    /// program compile, and nothing else in the suite would notice: it is a program that must be
    /// REFUSED, and a merge is exactly the change that would start accepting it.
    #[test]
    fn a_partial_part_does_not_inherit_another_file_s_usings() {
        let a = "using N; \
                 namespace N { public class Ten { public static int Get() { return 10; } } } \
                 public partial class Widget { public int A() { return Ten.Get(); } }";
        let b = "public partial class Widget { public int B() { return Ten.Get(); } }";
        let sources = [(a, "a.cs"), (b, "b.cs")];
        let options = LexOptions {
            version: LanguageVersion::CSharp2,
            ..LexOptions::default()
        };
        let result = compile_sources_with(&sources, "w.dll", "w", &[], false, options);
        assert!(
            result.diagnostics[0].is_empty(),
            "a.cs imported N: {:?}",
            result.diagnostics[0]
        );
        let codes: Vec<u16> = result.diagnostics[1]
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect();
        assert_eq!(codes, [103], "b.cs did not: {:?}", result.diagnostics[1]);
        assert!(result.image.is_none());
    }

    #[test]
    fn multi_document_pdb_attributes_each_method_to_its_own_file() {
        let a = "class A { static int Alpha() { int ax = 1; return ax; } }";
        let b = "class B { static int Beta() { int bx = 2; return bx; } }";
        let sources = [(a, "a.cs"), (b, "b.cs")];
        let result =
            compile_sources_with(&sources, "lib.dll", "lib", &[], true, LexOptions::default());
        assert!(
            result.diagnostics.iter().all(|d| d.is_empty()),
            "{:?}",
            result.diagnostics
        );
        assert!(result.image.is_some(), "{:?}", result.emit_error);
        let pdb_bytes = result.pdb.expect("a multi-source pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");

        assert_eq!(pdb.document_count(), 2);

        let mut docs: Vec<String> = (1..=pdb.method_count())
            .filter(|&rid| !pdb.sequence_points(rid).is_empty())
            .filter_map(|rid| pdb.method_document(rid))
            .collect();
        docs.sort();
        docs.dedup();
        assert!(docs.iter().any(|d| d.contains("a.cs")), "a.cs unattributed: {docs:?}");
        assert!(docs.iter().any(|d| d.contains("b.cs")), "b.cs unattributed: {docs:?}");

        let (rid, _il) = pdb.resolve_breakpoint("b.cs", 1).expect("a breakpoint in b.cs");
        assert!(pdb.method_document(rid).unwrap().contains("b.cs"));
    }

    #[test]
    fn pdb_queries_map_source_lines_and_breakpoints() {
        let source = "class Program\n{\n    static int Main()\n    {\n        int x = 6;\n        return x * 7;\n    }\n}\n";
        let unit = parse_compilation_unit(source).unit;
        let pdb_bytes = compile_unit_with_debug(&unit, "app.dll", "app", &[], source, "app.cs")
            .pdb
            .expect("a pdb");
        let pdb = lamella_metadata::PortablePdb::read(&pdb_bytes).expect("read the pdb");

        let points = pdb.sequence_points(2);
        assert_eq!(
            points.iter().map(|p| p.start_line).collect::<Vec<_>>(),
            [4, 5, 6, 7]
        );

        assert_eq!(pdb.source_location(2, 0).unwrap().start_line, 4);
        let line6 = points.iter().find(|p| p.start_line == 6).expect("a point on line 6");
        assert_eq!(
            pdb.source_location(2, line6.il_offset).unwrap().start_line,
            6
        );
        assert!(pdb.method_document(2).unwrap().contains("app.cs"));

        assert_eq!(
            pdb.resolve_breakpoint("app.cs", 6),
            Some((2, line6.il_offset))
        );
    }

    #[test]
    fn release_build_emits_no_pdb() {
        let unit = parse_compilation_unit("class Program { static int Main() { return 0; } }").unit;
        let result = compile_unit(&unit, "app.dll", "app");
        assert!(result.image.is_some());
        assert!(result.pdb.is_none());
    }

    #[test]
    fn local_variables_round_trip_through_the_reader() {
        use lamella_metadata::{Assembly, SigType};
        let unit = parse_compilation_unit(
            "class P { static int Run() { int a = 1; double b = 2.0; long c = 3; return a; } }",
        )
        .unit;
        let image = compile_unit(&unit, "lv.dll", "lv")
            .image
            .expect("the method emits");
        let assembly = Assembly::read(&image).expect("the image reads back");
        let run = assembly
            .find_type("", "P")
            .expect("type P is present")
            .methods()
            .find(|method| method.name() == Some("Run"))
            .expect("Run is present");
        assert_eq!(
            run.local_variables(),
            [SigType::I4, SigType::R8, SigType::I8]
        );
    }

    #[test]
    fn a_warning_does_not_block_emission() {
        let result = compile_source(
            "#warning carry on\nclass Program { static int Main() { return 0; } }",
            "w.cs",
            "w.dll",
            "w",
            &[],
            false,
        );
        assert!(result.image.is_some(), "{:?}", result.emit_error);
        assert_eq!(result.diagnostics.len(), 1);
        assert!(!result.diagnostics[0].is_error());
    }

    #[test]
    fn compiles_numeric_and_enum_casts() {
        let unit = parse_compilation_unit(
            "enum E { A, B, C } \
             class P { static int Main() { double d = 42.9; E c = E.C; return (int)d + (int)c; } }",
        )
        .unit;
        let result = compile_unit(&unit, "k.dll", "k");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_enum_typed_local_param_and_return() {
        let unit = parse_compilation_unit(
            "enum Color { Red, Green, Blue } \
             class P { \
                static Color Pick() { return Color.Blue; } \
                static int Rank(Color c) { if (c == Color.Blue) { return 42; } return 0; } \
                static int Main() { Color c = Pick(); return Rank(c); } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "c.dll", "c");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_delegate_creation_and_invocation() {
        let unit = parse_compilation_unit(
            "delegate int D(int x); \
             class P { static int Twice(int x) { return x * 2; } \
                static int Main() { D d = new D(Twice); return d(21); } }",
        )
        .unit;
        let result = compile_unit(&unit, "d.dll", "d");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_interface_dispatch() {
        let unit = parse_compilation_unit(
            "interface IAnimal { int Legs(); } \
             class Dog : IAnimal { public int Legs() { return 4; } } \
             class Spider : IAnimal { public int Legs() { return 8; } } \
             class P { static int Count(IAnimal a) { return a.Legs(); } \
                static int Main() { return Count(new Dog()) * 10 + Count(new Spider()) - 6; } }",
        )
        .unit;
        let result = compile_unit(&unit, "i.dll", "i");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_virtual_dispatch_and_inheritance() {
        let unit = parse_compilation_unit(
            "class A { public int X; public virtual int F() { return 1; } } \
             class B : A { public override int F() { return base.F() + 40; } \
                public int G() { return X; } } \
             class P { static int Main() { \
                B b = new B(); b.X = 1; A a = b; return a.F() + b.G(); } }",
        )
        .unit;
        let result = compile_unit(&unit, "v.dll", "v");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_blittable_struct() {
        let unit = parse_compilation_unit(
            "struct Point { public int X; public int Y; } \
             class P { static int Main() { \
                Point p = new Point(); p.X = 40; p.Y = 2; \
                Point q = p; q.X = 100; \
                return p.X + p.Y; \
             } }",
        )
        .unit;
        let result = compile_unit(&unit, "s.dll", "s");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_struct_method_and_field_return() {
        let unit = parse_compilation_unit(
            "struct Point { public int X; public int Y; public int Sum() { return X + Y; } } \
             class P { static int Main() { \
                Point p = new Point(); p.X = 13; p.Y = 8; \
                return p.Sum() + p.X + p.Y; \
             } }",
        )
        .unit;
        let result = compile_unit(&unit, "m.dll", "m");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_nested_struct_field_access() {
        let unit = parse_compilation_unit(
            "struct Inner { public int V; } struct Outer { public Inner I; public int N; } \
             class P { static int Main() { \
                Outer o = new Outer(); o.I.V = 40; o.N = 2; return o.I.V + o.N; } }",
        )
        .unit;
        let result = compile_unit(&unit, "n.dll", "n");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_explicit_struct_constructor() {
        let unit = parse_compilation_unit(
            "struct Point { public int X; public int Y; \
                public Point(int x, int y) { X = x; Y = y; } } \
             class P { static int Main() { \
                Point p = new Point(40, 2); Point q = new Point(); \
                return p.X + p.Y + q.X; } }",
        )
        .unit;
        let result = compile_unit(&unit, "c.dll", "c");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_class_constructor_and_base_chain() {
        for src in [
            "class Foo { public int V; public Foo(int v) { V = v; } } \
             class P { static int Main() { Foo f = new Foo(42); return f.V; } }",
            "class A { public int X; } \
             class B : A { public int Y; public B(int x, int y) { X = x; Y = y; } } \
             class P { static int Main() { B b = new B(40, 2); return b.X + b.Y; } }",
        ] {
            let unit = parse_compilation_unit(src).unit;
            let result = compile_unit(&unit, "c.dll", "c");
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            assert!(result.image.is_some(), "{:?}", result.emit_error);
        }
    }

    #[test]
    fn compiles_string_concatenation() {
        let unit = parse_compilation_unit(
            "class P { static string J(string a, string b) { return a + b; } \
             static int Main() { J(\"x\", \"y\"); return 0; } }",
        )
        .unit;
        let result = compile_unit(&unit, "s.dll", "s");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_boxing_and_unboxing() {
        for src in [
            "class P { static int Main() { int n = 42; object o = n; return (int)o; } }",
            "struct Pt { public int X; public int Y; } \
             class P { static int Main() { Pt p = new Pt(); p.X = 40; p.Y = 2; \
                object o = p; Pt q = (Pt)o; return q.X + q.Y; } }",
        ] {
            let unit = parse_compilation_unit(src).unit;
            let result = compile_unit(&unit, "b.dll", "b");
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            assert!(result.image.is_some(), "{:?}", result.emit_error);
        }
    }

    #[test]
    fn struct_layout_round_trips_through_the_reader() {
        use lamella_metadata::{Assembly, TargetLayout};
        let unit = parse_compilation_unit(
            "struct Point { public int X; public int Y; } \
             class P { static int Main() { Point p = new Point(); return p.X + p.Y; } }",
        )
        .unit;
        let image = compile_unit(&unit, "s.dll", "s").image.expect("emits");
        let assembly = Assembly::read(&image).expect("reads back");
        let point = assembly.find_type("", "Point").expect("Point type");
        let layout = assembly
            .value_type_layout(point.token(), &TargetLayout::ilp32())
            .expect("lays out");
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.alignment, 4);
        assert!(layout.reference_offsets.is_empty());
    }

    #[test]
    fn field_offset_resolves_a_field_token_to_its_layout_offset() {
        use lamella_metadata::{Assembly, TargetLayout};
        let unit = parse_compilation_unit(
            "struct Holder { public string Tag; public int N; } \
             class P { static int Main() { Holder h = new Holder(); h.N = 1; return h.N; } }",
        )
        .unit;
        let image = compile_unit(&unit, "f.dll", "f").image.expect("emits");
        let asm = Assembly::read(&image).expect("reads back");
        let holder = asm.find_type("", "Holder").expect("Holder type");
        let tag = holder.fields().find(|f| f.name() == Some("Tag")).unwrap();
        let n = holder.fields().find(|f| f.name() == Some("N")).unwrap();
        let target = TargetLayout::ilp32();
        assert_eq!(asm.field_offset(tag.token(), &target), Some(0));
        assert_eq!(asm.field_offset(n.token(), &target), Some(4));
    }

    #[test]
    fn reference_struct_layout_reports_the_gc_map() {
        use lamella_metadata::{Assembly, TargetLayout};
        let unit = parse_compilation_unit(
            "struct Holder { public string Tag; public int N; } \
             class P { static int Main() { Holder h = new Holder(); h.N = 1; return h.N; } }",
        )
        .unit;
        let image = compile_unit(&unit, "h.dll", "h").image.expect("emits");
        let assembly = Assembly::read(&image).expect("reads back");
        let holder = assembly.find_type("", "Holder").expect("Holder type");
        let layout = assembly
            .value_type_layout(holder.token(), &TargetLayout::ilp32())
            .expect("lays out");
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.reference_offsets, [0]);
    }

    #[test]
    fn compiles_enum_bitwise_and_case_labels() {
        let unit = parse_compilation_unit(
            "enum Perm { None = 0, Read = 1, Write = 2 } \
             class P { static int Main() { \
                Perm p = Perm.Read | Perm.Write; \
                switch (p & Perm.Write) { case Perm.Write: return 42; default: return 0; } \
             } }",
        )
        .unit;
        let result = compile_unit(&unit, "f.dll", "f");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_enum_members_and_comparison() {
        let source = "enum E { A, B = 5, C } \
                      class Program { static int Main() { if (E.C == E.B) { return 0; } return 42; } }";
        let unit = parse_compilation_unit(source).unit;
        let result = compile_unit(&unit, "e.dll", "e");
        assert_eq!(result.diagnostics.len(), 1, "{:?}", result.diagnostics);
        let warning = &result.diagnostics[0];
        assert_eq!((warning.namespace, warning.code), (CodeNamespace::Cs, 162));
        assert_eq!(warning.severity, Severity::Warning);
        assert_eq!(warning.span.slice(source), "return 0;");
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_foreach_over_an_array() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    int[] a = new int[3]; a[0] = 20; a[1] = 14; a[2] = 8; \
                    int sum = 0; \
                    foreach (int x in a) { sum = sum + x; } \
                    return sum; \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "fe.dll", "fe");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_switch() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    int x = 2; \
                    switch (x) { \
                        case 1: return 10; \
                        case 2: return 42; \
                        default: return 0; \
                    } \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "s.dll", "s");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_real_literals() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    double d = 42.0; float f = 1.5f; \
                    if (d > 41.5 && f > 1.0f) { return 42; } \
                    return 0; \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "r.dll", "r");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_try_catch_with_a_return_inside() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Main() { \
                    try { int x = 0; return 10 / x; } catch { return 42; } \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "t.dll", "t");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn compiles_try_finally() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int result; \
                static int Main() { \
                    try { result = 10; } finally { result = result + 32; } \
                    return result; \
                } \
             }",
        )
        .unit;
        let result = compile_unit(&unit, "t.dll", "t");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some(), "{:?}", result.emit_error);
    }

    #[test]
    fn resolve_method_reads_call_targets_back() {
        let unit = parse_compilation_unit(
            "class Program { \
                static int Helper() { return 5; } \
                static int Main() { return Helper(); } \
             }",
        )
        .unit;
        let image = compile_unit(&unit, "p.dll", "p").image.expect("an image");
        let assembly = lamella_metadata::Assembly::read(&image).expect("read");

        let helper = (1..=4)
            .filter_map(|rid| assembly.resolve_method(Token::new(0x06, rid)))
            .find(|method| method.name == Some("Helper"))
            .expect("Helper resolves");
        assert!(matches!(
            helper.kind,
            lamella_metadata::MethodKind::Definition(_)
        ));
        assert_eq!(helper.declaring_type.map(|name| name.name), Some("Program"));

        let object_ctor = assembly
            .resolve_method(Token::new(0x0A, 1))
            .expect("a member reference");
        assert_eq!(object_ctor.name, Some(".ctor"));
        assert_eq!(
            object_ctor
                .declaring_type
                .map(|name| (name.namespace, name.name)),
            Some(("System", "Object"))
        );
        assert_eq!(object_ctor.kind, lamella_metadata::MethodKind::Reference);
    }

    #[test]
    fn binding_errors_block_emission() {
        let unit = parse_compilation_unit("class C { int M() { return \"s\"; } }").unit;
        let result = compile_unit(&unit, "c.dll", "c");
        assert!(!result.diagnostics.is_empty());
        assert!(result.image.is_none());
    }

    #[test]
    fn a_call_taking_a_single_part_imported_type_resolves_at_emit() {
        let unit = parse_compilation_unit(
            "using N; namespace N { class Foo { } } \
             class Program { static void F(Foo f) { } \
             static int Main() { F(new Foo()); return 0; } }",
        )
        .unit;
        let result = compile_unit(&unit, "app.dll", "app");
        assert!(
            result.diagnostics.iter().all(|d| !d.is_error()),
            "unexpected diagnostics: {:?}",
            result.diagnostics
        );
        assert!(
            result.image.is_some(),
            "the call must resolve and emit (emit_error: {:?})",
            result.emit_error
        );
    }

    /// **A CONVERSION WHOSE TARGET IS REACHED BY A PREDEFINED REFERENCE CONVERSION MUST NOT CALL A
    /// CONVERSION OPERATOR**, because 17.9.3 forbids declaring one for such a pair -- to or from
    /// `object` or an interface-type, or between a type and its base type -- *"since a conversion
    /// would then already exist"*.
    ///
    /// The selection step accepts an operator whose return type merely CONVERTS to the target, and
    /// every type converts to `object`, so without the guard each of the first three rows here
    /// binds `op_Implicit` and calls it. **Against the real BCL that is an emit refusal, and
    /// `(object)aString` alone reaches it from every string cast in a program; from source it is
    /// worse than a refusal -- `(Base)d` returns an `Other`, so a virtual call through `b` answers
    /// from the wrong object with no diagnostic anywhere.**
    ///
    /// **`ToOther` IS THE INSTRUMENT, NOT A COURTESY ROW.** `(Other)t` is the case where the
    /// operator genuinely applies; a build whose search returned nothing at all satisfies every
    /// other assertion in this test. Only the row that must CONTAIN a call separates the fix from
    /// the sledgehammer.
    #[test]
    fn a_reference_conversion_never_calls_a_conversion_operator() {
        let result = compile_source(
            "interface IThing { }\n\
             class Base { }\n\
             class Other : Base, IThing { }\n\
             class Thing { public static implicit operator Other(Thing t) { return null; } }\n\
             class Derived : Base { public static implicit operator Other(Derived d) { return null; } }\n\
             class Impl : IThing { public static implicit operator Other(Impl i) { return null; } }\n\
             class Program {\n\
                 static object ToObject(Thing t) { return (object)t; }\n\
                 static Base ToBase(Derived d) { return (Base)d; }\n\
                 static IThing ToInterface(Impl i) { return (IThing)i; }\n\
                 static Other ToOther(Thing t) { return (Other)t; }\n\
                 static int Main() { return 0; }\n\
             }\n",
            "app.cs",
            "app.dll",
            "app",
            &[],
            false,
        );
        assert!(
            result.diagnostics.iter().all(|d| !d.is_error()),
            "the source must compile: {:?}",
            result.diagnostics
        );
        let image = result
            .image
            .unwrap_or_else(|| panic!("the program must emit (emit_error: {:?})", result.emit_error));
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");

        let calls = |name: &str| {
            let method = assembly
                .type_defs()
                .find(|t| t.name().is_some_and(|n| n.name == "Program"))
                .expect("Program is in the image")
                .methods()
                .find(|m| m.name() == Some(name))
                .unwrap_or_else(|| panic!("{name} is in the image"));
            method
                .body()
                .unwrap_or_else(|| panic!("{name} has a body"))
                .code
                .iter()
                .any(|instruction| instruction.opcode == lamella_cil::Opcode::Call)
        };

        assert!(!calls("ToObject"), "(object)t must box, not call op_Implicit");
        assert!(!calls("ToBase"), "(Base)d must upcast, not call op_Implicit");
        assert!(
            !calls("ToInterface"),
            "(IThing)i must be a reference conversion, not a call: 17.9.3 exists so that \
             \"no user-defined transformations occur when converting to an interface-type\""
        );
        assert!(
            calls("ToOther"),
            "the control row: (Other)t IS the operator's own conversion and must still call it"
        );
    }

    /// EVERY DECLARATION POSITION CARRIES THE METADATA FLAGS csc EMITS, ONE ROW EACH.
    ///
    /// **A MISSING FLAG IS INVISIBLE TO EVERY OTHER CHECK IN THIS TREE.** An emitter that does
    /// not write one and a binder that does not require it agree with each other, and only a
    /// consumer OUTSIDE the compilation disagrees -- so nothing inside can report it.
    ///
    /// **THE POSITIONS ARE THE TEST, NOT THE TOTAL.** A flag is rarely absent everywhere:
    /// `HideBySig` reaches constructors, virtuals, abstracts and event accessors while missing the
    /// rest, so a single method passes while three positions stay broken.
    #[test]
    fn every_declaration_position_carries_the_metadata_flags_csc_emits() {
        const HIDE_BY_SIG: u32 = 0x0080;
        const SPECIAL_NAME: u32 = 0x0800;
        const INIT_ONLY: u32 = 0x0020;
        const PARAM_OUT: u32 = 0x0002;

        let image = image_of_gated_source(
            "public class P {
                 public readonly int Fixed;
                 public int Mutable;
                 public int Instance() { return 1; }
                 public static int Static() { return 2; }
                 public int Prop { get { return 3; } }
                 public virtual int Virt() { return 4; }
                 public static P operator +(P a, P b) { return a; }
                 public static void Split(int v, out int lo, ref int hi) { lo = v; hi = v; }
                 public P() { }
             }",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let ty = assembly
            .type_defs()
            .find(|def| def.name().is_some_and(|n| n.name == "P"))
            .expect("P is a TypeDef");

        let method = |name: &str| {
            ty.methods()
                .find(|m| m.name() == Some(name))
                .unwrap_or_else(|| panic!("P has no method {name}"))
        };
        for name in [
            "Instance", "Static", "get_Prop", "op_Addition", "Split", "Virt", ".ctor",
        ] {
            assert!(
                method(name).flags() & HIDE_BY_SIG != 0,
                "{name} must carry HideBySig"
            );
        }
        assert!(
            method("op_Addition").flags() & SPECIAL_NAME != 0,
            "an operator must carry SpecialName"
        );
        assert!(
            method("Instance").flags() & SPECIAL_NAME == 0,
            "an ordinary method must NOT carry SpecialName"
        );

        let field = |name: &str| {
            ty.fields()
                .find(|f| f.name() == Some(name))
                .unwrap_or_else(|| panic!("P has no field {name}"))
        };
        assert!(
            field("Fixed").flags() & INIT_ONLY != 0,
            "a readonly field must carry InitOnly"
        );
        assert!(
            field("Mutable").flags() & INIT_ONLY == 0,
            "a writable field must NOT carry InitOnly"
        );

        let split: alloc::vec::Vec<(Option<&str>, u32)> =
            method("Split").params().map(|p| (p.name(), p.flags())).collect();
        assert_eq!(
            split
                .iter()
                .find(|(name, _)| *name == Some("lo"))
                .map(|(_, flags)| flags & PARAM_OUT),
            Some(PARAM_OUT),
            "an `out` parameter must carry Out: {split:?}"
        );
        assert_eq!(
            split
                .iter()
                .find(|(name, _)| *name == Some("hi"))
                .map(|(_, flags)| flags & PARAM_OUT),
            Some(0),
            "a `ref` parameter must NOT carry Out: {split:?}"
        );
        assert_eq!(
            split
                .iter()
                .find(|(name, _)| *name == Some("v"))
                .map(|(_, flags)| flags & PARAM_OUT),
            Some(0),
            "a by-value parameter must NOT carry Out: {split:?}"
        );
    }

    /// `[In]` and `[Out]` reach the `Param` row's own FLAGS (II.23.1.13).
    ///
    /// **THE METHOD HAS A BODY ON PURPOSE.** Its `Param` rows come from `bound_parameter_names`
    /// off the BOUND parameter list, which is the path an ordinary method takes and the one that
    /// cannot see syntax; the abstract/interface/delegate/P-Invoke paths build theirs from
    /// `parameter_names` instead. A version of this fix that only taught the syntactic builder
    /// passed nothing and every attributed flag read `0x0000` -- the same tell
    /// `emit_declared_parameter_metadata` records for the default-value case, which is why the
    /// bits are applied there rather than in either builder.
    ///
    #[test]
    fn in_and_out_attributes_reach_the_param_flags() {
        const PARAM_IN: u32 = 0x0001;
        const PARAM_OUT: u32 = 0x0002;

        let image = image_of_gated_source(
            "namespace System { public class Attribute { } }
             namespace System.Runtime.InteropServices {
                 public class InAttribute : System.Attribute { }
                 public class OutAttribute : System.Attribute { }
             }
             public class P {
                 public void M(
                     [System.Runtime.InteropServices.In] int marked_in,
                     [System.Runtime.InteropServices.Out] int marked_out,
                     [System.Runtime.InteropServices.In][System.Runtime.InteropServices.Out] ref int both,
                     out int by_out,
                     ref int by_ref,
                     int plain) { by_out = 0; }
             }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let rows: alloc::vec::Vec<(Option<&str>, u32)> = assembly
            .type_defs()
            .find(|def| def.name().is_some_and(|n| n.name == "P"))
            .expect("P is a TypeDef")
            .methods()
            .find(|m| m.name() == Some("M"))
            .expect("P has M")
            .params()
            .map(|p| (p.name(), p.flags()))
            .collect();
        let flags = |name: &str| -> u32 {
            rows.iter()
                .find(|(n, _)| *n == Some(name))
                .unwrap_or_else(|| panic!("M has no parameter {name}: {rows:?}"))
                .1
                & (PARAM_IN | PARAM_OUT)
        };
        assert_eq!(flags("marked_in"), PARAM_IN, "[In] sets In: {rows:?}");
        assert_eq!(flags("marked_out"), PARAM_OUT, "[Out] sets Out: {rows:?}");
        assert_eq!(
            flags("both"),
            PARAM_IN | PARAM_OUT,
            "[In][Out] ref sets both: {rows:?}"
        );
        assert_eq!(flags("by_out"), PARAM_OUT, "`out` still sets Out: {rows:?}");
        assert_eq!(flags("by_ref"), 0, "`ref` sets neither: {rows:?}");
        assert_eq!(flags("plain"), 0, "by-value sets neither: {rows:?}");
    }

    /// A USER attribute on a parameter becomes a `CustomAttribute` row on that `Param`, and a
    /// PSEUDO-CUSTOM one does not.
    ///
    /// **PLACEMENT, NOT A COUNT.** A count cannot tell a row on the right parameter from one on
    /// the method or on the parameter beside it, and putting the row on the wrong parent is the
    /// failure this whole path exists to avoid -- `ParameterInfo.GetCustomAttributes` reads the
    /// `Param` token and nothing else.
    ///
    #[test]
    fn a_user_attribute_on_a_parameter_becomes_a_row_on_that_param() {
        let image = image_of_gated_source(
            "namespace System { public class Attribute { } }
             namespace System.Runtime.InteropServices {
                 public class InAttribute : System.Attribute { }
             }
             public class MarkAttribute : System.Attribute { }
             public class P {
                 public void M(
                     [Mark] int tagged,
                     [Mark][System.Runtime.InteropServices.In] int tagged_and_in,
                     [System.Runtime.InteropServices.In] int only_in,
                     int plain) { }
             }\n",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let method = assembly
            .type_defs()
            .find(|def| def.name().is_some_and(|n| n.name == "P"))
            .expect("P is a TypeDef")
            .methods()
            .find(|m| m.name() == Some("M"))
            .expect("P has M");
        let named: alloc::vec::Vec<(Option<&str>, Vec<String>)> = method
            .params()
            .map(|p| (p.name(), attribute_names_on(&assembly, p.token())))
            .collect();
        let on = |name: &str| -> Vec<String> {
            named
                .iter()
                .find(|(n, _)| *n == Some(name))
                .unwrap_or_else(|| panic!("M has no parameter {name}: {named:?}"))
                .1
                .clone()
        };
        assert_eq!(on("tagged"), [".MarkAttribute".to_string()], "{named:?}");
        assert_eq!(
            on("tagged_and_in"),
            [".MarkAttribute".to_string()],
            "[In] must not add a row beside the user attribute: {named:?}"
        );
        assert!(
            on("only_in").is_empty(),
            "[In] alone leaves the parameter with no CustomAttribute row: {named:?}"
        );
        assert!(on("plain").is_empty(), "{named:?}");
        assert!(
            attribute_names_on(&assembly, method.token()).is_empty(),
            "a parameter's attribute must not hang off the method row"
        );
    }

    #[test]
    fn compile_source_compiles_clean_source_with_a_pdb() {
        let result = compile_source(
            "class Program { static int Main() { return 42; } }",
            "app.cs",
            "app.dll",
            "app",
            &[],
            true,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.image.is_some());
        assert!(result.pdb.is_some());
    }

    /// A `params` method declared in ONE assembly and called in expanded form from ANOTHER.
    ///
    /// **THE SECOND ASSEMBLY IS THE ENTIRE TEST.** In a single compilation the binder still has
    /// the source, so `Add(1, 2, 3)` binds from the syntax and a lost `[ParamArrayAttribute]`
    /// shows up nowhere. Across the boundary there is only metadata: with no marker the callee's
    /// signature reads as a plain `int[]` parameter, the expanded call finds no applicable
    /// overload, and the consumer fails with CS1501. That is the shape every real program has --
    /// corlib is a separate assembly -- and it is what this test was written against, having first
    /// been measured as a failure.
    #[test]
    fn a_params_method_binds_expanded_across_an_assembly_boundary() {
        let library = compile_source(
            "public class Sum { public static int Add(params int[] values) { return 0; } }",
            "lib.cs",
            "lib.dll",
            "lib",
            &[],
            false,
        );
        let library_image = library.image.expect("the library emits");
        let reference = Assembly::read(&library_image).expect("the emitted library parses");
        let consumer = compile_source(
            "class Program { static int Main() { return Sum.Add(1, 2, 3); } }",
            "app.cs",
            "app.dll",
            "app",
            &[reference],
            false,
        );
        assert!(
            consumer.diagnostics.is_empty(),
            "an expanded call on an imported params method must bind: {:?}",
            consumer.diagnostics
        );
        assert!(consumer.image.is_some(), "the consumer emits");
    }

    /// Every member kind that can DECLARE a parameter array marks it in metadata.
    ///
    /// **ENUMERATED BECAUSE THE MARKING IS SPREAD OVER SIX EMIT PATHS AND LANDED IN FIVE.** A
    /// concrete method, an abstract one, an interface method, a delegate's `Invoke`, an indexer
    /// accessor, a constructor and a P/Invoke each reach a different `add_*_method`, and the first
    /// pass wired every path but the ordinary concrete method -- the one nearly every program
    /// uses. A test naming one kind would have passed. The set below is compared WHOLE, so a new
    /// member kind that forgets the marker fails here rather than at a user's assembly boundary.
    ///
    /// The expected names come from reading the source beside them; the actual ones are read back
    /// out of the emitted image through `param_array_params` -- the same function the importer
    /// uses, so this measures what a consumer would actually see.
    #[test]
    fn every_member_kind_that_can_declare_a_params_array_marks_it() {
        let result = compile_source(
            "public delegate void Sink(params int[] items);
             public interface IAccept { int Take(params int[] values); }
             public abstract class Shape
             {
                 public abstract int Abstract(params int[] rest);
                 public int Concrete(params int[] rest) { return 0; }
                 public int this[params int[] index] { get { return 0; } }
                 public Shape(params int[] seed) { }
                 public int Unmarked(int plain) { return plain; }
             }",
            "kinds.cs",
            "kinds.dll",
            "kinds",
            &[],
            false,
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let Some(image) = result.image else {
            panic!("the declarations emit: {:?}", result.emit_error)
        };
        let assembly = Assembly::read(&image).expect("the emitted image parses");
        let marked_rows = assembly.param_array_params();
        let mut marked: Vec<String> = Vec::new();
        for type_def in assembly.type_defs() {
            for method in type_def.methods() {
                let Some(name) = method.name() else { continue };
                if method
                    .params()
                    .any(|parameter| marked_rows.contains(&parameter.token().row()))
                {
                    marked.push(name.into());
                }
            }
        }
        marked.sort();
        assert_eq!(
            marked,
            alloc::vec![
                ".ctor".to_string(),
                "Abstract".to_string(),
                "Concrete".to_string(),
                "Invoke".to_string(),
                "Take".to_string(),
                "get_Item".to_string(),
            ],
            "the marked members must be exactly the ones declaring a parameter array"
        );
    }

    #[test]
    fn compile_source_surfaces_syntax_errors_without_a_binder_cascade() {
        let result = compile_source(
            "class Program { static int Main() { int x = $; return Missing(); } }",
            "app.cs",
            "app.dll",
            "app",
            &[],
            false,
        );
        assert!(result.image.is_none());
        assert!(!result.diagnostics.is_empty());
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == 103),
            "binder cascade was not suppressed: {:?}",
            result.diagnostics
        );
    }

    /// The self-`TypeRef` mechanism the corlib ratchet counts, reduced to one struct: a member
    /// written inside its own namespace names its neighbour BARE (`S Create()`), the signature
    /// minter's SYNTACTIC key misses the token table -- which registered the full name -- and
    /// the old fall-through minted a `TypeRef` into the default scope for a type defined forty
    /// rows up. The fix re-asks with the RESOLVED symbol and aliases the syntactic key to the
    /// def token; this holds it at the one-struct scale the ratchet cannot localize.
    /// The emit half of that defect: a simple name shared by two namespaces must serialize as the
    /// SCOPE-LOCAL type's TypeDef, never as a raw simple name. The raw name missed the (fully
    /// keyed) enum registry, so the field serialized CLASS where the enum is a VALUETYPE, and
    /// the image failed to LOAD on .NET with a value-type mismatch -- a build that succeeds and
    /// an artifact that cannot run.
    #[test]
    fn a_simple_name_shared_by_two_namespaces_emits_the_scope_local_identity() {
        let compilation = compile_source(
            "namespace Some.Where { public enum Marker { A = 0 } } \
             namespace Other.Place { public enum Marker { B = 5 } \
             public class P { private static Marker _f; \
                 static int Main() { _f = Marker.B; return (int)_f; } } }",
            "test.cs",
            "test.dll",
            "test",
            &[],
            false,
        );
        assert!(
            compilation.diagnostics.iter().all(|d| !d.is_error()),
            "unexpected diagnostics: {:?}",
            compilation.diagnostics
        );
        let image = compilation.image.expect("the colliding-name program compiles to an image");
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let marker_refs: alloc::vec::Vec<String> = assembly
            .type_refs()
            .filter_map(|r| r.name())
            .filter(|n| n.name == "Marker")
            .map(|n| alloc::format!("{}.{}", n.namespace, n.name))
            .collect();
        assert!(
            marker_refs.is_empty(),
            "a local enum leaked into a TypeRef: {marker_refs:?}"
        );
        let field_sig = assembly
            .type_defs()
            .find(|def| def.name().is_some_and(|n| n.name == "P"))
            .and_then(|def| def.fields().find(|f| f.name() == Some("_f")))
            .and_then(|f| f.signature())
            .expect("P._f has a readable signature");
        assert!(
            matches!(field_sig, lamella_metadata::SigType::ValueType(_)),
            "an enum field must serialize VALUETYPE, got {field_sig:?}"
        );
    }

    #[test]
    fn a_bare_mention_inside_its_own_namespace_mints_no_self_type_ref() {
        let compilation = compile_source(
            "namespace N { public struct S { private int _x;
                 public static S Create() { S v = new S(); v._x = 1; return v; }
                 public S Twin() { return Create(); } } }",
            "test.cs",
            "test.dll",
            "test",
            &[],
            false,
        );
        assert!(
            compilation.diagnostics.iter().all(|d| !d.is_error()),
            "unexpected diagnostics: {:?}",
            compilation.diagnostics
        );
        let image = compilation.image.expect("the struct compiles to an image");
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let defined: alloc::vec::Vec<(String, String)> = assembly
            .type_defs()
            .filter_map(|def| def.name())
            .map(|n| (n.namespace.to_string(), n.name.to_string()))
            .collect();
        let self_refs: alloc::vec::Vec<String> = assembly
            .type_refs()
            .filter_map(|r| r.name())
            .filter(|n| defined.iter().any(|(ns, name)| ns == n.namespace && name == n.name))
            .map(|n| format!("{}.{}", n.namespace, n.name))
            .collect();
        assert!(
            self_refs.is_empty(),
            "the image references types it defines: {self_refs:?}"
        );
    }

    /// The other three self-reference mechanisms, at one-file scale -- each one reached by a
    /// DIFFERENT door, which is why the corlib ratchet counted three rows after the struct-`.ctor`
    /// fix closed the first two.
    ///
    ///
    /// **A renamed indexer arrives through a NAME, not through a missing guard.** `s[i]` lowers to
    /// a hard-named `get_Chars`, while the token pre-pass reserves an indexer's accessor under the
    /// model's synthetic `get_Item` -- so the guard that WAS there asked a question the table could
    /// not answer, and minted.
    ///
    /// **A constructor with an explicit chain must not pay for the implicit one.** Computing the
    /// base call before consulting the initializer MINTS a reference to the base's PARAMETERLESS
    /// constructor -- which a base like `Handle(bool, bool)` does not have, so the rows would name
    /// a member nothing declares and nothing calls.
    ///
    /// Both halves are asserted, because they fail independently: no `TypeRef` may name a type
    /// this module defines, AND no `MemberRef` may name one of these members however its parent is
    /// spelled (a `MemberRef` may hang off a `TypeDef`, which the first assertion cannot see).
    #[test]
    fn a_module_defining_the_bcl_types_its_lowerings_name_mints_no_reference_to_them() {
        let compilation = compile_source(
            "namespace System { \
                 public class Attribute { } \
                 public struct RuntimeTypeHandle { } \
                 public sealed class String { \
                     [System.Runtime.CompilerServices.IndexerName(\"Chars\")] \
                     public char this[int index] { get { return 'x'; } } \
                     public static string Concat(string a, string b) { return b; } } \
                 public class Type { \
                     public static Type GetTypeFromHandle(RuntimeTypeHandle handle) { return null; } } } \
             namespace System.Runtime.CompilerServices { \
                 public sealed class IndexerNameAttribute : System.Attribute { \
                     public IndexerNameAttribute(string indexerName) { } } } \
             namespace P { \
                 public abstract class Handle { internal Handle(bool a, bool b) { } } \
                 public sealed class Event : Handle { public Event(bool state) : base(state, true) { } } \
                 public class Q { \
                     public static string Join(string a, string b) { return a + b; } \
                     public static char First(string s) { return s[0]; } \
                     public static object Reflect() { return typeof(Q); } } }",
            "test.cs",
            "test.dll",
            "test",
            &[],
            false,
        );
        assert!(
            compilation.diagnostics.iter().all(|d| !d.is_error()),
            "unexpected diagnostics: {:?}",
            compilation.diagnostics
        );
        let image = compilation.image.expect("the corlib-shaped program compiles to an image");
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let defined: alloc::vec::Vec<(String, String)> = assembly
            .type_defs()
            .filter_map(|def| def.name())
            .map(|n| (n.namespace.to_string(), n.name.to_string()))
            .collect();
        let self_refs: alloc::vec::Vec<String> = assembly
            .type_refs()
            .filter_map(|r| r.name())
            .filter(|n| defined.iter().any(|(ns, name)| ns == n.namespace && name == n.name))
            .map(|n| format!("{}.{}", n.namespace, n.name))
            .collect();
        assert!(
            self_refs.is_empty(),
            "the image references types it defines: {self_refs:?}"
        );
        let defined_tokens: alloc::vec::Vec<Token> =
            assembly.type_defs().map(|def| def.token()).collect();
        let referenced: alloc::vec::Vec<String> = assembly
            .member_refs()
            .filter(|member| {
                let parent = member.parent();
                match parent.table() {
                    TYPE_DEF => defined_tokens.contains(&parent),
                    TYPE_REF => assembly
                        .type_ref(parent.row())
                        .and_then(|r| r.name())
                        .is_some_and(|n| {
                            defined.iter().any(|(ns, name)| ns == n.namespace && name == n.name)
                        }),
                    _ => false,
                }
            })
            .map(|member| member.name().unwrap_or("<unnamed>").to_string())
            .collect();
        assert!(
            referenced.is_empty(),
            "a member of a type this module defines was referenced rather than called: {referenced:?}"
        );
    }

    // ---------------------------------------------------------------------------------------
    // The three interop-layout tables: ClassLayout (II.22.8), FieldLayout (II.22.16) and
    // FieldMarshal (II.22.17).
    // ---------------------------------------------------------------------------------------

    /// The interop declarations a layout test needs, DECLARED IN THE TEST'S OWN SOURCE.
    ///
    /// **THIS IS NOT CONVENIENCE, IT IS WHAT PUTS THE SHIPPING BRANCH UNDER THE ASSERTION.**
    /// `interop::constant` resolves `LayoutKind.Explicit` by asking the binder for the type and the
    /// MODEL for the member's constant. Source that never declares `LayoutKind` leaves the model
    /// without it, the lookup fails, and the reader returns `None` -- so every assertion below
    /// would be about a compiler that emitted nothing, and would go on passing if the resolution
    /// were deleted outright. A bare-source unit test exercising a branch that never ships is the
    /// exact shape that let `catching_or_throwing_a_non_exception_type_is_cs0155` pass for a month
    /// against a compiler emitting the wrong code.
    ///
    ///
    const INTEROP_DECLARATIONS: &str = "
        using System.Runtime.InteropServices;
        namespace System { public class Attribute { } }
        namespace System.Runtime.InteropServices {
            enum LayoutKind { Sequential = 0, Explicit = 2, Auto = 3 }
            enum CharSet { None = 1, Ansi = 2, Unicode = 3, Auto = 4 }
            enum UnmanagedType {
                Bool = 2, I4 = 7, U4 = 8, LPStr = 20, ByValTStr = 23,
                ByValArray = 30, LPArray = 42
            }
            class StructLayoutAttribute : System.Attribute {
                public StructLayoutAttribute(LayoutKind value) { }
                public CharSet CharSet;
                public int Pack;
                public int Size;
            }
            class FieldOffsetAttribute : System.Attribute {
                public FieldOffsetAttribute(int offset) { }
            }
            class MarshalAsAttribute : System.Attribute {
                public MarshalAsAttribute(UnmanagedType unmanagedType) { }
                public UnmanagedType ArraySubType;
                public int SizeConst;
                public short SizeParamIndex;
            }
        }
        ";

    /// Compiles `source` beside [`INTEROP_DECLARATIONS`] and returns the image.
    fn interop_image(source: &str) -> Vec<u8> {
        let mut whole = String::from(INTEROP_DECLARATIONS);
        whole.push_str(source);
        let result = compile_source(&whole, "i.cs", "i.dll", "i", &[], false);
        assert!(
            result.diagnostics.iter().all(|d| !d.is_error()),
            "the interop source must bind cleanly: {:?}",
            result.diagnostics
        );
        result.image.expect("the interop source emits")
    }

    /// Every `ClassLayout` row as `(type name, PackingSize, ClassSize)`, read back through the
    /// metadata reader rather than remembered from the write.
    fn class_layout_rows(image: &[u8]) -> Vec<(String, u32, u32)> {
        let assembly = lamella_metadata::Assembly::read(image).expect("the image parses");
        let tables = assembly.tables();
        (1..=tables.row_count(lamella_metadata::tables::table::CLASS_LAYOUT))
            .filter_map(|index| {
                let row = tables.row(lamella_metadata::tables::table::CLASS_LAYOUT, index)?;
                let parent = Token::new(TYPE_DEF, row.raw(2));
                let name = assembly
                    .type_defs()
                    .find(|def| def.token() == parent)
                    .and_then(|def| def.name().map(|n| String::from(n.name)))
                    .unwrap_or_else(|| String::from("<unnamed>"));
                Some((name, row.raw(0), row.raw(1)))
            })
            .collect()
    }

    /// Every `FieldLayout` row as `(field name, Offset)`.
    fn field_layout_rows(image: &[u8]) -> Vec<(String, u32)> {
        let assembly = lamella_metadata::Assembly::read(image).expect("the image parses");
        let tables = assembly.tables();
        (1..=tables.row_count(lamella_metadata::tables::table::FIELD_LAYOUT))
            .filter_map(|index| {
                let row = tables.row(lamella_metadata::tables::table::FIELD_LAYOUT, index)?;
                let field = Token::new(FIELD, row.raw(1));
                let name = assembly
                    .type_defs()
                    .flat_map(|def| def.fields().collect::<Vec<_>>())
                    .find(|f| f.token() == field)
                    .and_then(|f| f.name())
                    .unwrap_or("<unnamed>")
                    .to_string();
                Some((name, row.raw(0)))
            })
            .collect()
    }

    /// Every `FieldMarshal` row as `(parent token, descriptor bytes)` -- the descriptor fetched
    /// from the blob heap, so the assertion is on the BYTES a consumer reads and not on a row
    /// merely existing.
    fn field_marshal_rows(image: &[u8]) -> Vec<(Token, Vec<u8>)> {
        let assembly = lamella_metadata::Assembly::read(image).expect("the image parses");
        let tables = assembly.tables();
        (1..=tables.row_count(lamella_metadata::tables::table::FIELD_MARSHAL))
            .filter_map(|index| {
                let row = tables.row(lamella_metadata::tables::table::FIELD_MARSHAL, index)?;
                let blob = assembly.image().blob().get(row.raw(1)).ok()?;
                Some((row.token(0), blob.to_vec()))
            })
            .collect()
    }

    /// The `FieldMarshal` descriptor attached to the field named `name`, with the field's own
    /// `HasFieldMarshal` bit -- the PAIR, because either half alone is the defect
    /// `add_field_marshal` exists to make impossible.
    fn marshal_of_field(image: &[u8], name: &str) -> Option<(bool, Vec<u8>)> {
        let assembly = lamella_metadata::Assembly::read(image).expect("the image parses");
        let field = assembly
            .type_defs()
            .flat_map(|def| def.fields().collect::<Vec<_>>())
            .find(|f| f.name() == Some(name))?;
        let has_bit = field.flags() & 0x1000 != 0;
        let descriptor = field_marshal_rows(image)
            .into_iter()
            .find(|(parent, _)| *parent == field.token())
            .map(|(_, blob)| blob)?;
        Some((has_bit, descriptor))
    }

    #[test]
    fn a_struct_layout_attribute_becomes_type_flags_and_a_class_layout_row() {
        let image = interop_image(
            "
            [StructLayout(LayoutKind.Explicit, Size = 16)] struct Ex { }
            [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode, Pack = 1)] class Seq { }
            [StructLayout(LayoutKind.Auto)] struct Au { }
            ",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let flags = |name: &str| {
            assembly
                .type_defs()
                .find(|d| d.name().is_some_and(|n| n.name == name))
                .expect("the type is in the image")
                .flags()
        };
        assert_eq!(flags("Ex") & 0x18, 0x10, "LayoutKind.Explicit");
        assert_eq!(flags("Seq") & 0x18, 0x08, "LayoutKind.Sequential");
        assert_eq!(flags("Au") & 0x18, 0x00, "LayoutKind.Auto on a struct");
        assert_eq!(flags("Seq") & 0x3_0000, 0x1_0000, "CharSet.Unicode");
        assert_eq!(flags("Ex") & 0x3_0000, 0x0, "no CharSet is AnsiClass");

        let mut rows = class_layout_rows(&image);
        rows.sort();
        assert_eq!(
            rows,
            alloc::vec![(String::from("Ex"), 0, 16), (String::from("Seq"), 1, 0)],
            "a ClassLayout row iff Pack or Size is nonzero"
        );
    }

    /// A layout argument written as an EXPRESSION is its value, as any attribute argument is:
    /// csc writes `.pack 2` for `Pack = 1 + 1`, `.size 16` for `Size = 4 * 4` and offset 4
    /// for `[FieldOffset(2 * 2)]`, and a `const` of the type is in reach.
    #[test]
    fn a_layout_argument_written_as_an_expression_is_its_value() {
        let image = interop_image(
            "
            [StructLayout(LayoutKind.Sequential, Pack = 1 + 1)] struct Packed { public byte X; public int Y; }
            [StructLayout(LayoutKind.Explicit, Size = 4 * 4)] struct Sized {
                const int Base = 8;
                [FieldOffset(2 * 2)] public int First;
                [FieldOffset(Base)] public int Second;
            }
            ",
        );
        let mut classes = class_layout_rows(&image);
        classes.sort();
        assert_eq!(
            classes,
            alloc::vec![(String::from("Packed"), 2, 0), (String::from("Sized"), 0, 16)]
        );
        let mut fields = field_layout_rows(&image);
        fields.sort();
        assert_eq!(
            fields,
            alloc::vec![(String::from("First"), 4), (String::from("Second"), 8)]
        );
    }

    #[test]
    fn a_field_offset_attribute_becomes_a_field_layout_row_and_no_custom_attribute() {
        let image = interop_image(
            "
            [StructLayout(LayoutKind.Explicit, Size = 12)] struct Overlap {
                [FieldOffset(4)] public int First;
                [FieldOffset(6)] public int Second;
            }
            ",
        );
        let mut rows = field_layout_rows(&image);
        rows.sort();
        assert_eq!(
            rows,
            alloc::vec![(String::from("First"), 4), (String::from("Second"), 6)]
        );

        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let field = assembly
            .type_defs()
            .flat_map(|def| def.fields().collect::<Vec<_>>())
            .find(|f| f.name() == Some("First"))
            .expect("the field is in the image");
        assert_eq!(
            assembly.custom_attributes(field.token()).count(),
            0,
            "[FieldOffset] is pseudo-custom: it becomes the row and nothing else"
        );
    }

    #[test]
    fn a_marshal_as_attribute_becomes_a_field_marshal_row_with_the_bytes_csc_writes() {
        let image = interop_image(
            "
            class Carrier {
                [MarshalAs(UnmanagedType.ByValArray, ArraySubType = UnmanagedType.I4, SizeConst = 3)]
                public int[] Fixed;
                [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 4)] public string Text;
                [MarshalAs(UnmanagedType.LPStr)] public string Plain;
                [MarshalAs(UnmanagedType.LPArray)] public int[] Loose;
                [MarshalAs(UnmanagedType.LPArray, SizeConst = 5)] public int[] Counted;
            }
            ",
        );
        assert_eq!(
            marshal_of_field(&image, "Fixed"),
            Some((true, alloc::vec![0x1E, 0x03, 0x07]))
        );
        assert_eq!(
            marshal_of_field(&image, "Text"),
            Some((true, alloc::vec![0x17, 0x04]))
        );
        assert_eq!(
            marshal_of_field(&image, "Plain"),
            Some((true, alloc::vec![0x14]))
        );
        assert_eq!(
            marshal_of_field(&image, "Loose"),
            Some((true, alloc::vec![0x2A, 0x50]))
        );
        assert_eq!(
            marshal_of_field(&image, "Counted"),
            Some((true, alloc::vec![0x2A, 0x50, 0x00, 0x05, 0x00]))
        );
    }

    #[test]
    fn a_marshal_as_on_a_parameter_and_on_a_return_reaches_their_param_rows() {
        let image = interop_image(
            "
            class MethodCarrier {
                [return: MarshalAs(UnmanagedType.Bool)]
                public static bool Convert(
                    [MarshalAs(UnmanagedType.LPArray, ArraySubType = UnmanagedType.I4, SizeParamIndex = 1)]
                    int[] values,
                    int length) { return false; }
            }
            ",
        );
        let assembly = lamella_metadata::Assembly::read(&image).expect("the image parses");
        let method = assembly
            .type_defs()
            .flat_map(|d| d.methods().collect::<Vec<_>>())
            .find(|m| m.name() == Some("Convert"))
            .expect("the method is in the image");
        let mut by_sequence: Vec<(u32, u32, Vec<u8>)> = method
            .params()
            .filter_map(|p| {
                let descriptor = field_marshal_rows(&image)
                    .into_iter()
                    .find(|(parent, _)| *parent == p.token())
                    .map(|(_, blob)| blob)?;
                Some((p.sequence(), p.flags(), descriptor))
            })
            .collect();
        by_sequence.sort_by_key(|(sequence, _, _)| *sequence);
        assert_eq!(
            by_sequence,
            alloc::vec![
                (0, 0x2000, alloc::vec![0x02]),
                (1, 0x2000, alloc::vec![0x2A, 0x07, 0x01]),
            ],
            "the return parameter and the first declared one, each with its own descriptor"
        );
        assert_eq!(field_marshal_rows(&image).len(), 2);
    }

    /// A numbering of `rows`, each `(owner, name)` reserved in order from row 1, as the pre-pass
    /// records it.
    fn numbered(rows: &[(&str, &str)]) -> Tokens {
        let mut tokens = Tokens::new();
        let mut next_method = 0;
        for (owner, name) in rows {
            reserve_method_row(&mut tokens, &mut next_method, &type_symbol_from_dotted(owner), name);
        }
        tokens
    }

    /// An image whose `MethodDef` rows carry `names`, in order.
    fn written(names: &[&str]) -> ImageBuilder {
        let mut image = ImageBuilder::new("test.dll", "test");
        let object = image.object_type();
        image.add_type("", "K", object, 0x0000_0001);
        let signature = [0x00u8, 0x00, 0x01];
        for name in names {
            image.add_method(name, &signature, &[0x06, 0x2A], 0x0006 | 0x0010, 0, &[]);
        }
        image
    }

    /// The row and both sides `check_method_rows` reports, or `None` when it passes.
    pub(super) fn refusal(image: &ImageBuilder, tokens: &Tokens) -> Option<(u32, String, String)> {
        match check_method_rows(image, tokens) {
            Ok(()) => None,
            Err(crate::EmitError::MethodRowMismatch {
                row,
                numbered,
                written,
            }) => Some((row, numbered, written)),
            Err(other) => panic!("not a row refusal: {other}"),
        }
    }

    /// THE LAMBDA SHAPE: a row the numbering never counted, written at the end of `K`'s run, so
    /// `Program`'s first method was numbered one row early -- a lambda reading only `this` in an
    /// early class, as its first numbering left it.
    #[test]
    fn a_row_written_after_a_types_numbered_run_is_refused() {
        let tokens = numbered(&[("K", ".ctor"), ("K", "Run"), ("Program", "Main"), ("Program", "Helper")]);
        let image = written(&[".ctor", "Run", "<Run>b__1_0", "Main", "Helper"]);
        assert_eq!(
            refusal(&image, &tokens),
            Some((3, String::from("Program.Main"), String::from("<Run>b__1_0")))
        );
    }

    /// THE `extern` SHAPE: an uncounted row in the MIDDLE of a type's run, so the next method of
    /// the same type was numbered one row early.
    #[test]
    fn a_row_written_inside_a_types_numbered_run_is_refused() {
        let tokens = numbered(&[("E", ".ctor"), ("E", "After"), ("Program", "Main")]);
        let image = written(&[".ctor", "Native", "After", "Main"]);
        assert_eq!(
            refusal(&image, &tokens),
            Some((2, String::from("E.After"), String::from("Native")))
        );
    }

    /// THE OPPOSITE DRIFT: a row numbered and never written moves every later row UP one, and the
    /// last numbered row is left with nothing.
    #[test]
    fn a_numbered_row_never_written_is_refused() {
        let tokens = numbered(&[("E", ".ctor"), ("E", "Gone"), ("E", "After")]);
        assert_eq!(
            refusal(&written(&[".ctor", "After"]), &tokens),
            Some((2, String::from("E.Gone"), String::from("After")))
        );
        let tokens = numbered(&[("E", ".ctor"), ("E", "After")]);
        assert_eq!(
            refusal(&written(&[".ctor"]), &tokens),
            Some((2, String::from("E.After"), String::new()))
        );
    }

    /// THE CONTROL: an image written as numbered passes -- so each refusal above is about the
    /// drift, not about a check that refuses everything.
    #[test]
    fn an_image_written_as_numbered_passes() {
        let tokens = numbered(&[("K", ".ctor"), ("K", "Run"), ("K", "<Run>b__1_0"), ("Program", "Main")]);
        assert_eq!(refusal(&written(&[".ctor", "Run", "<Run>b__1_0", "Main"]), &tokens), None);
        assert_eq!(refusal(&written(&[]), &Tokens::new()), None);
    }
}

