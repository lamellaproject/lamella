//! Where the class-library tier's runtime-support archive comes from, and which targets have one.

use std::path::{Path, PathBuf};

/// A target the class-library tier can build for, and the Rust target triple whose runtime-support
/// archive it links against.
struct LinkedTarget {
    /// The ahead-of-time target name, as a board's fact row gives it.
    aot_target: &'static str,
    /// The triple the archive beside it was compiled for.
    triple: &'static str,
    /// Whether the archive carries the board's own half -- its console, and on an RP2350 the
    /// startup its clock plan names and its millisecond clock -- so that each board needs an
    /// archive of its own.
    ///
    /// **A BOARD BUILD IS FOUND BY THE BOARD, NEVER BY THE TRIPLE ALONE.** An archive built for
    /// the triple without a board writes its console through a debugger, and on an RP2350 starts
    /// no clock, so on a board with nothing attached the image faults at its first
    /// `Console.Write` -- an image that links, writes and says nothing about why.
    per_board: bool,
}

/// Every target the class-library tier has a plan for, with the archive each one needs.
///
/// **ONE TABLE, SO THE REACH AND THE INGREDIENT CANNOT DISAGREE.** A target the tier claims to cover
/// but has no archive named for would be accepted at the flag and refused at the link, which is the
/// worst place to discover it -- after a compile, with nothing to act on.
const LINKED_TARGETS: &[LinkedTarget] = &[
    LinkedTarget {
        aot_target: "microbit",
        triple: "thumbv6m-none-eabi",
        per_board: true,
    },
    LinkedTarget {
        aot_target: "nrf52833",
        triple: "thumbv6m-none-eabi",
        per_board: true,
    },
    LinkedTarget {
        aot_target: "rp2350",
        triple: "thumbv8m.main-none-eabi",
        per_board: true,
    },
    LinkedTarget {
        aot_target: "stm32f746",
        triple: "thumbv6m-none-eabi",
        per_board: true,
    },
    LinkedTarget {
        aot_target: "stm32f769",
        triple: "thumbv6m-none-eabi",
        per_board: true,
    },
    LinkedTarget {
        aot_target: "stm32u5a5",
        triple: "thumbv6m-none-eabi",
        per_board: true,
    },
];

/// The archive file name, which is the staticlib's own and is the same for every ARM triple.
const ARCHIVE_NAME: &str = "liblamella_runtime_support.a";

/// The environment variable naming an archive explicitly.
pub const ARCHIVE_ENV: &str = "LAMELLA_RUNTIME_ARCHIVE";

/// The environment variable naming a folder of archives, laid out as the one beside the executable:
/// `<triple>/liblamella_runtime_support.a`, and `<triple>/<board>/liblamella_runtime_support.a`
/// where each board has an archive of its own. The Lamella SDK names the folder it carries.
pub const FOLDER_ENV: &str = "LAMELLA_RUNTIME_SUPPORT_DIR";

/// Cargo's own variable for where a build writes, honored so a development tree that redirects its
/// output is still a tree where this can find what it built.
const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

/// Whether the class-library tier has an image plan for `aot_target`.
#[must_use]
pub fn covers(aot_target: &str) -> bool {
    LINKED_TARGETS
        .iter()
        .any(|row| row.aot_target == aot_target)
}

/// Whether `aot_target`'s runtime support archive carries a board's own half, so that each board
/// links an archive of its own rather than one several boards share.
#[must_use]
pub fn per_board(aot_target: &str) -> bool {
    row_for(aot_target).is_some_and(|row| row.per_board)
}

/// Every `aot_target` the tier covers.
#[cfg(test)]
pub fn targets() -> impl Iterator<Item = &'static str> {
    LINKED_TARGETS.iter().map(|row| row.aot_target)
}

/// The triple whose archive `aot_target` links against.
#[cfg(test)]
fn triple_for(aot_target: &str) -> Option<&'static str> {
    row_for(aot_target).map(|row| row.triple)
}

/// The table's row for `aot_target`.
fn row_for(aot_target: &str) -> Option<&'static LinkedTarget> {
    LINKED_TARGETS
        .iter()
        .find(|row| row.aot_target == aot_target)
}

/// The runtime-support feature that compiles `board`'s half into an archive.
///
/// The feature is named after the board id, as `lamella boards` lists it, so the name a reader
/// typed after `--board` is the name they pass to cargo.
fn board_feature(board: &str) -> String {
    format!("board-{board}")
}

/// The machine an archive for `aot_target` must have been built for.
fn machine_for(triple: &str) -> Option<lamella_elf::Machine> {
    if triple.starts_with("thumb") || triple.starts_with("arm") {
        Some(lamella_elf::Machine::Arm)
    } else if triple.starts_with("riscv") {
        Some(lamella_elf::Machine::RiscV)
    } else {
        None
    }
}

