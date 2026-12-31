// Lamella managed corlib (from scratch). -- System.IO.StreamWriter
namespace System.IO
{
    public class StreamWriter : TextWriter
    {
        private const int DefaultBufferSize = 1024;
        private const int MinBufferSize = 128;

        private static System.Text.Encoding _utf8NoMark = new System.Text.UTF8Encoding();

        private Stream _stream;
        private System.Text.Encoding _encoding;

        private char[] _charBuffer;
        private int _charPos;

        private bool _holdingHigh;
        private char _heldHigh;

        private byte[] _preamble;

        private string _newLine;

        private bool _autoFlush;

        private bool _isOpen;

        /// <summary>Creates a writer over a stream that encodes UTF-8 and writes no byte order
        /// mark.</summary>
        /// <param name="stream">The stream to write.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be written.</exception>
        public StreamWriter(Stream stream) : this(stream, null, DefaultBufferSize)
        {
        }

        /// <summary>Creates a writer over a stream that encodes with the given encoding.</summary>
        /// <param name="stream">The stream to write.</param>
        /// <param name="encoding">The encoding to encode with; null means UTF-8 without a byte order
        /// mark. Encoding.UTF8 and Encoding.Unicode write their byte order mark before the first text
        /// when the stream stands at its start, or cannot seek.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be written.</exception>
        public StreamWriter(Stream stream, System.Text.Encoding encoding) : this(stream, encoding, DefaultBufferSize)
        {
        }

        /// <summary>Creates a writer over a stream that encodes with the given encoding and holds up to
        /// the given number of characters before it writes their bytes to the stream.</summary>
        /// <param name="stream">The stream to write.</param>
        /// <param name="encoding">The encoding to encode with; null means UTF-8 without a byte order
        /// mark. Encoding.UTF8 and Encoding.Unicode write their byte order mark before the first text
        /// when the stream stands at its start, or cannot seek.</param>
        /// <param name="bufferSize">How many characters the writer holds. -1 means the default size,
        /// and a size below 128 holds 128.</param>
        /// <exception cref="ArgumentNullException"><paramref name="stream"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="stream"/> cannot be written.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="bufferSize"/> is 0, or less than
        /// -1.</exception>
        public StreamWriter(Stream stream, System.Text.Encoding encoding, int bufferSize)
        {
            if ((object)stream == null) throw new ArgumentNullException("stream");
            if (!stream.CanWrite) throw new ArgumentException("Stream was not writable.");
            if (bufferSize == -1) bufferSize = DefaultBufferSize;
            StreamReader.RequirePositiveSize(bufferSize);
            if ((object)encoding == null) encoding = _utf8NoMark;
            if (bufferSize < MinBufferSize) bufferSize = MinBufferSize;
            _stream = stream;
            _encoding = encoding;
            _charBuffer = new char[bufferSize];
            _charPos = 0;
            _holdingHigh = false;
            _preamble = stream.CanSeek && stream.Position > 0 ? null : StreamReader.PreambleOf(encoding);
            _newLine = Environment.NewLine;
            _autoFlush = false;
            _isOpen = true;
        }

#if LAMELLA_SURFACE_FILE_IO
        /// <summary>Creates a writer over the file at a path, which it creates, or empties if it is
        /// there. It encodes UTF-8 and writes no byte order mark.</summary>
        /// <param name="path">The file to write.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamWriter(string path) : this(path, false, null, DefaultBufferSize)
        {
        }

        /// <summary>Creates a writer over the file at a path that adds to the end of the file, or
        /// empties it first, and encodes UTF-8 without a byte order mark. A file that is not there is
        /// created.</summary>
        /// <param name="path">The file to write.</param>
        /// <param name="append">Whether to add to the end of the file rather than empty it.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamWriter(string path, bool append) : this(path, append, null, DefaultBufferSize)
        {
        }

        /// <summary>Creates a writer over the file at a path that adds to the end of the file, or
        /// empties it first, and encodes with the given encoding. A file that is not there is
        /// created.</summary>
        /// <param name="path">The file to write.</param>
        /// <param name="append">Whether to add to the end of the file rather than empty it.</param>
        /// <param name="encoding">The encoding to encode with; null means UTF-8 without a byte order
        /// mark. Encoding.UTF8 and Encoding.Unicode write their byte order mark at the start of a
        /// file that is new or empty, never after text already in it.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamWriter(string path, bool append, System.Text.Encoding encoding)
            : this(path, append, encoding, DefaultBufferSize)
        {
        }

