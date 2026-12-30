#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0 && (LAMELLA_SURFACE_FLOAT || LAMELLA_SURFACE_DECIMAL)
#nullable enable
namespace System.Text.Json
{
    /// <summary>Holds UTF-8 text with JSON escapes. The default value represents an empty name.</summary>
    public readonly struct JsonEncodedText
    {
        internal readonly byte[]? Bytes;

        internal JsonEncodedText(byte[] escaped)
        {
            Bytes = escaped;
        }
    }

    public sealed partial class Utf8JsonWriter
    {
        private void EncodedName(JsonEncodedText name, int valueSize)
        {
            BeforeName(4 + (name.Bytes == null ? 0 : name.Bytes.Length) + valueSize);
            Put('"');
            if (name.Bytes != null) CopyBytes(new ReadOnlySpan<byte>(name.Bytes));
            Put('"');
            AfterName();
        }

#if LAMELLA_SURFACE_DECIMAL
        /// <summary>Writes a decimal number as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(decimal value)
        {
            BeforeValue(31);
            DecimalNumber(value);
        }

        private void DecimalNumber(decimal value)
        {
            // Retain the decimal scale, including the zeroes after the point.
            int[] words = decimal.GetBits(value);
            int scale = (words[3] >> 16) & 255;
            if (words[3] < 0 && (words[0] | words[1] | words[2]) != 0) Put('-');
            int start = _staged + _pending;
            int digits = 0;
            do
            {
                if (scale != 0 && digits == scale) Put('.');
                ulong remainder = 0;
                for (int i = 2; i >= 0; i--)
                {
                    ulong part = (remainder << 32) | (uint)words[i];
                    words[i] = (int)(part / 10UL);
                    remainder = part % 10UL;
                }
                Put('0' + (int)remainder);
                digits++;
            } while (digits <= scale || (words[0] | words[1] | words[2]) != 0);
            ReverseDigits(start);
        }

        /// <summary>Writes a property with a decimal number as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, decimal value)
        {
            Name(propertyName, 31);
            DecimalNumber(value);
        }

        /// <summary>Writes a property with a decimal number as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, decimal value)
        {
            Name(propertyName, 31);
            DecimalNumber(value);
        }

        /// <summary>Writes a property with a decimal number as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, decimal value)
        {
            Name(utf8PropertyName, 31);
            DecimalNumber(value);
        }

        /// <summary>Writes a property with a decimal number as its value.</summary>
        /// <param name="propertyName">The escaped name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(JsonEncodedText propertyName, decimal value)
        {
            EncodedName(propertyName, 31);
            DecimalNumber(value);
        }
#endif

#if LAMELLA_SURFACE_FLOAT
        // RFC 8259 section 6 excludes infinities and NaN. Reject them
        // before emitting a property name or an array separator.
        private static void CheckFinite(double value)
        {
            if (double.IsNaN(value) || double.IsInfinity(value))
                throw new ArgumentException(".NET number values such as positive and negative infinity cannot be written " +
                    "as valid JSON. To make it work when using 'JsonSerializer', consider specifying " +
                    "'JsonNumberHandling.AllowNamedFloatingPointLiterals' " +
                    "(see https://learn.microsoft.com/dotnet/api/system.text.json.serialization.jsonnumberhandling).");
        }

        private void Finite(double value, string text, bool single)
        {
            int last = text.Length - 1;
            int point = -1;
            int power = 0;
            for (int i = 0; i < text.Length; i++)
            {
                if (text[i] == '.') point = i;
                if (text[i] == 'E')
                {
                    last = i - 1;
                    for (int j = i + 2; j < text.Length; j++) power = power * 10 + text[j] - '0';
                    if (text[i + 1] == '-') power = -power;
                    break;
                }
            }
            int places = (point < 0 ? 0 : last - point) - power;
            int start = _staged + _pending;
            Ascii(text);
            if (places > 0 && (text[last] & 1) != 0 && RoundDown(value, places, single))
            {
                Span<byte> bytes = PendingStorage();
                bytes[start + last] = (byte)(bytes[start + last] - 1);
            }
            _last = JsonTokenType.Number;
        }

        // Two shortest decimal strings can be equally close to a binary
        // value. Choose the one ending in an even digit. Write the magnitude
        // as odd * 2^e. Scaling by 10^places gives a half integer precisely
        // when e + places is -1. Since 5^places is 1 modulo 4, the lower
        // neighbor is even exactly when the odd factor is 1 modulo 4.
        private static bool RoundDown(double value, int places, bool single)
        {
            ulong bits = (ulong)BitConverter.DoubleToInt64Bits(value);
            int exponent = (int)((bits >> 52) & 2047);
            if (exponent == 0) return false;
            ulong odd = (bits & 0xFFFFFFFFFFFFFUL) | (1UL << 52);
            int e = exponent - 1075;
            while ((odd & 1UL) == 0)
            {
                odd >>= 1;
                e++;
            }
            if (e + places != -1 || (odd & 3UL) != 1UL) return false;

            // At a power of two the lower spacing halves. Both spellings
            // round back only if 5^places reaches 2^(precision + 1).
            return odd != 1UL || places >= (single ? 11 : 24);
        }

        /// <summary>Writes a double-precision number as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(double value)
        {
            CheckFinite(value);
            BeforeValue(128);
            Finite(value, value.ToString(), false);
        }

        /// <summary>Writes a property with a double-precision number as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, double value)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            CheckFinite(value);
            Name(propertyName, 128);
            Finite(value, value.ToString(), false);
        }

        /// <summary>Writes a property with a double-precision number as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, double value)
        {
            CheckFinite(value);
            Name(propertyName, 128);
            Finite(value, value.ToString(), false);
        }

        /// <summary>Writes a property with a double-precision number as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, double value)
        {
            CheckFinite(value);
            Name(utf8PropertyName, 128);
            Finite(value, value.ToString(), false);
        }

        /// <summary>Writes a property with a double-precision number as its value.</summary>
        /// <param name="propertyName">The escaped name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(JsonEncodedText propertyName, double value)
        {
            CheckFinite(value);
            EncodedName(propertyName, 128);
            Finite(value, value.ToString(), false);
        }

        /// <summary>Writes a single-precision number as a JSON number.</summary>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteNumberValue(float value)
        {
            CheckFinite(value);
            BeforeValue(128);
            Finite(value, value.ToString(), true);
        }

        /// <summary>Writes a property with a single-precision number as its value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(string propertyName, float value)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            CheckFinite(value);
            Name(propertyName, 128);
            Finite(value, value.ToString(), true);
        }

        /// <summary>Writes a property with a single-precision number as its value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<char> propertyName, float value)
        {
            CheckFinite(value);
            Name(propertyName, 128);
            Finite(value, value.ToString(), true);
        }

        /// <summary>Writes a property with a single-precision number as its value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(ReadOnlySpan<byte> utf8PropertyName, float value)
        {
            CheckFinite(value);
            Name(utf8PropertyName, 128);
            Finite(value, value.ToString(), true);
        }

        /// <summary>Writes a property with a single-precision number as its value.</summary>
        /// <param name="propertyName">The escaped name in UTF-8.</param>
        /// <param name="value">The number to write.</param>
        /// <exception cref="ArgumentException">The value is infinite or NaN.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteNumber(JsonEncodedText propertyName, float value)
        {
            CheckFinite(value);
            EncodedName(propertyName, 128);
            Finite(value, value.ToString(), true);
        }
#endif
    }
}
#endif
