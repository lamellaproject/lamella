// Lamella managed corlib (from scratch). -- System.Text.UnicodeEncoding
namespace System.Text
{
    public class UnicodeEncoding : Encoding
    {
        internal static UnicodeEncoding _default = new UnicodeEncoding();

        public UnicodeEncoding() { }

        private bool _bigEndian;

        // The big-endian UTF-16 codec, which a StreamReader switches to when its text begins with the
        // big-endian byte order mark. Each call makes a new one.
        internal static UnicodeEncoding BigEndianCodec()
        {
            UnicodeEncoding codec = new UnicodeEncoding();
            codec._bigEndian = true;
            return codec;
        }

        // Whether this codec puts each character's high byte first.
        internal bool BigEndian { get { return _bigEndian; } }

        private string CodePageText { get { return _bigEndian ? "1201" : "1200"; } }


        public override int GetByteCount(string s) { return s.Length * 2; }

        public override int GetByteCount(char[] chars, int index, int count)
        {
            if (chars == null) throw new ArgumentNullException("chars");
            RequireNonNegativeValue(index, "index");
            RequireNonNegativeValue(count, "count");
            RequireRangeWithin(chars, index, count, "buffer");
            return count * 2;
        }

        public override byte[] GetBytes(string s)
        {
            byte[] bytes = new byte[s.Length * 2];
            Encode(s, null, 0, s.Length, bytes, 0);
            return bytes;
        }

        public override int GetBytes(char[] chars, int charIndex, int charCount, byte[] bytes, int byteIndex)
        {
            if (chars == null) throw new ArgumentNullException("chars");
            if (bytes == null) throw new ArgumentNullException("bytes");
            RequireNonNegativeValue(charIndex, "charIndex");
            RequireNonNegativeValue(charCount, "charCount");
            RequireRangeWithin(chars, charIndex, charCount, "buffer");
            RequireDestinationIndex(byteIndex, bytes.Length, "byteIndex");
            RequireByteRoom(charCount * 2, bytes, byteIndex, CodePageText);
            Encode(null, chars, charIndex, charCount, bytes, byteIndex);
            return charCount * 2;
        }

        /// <summary>Encodes a range of a string as UTF-16 into a byte array, two bytes for each
        /// character, in this codec's byte order: little-endian, as <see cref="Encoding.Unicode"/>
        /// writes it, or big-endian in the codec a <see cref="System.IO.StreamReader"/> switches to when
        /// its text begins with the big-endian byte order mark. A surrogate with no partner inside the
        /// range encodes as U+FFFD.</summary>
        /// <param name="s">The string holding the characters to encode.</param>
        /// <param name="charIndex">The position of the first character to encode.</param>
        /// <param name="charCount">How many characters to encode.</param>
        /// <param name="bytes">The array the bytes are written into.</param>
        /// <param name="byteIndex">The position in <paramref name="bytes"/> the first byte is written at.</param>
        /// <returns>The number of bytes written.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="s"/> or <paramref name="bytes"/> is
        /// null.</exception>
        /// <exception cref="ArgumentOutOfRangeException">An index or count is negative, the range does
        /// not lie within <paramref name="s"/>, or <paramref name="byteIndex"/> is past the end of
        /// <paramref name="bytes"/>.</exception>
        /// <exception cref="ArgumentException"><paramref name="bytes"/> has too little room after
        /// <paramref name="byteIndex"/>.</exception>
        public override int GetBytes(string s, int charIndex, int charCount, byte[] bytes, int byteIndex)
        {
            if (s == null) throw new ArgumentNullException("s");
            if (bytes == null) throw new ArgumentNullException("bytes");
            RequireNonNegativeValue(charIndex, "charIndex");
            RequireNonNegativeValue(charCount, "charCount");
            RequireStringRange(s, charIndex, charCount, "s");
            RequireDestinationIndex(byteIndex, bytes.Length, "byteIndex");
            RequireByteRoom(charCount * 2, bytes, byteIndex, CodePageText);
            Encode(s, null, charIndex, charCount, bytes, byteIndex);
            return charCount * 2;
        }

        private void Encode(string s, char[] a, int index, int count, byte[] bytes, int byteIndex)
        {
            int low = _bigEndian ? 1 : 0;
            int high = 1 - low;
            int end = index + count;
            int pos = byteIndex;
            int i = index;
            while (i < end)
            {
                int c = a != null ? a[i] : s[i];
                i = i + 1;
                if (c >= 0xD800 && c <= 0xDBFF && i < end)
                {
                    int next = a != null ? a[i] : s[i];
                    if (next >= 0xDC00 && next <= 0xDFFF)
                    {
                        bytes[pos + low] = (byte)(c & 0xFF);
                        bytes[pos + high] = (byte)((c >> 8) & 0xFF);
                        bytes[pos + 2 + low] = (byte)(next & 0xFF);
                        bytes[pos + 2 + high] = (byte)((next >> 8) & 0xFF);
                        pos = pos + 4;
                        i = i + 1;
                        continue;
                    }
                }
                if (c >= 0xD800 && c <= 0xDFFF) c = ReplacementCharacter;
                bytes[pos + low] = (byte)(c & 0xFF);
                bytes[pos + high] = (byte)((c >> 8) & 0xFF);
                pos = pos + 2;
            }
        }

