//! A string of bits in the order a JTAG scan shifts them.

use core::fmt;

/// A string of bits in shift order: bit 0 is the first bit shifted in on TDI, or the first bit
/// captured from TDO.
///
/// A register's value maps onto it least significant bit first, because a JTAG shift register shifts
/// its least significant bit out first and takes the next bit in at its most significant end (IHI 0031G,
/// B3.2.3 and B3.3).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Bits {
    bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    /// An empty string.
    pub const fn new() -> Self {
        Self { bytes: Vec::new(), len: 0 }
    }

    /// An empty string with room for `bits` bits.
    pub fn with_capacity(bits: usize) -> Self {
        Self { bytes: Vec::with_capacity(bits.div_ceil(8)), len: 0 }
    }

    /// The low `len` bits of `value`, least significant first.
    ///
    /// # Panics
    /// If `len` is more than 64.
    pub fn from_value(value: u64, len: usize) -> Self {
        assert!(len <= 64, "a value holds at most 64 bits, and {len} were asked for");
        let mut bits = Self::with_capacity(len);
        for index in 0..len {
            bits.push((value >> index) & 1 == 1);
        }
        bits
    }

    /// `len` copies of `bit`.
    pub fn repeat(bit: bool, len: usize) -> Self {
        let fill = if bit { 0xff } else { 0x00 };
        let mut bits = Self { bytes: vec![fill; len.div_ceil(8)], len };
        bits.clear_unused();
        bits
    }

    /// How many bits the string holds.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the string holds no bits.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bit `index`, or `None` past the end.
    pub fn get(&self, index: usize) -> Option<bool> {
        (index < self.len).then(|| (self.bytes[index / 8] >> (index % 8)) & 1 == 1)
    }

    /// Appends `bit`.
    pub fn push(&mut self, bit: bool) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if bit {
            self.bytes[self.len / 8] |= 1 << (self.len % 8);
        }
        self.len += 1;
    }

    /// Appends every bit of `other`, in order.
    pub fn extend(&mut self, other: &Bits) {
        for bit in other.iter() {
            self.push(bit);
        }
    }

    /// Appends the first `count` bits of `packed`, where each byte holds eight bits with its least
    /// significant bit first: the packing an adapter returns captured TDO bits in.
    ///
    /// # Panics
    /// If `packed` holds fewer than `count` bits.
    pub fn extend_packed(&mut self, packed: &[u8], count: usize) {
        assert!(
            count <= packed.len() * 8,
            "{count} bits were asked of {} bytes, which hold {}",
            packed.len(),
            packed.len() * 8
        );
        if self.len.is_multiple_of(8) {
            let whole = count / 8;
            self.bytes.extend_from_slice(&packed[..whole]);
            self.len += whole * 8;
            for index in whole * 8..count {
                self.push((packed[index / 8] >> (index % 8)) & 1 == 1);
            }
        } else {
            for index in 0..count {
                self.push((packed[index / 8] >> (index % 8)) & 1 == 1);
            }
        }
    }

    /// The `len` bits from `start` as a number, bit `start` its least significant bit.
    ///
    /// # Panics
    /// If `len` is more than 64, or the bits run past the end.
    pub fn value(&self, start: usize, len: usize) -> u64 {
        assert!(len <= 64, "a value holds at most 64 bits, and {len} were asked for");
        assert!(
            start + len <= self.len,
            "bits {start}..{} were asked of a string of {}",
            start + len,
            self.len
        );
        (0..len).fold(0, |value, offset| {
            let bit = (self.bytes[(start + offset) / 8] >> ((start + offset) % 8)) & 1;
            value | (u64::from(bit) << offset)
        })
    }

    /// The `len` bits from `start`, as a string of their own.
    ///
    /// # Panics
    /// If the bits run past the end.
    pub fn slice(&self, start: usize, len: usize) -> Bits {
        assert!(
            start + len <= self.len,
            "bits {start}..{} were asked of a string of {}",
            start + len,
            self.len
        );
        let mut out = Bits::with_capacity(len);
        for index in start..start + len {
            out.push((self.bytes[index / 8] >> (index % 8)) & 1 == 1);
        }
        out
    }

    /// Every bit, in shift order.
    pub fn iter(&self) -> impl Iterator<Item = bool> + '_ {
        (0..self.len).map(|index| (self.bytes[index / 8] >> (index % 8)) & 1 == 1)
    }

    /// Zeroes the bits of the last byte past the end, so two strings of the same bits compare equal.
    fn clear_unused(&mut self) {
        if !self.len.is_multiple_of(8) {
            let last = self.len / 8;
            self.bytes[last] &= (1u8 << (self.len % 8)) - 1;
        }
    }
}

/// Shows the bits in shift order, the first bit leftmost.
impl fmt::Debug for Bits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bits[{}](", self.len)?;
        for bit in self.iter() {
            f.write_str(if bit { "1" } else { "0" })?;
        }
        f.write_str(")")
    }
}

impl FromIterator<bool> for Bits {
    fn from_iter<I: IntoIterator<Item = bool>>(iter: I) -> Self {
        let mut bits = Bits::new();
        for bit in iter {
            bits.push(bit);
        }
        bits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_shifts_least_significant_bit_first() {
        let bits = Bits::from_value(0b1101, 4);
        assert_eq!(bits.iter().collect::<Vec<_>>(), [true, false, true, true]);
        assert_eq!(bits.value(0, 4), 0b1101);
        assert_eq!(bits.value(1, 3), 0b110);
    }

    #[test]
    fn packed_bytes_unpack_least_significant_bit_first() {
        let mut bits = Bits::new();
        bits.extend_packed(&[0b0000_0110, 0b1000_0001], 12);
        assert_eq!(bits.len(), 12);
        assert_eq!(bits.value(0, 12), 0b0001_0000_0110);
        let mut unaligned = Bits::from_value(1, 1);
        unaligned.extend_packed(&[0b0000_0110, 0b1000_0001], 12);
        assert_eq!(unaligned.value(1, 12), 0b0001_0000_0110);
        assert!(unaligned.get(0).unwrap());
    }

    #[test]
    fn a_repeated_bit_compares_equal_to_the_same_bits_pushed() {
        let pushed: Bits = std::iter::repeat_n(true, 11).collect();
        assert_eq!(Bits::repeat(true, 11), pushed);
        assert_eq!(Bits::repeat(false, 3), Bits::from_value(0, 3));
    }

    #[test]
    fn a_slice_and_a_value_agree() {
        let bits = Bits::from_value(0xDEAD_BEEF_0123_4567, 64);
        assert_eq!(bits.slice(8, 16).value(0, 16), 0x2345);
        assert_eq!(bits.value(32, 32), 0xDEAD_BEEF);
        assert_eq!(bits.get(64), None);
    }

    #[test]
    #[should_panic(expected = "bits 60..68")]
    fn a_value_past_the_end_panics() {
        Bits::from_value(0, 64).value(60, 8);
    }
}
