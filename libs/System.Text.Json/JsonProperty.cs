#if LAMELLA_SURFACE_NETCORE_2_1
#nullable enable
namespace System.Text.Json
{
    /// <summary>A name and its associated JSON value in an object.</summary>
    public readonly struct JsonProperty
    {
        private readonly int _name;
        private readonly JsonElement _value;

        internal JsonProperty(int name, JsonElement value)
        {
            _name = name;
            _value = value;
        }

        internal ReadOnlySpan<byte> NameBytes
        {
            get
            {
                ReadOnlySpan<byte> bytes = _value.Data;
                return bytes.Slice(_name, JsonDocument.AfterString(bytes, _name) - _name);
            }
        }

        private Utf8JsonReader NameToken() { return Utf8JsonReader.Quoted(NameBytes); }

        /// <summary>Gets the decoded property name.</summary>
        /// <exception cref="InvalidOperationException">This property is undefined or its name cannot be decoded.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public string Name { get { return NameToken().GetString() ?? ""; } }

        /// <summary>Gets the value associated with this name.</summary>
        public JsonElement Value { get { return _value; } }

        /// <summary>Compares the decoded property name with UTF-8 bytes using ordinal comparison.</summary>
        /// <param name="utf8Text">The text to compare.</param>
        /// <exception cref="InvalidOperationException">This property is undefined or its name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool NameEquals(ReadOnlySpan<byte> utf8Text)
        {
            return NameToken().ValueTextEquals(utf8Text);
        }

        /// <summary>Compares the decoded property name with UTF-16 characters using ordinal comparison.</summary>
        /// <param name="text">The text to compare.</param>
        /// <exception cref="InvalidOperationException">This property is undefined or its name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool NameEquals(ReadOnlySpan<char> text)
        {
            return NameToken().ValueTextEquals(text);
        }

        /// <summary>Compares the decoded property name with a string using ordinal comparison.</summary>
        /// <param name="text">The text to compare.</param>
        /// <exception cref="InvalidOperationException">This property is undefined or its name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool NameEquals(string? text)
        {
            return NameToken().ValueTextEquals(text);
        }

        /// <summary>Writes this name followed by its value in an open object.</summary>
        /// <param name="writer">The writer that receives the property.</param>
        /// <exception cref="ArgumentNullException">The writer is null.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        /// <exception cref="InvalidOperationException">The property is undefined, the writer rejects a token or the text has an invalid escape.</exception>
        public void WriteTo(Utf8JsonWriter writer)
        {
            if (writer == null) throw new ArgumentNullException("writer");
            ReadOnlySpan<byte> token = NameBytes;
            writer.WriteQuotedToken(token.Slice(1, token.Length - 2), true);
            _value.WriteTo(writer);
        }

        /// <summary>Returns the original text from the opening name quote through the end of the value.</summary>
        /// <exception cref="InvalidOperationException">This property is undefined or contains invalid UTF-8.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public override string ToString()
        {
            return Utf8JsonReader.Decode(_value.Data.Slice(_name, _value.End - _name));
        }
    }
}
#endif
