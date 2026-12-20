//! `lamella devices`: what is attached, and what to type to reach it.

use crate::args::{self, Spec};
use lamella_flash_routes::behind_probe::Behind;
use lamella_wire::{Capabilities, Negotiated};
use lamella_wire_host::UsbTransport;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[path = "device_projects.rs"]
mod projects;

/// How long to wait for a HELLO_ACK under `--identify`.
///
/// Short on purpose: the device named may be any port, most ports are not running Lamella
/// firmware, and for those the whole answer is this wait.
const IDENTIFY_TIMEOUT: Duration = Duration::from_millis(1500);

/// The version of the two machine forms, `--json` and `--msbuild`.
///
/// It moves when a field is renamed, removed or given a new meaning. A field added beside the others
/// leaves it where it is, so a reader written for this version ignores what it does not know.
const SCHEMA: u32 = 2;

/// The `Type` every row carries: .NET's word for a physical device.
///
/// .NET leaves a type's values to whoever lists the devices. Its own phone workloads list `Device`
/// beside `Emulator` and `Simulator`, so a list that adds an emulator of its own sits beside these
/// rows without a clash.
const DEVICE_TYPE: &str = "Device";

/// The `Status` of a row nobody has asked: it is attached, which is all an unasked listing knows.
const ATTACHED: &str = "Connected";

/// The `Status` of a device that was asked and whose connection could not be opened.
const CANNOT_OPEN: &str = "CannotOpen";

/// The `Status` of a device that answered and refused.
const BUSY: &str = "Busy";

/// The family of a CMSIS-DAP debug probe, as the listing names it.
pub(crate) const CMSIS_DAP: &str = "cmsis-dap";

/// The family of an ST-LINK debug probe, as the listing names it.
pub(crate) const ST_LINK: &str = "st-link";

/// The family of an Espressif chip's own USB-Serial-JTAG controller, as the listing names it.
pub(crate) const ESP_USB_JTAG: &str = "esp-usb-jtag";

/// How a program sent to a device runs there, as the MSBuild form gives each row's `Model`: under
/// Lamella's interpreter, on a board running Lamella's firmware.
const INTERPRETER: &str = "interpreter";

/// The `Model` of a row reached through a debug probe: the program is written as a native image.
const NATIVE: &str = "native";

/// A probe's row when a program is deployed through a probe of its family as a native image
/// ([`deploys_native_through`]). A debug probe cannot say which board it is wired to, so the board is
/// shown as unknown.
const NATIVE_DESCRIPTION: &str = "Debug probe, Unknown board: deploy as native (AOT)";

/// A probe's row when no program is deployed through a probe of its family: what is done through it is
/// writing an image already built, with `lamella flash`.
const WRITE_DESCRIPTION: &str = "Debug probe, Unknown board: write an image with lamella flash";

/// Whether a program is deployed as a native image through a probe of `family`: whether some board of
/// `rows` that this build writes a native image for is written and run through a probe of that family,
/// as a run by an image's manifest goes.
fn deploys_native_through<'a>(
    family: &str,
    rows: impl IntoIterator<Item = &'a lamella_flash_routes::Programming>,
) -> bool {
    rows.into_iter().any(|row| {
        crate::flash::row_links_native_image(row)
            && crate::image_run::run_probe_of(row).is_some_and(|probe| probe.family == family)
    })
}

/// A row the interpreter runs on: the board its firmware names, or, where nothing names one, an unknown board.
fn interpreter_description(board: Option<&str>, bridge: bool) -> String {
    let place = board.unwrap_or(if bridge { "Unknown board behind a debug probe" } else { "Unknown board running Lamella" });
    format!("{place}: deploy to interpreter")
}

/// What a row of the listing is, which decides the option that takes its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Something a program is sent to over Lamella Link: what `--device` takes.
    Device,
    /// A debug probe a board may be wired to: what `--probe` takes.
    Probe,
    /// A bootloader or programming drive an image is copied to: what `--volume` takes.
    Drive,
    /// A board waiting in BOOTSEL, which `lamella wifi` reaches through its boot ROM: what that
    /// command's `--device` takes, with the board after it.
    Bootsel,
}

impl Kind {
    /// The word the machine forms give this kind.
    fn word(self) -> &'static str {
        match self {
            Kind::Device => "device",
            Kind::Probe => "probe",
            Kind::Drive => "drive",
            Kind::Bootsel => "bootsel",
        }
    }
}

/// The rows of the boards `waiting` lists in BOOTSEL, under the ID `lamella wifi` takes with the board
/// after it.
fn bootsel_rows(waiting: &[lamella_flash_routes::picoboot::InBootsel]) -> Vec<Attached> {
    use lamella_flash_routes::picoboot::{BOOTSEL_PRODUCT_ID, BOOTSEL_VENDOR_ID};
    waiting
        .iter()
        .map(|board| {
            let what = board.product.clone().unwrap_or_else(|| String::from("A boot ROM"));
            let (id, description) = match &board.serial {
                Some(serial) => (
                    Some(format!("{BOOTSEL_PREFIX}{serial}")),
                    format!("{what} waiting in BOOTSEL: lamella wifi takes this ID with /<board> after it"),
                ),
                None => (None, format!("{what} waiting in BOOTSEL reports no serial number, so nothing can name it")),
            };
            let facts = Facts {
                usb: Some((BOOTSEL_VENDOR_ID, BOOTSEL_PRODUCT_ID)),
                serial: board.serial.clone(),
                product: board.product.clone(),
                ..Facts::default()
            };
            Attached { id, kind: Kind::Bootsel, description, facts }
        })
        .collect()
}

/// What a board waiting in BOOTSEL's ID starts with.
const BOOTSEL_PREFIX: &str = "bootsel:";

/// One attached thing, as the listing sees it.
struct Attached {
    /// The word the option for its kind takes, or `None` for a row nothing names uniquely.
    id: Option<String>,
    /// Which option that is.
    kind: Kind,
    /// What it is, in whatever terms the operating system reported.
    description: String,
    /// What a program reading the listing is told besides the words.
    facts: Facts,
}

/// The identifying details of a row, for the machine forms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Facts {
    /// For a probe, its family: `cmsis-dap` or `st-link`.
    family: Option<&'static str>,
    /// For a CMSIS-DAP probe, the USB transport it speaks: `hid-v1` or `bulk-v2`.
    wire: Option<&'static str>,
    /// The USB vendor and product id.
    usb: Option<(u16, u16)>,
    /// The USB serial number the operating system reported.
    serial: Option<String>,
    /// The USB product string the operating system reported.
    product: Option<String>,
    /// For a serial port, the operating system's name for it.
    port: Option<String>,
    /// For a probe, the serial ports that share its USB serial number: its UART bridge or virtual
    /// COM port, which is where the console of a board wired to it can arrive.
    ports: Vec<String>,
    /// For a serial port, the USB serial number of the probe whose UART bridge it is.
    bridge_of: Option<String>,
    /// Why the row is named as it is, when that is not the obvious way.
    note: Option<String>,
    /// For a probe whose listing read the chip behind it: what the read found.
    behind: Option<Behind>,
}

/// A debug probe as the probe layer enumerated it.
struct ProbeSeen {
    /// The USB vendor id.
    vendor_id: u16,
    /// The USB product id.
    product_id: u16,
    /// The USB serial number, if the operating system reported one.
    serial: Option<String>,
    /// The USB product string, if the operating system reported one.
    product: Option<String>,
    /// The transport it is reached over, by its short name.
    wire: &'static str,
    /// What a read of the chip behind it found, where the listing read it.
    behind: Option<Behind>,
}

/// A native-USB Lamella Link board as the USB layer enumerated it.
struct BoardSeen {
    /// The USB vendor id.
    vendor_id: u16,
    /// The USB product id.
    product_id: u16,
    /// The USB serial number, if the operating system reported one.
    serial: Option<String>,
    /// The USB product string, if the operating system reported one.
    product: Option<String>,
}

/// What the device named to `--identify` said when it was asked.
struct Answer {
    /// The board it answered as, when it answered.
    board: Option<String>,
    /// One word for how it answered, the status .NET lists a device with: `Online`, `Offline`,
    /// `Busy` (it refused, and said why), `NeedsUpdate` or `CannotOpen`.
    status: &'static str,
    /// Everything it said, or why it said nothing.
    detail: String,
}

/// The form the listing is printed in.
#[derive(Debug, PartialEq, Eq)]
enum Form<'a> {
    /// The table a person reads.
    Table,
    /// JSON, on stdout.
    Json,
    /// An MSBuild project, written to this path.
    MsBuild(&'a str),
}

const USAGE: &str = "\
Usage:
  lamella devices [--identify <device>] [--all-devices] [--json]

List what is attached: the devices a program can run on, then debug probes, bootloader drives and
boards waiting in BOOTSEL.

Options:
  --identify <device>  Ask the one device named what it is. The board it answers as becomes its
                       description, and how it answered becomes its status.
  --all-devices        Also list the vendor-class devices that were not taken for debug probes.
  --json               Print the same rows as JSON, for a program to read.

What happens:
  Each device is listed with its run target ID, type, status and description, each probe and drive
  under the name --probe or --volume takes, and each board waiting in BOOTSEL under the ID lamella
  wifi takes. The listing takes hold of nothing: each row is the USB identity the operating system
  reports, so a board another program is using, or a probe in a debug session, is listed
  undisturbed. Only --identify asks a device anything. The exit code is 0, and 1 when --identify
  names a device that is not attached, or a probe, a drive or a board waiting in BOOTSEL, which it
  never asks.

Examples:
  lamella devices
  lamella devices --identify COM8

Details:
  The ID is the value to pass to --device. Copy it exactly.

  In `usb-serial:<usb-serial-number>`, the ID uses the device's USB
  serial number, so it stays the same if the operating system gives the
  port a different name. The description shows the current port name.

  In `probe:<serial-number>/<board-id>`, the serial number is the probe's,
  and the board is the one selected for the run. The probe has not
  identified the board behind it.

  In `bootsel:<serial-number>`, the serial number is the one a board waiting
  in BOOTSEL answers with. lamella wifi takes it with the board after it, as
  --device bootsel:<serial-number>/<board>, since BOOTSEL does not say which
  board waits.

  Status:
    Connected    The operating system can see it. Listing has not opened it.
    Online       It was asked with --identify and answered.
    Offline      It was asked with --identify and did not answer.
    CannotOpen   It was asked with --identify, but its connection could not
                 be opened.
    Busy         It answered and refused. The description says why.
    NeedsUpdate  It answered, but its Lamella Link protocol version does
                 not overlap with this tool's.
    Installed    The emulator program is installed on this computer.

  A board wired to a debug probe is listed as the probe's UART bridge, and which board that is
  stays unknown until something asks it: --identify with the bridge's ID, never the probe's. A
  board in its bootloader is listed too.

  --identify opens the device as --device opens it: a serial port with DTR and RTS held low, except
  a Raspberry Pi Debug Probe's and an EDBG's, which pass nothing back without them. On Linux and
  macOS the operating system raises both lines as it opens the port, and a board that wires them
  to its reset restarts.

  Use --all-devices when a probe of yours is missing from the listing: it may be in that list, where
  this build did not take it for a probe. A device with no vendor-class interface is listed there
  only where the operating system gives its HID usage page, which Linux does not.

  --json prints a schema version, then each row's id, its kind (device, probe or drive: the option
  that takes the id; bootsel: a board waiting in BOOTSEL, for lamella wifi), its type, status and
  description, and, where it has them, its USB IDs, serial number, probe family and serial ports.
  The vendor-class devices passed over are under passed_over.";

/// The option that writes the listing as an MSBuild project, for a device SDK's
/// `ComputeAvailableDevices` target to read: the probes, each named by its USB serial number, with
/// the `Type`, `Status` and `Description` that `dotnet run --list-devices` shows. Written whole or not
/// at all, and nothing is printed unless writing it fails.
///
/// **NOT IN THE USAGE, AND ACCEPTED ONLY WHEN GIVEN.** It is internal to the SDK that reads the file
/// and the CLI it bundles, so the form can change with that SDK without taking back a public option.
const MSBUILD: &str = "--msbuild";

/// The option that names the one device to ask.
const IDENTIFY: &str = "--identify";

/// What `devices` accepts: the public options, and the internal one when it is given.
fn spec(args: &[String]) -> Spec<'static> {
    let internal = args.iter().any(|argument| argument == MSBUILD || argument == "--framework");
    Spec {
        verb: "devices",
        usage: Some(USAGE),
        values: if internal { &[IDENTIFY, MSBUILD, "--framework", "--board", "--route"] } else { &[IDENTIFY] },
        repeats: &["--route"],
        flags: if internal { &["--all-devices", "--json", "--qualified", "--emulator-board"] } else { &["--all-devices", "--json"] },
        positional: args::Positional::None,
    }
}

pub fn devices_command(args: &[String]) -> ExitCode {
    let parsed = match args::parse_or_halt(args, &spec(args)) {
        Ok(parsed) => parsed,
        Err(halt) => return halt.code(),
    };
    let chosen = match form(&parsed) {
        Ok(chosen) => chosen,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };

    let project = match projects::Request::parse(&parsed, &chosen) {
        Ok(project) => project,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };

    let (mut attached, passed_over) = enumerate_reading(project.is_some());
    if let Some(project) = project {
        let listing = project.list(&attached);
        return match chosen {
            Form::Json => {
                print!("{}", listing.json());
                ExitCode::SUCCESS
            }
            Form::MsBuild(path) => match write_whole(Path::new(path), &listing.msbuild()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("Could not write the device listing to \"{path}\": {error}.");
                    ExitCode::FAILURE
                }
            },
            Form::Table => unreachable!("a project listing requires a machine form"),
        };
    }
    let drives = if matches!(chosen, Form::MsBuild(_)) { Vec::new() } else { lamella_flash_routes::bootsel::waiting() };
    for waiting in drives {
        let mut description = waiting.state();
        if let Some(serial) = &waiting.serial {
            description.push_str(&format!("  serial number {serial}"));
        }
        attached.push(Attached {
            id: Some(waiting.volume.clone()),
            kind: Kind::Drive,
            description,
            facts: Facts { serial: waiting.serial.clone(), ..Facts::default() },
        });
    }
    if !matches!(chosen, Form::MsBuild(_)) {
        attached.extend(bootsel_rows(&lamella_flash_routes::picoboot::waiting_boards()));
    }

    let named = parsed.value(IDENTIFY);
    if let Some(refusal) = named.and_then(|named| not_asked(&attached, named)) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let answer = named.map(ask);
    if let (Some(named), Some(answer)) = (named, answer.as_ref())
        && let Some(refusal) = absent(&attached, named, answer)
    {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let answers = answered_rows(&attached, named, answer.as_ref());

    match chosen {
        Form::Json => {
            print!("{}", render_json(&attached, &answers, &passed_over));
            return ExitCode::SUCCESS;
        }
        Form::MsBuild(path) => {
            return match write_whole(Path::new(path), &render_msbuild(&attached)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("lamella: error: could not write the device listing to {path}: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        Form::Table => {}
    }

    if attached.is_empty() {
        print!("{}", nothing_found(!passed_over.is_empty()));
        print!("{}", passed_over_note(&passed_over, parsed.flag("--all-devices")));
        return ExitCode::SUCCESS;
    }
    print!("{}", render(&attached, &answers));
    print!("{}", passed_over_note(&passed_over, parsed.flag("--all-devices")));
    if attached.iter().any(|one| one.kind == Kind::Drive) {
        println!(
            "A DRIVE takes an image by having one COPIED to it, so it is no --device: nothing there\n\
             speaks a protocol. A bootloader's drive means the chip is halted waiting; an on-board\n\
             programmer's drive is there while that board runs."
        );
    }

    match (named, &answer) {
        (Some(named), Some(answer)) => {
            println!("\nidentifying {named} (a board answers only while Lamella firmware is running on it):");
            for line in answer.detail.lines() {
                println!("  {line}");
            }
        }
        _ => println!("`lamella devices --identify <device>` asks one device what it is -- board, profile and chip id."),
    }
    ExitCode::SUCCESS
}

/// Each row's answer: the one `named` was given, for the row listed under that id, and none for the
/// rest. A device named that is not listed has no row, and its answer is printed after the table.
fn answered_rows<'a>(attached: &[Attached], named: Option<&str>, answer: Option<&'a Answer>) -> Vec<Option<&'a Answer>> {
    attached.iter().map(|one| answer.filter(|_| named.is_some() && one.id.as_deref() == named)).collect()
}

/// The refusal of `--identify` for a name it does not ask, decided from the listing alone, before
/// anything is opened: a debug probe's ID and a drive's, neither of them a device a program runs
/// on. An attached probe's refusal names its UART bridge, where the board wired to it answers, and
/// a probe ID no attached probe carries is not attached. `None` for every other name, which is
/// asked.
fn not_asked(attached: &[Attached], named: &str) -> Option<String> {
    let head = named.trim().get(..BOOTSEL_PREFIX.len());
    if head.is_some_and(|head| head.eq_ignore_ascii_case(BOOTSEL_PREFIX)) {
        return Some(format!(
            "lamella devices: {named} is a board waiting in BOOTSEL, which runs no program, so nothing there \
             answers --identify.\nTry: lamella devices"
        ));
    }
    let listed = attached
        .iter()
        .find(|one| one.id.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(named.trim())));
    if listed.is_some_and(|one| one.kind == Kind::Drive) {
        return Some(format!(
            "lamella devices: {named} is a drive, which takes an image by having one copied to \
             it, so nothing there\nanswers --identify.\nTry: lamella devices"
        ));
    }
    let prefix = lamella_probe_core::selection::PROBE_ID_PREFIX;
    let head = named.trim().get(..prefix.len());
    if !head.is_some_and(|head| head.eq_ignore_ascii_case(prefix)) {
        return None;
    }
    let serial = lamella_probe_core::selection::serial_named(named);
    let carries = |of: &Option<String>| {
        !serial.is_empty() && of.as_deref().is_some_and(|it| it.eq_ignore_ascii_case(serial))
    };
    if !attached.iter().any(|one| one.kind == Kind::Probe && carries(&one.facts.serial)) {
        return Some(format!(
            "lamella devices: {named} is not attached, so nothing was identified.\n\
             Try: lamella devices"
        ));
    }
    let bridges: Vec<&str> = attached
        .iter()
        .filter(|one| one.kind == Kind::Device && carries(&one.facts.bridge_of))
        .filter_map(|one| one.id.as_deref())
        .collect();
    let mut refusal = format!(
        "lamella devices: {named} is a debug probe, and --identify asks a board running Lamella\n\
         firmware, never a probe."
    );
    if bridges.is_empty() {
        refusal.push_str(
            " No UART bridge of this probe is attached, so ask the board on its own \
             USB\nport, or on the serial port its console is wired to.\nTry: lamella devices",
        );
    } else {
        refusal.push_str(" The board wired to this probe answers on the probe's UART bridge:");
        for bridge in bridges {
            refusal.push_str(&format!("\n  lamella devices --identify {bridge}"));
        }
    }
    Some(refusal)
}

