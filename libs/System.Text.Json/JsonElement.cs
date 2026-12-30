#if LAMELLA_SURFACE_NETCORE_2_1
#nullable enable
namespace System.Text.Json
{
    /// <summary>A view of one value in a JSON document.</summary>
    public readonly partial struct JsonElement
    {
        internal readonly JsonDocument Owner;
        internal readonly int Start;
        internal readonly int End;

        internal JsonElement(JsonDocument owner, int start, int end)
        {
            Owner = owner;
            Start = start;
            End = end;
        }

        internal ReadOnlySpan<byte> Data
        {
            get
            {
                if (Owner == null)
                    throw new InvalidOperationException("Operation is not valid due to the current state of the object.");
                return Owner.Bytes;
            }
        }

        private ReadOnlySpan<byte> Raw { get { return Data.Slice(Start, End - Start); } }

        /// <summary>Gets the kind of value or Undefined for a default element.</summary>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public JsonValueKind ValueKind
        {
            get
            {
                if (Owner == null) return JsonValueKind.Undefined;
                switch (Owner.Bytes[Start])
                {
                    case (byte)'{': return JsonValueKind.Object;
                    case (byte)'[': return JsonValueKind.Array;
                    case (byte)'"': return JsonValueKind.String;
                    case (byte)'t': return JsonValueKind.True;
                    case (byte)'f': return JsonValueKind.False;
                    case (byte)'n': return JsonValueKind.Null;
                    default: return JsonValueKind.Number;
                }
            }
        }

        /// <summary>Gets the element at a zero-based position in this array.</summary>
        /// <param name="index">The position in the array.</param>
        /// <exception cref="InvalidOperationException">The element is not an array.</exception>
        /// <exception cref="IndexOutOfRangeException">The position is outside the array.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public JsonElement this[int index]
        {
            get
            {
                Require(JsonValueKind.Array);
                if (index >= 0)
                {
                    var cursor = new JsonChildCursor(this, false);
                    while (cursor.MoveNext())
                        if (index-- == 0) return cursor.Element;
                }
                throw new IndexOutOfRangeException("Index was outside the bounds of the array.");
            }
        }

        private static InvalidOperationException WrongType(string expected, JsonValueKind kind)
        {
            return new InvalidOperationException("The requested operation requires an element of type '" +
                expected + "', but the target element has type '" + kind.ToString() + "'.");
        }

        private void Require(JsonValueKind expected)
        {
            JsonValueKind kind = ValueKind;
            if (kind == JsonValueKind.Undefined)
                throw new InvalidOperationException("Operation is not valid due to the current state of the object.");
            if (kind != expected) throw WrongType(expected.ToString(), kind);
        }

        /// <summary>Returns an element whose lifetime is independent of the original document.</summary>
        /// <exception cref="InvalidOperationException">This element is undefined.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public JsonElement Clone()
        {
            if (Owner != null && Owner.Independent) return this;
            return new JsonDocument(new ReadOnlyMemory<byte>(Raw.ToArray()), true).RootElement;
        }

        /// <summary>Returns the original JSON spelling of this value, including quotes and internal whitespace.</summary>
        /// <exception cref="InvalidOperationException">The value is undefined or contains invalid UTF-8.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public string GetRawText() { return Utf8JsonReader.Decode(Raw); }

        /// <summary>Gets the Boolean value of a true or false literal.</summary>
        /// <exception cref="InvalidOperationException">This element is not a Boolean.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool GetBoolean()
        {
            JsonValueKind kind = ValueKind;
            if (kind == JsonValueKind.True) return true;
            if (kind == JsonValueKind.False) return false;
            throw WrongType("Boolean", kind);
        }

        /// <summary>Decodes a string value, or returns null for the JSON null literal.</summary>
        /// <exception cref="InvalidOperationException">The value is neither a string nor null, or the text is invalid.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public string? GetString()
        {
            if (ValueKind == JsonValueKind.Null) return null;
            Require(JsonValueKind.String);
            return Utf8JsonReader.Quoted(Raw).GetString();
        }

        /// <summary>Returns decoded text for strings, Boolean text for literals, empty text for null or undefined, and JSON for other values.</summary>
        /// <exception cref="InvalidOperationException">The text cannot be decoded.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public override string ToString()
        {
            JsonValueKind kind = ValueKind;
            if (kind == JsonValueKind.Undefined || kind == JsonValueKind.Null) return "";
            if (kind == JsonValueKind.True) return "True";
            if (kind == JsonValueKind.False) return "False";
            if (kind == JsonValueKind.String) return GetString() ?? "";
            return GetRawText();
        }
    }

    public ref partial struct Utf8JsonReader
    {
        internal static Utf8JsonReader Quoted(ReadOnlySpan<byte> token)
        {
            Utf8JsonReader reader = default;
            reader._progress.Token = JsonTokenType.String;
            reader._value = token.Slice(1, token.Length - 2);
            reader._escaped = true;
            return reader;
        }
    }
}
#endif
