//! The rustls engine of a compiled program: the device client that the interpreter's firmware runs
//! (`lamella-tls-rustls`), with the Mozilla roots, and what it needs of the image around it.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;

use lamella_tls_rustls::{Area, Device, ExchangeStack, RustlsDevice};

use crate::engine_stack::{ENGINE_STACK_BYTES, EngineStack};
use crate::records::Records;
use crate::{rt_alloc, tls_cells};

/// What the engine needs of the image.
pub struct RustlsPlatform {
    /// Fills a buffer from the chip's random number generator, and answers whether it did. A session that gets no random
    /// numbers fails.
    pub random: fn(&mut [u8]) -> bool,
    /// The date, in seconds since 1970, or 0 as long as the program has not set its clock. The engine checks the dates of every
    /// certificate and refuses them all until then.
    pub unix_seconds: fn() -> u64,
    /// Memory for the records of the sessions ([`crate::records`]), as its address and its length, aligned to 16 bytes. Without
    /// it they come from the network's region, which must then have the room.
    pub records: Option<(*mut u8, usize)>,
    /// Memory for the test harness's server and its stack, in the same form, or `None` for the network's region. A board has no
    /// server, so what its region and its engine's stack need shows only where the server takes nothing of either.
    #[cfg(feature = "tls-test-server")]
    pub server: Option<(*mut u8, usize)>,
}

/// Installs the rustls engine, on a stack of its own. Answers `false`, with no engine installed, when the network's region has
/// no room for that stack or no region was given yet.
///
/// # Safety
/// The records' memory must be writable and used by nothing else for as long as the image runs.
pub unsafe fn install_rustls(platform: RustlsPlatform) -> bool {
    let Some(cells) = tls_cells() else { return false };
    let Ok(layout) = Layout::from_size_align(ENGINE_STACK_BYTES, 16) else { return false };
    let memory = rt_alloc(layout);
    if memory.is_null() {
        return false;
    }
    unsafe {
        (*cells).stack = Some(EngineStack::new(memory, ENGINE_STACK_BYTES));
        (*cells).records = platform.records.map(|(base, length)| Records::new(base, length));
        #[cfg(feature = "tls-test-server")]
        {
            (*cells).server = platform.server.map(|(base, length)| Records::new(base, length));
        }
    }
    let device: &'static Device = Box::leak(Box::new(Device::new(platform.random, ExchangeStack::Caller)));
    let mut engine = RustlsDevice::with_allocator(device, platform.unix_seconds, same_area, record_buffer);
    #[cfg(not(feature = "tls-test-root"))]
    engine.set_system_roots(|issuer, index| lamella_tls_roots::roots_for_issuer(issuer).nth(index));
    #[cfg(feature = "tls-test-root")]
    engine.set_system_roots(crate::test_server::own_root);
    #[cfg(feature = "tls-test-server")]
    let Some(engine) = crate::test_server::beside(engine, device, platform.random) else { return false };
    #[cfg(not(feature = "tls-test-server"))]
    let engine = Box::new(engine);
    crate::install_tls(engine);
    true
}

/// The engine's private state comes from the network's region, where every block of the archive's allocator comes from, so there
/// is no area to choose.
fn same_area(_: Area) -> Area {
    Area::Default
}

/// An empty vector for a session's records or for the copy of a certificate.
fn record_buffer(capacity: usize) -> Option<Vec<u8>> {
    let records = tls_cells().and_then(|cells| unsafe { (*core::ptr::addr_of!((*cells).records)).as_ref() });
    match records {
        Some(records) => records.vector(capacity),
        None => {
            let mut buffer = Vec::new();
            buffer.try_reserve_exact(capacity).ok()?;
            Some(buffer)
        }
    }
}
