//! What `lamella build` and `dotnet publish` do about the firmware of a board's Wi-Fi chip.
//!
//! The chip runs firmware that others wrote, and an image whose program uses the network holds a copy
//! of it. The firmware's license allows copies only together with its own text. So the build says when
//! an image holds the firmware, and names the file that has the license's text. A publish puts that
//! file beside the image, because the folder it writes is what its user passes on.

use std::path::{Path, PathBuf};

/// How the firmware names the chip that it is for, in the version text at its end. An image holds the
/// firmware uncompressed, so an image with the firmware has these bytes in it.
const FIRMWARE_NAME: &[u8] = b"43439a0-roml/";

/// What the build says of an image that holds the firmware. The file with the license follows it.
const SENTENCE: &str = "License: the image holds the Wi-Fi chip's firmware. If you distribute the image, include that firmware's license";

/// The file at the top of a folder of runtime support archives with the notices of everything in them
/// that others wrote. The tool's own download and the `Lamella.Sdk` package each carry such a folder.
const NOTICES: &str = "THIRD-PARTY-NOTICES.txt";

/// The firmware's license, under the file name its publisher gives it. The notices give the text under
/// this name too.
const LICENSE: &str = "LICENSE.RP";

/// The line `build` prints for an image that holds the Wi-Fi chip's firmware: it says so, and it names
/// the file with the firmware's license. `None` for an image without the firmware.
pub fn line(board_id: &str, image: &[u8], folders: &crate::folders::Folders) -> Option<String> {
    license_of(board_id, image, folders).map(|license| line_for(&license))
}

/// The license that has to go with `image`, an image for `board_id`, because the image holds the Wi-Fi
/// chip's firmware: the file that has the license's text, or else a sentence that says that no file has
/// it. `None` for an image without the firmware.
///
/// The image decides, not the board. The runtime support archive of a board with the chip holds the
/// firmware, and the link keeps it only for a program that uses the network.
pub fn license_of(
    board_id: &str,
    image: &[u8],
    folders: &crate::folders::Folders,
) -> Option<Result<PathBuf, String>> {
    if !holds_firmware(image) {
        return None;
    }
    let archive = lamella_flash_routes::aot_target_for(board_id)
        .ok()
        .and_then(|target| crate::tiers::runtime_archive(board_id, target, folders.runtime_support_dir()).ok())
        .map(|(path, _)| path);
    Some(license_for(archive.as_deref()))
}

/// Writes `license`, the file that [`license_of`] found, beside `published`, the image a publish wrote,
/// under the name [`NOTICES`].
///
/// # Errors
/// A file that could not be read or written, by its name.
pub fn put_beside(published: &Path, license: &Path) -> Result<(), String> {
    let beside = published.with_file_name(NOTICES);
    let text = std::fs::read(license).map_err(|error| format!("lamella publish: read {}: {error}", license.display()))?;
    std::fs::write(&beside, text).map_err(|error| format!("lamella publish: write {}: {error}", beside.display()))
}

/// Whether `image` holds the Wi-Fi chip's firmware.
fn holds_firmware(image: &[u8]) -> bool {
    image.windows(FIRMWARE_NAME.len()).any(|bytes| bytes == FIRMWARE_NAME)
}

/// The line for an image with the firmware in it, whose license is `license`.
fn line_for(license: &Result<PathBuf, String>) -> String {
    match license {
        Ok(file) => format!("{SENTENCE}: {}", file.display()),
        Err(why) => format!("{SENTENCE}. {why}"),
    }
}

/// The file with the firmware's license for an image linked with `archive`, or the sentence that says
/// that there is none.
fn license_for(archive: Option<&Path>) -> Result<PathBuf, String> {
    let archive = archive.ok_or("The runtime support archive that was linked is no longer there.")?;
    license_beside(archive).ok_or_else(|| format!("No file beside {} has it.", archive.display()))
}

