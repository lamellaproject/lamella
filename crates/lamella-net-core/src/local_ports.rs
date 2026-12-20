//! The local ports that a network stack on a board chooses by itself: one for each connection that a
//! program opens, and one for each socket that it binds to port 0.

/// The first port of the dynamic range, 49152 to 65535, which IANA assigns to no service (RFC 6335,
/// section 6).
const DYNAMIC_FIRST: u16 = 49152;

/// The dynamic range holds 2 to the power of 14 ports.
const DYNAMIC_BITS: u32 = 14;

/// Hands out the ports of the dynamic range one after another, from a first port that a random seed
/// chooses.
///
/// # Why the first port is not always the same
///
/// A server's computer may remember a closed connection for some minutes (RFC 9293, section 3.6.1).
/// During that time it may not answer a request for a new connection that has the same two addresses
/// and the same two ports (RFC 6056, section 2.3). If the count always started at the same port, a
/// program that calls one server would ask for such a connection whenever somebody runs it again
/// soon after its last run, and it would wait until the server's computer has forgotten the old
/// connection.
///
/// The ports count up, so that a port comes a second time only when all the others have been used.
///
/// # The seed
///
/// The same seed gives the same ports, so every network stack needs a different one, also after a
/// reset of the board. Where the chip has a random number generator, take the seed from it.
#[derive(Clone, Debug)]
pub struct LocalPorts {
    next: u16,
}

impl LocalPorts {
    /// The dynamic range's ports, from the first one that `random_seed` chooses.
    #[must_use]
    pub fn new(random_seed: u64) -> Self {
        // Multiplicative hashing by 2 to the power of 64 divided by the golden ratio, made odd. The
        // product's highest bits depend on every bit of the seed, so two seeds that differ by a few
        // milliseconds of a clock still choose ports that are far apart.
        const SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;
        let offset = random_seed.wrapping_mul(SPREAD) >> (u64::BITS - DYNAMIC_BITS);
        Self { next: DYNAMIC_FIRST + offset as u16 }
    }

    /// The next port that `in_use` does not name, or `None` when it names every port of the range.
    ///
    /// `in_use` says whether one of the stack's own sockets has a port already. A program may have
    /// bound a socket to a port of this range itself, or a socket may still have the port it got when
    /// the count last passed there.
    pub fn take(&mut self, in_use: impl Fn(u16) -> bool) -> Option<u16> {
        for _ in 0..1u32 << DYNAMIC_BITS {
            let port = self.next;
            self.next = port.checked_add(1).unwrap_or(DYNAMIC_FIRST);
            if !in_use(port) {
                return Some(port);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn first(random_seed: u64) -> u16 {
        LocalPorts::new(random_seed).take(|_| false).expect("a free port")
    }

    /// The distance between two ports, counted the shorter way around the range.
    fn apart(one: u16, other: u16) -> u16 {
        let distance = one.abs_diff(other);
        distance.min((1 << DYNAMIC_BITS) - distance)
    }

    #[test]
    fn two_seeds_start_at_two_ports() {
        assert_ne!(first(0x0123_4567_89ab_cdef), first(0xfedc_ba98_7654_3210));
        assert_eq!(first(7), first(7), "the same seed starts at the same port");
    }

    /// Seeds that are close together are what a board without a random number generator has: its
    /// serial number and the few milliseconds since its reset.
    #[test]
    fn seeds_that_are_close_together_start_far_apart() {
        for seed in [0, 1, 7, 0x6c61_6d65_6c6c_6100, u64::MAX - 8] {
            for step in 1..=8 {
                let distance = apart(first(seed), first(seed + step));
                assert!(distance > 500, "seeds {seed} and {seed} + {step} start {distance} apart");
            }
        }
    }

    /// Every one of the seed's bits can move the first port.
    #[test]
    fn every_bit_of_the_seed_counts() {
        for bit in 0..u64::BITS {
            assert_ne!(first(0), first(1 << bit), "bit {bit} changes nothing");
        }
    }

    #[test]
    fn the_ports_count_up_and_start_over_at_the_end_of_the_range() {
        let mut ports = LocalPorts { next: u16::MAX - 1 };
        let taken: Vec<_> = (0..4).map(|_| ports.take(|_| false)).collect();
        assert_eq!(taken, [65534, 65535, 49152, 49153].map(Some));
    }

    /// Whatever the seed, the ports are the dynamic range's, and all of them come before one comes
    /// again.
    #[test]
    fn every_port_of_the_range_comes_once() {
        let mut ports = LocalPorts::new(0x5eed);
        let taken: BTreeSet<u16> = (0..1 << DYNAMIC_BITS).filter_map(|_| ports.take(|_| false)).collect();
        assert_eq!(taken.len(), 1 << DYNAMIC_BITS);
        assert_eq!((taken.first(), taken.last()), (Some(&DYNAMIC_FIRST), Some(&u16::MAX)));
    }

    #[test]
    fn a_port_in_use_is_passed_over() {
        let mut ports = LocalPorts { next: 50000 };
        assert_eq!(ports.take(|port| port == 50000 || port == 50001), Some(50002));
        assert_eq!(ports.take(|_| false), Some(50003));
    }

    #[test]
    fn no_port_is_left_when_all_are_in_use() {
        assert_eq!(LocalPorts::new(1).take(|_| true), None);
    }
}