/// The runtime-support archive for `aot_target`: where it was found, and its bytes.
///
/// **IT NEVER FALLS BACK, AND IT NEVER FALLS THROUGH AN EXPLICIT OVERRIDE.** A missing archive is a
/// refusal naming every place that was looked in, because the person reading it is the one who has
/// to put the file somewhere. And an override that a default can silence is not an override: with
/// [`ARCHIVE_ENV`] set, the named file is the answer or there is no answer, so a typo in it is
/// reported rather than quietly replaced by a different archive that happens to be installed.
///
/// `board` is the `--board` id the image is for. It decides which archive is looked for only on a
/// target whose archive carries the board's own half; elsewhere one archive serves every board.
///
/// `given` is the folder of archives a command line names ([`crate::folders::RUNTIME_SUPPORT_DIR`]),
/// which is read in place of the one [`FOLDER_ENV`] names.
///
/// # Errors
/// No archive found, a file that is not an `ar` archive, or one built for another instruction set.
/// Each names the path it is talking about.
pub fn runtime_archive(board: &str, aot_target: &str, given: Option<&Path>) -> Result<(PathBuf, Vec<u8>), String> {
    named_runtime_archive(
        board,
        aot_target,
        std::env::var_os(ARCHIVE_ENV).map(PathBuf::from),
        named_folder(given, std::env::var_os(FOLDER_ENV)),
    )
}

/// The folder of archives a build is named, with the name that named it: `given`, the folder a
/// command line names, or else `variable`, what [`FOLDER_ENV`] holds.
fn named_folder(given: Option<&Path>, variable: Option<std::ffi::OsString>) -> Option<(PathBuf, &'static str)> {
    match given {
        Some(folder) => Some((folder.to_path_buf(), crate::folders::RUNTIME_SUPPORT_DIR)),
        None => variable.map(|folder| (PathBuf::from(folder), FOLDER_ENV)),
    }
}

/// [`runtime_archive`] with the overrides handed in rather than read from the environment: `named`
/// an archive, `folder` a folder of them with the option or variable that named it.
///
/// **THE ENVIRONMENT IS READ IN ONE PLACE AND THE RULE IS TESTED IN ANOTHER.** A process-wide
/// variable is shared by every test in the binary at once, so a test that set one would be deciding
/// what its neighbors see; taking the override as an argument makes each case an ordinary call.
///
/// # Errors
/// As [`runtime_archive`].
fn named_runtime_archive(
    board: &str,
    aot_target: &str,
    named: Option<PathBuf>,
    folder: Option<(PathBuf, &str)>,
) -> Result<(PathBuf, Vec<u8>), String> {
    let Some(row) = row_for(aot_target) else {
        return Err(format!(
            "{aot_target} has no runtime support archive because the class-library tier has no \
             plan for it"
        ));
    };
    let triple = row.triple;
    if let Some(path) = named {
        let bytes = std::fs::read(&path).map_err(|error| {
            format!(
                "{ARCHIVE_ENV} names {}, which cannot be read: {error}\n\n\
                 Nothing else was looked at. An override that a default can silence is not an \
                 override, so\nthe file named here is the answer or there is none.",
                path.display()
            )
        })?;
        return check(path, bytes, triple);
    }
    let board = row.per_board.then_some(board);
    if let Some((folder, named_by)) = folder {
        let path = in_folder(&folder, triple, board);
        return match std::fs::read(&path) {
            Ok(bytes) => check(path, bytes, triple),
            Err(error) => Err(format!(
                "no runtime support archive for {} ({triple}) in the folder {named_by} names: \
                 {} cannot be read: {error}\n\n\
                 Nothing else was looked at. An override that a default can silence is not an \
                 override, so\nthe folder named here is the answer or there is none.",
                board.unwrap_or(aot_target),
                path.display()
            )),
        };
    }
    let looked: Vec<PathBuf> = candidates(
        triple,
        board,
        std::env::var_os(CARGO_TARGET_DIR_ENV)
            .map(PathBuf::from)
            .as_deref(),
    );
    for path in &looked {
        if let Ok(bytes) = std::fs::read(path) {
            return check(path.clone(), bytes, triple);
        }
    }
    Err(no_archive_refusal(aot_target, triple, board, &looked))
}

/// The refusal when no candidate held an archive, naming every place that was looked in.
///
/// **BUILT FROM ITS INPUTS, SO IT CAN BE CHECKED WITHOUT ARRANGING FOR THE FAILURE.** Whether this
/// machine has a discoverable archive decides whether the search can fail at all, and the wording
/// here is what a person with no archive has to act on -- so it must not be verifiable only on
/// machines that cannot build.
///
/// **A BOARD BUILD IS GIVEN AS THE COMMAND THAT MAKES IT.** Its feature, its triple and the
/// directory it must be written to are three facts nobody can guess, and the directory is one this
/// search reads -- so the command below produces exactly the file the next build finds.
///
/// **AND THE CHECKOUT'S DIRECTORY IS REMAPPED AWAY IN IT.** The crates the archive takes from this
/// checkout reach the compiler by absolute path, so without the remap every panic location in the
/// archive names the directory the checkout sits in, and every image linked against it carries
/// that directory onto the board.
fn no_archive_refusal(
    aot_target: &str,
    triple: &str,
    board: Option<&str>,
    looked: &[PathBuf],
) -> String {
    let places = looked
        .iter()
        .map(|path| format!("    {}", path.display()))
        .collect::<Vec<_>>()
        .join("\n");
    let Some(board) = board else {
        return format!(
            "no runtime support archive for {aot_target} ({triple}).\n\n\
             The class-library tier links your program against this archive, so it cannot be built \
             without one.\nLooked in:\n{places}\n\n\
             Name one with {ARCHIVE_ENV}, or build this target with {} for the flat tier.",
            crate::flash::FLAT_FLAG
        );
    };
    let refused = format!(
        "no runtime support archive for {board} ({aot_target}, {triple}).\n\n\
         The class-library tier links your program against this archive, so it cannot be built \
         without one.\nOn this target the archive also carries parts of the board's own, such as \
         its console, so\neach board has an archive of its own. Looked in:\n{places}\n\n"
    );
    let Some(root) = checkout() else {
        return format!(
            "{refused}Name one with {ARCHIVE_ENV}, or the folder that holds one for each board with \
             {} or {FOLDER_ENV}.",
            crate::folders::RUNTIME_SUPPORT_DIR
        );
    };
    let dev_crate = development_crate(&root);
    format!(
        "{refused}Build it from this checkout with:\n\
         \x20   cargo build --release --manifest-path {} --target {triple} --no-default-features \
         --features {}{} --target-dir {}\n\n\
         or name one with {ARCHIVE_ENV}.",
        dev_crate.join("Cargo.toml").display(),
        board_feature(board),
        remap_option(&root, triple),
        development_board_dir(&dev_crate, board).display()
    )
}

