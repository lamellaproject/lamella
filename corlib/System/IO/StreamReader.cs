// Lamella managed corlib (from scratch). -- System.IO.StreamReader
namespace System.IO
{
    public class StreamReader : TextReader
    {
        private const int DefaultBufferSize = 1024;
        private const int MinBufferSize = 128;

        private Stream _stream;
        private System.Text.Encoding _encoding;

        private byte[] _byteBuffer;
        private int _byteStart;
        private int _byteLen;

        private char[] _charBuffer;
        private int _charPos;
        private int _charLen;

        private byte[] _preamble;
        private int _preambleMatched;

        private bool _detectEncoding;

        private bool _refusedUtf32;

        private bool _isOpen;

        /// <summary>Creates a reader over a stream. It decodes UTF-8, unless the text begins with a byte
        /// order mark that names another encoding.</summary>
        /// <param name="stream">The stream to read.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be read.</exception>
        public StreamReader(Stream stream) : this(stream, true)
        {
        }

        /// <summary>Creates a reader over a stream that decodes UTF-8, and that switches to the encoding a
        /// byte order mark at the start of the text names when asked to detect one.</summary>
        /// <param name="stream">The stream to read.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be read.</exception>
        public StreamReader(Stream stream, bool detectEncodingFromByteOrderMarks)
            : this(stream, System.Text.Encoding.UTF8, detectEncodingFromByteOrderMarks, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over a stream. It decodes with the given encoding, unless the text
        /// begins with a byte order mark that names another one.</summary>
        /// <param name="stream">The stream to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be read.</exception>
        public StreamReader(Stream stream, System.Text.Encoding encoding)
            : this(stream, encoding, true, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over a stream that decodes with the given encoding, and that switches
        /// to the encoding a byte order mark at the start of the text names when asked to detect
        /// one.</summary>
        /// <param name="stream">The stream to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be read.</exception>
        public StreamReader(Stream stream, System.Text.Encoding encoding, bool detectEncodingFromByteOrderMarks)
            : this(stream, encoding, detectEncodingFromByteOrderMarks, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over a stream that decodes with the given encoding, detects a byte
        /// order mark when asked to, and reads the stream a block of the given size at a time.</summary>
        /// <param name="stream">The stream to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <param name="bufferSize">How many bytes to read from the stream at a time. -1 means the
        /// default size, and a size below 128 reads 128.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be read.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="bufferSize"/> is 0, or less than
        /// -1.</exception>
        public StreamReader(Stream stream, System.Text.Encoding encoding, bool detectEncodingFromByteOrderMarks, int bufferSize)
        {
            if ((object)stream == null) throw new ArgumentNullException("stream");
            if (bufferSize == -1) bufferSize = DefaultBufferSize;
            if (!stream.CanRead) throw new ArgumentException("Stream was not readable.");
            RequirePositiveSize(bufferSize);
            if ((object)encoding == null) encoding = System.Text.Encoding.UTF8;
            if (bufferSize < MinBufferSize) bufferSize = MinBufferSize;
            _stream = stream;
            _encoding = encoding;
            _byteBuffer = new byte[bufferSize];
            _byteStart = 0;
            _byteLen = 0;
            _charBuffer = new char[0];
            _charPos = 0;
            _charLen = 0;
            _preamble = PreambleOf(encoding);
            _preambleMatched = 0;
            _detectEncoding = detectEncodingFromByteOrderMarks;
            _refusedUtf32 = false;
            _isOpen = true;
        }

#if LAMELLA_SURFACE_FILE_IO
        /// <summary>Creates a reader over the file at a path. It decodes UTF-8, unless the text begins
        /// with a byte order mark that names another encoding.</summary>
        /// <param name="path">The file to read.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamReader(string path) : this(path, true)
        {
        }

        /// <summary>Creates a reader over the file at a path that decodes UTF-8, and that switches to the
        /// encoding a byte order mark at the start of the text names when asked to detect one.</summary>
        /// <param name="path">The file to read.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamReader(string path, bool detectEncodingFromByteOrderMarks)
            : this(path, System.Text.Encoding.UTF8, detectEncodingFromByteOrderMarks, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over the file at a path. It decodes with the given encoding, unless
        /// the text begins with a byte order mark that names another one.</summary>
        /// <param name="path">The file to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamReader(string path, System.Text.Encoding encoding)
            : this(path, encoding, true, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over the file at a path that decodes with the given encoding, and
        /// that switches to the encoding a byte order mark at the start of the text names when asked to
        /// detect one.</summary>
        /// <param name="path">The file to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamReader(string path, System.Text.Encoding encoding, bool detectEncodingFromByteOrderMarks)
            : this(path, encoding, detectEncodingFromByteOrderMarks, DefaultBufferSize)
        {
        }

        /// <summary>Creates a reader over the file at a path that decodes with the given encoding,
        /// detects a byte order mark when asked to, and reads the file a block of the given size at a
        /// time. The arguments are checked before the file is opened.</summary>
        /// <param name="path">The file to read.</param>
        /// <param name="encoding">The encoding to decode with; null means UTF-8.</param>
        /// <param name="detectEncodingFromByteOrderMarks">Whether a byte order mark at the start of the
        /// text chooses the encoding: EF BB BF for UTF-8, FF FE for little-endian UTF-16 and FE FF for
        /// big-endian UTF-16.</param>
        /// <param name="bufferSize">How many bytes to read from the file at a time. -1 means the default
        /// size, and a size below 128 reads 128.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="bufferSize"/> is 0, or less than
        /// -1.</exception>
        /// <exception cref="FileNotFoundException">There is no file at <paramref name="path"/>.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamReader(string path, System.Text.Encoding encoding, bool detectEncodingFromByteOrderMarks, int bufferSize)
            : this(OpenToRead(path, bufferSize), encoding, detectEncodingFromByteOrderMarks, bufferSize)
        {
        }

        private static Stream OpenToRead(string path, int bufferSize)
        {
            if ((object)path == null) throw new ArgumentNullException("path");
            if (path.Length == 0) throw new ArgumentException("The value cannot be an empty string.", "path");
            if (bufferSize != -1) RequirePositiveSize(bufferSize);
            return new FileStream(path, FileMode.Open, FileAccess.Read);
        }
#endif

        internal static void RequirePositiveSize(int bufferSize)
        {
            if (bufferSize <= 0)
            {
                string text = Int32.Decimal(bufferSize);
                throw new ArgumentOutOfRangeException("bufferSize", text, "bufferSize ('" + text + "') must be a non-negative and non-zero value.");
            }
        }

        internal static byte[] PreambleOf(System.Text.Encoding encoding)
        {
            if ((object)encoding == (object)System.Text.Encoding.UTF8) return new byte[] { 0xEF, 0xBB, 0xBF };
            System.Text.UnicodeEncoding utf16 = encoding as System.Text.UnicodeEncoding;
            if ((object)utf16 == null) return null;
            if (utf16.BigEndian) return new byte[] { 0xFE, 0xFF };
            return new byte[] { 0xFF, 0xFE };
        }

        /// <summary>Gets the stream this reader reads.</summary>
        public virtual Stream BaseStream
        {
            get { return _stream; }
        }

        /// <summary>Gets the encoding this reader decodes with. After the first read it is the encoding
        /// a byte order mark at the start of the text named, when the reader detected one.</summary>
        public virtual System.Text.Encoding CurrentEncoding
        {
            get { return _encoding; }
        }

        private void EnsureOpen()
        {
            if (!_isOpen) throw new ObjectDisposedException("StreamReader", "Cannot read from a closed TextReader.");
        }

        // How many of the first `length` bytes of `buffer`, from `start`, the reader's encoding can
        // decode now without splitting a character. The bytes after them wait in the buffer for the
        // next read, which completes the character. UTF-16 takes whole two-byte units, and a high
        // surrogate waits for the low one after it, because the pair is one character. Every other
        // encoding is cut where a UTF-8 sequence ends, which also suits a single-byte encoding.
        private int CompleteByteCount(byte[] buffer, int start, int length)
        {
            System.Text.UnicodeEncoding utf16 = _encoding as System.Text.UnicodeEncoding;
            if ((object)utf16 != null)
            {
                int whole = length - (length & 1);
                if (whole >= 2)
                {
                    int first = buffer[start + whole - 2];
                    int second = buffer[start + whole - 1];
                    int unit = utf16.BigEndian ? (first << 8) | second : first | (second << 8);
                    if (unit >= 0xD800 && unit <= 0xDBFF) whole = whole - 2;
                }
                return whole;
            }
            int i = 0;
            while (i < length)
            {
                int lead = buffer[start + i];
                int seq;
                if (lead < 0x80) seq = 1;
                else if (lead < 0xC0) seq = 1;
                else if (lead < 0xE0) seq = 2;
                else if (lead < 0xF0) seq = 3;
                else seq = 4;
                if (i + seq > length)
                {
                    return i;
                }
                i = i + seq;
            }
            return i;
        }

        private int ReadBlock()
        {
            if (_byteStart > 0)
            {
                int live = _byteLen - _byteStart;
                for (int i = 0; i < live; i++) _byteBuffer[i] = _byteBuffer[_byteStart + i];
                _byteStart = 0;
                _byteLen = live;
            }
            if (_byteLen == _byteBuffer.Length)
            {
                byte[] grown = new byte[_byteBuffer.Length * 2];
                for (int i = 0; i < _byteLen; i++) grown[i] = _byteBuffer[i];
                _byteBuffer = grown;
            }
            int from = _byteLen;
            int read = _stream.Read(_byteBuffer, _byteLen, _byteBuffer.Length - _byteLen);
            if (read <= 0) return -1;
            _byteLen = _byteLen + read;
            return from;
        }

        private int Decode(int count)
        {
            _charPos = 0;
            _charLen = 0;
            if (count == 0) return 0;
            byte[] run = new byte[count];
            for (int i = 0; i < count; i++) run[i] = _byteBuffer[_byteStart + i];
            _byteStart = _byteStart + count;
            string decoded = _encoding.GetString(run);
            _charBuffer = new char[decoded.Length];
            for (int i = 0; i < decoded.Length; i++) _charBuffer[i] = decoded[i];
            _charLen = decoded.Length;
            return _charLen;
        }

        private int FillCharBuffer()
        {
            if (_refusedUtf32) throw RefuseUtf32();
            _charPos = 0;
            _charLen = 0;
            while (true)
            {
                int from = ReadBlock();
                if (from < 0)
                {
                    _preambleMatched = 0;
                    return Decode(_byteLen - _byteStart);
                }
                int examineFrom = from;
                if ((object)_preamble != null)
                {
                    examineFrom = _byteStart;
                    int have = _byteLen - _byteStart;
                    int len = have < _preamble.Length ? have : _preamble.Length;
                    int at = _preambleMatched;
                    while (at < len && _byteBuffer[_byteStart + at] == _preamble[at]) at = at + 1;
                    if (at < len)
                    {
                        _preamble = null;
                        _preambleMatched = 0;
                    }
                    else if (len < _preamble.Length)
                    {
                        _preambleMatched = len;
                        continue;
                    }
                    else
                    {
                        _byteStart = _byteStart + len;
                        _preamble = null;
                        _preambleMatched = 0;
                        _detectEncoding = false;
                    }
                }
                if (_detectEncoding && _byteLen - examineFrom >= 2) DetectEncoding(examineFrom);
                if (Decode(CompleteByteCount(_byteBuffer, _byteStart, _byteLen - _byteStart)) > 0) return _charLen;
            }
        }

        private void DetectEncoding(int from)
        {
            int count = _byteLen - from;
            int b0 = _byteBuffer[from];
            int b1 = _byteBuffer[from + 1];
            if (count >= 4 && ((b0 == 0xFF && b1 == 0xFE && _byteBuffer[from + 2] == 0 && _byteBuffer[from + 3] == 0)
                || (b0 == 0 && b1 == 0 && _byteBuffer[from + 2] == 0xFE && _byteBuffer[from + 3] == 0xFF)))
            {
                _refusedUtf32 = true;
                throw RefuseUtf32();
            }
            _detectEncoding = false;
            if (b0 == 0xFE && b1 == 0xFF)
            {
                _encoding = System.Text.UnicodeEncoding.BigEndianCodec();
                _byteStart = from + 2;
            }
            else if (b0 == 0xFF && b1 == 0xFE)
            {
                _encoding = System.Text.Encoding.Unicode;
                _byteStart = from + 2;
            }
            else if (count >= 3 && b0 == 0xEF && b1 == 0xBB && _byteBuffer[from + 2] == 0xBF)
            {
                _encoding = System.Text.Encoding.UTF8;
                _byteStart = from + 3;
            }
            else if (count == 2)
            {
                _detectEncoding = true;
            }
        }

        // The refusal of a text that begins with a UTF-32 byte order mark.
        private static NotSupportedException RefuseUtf32()
        {
            return new NotSupportedException("The text begins with a UTF-32 byte order mark, and this class library has no UTF-32 decoder.");
        }

        private bool EnsureChars()
        {
            if (_charPos < _charLen) return true;
            return FillCharBuffer() > 0;
        }

        public override int Peek()
        {
            EnsureOpen();
            if (!EnsureChars()) return -1;
            return _charBuffer[_charPos];
        }

        public override int Read()
        {
            EnsureOpen();
            if (!EnsureChars()) return -1;
            char c = _charBuffer[_charPos];
            _charPos = _charPos + 1;
            return c;
        }

        public override int Read(char[] buffer, int index, int count)
        {
            EnsureOpen();
            if ((object)buffer == null) throw new ArgumentNullException("buffer");
            if (index < 0) throw new ArgumentOutOfRangeException("index");
            if (count < 0) throw new ArgumentOutOfRangeException("count");
            if (buffer.Length - index < count) throw new ArgumentException("Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection.");

            int read = 0;
            while (read < count)
            {
                if (!EnsureChars()) break;
                int take = _charLen - _charPos;
                int want = count - read;
                if (take > want) take = want;
                for (int i = 0; i < take; i++) buffer[index + read + i] = _charBuffer[_charPos + i];
                _charPos = _charPos + take;
                read = read + take;
            }
            return read;
        }

        public override string ReadLine()
        {
            EnsureOpen();
            if (!EnsureChars()) return null;
            System.Text.StringBuilder sb = new System.Text.StringBuilder();
            while (true)
            {
                if (!EnsureChars())
                {
                    return sb.ToString();
                }
                char c = _charBuffer[_charPos];
                _charPos = _charPos + 1;
                if (c == '\n')
                {
                    return sb.ToString();
                }
                if (c == '\r')
                {
                    if (EnsureChars() && _charBuffer[_charPos] == '\n') _charPos = _charPos + 1;
                    return sb.ToString();
                }
                sb.Append(c);
            }
        }

        public override string ReadToEnd()
        {
            EnsureOpen();
            System.Text.StringBuilder sb = new System.Text.StringBuilder();
            while (EnsureChars())
            {
                for (int i = _charPos; i < _charLen; i++) sb.Append(_charBuffer[i]);
                _charPos = _charLen;
            }
            return sb.ToString();
        }

#if LAMELLA_SURFACE_NETFX_2_0
        public bool EndOfStream
        {
            get
            {
                EnsureOpen();
                if (_charPos < _charLen) return false;
                return FillCharBuffer() == 0;
            }
        }
#endif

        public override void Close()
        {
            Dispose(true);
        }

        protected override void Dispose(bool disposing)
        {
            if (_isOpen && disposing)
            {
                _stream.Close();
            }
            _isOpen = false;
        }
    }
}
