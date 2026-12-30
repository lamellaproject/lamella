#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
namespace System.Text.Json
{
    public sealed partial class Utf8JsonWriter
    {
        // RFC 8259 sections 4 and 5 require names only in objects. One
        // bit per open container suffices because closing either kind
        // completes a value in the enclosing container.
        private bool InObject()
        {
            int bit = _depth - 1;
            return _depth != 0 && (_kinds[bit >> 3] & (1 << (bit & 7))) != 0;
        }

        private InvalidOperationException Order(string message)
        {
            return new InvalidOperationException(message + " Current token type is '" + _last.ToString() + "'.");
        }

        private void CheckValue(bool container)
        {
            if (InObject() && _last != JsonTokenType.PropertyName)
                throw Order(container ? "Cannot write the start of an object or array without a property name." :
                    "Cannot write a JSON value within an object without a property name.");
            if (_depth == 0 && _last != JsonTokenType.None)
                throw Order(container ?
                    "Cannot write the start of an object/array after a single JSON value or outside of an existing closed object/array." :
                    "Cannot write a JSON value after a single JSON value or outside of an existing closed object/array.");
        }

        private void BeforeName(int required)
        {
            if (!InObject())
                throw Order("Cannot write a JSON property within an array or as the first JSON token.");
            if (_last == JsonTokenType.PropertyName)
                throw new InvalidOperationException(
                    "Cannot write a JSON property name following another property name. A JSON value is missing.");
            Reserve(required);
            if (_last != JsonTokenType.StartObject) Put(',');
        }

        private void AfterName()
        {
            Put(':');
            _last = JsonTokenType.PropertyName;
        }

        private void Separate()
        {
            if (_last != JsonTokenType.None && _last != JsonTokenType.StartArray &&
                _last != JsonTokenType.PropertyName) Put(',');
        }

        private void BeforeValue(int width)
        {
            CheckValue(false);
            Reserve(width + 1);
            Separate();
        }

        private void CheckDepth()
        {
            if (_depth >= _options.MaxDepth)
                throw new InvalidOperationException("CurrentDepth (" + _depth.ToString() +
                    ") is equal to or larger than the maximum allowed depth of " + _options.MaxDepth.ToString() +
                    ". Cannot write the next JSON object or array.");
        }

        private void Open(bool obj)
        {
            Separate();
            Put(obj ? '{' : '[');
            int index = _depth >> 3;
            if (index == _kinds.Length) _kinds = Grow(_kinds);
            int mask = 1 << (_depth & 7);
            int bits = _kinds[index];
            _kinds[index] = (byte)(obj ? bits | mask : bits & ~mask);
            _depth++;
            _last = obj ? JsonTokenType.StartObject : JsonTokenType.StartArray;
        }

        private void Close(bool obj)
        {
            char end = obj ? '}' : ']';
            if (_last == JsonTokenType.PropertyName)
                throw new InvalidOperationException("'" + end.ToString() + "' is invalid following a property name.");
            if (_depth == 0 || obj != InObject())
                throw new InvalidOperationException("'" + end.ToString() + "' is invalid without a matching open.");
            Reserve(1);
            Put(end);
            _depth--;
            _last = obj ? JsonTokenType.EndObject : JsonTokenType.EndArray;
        }

        /// <summary>Writes the closing bracket of an array.</summary>
        /// <exception cref="InvalidOperationException">The current container is not an array.</exception>
        public void WriteEndArray() { Close(false); }

        /// <summary>Writes the closing brace of an object.</summary>
        /// <exception cref="InvalidOperationException">An object is missing or a property still needs a value.</exception>
        public void WriteEndObject() { Close(true); }

        /// <summary>Writes a Boolean literal.</summary>
        /// <param name="value">The truth value to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteBooleanValue(bool value)
        {
            BeforeValue(value ? 4 : 5);
            BooleanLiteral(value);
        }

        private void BooleanLiteral(bool value)
        {
            Ascii(value ? "true" : "false");
            _last = value ? JsonTokenType.True : JsonTokenType.False;
        }

        /// <summary>Writes the null literal.</summary>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNullValue()
        {
            BeforeValue(4);
            NullLiteral();
        }

        private void NullLiteral()
        {
            Ascii("null");
            _last = JsonTokenType.Null;
        }

        /// <summary>Starts an array.</summary>
        /// <exception cref="InvalidOperationException">A value cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartArray()
        {
            CheckDepth();
            CheckValue(true);
            Reserve(2);
            Open(false);
        }

        /// <summary>Starts a property with an array.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartArray(string propertyName)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            CheckDepth();
            Name(propertyName, 1);
            Open(false);
        }

        /// <summary>Starts a property with an array.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartArray(ReadOnlySpan<char> propertyName)
        {
            CheckDepth();
            Name(propertyName, 1);
            Open(false);
        }

        /// <summary>Starts a property with an array.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartArray(ReadOnlySpan<byte> utf8PropertyName)
        {
            CheckDepth();
            Name(utf8PropertyName, 1);
            Open(false);
        }

        /// <summary>Starts an object.</summary>
        /// <exception cref="InvalidOperationException">A value cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartObject()
        {
            CheckDepth();
            CheckValue(true);
            Reserve(2);
            Open(true);
        }

        /// <summary>Starts a property with an object.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartObject(string propertyName)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            CheckDepth();
            Name(propertyName, 1);
            Open(true);
        }

        /// <summary>Starts a property with an object.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartObject(ReadOnlySpan<char> propertyName)
        {
            CheckDepth();
            Name(propertyName, 1);
            Open(true);
        }

        /// <summary>Starts a property with an object.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here or the nesting limit is reached.</exception>
        public void WriteStartObject(ReadOnlySpan<byte> utf8PropertyName)
        {
            CheckDepth();
            Name(utf8PropertyName, 1);
            Open(true);
        }

        /// <summary>Writes a property with a null value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNull(string propertyName)
        {
            Name(propertyName, 4);
            NullLiteral();
        }

        /// <summary>Writes a property with a null value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNull(ReadOnlySpan<char> propertyName)
        {
            Name(propertyName, 4);
            NullLiteral();
        }

        /// <summary>Writes a property with a null value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNull(ReadOnlySpan<byte> utf8PropertyName)
        {
            Name(utf8PropertyName, 4);
            NullLiteral();
        }

        /// <summary>Writes a property with a Boolean value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The truth value to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteBoolean(string propertyName, bool value)
        {
            Name(propertyName, value ? 4 : 5);
            BooleanLiteral(value);
        }

        /// <summary>Writes a property with a Boolean value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The truth value to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteBoolean(ReadOnlySpan<char> propertyName, bool value)
        {
            Name(propertyName, value ? 4 : 5);
            BooleanLiteral(value);
        }

        /// <summary>Writes a property with a Boolean value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The truth value to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteBoolean(ReadOnlySpan<byte> utf8PropertyName, bool value)
        {
            Name(utf8PropertyName, value ? 4 : 5);
            BooleanLiteral(value);
        }
    }
}
#endif
