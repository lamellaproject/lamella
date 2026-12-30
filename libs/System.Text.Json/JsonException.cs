#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
namespace System.Text.Json
{
    /// <summary>Describes a JSON error and its location, when known.</summary>
    public class JsonException : Exception
    {
        private readonly string? _path;
        private readonly long? _line;
        private readonly long? _position;

        /// <summary>Creates a JSON error with the default message.</summary>
        public JsonException() : this(null) { }

        /// <summary>Creates a JSON error with the given description.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        public JsonException(string? message) : this(message, null) { }

        /// <summary>Creates a JSON error and records its cause.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        /// <param name="innerException">The underlying error, if any.</param>
        public JsonException(string? message, Exception? innerException)
            : this(message, null, null, null, innerException) { }

        /// <summary>Creates a JSON error at a particular location.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        /// <param name="path">The JSON path, if known.</param>
        /// <param name="lineNumber">The zero-based line number, if known.</param>
        /// <param name="bytePositionInLine">The zero-based byte offset on the line, if known.</param>
        public JsonException(string? message, string? path, long? lineNumber, long? bytePositionInLine)
            : this(message, path, lineNumber, bytePositionInLine, null) { }

        /// <summary>Creates a JSON error with a location and cause.</summary>
        /// <param name="message">The description, or null for the default message.</param>
        /// <param name="path">The JSON path, if known.</param>
        /// <param name="lineNumber">The zero-based line number, if known.</param>
        /// <param name="bytePositionInLine">The zero-based byte offset on the line, if known.</param>
        /// <param name="innerException">The underlying error, if any.</param>
        public JsonException(string? message, string? path, long? lineNumber,
                             long? bytePositionInLine, Exception? innerException)
            : base(message ?? "Exception of type 'System.Text.Json.JsonException' was thrown.", innerException)
        {
            _path = path;
            _line = lineNumber;
            _position = bytePositionInLine;
        }

        /// <summary>Gets the zero-based byte offset on the line, or null if unknown.</summary>
        public long? BytePositionInLine { get { return _position; } }

        /// <summary>Gets the zero-based line number, or null if unknown.</summary>
        public long? LineNumber { get { return _line; } }

        /// <summary>Gets the description of the error.</summary>
        public override string Message { get { return base.Message; } }

        /// <summary>Gets the JSON path of the error, or null if unknown.</summary>
        public string? Path { get { return _path; } }
    }

    internal sealed class JsonReaderException : JsonException
    {
        internal JsonReaderException(string reason, long line, long position)
            : base(reason + " LineNumber: " + line.ToString() +
                " | BytePositionInLine: " + position.ToString() + ".", null, line, position) { }
    }
}
#endif
