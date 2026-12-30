#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
#if LAMELLA_SURFACE_NET_7_0
using System.Diagnostics.CodeAnalysis;
#endif

namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        private const int DefaultMaxDepth = 64;

        // A raw value must itself be one complete JSON text (RFC 8259
        // section 2). Its nesting limit is independent of the writer's.
        internal static JsonTokenType Validate(ReadOnlySpan<byte> input)
        {
            Utf8JsonReader reader = default;
            reader._input = input;
            reader._options.MaxDepth = DefaultMaxDepth;
            reader._final = true;
            while (reader.Read()) { }
            return reader.TokenType;
        }
    }

    public sealed partial class Utf8JsonWriter
    {
        private const string EmptyInput = "The input does not contain any JSON tokens. " +
            "Expected the input to start with a valid JSON token, when isFinalBlock is true.";
        private const string EndComment = "Cannot write a comment value which contains the end of comment delimiter.";

        private void CopyBytes(ReadOnlySpan<byte> input)
        {
            for (int i = 0; i < input.Length; i++) Put(input[i]);
        }

        /// <summary>Copies a single UTF-8 JSON value without changing its spelling or whitespace.</summary>
        /// <param name="utf8Json">The encoded JSON value.</param>
        /// <param name="skipInputValidation">True to trust the input without reading its tokens.</param>
        /// <exception cref="ArgumentException">The input is empty.</exception>
        /// <exception cref="JsonException">Validation finds invalid JSON.</exception>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteRawValue(ReadOnlySpan<byte> utf8Json, bool skipInputValidation = false)
        {
            CheckValue(false);
            if (utf8Json.Length == 0) throw new ArgumentException(EmptyInput);
            JsonTokenType token = skipInputValidation ? JsonTokenType.String : Utf8JsonReader.Validate(utf8Json);
            Reserve(utf8Json.Length + 1);
            Separate();
            CopyBytes(utf8Json);
            _last = token;
        }

        /// <summary>Writes one JSON value without changing its spelling or whitespace.</summary>
        /// <param name="json">The JSON value in UTF-16.</param>
        /// <param name="skipInputValidation">True to trust the input without reading its tokens.</param>
        /// <exception cref="ArgumentException">The input is empty or contains an unpaired surrogate.</exception>
        /// <exception cref="JsonException">Validation finds invalid JSON.</exception>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteRawValue(
#if LAMELLA_SURFACE_NET_7_0
            [StringSyntax(StringSyntaxAttribute.Json)]
#endif
            ReadOnlySpan<char> json, bool skipInputValidation = false)
        {
            CheckValue(false);
            RawText(null, json, skipInputValidation);
        }

        /// <summary>Writes one JSON value without changing its spelling or whitespace.</summary>
        /// <param name="json">The string containing the JSON value.</param>
        /// <param name="skipInputValidation">True to trust the input without reading its tokens.</param>
        /// <exception cref="ArgumentNullException">The string is null.</exception>
        /// <exception cref="ArgumentException">The input is empty or contains an unpaired surrogate.</exception>
        /// <exception cref="JsonException">Validation finds invalid JSON.</exception>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteRawValue(
#if LAMELLA_SURFACE_NET_7_0
            [StringSyntax(StringSyntaxAttribute.Json)]
