//! Hands the bare-metal link its memory layout. Host builds (the stub main) link normally.

#[path = "../lamella-serve-core/src/resident_corlib.rs"]
mod resident_corlib;

// The store's routines; build.rs uses only the generator and the ESP32-C6's facts.
#[allow(dead_code)]
#[path = "store/routines.rs"]
mod routines;

fn main() {
    println!("cargo:rerun-if-changed=memory-esp32c6.x");
    write_store_block();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        // One family map: the ESP32-C6 image the chip boots directly from flash (RISC-V) --
        // .text/.rodata execute in place from the 0x42000000 flash window, .data/.bss/stack in
        // HP SRAM.
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("memory-esp32c6.x");
        // Every bare-metal image this package links takes this memory map: the firmware binaries,
        // and the examples when the package has an `examples/` directory. Cargo refuses an examples
        // instruction from a package with no example target, so it is emitted only then.
        println!("cargo:rustc-link-arg-bins=-T{}", script.display());
        if std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").is_dir() {
            println!("cargo:rustc-link-arg-examples=-T{}", script.display());
        }
    }
    // A `resident-corlib` build embeds a corlib through include_bytes!(env!("LAMELLA_CORLIB_IMAGE")).
    // The `esp32c6` part feature builds the full runtime, so the default is the every-feature corlib.
    resident_corlib::default_resident_corlib(
        "CARGO_FEATURE_RESIDENT_CORLIB",
        resident_corlib::RuntimeTier::Full,
    );
    // A `baked-app` build embeds a program through include_bytes!(env!("LAMELLA_APP_IMAGE")). Unlike
    // the corlib there is no sensible default program, so this is REQUIRED when the feature is on --
    // and the panic names the variable, because a build that silently embedded a placeholder would
    // flash a board with something nobody chose.
    if std::env::var("CARGO_FEATURE_BAKED_APP").is_ok()
        && std::env::var("LAMELLA_APP_IMAGE").is_err()
    {
        panic!(
            "the `baked-app` feature embeds a program: set LAMELLA_APP_IMAGE=<path to a .dll (a bare \
             PE, with `resident-corlib`) or a baked .lmli image>"
        );
    }
    println!("cargo:rerun-if-env-changed=LAMELLA_APP_IMAGE");
    if std::env::var("CARGO_FEATURE_PYTHON").is_ok() {
        embed_python_bundle();
    }
}

/// Writes the store's block to `store_block.rs` in the build's output folder: the words the firmware
/// copies to its RAM and runs to write its own flash, for the ESP32-C6's flash pins, its cache
/// invalidate and its flash window, and where the page program routine and the entry start in them.
///
/// The words come from `store/routines.rs`, whose tests run the same block on the flash route's model
/// of the chip, and hold it equal to this file.
fn write_store_block() {
    println!("cargo:rerun-if-changed=store/routines.rs");
    let block = routines::store_routines(
        &lamella_esp_chip::ESP32_C6_FLASH_PINS,
        &routines::ESP32_C6_INVALIDATE,
        routines::ESP32_C6_WINDOW,
        routines::ESP32_C6_WINDOW_LEN,
    )
    .unwrap_or_else(|why| panic!("the store's block for the ESP32-C6 was refused: {why}"));
    let mut text = String::from(
        "/// The store's block for the ESP32-C6, in words for RAM: the flash route's transfer routine, its\n\
         /// page program routine and the store's entry.\n",
    );
    text.push_str(&format!("pub const STORE_BLOCK: [u32; {}] = [\n", block.words.len()));
    for line in block.words.chunks(6) {
        let words: Vec<String> = line.iter().map(|word| format!("0x{word:08X},")).collect();
        text.push_str(&format!("    {}\n", words.join(" ")));
    }
    text.push_str("];\n");
    text.push_str("/// Where the page program routine starts, in bytes from the block's start.\n");
    text.push_str(&format!("pub const STORE_PAGE_PROGRAM: u32 = {};\n", block.page_program));
    text.push_str("/// Where the store's entry starts, in bytes from the block's start.\n");
    text.push_str(&format!("pub const STORE_ENTRY: u32 = {};\n", block.entry));
    let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("store_block.rs");
    std::fs::write(&out, text).expect("write the store's block");
}

/// Places the Python bundle the Python firmware runs where that firmware can include it.
///
/// `LAMELLA_PY_BUNDLE` names a bundle file (what the `py-bundle` tool writes); with the variable
/// unset the firmware gets an empty placeholder instead, which is the arm that measures the
/// interpreter's flash cost alone -- a bundle costs its own byte length, accounted separately from
/// the interpreter that runs it.
fn embed_python_bundle() {
    println!("cargo:rerun-if-env-changed=LAMELLA_PY_BUNDLE");
    let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("bundle.lpyc");
    match std::env::var("LAMELLA_PY_BUNDLE") {
        Ok(source) if !source.is_empty() => {
            println!("cargo:rerun-if-changed={source}");
            let bytes = std::fs::read(&source).unwrap_or_else(|e| {
                panic!("LAMELLA_PY_BUNDLE names {source}, which did not read: {e}")
            });
            std::fs::write(&out, bytes).expect("write the embedded bundle");
        }
        _ => std::fs::write(&out, [0u8; 64]).expect("write the placeholder bundle"),
    }
    embed_python_heap_size();
}

/// Fixes the object heap the Python firmware reserves out of its arena.
///
/// `LAMELLA_PY_HEAP_BYTES` overrides the default. It is a build-time constant rather than a run-time
/// one because the reservation happens before the program runs, and because a size gate that could
/// be changed after linking would not be measuring the binary it flashed.
fn embed_python_heap_size() {
    println!("cargo:rerun-if-env-changed=LAMELLA_PY_HEAP_BYTES");
    const DEFAULT_HEAP_BYTES: usize = 32 * 1024;
    let bytes = std::env::var("LAMELLA_PY_HEAP_BYTES")
        .ok()
        .filter(|value| !value.is_empty())
        .map_or(DEFAULT_HEAP_BYTES, |value| {
            value.parse().unwrap_or_else(|e| {
                panic!("LAMELLA_PY_HEAP_BYTES is {value}, which is not a byte count: {e}")
            })
        });
    let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("py_heap.rs");
    std::fs::write(&out, format!("const PY_HEAP_BYTES: usize = {bytes};\n"))
        .expect("write the heap-size constant");
}
