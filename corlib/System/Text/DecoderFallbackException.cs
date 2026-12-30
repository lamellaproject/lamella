#if LAMELLA_SURFACE_NETFX_2_0
namespace System.Text
{
    /// <summary>Reports input bytes that a decoder cannot convert to characters.</summary>
    public sealed class DecoderFallbackException : ArgumentException
    {
        private const string DefaultMessage = "Value does not fall within the expected range.";
        private readonly byte[] _bytesUnknown;
        private readonly int _index;

        /// <summary>Creates a decoding error with the default message.</summary>
        public DecoderFallbackException() { }

        /// <summary>Creates a decoding error with a description of the failure.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        public DecoderFallbackException(string message) : base(message ?? DefaultMessage) { }

        /// <summary>Creates a decoding error and records its cause.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        /// <param name="innerException">The underlying exception, if any.</param>
        public DecoderFallbackException(string message, Exception innerException)
            : base(message ?? DefaultMessage, innerException) { }

        /// <summary>Creates a decoding error for a sequence of input bytes.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        /// <param name="bytesUnknown">The undecodable bytes, or null when unavailable.</param>
        /// <param name="index">The position of the first such byte in the input.</param>
        public DecoderFallbackException(string message, byte[] bytesUnknown, int index)
            : base(message ?? DefaultMessage)
        {
            _bytesUnknown = bytesUnknown;
            _index = index;
        }

        /// <summary>Gets the original array of undecodable bytes, or null when unavailable.</summary>
        public byte[] BytesUnknown { get { return _bytesUnknown; } }

        /// <summary>Gets the position of the first undecodable byte, or zero if unspecified.</summary>
        public int Index { get { return _index; } }
    }
}
#endif
