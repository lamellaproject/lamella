#if LAMELLA_SURFACE_NETCORE_2_1
#nullable enable
namespace System.Text.Json
{
    public sealed partial class JsonDocument
    {
        /// <summary>Writes the root value using the destination writer's formatting.</summary>
        /// <param name="writer">The writer that receives the value.</param>
        /// <exception cref="ArgumentNullException">The writer is null.</exception>
        /// <exception cref="ObjectDisposedException">This document is disposed.</exception>
        /// <exception cref="InvalidOperationException">The writer rejects a token or the text has an invalid escape.</exception>
        public void WriteTo(Utf8JsonWriter writer)
        {
            RootElement.WriteTo(writer);
        }
    }

    public readonly partial struct JsonElement
    {
        /// <summary>Writes this value and its children in document order.</summary>
        /// <param name="writer">The writer that receives the value.</param>
        /// <exception cref="ArgumentNullException">The writer is null.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        /// <exception cref="InvalidOperationException">The element is undefined, the writer rejects a token or the text has an invalid escape.</exception>
        public void WriteTo(Utf8JsonWriter writer)
        {
            if (writer == null) throw new ArgumentNullException("writer");
            Utf8JsonReader.Replay(Raw, writer);
        }
    }

    public ref partial struct Utf8JsonReader
    {
        // Revisit the validated tokens in order. Skip extensions that
        // have no representation in the RFC 8259 grammar.
        internal static void Replay(ReadOnlySpan<byte> bytes, Utf8JsonWriter writer)
        {
            Utf8JsonReader reader = default;
            reader._input = bytes;
            reader._final = true;
            reader._options.MaxDepth = int.MaxValue;
            reader._options.CommentHandling = JsonCommentHandling.Skip;
            reader._options.AllowTrailingCommas = true;
            while (reader.Read())
            {
                switch (reader.TokenType)
                {
                    case JsonTokenType.StartObject: writer.WriteStartObject(); break;
                    case JsonTokenType.StartArray: writer.WriteStartArray(); break;
                    case JsonTokenType.EndObject: writer.WriteEndObject(); break;
                    case JsonTokenType.EndArray: writer.WriteEndArray(); break;
                    case JsonTokenType.PropertyName: writer.WriteQuotedToken(reader._value, true); break;
                    case JsonTokenType.String: writer.WriteQuotedToken(reader._value, false); break;
                    case JsonTokenType.Number: writer.WriteNumberToken(reader._value); break;
                    case JsonTokenType.True: writer.WriteBooleanValue(true); break;
                    case JsonTokenType.False: writer.WriteBooleanValue(false); break;
                    case JsonTokenType.Null: writer.WriteNullValue(); break;
                }
            }
        }
    }

    public sealed partial class Utf8JsonWriter
    {
        // Retain every digit of a number, even if it is outside the
        // range or precision of the available arithmetic types.
        internal void WriteNumberToken(ReadOnlySpan<byte> bytes)
        {
            BeforeValue(bytes.Length);
            CopyBytes(bytes);
            _last = JsonTokenType.Number;
        }

        internal void WriteQuotedToken(ReadOnlySpan<byte> bytes, bool name)
        {
            // Check surrogate pairs before changing the writer's state.
            // RFC 8259 section 7 also permits escapes of ordinary text.
            int i = 0;
            int width = 0;
            while (i < bytes.Length)
            {
                if (bytes[i] == '\\')
                {
                    i++;
                    width += EscapedWidth(Utf8JsonReader.Escape(bytes, ref i));
                }
                else if (Buffered) width += EscapedWidth(Utf8JsonReader.Utf8(bytes, ref i));
                else i++;
            }

            if (name) BeforeName(width + 4);
            else BeforeValue(width + 2);
            Put('"');
            i = 0;
            while (i < bytes.Length)
            {
                if (bytes[i] == '\\')
                {
                    i++;
                    EscapeScalar(Utf8JsonReader.Escape(bytes, ref i));
                }
                else EscapeScalar(Utf8JsonReader.Utf8(bytes, ref i));
            }
            Put('"');
            if (name) AfterName();
            else _last = JsonTokenType.String;
        }
    }
}
#endif
