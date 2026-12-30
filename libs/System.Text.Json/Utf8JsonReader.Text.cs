#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
namespace System.Text.Json
{
    public ref partial struct Utf8JsonReader
    {
        private readonly void RequireText(bool compare)
        {
            if (TokenType == JsonTokenType.PropertyName || TokenType == JsonTokenType.String) return;
            if (compare)
                throw new InvalidOperationException("Cannot compare the value of a token type '" +
                    TokenType.ToString() + "' to text.");
            throw WrongKind("string");
        }

        /// <summary>Decodes a string or property name, including JSON escapes.</summary>
        /// <returns>The decoded text, or null for a null literal.</returns>
        /// <exception cref="InvalidOperationException">The token has a different kind or the text is invalid.</exception>
        public string? GetString()
        {
            if (TokenType == JsonTokenType.Null) return null;
            RequireText(false);
            return Text();
        }

        /// <summary>Reads the current comment without its delimiters or line ending.</summary>
        /// <returns>The comment text, with backslashes preserved.</returns>
        /// <exception cref="InvalidOperationException">The token is not a comment or contains invalid UTF-8.</exception>
        public string GetComment()
        {
            if (TokenType != JsonTokenType.Comment) throw WrongKind("comment");
            return Text();
        }

        private readonly string Text()
        {
            if (_value.Length == 0) return "";
            int length = Characters(default, true);
            char[] chars = new char[length];
            Characters(chars, false);
            return new string(chars);
        }

        /// <summary>Copies a decoded string or property name as UTF-16 code units.</summary>
        /// <param name="destination">The character buffer to fill.</param>
        /// <returns>The number of characters written.</returns>
        /// <exception cref="ArgumentException">The buffer is too short.</exception>
        /// <exception cref="InvalidOperationException">The token has a different kind or the text is invalid.</exception>
        public readonly int CopyString(Span<char> destination)
        {
            RequireText(false);
            // Validate escaped pairs before writing any characters. A short
            // destination must not hide a missing low surrogate.
            if (_escaped)
            {
                int i = 0;
                while (i < _value.Length)
                {
                    if (_value[i++] == '\\') Escape(_value, ref i);
                }
            }
            return Characters(destination, false);
        }

        private readonly int Characters(Span<char> destination, bool countOnly)
        {
            int i = 0;
            int count = 0;
            int offset = 0;
            while (i < _value.Length)
            {
                int scalar;
                if (_escaped && _value[i] == '\\')
                {
                    i++;
                    scalar = Escape(_value, ref i);
                    offset += Width(scalar);
                }
                else
                {
                    int start = i;
                    scalar = Utf8(_value, ref i);
                    if (scalar < 0) throw InvalidUtf8(_value, start, i, offset);
                    offset += i - start;
                }
                int units = scalar < 0x10000 ? 1 : 2;
                if (countOnly)
                {
                    count += units;
                    continue;
                }
                if (destination.Length - count < units)
                {
                    destination.Clear();
                    throw new ArgumentException("The output char buffer is too small to contain the decoded characters, encoding codepage '65001' and fallback 'System.Text.DecoderExceptionFallback'.", "chars");
                }
                if (units == 1) destination[count++] = (char)scalar;
                else
                {
                    scalar -= 0x10000;
                    destination[count++] = (char)(0xD800 + (scalar >> 10));
                    destination[count++] = (char)(0xDC00 + (scalar & 1023));
                }
            }
            return count;
        }

        /// <summary>Copies a string or property name as UTF-8, expanding JSON escapes.</summary>
        /// <param name="utf8Destination">The byte buffer to fill.</param>
        /// <returns>The number of bytes written.</returns>
        /// <exception cref="ArgumentException">The buffer is too short.</exception>
        /// <exception cref="InvalidOperationException">The token has a different kind or the text is invalid.</exception>
        public readonly int CopyString(Span<byte> utf8Destination)
        {
            RequireText(false);
            int count = _value.Length;
            if (!_escaped)
            {
                if (count > utf8Destination.Length)
                    throw new ArgumentException("Destination is too short.", "destination");
                _value.CopyTo(utf8Destination);
            }
            else count = Unescape(_value, utf8Destination);

            ReadOnlySpan<byte> bytes = utf8Destination.Slice(0, count);
            int i = 0;
            while (i < count)
            {
                if (Utf8(bytes, ref i) < 0) throw new InvalidOperationException(InvalidText);
            }
            return count;
        }

        private static int Unescape(ReadOnlySpan<byte> input, Span<byte> output)
        {
            int i = 0;
            int written = 0;
            while (i < input.Length)
            {
                int start = i;
                while (i < input.Length && input[i] != '\\') i++;
                int length = i - start;
                // Copy each literal run together, including when the spans
                // overlap. After an escape, reserve space for another byte.
                if (length > 0)
                {
                    int space = output.Length - written;
                    if (length > space || (start != 0 && length == space)) break;
                    input.Slice(start, length).CopyTo(output.Slice(written));
                    written += length;
                }
                if (i == input.Length) return written;
                if (written == output.Length) break;
                i++;
                int scalar = Escape(input, ref i);
                int width = Width(scalar);
                if (output.Length - written < width) break;
                for (int n = 0; n < width; n++)
                    output[written++] = EncodedByte(scalar, width, n);
                if (i == input.Length) return written;
            }
            output.Slice(0, written).Clear();
            throw new ArgumentException("Destination is too short.");
        }

        /// <summary>Compares the decoded name or string with UTF-8 bytes, using ordinal equality.</summary>
        /// <param name="utf8Text">The unescaped text to compare.</param>
        /// <returns>True when both byte sequences are equal after unescaping.</returns>
        /// <exception cref="InvalidOperationException">The token has a different kind or an escape has an invalid surrogate.</exception>
        public readonly bool ValueTextEquals(ReadOnlySpan<byte> utf8Text)
        {
            RequireText(true);
            int length = utf8Text.Length;
            if (length > _value.Length || length < _value.Length / 6) return false;
            int i = 0;
            int j = 0;
            bool equal = true;
            bool prefix = true;
            while (i < _value.Length)
            {
                byte b = _value[i++];
                if (_escaped && b == '\\')
                {
                    prefix = false;
                    int scalar = Escape(_value, ref i);
                    int width = Width(scalar);
                    for (int n = 0; n < width; n++)
                    {
                        if (j >= length || utf8Text[j] != EncodedByte(scalar, width, n)) equal = false;
                        j++;
                    }
                }
                else
                {
                    if (j >= length || b != utf8Text[j])
                    {
                        if (prefix) return false;
                        equal = false;
                    }
                    j++;
                }
            }
            return equal && j == length;
        }

        /// <summary>Compares the decoded name or string with UTF-16 characters, using ordinal equality.</summary>
        /// <param name="text">The unescaped text to compare.</param>
        /// <returns>True when the text matches exactly.</returns>
        /// <exception cref="InvalidOperationException">The token has a different kind or an escape has an invalid surrogate.</exception>
        public readonly bool ValueTextEquals(ReadOnlySpan<char> text)
        {
            return EqualCharacters(null, text);
        }

        /// <summary>Compares the decoded name or string with a string, using ordinal equality.</summary>
        /// <param name="text">The unescaped text to compare. Null represents empty text.</param>
        /// <returns>True when the text matches exactly.</returns>
        /// <exception cref="InvalidOperationException">The token has a different kind or an escape has an invalid surrogate.</exception>
        public readonly bool ValueTextEquals(string? text)
        {
            return EqualCharacters(text, default);
        }

        private readonly bool EqualCharacters(string? text, ReadOnlySpan<char> chars)
        {
            RequireText(true);
            int length = text == null ? chars.Length : text.Length;
            if (length > _value.Length || length < _value.Length / 6) return false;
            // An unpaired surrogate in the comparison text cannot denote
            // UTF-8. Reject it before expanding any escapes in the token.
            if (_escaped)
            {
                for (int n = 0; n < length; n++)
                {
                    char c = text == null ? chars[n] : text[n];
                    if (c < 0xD800 || c > 0xDFFF) continue;
                    if (c > 0xDBFF || ++n == length) return false;
                    char low = text == null ? chars[n] : text[n];
                    if (low < 0xDC00 || low > 0xDFFF) return false;
                }
            }
            int i = 0;
            int j = 0;
            bool equal = true;
            bool prefix = true;
            while (i < _value.Length)
            {
                int scalar;
                if (_escaped && _value[i] == '\\')
                {
                    prefix = false;
                    i++;
                    scalar = Escape(_value, ref i);
                }
                else
                {
                    scalar = Utf8(_value, ref i);
                    if (scalar < 0) return false;
                }
                if (scalar >= 0x10000)
                {
                    scalar -= 0x10000;
                    if (j >= length || (text == null ? chars[j] : text[j]) != 0xD800 + (scalar >> 10))
                        equal = false;
                    j++;
                    scalar = 0xDC00 + (scalar & 1023);
                }
                if (j >= length || (text == null ? chars[j] : text[j]) != scalar) equal = false;
                if (!equal && prefix) return false;
                j++;
            }
            return equal && j == length;
        }
    }
}
#endif
