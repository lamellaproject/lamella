#if LAMELLA_SURFACE_SPAN && LAMELLA_SURFACE_NETFX_2_0
namespace System.Text.Json
{
    /// <summary>Holds parsing progress between blocks without keeping a reference to the input.</summary>
    public readonly struct JsonReaderState
    {
        private readonly JsonReaderOptions _options;
        internal readonly ReaderProgress Progress;

        /// <summary>Creates a state for the start of a JSON input.</summary>
        /// <param name="options">The grammar and nesting limits to use for every block.</param>
        public JsonReaderState(JsonReaderOptions options = default)
        {
            _options = options;
            Progress = default;
        }

        internal JsonReaderState(JsonReaderOptions options, ReaderProgress progress)
        {
            _options = options;
            Progress = progress;
        }

        /// <summary>Gets the settings for reading the input.</summary>
        public JsonReaderOptions Options { get { return _options; } }
    }

    internal struct ReaderProgress
    {
        internal long Line;
        internal long Column;
        internal JsonTokenType Token;
        internal JsonTokenType BeforeComment;
        internal bool Comma;
        internal int Depth;

        // Each low bit records an open object (one) or array (zero). The
        // default depth fits in one word. Immutable older words allow two
        // readers to continue from the same saved state independently.
        private ulong _kinds;
        private OuterLevels _outer;

        private sealed class OuterLevels
        {
            internal readonly ulong Kinds;
            internal readonly OuterLevels Parent;

            internal OuterLevels(ulong kinds, OuterLevels parent)
            {
                Kinds = kinds;
                Parent = parent;
            }
        }

        internal bool InObject { get { return (_kinds & 1UL) != 0; } }

        internal void Open(bool isObject)
        {
            if (Depth != 0 && (Depth & 63) == 0)
            {
                _outer = new OuterLevels(_kinds, _outer);
                _kinds = 0;
            }
            _kinds = (_kinds << 1) | (isObject ? 1UL : 0UL);
            Depth++;
        }

        internal void Close()
        {
            _kinds >>= 1;
            Depth--;
            if (Depth != 0 && (Depth & 63) == 0)
            {
                _kinds = _outer.Kinds;
                _outer = _outer.Parent;
            }
        }
    }
}
#endif