/// The cargo option that maps the checkout's directory to nothing in what `triple`'s build
/// compiles, with a space in front of it -- the remap the tree's own archive builder passes.
///
/// Empty for a checkout whose path holds a quote, which the option's TOML string and the shell's
/// quoting could not both carry; the build then works and keeps the directory.
fn remap_option(root: &Path, triple: &str) -> String {
    let root = root.display().to_string();
    if root.contains('\'') || root.contains('"') {
        return String::new();
    }
    format!(" --config \"target.{triple}.rustflags=['--remap-path-prefix={root}=']\"")
}

/// The checkout this crate sits in: two directories above it.
#[cfg(not(feature = "packaged"))]
fn checkout() -> Option<PathBuf> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    Some(manifest.ancestors().nth(2).unwrap_or(manifest).to_path_buf())
}

/// None in a packaged build, which looks only where a package puts an archive and carries no path
/// of the machine it was built on.
#[cfg(feature = "packaged")]
fn checkout() -> Option<PathBuf> {
    None
}

/// The development tree's runtime-support crate in the checkout `root`.
///
/// Joined a component at a time, so the path a refusal prints is one a reader can paste into a
/// shell on any system.
fn development_crate(root: &Path) -> PathBuf {
    root.join("tools").join("runtime").join("runtime-support")
}

/// The directory a board's archive is built into in the development tree: one per board, under the
/// crate's own `target`, so one board's archive never overwrites another's.
fn development_board_dir(dev_crate: &Path, board: &str) -> PathBuf {
    dev_crate.join("target").join(board)
}

/// Where a folder laid out as the one beside the executable holds the archive for `triple`, and for
/// `board` on a target where each board has an archive of its own.
fn in_folder(folder: &Path, triple: &str, board: Option<&str>) -> PathBuf {
    let dir = folder.join(triple);
    match board {
        Some(board) => dir.join(board).join(ARCHIVE_NAME),
        None => dir.join(ARCHIVE_NAME),
    }
}

/// Where an archive for `triple` is looked for, in order. `board` is set for a target whose archive
/// carries the board's own half, and then names the board whose archive is wanted.
///
/// Beside the executable first, because that is where a published toolchain puts it and where a
/// person who installed one can be told to look; the development tree last, so a checkout that has
/// built the staticlib works without any setting at all.
fn candidates(triple: &str, board: Option<&str>, cargo_target_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in lamella_wire_host::engine::folders_beside_the_executable() {
        paths.push(in_folder(&dir.join("runtime-support"), triple, board));
    }
    let Some(root) = checkout() else {
        return paths;
    };
    let dev_crate = development_crate(&root);
    if let Some(board) = board {
        paths.push(
            development_board_dir(&dev_crate, board)
                .join(triple)
                .join("release")
                .join(ARCHIVE_NAME),
        );
        return paths;
    }
    paths.push(dev_crate.join("target").join(triple).join("release").join(ARCHIVE_NAME));
    if let Some(target_dir) = cargo_target_dir {
        paths.push(
            target_dir
                .join(triple)
                .join("release")
                .join(ARCHIVE_NAME),
        );
    }
    paths
}

/// Whether `bytes` are an archive, and one for the right instruction set.
///
/// **A MISMATCHED ARCHIVE IS REFUSED HERE RATHER THAN DEEP IN THE LINK.** An archive for another
/// machine parses, links partially, and fails as an unresolved symbol or a relocation the target
/// has no encoding for -- reported against a symbol name, which tells the reader nothing about the
/// file they pointed at. The machine is in the first member's ELF header and costs one read.
fn check(path: PathBuf, bytes: Vec<u8>, triple: &str) -> Result<(PathBuf, Vec<u8>), String> {
    let archive = lamella_elf::read_archive(&bytes).map_err(|error| {
        format!(
            "{} is not a runtime support archive: {error:?}\n\n\
             It should be {}.",
            path.display(),
            what_an_archive_is(checkout().is_some(), triple)
        )
    })?;
    let wanted = machine_for(triple);
    if let Some(wanted) = wanted
        && let Some(member) = archive.members.first()
        && member.object.machine != wanted
    {
        return Err(format!(
            "{} was built for {:?} and {triple} needs {wanted:?}.\n\n\
             Nothing was built. Linking it would fail against a symbol name rather than against \
             the file,\nwhich is why this is checked here.",
            path.display(),
            member.object.machine
        ));
    }
    Ok((path, bytes))
}

