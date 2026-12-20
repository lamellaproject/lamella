//! Provides the radio's firmware images to a build for a board. A build for a computer, such as the
//! tests', has no radio, so it needs neither a download nor a folder of images.

fn main() {
    println!("cargo:rerun-if-env-changed={}", lamella_wifi_images::IMAGES_DIR_ENV);
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        provide_wifi_images();
    }
}

/// Puts the radio's images into `OUT_DIR/wifi-images`, where the crate includes them. They are
/// downloaded from the project that publishes them, at a pinned commit. For a build with no network,
/// `LAMELLA_WIFI_IMAGES_DIR` names a folder that holds them. Both ways check every file against its
/// pinned hash. `LAMELLA_WIFI_VERSION` is the version that the radio's firmware must answer with. A
/// build that cannot provide the images stops here and says why.
fn provide_wifi_images() {
    let dest = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("wifi-images");
    let prefetched = std::env::var_os(lamella_wifi_images::IMAGES_DIR_ENV).map(std::path::PathBuf::from);
    if let Err(error) = lamella_wifi_images::provide(&dest, prefetched.as_deref()) {
        panic!("the Wi-Fi radio's images could not be provided: {error}");
    }
    println!("cargo:rustc-env=LAMELLA_WIFI_VERSION={}", lamella_wifi_images::VERSION);
}
