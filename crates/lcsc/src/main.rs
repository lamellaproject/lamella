//! `lcsc` -- the Lamella C# compiler driver.

use lamella_assemble::compile::{SourceSelection, compile_selected_sources};
use lamella_assemble::{Diagnostic, LineMap, compile_source_with};
use lamella_metadata::Assembly;
use lamella_syntax::decode::decode_source;
use lamella_syntax::lexer::{LexOptions, Normalization, NullableOption, OutputKind, line_directives};
use lamella_syntax::version::{Feature, LanguageVersion, LanguageVersionError};
use std::process::ExitCode;

mod response_file;

/// The parsed command line.
struct Options {
    sources: Vec<String>,
    output: Option<String>,
    references: Vec<Reference>,
    entry_type: Option<String>,
    emit_debug: bool,
    /// The lexer dialect knobs (9.4.2): identifier folding and the csc typed-reference
    /// operators. Both default off -- raw identifiers, matching csc.
    lex: LexOptions,
}

struct Reference {
    path: String,
    alias: Option<String>,
}

fn parse_reference_argument(argument: &str) -> Result<Reference, String> {
    let Some((alias, path)) = argument.split_once('=') else {
        return Ok(Reference { path: argument.to_owned(), alias: None });
    };
    if !lamella_syntax::lexer::is_identifier_name(alias) {
        return Err(format!(
            "CS1679: Invalid extern alias for '/reference'; '{alias}' is not a valid identifier"
        ));
    }
    if path.is_empty() {
        return Err(format!(
            "CS1680: Invalid reference alias option: '{argument}' -- missing filename"
        ));
    }
    if path.contains([',', ';']) {
        return Err(String::from(
            "CS2034: A /reference option that declares an extern alias can only have one filename. \
             To specify multiple aliases or filenames, use multiple /reference options.",
        ));
    }
    Ok(Reference { path: path.to_owned(), alias: Some(alias.to_owned()) })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let base = std::env::current_dir().unwrap_or_default();
    let args = match response_file::expand(&args, &base) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    if wants_help(&args) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    match compile(&options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("lcsc: {message}");
            ExitCode::from(2)
        }
    }
}

