// Lamella managed corlib (from scratch). -- System.Text.Encoding
namespace System.Text
{
    /// <summary>Converts between strings and the bytes that encode them.</summary>
    public abstract class Encoding
    {
        public static Encoding UTF8 { get { return UTF8Encoding._default; } }

        public static Encoding ASCII { get { return ASCIIEncoding._default; } }
        public static Encoding Unicode { get { return UnicodeEncoding._default; } }

        /// <summary>Gets the default encoding: a UTF-8 codec, the same object each time it is asked for, and
        /// a different object from <see cref="UTF8"/>.</summary>
        public static Encoding Default { get { return DefaultCodec.Instance; } }

        private sealed class DefaultCodec
        {
            private DefaultCodec() { }

            internal static readonly Encoding Instance = new UTF8Encoding();
        }


        /// <summary>Counts the bytes that encoding a range of characters produces.</summary>
        /// <param name="chars">The array holding the characters to encode.</param>
        /// <param name="index">The position of the first character to encode.</param>
        /// <param name="count">How many characters to encode.</param>
        /// <returns>The number of bytes.</returns>
        public abstract int GetByteCount(char[] chars, int index, int count);

        /// <summary>Encodes a range of characters into a byte array.</summary>
        /// <param name="chars">The array holding the characters to encode.</param>
        /// <param name="charIndex">The position of the first character to encode.</param>
        /// <param name="charCount">How many characters to encode.</param>
        /// <param name="bytes">The array the bytes are written into.</param>
        /// <param name="byteIndex">The position in <paramref name="bytes"/> the first byte is written at.</param>
        /// <returns>The number of bytes written.</returns>
        public abstract int GetBytes(char[] chars, int charIndex, int charCount, byte[] bytes, int byteIndex);

        /// <summary>Counts the characters that decoding a range of bytes produces.</summary>
        /// <param name="bytes">The array holding the bytes to decode.</param>
        /// <param name="index">The position of the first byte to decode.</param>
        /// <param name="count">How many bytes to decode.</param>
        /// <returns>The number of characters.</returns>
        public abstract int GetCharCount(byte[] bytes, int index, int count);

        /// <summary>Decodes a range of bytes into a character array.</summary>
        /// <param name="bytes">The array holding the bytes to decode.</param>
        /// <param name="byteIndex">The position of the first byte to decode.</param>
        /// <param name="byteCount">How many bytes to decode.</param>
        /// <param name="chars">The array the characters are written into.</param>
        /// <param name="charIndex">The position in <paramref name="chars"/> the first character is written at.</param>
        /// <returns>The number of characters written.</returns>
        public abstract int GetChars(byte[] bytes, int byteIndex, int byteCount, char[] chars, int charIndex);

        /// <summary>Gives the largest number of bytes that encoding a given number of characters can
        /// produce, so that a buffer of that size holds any text of that length once encoded.</summary>
        /// <param name="charCount">How many characters are to be encoded.</param>
        /// <returns>The largest number of bytes those characters can encode to.</returns>
        public abstract int GetMaxByteCount(int charCount);

        /// <summary>Gives the largest number of characters that decoding a given number of bytes can
        /// produce, so that a buffer of that size holds the text any bytes of that length decode
        /// to.</summary>
        /// <param name="byteCount">How many bytes are to be decoded.</param>
        /// <returns>The largest number of characters those bytes can decode to.</returns>
        public abstract int GetMaxCharCount(int byteCount);

        /// <summary>Counts the bytes that encoding a string produces.</summary>
        /// <param name="s">The string to encode.</param>
        /// <returns>The number of bytes.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="s"/> is null.</exception>
        public virtual int GetByteCount(string s)
        {
            if (s == null) throw new ArgumentNullException("s");
            char[] chars = s.ToCharArray();
            return GetByteCount(chars, 0, chars.Length);
        }

        /// <summary>Encodes a string into a new byte array.</summary>
        /// <param name="s">The string to encode.</param>
        /// <returns>The encoded bytes.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="s"/> is null.</exception>
        public virtual byte[] GetBytes(string s)
        {
            if (s == null) throw new ArgumentNullException("s");
            byte[] bytes = new byte[GetByteCount(s)];
            GetBytes(s, 0, s.Length, bytes, 0);
            return bytes;
        }

        /// <summary>Encodes every character of an array into a new byte array.</summary>
        /// <param name="chars">The characters to encode.</param>
        /// <returns>The encoded bytes.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="chars"/> is null.</exception>
        public virtual byte[] GetBytes(char[] chars)
        {
            if (chars == null) throw new ArgumentNullException("chars");
            return GetBytes(chars, 0, chars.Length);
        }

        /// <summary>Encodes a range of characters into a new byte array.</summary>
        /// <param name="chars">The array holding the characters to encode.</param>
        /// <param name="index">The position of the first character to encode.</param>
        /// <param name="count">How many characters to encode.</param>
        /// <returns>The encoded bytes.</returns>
        public virtual byte[] GetBytes(char[] chars, int index, int count)
        {
            byte[] bytes = new byte[GetByteCount(chars, index, count)];
            GetBytes(chars, index, count, bytes, 0);
            return bytes;
        }

