//! A program sent to a board whose Lamella firmware runs it as a bundle the host built: a Python
//! program to firmware that runs Python, a JavaScript program to firmware that runs JavaScript.
//! `lamella deploy <program> --device` and `lamella run <program> --device` build it into a bundle for
//! the board that answers, and `lamella deploy program.lpyc --device` sends a Python bundle `lamella
//! build` already made. The bundle is stored in the board's flash as a C# image is, then started and
//! followed the same way.
//!
//! A board says in its HELLO which runtime it holds, so a program is refused by a board whose runtime
//! is another language's, before anything is built or sent.

use crate::deploy::AfterDeploy;
use lamella_wire::msg::tier;
use lamella_wire::{Capabilities, Negotiated};
use lamella_wire_host::board_name;
use lamella_wire_host::on_device::{self, BundleFormat, the_board};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// A language whose board firmware runs a program as a bundle this tool builds.
pub(crate) struct Language {
    /// The language's name, as a sentence names it.
    pub(crate) name: &'static str,
    /// The runtime that runs it, as a board's HELLO states it.
    pub(crate) tier: u8,
    /// The extension of its source, in lowercase.
    pub(crate) source: &'static str,
    /// The extension of a bundle `lamella build` makes of it, in lowercase, when it has one.
    pub(crate) bundle: Option<&'static str>,
    /// The one bundle format this tool builds for it.
    pub(crate) format: u16,
    /// The bundle `path`'s source builds into, for the board that answered as `answered`; the third
    /// argument is what the name resolved to when the source was read, when it did.
    pub(crate) build: fn(&Path, &str, Option<&Path>, Option<&str>) -> Result<Vec<u8>, String>,
    /// Whether the build reads the answering board's facts, so a source is built only once a board
    /// has answered. A source whose build does not is built, and refused, before any board is opened.
    pub(crate) built_by_board: bool,
    /// For a source the answering board builds, what of its build needs no board: its parse, which
    /// refuses a syntax error before any board is opened.
    pub(crate) parse: Option<fn(&Path, &str) -> Result<(), String>>,
}

/// Python: a `.py` program, or a `.lpyc` bundle `lamella build` made of one.
pub(crate) static PYTHON: Language = Language {
    name: "Python",
    tier: tier::PYTHON,
    source: "py",
    bundle: Some("lpyc"),
    format: lamella_py_bytecode::BUNDLE_FORMAT_VERSION,
    build: crate::program::python_bundle,
    built_by_board: true,
    parse: Some(crate::program::python_parse),
};

/// JavaScript: a `.js` program, precompiled for the board.
pub(crate) static JAVASCRIPT: Language = Language {
    name: "JavaScript",
    tier: tier::ECMASCRIPT,
    source: "js",
    bundle: None,
    format: lamella_js_frontend::IMAGE_FORMAT,
    build: crate::program::javascript_artifact,
    built_by_board: false,
    parse: None,
};

/// Every bundle language, in the order a board's runtimes are named.
static LANGUAGES: [&Language; 2] = [&PYTHON, &JAVASCRIPT];

/// The bundle language `path` names a program of: its source, or a bundle `lamella build` made of it.
#[must_use]
pub(crate) fn language_of(path: &Path) -> Option<&'static Language> {
    let extension = extension_of(path)?;
    LANGUAGES
        .iter()
        .copied()
        .find(|language| language.source == extension || language.bundle == Some(extension.as_str()))
}

/// The bundle language whose runtime is `tier`.
#[must_use]
pub(crate) fn by_tier(tier: u8) -> Option<&'static Language> {
    LANGUAGES.iter().copied().find(|language| language.tier == tier)
}

/// Whether `path` names a bundle rather than source.
pub(crate) fn is_bundle(path: &Path) -> bool {
    let Some(extension) = extension_of(path) else {
        return false;
    };
    LANGUAGES.iter().any(|language| language.bundle == Some(extension.as_str()))
}

/// `path`'s extension in lowercase, as the artifact classifier reads it, so a file takes one route
/// whatever its extension's case.
fn extension_of(path: &Path) -> Option<String> {
    path.extension().and_then(|extension| extension.to_str()).map(str::to_ascii_lowercase)
}