/// Parses csc-style options, after any response file has been expanded in place. Bare arguments
/// are the source files (one or more); `/reference:` (`-r:`) names a reference assembly, `/out:`
/// the output, and `/debug-` suppresses the PDB (it is emitted by default).
fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut sources = Vec::new();
    let mut output = None;
    let mut references = Vec::new();
    let mut entry_type = None;
    let mut emit_debug = true;
    let mut lex = LexOptions::default();
    lex.version = LanguageVersion::SELECTABLE_MAX;
    for arg in args {
        if let Some(path) = strip_option(arg, &["/reference:", "-r:", "--reference="]) {
            references.push(parse_reference_argument(path)?);
        } else if let Some(path) = strip_option(arg, &["/out:", "-o:", "--out="]) {
            output = Some(path.to_owned());
        } else if let Some(option) = arg.strip_prefix(['/', '-'])
            && let (key, value) = option.split_once(':').unwrap_or((option, ""))
            && (key.eq_ignore_ascii_case("main") || key.eq_ignore_ascii_case("m"))
        {
            if value.is_empty() {
                return Err(format!(
                    "CS2006: Command-line syntax error: Missing '<text>' for '{key}' option"
                ));
            }
            if value.split('.').any(str::is_empty) {
                return Err(format!("CS7088: Invalid 'MainTypeName' value: '{value}'."));
            }
            entry_type = Some(value.to_owned());
        } else if let Some(list) = strip_option(arg, &["/define:", "/d:", "-d:", "--define="]) {
            for symbol in list.split([';', ',']) {
                let symbol = symbol.trim();
                if !symbol.is_empty() {
                    lex.defines.insert(symbol.into());
                }
            }
        } else if matches!(arg.as_str(), "/debug" | "/debug+" | "--debug") {
            emit_debug = true;
        } else if matches!(arg.as_str(), "/debug-" | "/debug:none" | "--no-debug") {
            emit_debug = false;
        } else if matches!(
            arg.as_str(),
            "/normalize-identifiers" | "--normalize-identifiers"
        ) {
            lex.normalization = Normalization::Nfc;
        } else if matches!(arg.as_str(), "/unsafe" | "/unsafe+" | "--unsafe") {
            lex.unsafe_code = true;
        } else if matches!(arg.as_str(), "/unsafe-") {
            lex.unsafe_code = false;
        } else if matches!(
            arg.as_str(),
            "/features:FileBasedProgram" | "--file-based" | "--features=FileBasedProgram"
        ) {
            lex.file_based = true;
        } else if matches!(arg.as_str(), "/typedref" | "--typedref") {
            lex.typedref = true;
        } else if matches!(arg.as_str(), "/native-interop" | "--native-interop") {
            lex.native_interop = true;
        } else if let Some(version) =
            strip_option(arg, &["/langversion:", "--langversion=", "--langversion:"])
        {
            match LanguageVersion::parse_flag(version) {
                Ok(selected) => lex.version = selected,
                Err(LanguageVersionError::Unsupported) => {
                    return Err(format!(
                        "/langversion:{version} names a C# version this compiler cannot gate \
                         against yet; the newest it can is {}",
                        LanguageVersion::SELECTABLE_MAX.flag_value()
                    ));
                }
                Err(LanguageVersionError::Invalid) => {
                    return Err(format!("/langversion:{version} is not a C# language version"));
                }
            }
        } else if let Some(kind) = arg.strip_prefix("/target:") {
            lex.target = match kind {
                "exe" | "winexe" => OutputKind::Executable,
                "library" => OutputKind::Library,
                "module" => {
                    return Err(String::from(
                        "LAM0001: /target:module is permitted by the selected dialect and this build cannot produce it: a module carries no assembly manifest",
                    ));
                }
                _ => {
                    return Err(String::from(
                        "CS2019: Invalid target type for /target: must specify 'exe', 'winexe', 'library', or 'module'",
                    ));
                }
            };
        } else if let Some(setting) = nullable_option(arg) {
            lex.nullable = setting?;
        } else if arg == "/nologo" {
        } else if arg.starts_with('-') || (arg.starts_with('/') && !arg[1..].contains('/')) {
            return Err(format!("unknown option '{arg}'\n{USAGE}"));
        } else {
            sources.push(arg.to_owned());
        }
    }
    if sources.is_empty() {
        return Err(String::from(USAGE));
    }
    if entry_type.is_some() {
        if lex.target == OutputKind::Library {
            return Err(String::from("CS2017: Cannot specify /main if building a module or library"));
        }
        lex.target = OutputKind::Executable;
    }
    if lex.nullable != NullableOption::Disable
        && !lex.version.supports(Feature::NullableReferenceTypes)
    {
        let setting = match lex.nullable {
            NullableOption::Enable => "Enable",
            NullableOption::Warnings => "Warnings",
            NullableOption::Annotations => "Annotations",
            NullableOption::Disable => "Disable",
        };
        return Err(format!(
            "CS8630: Invalid 'nullable' value: '{setting}' for C# {}. Please use language version '8.0' or greater.",
            lex.version.message_name()
        ));
    }
    Ok(Options {
        sources,
        output,
        references,
        entry_type,
        emit_debug,
        lex,
    })
}

/// Reads one `/nullable` option (csc's spellings, and the `--nullable` forms beside them), or
/// `None` when `arg` is not one. A setting csc does not know is its CS8636, and an empty one its
/// CS2006, each in csc's words.
fn nullable_option(arg: &str) -> Option<Result<NullableOption, String>> {
    match arg {
        "/nullable" | "/nullable+" | "--nullable" => return Some(Ok(NullableOption::Enable)),
        "/nullable-" => return Some(Ok(NullableOption::Disable)),
        _ => {}
    }
    let value = strip_option(arg, &["/nullable:", "--nullable=", "--nullable:"])?;
    Some(match value.to_ascii_lowercase().as_str() {
        "enable" => Ok(NullableOption::Enable),
        "disable" => Ok(NullableOption::Disable),
        "warnings" => Ok(NullableOption::Warnings),
        "annotations" => Ok(NullableOption::Annotations),
        "" => Err(String::from(
            "CS2006: Command-line syntax error: Missing '<text>' for 'nullable' option",
        )),
        _ => Err(format!(
            "CS8636: Invalid option '{value}' for /nullable; must be 'disable', 'enable', 'warnings' or 'annotations'"
        )),
    })
}