/// The refusal of `--identify` for the device `named`, when it is not attached: no row of the
/// listing has it as its ID or its port's name, and asking it could not open it.
fn absent(attached: &[Attached], named: &str, answer: &Answer) -> Option<String> {
    let listed = attached.iter().any(|one| {
        one.id.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(named))
            || one.facts.port.as_deref().is_some_and(|port| port.eq_ignore_ascii_case(named))
    });
    (!listed && answer.status == CANNOT_OPEN).then(|| {
        let why = if answer.detail == format!("{named} is not attached.") {
            String::new()
        } else {
            format!("\n{}", answer.detail)
        };
        format!("lamella devices: {named} is not attached, so nothing was identified.{why}\nTry: lamella devices")
    })
}

/// The form `parsed` asks for, or why its options cannot go together.
///
/// An option that would change nothing in the form asked for is refused rather than ignored: a
/// listing that quietly dropped it would read as one that honored it.
fn form(parsed: &args::Options) -> Result<Form<'_>, String> {
    let json = parsed.flag("--json");
    let msbuild = parsed.value(MSBUILD);
    let refused = |wrong: &str| Err(args::refusal("devices", wrong));
    if json && msbuild.is_some() {
        return refused("--json prints the listing and --msbuild writes it to a file; give one of them");
    }
    if parsed.value(IDENTIFY).is_some_and(|device| device.starts_with("--")) {
        return refused("--identify takes the device to ask, as --device takes it");
    }
    if msbuild.is_some() && parsed.value(IDENTIFY).is_some() {
        return refused("the MSBuild form is a listing, and a listing asks no device; leave --identify out");
    }
    if msbuild.is_some() && parsed.flag("--all-devices") {
        return refused(
            "--all-devices widens the table, and the MSBuild form lists what an SDK can choose from; leave it out",
        );
    }
    if json && parsed.flag("--all-devices") {
        return refused("--all-devices widens the table, and the JSON always lists the devices passed over; leave it out");
    }
    Ok(match msbuild {
        Some(path) => Form::MsBuild(path),
        None if json => Form::Json,
        None => Form::Table,
    })
}

/// Every attached board and probe, read from the USB identity the operating system holds: no port,
/// board or probe is opened to be used, and nothing but a descriptor request reaches a device. On Windows
/// a vendor-page HID interface is opened with no access, which is how its strings are read.
///
/// Also returns the vendor-class devices the probe filter declined, so the listing can account for
/// them rather than presenting a filtered bus as the whole one.
fn enumerate() -> (Vec<Attached>, Vec<lamella_probe::PassedOver>) {
    enumerate_reading(false)
}

/// [`enumerate`], and where `read_chips` asks, the chip behind each probe a listing reads, read at its
/// debug port alone with nothing left set, every probe at once
/// ([`lamella_flash_routes::behind_probe::read_listed`]).
fn enumerate_reading(read_chips: bool) -> (Vec<Attached>, Vec<lamella_probe::PassedOver>) {
    let mut passed_over = Vec::new();
    let listed = lamella_probe::list_with_interfaces(&mut passed_over);
    let behind: Vec<Option<Behind>> = if read_chips {
        lamella_flash_routes::behind_probe::read_listed(&listed, lamella_flash_routes::behind_probe::LISTING_BOUND)
            .into_iter()
            .map(Some)
            .collect()
    } else {
        listed.iter().map(|_| None).collect()
    };
    let probes = listed
        .into_iter()
        .zip(behind)
        .map(|(probe, behind)| ProbeSeen {
            vendor_id: probe.info.vendor_id,
            product_id: probe.info.product_id,
            serial: probe.info.serial,
            product: probe.info.product,
            wire: probe.info.wire.tag(),
            behind,
        })
        .collect();
    let boards = UsbTransport::list()
        .map(|boards| {
            boards
                .into_iter()
                .map(|board| BoardSeen {
                    vendor_id: board.vendor_id,
                    product_id: board.product_id,
                    serial: board.serial_number,
                    product: board.product,
                })
                .collect()
        })
        .unwrap_or_default();
    assemble(probes, passed_over, boards, &crate::ports::attached())
}

/// A debug probe as the listing finds it, with what a run needs to choose it and to reach a board
/// through it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeFound {
    /// Its USB serial number, which is what names it: `None` where the operating system reported
    /// none.
    pub(crate) serial: Option<String>,
    /// What it is, in the listing's words.
    pub(crate) description: String,
    /// Its USB vendor and product id.
    pub(crate) usb: (u16, u16),
    /// The serial ports that share its USB serial number: its UART bridge or virtual COM port.
    pub(crate) ports: Vec<String>,
}

/// The debug probes attached, found as `lamella devices` finds them, for a command that may name one by
/// `serial`.
///
/// # Errors
/// The device reporting `serial` is one the probe filter passed over: "no attached probe has that serial"
/// would send a reader looking for a cable, when the device is right there and is something else.
pub(crate) fn attached_probes_naming(serial: Option<&str>) -> Result<Vec<ProbeFound>, String> {
    let (attached, passed_over) = enumerate();
    let probes = probes_among(attached);
    match serial.and_then(|serial| named_device_is_no_probe(serial, &probes, &passed_over)) {
        Some(refusal) => Err(refusal),
        None => Ok(probes),
    }
}

/// What to say of `serial`, named as a probe, when no probe reports it and a device the filter passed
/// over does.
fn named_device_is_no_probe(
    serial: &str,
    probes: &[ProbeFound],
    passed_over: &[lamella_probe::PassedOver],
) -> Option<String> {
    let reports_it = |own: Option<&str>| own.is_some_and(|own| own.eq_ignore_ascii_case(serial));
    if probes.iter().any(|probe| reports_it(probe.serial.as_deref())) {
        return None;
    }
    let device = passed_over.iter().find(|device| reports_it(device.serial.as_deref()))?;
    Some(format!(
        "the device reporting the serial number {serial} is not a debug probe:\n  {device}\nA CMSIS-DAP \
         probe names itself as one, on an interface of the kind its specification requires, and this\n\
         device does not. `lamella devices --all-devices` lists it among what is attached."
    ))
}

/// The probes among the listing's rows.
fn probes_among(attached: Vec<Attached>) -> Vec<ProbeFound> {
    attached
        .into_iter()
        .filter(|one| one.kind == Kind::Probe)
        .map(|one| ProbeFound {
            serial: one.facts.serial,
            description: one.description,
            usb: one.facts.usb.unwrap_or_default(),
            ports: one.facts.ports,
        })
        .collect()
}

/// The listing's rows from what was enumerated: debug probes first, then native-USB Lamella Link
/// boards, then the operating system's serial ports.
///
/// Returns, beside the rows, the vendor-class devices that are still passed over once the ST-Links
/// among them have been recognized.
fn assemble(
    probes: Vec<ProbeSeen>,
    passed_over: Vec<lamella_probe::PassedOver>,
    boards: Vec<BoardSeen>,
    ports: &[lamella_wire_host::SerialPortDesc],
) -> (Vec<Attached>, Vec<lamella_probe::PassedOver>) {
    let mut attached = Vec::new();
    for probe in probes {
        let st_link = lamella_stlink::is_st_link(probe.vendor_id, probe.product_id);
        attached.push(Attached {
            id: probe_id(probe.serial.as_deref()),
            kind: Kind::Probe,
            description: probe.product.clone().unwrap_or_else(|| "debug probe".to_owned()),
            facts: Facts {
                family: Some(if st_link { ST_LINK } else { CMSIS_DAP }),
                wire: (!st_link).then_some(probe.wire),
                usb: Some((probe.vendor_id, probe.product_id)),
                serial: probe.serial,
                product: probe.product,
                behind: probe.behind,
                ..Facts::default()
            },
        });
    }
    let (st_links, passed_over): (Vec<_>, Vec<_>) = passed_over
        .into_iter()
        .partition(|device| lamella_stlink::is_st_link(device.vendor_id, device.product_id));
    for st_link in st_links {
        let description = lamella_stlink::product_id::name(st_link.product_id)
            .map(str::to_owned)
            .or_else(|| st_link.product.clone())
            .unwrap_or_else(|| "ST-Link".to_owned());
        attached.push(Attached {
            id: probe_id(st_link.serial.as_deref()),
            kind: Kind::Probe,
            description,
            facts: Facts {
                family: Some(ST_LINK),
                usb: Some((st_link.vendor_id, st_link.product_id)),
                serial: st_link.serial,
                product: st_link.product,
                ..Facts::default()
            },
        });
    }
    let (controllers, passed_over): (Vec<_>, Vec<_>) = passed_over.into_iter().partition(|device| {
        (device.vendor_id, device.product_id) == (lamella_esp_chip::ESPRESSIF_VID, lamella_esp_chip::USB_SERIAL_JTAG_PID)
    });
    for controller in controllers {
        attached.push(Attached {
            id: probe_id(controller.serial.as_deref()),
            kind: Kind::Probe,
            description: "Espressif USB-Serial-JTAG".to_owned(),
            facts: Facts {
                family: Some(ESP_USB_JTAG),
                usb: Some((controller.vendor_id, controller.product_id)),
                serial: controller.serial,
                product: controller.product,
                ..Facts::default()
            },
        });
    }
    for board in boards {
        let id = match &board.serial {
            Some(serial) => format!("usb:{:04x}:{:04x}:{serial}", board.vendor_id, board.product_id),
            None => format!("usb:{:04x}:{:04x}", board.vendor_id, board.product_id),
        };
        let description = board.product.clone().unwrap_or_else(|| "(no product string)".to_owned());
        attached.push(Attached {
            id: Some(id),
            kind: Kind::Device,
            description,
            facts: Facts {
                usb: Some((board.vendor_id, board.product_id)),
                serial: board.serial,
                product: board.product,
                ..Facts::default()
            },
        });
    }
    // An Espressif controller's serial port is the chip's own USB serial port, not a bridge to the UART of
    // a board wired to a probe, so it is no probe's bridge: it is described in the operating system's
    // words, as any port is that is neither a probe's bridge nor Lamella firmware's own.
    let bridging_serials: Vec<String> = attached
        .iter()
        .filter(|one| one.kind == Kind::Probe && one.facts.family != Some(ESP_USB_JTAG))
        .filter_map(|one| one.facts.serial.clone())
        .collect();
    let carrying_probe = |port: &lamella_wire_host::SerialPortDesc| {
        let serial = port.serial_number.as_deref()?;
        bridging_serials.iter().find(|probe| probe.eq_ignore_ascii_case(serial)).cloned()
    };
    for port in ports {
        let (id, note) = serial_target(port, ports);
        attached.push(Attached {
            id: Some(id),
            kind: Kind::Device,
            description: describe(port),
            facts: Facts {
                usb: port.vid.zip(port.pid),
                serial: port.serial_number.clone(),
                product: port.product.clone(),
                port: Some(port.port.clone()),
                bridge_of: carrying_probe(port),
                note,
                ..Facts::default()
            },
        });
    }
    for probe in attached.iter_mut().filter(|one| one.kind == Kind::Probe) {
        let Some(serial) = &probe.facts.serial else { continue };
        probe.facts.ports = ports
            .iter()
            .filter(|port| {
                port.serial_number.as_deref().is_some_and(|other| other.eq_ignore_ascii_case(serial))
            })
            .map(|port| port.port.clone())
            .collect();
    }
    unique_ids(&mut attached);
    (attached, passed_over)
}

/// The id a probe is listed under: `probe:` and its USB serial number, which `--probe` and
/// `LAMELLA_PROBE_SERIAL` take as they take the serial number alone, so the id a device list shows
/// names the probe wherever a probe is named. A probe the operating system reports no serial number
/// for cannot be named, and has none.
fn probe_id(serial: Option<&str>) -> Option<String> {
    serial.map(|serial| format!("{}{serial}", lamella_probe_core::selection::PROBE_ID_PREFIX))
}

/// Leaves without an ID every row whose ID another row has too, in either case, so that no ID names
/// two things: two boards that report no USB serial under one USB identity, or two probes that
/// report one serial number.
fn unique_ids(attached: &mut [Attached]) {
    let ids: Vec<String> = attached.iter().filter_map(|one| one.id.clone()).collect();
    for one in attached.iter_mut() {
        let shared = one
            .id
            .as_deref()
            .is_some_and(|id| ids.iter().filter(|other| other.eq_ignore_ascii_case(id)).count() > 1);
        if shared {
            one.id = None;
        }
    }
}

/// The target to print for `port`, and a note when it is not the obvious one.
///
/// **A USB serial number is not unique per port.** One MCU-Link presents TWO virtual COM ports
/// under a single serial number, so `usb-serial:<that number>` matches both -- and the resolver refuses
/// an ambiguous match rather than picking one, which is correct. A listing that printed that target
/// anyway would be handing the reader a string that cannot be opened, which is worse than printing
/// the unstable port name: the reader would blame the board.
///
/// So the serial-based target is used only when the serial identifies exactly ONE port. Otherwise
/// the port name is the target, and the note says why, because a reader comparing two rows of this
/// listing will notice they are addressed differently and deserves the reason.
fn serial_target(
    port: &lamella_wire_host::SerialPortDesc,
    all: &[lamella_wire_host::SerialPortDesc],
) -> (String, Option<String>) {
    let Some(serial) = &port.serial_number else {
        return (port.port.clone(), None);
    };
    let sharing = all
        .iter()
        .filter(|other| other.serial_number.as_deref() == Some(serial.as_str()))
        .count();
    if sharing <= 1 {
        return (format!("usb-serial:{serial}"), None);
    }
    (
        port.port.clone(),
        Some(format!(
            "[serial number {serial} names {sharing} ports, so the port name addresses this one]"
        )),
    )
}

/// A serial port in the operating system's own terms: its port name, product string and USB ids.
fn describe(port: &lamella_wire_host::SerialPortDesc) -> String {
    let mut what = port.port.clone();
    if let Some(product) = &port.product {
        what.push_str(&format!("  {product}"));
    }
    if let (Some(vid), Some(pid)) = (port.vid, port.pid) {
        what.push_str(&format!("  ({vid:04x}:{pid:04x})"));
    } else {
        what.push_str("  (not a USB port)");
    }
    what
}

