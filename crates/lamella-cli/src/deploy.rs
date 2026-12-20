//! `lamella deploy`: take a program and put it on a board.

use crate::args::{self, Positional, Spec};
use lamella_wire::Capabilities;
use lamella_wire_host::on_device::{self, capitalized, describe_refusal, host_caps, the_board};
use lamella_wire_host::{AnyTransport, TransferAck, board_name, open_target};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// The option that stops the program a board's firmware stores, and erases it.
pub const ERASE_FLAG: &str = "--erase";

/// What a deploy over a `--device` does once the image is on the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterDeploy {
    /// Nothing: the image is stored and runs at the board's next reset (`--no-run`).
    Store,
    /// Start it and return (the default).
    Start,
}

/// The default serial baud for a Lamella Link carrier (USB-CDC ignores it; a real UART wants it).
const BAUD: u32 = 115_200;

/// How long to wait on each wire exchange. Generous: a deploy erases and writes flash on the far
/// side, which is slow in a way a timeout should not be racing.
const TIMEOUT: Duration = Duration::from_secs(20);

/// The options `deploy` takes, for the parser and for the tests that parse as it does.
const SPEC: Spec<'static> = Spec {
    verb: "deploy",
    usage: Some(USAGE),
    values: &[
        "--device",
        "--board",
        "--probe",
        "--volume",
        "--dfu",
        "--via",
        crate::folders::REF_DIR,
        crate::folders::RUNTIME_SUPPORT_DIR,
    ],
    repeats: &[],
    flags: &[
        "--no-run",
        "--unsafe",
        crate::flash::CLASS_LIBRARY_FLAG,
        crate::flash::FLAT_FLAG,
        crate::flash::DEBUG_FLAG,
        ERASE_FLAG,
    ],
    positional: Positional::One("source file"),
};