/// What a runtime support archive for `triple` is, in the words a refusal uses: a source tree says what
/// builds it, and a packaged tool, whose reader has no source tree, says what holds it.
fn what_an_archive_is(from_a_source_tree: bool, triple: &str) -> String {
    if from_a_source_tree {
        format!("the `.a` staticlib built from tools/runtime/runtime-support for {triple}")
    } else {
        format!("the archive for {triple} that this tool's own archive and Lamella.Sdk carry, in their runtime-support folders")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packaged tool's reader has no source tree, so what it says names no path in one.
    #[test]
    fn what_an_archive_is_names_the_source_tree_only_from_one() {
        assert!(what_an_archive_is(true, "t").contains("tools/runtime/runtime-support"));
        let packaged = what_an_archive_is(false, "t");
        assert!(!packaged.contains("tools/"), "{packaged}");
        assert!(packaged.contains("runtime-support folders"), "{packaged}");
    }

    /// An `ar` archive holding one object for `machine`, which is all the machine check reads.
    fn archive_of(machine: lamella_elf::Machine) -> Vec<u8> {
        let object = lamella_elf::write_relocatable_object(machine, &[0, 0, 0, 0], &[], &[]);
        let mut out = b"!<arch>\n".to_vec();
        let mut header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}",
            "one.o",
            0,
            0,
            0,
            "644",
            object.len()
        );
        header.push_str("\x60\n");
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&object);
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    fn write_temp(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("lamella-tiers-{name}"));
        std::fs::write(&path, bytes).expect("write the fixture");
        path
    }

    #[test]
    fn the_table_answers_reach_and_ingredient_together() {
        for target in targets() {
            assert!(covers(target), "{target} is listed, so it is covered");
            assert!(
                triple_for(target).is_some(),
                "{target} names the archive it needs"
            );
        }
        assert!(!covers("ch32v003"), "an unlisted target is not covered");
        assert!(triple_for("ch32v003").is_none());
    }

    /// Every ARM triple in the table wants an ARM archive. The machine is read from the triple so a
    /// RISC-V row added later cannot inherit an ARM default.
    #[test]
    fn a_triple_names_the_machine_its_archive_must_carry() {
        for target in targets() {
            let triple = triple_for(target).expect("a triple");
            assert_eq!(
                machine_for(triple),
                Some(lamella_elf::Machine::Arm),
                "{target}"
            );
        }
        assert_eq!(
            machine_for("riscv32im-unknown-none-elf"),
            Some(lamella_elf::Machine::RiscV)
        );
    }

    /// **A MISSING ARCHIVE NAMES EVERY PLACE IT WAS LOOKED FOR.** The reader is the one who has to
    /// put the file somewhere, and a bare "not found" leaves them guessing where.
    /// **THE ARCHIVE IS LOOKED FOR WHERE A REDIRECTED BUILD WRITES IT.** A build that passes no
    /// `--target-dir` lets cargo honor `CARGO_TARGET_DIR` and write under it, so that directory is a
    /// candidate too, and the linked tier is usable without naming the file by hand.
    #[test]
    fn the_archive_is_looked_for_where_a_redirected_build_writes_it() {
        let redirected = Path::new("D:/elsewhere/target");
        let looked = candidates("thumbv6m-none-eabi", None, Some(redirected));
        assert!(
            looked.contains(
                &redirected
                    .join("thumbv6m-none-eabi")
                    .join("release")
                    .join(ARCHIVE_NAME)
            ),
            "the redirected build output is a candidate: {looked:?}"
        );
    }

    /// **AND A TREE THAT REDIRECTS NOTHING GAINS NO EMPTY PATH.** `Path::join` on an empty base
    /// yields a usable relative path rather than failing, so an absent variable turned into a
    /// candidate would be looked for under the working directory and reported as somewhere we
    /// searched.
    #[test]
    fn a_tree_that_redirects_nothing_gains_no_candidate() {
        assert_eq!(
            candidates("thumbv6m-none-eabi", None, None).len(),
            candidates("thumbv6m-none-eabi", None, Some(Path::new("F:/x"))).len() - 1,
            "the redirected path is the only difference"
        );
    }
    /// **THE REFUSAL IS CHECKED WITHOUT ARRANGING FOR THE FAILURE**, because whether this machine
    /// has a discoverable archive is not something a case about WORDING should depend on.
    #[test]
    fn a_missing_archive_is_refused_with_the_places_it_was_looked_for() {
        let error = no_archive_refusal(
            "microbit",
            "thumbv6m-none-eabi",
            None,
            &candidates("thumbv6m-none-eabi", None, None),
        );
        assert!(
            error.contains("microbit (thumbv6m-none-eabi)"),
            "it names the target and the triple it needs: {error}"
        );
        assert!(
            error.lines().any(|line| line.starts_with("    ")
                && line.contains("runtime-support")
                && line.ends_with(ARCHIVE_NAME)),
            "and lists a place it looked, as a path: {error}"
        );
        assert!(
            error.contains(crate::flash::FLAT_FLAG),
            "and the option that builds without it: {error}"
        );
    }

    /// **AN OVERRIDE THAT A DEFAULT CAN SILENCE IS NOT AN OVERRIDE.** A typo in the variable must be
    /// reported, never replaced by whatever happens to be installed -- which would link a different
    /// archive from the one that was named and say nothing.
    #[test]
    fn a_named_archive_that_cannot_be_read_refuses_rather_than_falling_through() {
        let missing = std::env::temp_dir().join("lamella-tiers-does-not-exist.a");
        let _ = std::fs::remove_file(&missing);
        let error = named_runtime_archive("bbc-micro-bit-v1", "microbit", Some(missing), None)
            .expect_err("a named archive that is absent is an error, not a hint");
        assert!(
            error.contains(ARCHIVE_ENV),
            "it names the variable: {error}"
        );
        assert!(
            error.contains("Nothing else was looked at"),
            "and that it stopped: {error}"
        );
    }

    #[test]
    fn a_file_that_is_not_an_archive_is_refused_by_name() {
        let path = write_temp("not-an-archive.a", b"MZ this is a dll, not a staticlib");
        let error = named_runtime_archive("bbc-micro-bit-v1", "microbit", Some(path), None)
            .expect_err("a file that is not an archive cannot be linked");
        assert!(error.contains("not a runtime support archive"), "{error}");
        assert!(
            error.contains("not-an-archive.a"),
            "it names the file: {error}"
        );
    }

    /// **THE WRONG INSTRUCTION SET IS CAUGHT AT THE FILE, NOT AT A SYMBOL.** A RISC-V archive given
    /// to a Thumb target parses and links partially, then fails against a symbol name that tells the
    /// reader nothing about the file they pointed at.
    #[test]
    fn an_archive_for_another_machine_is_refused_naming_both() {
        let path = write_temp("riscv.a", &archive_of(lamella_elf::Machine::RiscV));
        let error = named_runtime_archive("bbc-micro-bit-v1", "microbit", Some(path), None)
            .expect_err("a RISC-V archive cannot serve a Thumb target");
        assert!(
            error.contains("RiscV"),
            "it names what the file is: {error}"
        );
        assert!(error.contains("Arm"), "and what was needed: {error}");
        assert!(
            error.contains("Nothing was built"),
            "and that it stopped: {error}"
        );
    }

    #[test]
    fn a_matching_archive_is_accepted_and_reports_where_it_came_from() {
        let path = write_temp("arm.a", &archive_of(lamella_elf::Machine::Arm));
        let (found, bytes) = named_runtime_archive("bbc-micro-bit-v1", "microbit", Some(path.clone()), None)
            .expect("an ARM archive serves a Thumb target");
        assert_eq!(found, path, "it reports the file it used");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn a_target_with_no_plan_has_no_archive_to_look_for() {
        let error = named_runtime_archive("bbc-micro-bit-v1", "ch32v003", None, None).expect_err("no plan, no archive");
        assert!(error.contains("no plan for it"), "{error}");
    }

    /// **A BOARD BUILD IS LOOKED FOR UNDER ITS BOARD, AND NOWHERE A TRIPLE'S OWN ARCHIVE LIVES.**
    /// The archive at the triple's path is built with no board in it, so finding it would link an
    /// image that starts no clock and faults at its first console write.
    #[test]
    fn a_board_build_is_looked_for_under_its_board_and_never_by_the_triple_alone() {
        let redirected = Path::new("D:/elsewhere/target");
        let looked = candidates("thumbv8m.main-none-eabi", Some("raspberrypi-pico-2"), Some(redirected));
        assert!(!looked.is_empty());
        for path in &looked {
            assert!(
                path.components().any(|part| part.as_os_str() == "raspberrypi-pico-2"),
                "every place is the board's own: {}",
                path.display()
            );
            assert!(
                !path.starts_with(redirected),
                "the redirected output holds the triple's archive, not the board's: {}",
                path.display()
            );
        }
        let other = candidates("thumbv8m.main-none-eabi", Some("raspberrypi-pico-2-w"), None);
        assert!(
            looked.iter().all(|path| !other.contains(path)),
            "two boards never share a place: {looked:?} and {other:?}"
        );
    }

    /// **THE COMMAND A BOARD's REFUSAL GIVES WRITES THE FILE THE NEXT BUILD FINDS.** The feature,
    /// the triple and the directory are the three facts nobody can guess, and a directory that is
    /// not one of the places looked in would send the reader round the same refusal again.
    #[test]
    fn a_missing_board_archive_is_refused_with_the_command_that_builds_it() {
        let triple = "thumbv8m.main-none-eabi";
        let looked = candidates(triple, Some("pimoroni-pico-plus-2-w"), None);
        let error = no_archive_refusal("rp2350", triple, Some("pimoroni-pico-plus-2-w"), &looked);
        assert!(
            error.contains("pimoroni-pico-plus-2-w (rp2350, thumbv8m.main-none-eabi)"),
            "it names the board, the target and the triple: {error}"
        );
        let command = error
            .lines()
            .find(|line| line.trim_start().starts_with("cargo build"))
            .expect("the refusal gives the command");
        for part in [
            "--release",
            "--target thumbv8m.main-none-eabi",
            "--no-default-features",
            "--features board-pimoroni-pico-plus-2-w",
        ] {
            assert!(command.contains(part), "the command passes {part}: {command}");
        }
        let root = checkout().expect("a test build is a build from a checkout");
        assert!(
            command.contains(&format!(
                "--config \"target.thumbv8m.main-none-eabi.rustflags=['--remap-path-prefix={}=']\"",
                root.display()
            )),
            "and keeps the checkout's directory out of the archive: {command}"
        );
        let dev_crate = development_crate(&root);
        let manifest = dev_crate.join("Cargo.toml");
        assert!(
            command.contains(&format!("--manifest-path {}", manifest.display())),
            "and the crate's own manifest: {command}"
        );
        let out = development_board_dir(&dev_crate, "pimoroni-pico-plus-2-w");
        assert!(
            command.ends_with(&format!("--target-dir {}", out.display())),
            "and the directory: {command}"
        );
        assert!(
            looked.contains(&out.join(triple).join("release").join(ARCHIVE_NAME)),
            "cargo writes the archive where the lookup reads it: {looked:?}"
        );
        assert!(error.contains(ARCHIVE_ENV), "the override is still offered: {error}");
    }

    /// **EVERY BOARD WHOSE TARGET TAKES A BOARD BUILD HAS A FEATURE TO BUILD IT WITH.** The refusal
    /// above names `board-<id>`, a claim about another crate's manifest that would otherwise be
    /// tested only by somebody running the command it prints.
    #[test]
    fn every_board_on_a_per_board_target_has_a_feature_in_the_runtime_archive() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let boards: Vec<&str> = lamella_flash_routes::PROGRAMMING
            .iter()
            .filter(|route| {
                route
                    .aot_target
                    .and_then(row_for)
                    .is_some_and(|row| row.per_board)
            })
            .map(|route| route.board)
            .collect();
        assert_eq!(
            boards.len(),
            16,
            "the eleven RP2350 boards, the two micro:bits and the three STM32 boards take a board build: {boards:?}"
        );
        for board in boards {
            let feature = board_feature(board);
            assert!(
                manifest
                    .lines()
                    .any(|line| line.trim_start().starts_with(&format!("{feature} = ["))),
                "the runtime-support manifest declares {feature}"
            );
        }
    }

    /// **AN STM32 BOARD's BUILD KEEPS THE 16 KiB CONSOLE RING.** Its archive is built for Thumb-1,
    /// where the ring is 256 bytes unless the build asks for more, so every board build on an STM32
    /// row selects `console-ring-16k`: a program that prints more than 256 bytes before a probe reads
    /// the ring would otherwise lose its start.
    #[test]
    fn the_stm32_boards_builds_keep_the_16_kib_console_ring() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let boards: Vec<&str> = lamella_flash_routes::PROGRAMMING
            .iter()
            .filter(|route| route.aot_target.is_some_and(|target| target.starts_with("stm32")))
            .filter(|route| route.aot_target.and_then(row_for).is_some_and(|row| row.per_board))
            .map(|route| route.board)
            .collect();
        assert_eq!(boards.len(), 3, "the F769, the F746 and the U5A5 take a board build: {boards:?}");
        for board in boards {
            let feature = board_feature(board);
            let line = manifest
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with(&format!("{feature} = [")))
                .unwrap_or_else(|| panic!("the runtime-support manifest declares {feature}"));
            assert!(line.contains("\"console-ring-16k\""), "{feature} keeps the 16 KiB ring: {line}");
        }
    }

    /// **AN STM32 BOARD's BUILD KEEPS A CLOCK.** Each board build on an STM32 row selects
    /// `clock-board` and compiles its board's half, whose startup starts the board's millisecond
    /// counter and which answers `lamella_board_now_ms`. Without them the image has no clock:
    /// `Thread.Sleep` returns at once, and `Environment.TickCount64` and `Stopwatch` read 0.
    #[test]
    fn the_stm32_boards_builds_keep_a_clock() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let boards: Vec<&str> = lamella_flash_routes::PROGRAMMING
            .iter()
            .filter(|route| route.aot_target.is_some_and(|target| target.starts_with("stm32")))
            .filter(|route| route.aot_target.and_then(row_for).is_some_and(|row| row.per_board))
            .map(|route| route.board)
            .collect();
        assert_eq!(boards.len(), 3, "the F769, the F746 and the U5A5 take a board build: {boards:?}");
        for board in boards {
            let feature = board_feature(board);
            let line = manifest
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with(&format!("{feature} = [")))
                .unwrap_or_else(|| panic!("the runtime-support manifest declares {feature}"));
            assert!(line.contains("\"clock-board\""), "{feature} keeps a clock: {line}");
            assert!(
                line.contains(&format!("\"lamella-board-support/{feature}\"")),
                "{feature} compiles its board's half, which answers the clock: {line}"
            );
        }
    }

    /// **A BOARD WHOSE CONSOLE IS THE RING BUILDS THE RING AS ITS ONLY CONSOLE.** Each `board-<id>`
    /// feature of the runtime archive names the board it builds, and where that board's catalog
    /// default is `memory`, the feature selects `console-memory` and neither `console-board` nor
    /// `console-semihosting`: a board's own UART would take pins the program may be using, and
    /// semihosting stops a board that has no debugger attached.
    #[test]
    fn a_board_whose_console_is_the_ring_builds_it_as_its_only_console() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let mut checked = Vec::new();
        for line in manifest.lines().map(str::trim) {
            let Some((name, value)) = line.split_once(" = [") else {
                continue;
            };
            let Some(board) = name.strip_prefix("board-") else {
                continue;
            };
            assert!(value.ends_with(']'), "{name} is one line, so this test reads all of it: {line}");
            let features: Vec<&str> =
                value.trim_end_matches(']').split(',').map(|feature| feature.trim().trim_matches('"')).collect();
            let table = lamella_catalog::load_board(board)
                .unwrap_or_else(|| panic!("{name} names a board the catalog has: {board}"));
            if lamella_catalog::console_default(&table) != lamella_catalog::ConsoleChannel::Memory {
                continue;
            }
            assert!(features.contains(&"console-memory"), "{name} keeps the ring: {features:?}");
            for other in ["console-board", "console-semihosting"] {
                assert!(!features.contains(&other), "{name} writes its console nowhere but the ring: {features:?}");
            }
            checked.push(board);
        }
        checked.sort_unstable();
        assert_eq!(
            checked,
            [
                "adafruit-feather-rp2350-hstx",
                "adafruit-feather-rp2350-hstx-psram",
                "adafruit-metro-rp2350",
                "adafruit-metro-rp2350-psram",
                "bbc-micro-bit-v1",
                "bbc-micro-bit-v2",
                "pimoroni-pico-lipo-2",
                "pimoroni-pico-lipo-2-xl-w",
                "pimoroni-pico-plus-2",
                "pimoroni-pico-plus-2-w",
                "raspberrypi-pico-2",
                "raspberrypi-pico-2-w",
                "sparkfun-iot-redboard-rp2350",
            ],
            "the eleven RP2350 boards and the two micro:bits take a board build, and each one's console is the ring"
        );
    }

    /// **A BOARD WHOSE RADIO A COMPILED PROGRAM CAN USE BUILDS IT IN, AND NO OTHER BOARD DOES.** The radio's driver runs it
    /// on the lines of the Pico 2 W: GPIO 23, 24, 25 and 29. So a board's `board-<id>` feature selects `wifi` where the
    /// board's facts reserve those four lines for a radio, and nowhere else. Without the feature a program that opens a
    /// socket builds for the board and finds no network there.
    #[test]
    fn a_board_with_the_radio_of_a_pico_2_w_builds_it_into_its_archive() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let mut with_radio = Vec::new();
        for line in manifest.lines().map(str::trim) {
            let Some((name, value)) = line.split_once(" = [") else { continue };
            let Some(board) = name.strip_prefix("board-") else { continue };
            let table = lamella_catalog::load_board(board)
                .unwrap_or_else(|| panic!("{name} names a board the catalog has: {board}"));
            let radio_lines = ["GP23", "GP24", "GP25", "GP29"];
            let wired = radio_lines.iter().all(|pin| table.devices.iter().any(|line| line.reserved && line.pin == *pin));
            assert_eq!(value.contains("\"wifi\""), wired, "{name} against the lines that the board reserves: {value}");
            if wired {
                with_radio.push(board);
            }
        }
        with_radio.sort_unstable();
        assert_eq!(with_radio, ["pimoroni-pico-lipo-2-xl-w", "pimoroni-pico-plus-2-w", "raspberrypi-pico-2-w"]);
    }

    /// **NO BOARD's ARCHIVE CARRIES THE CANNED SOCKET ANSWERS.** The runtime archive's `net-mock`
    /// feature compiles fixed answers into every socket entry point for one example's marshalling
    /// check, and an image built with it connects to any address and receives bytes no peer sent. A
    /// board's archive is built with `--no-default-features --features board-<id>`, so neither a
    /// `board-<id>` feature nor the defaults may select it, directly or through a feature they select.
    #[test]
    fn no_board_archive_selects_the_canned_socket_answers() {
        let manifest = include_str!("../../../tools/runtime/runtime-support/Cargo.toml");
        let mut features = std::collections::BTreeMap::new();
        let mut in_features = false;
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('[') {
                in_features = line == "[features]";
                continue;
            }
            if !in_features || line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, value) = line.split_once('=').unwrap_or_else(|| panic!("a feature line names its features: {line}"));
            let (name, value) = (name.trim(), value.trim());
            assert!(
                value.starts_with('[') && value.ends_with(']'),
                "{name} is one line, so this test reads all of it: {line}"
            );
            let selects: Vec<&str> = value[1..value.len() - 1]
                .split(',')
                .map(|feature| feature.trim().trim_matches(|quote| quote == '"' || quote == '\''))
                .filter(|feature| !feature.is_empty())
                .collect();
            features.insert(name, selects);
        }
        assert!(features.contains_key("net-mock"), "the manifest has the feature this test keeps out of the boards");
        let boards: Vec<String> = lamella_flash_routes::PROGRAMMING
            .iter()
            .filter(|route| route.aot_target.and_then(row_for).is_some_and(|row| row.per_board))
            .map(|route| board_feature(route.board))
            .collect();
        let mut roots: Vec<&str> = vec!["default"];
        roots.extend(boards.iter().map(String::as_str));
        for root in &roots {
            assert!(features.contains_key(root), "the manifest's {root} feature was read");
        }
        for root in roots {
            let mut seen = vec![root];
            let mut next = vec![root];
            while let Some(name) = next.pop() {
                for &selected in features.get(name).into_iter().flatten() {
                    assert_ne!(selected, "net-mock", "{root} selects the canned socket answers through {name}");
                    if features.contains_key(selected) && !seen.contains(&selected) {
                        seen.push(selected);
                        next.push(selected);
                    }
                }
            }
        }
    }

    /// **THE SDK'S FOLDER IS THE ANSWER OR THERE IS NONE.** It names the archives that belong with
    /// its class library, so a board it holds no archive for is refused naming the path, rather than
    /// linked against an archive found elsewhere, which may be from another commit.
    #[test]
    fn a_named_folder_is_the_only_place_looked_in() {
        let folder = std::env::temp_dir().join("lamella-tiers-folder");
        let board_dir = folder.join("thumbv8m.main-none-eabi").join("raspberrypi-pico-2");
        std::fs::create_dir_all(&board_dir).expect("make the folder");
        let archive = board_dir.join(ARCHIVE_NAME);
        std::fs::write(&archive, archive_of(lamella_elf::Machine::Arm)).expect("write the archive");

        let (found, _) = named_runtime_archive("raspberrypi-pico-2", "rp2350", None, Some((folder.clone(), FOLDER_ENV)))
            .expect("the board's archive in the folder");
        assert_eq!(found, archive, "it is found under the triple and the board");

        let error = named_runtime_archive("raspberrypi-pico-2-w", "rp2350", None, Some((folder.clone(), FOLDER_ENV)))
            .expect_err("no archive for this board in the folder");
        let missing = folder.join("thumbv8m.main-none-eabi").join("raspberrypi-pico-2-w").join(ARCHIVE_NAME);
        assert!(error.contains(&format!("in the folder {FOLDER_ENV} names")), "it names the variable: {error}");
        assert!(error.contains(&missing.display().to_string()), "and the path: {error}");
        assert!(error.contains("Nothing else was looked at"), "and looks nowhere else: {error}");

        let named_by_option = crate::folders::RUNTIME_SUPPORT_DIR;
        let error = named_runtime_archive("raspberrypi-pico-2-w", "rp2350", None, Some((folder.clone(), named_by_option)))
            .expect_err("no archive for this board in the folder");
        assert!(
            error.contains(&format!("in the folder {named_by_option} names")),
            "a folder a command line names is named by its option: {error}"
        );
    }

    /// **THE FOLDER A COMMAND LINE NAMES OUTRANKS THE ONE THE VARIABLE NAMES**, and the variable
    /// still names one when no folder is given. Each comes with the name a refusal gives it.
    #[test]
    fn the_folder_a_command_line_names_outranks_the_variables() {
        let given = Path::new("given");
        let variable = || Some(std::ffi::OsString::from("variable"));
        assert_eq!(
            named_folder(Some(given), variable()),
            Some((given.to_path_buf(), crate::folders::RUNTIME_SUPPORT_DIR))
        );
        assert_eq!(named_folder(None, variable()), Some((PathBuf::from("variable"), FOLDER_ENV)));
        assert_eq!(named_folder(None, None), None);
    }

    /// **ONE LAYOUT.** The folder the SDK names and the one beside the executable are read by the
    /// same rule, so an archive laid out for one is found in the other.
    #[test]
    fn the_folder_beside_the_executable_has_the_named_folders_layout() {
        let exe = std::env::current_exe().expect("the test's executable");
        let beside = exe.parent().expect("its folder").join("runtime-support");
        for (triple, board) in [("thumbv6m-none-eabi", None), ("thumbv8m.main-none-eabi", Some("raspberrypi-pico-2"))] {
            assert_eq!(
                candidates(triple, board, None).first(),
                Some(&in_folder(&beside, triple, board)),
                "the first place looked in for {triple} {board:?}"
            );
        }
    }

    #[test]
    fn a_board_archive_for_the_right_machine_is_accepted() {
        let path = write_temp("arm-board.a", &archive_of(lamella_elf::Machine::Arm));
        let (found, _) = named_runtime_archive("raspberrypi-pico-2", "rp2350", Some(path.clone()), None)
            .expect("an ARM archive serves the Cortex-M33");
        assert_eq!(found, path, "it reports the file it used");
    }

    /// **THE TABLE IS A CLAIM ABOUT ANOTHER CRATE, AND THIS IS THE ONLY PLACE IT IS CHECKED.**
    /// Every row above is hand-carried from `build_linked_cortex_m`'s own target match, so the two
    /// can drift in either direction and each way is silent: a target dropped there and left here
    /// is accepted at the flag and refused after a compile, with nothing to act on; one added there
    /// and missing here is a board the tier could serve while the tool says it cannot.
    ///
    /// **THE EMPTY INPUTS ARE THE POINT, NOT A SHORTCUT.** The target match is the first thing that
    /// function does, before it reads an assembly or an archive, so a listed target gets past it
    /// and fails later on the empty bytes while an unlisted one never gets that far. That makes
    /// `UnsupportedTarget` precisely the signal under test, with no corlib, no archive, no compile
    /// and no board.
    #[cfg(feature = "class-library")]
    #[test]
    fn every_listed_target_is_one_the_linked_build_has_a_plan_for() {
        use lamella_aot::build::{BuildError, build_linked_cortex_m};
        for target in targets() {
            assert!(
                !matches!(
                    build_linked_cortex_m(&[], &[], &[], target, lamella_aot::BuildKind::Debug),
                    Err(BuildError::UnsupportedTarget)
                ),
                "{target} is listed here, so the linked build must have a plan for it"
            );
        }
        assert!(
            matches!(
                build_linked_cortex_m(&[], &[], &[], "ch32v003", lamella_aot::BuildKind::Debug),
                Err(BuildError::UnsupportedTarget)
            ),
            "and a target the table does not list is refused as unsupported"
        );
    }
}
