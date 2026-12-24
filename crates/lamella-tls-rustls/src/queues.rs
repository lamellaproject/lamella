//! How much of what the server sends a session can hold at once.

/// The longest record a server may send: the largest payload TLS allows, the
/// allowance TLS gives a cipher for the bytes it adds, and the record's header.
pub(crate) const LONGEST_RECORD: usize = 16_384 + 2048 + 5;

/// The longest handshake message that rustls accepts.
const LONGEST_HANDSHAKE_MESSAGE: usize = 0xffff;

// A plaintext write fits one fragment, leaving room for control traffic.
pub(crate) const FRAGMENT: usize = 4096;
pub(crate) const OUTGOING: usize = FRAGMENT + 128;

/// The size of a session's two queues for what the server sends: the bytes
/// received and not yet processed, and the plaintext that the program has not
/// yet read. Together the two never hold more than one queue's size.
///
/// The queue of received bytes holds a handshake message that spans several
/// records until its last record arrives, so it has room for the longest
/// handshake message that a session accepts and the record after it. A server
/// whose handshake message is longer, such as one that sends a long chain of
/// certificates, fails the handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordQueues {
    handshake_message: usize,
}

impl RecordQueues {
    /// Queues with room for every handshake message that rustls accepts.
    pub const LONGEST: Self = Self {
        handshake_message: LONGEST_HANDSHAKE_MESSAGE,
    };

    /// Queues with room for a handshake message of up to `bytes`, or for the
    /// longest that rustls accepts if `bytes` is more than that.
    #[must_use]
    pub const fn for_handshake_messages_up_to(bytes: usize) -> Self {
        let handshake_message = if bytes < LONGEST_HANDSHAKE_MESSAGE {
            bytes
        } else {
            LONGEST_HANDSHAKE_MESSAGE
        };
        Self { handshake_message }
    }

    /// The longest handshake message that the queues have room for.
    #[must_use]
    pub const fn handshake_message_bytes(self) -> usize {
        self.handshake_message
    }

    /// The size of each of the two queues in bytes.
    #[must_use]
    pub const fn queue_bytes(self) -> usize {
        self.handshake_message + LONGEST_RECORD
    }

    /// The bytes of record buffers that one session asks the board for: its
    /// two queues and the buffer for what it sends.
    #[must_use]
    pub const fn session_bytes(self) -> usize {
        2 * self.queue_bytes() + OUTGOING
    }
}

impl Default for RecordQueues {
    fn default() -> Self {
        Self::LONGEST
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_queues_hold_the_longest_handshake_message_and_the_longest_record() {
        assert_eq!(
            RecordQueues::LONGEST.queue_bytes(),
            0xffff + 16_384 + 2048 + 5
        );
        assert_eq!(RecordQueues::default(), RecordQueues::LONGEST);
    }

    #[test]
    fn a_handshake_limit_sizes_the_queues_and_never_passes_what_rustls_accepts() {
        let small = RecordQueues::for_handshake_messages_up_to(16 * 1024);
        assert_eq!(small.handshake_message_bytes(), 16 * 1024);
        assert_eq!(small.queue_bytes(), 16 * 1024 + LONGEST_RECORD);
        assert_eq!(small.session_bytes(), 2 * small.queue_bytes() + OUTGOING);
        assert_eq!(
            RecordQueues::for_handshake_messages_up_to(0xffff),
            RecordQueues::LONGEST
        );
        assert_eq!(
            RecordQueues::for_handshake_messages_up_to(usize::MAX),
            RecordQueues::LONGEST
        );
    }
}