        /// <summary>Creates a writer over the file at a path that adds to the end of the file, or
        /// empties it first, encodes with the given encoding, and holds up to the given number of
        /// characters before it writes their bytes to the file. A file that is not there is created.
        /// The arguments are checked before the file is opened.</summary>
        /// <param name="path">The file to write.</param>
        /// <param name="append">Whether to add to the end of the file rather than empty it.</param>
        /// <param name="encoding">The encoding to encode with; null means UTF-8 without a byte order
        /// mark. Encoding.UTF8 and Encoding.Unicode write their byte order mark at the start of a
        /// file that is new or empty, never after text already in it.</param>
        /// <param name="bufferSize">How many characters the writer holds. -1 means the default size,
        /// and a size below 128 holds 128.</param>
        /// <exception cref="ArgumentNullException"><paramref name="path"/> is null.</exception>
        /// <exception cref="ArgumentException"><paramref name="path"/> is empty.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="bufferSize"/> is 0, or less than
        /// -1.</exception>
        /// <exception cref="DirectoryNotFoundException">A folder on <paramref name="path"/> does not
        /// exist.</exception>
        public StreamWriter(string path, bool append, System.Text.Encoding encoding, int bufferSize)
            : this(OpenToWrite(path, append, bufferSize), encoding, bufferSize)
        {
        }

        private static Stream OpenToWrite(string path, bool append, int bufferSize)
        {
            if ((object)path == null) throw new ArgumentNullException("path");
            if (path.Length == 0) throw new ArgumentException("The value cannot be an empty string.", "path");
            if (bufferSize != -1) StreamReader.RequirePositiveSize(bufferSize);
            return new FileStream(path, append ? FileMode.Append : FileMode.Create, FileAccess.Write);
        }
#endif

        /// <summary>Gets the stream this writer writes.</summary>
        public virtual Stream BaseStream
        {
            get { return _stream; }
        }

        /// <summary>Gets the encoding this writer encodes with. A writer made without an encoding, or
        /// given null, encodes UTF-8 and writes no byte order mark.</summary>
        public virtual System.Text.Encoding Encoding
        {
            get { return _encoding; }
        }

        /// <summary>The terminator appended by WriteLine. Assigning null restores Environment.NewLine.</summary>
        public override string NewLine
        {
            get { return _newLine; }
            set { _newLine = (object)value == null ? Environment.NewLine : value; }
        }

        /// <summary>Gets or sets whether every write hands its text to the stream and flushes the
        /// stream. Setting it to true does so at once, writing the byte order mark if the writer has
        /// one to write.</summary>
        /// <exception cref="ObjectDisposedException">It is set to true on a closed writer; the
        /// property is set all the same.</exception>
        public virtual bool AutoFlush
        {
            get { return _autoFlush; }
            set
            {
                _autoFlush = value;
                if (value)
                {
                    EnsureOpen();
                    FlushBuffer(true, false);
                }
            }
        }

        private void EnsureOpen()
        {
            if (!_isOpen) throw new ObjectDisposedException("StreamWriter", "Cannot write to a closed TextWriter.");
        }

        private void Append(string text, char[] chars, int index, int count)
        {
            if (count > 0) EnsureOpen();
            while (count > 0)
            {
                if (_charPos == _charBuffer.Length) FlushBuffer(false, false);
                int n = _charBuffer.Length - _charPos;
                if (n > count) n = count;
                if ((object)text != null) text.CopyTo(index, _charBuffer, _charPos, n);
                else Array.CopyAsStored(chars, index, _charBuffer, _charPos, n);
                _charPos = _charPos + n;
                index = index + n;
                count = count - n;
            }
        }

        private void AfterWrite()
        {
            if (_autoFlush)
            {
                EnsureOpen();
                FlushBuffer(true, false);
            }
        }

        private void FlushBuffer(bool flushStream, bool endText)
        {
            if ((object)_preamble != null)
            {
                byte[] mark = _preamble;
                _preamble = null;
                _stream.Write(mark, 0, mark.Length);
            }
            char[] text = _charBuffer;
            int count = _charPos;
            _charPos = 0;
            if (_holdingHigh)
            {
                char[] joined = new char[count + 1];
                joined[0] = _heldHigh;
                Array.CopyAsStored(_charBuffer, 0, joined, 1, count);
                text = joined;
                count = count + 1;
                _holdingHigh = false;
            }
            if (!endText && count > 0 && text[count - 1] >= 0xD800 && text[count - 1] <= 0xDBFF)
            {
                count = count - 1;
                _heldHigh = text[count];
                _holdingHigh = true;
            }
            if (count > 0)
            {
                byte[] bytes = _encoding.GetBytes(text, 0, count);
                _stream.Write(bytes, 0, bytes.Length);
            }
            if (flushStream) _stream.Flush();
        }