/// Whether the board `session` answered for runs `language`'s programs: its runtime is among the
/// ones the board holds, and the board takes bundles.
#[must_use]
pub(crate) fn runs(language: &Language, session: &Negotiated) -> bool {
    holds(session, language.tier) && session.target_caps.has(Capabilities::BUNDLE)
}

/// Whether the board `session` answered for holds the runtime `tier` names.
fn holds(session: &Negotiated, tier: u8) -> bool {
    session.identity.surfaces.iter().any(|surface| surface.tier == tier)
}

/// The board as a sentence names it, and where it was reached.
fn board_at(session: &Negotiated, target: &str) -> String {
    format!("{} at {target}", the_board(board_name(session.identity.product_model)))
}

/// `Ok` when the board `session` answered for takes a C# program, and the refusal in `verb`'s words
/// when it runs a bundle language's programs and no C# ones. `program` names what would have been
/// sent.
///
/// # Errors
/// The board runs another language's programs only.
pub(crate) fn takes_csharp(verb: &str, program: &str, target: &str, session: &Negotiated) -> Result<(), String> {
    let Some(language) = on_device::bundle_runtime_only(session).and_then(on_device::language_of_tier) else {
        return Ok(());
    };
    Err(format!(
        "lamella {verb}: {program} is C#, and {} runs {language} programs. Nothing was sent.",
        board_at(session, target)
    ))
}

/// `Ok` when the board `session` answered for runs `language`'s programs in the format this tool
/// builds, and the refusal in `verb`'s words when it does not.
///
/// # Errors
/// The board runs another language's programs, or holds no runtime that runs this one's, or loads
/// another format.
pub(crate) fn takes(language: &Language, verb: &str, program: &Path, target: &str, session: &Negotiated) -> Result<(), String> {
    if holds(session, language.tier) && !session.target_caps.has(Capabilities::BUNDLE) {
        return Err(format!(
            "lamella {verb}: {} is a {} program, and {} runs {} programs but its firmware cannot be sent \
             one. Nothing was sent.",
            program.display(),
            language.name,
            board_at(session, target),
            language.name
        ));
    }
    if !runs(language, session) {
        let other = if holds(session, tier::CIL) {
            Some("C#")
        } else {
            LANGUAGES.iter().find(|other| other.tier != language.tier && runs(other, session)).map(|other| other.name)
        };
        let runs = match other {
            Some(other) => format!("runs {other} programs"),
            None => format!("does not run {} programs", language.name),
        };
        return Err(format!(
            "lamella {verb}: {} is a {} program, and {} {runs}. Nothing was sent.",
            program.display(),
            language.name,
            board_at(session, target)
        ));
    }
    let board = session.image_format(language.tier);
    match lamella_wire::image_format::refusal(board, language.format) {
        Some(refusal) => Err(format!("lamella {verb}: {refusal}")),
        None => Ok(()),
    }
}

/// The runtime and format a bundle of `language` is, which the host library asks the board for.
pub(crate) fn format_of(language: &Language) -> BundleFormat {
    BundleFormat { tier: language.tier, format: language.format }
}

/// The bundle `path` names, for the board that answered as `answered`: its source built, or the bundle
/// file as it stands.
///
/// # Errors
/// A source that does not read or build, or a file that is not a bundle this tool builds.
pub(crate) fn bundle_for(language: &Language, verb: &str, path: &Path, answered: Option<&str>) -> Result<Vec<u8>, String> {
    if is_bundle(path) {
        return python_bundle_file(verb, path);
    }
    let (source, resolved) = read_source(verb, path)?;
    (language.build)(path, &source, resolved.as_deref(), answered).map_err(|error| format!("lamella {verb}: {error}"))
}

/// The source `path` names, read, and what the name resolved to when it was read: the file read,
/// which the build takes as the entry's own, or nothing when the name did not resolve.
///
/// # Errors
/// The file does not read as text.
fn read_source(verb: &str, path: &Path) -> Result<(String, Option<PathBuf>), String> {
    let resolved = std::fs::canonicalize(path).ok();
    let source = std::fs::read_to_string(resolved.as_deref().unwrap_or(path))
        .map_err(|error| format!("lamella {verb}: read {}: {error}", path.display()))?;
    Ok((source, resolved))
}

