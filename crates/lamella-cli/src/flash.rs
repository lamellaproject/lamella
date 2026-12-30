//! Writing bytes to a chip: the `flash` verb, and the mechanism `deploy --board` writes through.

use crate::args::{self, Positional, Spec};
pub use lamella_flash_routes::{can_flash, uf2_family_for_board};
use lamella_flash_routes::placement::{BootloaderChoice, Placement, placement_for};
use lamella_flash_routes::region::RegionSpan;
use lamella_flash_routes::{
    NoAotTarget, Programmer, Programming, WindowHalf, aot_target_for, prepare_image, prepare_regions,
    programmer_for, route_for_request, selector_for, wrap_for_route, write, write_set,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Settle WHICH board to write, adding an interactive rung STRICTLY BELOW the refusal.
///
/// **THE ORDER MATTERS MORE THAN THE PROMPT DOES.** The existing ladder is explicit serial, then
/// `LAMELLA_PROBE_SERIAL`, then the sole attached board of that family, then a refusal naming every
/// candidate -- and no rung guesses. This asks the user only where that ladder was going to REFUSE,
/// so a named board is still written without a question, and an ambiguous bench is resolved by a
/// person rather than by enumeration order.
///
/// **IT ASKS ONLY A TERMINAL.** With no human on the other end -- a script, a build, an agent
/// driving the tool -- there is nobody to answer, and a prompt that times out or reads end-of-file
/// would have to fall back to something. Falling back means guessing, and the thing being guessed
/// at is which board gets erased. So without a terminal it refuses exactly as before.
pub(crate) fn choose_board(
    programmer: Programmer,
    requested: Option<&str>,
) -> Result<Option<String>, String> {
    if requested.is_some() {
        return Ok(requested.map(str::to_owned));
    }
    let Some((vid, pid)) = programmer.usb_identity() else {
        return Ok(None);
    };
    match lamella_probe::resolve_serial(vid, pid, None) {
        Ok(_) => Ok(None),
        Err(lamella_probe::ProbeError::Ambiguous(candidates)) => ask(&candidates).map(Some),
        Err(_) => Ok(None),
    }
}

/// Ask which of `candidates` to write.
///
/// # Errors
/// When there is no terminal to ask, or the answer is not one of the candidates. Both refuse
/// rather than defaulting, because the default would be a board somebody else is using.
fn ask(candidates: &[String]) -> Result<String, String> {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(format!(
            "more than one board of this family is attached and none was named:\n{}\n\n\
             Name one with --probe <serial-number>, or set LAMELLA_PROBE_SERIAL. This is not being \
             guessed at:\na write to the wrong board succeeds and reports nothing.",
            list_of(candidates)
        ));
    }
    println!("\nmore than one board of this family is attached:");
    println!("{}", list_of(candidates));
    println!("\nwhich one should be written? (a number, or the serial number; anything else cancels)");
    print!("> ");
    let _ = std::io::stdout().flush();

    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return Err("could not read an answer; name the board with --probe <serial-number>".to_owned());
    }
    let answer = answer.trim();
    if let Ok(index) = answer.parse::<usize>()
        && index >= 1
        && index <= candidates.len()
    {
        return Ok(candidates[index - 1].clone());
    }
    if let Some(chosen) = candidates.iter().find(|candidate| *candidate == answer) {
        return Ok(chosen.clone());
    }
    Err(format!(
        "{answer:?} is not one of the boards listed, so nothing was written. \
         Name one with --probe <serial-number>."
    ))
}