        private int Decode(byte[] bytes, int index, int count, char[] chars, int charIndex)
        {
            int low = _bigEndian ? 1 : 0;
            int high = 1 - low;
            int at = charIndex;
            int end = index + count;
            int i = index;
            while (i + 1 < end)
            {
                int unit = bytes[i + low] | (bytes[i + high] << 8);
                i = i + 2;
                if (unit >= 0xD800 && unit <= 0xDBFF)
                {
                    if (i + 1 < end)
                    {
                        int next = bytes[i + low] | (bytes[i + high] << 8);
                        if (next >= 0xDC00 && next <= 0xDFFF)
                        {
                            if (chars != null)
                            {
                                chars[at] = (char)unit;
                                chars[at + 1] = (char)next;
                            }
                            at = at + 2;
                            i = i + 2;
                            continue;
                        }
                    }
                    unit = ReplacementCharacter;
                }
                else if (unit >= 0xDC00 && unit <= 0xDFFF)
                {
                    unit = ReplacementCharacter;
                }
                if (chars != null) chars[at] = (char)unit;
                at = at + 1;
            }
            if (i < end)
            {
                if (chars != null) chars[at] = ReplacementCharacter;
                at = at + 1;
            }
            return at - charIndex;
        }

        public override int GetCharCount(byte[] bytes, int index, int count)
        {
            if (bytes == null) throw new ArgumentNullException("bytes");
            RequireNonNegativeValue(index, "index");
            RequireNonNegativeValue(count, "count");
            RequireRangeWithin(bytes, index, count);
            return Decode(bytes, index, count, null, 0);
        }

        public override int GetChars(byte[] bytes, int byteIndex, int byteCount, char[] chars, int charIndex)
        {
            if (bytes == null) throw new ArgumentNullException("bytes");
            if (chars == null) throw new ArgumentNullException("chars");
            RequireNonNegativeValue(byteIndex, "byteIndex");
            RequireNonNegativeValue(byteCount, "byteCount");
            RequireRangeWithin(bytes, byteIndex, byteCount);
            RequireDestinationIndex(charIndex, chars.Length, "charIndex");
            RequireCharRoom(Decode(bytes, byteIndex, byteCount, null, 0), chars, charIndex, CodePageText);
            return Decode(bytes, byteIndex, byteCount, chars, charIndex);
        }


        /// <summary>Gives the largest number of bytes that encoding a given number of characters as
        /// UTF-16 can produce: two for each character, and two more.</summary>
        /// <param name="charCount">How many characters are to be encoded.</param>
        /// <returns>The largest number of bytes those characters can encode to.</returns>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="charCount"/> is negative, or
        /// the result does not fit in an <see cref="int"/>.</exception>
        public override int GetMaxByteCount(int charCount)
        {
            RequireNonNegativeValue(charCount, "charCount");
            if (charCount > int.MaxValue / 2 - 1) throw TooManyCharacters();
            return (charCount + 1) * 2;
        }

        /// <summary>Gives the largest number of characters that decoding a given number of UTF-16 bytes
        /// can produce: one for each pair of bytes, one for an odd byte at the end, and one
        /// more.</summary>
        /// <param name="byteCount">How many bytes are to be decoded.</param>
        /// <returns>The largest number of characters those bytes can decode to.</returns>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="byteCount"/> is
        /// negative.</exception>
        public override int GetMaxCharCount(int byteCount)
        {
            RequireNonNegativeValue(byteCount, "byteCount");
            return (byteCount >> 1) + (byteCount & 1) + 1;
        }

        /// <summary>Decodes a range of UTF-16 bytes into a string, in this codec's byte order:
        /// little-endian, as <see cref="Encoding.Unicode"/> reads it, or big-endian in the codec a
        /// <see cref="System.IO.StreamReader"/> switches to when its text begins with the big-endian byte
        /// order mark. A lone surrogate, and a final byte with no partner, decode to U+FFFD.</summary>
        /// <param name="bytes">The array holding the bytes to decode.</param>
        /// <param name="index">The position of the first byte to decode.</param>
        /// <param name="count">How many bytes to decode.</param>
        /// <returns>The decoded text.</returns>
        /// <exception cref="ArgumentNullException"><paramref name="bytes"/> is null.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="index"/> or
        /// <paramref name="count"/> is negative, or the range does not lie within
        /// <paramref name="bytes"/>.</exception>
        public override string GetString(byte[] bytes, int index, int count)
        {
            if (bytes == null) throw new ArgumentNullException("bytes");
            RequireNonNegativeValue(index, "index");
            RequireNonNegativeValue(count, "count");
            RequireRangeWithin(bytes, index, count);
            char[] chars = new char[Decode(bytes, index, count, null, 0)];
            Decode(bytes, index, count, chars, 0);
            return new string(chars);
        }
    }
}