/// A program's file as far as it can be taken before a board is opened.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Early {
    /// The bundle to send: a bundle file read and checked whole, or a source whose build does not
    /// read the board, built.
    Built(Vec<u8>),
    /// A source whose build reads the answering board's facts, read and kept to be built once a board
    /// has answered, with what its name resolved to when it was read.
    Source(String, Option<PathBuf>),
}

impl Early {
    /// The bundle to send: the one built, or the kept source built for the board that answered as
    /// `answered`.
    ///
    /// # Errors
    /// A kept source that does not build.
    pub(crate) fn bundle(self, language: &Language, verb: &str, path: &Path, answered: Option<&str>) -> Result<Vec<u8>, String> {
        match self {
            Early::Built(bundle) => Ok(bundle),
            Early::Source(source, resolved) => (language.build)(path, &source, resolved.as_deref(), answered)
                .map_err(|error| format!("lamella {verb}: {error}")),
        }
    }
}

/// The program `path` names, as far as it can be taken before a board is opened: a bundle file read
/// and checked whole, or a source whose build does not read the board, built; a source the answering
/// board's facts build is read and parsed here and built once the board has answered, so a file that
/// does not read, or does not parse, is refused before the board is taken back from its program.
///
/// # Errors
/// As [`bundle_for`]: a file that does not read, parse, build or check.
pub(crate) fn bundle_before_the_board(language: &Language, verb: &str, path: &Path) -> Result<Early, String> {
    if is_bundle(path) || !language.built_by_board {
        return bundle_for(language, verb, path, None).map(Early::Built);
    }
    let (source, resolved) = read_source(verb, path)?;
    if let Some(parse) = language.parse {
        parse(path, &source).map_err(|error| format!("lamella {verb}: {error}"))?;
    }
    Ok(Early::Source(source, resolved))
}

/// [`bundle_before_the_board`], and then `open`, which opens the board: `open` is called only for a
/// program taken that far, so one that does not read or parse leaves the board running its program.
/// Both verbs open the board through it.
///
/// # Errors
/// As [`bundle_before_the_board`]; `open`'s own answer is handed back as it is.
pub(crate) fn before_the_board<T>(language: &Language, verb: &str, path: &Path, open: impl FnOnce() -> T) -> Result<(Early, T), String> {
    let early = bundle_before_the_board(language, verb, path)?;
    Ok((early, open()))
}

/// A `.lpyc` bundle `lamella build` made, read and checked whole before the board is opened.
///
/// # Errors
/// The file does not read, or is no bundle of the format this tool builds.
fn python_bundle_file(verb: &str, path: &Path) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("lamella {verb}: read {}: {error}", path.display()))?;
    let format = bytes
        .get(..6)
        .filter(|head| head[..4] == lamella_py_bytecode::MAGIC)
        .map(|head| u32::from(u16::from_le_bytes([head[4], head[5]])));
    if let Some(refusal) = lamella_wire::image_format::file_refusal(format, lamella_py_bytecode::BUNDLE_FORMAT_VERSION) {
        return Err(format!("lamella {verb}: {}: {refusal}", path.display()));
    }
    if lamella_py_bytecode::Bundle::decode(&bytes).is_err() {
        return Err(format!("lamella {verb}: {}: {}", path.display(), lamella_wire::image_format::REBUILD_IMAGE));
    }
    Ok(bytes)
}

