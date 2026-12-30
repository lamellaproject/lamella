#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
namespace System.Text.Json
{
    public sealed partial class Utf8JsonWriter
    {
        private static int Unit(string? text, ReadOnlySpan<char> chars, int i)
        {
            return text == null ? chars[i] : text[i];
        }

        // RFC 8259 section 8.2 describes the interoperability hazard of an
        // isolated surrogate. Leave it distinct from valid scalar values
        // so each caller can choose replacement or rejection.
        internal static int Scalar(string? text, ReadOnlySpan<char> chars, int length, ref int i)
        {
            int high = Unit(text, chars, i++);
            if (high < 0xD800 || high > 0xDFFF) return high;
            if (high >= 0xDC00 || i == length) return -1;
            int low = Unit(text, chars, i);
            if (low < 0xDC00 || low > 0xDFFF) return -1;
            i++;
            return 0x10000 + ((high - 0xD800) << 10) + low - 0xDC00;
        }

        private void EscapeUnit(int unit)
        {
            const string digits = "0123456789ABCDEF";
            Put('\\');
            Put('u');
            Put(digits[unit >> 12]);
            Put(digits[(unit >> 8) & 15]);
            Put(digits[(unit >> 4) & 15]);
            Put(digits[unit & 15]);
        }

        // RFC 8259 section 7 permits escapes for any character. In addition
        // to controls, quotes and backslashes, the default encoding escapes
        // non-ASCII characters and punctuation significant in HTML.
        private void EscapeScalar(int scalar)
        {
            switch (scalar)
            {
                case '\\': Ascii("\\\\"); return;
                case '\b': Ascii("\\b"); return;
                case '\t': Ascii("\\t"); return;
                case '\n': Ascii("\\n"); return;
                case '\f': Ascii("\\f"); return;
                case '\r': Ascii("\\r"); return;
                case '"': case '&': case '\'': case '+': case '<': case '>': case '`':
                    EscapeUnit(scalar);
                    return;
            }
            if (scalar < 0) EscapeUnit(0xFFFD);
            else if (scalar >= 32 && scalar <= 126) Put(scalar);
            else if (scalar <= 0xFFFF) EscapeUnit(scalar);
            else
            {
                scalar -= 0x10000;
                EscapeUnit(0xD800 + (scalar >> 10));
                EscapeUnit(0xDC00 + (scalar & 1023));
            }
        }

        // The default escaping policy writes only ASCII. The lengths below
        // exclude the quotes. A supplementary scalar needs two Unicode escapes.
        private static int EscapedWidth(int scalar)
        {
            switch (scalar)
            {
                case '\\': case '\b': case '\t': case '\n': case '\f': case '\r':
                    return 2;
                case '"': case '&': case '\'': case '+': case '<': case '>': case '`':
                    return 6;
            }
            if (scalar >= 32 && scalar <= 126) return 1;
            return scalar > 0xFFFF ? 12 : 6;
        }

        private int TextSize(ReadOnlySpan<byte> utf8)
        {
            if (!Buffered) return 0;
            int size = 0;
            int i = 0;
            while (i < utf8.Length) size += EscapedWidth(Utf8JsonReader.Utf8(utf8, ref i));
            return size;
        }

        private int TextSize(string? text, ReadOnlySpan<char> chars, bool standalone)
        {
            if (!Buffered) return 0;
            int length = text == null ? chars.Length : text.Length;
            int size = 0;
            int i = 0;
            // A single string value reserves for escaping the original input.
            // A property reserves three UTF-8 bytes per escaped UTF-16 unit.
            while (i < length)
            {
                int width = EscapedWidth(Scalar(text, chars, length, ref i));
                if (standalone && width != 1) return 6 * length;
                size += width;
            }
            return 3 * size;
        }

        private void Quote(string? text, ReadOnlySpan<char> chars)
        {
            Put('"');
            int i = 0;
            int length = text == null ? chars.Length : text.Length;
            while (i < length) EscapeScalar(Scalar(text, chars, length, ref i));
            Put('"');
        }

        private void Quote(ReadOnlySpan<byte> utf8)
        {
            Put('"');
            int i = 0;
            while (i < utf8.Length) EscapeScalar(Utf8JsonReader.Utf8(utf8, ref i));
            Put('"');
        }

        /// <summary>Writes a quoted property name and its colon.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WritePropertyName(string propertyName)
        {
            Name(propertyName, 0);
        }