const USAGE: &str = "\
lcsc -- the Lamella C# compiler.

usage: lcsc <source.cs>... [options]

  <source.cs>...          one or more C# sources; all compile into ONE assembly
                          (each is its own PDB document).
  @<file>                 read further arguments from a response file, as csc does. They take the
                          place of @<file>, so a later option still overrides an earlier one.
                          Spaces and tabs separate arguments, \"...\" groups one, a # where an
                          argument would begin comments out the rest of its line, and an @<file>
                          inside is read in turn. Relative paths, a response file's own included,
                          are taken from the current directory.
  /out:<path>             output assembly path (default: the first source's name, .dll).
  /reference:<dll>        reference a metadata assembly (repeatable; also -r:, --reference=).
                          NOTHING IS REFERENCED IMPLICITLY: every assembly a compilation uses is
                          named here, including the core library. csc auto-references one and
                          takes /nostdlib to stop it, so csc's /nostdlib is permanently in effect
                          here and the flag itself is not accepted -- it would never do anything,
                          and a flag that never does anything claims there is a mode it turns off.
                          This is what lets a corlib compile as an ordinary compilation.
  /reference:<alias>=<dll>
                          Make a reference available through an extern alias. Repeat the option
                          for each alias. Use global or omit the alias for ordinary lookup.
  /target:<kind>          exe / winexe / library. An executable target REQUIRES an entry point
                          (CS5001 without one); a library target never emits one. Omitted, the
                          kind follows from the sources: a static Main makes an executable.
                          /target:module is refused -- a module carries no assembly manifest.
  /main:<type>            choose the type that declares Main for an executable. Include the
                          namespace and any enclosing types, as in /main:Example.Outer.App.
                          The short form is /m:<type>.
  /nologo                 accepted and ignored; there is no banner to suppress.
  /define:A;B             seed #if preprocessor symbols (9.5.3); ';' or ',' separated, repeatable.
  /langversion:<v>        the C# dialect to compile as: a number (1, 2, 7.2, 11), an ISO name
                          (ISO-1, ISO-2), or latest / latestmajor / default. Selecting a dialect
                          says which constructs are PERMITTED; one this build does not produce is
                          refused by name (LAM0001). Also --langversion=<v>, --langversion:<v>.
  /nullable[+|-]          the nullable context (C# 8.0): whether `T?` over a reference type is an
  /nullable:<setting>     annotation (enable, annotations) or draws CS8632 (disable, warnings) where
                          no #nullable directive says otherwise. Off by default, as csc's is; any
                          setting but disable needs /langversion:8 or later (CS8630). Nullable
                          WARNINGS are not produced. Also --nullable, --nullable=<setting>.
  /debug-                 suppress the Portable PDB (it is emitted by default).
  /normalize-identifiers  fold identifiers to NFC (ECMA-334 9.4.2; off by default, to match csc).
  /features:FileBasedProgram
                          compile as a FILE-BASED PROGRAM, which is what admits the `#:` directives
                          (`#:package`, `#:sdk`, `#:property`, `#:project`, `#:include`) and a `#!`
                          shebang. Off by default: in an ordinary compilation both are refused by
                          name, because nothing there would act on a directive. The directives are
                          carried out to the driver unvalidated -- which names exist, and what each
                          argument must look like, belongs to whatever acts on them, not here. Also
                          --file-based, --features=FileBasedProgram.
  /unsafe                 permit unsafe code (pointers, stackalloc, fixed); off by default, as
                          csc's is. Writing `unsafe` without it is CS0227. Also /unsafe+, /unsafe-.
  /typedref               enable csc's undocumented __makeref/__refvalue/__reftype (not in ECMA-334).
  /native-interop         enable [DllImport] P/Invoke (off by default; pure-managed targets omit it).
  /help, -h, /?           print this help.

Diagnostics use csc's form: path(line,col): error CSxxxx: message.";

/// Whether the arguments request help (`--help`, `-h`, `/help`, `/?`, `-?`) -- printed to stdout
/// with a success exit, unlike a usage error.
fn wants_help(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "/help" | "/?" | "-?"))
}