pub fn deploy_command(args: &[String]) -> ExitCode {
    let parsed = match args::parse_or_halt(args, &SPEC) {
        Ok(parsed) => parsed,
        Err(halt) => return halt.code(),
    };
    if parsed.flag(ERASE_FLAG) {
        return match erase_target(&parsed) {
            Ok(target) => erase_stored(target),
            Err(refusal) => {
                eprintln!("{refusal}");
                ExitCode::FAILURE
            }
        };
    }
    let after = if parsed.flag("--no-run") { AfterDeploy::Store } else { AfterDeploy::Start };
    let path = match parsed.only_positional("deploy", "source file") {
        Ok(path) => Path::new(path).to_path_buf(),
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    let kind = lamella_flash_routes::artifact::classify(&path);
    if kind == lamella_flash_routes::artifact::Kind::ChipImage {
        eprintln!(
            "lamella deploy: {} is an image for a CHIP, and this verb sends a program to firmware.\n\n\
             To write it to the chip:\n\
             \x20   lamella flash {} --board <board>",
            path.display(),
            path.display()
        );
        return ExitCode::FAILURE;
    }
    let destination = match destination(&parsed) {
        Ok(destination) => destination,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    if parsed.flag("--unsafe") && matches!(destination, Destination::Device(_)) {
        eprintln!(
            "{}",
            args::refusal(
                "deploy",
                "--unsafe is taken with --board alone; a program sent to a --device is compiled with unsafe code off"
            )
        );
        return ExitCode::FAILURE;
    }
    let folders = match crate::folders::Folders::from_options(&parsed, "deploy") {
        Ok(folders) => folders,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };

    let tier = match crate::flash::Tier::from_options(&parsed, "deploy") {
        Ok(tier) => tier,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(flag) = crate::flash::Tier::typed(&parsed)
        && parsed.value("--device").is_some()
    {
        eprintln!(
            "{}",
            crate::flash::tier_flag_where_nothing_links(
                "deploy",
                flag,
                "--device sends firmware that is already running an image baked with the corlib \
                 the program\nwas compiled against, and nothing is linked on the way.",
                "Use --board <board> to compile and write the chip, which is the route that links.",
                "Nothing was sent.",
            )
        );
        return ExitCode::FAILURE;
    }
    if parsed.flag(crate::flash::DEBUG_FLAG) && parsed.value("--device").is_some() {
        eprintln!(
            "{}",
            crate::flash::debug_flag_where_nothing_is_built(
                "deploy",
                "--device sends firmware that is already running an image baked with the corlib \
                 the program\nwas compiled against.",
                "Use --board <board> to build the chip's image and write it.",
                "Nothing was sent.",
            )
        );
        return ExitCode::FAILURE;
    }
    let libraries: Vec<crate::flash::Library> = Vec::new();

    match destination {
        Destination::Board(_) if kind == lamella_flash_routes::artifact::Kind::WirePayload => {
            eprintln!(
                "lamella deploy: {} is loaded by firmware already on the board, so it needs a \
                 --device rather\nthan a --board. Writing it to a bare chip would leave the board \
                 resetting into a file format.\n\n\
                 \x20   lamella deploy {} --device <device>",
                path.display(),
                path.display()
            );
            ExitCode::FAILURE
        }
        Destination::Board(board_id) => {
            if let Err(error) = crate::project::board_for_build("deploy", &path, Some(board_id)) {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
            crate::flash::deploy_to_chip(
                &path,
                board_id,
                parsed.value("--probe"),
                parsed.value("--volume"),
                parsed.value("--dfu"),
                parsed.value("--via"),
                parsed.flag("--unsafe"),
                tier,
                &libraries,
                &folders,
                crate::flash::build_kind(&parsed),
            )
        }
        Destination::Device(target) if crate::bundle_on_device::language_of(&path).is_some() => {
            crate::bundle_on_device::deploy(&path, target, after)
        }
        Destination::Device(target) if kind == lamella_flash_routes::artifact::Kind::WirePayload => {
            send_payload(&path, target, after)
        }
        Destination::Device(target) => to_running_firmware(&path, target, after, &folders),
    }
}

/// Where a deploy's command line sends the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination<'a> {
    /// A board model, by its id: the chip is written over a probe or a volume.
    Board(&'a str),
    /// A live connection to the firmware on a board.
    Device(&'a str),
}

/// The one destination `parsed` names, or the refusal of its command line.
///
/// # Errors
/// Both destinations or neither, and a board this build does not know.
fn destination<'a>(parsed: &'a args::Options) -> Result<Destination<'a>, String> {
    match (parsed.value("--board"), parsed.value("--device")) {
        (Some(_), Some(_)) => {
            Err(args::refusal("deploy", "--board and --device name different destinations, so give one"))
        }
        (None, None) => Err(args::refusal("deploy", "name where it goes")),
        (Some(board), None) => args::known_board("deploy", board).map(Destination::Board),
        (None, Some(device)) => Ok(Destination::Device(device)),
    }
}

/// The `--device` an erase is for, or why the command line cannot be one.
///
/// **AN ERASE TAKES A CONNECTION AND NOTHING ELSE.** Every other option this verb has either
/// names something to send or says how to send it, and an erase sends nothing -- so an option
/// given beside it is refused rather than ignored, because an option dropped without a word reads
/// as one that was honored.
///
/// # Errors
/// A program named, an option an erase has no use for, or no `--device`.
fn erase_target(parsed: &args::Options) -> Result<&str, String> {
    if let Some(program) = parsed.positionals().first() {
        return Err(args::refusal(
            "deploy",
            &format!(
                "{ERASE_FLAG} takes no program: it erases the one the board stores, and deploying \
                 {program} replaces it"
            ),
        ));
    }
    if parsed.value("--board").is_some() {
        return Err(args::refusal(
            "deploy",
            &format!("{ERASE_FLAG} asks a board's firmware to erase its program, so it takes a --device, not a --board"),
        ));
    }
    let unused: Vec<&str> = ["--probe", "--volume", "--dfu", "--via"]
        .into_iter()
        .filter(|name| parsed.value(name).is_some())
        .chain(
            [
                "--no-run",
                "--unsafe",
                crate::flash::CLASS_LIBRARY_FLAG,
                crate::flash::FLAT_FLAG,
                crate::flash::DEBUG_FLAG,
            ]
            .into_iter()
            .filter(|name| parsed.flag(name)),
        )
        .collect();
    if !unused.is_empty() {
        return Err(args::refusal(
            "deploy",
            &format!(
                "{ERASE_FLAG} sends nothing, so it takes only --device, and {} would have no effect",
                unused.join(" and ")
            ),
        ));
    }
    parsed.value("--device").ok_or_else(|| args::refusal("deploy", "name the board to erase with --device"))
}

#[cfg(test)]
mod source_refusal_tests {
    use super::{Uncompilable, deploy_refusal, uncompilable_source};
    use std::path::Path;

    /// Three routes across two verbs compile C# ahead of time, and the rule lived in two of them:
    /// `deploy --board` read a `.py`, handed it to the C# compiler and printed thirty Roslyn
    /// diagnostics naming a language the author never used. One predicate, every caller.
    #[test]
    fn every_route_that_compiles_ahead_of_time_agrees_on_what_it_cannot_take() {
        assert_eq!(uncompilable_source(Path::new("Blink.cs")), None, "C# is what they compile");
        assert_eq!(uncompilable_source(Path::new("app.py")), Some(Uncompilable::Python));
        assert_eq!(uncompilable_source(Path::new("notes.txt")), Some(Uncompilable::Other));
        // ASCII case folding gives these extensions the same classification as their lowercase forms.
        assert_eq!(uncompilable_source(Path::new("Blink.CS")), None, "C# whatever the case");
        assert_eq!(uncompilable_source(Path::new("MAIN.PY")), Some(Uncompilable::Python), "Python whatever the case");
    }

    /// The predicate is shared and the SENTENCE is not: a finished message shared between verbs
    /// would put this verb's wording -- "`--board` builds one ahead of time" -- under `lamella run:`,
    /// which has no `--board` and runs a Python program on this computer or with `--device`. This
    /// holds deploy's half to deploy's meaning.
    #[test]
    fn the_deploy_refusal_speaks_for_deploys_own_routes_only() {
        let python = deploy_refusal(Path::new("app.py"), &Uncompilable::Python);
        assert!(python.starts_with("lamella deploy: "), "its own verb: {python}");
        assert!(
            python.contains("BUNDLE") && python.contains("lamella deploy app.py --device <device>"),
            "and the route that takes it: {python}"
        );
        let other = deploy_refusal(Path::new("notes.txt"), &Uncompilable::Other);
        assert!(other.contains("not a C#, Python or JavaScript file"), "and says so plainly: {other}");
    }

    /// A JavaScript program given to `deploy --board` is sent to the route that takes it, as a Python
    /// one is, and is not called a file this verb does not deploy.
    #[test]
    fn a_javascript_program_on_the_board_route_is_sent_to_the_device_route() {
        let what = uncompilable_source(Path::new("app.js")).expect("not C#");
        let javascript = deploy_refusal(Path::new("app.js"), &what);
        assert!(javascript.contains("lamella deploy app.js --device <device>"), "{javascript}");
        let other = deploy_refusal(Path::new("notes.txt"), &Uncompilable::Other);
        assert!(other.contains("a .py or .js program"), "{other}");
    }
}

const USAGE: &str = "\
Usage:
  lamella deploy <file> (--device <device> | --board <board>)
  lamella deploy --erase --device <device>

Build a program and put it on a board.

Arguments:
  <file>  The program: a .cs file or a .csproj project, or, with --device, a .py or .js file, or a
          .lmli image or .lpyc bundle that `lamella build` wrote.

Options:
  --device <device>               The board's resident interpreter firmware, at a run target ID
                                  that `lamella devices` prints. Only the program is written.
  --board <board>                 The board's chip, by board ID. The AOT image written there
                                  replaces everything on the chip.
  --no-run                        With --device: store the program without starting it.
  --erase                         With --device alone: stop and erase the stored program.
  --via probe|volume              With --board: how the chip is written. Default: the route the
                                  board takes without extra hardware, or the probe --probe names.
  --probe <serial-number>         With --board: write over this probe. Needed when several are
                                  attached and LAMELLA_PROBE_SERIAL names none.
  --volume <name>                 With --board: which bootloader drive, when several are attached.
  --dfu <serial-number>           With --board: which USB DFU bootloader, when several are attached.
  --nostdlib                      With --board: build the flat tier, the program alone.
  --debug                         With --board: build a Debug image, for a debugger. Default: a
                                  Release image.
  --unsafe                        With --board: allow C# unsafe code.
  --ref-dir <folder>              The class library's folder. Default: LAMELLA_REF_DIR.
  --runtime-support-dir <folder>  With --board: the runtime support archives' folder. Default:
                                  LAMELLA_RUNTIME_SUPPORT_DIR.

What happens:
  The program is compiled and written to the board, where it stays and starts at every reset. The
  board then starts it, and this tool returns: exit code 0 once the board has the program, or 1
  with the reason on standard error. To see its output, use `lamella run <file> --device <device>`.

Examples:
  lamella deploy Program.cs --device COM8
  lamella deploy Program.cs --board raspberrypi-pico-2
  lamella deploy --erase --device COM8

Details:
  --device is a live connection (what `lamella devices` prints); --board is a board model (what
  `lamella boards` lists). The first keeps the board's firmware and writes only the program; the
  second replaces everything on the chip and needs nothing there first.

  Over a --device, a board that already stores exactly this program is sent nothing. The write is
  reported a quarter of the image at a time, and each part is checked against what the board reads
  back from its flash. --no-run stores the program, and the board starts it at its next reset.

  --device sends a .lmli image for the resident interpreter: the program with the corlib and the
  libraries it was compiled against, System.Device.Gpio among them, keeping only what Main
  reaches. A library the program reaches through another is carried only when the program was
  compiled against it too; otherwise the deploy is refused, naming it.

  A Python program goes, with --device, to a board whose Lamella firmware runs Python: a .py file
  is compiled into a .lpyc bundle for that board, with every module it imports, and a .lpyc is
  sent as it stands. A board that runs another language refuses the program before anything is
  sent.

  A JavaScript program goes, with --device, to a board whose Lamella firmware runs JavaScript: a .js
  file is precompiled here and the board runs it as precompiled. A board that runs another language
  refuses the program before anything is sent.

  --erase stops the program the board is running and erases the one it stores, so at each reset
  the board starts no program and waits for a deploy. Deploying a program replaces the stored one.
  A Python program that is still running hears the board's link only when it prints, sleeps for a
  nanosecond or more (`time.sleep(0)` does not) or waits on the network: while it runs and does
  none of those, neither --erase nor a deploy over --device reaches it, and a reset runs it again.

  With --board, the volume route copies the image to the bootloader drive and needs no probe; the
  probe route writes over an attached SWD probe and reads every byte back to check it. Naming a
  probe with --probe <serial-number> takes the probe route; LAMELLA_PROBE_SERIAL alone does not,
  and --probe with --via volume is refused. With more than one probe attached, the probe route is
  refused until --probe or LAMELLA_PROBE_SERIAL names one. The last line says whether the image
  was read back.

  --board links the program with the class library and the runtime support archive, so it may
  allocate, use floating point and call into System.*. On that tier a finalizer (a class's
  ~destructor) never runs. It covers fewer boards than the flat tier, and a board it has no plan
  for is refused, naming the boards there are.

  The image is a Release build, optimized, unless --debug asks for a Debug build, which keeps
  every parameter and local where a debugger can read it. A class-library image is compiled with
  its debug information, so `lamella build <file> --board <board> --format elf`, given --debug when
  the deploy was, describes exactly the image deployed, and a debugger can attach to the board
  with it. The flat tier has no debug information.

  A .csproj builds every .cs beside it as one program and links the assemblies its <Reference>
  elements name, each by its <HintPath>. A single .cs file binds against the class library alone.
";

/// Send a payload that is ALREADY built to firmware running at `target`.
///
/// **THE VERB THAT COMPILES AND THE VERB THAT SENDS ARE THE SAME VERB, AND THAT IS THE POINT.**
/// Somebody who built a `.lmli` on a build machine, or received one, has to be able to put it on a
/// board.
fn send_payload(path: &Path, target: &str, after: AfterDeploy) -> ExitCode {
    let image = match std::fs::read(path) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("lamella deploy: read {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    println!("read {} B from {} -- sending it as it stands", image.len(), path.display());
    send_image(path, &image, target, after, None)
}

/// What a source file is, when it is not something the ahead-of-time paths can compile.
///
/// **A LANGUAGE, NOT A SENTENCE.** Which sources can be compiled ahead of time is one fact and is
/// shared. What to tell the reader is not: `--board` names a board MODEL to `deploy`, and `run`
/// has no `--board` -- it runs on this computer, or on a board with `--device` -- so a consequence
/// written for one verb is wrong in the other.
#[derive(Debug, PartialEq, Eq)]
pub enum Uncompilable {
    /// A language this project supports, on a path that cannot carry it.
    Python,
    /// A language this project supports, on a path that cannot carry it.
    JavaScript,
    /// Anything else -- no language claims the extension.
    Other,
}

/// Whether `path` names a source the ahead-of-time paths cannot compile.
///
/// **ONE RULE, EVERY CALLER THAT COMPILES A SOURCE AHEAD OF TIME.** A route that answered this
/// question for itself could disagree with the others by omission, and the answer is a property of
/// the compiler rather than of any one verb.
#[must_use]
pub fn uncompilable_source(path: &Path) -> Option<Uncompilable> {
    // Classify the extension after ASCII case folding.
    match path.extension().and_then(|extension| extension.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("cs") => None,
        Some("py") => Some(Uncompilable::Python),
        Some("js") => Some(Uncompilable::JavaScript),
        _ => Some(Uncompilable::Other),
    }
}

/// `deploy`'s wording for [`uncompilable_source`]. Both of ITS routes put a compiled image on a
/// board, so neither takes Python and saying "use the other one" would be a circle.
pub fn deploy_refusal(path: &Path, what: &Uncompilable) -> String {
    match what {
        Uncompilable::Python => format!(
            "lamella deploy: {} is a Python program, and --board builds a C# image for the chip.\n\n\
             A Python program goes to a board whose Lamella firmware runs Python, as a BUNDLE:\n\
             \x20   lamella deploy {} --device <device>",
            path.display(),
            path.display()
        ),
        Uncompilable::JavaScript => format!(
            "lamella deploy: {} is a JavaScript program, and --board builds a C# image for the chip.\n\n\
             A JavaScript program goes to a board whose Lamella firmware runs JavaScript, precompiled:\n\
             \x20   lamella deploy {} --device <device>",
            path.display(),
            path.display()
        ),
        Uncompilable::Other => format!(
            "lamella deploy: {} is not a C#, Python or JavaScript file. This verb deploys a .cs or \
             .csproj program, a .py or .js program, or an image or bundle `lamella build` wrote.",
            path.display()
        ),
    }
}

/// Compile `path` and send it to Lamella firmware already running at `target`.
#[cfg(feature = "bake")]
fn to_running_firmware(path: &Path, target: &str, after: AfterDeploy, folders: &crate::folders::Folders) -> ExitCode {
    let board = match crate::project::BoardCheck::for_file("deploy", path) {
        Ok(board) => board,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(refusal) = crate::bake::refuse_uncompilable(path, deploy_refusal) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let Some((mut transport, session)) = connect("deploy", target, host_caps(), board.as_ref()) else {
        return ExitCode::FAILURE;
    };
    let program = path.display().to_string();
    if let Err(refusal) = crate::bundle_on_device::takes_csharp("deploy", &program, target, &session) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let answered = lamella_wire_host::boards::board_answering(session.identity.product_model);
    let image = match crate::bake::image_for_firmware(path, "deploy", deploy_refusal, answered.as_deref(), folders) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    println!("built {} B from {}", image.len(), path.display());
    deliver(&mut transport, &session, target, path, &image, after)
}

/// Open `target` and complete a HELLO offering `caps`, or say why not and answer `None`.
///
/// **ONE OPENING FOR EVERY ROUTE THAT SPEAKS TO FIRMWARE** -- a deploy, an erase, and `lamella run
/// --device` -- so none of them can come to describe the same unanswering board in words of its
/// own. `verb` is the command each message speaks for.
///
/// A project that names its board brings `board`, and a board that answers as another one is
/// refused here, before anything but the HELLO has been sent.
pub(crate) fn connect(
    verb: &str,
    target: &str,
    caps: Capabilities,
    board: Option<&crate::project::BoardCheck>,
) -> Option<(AnyTransport, lamella_wire::Negotiated)> {
    match connect_checked(verb, target, caps, board) {
        Ok(connected) => Some(connected),
        Err(refusal) => {
            eprintln!("{refusal}");
            None
        }
    }
}

/// Open and check a named board, leaving the refusal's presentation to the caller.
pub(crate) fn connect_checked(
    verb: &str,
    target: &str,
    caps: Capabilities,
    board: Option<&crate::project::BoardCheck>,
) -> Result<(AnyTransport, lamella_wire::Negotiated), String> {
    let opening = |target: &str| {
        open_named(target, TIMEOUT).map_err(|why| format!(
            "lamella {verb}: {why} Run `lamella devices` to list attached boards and their target names.\n\n{}",
            effect_of(verb)
        ))
    };
    let (transport, hello) = lamella_wire_host::reopen::opened_and_asked(target, 0, caps, TIMEOUT, &opening)?;
    let session = hello.map_err(|error| hello_failure(verb, target, error))?;
    if let Some(board) = board {
        board.against(verb, target, session.identity.product_model)?;
    }
    Ok((transport, session))
}

/// What a command line that names a device to `verb` says when the device cannot be opened.
fn effect_of(verb: &str) -> &'static str {
    match verb {
        "run" => "Nothing was run.",
        _ => "Nothing was sent.",
    }
}

/// Open the device `target` names, which the user named, or say why not. `timeout` applies to a
/// network target alone.
///
/// **THE ONE PLACE A DEVICE IS OPENED TO BE WRITTEN TO, AND IT IS ONLY EVER ONE THE USER NAMED**:
/// `--device` at deploy time, and `lamella devices --identify <device>`. A serial port is opened
/// with DTR and RTS held low, so that no edge reaches a board's reset, except the bridges that pass
/// nothing back without them ([`crate::devices::raises_lines`]); on Linux and macOS the operating
/// system raises both as it opens the port, before they can be lowered. A port or device another
/// program holds is not taken from it: the open fails, and this says so.
///
/// Every other target goes through `open_target`, the one place that knows the target syntax.
pub(crate) fn open_named(target: &str, timeout: Duration) -> Result<AnyTransport, String> {
    if lamella_wire_host::classify_target(target) != lamella_wire_host::TargetKind::Serial {
        return open_target(target, BAUD, timeout)
            .map_err(|error| format!("cannot open {target}: {}.", lamella_wire_host::open_failure(error)));
    }
    let ports = crate::ports::attached();
    let port = crate::ports::resolve(target, &ports)?;
    let usb = ports
        .iter()
        .find(|listed| listed.port.eq_ignore_ascii_case(&port))
        .and_then(|listed| listed.vid.zip(listed.pid));
    open_quietly(&port, crate::devices::raises_lines(usb)).map_err(|error| cannot_open_port(target, &port, &error))
}

/// Why the port `port`, which `target` names, could not be opened, from what the operating system
/// said, once: that no port of that name is attached, that another program holds it, or the
/// system's own words.
///
/// Windows answers an open of a port another program holds as a denied access, and Linux and macOS
/// answer it as a busy device, so each is read as held on that system alone.
fn cannot_open_port(target: &str, port: &str, error: &lamella_serial_port::Error) -> String {
    let cause = error
        .os_code()
        .and_then(|code| i32::try_from(code).ok())
        .map_or_else(|| error.to_string(), |code| std::io::Error::from_raw_os_error(code).to_string());
    port_open_refusal(target, port, error.kind(), &cause, std::env::consts::OS)
}

fn port_open_refusal(target: &str, port: &str, kind: std::io::ErrorKind, cause: &str, system: &str) -> String {
    let named = if target.eq_ignore_ascii_case(port) { target.to_owned() } else { format!("{target} ({port})") };
    let held = match kind {
        std::io::ErrorKind::NotFound => return format!("{target} is not attached."),
        std::io::ErrorKind::ResourceBusy => true,
        std::io::ErrorKind::PermissionDenied => system == "windows",
        _ => false,
    };
    if held {
        return format!("cannot open {named}: another program holds it, and this tool does not take it from that program.");
    }
    if kind == std::io::ErrorKind::PermissionDenied {
        if system == "linux" {
            return format!("cannot open {named}: permission denied; ask your administrator to grant your account \
                access to the serial port through a udev rule or the port's group, then sign in again and reconnect the device.");
        }
        if system == "macos" {
            return format!("cannot open {named}: macOS refused access; close apps using the device, reconnect it, \
                and allow the accessory if macOS asks ({cause}).");
        }
    }
    format!("cannot open {named}: {cause}.")
}

#[cfg(test)]
mod not_stored_tests {
    use lamella_wire_host::on_device::NotStored;
    use std::path::Path;

    /// **A DEPLOY TO A BOARD WHOSE FIRMWARE DOES NOT STORE PROGRAMS NAMES THE RUN THAT WORKS THERE**: the
    /// store's sentence, then the command that runs the same program from the board's RAM, on a line of
    /// its own.
    #[test]
    fn a_board_that_keeps_no_program_is_answered_with_the_run_that_works_there() {
        let refusal = NotStored::KeepsNone(
            "The firmware on the board does not support storing programs, so nothing was stored.".to_owned(),
        );
        assert_eq!(
            super::not_stored(&refusal, Path::new("App.cs"), "COM13"),
            "lamella deploy: The firmware on the board does not support storing programs, so nothing was stored.\n\
             To run it from the board's RAM until the board resets:\n    lamella run App.cs --device COM13"
        );
    }

    /// Any other refusal is the store's sentence alone.
    #[test]
    fn any_other_refusal_is_the_stores_sentence_alone() {
        let refusal = NotStored::Failed("COM13 refused the deploy: it is busy".to_owned());
        assert_eq!(
            super::not_stored(&refusal, Path::new("App.cs"), "COM13"),
            "lamella deploy: COM13 refused the deploy: it is busy"
        );
    }
}

#[cfg(test)]
mod port_refusal_tests {
    use super::cannot_open_port;
    use lamella_serial_port::Error;

    #[test]
    fn a_linux_permission_refusal_says_how_to_get_access() {
        assert_eq!(super::port_open_refusal("usb-serial:FIXTURE", "/dev/ttyACM0", std::io::ErrorKind::PermissionDenied, "permission denied", "linux"),
            "cannot open usb-serial:FIXTURE (/dev/ttyACM0): permission denied; ask your administrator to grant your account access to the serial port through a udev rule or the port's group, then sign in again and reconnect the device.");
    }

    #[test]
    fn a_macos_permission_refusal_says_what_to_do() {
        assert_eq!(super::port_open_refusal("/dev/cu.fixture", "/dev/cu.fixture", std::io::ErrorKind::PermissionDenied, "permission denied", "macos"),
            "cannot open /dev/cu.fixture: macOS refused access; close apps using the device, reconnect it, and allow the accessory if macOS asks (permission denied).");
    }

    #[test]
    fn other_serial_refusals_keep_the_os_reason() {
        for system in ["linux", "macos"] {
            assert_eq!(super::port_open_refusal("/dev/fixture", "/dev/fixture", std::io::ErrorKind::Other, "fixture cause", system),
                "cannot open /dev/fixture: fixture cause.");
        }
    }

    /// **A PORT THAT IS NOT THERE IS SAID NOT TO BE ATTACHED, AND ONLY A HELD ONE TO BE HELD**, and a
    /// port named by its own name is named once.
    #[test]
    fn a_missing_port_is_not_called_busy() {
        let missing = Error::Open { name: "COM999".to_owned(), code: 2 };
        assert_eq!(cannot_open_port("COM999", "COM999", &missing), "COM999 is not attached.");
        assert_eq!(
            cannot_open_port("usb-serial:SERIAL0000000001", "COM9", &missing),
            "usb-serial:SERIAL0000000001 is not attached."
        );
        let held = Error::Open { name: "COM8".to_owned(), code: if cfg!(windows) { 5 } else { 16 } };
        assert_eq!(
            cannot_open_port("COM8", "COM8", &held),
            "cannot open COM8: another program holds it, and this tool does not take it from that program."
        );
        let other = cannot_open_port("COM8", "COM8", &Error::Open { name: "COM8".to_owned(), code: 87 });
        assert!(other.starts_with("cannot open COM8: ") && !other.contains("holds"), "{other}");
    }
}

/// Opens the serial port `name`. With `raise` false, DTR and RTS are deasserted, RTS first, so that no
/// edge on either reaches a board's reset: on Windows they stay low from the open on, and on Linux and
/// macOS the open itself raises them first ([`lamella_wire_host::clear_control_lines`] says why the
/// order matters). With `raise` true, both are asserted.
fn open_quietly(name: &str, raise: bool) -> Result<AnyTransport, lamella_serial_port::Error> {
    let mut port = lamella_serial_port::Port::open(name, &lamella_serial_port::Settings::new(BAUD))?;
    if raise {
        port.set_dtr(true).ok();
        port.set_rts(true).ok();
    } else {
        lamella_wire_host::clear_control_lines(&mut port);
    }
    Ok(AnyTransport::Serial(lamella_wire_host::SerialTransport::from_port(Box::new(port))))
}

/// What a HELLO that failed with `error` says, in `verb`'s words: the board refused the session,
/// speaks another protocol version, or did not answer, each in its own words.
fn hello_failure(verb: &str, target: &str, error: lamella_wire::TransportError) -> String {
    match error {
        lamella_wire::TransportError::Refused { reason, .. } => {
            format!("lamella {verb}: {target} refused the connection: {}", describe_refusal(reason))
        }
        lamella_wire::TransportError::VersionMismatch { target_min, target_max } => format!(
            "lamella {verb}: cannot talk to {target}: {}",
            lamella_wire_host::version_mismatch(lamella_wire::PROTOCOL_VERSION, target_min, target_max)
        ),
        error => format!(
            "lamella {verb}: {target} did not answer a HELLO ({}).\n{}",
            lamella_wire_host::link_failure(error),
            no_answer(target)
        ),
    }
}

/// Put `image` on the firmware running at `target`, then do what `after` says.
///
/// **ONE SENDER FOR A COMPILED IMAGE AND A PREBUILT ONE**, so the wire behavior, the timeouts and
/// every message a reader sees are the same either way. The firmware cannot tell where the bytes
/// came from and neither should the output. `board` is the project's own board, when it names one.
fn send_image(
    path: &Path,
    image: &[u8],
    target: &str,
    after: AfterDeploy,
    board: Option<&crate::project::BoardCheck>,
) -> ExitCode {
    let Some((mut transport, session)) = connect("deploy", target, host_caps(), board) else {
        return ExitCode::FAILURE;
    };
    if let Err(refusal) = crate::bundle_on_device::takes_csharp("deploy", "the image", target, &session) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    deliver(&mut transport, &session, target, path, image, after)
}

/// Store `image`, read or built from `path`, on the board at the other end of `transport`, whose
/// HELLO `session` is, then do what `after` says.
fn deliver(
    transport: &mut AnyTransport,
    session: &lamella_wire::Negotiated,
    target: &str,
    path: &Path,
    image: &[u8],
    after: AfterDeploy,
) -> ExitCode {
    deliver_with(transport, session, target, path, image, after, &on_device::keep_image, on_device::start_deployed)
}

/// [`deliver`] for a bundle of the runtime and format `format` names, read or built from `path`, stored
/// by [`on_device::keep_tagged_bundle`].
pub(crate) fn deliver_bundle(
    transport: &mut AnyTransport,
    session: &lamella_wire::Negotiated,
    target: &str,
    path: &Path,
    bundle: &[u8],
    format: on_device::BundleFormat,
    after: AfterDeploy,
) -> ExitCode {
    let store = |transport: &mut AnyTransport,
                 session: &lamella_wire::Negotiated,
                 target: &str,
                 bundle: &[u8],
                 out: &mut dyn std::io::Write| {
        on_device::keep_tagged_bundle(transport, session, target, bundle, format, out)
    };
    deliver_with(transport, session, target, path, bundle, after, &store, on_device::start_deployed_program)
}

/// Store `program`, read or built from `path`, with `store`, then do what `after` says, starting it
/// with `start`, whose sentences name what was stored.
#[allow(clippy::too_many_arguments)]
fn deliver_with(
    transport: &mut AnyTransport,
    session: &lamella_wire::Negotiated,
    target: &str,
    path: &Path,
    program: &[u8],
    after: AfterDeploy,
    store: &dyn Fn(
        &mut AnyTransport,
        &lamella_wire::Negotiated,
        &str,
        &[u8],
        &mut dyn std::io::Write,
    ) -> Result<on_device::Stored, on_device::NotStored>,
    start: fn(&mut AnyTransport, Duration) -> Result<&'static str, String>,
) -> ExitCode {
    if let Err(refusal) = store(transport, session, target, program, &mut std::io::stdout()) {
        eprintln!("{}", not_stored(&refusal, path, target));
        return ExitCode::FAILURE;
    }
    if after == AfterDeploy::Store {
        println!("not started (--no-run). It runs at the board's next reset.");
        return ExitCode::SUCCESS;
    }
    match start(transport, on_device::START_PATIENCE) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("lamella deploy: {why}");
            ExitCode::FAILURE
        }
    }
}

/// What `lamella deploy` says when the program from `path` was not stored on the board at `target`:
/// the store's sentence, and, when the board's firmware does not store programs, the command that runs
/// the program from the board's RAM instead.
fn not_stored(refusal: &on_device::NotStored, path: &Path, target: &str) -> String {
    match refusal {
        on_device::NotStored::KeepsNone(sentence) => format!(
            "lamella deploy: {sentence}\nTo run it from the board's RAM until the board resets:\n\
             \x20   lamella run {} --device {target}",
            path.display()
        ),
        on_device::NotStored::Failed(sentence) => format!("lamella deploy: {sentence}"),
    }
}

/// How long to wait for a board to say whether a program is running. A running program answers
/// between two of its own steps, so the answer is prompt.
const STATUS_PATIENCE: Duration = Duration::from_secs(2);

/// Whether the board at the other end of `transport` is running a program: `Some(true)` when it
/// is, `Some(false)` when it is idle, `None` when it does not say.
///
/// **ASKED BEFORE THE HELLO**, because a HELLO takes the board back from the program it is running,
/// and then nothing would be running to report. A running program answers this between steps and
/// carries on.
fn running_now(
    transport: &mut impl lamella_wire::Transport,
    seq: u16,
    patience: Duration,
) -> Option<bool> {
    use lamella_wire_host::exec;
    transport.send(exec::EXEC_STATUS, seq, &[]).ok()?;
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        while let Ok(Some(frame)) = transport.poll() {
            if frame.seq != seq {
                continue;
            }
            if frame.msg_type == exec::EXEC_ACK {
                return match frame.payload.first().copied() {
                    Some(exec::ack::RUNNING) => Some(true),
                    Some(exec::ack::IDLE) => Some(false),
                    _ => None,
                };
            }
            if frame.msg_type == lamella_wire::msg::ERROR {
                return None;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

/// Stop the program the firmware at `target` is running, erase the one it stores, and say what the
/// board reported at each step.
fn erase_stored(target: &str) -> ExitCode {
    let opening = |target: &str| {
        open_named(target, TIMEOUT).map_err(|why| {
            format!(
                "lamella deploy: {why} Run `lamella devices` to list attached boards and their target names.\n\n\
                 Nothing was erased."
            )
        })
    };
    let transport = match lamella_wire_host::reopen::opened(target, &opening) {
        Ok(transport) => transport,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    let erased = erase_reopening(transport, target, &opening);
    for line in &erased.lines {
        println!("{line}");
    }
    match erased.refusal {
        None => ExitCode::SUCCESS,
        Some(refusal) => {
            eprintln!("{refusal}");
            ExitCode::FAILURE
        }
    }
}

/// What an erase found, as it is printed: the lines that report what happened, and the refusal
/// that ended it early or the answer that contradicts it, if either.
#[derive(Debug, Default)]
struct Erased {
    lines: Vec<String>,
    refusal: Option<String>,
}

impl Erased {
    /// The erase ends here, with `refusal`.
    fn refused(mut self, refusal: String) -> Self {
        self.refusal = Some(refusal);
        self
    }
}

/// [`erase_stored`] over a carrier that is already open, opening the board again with `opening`
/// when it resets to take back the program it runs, as a board that runs Python does
/// ([`lamella_wire_host::reopen::hello_reopening`]).
///
/// **EVERY LINE IS THE BOARD'S OWN ANSWER.** Whether a program was running, whether one was stored
/// and whether one is stored now are each asked rather than assumed, so a board that took the erase
/// and still holds a program is reported as exactly that rather than as done.
fn erase_reopening<T: lamella_wire::Transport>(
    mut transport: T,
    target: &str,
    opening: &dyn Fn(&str) -> Result<T, String>,
) -> Erased {
    use lamella_wire_host::{Aborted, abort_blocking, clear_deployed_blocking, deploy_status_blocking};
    let mut erased = Erased::default();
    let was_running = running_now(&mut transport, 1, STATUS_PATIENCE);
    let (mut transport, hello) =
        match lamella_wire_host::reopen::hello_reopening(transport, target, 2, host_caps(), TIMEOUT, opening) {
        Ok(asked) => asked,
        Err(refusal) => return erased.refused(refusal),
    };
    let session = match hello {
        Ok(session) => session,
        Err(error) => return erased.refused(hello_failure("deploy", target, error)),
    };
    let transport = &mut transport;
    let name = board_name(session.identity.product_model);
    let board = the_board(name);
    let aborted = match abort_blocking(transport, 3, TIMEOUT) {
        Ok(aborted) => aborted,
        Err(lamella_wire::TransportError::Refused { .. }) => Aborted::NothingWasRunning,
        Err(error) => {
            return erased.refused(format!(
                "lamella deploy: {board} answered the connection and then did not answer an ABORT \
                 within {} s ({}):\nit is neither waiting for a host nor running a program \
                 this tool can stop. Nothing was erased.",
                TIMEOUT.as_secs(),
                lamella_wire_host::link_failure(error)
            ));
        }
    };
    if was_running == Some(true) || aborted == Aborted::StoppedAProgram {
        erased.lines.push(format!("stopped the program {board} was running."));
    }
    let stored = deploy_status_blocking(transport, 4, TIMEOUT).ok();
    let count = match clear_deployed_blocking(transport, 5, TIMEOUT) {
        Ok(cleared) if cleared.ack == TransferAck::Accepted => cleared.erased,
        Ok(_) => {
            return erased.refused(format!(
                "lamella deploy: {board} did not finish erasing its stored program, so some of it \
                 may still be in its flash\nand it may start again at its next reset."
            ));
        }
        Err(lamella_wire::TransportError::Refused { reason, .. }) => {
            return erased
                .refused(format!("lamella deploy: {board} refused the erase: {}", describe_refusal(reason)));
        }
        Err(error) => {
            return erased.refused(format!(
                "lamella deploy: the erase on {board} failed: {}.",
                lamella_wire_host::link_failure(error)
            ));
        }
    };
    let now = deploy_status_blocking(transport, 6, TIMEOUT).ok();
    match erase_report(&board, stored, now, count) {
        Ok(line) => erased.lines.push(line),
        Err(contradiction) => return erased.refused(format!("lamella deploy: {contradiction}")),
    }
    erased
}

/// What an erase reports, from what the board said it stored before the erase and after it, and
/// how many bytes of flash it says it erased.
///
/// **A SIZE IS STATED ONLY WHERE THE BOARD STATES ONE.** A board that does not report it may have
/// erased only enough to invalidate the program, and then the rest of its bytes are still in flash
/// -- which matters to anybody who stored a key or a password in it -- so the line says that rather
/// than implying more.
///
/// # Errors
/// The board accepted the erase and still reports a stored program.
fn erase_report(
    board: &str,
    stored: Option<lamella_wire_host::DeployStatus>,
    now: Option<lamella_wire_host::DeployStatus>,
    erased: Option<u32>,
) -> Result<String, String> {
    let after = "at each reset it now starts no program and waits for a deploy.";
    let unsaid = "It does not say how much of its flash it erased, so parts of the old program may \
                  remain readable there.";
    let stored = stored.map(|status| status.checksum.is_some());
    match (stored, now.map(|status| status.checksum.is_some()), erased) {
        (_, Some(true), _) => Err(format!(
            "{board} accepted the erase and still reports a stored program, so it may start it \
             again at its next reset."
        )),
        (Some(true), Some(false), Some(bytes)) => Ok(format!(
            "erased the stored program ({} of flash). {} reports nothing deployed, so {after}",
            size(bytes),
            capitalized(board)
        )),
        (Some(true), Some(false), None) => Ok(format!(
            "erased the stored program. {} reports nothing deployed, so {after}\n{unsaid}",
            capitalized(board)
        )),
        (Some(false), Some(false), Some(bytes)) => Ok(format!(
            "{} held no stored program, and erased {} of flash an earlier one had left; {after}",
            capitalized(board),
            size(bytes)
        )),
        (Some(false), Some(false), None) => Ok(format!(
            "{} held no stored program, so there was nothing to erase; {after}",
            capitalized(board)
        )),
        (_, _, Some(bytes)) => Ok(format!(
            "{} accepted the erase and erased {} of flash. It does not report what it stores, so \
             this tool\ncannot confirm that nothing is stored now.",
            capitalized(board),
            size(bytes)
        )),
        (_, _, None) => Ok(format!(
            "{} accepted the erase. It does not report what it stores, so this tool cannot confirm \
             that\nnothing is stored now.",
            capitalized(board)
        )),
    }
}

/// `bytes` as a reader reads a flash size: whole kilobytes where it is one, and bytes otherwise.
fn size(bytes: u32) -> String {
    if bytes % 1024 == 0 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// The wire route in a build that cannot bake, naming the feature rather than the verb.
///
/// **THE CHIP ROUTE STILL WORKS IN THIS BUILD, WHICH IS WHY THIS IS PER-ROUTE RATHER THAN PER-VERB.**
/// Only the wire route needs a baked image, so a default build deploys to a chip perfectly well and
/// a reader must not be told that `deploy` is unavailable when half of it is not.
#[cfg(not(feature = "bake"))]
fn to_running_firmware(
    _path: &Path,
    _target: &str,
    _after: AfterDeploy,
    _folders: &crate::folders::Folders,
) -> ExitCode {
    eprintln!(
        "lamella deploy: this build cannot deploy over a --device.\n\n\
         Sending a program to firmware already on the board bakes it into a flash image first, \
         which\nneeds the `bake` feature:\n\
         \x20   cargo build -p lamella-cli --features bake\n\n\
         The feature is off by default because the baking code is not additive -- reaching the \
         shared\nloader would stop other crates in this workspace compiling.\n\n\
         `lamella deploy <file> --board <board>` works in this build: it writes the chip over a probe."
    );
    ExitCode::FAILURE
}

/// What to print when a target opens and then says nothing.
///
/// **SILENCE HAS TWO CAUSES AND THEY LEAD OPPOSITE WAYS.** An unreachable board and a board with
/// no Lamella firmware on it are the same event on the wire, and a reader told only "no response"
/// checks their cable -- which is the wrong half in the commoner case, because a board arrives
/// with no Lamella firmware on it and has to be given some once.
fn no_answer(target: &str) -> String {
    if lamella_wire_host::has_link_identity(target) {
        return "\nThe board's USB says it runs Lamella firmware; what did not happen is an answer. A \
                board can stop reading its USB while its program\ncomputes and neither prints nor sleeps \
                -- Lamella's Python firmware does -- and it runs that program again at every start.\nIf \
                the program on the board is one like that, the board answers once the program prints, \
                sleeps or ends.\n"
            .to_owned();
    }
    "\nThe port opened, so the board is attached and the cable carries data. What did not happen \
     is an answer,\nand the usual reason is that the board is not running Lamella firmware yet -- \
     a board is not born with any.\n\n\
     A --device sends a program to firmware that is ALREADY on the board. To put a program on a \
     board\nthat has none, write the chip instead:\n\
     \x20   lamella deploy <file> --board <board>\n"
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A BOARD WHOSE USB SAYS IT IS A LAMELLA LINK RUNS LAMELLA FIRMWARE**, so when it does not answer
    /// the reason given is a program that keeps it from reading its USB, not missing firmware. Any
    /// other target keeps the sentence about firmware not yet on the board.
    #[test]
    fn a_lamella_link_that_does_not_answer_is_said_to_be_busy_not_bare() {
        let link = hello_failure("run", "usb:39e9:0001:D4C3", lamella_wire::TransportError::Closed);
        assert!(!link.contains("not running Lamella firmware"), "{link}");
        assert!(link.contains("neither prints nor sleeps"), "{link}");
        let port = hello_failure("run", "COM8", lamella_wire::TransportError::Closed);
        assert!(port.contains("not running Lamella firmware"), "{port}");
    }

    /// **THE NO-ANSWER TEXT IS THE POINT OF THIS FILE'S ERROR HANDLING**, so it is asserted rather
    /// than left to drift back into "no response from target".
    #[test]
    fn the_no_answer_text_names_the_likelier_cause_rather_than_the_cable() {
        let text = no_answer("COM8");
        assert!(text.contains("cable carries data"), "it rules the cable out: {text}");
        assert!(text.contains("not running Lamella firmware"), "and names the real cause");
        assert!(text.contains("--board"), "and hands over the route that works: {text}");
    }

    /// **THE TWO DESTINATIONS ARE NAMED IN THE USAGE, AND THE ROUTE EACH IMPLIES IS TOO.** This is
    /// the distinction the whole verb split rests on, and it is one sentence away from being lost.
    #[test]
    fn the_usage_separates_a_model_from_a_connection() {
        assert!(USAGE.contains("--device"), "got {USAGE}");
        assert!(USAGE.contains("--board"), "got {USAGE}");
        assert!(USAGE.contains("live connection"), "it says what a target IS");
        assert!(USAGE.contains("board model"), "and what a board IS");
    }

    /// **--erase PROMISES NO STOP A PYTHON PROGRAM CANNOT BE GIVEN**: a Python program that never
    /// prints, sleeps or waits on the network is not answered, so the usage says that neither --erase
    /// nor a deploy reaches the board then. It says so of a program still running, names the waits
    /// that read the link, a sleep of no time not among them, and says it of a deploy over --device,
    /// not of the routes that replace the firmware.
    #[test]
    fn the_usage_says_which_python_program_erase_cannot_stop() {
        let flat = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        for words in [
            "A Python program that is still running hears the board's link only when it prints,",
            "sleeps for a nanosecond or more (`time.sleep(0)` does not) or waits on the network:",
            "while it runs and does none of those, neither --erase nor a deploy over --device reaches it,",
            "and a reset runs it again.",
        ] {
            assert!(flat.contains(words), "{USAGE}");
        }
    }

    /// A target that answers the first frame it is sent with the frames `answer` builds.
    struct Answering {
        wire: lamella_wire::MemTransport,
        answer: Option<Vec<u8>>,
    }

    impl Answering {
        fn with(answer: impl FnOnce(&mut lamella_wire::MemTransport)) -> Self {
            let mut peer = lamella_wire::MemTransport::new();
            answer(&mut peer);
            Answering { wire: lamella_wire::MemTransport::new(), answer: Some(peer.take_sent()) }
        }
    }

    impl lamella_wire::Transport for Answering {
        fn send(&mut self, _msg_type: u8, _seq: u16, _payload: &[u8]) -> Result<(), lamella_wire::TransportError> {
            if let Some(answer) = self.answer.take() {
                self.wire.feed(&answer);
            }
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<lamella_wire::Frame>, lamella_wire::TransportError> {
            lamella_wire::Transport::poll(&mut self.wire)
        }
    }

    /// The options `deploy` sees for `words`.
    fn parsed(words: &[&str]) -> args::Options {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        args::parse(&words, &SPEC).expect("the words parse")
    }

    /// **`--follow` IS NOT AN OPTION OF THIS VERB**: running a program and watching what it prints
    /// is what `lamella run --device` is for.
    #[test]
    fn the_follow_option_is_gone() {
        let words: Vec<String> = ["App.cs", "--device", "usb", "--follow"].iter().map(|word| (*word).to_owned()).collect();
        let refusal = args::parse(&words, &SPEC).expect_err("--follow is not an option of deploy");
        assert!(refusal.contains("unknown option"), "{refusal}");
        assert!(!USAGE.contains("--follow"), "and the usage does not offer it");
    }

    /// **AN ERASE TAKES A CONNECTION AND NOTHING ELSE**, and each refusal says what is wrong, above
    /// the syntax of a deploy and of an erase.
    #[test]
    fn an_erase_takes_a_target_and_nothing_else() {
        assert_eq!(erase_target(&parsed(&[ERASE_FLAG, "--device", "usb"])), Ok("usb"));
        let program = erase_target(&parsed(&[ERASE_FLAG, "--device", "usb", "App.cs"]))
            .expect_err("an erase sends nothing");
        assert!(
            program.starts_with("lamella deploy: --erase takes no program: it erases the one the board stores, and deploying App.cs replaces it.\n"),
            "and how to replace it: {program}"
        );
        assert!(program.contains("\n       lamella deploy --erase --device <device>\nTry: lamella deploy --help"), "{program}");
        let board = erase_target(&parsed(&[ERASE_FLAG, "--board", "raspberrypi-pico-2"]))
            .expect_err("a board model has no firmware to ask");
        assert!(board.starts_with("lamella deploy: --erase asks a board's firmware to erase its program, so it takes a --device, not a --board.\n"), "{board}");
        let extra = erase_target(&parsed(&[ERASE_FLAG, "--device", "usb", "--no-run", "--unsafe"]))
            .expect_err("options an erase has no use for are refused, not ignored");
        assert!(extra.contains("--no-run and --unsafe would have no effect"), "names both: {extra}");
        let nowhere = erase_target(&parsed(&[ERASE_FLAG])).expect_err("no board was named");
        assert!(nowhere.starts_with("lamella deploy: name the board to erase with --device.\n"), "{nowhere}");
    }

    /// **WHAT THE BOARD STORED BEFORE AND AFTER DECIDES THE LINE**, and a board still reporting a
    /// program is not reported as erased. No size is claimed: the board reports none.
    #[test]
    fn an_erase_reports_what_the_board_said_before_and_after() {
        use lamella_wire_host::DeployStatus;
        let held = Some(DeployStatus { checksum: Some(7), window: Some(4096) });
        let empty = Some(DeployStatus { checksum: None, window: Some(4096) });
        let erased = erase_report("the Pico 2 W", held, empty, Some(331_776))
            .expect("a program was there and is gone");
        assert!(
            erased.starts_with("erased the stored program (324 KB of flash). The Pico 2 W reports nothing deployed"),
            "{erased}"
        );
        assert!(erased.contains("starts no program and waits for a deploy"), "{erased}");
        let unreported = erase_report("the Pico 2 W", held, empty, None).expect("a board that does not say how much");
        assert!(unreported.starts_with("erased the stored program. The Pico 2 W"), "{unreported}");
        assert!(unreported.contains("may remain readable"), "it says what an unreported erase may leave: {unreported}");
        let nothing = erase_report("the Pico 2 W", empty, empty, None).expect("nothing was there");
        assert!(nothing.starts_with("The Pico 2 W held no stored program, so there was nothing"), "{nothing}");
        let remnant = erase_report("the Pico 2 W", empty, empty, Some(8192)).expect("a remnant was erased");
        assert!(remnant.contains("erased 8 KB of flash an earlier one had left"), "{remnant}");
        let still = erase_report("the Pico 2 W", held, held, Some(4096)).expect_err("still stored is not erased");
        assert!(still.contains("still reports a stored program"), "{still}");
        let unknown = erase_report("the board", None, None, None).expect("a board that does not say");
        assert!(unknown.contains("cannot confirm"), "{unknown}");
        assert_eq!(size(331_776), "324 KB");
        assert_eq!(size(1_000), "1000 B");
    }

    /// A board answers whether a program is running, and a board that does not say is not taken to
    /// have said no.
    #[test]
    fn a_board_says_whether_a_program_is_running() {
        use lamella_wire_host::exec;
        let quick = Duration::from_millis(50);
        let answering = |code: u8| {
            Answering::with(move |peer| {
                lamella_wire::Transport::send(peer, exec::EXEC_ACK, 9, &[code]).unwrap();
            })
        };
        assert_eq!(running_now(&mut answering(exec::ack::RUNNING), 9, quick), Some(true));
        assert_eq!(running_now(&mut answering(exec::ack::IDLE), 9, quick), Some(false));
        let mut refusing = Answering::with(|peer| {
            let payload = lamella_wire::error::unknown_message_type(exec::EXEC_STATUS);
            lamella_wire::Transport::send(peer, lamella_wire::msg::ERROR, 9, &payload).unwrap();
        });
        assert_eq!(running_now(&mut refusing, 9, quick), None, "a firmware that predates the question");
        assert_eq!(running_now(&mut Answering::with(|_| {}), 9, quick), None, "and one that is silent");
    }

    /// A handle on a board's own USB where the system lends the device to one handle at a time:
    /// `open` counts the handles open on it, and the board can be opened only while none is. Behind
    /// the first handle the board leaves the bus at the HELLO, as a board that runs Python does to take
    /// back the program it runs; behind a later one it is back, serving.
    #[cfg(feature = "bake")]
    struct OneAtATime {
        open: std::rc::Rc<std::cell::Cell<u32>>,
        board: Option<lamella_wire_host::loopback::LoopbackBoard>,
    }

    #[cfg(feature = "bake")]
    impl OneAtATime {
        /// A handle on `board`, or, for `None`, on a board that leaves the bus when it is asked anything.
        fn open(
            open: &std::rc::Rc<std::cell::Cell<u32>>,
            board: Option<lamella_wire_host::loopback::LoopbackBoard>,
        ) -> Self {
            open.set(open.get() + 1);
            Self { open: std::rc::Rc::clone(open), board }
        }
    }

    #[cfg(feature = "bake")]
    impl Drop for OneAtATime {
        fn drop(&mut self) {
            self.open.set(self.open.get() - 1);
        }
    }

    #[cfg(feature = "bake")]
    impl lamella_wire::Transport for OneAtATime {
        fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), lamella_wire::TransportError> {
            match &mut self.board {
                Some(board) => lamella_wire::Transport::send(board, msg_type, seq, payload),
                None => Ok(()),
            }
        }

        fn poll(&mut self) -> Result<Option<lamella_wire::Frame>, lamella_wire::TransportError> {
            match &mut self.board {
                Some(board) => lamella_wire::Transport::poll(board),
                None => Err(lamella_wire::TransportError::Carrier),
            }
        }
    }

    /// **AN ERASE LETS GO OF A BOARD THAT RESET UNDER ITS HELLO BEFORE IT OPENS THE BOARD AGAIN**, so a
    /// system that lends a device to one handle at a time lends it to the new one. A board that runs
    /// Python takes back the program it runs by resetting.
    #[cfg(feature = "bake")]
    #[test]
    fn an_erase_lets_go_of_a_board_that_reset_before_opening_it_again() {
        use lamella_wire_host::loopback::{LoopbackBoard, RamFlash};
        let open = std::rc::Rc::new(std::cell::Cell::new(0));
        let opening = |target: &str| {
            if open.get() > 0 {
                return Err(format!("lamella deploy: another handle holds {target}. Nothing was erased."));
            }
            Ok(OneAtATime::open(&open, Some(LoopbackBoard::on(RamFlash::erased(64 * 1024)))))
        };
        let erased = erase_reopening(OneAtATime::open(&open, None), "usb", &opening);
        assert_eq!(erased.refusal, None, "{erased:?}");
        assert!(erased.lines.iter().any(|line| line.contains("held no stored program")), "{erased:?}");
        assert_eq!(open.get(), 0, "and the erase let go of the board when it was done");
    }
}