/// Whether `usb` is Lamella firmware's dedicated USB identity.
fn names_lamella_firmware(usb: Option<(u16, u16)>) -> bool {
    usb == Some((lamella_wire::usb::VID, lamella_wire::usb::PID))
}

/// Whether `usb` is the identity a debug probe's UART bridge enumerates under, the way a board
/// running Lamella firmware is reached through the probe it is wired to: a Raspberry Pi Debug
/// Probe's, a DAPLink's, an MCU-Link's, an EDBG's or an ST-LINK's.
///
/// **IT DECIDES WHAT THE SDK LISTS, NOT WHAT IS OPENED.** A listing takes hold of nothing, and the device
/// a user names is opened whatever it is ([`crate::deploy::open_named`]).
fn is_probe_bridge(usb: Option<(u16, u16)>) -> bool {
    let Some((vendor, product)) = usb else {
        return false;
    };
    matches!((vendor, product), (0x2e8a, 0x000c) | (0x0d28, 0x0204) | (0x1fc9, 0x0143) | (0x03eb, 0x2111))
        || lamella_stlink::is_st_link(vendor, product)
}

/// Whether the bridge with the USB identity `usb` is opened with DTR and RTS asserted: a Raspberry
/// Pi Debug Probe's and an EDBG's, the two that pass the board's bytes to the computer only while DTR
/// is asserted. The Debug Probe's UART connector carries no reset line, and an EDBG holds its UART
/// pins tristated until DTR is asserted.
pub(crate) fn raises_lines(usb: Option<(u16, u16)>) -> bool {
    usb == Some((0x2e8a, 0x000c)) || usb == Some((0x03eb, 0x2111))
}

/// HELLO the device `target` names, and say what came back, or why nothing did.
///
/// It is opened as `--device` opens a device, by [`crate::deploy::open_named`], the one place that
/// knows how: a second copy of that rule here would be the one a listing's caller trusts.
fn ask(target: &str) -> Answer {
    asked(target, &|target| crate::deploy::open_named(target, IDENTIFY_TIMEOUT))
}

/// [`ask`], of the board `opening` opens, as a deploy opens and asks one
/// ([`lamella_wire_host::reopen::opened_and_asked`]): a board that resets under the HELLO is opened again.
fn asked<T: lamella_wire::Transport>(target: &str, opening: &dyn Fn(&str) -> Result<T, String>) -> Answer {
    match lamella_wire_host::reopen::opened_and_asked(target, 1, host_caps(), IDENTIFY_TIMEOUT, opening) {
        Ok((_, hello)) => answer_of(target, hello),
        Err(why) => Answer { board: None, status: CANNOT_OPEN, detail: why },
    }
}

/// The board the device `target` names answers as, by its HELLO, as a run takes it to bake for that
/// board ([`lamella_wire_host::boards::board_answering`]), or why there is none: the device could
/// not be opened, it did not answer, it answered as a board this build does not know, or its
/// firmware runs Python programs and no C# ones.
///
/// It is opened as `--device` opens a device, by [`crate::deploy::open_named`], and asked as
/// `--identify` asks, opened again if it resets under the HELLO.
pub(crate) fn board_of(target: &str) -> Result<String, String> {
    board_from(target, &|target| crate::deploy::open_named(target, IDENTIFY_TIMEOUT))
}

/// [`board_of`], of the board `opening` opens.
fn board_from<T: lamella_wire::Transport>(target: &str, opening: &dyn Fn(&str) -> Result<T, String>) -> Result<String, String> {
    let (_, hello) = lamella_wire_host::reopen::opened_and_asked(target, 1, host_caps(), IDENTIFY_TIMEOUT, opening)?;
    let negotiated = match hello {
        Ok(negotiated) => negotiated,
        Err(error) => return Err(format!("The device {target} did not say which board it is: {}", answer_of(target, Err(error)).detail)),
    };
    let model = negotiated.identity.product_model;
    if let Some(language) = lamella_wire_host::on_device::bundle_runtime_only(&negotiated)
        .and_then(lamella_wire_host::on_device::language_of_tier)
    {
        return Err(format!(
            "The device {target} answered as {}, whose firmware runs {language} programs, so no C# image can \
             be made for it.",
            answered_as(model)
        ));
    }
    lamella_wire_host::boards::board_answering(model).ok_or_else(|| {
        format!(
            "The device {target} answered as {}, which is no board this build knows, so no image can be made \
             for it. Name the board as LamellaTargetBoard in the project.",
            answered_as(model)
        )
    })
}

/// The board a device that answered a HELLO as product model `model` is, in the words `--identify`
/// gives it: the name its firmware reports, or, for a model this build does not know, that and the
/// number.
pub(crate) fn answered_as(model: u16) -> String {
    lamella_wire::product_model::name(model)
        .map_or_else(|| format!("a board this build does not know (product model {model})"), str::to_owned)
}

/// What the outcome of a HELLO says about the device that was asked.
fn answer_of(target: &str, hello: Result<Negotiated, lamella_wire::TransportError>) -> Answer {
    match hello {
        Ok(negotiated) => {
            let board = answered_as(negotiated.identity.product_model);
            Answer { board: Some(board), status: "Online", detail: render_identity(&negotiated) }
        }
        Err(lamella_wire::TransportError::VersionMismatch { target_min, target_max }) => Answer {
            board: None,
            status: "NeedsUpdate",
            detail: lamella_wire_host::version_mismatch(lamella_wire::PROTOCOL_VERSION, target_min, target_max),
        },
        Err(lamella_wire::TransportError::Refused { reason, .. }) => Answer {
            board: None,
            status: BUSY,
            detail: format!(
                "it answered and refused: {}",
                lamella_wire_host::on_device::describe_refusal(reason)
            ),
        },
        Err(error) => Answer {
            board: None,
            status: "Offline",
            detail: if lamella_wire_host::has_link_identity(target) {
                format!(
                    "no answer ({}) -- {}",
                    lamella_wire_host::link_failure(error),
                    lamella_wire_host::SILENT_WITH_FIRMWARE
                )
            } else {
                format!(
                    "no answer ({}) -- this is normal unless Lamella firmware is running on it",
                    lamella_wire_host::link_failure(error)
                )
            },
        },
    }
}

/// A row's status and description, as every form shows them: an `--identify` answer gives the
/// status it answered with, and [`described`] the words.
fn presented<'a>(one: &'a Attached, answer: Option<&'a Answer>) -> (&'a str, String) {
    (answer.map_or(ATTACHED, |answer| answer.status), described(one, answer))
}

/// A device's action and, when known, its own board name. Endpoints belong in the ID field.
/// A device that refused says why; one with no unique ID says why it cannot be selected.
fn described(one: &Attached, answer: Option<&Answer>) -> String {
    let unnamed = |what: &str| match one.facts.serial {
        None => format!("{what}; no USB serial number; cannot be selected uniquely"),
        Some(_) => format!("{what}; its USB serial number names another device too; cannot be selected uniquely"),
    };
    let firmware = names_lamella_firmware(one.facts.usb);
    let named_by_usb = board_named_by_usb(one);
    match one.kind {
        Kind::Probe => match (&one.id, &one.facts.serial) {
            (Some(_), Some(_))
                if one
                    .facts
                    .family
                    .is_some_and(|family| deploys_native_through(family, lamella_flash_routes::PROGRAMMING)) =>
            {
                NATIVE_DESCRIPTION.to_owned()
            }
            (Some(_), Some(_)) => WRITE_DESCRIPTION.to_owned(),
            (None, Some(_)) => unnamed("Debug probe"),
            (_, None) => "Probe with no USB serial number; cannot be selected uniquely".to_owned(),
        },
        Kind::Drive | Kind::Bootsel => one.description.clone(),
        Kind::Device if one.id.is_none() && firmware => {
            unnamed(&interpreter_description(named_by_usb, false))
        }
        Kind::Device if one.id.is_none() => unnamed(&one.description),
        Kind::Device => {
            if let Some(refused) = answer.filter(|answer| answer.status == BUSY) {
                return refused.detail.clone();
            }
            let board = match (answer.and_then(|answer| answer.board.as_deref()), named_by_usb) {
                (Some(said), Some(string)) if adds_a_note(string, said) => Some(string),
                (said, string) => said.or(string),
            };
            let bridge = one.facts.bridge_of.is_some() || is_probe_bridge(one.facts.usb);
            if board.is_some() || firmware || bridge {
                return interpreter_description(board, bridge);
            }
            let mut text = one.description.clone();
            if let Some(note) = &one.facts.note {
                text.push_str("  ");
                text.push_str(note);
            }
            text
        }
    }
}

/// Whether the board's name in a USB product string, `string`, is the board `said` names followed by a
/// note on the build, as `"SAM4S Xplained Pro, bank B"` is `"SAM4S Xplained Pro"`'s.
fn adds_a_note(string: &str, said: &str) -> bool {
    string.strip_prefix(said).is_some_and(|note| note.starts_with(", "))
}

/// The board a row's USB product string names, when the row is a board running Lamella firmware and the
/// string names a board. Whose ids they are decides first, so no other device's string is read this way.
fn board_named_by_usb(one: &Attached) -> Option<&str> {
    let product = one.facts.product.as_deref().filter(|_| names_lamella_firmware(one.facts.usb))?;
    lamella_wire_host::board_named_by_link(product)
}

/// Where a device row is reached: its port's name, or the ID of a board on its own USB.
fn endpoint(one: &Attached) -> &str {
    one.facts.port.as_deref().or(one.id.as_deref()).unwrap_or_default()
}

/// What the ID column shows for a row: its ID, or `-` for a row nothing names uniquely.
fn id_cell(one: &Attached) -> String {
    one.id.clone().unwrap_or_else(|| "-".to_owned())
}

/// The listing: the devices as .NET lists them -- an ID, a type, a status and a description, from
/// the `@(Devices)` item's identity and its `Type`, `Status` and `Description` -- and then the probes
/// and the drives, each under the word the option that takes it takes. `answers` holds, on the row of
/// the device `--identify` named, its answer.
///
/// **THE FIRST COLUMN OF THE DEVICES IS WHAT `--device` TAKES**, and nothing else is in that
/// table: a probe and a drive are written through, never run on, so their words are `--probe`'s
/// and `--volume`'s and they are listed apart.
fn render(attached: &[Attached], answers: &[Option<&Answer>]) -> String {
    let mut text = String::new();
    let rows = |kind: Kind| attached.iter().zip(answers).filter(move |(one, _)| one.kind == kind);
    let devices: Vec<Vec<String>> = rows(Kind::Device)
        .map(|(one, answer)| {
            let (status, mut description) = presented(one, *answer);
            if let Some(port) = &one.facts.port
                && (names_lamella_firmware(one.facts.usb) || is_probe_bridge(one.facts.usb)
                    || answer.is_some_and(|answer| answer.board.is_some()))
            {
                let _ = write!(description, " ({port})");
            }
            vec![id_cell(one), DEVICE_TYPE.to_owned(), status.to_owned(), description]
        })
        .collect();
    table(&mut text, &["ID", "TYPE", "STATUS", "DESCRIPTION"], &devices);
    for (kind, heading) in [(Kind::Probe, "PROBE"), (Kind::Drive, "DRIVE"), (Kind::Bootsel, "BOOTSEL")] {
        let listed: Vec<Vec<String>> =
            rows(kind).map(|(one, answer)| vec![id_cell(one), presented(one, *answer).1]).collect();
        if !text.is_empty() && !listed.is_empty() {
            text.push('\n');
        }
        table(&mut text, &[heading, "DESCRIPTION"], &listed);
    }
    let _ = write!(
        text,
        "\n{} attached. --device takes an ID; a board is written over a PROBE with --probe, or \
         through a DRIVE with --volume.\n",
        attached.len()
    );
    if attached.iter().any(|one| one.kind == Kind::Bootsel) {
        text.push_str(
            "A BOOTSEL ID is what lamella wifi takes, with the board after it: --device bootsel:<serial-number>/<board>.\n",
        );
    }
    text
}

/// The listing as JSON: the schema version, every row with its kind, type, status, description and
/// identifying details, and the vendor-class devices passed over.
fn render_json(
    attached: &[Attached],
    answers: &[Option<&Answer>],
    passed_over: &[lamella_probe::PassedOver],
) -> String {
    let hex = |value: u16| format!("{value:04x}");
    let rows: Vec<Value> = attached
        .iter()
        .zip(answers)
        .map(|(one, answer)| {
            let (status, description) = presented(one, *answer);
            json!({
                "id": one.id,
                "kind": one.kind.word(),
                "type": DEVICE_TYPE,
                "status": status,
                "description": description,
                "family": one.facts.family,
                "wire": one.facts.wire,
                "vid": one.facts.usb.map(|(vendor_id, _)| hex(vendor_id)),
                "pid": one.facts.usb.map(|(_, product_id)| hex(product_id)),
                "serial": one.facts.serial,
                "product": one.facts.product,
                "port": one.facts.port,
                "ports": one.facts.ports,
                "note": one.facts.note,
            })
        })
        .collect();
    let passed: Vec<Value> = passed_over
        .iter()
        .map(|device| {
            json!({
                "vid": hex(device.vendor_id),
                "pid": hex(device.product_id),
                "serial": device.serial,
                "product": device.product,
                "interface": device.interface_name,
            })
        })
        .collect();
    let document = json!({ "schema": SCHEMA, "devices": rows, "passed_over": passed });
    let mut text = serde_json::to_string_pretty(&document).unwrap_or_default();
    text.push('\n');
    text
}

/// The listing as an MSBuild project with two targets, for an SDK's `ComputeAvailableDevices` to read
/// through the `MSBuild` task's `TargetOutputs`. Every item carries `Type`, `Status` and
/// `Description`, the metadata `dotnet run --list-devices` reads, and never `RuntimeIdentifier`,
/// which `dotnet run` would apply to the whole build.
///
/// `LamellaProbes` returns one item per probe, named by its id, `probe:` and its USB serial number,
/// with `Kind`, `Family`, `Usb` and the serial number alone as `Serial`; a probe with no serial number
/// is left out, because nothing could name it.
///
/// `LamellaDevices` returns the devices a program can be sent to, each named by the id `--device`
/// takes: a board whose USB identity is Lamella firmware's own, and a debug probe's UART bridge, which
/// carries `Bridge="true"` because the board behind it is not identified. Each carries its `Endpoint`,
/// the port's name or the ID of a board on its own USB. A port of
/// any other identity is left out, as is everything a listing cannot name without opening it, or
/// without naming something else too.
///
/// Every item's `Model` says how a program runs there: `interpreter` on a device, which takes a
/// program to Lamella's firmware, and `native` through a probe, which writes the program as a native
/// image.
///
/// Every value is escaped by [`attribute`], so no device string can become a property, an item
/// list, a wildcard or a separator in the reader's build.
fn render_msbuild(attached: &[Attached]) -> String {
    let mut text = String::from(
        "<Project>\n  <!-- Written by the lamella devices command: what is attached to this computer. -->\n",
    );
    let _ = writeln!(
        text,
        "  <PropertyGroup>\n    <LamellaDevicesSchema>{SCHEMA}</LamellaDevicesSchema>\n  </PropertyGroup>"
    );
    text.push_str("  <Target Name=\"LamellaProbes\" Returns=\"@(LamellaProbe)\">\n    <ItemGroup>\n");
    for one in attached.iter().filter(|one| one.kind == Kind::Probe && one.facts.serial.is_some()) {
        let Some(id) = &one.id else { continue };
        let (status, description) = presented(one, None);
        let _ = write!(
            text,
            "      <LamellaProbe Include=\"{}\" Type=\"{}\" Status=\"{}\" Description=\"{}\" Kind=\"{}\"",
            attribute(id),
            attribute(DEVICE_TYPE),
            attribute(status),
            attribute(&description),
            attribute(one.kind.word()),
        );
        if let Some(family) = one.facts.family {
            let _ = write!(text, " Family=\"{}\"", attribute(family));
        }
        if let Some((vendor_id, product_id)) = one.facts.usb {
            let _ = write!(text, " Usb=\"{vendor_id:04x}:{product_id:04x}\"");
        }
        if let Some(serial) = &one.facts.serial {
            let _ = write!(text, " Serial=\"{}\"", attribute(serial));
        }
        let _ = writeln!(text, " Model=\"{NATIVE}\" />");
    }
    text.push_str("    </ItemGroup>\n  </Target>\n");
    text.push_str("  <Target Name=\"LamellaDevices\" Returns=\"@(LamellaDevice)\">\n    <ItemGroup>\n");
    for one in attached.iter().filter(|one| one.kind == Kind::Device) {
        let bridge = is_probe_bridge(one.facts.usb);
        let Some(id) = one.id.as_ref().filter(|_| bridge || names_lamella_firmware(one.facts.usb)) else {
            continue;
        };
        let (status, description) = presented(one, None);
        let _ = write!(
            text,
            "      <LamellaDevice Include=\"{}\" Type=\"{}\" Status=\"{}\" Description=\"{}\" Endpoint=\"{}\"",
            attribute(id),
            attribute(DEVICE_TYPE),
            attribute(status),
            attribute(&description),
            attribute(endpoint(one)),
        );
        if bridge {
            text.push_str(" Bridge=\"true\"");
        }
        if let Some(board) = board_named_by_usb(one) {
            let _ = write!(text, " Board=\"{}\"", attribute(board));
        }
        let _ = writeln!(text, " Model=\"{INTERPRETER}\" />");
    }
    text.push_str("    </ItemGroup>\n  </Target>\n</Project>\n");
    text
}