/// The first matching prefix's tail, if `arg` starts with one of `prefixes`.
fn strip_option<'a>(arg: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| arg.strip_prefix(prefix))
}

/// The host's default ANSI code page -- the code page csc decodes a non-Unicode source (no BOM,
/// not valid UTF-8) in. On Windows this is the locale's code page from Win32 `GetACP`; off Windows
/// there is no ANSI code page, so assume Windows-1252 (the Western default, matching the US-Windows
/// csc oracle the differential runs against).
#[cfg(windows)]
fn host_ansi_code_page() -> u16 {
    // SAFETY: Rust reaches a Win32 function only through FFI, which is `unsafe`, and the standard
    // library does not expose the ANSI code page. `GetACP` takes no argument and cannot fail.
    #[allow(unsafe_code)]
    unsafe {
        windows_sys::Win32::Globalization::GetACP() as u16
    }
}

#[cfg(not(windows))]
fn host_ansi_code_page() -> u16 {
    1252
}

/// Compiles per `options`, printing diagnostics. Returns whether an assembly was
/// produced (no compile errors), or an `Err` for a usage/IO failure.
fn compile(options: &Options) -> Result<bool, String> {
    let reference_bytes = options
        .references
        .iter()
        .map(|reference| {
            let path = &reference.path;
            std::fs::read(path).map_err(|error| {
                if reference.alias.is_some() && error.kind() == std::io::ErrorKind::NotFound {
                    format!("CS0006: Metadata file '{path}' could not be found")
                } else {
                    format!("cannot read reference '{path}': {error}")
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let references = reference_bytes
        .iter()
        .map(|bytes| {
            Assembly::read(bytes)
                .map_err(|_| String::from("a reference assembly could not be parsed"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let output = options
        .output
        .clone()
        .unwrap_or_else(|| replace_extension(&options.sources[0], "dll"));
    let module = file_name(&output);
    let assembly = stem(module);

    let aliased = options.references.iter().any(|reference| reference.alias.is_some());
    if let [source_path] = options.sources.as_slice() && options.entry_type.is_none() && !aliased {
        let bytes = std::fs::read(source_path)
            .map_err(|error| format!("cannot read '{source_path}': {error}"))?;
        let (text, _encoding) = decode_source(&bytes, host_ansi_code_page());
        let result = compile_source_with(
            &text,
            source_path,
            module,
            assembly,
            &references,
            options.emit_debug,
            options.lex.clone(),
        );
        print_diagnostics(source_path, &text, &options.lex, &result.diagnostics);
        return match result.image {
            Some(image) => {
                publish(&output, &image, result.pdb.as_deref())?;
                Ok(true)
            }
            None => {
                if !result.diagnostics.iter().any(Diagnostic::is_error) {
                    if let Some(error) = result.emit_error {
                        println!("{source_path}: error: {}: {error}", error.headline());
                    }
                }
                Ok(false)
            }
        };
    }

    let texts = options
        .sources
        .iter()
        .map(|path| {
            let bytes =
                std::fs::read(path).map_err(|error| format!("cannot read '{path}': {error}"))?;
            Ok(decode_source(&bytes, host_ansi_code_page()).0)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let sources: Vec<(&str, &str)> = texts
        .iter()
        .zip(&options.sources)
        .map(|(text, path)| (text.as_str(), path.as_str()))
        .collect();
    let aliases: Vec<_> = options.references.iter().map(|r| r.alias.as_deref()).collect();
    let result = compile_selected_sources(
        &sources,
        module,
        assembly,
        &references,
        options.emit_debug,
        options.lex.clone(),
        SourceSelection { entry_type: options.entry_type.as_deref(), reference_aliases: &aliases },
    );
    let mut any_error = false;
    for ((text, path), diagnostics) in sources.iter().zip(&result.diagnostics) {
        print_diagnostics(path, text, &options.lex, diagnostics);
        any_error |= diagnostics.iter().any(Diagnostic::is_error);
    }
    match result.image {
        Some(image) => {
            publish(&output, &image, result.pdb.as_deref())?;
            Ok(true)
        }
        None => {
            if !any_error {
                if let Some(error) = result.emit_error {
                    println!(
                        "{}: error: {}: {error}",
                        options.sources[0],
                        error.headline()
                    );
                }
            }
            Ok(false)
        }
    }
}

/// Prints one source's diagnostics in csc's `path(line,col): severity CSxxxx:` form.
fn print_diagnostics(path: &str, text: &str, options: &LexOptions, diagnostics: &[Diagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    let original_path = std::path::Path::new(path);
    let lines = LineMap::new(text);
    let mappings: Vec<_> = line_directives(text, options)
        .into_iter()
        .map(|directive| {
            let (physical_line, _) = lines.position(text, directive.position);
            // An empty file name maps the lines to no file, so their diagnostics carry no path.
            let file = directive.file.map(|span| match span.slice(text) {
                "" => std::path::PathBuf::new(),
                name => original_path.with_file_name(name),
            });
            (physical_line + 1, directive.line, file)
        })
        .collect();
    for diagnostic in diagnostics {
        // These say something about the whole program, so they name no place in it.
        if diagnostic.namespace == lamella_assemble::CodeNamespace::Cs && matches!(diagnostic.code, 1555 | 1704 | 5001) {
            println!("error CS{:04}: {}", diagnostic.code, diagnostic.message);
            continue;
        }
        let (line, column) = lines.position(text, diagnostic.span.start);
        let preceding = mappings.partition_point(|(first, _, _)| *first <= line);
        let (path, line) = match mappings[..preceding].last() {
            Some((first, Some(number), file)) => (
                file.as_deref().unwrap_or(original_path),
                mapped_line_number(number.slice(text), line - first),
            ),
            _ => (original_path, line.to_string()),
        };
        let severity = if diagnostic.is_error() {
            "error"
        } else {
            "warning"
        };
        println!(
            "{}({line},{column}): {severity} {}{:04}: {}",
            path.display(),
            diagnostic.namespace.prefix(),
            diagnostic.code,
            diagnostic.message
        );
    }
}

/// Adds the physical line offset to the decimal digits from a `#line` directive
/// (ECMA-334 2nd ed 9.5.7, Line directives).
fn mapped_line_number(number: &str, offset: u32) -> String {
    let mut digits = number.as_bytes().to_vec();
    let mut carry = u64::from(offset);
    for digit in digits.iter_mut().rev() {
        if carry == 0 {
            break;
        }
        carry += u64::from(*digit - b'0');
        *digit = b'0' + (carry % 10) as u8;
        carry /= 10;
    }
    let digits = String::from_utf8(digits).expect("line number consists of decimal digits");
    if carry == 0 {
        digits
    } else {
        format!("{carry}{digits}")
    }
}

/// `path` with its final extension replaced by `extension`.
fn replace_extension(path: &str, extension: &str) -> String {
    let stem = path.rsplit_once('.').map_or(path, |(stem, _)| stem);
    format!("{stem}.{extension}")
}

/// Writes the emitted assembly (and its PDB, if present) to disk atomically -- each artifact is
/// staged in a temporary sibling and renamed into place -- so an interrupted or failing write can
/// never leave a partial `.dll` (or `.pdb`) where the runtime loader or a later compile would pick
/// it up. The image is published before the PDB: the PDB is a debug adjunct, so an image that lands
/// even if a following PDB write fails is still a complete, loadable assembly.
fn publish(output: &str, image: &[u8], pdb: Option<&[u8]>) -> Result<(), String> {
    write_atomic(output, image).map_err(|error| format!("cannot write '{output}': {error}"))?;
    if let Some(pdb) = pdb {
        let pdb_path = replace_extension(output, "pdb");
        write_atomic(&pdb_path, pdb)
            .map_err(|error| format!("cannot write '{pdb_path}': {error}"))?;
    }
    Ok(())
}

/// Writes `bytes` to `path` atomically: stage them in a uniquely named temporary file in the SAME
/// directory (so the rename stays on one volume -- a cross-volume rename is a copy, not atomic),
/// then rename it over `path`. `fs::rename` replaces the destination atomically on Windows
/// (`MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`) and POSIX alike. On any failure the temporary
/// file is removed and `path` is left exactly as it was.
fn write_atomic(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    let temp = format!("{path}.tmp.{}", std::process::id());
    let staged = stage_temp(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if staged.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    staged
}

/// Stages `bytes` into `temp`: create, write, and sync to disk. The file is closed when this
/// returns, so the caller can rename it -- Windows cannot rename a file it still holds open. The
/// sync makes the bytes durable before the rename, so a crash cannot surface a zero-length file
/// under the final path.
fn stage_temp(temp: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(temp)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The final path component (after the last `/` or `\`).
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// A file name without its extension.
fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_source_references_and_output() {
        let args = [
            String::from("/reference:a.dll"),
            String::from("App.cs"),
            String::from("/out:bin/App.dll"),
        ];
        let options = parse_args(&args).unwrap();
        assert_eq!(options.sources, ["App.cs"]);
        assert_eq!(options.output.as_deref(), Some("bin/App.dll"));
        assert_eq!(options.references.len(), 1);
        assert_eq!(options.references[0].path, "a.dll");
        assert_eq!(options.references[0].alias, None);
        assert!(options.emit_debug);
    }

    #[test]
    fn several_sources_compile_into_one_assembly() {
        let args = [String::from("A.cs"), String::from("B.cs")];
        let options = parse_args(&args).unwrap();
        assert_eq!(options.sources, ["A.cs", "B.cs"]);
    }

    #[test]
    fn debug_minus_suppresses_the_pdb() {
        let options = parse_args(&[String::from("App.cs"), String::from("/debug-")]).unwrap();
        assert!(!options.emit_debug);
    }

    #[test]
    fn missing_source_is_a_usage_error() {
        assert!(parse_args(&[]).is_err());
    }

    #[test]
    fn langversion_selects_a_dialect_and_refuses_only_what_it_cannot_gate() {
        let selected = |v: &str| -> LanguageVersion {
            let args = [String::from("App.cs"), format!("/langversion:{v}")];
            parse_args(&args).unwrap_or_else(|e| panic!("{v} should parse: {e}")).lex.version
        };
        assert_eq!(selected("ISO-1"), LanguageVersion::CSharp1);
        assert_eq!(selected("iso-1"), LanguageVersion::CSharp1);
        assert_eq!(selected("ISO-2"), LanguageVersion::CSharp2);
        assert_eq!(selected("7"), LanguageVersion::CSharp7);
        assert_eq!(selected("9"), LanguageVersion::CSharp9);
        assert_eq!(selected("11"), LanguageVersion::CSharp11);
        assert_eq!(selected("latest"), LanguageVersion::SELECTABLE_MAX);

        let bare = [String::from("App.cs")];
        assert_eq!(
            parse_args(&bare).expect("bare parse").lex.version,
            LanguageVersion::SELECTABLE_MAX,
            "the driver ships the product rung"
        );
        assert!(LanguageVersion::DEFAULT.is_selectable());

        for v in ["/langversion:12", "/langversion:14", "/langversion:preview"] {
            let args = [String::from("App.cs"), String::from(v)];
            let message = parse_args(&args).err().unwrap_or_else(|| panic!("{v} should be refused"));
            assert!(message.contains("cannot gate"), "{v} should say why: {message}");
        }
        for v in ["/langversion:banana", "/langversion:1.5"] {
            let args = [String::from("App.cs"), String::from(v)];
            let message = parse_args(&args).err().unwrap_or_else(|| panic!("{v} should be refused"));
            assert!(message.contains("not a C# language version"), "{v}: {message}");
        }
    }

    #[test]
    fn nullable_takes_cscs_spellings_and_refuses_what_csc_refuses_in_its_words() {
        let parse = |flags: &[&str]| {
            let mut args = vec![String::from("App.cs")];
            args.extend(flags.iter().map(|flag| String::from(*flag)));
            parse_args(&args).map(|options| options.lex.nullable)
        };
        assert_eq!(parse(&[]), Ok(NullableOption::Disable), "off by default, as csc's is");
        for flag in ["/nullable", "/nullable+", "--nullable", "/nullable:enable", "/nullable:ENABLE"] {
            assert_eq!(parse(&[flag]), Ok(NullableOption::Enable), "{flag}");
        }
        assert_eq!(parse(&["/nullable-"]), Ok(NullableOption::Disable));
        assert_eq!(parse(&["/nullable:disable"]), Ok(NullableOption::Disable));
        assert_eq!(parse(&["/nullable:Warnings"]), Ok(NullableOption::Warnings));
        assert_eq!(parse(&["--nullable=annotations"]), Ok(NullableOption::Annotations));
        assert_eq!(parse(&["/nullable", "/nullable-"]), Ok(NullableOption::Disable));
        assert_eq!(
            parse(&["/nullable:safeonly"]),
            Err(String::from(
                "CS8636: Invalid option 'safeonly' for /nullable; must be 'disable', 'enable', 'warnings' or 'annotations'"
            ))
        );
        assert_eq!(
            parse(&["/nullable:"]),
            Err(String::from(
                "CS2006: Command-line syntax error: Missing '<text>' for 'nullable' option"
            ))
        );
        assert_eq!(
            parse(&["/nullable:annotations", "/langversion:7.3"]),
            Err(String::from(
                "CS8630: Invalid 'nullable' value: 'Annotations' for C# 7.3. Please use language version '8.0' or greater."
            ))
        );
        assert!(parse(&["/langversion:2", "/nullable"]).is_err());
        assert_eq!(parse(&["/langversion:2", "/nullable-"]), Ok(NullableOption::Disable));
    }

    #[test]
    fn help_flags_are_recognized() {
        for flag in ["--help", "-h", "/help", "/?", "-?"] {
            assert!(wants_help(&[String::from(flag)]), "{flag} should request help");
        }
        assert!(wants_help(&[String::from("App.cs"), String::from("--help")]));
        assert!(!wants_help(&[String::from("App.cs")]));
        assert!(!wants_help(&[String::from("/helper")]));
    }

    #[test]
    fn path_helpers_split_names_and_extensions() {
        assert_eq!(replace_extension("a/b/App.cs", "dll"), "a/b/App.dll");
        assert_eq!(file_name("a/b/App.dll"), "App.dll");
        assert_eq!(file_name("a\\b\\App.dll"), "App.dll");
        assert_eq!(stem("App.dll"), "App");
    }

    #[test]
    fn write_atomic_replaces_in_place_and_leaves_no_temp() {
        let path = std::env::temp_dir().join(format!("lcsc-atomic-{}.bin", std::process::id()));
        let path = path.to_str().expect("temp path is valid UTF-8");
        write_atomic(path, b"first").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"first");
        write_atomic(path, b"second is longer than first").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"second is longer than first");
        let temp = format!("{path}.tmp.{}", std::process::id());
        assert!(!std::path::Path::new(&temp).exists(), "staging temp {temp} should be gone");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn an_absolute_unix_path_is_a_source_file_not_an_option() {
        let options = parse_args(&[String::from("/opt/src/Program.cs")]).unwrap();
        assert_eq!(options.sources, ["/opt/src/Program.cs"]);
        let unsafe_options = parse_args(&[String::from("/unsafe"), String::from("a.cs")]).unwrap();
        assert!(unsafe_options.lex.unsafe_code);
        assert_eq!(unsafe_options.sources, ["a.cs"]);
        assert!(parse_args(&[String::from("/nonsense")]).is_err());
    }

    #[test]
    fn unsafe_code_is_opt_in_exactly_as_it_is_for_csc() {
        let parse = |args: &[&str]| {
            let owned: Vec<String> = args
                .iter()
                .map(|arg| String::from(*arg))
                .chain(core::iter::once(String::from("a.cs")))
                .collect();
            parse_args(&owned).unwrap().lex.unsafe_code
        };
        assert!(!parse(&[]));
        assert!(parse(&["/unsafe"]));
        assert!(parse(&["/unsafe+"]));
        assert!(parse(&["--unsafe"]));
        assert!(!parse(&["/unsafe-"]));
        assert!(!parse(&["/unsafe", "/unsafe-"]));
        assert!(parse(&["/unsafe-", "/unsafe"]));
    }
}
