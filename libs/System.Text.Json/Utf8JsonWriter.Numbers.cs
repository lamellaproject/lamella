#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
namespace System.Text.Json
{
    public sealed partial class Utf8JsonWriter
    {
        // RFC 8259 section 6 uses decimal digits with no leading zeroes.
        // Emit remainders in the pending buffer, then reverse just the
        // digits of this number. No temporary string or array is needed.
        private void ReverseDigits(int first)
        {
            int last = _staged + _pending - 1;
            Span<byte> bytes = PendingStorage();
            while (first < last)
            {
                byte b = bytes[first];
                bytes[first] = bytes[last];
                bytes[last] = b;
                first++;
                last--;
            }
            _last = JsonTokenType.Number;
        }

        private void Signed(long value)
        {
            Whole(value < 0 ? 0UL - (ulong)value : (ulong)value, value < 0);
        }

        private void Whole(ulong magnitude, bool negative)
        {
            if (negative) Put('-');
            int start = _staged + _pending;
            do
            {
                Put('0' + (int)(magnitude % 10UL));
                magnitude /= 10UL;
            } while (magnitude != 0);
            ReverseDigits(start);
        }

        /// <summary>Writes a signed 32-bit integer as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(int value)
        {
            BeforeValue(20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 32-bit integer as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, int value)
        {
            Name(propertyName, 20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 32-bit integer as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, int value)
        {
            Name(propertyName, 20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 32-bit integer as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, int value)
        {
            Name(utf8PropertyName, 20);
            Signed(value);
        }

        /// <summary>Writes an unsigned 32-bit integer as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(uint value)
        {
            BeforeValue(20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 32-bit integer as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, uint value)
        {
            Name(propertyName, 20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 32-bit integer as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, uint value)
        {
            Name(propertyName, 20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 32-bit integer as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, uint value)
        {
            Name(utf8PropertyName, 20);
            Whole(value, false);
        }

        /// <summary>Writes a signed 64-bit integer as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(long value)
        {
            BeforeValue(20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 64-bit integer as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, long value)
        {
            Name(propertyName, 20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 64-bit integer as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, long value)
        {
            Name(propertyName, 20);
            Signed(value);
        }

        /// <summary>Writes a property with a signed 64-bit integer as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, long value)
        {
            Name(utf8PropertyName, 20);
            Signed(value);
        }

        /// <summary>Writes an unsigned 64-bit integer as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(ulong value)
        {
            BeforeValue(20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 64-bit integer as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, ulong value)
        {
            Name(propertyName, 20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 64-bit integer as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, ulong value)
        {
            Name(propertyName, 20);
            Whole(value, false);
        }

        /// <summary>Writes a property with an unsigned 64-bit integer as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, ulong value)
        {
            Name(utf8PropertyName, 20);
            Whole(value, false);
        }
    }
}
#endif