/// `text` as the value of one MSBuild attribute: each character MSBuild treats specially as its
/// `%XX` escape, then each character XML treats specially as a reference.
///
/// MSBuild's are `%`, `$`, `@`, `'`, `;`, `?` and `*`; left as they are, they would read as an item's
/// metadata, a property, an item list, part of a condition, a list separator or a wildcard. A
/// control character, which no device string should hold and an XML attribute cannot carry, becomes
/// a space.
pub(crate) fn attribute(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '%' | '$' | '@' | '\'' | ';' | '?' | '*' => {
                let _ = write!(out, "%{:02X}", u32::from(ch));
            }
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\u{fffe}' | '\u{ffff}' => out.push(' '),
            ch if ch.is_control() => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

/// Writes `text` to `path` whole or not at all: into a file beside it, then renamed over it, so a
/// reader never finds half a listing.
pub(crate) fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// `rows` under `headings`, each column as wide as its widest cell, the last unpadded. Nothing at
/// all when there are no rows: an empty table says nothing a reader needs.
fn table(text: &mut String, headings: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    let widths: Vec<usize> = (0..headings.len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain([headings[column].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut line = |cells: Vec<&str>| {
        let last = cells.len() - 1;
        for (column, cell) in cells.into_iter().enumerate() {
            if column == last {
                text.push_str(cell);
            } else {
                let _ = write!(text, "{cell:<width$}  ", width = widths[column]);
            }
        }
        text.push('\n');
    };
    line(headings.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
}

/// A generous host capability set to advertise on HELLO -- offering `PROFILE_CHIPID` so a target
/// that fills its chip identity sends it. The negotiated set is this intersected with the target's;
/// `--identify` prints the target's own set, which says what the board is.
fn host_caps() -> Capabilities {
    Capabilities(
        Capabilities::PROFILE_CHIPID
            | Capabilities::DEBUG_BASIC
            | Capabilities::BREAKPOINTS
            | Capabilities::STEPPING
            | Capabilities::REPL_RUN
            | Capabilities::BAKED_IMAGE
            | Capabilities::DEBUG_BOOT_DEPLOYED,
    )
}

/// Render a negotiated identity: the board, its target ABI, which firmware build is answering, the
/// chip's own identity, and one line per resident runtime
/// ([`lamella_wire_host::describe_runtime`]).
fn render_identity(negotiated: &Negotiated) -> String {
    let mut text = format!(
        "Lamella Link version {}, capabilities {:#010x}\n",
        negotiated.version, negotiated.target_caps.0
    );
    let identity = &negotiated.identity;
    let board = lamella_wire::product_model::name(identity.product_model)
        .unwrap_or("(a product_model this build does not recognize)");
    text.push_str(&format!("board {board} (product_model {})\n", identity.product_model));
    match lamella_wire::arch::name(identity.arch) {
        Some(name) => text.push_str(&format!("arch {name}\n")),
        None => text.push_str("arch: not reported by this firmware\n"),
    }
    if identity.firmware_version != [0, 0] {
        text.push_str(&format!(
            "firmware build day {} build {}\n",
            identity.firmware_version[0], identity.firmware_version[1]
        ));
    }
    if identity.chip_id_kind == lamella_wire::chip_id_kind::NONE {
        text.push_str("chip id: not reported by this firmware\n");
    } else {
        let hex: String = identity.chip_id.iter().map(|byte| format!("{byte:02x}")).collect();
        text.push_str(&format!("chip id (kind {}) {hex}\n", identity.chip_id_kind));
    }
    for surface in &identity.surfaces {
        text.push_str(&format!("resident runtime: {}\n", lamella_wire_host::describe_runtime(negotiated, surface)));
    }
    if let Some((tier, field)) = negotiated.unreadable_surface_version() {
        text.push_str(&format!(
            "WARNING: tier {tier} claims a resident library and reports no {field}. The firmware \
             could not read it, so this board cannot be version-compared against anything.\n"
        ));
    }
    text
}

/// What to print when nothing is attached that a program runs on or a board is written through.
///
/// It names what was enumerated and what a board has to do to appear, because the reader's next
/// move depends on which of several unrelated things happened, and the bare sentence tells them
/// none of it.
///
/// **THE MACHINE CAN SEE ITS USB WHEN THE RECORD HOLDS A DEVICE**, `saw_other_devices`, so "cannot see the
/// hardware" is said only when nothing at all was enumerated.
fn nothing_found(saw_other_devices: bool) -> String {
    const LOOKED_FOR: &str = "no boards or debug probes found.\n\n\
        looked for: debug probes, native-USB Lamella Link devices, and every serial port the operating\n\
        system reports. A board appears here as soon as it enumerates over USB -- it does NOT need Lamella\n\
        firmware on it";
    if saw_other_devices {
        return format!("{LOOKED_FOR}.\n\n");
    }
    format!(
        "{LOOKED_FOR}, so an empty list means the machine cannot see the hardware at all.\n\n\
         if a board IS plugged in: the commonest cause is a charge-only USB cable, which powers the\n\
         board and carries no data. A board held in a bootloader mode may also present as a disk\n\
         rather than as a port.\n"
    )
}

/// What a listing says of the devices the probe filter passed over, `all_devices` naming each.
///
/// **SAID EVERY RUN A DEVICE WAS PASSED OVER,** not only when it looks relevant. A probe this build did
/// not recognize is indistinguishable from one that is not plugged in -- and "not plugged in" is the
/// reading a person takes when their probe is missing from this list. Printing what it declined to show
/// is what makes the filter answerable to them.
fn passed_over_note(passed_over: &[lamella_probe::PassedOver], all_devices: bool) -> String {
    if passed_over.is_empty() {
        return String::new();
    }
    let mut note = format!(
        "{} other vendor-class device(s) attached are not debug probes. A CMSIS-DAP\n\
         interface names itself as one and these did not, so they are something else -- but if\n\
         a probe of yours is missing here, it may be among them.\n",
        passed_over.len()
    );
    if all_devices {
        for device in passed_over {
            note.push_str(&format!("  {device}\n"));
        }
    } else {
        note.push_str("  Pass --all-devices to list them.\n");
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a Pico 2 W whose firmware runs Python answers a HELLO with.
    fn python_ack() -> lamella_wire::HelloAck {
        let python = lamella_wire::Surface { tier: lamella_wire::msg::tier::PYTHON, ..lamella_wire::Surface::default() };
        lamella_wire::HelloAck {
            chosen: lamella_wire::PROTOCOL_VERSION,
            caps: Capabilities(Capabilities::BUNDLE | Capabilities::EXEC_NO_RESET),
            identity: lamella_wire::TargetIdentity {
                product_model: lamella_wire::product_model::PICO2_W,
                ..lamella_wire::TargetIdentity::default()
            }
            .with_surface(python),
            max_inbound_payload: Some(lamella_wire::MAX_PAYLOAD as u16),
            image_formats: Some(vec![lamella_py_bytecode::BUNDLE_FORMAT_VERSION]),
        }
    }

    /// A Pico 2 W on its own USB whose firmware runs Python: behind the first handle it resets at the
    /// HELLO, to take back the program it runs, and leaves the bus; behind a later one it is back, and
    /// answers.
    struct TakesItsProgramBack {
        first: bool,
        wire: lamella_wire::MemTransport,
    }

    impl lamella_wire::Transport for TakesItsProgramBack {
        fn send(&mut self, msg_type: u8, seq: u16, _payload: &[u8]) -> Result<(), lamella_wire::TransportError> {
            if !self.first && msg_type == lamella_wire::msg::HELLO {
                let mut board = lamella_wire::MemTransport::new();
                lamella_wire::Transport::send(&mut board, lamella_wire::msg::HELLO_ACK, seq, &python_ack().encode())?;
                self.wire.feed(&board.take_sent());
            }
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<lamella_wire::Frame>, lamella_wire::TransportError> {
            if self.first {
                return Err(lamella_wire::TransportError::Carrier);
            }
            lamella_wire::Transport::poll(&mut self.wire)
        }
    }

    /// **`--identify` OPENS AGAIN A BOARD THAT RESET UNDER ITS HELLO, AND ASKS AGAIN**, as a deploy and
    /// a run do: a board that runs Python takes back the program it runs by resetting, and comes back
    /// serving.
    #[test]
    fn identify_opens_again_a_board_that_reset_under_its_hello() {
        let opened = std::cell::Cell::new(0);
        let opening = |_: &str| {
            opened.set(opened.get() + 1);
            Ok(TakesItsProgramBack { first: opened.get() == 1, wire: lamella_wire::MemTransport::new() })
        };
        let answer = asked("usb:39e9:0001:D4C3", &opening);
        assert_eq!(answer.status, "Online", "{}", answer.detail);
        assert_eq!(answer.board.as_deref(), Some("Raspberry Pi Pico 2 W"));
        assert_eq!(opened.get(), 2, "it was opened again, once");
    }

    /// **THE C# DEBUG BUILD MAKES NO IMAGE FOR A BOARD WHOSE FIRMWARE RUNS PYTHON**: it asks the device
    /// which board to bake for, and that board runs no C# program.
    #[test]
    fn the_debug_build_makes_no_image_for_a_board_that_runs_python() {
        let opening = |_: &str| Ok(TakesItsProgramBack { first: false, wire: lamella_wire::MemTransport::new() });
        let refused = board_from("usb:39e9:0001:D4C3", &opening).expect_err("no C# image for a Python board");
        assert_eq!(
            refused,
            "The device usb:39e9:0001:D4C3 answered as Raspberry Pi Pico 2 W, whose firmware runs Python programs, \
             so no C# image can be made for it."
        );
    }

    /// **AN IDENTIFIED BOARD KEEPS THE NOTE ITS USB STRING ADDS TO ITS NAME** when its answer names the
    /// same board, so a SAM4S Xplained Pro running from its second bank is listed as one, asked or not.
    #[test]
    fn an_identified_board_keeps_the_note_its_usb_string_adds() {
        let seen = |product: &str| BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: Some("A0000000000000C1".to_owned()),
            product: Some(product.to_owned()),
        };
        let (attached, _) = assemble(Vec::new(), Vec::new(), vec![seen("Lamella Link (SAM4S Xplained Pro, bank B)")], &[]);
        let listed = "SAM4S Xplained Pro, bank B: deploy to interpreter";
        assert_eq!(described(&attached[0], None), listed);
        let answered = Answer { board: Some("SAM4S Xplained Pro".to_owned()), status: "Online", detail: String::new() };
        assert_eq!(described(&attached[0], Some(&answered)), listed);
        let (pico, _) = assemble(Vec::new(), Vec::new(), vec![seen("Lamella Link (Raspberry Pi Pico 2 W)")], &[]);
        let near = Answer { board: Some("Raspberry Pi Pico 2".to_owned()), status: "Online", detail: String::new() };
        assert_eq!(
            described(&pico[0], Some(&near)),
            "Raspberry Pi Pico 2: deploy to interpreter",
            "a board whose name merely begins the string's is another board"
        );
    }

    /// **A BOARD WHOSE FIRMWARE RUNS PYTHON IS LISTED BY ITS BOARD's NAME ALONE**, asked or not: its USB
    /// string names the board as a C# firmware's does, and its answer names the board and not the build.
    /// What it runs is in `--identify`'s detail, from the HELLO.
    #[test]
    fn a_board_whose_firmware_runs_python_is_listed_by_its_boards_name() {
        let seen = BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: Some("A0000000000000C1".to_owned()),
            product: Some("Lamella Link (Raspberry Pi Pico 2 W)".to_owned()),
        };
        let (attached, _) = assemble(Vec::new(), Vec::new(), vec![seen], &[]);
        let listed = "Raspberry Pi Pico 2 W: deploy to interpreter";
        assert_eq!(described(&attached[0], None), listed);
        let opening = |_: &str| Ok(TakesItsProgramBack { first: false, wire: lamella_wire::MemTransport::new() });
        let answered = asked("usb:39e9:0001:A0000000000000C1", &opening);
        assert_eq!(answered.board.as_deref(), Some("Raspberry Pi Pico 2 W"), "{}", answered.detail);
        assert_eq!(described(&attached[0], Some(&answered)), listed);
        assert!(answered.detail.contains("\nresident runtime: Python, image format "), "{}", answered.detail);
    }

    /// **`--identify` NAMES EACH RUNTIME A BOARD HOLDS AND THE IMAGE FORMAT IT LOADS**, and gives the
    /// managed library's fields for the C# runtime alone: no other runtime carries one, and its zeros
    /// read as a version.
    #[test]
    fn identify_names_each_runtime_and_the_image_format_it_loads() {
        let crossed = |ack: &lamella_wire::HelloAck| lamella_wire::HelloAck::decode(&ack.encode()).expect("it decodes");
        assert_eq!(crossed(&python_ack()), python_ack(), "the Python board's answer survives the wire");
        let mut ack = python_ack();
        ack.image_formats = Some(vec![lamella_wire::image_format::PRE_RELEASE | 1]);
        let python = render_identity(&lamella_wire::host_finish(&crossed(&ack), host_caps()));
        assert!(python.contains("\nresident runtime: Python, image format 0x8001 (pre-release 1)\n"), "{python}");
        assert!(python.contains(&format!("capabilities {:#010x}\n", ack.caps.0)), "the board's own: {python}");
        assert!(!python.contains("library"), "{python}");
        let cil = lamella_wire::Surface { tier: lamella_wire::msg::tier::CIL, abi: 3, ..lamella_wire::Surface::default() };
        ack.identity = lamella_wire::TargetIdentity::default().with_surface(cil);
        ack.image_formats = None;
        let csharp = render_identity(&lamella_wire::host_finish(&ack, host_caps()));
        assert!(
            csharp.contains("\nresident runtime: C#, abi 3 hash 0x0000000000000000 library 0.0.0.0 build 0.0.0.0\n"),
            "a board that states no format is given none: {csharp}"
        );
        ack.image_formats = Some(vec![2]);
        let production = render_identity(&lamella_wire::host_finish(&ack, host_caps()));
        assert!(production.contains(" build 0.0.0.0, image format 0x0002\n"), "{production}");
        ack.image_formats = Some(vec![lamella_wire::image_format::LOADS_NONE]);
        let none = render_identity(&lamella_wire::host_finish(&ack, host_caps()));
        assert!(none.contains(" build 0.0.0.0, loads no image\n"), "{none}");
    }

    #[test]
    fn a_devices_description_names_the_board_and_action_without_repeating_its_id() {
        let attached = Attached {
            id: Some("usb:39e9:0001:WORDING-MARKER".to_owned()),
            kind: Kind::Device,
            description: String::new(),
            facts: Facts {
                usb: Some((lamella_wire::usb::VID, lamella_wire::usb::PID)),
                product: Some("Lamella Link (Pimoroni Pico Plus 2)".to_owned()),
                ..Facts::default()
            },
        };
        assert_eq!(described(&attached, None), "Pimoroni Pico Plus 2: deploy to interpreter");
    }

    #[test]
    fn a_probe_and_its_bridge_describe_the_action_without_claiming_a_board() {
        let (attached, _) = assemble(vec![cmsis_dap(Some("BRIDGE-MARKER"))], vec![], vec![], &[port("COM78", Some("BRIDGE-MARKER"))]);
        let probe = attached.iter().find(|one| one.kind == Kind::Probe).unwrap();
        let bridge = attached.iter().find(|one| one.kind == Kind::Device).unwrap();
        assert_eq!(described(probe, None), "Debug probe, Unknown board: deploy as native (AOT)");
        assert_eq!(described(bridge, None), "Unknown board behind a debug probe: deploy to interpreter");
    }

    #[test]
    fn the_project_listing_accepts_framework_board_and_repeated_rhu_routes() {
        let words = ["--json", "--framework", "net11.0", "--board", "raspberrypi-pico-2", "--route", "probe:raspberrypi-pico-2", "--route", "emulator:raspberrypi-pico-2:mps2-an505:true"];
        let args: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let parsed = args::parse(&args, &spec(&args)).expect("the complete project listing is an internal form");
        assert_eq!(form(&parsed).unwrap(), Form::Json);
    }

    /// The target grammar this listing PRINTS has to be the grammar the transports PARSE. They are
    /// separate crates, so nothing but a test holds them together -- and a target string that does
    /// not round-trip sends the reader to a board that cannot be opened by the name we gave them.
    #[test]
    fn every_printed_target_shape_classifies_as_the_carrier_it_names() {
        use lamella_wire_host::{TargetKind, classify_target};
        assert_eq!(classify_target("usb:39e9:0001:ABC123"), TargetKind::Usb);
        assert_eq!(classify_target("usb:39e9:0001"), TargetKind::Usb);
        assert_eq!(classify_target("usb-serial:ABC123"), TargetKind::Serial);
        assert_eq!(classify_target("COM8"), TargetKind::Serial);
        assert_eq!(classify_target("/dev/ttyACM0"), TargetKind::Serial);
    }

    fn port(name: &str, serial: Option<&str>) -> lamella_wire_host::SerialPortDesc {
        lamella_wire_host::SerialPortDesc {
            port: name.to_owned(),
            vid: Some(0x1fc9),
            pid: Some(0x0143),
            serial_number: serial.map(str::to_owned),
            product: None,
        }
    }

    /// A row with no identifying details, as the table tests need.
    fn row(id: &str, kind: Kind, description: &str) -> Attached {
        Attached { id: Some(id.to_owned()), kind, description: description.to_owned(), facts: Facts::default() }
    }

    /// **THE SDK IS OFFERED LAMELLA's OWN IDENTITY AND THE PROBES' UART BRIDGES.** A generic USB-UART
    /// chip, a board's own bridge and a port with no USB identity are not offered; the bridges of a
    /// Debug Probe and an EDBG are the two opened with DTR and RTS up.
    #[test]
    fn the_sdk_is_offered_lamella_firmware_and_the_probe_bridges() {
        assert!(names_lamella_firmware(Some((lamella_wire::usb::VID, lamella_wire::usb::PID))));
        assert!(
            !names_lamella_firmware(Some((lamella_wire::usb::VID + 1, lamella_wire::usb::PID))),
            "another vendor's device with this product number"
        );
        for (usb, what) in [
            ((0x2e8a, 0x000c), "a Raspberry Pi Debug Probe"),
            ((0x0d28, 0x0204), "a DAPLink"),
            ((0x1fc9, 0x0143), "an MCU-Link"),
            ((0x0483, 0x374b), "an ST-LINK/V2-1"),
            ((0x0483, 0x374e), "an STLINK-V3"),
            ((0x03eb, 0x2111), "an EDBG"),
        ] {
            assert!(is_probe_bridge(Some(usb)), "{what} is a probe's bridge");
        }
        for (usb, what) in [
            ((0x0403, 0x6001), "an FTDI bridge"),
            ((0x1a86, 0x7523), "a CH340"),
            ((0x10c4, 0xea60), "a CP210x"),
            ((0x2341, 0x0043), "an Arduino Uno's 16U2"),
            ((0x303a, 0x1001), "an Espressif USB-Serial-JTAG"),
            ((0x2e8a, 0x000a), "an RP2040 running other firmware"),
        ] {
            assert!(!is_probe_bridge(Some(usb)) && !names_lamella_firmware(Some(usb)), "{what} is not offered");
        }
        assert!(!is_probe_bridge(None) && !names_lamella_firmware(None), "a port with no USB identity is not offered");
        assert!(raises_lines(Some((0x2e8a, 0x000c))), "a Debug Probe's bridge is opened with DTR and RTS up");
        assert!(raises_lines(Some((0x03eb, 0x2111))), "and an EDBG's");
        for usb in [(0x0d28, 0x0204), (0x1fc9, 0x0143), (0x0483, 0x374b), (0x0403, 0x6001), (lamella_wire::usb::VID, lamella_wire::usb::PID)] {
            assert!(!raises_lines(Some(usb)), "{usb:04x?} is opened with both lines down");
        }
    }

    /// **ONLY THE DEVICE NAMED IS ANSWERED, ON THE ROW LISTED UNDER ITS ID**; every other row keeps
    /// what the operating system reported, and a name no row carries answers on none of them.
    #[test]
    fn only_the_device_named_is_answered() {
        let attached = [
            row("usb-serial:E6640000000000A1", Kind::Device, "COM75  Debugprobe on Pico (CMSIS-DAP)  (2e8a:000c)"),
            row("COM5", Kind::Device, "COM5  USB Serial Port  (0403:6001)"),
        ];
        let answer = Answer { board: Some("Raspberry Pi Pico 2 W".to_owned()), status: "Online", detail: String::new() };
        let answers = answered_rows(&attached, Some("COM5"), Some(&answer));
        assert!(answers[0].is_none() && answers[1].is_some(), "the named row alone");
        assert!(answered_rows(&attached, Some("COM9"), Some(&answer)).iter().all(Option::is_none));
        assert!(answered_rows(&attached, None, None).iter().all(Option::is_none), "a listing answers nothing");
    }

    /// A CMSIS-DAP v2 probe as the probe layer reports one.
    fn cmsis_dap(serial: Option<&str>) -> ProbeSeen {
        ProbeSeen {
            vendor_id: 0x2e8a,
            product_id: 0x000c,
            serial: serial.map(str::to_owned),
            product: Some("Debugprobe on Pico (CMSIS-DAP)".to_owned()),
            wire: "bulk-v2",
            behind: None,
        }
    }

    /// A vendor-class device the CMSIS-DAP filter declined.
    fn declined(vendor_id: u16, product_id: u16, serial: &str, product: &str) -> lamella_probe::PassedOver {
        lamella_probe::PassedOver {
            vendor_id,
            product_id,
            serial: Some(serial.to_owned()),
            product: Some(product.to_owned()),
            interface_name: Some("ST-Link Debug".to_owned()),
            port_id: None,
        }
    }

    /// **A LISTING WITH NOTHING ELSE TO SHOW STILL SHOWS WHAT IT PASSED OVER,** and a machine that just
    /// enumerated a device is never told it cannot see the hardware.
    #[test]
    fn with_only_a_passed_over_device_attached_the_record_is_shown_and_the_machine_is_not_blamed() {
        let others = [declined(0x1b1c, 0x1c11, "NOTAPROBE01", "USB API")];
        let said = nothing_found(true);
        assert!(said.contains("no boards or debug probes found"), "{said}");
        assert!(!said.contains("cannot see the hardware"), "{said}");
        let note = passed_over_note(&others, false);
        assert!(note.starts_with("1 other vendor-class device(s)"), "{note}");
        assert!(note.contains("Pass --all-devices"), "{note}");
        assert!(!note.contains("1b1c:1c11"), "{note}");
        let note = passed_over_note(&others, true);
        assert!(note.contains("1b1c:1c11") && note.contains("USB API"), "{note}");
        assert!(!note.contains("Pass --all-devices"), "{note}");
        assert_eq!(passed_over_note(&[], true), "");
        assert!(nothing_found(false).contains("cannot see the hardware"), "nothing at all was enumerated");
    }

    /// **NAMING A DEVICE THAT IS NOT A PROBE SAYS WHAT IT IS,** in place of "no attached probe has that
    /// serial", which sends a reader looking for a cable. A probe reporting the serial answers first, and
    /// a serial nothing reports is left to the refusal that lists what is attached.
    #[test]
    fn a_serial_named_on_a_device_the_filter_passed_over_says_what_that_device_is() {
        let probe = ProbeFound {
            serial: Some("E6610000000000B2".to_owned()),
            description: "Debug Probe (CMSIS-DAP)".to_owned(),
            usb: (0x2e8a, 0x000c),
            ports: Vec::new(),
        };
        let others = [declined(0x1b1c, 0x1c11, "NOTAPROBE01", "USB API")];
        let said = named_device_is_no_probe("notaprobe01", std::slice::from_ref(&probe), &others).expect("it names the device");
        assert!(said.contains("is not a debug probe"), "{said}");
        assert!(said.contains("1b1c:1c11") && said.contains("USB API"), "{said}");
        assert!(said.contains("--all-devices"), "{said}");
        assert_eq!(named_device_is_no_probe("E6610000000000B2", std::slice::from_ref(&probe), &others), None);
        assert_eq!(named_device_is_no_probe("NOSUCHSERIAL", &[probe], &others), None);
    }

    /// An MCU-Link presents two virtual COM ports under one USB serial number, so
    /// `usb-serial:<that number>` resolves to two ports and the resolver refuses it. Printing it
    /// anyway would give the reader a target that cannot be opened -- and they would go looking at
    /// the board.
    #[test]
    fn a_serial_number_shared_by_two_ports_is_not_printed_as_a_target() {
        let all = vec![
            port("COM11", Some("PROBEALPHA001")),
            port("COM76", Some("PROBEALPHA001")),
            port("COM8", Some("SERIAL0000000001")),
            port("COM3", None),
        ];

        let (target, note) = serial_target(&all[0], &all);
        assert_eq!(target, "COM11", "the shared serial cannot address one port");
        assert!(note.expect("it explains itself").contains("2 ports"), "and says how many");

        let (target, note) = serial_target(&all[2], &all);
        assert_eq!(target, "usb-serial:SERIAL0000000001", "a unique serial is the stable handle");
        assert!(note.is_none(), "and needs no explanation");

        let (target, note) = serial_target(&all[3], &all);
        assert_eq!(target, "COM3", "a port with no serial has only its name");
        assert!(note.is_none());
    }

    /// **A REFUSAL READS AS A REFUSAL, NAMING THE REASON THE BOARD GAVE**, and silence as silence,
    /// with what the carrier said. A board that refuses because another carrier holds its session is
    /// running Lamella firmware, which the sentence for silence says it is not.
    #[test]
    fn an_identify_refusal_is_an_answer_and_says_why() {
        let refused = answer_of("COM7", Err(lamella_wire::TransportError::Refused {
            reason: lamella_wire::error::SESSION_HELD,
            msg_type: lamella_wire::msg::HELLO,
            holder: Some(2),
        }));
        assert_eq!((refused.status, refused.board.as_deref()), ("Busy", None));
        assert!(
            refused.detail.starts_with("it answered and refused: another connection already holds the board's debug session"),
            "{}",
            refused.detail
        );

        let silent = answer_of("COM7", Err(lamella_wire::TransportError::Closed));
        assert_eq!(silent.status, "Offline");
        assert_eq!(
            silent.detail,
            "no answer (nothing came back in time, or the connection closed) -- this is normal unless Lamella firmware \
             is running on it"
        );
    }

    /// **A SILENT BOARD ON LAMELLA LINK's OWN USB IDENTITY HAS FIRMWARE**: only Lamella's firmware
    /// enumerates as one, so its silence is said as its program's, the way `deploy` and the MCP say
    /// it, and a device of any other identity is said as before.
    #[test]
    fn a_silent_board_of_the_link_identity_is_not_said_to_lack_firmware() {
        let link = answer_of("usb:39e9:0001:0123456789ABCDEF", Err(lamella_wire::TransportError::Closed));
        assert_eq!(link.status, "Offline");
        assert!(link.detail.contains(lamella_wire_host::SILENT_WITH_FIRMWARE), "{}", link.detail);
        assert!(!link.detail.contains("unless Lamella firmware is running"), "{}", link.detail);
        let other = answer_of("usb:2e8a:000c:FEDCBA9876543210", Err(lamella_wire::TransportError::Closed));
        assert!(other.detail.ends_with("this is normal unless Lamella firmware is running on it"), "{}", other.detail);
    }

    /// **THE DEVICES ARE LISTED AS .NET LISTS THEM, AND ONLY THEY ARE IN THAT TABLE.** Each device
    /// row opens with the word `--device` takes, then its type and status; an answer to
    /// `--identify` names the board and how it answered; probes and drives are listed apart, under
    /// the words their own options take.
    #[test]
    fn devices_are_listed_as_dotnet_lists_them_and_probes_and_drives_apart() {
        let mut probe = row("probe:PROBE00001", Kind::Probe, "Debugprobe on Pico (CMSIS-DAP)");
        probe.facts.serial = Some("PROBE00001".to_owned());
        probe.facts.family = Some(CMSIS_DAP);
        let attached = [
            row("usb:39e9:0001:SERIAL0000000001", Kind::Device, "Lamella Link device"),
            row("COM8", Kind::Device, "COM8  USB Serial Device  (2e8a:000a)"),
            probe,
            row("D:\\", Kind::Drive, "RP2350  HALTED in its bootloader, waiting for an image"),
        ];
        let online = Answer { board: Some("Raspberry Pi Pico 2 W".to_owned()), status: "Online", detail: String::new() };
        let offline = Answer { board: None, status: "Offline", detail: String::new() };
        let answers = [Some(&online), Some(&offline), None, None];

        let text = render(&attached, &answers);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("ID ") && lines[0].ends_with("STATUS   DESCRIPTION"), "{text}");
        let type_column = lines[0].find("TYPE").expect("a TYPE column");
        assert!(lines[1].starts_with("usb:39e9:0001:SERIAL0000000001  Device  Online"), "{text}");
        assert!(
            lines[1].ends_with("Raspberry Pi Pico 2 W: deploy to interpreter"),
            "the board it answered as: {text}"
        );
        assert!(lines[2].starts_with("COM8 ") && lines[2].contains("Device  Offline"), "{text}");
        assert!(lines[2].ends_with("COM8  USB Serial Device  (2e8a:000a)"), "the OS's words, unanswered: {text}");
        for device in &lines[1..3] {
            assert_eq!(device.find("Device"), Some(type_column), "the columns line up: {text}");
        }
        assert_eq!(lines[3], "", "a probe is no device: {text}");
        assert!(lines[4].starts_with("PROBE ") && lines[5].starts_with("probe:PROBE00001  "), "{text}");
        assert!(lines[5].ends_with("  Debug probe, Unknown board: deploy as native (AOT)"), "{text}");
        assert_eq!(lines[6], "", "{text}");
        assert!(lines[7].starts_with("DRIVE ") && lines[8].starts_with("D:\\ "), "{text}");
        assert!(text.contains("4 attached. --device takes an ID"), "{text}");
        assert!(text.lines().all(|line| line == line.trim_end()), "no padding after the last column: {text}");

        let unasked = render(&attached[..1], &[None]);
        assert!(unasked.lines().nth(1).is_some_and(|line| line.contains("Device  Connected  Lamella Link device")), "{unasked}");
        assert!(
            !unasked.lines().any(|line| line.starts_with("PROBE") || line.starts_with("DRIVE")),
            "an empty table is not printed: {unasked}"
        );
    }

    /// **A DEVICE NAMED TO `--identify` THAT IS NOT ATTACHED IS REFUSED BY NAME**: no row has it as
    /// its ID or as its port's name, and it could not be opened. One the listing names, and one that
    /// opened, are answered as they answered.
    #[test]
    fn a_device_named_that_is_not_attached_is_refused_by_name() {
        let mut bridge = row("usb-serial:E6640000000000A1", Kind::Device, "COM75  USB Serial Device (COM75)  (2e8a:000c)");
        bridge.facts.port = Some("COM75".to_owned());
        let attached = [bridge];
        let missing = Answer { board: None, status: CANNOT_OPEN, detail: "COM999 is not attached.".to_owned() };
        assert_eq!(
            absent(&attached, "COM999", &missing).as_deref(),
            Some("lamella devices: COM999 is not attached, so nothing was identified.\nTry: lamella devices")
        );
        let refused = Answer { board: None, status: CANNOT_OPEN, detail: "cannot open tcp:192.0.2.1:14825: Closed.".to_owned() };
        assert_eq!(
            absent(&[], "tcp:192.0.2.1:14825", &refused).as_deref(),
            Some(
                "lamella devices: tcp:192.0.2.1:14825 is not attached, so nothing was identified.\n\
                 cannot open tcp:192.0.2.1:14825: Closed.\nTry: lamella devices"
            ),
            "and says why the open failed where that is not the reason"
        );
        assert!(absent(&[], "COM999", &missing).is_some(), "with nothing attached at all, too");
        assert_eq!(absent(&attached, "com75", &missing), None, "a port the listing names is attached");
        assert_eq!(absent(&attached, "usb-serial:e6640000000000a1", &missing), None, "and so is a row named by its ID");
        let silent = Answer { board: None, status: "Offline", detail: String::new() };
        assert_eq!(absent(&[], "tcp:192.0.2.1:14825", &silent), None, "a device that opened was there to ask");
    }

    /// **A PROBE OR A DRIVE NAMED TO `--identify` IS REFUSED BEFORE ANYTHING IS ASKED**: neither is
    /// a device a program runs on. An attached probe's refusal names its UART bridge, where the
    /// board wired to it answers, by the ID the listing gives the bridge; a probe ID no attached
    /// probe carries is not attached. A device, named by its ID or its port, is asked.
    #[test]
    fn a_probe_or_a_drive_named_to_identify_is_refused_and_a_probe_names_its_bridge() {
        let pico_probe = "Debugprobe on Pico (CMSIS-DAP)";
        let mut probe = row("probe:E6640000000000A1", Kind::Probe, pico_probe);
        probe.facts.serial = Some("E6640000000000A1".to_owned());
        let com75 = "COM75  USB Serial Device (COM75)  (2e8a:000c)";
        let mut bridge = row("usb-serial:E6640000000000A1", Kind::Device, com75);
        bridge.facts.port = Some("COM75".to_owned());
        bridge.facts.bridge_of = Some("E6640000000000A1".to_owned());
        let mut lone = row("probe:E6610000000000B2", Kind::Probe, pico_probe);
        lone.facts.serial = Some("E6610000000000B2".to_owned());
        let halted = "RP2350  HALTED in its bootloader, waiting for an image";
        let drive = row("D:\\", Kind::Drive, halted);
        let attached = [probe, bridge, lone, drive];

        let with_bridge = "is a debug probe, and --identify asks a board running Lamella\n\
                           firmware, never a probe. The board wired to this probe answers on the \
                           probe's UART bridge:\n  lamella devices --identify \
                           usb-serial:E6640000000000A1";
        for named in ["probe:E6640000000000A1", "PROBE:e6640000000000a1/raspberrypi-pico-2"] {
            assert_eq!(
                not_asked(&attached, named),
                Some(format!("lamella devices: {named} {with_bridge}")),
                "the probe, by its ID or a run target's, in either case"
            );
        }
        assert_eq!(
            not_asked(&attached, "probe:E6610000000000B2").as_deref(),
            Some(
                "lamella devices: probe:E6610000000000B2 is a debug probe, and --identify asks a \
                 board running Lamella\nfirmware, never a probe. No UART bridge of this probe is \
                 attached, so ask the board on its own USB\nport, or on the serial port its \
                 console is wired to.\nTry: lamella devices"
            )
        );
        assert_eq!(
            not_asked(&attached, "d:\\").as_deref(),
            Some(
                "lamella devices: d:\\ is a drive, which takes an image by having one copied to \
                 it, so nothing there\nanswers --identify.\nTry: lamella devices"
            )
        );
        assert_eq!(
            not_asked(&attached, "probe:NOSUCHPROBE0000").as_deref(),
            Some(
                "lamella devices: probe:NOSUCHPROBE0000 is not attached, so nothing was \
                 identified.\nTry: lamella devices"
            ),
            "a probe ID nothing carries, which is never opened as a port's name"
        );
        let asked = |named: &str| not_asked(&attached, named);
        assert_eq!(asked("usb-serial:E6640000000000A1"), None, "the bridge is asked");
        assert_eq!(asked("COM75"), None, "and so is any port, by its name");
        assert_eq!(asked("COM999"), None, "one not listed is asked, then `absent` refuses it");
    }

    /// **EVERY ID THE LISTING PRINTS NAMES ONE THING, IN CANONICAL SPELLING, AND PASTES BACK
    /// UNCHANGED**: a device's ID is a target `--device` takes and reaches that row's device, and a
    /// probe's is the name `--probe` takes for that probe. A row nothing names uniquely -- two boards
    /// with no USB serial under one USB identity, a probe with no serial, two probes with one serial
    /// -- is listed with no ID, in the table, the JSON and the MSBuild form alike.
    #[test]
    fn every_id_the_listing_prints_is_printed_once_and_pastes_back() {
        use lamella_wire_host::{TargetKind, classify_target, parse_usb_target};
        let serial_port = |name: &str, usb: (u16, u16), serial: Option<&str>| lamella_wire_host::SerialPortDesc {
            port: name.to_owned(),
            vid: Some(usb.0),
            pid: Some(usb.1),
            serial_number: serial.map(str::to_owned),
            product: None,
        };
        let board = |serial: Option<&str>| BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: serial.map(str::to_owned),
            product: Some("Lamella Link".to_owned()),
        };
        let ports = [
            serial_port("COM75", (0x2e8a, 0x000c), Some("E6640000000000A1")),
            serial_port("COM11", (0x1fc9, 0x0143), Some("PROBEALPHA001")),
            serial_port("COM76", (0x1fc9, 0x0143), Some("PROBEALPHA001")),
            serial_port("COM3", (0x0403, 0x6001), None),
        ];
        let probes =
            vec![cmsis_dap(Some("E6640000000000A1")), cmsis_dap(None), cmsis_dap(Some("TWIN0001")), cmsis_dap(Some("twin0001"))];
        let boards = vec![board(Some("A0000000000000B1")), board(None), board(None)];
        let (attached, _) = assemble(probes, Vec::new(), boards, &ports);

        let ids: Vec<&str> = attached.iter().filter_map(|one| one.id.as_deref()).collect();
        for id in &ids {
            assert_eq!(ids.iter().filter(|other| other.eq_ignore_ascii_case(id)).count(), 1, "{id} names one row: {ids:?}");
        }
        assert_eq!(
            ids,
            [
                "probe:E6640000000000A1",
                "usb:39e9:0001:A0000000000000B1",
                "usb-serial:E6640000000000A1",
                "COM11",
                "COM76",
                "COM3"
            ],
            "the two boards with no serial and the three probes nothing names uniquely have none"
        );
        for one in &attached {
            let Some(id) = one.id.as_deref() else {
                assert!(described(one, None).ends_with("cannot be selected uniquely"), "{}", described(one, None));
                continue;
            };
            let scheme = id.split_once(':').map_or("", |(scheme, _)| scheme);
            assert_eq!(scheme, scheme.to_ascii_lowercase(), "{id}: the scheme is lowercase");
            match (one.kind, classify_target(id)) {
                (Kind::Probe, _) => {
                    assert_eq!(Some(lamella_probe_core::selection::serial_named(id)), one.facts.serial.as_deref(), "{id}");
                }
                (Kind::Device, TargetKind::Usb) => {
                    let (vid, pid, serial) = parse_usb_target(id);
                    assert_eq!((Some((vid, pid)), serial.as_deref()), (one.facts.usb, one.facts.serial.as_deref()), "{id}");
                    assert!(id.starts_with(&format!("usb:{vid:04x}:{pid:04x}")), "{id}: the ids are four lowercase hex digits");
                }
                (Kind::Device, TargetKind::Serial) => {
                    assert_eq!(crate::ports::resolve(id, &ports).as_deref(), Ok(one.facts.port.as_deref().unwrap_or_default()), "{id}");
                }
                (kind, target) => panic!("{id} is a {kind:?} row whose ID reads as {target:?}"),
            }
        }

        let answers = vec![None; attached.len()];
        let table = render(&attached, &answers);
        let first_cells: Vec<&str> =
            table.lines().filter_map(|line| line.split("  ").next()).filter(|cell| !cell.is_empty()).collect();
        for id in &ids {
            assert_eq!(first_cells.iter().filter(|cell| cell == &id).count(), 1, "{id} is in the table once:\n{table}");
        }
        let document: Value = serde_json::from_str(&render_json(&attached, &answers, &[])).expect("JSON");
        let listed: Vec<Option<&str>> =
            document["devices"].as_array().expect("rows").iter().map(|row| row["id"].as_str()).collect();
        assert_eq!(listed, attached.iter().map(|one| one.id.as_deref()).collect::<Vec<_>>(), "the JSON's IDs are the rows'");
        for item in render_msbuild(&attached).lines().filter_map(|line| line.split("Include=\"").nth(1)) {
            let included = item.split('"').next().unwrap_or_default();
            assert!(ids.contains(&included), "the MSBuild form offers {included}, which the listing does not name");
        }
    }

    /// A carrier this build was compiled without must be reported as such rather than as a board
    /// that would not answer -- so the listing knows which carriers it actually has.
    #[test]
    fn the_build_declares_the_carriers_it_can_open() {
        let carriers = lamella_wire_host::available_carriers();
        assert!(carriers.contains(&"serial"), "the listing enumerates serial ports: {carriers:?}");
        assert!(carriers.contains(&"usb"), "and native-USB boards: {carriers:?}");
    }

    /// **THE EMPTY CASE IS THE ONE MOST READERS WILL SEE FIRST**, and it must not read as a fault
    /// in the board. Asserting on the text keeps a later edit from shortening it to a bare "no
    /// boards found", which says neither what was looked for nor what to check.
    #[test]
    fn the_empty_listing_says_what_was_looked_for_and_what_to_check() {
        let text = nothing_found(false);
        assert!(text.contains("looked for"), "it says what was enumerated: {text}");
        assert!(text.contains("does NOT need Lamella"), "and that firmware is not the reason");
        assert!(text.contains("charge-only"), "and names the commonest real cause");
    }
    /// **A VERB WITH NO USAGE TEXT ANSWERS `--help` BY PRINTING NOTHING AND EXITING 0**, which
    /// reads to a person as "this tool has no help" and to a script as success.
    ///
    /// Asserting the FIRST LINE rather than the presence of a string also catches the likelier
    /// drift: a usage block copied from a neighbouring verb and not renamed.
    #[test]
    fn the_usage_opens_with_the_verb_it_belongs_to() {
        assert!(
            USAGE.starts_with("Usage:\n  lamella devices "),
            "`devices` must open with the line a reader retypes: {}",
            USAGE.lines().nth(1).unwrap_or_default()
        );
    }

    /// **AN ST-LINK IS LISTED AS THE PROBE IT IS.** The CMSIS-DAP filter declines it, and its
    /// vendor and product id bring it back: named by its id, `probe:` and its serial number, its
    /// family `st-link`, its description the generation the id names -- and it is not counted among
    /// the devices that are not probes, while a device that really is not one is.
    #[test]
    fn an_st_link_the_cmsis_dap_filter_passed_over_is_listed_as_a_probe() {
        let passed_over = vec![
            declined(0x0483, 0x374b, "066D000000000000000000C1", "STM32 STLink"),
            declined(0x1915, 0x520f, "NOTAPROBE01", "a radio dongle"),
        ];
        let (attached, still_passed_over) = assemble(Vec::new(), passed_over, Vec::new(), &[]);

        assert_eq!(attached.len(), 1, "the ST-Link alone becomes a row");
        let st_link = &attached[0];
        assert_eq!(st_link.id.as_deref(), Some("probe:066D000000000000000000C1"));
        assert_eq!(st_link.kind, Kind::Probe);
        assert_eq!(st_link.description, "ST-LINK/V2-1");
        assert_eq!(st_link.facts.family, Some("st-link"));
        assert_eq!(st_link.facts.wire, None, "an ST-Link speaks no CMSIS-DAP wire");
        assert_eq!(st_link.facts.usb, Some((0x0483, 0x374b)));
        assert_eq!(st_link.facts.product.as_deref(), Some("STM32 STLink"));
        assert_eq!(still_passed_over.len(), 1, "{still_passed_over:?}");
        assert_eq!(still_passed_over[0].vendor_id, 0x1915, "the device that is not a probe stays counted");
    }

    /// **AN ESPRESSIF CHIP's OWN USB-SERIAL-JTAG CONTROLLER IS LISTED AS THE PROBE IT IS.** The CMSIS-DAP
    /// filter passes over its vendor-class JTAG interface, and its ids bring it back: named by its id,
    /// `probe:` and its serial number, which is the chip's MAC address; its family `esp-usb-jtag`; and
    /// the serial port it carries beside the JTAG interface listed as its own. So a write that names
    /// the chip by its MAC finds it among the probes, of the kind the chip's JTAG route writes through.
    #[test]
    fn an_espressif_controller_the_cmsis_dap_filter_passed_over_is_listed_as_a_probe() {
        let mac = "9C:CC:01:43:DD:C8";
        let passed_over = vec![declined(0x303a, 0x1001, mac, "USB JTAG/serial debug unit")];
        let ports = [port("COM13", Some(mac))];
        let (attached, still_passed_over) = assemble(Vec::new(), passed_over, Vec::new(), &ports);

        let controller = attached.iter().find(|one| one.kind == Kind::Probe).expect("the controller is a probe");
        assert_eq!(controller.id.as_deref(), Some("probe:9C:CC:01:43:DD:C8"));
        assert_eq!(controller.description, "Espressif USB-Serial-JTAG");
        assert_eq!(controller.facts.family, Some("esp-usb-jtag"));
        assert_eq!(controller.facts.wire, None, "the controller speaks no CMSIS-DAP wire");
        assert_eq!(controller.facts.usb, Some((0x303a, 0x1001)));
        assert_eq!(controller.facts.product.as_deref(), Some("USB JTAG/serial debug unit"));
        assert_eq!(controller.facts.ports, ["COM13"], "its own serial port");
        assert!(still_passed_over.is_empty(), "{still_passed_over:?}");

        let probes = probes_among(attached);
        let jtag = lamella_flash_routes::programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed").programmer;
        let found = crate::image_run::named_probe(mac, "espressif-esp32-c6-devkitc-1", jtag, &probes);
        assert!(found.is_ok_and(|probe| probe.serial.as_deref() == Some(mac)), "the JTAG route's write finds it");
    }

    /// An ESP32-C6's own USB-Serial-JTAG controller beside a CMSIS-DAP probe, as the operating system
    /// reports them: the controller's JTAG interface, which the CMSIS-DAP filter passes over, and the
    /// serial port it carries, under the controller's USB identity and the chip's MAC address.
    fn a_controller_beside_a_cmsis_dap_probe(mac: &str) -> Vec<Attached> {
        let passed_over = vec![declined(0x303a, 0x1001, mac, "USB JTAG/serial debug unit")];
        let ports = [lamella_wire_host::SerialPortDesc {
            port: "COM13".to_owned(),
            vid: Some(0x303a),
            pid: Some(0x1001),
            serial_number: Some(mac.to_owned()),
            product: Some("USB Serial Device (COM13)".to_owned()),
        }];
        assemble(vec![cmsis_dap(Some("E6610000000000B2"))], passed_over, Vec::new(), &ports).0
    }

    /// **AN ESPRESSIF CONTROLLER's ROW SAYS WHAT IS DONE THROUGH IT**, in the table, the JSON and the
    /// MSBuild form alike: no board this build writes a native image for is run through such a
    /// controller, so its row offers no deploy, and an image is written through it with `lamella flash`.
    /// A CMSIS-DAP probe beside it keeps its offer.
    #[test]
    fn an_espressif_controller_offers_what_is_written_through_it() {
        let mac = "9C:CC:01:43:DD:C8";
        let attached = a_controller_beside_a_cmsis_dap_probe(mac);
        let written = "Debug probe, Unknown board: write an image with lamella flash";
        let controller = attached.iter().find(|one| one.facts.family == Some(ESP_USB_JTAG)).expect("the controller");
        let probe = attached.iter().find(|one| one.facts.family == Some(CMSIS_DAP)).expect("the CMSIS-DAP probe");
        assert_eq!(described(controller, None), written);
        assert_eq!(described(probe, None), "Debug probe, Unknown board: deploy as native (AOT)", "it keeps its offer");

        let answers = vec![None; attached.len()];
        let table = render(&attached, &answers);
        let line = table.lines().find(|line| line.starts_with(&format!("probe:{mac} "))).unwrap_or_default();
        assert!(line.ends_with(&format!("  {written}")), "{table}");
        let document: Value = serde_json::from_str(&render_json(&attached, &answers, &[])).expect("JSON");
        let rows = document["devices"].as_array().expect("rows");
        let row = rows.iter().find(|row| row["id"] == format!("probe:{mac}").as_str()).expect("the controller's row");
        assert_eq!(row["description"], written, "{document}");
        let msbuild = render_msbuild(&attached);
        assert!(
            msbuild.contains(&format!(
                "<LamellaProbe Include=\"probe:{mac}\" Type=\"Device\" Status=\"Connected\" Description=\"{written}\" \
                 Kind=\"probe\" Family=\"esp-usb-jtag\""
            )),
            "{msbuild}"
        );
    }

    /// **AN ESPRESSIF CONTROLLER's SERIAL PORT IS THE CHIP's OWN, AND NO PROBE's BRIDGE**: it is
    /// described in the operating system's words in the table and the JSON, offers no interpreter, and
    /// is offered to no SDK. It is still listed under the ID `--device` takes, and the controller still
    /// names it among its ports.
    #[test]
    fn an_espressif_controllers_serial_port_is_the_chips_own_and_no_probes_bridge() {
        let mac = "9C:CC:01:43:DD:C8";
        let attached = a_controller_beside_a_cmsis_dap_probe(mac);
        let own_words = "COM13  USB Serial Device (COM13)  (303a:1001)";
        let controller = attached.iter().find(|one| one.facts.family == Some(ESP_USB_JTAG)).expect("the controller");
        let port = attached.iter().find(|one| one.kind == Kind::Device).expect("the controller's serial port");
        assert_eq!(port.id.as_deref(), Some(format!("usb-serial:{mac}").as_str()));
        assert_eq!(described(port, None), own_words);
        assert_eq!(port.facts.bridge_of, None);
        assert_eq!(controller.facts.ports, ["COM13"], "the controller still names its port");

        let answers = vec![None; attached.len()];
        let table = render(&attached, &answers);
        let line = table.lines().find(|line| line.starts_with(&format!("usb-serial:{mac} "))).unwrap_or_default();
        assert!(line.ends_with(&format!("Connected  {own_words}")), "{table}");
        assert!(!table.contains("deploy to interpreter"), "{table}");
        let document: Value = serde_json::from_str(&render_json(&attached, &answers, &[])).expect("JSON");
        let rows = document["devices"].as_array().expect("rows");
        let row = rows.iter().find(|row| row["id"] == format!("usb-serial:{mac}").as_str()).expect("the port's row");
        assert_eq!(row["description"], own_words, "{document}");
        let msbuild = render_msbuild(&attached);
        assert!(!msbuild.contains("usb-serial:"), "the chip's port is offered to no SDK: {msbuild}");
    }

    /// **A PROBE OFFERS A NATIVE DEPLOY ONLY FOR A FAMILY THAT WRITES AND RUNS SOME BOARD THIS BUILD
    /// WRITES A NATIVE IMAGE FOR**, read from the programming rows: the CMSIS-DAP and ST-LINK families
    /// reach such boards, and an Espressif controller reaches none. A board run through the family that
    /// has no native image does not count, nor does a board with one that is run through another family.
    #[test]
    fn a_probe_offers_a_native_deploy_only_where_some_board_it_runs_has_a_native_image() {
        let table = lamella_flash_routes::PROGRAMMING;
        assert!(deploys_native_through(CMSIS_DAP, table));
        assert!(deploys_native_through(ST_LINK, table));
        assert!(!deploys_native_through(ESP_USB_JTAG, table));

        let row = |board: &str| table.iter().find(|row| row.board == board).expect(board);
        let (nucleo, disco, c6) = (row("st-nucleo-l053r8"), row("st-stm32f769i-disco"), row("espressif-esp32-c6-devkitc-1"));
        assert_eq!(crate::image_run::run_probe_of(nucleo).map(|probe| probe.family), Some(ST_LINK), "it is run through its ST-LINK");
        assert!(!crate::flash::row_links_native_image(nucleo), "and has no native image");
        assert!(!deploys_native_through(ST_LINK, [nucleo]), "so it offers no deploy");
        assert!(deploys_native_through(ST_LINK, [disco]));
        assert!(!deploys_native_through(CMSIS_DAP, [disco]), "its ST-LINK's family alone");
        assert!(!deploys_native_through(ESP_USB_JTAG, [c6]));

        let facts = Facts { serial: Some("PROBE00001".to_owned()), ..Facts::default() };
        let unknown = Attached { id: Some("probe:PROBE00001".to_owned()), kind: Kind::Probe, description: String::new(), facts };
        assert_eq!(described(&unknown, None), WRITE_DESCRIPTION, "a probe of no family the rows name is offered no deploy");
    }

    /// A probe the CMSIS-DAP filter kept because its interface name was unknown is still told by its
    /// ids: one with an ST-Link's ids is an ST-Link, and a CMSIS-DAP probe keeps its family and wire.
    #[test]
    fn a_probe_is_given_its_family_by_its_ids() {
        let unknown_st_link = ProbeSeen {
            vendor_id: 0x0483,
            product_id: 0x374e,
            serial: Some("003A00000000000000000001".to_owned()),
            product: Some("STLINK-V3".to_owned()),
            wire: "bulk-v2",
            behind: None,
        };
        let (attached, _) =
            assemble(vec![cmsis_dap(Some("E6610000000000B2")), unknown_st_link], Vec::new(), Vec::new(), &[]);
        assert_eq!(attached[0].facts.family, Some("cmsis-dap"));
        assert_eq!(attached[0].facts.wire, Some("bulk-v2"));
        assert_eq!(attached[0].id.as_deref(), Some("probe:E6610000000000B2"), "a probe is named by its id, probe: and its serial number");
        assert_eq!(attached[1].facts.family, Some("st-link"));
        assert_eq!(attached[1].facts.wire, None);
    }

    /// **A PROBE NAMES THE SERIAL PORTS IT CARRIES**, matched by its USB serial number whatever the
    /// case of either spelling, and each such port is marked as the probe's rather than as a board.
    /// A port nobody's probe carries is named by no probe.
    #[test]
    fn a_probe_names_the_serial_ports_it_carries() {
        let ports = vec![
            port("COM7", Some("066d000000000000000000c1")),
            port("COM9", Some("SOMEBOARD0001")),
        ];
        let passed_over = vec![declined(0x0483, 0x374b, "066D000000000000000000C1", "STM32 STLink")];
        let (attached, _) = assemble(vec![cmsis_dap(None)], passed_over, Vec::new(), &ports);

        let st_link = attached.iter().find(|one| one.facts.family == Some("st-link")).expect("the ST-Link");
        assert_eq!(st_link.facts.ports, ["COM7"]);
        let unnamed = attached.iter().find(|one| one.facts.family == Some("cmsis-dap")).expect("the probe");
        assert_eq!(unnamed.id, None, "a probe with no serial has no ID");
        assert_eq!(described(unnamed, None), "Probe with no USB serial number; cannot be selected uniquely");
        assert!(unnamed.facts.ports.is_empty(), "with no serial, no port is its");

        let com7 = attached.iter().find(|one| one.facts.port.as_deref() == Some("COM7")).expect("COM7");
        assert_eq!(com7.facts.bridge_of.as_deref(), Some("066D000000000000000000C1"));
        assert_eq!(described(com7, None), "Unknown board behind a debug probe: deploy to interpreter");
        let com9 = attached.iter().find(|one| one.facts.port.as_deref() == Some("COM9")).expect("COM9");
        assert!(!com9.description.contains("UART bridge"), "{}", com9.description);
        assert_eq!(com9.facts.usb, Some((0x1fc9, 0x0143)));
        assert_eq!(com9.facts.serial.as_deref(), Some("SOMEBOARD0001"));
    }

    /// **A RUN CHOOSES AMONG THE PROBES THE LISTING SHOWS**, each with its serial, its ids and the
    /// serial ports it carries -- and nothing that is not a probe.
    #[test]
    fn a_run_is_offered_the_probes_the_listing_shows() {
        let ports = vec![port("COM7", Some("066d000000000000000000c1")), port("COM9", Some("SOMEBOARD0001"))];
        let passed_over = vec![declined(0x0483, 0x374b, "066D000000000000000000C1", "STM32 STLink")];
        let (attached, _) = assemble(vec![cmsis_dap(Some("E6610000000000B2"))], passed_over, Vec::new(), &ports);

        let probes = probes_among(attached);
        assert_eq!(probes.len(), 2, "the two probes, and neither port: {probes:?}");
        assert_eq!(probes[0].serial.as_deref(), Some("E6610000000000B2"));
        assert_eq!(probes[0].usb, (0x2e8a, 0x000c));
        assert!(probes[0].ports.is_empty());
        assert_eq!(probes[1].serial.as_deref(), Some("066D000000000000000000C1"));
        assert_eq!(probes[1].description, "ST-LINK/V2-1");
        assert_eq!(probes[1].ports, ["COM7"]);
    }

    /// **THE JSON CARRIES EVERY ROW, WITH THE WORDS .NET LISTS AND THE IDS A PROGRAM SELECTS ON.**
    /// A schema version; each row's id, kind, type, status and description; its USB ids as four
    /// hex digits; a detail it does not have as `null`; and the devices passed over.
    #[test]
    fn the_json_carries_each_rows_words_and_ids() {
        let mut probe = row("probe:E6610000000000B2", Kind::Probe, "Debugprobe on Pico (CMSIS-DAP)");
        probe.facts = Facts {
            family: Some("cmsis-dap"),
            wire: Some("bulk-v2"),
            usb: Some((0x2e8a, 0x000c)),
            serial: Some("E6610000000000B2".to_owned()),
            product: Some("Debugprobe on Pico (CMSIS-DAP)".to_owned()),
            port: None,
            ports: vec!["COM12".to_owned()],
            ..Facts::default()
        };
        let attached = [probe, row("COM3", Kind::Device, "COM3  (not a USB port)")];
        let passed_over = [declined(0x1915, 0x520f, "NOTAPROBE01", "a radio dongle")];

        let text = render_json(&attached, &[None, None], &passed_over);
        let document: Value = serde_json::from_str(&text).expect("the JSON parses");
        assert_eq!(document["schema"], 2);
        let first = &document["devices"][0];
        assert_eq!(first["id"], "probe:E6610000000000B2");
        assert_eq!(first["kind"], "probe");
        assert_eq!(first["type"], "Device");
        assert_eq!(first["status"], "Connected");
        assert_eq!(first["description"], "Debug probe, Unknown board: deploy as native (AOT)");
        assert_eq!(first["product"], "Debugprobe on Pico (CMSIS-DAP)", "the probe's own name stays in the JSON");
        assert_eq!(first["family"], "cmsis-dap");
        assert_eq!(first["wire"], "bulk-v2");
        assert_eq!(first["vid"], "2e8a");
        assert_eq!(first["pid"], "000c");
        assert_eq!(first["serial"], "E6610000000000B2");
        assert_eq!(first["ports"], json!(["COM12"]));
        let second = &document["devices"][1];
        assert_eq!(second["kind"], "device");
        assert!(second["vid"].is_null() && second["family"].is_null(), "an absent detail is null: {second}");
        assert_eq!(second["ports"], json!([]));
        assert_eq!(document["passed_over"][0]["vid"], "1915");
        assert_eq!(document["passed_over"][0]["interface"], "ST-Link Debug");
        assert!(text.ends_with("}\n"), "one document, ended by a newline");
    }

    /// **ONE ROW READS THE SAME IN EVERY FORM.** An `--identify` answer is the status, and the board
    /// it answered as is the description, in the table and the JSON alike; unasked, a row is
    /// attached.
    #[test]
    fn an_answer_reads_the_same_in_the_table_and_the_json() {
        let attached = [row("COM8", Kind::Device, "COM8  USB Serial Device  (2e8a:000a)")];
        let answer = Answer { board: Some("Raspberry Pi Pico 2 W".to_owned()), status: "Online", detail: String::new() };
        let answers = [Some(&answer)];
        let table = render(&attached, &answers);
        let document: Value = serde_json::from_str(&render_json(&attached, &answers, &[])).expect("JSON");
        assert!(table.contains("Online") && table.contains("Raspberry Pi Pico 2 W: deploy to interpreter"), "{table}");
        assert_eq!(document["devices"][0]["status"], "Online");
        assert_eq!(document["devices"][0]["description"], "Raspberry Pi Pico 2 W: deploy to interpreter");

        let unasked: Value = serde_json::from_str(&render_json(&attached, &[None], &[])).expect("JSON");
        assert_eq!(unasked["devices"][0]["status"], ATTACHED);
        assert_eq!(unasked["devices"][0]["description"], "COM8  USB Serial Device  (2e8a:000a)");
    }

    /// An unnamed Link is described by its action. An answer adds the board's name, and a missing
    /// serial explains why it cannot be selected. JSON keeps the original USB product string.
    #[test]
    fn an_unnamed_link_is_described_by_its_action_until_it_answers() {
        let board = |serial: Option<&str>| BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: serial.map(str::to_owned),
            product: Some("Lamella Link".to_owned()),
        };
        let on_a_port = lamella_wire_host::SerialPortDesc {
            port: "COM8".to_owned(),
            vid: Some(lamella_wire::usb::VID),
            pid: Some(lamella_wire::usb::PID),
            serial_number: None,
            product: Some("Lamella Link".to_owned()),
        };
        let boards = vec![board(Some("E6610000000000B2")), board(None), board(None)];
        let (attached, _) = assemble(Vec::new(), Vec::new(), boards, &[on_a_port]);
        let unnamed = "Unknown board running Lamella: deploy to interpreter; no USB serial number; cannot be selected uniquely";
        assert_eq!(
            attached.iter().map(|one| described(one, None)).collect::<Vec<_>>(),
            ["Unknown board running Lamella: deploy to interpreter", unnamed, unnamed, "Unknown board running Lamella: deploy to interpreter"]
        );
        let answer = Answer { board: Some("Raspberry Pi Pico 2".to_owned()), status: "Online", detail: String::new() };
        assert_eq!(
            described(&attached[0], Some(&answer)),
            "Raspberry Pi Pico 2: deploy to interpreter",
            "asked, the board it answered as"
        );

        let unasked = vec![None; attached.len()];
        let table = render(&attached, &unasked);
        assert!(!table.contains("Lamella Link"), "{table}");
        let msbuild = render_msbuild(&attached);
        assert!(!msbuild.contains("Lamella Link"), "{msbuild}");
        let document: Value = serde_json::from_str(&render_json(&attached, &unasked, &[])).expect("JSON");
        for row in document["devices"].as_array().expect("rows") {
            assert!(!row["description"].as_str().unwrap_or_default().contains("Lamella Link"), "{row}");
            assert_eq!(row["product"], "Lamella Link", "the operating system's words stay in the JSON");
        }
    }

    /// **THE FIRMWARE'S STRING NAMES THE BOARD IN EVERY FORM OF THE LISTING, WITH NOTHING ASKED,** and a
    /// string that names none leaves the row as it was. Identity stays the ids and the serial.
    #[test]
    fn a_board_is_named_by_its_firmwares_usb_string_and_a_string_that_names_none_changes_nothing() {
        let board = |serial: &str, product: &str| BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: Some(serial.to_owned()),
            product: Some(product.to_owned()),
        };
        let boards = vec![
            board("A0000000000000B1", "Lamella Link (Raspberry Pi Pico 2 W)"),
            board("A0000000000000B2", "Lamella Link"),
            board("A0000000000000B3", "Lamella Link (SAM4S Xplained Pro, bank B)"),
        ];
        let (attached, _) = assemble(Vec::new(), Vec::new(), boards, &[]);
        let unasked = vec![None; attached.len()];
        let first = "usb:39e9:0001:A0000000000000B1";
        let said: Vec<String> = attached.iter().map(|one| described(one, None)).collect();
        assert_eq!(
            said,
            [
                "Raspberry Pi Pico 2 W: deploy to interpreter",
                "Unknown board running Lamella: deploy to interpreter",
                "SAM4S Xplained Pro, bank B: deploy to interpreter",
            ]
        );
        assert_eq!(attached[0].id.as_deref(), Some(first), "the ID stays the ids and the serial");
        let table = render(&attached, &unasked);
        assert!(table.contains(&said[0]) && table.contains(&said[1]), "{table}");
        let document: Value = serde_json::from_str(&render_json(&attached, &unasked, &[])).expect("JSON");
        assert_eq!(document["devices"][0]["description"], said[0].as_str());
        assert_eq!(document["devices"][0]["product"], "Lamella Link (Raspberry Pi Pico 2 W)");
        let msbuild = render_msbuild(&attached);
        assert!(msbuild.contains(&format!("Description=\"{}\"", said[0])), "{msbuild}");
        assert!(msbuild.contains("Board=\"Raspberry Pi Pico 2 W\""), "{msbuild}");
        assert_eq!(msbuild.matches(" Board=").count(), 2, "not the row whose string names no board: {msbuild}");

        let answered = Answer { board: Some("Another Name".to_owned()), status: "Online", detail: String::new() };
        assert_eq!(described(&attached[0], Some(&answered)), "Another Name: deploy to interpreter");

        let mut stranger = board("A0000000000000B4", "Lamella Link (Raspberry Pi Pico 2 W)");
        stranger.vendor_id = 0x1234;
        let (attached, _) = assemble(Vec::new(), Vec::new(), vec![stranger], &[]);
        assert!(!described(&attached[0], None).contains("deploy to interpreter"), "{}", described(&attached[0], None));
    }

    /// **EVERY CHARACTER MSBUILD OR XML TREATS SPECIALLY IS ESCAPED**, and a control character
    /// becomes a space.
    #[test]
    fn an_attribute_escapes_every_character_msbuild_or_xml_treats_specially() {
        assert_eq!(
            attribute("Raspberry Pi Debug Probe (CMSIS-DAP) ; 50% $(not) @(this) 'single' \"double\" <lt> &amp ? *"),
            "Raspberry Pi Debug Probe (CMSIS-DAP) %3B 50%25 %24(not) %40(this) %27single%27 &quot;double&quot; \
             &lt;lt&gt; &amp;amp %3F %2A"
        );
        assert_eq!(attribute("a;b"), "a%3Bb", "an id is escaped like any other value");
        assert_eq!(attribute("tab\there\nnull\u{0}end"), "tab here null end");
        assert_eq!(attribute("plain-ASCII_0123 (ok)"), "plain-ASCII_0123 (ok)", "the rest passes through");
    }

    /// **THE MSBUILD FORM's PROBES ARE NAMED BY THEIR IDS, `probe:` AND THE SERIAL NUMBER.** One item
    /// per probe with a serial number, under the target an SDK calls; the three metadata .NET reads
    /// beside the probe's kind, family, USB ids, serial number alone and model, `native`; never
    /// `RuntimeIdentifier`; no drive and no probe that cannot be named; a device of no identity the
    /// SDK is offered is left out of both targets; the schema, 2; and a comment XML can read.
    #[test]
    fn the_msbuild_form_lists_the_probes_named_by_their_serial_numbers() {
        let mut probe = row("probe:E6610000000000B2", Kind::Probe, "Debugprobe on Pico (CMSIS-DAP)");
        probe.facts = Facts {
            family: Some("cmsis-dap"),
            usb: Some((0x2e8a, 0x000c)),
            serial: Some("E6610000000000B2".to_owned()),
            ..Facts::default()
        };
        let mut st_link = row("probe:066D000000000000000000C1", Kind::Probe, "ST-LINK/V2-1");
        st_link.facts = Facts {
            family: Some("st-link"),
            usb: Some((0x0483, 0x374b)),
            serial: Some("066D000000000000000000C1".to_owned()),
            ..Facts::default()
        };
        let attached = [
            probe,
            st_link,
            Attached { id: None, ..row("-", Kind::Probe, "Debugprobe on Pico (CMSIS-DAP)") },
            row("COM8", Kind::Device, "COM8  USB Serial Device  (2e8a:000a)"),
            row("D:\\", Kind::Drive, "RP2350  HALTED in its bootloader, waiting for an image"),
        ];
        let text = render_msbuild(&attached);
        assert_eq!(
            text,
            "<Project>\n\
             \x20 <!-- Written by the lamella devices command: what is attached to this computer. -->\n\
             \x20 <PropertyGroup>\n\
             \x20   <LamellaDevicesSchema>2</LamellaDevicesSchema>\n\
             \x20 </PropertyGroup>\n\
             \x20 <Target Name=\"LamellaProbes\" Returns=\"@(LamellaProbe)\">\n\
             \x20   <ItemGroup>\n\
             \x20     <LamellaProbe Include=\"probe:E6610000000000B2\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Debug probe, Unknown board: deploy as native (AOT)\" Kind=\"probe\" Family=\"cmsis-dap\" Usb=\"2e8a:000c\" \
             Serial=\"E6610000000000B2\" Model=\"native\" />\n\
             \x20     <LamellaProbe Include=\"probe:066D000000000000000000C1\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Debug probe, Unknown board: deploy as native (AOT)\" Kind=\"probe\" Family=\"st-link\" Usb=\"0483:374b\" \
             Serial=\"066D000000000000000000C1\" Model=\"native\" />\n\
             \x20   </ItemGroup>\n\
             \x20 </Target>\n\
             \x20 <Target Name=\"LamellaDevices\" Returns=\"@(LamellaDevice)\">\n\
             \x20   <ItemGroup>\n\
             \x20   </ItemGroup>\n\
             \x20 </Target>\n\
             </Project>\n"
        );
        assert!(!text.contains("RuntimeIdentifier"), "dotnet run would apply it to the build");
        let comment_body = text.split("<!--").nth(1).and_then(|rest| rest.split("-->").next()).expect("a comment");
        assert!(!comment_body.contains("--"), "XML forbids -- inside a comment: {comment_body}");
    }

    /// **THE SDK IS OFFERED EACH DEVICE BY ITS USB IDENTITY, AND NOTHING IS ASKED.** On a bench of a
    /// board running Lamella firmware on its own USB and three probes, one of them an MCU-Link with
    /// two ports under one serial number: the board by its own id, as the interpreter at that id,
    /// each probe's bridge by the id `--device` takes and marked as a bridge whose target is not
    /// identified, and neither a generic USB-UART nor a port with no USB identity.
    #[test]
    fn the_msbuild_form_offers_the_devices_by_their_usb_identity_alone() {
        let serial_port = |name: &str, usb: Option<(u16, u16)>, serial: Option<&str>, product: Option<&str>| {
            lamella_wire_host::SerialPortDesc {
                port: name.to_owned(),
                vid: usb.map(|(vendor_id, _)| vendor_id),
                pid: usb.map(|(_, product_id)| product_id),
                serial_number: serial.map(str::to_owned),
                product: product.map(str::to_owned),
            }
        };
        let mcu_link = ProbeSeen {
            vendor_id: 0x1fc9,
            product_id: 0x0143,
            serial: Some("PROBEALPHA001".to_owned()),
            product: Some("MCU-LINK CMSIS-DAP".to_owned()),
            wire: "bulk-v2",
            behind: None,
        };
        let board = BoardSeen {
            vendor_id: lamella_wire::usb::VID,
            product_id: lamella_wire::usb::PID,
            serial: Some("E6610000000000B2".to_owned()),
            product: Some("Lamella Link".to_owned()),
        };
        let ports = [
            serial_port("COM75", Some((0x2e8a, 0x000c)), Some("E6640000000000A1"), Some("USB Serial Device (COM75)")),
            serial_port("COM7", Some((0x0483, 0x374b)), Some("066D000000000000000000C1"), Some("STMicroelectronics STLink Virtual COM Port (COM7)")),
            serial_port("COM11", Some((0x1fc9, 0x0143)), Some("PROBEALPHA001"), None),
            serial_port("COM76", Some((0x1fc9, 0x0143)), Some("PROBEALPHA001"), None),
            serial_port("COM5", Some((0x0403, 0x6001)), Some("A10KXYZ"), Some("USB Serial Port (COM5)")),
            serial_port("COM1", None, None, Some("Communications Port (COM1)")),
        ];
        let passed_over = vec![declined(0x0483, 0x374b, "066D000000000000000000C1", "STM32 STLink")];
        let (attached, _) = assemble(vec![cmsis_dap(Some("E6640000000000A1")), mcu_link], passed_over, vec![board], &ports);

        let text = render_msbuild(&attached);
        let devices = text.split("  <Target Name=\"LamellaDevices\"").nth(1).expect("the devices' target");
        assert_eq!(
            devices,
            " Returns=\"@(LamellaDevice)\">\n\
             \x20   <ItemGroup>\n\
             \x20     <LamellaDevice Include=\"usb:39e9:0001:E6610000000000B2\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Unknown board running Lamella: deploy to interpreter\" \
             Endpoint=\"usb:39e9:0001:E6610000000000B2\" Model=\"interpreter\" />\n\
             \x20     <LamellaDevice Include=\"usb-serial:E6640000000000A1\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Unknown board behind a debug probe: deploy to interpreter\" Endpoint=\"COM75\" \
             Bridge=\"true\" Model=\"interpreter\" />\n\
             \x20     <LamellaDevice Include=\"usb-serial:066D000000000000000000C1\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Unknown board behind a debug probe: deploy to interpreter\" Endpoint=\"COM7\" \
             Bridge=\"true\" Model=\"interpreter\" />\n\
             \x20     <LamellaDevice Include=\"COM11\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Unknown board behind a debug probe: deploy to interpreter\" Endpoint=\"COM11\" Bridge=\"true\" Model=\"interpreter\" />\n\
             \x20     <LamellaDevice Include=\"COM76\" Type=\"Device\" Status=\"Connected\" \
             Description=\"Unknown board behind a debug probe: deploy to interpreter\" Endpoint=\"COM76\" Bridge=\"true\" Model=\"interpreter\" />\n\
             \x20   </ItemGroup>\n\
             \x20 </Target>\n\
             </Project>\n"
        );
        let probes: Vec<&str> = text.lines().filter(|line| line.contains("<LamellaProbe ")).collect();
        assert_eq!(probes.len(), 3, "the three probes are still offered as probes: {text}");
    }

    /// **THE FILE IS WRITTEN WHOLE, AND A SECOND WRITE REPLACES THE FIRST**, with no file of its own
    /// left beside it.
    #[test]
    fn the_listing_file_is_written_whole_and_replaced() {
        let directory = std::env::temp_dir().join(format!("lamella-devices-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join("lamella-devices.xml");
        write_whole(&path, "first\n").expect("the first write");
        write_whole(&path, "second\n").expect("the second write replaces it");
        assert_eq!(std::fs::read_to_string(&path).expect("read back"), "second\n");
        let left: Vec<_> = std::fs::read_dir(&directory).expect("list").filter_map(Result::ok).collect();
        assert_eq!(left.len(), 1, "no temporary file is left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **AN OPTION THAT WOULD CHANGE NOTHING IS REFUSED, NOT IGNORED**, and each refusal names the
    /// verb. The three forms are told apart.
    #[test]
    fn the_forms_refuse_the_options_that_cannot_go_with_them() {
        let parse = |words: &[&str]| {
            let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            args::parse(&words, &spec(&words)).expect("the words parse")
        };
        assert_eq!(form(&parse(&[])), Ok(Form::Table));
        assert_eq!(form(&parse(&["--identify", "COM8", "--all-devices"])), Ok(Form::Table));
        assert_eq!(form(&parse(&["--json"])), Ok(Form::Json));
        assert_eq!(form(&parse(&["--json", "--identify", "usb-serial:E6640000000000A1"])), Ok(Form::Json));
        assert_eq!(form(&parse(&["--msbuild", "obj/devices.xml"])), Ok(Form::MsBuild("obj/devices.xml")));
        for refused in [
            &["--json", "--msbuild", "x.xml"][..],
            &["--json", "--all-devices"][..],
            &["--msbuild", "x.xml", "--all-devices"][..],
            &["--msbuild", "x.xml", "--identify", "COM8"][..],
            &["--identify", "--json"][..],
        ] {
            let refusal = form(&parse(refused)).expect_err("refused");
            assert!(refusal.starts_with("lamella devices: "), "{refused:?}: {refusal}");
        }
        let alone = ["--msbuild".to_owned()];
        assert!(args::parse(&alone, &spec(&alone)).is_err(), "--msbuild wants a path");
        let alone = ["--identify".to_owned()];
        assert!(args::parse(&alone, &spec(&alone)).is_err(), "--identify wants the device to ask");
    }

    /// **THE SDK'S OPTION IS INTERNAL**: the usage and its help never name it, the options a
    /// mistyped line is told of leave it out, and it is still taken when it is given.
    #[test]
    fn the_msbuild_form_is_taken_when_given_and_never_named() {
        assert!(!USAGE.contains("msbuild"), "{USAGE}");
        let mistyped = ["--jsn".to_owned()];
        let refusal = args::parse(&mistyped, &spec(&mistyped)).expect_err("an unknown option");
        assert!(!refusal.contains("msbuild"), "{refusal}");
        let given = ["--msbuild".to_owned(), "obj/devices.xml".to_owned()];
        let parsed = args::parse(&given, &spec(&given)).expect("taken when given");
        assert_eq!(form(&parsed), Ok(Form::MsBuild("obj/devices.xml")));
    }

    /// Two boards waiting in BOOTSEL as a USB listing reports their boot ROMs: one by its serial
    /// number, and one that reports none.
    fn in_bootsel() -> [lamella_flash_routes::picoboot::InBootsel; 2] {
        use lamella_flash_routes::picoboot::InBootsel;
        [
            InBootsel { serial: Some("9B1F2A3C4D5E6F70".to_owned()), product: Some("RP2350 Boot".to_owned()) },
            InBootsel { serial: None, product: None },
        ]
    }

    /// **A BOARD WAITING IN BOOTSEL IS LISTED BESIDE ITS DRIVE, UNDER THE ID `lamella wifi` TAKES** with
    /// the board after it, since BOOTSEL says what chip waits and never which board. A boot ROM that
    /// reports no serial number is listed with nothing to name it by.
    #[test]
    fn a_board_waiting_in_bootsel_is_listed_beside_its_drive_under_the_id_lamella_wifi_takes() {
        let rows = bootsel_rows(&in_bootsel());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id.as_deref(), Some("bootsel:9B1F2A3C4D5E6F70"));
        assert_eq!(rows[0].kind, Kind::Bootsel);
        assert_eq!(rows[0].description, "RP2350 Boot waiting in BOOTSEL: lamella wifi takes this ID with /<board> after it");
        assert_eq!(rows[0].facts.usb, Some((0x2e8a, 0x000f)));
        assert_eq!(rows[0].facts.serial.as_deref(), Some("9B1F2A3C4D5E6F70"));
        assert_eq!(rows[1].id, None);
        assert_eq!(rows[1].description, "A boot ROM waiting in BOOTSEL reports no serial number, so nothing can name it");

        let mut attached = vec![row("D:\\", Kind::Drive, "RP2350  HALTED in its bootloader, waiting for an image")];
        attached.extend(rows);
        let text = render(&attached, &[None, None, None]);
        let lines: Vec<&str> = text.lines().collect();
        let drive = lines.iter().position(|line| line.starts_with("DRIVE ")).expect("a DRIVE table");
        assert!(lines[drive + 1].starts_with("D:\\ "), "{text}");
        assert_eq!(lines[drive + 2], "", "{text}");
        assert!(lines[drive + 3].starts_with("BOOTSEL "), "the BOOTSEL table follows the drives: {text}");
        assert!(lines[drive + 4].starts_with("bootsel:9B1F2A3C4D5E6F70  RP2350 Boot waiting in BOOTSEL"), "{text}");
        assert!(text.contains("--device bootsel:<serial-number>/<board>"), "how lamella wifi takes it: {text}");
        let none = render(&attached[..1], &[None]);
        assert!(!none.contains("BOOTSEL"), "said only when a board waits in BOOTSEL: {none}");
    }

    /// In the JSON a board waiting in BOOTSEL is a row of its own kind, with its boot ROM's USB ids and
    /// serial number; the MSBuild form lists probes only.
    #[test]
    fn the_json_lists_a_board_waiting_in_bootsel_as_its_own_kind_and_the_msbuild_form_does_not() {
        let rows = bootsel_rows(&in_bootsel());
        let answers = vec![None; rows.len()];
        let document: Value = serde_json::from_str(&render_json(&rows, &answers, &[])).expect("JSON");
        let first = &document["devices"][0];
        assert_eq!(first["id"], "bootsel:9B1F2A3C4D5E6F70");
        assert_eq!(first["kind"], "bootsel");
        assert_eq!(first["vid"], "2e8a");
        assert_eq!(first["pid"], "000f");
        assert_eq!(first["serial"], "9B1F2A3C4D5E6F70");
        assert!(!render_msbuild(&rows).contains("bootsel"), "{}", render_msbuild(&rows));
    }

    /// A board waiting in BOOTSEL runs no program, so `--identify` never asks it, whether it is named
    /// by its ID or in the form `lamella wifi` takes.
    #[test]
    fn a_board_waiting_in_bootsel_named_to_identify_is_refused() {
        let attached = bootsel_rows(&in_bootsel());
        for named in ["bootsel:9B1F2A3C4D5E6F70", "BOOTSEL:9b1f2a3c4d5e6f70/raspberrypi-pico-2-w"] {
            let refusal = not_asked(&attached, named).expect("refused");
            assert_eq!(
                refusal,
                format!(
                    "lamella devices: {named} is a board waiting in BOOTSEL, which runs no program, so nothing there \
                     answers --identify.\nTry: lamella devices"
                )
            );
        }
    }

    /// The help says what a BOOTSEL row is and the form `lamella wifi` takes it in.
    #[test]
    fn the_help_names_the_bootsel_id_and_the_form_lamella_wifi_takes() {
        assert!(USAGE.contains("bootsel:<serial-number>"), "{USAGE}");
        assert!(USAGE.contains("--device bootsel:<serial-number>/<board>"), "{USAGE}");
    }
}