#endif
            string json, bool skipInputValidation = false)
        {
            CheckValue(false);
            if (json == null) throw new ArgumentNullException("json");
            RawText(json, default, skipInputValidation);
        }

        private void RawText(string? text, ReadOnlySpan<char> chars, bool skip)
        {
            int length = text == null ? chars.Length : text.Length;
            if (length == 0) throw new ArgumentException(EmptyInput);
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            if (_output != null)
            {
                int required = JsonDocument.ByteCount(text, chars) + 1;
                if (!skip && required > _memory.Length - _pending)
                {
                    // A failed validation must not advance the previous window.
                    WriteRawValue(JsonDocument.Encode(text, chars).Span);
                    return;
                }
                Reserve(required);
            }
#endif
            // Transcode directly into the output. The tentative separator
            // and value become visible together only on success.
            int saved = _pending;
            try
            {
                Separate();
                int start = _pending;
                Transcode(text, chars, length, false);
                _last = skip ? JsonTokenType.String :
                    Utf8JsonReader.Validate(PendingStorage().Slice(_staged + start, _pending - start));
            }
            catch
            {
                _pending = saved;
                throw;
            }
        }

        internal static ArgumentException InvalidTextUnit(char unit, int position, string hex)
        {
            string message = "Unable to translate Unicode character \\\\u" + hex + " at index " +
                position.ToString() + " to specified code page.";
            var error = new EncoderFallbackException(message);
#if LAMELLA_SURFACE_REFLECTION
            // The public exception constructors accept only the message
            // and cause. Keep the offending unit and its offset available
            // to callers when the exception's field metadata is present.
            const Reflection.BindingFlags flags = Reflection.BindingFlags.Instance |
                Reflection.BindingFlags.NonPublic;
            Type type = typeof(EncoderFallbackException);
            var index = type.GetField("_index", flags);
            var unknown = type.GetField("_charUnknown", flags);
            if (index != null && unknown != null)
            {
                index.SetValue(error, position);
                unknown.SetValue(error, unit);
            }
#endif
            return new ArgumentException("Cannot transcode invalid UTF-16 string to UTF-8 JSON text.", error);
        }

        private void Transcode(string? text, ReadOnlySpan<char> chars, int length, bool comment)
        {
            int saved = _pending;
            int i = 0;
            while (i < length)
            {
                int scalar = Scalar(text, chars, length, ref i);
                if (scalar < 0)
                {
                    _pending = saved;
                    string hex = Utf8JsonReader.HexValue(Unit(text, chars, i - 1));
                    if (comment)
                        throw new ArgumentException("Cannot encode invalid UTF-16 text as JSON. Invalid surrogate value: '0x" +
                            hex + "'.");
                    throw InvalidTextUnit((char)Unit(text, chars, i - 1), i - 1, hex);
                }
                int width = Utf8JsonReader.Width(scalar);
                for (int j = 0; j < width; j++) Put(Utf8JsonReader.EncodedByte(scalar, width, j));
            }
        }

        // Comments extend the grammar in RFC 8259 section 2. They neither
        // consume a property value nor change where a comma is required.
        private void Comment(string? text, ReadOnlySpan<char> chars)
        {
            int length = text == null ? chars.Length : text.Length;
            for (int i = 1; i < length; i++)
                if (Unit(text, chars, i) == '/' && Unit(text, chars, i - 1) == '*')
                    throw new ArgumentException(EndComment);
            Reserve(3 * length + 4);
            Ascii("/*");
            Transcode(text, chars, length, true);
            Ascii("*/");
        }

        /// <summary>Writes a block comment without escaping the text.</summary>
        /// <param name="value">The text between the comment delimiters.</param>
        /// <exception cref="ArgumentNullException">The string is null.</exception>
        /// <exception cref="ArgumentException">The text contains a closing delimiter or invalid UTF-16.</exception>
        public void WriteCommentValue(string value)
        {
            if (value == null) throw new ArgumentNullException("value");
            Comment(value, default);
        }

        /// <summary>Writes a block comment without escaping the text.</summary>
        /// <param name="value">The UTF-16 text between the comment delimiters.</param>
        /// <exception cref="ArgumentException">The text contains a closing delimiter or invalid UTF-16.</exception>
        public void WriteCommentValue(ReadOnlySpan<char> value)
        {
            Comment(null, value);
        }

        /// <summary>Writes a block comment without escaping the text.</summary>
        /// <param name="utf8Value">The UTF-8 text between the comment delimiters.</param>
        /// <exception cref="ArgumentException">The text contains a closing delimiter or invalid UTF-8.</exception>
        public void WriteCommentValue(ReadOnlySpan<byte> utf8Value)
        {
            for (int i = 1; i < utf8Value.Length; i++)
                if (utf8Value[i] == '/' && utf8Value[i - 1] == '*')
                    throw new ArgumentException(EndComment);
            int offset = 0;
            while (offset < utf8Value.Length)
                if (Utf8JsonReader.Utf8(utf8Value, ref offset) < 0) throw InvalidComment(utf8Value);
            Reserve(utf8Value.Length + 4);
            Ascii("/*");
            CopyBytes(utf8Value);
            Ascii("*/");
        }

        private static ArgumentException InvalidComment(ReadOnlySpan<byte> input)
        {
            string preview = "";
            for (int i = 0; i < input.Length && i < 10; i++)
            {
                byte b = input[i];
                preview += b >= 32 && b <= 126 ? ((char)b).ToString() : "0x" + Utf8JsonReader.HexValue(b);
            }
            if (input.Length > 10) preview += "...";
            return new ArgumentException("Cannot encode invalid UTF-8 text as JSON. Invalid input: '" + preview + "'.");
        }
    }
}
#endif