/// `lamella deploy <program> --device <target>` for a bundle language's program: the bundle stored on
/// the board, and started there as `after` says.
pub(crate) fn deploy(path: &Path, target: &str, after: AfterDeploy) -> ExitCode {
    let Some(language) = language_of(path) else {
        eprintln!("lamella deploy: {} is no program of a language a board runs as a bundle.", path.display());
        return ExitCode::FAILURE;
    };
    let opened = before_the_board(language, "deploy", path, || crate::deploy::connect("deploy", target, on_device::host_caps(), None));
    let (early, connected) = match opened {
        Ok(both) => both,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    let Some((mut transport, session)) = connected else {
        return ExitCode::FAILURE;
    };
    if let Err(refusal) = takes(language, "deploy", path, target, &session) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let answered = lamella_wire_host::boards::board_answering(session.identity.product_model);
    let built = early.bundle(language, "deploy", path, answered.as_deref());
    let bundle = match built {
        Ok(bundle) => bundle,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    if is_bundle(path) {
        println!("read {} B from {} -- sending it as it stands", bundle.len(), path.display());
    } else {
        println!("built {} B from {}", bundle.len(), path.display());
    }
    crate::deploy::deliver_bundle(&mut transport, &session, target, path, &bundle, format_of(language), after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_wire::{Surface, TargetIdentity};

    /// A session with a board that holds the runtimes `tiers` and offers `caps`: each bundle runtime
    /// loads this tool's format for it, and any other loads no image this tool writes.
    fn session(tiers: &[u8], caps: u64) -> Negotiated {
        let mut identity = TargetIdentity { product_model: lamella_wire::product_model::PICO2_W, ..TargetIdentity::default() };
        for &tier in tiers {
            identity = identity.with_surface(Surface { tier, ..Surface::default() });
        }
        let formats = tiers
            .iter()
            .map(|&tier| LANGUAGES.iter().find(|language| language.tier == tier).map_or(0, |language| language.format))
            .collect();
        Negotiated {
            version: lamella_wire::PROTOCOL_VERSION,
            caps: Capabilities(caps),
            target_caps: Capabilities(caps),
            identity,
            max_inbound_payload: None,
            image_formats: Some(formats),
        }
    }

    /// **EACH RUNTIME TAKES ITS OWN LANGUAGE**, decided from the HELLO before anything is built.
    #[test]
    fn a_board_takes_the_programs_of_the_runtime_it_holds() {
        let python = session(&[tier::PYTHON], Capabilities::BUNDLE);
        let csharp = session(&[tier::CIL], Capabilities::BAKED_IMAGE);
        assert!(takes(&PYTHON, "run", Path::new("app.py"), "usb", &python).is_ok());
        assert!(takes_csharp("run", "Program.cs", "usb", &csharp).is_ok());
        assert_eq!(
            takes(&PYTHON, "run", Path::new("app.py"), "usb:E664", &csharp),
            Err("lamella run: app.py is a Python program, and the Raspberry Pi Pico 2 W at usb:E664 runs \
                 C# programs. Nothing was sent."
                .to_owned())
        );
        assert_eq!(
            takes_csharp("deploy", "Program.cs", "usb:E664", &python),
            Err("lamella deploy: Program.cs is C#, and the Raspberry Pi Pico 2 W at usb:E664 runs Python \
                 programs. Nothing was sent."
                .to_owned())
        );
    }

    /// **A JAVASCRIPT BOARD TAKES JAVASCRIPT AND NOTHING ELSE**, and a board of another runtime names
    /// the language it runs.
    #[test]
    fn a_javascript_board_takes_javascript_programs_and_refuses_the_others() {
        let javascript = session(&[tier::ECMASCRIPT], Capabilities::BUNDLE);
        let python = session(&[tier::PYTHON], Capabilities::BUNDLE);
        assert!(takes(&JAVASCRIPT, "run", Path::new("app.js"), "usb", &javascript).is_ok());
        assert_eq!(
            takes(&JAVASCRIPT, "run", Path::new("app.js"), "usb:E664", &python),
            Err("lamella run: app.js is a JavaScript program, and the Raspberry Pi Pico 2 W at usb:E664 runs \
                 Python programs. Nothing was sent."
                .to_owned())
        );
        assert_eq!(
            takes(&PYTHON, "deploy", Path::new("app.py"), "usb:E664", &javascript),
            Err("lamella deploy: app.py is a Python program, and the Raspberry Pi Pico 2 W at usb:E664 runs \
                 JavaScript programs. Nothing was sent."
                .to_owned())
        );
        assert_eq!(
            takes_csharp("deploy", "Program.cs", "usb:E664", &javascript),
            Err("lamella deploy: Program.cs is C#, and the Raspberry Pi Pico 2 W at usb:E664 runs JavaScript \
                 programs. Nothing was sent."
                .to_owned())
        );
    }

    /// A board that holds no runtime, or a Python one that takes no bundles, does not run Python, and
    /// a board that says nothing of its runtimes is not refused a C# program.
    #[test]
    fn only_a_board_that_says_it_runs_python_is_sent_a_python_program() {
        let bare = session(&[], 0);
        let refusal = takes(&PYTHON, "deploy", Path::new("app.py"), "usb", &bare).expect_err("no runtime");
        assert!(refusal.ends_with("does not run Python programs. Nothing was sent."), "{refusal}");
        assert!(takes(&PYTHON, "deploy", Path::new("app.py"), "usb", &session(&[tier::PYTHON], 0)).is_err());
        assert!(takes_csharp("deploy", "Program.cs", "usb", &bare).is_ok());
    }

    /// A board that holds a runtime and takes no bundle is said to run the language and to be unable
    /// to take the program, rather than not to run the language.
    #[test]
    fn a_board_that_runs_the_language_and_takes_no_bundle_says_so() {
        let refusal = takes(&JAVASCRIPT, "run", Path::new("app.js"), "usb:E664", &session(&[tier::ECMASCRIPT], 0))
            .expect_err("no bundles");
        assert_eq!(
            refusal,
            "lamella run: app.js is a JavaScript program, and the Raspberry Pi Pico 2 W at usb:E664 runs \
             JavaScript programs but its firmware cannot be sent one. Nothing was sent."
        );
    }

    /// Source and bundles are both Python; a `.js` file is JavaScript; nothing else is either.
    #[test]
    fn a_language_is_its_source_and_its_bundles() {
        assert!(std::ptr::eq(language_of(Path::new("app.py")).unwrap(), &PYTHON));
        assert!(std::ptr::eq(language_of(Path::new("app.lpyc")).unwrap(), &PYTHON));
        assert!(std::ptr::eq(language_of(Path::new("app.js")).unwrap(), &JAVASCRIPT));
        assert!(language_of(Path::new("Program.cs")).is_none() && language_of(Path::new("app.lmli")).is_none());
        assert!(!is_bundle(Path::new("app.js")));
    }

    /// **AN EXTENSION IS READ WHATEVER ITS CASE**, as the artifact classifier reads it, so `APP.LPYC`
    /// takes the Python route rather than the one a C# image takes.
    #[test]
    fn a_programs_extension_is_read_whatever_its_case() {
        assert!(std::ptr::eq(language_of(Path::new("MAIN.PY")).unwrap(), &PYTHON));
        assert!(std::ptr::eq(language_of(Path::new("APP.LPYC")).unwrap(), &PYTHON));
        assert!(std::ptr::eq(language_of(Path::new("App.Js")).unwrap(), &JAVASCRIPT));
        assert!(is_bundle(Path::new("App.Lpyc")) && !is_bundle(Path::new("App.Py")));
        assert_eq!(lamella_flash_routes::artifact::classify(Path::new("APP.LPYC")), lamella_flash_routes::artifact::Kind::WirePayload);
    }

    /// **A FILE THAT IS NOT A BUNDLE IS REFUSED BEFORE THE BOARD IS OPENED**, in a short sentence.
    #[test]
    fn a_file_that_is_not_a_bundle_this_tool_builds_is_refused() {
        let folder = std::env::temp_dir().join(format!("lamella-not-a-bundle-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("old.lpyc");
        std::fs::write(&file, b"LPYC\x00\x00 not this format").unwrap();
        let refused = bundle_for(&PYTHON, "deploy", &file, None).expect_err("an old format");
        assert!(refused.ends_with(&format!(": {}", lamella_wire::image_format::REBUILD_IMAGE)), "{refused}");
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// **A FILE WITH THIS FORMAT's HEADER IS NOT YET A BUNDLE**: one cut short, or no more than its
    /// six-byte header, is refused before the board is opened, so the board keeps the program it holds.
    /// The whole bundle the same source builds is taken, as it stands.
    #[test]
    fn a_bundle_file_cut_short_is_refused_before_the_board_is_opened() {
        let folder = std::env::temp_dir().join(format!("lamella-cut-bundle-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let whole = crate::program::python_bundle(Path::new("app.py"), "print('ok')\n", None, None).expect("a bundle");
        let mut header_only = lamella_py_bytecode::MAGIC.to_vec();
        header_only.extend_from_slice(&lamella_py_bytecode::BUNDLE_FORMAT_VERSION.to_le_bytes());
        for (name, bytes, whole_bundle) in [
            ("whole.lpyc", whole.clone(), true),
            ("header.lpyc", header_only, false),
            ("cut.lpyc", whole[..whole.len() - 1].to_vec(), false),
        ] {
            let file = folder.join(name);
            std::fs::write(&file, &bytes).unwrap();
            let answer = bundle_for(&PYTHON, "deploy", &file, None);
            if whole_bundle {
                assert_eq!(answer.as_deref(), Ok(&whole[..]), "{name}");
            } else {
                let refused = answer.expect_err(name);
                assert!(refused.ends_with(&format!(": {}", lamella_wire::image_format::REBUILD_IMAGE)), "{name}: {refused}");
            }
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// **A BOARD's FORMAT IS ASKED BEFORE ANYTHING IS BUILT**, for each bundle language: one number
    /// against this tool's, and the answer in the shared words, by which side is older.
    #[test]
    fn a_board_whose_format_is_another_is_refused_in_the_shared_words() {
        use lamella_wire::image_format::{PRE_RELEASE, UPDATE_FIRMWARE, UPDATE_LAMELLA};
        for (language, program) in [(&PYTHON, "app.py"), (&JAVASCRIPT, "app.js")] {
            let mut board = session(&[language.tier], Capabilities::BUNDLE);
            board.image_formats = Some(vec![language.format]);
            assert!(takes(language, "run", Path::new(program), "usb", &board).is_ok(), "{program}");
            for (stated, said) in [(None, UPDATE_FIRMWARE), (Some(PRE_RELEASE), UPDATE_FIRMWARE), (Some(1), UPDATE_LAMELLA)] {
                board.image_formats = stated.map(|format| vec![format]);
                let refused = takes(language, "run", Path::new(program), "usb", &board).expect_err("another format");
                assert_eq!(refused, format!("lamella run: {said}"), "{program}: a board stating {stated:?}");
            }
        }
    }

    /// **A JAVASCRIPT PROGRAM IS BUILT ON THE HOST**: a script that parses is precompiled, and one that
    /// does not parse, or that parses with an early error (two `let` declarations of one name), is
    /// refused with the error.
    #[test]
    fn a_javascript_program_is_precompiled_or_refused_with_its_errors() {
        let folder = std::env::temp_dir().join(format!("lamella-js-bundle-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let good = folder.join("app.js");
        std::fs::write(&good, "print(1 + 2);\n").unwrap();
        let artifact = bundle_for(&JAVASCRIPT, "run", &good, None).expect("a precompiled program");
        assert_eq!(lamella_js_frontend::image_format(&artifact), Some(JAVASCRIPT.format), "the engine's artifact");
        let bad = folder.join("broken.js");
        std::fs::write(&bad, "let = ;\n").unwrap();
        let refused = bundle_for(&JAVASCRIPT, "run", &bad, None).expect_err("a syntax error");
        assert!(refused.starts_with("lamella run: ") && refused.contains("broken.js"), "{refused}");
        let early = folder.join("twice.js");
        std::fs::write(&early, "let a = 1;\nlet a = 2;\n").unwrap();
        assert!(bundle_for(&JAVASCRIPT, "run", &early, None).is_err(), "an early error went to the board");
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// **WHAT CAN BE BUILT BEFORE A BOARD IS OPENED IS**: a JavaScript program, whose build does not
    /// read the board, is built and a broken one refused there, so a board keeps running its program;
    /// Python source, whose build does, is read and waits for the board's answer.
    #[test]
    fn a_program_whose_build_does_not_read_the_board_is_built_before_the_board_is_opened() {
        let folder = std::env::temp_dir().join(format!("lamella-early-bundle-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let good = folder.join("app.js");
        std::fs::write(&good, "print(1);\n").unwrap();
        assert!(matches!(bundle_before_the_board(&JAVASCRIPT, "deploy", &good), Ok(Early::Built(_))));
        let bad = folder.join("broken.js");
        std::fs::write(&bad, "let = ;\n").unwrap();
        let refused = bundle_before_the_board(&JAVASCRIPT, "deploy", &bad).expect_err("a syntax error");
        assert!(refused.starts_with("lamella deploy: ") && refused.contains("broken.js"), "{refused}");
        let source = folder.join("app.py");
        std::fs::write(&source, "print(1)\n").unwrap();
        assert_eq!(
            bundle_before_the_board(&PYTHON, "deploy", &source),
            Ok(Early::Source(String::from("print(1)\n"), std::fs::canonicalize(&source).ok())),
            "Python's build waits for the board, its source read first"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// **A PYTHON PROGRAM THAT DOES NOT READ IS REFUSED BEFORE THE BOARD IS OPENED**: its build waits
    /// for the board's answer, but its source is read first, so a missing file leaves the board
    /// running its program rather than taking it back to say so.
    #[test]
    fn a_python_source_that_does_not_read_is_refused_before_the_board_is_opened() {
        let missing = std::env::temp_dir().join(format!("lamella-no-such-program-{}.py", std::process::id()));
        for verb in ["run", "deploy"] {
            let refused = bundle_before_the_board(&PYTHON, verb, &missing).expect_err("a source that does not read");
            assert!(refused.starts_with(&format!("lamella {verb}: read ")), "{refused}");
            assert!(refused.contains("lamella-no-such-program"), "{refused}");
        }
    }

    /// **A PYTHON PROGRAM THAT DOES NOT PARSE IS REFUSED BEFORE THE BOARD IS OPENED**: its build waits
    /// for the board's answer, which the `board` module it may import needs, but a syntax error needs
    /// nothing of the board's, so its source is parsed first; the board keeps running its program,
    /// and the refusal is the build's own words.
    #[test]
    fn a_python_source_that_does_not_parse_is_refused_before_the_board_is_opened() {
        let folder = std::env::temp_dir().join(format!("lamella-unparsed-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let broken = folder.join("broken.py");
        let source = "if :\n    pass\n";
        std::fs::write(&broken, source).unwrap();
        let built = (PYTHON.build)(&broken, source, None, None).expect_err("the build refuses it");
        for verb in ["run", "deploy"] {
            let mut opened = false;
            let refused = before_the_board(&PYTHON, verb, &broken, || opened = true).expect_err("a syntax error");
            assert!(!opened, "the board was opened for a program that does not parse");
            assert_eq!(refused, format!("lamella {verb}: {built}"), "said as the build says it");
        }
        let fine = folder.join("fine.py");
        std::fs::write(&fine, "print('ok')\n").unwrap();
        let mut opened = false;
        assert!(before_the_board(&PYTHON, "run", &fine, || opened = true).is_ok() && opened, "a program that parses opens the board");
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// **A KEPT SOURCE KEEPS WHAT ITS NAME RESOLVED TO WHEN IT WAS READ**: the build that runs once
    /// the board has answered takes the entry's file as the read resolved it, so the name is not
    /// resolved again after the board answered.
    #[test]
    fn a_kept_source_keeps_what_its_name_resolved_to_when_it_was_read() {
        let folder = std::env::temp_dir().join(format!("lamella-kept-resolved-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("app.py");
        std::fs::write(&path, "print('ok')\n").unwrap();
        let kept = bundle_before_the_board(&PYTHON, "run", &path);
        let resolved = std::fs::canonicalize(&path).ok();
        let _ = std::fs::remove_dir_all(&folder);
        assert!(resolved.is_some(), "the name resolves");
        assert_eq!(kept, Ok(Early::Source(String::from("print('ok')\n"), resolved)));
    }
}
