//! Sizes the console ring (`console-memory`) for the part the archive's target serves. The archive is
//! built once per instruction set. On a Nordic part the linked image lays the ring among its statics,
//! and the heap takes the RAM they leave, so every byte of the ring is one the heap does not have; on
//! the RP2350 the statics window is most of RAM. So the size follows the target, and a Thumb-1 board
//! build whose RAM has the room asks for the larger ring with `console-ring-16k`.
//!
//! Gives an RP2350 image's green threads their stacks, 16 KB each with a limit (`guarded_stacks`). A board
//! build for the Cortex-M33 is an RP2350's, since every other board links the Thumb-1 archive, and the
//! image plan of that part keeps the RAM those stacks lie in. `worker-stacks-16k` asks for them without a
//! board.
//!
//! Says whether this is a board's build (`board_build`): one with a `board-*` feature, or with one of the two that only
//! a board has, its radio and its PSRAM. The library refuses a feature that is for testing alone there.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(console_ring_16k)");
    let target = std::env::var("TARGET").unwrap_or_default();
    let asked = std::env::var_os("CARGO_FEATURE_CONSOLE_RING_16K").is_some();
    if target.starts_with("thumbv8m") || asked {
        println!("cargo::rustc-cfg=console_ring_16k");
    }
    println!("cargo::rustc-check-cfg=cfg(guarded_stacks)");
    let board = std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("CARGO_FEATURE_BOARD_"));
    println!("cargo::rustc-check-cfg=cfg(board_build)");
    let of_a_board = ["CARGO_FEATURE_WIFI", "CARGO_FEATURE_PSRAM_HEAP"];
    if board || of_a_board.iter().any(|name| std::env::var_os(name).is_some()) {
        println!("cargo::rustc-cfg=board_build");
    }
    let asked = std::env::var_os("CARGO_FEATURE_WORKER_STACKS_16K").is_some();
    if target.starts_with("thumbv8m.main") {
        if board || asked {
            println!("cargo::rustc-cfg=guarded_stacks");
        }
    } else if asked {
        panic!("worker-stacks-16k is the RP2350's plan; build it for thumbv8m.main-none-eabi, not {target}");
    }
}
