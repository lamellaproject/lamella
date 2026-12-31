#if LAMELLA_SURFACE_NETCORE_2_1 && !JSON_STREAM_ONLY
#nullable enable
using System.Buffers;

namespace System.Text.Json
{
    public sealed partial class Utf8JsonWriter
    {
        private IBufferWriter<byte>? _output;
        private Memory<byte> _memory;

        /// <summary>Starts a JSON message in memory supplied by a buffer writer.</summary>
        /// <param name="bufferWriter">The destination that supplies writable memory and accepts the byte counts.</param>
        /// <param name="options">The settings to use for this message.</param>
        /// <exception cref="ArgumentNullException">The buffer writer is null.</exception>
        public Utf8JsonWriter(IBufferWriter<byte> bufferWriter, JsonWriterOptions options = default)
        {
            SetOutput(bufferWriter, options);
        }

        private void SetOutput(IBufferWriter<byte> bufferWriter, JsonWriterOptions options)
        {
            if (bufferWriter == null) throw new ArgumentNullException("bufferWriter");
            if (options.MaxDepth == 0) options.MaxDepth = 1000;
            _options = options;
            _output = bufferWriter;
            _stream = null;
            _buffer = null;
        }

        /// <summary>Discards pending bytes and starts a message in a new buffer with the current settings.</summary>
        /// <param name="bufferWriter">The destination for the new message.</param>
        /// <exception cref="ObjectDisposedException">The writer is disposed.</exception>
        /// <exception cref="ArgumentNullException">The buffer writer is null.</exception>
        public void Reset(IBufferWriter<byte> bufferWriter)
        {
            Reset(bufferWriter, _options);
        }

        /// <summary>Discards pending bytes and starts a message in a new buffer with new settings.</summary>
        /// <param name="bufferWriter">The destination for the new message.</param>
        /// <param name="options">The settings to use for the new message.</param>
        /// <exception cref="ObjectDisposedException">The writer is disposed.</exception>
        /// <exception cref="ArgumentNullException">The buffer writer is null.</exception>
#if LAMELLA_SURFACE_NET_11_0
        public
#else
        private
#endif
        void Reset(IBufferWriter<byte> bufferWriter, JsonWriterOptions options)
        {
            RequireOpen();
            SetOutput(bufferWriter, options);
            Clear();
        }

        private void Advance()
        {
            _output!.Advance(_pending);
            _committed += _pending;
            _pending = 0;
        }

        // A buffer writer may replace the entire array on each request.
        // Reserve enough space to finish one operation, including any
        // separator, before exposing the preceding bytes to the caller.
        private void Request(int required)
        {
            int hint = 256;
            if (!_memory.IsEmpty)
            {
                Advance();
                hint = 4096;
            }
            if (required > hint) hint = required;
            _memory = _output!.GetMemory(hint);
            if (_memory.Length < hint)
                throw new InvalidOperationException(
                    "The 'IBufferWriter' could not provide an output buffer that is large enough to continue writing.");
        }
    }
}
#endif
