//! Run portable ML-KEM on a stack that has the room for it, and erase
//! what it left there. Only the serialized keys, ciphertext and result
//! cross this boundary.

use alloc::{vec, vec::Vec};
use core::mem::MaybeUninit;
use libcrux_ml_kem::mlkem768::{MlKem768Ciphertext, MlKem768PrivateKey, portable};
use rustls::{Error, crypto::SecureRandom};
use zeroize::Zeroizing;

use crate::Random;

pub(super) const PUBLIC: usize = 1184;
pub(super) const CIPHERTEXT: usize = 1088;
const PRIVATE: usize = 2400;

/// The stack for the post-quantum key exchange, the one operation here that
/// needs far more than a small thread has. No part of it is kept between two
/// exchanges, and each one erases what it left there.
#[derive(Clone, Copy, Debug)]
pub enum ExchangeStack {
    /// The stack that the engine is called on. A bare-metal Arm core must run
    /// it as its main stack and with a limit. An exchange fails where fewer
    /// than [`EXCHANGE_STACK_BYTES`] are left above that limit. On an x86-64
    /// host the exchange takes memory from the heap instead.
    Caller,
    /// Memory that this function lends for one exchange.
    Lent(LendStack),
}

/// Call the closure once with at least [`EXCHANGE_STACK_BYTES`] that nothing
/// else uses until it returns, aligned to 16 bytes. Do not call it when the
/// memory is in use, and the exchange fails. The memory holds secrets while
/// the closure runs, so give it only memory inside the chip.
pub type LendStack = fn(&mut dyn FnMut(&mut [MaybeUninit<u8>]));

/// How much stack an exchange needs: the second number on a bare-metal Arm
/// core, the first in an unoptimized build for an x86-64 host.
pub const EXCHANGE_STACK_BYTES: usize = if cfg!(target_arch = "x86_64") {
    2 * 1024 * 1024
} else {
    52 * 1024
};

pub(super) struct Key {
    private: Zeroizing<Vec<u8>>,
    stack: ExchangeStack,
}

impl Key {
    pub(super) fn generate(
        random: Random,
        stack: ExchangeStack,
        public: &mut [u8],
    ) -> Result<Self, Error> {
        let mut seed = Zeroizing::new(vec![0; 64]);
        random.fill(&mut seed)?;
        let mut private = Zeroizing::new(vec![0; PRIVATE]);
        scratch::run(
            stack,
            &mut Job::Generate {
                seed: &seed,
                public,
                private: &mut private,
            },
        )?;
        Ok(Self { private, stack })
    }

    pub(super) fn decapsulate(&self, ciphertext: &[u8], shared: &mut [u8]) -> Result<(), Error> {
        scratch::run(
            self.stack,
            &mut Job::Decapsulate {
                private: &self.private,
                ciphertext,
                shared,
            },
        )
    }
}

enum Job<'a> {
    Generate {
        seed: &'a [u8],
        public: &'a mut [u8],
        private: &'a mut [u8],
    },
    Decapsulate {
        private: &'a [u8],
        ciphertext: &'a [u8],
        shared: &'a mut [u8],
    },
}

// Keep all calls into libcrux below this function, including key decoding, so
// that its frame is the first one to erase. The callback cannot unwind or
// retain pointers to the temporary stack.
#[inline(never)]
extern "C" fn execute(job: &mut Job<'_>) -> bool {
    match job {
        Job::Generate {
            seed,
            public,
            private,
        } => {
            let Ok(seed) = (*seed).try_into() else {
                return false;
            };
            let pair = portable::generate_key_pair(seed);
            public.copy_from_slice(pair.public_key().as_slice());
            private.copy_from_slice(pair.private_key().as_slice());
        }
        Job::Decapsulate {
            private,
            ciphertext,
            shared,
        } => {
            let Ok(key) = MlKem768PrivateKey::try_from(*private) else {
                return false;
            };
            let Ok(ct) = MlKem768Ciphertext::try_from(*ciphertext) else {
                return false;
            };
            if !portable::validate_private_key(&key, &ct) {
                return false;
            }
            shared.copy_from_slice(&portable::decapsulate(&key, &ct));
        }
    }
    true
}

