#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        private const string InvalidText = "Cannot transcode invalid UTF-8 JSON text to UTF-16 string.";

        // Consume one UTF-8 scalar. On failure leave i just beyond the
        // longest prefix that could start a scalar. The decoder reports
        // precisely those bytes, excluding an unrelated following byte.
        internal static int Utf8(ReadOnlySpan<byte> bytes, ref int i)
        {
            int first = bytes[i++];
            if (first < 0x80) return first;
            if (first < 0xC2 || first > 0xF4 || i == bytes.Length) return -1;

            // RFC 3629 section 4 excludes overlong encodings, UTF-16
            // surrogates and code points above U+10FFFF.
            int second = bytes[i];
            if ((first == 0xE0 && second < 0xA0) || (first == 0xED && second >= 0xA0) ||
                (first == 0xF0 && second < 0x90) || (first == 0xF4 && second >= 0x90))
                return -1;
            int count = first < 0xE0 ? 1 : first < 0xF0 ? 2 : 3;
            int value = first & (0x3F >> count);
            while (count > 0)
            {
                if (i == bytes.Length || (bytes[i] & 0xC0) != 0x80) return -1;
                value = (value << 6) | (bytes[i++] & 63);
                count--;
            }
            return value;
        }

        private static InvalidOperationException InvalidUtf8(ReadOnlySpan<byte> bytes, int start, int end, int offset)
        {
            byte[] invalid = bytes.Slice(start, end - start).ToArray();
            string description = "";
            for (int i = 0; i < invalid.Length; i++)
                description += "[" + HexValue(invalid[i]) + "]";
            string reason = "Unable to translate bytes " + description + " at index " + offset.ToString() +
                " from specified code page to Unicode.";
            return new InvalidOperationException(InvalidText, new DecoderFallbackException(reason, invalid, offset));
        }

        internal static string HexValue(int value)
        {
            const string digits = "0123456789ABCDEF";
            string result = digits[(value >> 4) & 15].ToString() + digits[value & 15].ToString();
            if (value > 255) result = digits[(value >> 8) & 15].ToString() + result;
            if (value > 4095) result = digits[value >> 12].ToString() + result;
            return result;
        }

        private static InvalidOperationException BadSurrogate(int value)
        {
            return new InvalidOperationException("Cannot read invalid UTF-16 JSON text as string. Invalid surrogate value: '0x" +
                HexValue(value) + "'.");
        }

        private static int CodeUnit(ReadOnlySpan<byte> input, ref int i)
        {
            int value = 0;
            for (int n = 0; n < 4; n++)
            {
                int digit = Hex(input[i + n]);
                if (digit < 0) break;
                value = (value << 4) | digit;
            }
            i += 4;
            return value;
        }

        // ReadQuoted checks the escape syntax. RFC 8259 section 7 represents
        // a supplementary scalar with two adjacent escaped UTF-16 units.
        internal static int Escape(ReadOnlySpan<byte> input, ref int i)
        {
            byte b = input[i++];
            if (b == '"' || b == '/' || b == '\\') return b;
            if (b == 'b') return '\b';
            if (b == 'f') return '\f';
            if (b == 'n') return '\n';
            if (b == 'r') return '\r';
            if (b == 't') return '\t';
            int high = CodeUnit(input, ref i);
            if (high < 0xD800 || high > 0xDFFF) return high;
            if (high >= 0xDC00) throw BadSurrogate(high);
            if (input.Length - i < 6 || input[i] != '\\' || input[i + 1] != 'u')
                throw new InvalidOperationException("Cannot read incomplete UTF-16 JSON text as string with missing low surrogate.");
            i += 2;
            int low = CodeUnit(input, ref i);
            if (low < 0xDC00 || low > 0xDFFF) throw BadSurrogate(low);
            return 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
        }

        internal static int Width(int scalar)
        {
            if (scalar < 0x80) return 1;
            if (scalar < 0x800) return 2;
            return scalar < 0x10000 ? 3 : 4;
        }

        internal static byte EncodedByte(int scalar, int width, int index)
        {
            if (width == 1) return (byte)scalar;
            int bits = scalar >> (6 * (width - 1 - index));
            if (index > 0) return (byte)(0x80 | (bits & 63));
            int prefix = width == 2 ? 0xC0 : width == 3 ? 0xE0 : 0xF0;
            return (byte)(prefix | bits);
        }
    }
}
#endif
