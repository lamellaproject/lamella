#if LAMELLA_SURFACE_NETCORE_2_1
#nullable enable
using System.Collections.Generic;

namespace System.Text.Json
{
    public readonly partial struct JsonElement
    {
        /// <summary>Compares the decoded string value with UTF-8 bytes using ordinal comparison.</summary>
        /// <param name="utf8Text">The text to compare.</param>
        /// <remarks>Only a default span matches JSON null. Both a default span and
        /// a span over an empty array match the empty string.</remarks>
        /// <exception cref="InvalidOperationException">The value is neither a string nor null, or contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool ValueEquals(ReadOnlySpan<byte> utf8Text)
        {
            if (ValueKind == JsonValueKind.Null) return utf8Text == default(ReadOnlySpan<byte>);
            Require(JsonValueKind.String);
            return Utf8JsonReader.Quoted(Raw).ValueTextEquals(utf8Text);
        }

        /// <summary>Compares the decoded string value with UTF-16 characters using ordinal comparison.</summary>
        /// <param name="text">The text to compare.</param>
        /// <remarks>Only a default span matches JSON null. Both a default span and
        /// a span over an empty array match the empty string.</remarks>
        /// <exception cref="InvalidOperationException">The value is neither a string nor null, or contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool ValueEquals(ReadOnlySpan<char> text)
        {
            if (ValueKind == JsonValueKind.Null) return text == default(ReadOnlySpan<char>);
            Require(JsonValueKind.String);
            return Utf8JsonReader.Quoted(Raw).ValueTextEquals(text);
        }

        /// <summary>Compares the decoded string value with a string using ordinal comparison.</summary>
        /// <param name="text">The text to compare.</param>
        /// <exception cref="InvalidOperationException">The value is neither a string nor null, or contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool ValueEquals(string? text)
        {
            if (ValueKind == JsonValueKind.Null) return text == null;
            Require(JsonValueKind.String);
            return Utf8JsonReader.Quoted(Raw).ValueTextEquals(text);
        }

        private static KeyNotFoundException Missing(string key)
        {
            return new KeyNotFoundException("The given key '" + key + "' was not present in the dictionary.");
        }

        // RFC 8259 section 4 allows repeated names. Keep the last match.
        // An invalid escape in an earlier name matters only if a later
        // match would not have ended a search from the end of the object.
        private bool Find(string? text, ReadOnlySpan<char> chars, ReadOnlySpan<byte> bytes,
                          bool utf8, out JsonElement value)
        {
            Require(JsonValueKind.Object);
            value = default;
            var cursor = new JsonChildCursor(this, true);
            if (!cursor.MoveNext()) return false;
            int length = utf8 ? bytes.Length : JsonDocument.ByteCount(text, chars);
            InvalidOperationException? error = null;
            bool found = false;
            do
            {
                JsonProperty property = cursor.Property;
                int size = property.NameBytes.Length - 2;
                if (length > size || length < size / 6) continue;
                try
                {
                    bool match = utf8 ? property.NameEquals(bytes) :
                        text == null ? property.NameEquals(chars) : property.NameEquals(text);
                    if (match)
                    {
                        value = property.Value;
                        found = true;
                        error = null;
                    }
                }
                catch (InvalidOperationException ex) { error = ex; }
            }
            while (cursor.MoveNext());
            if (error != null) throw error;
            return found;
        }

        /// <summary>Gets the value of the last property whose decoded name matches the supplied name.</summary>
        /// <param name="propertyName">The exact name to find as a string.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="ArgumentException">The supplied name contains an unpaired surrogate.</exception>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        /// <exception cref="KeyNotFoundException">No property has this name.</exception>
        public JsonElement GetProperty(string propertyName)
        {
            JsonElement value;
            if (!TryGetProperty(propertyName, out value))
                throw Missing(propertyName);
            return value;
        }

        /// <summary>Returns true if this object has a property with the supplied name.</summary>
        /// <param name="propertyName">The exact name to find as a string.</param>
        /// <param name="value">Receives the last matching value, or an undefined element if absent.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="ArgumentException">The supplied name contains an unpaired surrogate.</exception>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetProperty(string propertyName, out JsonElement value)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            return Find(propertyName, default, default, false, out value);
        }

        /// <summary>Gets the value of the last property whose decoded name matches the supplied name.</summary>
        /// <param name="propertyName">The exact name to find as UTF-16 characters.</param>
        /// <exception cref="ArgumentException">The supplied name contains an unpaired surrogate.</exception>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        /// <exception cref="KeyNotFoundException">No property has this name.</exception>
        public JsonElement GetProperty(ReadOnlySpan<char> propertyName)
        {
            JsonElement value;
            if (!TryGetProperty(propertyName, out value))
                throw Missing(new string(propertyName.ToArray()));
            return value;
        }

        /// <summary>Returns true if this object has a property with the supplied name.</summary>
        /// <param name="propertyName">The exact name to find as UTF-16 characters.</param>
        /// <param name="value">Receives the last matching value, or an undefined element if absent.</param>
        /// <exception cref="ArgumentException">The supplied name contains an unpaired surrogate.</exception>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetProperty(ReadOnlySpan<char> propertyName, out JsonElement value)
        {
            return Find(null, propertyName, default, false, out value);
        }

        /// <summary>Gets the value of the last property whose decoded name matches the supplied name.</summary>
        /// <param name="utf8PropertyName">The exact name to find as UTF-8 bytes.</param>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        /// <exception cref="KeyNotFoundException">No property has this name.</exception>
        public JsonElement GetProperty(ReadOnlySpan<byte> utf8PropertyName)
        {
            JsonElement value;
            if (!TryGetProperty(utf8PropertyName, out value))
                throw Missing(Text.Encoding.UTF8.GetString(utf8PropertyName.ToArray()));
            return value;
        }

        /// <summary>Returns true if this object has a property with the supplied name.</summary>
        /// <param name="utf8PropertyName">The exact name to find as UTF-8 bytes.</param>
        /// <param name="value">Receives the last matching value, or an undefined element if absent.</param>
        /// <exception cref="InvalidOperationException">The value is not an object or a name contains an invalid escape.</exception>
        /// <exception cref="ObjectDisposedException">The containing document is disposed.</exception>
        public bool TryGetProperty(ReadOnlySpan<byte> utf8PropertyName, out JsonElement value)
        {
            return Find(null, default, utf8PropertyName, true, out value);
        }
    }
}
#endif