/// The file with the firmware's license that belongs to `archive`, as an absolute path.
///
/// - A folder of archives, as a download or a package carries it, has its notices at the top, and an
///   archive is one or two folders below.
/// - An archive built in a checkout has the license in its build folder, where the build script put it
///   together with the firmware.
fn license_beside(archive: &Path) -> Option<PathBuf> {
    let archive = std::path::absolute(archive).ok()?;
    let folder = archive.parent()?;
    let notices = folder
        .ancestors()
        .take(3)
        .map(|folder| folder.join(NOTICES))
        .find(|file| std::fs::read_to_string(file).is_ok_and(|text| text.contains(LICENSE)));
    notices.or_else(|| {
        std::fs::read_dir(folder.join("build"))
            .ok()?
            .flatten()
            .map(|build| build.path().join("out").join("wifi-images").join(LICENSE))
            .filter(|file| file.is_file())
            .min()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder of this test's own.
    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("lamella-wifi-license-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("make the folder");
        path
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("make the folder");
        std::fs::write(file, text).expect("write the file");
    }

    #[test]
    fn the_firmware_is_found_wherever_it_lies_in_an_image() {
        let version = b"43439a0-roml/sdio-g-pool Version: 7.95.49 CRC: b7a28ef3";
        let around = |before: usize, after: usize| [&vec![0xA5; before][..], version, &vec![0; after][..]].concat();
        for (before, after) in [(0, 0), (1, 3), (4096, 0), (0, 4096), (1023, 4097)] {
            assert!(holds_firmware(&around(before, after)), "{before} bytes before it, {after} after");
        }
    }

    /// The board has the chip, and the program does not use it: the build says nothing.
    #[test]
    fn an_image_without_the_firmware_gets_no_line() {
        let folders = crate::folders::Folders::default();
        for image in [&[][..], &[0; 4096], b"43439a0-rom", b"a program that prints 43439"] {
            assert_eq!(line("pimoroni-pico-plus-2-w", image, &folders), None, "{image:?}");
        }
    }

    /// The folder of archives that a download of the tool and the `Lamella.Sdk` package carry: the line
    /// names the notices at its top, once they give the license.
    #[test]
    fn the_line_names_the_notices_of_a_carried_folder_of_archives() {
        let top = folder("carried").join("runtime-support");
        let notices = top.join("THIRD-PARTY-NOTICES.txt");
        for archive in [
            "thumbv8m.main-none-eabi/pimoroni-pico-plus-2-w/liblamella_runtime_support.a",
            "thumbv8m.main-none-eabi/liblamella_runtime_support.a",
        ] {
            let archive = top.join(archive);
            write(&archive, "");
            write(&notices, "Third-party notices\n\nsmoltcp 0.14.0\n  License: 0BSD\n");
            let said = line_for(&license_for(Some(&archive)));
            assert!(said.ends_with(&format!("No file beside {} has it.", archive.display())), "{said}");

            write(&notices, "Third-party notices\n\nLICENSE.RP\n----------\nRedistribution and use\n");
            let said = line_for(&license_for(Some(&archive)));
            assert!(said.starts_with("License: the image holds the Wi-Fi chip's firmware. "), "{said}");
            let named = PathBuf::from(said.split_once(": ").and_then(|(_, rest)| rest.split_once(": ")).expect("a file").1);
            assert_eq!(named, notices);
            assert!(named.is_absolute() && named.is_file(), "{said}");
        }
        let _ = std::fs::remove_dir_all(top.parent().expect("the test's folder"));
    }

    /// An archive that cargo built in a checkout, with the license in the build script's output folder.
    #[test]
    fn the_line_names_the_license_beside_an_archive_built_in_a_checkout() {
        let target = folder("built");
        let release = target.join("thumbv8m.main-none-eabi").join("release");
        let archive = release.join("liblamella_runtime_support.a");
        write(&archive, "");
        write(&release.join("build").join("lamella-runtime-support-1").join("output"), "");
        assert!(license_for(Some(&archive)).is_err_and(|why| why.starts_with("No file beside ")));

        let license = release.join("build/lamella-wifi-rp2350-2/out/wifi-images/LICENSE.RP");
        write(&license, "Redistribution and use\n");
        assert_eq!(license_for(Some(&archive)), Ok(license));
        let _ = std::fs::remove_dir_all(target);
    }

    /// A publish writes the license's file beside its image, under one name wherever it came from, and over
    /// the one that an earlier publish wrote.
    #[test]
    fn a_publish_puts_the_license_beside_its_image() {
        let root = folder("published");
        let image = root.join("obj").join("Hello.elf");
        write(&image, "an image");
        let license = root.join("wifi-images").join("LICENSE.RP");
        for text in ["Redistribution and use\n", "another text\n"] {
            write(&license, text);
            assert_eq!(put_beside(&image, &license), Ok(()));
            let beside = std::fs::read_to_string(root.join("obj").join("THIRD-PARTY-NOTICES.txt"));
            assert_eq!(beside.expect("the notices"), text);
        }
        let why = put_beside(&image, &root.join("gone.txt")).expect_err("no license to read");
        assert!(why.contains("gone.txt"), "{why}");
        let _ = std::fs::remove_dir_all(root);
    }
}