        private void Name(string propertyName, int valueSize)
        {
            if (propertyName == null) throw new ArgumentNullException("propertyName");
            BeforeName(4 + TextSize(propertyName, default, false) + valueSize);
            Quote(propertyName, default);
            AfterName();
        }

        /// <summary>Writes a quoted property name and its colon.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WritePropertyName(ReadOnlySpan<char> propertyName)
        {
            Name(propertyName, 0);
        }

        private void Name(ReadOnlySpan<char> propertyName, int valueSize)
        {
            BeforeName(4 + TextSize(null, propertyName, false) + valueSize);
            Quote(null, propertyName);
            AfterName();
        }

        /// <summary>Writes a quoted property name and its colon.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WritePropertyName(ReadOnlySpan<byte> utf8PropertyName)
        {
            Name(utf8PropertyName, 0);
        }

        private void Name(ReadOnlySpan<byte> utf8PropertyName, int valueSize)
        {
            BeforeName(4 + TextSize(utf8PropertyName) + valueSize);
            Quote(utf8PropertyName);
            AfterName();
        }

        /// <summary>Writes a quoted string or a null literal.</summary>
        /// <param name="value">The string to write, or null for the null literal.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteStringValue(string? value)
        {
            BeforeValue(value == null ? 4 : TextSize(value, default, true) + 2);
            StringLiteral(value);
        }

        private void StringLiteral(string? value)
        {
            if (value == null)
            {
                NullLiteral();
                return;
            }
            Quote(value, default);
            _last = JsonTokenType.String;
        }

        /// <summary>Writes a string property or a property with a null value.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The string to write, or null for the null literal.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(string propertyName, string? value)
        {
            Name(propertyName, value == null ? 4 : TextSize(value, default, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a string property or a property with a null value.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The string to write, or null for the null literal.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<char> propertyName, string? value)
        {
            Name(propertyName, value == null ? 4 : TextSize(value, default, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a string property or a property with a null value.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The string to write, or null for the null literal.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<byte> utf8PropertyName, string? value)
        {
            Name(utf8PropertyName, value == null ? 4 : TextSize(value, default, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a quoted string value.</summary>
        /// <param name="value">The text in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteStringValue(ReadOnlySpan<char> value)
        {
            BeforeValue(TextSize(null, value, true) + 2);
            StringLiteral(value);
        }

        private void StringLiteral(ReadOnlySpan<char> value)
        {
            Quote(null, value);
            _last = JsonTokenType.String;
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="value">The text in UTF-16.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(string propertyName, ReadOnlySpan<char> value)
        {
            Name(propertyName, TextSize(null, value, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="value">The text in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<char> propertyName, ReadOnlySpan<char> value)
        {
            Name(propertyName, TextSize(null, value, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="value">The text in UTF-16.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<byte> utf8PropertyName, ReadOnlySpan<char> value)
        {
            Name(utf8PropertyName, TextSize(null, value, false) + 2);
            StringLiteral(value);
        }

        /// <summary>Writes a quoted string value.</summary>
        /// <param name="utf8Value">The text in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A value cannot appear here.</exception>
        public void WriteStringValue(ReadOnlySpan<byte> utf8Value)
        {
            BeforeValue(TextSize(utf8Value) + 2);
            StringLiteral(utf8Value);
        }

        private void StringLiteral(ReadOnlySpan<byte> utf8Value)
        {
            Quote(utf8Value);
            _last = JsonTokenType.String;
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="propertyName">The property name.</param>
        /// <param name="utf8Value">The text in UTF-8.</param>
        /// <exception cref="ArgumentNullException">The name is null.</exception>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(string propertyName, ReadOnlySpan<byte> utf8Value)
        {
            Name(propertyName, TextSize(utf8Value) + 2);
            StringLiteral(utf8Value);
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="propertyName">The property name in UTF-16.</param>
        /// <param name="utf8Value">The text in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<char> propertyName, ReadOnlySpan<byte> utf8Value)
        {
            Name(propertyName, TextSize(utf8Value) + 2);
            StringLiteral(utf8Value);
        }

        /// <summary>Writes a string property.</summary>
        /// <param name="utf8PropertyName">The property name in UTF-8.</param>
        /// <param name="utf8Value">The text in UTF-8.</param>
        /// <exception cref="InvalidOperationException">A property cannot appear here.</exception>
        public void WriteString(ReadOnlySpan<byte> utf8PropertyName, ReadOnlySpan<byte> utf8Value)
        {
            Name(utf8PropertyName, TextSize(utf8Value) + 2);
            StringLiteral(utf8Value);
        }
    }
}
#endif