        /// <summary>Encodes a range of a string into a byte array.</summary>
        /// <param name="s">The string holding the characters to encode.</param>
        /// <param name="charIndex">The position of the first character to encode.</param>
        /// <param name="charCount">How many characters to encode.</param>
        /// <param name="bytes">The array the bytes are written into.</param>
        /// <param name="byteIndex">The position in <paramref name="bytes"/> the first byte is written at.</param>
        /// <returns>The number of bytes written.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="s"/> is null.</exception>
        public virtual int GetBytes(string s, int charIndex, int charCount, byte[] bytes, int byteIndex)
        {
            if (s == null) throw new ArgumentNullException("s");
            return GetBytes(s.ToCharArray(), charIndex, charCount, bytes, byteIndex);
        }

        /// <summary>Decodes every byte of an array into a string.</summary>
        /// <param name="bytes">The bytes to decode.</param>
        /// <returns>The decoded text.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="bytes"/> is null.</exception>
        public virtual string GetString(byte[] bytes)
        {
            if (bytes == null) throw new ArgumentNullException("bytes");
            return GetString(bytes, 0, bytes.Length);
        }

        /// <summary>Decodes a range of bytes into a string.</summary>
        /// <param name="bytes">The array holding the bytes to decode.</param>
        /// <param name="index">The position of the first byte to decode.</param>
        /// <param name="count">How many bytes to decode.</param>
        /// <returns>The decoded text.</returns>
        public virtual string GetString(byte[] bytes, int index, int count)
        {
            char[] chars = new char[GetCharCount(bytes, index, count)];
            GetChars(bytes, index, count, chars, 0);
            return new string(chars);
        }

#if LAMELLA_SURFACE_NETCORE_2_1 && LAMELLA_SURFACE_SPAN
        /// <summary>Decodes every byte of a span into a string.</summary>
        /// <param name="bytes">The bytes to decode.</param>
        /// <returns>The decoded text, which is empty when the span is.</returns>
        public string GetString(ReadOnlySpan<byte> bytes)
        {
            if (bytes.Length == 0) return "";
            return GetString(bytes.BackingArray, bytes.BackingStart, bytes.Length);
        }
#endif

        internal const char ReplacementCharacter = '\uFFFD';


        internal static void RequireArray(object array, string name)
        {
            if (array == null) throw new ArgumentNullException(name, "Array cannot be null.");
        }

        internal static void RequireNonNegative(int index, string indexName, int count, string countName)
        {
            if (index < 0) throw new ArgumentOutOfRangeException(indexName, "Non-negative number required.");
            if (count < 0) throw new ArgumentOutOfRangeException(countName, "Non-negative number required.");
        }

        internal static void RequireNonNegativeValue(int value, string name)
        {
            if (value < 0)
            {
                string text = Int32.Decimal(value);
                throw new ArgumentOutOfRangeException(name, text, name + " ('" + text + "') must be a non-negative value.");
            }
        }

        internal static ArgumentOutOfRangeException TooManyCharacters()
        {
            return new ArgumentOutOfRangeException("charCount", "Too many characters. The resulting number of bytes is larger than what can be returned as an int.");
        }

        internal static ArgumentOutOfRangeException TooManyBytes()
        {
            return new ArgumentOutOfRangeException("byteCount", "Too many bytes. The resulting number of chars is larger than what can be returned as an int.");
        }

        internal static void RequireRangeWithin(byte[] bytes, int index, int count)
        {
            if (bytes.Length - index < count)
            {
                throw new ArgumentOutOfRangeException("bytes", "Index and count must refer to a location within the buffer.");
            }
        }

        internal static void RequireRangeWithin(char[] chars, int index, int count, string within)
        {
            if (chars.Length - index < count)
            {
                throw new ArgumentOutOfRangeException("chars", "Index and count must refer to a location within the " + within + ".");
            }
        }

        internal static void RequireStringRange(string s, int index, int count, string name)
        {
            if (s.Length - index < count)
            {
                throw new ArgumentOutOfRangeException(name, "Index and count must refer to a location within the string.");
            }
        }

        internal static void RequireDestinationIndex(int index, int length, string name)
        {
            if (index < 0 || index > length)
            {
                throw new ArgumentOutOfRangeException(name, "Index was out of range. Must be non-negative and less than or equal to the size of the collection.");
            }
        }

        internal static void RequireByteRoom(int needed, byte[] bytes, int byteIndex, string codePage)
        {
            if (bytes.Length - byteIndex < needed)
            {
                throw new ArgumentException("The output byte buffer is too small to contain the encoded data, encoding codepage '" + codePage + "' and fallback 'System.Text.EncoderReplacementFallback'.", "bytes");
            }
        }

        internal static void RequireCharRoom(int needed, char[] chars, int charIndex, string codePage)
        {
            if (chars.Length - charIndex < needed)
            {
                throw new ArgumentException("The output char buffer is too small to contain the decoded characters, encoding codepage '" + codePage + "' and fallback 'System.Text.DecoderReplacementFallback'.", "chars");
            }
        }
    }
}