        /// <summary>Writes a character.</summary>
        /// <param name="value">The character to write.</param>
        /// <exception cref="ObjectDisposedException">The writer is closed.</exception>
        public override void Write(char value)
        {
            EnsureOpen();
            if (_charPos == _charBuffer.Length) FlushBuffer(false, false);
            _charBuffer[_charPos] = value;
            _charPos = _charPos + 1;
            AfterWrite();
        }

        /// <summary>Writes a string. A null string writes nothing.</summary>
        /// <param name="value">The string to write.</param>
        /// <exception cref="ObjectDisposedException">The writer is closed, and the string is not empty
        /// or AutoFlush is true.</exception>
        public override void Write(string value)
        {
            if ((object)value != null) Append(value, null, 0, value.Length);
            AfterWrite();
        }

        /// <summary>Writes the characters of an array. A null array writes nothing.</summary>
        /// <param name="buffer">The characters to write.</param>
        /// <exception cref="ObjectDisposedException">The writer is closed, and the array is not empty
        /// or AutoFlush is true.</exception>
        public virtual void Write(char[] buffer)
        {
            if ((object)buffer != null) Append(null, buffer, 0, buffer.Length);
            AfterWrite();
        }

        /// <summary>Writes count characters of an array, from index.</summary>
        /// <param name="buffer">The array that holds the characters.</param>
        /// <param name="index">Where in the array the characters begin.</param>
        /// <param name="count">How many characters to write.</param>
        /// <exception cref="ArgumentNullException"><paramref name="buffer"/> is null.</exception>
        /// <exception cref="ArgumentOutOfRangeException"><paramref name="index"/> or
        /// <paramref name="count"/> is negative.</exception>
        /// <exception cref="ArgumentException">The array holds fewer than count characters from
        /// index.</exception>
        /// <exception cref="ObjectDisposedException">The writer is closed, and count is not 0 or
        /// AutoFlush is true. The arguments are checked first.</exception>
        public virtual void Write(char[] buffer, int index, int count)
        {
            if ((object)buffer == null) throw new ArgumentNullException("buffer");
            System.Text.Encoding.RequireNonNegativeValue(index, "index");
            System.Text.Encoding.RequireNonNegativeValue(count, "count");
            if (buffer.Length - index < count) throw new ArgumentException("Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection.");
            Append(null, buffer, index, count);
            AfterWrite();
        }

        /// <summary>Writes the line terminator, NewLine.</summary>
        /// <exception cref="ObjectDisposedException">The writer is closed, and NewLine is not empty or
        /// AutoFlush is true.</exception>
        public override void WriteLine()
        {
            Append(_newLine, null, 0, _newLine.Length);
            AfterWrite();
        }

        /// <summary>Writes a string and then the line terminator, NewLine. A null string writes the
        /// terminator alone.</summary>
        /// <param name="value">The string to write.</param>
        /// <exception cref="ObjectDisposedException">The writer is closed, and there is text to write
        /// or AutoFlush is true.</exception>
        public override void WriteLine(string value)
        {
            if ((object)value != null) Append(value, null, 0, value.Length);
            Append(_newLine, null, 0, _newLine.Length);
            AfterWrite();
        }

        /// <summary>Writes a character and then the line terminator, NewLine.</summary>
        /// <param name="value">The character to write.</param>
        /// <exception cref="ObjectDisposedException">The writer is closed.</exception>
        public override void WriteLine(char value)
        {
            Write(value);
            WriteLine();
        }

        /// <summary>Writes every character the writer holds to the stream, and flushes the stream.
        /// The text so far ends here: a high surrogate written last is encoded alone.</summary>
        /// <exception cref="ObjectDisposedException">The writer is closed.</exception>
        public override void Flush()
        {
            EnsureOpen();
            FlushBuffer(true, true);
        }

        /// <summary>Writes every character the writer holds to the stream, then closes the writer and
        /// the stream.</summary>
        public override void Close()
        {
            Dispose(true);
        }

        /// <summary>Releases the writer. When disposing, it first writes every character it holds to
        /// the stream and then closes the stream, which is closed even if that write fails.</summary>
        /// <param name="disposing">True to write what the writer holds and close the stream.</param>
        protected override void Dispose(bool disposing)
        {
            try
            {
                if (_isOpen && disposing) FlushBuffer(true, true);
            }
            finally
            {
                if (_isOpen && disposing) _stream.Close();
                _isOpen = false;
            }
        }
    }
}
