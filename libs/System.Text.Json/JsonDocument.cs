#if LAMELLA_SURFACE_NETCORE_2_1
#nullable enable
using System.IO;
#if LAMELLA_SURFACE_NET_7_0
using System.Diagnostics.CodeAnalysis;
#endif

namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        // Retain exactly one value. RFC 8259 section 2 permits whitespace
        // around it. Read to the end to reject a second root or other data.
        internal static ReadOnlyMemory<byte> DocumentBytes(ReadOnlyMemory<byte> input, JsonDocumentOptions options)
        {
            Utf8JsonReader reader = default;
            reader._input = input.Span;
            reader._final = true;
            reader._options.MaxDepth = options.MaxDepth == 0 ? DefaultMaxDepth : options.MaxDepth;
            reader._options.CommentHandling = options.CommentHandling;
            reader._options.AllowTrailingCommas = options.AllowTrailingCommas;
            reader.Read();
            int start = reader._start;
            reader.Skip();
            int length = reader._used - start;
            reader.Read();
            return input.Slice(start, length);
        }

        internal static string Decode(ReadOnlySpan<byte> bytes)
        {
            Utf8JsonReader reader = default;
            reader._value = bytes;
            return reader.Text();
        }
    }

    /// <summary>Holds one JSON value and supplies read-only views of its contents.</summary>
    public sealed partial class JsonDocument : IDisposable
    {
        private ReadOnlyMemory<byte> _data;
        private readonly bool _independent;

        internal JsonDocument(ReadOnlyMemory<byte> data, bool independent)
        {
            _data = data;
            _independent = independent;
        }

        /// <summary>Gets the outermost value of this document.</summary>
        public JsonElement RootElement { get { return new JsonElement(this, 0, _data.Length); } }

        internal ReadOnlySpan<byte> Bytes
        {
            get
            {
                if (_data.Length == 0)
                    throw new ObjectDisposedException("JsonDocument",
                        "Cannot access a disposed object." + Environment.NewLine + "Object name: 'JsonDocument'.");
                return _data.Span;
            }
        }

        internal bool Independent { get { return _independent; } }

        /// <summary>Releases the input and invalidates every view that still belongs to this document.</summary>
        public void Dispose() { _data = default; }

        /// <summary>Reads a complete JSON value from a stream, leaving the stream open.</summary>
        /// <param name="utf8Json">The stream of UTF-8 bytes, optionally starting with a byte order mark.</param>
        /// <param name="options">The input rules to apply.</param>
        /// <exception cref="ArgumentNullException">The stream is null.</exception>
        /// <exception cref="IOException">Reading the stream fails.</exception>
        /// <exception cref="NotSupportedException">The stream does not support reading.</exception>
        /// <exception cref="ObjectDisposedException">The stream is closed.</exception>
        /// <exception cref="JsonException">The input violates the document rules.</exception>
        /// <exception cref="InvalidOperationException">Checking names encounters an invalid surrogate escape.</exception>
        public static JsonDocument Parse(Stream utf8Json, JsonDocumentOptions options = default)
        {
            if (utf8Json == null) throw new ArgumentNullException("utf8Json");
            byte[] bytes = new byte[1024];
            int length = 0;
            while (true)
            {
                if (length == bytes.Length)
                {
                    // A full buffer may hold the entire reply. Delay the
                    // next allocation until the stream supplies another byte.
                    int next = utf8Json.ReadByte();
                    if (next < 0) break;
                    byte[] larger = new byte[length * 2];
                    Array.Copy(bytes, 0, larger, 0, length);
                    bytes = larger;
                    bytes[length++] = (byte)next;
                }
                int count = utf8Json.Read(bytes, length, bytes.Length - length);
                if (count == 0) break;
                length += count;
            }
            int start = length >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF ? 3 : 0;
            return Parse(new ReadOnlyMemory<byte>(bytes, start, length - start), options);
        }

        /// <summary>Parses one value and keeps a view of its UTF-8 bytes until disposal.</summary>
        /// <param name="utf8Json">The input buffer. Keep it unchanged for the lifetime of the document.</param>
        /// <param name="options">The input rules to apply.</param>
        /// <exception cref="JsonException">The input violates the document rules.</exception>
        /// <exception cref="InvalidOperationException">Checking names encounters an invalid surrogate escape.</exception>
        public static JsonDocument Parse(ReadOnlyMemory<byte> utf8Json, JsonDocumentOptions options = default)
        {
            ReadOnlyMemory<byte> bytes = Utf8JsonReader.DocumentBytes(utf8Json, options);
            if (!options.AllowDuplicateProperties) CheckNames(bytes.Span);
            return new JsonDocument(bytes, false);
        }

        /// <summary>Converts UTF-16 text to UTF-8 and parses one value.</summary>
        /// <param name="json">The text to parse.</param>
        /// <param name="options">The input rules to apply.</param>
        /// <exception cref="ArgumentException">The text contains an unpaired surrogate.</exception>
        /// <exception cref="JsonException">The input violates the document rules.</exception>
        /// <exception cref="InvalidOperationException">Checking names encounters an invalid surrogate escape.</exception>
        public static JsonDocument Parse(
#if LAMELLA_SURFACE_NET_7_0
            [StringSyntax(StringSyntaxAttribute.Json)]
#endif
            ReadOnlyMemory<char> json, JsonDocumentOptions options = default)
        {
            return Parse(Encode(null, json.Span), options);
        }

        /// <summary>Parses one JSON value from a string and retains its UTF-8 representation.</summary>
        /// <param name="json">The string to parse.</param>
        /// <param name="options">The input rules to apply.</param>
        /// <exception cref="ArgumentNullException">The string is null.</exception>
        /// <exception cref="ArgumentException">The string contains an unpaired surrogate.</exception>
        /// <exception cref="JsonException">The input violates the document rules.</exception>
        /// <exception cref="InvalidOperationException">Checking names encounters an invalid surrogate escape.</exception>
        public static JsonDocument Parse(
#if LAMELLA_SURFACE_NET_7_0
            [StringSyntax(StringSyntaxAttribute.Json)]
#endif
            string json, JsonDocumentOptions options = default)
        {
            if (json == null) throw new ArgumentNullException("json");
            return Parse(Encode(json, default), options);
        }

        internal static int ByteCount(string? text, ReadOnlySpan<char> chars)
        {
            int length = text == null ? chars.Length : text.Length;
            int count = 0;
            int i = 0;
            while (i < length)
            {
                int scalar = Utf8JsonWriter.Scalar(text, chars, length, ref i);
                if (scalar < 0)
                {
                    char unit = text == null ? chars[i - 1] : text[i - 1];
                    throw Utf8JsonWriter.InvalidTextUnit(unit, i - 1, Utf8JsonReader.HexValue(unit));
                }
                count += Utf8JsonReader.Width(scalar);
            }
            return count;
        }

        internal static ReadOnlyMemory<byte> Encode(string? text, ReadOnlySpan<char> chars)
        {
            // Count first so the document keeps only the required bytes.
            byte[] bytes = new byte[ByteCount(text, chars)];
            int length = text == null ? chars.Length : text.Length;
            int i = 0;
            int j = 0;
            while (i < length)
            {
                int scalar = Utf8JsonWriter.Scalar(text, chars, length, ref i);
                int width = Utf8JsonReader.Width(scalar);
                for (int n = 0; n < width; n++) bytes[j++] = Utf8JsonReader.EncodedByte(scalar, width, n);
            }
            return new ReadOnlyMemory<byte>(bytes);
        }
    }
}
#endif