/// The candidates as a numbered list.
fn list_of(candidates: &[String]) -> String {
    candidates
        .iter()
        .enumerate()
        .map(|(index, serial)| format!("  {}. {serial}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `lamella flash <artifact> --board <id>`: write bytes that are already an image.
///
/// **IT TAKES AN IMAGE, NEVER SOURCE.** Compiling a program and putting it on a board is `deploy`;
/// this writes bytes somebody else's toolchain may have produced. Keeping the two apart is the
/// whole reason the verb exists separately -- a tool with two words for one job teaches nobody
/// anything, and "flash a `.cs` file" is not a sentence about the hardware.
pub fn flash_command(args: &[String]) -> ExitCode {
    let spec = Spec {
        verb: "flash",
        usage: Some(USAGE),
        values: &[
            "--board",
            "--probe",
            "--volume",
            "--dfu",
            "--via",
            REGION,
            MSBUILD_REGIONS,
            crate::bootprot::RESTORE_USER_ROW,
        ],
        repeats: &[REGION],
        flags: &[
            crate::bootprot::CLEAR_BOOTPROT,
            crate::bootprot::DRY_RUN,
            REPLACE_BOOTLOADER,
        ],
        positional: Positional::One(POSITIONAL),
    };
    let parsed = match args::parse_or_halt(args, &spec) {
        Ok(parsed) => parsed,
        Err(halt) => return halt.code(),
    };
    if let Some(listing) = parsed.value(MSBUILD_REGIONS) {
        let regions: Vec<PathBuf> = parsed.values(REGION).map(PathBuf::from).collect();
        if regions.is_empty() || !parsed.positionals().is_empty() {
            eprintln!("lamella flash: {MSBUILD_REGIONS} lists the files of each region {REGION} names, and takes no image.");
            return ExitCode::FAILURE;
        }
        return match region_files_for_msbuild(&regions, parsed.value("--board"), Path::new(listing)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("lamella flash: {why}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(step) = user_row_step_beside_a_replace(
        parsed.flag(REPLACE_BOOTLOADER),
        parsed.flag(crate::bootprot::CLEAR_BOOTPROT),
        parsed.value(crate::bootprot::RESTORE_USER_ROW).is_some(),
    ) {
        eprintln!(
            "{}",
            args::refusal(
                "flash",
                &format!(
                    "{REPLACE_BOOTLOADER} says where an image is written, and {step} writes no image; \
                     run them as two commands"
                )
            )
        );
        return ExitCode::FAILURE;
    }
    if let Some(file) = parsed.value(crate::bootprot::RESTORE_USER_ROW) {
        return crate::bootprot::restore_user_row_command(&parsed, file);
    }
    if parsed.flag(crate::bootprot::CLEAR_BOOTPROT) {
        return crate::bootprot::clear_bootprot_command(&parsed);
    }
    if parsed.flag(crate::bootprot::DRY_RUN) {
        eprintln!(
            "{}",
            args::refusal(
                "flash",
                &format!(
                    "{} plans {} or {}, and an image write has no dry run",
                    crate::bootprot::DRY_RUN,
                    crate::bootprot::CLEAR_BOOTPROT,
                    crate::bootprot::RESTORE_USER_ROW
                )
            )
        );
        return ExitCode::FAILURE;
    }
    let regions: Vec<PathBuf> = parsed.values(REGION).map(PathBuf::from).collect();
    let path = match (parsed.positionals(), regions.is_empty()) {
        ([], false) => None,
        _ => match parsed.only_positional("flash", POSITIONAL) {
            Ok(path) => Some(Path::new(path).to_path_buf()),
            Err(refusal) => {
                eprintln!("{refusal}");
                return ExitCode::FAILURE;
            }
        },
    };
    let manifest = match path.as_deref().map(lamella_flash_routes::manifest::read).transpose() {
        Ok(manifest) => manifest.flatten(),
        Err(why) => {
            eprintln!(
                "lamella flash: {why}\n\n\
                 A sidecar that is present and cannot be read is a claim about this image that \
                 nobody can\ncheck, which is why it stops the write. Delete it to flash the bytes \
                 unchecked."
            );
            return ExitCode::FAILURE;
        }
    };
    let recorded = match path {
        Some(_) => None,
        None => match board_of_regions(&regions) {
            Ok(board) => board,
            Err(why) => {
                eprintln!("lamella flash: {why}");
                return ExitCode::FAILURE;
            }
        },
    };
    let board_id = match (parsed.value("--board"), manifest.as_ref(), recorded.as_deref()) {
        (Some(named), Some(manifest), _) => {
            if let Err(why) = lamella_flash_routes::manifest::check_board(manifest, named) {
                eprintln!("lamella flash: {why}");
                return ExitCode::FAILURE;
            }
            named
        }
        (Some(named), None, _) => named,
        (None, Some(manifest), _) => manifest.board.as_str(),
        (None, None, Some(board)) => board,
        (None, None, None) => {
            eprintln!("{}", args::refusal("flash", "--board is required: it says which chip is written"));
            return ExitCode::FAILURE;
        }
    };
    if let (Some(manifest), Some(path)) = (manifest.as_ref(), path.as_ref()) {
        let shipped = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("lamella flash: read {}: {error}", path.display());
                return ExitCode::FAILURE;
            }
        };
        let extension = lamella_flash_routes::artifact::classify_format(&path);
        if let Err(why) =
            lamella_flash_routes::manifest::check_identity(manifest, &shipped, extension.as_deref())
        {
            eprintln!("lamella flash: {why}");
            return ExitCode::FAILURE;
        }
        println!("{}", lamella_flash_routes::manifest::attestation(manifest));
    }
    let row = match programmer_for(board_id) {
        Ok(row) => row,
        Err(error) => {
            eprint!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let chosen = match route_for_request(
        row,
        parsed.value("--via"),
        parsed.value("--probe"),
        parsed.value("--volume"),
        parsed.value("--dfu"),
    ) {
        Ok(programmer) => programmer,
        Err(error) => {
            eprintln!("lamella flash: {error}");
            return ExitCode::FAILURE;
        }
    };

    match path.as_deref().map(lamella_flash_routes::artifact::classify) {
        None | Some(lamella_flash_routes::artifact::Kind::ChipImage) => {}
        Some(lamella_flash_routes::artifact::Kind::Source) => {
            let path = path.as_deref().unwrap_or_else(|| Path::new(""));
            eprintln!(
                "lamella flash: {} is source, and this verb writes bytes that are already an \
                 image.\n\n\
                 To compile it and put it on the board:\n\
                 \x20   lamella deploy {} --board {board_id}\n\n\
                 `flash` is for an image somebody has already built -- a published firmware, a \
                 release\nartifact, or the output of `lamella build --format`.",
                path.display(),
                path.display()
            );
            return ExitCode::FAILURE;
        }
        Some(lamella_flash_routes::artifact::Kind::WirePayload) => {
            let path = path.as_deref().unwrap_or_else(|| Path::new(""));
            eprintln!(
                "lamella flash: {} is loaded BY firmware rather than written to a chip -- it needs \
                 a board that\nis already running Lamella, not a probe.\n\n\
                 \x20   lamella deploy {} --device <device>\n\n\
                 `lamella devices` prints the target for each attached board.",
                path.display(),
                path.display()
            );
            return ExitCode::FAILURE;
        }
    }
    let choice = if parsed.flag(REPLACE_BOOTLOADER) {
        BootloaderChoice::Replace
    } else {
        BootloaderChoice::Keep
    };
    let placement = match placement_for(row, chosen, choice) {
        Ok(placement) => placement.stating(manifest.as_ref().and_then(|manifest| manifest.base)),
        Err(why) => {
            eprintln!("lamella flash: {why}");
            return ExitCode::FAILURE;
        }
    };
    let prepared = match path.as_deref().map(|path| prepare_image(path, row, chosen, &placement)).transpose() {
        Ok(prepared) => prepared,
        Err(why) => {
            eprintln!("lamella flash: {why}");
            return ExitCode::FAILURE;
        }
    };
    if let (Some(prepared), Some(path)) = (&prepared, &path) {
        println!("read {} from {}", prepared.read, path.display());
        if let Some(wrapped) = &prepared.wrapped {
            println!("{wrapped}");
        }
    }
    let read = match prepare_regions(&regions, row, chosen, &placement, prepared.as_ref()) {
        Ok(read) => read,
        Err(why) => {
            eprintln!("lamella flash: {why}");
            return ExitCode::FAILURE;
        }
    };
    for file in &read {
        for line in lamella_flash_routes::region::describe(file) {
            println!("{line}");
        }
    }
    let selector = match selector_for(
        chosen,
        parsed.value("--probe"),
        parsed.value("--volume"),
        parsed.value("--dfu"),
    ) {
        Ok(selector) => selector,
        Err(error) => {
            eprintln!("lamella flash: {error}");
            return ExitCode::FAILURE;
        }
    };
    match (prepared, read.is_empty()) {
        (Some(prepared), true) => {
            let window = prepared.window.as_ref().map(|half| (row.board, half));
            write_image_here("flash", chosen, row.board, &placement, &prepared.bytes, window, selector.as_deref())
        }
        (prepared, _) => {
            let spans: Vec<RegionSpan> = read.into_iter().map(|file| file.span).collect();
            let image = prepared.as_ref().map(|prepared| prepared.bytes.as_slice());
            let say = &mut |line: &str| println!("{line}");
            match write_with_regions(chosen, row.board, &placement, image, &spans, selector.as_deref(), say) {
                Ok(closing) => {
                    closing.regions.iter().chain(&closing.image).for_each(|line| println!("{line}"));
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("lamella flash: {error}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// The board the records of `regions` name, when they all name one: what a write of regions alone
/// takes for the board, as a write of an image takes its sidecar's.
///
/// # Errors
/// A record that cannot be read, and records that name different boards.
fn board_of_regions(regions: &[PathBuf]) -> Result<Option<String>, String> {
    let mut boards: Vec<String> = Vec::new();
    for region in regions {
        let sidecar = lamella_flash_routes::manifest::path_for(region);
        let text = std::fs::read_to_string(&sidecar).map_err(|error| {
            format!("{}: its record {} could not be read ({error}).", region.display(), sidecar.display())
        })?;
        let record = lamella_flash_routes::region::parse_record(&text).map_err(|why| format!("{}: {why}", sidecar.display()))?;
        if !boards.contains(&record.board) {
            boards.push(record.board);
        }
    }
    match boards.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        several => Err(format!(
            "the regions' records name different boards, {}; name the one to write with --board.",
            several.join(" and ")
        )),
    }
}

/// The files a publish carries for each of `regions` for `board`, or for the board their records name:
/// the region, its record and the notices its record names, each region checked as a write to the
/// board checks it, written to `listing` as an MSBuild project whose target `LamellaRegionFiles`
/// returns them. Nothing is opened.
///
/// # Errors
/// A board that cannot be settled or has no route that writes a region; every refusal of
/// [`lamella_flash_routes::region::read_region`]; two files of one name from two folders, which one
/// publish folder cannot hold; and a listing that cannot be written.
fn region_files_for_msbuild(regions: &[PathBuf], board: Option<&str>, listing: &Path) -> Result<(), String> {
    let board = match board {
        Some(board) => board.to_owned(),
        None => board_of_regions(regions)?.ok_or_else(|| String::from("--board is required: it says which board the regions are for."))?,
    };
    let row = programmer_for(&board).map_err(|error| error.trim_end().trim_start_matches("lamella flash: ").to_owned())?;
    let route = [Some(row.programmer), row.alternate]
        .into_iter()
        .flatten()
        .find(|route| route.writes_regions())
        .ok_or_else(|| format!("{board} is written through no route that writes a flash region."))?;
    let placement = placement_for(row, route, BootloaderChoice::Keep)?;
    let read = prepare_regions(regions, row, route, &placement, None)?;
    let mut files: Vec<PathBuf> = Vec::new();
    for read in read {
        let beside = [read.path.clone(), lamella_flash_routes::manifest::path_for(&read.path)];
        for path in beside.into_iter().chain(read.span.notices) {
            if files.contains(&path) {
                continue;
            }
            if let Some(other) = files.iter().find(|other| other.file_name() == path.file_name()) {
                return Err(format!(
                    "{} and {} share a name, and one publish folder holds one file of a name.",
                    other.display(),
                    path.display()
                ));
            }
            files.push(path);
        }
    }
    let mut text = String::from(
        "<Project>\n  <!-- Written by the lamella flash command: the files each flash region a publish carries needs. -->\n  \
         <Target Name=\"LamellaRegionFiles\" Returns=\"@(LamellaRegionFile)\">\n    <ItemGroup>\n",
    );
    for file in &files {
        text.push_str(&format!("      <LamellaRegionFile Include=\"{}\" />\n", crate::devices::attribute(&file.display().to_string())));
    }
    text.push_str("    </ItemGroup>\n  </Target>\n</Project>\n");
    crate::devices::write_whole(listing, &text).map_err(|error| format!("writing {}: {error}", listing.display()))
}

/// What a write of regions leaves to be said once it is done: each region's outcome, and the image's.
pub(crate) struct Closing {
    /// A line for each region: held, written or copied.
    pub(crate) regions: Vec<String>,
    /// The image's lines: which part answered, and whether the image was read back -- or, with no image,
    /// that the board was started again.
    pub(crate) image: Vec<String>,
}

/// Write `image`, when there is one, and `regions` through `programmer`, at the places `placement`
/// and the regions' records give, settling which physical board as [`write_image`] does. The route's
/// lines go to `say` as it writes; what became of each region and of the image is returned.
///
/// # Errors
/// Anything that stopped the write, worded for a reader.
pub(crate) fn write_with_regions(
    programmer: Programmer,
    board: &str,
    placement: &Placement,
    image: Option<&[u8]>,
    regions: &[RegionSpan],
    probe: Option<&str>,
    say: &mut dyn FnMut(&str),
) -> Result<Closing, String> {
    let probe = settle_probe(programmer, board, probe)?;
    let wrapped = image.and_then(|image| wrap_for_route(programmer, image));
    let image = match &wrapped {
        Some((bytes, line)) => {
            say(line);
            Some(&bytes[..])
        }
        None => image,
    };
    if let Some(line) = placement_line(placement) {
        say(&line);
    }
    if let Some(line) = route_line(programmer, image.is_some()) {
        say(&line);
    }
    let report = lamella_flash_routes::write_regions(
        programmer,
        board,
        placement,
        image,
        regions,
        probe.as_deref(),
        &lamella_flash_backend::Allow::Any,
        &mut *say,
    )?;
    let regions = report
        .regions
        .iter()
        .map(|(name, outcome)| lamella_flash_routes::region::outcome_line(name, outcome))
        .collect();
    Ok(Closing { regions, image: image_closing(programmer, &report) })
}

/// The line that names the route before a write of regions, or `None` for a write with no image
/// through the bootloader volume: that route's description is of an image copy, and its region
/// step says how it writes each region.
fn route_line(programmer: Programmer, has_image: bool) -> Option<String> {
    if !has_image && matches!(programmer, Programmer::Uf2Volume { .. }) {
        return None;
    }
    Some(format!("writing over {}...", programmer.description()))
}

/// What the closing says of the image `report` holds: the part's answer and how the write ended; or,
/// when the write had no image, the part's answer where the route asked it, and that the board was
/// started again.
fn image_closing(programmer: Programmer, report: &lamella_flash_routes::region::RegionsReport) -> Vec<String> {
    match &report.image {
        Some(written) => vec![
            format!("  the part answered {:#x} -- {}", written.identity.value, written.identity.what),
            completion_line(programmer, written),
        ],
        None => report
            .part
            .iter()
            .map(|part| format!("  the part answered {:#x} -- {}", part.value, part.what))
            .chain([String::from("The board was started again.")])
            .collect(),
    }
}

/// The user-row step asked for alongside `--replace-bootloader`, which the command refuses: the
/// option says where an image is written, and neither step writes one.
fn user_row_step_beside_a_replace(
    replace: bool,
    clear_bootprot: bool,
    restore_user_row: bool,
) -> Option<&'static str> {
    if !replace {
        return None;
    }
    if restore_user_row {
        return Some(crate::bootprot::RESTORE_USER_ROW);
    }
    clear_bootprot.then_some(crate::bootprot::CLEAR_BOOTPROT)
}

/// What a person is told before a write about the bootloader it keeps or replaces, or `None` on a
/// board whose facts state no bootloader. On an Espressif chip the write reads from the board's flash what it
/// keeps and what it replaces, and says so itself.
fn placement_line(placement: &Placement) -> Option<String> {
    match placement {
        Placement::Start { .. } | Placement::ByTheImage { .. } => None,
        Placement::Behind(bootloader) => Some(format!(
            "keeping the {} at {:#010x}-{:#010x}; the image is written behind it, from {:#010x}",
            bootloader.name,
            bootloader.base,
            bootloader.end() - 1,
            bootloader.end()
        )),
        Placement::Over(bootloader) => Some(format!(
            "replacing the {} at {:#010x}-{:#010x}. Until a bootloader is written back the board \
             has none:\nnothing uploads through it, an IDE over USB included, and no double-tap \
             reset enters it.\nThe way back is {REPLACE_BOOTLOADER} with the bootloader's own \
             file.",
            bootloader.name,
            bootloader.base,
            bootloader.end() - 1
        )),
    }
}

/// What to tell the reader about a completed write.
///
/// **IT IS NOT THE SAME SENTENCE ON BOTH ROUTES.** A probe write reads every word back and may
/// therefore report a verification; a bootloader-volume write cannot, so it says what the
/// bootloader checked and states plainly that nothing read the flash. Most boards this build can write
/// take the volume route, so a single shared sentence claiming verification would
/// be wrong more often than right -- and wrong in the direction that reassures, since a reader
/// checking whether their image landed would be told a check had passed that never ran.
///
/// **A WRITE THROUGH A SYSTEM BOOTLOADER'S DFU INTERFACE DOES NOT SEE ITS IMAGE START.** The
/// bootloader reads every byte back, so that write is verified, but leaving DFU mode ends with the
/// bootloader gone and nothing reporting whether its jump to the image ran. That route says the
/// start was asked for, and what to do when the board does not run the image.
///
/// **AN IMAGE THAT THE PART HELD BEFORE THE WRITE IS NOT SAID TO BE WRITTEN.** A route that reads the
/// flash before it writes finds it there and erases nothing, and the line says so.
///
/// **A WRITE THAT THE PART ITSELF CHECKED SAYS SO.** An Espressif chip's ROM reads back what it wrote and
/// answers a digest of it, which the write compares with the image's. That is a check of every byte, and the
/// line names what made it.
///
/// A pure function so the wording is testable without a board.
fn completion_line(programmer: Programmer, report: &lamella_flash_backend::Report) -> String {
    let bytes = report.bytes;
    let digest = |what: &str| format!("by the digest that {what} worked out of the flash");
    if report.held {
        let known = match report.verification {
            lamella_flash_backend::Verification::Digest(what) => digest(what),
            _ => String::from("as read back"),
        };
        return format!(
            "Nothing was written: the board already held these {bytes} B, {known}. The board is now running the \
             program."
        );
    }
    match report.verification {
        lamella_flash_backend::Verification::ReadBack => match programmer {
            Programmer::StDfu { .. } => format!(
                "Wrote and verified {bytes} B. Start was requested, but the bootloader does not report whether \
                 the program started. Reset the board if the program does not run."
            ),
            _ => format!("Wrote and verified {bytes} B. The board is now running the program."),
        },
        lamella_flash_backend::Verification::Digest(what) => {
            format!("Wrote and verified {bytes} B, {}. The board is now running the program.", digest(what))
        }
        lamella_flash_backend::Verification::NotPossible(_) => {
            format!("Wrote {bytes} B. The board is now running the program.\n{}", not_verified(programmer))
        }
        lamella_flash_backend::Verification::Skipped => {
            format!("Wrote {bytes} B. The board is now running the program.\n{SKIPPED}")
        }
    }
}

/// What to tell the reader about a completed write of two regions, the part's flash and the board's
/// external flash: each region in its own verification state, and a caveat for each region that
/// was not read back.
fn two_region_completion(report: &lamella_flash_backend::SetReport) -> String {
    use lamella_flash_backend::Verification;
    let (boot, window) = (report.boot.bytes, report.window.bytes);
    let checked = |region: &lamella_flash_backend::Report| {
        matches!(region.verification, Verification::ReadBack | Verification::Digest(_))
    };
    let mut text = if checked(&report.boot) && checked(&report.window) {
        format!("Wrote and verified {boot} B, plus {window} B of external flash.")
    } else {
        format!("Wrote {boot} B, plus {window} B of external flash.")
    };
    text.push_str(" The board is now running the program.");
    for (region, name) in [(&report.boot, "the part's flash"), (&report.window, "the external flash")] {
        match region.verification {
            Verification::ReadBack | Verification::Digest(_) => {}
            Verification::NotPossible(_) => {
                text.push_str(&format!("\nNot verified: this route cannot read {name} back."));
            }
            Verification::Skipped => {
                text.push_str(&format!("\nVerification of {name} skipped at your request; this route can read it back."));
            }
        }
    }
    text
}

/// What a route that cannot read the flash back says it checked instead.
fn not_verified(programmer: Programmer) -> &'static str {
    match programmer {
        Programmer::Uf2Volume { .. } => {
            "Not verified: this route cannot read the flash back. The bootloader accepted the UF2 file."
        }
        _ => "Not verified: this route cannot read the flash back.",
    }
}

/// What a write says when the read-back it could make was skipped.
const SKIPPED: &str = "Verification skipped at your request; this route can read the flash back.";

/// Write `image` through `programmer` at the address `placement` gives, settling which physical
/// board first, and say what happened, a line at a time, to the verb's own output.
///
/// Shared by `flash` and by `deploy --board`, so the probe ladder, the interactive rung and the
/// reporting are identical whether the bytes were compiled a moment ago or read off disk. The
/// board cannot tell the difference and neither should the output. `run` writes an image through
/// here as well, with its lines on standard error, where it keeps everything of its own.
///
/// # Errors
/// Anything that stopped the write, worded for a reader; the caller prints it in its own style.
pub(crate) fn write_image(
    programmer: Programmer,
    board: &str,
    placement: &Placement,
    image: &[u8],
    window: Option<(&str, &WindowHalf)>,
    probe: Option<&str>,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let probe = settle_probe(programmer, board, probe)?;
    if let Some((board, half)) = window {
        say(&format!("writing over {}, with the board's external flash...", programmer.description()));
        let report = write_set(
            programmer,
            board,
            placement,
            image,
            half,
            probe.as_deref(),
            &lamella_flash_backend::Allow::Any,
            &mut *say,
        )?;
        say(&format!("  the part answered {:#x} -- {}", report.boot.identity.value, report.boot.identity.what));
        say(&format!(
            "  the external flash answered {:06x} -- {}",
            report.window.identity.value, report.window.identity.what
        ));
        say(&two_region_completion(&report));
        return Ok(());
    }
    let wrapped = wrap_for_route(programmer, image);
    let image = match &wrapped {
        Some((bytes, line)) => {
            say(line);
            &bytes[..]
        }
        None => image,
    };
    if let Some(line) = placement_line(placement) {
        say(&line);
    }
    say(&format!("writing over {}...", programmer.description()));
    let report = write(programmer, placement, image, probe.as_deref(), &mut *say)?;
    say(&format!("  the part answered {:#x} -- {}", report.identity.value, report.identity.what));
    say(&completion_line(programmer, &report));
    if let Some(bootloader) = placement.kept() {
        let wait = match bootloader.reset_wait_ms {
            Some(ms) => format!(", after the {ms} ms it waits on a reset"),
            None => String::new(),
        };
        say(&format!("  the {} starts it{wait}", bootloader.name));
    }
    Ok(())
}

/// The probe, drive or bootloader a write through `programmer` to `board` goes through: `probe`, the one
/// the command line names, checked against the probes attached when the route writes over one, or the
/// board a person picks where several of its family could be the one ([`choose_board`]).
///
/// # Errors
/// A probe named that is not attached or not of the route's kind, and a pick that cannot be made.
fn settle_probe(programmer: Programmer, board: &str, probe: Option<&str>) -> Result<Option<String>, String> {
    let environment = std::env::var(lamella_probe::PROBE_SERIAL_ENV).ok();
    let named = probe_named(probe, environment.as_deref());
    if named.is_some() && programmer.writes_over_a_probe() {
        let attached = crate::devices::attached_probes_naming(named.map(lamella_probe_core::selection::serial_named))
            .map_err(|refusal| format!("{refusal}\n\nNothing was written."))?;
        named_probe_on_route(named, board, programmer, &attached).map_err(|refusal| {
            if probe.is_none() { crate::image_run::named_by_the_environment(refusal) } else { refusal }
        })?;
    }
    choose_board(programmer, probe)
}

/// The probe a write names: the option, or the environment, whose empty value names none, as in a run and
/// in a probe's own selector.
fn probe_named<'a>(option: Option<&'a str>, environment: Option<&'a str>) -> Option<&'a str> {
    option.or_else(|| environment.filter(|serial| !lamella_probe_core::selection::serial_named(serial).is_empty()))
}

/// Whether the probe the command line names, `named`, may write `board` through `programmer`: on a
/// route that writes over a probe, one of `attached` must have that USB serial number, given as
/// itself or as the probe's id, and be of the kind the route writes through. Every other route names
/// something else, which its own step checks.
///
/// # Errors
/// A serial no attached probe has, and a probe of another kind than the route writes through, each
/// saying that nothing was written.
fn named_probe_on_route(
    named: Option<&str>,
    board: &str,
    programmer: Programmer,
    attached: &[crate::devices::ProbeFound],
) -> Result<(), String> {
    let Some(named) = named.filter(|_| programmer.writes_over_a_probe()) else {
        return Ok(());
    };
    let serial = lamella_probe_core::selection::serial_named(named);
    crate::image_run::named_probe(serial, board, programmer, attached)
        .map(|_| ())
        .map_err(|refusal| format!("{refusal}\n\nNothing was written."))
}

/// [`write_image`] for `flash` and `deploy`, the `verb` run: its lines on standard output, and its
/// failure on standard error, in the verb's name.
fn write_image_here(
    verb: &str,
    programmer: Programmer,
    board: &str,
    placement: &Placement,
    image: &[u8],
    window: Option<(&str, &WindowHalf)>,
    probe: Option<&str>,
) -> ExitCode {
    match write_image(programmer, board, placement, image, window, probe, &mut |line| println!("{line}")) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lamella {verb}: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Compile `path` and write the result to `board_id`'s chip -- the route `deploy --board` takes.
///
/// **THE MECHANISM LIVES HERE AND THE VERB LIVES IN `deploy`**, because this file is about how
/// bytes reach a chip and that one is about taking a program to a board. Splitting them that way
/// is what lets `deploy` choose between this route and the wire without either route knowing the
/// other exists.
pub fn deploy_to_chip(
    path: &Path,
    board_id: &str,
    probe: Option<&str>,
    volume: Option<&str>,
    device: Option<&str>,
    via: Option<&str>,
    unsafe_code: bool,
    tier: Tier,
    libraries: &[Library],
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> ExitCode {
    let row = match programmer_for(board_id) {
        Ok(row) => row,
        Err(error) => {
            eprint!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let chosen = match route_for_request(row, via, probe, volume, device) {
        Ok(programmer) => programmer,
        Err(error) => {
            eprintln!("lamella deploy: {error}");
            return ExitCode::FAILURE;
        }
    };
    let project = if is_project(path) {
        match crate::project::Project::read_file(path, "deploy") {
            Ok(project) => Some(project),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        if let Some(what) = crate::deploy::uncompilable_source(path) {
            eprintln!("{}", crate::deploy::deploy_refusal(path, &what));
            return ExitCode::FAILURE;
        }
        None
    };
    let source = match (&project, crate::text::read_text(path)) {
        (Some(_), _) => String::new(),
        (None, Ok(source)) => source,
        (None, Err(error)) => {
            eprintln!("lamella deploy: read {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let Some(aot_target) = row.aot_target else {
        eprintln!(
            "{}",
            cannot_build_for(board_id, "deploy", &NoAotTarget::WritableButNotBuildable)
        );
        return ExitCode::FAILURE;
    };
    let built = match &project {
        Some(project) => build_project_image(project, board_id, aot_target, tier, "deploy", path, folders, kind),
        None => build_image(path, &source, board_id, aot_target, unsafe_code, tier, libraries, "deploy", folders, kind),
    };
    let image = match built {
        Ok(image) => image,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "built {} B for {board_id} ({}), ahead of time -- no firmware needed on the board",
        image.len(),
        aot_target
    );
    println!("  {}", tier.line());
    println!("  {}", build_kind_line(kind));
    let placement = match deploy_placement(row, chosen) {
        Ok(placement) => placement,
        Err(why) => {
            eprintln!("lamella deploy: {why}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(refusal) = image_fits("deploy", board_id, &image, &placement) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let selector = match selector_for(chosen, probe, volume, device) {
        Ok(selector) => selector,
        Err(error) => {
            eprintln!("lamella deploy: {error}");
            return ExitCode::FAILURE;
        }
    };
    write_image_here("deploy", chosen, board_id, &placement, &image, None, selector.as_deref())
}

/// Where `deploy --board` writes the image it compiled for `row`'s board through `route`.
///
/// It keeps a bootloader the board's product ships, as every write does unless asked otherwise,
/// and a compiled image is linked to run from where the route writes. So a board that keeps a
/// bootloader there is refused rather than written: behind the bootloader the image would not run,
/// and over it the bootloader would be gone without anybody asking.
///
/// # Errors
/// A board that keeps a bootloader where its route writes from, and a board whose facts do not
/// give a placement.
fn deploy_placement(row: &Programming, route: Programmer) -> Result<Placement, String> {
    let placement = placement_for(row, route, BootloaderChoice::Keep)?;
    if let Some(bootloader) = placement.kept() {
        let base = route.flash_base()?;
        return Err(format!(
            "{} keeps the {} at {:#010x}-{:#010x}, and this deploy links an image to run from \
             {:#010x},\nwhere the bootloader is. Nothing was written.",
            row.board,
            bootloader.name,
            bootloader.base,
            bootloader.end() - 1,
            base
        ));
    }
    Ok(placement)
}

/// The bare-metal image for `board_id`, and the address it belongs at -- what `build --format`
/// writes to a file and `deploy --board` writes to a chip.
///
/// **ONE FUNCTION, SO THE FILE AND THE CHIP GET THE SAME BYTES.** A `build` that produced anything
/// other than what `deploy` writes would make the two verbs disagree exactly where somebody is
/// least able to check -- an image handed to a colleague, or archived for a release.
///
/// **`build` IS THE ONLY VERB THAT REACHES HERE**, which is why the refusals below name it: the
/// `deploy` path holds its own copy of the same two steps. A second caller would have to pass its
/// own verb rather than inherit this one, or it would answer a reader about a verb they never typed.
///
/// # Errors
/// An unwritable board, or any compile or lowering failure, already worded for a reader.
pub fn image_for_board(
    path: &Path,
    source: &str,
    board_id: &str,
    unsafe_code: bool,
    tier: Tier,
    libraries: &[Library],
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<(Vec<u8>, u32), String> {
    let aot_target = target_to_build_for(board_id)?;
    let row = programmer_for(board_id)?;
    let base = declared_base(row)?;
    let image = if is_project(path) {
        let project = crate::project::Project::read_file(path, "build")?;
        build_project_image(&project, board_id, aot_target, tier, "build", path, folders, kind)?
    } else {
        build_image(path, source, board_id, aot_target, unsafe_code, tier, libraries, "build", folders, kind)?
    };
    refuse_unless_it_fits("build", board_id, &image)?;
    Ok((image, base))
}

/// Where `lamella build --format` declares `row`'s image to go: the address its route writes from.
///
/// # Errors
/// A route that cannot say where an image goes, in the route's own words.
fn declared_base(row: &Programming) -> Result<u32, String> {
    row.programmer.flash_base()
}

/// Refuse `image` for `board_id` when it is larger than the board's flash, naming both sizes --
/// asked of a build before its file is written, as `lamella flash` asks it of a file before any
/// write.
///
/// **THE SIZE IS THE BOARD'S, READ BY THE ONE RULE `flash` READS IT BY**, through the route the
/// board is written by when nothing chooses another, so a bootloader that route keeps is counted
/// against the image as it would be at the write.
///
/// # Errors
/// An image that does not fit, or a board with no route to place it by.
pub fn refuse_unless_it_fits(verb: &str, board_id: &str, image: &[u8]) -> Result<(), String> {
    let row = programmer_for(board_id)?;
    let placement = placement_for(row, row.programmer, BootloaderChoice::Keep)?;
    image_fits(verb, board_id, image, &placement)
}

/// The bytes of flash `board_id` has for an image, by the rule [`refuse_unless_it_fits`] judges a finished
/// one by, or `None` where nothing states them. The build of a class-library image is given this, so its
/// own refusal can say what takes the room.
#[cfg(feature = "class-library")]
fn flash_room(board_id: &str) -> Option<u32> {
    let row = programmer_for(board_id).ok()?;
    let placement = placement_for(row, row.programmer, BootloaderChoice::Keep).ok()?;
    lamella_flash_routes::image_room(board_id, &placement).ok()?
}

/// [`refuse_unless_it_fits`] for an image placed by `placement`, worded for `verb`.
fn image_fits(verb: &str, board_id: &str, image: &[u8], placement: &Placement) -> Result<(), String> {
    lamella_flash_routes::refuse_unless_it_fits(board_id, image, placement)
        .map_err(|why| format!("lamella {verb}: {why}\n\nNothing was written."))
}

/// The ahead-of-time target `build` compiles for `board_id`, or the refusal worded for `build`.
fn target_to_build_for(board_id: &str) -> Result<&'static str, String> {
    target_for(board_id, "build")
}

/// The ahead-of-time target `verb` compiles for `board_id`, or the refusal worded for `verb`.
fn target_for(board_id: &str, verb: &str) -> Result<&'static str, String> {
    aot_target_for(board_id).map_err(|reason| match &reason {
        NoAotTarget::UnknownBoard(error) => format!("lamella {verb}: {error}"),
        _ => cannot_build_for(board_id, verb, &reason),
    })
}

/// The class-library image for `board_id` as a linked ELF that also carries the program's debug
/// information, of a program a caller compiled for a debugger: what `dotnet publish` writes for a
/// `lamella1.0` project, from what MSBuild evaluated, as [`debug_elf_for_board`] writes it for a
/// file or a project file. `path` is the project, and `kind` the build its `Optimize` selects.
///
/// # Errors
/// As [`debug_elf_for_board`], worded for `verb`.
pub(crate) fn debug_elf_of(
    debuggable: &crate::program::Debuggable,
    board_id: &str,
    verb: &str,
    path: &Path,
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    let aot_target = target_for(board_id, verb)?;
    debug_elf_from(debuggable, board_id, aot_target, verb, path, folders, kind)
}

/// The class-library image for `board_id` as a linked ELF that also carries the program's debug
/// information -- what `build --class-library --format elf` writes.
///
/// **THE PROGRAM IS COMPILED FOR A DEBUGGER AND LINKED BY THE PIPELINE THE CLASS-LIBRARY IMAGE IS
/// LINKED BY**, so the debug information is placed by the link that placed the code. Only the
/// program is described; corlib, the libraries beside it and the runtime support archive are linked
/// as the image links them.
///
/// **`build` IS THE ONLY VERB THAT REACHES HERE**, as for [`image_for_board`], and the refusals
/// name it.
///
/// # Errors
/// As [`image_for_board`] on the class-library tier.
pub fn debug_elf_for_board(
    path: &Path,
    source: &str,
    board_id: &str,
    unsafe_code: bool,
    libraries: &[Library],
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    let aot_target = target_to_build_for(board_id)?;
    if is_project(path) {
        let project = crate::project::Project::read_file(path, "build")?;
        let libraries = project_libraries(&project, Tier::ClassLibrary, "build")?;
        let debuggable = crate::program::compile_project_for_debugging(
            &project,
            &libraries,
            Some(board_id),
            "build",
            folders,
        )?;
        debug_elf_from(&debuggable, board_id, aot_target, "build", path, folders, kind)
    } else {
        let debuggable = crate::program::compile_csharp_for_debugging(
            path,
            source,
            unsafe_code,
            libraries,
            Some(board_id),
            "build",
            folders,
        )?;
        debug_elf_from(&debuggable, board_id, aot_target, "build", path, folders, kind)
    }
}

/// Link a program compiled for a debugger into the class-library tier's ELF for `aot_target`, as a
/// `kind` build.
///
/// `path` is what the reader named, as for [`image_from_assembly`].
fn debug_elf_from(
    debuggable: &crate::program::Debuggable,
    board_id: &str,
    aot_target: &str,
    verb: &str,
    path: &Path,
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    require_entry_point(&debuggable.assembly, verb, path)?;
    class_library_build(board_id, aot_target, verb, folders, |archive| {
        linked_debug_build(
            &debuggable.assembly,
            &debuggable.pdb,
            &debuggable.corlib,
            &debuggable.libraries,
            archive,
            aot_target,
            board_id,
            kind,
        )
    })
}

/// The message for a board this tree can WRITE and cannot BUILD FOR.
///
/// **THE TWO VERBS DIVERGE HERE AND A READER HAS TO BE TOLD WHICH ONE THEY WANT.** `flash` takes an
/// image that already exists and does not care what built it; `deploy` compiles first, so a board
/// with no ahead-of-time target has nothing for it to compile TO. Saying "unsupported board" would
/// be false -- the board is in the table precisely because it can be written.
fn cannot_build_for(board_id: &str, verb: &str, reason: &NoAotTarget) -> String {
    let mut message = format!(
        "lamella {verb}: nothing here names an ahead-of-time target for {board_id}, so this
"
    );
    message.push_str("verb has nothing to compile the program into.

");
    match reason {
        NoAotTarget::WritableButNotBuildable => {
            message.push_str(&format!("    lamella flash <image> --board {board_id}

"));
            message.push_str("writes an image that already exists, which is the verb this board
");
            message.push_str("supports.

");
        }
        _ => {
            message.push_str("nothing states how to write this board either, so `lamella flash` is
");
            message.push_str("not a way around it.

");
        }
    }
    message.push_str("a board reaches this two ways, and they are a different wait: no code
");
    message.push_str("generator exists for its instruction set, or one exists and nobody has
");
    message.push_str(&format!("wired it to this board. this build generates {}.
", generators_in_this_build()));
    message
}

// AT LEAST ONE CODE GENERATOR, AND THE FLOOR IS STATED HERE RATHER THAN DISCOVERED.
//
// The generator features are additive, so nothing stops a build selecting none of them -- and a
// build with none can lower a program for no board in the catalog at all. `lamella-aot` compiles
// its build entry point only when some instruction set is selected, and this file calls that
// entry point unconditionally, so the configuration fails in ANOTHER crate's vocabulary: three
// "cannot find `build` in `lamella_aot`" against a gate the reader never wrote. One sentence
// about this crate's own features is a better answer than three about somebody else's.
#[cfg(not(any(feature = "aot-arm32", feature = "aot-riscv32")))]
compile_error!(
    "lamella-cli needs at least one code generator: build it with `aot-arm32`, with \
     `aot-riscv32`, or with the default feature set, which carries both. A build with neither \
     can generate code for no board this tool knows."
);

/// The instruction sets THIS BINARY can generate code for, as a phrase for a refusal to quote.
///
/// **A tool cannot report a capability it was not linked with, and it must not report one it was.**
/// The ahead-of-time backend selects its code generators by cargo feature, so what the project can
/// compile and what the program in front of a reader can compile are two different questions --
/// and the second is the one a refusal is answering. Deriving the list keeps them apart: a build
/// configured differently says something different, without anyone editing this sentence.
fn generators_in_this_build() -> String {
    let mut sets: Vec<&str> = Vec::new();
    if cfg!(feature = "aot-arm32") {
        sets.push("Cortex-M");
    }
    if cfg!(feature = "aot-riscv32") {
        sets.push("RISC-V");
    }
    match sets.as_slice() {
        // A match over a slice has to cover the empty case, and the guard above is what makes
        // this one unreachable: a binary with no generator does not link. Kept as the honest
        // answer to the question rather than an `unreachable!`, which would turn a build
        // configuration into a panic a reader meets at run time.
        [] => "no instruction set at all, which is a build configuration error".to_owned(),
        [only] => format!("code for {only}"),
        [first, rest @ ..] => format!("code for {first} and {}", rest.join(" and ")),
    }
}

/// Which ahead-of-time tier a build uses.
///
/// **THE CLASS LIBRARY UNLESS THE FLAT TIER IS ASKED FOR, AND NEVER INFERRED OR FALLEN BACK FROM.**
/// A C# program is written against the class library, so a build for a board links it by default,
/// as `csc` references the standard library unless it is told not to. The two tiers differ in what
/// a program may contain and in how much flash the result needs, so choosing between them on the
/// program's behalf would mean a build that quietly changes shape when an edit adds a call -- and an
/// image that fits one board and not the next. A build that cannot have its tier is told so; it is
/// not handed the other.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    /// The flat, linker-free path: nothing outside the program resolves, and the image needs
    /// nothing on the board. [`FLAT_FLAG`] asks for it.
    Flat,
    /// Linked against the class library and the runtime-support archive: the default.
    ClassLibrary,
}

/// The option that names the class-library tier, spelled once.
///
/// **.NET's OWN WORD FOR WHAT IT ADDS.** The tier is the default, so the option changes nothing, and
/// it is taken rather than refused: a command line that names the class library asks for what it
/// gets.
pub const CLASS_LIBRARY_FLAG: &str = "--class-library";

/// The option that asks for the flat tier, spelled once.
///
/// **THE WORD `csc` AND THE C LINKERS ALREADY USE FOR WHAT IT TAKES AWAY.** `csc -nostdlib` builds
/// without the standard library and a linker's `-nostdlib` links without it; the flat tier links the
/// program with nothing outside it, so it takes the name a reader of either toolchain knows.
pub const FLAT_FLAG: &str = "--nostdlib";

impl Tier {
    /// The tier a parsed command line uses: the class library, or the flat tier where
    /// [`FLAT_FLAG`] asks for it.
    ///
    /// **ONE MAPPING, READ BY EVERY VERB THAT TAKES THE OPTIONS.** `build` and `deploy` both offer
    /// them, and an option that meant one tier at one verb and the other at the next would be
    /// discovered as an image that does not match the command that produced it.
    ///
    /// # Errors
    /// Both options at once, which ask for different tiers.
    pub fn from_options(parsed: &crate::args::Options, verb: &str) -> Result<Self, String> {
        match (parsed.flag(CLASS_LIBRARY_FLAG), parsed.flag(FLAT_FLAG)) {
            (true, true) => Err(format!(
                "lamella {verb}: {CLASS_LIBRARY_FLAG} and {FLAT_FLAG} ask for different tiers, so \
                 give one.\n\n\
                 The class library is linked by default; {FLAT_FLAG} builds the program on the \
                 flat tier instead.\n\n\
                 Nothing was built."
            )),
            (false, true) => Ok(Self::Flat),
            _ => Ok(Self::ClassLibrary),
        }
    }

    /// The tier option typed on a command line, if any.
    ///
    /// For a route that links nothing, where either option would be taken and have no effect --
    /// the defect an option dropped in silence always is.
    #[must_use]
    pub fn typed(parsed: &crate::args::Options) -> Option<&'static str> {
        if parsed.flag(FLAT_FLAG) {
            Some(FLAT_FLAG)
        } else if parsed.flag(CLASS_LIBRARY_FLAG) {
            Some(CLASS_LIBRARY_FLAG)
        } else {
            None
        }
    }

    /// The one line every build states about itself.
    ///
    /// **STATED ALWAYS, NOT ONLY WHEN IT IS THE UNUSUAL ONE.** Which tier built an image decides
    /// what the program was allowed to contain and how large the result is, and a reader comparing
    /// two builds -- or reading a log of somebody else's -- cannot recover it from the byte count.
    /// A line that appears only in the non-default case is a line nobody learns to look for.
    #[must_use]
    pub fn line(self) -> &'static str {
        match self {
            Self::Flat => {
                "tier: flat -- linker-free, no class library, nothing needed on the board"
            }
            Self::ClassLibrary => {
                "tier: class library -- linked against corlib and the runtime support archive"
            }
        }
    }

    /// The tier as `build`'s `Tier:` line names it.
    #[must_use]
    pub fn summary(self) -> &'static str {
        match self {
            Self::Flat => "flat (linker-free; no class library)",
            Self::ClassLibrary => "class library (linked against corlib and the runtime support archive)",
        }
    }
}

/// The option that asks `build` and `deploy` for a Debug build of a chip's image, spelled once.
///
/// **A RELEASE BUILD WHERE IT IS ABSENT**, because an image built on the command line is built to be
/// written to a board: a Debug build keeps every value of every method in a stack slot of its own and
/// gives every statement an instruction, which is what a debugger needs and costs flash on a small
/// part. A project built by `dotnet` takes its kind from its own `Optimize` instead, as .NET's builds
/// do.
pub const DEBUG_FLAG: &str = "--debug";

/// The build a parsed command line asks for: a Debug build where [`DEBUG_FLAG`] is given, and a Release
/// build where it is not.
#[must_use]
pub fn build_kind(parsed: &crate::args::Options) -> lamella_aot::BuildKind {
    if parsed.flag(DEBUG_FLAG) { lamella_aot::BuildKind::Debug } else { lamella_aot::BuildKind::Release }
}

/// The line `deploy` states about the kind of build it wrote, under its tier's.
///
/// **STATED ALWAYS, AS THE TIER IS**: the two builds differ in size and in what a debugger can show,
/// and neither is recoverable from the byte count.
#[must_use]
pub fn build_kind_line(kind: lamella_aot::BuildKind) -> &'static str {
    match kind {
        lamella_aot::BuildKind::Debug => "build: Debug -- unoptimized, every local kept for a debugger",
        lamella_aot::BuildKind::Release => "build: Release -- optimized",
    }
}

/// The kind of build as `build`'s `Build:` line names it.
#[must_use]
pub fn build_kind_summary(kind: lamella_aot::BuildKind) -> &'static str {
    match kind {
        lamella_aot::BuildKind::Debug => "Debug (unoptimized; every local kept for a debugger)",
        lamella_aot::BuildKind::Release => "Release (optimized)",
    }
}

/// The refusal for [`DEBUG_FLAG`] on a route that builds no chip image, where it would be taken and have
/// no effect -- the defect an option dropped in silence always is.
pub fn debug_flag_where_nothing_is_built(verb: &str, route: &str, instead: &str, outcome: &str) -> String {
    format!(
        "lamella {verb}: {DEBUG_FLAG} asks for a Debug build of the image a chip runs, and this route \
         builds\nno such image.\n\n{route}\n\n{instead}\n\n{outcome}"
    )
}

/// A class library named on the command line, with the bytes it was read from.
///
/// **THE PATH TRAVELS WITH THE BYTES BECAUSE EVERY REFUSAL BELOW IT NAMES A FILE.** A library that
/// cannot be read, or that the link then rejects, is somebody's typo in a path -- and an error
/// holding only an assembly's internal name asks them to work out which of their `-r` arguments
/// produced it.
#[derive(Debug)]
pub struct Library {
    /// The path as it was typed, for a message that sends the reader back to their command line.
    path: PathBuf,
    /// What was read from it.
    bytes: Vec<u8>,
}

impl Library {
    /// The assembly's bytes, as the build entry point wants them.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The path as it was typed, for a refusal that sends the reader back to their command line.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The class libraries a build asks to link, **in the order they were declared**, or why not.
///
/// `named` are the paths a PROJECT FILE gave, in document order.
///
/// **THE ORDER IS SEMANTIC AND IS CARRIED THROUGH UNTOUCHED.** Precedence across the reference set
/// is first-declarer-wins, so sorting these, de-duplicating them or reading them out of a set would
/// silently change which definition of a name the program links against. That is a defect with no
/// symptom at build time: the image is produced, it is the wrong program, and nothing said so.
///
/// # Errors
/// A reference declared without the tier that can link it, or a file that cannot be read -- each
/// naming the path the project gave.
pub fn libraries_from(named: &[&str], tier: Tier, verb: &str) -> Result<Vec<Library>, String> {
    if named.is_empty() {
        return Ok(Vec::new());
    }
    if tier != Tier::ClassLibrary {
        return Err(reference_without_the_tier(verb, named));
    }
    read_libraries(named, verb)
}

/// The libraries `project`'s `<Reference>` elements name, read and in the order it declares them,
/// for firmware already on a board: it is sent a baked image that carries the ones the program
/// references, so no tier is chosen and none refuses them.
///
/// # Errors
/// A reference that cannot be read, naming the path the project gave.
#[cfg_attr(not(feature = "bake"), allow(dead_code))]
pub fn project_references(
    project: &crate::project::Project,
    verb: &str,
) -> Result<Vec<Library>, String> {
    let named: Vec<&str> = project
        .references
        .iter()
        .filter_map(|one| one.to_str())
        .collect();
    read_libraries(&named, verb)
}

/// Each of `named` read as a library, in the order given, or the first that cannot be read.
fn read_libraries(named: &[&str], verb: &str) -> Result<Vec<Library>, String> {
    named
        .iter()
        .map(|named| {
            let path = PathBuf::from(named);
            std::fs::read(&path)
                .map(|bytes| Library { path, bytes })
                .map_err(|error| {
                    format!(
                        "lamella {verb}: read the class library {named}: {error}\n\n\
                         A <Reference> names an assembly to link, by a path to a built \
                         `.dll`.\nNothing was built."
                    )
                })
        })
        .collect()
}

/// Why a reference cannot be honored on the flat tier.
///
/// **IGNORING IT IS THE ONE THING THIS MUST NOT DO.** The flat tier resolves no call outside the
/// program, so a library named at it can have no effect -- and an input accepted and then
/// discarded is this crate's oldest defect shape: a `--device` quietly ignored looks exactly like a
/// board that did not respond. The reader is told, and nothing is built.
fn reference_without_the_tier(verb: &str, named: &[&str]) -> String {
    let listed = named
        .iter()
        .map(|named| format!("    {named}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "lamella {verb}: this project declares a reference, and {FLAT_FLAG} builds on a tier \
         that links none.\n\n\
         Declared:\n{listed}\n\n\
         The flat tier is linker-free and resolves no call outside the program, so it cannot \
         link a class\nlibrary and these would have no effect. Drop {FLAT_FLAG} to link them, \
         or drop them to build the\nprogram on its own.\n\n\
         Nothing was built."
    )
}

/// Compile `source` and lower it ahead of time to a bare-metal image for `aot_target`, on `tier`.
///
/// **ON THE CLASS-LIBRARY TIER THE PROGRAM IS COMPILED AS A DEBUG BUILD IS**, so the image is the
/// one `build --format elf` describes; see [`compiles_as_debug_build`].
///
/// `verb` is the command the reader typed, so a refusal names the verb they ran rather than a
/// sibling that shares this path.
fn build_image(
    path: &Path,
    source: &str,
    board_id: &str,
    aot_target: &str,
    unsafe_code: bool,
    tier: Tier,
    libraries: &[Library],
    verb: &str,
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    let (assembly, corlib, link) = if compiles_as_debug_build(tier) {
        let compiled = crate::program::compile_csharp_for_debugging(
            path,
            source,
            unsafe_code,
            libraries,
            Some(board_id),
            verb,
            folders,
        )?;
        (compiled.assembly, compiled.corlib, compiled.libraries)
    } else {
        let (assembly, corlib) = crate::program::compile_csharp_assembly_with_corlib(
            path,
            source,
            unsafe_code,
            libraries,
            Some(board_id),
            verb,
            folders,
        )?;
        (assembly, corlib, Vec::new())
    };
    image_from_assembly(&assembly, &corlib, board_id, aot_target, tier, &link, verb, path, folders, kind)
}

/// Whether a program built on `tier` is compiled as a debug build is, even for an image that is
/// only written to a board.
///
/// **THE CLASS-LIBRARY TIER IS THE ONE WHOSE IMAGE A DEBUGGER IS GIVEN**, as the ELF
/// `build --format elf` writes, and that ELF is only true of the board if the board runs the same
/// bytes. A debug compile does not lower to the same bytes as a plain one: its IL differs -- a
/// method that returns a value gets a return slot -- and so does the assembly file, whose hash is
/// part of symbol names the link orders by. So every class-library image comes from the debug
/// compile, and the debug information is set aside where it is not written. The flat tier carries
/// no debug information into an image and is compiled without it.
fn compiles_as_debug_build(tier: Tier) -> bool {
    tier == Tier::ClassLibrary
}

/// The image for a PROJECT: every source it names compiled into one assembly, then lowered.
///
/// **THE SAME LOWERING A SINGLE FILE TAKES.** What a project changes is which sources compile and
/// what they bind against; what happens to the resulting assembly is not a property of how it was
/// described, and two paths to an image would be two places for a tier to be chosen.
///
/// # Errors
/// As the single-file path, plus anything wrong with the project itself.
fn build_project_image(
    project: &crate::project::Project,
    board_id: &str,
    aot_target: &str,
    tier: Tier,
    verb: &str,
    path: &Path,
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    let libraries = project_libraries(project, tier, verb)?;
    let (assembly, corlib, link) = if compiles_as_debug_build(tier) {
        let compiled = crate::program::compile_project_for_debugging(
            project,
            &libraries,
            Some(board_id),
            verb,
            folders,
        )?;
        (compiled.assembly, compiled.corlib, compiled.libraries)
    } else {
        let (assembly, corlib) =
            crate::program::compile_project_assembly(project, &libraries, Some(board_id), verb, folders)?;
        (assembly, corlib, Vec::new())
    };
    image_from_assembly(&assembly, &corlib, board_id, aot_target, tier, &link, verb, path, folders, kind)
}

/// The class libraries `project` references, read and in the order it declares them.
///
/// # Errors
/// As [`libraries_from`].
fn project_libraries(
    project: &crate::project::Project,
    tier: Tier,
    verb: &str,
) -> Result<Vec<Library>, String> {
    let named: Vec<&str> = project
        .references
        .iter()
        .filter_map(|one| one.to_str())
        .collect();
    libraries_from(&named, tier, verb)
}

/// Lower an assembly that is already compiled, on `tier`, as a `kind` build.
///
/// `path` is what the reader named -- a source file or a project -- so a refusal points at the
/// thing they typed rather than at whichever file inside it happened to be compiled first.
fn image_from_assembly(
    assembly: &[u8],
    corlib: &[u8],
    board_id: &str,
    aot_target: &str,
    tier: Tier,
    libraries: &[Vec<u8>],
    verb: &str,
    path: &Path,
    folders: &crate::folders::Folders,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    require_entry_point(assembly, verb, path)?;
    if tier == Tier::ClassLibrary {
        return class_library_build(board_id, aot_target, verb, folders, |archive| {
            linked_build(assembly, corlib, libraries, archive, aot_target, board_id, kind)
        });
    }
    lamella_aot::build::build(assembly, aot_target, kind).map_err(|error| flat_refusal(verb, aot_target, &error))
}

/// Refuse an assembly with no entry point, naming `path`, the thing the reader typed.
///
/// **THE ENTRY CONTRACT IS CHECKED BEFORE AN IMAGE IS BUILT.** The boot image's reset vector points
/// at the entry, so an assembly with no entry point would produce an image that boots into
/// whatever lowered first -- which looks exactly like a board that took the write and then
/// misbehaved.
fn require_entry_point(assembly: &[u8], verb: &str, path: &Path) -> Result<(), String> {
    if has_entry_point(assembly) {
        return Ok(());
    }
    Err(format!(
        "lamella {verb}: {} declares no static Main.\n\n\
         A flashed image IS the program: the chip resets straight into it, so it needs one \
         entry point.\nAdd `static void Main()` (or `static int Main()`) to a class in this \
         file, or write the program as\nstatements at the top of the file. A sample written as \
         a library -- a `Run()` that a harness\ncalls -- has to gain a Main before it can be \
         deployed on its own.",
        path.display()
    ))
}

/// Run `link` on the class-library tier for `aot_target` with the runtime support archive it
/// needs, or say why not.
///
/// **ONE COPY OF THE TIER'S REFUSALS, ITS ARCHIVE DISCOVERY AND ITS FAILURE WORDING**, shared by the
/// image a board is written with and the ELF a debugger is given, so the two builds cannot come to
/// disagree about when the tier is available or which archive they link.
///
/// **THE REFUSALS ARE ORDERED BY WHAT A READER CAN DO ABOUT THEM, MOST FUNDAMENTAL FIRST.** A
/// target the tier has no plan for is not fixed by finding an archive, and an archive is not worth
/// looking for in a binary that could not link it -- so sending somebody to hunt for a file when
/// the answer is neither would waste their afternoon.
fn class_library_build<T>(
    board_id: &str,
    aot_target: &str,
    verb: &str,
    folders: &crate::folders::Folders,
    link: impl FnOnce(&[u8]) -> Result<T, String>,
) -> Result<T, String> {
    if !links_class_library(aot_target) {
        return Err(class_library_refusal(verb, aot_target));
    }
    let (archive_path, archive) = crate::tiers::runtime_archive(board_id, aot_target, folders.runtime_support_dir())
        .map_err(|reason| format!("lamella {verb}: {reason}"))?;
    link(&archive).map_err(|error| {
        let head =
            wrapped(&format!("lamella {verb}: the class-library build failed: {error}"));
        format!(
            "{head}\n\nThe program and the class library were linked against {}.\n\
             Nothing was written.",
            archive_path.display()
        )
    })
}

/// The library set as the linked entry point takes it: bytes alone, **in declaration order**.
///
/// **NOTHING HERE SORTS OR DE-DUPLICATES.** The entry point searches these in the order given, so
/// precedence across a reference set is first-declarer-wins -- reordering them would change which
/// definition of a duplicated name the program binds, and it would do it with a successful build to
/// hide it. Which order a project wants is the project's to say, and [`Project::references`] already
/// keeps the order it was written in.
fn library_bytes(libraries: &[Vec<u8>]) -> Vec<&[u8]> {
    libraries.iter().map(Vec::as_slice).collect()
}

/// The linked build itself, present only where the tier was compiled in.
///
/// **TWO ARMS RATHER THAN A `cfg!` INSIDE ONE**, because the entry point does not EXIST without the
/// feature: a single body would not compile in a build that left the tier out, which is the
/// configuration the refusal above is written for.
///
/// `board_id` is the board the image is for, whose facts the build is given ([`board_facts`]).
#[cfg(feature = "class-library")]
fn linked_build(
    assembly: &[u8],
    corlib: &[u8],
    libraries: &[Vec<u8>],
    archive: &[u8],
    aot_target: &str,
    board_id: &str,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    lamella_aot::build::build_linked_cortex_m_with_board(
        assembly,
        corlib,
        &library_bytes(libraries),
        archive,
        aot_target,
        board_facts(board_id),
        kind,
    )
    .map_err(|error| format!("{error}"))
}

/// What the linked build is told of `board_id`: its bus table
/// ([`lamella_wire_host::boards::bus_table`]), laid into the image for `System.Device`'s factories to
/// find each bus in, and the flash it has for the image ([`flash_room`]). A board with no table lays
/// none, and every bus then reads as absent.
#[cfg(feature = "class-library")]
fn board_facts(board_id: &str) -> lamella_aot::build::BoardFacts<'static> {
    lamella_aot::build::BoardFacts {
        buses: lamella_wire_host::boards::bus_table(Some(board_id)),
        flash_room: flash_room(board_id),
    }
}

/// A refusal's first sentence, wrapped so a terminal does not choose the break for it.
///
/// **THE BACKEND'S OWN PROSE ARRIVES AS ONE LINE.** A `BuildError` renders as a sentence naming
/// what could not be built and where -- which is what a reader wants, and is routinely longer
/// than a terminal is wide. These messages list boards underneath that sentence, so a line the
/// terminal soft-wraps pushes the list out of alignment and the refusal reads as ragged output
/// rather than as an answer. Wrapping is the caller's job: only the caller knows its message is
/// a block rather than a line.
fn wrapped(text: &str) -> String {
    const WIDTH: usize = 96;
    let mut out = String::with_capacity(text.len() + text.len() / WIDTH + 1);
    for (index, paragraph) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut column = 0;
        for word in paragraph.split(' ') {
            let width = word.chars().count();
            if column > 0 && column + 1 + width > WIDTH {
                out.push('\n');
                column = 0;
            } else if column > 0 {
                out.push(' ');
                column += 1;
            }
            out.push_str(word);
            column += width;
        }
    }
    out
}

/// Unreachable in a build without the tier -- [`linked_tier_compiled_in`] refuses above it -- and
/// present so that this file compiles when the entry point does not exist.
#[cfg(not(feature = "class-library"))]
fn linked_build(
    _assembly: &[u8],
    _corlib: &[u8],
    _libraries: &[Vec<u8>],
    _archive: &[u8],
    _aot_target: &str,
    _board_id: &str,
    _kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    Err("the class-library tier is not compiled into this build".to_owned())
}

/// [`linked_build`] for a program compiled for a debugger, with `pdb` the Portable PDB it was
/// compiled with: the linked ELF carrying its debug information. Present only where the tier was
/// compiled in, for the same reason.
#[cfg(feature = "class-library")]
fn linked_debug_build(
    assembly: &[u8],
    pdb: &[u8],
    corlib: &[u8],
    libraries: &[Vec<u8>],
    archive: &[u8],
    aot_target: &str,
    board_id: &str,
    kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    let pdb = lamella_metadata::PortablePdb::read(pdb).map_err(|error| {
        format!("the debug information the compiler wrote does not read back: {error:?}")
    })?;
    lamella_aot::build::build_linked_cortex_m_debug_with_board(
        assembly,
        &pdb,
        corlib,
        &library_bytes(libraries),
        archive,
        aot_target,
        board_facts(board_id),
        kind,
    )
    .map_err(|error| format!("{error}"))
}

/// The managed heap the image `image` for `board_id` hands its collector, as the line `build` prints
/// under the image's, or `None` for an image that names none: a flat image, and one for a part whose
/// heap the backend does not read back. READ BACK FROM THE IMAGE, so the line says what the board
/// will use.
#[cfg(feature = "class-library")]
pub fn heap_line(board_id: &str, image: &[u8]) -> Option<String> {
    let heap = lamella_aot::build::linked_heap(image, aot_target_for(board_id).ok()?)?;
    Some(format!("managed heap at {:#010x}, {} B up to {:#010x}", heap.base, heap.bytes(), heap.end))
}

/// No heap to name in a build without the tier, as the [`linked_build`] beside it builds nothing.
#[cfg(not(feature = "class-library"))]
pub fn heap_line(_board_id: &str, _image: &[u8]) -> Option<String> {
    None
}

/// Unreachable in a build without the tier, as the [`linked_build`] beside it is.
#[cfg(not(feature = "class-library"))]
fn linked_debug_build(
    _assembly: &[u8],
    _pdb: &[u8],
    _corlib: &[u8],
    _libraries: &[Vec<u8>],
    _archive: &[u8],
    _aot_target: &str,
    _board_id: &str,
    _kind: lamella_aot::BuildKind,
) -> Result<Vec<u8>, String> {
    Err("the class-library tier is not compiled into this build".to_owned())
}

/// Whether this binary carries the class-library tier.
///
/// **ONE FUNCTION, SO TURNING THE TIER ON IS ONE EDIT.** It mirrors the `aot-arm32` and
/// `aot-riscv32` passthroughs, which exist because a cargo feature is not visible to `cfg` outside
/// the crate that declares it -- and a refusal that answers from a hand-written list is answering
/// from memory rather than from the build.
const fn linked_tier_compiled_in() -> bool {
    cfg!(feature = "class-library")
}

/// Whether this build links a program for `aot_target` with the class library: the tier is
/// compiled in, and it has a plan and an archive for that target.
fn links_class_library(aot_target: &str) -> bool {
    linked_tier_compiled_in() && crate::tiers::covers(aot_target)
}

/// Whether this build writes a native image for `board_id`: a program compiled ahead of time and
/// linked with the class library, as `dotnet publish` writes one for a `lamella1.0` project.
pub(crate) fn links_native_image(board_id: &str) -> bool {
    aot_target_for(board_id).is_ok_and(links_class_library)
}

/// [`links_native_image`], read from the board's programming row `row`.
pub(crate) fn row_links_native_image(row: &lamella_flash_routes::Programming) -> bool {
    row.aot_target.is_some_and(links_class_library)
}

/// Why the flat tier did not build this program, and -- where it applies -- which tier would.
///
/// **A LIMIT STATED WITH NO WAY OUT OF IT READS AS A LIMIT OF THE PROJECT.** This message said that
/// the flat tier resolves no call outside the program and stopped there, which is true and was read
/// by three separate parties as "C# on a board can do nothing". The other tier already existed. The
/// sentence naming it is the whole difference.
///
/// **THE WAY OUT IS OFFERED ONLY WHERE IT LEADS SOMEWHERE.** It is named for the one failure it
/// answers -- a call the flat tier cannot resolve -- and only for a target the linked tier has a
/// plan for. A flag suggested to somebody it would then refuse costs them a build to find out, and
/// teaches them the suggestion is not worth reading next time.
fn flat_refusal(verb: &str, aot_target: &str, error: &lamella_aot::build::BuildError) -> String {
    let head = wrapped(&format!(
        "lamella {verb}: the ahead-of-time build failed: {error}"
    ));
    let limits = format!(
        "{head}\n\n\
         This is the flat tier: it is linker-free and resolves no call outside the program, so \
         floating\npoint, allocation, and anything reaching the class library are unavailable in \
         it. A program that\nwrites device registers and loops is the shape it covers."
    );
    if !is_unresolvable_call(error) || !crate::tiers::covers(aot_target) {
        return limits;
    }
    format!(
        "{limits}\n\n\
         That is a limit of the tier and not of the board. Without {FLAT_FLAG} this program is \
         built against\nthe class library, which links it with corlib and the runtime support \
         archive."
    )
}

/// The `--board` values whose target the class-library tier has a plan for, as an indented list.
///
/// **BOARDS, BECAUSE A BOARD IS WHAT THE READER TYPED.** `--class-library` is refused against an
/// AOT target name, which is a fact about the chip and appears on no command line; answering a
/// person holding a micro:bit with the word `microbit` when they wrote `--board bbc-micro-bit-v1`
/// asks them to work out the mapping. Derived from the route table, so a board gaining the tier
/// appears here without this function being touched.
fn class_library_boards() -> String {
    let mut listed: Vec<&str> = lamella_flash_routes::PROGRAMMING
        .iter()
        .filter(|row| {
            row.aot_target
                .is_some_and(crate::tiers::covers)
        })
        .map(|row| row.board)
        .collect();
    listed.sort_unstable();
    if listed.is_empty() {
        return "    (none in this build)".to_owned();
    }
    listed
        .iter()
        .map(|board| format!("    {board}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `error` is the flat tier declining a call it cannot resolve -- the one failure the
/// class-library tier exists to answer.
///
#[cfg(feature = "aot-arm32")]
fn is_unresolvable_call(error: &lamella_aot::build::BuildError) -> bool {
    matches!(
        error,
        lamella_aot::build::BuildError::LowerArm(lamella_aot::arm32::LowerError::CallUnsupported)
    )
}

/// Without the Thumb generator there is no such variant to match: the linked tier is Cortex-M only,
/// so a build that cannot generate Thumb has nothing to offer here either way.
#[cfg(not(feature = "aot-arm32"))]
fn is_unresolvable_call(_error: &lamella_aot::build::BuildError) -> bool {
    false
}

/// Why the class-library tier cannot be built, naming what is missing rather than building
/// something else.
///
/// **IT NEVER FALLS BACK TO THE FLAT TIER.** The two tiers accept different programs and produce
/// images of very different sizes, so a silent downgrade would answer a request for the class
/// library with an image that has none -- and the discovery would be a call that refuses to lower,
/// or a board that does nothing, long after the build said it had succeeded.
fn class_library_refusal(verb: &str, aot_target: &str) -> String {
    if !crate::tiers::covers(aot_target) {
        return format!(
            "lamella {verb}: the class library has no image plan for {aot_target}.\n\n\
             The class-library tier lays out a part's RAM explicitly -- where the statics window \
             sits, where the\nheap starts and where it must stop -- so it covers a part only once \
             those addresses are stated.\n\n\
             Boards it covers:\n{}\n\n\
             {FLAT_FLAG} builds this target on the flat tier instead, whose limits are stated \
             when a program\nexceeds them.",
            class_library_boards()
        );
    }
    format!(
        "lamella {verb}: the class library is linked by default, and this build cannot supply \
         it.\n\n\
         The class-library tier links your program against corlib and the runtime support archive, \
         and this\nbinary was compiled without it.\n\n\
         Nothing was built. {FLAT_FLAG} asks for the flat tier, which accepts a narrower program \
         and\nproduces a different image, so it is not substituted without being asked for."
    )
}

/// Why the tier flag cannot be honored on a route that builds no image.
///
/// **AN OPTION ACCEPTED AND THEN DROPPED IS THIS CRATE'S OLDEST DEFECT SHAPE.** Its own parser says
/// so: a `--device` quietly ignored looks exactly like a board that did not respond. `flag` chooses
/// what a program is LINKED against, and two of the routes that take it link nothing -- so
/// somebody passing it there believes they chose a tier and did not.
///
/// **IT NAMES THE ROUTE THAT WORKS.** A refusal that only declines reproduces the defect one level
/// up: the reader still does not learn where the flag applies.
pub fn tier_flag_where_nothing_links(
    verb: &str,
    flag: &str,
    route: &str,
    instead: &str,
    outcome: &str,
) -> String {
    format!(
        "lamella {verb}: {flag} chooses what a program is LINKED against, and nothing is \
         linked\non this route.\n\n{route}\n\n{instead}\n\n{outcome}"
    )
}

/// Whether `path` names a project file rather than a source file.
///
/// **THE EXTENSION, BECAUSE THAT IS WHAT EVERY OTHER TOOL USES.** `dotnet build` decides the same
/// way, and a reader who renamed a project to something else has already left the convention every
/// editor and build server depends on.
pub fn is_project(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("csproj"))
}

/// Whether `assembly` has an entry point.
///
/// A guard on the ENTRY CONTRACT rather than a second copy of the backend's entry search: what is
/// being asked here is whether the file a person named can be a program at all, and the answer is
/// worth having before an image exists.
///
/// **THE ENTRY POINT IS THE METHOD THE CLI HEADER NAMES** (ECMA-335 II.25.3.3), which the compiler
/// chose: a `Main`, or -- for a program written as top-level statements -- the method they became,
/// which no source can name. Asked the backend's way: the header first, and a static method named
/// `Main` only for an assembly whose header names none.
fn has_entry_point(assembly: &[u8]) -> bool {
    let Ok(parsed) = lamella_metadata::Assembly::read(assembly) else {
        return false;
    };
    let token = parsed.image().entry_point_token();
    if token >> 24 == u32::from(lamella_metadata::tables::table::METHOD_DEF) && token & 0x00ff_ffff != 0
    {
        return true;
    }
    parsed.type_defs().any(|type_def| {
        type_def.methods().any(|method| method.is_static() && method.name() == Some("Main"))
    })
}

/// The option that writes an image over the bootloader a board's product ships in flash, rather
/// than behind it.
const REPLACE_BOOTLOADER: &str = "--replace-bootloader";

/// The option that names a flash region to write beside the image, or alone: a region file, whose
/// record is beside it. Given once for each region.
pub(crate) const REGION: &str = "--region";

/// The option the SDK's publish names a file with, for the files each region named with `--region`
/// needs beside it: no write, and no person's option.
const MSBUILD_REGIONS: &str = "--msbuild-regions";

const USAGE: &str = "\
Usage:
  lamella flash <image> [--board <board>] [--via probe|volume|serial-port]
  lamella flash [<image>] --region <file>... [--board <board>] [--via probe|volume|serial-port]

Write an already-built image file to a board.

Arguments:
  <image>  The image: a .hex, .bin, .s19 or .elf file, or a .uf2 for a board with a UF2 bootloader.
           Optional when --region names a region to write alone.

Options:
  --board <board>          The board ID, as `lamella boards` lists it. Optional when the image
                           has a sidecar, or a region written alone has a record, which names its
                           board.
  --via <route>            How the chip is written: probe, volume or serial-port. Default: the
                           board's own debugger if it has one, and otherwise its bootloader drive,
                           unless --probe names a probe.
  --probe <serial-number>  Write over this probe. Naming one takes the probe route. Without it,
                           the probe route takes LAMELLA_PROBE_SERIAL, then the only probe
                           attached.
  --volume <name>          Which bootloader drive, on the volume route. Default: the only one.
  --dfu <serial-number>    Which USB DFU bootloader, on a DFU route. Default: the only one.
  --region <file>          A flash region to write beside the image, or alone: a file a board
                           package carries for a fixed place in the board's flash, with its
                           record beside it. Give it once for each region.
  --replace-bootloader     Write the image over the bootloader a board's product ships in flash,
                           not behind it.

What happens:
  The image is written to the board's chip, and the board then runs it. This does not compile
  anything: `lamella build <file> --board <board> --format <format>` writes what this takes, and
  `lamella deploy` does both in one step. The board needs nothing on it first. The last line says
  how the write was checked. The exit code is 0 once the image is written, and 1 when the write is
  refused or fails.

Examples:
  lamella flash Program.uf2 --board raspberrypi-pico-2
  lamella flash Program.elf --board raspberrypi-pico-2 --via probe
  lamella flash Program.elf --board raspberrypi-pico-2 --probe <serial-number>

Details:
  A linked .elf is flattened by physical address, as `objcopy -O binary` does, so an image another
  toolchain produced needs no conversion step; for an Espressif chip it is laid out instead as the
  image the chip's ROM boots. For a bootloader-volume board, any image but a .uf2 is wrapped into
  one here. An image larger than the board's flash is refused before anything is opened.

  The volume route copies the image to the bootloader drive. It cannot read the flash back; it can
  only tell you whether the board rebooted, which is the bootloader's sign that it took the image.
  The probe route uses an external SWD probe and reads every byte back to check it. It takes .bin,
  .hex, .elf and .s19 images, and from a .uf2 the image its blocks for the board's chip family
  hold, laid out by address. A .uf2 for another chip, or with blocks missing, is refused before
  anything is opened. Naming the probe with --probe <serial-number> takes the probe route, and so
  does --via probe. LAMELLA_PROBE_SERIAL says which probe to open, and it does not choose the
  route.

  An Espressif board needs no probe. It is written through the USB connector that reaches the
  chip's own USB-Serial-JTAG controller. An ESP32-C6 or ESP32-S31 board is written over the chip's
  own JTAG, which reads every byte back, or with --via serial-port through the chip's ROM, over the
  controller's serial port. An ESP32-P4 board is written through the ROM. That route writes only
  the 64 KiB blocks of the flash that differ, and compares the MD5 that the ROM works out of the
  flash with the image's. --probe <serial-number> names the controller on either route, by its USB
  serial number, which is the chip's MAC address.

  On an Espressif board the image itself says where it goes. One that the chip's ROM starts, such
  as the firmware of Lamella's interpreter, goes to the place the ROM starts an image from, where it
  replaces the board's bootloader. A program that a bootloader starts, such as the .bin of an
  ESP-IDF project, goes into the partition that the board's own bootloader starts, and the
  bootloader, its partition table and every other partition stay as they are. The write reads from
  the board's flash which partition that is. It says what it keeps and what it replaces before it
  erases anything.

  When several probes, drives or bootloaders could be the one, the write is refused with every
  candidate named. A write to the wrong board succeeds and reports nothing, so it is never guessed.
  --volume and --dfu each belong to one route, and naming one for another route is refused, as is
  --probe with --via volume.

  A sidecar beside the image, <image>.manifest.json, names the board it was built for and the hash
  of its bytes. When one is there, --board is checked against it, and the image against its hash,
  before any probe is opened. A sidecar that cannot be read stops the write; delete it to write the
  image unchecked.

  A flash region, such as a radio's firmware, is written only where the board's facts give it a
  place. Its record, <file>.manifest.json, names the board, the place, the hash of the region's
  bytes and of each image inside it, and the license files that must be beside it, and all of that
  is checked before anything is opened. Each region is its own span, never joined to the image by
  fill, and a region the flash already holds is left as it is. Its first sector, its directory, is
  erased first and written last, so a write stopped part way leaves no directory. The probe route
  reads every region back. On the volume route the regions go through the board's bootloader over
  USB before the image is copied, and are read back too, which needs the board to be the only one
  waiting in BOOTSEL. When the bootloader cannot be reached that way, they go in the image's UF2
  instead, unverified, and the write says so. Through an Espressif chip's ROM they are checked by
  the ROM's MD5, and one that would cover a partition of the board's own table is refused.

  On a board whose product ships a bootloader in flash, such as an Arduino Zero, the image is
  written behind the bootloader, which stays and starts it. The write is refused when no
  bootloader is there, before anything is erased. --replace-bootloader writes at the start of flash
  instead, and the board then has no bootloader until one is written back with this option; none
  is included here. An image linked for the other layout is refused, naming the option it needs.

Advanced:
  lamella flash --board <board> --clear-bootprot [--dry-run] [--probe <serial-number>]
  lamella flash --board <board> --restore-user-row <file> [--dry-run] [--probe <serial-number>]

  --clear-bootprot writes no image. On a SAM D21 board, it clears the BOOTPROT field of the part's
  NVM user row, which a write at address 0 needs. It prints every field of the row as it is and as
  it will be, and saves the row to a file in the working directory, named for the part's serial
  number. It then erases the row, writes it back with only BOOTPROT changed, reads it back, and
  resets the part so the new value is in force.

  --restore-user-row <file> writes a saved row back, and takes only a file saved from the same part.
  A written row takes effect at the part's next reset, so put the row back before anything resets
  the board. A part that has already reset with an erased row can hold itself in brown-out reset,
  and these steps cannot reach a part held there.

  --dry-run prints the same table and writes nothing.
";

/// What `flash` calls the word it wants, in the one place both the error and the usage read it
/// from.
///
/// **THE ERROR AND THE USAGE ARE PRINTED TOGETHER, SO THEY MUST NAME THE SAME THING.**
/// `only_positional` builds the complaint from this noun and [`USAGE`] is printed directly beneath
/// it; taking both from here is what keeps the two sentences a reader sees from disagreeing.
const POSITIONAL: &str = "prebuilt image";

#[cfg(test)]
mod probe_named_tests {
    use super::probe_named;

    /// An empty `LAMELLA_PROBE_SERIAL` names no probe, here as in a run and in a probe's own selector.
    #[test]
    fn an_empty_variable_names_no_probe() {
        assert_eq!(probe_named(None, Some("")), None);
        assert_eq!(probe_named(None, Some("   ")), None);
        assert_eq!(probe_named(None, Some("probe:/raspberrypi-pico-2")), None);
        assert_eq!(probe_named(None, Some("ABC")), Some("ABC"));
        assert_eq!(probe_named(Some("DEF"), Some("ABC")), Some("DEF"), "the option wins");
    }
}

#[cfg(test)]
mod region_listing_tests {
    use super::region_files_for_msbuild;
    use std::path::{Path, PathBuf};

    /// A region of one sector for the Pico 2 W's radio corner, `at` bytes into its flash, in `folder`
    /// as `name`, whose record names `notice`, written beside it unless `licensed` is false.
    fn region_in(folder: &Path, name: &str, at: u32, notice: &str, licensed: bool) -> PathBuf {
        let digest = |bytes: &[u8]| -> String { lamella_pe::sha256::sha256(bytes).iter().map(|byte| format!("{byte:02x}")).collect() };
        let mut bytes = vec![0xFF; 0x1000];
        bytes[..4].copy_from_slice(b"LWFD");
        let path = folder.join(name);
        std::fs::write(&path, &bytes).expect("the region");
        let record = format!(
            "{{\"schema\":1,\"kind\":\"flash-region\",\"board\":\"raspberrypi-pico-2-w\",\"device\":\"flash\",\"base\":\"{at:#x}\",\
             \"bytes\":4096,\"sha256\":\"{}\",\"images\":[],\"notices\":[\"{notice}\"],\"producer\":\"RHU's packer\"}}",
            digest(&bytes)
        );
        std::fs::write(lamella_flash_routes::manifest::path_for(&path), record).expect("the record");
        if licensed {
            std::fs::write(folder.join(notice), "license").expect("the notice");
        }
        path
    }

    /// **A PUBLISH CARRIES EACH REGION WITH ITS RECORD AND ITS NOTICES**, the region checked for the
    /// board first: the listing names the three, escaped for MSBuild, its board taken from the record
    /// when none is named; a region whose notice is missing writes no listing; and two files of one name
    /// from two folders are refused.
    #[test]
    fn a_publish_lists_each_region_with_its_record_and_notices_once_the_region_is_checked() {
        let folder = std::env::temp_dir().join(format!("lamella-region-listing-{}%$@;", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("other")).expect("a scratch folder");
        let region = region_in(&folder, "wifi.region.bin", 0x3C_0000, "LICENSE.RP", true);
        let listing = folder.join("lamella.regions.proj");
        region_files_for_msbuild(std::slice::from_ref(&region), None, &listing).expect("listed");
        let text = std::fs::read_to_string(&listing).expect("the listing");
        let escaped = |path: &Path| crate::devices::attribute(&path.display().to_string());
        for path in [region.clone(), folder.join("wifi.region.bin.manifest.json"), folder.join("LICENSE.RP")] {
            assert!(text.contains(&format!("<LamellaRegionFile Include=\"{}\" />", escaped(&path))), "{path:?} in {text}");
        }
        assert!(text.contains("%25%24%40%3B"), "the folder's MSBuild characters are escaped: {text}");
        std::fs::remove_file(&listing).expect("removed");
        let unlicensed = region_in(&folder.join("other"), "bt.region.bin", 0x3C_1000, "LICENSE.BT", false);
        let refusal = region_files_for_msbuild(&[region.clone(), unlicensed], Some("raspberrypi-pico-2-w"), &listing).expect_err("unlicensed");
        assert!(refusal.contains("LICENSE.BT"), "{refusal}");
        assert!(!listing.exists(), "no listing written");
        let twin = region_in(&folder.join("other"), "twin.region.bin", 0x3C_1000, "LICENSE.RP", true);
        let refusal = region_files_for_msbuild(&[region, twin], None, &listing).expect_err("two LICENSE.RP");
        assert!(refusal.contains("share a name"), "{refusal}");
        let _ = std::fs::remove_dir_all(&folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_flash_routes::{PROGRAMMING, RP2_XIP_BASE, RP2350_UF2_FAMILY, cannot_write};

    /// **A PROBE THE COMMAND LINE NAMES MUST BE ATTACHED, AND ONE THAT CAN WRITE THE BOARD, ON EVERY
    /// ROUTE THAT WRITES OVER A PROBE**, so a serial nothing carries is refused by that serial, the
    /// same way whichever route the board takes -- three routes' own refusals dropped it -- and a
    /// probe of another kind than the debugger soldered to the board is said to be one. A probe named
    /// by its id is named, in either case, and a route that takes no probe is not this check's.
    #[test]
    fn a_probe_named_for_a_write_must_be_attached_and_able_to_write_the_board() {
        let probe = |serial: String, description: &str, usb: (u16, u16)| crate::devices::ProbeFound {
            serial: Some(serial),
            description: description.to_owned(),
            usb,
            ports: Vec::new(),
        };
        let routes: Vec<(&str, Programmer)> = PROGRAMMING
            .iter()
            .flat_map(|row| [Some(row.programmer), row.alternate].into_iter().flatten().map(|route| (row.board, route)))
            .collect();
        let mut bench = vec![probe("E6610000000000B2".to_owned(), "Debugprobe on Pico (CMSIS-DAP)", (0x2e8a, 0x000c))];
        for (index, (_, route)) in routes.iter().enumerate() {
            if let Some(usb) = route.usb_identity()
                && !bench.iter().any(|attached| attached.usb == usb)
            {
                bench.push(probe(format!("ONBOARD{index:08}"), "a debugger on its board", usb));
            }
        }
        let mut probe_routes = 0;
        for &(board, route) in &routes {
            if !route.writes_over_a_probe() {
                assert_eq!(named_probe_on_route(Some("D:\\"), board, route, &bench), Ok(()), "{board}: not a probe route");
                continue;
            }
            probe_routes += 1;
            let absent = named_probe_on_route(Some("NOSUCHPROBE0000"), board, route, &bench).expect_err("absent");
            assert!(absent.starts_with("no attached probe has the serial number NOSUCHPROBE0000.\nAttached:\n"), "{board}: {absent}");
            assert!(absent.ends_with("\n\nNothing was written."), "{board}: {absent}");
            let own = bench.iter().find(|attached| route.usb_identity().is_none_or(|usb| attached.usb == usb)).expect("one fits");
            let serial = own.serial.as_deref().expect("named");
            assert_eq!(named_probe_on_route(Some(serial), board, route, &bench), Ok(()), "{board}: {serial}");
            assert_eq!(
                named_probe_on_route(Some(&format!("PROBE:{}", serial.to_ascii_lowercase())), board, route, &bench),
                Ok(()),
                "{board}: named by its id, in either case"
            );
            assert_eq!(named_probe_on_route(None, board, route, &bench), Ok(()), "{board}: the route's own ladder");
            if route.usb_identity().is_some() {
                assert_eq!(
                    named_probe_on_route(Some("E6610000000000B2"), board, route, &bench),
                    Err(format!(
                        "E6610000000000B2 is Debugprobe on Pico (CMSIS-DAP), and {board} is written through {}.\n\n\
                         Nothing was written.",
                        route.description()
                    )),
                    "{board}: a probe of another kind"
                );
            }
        }
        assert!(probe_routes > 10, "every probe route was asked: {probe_routes}");
    }

    /// **THE TWO STRINGS ARE PRINTED TOGETHER, SO THEY MUST AGREE.** `eprintln!("{error}\n\n{USAGE}")`
    /// puts *give a prebuilt image* directly above the usage, and for as long as this verb compiled
    /// source and then stopped, the usage below it said `<file.cs>` and *Builds the program ahead of
    /// time*. Nothing could see it: the module header, `main.rs` and the error line were all right,
    /// and the one wrong string was the one a reader is shown at the moment they need it.
    ///
    /// Asserting the NOUN rather than the whole sentence is what makes this cheap enough to keep:
    /// the usage may be rewritten freely, and it may not stop naming the thing the verb asks for.
    /// **AND IT MUST NOT ASK FOR SOURCE.** The positive check above passes on a usage that says
    /// `<image>` and then goes on to describe compiling one. `flash` takes what `build` produced;
    /// `deploy` is the verb that compiles.
    /// **A BOARD WITH ITS OWN DEBUGGER IS NEVER AMBIGUOUS WITH AN EXTERNAL PROBE**, and this is
    /// the assertion that keeps it that way.
    ///
    /// A debugger soldered to a board cannot be wired to a different one, so naming the board has
    /// already named the debugger. Somebody who owns a micro:bit AND a Debug Probe must not be
    /// asked which to use -- the answer is the board's own, every time, without a prompt.
    ///
    /// The vendor/product filter is what delivers that: the external probe does not match it and
    /// is never a candidate. A future change that widened these routes to "any attached probe"
    /// would turn a bench with two pieces of hardware into a refusal, which is why the filter's
    /// PRESENCE is asserted rather than left as an implementation detail.
    /// **A DRIVE AND A PROBE ARE DIFFERENT QUESTIONS**, so a name is never quietly dropped: a
    /// probe named alone takes the probe route, and a name the chosen route cannot use is refused.
    /// A reader who typed `--probe` believed they had said which board.
    /// `--via probe` must be a deliberate act, never something a board falls into.
    ///
    /// **THE DEFAULT MATTERS MORE THAN THE OPTION.** Somebody opening a new Pico owns no probe, and
    /// a tool that reached for one by default would be unusable to them at exactly the moment they
    /// are deciding whether it works at all.
    /// A route a board does not have is refused BY NAME rather than silently ignored.
    ///
    /// Ignoring it would write the board over the volume while the reader believed a probe had
    /// been used -- and believed, therefore, that the image had been read back.
    /// An unknown `--via` value names both routes rather than restating the grammar.
    /// **THE PROBE ROUTE TAKES RAW BYTES AND THE VOLUME ROUTE TAKES A UF2**, so the artifact a verb
    /// demands has to follow the route rather than the board. Getting this backwards would write a
    /// UF2 CONTAINER into flash -- headers and all -- which boots into nothing.
    /// A UF2 must not be wrapped twice, and a flat image must be wrapped once.
    ///
    /// A report for wording tests, so the tests state the SITUATION and not the sentence.
    fn report(bytes: usize, verification: lamella_flash_backend::Verification)
        -> lamella_flash_backend::Report {
        lamella_flash_backend::Report {
            mechanism: "test",
            identity: lamella_flash_backend::PartIdentity { value: 0, what: "test" },
            base: 0,
            bytes,
            held: false,
            verification,
        }
    }

    /// **THE THREE OUTCOMES MUST READ DIFFERENTLY, AND ONE SHARED SENTENCE CANNOT CARRY THEM.** Most
    /// boards this build can write take the bootloader-volume route, where nothing reads anything
    /// back -- so a shared "wrote and verified" would be false more often than true, and false in
    /// the direction that reassures a reader checking whether their image landed.
    /// A read-back that really did happen must still be reported as one, or avoiding that claim
    /// would trade one false sentence for another.
    /// A skipped verification is a THIRD thing and must not read as either of the others.
    ///
    /// It is the state a reader is most likely to misread, because the write succeeded and the
    /// board is running: nothing about the outcome hints that a check the route CAN do was not done.
    /// **AN INVARIANT RATHER THAN A SECOND PREDICATE.** The wording tests are only as honest as the
    /// verification handed to them: `completion_line` takes its wording from the report's
    /// verification, and the volume mechanism declares its own impossibility by answering `None`
    /// to a read-back (asserted in `lamella-flash-routes`), which is what makes a "verified"
    /// sentence unreachable on that route rather than merely unwritten.
    ///
    /// **AN UNSTAMPED RP2350 IMAGE MUST BE REFUSED HERE, BECAUSE THE BOARD WILL NOT SAY ANYTHING.**
    /// The bootrom scans the first 4 KB for a PICOBIN block and, finding none, does not boot: no
    /// fault, no output, nothing to read back. A correct-but-unstamped image is indistinguishable
    /// from a blank chip and from a program that hung on its first instruction.
    /// **AND A STAMPED ONE MUST PASS, WHEREVER THE BLOCK SITS.** `lamella_aot` puts it at 0x40,
    /// right after the vector table; another toolchain may place it anywhere the bootrom looks, so
    /// a guard stricter than the bootrom would refuse images that boot. Both positions, because a
    /// fixed-offset check passes the first and fails the second.
    /// **THE GUARD IS FOR ONE PART AND MUST NOT REACH THE OTHERS.** A micro:bit image carries no
    /// PICOBIN block and never should; a guard that fired on every board would refuse every image
    /// this tool has ever written.
    /// An image shorter than the scan window is scanned as far as it goes rather than indexing off
    /// the end -- a trivial program builds to a few hundred bytes, well under the 4 KB window.
    /// **THE POSITIVE CONTROL, AND IT CROSSES THE CRATE BOUNDARY ON PURPOSE.** A guard that has
    /// only ever been seen to refuse is not a guard: this asserts that the image `lamella_aot`
    /// emits for an RP2350 passes it. The two sides state the same magic word independently -- the
    /// builder writes it, this reads it -- so a change to either that broke the pair would fail
    /// here rather than on a board that says nothing.
    /// **A CENSUS OVER THE TABLE, BECAUSE THE TABLE IS HAND-MAINTAINED AND IN THE WRONG PLACE.**
    /// Every board it names must exist in the catalog and must name a chip the backend knows. A
    /// typo in either column would otherwise surface as "cannot write that board" or as a build
    /// failure at a user's prompt, neither of which points at this file.

    /// **THE UF2 A BOARD GETS MUST NAME THAT BOARD'S CHIP FAMILY**, or its bootloader refuses it.
    /// Asserted against the table rather than a literal at the call site, because the family is a
    /// property of the part and the two Pico generations do not share one.
    /// Two boards must not claim one entry, and one board must not appear twice with different
    /// mechanisms -- the second would make which one runs depend on table order.
    /// **THE MESSAGE FOR AN UNWRITABLE BOARD IS THE PRODUCT HERE**, since most boards are in that
    /// case. It has to separate "nobody taught the tool" from "this cannot work", and leave the
    /// reader something that still works today.
    /// The coverage column `boards` prints has to agree with the table `flash` dispatches on.
    /// **WITH NO TERMINAL THERE IS NOBODY TO ASK, AND THE ANSWER MUST STILL BE A REFUSAL.** A test
    /// process has no terminal, which is what makes this assertable here -- and it is the case
    /// that matters, because a script, a build, or an agent driving this tool is the situation in
    /// which a silent fallback would write the wrong board.
    /// The numbered list a person reads has to be the list the answer indexes into.
    /// **AN EXPLICIT SERIAL MUST NOT REACH THE PROMPT.** The interactive rung sits below the
    /// refusal, which is below every rung that names a board -- so a named board is written
    /// without a question even on an ambiguous bench. Asserted without hardware: a serial nothing
    /// matches still comes back as itself, because the decision was already made.
    #[test]
    fn the_usage_names_the_same_thing_the_error_asks_for() {
        assert!(
            USAGE.contains(POSITIONAL) || USAGE.contains("<image>"),
            "the error says {POSITIONAL:?} and the usage printed beside it does not mention it:\n{USAGE}"
        );
    }

    #[test]
    fn the_usage_does_not_promise_to_compile() {
        assert!(!USAGE.contains("file.cs"), "flash takes an image, not source:\n{USAGE}");
        assert!(
            !USAGE.contains("Builds the program"),
            "that sentence describes `deploy`, not `flash`:\n{USAGE}"
        );
        assert!(USAGE.contains("does not compile"), "it has to say so outright:\n{USAGE}");
    }

    /// **A REGION ALONE THROUGH THE VOLUME COPIES NO IMAGE**, so the volume's line, which says it
    /// copies one, is not said; a write with an image says it, and the probe says its line either way.
    #[test]
    fn the_route_line_names_an_image_copy_only_when_there_is_an_image() {
        let volume = Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, base: RP2_XIP_BASE };
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        assert_eq!(route_line(volume, false), None);
        assert_eq!(
            route_line(volume, true).as_deref(),
            Some("writing over the board's bootloader volume, by copying the image...")
        );
        assert!(route_line(probe, false).is_some_and(|line| line.starts_with("writing over ")));
    }

    /// **AN IMAGE THE FLASH ALREADY HELD WAS NOT WRITTEN**, and the closing says so instead of
    /// "Wrote and verified"; a written image keeps the route's own line.
    #[test]
    fn an_image_the_flash_already_held_is_not_said_to_be_written() {
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        let image = report(2_097_152, lamella_flash_backend::Verification::ReadBack);
        let mut written = lamella_flash_routes::region::RegionsReport {
            image: Some(lamella_flash_backend::Report { held: true, ..image.clone() }),
            part: None,
            regions: Vec::new(),
        };
        assert_eq!(
            image_closing(probe, &written)[1],
            "Nothing was written: the board already held these 2097152 B, as read back. The board is now running the \
             program."
        );
        written.image = Some(image);
        assert_eq!(image_closing(probe, &written)[1], "Wrote and verified 2097152 B. The board is now running the program.");
        written.image = None;
        assert_eq!(image_closing(probe, &written), ["The board was started again."]);
    }

    /// **SO DOES THE CLOSING OF A WRITE WITH NO REGION**, through the probe or by any verb that writes an
    /// image: the same sentence, whichever way the image went.
    #[test]
    fn a_plain_image_the_flash_already_held_is_not_said_to_be_written() {
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        let held = lamella_flash_backend::Report {
            held: true,
            ..report(65_536, lamella_flash_backend::Verification::ReadBack)
        };
        assert_eq!(
            completion_line(probe, &held),
            "Nothing was written: the board already held these 65536 B, as read back. The board is now running the \
             program."
        );
    }

    /// **A REGION WRITTEN ALONE SAYS WHICH PART IT WROTE**, as an image's closing does, before it says
    /// the board was started again; a route that did not ask the part says only that.
    #[test]
    fn a_region_alone_says_which_part_it_wrote() {
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        let mut alone = lamella_flash_routes::region::RegionsReport {
            image: None,
            part: Some(lamella_flash_backend::PartIdentity { value: 0x5566_7788_1122_3344, what: "an RP2350" }),
            regions: Vec::new(),
        };
        assert_eq!(
            image_closing(probe, &alone),
            ["  the part answered 0x5566778811223344 -- an RP2350", "The board was started again."]
        );
        alone.part = None;
        assert_eq!(image_closing(probe, &alone), ["The board was started again."]);
    }

    #[test]
    fn a_write_that_could_not_be_checked_does_not_claim_it_was() {
        let volume = Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, base: RP2_XIP_BASE };
        let line = completion_line(
            volume,
            &report(4096, lamella_flash_backend::Verification::NotPossible("the bootloader")),
        );
        assert_eq!(
            line,
            "Wrote 4096 B. The board is now running the program.\n\
             Not verified: this route cannot read the flash back. The bootloader accepted the UF2 file.",
            "this route verifies nothing, says so, and credits the check that did run"
        );
    }

    /// **A WRITE THROUGH A CHIP's ROM SAYS THAT THE ROM's DIGEST OF THE FLASH VERIFIED IT**, and so does one that found
    /// the image there already: the ROM read every byte back from the flash to work the digest out.
    #[test]
    fn a_write_through_a_chips_rom_credits_the_roms_digest_of_the_flash() {
        let c6 = lamella_flash_routes::programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed");
        let rom = c6.alternate.expect("the C6 is written by its ROM too");
        assert!(matches!(rom, Programmer::EspRomSerial { .. }), "{rom:?}");
        let written = report(4096, lamella_flash_backend::Verification::Digest("the chip's ROM"));
        assert_eq!(
            completion_line(rom, &written),
            "Wrote and verified 4096 B, by the digest that the chip's ROM worked out of the flash. The board is now \
             running the program."
        );
        assert_eq!(
            completion_line(rom, &lamella_flash_backend::Report { held: true, ..written }),
            "Nothing was written: the board already held these 4096 B, by the digest that the chip's ROM worked out of \
             the flash. The board is now running the program."
        );
    }

    /// A write through a system bootloader's DFU interface is read back, and its start is only asked
    /// for: leaving DFU mode ends with the bootloader gone and nothing reporting the jump.
    #[test]
    fn a_dfu_write_says_the_start_was_asked_for_and_not_seen() {
        let dfu = Programmer::StDfu {
            family: lamella_flash_routes::StFamily::H7,
        };
        let line = completion_line(
            dfu,
            &report(2048, lamella_flash_backend::Verification::ReadBack),
        );
        assert_eq!(
            line,
            "Wrote and verified 2048 B. Start was requested, but the bootloader does not report whether the \
             program started. Reset the board if the program does not run.",
            "the bootloader read every byte back, and a leave does not show a start"
        );
    }

    #[test]
    fn a_write_that_was_checked_reports_it() {
        for probe in [Programmer::MicrobitV1Daplink, Programmer::MicrobitV2Daplink] {
            let line =
                completion_line(probe, &report(270, lamella_flash_backend::Verification::ReadBack));
            assert_eq!(line, "Wrote and verified 270 B. The board is now running the program.", "a probe write reads every word back");
        }
    }

    /// **A WRITE OF TWO REGIONS SAYS EACH REGION's OWN STATE**: verified only when both read back,
    /// and a caveat for the region that did not.
    #[test]
    fn a_two_region_write_reports_each_regions_verification() {
        let set = |window| lamella_flash_backend::SetReport {
            boot: report(4096, lamella_flash_backend::Verification::ReadBack),
            window: report(2048, window),
        };
        assert_eq!(
            two_region_completion(&set(lamella_flash_backend::Verification::ReadBack)),
            "Wrote and verified 4096 B, plus 2048 B of external flash. The board is now running the program."
        );
        assert_eq!(
            two_region_completion(&set(lamella_flash_backend::Verification::Skipped)),
            "Wrote 4096 B, plus 2048 B of external flash. The board is now running the program.\n\
             Verification of the external flash skipped at your request; this route can read it back."
        );
    }

    #[test]
    fn a_skipped_verification_reads_as_neither_of_the_other_two() {
        let line = completion_line(
            Programmer::MicrobitV2Daplink,
            &report(64, lamella_flash_backend::Verification::Skipped),
        );
        assert_eq!(
            line,
            "Wrote 64 B. The board is now running the program.\n\
             Verification skipped at your request; this route can read the flash back.",
            "nothing was verified, and the reader is told why, not that the route cannot read back"
        );
    }

    /// The refusal offers `lamella flash` only where flashing that board is possible.
    ///
    /// **A SUGGESTION THAT FAILS IS WORSE THAN NO SUGGESTION.** This one is false wherever nothing
    /// states how to write the board: the catalog carries it, and the verb being recommended
    /// refuses it too, so a reader spends a round trip finding that out.
    ///
    /// ONE BOARD, TWO REASONS, so the suggestion is the only thing that differs. Giving each state
    /// its own board id would leave the comparison confounded by the name in the text.
    #[test]
    fn a_refusal_offers_flashing_only_where_this_tree_can_flash_the_board() {
        let board = "st-nucleo-l053r8";
        let writable = cannot_build_for(board, "build", &NoAotTarget::WritableButNotBuildable);
        let neither = cannot_build_for(board, "build", &NoAotTarget::NeitherBuildableNorWritable);

        assert!(
            writable.contains("lamella flash <image>"),
            "a writable board is told the verb that works: {writable}"
        );
        assert!(
            !neither.contains("lamella flash <image>"),
            "a board nothing can write is NOT sent to flash: {neither}"
        );
        assert!(
            neither.contains("not a way around it"),
            "and is told why, rather than left with a gap: {neither}"
        );
        for message in [&writable, &neither] {
            assert!(
                message.starts_with("lamella build:"),
                "the verb is the one that was run: {message}"
            );
        }
    }

    #[test]
    fn the_cannot_build_message_renders_without_stray_columns() {
        let message =
            cannot_build_for("st-nucleo-l053r8", "deploy", &NoAotTarget::WritableButNotBuildable);
        crate::rendered::assert_renders_cleanly(&message, |line| {
            line.starts_with("    lamella ")
        });
        assert!(message.contains("st-nucleo-l053r8"), "{message}");
        assert!(message.contains("lamella flash"), "it names the verb that works:
{message}");
    }

    /// The reach of the flag is stated where somebody meets its edge, not only in the help.
    #[test]
    fn a_target_the_linked_tier_has_no_plan_for_is_refused_with_the_ones_it_does() {
        let error = class_library_refusal("build", "ch32v003");
        assert!(
            error.contains("ch32v003"),
            "it names the target asked for: {error}"
        );
        let boards = class_library_boards();
        assert!(
            boards.contains("micro-bit"),
            "the table names a micro:bit board: {boards}"
        );
        for board in boards.lines() {
            assert!(
                error.contains(board.trim()),
                "and the refusal lists it: {board}
{error}"
            );
        }
    }

    /// A command line parsed as `build` parses one, with both tier options known.
    fn tier_of(args: &[&str]) -> Result<Tier, String> {
        let spec = Spec {
            verb: "build",
            usage: None,
            values: &["--board", "--format"],
            repeats: &[],
            flags: &[CLASS_LIBRARY_FLAG, FLAT_FLAG],
            positional: Positional::Own,
        };
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let parsed = args::parse(&args, &spec).expect("the command line parses");
        Tier::from_options(&parsed, "build")
    }

    /// **THE CLASS LIBRARY IS WHAT A BUILD LINKS UNLESS THE FLAT TIER IS ASKED FOR.** A C# program
    /// is written against the class library, so a build for a board links it unless the program's
    /// author names the tier that leaves it out.
    #[test]
    fn the_class_library_is_the_default_and_the_flat_tier_is_asked_for() {
        assert_eq!(tier_of(&["P.cs"]), Ok(Tier::ClassLibrary), "nothing typed");
        assert_eq!(
            tier_of(&["P.cs", CLASS_LIBRARY_FLAG]),
            Ok(Tier::ClassLibrary),
            "the default, asked for by name, is still taken"
        );
        assert_eq!(tier_of(&["P.cs", FLAT_FLAG]), Ok(Tier::Flat));
        let both = tier_of(&["P.cs", CLASS_LIBRARY_FLAG, FLAT_FLAG])
            .expect_err("two tiers cannot both be built");
        assert!(
            both.contains(CLASS_LIBRARY_FLAG) && both.contains(FLAT_FLAG),
            "it names both: {both}"
        );
        crate::rendered::assert_renders_cleanly(&both, crate::rendered::four_space_sample);
    }

    /// **A BOARD THE CLASS LIBRARY HAS NO PLAN FOR IS REFUSED, NAMING THE OPTION THAT BUILDS IT
    /// FLAT.** With the class library the default, a board it does not cover would otherwise have
    /// no build at all, and the reader has to be told the one that remains.
    #[test]
    fn a_board_with_no_class_library_plan_names_the_option_that_builds_it_flat() {
        let refusal = class_library_refusal("build", "rp2040");
        assert!(
            refusal.starts_with("lamella build: the class library has no image plan for rp2040.\n"),
            "{refusal}"
        );
        assert!(
            refusal.contains("\n\nBoards it covers:\n"),
            "the heading two gates read the list under: {refusal}"
        );
        assert!(
            refusal.contains(&format!("{FLAT_FLAG} builds this target on the flat tier")),
            "it names the way to build the board: {refusal}"
        );
    }

    /// **AN IMAGE LARGER THAN ITS PART IS REFUSED, NAMING BOTH SIZES**, before anything is written.
    /// A 256 KB part was handed 271,320 B and 344,626 B images without a word, and found out only
    /// when nothing could load them.
    #[test]
    fn an_image_larger_than_the_part_is_refused_naming_both_sizes() {
        let refusal = refuse_unless_it_fits("build", "bbc-micro-bit-v1", &vec![0; 300_000])
            .expect_err("300,000 B is more than the micro:bit v1's 256 KB");
        assert!(refusal.starts_with("lamella build: "), "{refusal}");
        assert!(
            refusal.contains("this image is 300000 B") && refusal.contains("262144 B of flash"),
            "it names both sizes: {refusal}"
        );
        assert!(refusal.contains("Nothing was written."), "{refusal}");
        refuse_unless_it_fits("build", "bbc-micro-bit-v1", &vec![0; 262_144])
            .expect("an image exactly the part's size fits");
    }

    /// The build of a class-library image is told the flash its board has, by the rule that judges a
    /// finished image, so that its own refusal can say what takes the room.
    #[cfg(feature = "class-library")]
    #[test]
    fn a_class_library_build_is_told_the_flash_its_board_has() {
        assert_eq!(board_facts("bbc-micro-bit-v1").flash_room, Some(262_144), "the micro:bit v1's 256 KB");
        assert_eq!(flash_room("no-such-board"), None);
    }

    /// Every build states its tier, and the two never read the same.
    #[test]
    fn each_tier_states_itself_and_they_are_distinguishable() {
        let flat = Tier::Flat.line();
        let linked = Tier::ClassLibrary.line();
        assert_ne!(flat, linked);
        assert!(flat.contains("flat"), "{flat}");
        assert!(linked.contains("class library"), "{linked}");
    }

    #[test]
    fn the_refusal_names_the_missing_fact_and_what_still_works() {
        let text = cannot_write("raspberrypi-pico-2");
        assert!(text.contains("bbc-micro-bit-v1"), "it lists what CAN be written: {text}");
        assert!(text.contains("no board file states how a board is PROGRAMMED"), "and why the list is short");
        assert!(text.contains("lamella build"), "and what still works for that board");
        assert!(text.contains("raspberrypi-pico-2"), "and names the board asked for");
        assert!(
            !text.contains("this build"),
            "no build writes a board another refuses, so the refusal must not imply one does: {text}"
        );
    }

    #[test]
    fn the_coverage_column_agrees_with_the_table() {
        assert!(can_flash("bbc-micro-bit-v1"));
        assert!(can_flash("raspberrypi-pico-2"));
        assert!(can_flash("st-nucleo-f429zi"), "the F4 boards are written through their own ST-LINK");
        let unrouted = lamella_catalog::BOARDS
            .iter()
            .map(|(id, _)| *id)
            .find(|id| !lamella_flash_routes::PROGRAMMING.iter().any(|row| row.board == *id))
            .expect("some catalogued board has no programming row");
        assert!(!can_flash(unrouted), "{unrouted} has no row");
        assert!(!can_flash("no-such-board"));
    }

    #[test]
    fn ambiguous_hardware_with_no_terminal_refuses_and_names_the_candidates() {
        let candidates =
            vec!["SERIAL0000000002".to_owned(), "SERIAL0000000003".to_owned()];
        let error = ask(&candidates).expect_err("no terminal in a test process");
        assert!(error.contains("SERIAL0000000002"), "it names every candidate: {error}");
        assert!(error.contains("SERIAL0000000003"), "both of them: {error}");
        assert!(error.contains("--probe"), "and the way to choose: {error}");
        assert!(error.contains("succeeds and reports nothing"), "and why it will not guess");
    }

    #[test]
    fn the_candidate_list_is_numbered_from_one() {
        let text = list_of(&["AAA".to_owned(), "BBB".to_owned()]);
        assert!(text.contains("1. AAA"), "got {text}");
        assert!(text.contains("2. BBB"), "got {text}");
    }

    #[test]
    fn a_named_board_is_passed_through_without_asking() {
        let chosen = choose_board(Programmer::MicrobitV1Daplink, Some("A-SERIAL"))
            .expect("an explicit serial never consults the bench");
        assert_eq!(chosen.as_deref(), Some("A-SERIAL"));
    }

    /// **THE ORDER DECLARED IS THE ORDER LINKED, AND A REPEAT IS NOT A SLIP.** Precedence across
    /// the reference set is first-declarer-wins, so a reader that sorted these, or kept only the
    /// first, would change which definition of a name the program links against -- with no symptom
    /// at build time.
    #[test]
    fn references_keep_the_order_the_project_declared_them_in() {
        let error = libraries_from(&["A.dll", "B.dll", "C.dll"], Tier::Flat, "deploy")
            .expect_err("the flat tier links nothing");
        let a = error.find("A.dll").expect("A is listed");
        let b = error.find("B.dll").expect("B is listed");
        let c = error.find("C.dll").expect("C is listed");
        assert!(a < b && b < c, "in the order declared: {error}");
    }

    /// **A LIBRARY DECLARED AT THE FLAT TIER CANNOT TAKE EFFECT, SO IT IS REFUSED RATHER THAN
    /// DROPPED.** An input accepted and then discarded is this crate's oldest defect shape, and
    /// the refusal has to carry the way out -- which is the flag, not the removal of the library.
    #[test]
    fn a_reference_without_the_tier_is_refused_and_names_both() {
        let error = libraries_from(&["Gpio.dll"], Tier::Flat, "deploy")
            .expect_err("the flat tier links nothing");
        assert!(error.contains(FLAT_FLAG), "names the flag: {error}");
        assert!(error.contains("Gpio.dll"), "and the library: {error}");
        assert!(
            error.contains("Nothing was built"),
            "and says nothing happened: {error}"
        );
    }

    /// **A PATH THAT CANNOT BE READ NAMES ITSELF.** It came out of a project file the reader
    /// wrote, and an error carrying only an assembly's internal name asks them to work out which
    /// `<Reference>` produced it.
    #[test]
    fn an_unreadable_library_names_the_path_the_project_gave() {
        let error = libraries_from(
            &["no-such-directory/Absent.dll"],
            Tier::ClassLibrary,
            "deploy",
        )
        .expect_err("the file is not there");
        assert!(error.contains("Absent.dll"), "names the path: {error}");
        assert!(
            error.contains("<Reference>"),
            "and the element it came from: {error}"
        );
    }

    /// **A REFUSAL PRINTS AS PROSE, NOT AS ITS SOURCE'S INDENTATION.** A line break written into a
    /// literal as a raw newline carries the next source line's indentation into the output, so the
    /// continuation prints at the column of the code around it. No line may be indented further than
    /// the four columns a listed path takes, and no sentence may hold a run of spaces.
    #[test]
    fn the_reference_refusals_print_as_prose_without_source_columns() {
        let refusals = [
            reference_without_the_tier("build", &["Bsp.dll", "Gpio.dll"]),
            libraries_from(&["no/such/library.dll"], Tier::ClassLibrary, "build")
                .expect_err("there is no such file"),
        ];
        for refusal in &refusals {
            for line in refusal.lines() {
                let indent = line.len() - line.trim_start().len();
                assert!(indent <= 4, "a line indented {indent} columns:\n{refusal}");
                assert!(!line.trim().contains("   "), "a run of spaces inside a sentence:\n{refusal}");
            }
        }
    }

    /// **NO REFERENCES MEANS NO CHANGE**, which is what keeps every existing command line working.
    #[test]
    fn a_build_with_no_references_reads_back_empty() {
        assert!(libraries_from(&[], Tier::ClassLibrary, "deploy")
            .expect("nothing to read")
            .is_empty());
        assert!(libraries_from(&[], Tier::Flat, "deploy")
            .expect("and the flat tier is untouched")
            .is_empty());
    }

    /// **THE LIBRARY SET REACHES THE LINKED BUILD IN THE ORDER IT WAS DECLARED, AND WHOLE.**
    /// Precedence across a reference set is first-declarer-wins, so sorting or de-duplicating here
    /// would change which definition of a duplicated name the program binds -- with a successful
    /// build to hide it. A duplicated file name with different contents is the case that tells a
    /// de-duplicating mapping from a faithful one, so it is the case this uses.
    ///
    /// This replaces a test that pinned a refusal: until `build_linked_cortex_m_with_libraries`
    /// merged, a named library could not be linked and was refused by name rather than dropped.
    /// The capability exists now, so the refusal is gone and what needs holding is the hand-off.
    #[test]
    fn the_library_set_reaches_the_build_in_declaration_order() {
        let libraries = vec![vec![2u8], vec![1u8], vec![3u8]];
        assert_eq!(
            library_bytes(&libraries),
            vec![&[2u8][..], &[1u8][..], &[3u8][..]],
            "declaration order, nothing sorted and nothing dropped"
        );
    }

    /// `--replace-bootloader` is refused beside either user-row step, which writes no image for
    /// the option to place.
    #[test]
    fn replace_bootloader_is_refused_beside_either_user_row_step() {
        use crate::bootprot::{CLEAR_BOOTPROT, RESTORE_USER_ROW};
        assert_eq!(user_row_step_beside_a_replace(true, true, false), Some(CLEAR_BOOTPROT));
        assert_eq!(user_row_step_beside_a_replace(true, false, true), Some(RESTORE_USER_ROW));
        assert_eq!(user_row_step_beside_a_replace(true, false, false), None, "an image write");
        assert_eq!(
            user_row_step_beside_a_replace(false, true, true),
            None,
            "without the option, the two steps are for their own refusal to settle"
        );
    }

    /// Before a write, a kept bootloader is named with where the image goes, and a replaced one
    /// with what the board loses and the way back. A board with no bootloader is told nothing.
    #[test]
    fn a_write_says_what_it_does_with_the_bootloader() {
        let zero = programmer_for("arduino-zero").expect("the Zero is routed");
        let keep = placement_for(zero, zero.programmer, BootloaderChoice::Keep).expect("kept");
        let line = placement_line(&keep).expect("a line");
        assert!(
            line.contains("keeping the Arduino Zero Bootloader at 0x00000000-0x00001fff"),
            "{line}"
        );
        assert!(line.contains("from 0x00002000"), "{line}");
        let over = placement_for(zero, zero.programmer, BootloaderChoice::Replace).expect("over");
        let line = placement_line(&over).expect("a line");
        assert!(line.contains("replacing the Arduino Zero Bootloader"), "{line}");
        assert!(line.contains("an IDE over USB") && line.contains("double-tap"), "lost: {line}");
        assert!(
            line.contains("--replace-bootloader with the bootloader's own file"),
            "the way back: {line}"
        );
        let xpro = programmer_for("microchip-sam-d21-xplained-pro").expect("the XPro is routed");
        let start = placement_for(xpro, xpro.programmer, BootloaderChoice::Keep).expect("placed");
        assert_eq!(placement_line(&start), None);
    }

    /// **`lamella build --format` ASKS THE BOARD's ROUTE WHERE THE IMAGE GOES**, so a route whose
    /// chip's row does not say where its ROM boots an image from is refused in a reader's words. The row
    /// here is the ESP32-S31's without its boot group.
    #[test]
    fn a_build_for_a_route_whose_chip_does_not_say_where_its_rom_boots_is_refused() {
        const NO_BOOT: lamella_esp_chip::EspChip = lamella_esp_chip::EspChip { boot: None, ..lamella_esp_chip::ESP32_S31 };
        let c6 = lamella_flash_routes::programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed");
        let flash = c6.programmer.esp_flash().expect("the C6's flash");
        let row = Programming {
            board: "espressif-esp32-c6-devkitc-1",
            aot_target: None,
            programmer: Programmer::EspUsbJtag { chip: &NO_BOOT, flash },
            alternate: None,
        };
        assert_eq!(
            declared_base(&row),
            Err(String::from(
                "the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella cannot place an image for it"
            ))
        );
        let c6 = programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed");
        assert_eq!(declared_base(c6), Ok(0));
    }

    /// `deploy --board` links an image to run where its route writes, so a board that keeps its
    /// bootloader there is refused rather than written behind the bootloader or over it.
    #[test]
    fn deploy_refuses_a_board_that_keeps_its_bootloader() {
        let zero = programmer_for("arduino-zero").expect("the Zero is routed");
        let why = deploy_placement(zero, zero.programmer).expect_err("it keeps its bootloader");
        assert!(why.contains("Arduino Zero Bootloader"), "{why}");
        assert!(why.contains("Nothing was written"), "{why}");
        let xpro = programmer_for("microchip-sam-d21-xplained-pro").expect("the XPro is routed");
        assert_eq!(
            deploy_placement(xpro, xpro.programmer),
            Ok(Placement::Start { base: xpro.programmer.flash_base().unwrap() })
        );
    }

    /// The usage says a board's bootloader is kept by default, names the option that replaces it,
    /// and says that no bootloader is included.
    #[test]
    fn the_usage_says_a_bootloader_is_kept_unless_replaced() {
        let words = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains(REPLACE_BOOTLOADER), "{USAGE}");
        assert!(words.contains("written behind the bootloader"), "{USAGE}");
        assert!(words.contains("none is included here"), "{USAGE}");
    }

    /// `build` NAMES THE HEAP A micro:bit IMAGE's STARTUP SEEDS, read from the image, and names none
    /// for an image whose startup seeds no heap there. The image here is the v1's linked shape cut to
    /// what the reading looks at: its initial stack pointer, and the heap's base and end in the two
    /// words before the text.
    #[cfg(feature = "class-library")]
    #[test]
    fn build_names_the_heap_a_micro_bit_image_seeds() {
        let mut image = vec![0u8; 0x108];
        image[0..4].copy_from_slice(&0x2000_4000u32.to_le_bytes());
        image[0xF8..0xFC].copy_from_slice(&0x2000_06A0u32.to_le_bytes());
        image[0xFC..0x100].copy_from_slice(&0x2000_2000u32.to_le_bytes());
        assert_eq!(
            heap_line("bbc-micro-bit-v1", &image).as_deref(),
            Some("managed heap at 0x200006a0, 6496 B up to 0x20002000")
        );
        image[0xF8..0x100].fill(0);
        assert_eq!(heap_line("bbc-micro-bit-v1", &image), None, "a flat image seeds no heap");
    }
}

