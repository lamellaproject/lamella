#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
#nullable enable
using System.IO;

namespace System.Text.Json
{
    /// <summary>Sets the nesting limit for a JSON writer.</summary>
    public struct JsonWriterOptions
    {
        private int _maxDepth;

        /// <summary>Gets or sets the maximum number of open containers. Zero selects 1,000.</summary>
        /// <exception cref="ArgumentOutOfRangeException">The limit is negative.</exception>
        public int MaxDepth
        {
#if JSON_READONLY_ACCESSORS
            readonly
#else
            [System.Runtime.CompilerServices.IsReadOnly]
#endif
            get { return _maxDepth; }
            set
            {
                if (value < 0)
                    throw new ArgumentOutOfRangeException("value", "Max depth must be positive.");
                _maxDepth = value;
            }
        }
    }

    /// <summary>Writes compact JSON in UTF-8, keeping the destination open after disposal.</summary>
    public sealed partial class Utf8JsonWriter : IDisposable
    {
        private Stream? _stream;
        private JsonWriterOptions _options;
        private byte[]? _buffer;
        private int _staged;
        private int _pending;
        private long _committed;
        private int _depth;
        private byte[] _kinds = new byte[8];
        private JsonTokenType _last;

        /// <summary>Starts a JSON message on a writable stream.</summary>
        /// <param name="utf8Json">The destination for flushed bytes.</param>
        /// <param name="options">The settings to use for this message.</param>
        /// <exception cref="ArgumentNullException">The stream is null.</exception>
        /// <exception cref="ArgumentException">The stream cannot be written.</exception>
        public Utf8JsonWriter(Stream utf8Json, JsonWriterOptions options = default)
        {
            SetStream(utf8Json, options);
        }

        /// <summary>Gets the number of bytes committed to the destination since construction or reset.</summary>
        public long BytesCommitted { get { return _committed; } }

        /// <summary>Gets the number of bytes awaiting a flush.</summary>
        public int BytesPending { get { return _pending; } }

        /// <summary>Gets the number of open objects and arrays.</summary>
        public int CurrentDepth { get { return _depth; } }

        /// <summary>Gets the settings in use, including the effective nesting limit.</summary>
        public JsonWriterOptions Options { get { return _options; } }

        private void SetStream(Stream utf8Json, JsonWriterOptions options)
        {
            if (utf8Json == null) throw new ArgumentNullException("utf8Json");
            if (!utf8Json.CanWrite) throw new ArgumentException("Stream is not writable.");
            if (options.MaxDepth == 0) options.MaxDepth = 1000;
            _options = options;
            _stream = utf8Json;
            if (_buffer == null) _buffer = new byte[512];
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            _output = null;
#endif
        }

        private bool Buffered
        {
            get
            {
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
                return _output != null;
#else
                return false;
#endif
            }
        }

        private void Reserve(int required)
        {
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            if (_output != null && required > _memory.Length - _pending) Request(required);
#endif
        }

        private Span<byte> PendingStorage()
        {
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            if (_output != null) return _memory.Span;
#endif
            return new Span<byte>(_buffer);
        }

        private void RequireOpen()
        {
            if (_stream == null && !Buffered)
                throw new ObjectDisposedException("Utf8JsonWriter",
                    "Cannot access a disposed object." + Environment.NewLine + "Object name: 'Utf8JsonWriter'.");
        }

        private void Clear()
        {
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            _memory = default;
#endif
            _staged = 0;
            _pending = 0;
            _committed = 0;
            _depth = 0;
            _last = JsonTokenType.None;
        }

        /// <summary>Discards pending bytes and starts a new message on the same destination.</summary>
        /// <exception cref="ObjectDisposedException">The writer is disposed.</exception>
        public void Reset()
        {
            RequireOpen();
            Clear();
        }

        /// <summary>Discards pending bytes and starts a new message with the current settings.</summary>
        /// <param name="utf8Json">The new destination for flushed bytes.</param>
        /// <exception cref="ObjectDisposedException">The writer is disposed.</exception>
        /// <exception cref="ArgumentNullException">The stream is null.</exception>
        /// <exception cref="ArgumentException">The stream cannot be written.</exception>
        public void Reset(Stream utf8Json)
        {
            Reset(utf8Json, _options);
        }

        /// <summary>Discards pending bytes and starts a new message with new settings.</summary>
        /// <param name="utf8Json">The new destination for flushed bytes.</param>
        /// <param name="options">The settings for the new message.</param>
        /// <exception cref="ObjectDisposedException">The writer is disposed.</exception>
        /// <exception cref="ArgumentNullException">The stream is null.</exception>
        /// <exception cref="ArgumentException">The stream cannot be written.</exception>
#if LAMELLA_SURFACE_NET_11_0
        public
#else
        private
#endif
        void Reset(Stream utf8Json, JsonWriterOptions options)
        {
            RequireOpen();
            SetStream(utf8Json, options);
            Clear();
        }

        /// <summary>Commits pending bytes, even for an unfinished message, and flushes any output stream.</summary>
        /// <remarks>If a write fails, the stream may already contain part of the message.
        /// The byte counters cannot tell you where to resume. Restart the message on a
        /// fresh destination.</remarks>
        /// <exception cref="ObjectDisposedException">The writer or stream is disposed.</exception>
        /// <exception cref="IOException">The stream cannot accept or flush the data.</exception>
        public void Flush()
        {
            RequireOpen();
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            if (_output != null)
            {
                _memory = default;
                if (_pending != 0) Advance();
                return;
            }
#endif
            if (_pending != 0)
            {
                // A failing write leaves its bytes staged for the next batch.
                // A failing stream flush occurs after the count advances.
                _staged += _pending;
                _pending = 0;
                _stream!.Write(_buffer!, 0, _staged);
                _committed += _staged;
                _staged = 0;
            }
            _stream!.Flush();
        }

        /// <summary>Flushes any pending output and releases the writer's storage. The stream stays open.</summary>
        /// <exception cref="ObjectDisposedException">The stream is disposed.</exception>
        /// <exception cref="IOException">The stream cannot accept or flush the data.</exception>
        public void Dispose()
        {
            if (_stream == null && !Buffered) return;
            Flush();
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            _output = null;
#endif
            Clear();
            _stream = null;
            _buffer = null;
            _kinds = null!;
        }

        private static byte[] Grow(byte[] bytes)
        {
            if (bytes.Length > int.MaxValue / 2) throw new OutOfMemoryException();
            byte[] larger = new byte[bytes.Length * 2];
            Array.Copy(bytes, 0, larger, 0, bytes.Length);
            return larger;
        }

        private void Put(int b)
        {
#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
            if (_output != null)
            {
                Span<byte> bytes = _memory.Span;
                bytes[_pending] = (byte)b;
                _pending++;
                return;
            }
#endif
            if (_buffer == null)
                throw new NullReferenceException("Object reference not set to an instance of an object.");
            int index = _staged + _pending;
            if (index == _buffer.Length) _buffer = Grow(_buffer);
            _buffer[index] = (byte)b;
            _pending++;
        }

        private void Ascii(string text)
        {
            for (int i = 0; i < text.Length; i++) Put(text[i]);
        }
    }
}
#endif