#[allow(unsafe_code)]
mod scratch {
    use super::{ExchangeStack, Job, execute};
    use core::mem::MaybeUninit;
    use rustls::Error;
    use zeroize::Zeroize;

    type Entry = extern "C" fn(&mut Job<'_>) -> bool;

    fn unavailable() -> Error {
        Error::General("ML-KEM scratch unavailable or invalid input".into())
    }

    #[cfg(any(target_arch = "x86_64", all(target_arch = "arm", target_os = "none")))]
    pub(super) fn run(stack: ExchangeStack, job: &mut Job<'_>) -> Result<(), Error> {
        match stack {
            ExchangeStack::Caller => on_the_callers(job),
            ExchangeStack::Lent(lend) => {
                let mut result = Err(unavailable());
                lend(&mut |memory| result = invoke(job, memory));
                result
            }
        }
    }

    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "arm", target_os = "none"))))]
    pub(super) fn run(_: ExchangeStack, _: &mut Job<'_>) -> Result<(), Error> {
        Err(unavailable())
    }

    #[cfg(all(target_arch = "arm", target_os = "none"))]
    fn on_the_callers(job: &mut Job<'_>) -> Result<(), Error> {
        if stack_left() < super::EXCHANGE_STACK_BYTES {
            return Err(unavailable());
        }
        let valid = execute(job);
        // Safety: The stack has a limit, or the check above had refused it,
        // and the frames of the call are gone.
        unsafe { erase_below() };
        if valid { Ok(()) } else { Err(unavailable()) }
    }

    /// How many bytes the main stack has left above its limit. None on a
    /// stack without a limit, on the process stack and in an interrupt.
    #[cfg(all(target_arch = "arm", target_os = "none"))]
    #[unsafe(naked)]
    extern "C" fn stack_left() -> usize {
        core::arch::naked_asm!(
            "mrs r0, CONTROL",
            "tst r0, #3",
            "bne 2f",
            "mrs r0, IPSR",
            "cmp r0, #0",
            "bne 2f",
            "mrs r1, MSPLIM",
            "cmp r1, #0",
            "beq 2f",
            "mov r0, sp",
            "subs r0, r0, r1",
            "bx lr",
            "2:",
            "movs r0, #0",
            "bx lr",
        )
    }

    /// Write zeros from the stack's limit up to the caller's frame.
    ///
    /// # Safety
    /// The stack must have a limit, and nothing below the caller's frame may
    /// be in use.
    #[cfg(all(target_arch = "arm", target_os = "none"))]
    #[unsafe(naked)]
    unsafe extern "C" fn erase_below() {
        core::arch::naked_asm!(
            "mrs r0, MSPLIM",
            "mov r1, sp",
            "movs r2, #0",
            "2:",
            "cmp r0, r1",
            "bhs 3f",
            "str r2, [r0], #4",
            "b 2b",
            "3:",
            "bx lr",
        )
    }

    #[cfg(target_arch = "x86_64")]
    fn on_the_callers(job: &mut Job<'_>) -> Result<(), Error> {
        // Host conformance may run concurrent clients in debug builds.
        let mut stack = alloc::boxed::Box::<[u8]>::new_uninit_slice(2 * 1024 * 1024);
        invoke(job, &mut stack)
    }

    #[cfg(any(target_arch = "x86_64", all(target_arch = "arm", target_os = "none")))]
    fn invoke(job: &mut Job<'_>, stack: &mut [MaybeUninit<u8>]) -> Result<(), Error> {
        if stack.len() < super::EXCHANGE_STACK_BYTES {
            return Err(unavailable());
        }
        let bounds = stack.as_mut_ptr_range();
        // Safety: Both callers supply a dedicated, disjoint stack. The
        // trampoline restores the original stack before returning. Stack
        // padding may be uninitialized, hence the MaybeUninit slice.
        let valid = unsafe { switch(job, bounds.start, bounds.end, execute) };
        stack.zeroize();
        if valid { Ok(()) } else { Err(unavailable()) }
    }

    // The entry checks reject a nonzero CONTROL & 3 or a nonzero IPSR.
    // Save SP and MSPLIM, set the scratch limit before switching SP,
    // then restore SP before restoring MSPLIM on return.
    #[cfg(all(target_arch = "arm", target_os = "none"))]
    #[unsafe(naked)]
    unsafe extern "C" fn switch(
        _: &mut Job<'_>,
        _: *mut MaybeUninit<u8>,
        _: *mut MaybeUninit<u8>,
        _: Entry,
    ) -> bool {
        core::arch::naked_asm!(
            "mrs r12, CONTROL",
            "tst r12, #3",
            "bne 2f",
            "mrs r12, IPSR",
            "cmp r12, #0",
            "bne 2f",
            "push {{r4, r5, r6, lr}}",
            "mov r4, sp",
            "mrs r5, MSPLIM",
            "msr MSPLIM, r1",
            "mov sp, r2",
            "blx r3",
            "mov sp, r4",
            "msr MSPLIM, r5",
            "pop {{r4, r5, r6, pc}}",
            "2:",
            "movs r0, #0",
            "bx lr",
        )
    }

    // Preserve the original SP in a callee-saved register. The Windows
    // calling convention also requires home space above the return address.
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    #[unsafe(naked)]
    unsafe extern "C" fn switch(
        _: &mut Job<'_>,
        _: *mut MaybeUninit<u8>,
        _: *mut MaybeUninit<u8>,
        _: Entry,
    ) -> bool {
        core::arch::naked_asm!(
            "push r12",
            "mov r12, rsp",
            "mov rsp, r8",
            "and rsp, -16",
            "sub rsp, 32",
            "call r9",
            "mov rsp, r12",
            "pop r12",
            "ret",
        )
    }

    #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
    #[unsafe(naked)]
    unsafe extern "C" fn switch(
        _: &mut Job<'_>,
        _: *mut MaybeUninit<u8>,
        _: *mut MaybeUninit<u8>,
        _: Entry,
    ) -> bool {
        core::arch::naked_asm!(
            "push r12",
            "mov r12, rsp",
            "mov rsp, rdx",
            "and rsp, -16",
            "call rcx",
            "mov rsp, r12",
            "pop r12",
            "ret",
        )
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    #[test]
    fn an_exchange_runs_on_the_memory_that_it_is_lent_and_fails_without_it() {
        use super::{Key, PUBLIC};
        use crate::Random;
        use core::sync::atomic::{AtomicUsize, Ordering};
        static LENT: AtomicUsize = AtomicUsize::new(0);
        let random = Random(|bytes| {
            bytes.fill(7);
            true
        });
        let lent = ExchangeStack::Lent(|run| {
            let mut area = alloc::boxed::Box::<[u8]>::new_uninit_slice(2 * 1024 * 1024);
            run(&mut area);
            // Safety: The exchange initializes every byte to zero at its end.
            assert!(area.iter().all(|x| unsafe { x.assume_init() } == 0));
            LENT.fetch_add(1, Ordering::Relaxed);
        });
        let mut with_lent = [0; PUBLIC];
        let key = Key::generate(random, lent, &mut with_lent).unwrap();
        let mut with_own = [0; PUBLIC];
        assert!(Key::generate(random, ExchangeStack::Caller, &mut with_own).is_ok());
        assert_eq!(with_lent, with_own);
        assert!(
            key.decapsulate(&[1; super::CIPHERTEXT], &mut [0; 32])
                .is_ok()
        );
        assert_eq!(LENT.load(Ordering::Relaxed), 2);

        let refused = ExchangeStack::Lent(|_| {});
        assert!(Key::generate(random, refused, &mut with_lent).is_err());
        let short = ExchangeStack::Lent(|run| run(&mut [MaybeUninit::uninit(); 1024]));
        assert!(Key::generate(random, short, &mut with_lent).is_err());
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    #[test]
    fn erases_every_byte_on_success_and_error() {
        use super::{PRIVATE, PUBLIC};
        let mut area = alloc::boxed::Box::<[u8]>::new_uninit_slice(2 * 1024 * 1024);
        for len in [64, 63] {
            area.fill(MaybeUninit::new(0xa5));
            let mut job = Job::Generate {
                seed: &[7; 64][..len],
                public: &mut [0; PUBLIC],
                private: &mut [0; PRIVATE],
            };
            assert_eq!(invoke(&mut job, &mut area).is_ok(), len == 64);
            // Safety: invoke initializes every byte to zero on both paths.
            assert!(area.iter().all(|x| unsafe { x.assume_init() } == 0));
        }
    }
}
